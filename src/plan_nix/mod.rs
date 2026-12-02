//! The `plan-nix` subcommand: runs inside the Nix planner derivation.
//!
//! 1. Calls `create_bcx()` to extract the unit graph — NO compilation.
//! 2. Constructs rustc commands directly from unit metadata.
//! 3. Build scripts become their own derivations (compile + run).
//! 4. Adds each derivation via `nix derivation add` (topological order).
//! 5. Prints the resulting root `.drv` content to stdout.

mod aterm;
mod build_inputs;
mod daemon;
mod derivation;
mod derivation_format;
mod execve;
pub(crate) mod graph_drv;
mod link_tools;
pub mod pipeline;
mod profile;
mod realise;
mod references;
mod refs_tool;
pub(crate) mod store_paths;
pub(crate) mod target_selection;
mod unit_graph;
pub(crate) mod util;
pub(crate) mod vendor_farm;

use aterm::{collect_drv_refs, compute_drv_store_path, serialize_derivation_aterm};
use daemon::NixDaemonConn;
use derivation::{
    construct_derivation, downstream_placeholder, nix_derivation_add, nix_store_closure,
    sorted_srcs, structured_env,
};
pub use realise::realise_unit_outputs;
pub use target_selection::TargetSelection;
use unit_graph::{compute_topo_levels, extract_units_from_bcx};
use util::{
    cross_linker_env_key, find_cross_linker, find_sysroot_rlib, rustc_is_nightly, store_root,
    which_bash, which_clippy_driver, which_command_no_deref, which_rustc, which_rustdoc,
};

use crate::source_tree::{ProjectSource, SourceTree};
use anyhow::{Context, Result};
use cargo::core::Workspace;
use cargo::core::compiler::UnitInterner;
use cargo::ops::{self, CompileOptions};
use cargo::util::command_prelude::UserIntent;
use cargo::util::context::GlobalContext;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::info;

// ---------------------------------------------------------------------------
// Build configuration
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct TargetConfig {
    pub host_triple: String,
    pub target_triple: String,
    /// Nix system string for the build machine (e.g. "x86_64-linux").
    /// All derivations use this as their `system` — even cross-compiled ones,
    /// because the builder always runs on the host.
    pub nix_system: String,
}

impl TargetConfig {
    pub fn native() -> Self {
        let arch = std::env::consts::ARCH;
        Self {
            host_triple: format!("{}-unknown-linux-gnu", arch),
            target_triple: format!("{}-unknown-linux-gnu", arch),
            nix_system: format!("{}-linux", arch),
        }
    }

    pub fn with_target(target_triple: &str) -> Self {
        let host_arch = std::env::consts::ARCH;
        Self {
            host_triple: format!("{}-unknown-linux-gnu", host_arch),
            target_triple: target_triple.to_string(),
            nix_system: format!("{}-linux", host_arch),
        }
    }

    /// The target an invocation builds for: `explicit` when given, and
    /// otherwise what Cargo's configuration in `project_dir` selects through
    /// `[build] target` or `CARGO_BUILD_TARGET`.
    ///
    /// The configuration is read as the planner reads it, from
    /// `project_dir` upwards and with an empty Cargo home, because the
    /// planner's own `GlobalContext` decides the units' cfg from it.
    pub fn resolve(explicit: Option<&str>, project_dir: &Path) -> Result<Self> {
        Self::resolve_in_env(explicit, project_dir, std::env::vars().collect())
    }

    /// [`TargetConfig::resolve`] with `env` in place of the process
    /// environment.
    fn resolve_in_env(
        explicit: Option<&str>,
        project_dir: &Path,
        env: HashMap<String, String>,
    ) -> Result<Self> {
        if let Some(triple) = explicit {
            return Ok(Self::with_target(triple));
        }
        let home = tempfile::tempdir()?;
        let gctx = planner_gctx(project_dir, home.path(), env);
        let kinds = cargo::core::compiler::CompileKind::from_requested_targets(&gctx, &[])?;
        match kinds.as_slice() {
            [cargo::core::compiler::CompileKind::Host] => Ok(Self::native()),
            [cargo::core::compiler::CompileKind::Target(t)] => {
                let target = Self::with_target(t.short_name());
                // `lib.buildPackage` installs a Windows binary by its
                // `target` argument, which Nix reads before the planner runs.
                anyhow::ensure!(
                    !target.is_windows(),
                    "the Cargo configuration in {} selects the Windows target {}; pass it \
                     explicitly, as `target` to lib.buildPackage or `--target`",
                    project_dir.display(),
                    target.target_triple,
                );
                Ok(target)
            }
            _ => anyhow::bail!(
                "cargo-schnee builds for one target, but the Cargo configuration in {} selects {}",
                project_dir.display(),
                kinds.len()
            ),
        }
    }

    pub fn is_cross(&self) -> bool {
        self.host_triple != self.target_triple
    }

    pub fn is_msvc(&self) -> bool {
        self.target_triple.contains("msvc")
    }

    pub fn is_windows(&self) -> bool {
        self.target_triple.contains("windows")
    }

    /// Map the target architecture to Microsoft's notation for Windows SDK paths.
    /// Returns None for non-Windows targets.
    pub fn ms_arch(&self) -> Option<&'static str> {
        if !self.is_windows() {
            return None;
        }
        let arch = self.target_triple.split('-').next().unwrap_or("");
        Some(match arch {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "i686" | "i586" => "x86",
            _ => "x64",
        })
    }
}

/// Extract CARGO_CFG_* env vars from `rustc --print cfg` output for a target.
/// This matches cargo's own env var generation for build scripts.
fn extract_cfg_envs(cfgs: &[cargo_platform::Cfg]) -> Vec<(String, String)> {
    use std::collections::BTreeMap;
    let mut cfg_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for cfg in cfgs {
        match cfg {
            cargo_platform::Cfg::Name(n) => {
                let name = n.to_string();
                if name == "debug_assertions" {
                    continue;
                }
                cfg_map.entry(name).or_default();
            }
            cargo_platform::Cfg::KeyPair(k, v) => {
                cfg_map.entry(k.to_string()).or_default().push(v.clone());
            }
        }
    }
    cfg_map
        .into_iter()
        .map(|(k, v)| {
            let key = format!("CARGO_CFG_{}", k.to_uppercase().replace('-', "_"));
            (key, v.join(","))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Unit representation
// ---------------------------------------------------------------------------

/// The kind of derivation a NixUnit represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum UnitKind {
    /// Regular rustc compilation (lib, bin, proc-macro, etc.)
    Compile,
    /// Metadata-only check (--emit=metadata, no codegen)
    Check,
    /// Documentation generation via rustdoc
    Doc,
    /// Compilation with --test (test/bench harness)
    TestCompile,
    /// Compilation of a build script binary
    BuildScriptCompile,
    /// Execution of a compiled build script
    BuildScriptRun,
}

/// A caller-supplied unit setup rule, deserialised from the JSON in
/// `CARGO_SCHNEE_UNIT_SETUP` (see `nix/buildPackage.nix`'s `unitSetup`).
/// Every rule matching a unit contributes its `script`, sourced inside
/// the unit's sandbox — in list order — immediately before the compiler,
/// rustdoc, clippy-driver, or build-script invocation runs.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitSetupRule {
    /// Cargo package name, or "*" to match every package. Matches
    /// vendored dependencies as well as workspace members.
    pub package: String,
    /// Unit kinds the rule applies to, kebab-case. Defaults to the four
    /// macro-expansion kinds — compile, check, test-compile, doc; the
    /// build-script kinds must be named explicitly.
    #[serde(
        default = "default_unit_setup_kinds",
        deserialize_with = "de_unit_setup_kinds"
    )]
    pub kinds: Vec<UnitKind>,
    /// Optional filter on cargo target names. `None` matches all targets.
    #[serde(default)]
    pub targets: Option<Vec<String>>,
    /// Store path of the shell script sourced into matching units.
    pub script: String,
}

fn default_unit_setup_kinds() -> Vec<UnitKind> {
    vec![
        UnitKind::Compile,
        UnitKind::Check,
        UnitKind::TestCompile,
        UnitKind::Doc,
    ]
}

fn de_unit_setup_kinds<'de, D>(d: D) -> std::result::Result<Vec<UnitKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Vec::<String>::deserialize(d)?
        .iter()
        .map(|s| match s.as_str() {
            "compile" => Ok(UnitKind::Compile),
            "check" => Ok(UnitKind::Check),
            "doc" => Ok(UnitKind::Doc),
            "test-compile" => Ok(UnitKind::TestCompile),
            "build-script-compile" => Ok(UnitKind::BuildScriptCompile),
            "build-script-run" => Ok(UnitKind::BuildScriptRun),
            other => Err(serde::de::Error::custom(format!(
                "unknown unit kind {other:?}; expected one of compile, check, \
                 test-compile, doc, build-script-compile, build-script-run"
            ))),
        })
        .collect()
}

/// Whether `rule` matches `unit`: its `package` equals the unit's cargo
/// package name (or is "*"), its `kinds` contain the unit's kind, and its
/// `targets` filter — when present — names the unit's cargo target.
/// Target names are compared with `-` collapsed to `_`, mirroring how the
/// unit's `crate_name` derives from `unit.target.name()`; clippy needs no
/// special casing because clippy units are Check units with a swapped
/// driver, so kind matching covers them by construction.
fn unit_setup_rule_matches(rule: &UnitSetupRule, unit: &NixUnit) -> bool {
    let pkg_name = unit
        .cargo_envs
        .iter()
        .find(|(k, _)| k == "CARGO_PKG_NAME")
        .map(|(_, v)| v.as_str());
    (rule.package == "*" || pkg_name == Some(rule.package.as_str()))
        && rule.kinds.contains(&unit.kind)
        && rule.targets.as_ref().is_none_or(|targets| {
            targets
                .iter()
                .any(|t| t.replace('-', "_") == unit.crate_name)
        })
}

/// Collect the setup scripts matching `unit`, in rule order.
pub(crate) fn unit_setup_scripts(unit: &NixUnit, rules: &[UnitSetupRule]) -> Vec<String> {
    rules
        .iter()
        .filter(|rule| unit_setup_rule_matches(rule, unit))
        .map(|rule| rule.script.clone())
        .collect()
}

/// Indices of rules matching no unit in the plan. A no-match rule is
/// usually a typo'd package or target name and would otherwise no-op
/// silently, so callers surface each returned index as a warning. It is
/// only a warning because the same rule list is legitimately shared
/// between build, test, and clippy packages, and e.g. a `test-compile`
/// rule matches nothing in a plain build plan.
pub(crate) fn unmatched_unit_setup_rules(units: &[NixUnit], rules: &[UnitSetupRule]) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| !units.iter().any(|unit| unit_setup_rule_matches(rule, unit)))
        .map(|(i, _)| i)
        .collect()
}

/// A unit in the generated Nix DAG.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NixUnit {
    pub(crate) key: String,
    pub(crate) drv_name: String,
    pub(crate) kind: UnitKind,
    /// Source file path (nix store path)
    pub(crate) source_file: String,
    pub(crate) crate_name: String,
    pub(crate) crate_types: Vec<String>,
    pub(crate) edition: String,
    /// Enabled features → --cfg feature="X"
    pub(crate) features: Vec<String>,
    /// (extern_crate_name, dep_unit_key) — direct deps
    pub(crate) dep_extern: Vec<(String, String)>,
    /// All transitive dep keys (for -L dependency=)
    pub(crate) all_dep_keys: Vec<String>,
    /// Key of the build-script-run derivation this unit depends on (if any)
    pub(crate) build_script_dep: Option<String>,
    /// Key of the build-script-compile derivation (for BuildScriptRun units)
    pub(crate) build_script_compile_key: Option<String>,
    /// CARGO_MANIFEST_DIR for the package (mapped to nix store path)
    pub(crate) manifest_dir: String,
    /// Original (pre-mapping) manifest dir, which is the writable project
    /// path. The runner points a root unit's CARGO_MANIFEST_DIR here so a
    /// test binary reads and writes the checkout rather than the read-only
    /// store. It never reaches a derivation, because hashing it would key
    /// the build on where the checkout happens to live.
    #[serde(default)]
    pub(crate) original_manifest_dir: String,
    /// Standard cargo env vars for build scripts
    pub(crate) cargo_envs: Vec<(String, String)>,
    /// Deterministic hash for -C extra-filename and -C metadata
    pub(crate) extra_filename: String,
    /// Whether this unit needs a linker (proc-macro, bin, cdylib, dylib)
    pub(crate) needs_linker: bool,
    /// Whether rustc gets the `cargo:rustc-link-lib` directives of this
    /// unit's own build script. Cargo passes them to the package's library,
    /// or to every target of a package without one. Every other unit links
    /// the libraries through the rlib that rustc bundled them into.
    pub(crate) passes_link_libs: bool,
    /// Whether this is a local (project) crate vs a dependency
    pub(crate) is_local: bool,
    /// The package's `links` value (e.g. "openssl" for openssl-sys)
    pub(crate) links: Option<String>,
    /// Keys of other BuildScriptRun units this depends on, with their links name.
    pub(crate) links_dep_keys: Vec<(String, String)>,
    /// Whether this is a root unit (binary target requested by the user)
    #[serde(default)]
    pub(crate) is_root: bool,
    /// Binary target name from cargo (e.g. "just", "bin-a")
    #[serde(default)]
    pub(crate) target_name: String,
    /// The kind of target, from [`unit_graph::target_kind_name`]. Two
    /// targets of a package may share a name, such as a binary and an
    /// integration test, so the kind keeps their units apart.
    #[serde(default)]
    pub(crate) target_kind: String,
    /// Whether this unit compiles for the host (build scripts, proc-macros)
    /// vs the target. For native builds host == target so this is irrelevant.
    #[serde(default)]
    pub(crate) for_host: bool,
    /// Whether this unit must be compiled with `--test`.  Set for any
    /// integration/unit/example/bench target included via cargo's
    /// `--all-targets` selection: cargo's bcx represents these as
    /// `CompileMode::Check { test: true }` (or `CompileMode::Test`),
    /// and rustc needs `--test` to synthesise a `main` and the test
    /// harness.  Without it, integration test crates fail at compile
    /// time with E0601 (`main function not found in crate ...`).
    #[serde(default)]
    pub(crate) compile_test: bool,
    /// The binaries an integration test or bench names through
    /// `CARGO_BIN_EXE_<name>`, which are all binaries of its package. Each
    /// carries the key of the unit that links it, or `None` when this plan
    /// links none, as in a check or for a binary whose required features
    /// are off.
    #[serde(default)]
    pub(crate) bin_exes: Vec<(String, Option<String>)>,
    /// Codegen settings Cargo resolved for this unit.
    pub(crate) profile: profile::UnitProfile,
    /// The unit's part in a pipelined build.  See [`pipeline::split_units`].
    #[serde(default)]
    pub(crate) pipeline: pipeline::PipelineRole,
    /// Filled after nix derivation add
    pub(crate) drv_path: Option<String>,
    /// The derivation registered at `drv_path`, kept so that
    /// `realise_local_outputs` can resolve it after the build.
    #[serde(skip)]
    pub(crate) drv_json: Option<serde_json::Value>,
}

impl NixUnit {
    /// Clear the drv_path (for cache serialization — drv_paths are recomputed each run).
    pub fn clear_drv_path(&mut self) {
        self.drv_path = None;
        self.drv_json = None;
    }

    /// Compute the output filename that rustc will produce for this unit.
    ///
    /// For `--extern` linking rustc needs the `.rlib` (which contains a
    /// `.rustc` metadata section), not the `.so`.  Crates that declare
    /// `crate-type = ["cdylib", "rlib"]` produce both; we must pick the rlib.
    /// Proc-macros are the exception — they are loaded as shared objects.
    pub(crate) fn output_lib_filename(&self) -> String {
        // Check mode and metadata halves emit only .rmeta (no .rlib/.so)
        if self.kind == UnitKind::Check || self.pipeline == pipeline::PipelineRole::Metadata {
            return format!("lib{}{}.rmeta", self.crate_name, self.extra_filename);
        }
        // Doc mode outputs HTML directories, not linkable artifacts.
        // This shouldn't be called for Doc units, but return a sentinel.
        if self.kind == UnitKind::Doc {
            return format!("doc/{}", self.crate_name);
        }
        if self.crate_types.iter().any(|ct| ct == "bin")
            || self.kind == UnitKind::BuildScriptCompile
        {
            format!("{}{}", self.crate_name, self.extra_filename)
        } else if self.crate_types.iter().any(|ct| ct == "proc-macro") {
            format!("lib{}{}.so", self.crate_name, self.extra_filename)
        } else if self
            .crate_types
            .iter()
            .any(|ct| ct == "rlib" || ct == "lib")
        {
            format!("lib{}{}.rlib", self.crate_name, self.extra_filename)
        } else if self
            .crate_types
            .iter()
            .any(|ct| ct == "dylib" || ct == "cdylib")
        {
            format!("lib{}{}.so", self.crate_name, self.extra_filename)
        } else {
            format!("lib{}{}.rlib", self.crate_name, self.extra_filename)
        }
    }
}

/// Prefix pairs that map source paths in compiler diagnostics back to the
/// checkout at `project_dir`. Each per-crate slice maps to its member
/// directory, and the whole project-src tree at `src_store` maps to
/// `project_dir`. The checkout path stays out of every derivation, so the
/// derivations do not differ between machines.
pub fn diagnostic_path_remaps(
    units: &[NixUnit],
    src_store: &str,
    project_dir: &Path,
) -> Vec<(String, String)> {
    let store_dir = store_paths::store_dir();
    let slices: std::collections::BTreeMap<String, String> = units
        .iter()
        .filter(|u| u.is_local)
        // Every slice is shaped like the workspace, so its root maps to the
        // project root.
        .filter_map(|u| {
            let root = store_paths::store_path_of(&u.manifest_dir, &store_dir)?;
            (!u.manifest_dir.starts_with(src_store))
                .then(|| (format!("{root}/"), format!("{}/", project_dir.display())))
        })
        .collect();
    // rustc reports each source under its hash-free path, see
    // `references`, and a build script or the linker under its store path.
    slices
        .into_iter()
        .chain(std::iter::once((
            format!("{src_store}/"),
            format!("{}/", project_dir.display()),
        )))
        .flat_map(|(from, to)| {
            let virtual_from = references::virtual_path(from.trim_end_matches('/'))
                .map(|v| (format!("{v}/"), to.clone()));
            std::iter::once((from, to)).chain(virtual_from)
        })
        .collect()
}

/// Derivation paths of the local units whose outputs carry a `diagnostics`
/// file, in plan order.
pub fn diagnostic_drv_paths(units: &[NixUnit]) -> Vec<String> {
    units
        .iter()
        .filter(|u| {
            // A split library's metadata half reports the same diagnostics as
            // its link half.
            u.is_local
                && u.pipeline != pipeline::PipelineRole::Metadata
                && matches!(
                    u.kind,
                    UnitKind::Compile
                        | UnitKind::Check
                        | UnitKind::Doc
                        | UnitKind::TestCompile
                        | UnitKind::BuildScriptCompile
                )
        })
        .filter_map(|u| u.drv_path.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Declared feature-resolution scope
// ---------------------------------------------------------------------------

/// The package selection cargo resolves features over, independent of which
/// packages the caller actually asked to build.
///
/// Cargo unifies features across whatever a single command line names, so
/// `-p a` and `-p b` produce two different graphs even where they overlap.
/// A declared scope pins the resolution input for every invocation that
/// names it, and `-p` is demoted to a post-resolution root filter — so
/// sibling builds share their unit derivations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionSpec {
    /// Every workspace member, mirroring `cargo --workspace`.
    Workspace,
    /// A hand-picked member list, mirroring `cargo -p`. `exclude` has
    /// already been subtracted.
    Packages(Vec<String>),
    /// Every workspace member bar the listed ones, mirroring
    /// `cargo --workspace --exclude`.
    Exclude(Vec<String>),
}

impl ResolutionSpec {
    /// Stable textual form of the resolved selection. Feeds the unit-graph
    /// cache key so two invocations that name the same scope look up the
    /// same entry.
    fn cache_component(&self) -> String {
        match self {
            Self::Workspace => "workspace".to_string(),
            Self::Packages(p) => format!("packages={}", p.join(",")),
            Self::Exclude(e) => format!("exclude={}", e.join(",")),
        }
    }
}

/// A resolution scope together with the manifest key it was read from. The
/// key is carried so diagnostics can name the exact table entry the user
/// has to edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionScope {
    pub key: String,
    pub spec: ResolutionSpec,
}

impl ResolutionScope {
    /// `workspace.metadata.schnee.resolution.<key>` — the manifest path
    /// every scope diagnostic points at.
    pub fn manifest_key(&self) -> String {
        format!("workspace.metadata.schnee.resolution.{}", self.key)
    }

    /// Cache-key component: the requested key plus the selection it
    /// resolved to.
    pub fn cache_component(&self) -> String {
        format!("scope:{}:{}", self.key, self.spec.cache_component())
    }
}

/// Read a declared resolution scope from
/// `[workspace.metadata.schnee.resolution]` in the workspace manifest.
///
/// The table is keyed by target triple with a `default` fallback; `key` is
/// looked up first and `default` second. A value is either the string
/// `"workspace"` or a table with `packages` and an optional `exclude`.
///
/// Read only from the `workspace` table, never `package`: a member
/// declaring its own scope would reintroduce exactly the per-invocation
/// divergence the scope exists to remove.
pub fn read_resolution_scope(manifest_path: &Path, key: &str) -> Result<ResolutionScope> {
    let content = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
    let doc: toml::Value = toml::from_str(&content)
        .with_context(|| format!("Failed to parse {}", manifest_path.display()))?;
    let table = doc
        .get("workspace")
        .and_then(|w| w.get("metadata"))
        .and_then(|m| m.get("schnee"))
        .and_then(|s| s.get("resolution"))
        .and_then(|v| v.as_table())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "resolution scope {:?} was requested but {} declares no \
                 [workspace.metadata.schnee.resolution] table",
                key,
                manifest_path.display(),
            )
        })?;
    let (resolved_key, value) = match table.get(key) {
        Some(v) => (key.to_string(), v),
        None => match table.get("default") {
            Some(v) => ("default".to_string(), v),
            None => anyhow::bail!(
                "workspace.metadata.schnee.resolution in {} has neither a {:?} \
                 key nor a `default` key",
                manifest_path.display(),
                key,
            ),
        },
    };
    let spec = parse_resolution_spec(value, &resolved_key, manifest_path)?;
    Ok(ResolutionScope {
        key: resolved_key,
        spec,
    })
}

fn parse_resolution_spec(
    value: &toml::Value,
    key: &str,
    manifest_path: &Path,
) -> Result<ResolutionSpec> {
    let where_ = format!(
        "workspace.metadata.schnee.resolution.{} in {}",
        key,
        manifest_path.display(),
    );
    if let Some(s) = value.as_str() {
        anyhow::ensure!(
            s == "workspace",
            "{}: the only accepted string value is \"workspace\" (got {:?})",
            where_,
            s,
        );
        return Ok(ResolutionSpec::Workspace);
    }
    let table = value
        .as_table()
        .ok_or_else(|| anyhow::anyhow!("{}: expected \"workspace\" or a table", where_))?;
    for name in table.keys() {
        anyhow::ensure!(
            name == "packages" || name == "exclude",
            "{}: unknown field {:?}, expected `packages` or `exclude`",
            where_,
            name,
        );
    }
    let string_list = |field: &str| -> Result<Vec<String>> {
        match table.get(field) {
            None => Ok(Vec::new()),
            Some(v) => v
                .as_array()
                .ok_or_else(|| {
                    anyhow::anyhow!("{}: `{}` must be an array of strings", where_, field)
                })?
                .iter()
                .map(|e| {
                    e.as_str().map(String::from).ok_or_else(|| {
                        anyhow::anyhow!("{}: `{}` must be an array of strings", where_, field)
                    })
                })
                .collect(),
        }
    };
    let packages = string_list("packages")?;
    let exclude = string_list("exclude")?;
    if packages.is_empty() {
        anyhow::ensure!(
            !exclude.is_empty(),
            "{}: needs `packages`, `exclude`, or the string \"workspace\"",
            where_,
        );
        return Ok(ResolutionSpec::Exclude(exclude));
    }
    // `exclude` subtracts from an explicit `packages` list. Cargo itself
    // only accepts `--exclude` alongside `--workspace`, so the subtraction
    // happens here rather than being handed to the resolver.
    let kept: Vec<String> = packages
        .into_iter()
        .filter(|p| !exclude.contains(p))
        .collect();
    anyhow::ensure!(
        !kept.is_empty(),
        "{}: `exclude` removes every entry of `packages`",
        where_,
    );
    Ok(ResolutionSpec::Packages(kept))
}

/// The cargo package name a unit belongs to, taken from the standard
/// `CARGO_PKG_NAME` env every unit carries.
fn unit_package_name(unit: &NixUnit) -> &str {
    unit.cargo_envs
        .iter()
        .find(|(k, _)| k == "CARGO_PKG_NAME")
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

/// Give `CARGO_PRIMARY_PACKAGE=1` to every rustc unit of a package that a
/// root belongs to, as Cargo does for the packages a build selects. rustdoc
/// and build-script runs never see it.
fn mark_primary_packages(units: &mut [NixUnit]) {
    let primary: HashSet<String> = units
        .iter()
        .filter(|u| u.is_root && u.is_local)
        .map(|u| unit_package_name(u).to_string())
        .collect();
    for unit in units.iter_mut() {
        let runs_rustc = !matches!(unit.kind, UnitKind::Doc | UnitKind::BuildScriptRun);
        if runs_rustc && unit.is_local && primary.contains(unit_package_name(unit)) {
            unit.cargo_envs
                .push(("CARGO_PRIMARY_PACKAGE".into(), "1".into()));
        }
    }
}

/// Narrow a scope-wide unit graph to the packages the caller asked for.
///
/// `units` is the full graph cargo resolved over the declared scope, with
/// `is_root` set on every scope root. This picks the roots belonging to
/// `packages` (minus `exclude`), clears `is_root` elsewhere, and drops
/// every unit no longer reachable from the surviving roots.
///
/// Because the resolution input is the scope rather than the request, two
/// invocations naming different packages within one scope produce
/// byte-identical derivations for the units they share — which is the
/// whole point of declaring a scope.
///
/// An empty `packages` means "every root in the scope", so the graph is
/// returned untouched.
pub fn narrow_to_requested_roots(
    units: Vec<NixUnit>,
    packages: &[String],
    exclude: &[String],
    scope: &ResolutionScope,
) -> Result<Vec<NixUnit>> {
    let requested: Vec<&String> = packages.iter().filter(|p| !exclude.contains(p)).collect();
    if packages.is_empty() && exclude.is_empty() {
        return Ok(units);
    }

    // `packages` empty and `requested` empty mean different things, and
    // conflating them inverts the selection: `-p a --exclude a` would fall
    // into the scope-wide arm below and build every root except `a`, which
    // is the opposite of what the caller asked for.
    anyhow::ensure!(
        !requested.is_empty() || packages.is_empty(),
        "every requested package is also excluded: -p {} with --exclude {} \
         selects nothing to build",
        packages.join(", "),
        exclude.join(", "),
    );

    // Hard error rather than a silent empty build: a package outside the
    // scope means the manifest and the build definition disagree, and the
    // manifest key is the thing that has to change.
    let scope_packages: HashSet<&str> = units
        .iter()
        .filter(|u| u.is_root)
        .map(unit_package_name)
        .collect();
    for pkg in &requested {
        anyhow::ensure!(
            scope_packages.contains(pkg.as_str()),
            "package `{}` is not in the resolution scope declared at {}. \
             Scope roots: {}",
            pkg,
            scope.manifest_key(),
            {
                let mut names: Vec<&str> = scope_packages.iter().copied().collect();
                names.sort_unstable();
                names.join(", ")
            },
        );
    }

    let mut units = units;
    let mut root_indices: Vec<usize> = Vec::new();
    for (i, unit) in units.iter_mut().enumerate() {
        if !unit.is_root {
            continue;
        }
        let pkg = unit_package_name(unit);
        let keep = if packages.is_empty() {
            !exclude.iter().any(|e| e == pkg)
        } else {
            requested.iter().any(|p| p.as_str() == pkg)
        };
        if keep {
            root_indices.push(i);
        } else {
            unit.is_root = false;
        }
    }

    let key_to_idx: HashMap<&str, usize> = units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.key.as_str(), i))
        .collect();

    // Reachability walk. `all_dep_keys` skips BuildScriptRun units and
    // `links_dep_keys` is populated only on them, so neither is a subset
    // of the other and both have to be walked. Dropping a links dep would
    // silently strip a build script's `DEP_*` environment, so a dangling
    // one is an error, not a skip.
    let mut reachable: HashSet<usize> = HashSet::new();
    let mut stack: Vec<usize> = root_indices.clone();
    while let Some(idx) = stack.pop() {
        if !reachable.insert(idx) {
            continue;
        }
        let unit = &units[idx];
        let direct = unit.dep_extern.iter().map(|(_, k)| k.as_str());
        let transitive = unit.all_dep_keys.iter().map(|k| k.as_str());
        let scripts = unit
            .build_script_dep
            .iter()
            .chain(unit.build_script_compile_key.iter())
            .map(|k| k.as_str());
        let bins = unit.bin_exes.iter().filter_map(|(_, k)| k.as_deref());
        for dep_key in direct.chain(transitive).chain(scripts).chain(bins) {
            if let Some(&dep_idx) = key_to_idx.get(dep_key) {
                stack.push(dep_idx);
            }
        }
        for (dep_key, links_name) in &unit.links_dep_keys {
            let dep_idx = key_to_idx.get(dep_key.as_str()).copied().ok_or_else(|| {
                anyhow::anyhow!(
                    "unit {} declares a links dependency on `{}` (key {}) that \
                     is not in the plan; pruning it would strip the build \
                     script's DEP_* environment",
                    unit.key,
                    links_name,
                    dep_key,
                )
            })?;
            stack.push(dep_idx);
        }
    }

    let before = units.len();
    drop(key_to_idx);
    let kept: Vec<NixUnit> = units
        .into_iter()
        .enumerate()
        .filter(|(i, _)| reachable.contains(i))
        .map(|(_, u)| u)
        .collect();
    tracing::info!(
        scope = %scope.manifest_key(),
        roots = root_indices.len(),
        kept = kept.len(),
        pruned = before - kept.len(),
        "Narrowed scope graph to requested roots",
    );
    Ok(kept)
}

/// Read custom sys-env mappings from `[workspace.metadata.schnee.sys-env]` or
/// `[package.metadata.schnee.sys-env]` in the given Cargo.toml contents.
/// Returns a list of (links_name, env_var_name) pairs.
fn read_custom_sys_env(content: &str) -> Vec<(String, String)> {
    let doc: toml::Value = match toml::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    // Try workspace.metadata.schnee.sys-env first, then package.metadata.schnee.sys-env
    let table = doc
        .get("workspace")
        .and_then(|w| w.get("metadata"))
        .and_then(|m| m.get("schnee"))
        .and_then(|s| s.get("sys-env"))
        .and_then(|v| v.as_table())
        .or_else(|| {
            doc.get("package")
                .and_then(|p| p.get("metadata"))
                .and_then(|m| m.get("schnee"))
                .and_then(|s| s.get("sys-env"))
                .and_then(|v| v.as_table())
        });
    match table {
        Some(t) => {
            let mut result: Vec<(String, String)> = t
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
            result.sort();
            result
        }
        None => Vec::new(),
    }
}

/// The pkg-config modules that `-sys` crates' build scripts ask for and
/// `pkg_config_path` does not hold, each with the package that needs it.
///
/// A `links` value is not a module name, as `libdbus-sys` declares `dbus`
/// and asks for `dbus-1`, so only crates whose module cargo-schnee knows
/// are checked. Any other build script reports a missing module itself.
fn missing_system_libraries(
    nix_units: &[NixUnit],
    pkg_config_bin: &str,
    pkg_config_path: &str,
) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    nix_units
        .iter()
        .filter_map(|u| {
            let module = derivation::pkg_config_module(u.links.as_deref()?)?;
            seen.insert(module).then(|| (module, unit_package_name(u)))
        })
        .filter(|(module, _)| {
            // A build-script run's environment holds `PKG_CONFIG_PATH` alone,
            // and nixpkgs' pkg-config wrapper would prefer a variable such as
            // `PKG_CONFIG_PATH_FOR_TARGET` from the planner's environment.
            !std::process::Command::new(pkg_config_bin)
                .arg("--exists")
                .arg(module)
                .env_clear()
                .env("PKG_CONFIG_PATH", pkg_config_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
        .map(|(module, pkg)| (module.to_string(), pkg.to_string()))
        .collect()
}

/// Run the plan-nix pipeline: extract unit graph, add derivations, emit root .drv.
///
/// Derivation `.drv` paths are computed in-process (ATerm serialization + store path hash).
/// New derivations are registered via the Nix daemon Unix socket (no process spawning).
/// If `verify_drv_paths` is true, also runs `nix derivation add` and compares paths.
///
/// `closure_cache` maps nix store paths to their transitive closures (`nix-store -qR`).
/// On cache hit, the closure query is skipped. New results are inserted into the map
/// so the caller can persist them.
///
/// `cached_units` allows skipping the expensive `create_bcx()` call on cache hit.
/// If `Some((old_src_store, units))`, path prefixes are fixed up and units are used directly.
/// Returns `(root_drv_path, units_for_caching)`.
/// Per-unit data needed for derivation registration in a topological
/// level. Computed once per level so the batched validity probe and the
/// registration writes both work from the same struct.
struct LevelUnit {
    /// Index into the outer `nix_units` slice.
    i: usize,
    /// Copy of `nix_units[i].key`. Embedded so worker threads can produce
    /// useful diagnostics without sharing access to the outer slice.
    unit_key: String,
    json: serde_json::Value,
    drv_file_name: String,
    aterm: Vec<u8>,
    refs: Vec<String>,
    drv_path: String,
}

fn ensure_path_match(observed: &str, unit: &LevelUnit) -> Result<()> {
    if observed != unit.drv_path {
        anyhow::bail!(
            "Path mismatch for {}:\n  computed: {}\n  observed: {}",
            unit.unit_key,
            unit.drv_path,
            observed,
        );
    }
    Ok(())
}

/// Register a single unit by adding its `.drv` ATerm bytes via the
/// daemon, with one reconnect attempt on transient failure, falling
/// through to `nix derivation add` (CLI) when the daemon is unreachable.
///
/// `conn` is the planner's connection. A successful reconnect updates it
/// in place, and a permanent failure clears it so subsequent calls skip
/// the daemon path entirely. Either way the
/// returned path is verified against the in-process computation.
fn register_unit(conn: &mut Option<NixDaemonConn>, unit: &LevelUnit) -> Result<String> {
    let refs: Vec<&str> = unit.refs.iter().map(|s| s.as_str()).collect();

    if let Some(c) = conn.as_mut() {
        match c.add_text_to_store(&unit.drv_file_name, &unit.aterm, &refs) {
            Ok(p) => {
                ensure_path_match(&p, unit)?;
                return Ok(p);
            }
            Err(e) => {
                info!(
                    "Daemon error for {}: {}, attempting reconnect",
                    unit.unit_key, e,
                );
            }
        }
        // First connection failed; try a fresh one.
        match NixDaemonConn::connect() {
            Ok(mut new_c) => match new_c.add_text_to_store(&unit.drv_file_name, &unit.aterm, &refs)
            {
                Ok(p) => {
                    ensure_path_match(&p, unit)?;
                    *conn = Some(new_c);
                    return Ok(p);
                }
                Err(e2) => {
                    info!(
                        "Reconnected daemon also failed for {}: {}, falling back to CLI",
                        unit.unit_key, e2,
                    );
                    *conn = None;
                }
            },
            Err(e2) => {
                info!(
                    "Daemon reconnect failed for {}: {}, falling back to CLI",
                    unit.unit_key, e2,
                );
                *conn = None;
            }
        }
    }

    let p = nix_derivation_add(&unit.json)
        .with_context(|| format!("Failed to add derivation for {}", unit.unit_key))?;
    ensure_path_match(&p, unit)?;
    Ok(p)
}

/// Make the store hold `nar` as the source path `name`, the path
/// `nix-store --add` gives the same tree, over a fresh daemon connection.
pub(crate) fn add_source_nar(name: &str, nar: &[u8]) -> Result<String> {
    ensure_source_nar(&mut NixDaemonConn::connect()?, name, nar)
}

/// Make the store hold `nar` as the source path `name`. A path the store
/// already holds costs one validity query, and a new one goes to the
/// daemon without a `nix-store` process that walks and hashes the tree
/// again.
fn ensure_source_nar(conn: &mut NixDaemonConn, name: &str, nar: &[u8]) -> Result<String> {
    let expected = crate::nar::compute_nar_store_path(name, nar);
    if conn
        .query_valid_paths(&[expected.as_str()])?
        .contains(&expected)
    {
        return Ok(expected);
    }
    let added = conn.add_nar_to_store(name, nar)?;
    anyhow::ensure!(
        added == expected,
        "daemon added {name} as {added}, expected {expected}"
    );
    info!("Added source {} ({} bytes of NAR)", added, nar.len());
    Ok(added)
}

/// Add `tree` to the store as the source path `name` through
/// [`ensure_source_nar`]. Without a daemon, or when the daemon fails, it
/// adds a copy of the tree with `nix-store --add`, and a failed connection
/// is replaced so later requests on `conn` start clean.
fn add_source_tree(
    conn: &mut Option<NixDaemonConn>,
    name: &str,
    tree: &SourceTree,
) -> Result<String> {
    let nar = tree.nar()?;
    let added = match conn.as_mut() {
        Some(c) => ensure_source_nar(c, name, &nar),
        None => Err(anyhow::anyhow!("no daemon connection")),
    };
    added.or_else(|e| {
        info!("Daemon add of {} failed: {}, falling back to CLI", name, e);
        *conn = NixDaemonConn::connect().ok();
        let tmp = tempfile::tempdir().context("Failed to create temp dir for a source slice")?;
        let dest = tmp.path().join(name);
        tree.materialise(&dest)?;
        crate::add_to_nix_store(&dest.to_string_lossy())
    })
}

/// Distribute `units` round-robin across `n` chunks. Returns exactly
/// `n` Vecs, possibly empty for over-provisioned cases. Round-robin
/// keeps per-chunk wall time roughly even across workers when unit
/// build cost is correlated with index — which it tends to be after
/// `compute_topo_levels` orders dependencies before dependents.
fn chunk_round_robin<T>(units: Vec<T>, n: usize) -> Vec<Vec<T>> {
    let mut chunks: Vec<Vec<T>> = (0..n).map(|_| Vec::new()).collect();
    for (idx, u) in units.into_iter().enumerate() {
        chunks[idx % n].push(u);
    }
    chunks
}

/// Source-replacement entries that redirect every git dependency found in
/// `lock_text` (a `Cargo.lock`) to the vendored copy, mirroring what
/// `cargo vendor` emits. Without these the offline planner has only the
/// crates.io redirect, so cargo falls back to a (sandbox-forbidden) network
/// fetch for any git dependency.
fn git_source_overrides(lock_text: &str) -> String {
    use std::collections::BTreeSet;
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for line in lock_text.lines() {
        let Some(rest) = line.trim().strip_prefix("source = \"git+") else {
            continue;
        };
        let Some(src) = rest.strip_suffix('"') else {
            continue;
        };
        // The replacement key is the source id without the resolved `#<commit>`.
        let no_frag = src.split('#').next().unwrap_or(src);
        let key = format!("git+{no_frag}");
        if !seen.insert(key.clone()) {
            continue;
        }
        let (url, query) = match no_frag.split_once('?') {
            Some((u, q)) => (u, Some(q)),
            None => (no_frag, None),
        };
        out.push_str(&format!("\n[source.\"{key}\"]\ngit = \"{url}\"\n"));
        // Carry a `?rev=` / `?branch=` / `?tag=` ref over verbatim.
        if let Some(q) = query {
            for kv in q.split('&') {
                if let Some((k, v)) = kv.split_once('=')
                    && matches!(k, "rev" | "branch" | "tag")
                {
                    out.push_str(&format!("{k} = \"{v}\"\n"));
                }
            }
        }
        out.push_str("replace-with = \"vendored-sources\"\n");
    }
    out
}

/// Bootstrap-only unit-graph extraction.
///
/// Loads the workspace via cargo-as-library and extracts the `Vec<NixUnit>`
/// plus target/host `cfg` env tables. No closure queries, no derivation
/// registration, no `nix-store --realise`. Used both as the cache-miss
/// fallback inside [`run_plan_nix`] and as the body of the
/// `cargo-schnee compute-graph` subcommand that pre-computes a graph for
/// `nix/buildPackage.nix` to feed back via `CARGO_SCHNEE_UNIT_GRAPH`.
///
/// Side effects: sets `CARGO_HOME` to a tempdir, briefly changes the
/// process CWD to `src` for `create_bcx`, restores it on exit. Both are
/// existing behaviours preserved verbatim from the previous inline code.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub fn fresh_unit_graph(
    src: &Path,
    vendor_dir: &Path,
    profile_name: &str,
    target: &TargetConfig,
    user_intent: UserIntent,
    packages: &[String],
    exclude: &[String],
    features: &[String],
    no_default_features: bool,
    targets: &TargetSelection,
    // Declared feature-resolution scope. When present it — not the `-p`
    // list — is what cargo resolves over, so every invocation naming the
    // same scope gets the same graph; `packages` then only picks roots
    // out of it (see `narrow_to_requested_roots`).
    resolution: Option<&ResolutionScope>,
) -> Result<(Vec<NixUnit>, Vec<(String, String)>, Vec<(String, String)>)> {
    let manifest_path = src.join("Cargo.toml");
    if !manifest_path.exists() {
        anyhow::bail!("No Cargo.toml found at {}", manifest_path.display());
    }

    // Write cargo config for vendored sources (unique temp dirs for concurrent safety)
    let cargo_home_tmp = tempfile::Builder::new()
        .prefix("cargo-schnee-home-")
        .tempdir()?;
    let cargo_home = cargo_home_tmp.path().to_path_buf();
    let mut cargo_config = format!(
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"{}\"\n",
        vendor_dir.display()
    );
    // crates.io is redirected above; git dependencies each need their own
    // `[source."git+…"]` redirect, derived from the lockfile, or cargo tries to
    // fetch them from the network.
    if let Ok(lock_text) = std::fs::read_to_string(src.join("Cargo.lock")) {
        cargo_config.push_str(&git_source_overrides(&lock_text));
    }
    std::fs::write(cargo_home.join("config.toml"), cargo_config)?;
    unsafe { std::env::set_var("CARGO_HOME", &cargo_home) };

    // Change CWD to the nix store source so cargo's config discovery
    // (which walks up from CWD) doesn't find .cargo/config.toml files
    // left by build tools (e.g. cargoSetupPostUnpackHook in /build/).
    let old_cwd = std::env::current_dir().ok();
    std::env::set_current_dir(src).context("Failed to cd to source dir for create_bcx")?;

    let target_tmp = tempfile::Builder::new()
        .prefix("cargo-schnee-target-")
        .tempdir()?;
    let target_dir = target_tmp.path().to_path_buf();

    let mut gctx = GlobalContext::default()?;
    gctx.configure(
        0,
        false,
        None,
        // frozen: false — when building a workspace subset (e.g. -p foo), the
        // Cargo.lock may contain entries for sibling crates that aren't part of
        // this resolve.  frozen=true would reject the lock as "out of date".
        // This is safe because: (1) the Nix sandbox prevents network access so
        // no new crates can be fetched, and (2) deps are pre-vendored so the
        // resolve is fully offline regardless.
        false,
        true,
        true,
        &Some(target_dir.to_string_lossy().to_string().into()),
        &[],
        &[],
    )?;

    let ws = Workspace::new(&manifest_path, &gctx)?;
    let mut options = CompileOptions::new(&gctx, user_intent)?;
    options.build_config.requested_profile =
        cargo::util::interning::InternedString::new(profile_name);
    // Set cross-compilation target if specified
    if target.is_cross() {
        options.build_config.requested_kinds = vec![cargo::core::compiler::CompileKind::Target(
            cargo::core::compiler::CompileTarget::new(&target.target_triple)?,
        )];
    }
    // Package selection.  With a declared scope the selection comes from
    // the manifest and is identical for every invocation naming that
    // scope, which is what lets their unit derivations be shared; -p and
    // --exclude are applied afterwards, to the roots only.  Without one,
    // -p/--package narrows the build to specific crates and --exclude
    // removes crates from the default workspace set.
    if let Some(scope) = resolution {
        tracing::info!(
            scope = %scope.manifest_key(),
            "Resolving features over declared scope",
        );
        options.spec = match &scope.spec {
            ResolutionSpec::Workspace => ops::Packages::All(Vec::new()),
            ResolutionSpec::Packages(p) => ops::Packages::Packages(p.clone()),
            ResolutionSpec::Exclude(e) => ops::Packages::OptOut(e.clone()),
        };
    } else if !packages.is_empty() {
        options.spec = ops::Packages::Packages(packages.to_vec());
    } else if !exclude.is_empty() {
        options.spec = ops::Packages::OptOut(exclude.to_vec());
    } else if ws.is_virtual() {
        options.spec = ops::Packages::All(Vec::new());
    }

    // Feature flags
    if !features.is_empty() || no_default_features {
        options.cli_features = cargo::core::resolver::CliFeatures::from_command_line(
            features,
            false, // all_features
            !no_default_features,
        )?;
    }

    options.filter = targets.compile_filter();

    // Extract unit graph and target cfg — NO compilation happens here
    let interner = UnitInterner::new();
    let bcx = ops::create_bcx(&ws, &options, &interner, None)?;
    let units = extract_units_from_bcx(&bcx, &bcx.roots, src, vendor_dir, user_intent)?;
    let bcx_cfg_envs = extract_cfg_envs(bcx.target_data.cfg(bcx.build_config.requested_kinds[0]));
    let bcx_host_cfg_envs = if target.is_cross() {
        extract_cfg_envs(
            bcx.target_data
                .cfg(cargo::core::compiler::CompileKind::Host),
        )
    } else {
        bcx_cfg_envs.clone()
    };
    drop(bcx);
    info!("Extracted {} units from unit graph", units.len());

    // Restore CWD
    if let Some(cwd) = old_cwd {
        let _ = std::env::set_current_dir(cwd);
    }

    Ok((units, bcx_cfg_envs, bcx_host_cfg_envs))
}

/// Assign each unit its source store path. Every unit of a vendored crate
/// gets the crate's own store path behind the vendor symlink farm. Every
/// unit of a local crate gets a slice of `tree`, the project source rooted
/// at `src_str`, which `add` puts in the store under the given name, so an
/// edit in one package moves only that package's units. `add` is injected
/// so the slicing is testable without a daemon.
///
/// A member below the root gets its directory. A package at the project
/// root gets the root minus the directories of the workspace members and
/// of the other local packages. A build-script run also gets the files
/// that its package's `[package.metadata.schnee] extra-includes` names,
/// such as `../spec/**`, and the files of the workspace-level
/// `extra-includes` that lie outside every package directory, in a tree
/// shaped like the workspace, so relative reads from its directory
/// resolve. Nothing else of the workspace is in the sandbox of a
/// build-script run.
fn assign_per_crate_src_stores(
    units: &mut [NixUnit],
    src_str: &str,
    tree: &SourceTree,
    vendor_str: &str,
    mut add: impl FnMut(&str, &SourceTree) -> Result<String>,
) -> Result<Vec<String>> {
    let mut unit_src_store: Vec<String> = vec![src_str.to_string(); units.len()];
    let mut per_crate: HashMap<String, String> = HashMap::new();
    let root_manifest = manifest_text(tree, "");
    let other_packages = local_package_dirs(units, src_str, tree, &root_manifest);
    // Files of the workspace-level extra includes that no package directory
    // holds, such as a shared spec outside the project. Every local unit
    // sees them, as it would in the whole tree.
    let workspace_patterns = util::workspace_extra_includes(&root_manifest);
    let shared_inputs: HashSet<PathBuf> = extra_include_files(tree, "", &workspace_patterns)?
        .into_iter()
        .filter(|f| !other_packages.iter().any(|d| f.starts_with(d)))
        .collect();
    let store_dir = store_paths::store_dir();
    let vendor_store = std::fs::canonicalize(vendor_str).ok().and_then(|p| {
        store_paths::store_path_of(&p.to_string_lossy(), &store_dir).map(String::from)
    });
    for i in 0..units.len() {
        let is_local = units[i].is_local;
        let root = if is_local { src_str } else { vendor_str };
        if root.is_empty() {
            continue;
        }
        let Some(crate_rel) = units[i]
            .manifest_dir
            .strip_prefix(root)
            .filter(|s| s.is_empty() || s.starts_with('/'))
            .map(|s| s.trim_start_matches('/').to_string())
        else {
            continue;
        };
        if !is_local {
            if crate_rel.is_empty() {
                continue;
            }
            // A vendored crate is already a content-addressed store path
            // behind the vendor symlink farm, so the slice is the symlink's
            // target. Re-adding would capture the symlink itself, whose
            // target is not mounted in the compile sandbox. A git crate's
            // target is its directory inside a checkout of its repository,
            // and the unit's source is the whole checkout, so a build script
            // still reaches files elsewhere in the repository. `cargo vendor`
            // output holds every crate in the vendor directory's own store
            // path, which is no checkout and stays sliced to the crate.
            let full = format!("{root}/{crate_rel}");
            let key = format!("{root}\u{0}{crate_rel}");
            let target = match per_crate.get(&key) {
                Some(p) => p.clone(),
                None => {
                    let p = std::fs::canonicalize(&full)
                        .with_context(|| format!("resolving vendored crate at {full}"))?
                        .to_string_lossy()
                        .to_string();
                    per_crate.insert(key, p.clone());
                    p
                }
            };
            let store = match store_paths::store_path_of(&target, &store_dir) {
                Some(checkout) if Some(checkout) != vendor_store.as_deref() => checkout.to_string(),
                _ => target.clone(),
            };
            rebase_unit(&mut units[i], &full, &target);
            unit_src_store[i] = store;
            continue;
        }
        if !tree.contains(Path::new(&crate_rel)) {
            continue;
        }

        // Every unit of the package sees its extra includes, because the
        // package's code may read them through `include_str!` or a proc
        // macro as well as its build script.
        let extras = {
            let manifest = manifest_text(tree, &crate_rel);
            let mut files =
                extra_include_files(tree, &crate_rel, &util::package_extra_includes(&manifest))?;
            if !crate_rel.is_empty() {
                files.extend(shared_inputs.iter().cloned());
            }
            files
        };
        // A tree shaped like the workspace: the package's own files at their
        // place in the project, plus the extra includes, so the package's
        // `CARGO_MANIFEST_DIR` ends as it does under Cargo.
        let key = format!("{root}\u{0}{crate_rel}\u{0}{}", !extras.is_empty());
        let store = match per_crate.get(&key) {
            Some(p) => p.clone(),
            None => {
                let files = workspace_slice_files(tree, &crate_rel, &other_packages, &extras);
                let name = units[i]
                    .cargo_envs
                    .iter()
                    .find(|(k, _)| k == "CARGO_PKG_NAME")
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("source");
                // A package's empty directories stay, as in its checkout.
                let slice = tree.select_with_dirs_under(&files, Path::new(&crate_rel), |d| {
                    crate_rel.is_empty() && other_packages.iter().any(|p| d.starts_with(p))
                });
                let p = add(name, &slice)?;
                per_crate.insert(key, p.clone());
                p
            }
        };
        rebase_unit(&mut units[i], root, &store);
        unit_src_store[i] = store;
    }
    Ok(unit_src_store)
}

/// The text of the manifest of the package at `crate_rel` in `tree`, or an
/// empty string when the tree holds none.
fn manifest_text(tree: &SourceTree, crate_rel: &str) -> String {
    tree.read(&Path::new(crate_rel).join("Cargo.toml"))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Move `unit`'s source paths from below `from` onto `to`.
fn rebase_unit(unit: &mut NixUnit, from: &str, to: &str) {
    if let Some(rest) = unit.source_file.strip_prefix(from) {
        unit.source_file = format!("{to}{rest}");
    }
    if let Some(rest) = unit.manifest_dir.strip_prefix(from) {
        unit.manifest_dir = format!("{to}{rest}");
    }
}

/// Directories, relative to the project root, of every package in the
/// workspace other than one at the root: the workspace members that
/// `root_manifest` declares, and every local package the plan names.
fn local_package_dirs(
    units: &[NixUnit],
    src: &str,
    tree: &SourceTree,
    root_manifest: &str,
) -> HashSet<PathBuf> {
    let members = util::workspace_member_patterns(root_manifest)
        .into_iter()
        .filter_map(|p| glob::Pattern::new(&format!("{p}/Cargo.toml")).ok())
        .flat_map(|pattern| {
            tree.files()
                .filter(|f| pattern.matches_path_with(f, literal_separator()))
                .filter_map(|f| f.parent().map(Path::to_path_buf))
                .collect::<Vec<_>>()
        });
    let root = Path::new(src);
    let planned = units.iter().filter(|u| u.is_local).filter_map(|u| {
        Path::new(&u.manifest_dir)
            .strip_prefix(root)
            .ok()
            .map(Path::to_path_buf)
    });
    members
        .chain(planned)
        .filter(|d| !d.as_os_str().is_empty())
        .collect()
}

fn literal_separator() -> glob::MatchOptions {
    glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    }
}

/// Files, relative to the project root, of the workspace-shaped slice of the
/// package at `crate_rel`: every file of `tree` below the package directory,
/// without the directories in `other_packages` when the package is the
/// root, plus `extra_files`.
fn workspace_slice_files(
    tree: &SourceTree,
    crate_rel: &str,
    other_packages: &HashSet<PathBuf>,
    extra_files: &HashSet<PathBuf>,
) -> HashSet<PathBuf> {
    let dir = Path::new(crate_rel);
    let root = crate_rel.is_empty();
    tree.files()
        .filter(|f| f.starts_with(dir))
        .filter(|f| !root || !other_packages.iter().any(|d| f.starts_with(d)))
        .map(Path::to_path_buf)
        .chain(extra_files.iter().cloned())
        .collect()
}

/// Files of `tree` that match `patterns`, globs relative to the package at
/// `crate_rel`.
fn extra_include_files(
    tree: &SourceTree,
    crate_rel: &str,
    patterns: &[String],
) -> Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    for pattern in patterns {
        let relative = util::project_relative_pattern(crate_rel, pattern);
        let matcher = glob::Pattern::new(&relative)
            .with_context(|| format!("invalid extra-includes pattern '{pattern}'"))?;
        files.extend(
            tree.files()
                .filter(|f| matcher.matches_path_with(f, literal_separator()))
                .map(Path::to_path_buf),
        );
    }
    Ok(files)
}

#[cfg(test)]
mod slice_tests {
    use super::*;
    use std::path::Path;

    fn unit(is_local: bool, kind: UnitKind, crate_rel: &str, root: &str) -> NixUnit {
        NixUnit {
            key: "k".to_string(),
            drv_name: format!("{crate_rel}-drv"),
            kind,
            source_file: format!("{root}/{crate_rel}/src/lib.rs"),
            crate_name: crate_rel.replace('-', "_"),
            crate_types: vec!["lib".to_string()],
            edition: "2021".to_string(),
            features: vec![],
            dep_extern: vec![],
            all_dep_keys: vec![],
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: format!("{root}/{crate_rel}"),
            original_manifest_dir: String::new(),
            cargo_envs: vec![],
            extra_filename: String::new(),
            needs_linker: false,
            passes_link_libs: true,
            is_local,
            links: None,
            links_dep_keys: vec![],
            is_root: false,
            target_name: String::new(),
            target_kind: String::new(),
            for_host: false,
            compile_test: false,
            bin_exes: Vec::new(),
            profile: Default::default(),
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        }
    }

    /// The real content-addressed add, minus the store insertion: NAR-hash
    /// the slice. Used so the test exercises actual addressing.
    fn ca_add(name: &str, slice: &SourceTree) -> Result<String> {
        Ok(crate::nar::compute_nar_store_path(
            &format!("{name}-src"),
            &slice.nar()?,
        ))
    }

    /// Slice `units` of the project at `src`, read from disk.
    fn slice(units: &mut [NixUnit], src: &str, vendor: &str) -> Vec<String> {
        let tree = SourceTree::from_dir_excluding(Path::new(src), &[]).unwrap();
        assign_per_crate_src_stores(units, src, &tree, vendor, ca_add).unwrap()
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// Model the cargo-vendor-dir symlink farm: `{vendor}/{name}` is a symlink
    /// to a content-addressed store-like directory `{store}/{hash}-{name}`, so
    /// canonicalize resolves to the per-crate target and a content change moves
    /// the target the way a real CA store path moves.
    fn vendor_symlink(vendor: &str, store: &str, name: &str, body: &str) {
        let target = Path::new(store)
            .join(format!("{:x}-{name}", md5_like(body)))
            .join(name);
        write(
            &target.join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\n"),
        );
        write(&target.join("src/lib.rs"), body);
        let link = Path::new(vendor).join(name);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
    }

    /// Tiny content discriminator for the test's fake CA store names.
    fn md5_like(s: &str) -> u64 {
        let mut h = 1469598103934665603u64;
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(1099511628211);
        }
        h
    }

    /// A unit of the package at the project root `root`.
    fn root_unit(kind: UnitKind, root: &str) -> NixUnit {
        let mut u = unit(true, kind, "", root);
        u.manifest_dir = root.to_string();
        u.source_file = format!("{root}/src/main.rs");
        u.cargo_envs = vec![("CARGO_PKG_NAME".into(), "app".into())];
        u
    }

    /// A workspace with a root package `app`, members `crate-a` and
    /// `crate-b`, and a `spec` directory that `crate-b`'s build script reads
    /// through its package-level `extra-includes`. Also vendors `serde` and
    /// `once_cell`.
    fn workspace(tmp: &Path) -> (String, String, String) {
        let src = tmp.join("src").to_string_lossy().to_string();
        let vendor = tmp.join("vendor").to_string_lossy().to_string();
        let store = tmp.join("store").to_string_lossy().to_string();
        let s = Path::new(&src);
        write(
            &s.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\n",
        );
        write(&s.join("src/main.rs"), "fn main() {}\n");
        write(&s.join("README.md"), "app\n");
        write(
            &s.join("crate-a/Cargo.toml"),
            "[package]\nname = \"crate-a\"\n",
        );
        write(&s.join("crate-a/src/lib.rs"), "pub fn a() {}\n");
        write(
            &s.join("crate-b/Cargo.toml"),
            "[package]\nname = \"crate-b\"\n\n\
             [package.metadata.schnee]\nextra-includes = [\"../spec/**\"]\n",
        );
        write(&s.join("crate-b/src/lib.rs"), "pub fn b() {}\n");
        write(&s.join("crate-b/build.rs"), "fn main() {}\n");
        write(&s.join("spec/api.json"), "{}\n");
        vendor_symlink(&vendor, &store, "serde", "pub fn s() {}\n");
        vendor_symlink(&vendor, &store, "once_cell", "pub fn o() {}\n");
        (src, vendor, store)
    }

    fn units(src: &str, vendor: &str) -> Vec<NixUnit> {
        let mut b_run = unit(true, UnitKind::BuildScriptRun, "crate-b", src);
        b_run.cargo_envs = vec![("CARGO_PKG_NAME".into(), "crate-b".into())];
        vec![
            unit(true, UnitKind::Compile, "crate-a", src),
            unit(true, UnitKind::Compile, "crate-b", src),
            unit(true, UnitKind::BuildScriptRun, "crate-a", src),
            unit(false, UnitKind::Compile, "serde", vendor),
            unit(false, UnitKind::BuildScriptRun, "once_cell", vendor),
            b_run,
            root_unit(UnitKind::Compile, src),
            root_unit(UnitKind::BuildScriptRun, src),
        ]
    }

    /// Compiler diagnostics name a unit's source inside its slice. Every
    /// local slice, the root package's included, maps back to the checkout.
    #[test]
    fn diagnostics_of_every_local_slice_map_to_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vendor, _) = workspace(tmp.path());
        let mut us = units(&src, &vendor);
        slice(&mut us, &src, &vendor);
        let remaps = diagnostic_path_remaps(&us, &src, Path::new("/home/me/app"));
        let remap = |p: &str| {
            remaps
                .iter()
                .fold(p.to_string(), |acc, (from, to)| acc.replace(from, to))
        };
        assert_eq!(remap(&us[0].source_file), "/home/me/app/crate-a/src/lib.rs");
        assert_eq!(remap(&us[6].source_file), "/home/me/app/src/main.rs");
        assert_eq!(
            remap(&format!("{}/build.rs", us[5].manifest_dir)),
            "/home/me/app/crate-b/build.rs"
        );
    }

    #[test]
    fn every_local_unit_gets_a_package_slice() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vendor, store) = workspace(tmp.path());
        let mut us = units(&src, &vendor);
        let s = slice(&mut us, &src, &vendor);

        assert!(s.iter().all(|p| *p != src), "no unit keeps the whole tree");
        assert_eq!(
            us[0].manifest_dir,
            format!("{}/crate-a", s[0]),
            "a package sits at its place in the workspace"
        );
        assert!(us[0].source_file.starts_with(&s[0]));
        assert_eq!(
            s[2], s[0],
            "a build-script run without extras shares its package slice"
        );
        assert!(s[3].starts_with(&store) && s[4].starts_with(&store));
        assert_eq!(
            us[5].manifest_dir,
            format!("{}/crate-b", s[5]),
            "a build-script run with extras sits at its place in a workspace-shaped slice"
        );
        assert_eq!(us[6].manifest_dir, s[6]);
        assert_eq!(s[7], s[6], "the root package's units share one slice");
    }

    #[test]
    fn a_member_edit_leaves_other_packages_slices_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vendor, store) = workspace(tmp.path());
        let before = slice(&mut units(&src, &vendor), &src, &vendor);

        write(
            &Path::new(&src).join("crate-a/src/lib.rs"),
            "pub fn a() { let _ = 1; }\n",
        );
        vendor_symlink(&vendor, &store, "once_cell", "pub fn o() { let _ = 1; }\n");
        let after = slice(&mut units(&src, &vendor), &src, &vendor);

        assert_ne!(after[0], before[0], "crate-a's own slice moves");
        assert_ne!(after[2], before[2], "crate-a's build-script run moves");
        assert_eq!(after[1], before[1], "crate-b's compile slice stays");
        assert_eq!(after[5], before[5], "crate-b's build-script run stays");
        assert_eq!(after[6], before[6], "the root package's slice stays");
        assert_eq!(after[3], before[3], "serde stays when once_cell is bumped");
        assert_ne!(after[4], before[4], "once_cell moves");
    }

    #[test]
    fn extra_includes_reach_every_unit_of_their_package() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vendor, _) = workspace(tmp.path());
        let before = slice(&mut units(&src, &vendor), &src, &vendor);

        write(&Path::new(&src).join("spec/api.json"), "{\"v\": 2}\n");
        let after = slice(&mut units(&src, &vendor), &src, &vendor);

        assert_ne!(
            after[5], before[5],
            "crate-b's build-script run sees the spec"
        );
        assert_ne!(after[1], before[1], "and so does crate-b's compile unit");
        assert_ne!(
            after[6], before[6],
            "the root package owns spec, because no member directory holds it"
        );
        assert_eq!(after[0], before[0], "crate-a's slice does not move");
    }

    #[test]
    fn workspace_level_includes_outside_packages_reach_every_local_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, vendor, _) = workspace(tmp.path());
        let s = Path::new(&src);
        write(
            &s.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\n\n\
             [workspace.metadata.schnee]\n\
             extra-includes = [\"../shared/**\", \"crate-b/gen/**\"]\n",
        );
        write(&s.join(".parent/shared/data.txt"), "1\n");
        write(&s.join("crate-b/gen/out.rs"), "\n");
        let run = || {
            let mut us = units(&src, &vendor);
            let stores = slice(&mut us, &src, &vendor);
            (stores, us)
        };
        let (before, us) = run();
        assert_eq!(
            us[2].manifest_dir,
            format!("{}/crate-a", before[2]),
            "crate-a's build-script run gets a workspace-shaped slice"
        );

        write(&s.join(".parent/shared/data.txt"), "2\n");
        let (after, _) = run();
        assert_ne!(
            after[2], before[2],
            "the shared input reaches crate-a's run"
        );
        assert_ne!(after[0], before[0], "and crate-a's compile unit");

        write(&s.join("crate-b/gen/out.rs"), "// changed\n");
        let (last, _) = run();
        assert_eq!(
            last[2], after[2],
            "a workspace-level include inside crate-b stays crate-b's input"
        );
    }

    #[test]
    fn the_root_slice_leaves_out_member_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, _, _) = workspace(tmp.path());
        let tree = SourceTree::from_dir_excluding(Path::new(&src), &[]).unwrap();
        let others = local_package_dirs(&[], &src, &tree, &manifest_text(&tree, ""));
        let files = workspace_slice_files(&tree, "", &others, &HashSet::new());
        let mut files: Vec<_> = files.into_iter().collect();
        files.sort();
        assert_eq!(
            files,
            ["Cargo.toml", "README.md", "spec/api.json", "src/main.rs"]
                .map(PathBuf::from)
                .to_vec()
        );
    }
}

#[cfg(test)]
mod unit_setup_tests {
    use super::*;

    fn unit(pkg: &str, target: &str, kind: UnitKind, is_local: bool) -> NixUnit {
        NixUnit {
            key: format!("{pkg}-{target}-{kind:?}"),
            drv_name: format!("{pkg}-{target}"),
            kind,
            source_file: String::new(),
            crate_name: target.replace('-', "_"),
            crate_types: vec!["lib".to_string()],
            edition: "2021".to_string(),
            features: vec![],
            dep_extern: vec![],
            all_dep_keys: vec![],
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: String::new(),
            original_manifest_dir: String::new(),
            cargo_envs: vec![("CARGO_PKG_NAME".into(), pkg.into())],
            extra_filename: String::new(),
            needs_linker: false,
            passes_link_libs: true,
            is_local,
            links: None,
            links_dep_keys: vec![],
            is_root: false,
            target_name: String::new(),
            target_kind: String::new(),
            for_host: false,
            compile_test: false,
            bin_exes: Vec::new(),
            profile: Default::default(),
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        }
    }

    fn rule(package: &str, kinds: &str, targets: &str, script: &str) -> UnitSetupRule {
        // Build via the JSON path so the tests exercise the same
        // deserialisation `CARGO_SCHNEE_UNIT_SETUP` goes through.
        let mut json = format!(r#"{{"package": "{package}", "script": "{script}""#);
        if !kinds.is_empty() {
            json.push_str(&format!(r#", "kinds": {kinds}"#));
        }
        if !targets.is_empty() {
            json.push_str(&format!(r#", "targets": {targets}"#));
        }
        json.push('}');
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn default_kinds_cover_macro_expansion_kinds_only() {
        // The default kind set covers compile, check, test-compile and
        // doc — but neither build-script kind.
        let rules = [rule("my-backend", "", "", "/nix/store/s")];
        for kind in [
            UnitKind::Compile,
            UnitKind::Check,
            UnitKind::TestCompile,
            UnitKind::Doc,
        ] {
            let u = unit("my-backend", "my-backend", kind, true);
            assert_eq!(unit_setup_scripts(&u, &rules), ["/nix/store/s"]);
        }
        for kind in [UnitKind::BuildScriptCompile, UnitKind::BuildScriptRun] {
            let u = unit("my-backend", "build-script-build", kind, true);
            assert!(unit_setup_scripts(&u, &rules).is_empty());
        }
    }

    #[test]
    fn kind_filter_leaves_other_kinds_untouched() {
        // kinds = ["check"]: the same package's doc and build-script
        // units get no scripts.
        let rules = [rule("pkg", r#"["check"]"#, "", "/nix/store/s")];
        let hit = unit("pkg", "pkg", UnitKind::Check, true);
        assert_eq!(unit_setup_scripts(&hit, &rules), ["/nix/store/s"]);
        for kind in [
            UnitKind::Compile,
            UnitKind::Doc,
            UnitKind::TestCompile,
            UnitKind::BuildScriptCompile,
            UnitKind::BuildScriptRun,
        ] {
            let miss = unit("pkg", "pkg", kind, true);
            assert!(unit_setup_scripts(&miss, &rules).is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn build_script_kinds_matchable_when_named_explicitly() {
        let rules = [rule(
            "pkg",
            r#"["build-script-compile", "build-script-run"]"#,
            "",
            "/nix/store/s",
        )];
        for kind in [UnitKind::BuildScriptCompile, UnitKind::BuildScriptRun] {
            let u = unit("pkg", "build-script-build", kind, true);
            assert_eq!(unit_setup_scripts(&u, &rules), ["/nix/store/s"]);
        }
    }

    #[test]
    fn target_filter_matches_named_targets_only() {
        // A package with a lib target and a bin target: restricting to
        // the lib leaves the bin unit without scripts.  Target names
        // compare with `-` collapsed to `_` because `crate_name` derives
        // from `unit.target.name()` that way.
        let rules = [rule(
            "my-backend",
            r#"["check"]"#,
            r#"["my-backend"]"#,
            "/nix/store/s",
        )];
        let lib = unit("my-backend", "my-backend", UnitKind::Check, true);
        let bin = unit("my-backend", "my-ctl", UnitKind::Check, true);
        assert_eq!(unit_setup_scripts(&lib, &rules), ["/nix/store/s"]);
        assert!(unit_setup_scripts(&bin, &rules).is_empty());
    }

    #[test]
    fn package_filter_matches_vendored_packages() {
        // A rule naming a vendored package injects into that package's
        // units and no others — forking its unit caches is the intended
        // meaning.
        let rules = [rule("serde", "", "", "/nix/store/s")];
        let vendored = unit("serde", "serde", UnitKind::Compile, false);
        let sibling = unit("serde_json", "serde_json", UnitKind::Compile, false);
        let local = unit("my-backend", "my-backend", UnitKind::Compile, true);
        assert_eq!(unit_setup_scripts(&vendored, &rules), ["/nix/store/s"]);
        assert!(unit_setup_scripts(&sibling, &rules).is_empty());
        assert!(unit_setup_scripts(&local, &rules).is_empty());
    }

    #[test]
    fn star_matches_every_package() {
        let rules = [rule("*", "", "", "/nix/store/s")];
        let vendored = unit("serde", "serde", UnitKind::Compile, false);
        let local = unit("my-backend", "my-backend", UnitKind::Compile, true);
        assert_eq!(unit_setup_scripts(&vendored, &rules), ["/nix/store/s"]);
        assert_eq!(unit_setup_scripts(&local, &rules), ["/nix/store/s"]);
    }

    #[test]
    fn matching_rules_contribute_in_list_order() {
        let rules = [
            rule("*", "", "", "/nix/store/first"),
            rule("pkg", "", "", "/nix/store/second"),
        ];
        let u = unit("pkg", "pkg", UnitKind::Check, true);
        assert_eq!(
            unit_setup_scripts(&u, &rules),
            ["/nix/store/first", "/nix/store/second"]
        );
    }

    #[test]
    fn empty_rule_list_matches_nothing() {
        let u = unit("pkg", "pkg", UnitKind::Check, true);
        assert!(unit_setup_scripts(&u, &[]).is_empty());
    }

    #[test]
    fn unmatched_rules_reported_by_index() {
        // A typo'd package name and a kind absent from the plan are both
        // flagged; the rule that matches is not.
        let rules = [
            rule("my-bakend", "", "", "/nix/store/typo"),
            rule("my-backend", "", "", "/nix/store/hit"),
            rule(
                "my-backend",
                r#"["test-compile"]"#,
                "",
                "/nix/store/wrong-kind",
            ),
        ];
        let units = [unit("my-backend", "my-backend", UnitKind::Check, true)];
        assert_eq!(unmatched_unit_setup_rules(&units, &rules), [0, 2]);
    }

    #[test]
    fn all_matching_rules_report_nothing() {
        let rules = [rule("*", "", "", "/nix/store/s")];
        let units = [unit("pkg", "pkg", UnitKind::Compile, true)];
        assert!(unmatched_unit_setup_rules(&units, &rules).is_empty());
    }

    #[test]
    fn unknown_kind_is_rejected_at_parse_time() {
        let err = serde_json::from_str::<Vec<UnitSetupRule>>(
            r#"[{"package": "p", "script": "/nix/store/s", "kinds": ["chekc"]}]"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown unit kind"));
    }

    #[test]
    fn unknown_rule_field_is_rejected_at_parse_time() {
        assert!(
            serde_json::from_str::<Vec<UnitSetupRule>>(
                r#"[{"package": "p", "script": "/nix/store/s", "target": ["oops"]}]"#,
            )
            .is_err()
        );
    }
}

/// What `run_plan_nix` returns: the root derivations as drv path, target name
/// and kind, every planned unit, and the target's and the host's cfg
/// environment variables.
pub type PlanOutput = (
    Vec<(String, String, UnitKind)>,
    Vec<NixUnit>,
    Vec<(String, String)>,
    Vec<(String, String)>,
);

/// A `GlobalContext` that reads Cargo's configuration as the planner does:
/// from `project_dir` upwards, with an empty Cargo home at `home`, and with
/// `env` as its environment.
fn planner_gctx(project_dir: &Path, home: &Path, env: HashMap<String, String>) -> GlobalContext {
    let mut gctx = GlobalContext::new(
        cargo::core::Shell::new(),
        project_dir.to_path_buf(),
        home.to_path_buf(),
    );
    gctx.set_env(env);
    gctx
}

/// One entry of the `[env]` table in `.cargo/config.toml`, as Cargo
/// resolved it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigEnvValue {
    /// A value used as written.
    Literal(String),
    /// A path relative to the project's root.
    Source(String),
}

/// The `[env]` table of the Cargo configuration in `project_dir`, resolved
/// as Cargo resolves it, sorted by name. A value inside `project_dir`, such
/// as a `relative = true` one, becomes a path relative to it.
fn config_env(
    project_dir: &Path,
    env: HashMap<String, String>,
) -> Result<Vec<(String, ConfigEnvValue)>> {
    let home = tempfile::tempdir()?;
    let gctx = planner_gctx(project_dir, home.path(), env);
    let mut entries: Vec<(String, ConfigEnvValue)> = gctx
        .env_config()?
        .iter()
        .map(|(name, value)| {
            let value = value.to_string_lossy();
            let inside = Path::new(value.as_ref())
                .strip_prefix(project_dir)
                .ok()
                .map(|rel| rel.to_string_lossy().into_owned());
            let value = match inside {
                Some(rel) => ConfigEnvValue::Source(rel),
                None => ConfigEnvValue::Literal(value.into_owned()),
            };
            (name.clone(), value)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// The linker that `[target.<triple>]` of the Cargo configuration in
/// `project_dir`, or `CARGO_TARGET_<TRIPLE>_LINKER` in `env`, sets for
/// `triple`, as Cargo resolves it: a bare name stays bare, and a path is
/// relative to the directory that holds `.cargo`.
fn config_linker(
    project_dir: &Path,
    env: HashMap<String, String>,
    triple: &str,
) -> Result<Option<PathBuf>> {
    let home = tempfile::tempdir()?;
    let gctx = planner_gctx(project_dir, home.path(), env);
    Ok(gctx
        .target_cfg_triple(triple)?
        .linker
        .map(|linker| linker.val.resolve_program(&gctx)))
}

/// `linker` as a path a unit's sandbox can run. Cargo leaves a bare name to
/// the `PATH` rustc inherits, which here is the planner's.
fn linker_on_path(linker: &Path) -> Result<String> {
    let bare = linker.components().count() == 1;
    let path = if bare {
        which_command_no_deref(&linker.to_string_lossy()).with_context(|| {
            format!(
                "the linker `{}` that Cargo's configuration sets is not on PATH",
                linker.display()
            )
        })?
    } else {
        linker.to_path_buf()
    };
    Ok(path.to_string_lossy().into_owned())
}

// Each parameter is one independent setting of the build pipeline, and
// sibling branches add parameters here, so a parameter struct is left for
// once those merge. `run_build_pipeline` carries the same allow.
#[allow(clippy::too_many_arguments)]
pub fn run_plan_nix(
    project: &ProjectSource,
    vendor_dir: &Path,
    verify_drv_paths: bool,
    closure_cache: &mut HashMap<String, Vec<String>>,
    cached_units: Option<(String, Vec<NixUnit>)>,
    cached_cfg_envs: Option<Vec<(String, String)>>,
    cached_host_cfg_envs: Option<Vec<(String, String)>>,
    profile_name: &str,
    target: &TargetConfig,
    user_intent: UserIntent,
    packages: &[String],
    exclude: &[String],
    features: &[String],
    no_default_features: bool,
    passthru_envs: &[(String, String)],
    project_dir: Option<&Path>,
    document_private_items: bool,
    // Run clippy-driver instead of rustc on local (workspace) compile units.
    // Dependency units are unchanged so per-unit derivations stay shared with
    // regular check / build runs.
    clippy: bool,
    // Lint args forwarded to clippy-driver on every local clippy unit.
    // Empty when `clippy` is false or when the caller did not pass any
    // post-`--` driver flags.
    clippy_lint_args: &[String],
    // `--remap-path-prefix` rules forwarded to every compile unit.  Each
    // `(src_relative, replacement)` is resolved against `src_store` inside
    // `build_compile_script`, so callers express remaps in terms of the
    // project-src layout without knowing the content-addressed hash.
    path_prefix_remaps: &[(String, String)],
    // Ordered unit setup rules from `CARGO_SCHNEE_UNIT_SETUP`.  Each
    // matching rule's script is sourced inside the unit's sandbox right
    // before the driver invocation; non-matching units are byte-identical
    // to a run without rules.
    unit_setup: &[UnitSetupRule],
    // The targets of the selected packages to plan, from Cargo's target
    // flags such as `--bin` and `--all-targets`.
    targets: &TargetSelection,
    // Declared feature-resolution scope, already read from the workspace
    // manifest by the caller.  Applies identically to the fresh and the
    // cached path: `is_root` and `target_name` are serialised into the
    // cache entry, so the cached graph is a whole-scope graph that still
    // has to be narrowed to the roots this invocation asked for.
    resolution: Option<&ResolutionScope>,
    // Recorded compile times that decide which libraries are split into
    // a metadata and a link half.  `None` splits nothing.
    pipeline_profile: Option<&pipeline::PipelineProfile>,
) -> Result<PlanOutput> {
    let _root_span = tracing::info_span!("plan_nix").entered();

    let src = Path::new(&project.store_path);
    let root_manifest = project
        .tree
        .read(Path::new("Cargo.toml"))
        .with_context(|| format!("No Cargo.toml found at {}", src.display()))?;

    // Read custom sys-env overrides from [workspace.metadata.schnee.sys-env]
    // or [package.metadata.schnee.sys-env] in the root Cargo.toml.
    let custom_sys_env = read_custom_sys_env(&String::from_utf8_lossy(&root_manifest));
    let pkg_config_packages =
        util::workspace_pkg_config_packages(&String::from_utf8_lossy(&root_manifest));

    let src_str = src.to_string_lossy().to_string();

    let _extract_span = tracing::info_span!(
        "extract_units",
        cached = cached_units.is_some(),
        crate_count = tracing::field::Empty,
    )
    .entered();
    let (mut nix_units, cfg_envs, host_cfg_envs) =
        if let Some((old_src_store, mut units)) = cached_units {
            // Fix up source paths: replace old src_store prefix with current one
            if old_src_store != src_str {
                for unit in &mut units {
                    if unit.source_file.starts_with(&old_src_store) {
                        unit.source_file =
                            format!("{}{}", src_str, &unit.source_file[old_src_store.len()..]);
                    }
                    if unit.manifest_dir.starts_with(&old_src_store) {
                        unit.manifest_dir =
                            format!("{}{}", src_str, &unit.manifest_dir[old_src_store.len()..]);
                    }
                }
            }
            // Clear drv_path from cached units (will be recomputed)
            for unit in &mut units {
                unit.drv_path = None;
            }
            let cfg = cached_cfg_envs.unwrap_or_default();
            let host_cfg = cached_host_cfg_envs.unwrap_or_default();
            info!(
                "Using cached unit graph ({} units, {} cfg envs, src fixup: {})",
                units.len(),
                cfg.len(),
                old_src_store != src_str
            );
            (units, cfg, host_cfg)
        } else {
            // Cargo reads only manifests to plan, so the skeleton serves as
            // well as the whole tree and keeps the tree out of the store.
            let graph_src = project.graph_source()?;
            let (mut units, cfg, host_cfg) = fresh_unit_graph(
                Path::new(&graph_src),
                vendor_dir,
                profile_name,
                target,
                user_intent,
                packages,
                exclude,
                features,
                no_default_features,
                targets,
                resolution,
            )?;
            for unit in &mut units {
                rebase_unit(unit, &graph_src, &src_str);
            }
            (units, cfg, host_cfg)
        };
    // Both branches above yield the whole-scope graph when a scope is
    // declared — the cached one because `is_root` is serialised as it was
    // for the scope, the fresh one because `fresh_unit_graph` hands back
    // every root cargo resolved.  Narrowing therefore has to happen here,
    // on the joined path, or a cache hit and a cache miss would plan
    // different unit sets.
    if let Some(scope) = resolution {
        nix_units = narrow_to_requested_roots(nix_units, packages, exclude, scope)?;
    }
    mark_primary_packages(&mut nix_units);
    if let Some(profile) = pipeline_profile {
        let split = pipeline::split_units(&mut nix_units, profile);
        info!("Pipelined compilation: split {split} libraries");
    }
    tracing::Span::current().record("crate_count", nix_units.len());
    drop(_extract_span);
    tracing::info!(units = nix_units.len(), "extract_units complete");

    // Record every local unit's checkout directory before per-crate slicing
    // rewrites `manifest_dir` onto a crate store, which is the last point at
    // which the project-src prefix still matches.
    if let Some(proj) = project_dir {
        let proj_str = proj.to_string_lossy();
        for unit in &mut nix_units {
            if let Some(suffix) = unit.manifest_dir.strip_prefix(src_str.as_str()) {
                unit.original_manifest_dir = format!("{}{}", proj_str, suffix);
            }
        }
    }

    // Resolve tool paths
    let rustc_path = which_rustc()?;
    let rustc_str = rustc_path.to_string_lossy().to_string();
    let rustdoc_str = if user_intent.is_doc() {
        let rustdoc_path = which_rustdoc()?;
        rustdoc_path.to_string_lossy().to_string()
    } else {
        String::new()
    };
    // For clippy mode, resolve clippy-driver.  It is invoked as a rustc
    // replacement for local (workspace) units; dep units keep using rustc
    // so their per-unit derivations stay byte-identical to regular builds.
    let clippy_str = if clippy {
        let path = which_clippy_driver()?;
        path.to_string_lossy().to_string()
    } else {
        String::new()
    };

    // Query rustc for its sysroot — this works with wrapper scripts (nixpkgs'
    // rustc-wrapper) where the binary's store path differs from the sysroot.
    let rustc_sysroot = {
        let output = std::process::Command::new(&rustc_path)
            .arg("--print")
            .arg("sysroot")
            .output()
            .context("Failed to run rustc --print sysroot")?;
        anyhow::ensure!(
            output.status.success(),
            "rustc --print sysroot failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let sysroot = String::from_utf8(output.stdout)
            .context("rustc sysroot is not UTF-8")?
            .trim()
            .to_string();
        // Resolve symlinks so we get the real nix store path
        PathBuf::from(&sysroot)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&sysroot))
            .to_string_lossy()
            .to_string()
    };
    let rustc_store = rustc_sysroot;
    info!("Sysroot: {}", rustc_store);

    // Find the proc_macro rlib from the HOST sysroot (proc-macros always run on host)
    let host_sysroot_lib = PathBuf::from(&rustc_store)
        .join("lib/rustlib")
        .join(&target.host_triple)
        .join("lib");
    let proc_macro_rlib = find_sysroot_rlib(&host_sysroot_lib, "proc_macro")?;
    info!("proc_macro rlib: {}", proc_macro_rlib);
    // For cross-compilation, verify the target sysroot exists
    if target.is_cross() {
        let target_sysroot_lib = PathBuf::from(&rustc_store)
            .join("lib/rustlib")
            .join(&target.target_triple)
            .join("lib");
        if !target_sysroot_lib.exists() {
            anyhow::bail!(
                "Target sysroot not found at {}. \
                 Ensure your Rust toolchain includes the target: \
                 targets = [\"{}\"]",
                target_sysroot_lib.display(),
                target.target_triple,
            );
        }
    }
    let (bash_path, bash_store) = which_bash()?;
    let mkdir_path = which_command_no_deref("mkdir")?
        .to_string_lossy()
        .to_string();
    let coreutils_store = PathBuf::from(&mkdir_path)
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("Cannot derive store path from mkdir"))?
        .to_string_lossy()
        .to_string();

    let host_cc_path = which_command_no_deref("cc")?;
    let host_cc_bin_dir = host_cc_path
        .parent()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot derive bin dir from cc path: {}",
                host_cc_path.display()
            )
        })?
        .to_string_lossy()
        .to_string();
    let host_cc_store = host_cc_path
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("Cannot derive store path from cc"))?
        .to_string_lossy()
        .to_string();

    // For cross-compilation, resolve a target-specific linker
    let (target_cc_bin_dir, target_cc_store) = if target.is_cross() {
        let cross_cc = find_cross_linker(&target.target_triple)?;
        let bin_dir = cross_cc
            .parent()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot derive bin dir from cross-linker: {}",
                    cross_cc.display()
                )
            })?
            .to_string_lossy()
            .to_string();
        let store = cross_cc
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| anyhow::anyhow!("Cannot derive store path from cross-linker"))?
            .to_string_lossy()
            .to_string();
        (bin_dir, store)
    } else {
        (host_cc_bin_dir.clone(), host_cc_store.clone())
    };

    // For MSVC cross-compilation, resolve Windows SDK paths from XWIN_DIR
    let (win_sdk_lib_dirs, win_sdk_store) = if target.is_msvc() {
        let xwin_dir = std::env::var("XWIN_DIR").map_err(|_| {
            anyhow::anyhow!(
                "XWIN_DIR environment variable not set. \
                 Point it to the pkgs.windows.sdk output \
                 (e.g. XWIN_DIR=${{pkgs.windows.sdk}} in your devShell)."
            )
        })?;
        let xwin_dir = PathBuf::from(&xwin_dir)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&xwin_dir));
        let ms_arch = target.ms_arch().unwrap_or("x64");
        let lib_dirs = vec![
            format!("{}/crt/lib/{}", xwin_dir.display(), ms_arch),
            format!("{}/sdk/lib/um/{}", xwin_dir.display(), ms_arch),
            format!("{}/sdk/lib/ucrt/{}", xwin_dir.display(), ms_arch),
        ];
        // Derive the Nix store root from the XWIN_DIR path
        let xwin_str = xwin_dir.to_string_lossy();
        let store = if let Some(after_prefix) = xwin_str.strip_prefix("/nix/store/")
            && let Some(end) = after_prefix.find('/')
        {
            format!("/nix/store/{}", &after_prefix[..end])
        } else {
            xwin_str.to_string()
        };
        (lib_dirs, Some(store))
    } else {
        (Vec::new(), None)
    };

    // `buildPackage` exports `LIBRARY_PATH` from `buildInputs`. A crate that
    // names its library only through `#[link]`, with no build script to
    // point the linker at it, links against these. A directory outside the
    // store cannot reach the sandbox, so it is left out.
    let store_dir = store_paths::store_dir();
    // `lib.buildPackage` names its inputs, which are gathered with what they
    // propagate. A shell that stdenv set up exports the search paths itself.
    let env_paths = |name: &str| -> Vec<PathBuf> {
        std::env::var(name)
            .unwrap_or_default()
            .split_whitespace()
            .map(PathBuf::from)
            .collect()
    };
    let build_inputs = build_inputs::BuildInputs::gather(
        &env_paths("CARGO_SCHNEE_BUILD_INPUTS"),
        &env_paths("CARGO_SCHNEE_NATIVE_BUILD_INPUTS"),
    );
    let join_paths = |env: String, extra: Vec<String>| -> String {
        std::iter::once(env)
            .chain(extra)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(":")
    };
    let library_path = join_paths(
        std::env::var("LIBRARY_PATH").unwrap_or_default(),
        build_inputs.library_dirs(),
    );
    let native_lib_dirs: Vec<String> = win_sdk_lib_dirs
        .into_iter()
        .chain(
            library_path
                .split(':')
                .filter(|d| store_paths::store_path_of(d, &store_dir).is_some())
                .map(String::from),
        )
        .collect();
    let mut native_lib_stores: Vec<String> = win_sdk_store.into_iter().collect();
    for dir in &native_lib_dirs {
        if let Some(store) = store_paths::store_path_of(dir, &store_dir)
            && !native_lib_stores.iter().any(|s| s == store)
        {
            native_lib_stores.push(store.to_string());
        }
    }

    // Collect system build environment for -sys build scripts.
    let pkg_config_path_env = join_paths(
        join_paths(
            std::env::var("PKG_CONFIG_PATH_FOR_TARGET").unwrap_or_default(),
            std::env::var("PKG_CONFIG_PATH").into_iter().collect(),
        ),
        build_inputs.pkg_config_dirs(),
    );
    // The tools of `nativeBuildInputs`, which a build script finds on
    // `PATH` as it would under Cargo.
    let tool_dirs = build_inputs.bin_dirs();
    let tool_stores: Vec<String> = build_inputs
        .native
        .iter()
        .filter_map(|p| store_root(&p.to_string_lossy()))
        .collect();
    let pkg_config_bin = which_command_no_deref("pkg-config")
        .ok()
        .map(|p| p.to_string_lossy().to_string());

    // Collect all unique store paths that need closure queries.
    let mut closure_store_paths: Vec<String> = Vec::new();
    closure_store_paths.push(rustc_store.clone());
    closure_store_paths.push(host_cc_store.clone());
    // Capture clippy-driver's store closure when in clippy mode.  In typical
    // rust-overlay setups it lives inside the same toolchain symlink farm as
    // rustc and the closure is a no-op, but if clippy ships separately we
    // need its libs available in the per-unit sandbox.
    let clippy_store: Option<String> = if !clippy_str.is_empty() {
        let canon =
            std::fs::canonicalize(&clippy_str).unwrap_or_else(|_| PathBuf::from(&clippy_str));
        canon
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_string_lossy().to_string())
    } else {
        None
    };
    if let Some(ref store) = clippy_store
        && !closure_store_paths.contains(store)
    {
        closure_store_paths.push(store.clone());
    }
    // Cargo names `cargo` and `rustdoc` to every build script, so a build
    // script that runs them needs their closures.
    let cargo_bin = which_command_no_deref("cargo")
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let rustdoc_bin = which_command_no_deref("rustdoc")
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "rustdoc".into());
    let cargo_store = cargo_bin.as_deref().and_then(store_root);
    let rustdoc_store = store_root(&rustdoc_bin);
    for store in cargo_store.iter().chain(&rustdoc_store).chain(&tool_stores) {
        if !closure_store_paths.contains(store) {
            closure_store_paths.push(store.clone());
        }
    }
    if target.is_cross() && target_cc_store != host_cc_store {
        closure_store_paths.push(target_cc_store.clone());
    }
    let host_linker = config_linker(
        project_dir.unwrap_or(src),
        std::env::vars().collect(),
        &target.host_triple,
    )?
    .map(|linker| linker_on_path(&linker))
    .transpose()?;
    let host_linker_store = host_linker.as_deref().and_then(store_root);
    if let Some(store) = &host_linker_store
        && !closure_store_paths.contains(store)
    {
        closure_store_paths.push(store.clone());
    }
    // A linking unit takes the tools its own link names, and not the rest
    // of `nativeBuildInputs`.
    let mut fuse_ld_values: Vec<String> = nix_units
        .iter()
        .filter(|u| u.needs_linker)
        .flat_map(|u| link_tools::fuse_ld_values(&u.profile.rustflags))
        .collect();
    fuse_ld_values.sort();
    fuse_ld_values.dedup();
    let named_link_tools: Vec<link_tools::LinkTool> = fuse_ld_values
        .iter()
        .filter_map(|value| link_tools::resolve(value, |name| which_command_no_deref(name).ok()))
        .collect();
    let linker_inputs =
        build_inputs::BuildInputs::gather(&[], &env_paths("CARGO_SCHNEE_LINKER_INPUTS"));
    let linker_input_stores: Vec<String> = linker_inputs
        .native
        .iter()
        .filter_map(|p| store_root(&p.to_string_lossy()))
        .collect();
    let link_stores = named_link_tools
        .iter()
        .filter_map(|tool| store_root(&tool.path))
        .chain(linker_input_stores.iter().cloned());
    for store in link_stores {
        if !closure_store_paths.contains(&store) {
            closure_store_paths.push(store);
        }
    }
    for store in &native_lib_stores {
        if !closure_store_paths.contains(store) {
            closure_store_paths.push(store.clone());
        }
    }
    // PKG_CONFIG_PATH entries
    let mut sys_store_roots: Vec<String> = Vec::new();
    for pkg_path in pkg_config_path_env.split(':').filter(|s| !s.is_empty()) {
        if let Some(after_prefix) = pkg_path.strip_prefix("/nix/store/")
            && let Some(end) = after_prefix.find('/')
        {
            let store_root = format!("/nix/store/{}", &after_prefix[..end]);
            if !sys_store_roots.contains(&store_root) {
                sys_store_roots.push(store_root.clone());
                closure_store_paths.push(store_root);
            }
        }
    }
    // pkg-config binary
    let pkg_config_store = pkg_config_bin.as_ref().and_then(|p| {
        PathBuf::from(p)
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_string_lossy().to_string())
    });
    if let Some(ref store) = pkg_config_store
        && !closure_store_paths.contains(store)
    {
        closure_store_paths.push(store.clone());
    }

    // passthruEnv values may reference store paths (e.g. LIBCLANG_PATH).
    // Their closures must be available in build-script-run sandboxes.
    let mut passthru_store_roots: Vec<String> = Vec::new();
    for (_name, value) in passthru_envs {
        for segment in value.split(':') {
            if let Some(after_prefix) = segment.strip_prefix("/nix/store/")
                && let Some(end) = after_prefix.find('/')
            {
                let store_root = format!("/nix/store/{}", &after_prefix[..end]);
                if !passthru_store_roots.contains(&store_root) {
                    passthru_store_roots.push(store_root.clone());
                    closure_store_paths.push(store_root);
                }
            } else if segment.starts_with("/nix/store/") {
                // Value is the store path itself, without a trailing subpath.
                let store_root = segment.to_string();
                if !passthru_store_roots.contains(&store_root) {
                    passthru_store_roots.push(store_root.clone());
                    closure_store_paths.push(store_root);
                }
            }
        }
    }

    // Deduplicate
    closure_store_paths.sort();
    closure_store_paths.dedup();

    // The daemon connection serves both the closure queries below and
    // derivation registration later; connect once, up front. Verify
    // mode skips it: that path always re-adds via the CLI to compare
    // paths.
    let mut daemon: Option<NixDaemonConn> = if !verify_drv_paths {
        match NixDaemonConn::connect() {
            Ok(conn) => {
                info!("Connected to Nix daemon");
                Some(conn)
            }
            Err(e) => {
                info!(
                    "Cannot connect to Nix daemon ({}), falling back to the nix CLI",
                    e
                );
                None
            }
        }
    } else {
        None // verify mode always uses nix derivation add
    };

    // Separate cached vs uncached store paths
    let uncached: Vec<&str> = closure_store_paths
        .iter()
        .filter(|p| !closure_cache.contains_key(p.as_str()))
        .map(|p| p.as_str())
        .collect();

    let _closure_span = tracing::info_span!(
        "query_closures",
        total = closure_store_paths.len(),
        uncached = uncached.len(),
    )
    .entered();
    if !uncached.is_empty() {
        info!(
            "Querying {} tool closures ({} cached, {} to query)",
            closure_store_paths.len(),
            closure_store_paths.len() - uncached.len(),
            uncached.len()
        );

        // Preferred path: BFS over the daemon connection. Exec-ing the
        // nix CLI once per root costs more in dynamic-linker relocation
        // than the actual store work (~40% of all planner CPU samples
        // in profiles); the same information is one wopQueryPathInfo
        // round trip per closure path, memoized across roots.
        let mut remaining: Vec<&str> = Vec::new();
        if let Some(conn) = daemon.as_mut() {
            let mut refs_memo: HashMap<String, Vec<String>> = HashMap::new();
            for store_path in &uncached {
                match conn.query_closure(store_path, &mut refs_memo) {
                    Ok(closure) => {
                        closure_cache.insert(store_path.to_string(), closure);
                    }
                    Err(e) => {
                        info!(
                            "Daemon closure query failed for {}: {}; falling back to nix-store -qR",
                            store_path, e
                        );
                        remaining.push(store_path);
                    }
                }
            }
        } else {
            remaining = uncached.clone();
        }

        // Fallback: query the leftover closures via CLI spawns, in parallel.
        let results: Vec<(String, Result<Vec<String>>)> = std::thread::scope(|s| {
            let handles: Vec<_> = remaining
                .iter()
                .map(|store_path| {
                    let sp = store_path.to_string();
                    s.spawn(move || {
                        let result = nix_store_closure(&sp);
                        (sp, result)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| anyhow::anyhow!("closure query thread panicked"))
                })
                .collect::<std::result::Result<Vec<_>, _>>()
        })?;

        for (store_path, result) in results {
            match result {
                Ok(closure) => {
                    closure_cache.insert(store_path, closure);
                }
                Err(e) => info!("Warning: closure query failed for {}: {}", store_path, e),
            }
        }
    } else {
        info!("All {} tool closures cached", closure_store_paths.len());
    }
    drop(_closure_span);

    // Build closure vectors from cache
    let rustc_closure = closure_cache.get(&rustc_store).cloned().unwrap_or_default();
    let clippy_closure: Vec<String> = clippy_store
        .as_ref()
        .and_then(|s| closure_cache.get(s).cloned())
        .unwrap_or_default();
    let host_cc_closure = closure_cache
        .get(&host_cc_store)
        .cloned()
        .unwrap_or_default();
    let target_cc_closure = closure_cache
        .get(&target_cc_store)
        .cloned()
        .unwrap_or_default();
    let closure_of = |store: &Option<String>| {
        store
            .as_ref()
            .and_then(|s| closure_cache.get(s).cloned())
            .unwrap_or_default()
    };
    // Cargo sets `RUSTC_LINKER` only for a configured linker, and
    // cargo-schnee passes a linker only to cross-target units.
    let target_linker = (target.is_cross()
        && std::env::var_os(cross_linker_env_key(&target.target_triple)).is_some())
    .then(|| derivation::target_linker(target, &target_cc_bin_dir));
    // A unit only holds its own slice of the project, so the paths the
    // `[env]` table names go into one store of their own, at their place in
    // the project, which every unit takes as an input.
    let config_entries = config_env(project_dir.unwrap_or(src), std::env::vars().collect())?;
    let config_env_store = {
        let named: Vec<&Path> = config_entries
            .iter()
            .filter_map(|(_, v)| match v {
                ConfigEnvValue::Source(rel) => Some(Path::new(rel.as_str())),
                ConfigEnvValue::Literal(_) => None,
            })
            .collect();
        let files: HashSet<PathBuf> = project
            .tree
            .files()
            .filter(|f| named.iter().any(|rel| f.starts_with(rel)))
            .map(Path::to_path_buf)
            .collect();
        if named.is_empty() {
            None
        } else {
            Some(add_source_tree(
                &mut daemon,
                "cargo-config-env",
                &project.tree.select(&files),
            )?)
        }
    };
    let config_env: Vec<(String, String)> = config_entries
        .into_iter()
        .map(|(name, value)| {
            let value = match (value, &config_env_store) {
                (ConfigEnvValue::Literal(v), _) => v,
                (ConfigEnvValue::Source(rel), Some(store)) if rel.is_empty() => store.clone(),
                (ConfigEnvValue::Source(rel), Some(store)) => format!("{store}/{rel}"),
                (ConfigEnvValue::Source(_), None) => unreachable!("a source value names a path"),
            };
            (name, value)
        })
        .collect();
    let cargo_context = derivation::CargoContext {
        cargo: cargo_bin,
        cargo_closure: closure_of(&cargo_store),
        rustdoc: rustdoc_bin,
        rustdoc_closure: closure_of(&rustdoc_store),
        nightly: rustc_is_nightly(&rustc_path)?,
        config_env,
        config_env_store,
        tool_dirs,
        link_build_id: std::env::var_os("CARGO_SCHNEE_BUILD_ID").is_some(),
        tool_closure: {
            let mut closure: Vec<String> = tool_stores
                .iter()
                .flat_map(|s| closure_cache.get(s).cloned().unwrap_or_default())
                .collect();
            closure.sort();
            closure.dedup();
            closure
        },
        target_linker_closure: if target_linker.is_some() {
            target_cc_closure.clone()
        } else {
            Vec::new()
        },
        target_linker,
        host_linker_closure: closure_of(&host_linker_store),
        host_linker,
        link_tools: named_link_tools
            .into_iter()
            .map(|tool| {
                let closure = closure_of(&store_root(&tool.path));
                (tool, closure)
            })
            .collect(),
        linker_input_dirs: linker_inputs.bin_dirs(),
        linker_input_closure: {
            let mut closure: Vec<String> = linker_input_stores
                .iter()
                .flat_map(|s| closure_cache.get(s).cloned().unwrap_or_default())
                .collect();
            closure.sort();
            closure.dedup();
            closure
        },
    };
    let mut native_lib_closure: Vec<String> = Vec::new();
    for store in &native_lib_stores {
        for p in closure_cache.get(store).into_iter().flatten() {
            if !native_lib_closure.contains(p) {
                native_lib_closure.push(p.clone());
            }
        }
    }

    let mut sys_build_closure: Vec<String> = Vec::new();
    for root in &sys_store_roots {
        if let Some(closure) = closure_cache.get(root) {
            for p in closure {
                if !sys_build_closure.contains(p) {
                    sys_build_closure.push(p.clone());
                }
            }
        }
    }
    if let Some(ref store) = pkg_config_store
        && let Some(closure) = closure_cache.get(store)
    {
        for p in closure {
            if !sys_build_closure.contains(p) {
                sys_build_closure.push(p.clone());
            }
        }
    }

    // Build closure for passthruEnv store paths so that libraries like
    // libclang and their transitive dependencies are available in build
    // script sandboxes.
    let mut passthru_closure: Vec<String> = Vec::new();
    for root in &passthru_store_roots {
        if let Some(closure) = closure_cache.get(root) {
            for p in closure {
                if !passthru_closure.contains(p) {
                    passthru_closure.push(p.clone());
                }
            }
        }
    }

    let mut known_runtime: Vec<String> = target_cc_closure
        .iter()
        .chain(&sys_build_closure)
        .chain(&passthru_closure)
        .cloned()
        .collect();
    known_runtime.sort();
    known_runtime.dedup();
    let refs_tool_drv = register_standalone(
        daemon.as_mut(),
        &references::tool_drv_json(
            &rustc_str,
            &rustc_store,
            &rustc_closure,
            &host_cc_bin_dir,
            &host_cc_closure,
            &bash_path,
            &bash_store,
            &coreutils_store,
            &target.nix_system,
        ),
    )?;

    // Pre-flight: warn about system libraries that pkg-config can't find.
    if let Some(pkg_config) = &pkg_config_bin {
        for (module, pkg) in missing_system_libraries(&nix_units, pkg_config, &pkg_config_path_env)
        {
            tracing::warn!(
                "pkg-config module '{module}' (needed by {pkg}) is not on PKG_CONFIG_PATH. \
                 Add the package that provides it to buildInputs."
            );
        }
    }

    // Pre-flight: a unitSetup rule matching no unit is usually a typo'd
    // package or target name and would otherwise no-op silently.
    for i in unmatched_unit_setup_rules(&nix_units, unit_setup) {
        let rule = &unit_setup[i];
        tracing::warn!(
            "unitSetup rule for package {:?} (script {}) matched no units in \
             this plan. Check the package and target names — targets compare \
             with `-` collapsed to `_`. A rule list shared between build, \
             test, and clippy packages can legitimately match nothing in one \
             of them.",
            rule.package,
            rule.script,
        );
    }

    // Build key→index map for looking up dep info
    let key_to_idx: HashMap<String, usize> = nix_units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.key.clone(), i))
        .collect();
    let runtime_units = references::runtime_units(&nix_units, &key_to_idx);
    let reference_policy = references::Policy {
        tool_drv: &refs_tool_drv,
        known: &known_runtime,
        runtime_units: &runtime_units,
    };

    let topo_levels = {
        let _s = tracing::info_span!("compute_topo_levels", units = nix_units.len()).entered();
        compute_topo_levels(&nix_units)
    };

    info!(
        "Derivation DAG: {} levels, widest has {} units",
        topo_levels.len(),
        topo_levels.iter().map(|l| l.len()).max().unwrap_or(0)
    );

    // Register derivations level by level via in-process ATerm + daemon socket.
    let mut dep_drv_map: HashMap<String, String> = HashMap::new();
    let mut cache_hits = 0usize;
    let mut cache_misses = 0usize;

    // Units within a level are constructed on one thread per core.
    let construct_jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let _register_span =
        tracing::info_span!("register_derivations", levels = topo_levels.len()).entered();

    // Changes 1 and 2: slice each local compile/test/doc unit's source — and each
    // vendored dep's units — to their own per-crate NAR (see
    // assign_per_crate_src_stores), decoupling local units from sibling-crate
    // edits and vendored units from unrelated `Cargo.lock` bumps. In host mode
    // this runs against the live daemon; in the planner derivation it uses
    // recursive-nix.
    let vendor_str = vendor_dir.to_string_lossy().to_string();
    let slice_span = tracing::info_span!("slice_sources").entered();
    let unit_src_store = assign_per_crate_src_stores(
        &mut nix_units,
        &src_str,
        &project.tree,
        &vendor_str,
        |name, slice| {
            let _s = tracing::info_span!("add_slice", name = name).entered();
            let path = add_source_tree(&mut daemon, name, slice)?;
            info!("Source slice {} -> {}", name, path);
            Ok(path)
        },
    )?;
    drop(slice_span);
    // A unit that no slice covers still names the whole tree, which only
    // then has to reach the store.
    if unit_src_store.contains(&src_str) {
        project.ensure_in_store()?;
    }

    // Phase 1: construct every unit's derivation JSON, ATerm bytes, and
    // `.drv` store path, level by level. Paths are computed client-side,
    // so construction never touches the daemon: each level's computed
    // paths seed `dep_drv_map` for the next level's inputDrvs (a
    // registration mismatch aborts the run before the plan is used, so
    // seeding ahead of registration is safe). Units within a level are
    // independent and are constructed in parallel.
    let mut levels_units: Vec<Vec<LevelUnit>> = Vec::with_capacity(topo_levels.len());
    for (level_idx, level) in topo_levels.iter().enumerate() {
        let _level_span =
            tracing::info_span!("construct_level", idx = level_idx, width = level.len(),).entered();
        // All deps are resolved from previous levels' computed paths.
        let construct_one = |i: usize| -> Result<LevelUnit> {
            // Select host or target linker based on unit classification.
            // system is always host — derivations run on the build machine,
            // rustc's --target flag handles cross-compilation.
            // BuildScriptRun always executes on the host and needs the host
            // cc (even though for_host is false — that flag describes what
            // the output targets, not the execution environment).
            let (unit_cc_bin_dir, unit_cc_closure) =
                if nix_units[i].for_host || nix_units[i].kind == UnitKind::BuildScriptRun {
                    (host_cc_bin_dir.as_str(), host_cc_closure.as_slice())
                } else {
                    (target_cc_bin_dir.as_str(), target_cc_closure.as_slice())
                };
            let setup_scripts = unit_setup_scripts(&nix_units[i], unit_setup);
            let json = construct_derivation(
                &nix_units,
                i,
                &key_to_idx,
                &dep_drv_map,
                &bash_path,
                &bash_store,
                &rustc_str,
                &rustdoc_str,
                &proc_macro_rlib,
                &rustc_store,
                &mkdir_path,
                &coreutils_store,
                unit_cc_bin_dir,
                unit_cc_closure,
                &target.nix_system,
                &rustc_closure,
                &pkg_config_bin,
                &pkg_config_path_env,
                &sys_build_closure,
                target,
                &cfg_envs,
                &host_cfg_envs,
                &custom_sys_env,
                &pkg_config_packages,
                passthru_envs,
                &native_lib_dirs,
                &native_lib_closure,
                &unit_src_store[i],
                document_private_items,
                &passthru_closure,
                if clippy_str.is_empty() {
                    None
                } else {
                    Some(&clippy_str)
                },
                &clippy_closure,
                clippy_lint_args,
                path_prefix_remaps,
                &setup_scripts,
                &reference_policy,
                &cargo_context,
            )?;
            tracing::debug!(
                "Adding derivation for {}: {}",
                nix_units[i].key,
                serde_json::to_string_pretty(&json)?
            );
            let drv_file_name = format!("{}.drv", nix_units[i].drv_name);
            let aterm = serialize_derivation_aterm(&json)?;
            let refs = collect_drv_refs(&json);
            let ref_strs: Vec<&str> = refs.iter().map(|s| s.as_str()).collect();
            let drv_path = compute_drv_store_path(&drv_file_name, &aterm, &ref_strs);
            Ok(LevelUnit {
                i,
                unit_key: nix_units[i].key.clone(),
                json,
                drv_file_name,
                aterm,
                refs,
                drv_path,
            })
        };

        let level_units: Vec<LevelUnit> = if construct_jobs > 1 && level.len() > 1 {
            let n_workers = std::cmp::min(construct_jobs, level.len());
            let chunks = chunk_round_robin(level.clone(), n_workers);
            std::thread::scope(|s| -> Result<Vec<LevelUnit>> {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|chunk| {
                        let f = &construct_one;
                        s.spawn(move || {
                            chunk.into_iter().map(f).collect::<Result<Vec<LevelUnit>>>()
                        })
                    })
                    .collect();
                let mut all = Vec::with_capacity(level.len());
                for h in handles {
                    let chunk_units = h
                        .join()
                        .map_err(|_| anyhow::anyhow!("construction worker panicked"))??;
                    all.extend(chunk_units);
                }
                Ok(all)
            })?
        } else {
            level
                .iter()
                .map(|&i| construct_one(i))
                .collect::<Result<_>>()?
        };

        for u in &level_units {
            dep_drv_map.insert(u.unit_key.clone(), u.drv_path.clone());
            nix_units[u.i].drv_path = Some(u.drv_path.clone());
            nix_units[u.i].drv_json = Some(u.json.clone());
        }
        levels_units.push(level_units);
    }

    // Phase 2: one validity probe for the entire DAG. Client-side path
    // computation needs no daemon confirmation between levels, so every
    // unit can be checked in a single `wopQueryValidPaths` round trip
    // instead of one per level. Skipped in `--verify-drv-paths` mode
    // (which always re-adds via the CLI to compare paths) and when the
    // daemon is unavailable (the per-unit path falls through to the CLI).
    let valid_paths: std::collections::HashSet<String> = if verify_drv_paths {
        std::collections::HashSet::new()
    } else if let Some(ref mut conn) = daemon {
        let paths: Vec<&str> = levels_units
            .iter()
            .flatten()
            .map(|u| u.drv_path.as_str())
            .collect();
        let _s = tracing::info_span!("query_valid_paths_batched", n = paths.len(),).entered();
        match conn.query_valid_paths(&paths) {
            Ok(set) => set,
            Err(e) => {
                info!(
                    "query_valid_paths failed: {}; treating all paths as cache misses",
                    e
                );
                std::collections::HashSet::new()
            }
        }
    } else {
        std::collections::HashSet::new()
    };

    // Phase 3: register cache misses, still level by level — a drv's
    // referenced input drvs must be valid in the store before a drv
    // depending on them can be added. `dep_drv_map` and
    // `nix_units[.].drv_path` were already seeded with the computed
    // paths in phase 1, and `register_unit` verifies the daemon returns
    // exactly those paths, so registration is pure side effect here.
    // Registration runs serially over the planner's one connection. The
    // daemon serialises store writes on SQLite's write lock, and parallel
    // connections measured up to three times slower on rust-analyzer.
    for (level_idx, level_units) in levels_units.into_iter().enumerate() {
        let width = level_units.len();
        let _level_span =
            tracing::info_span!("register_level", idx = level_idx, width = width,).entered();

        // Verify mode short-circuits everything: every unit always re-adds
        // via the CLI so the in-process .drv path can be cross-checked
        // against Nix's. Always serial — `verify_drv_paths` is a debug
        // option, performance does not matter.
        if verify_drv_paths {
            for unit in level_units {
                let nix_path = nix_derivation_add(&unit.json)
                    .with_context(|| format!("Failed to add derivation for {}", unit.unit_key))?;
                if nix_path != unit.drv_path {
                    let drv_content = std::fs::read(&nix_path).unwrap_or_default();
                    let aterm_matches = drv_content == unit.aterm;
                    anyhow::bail!(
                        "Derivation path mismatch for {}:\n  computed: {}\n  nix:      {}\n  aterm matches .drv content: {}",
                        unit.unit_key,
                        unit.drv_path,
                        nix_path,
                        aterm_matches,
                    );
                }
                tracing::debug!("Verified: {} -> {}", unit.unit_key, unit.drv_path);
                cache_misses += 1;
            }
            continue;
        }

        let misses: Vec<LevelUnit> = level_units
            .into_iter()
            .filter(|u| !valid_paths.contains(&u.drv_path))
            .collect();
        cache_hits += width - misses.len();

        cache_misses += misses.len();
        for unit in misses {
            let path = register_unit(&mut daemon, &unit)?;
            info!("Added {} -> {}", unit.unit_key, path);
        }
    }
    drop(_register_span);

    info!(
        "Derivation registration: {} cached (path exists), {} added",
        cache_hits, cache_misses
    );

    // Collect root derivation paths (all units marked is_root)
    let root_drvs: Vec<(String, String, UnitKind)> = nix_units
        .iter()
        .filter(|u| u.is_root)
        .filter_map(|u| {
            u.drv_path
                .clone()
                .map(|p| (p, u.target_name.clone(), u.kind))
        })
        .collect();
    if root_drvs.is_empty() {
        // Fallback: use last unit (backward compat for single-package projects)
        let last_drv = nix_units
            .last()
            .and_then(|u| u.drv_path.clone())
            .ok_or_else(|| anyhow::anyhow!("No units to build"))?;
        let last_name = nix_units
            .last()
            .map(|u| u.crate_name.clone())
            .unwrap_or_default();
        return Ok((
            vec![(last_drv, last_name, UnitKind::Compile)],
            nix_units,
            cfg_envs,
            host_cfg_envs,
        ));
    }

    Ok((root_drvs, nix_units, cfg_envs, host_cfg_envs))
}

/// Build and register an aggregator derivation that depends on every
/// element of `root_drvs` and produces an output containing one
/// symlink per root pointing at that root's `out`.
///
/// The aggregator gives downstream Nix expressions a *single*
/// derivation reference to `builtins.outputOf`, sidestepping the
/// realisation conflict that hits per-root wrapper derivations
/// whenever any plan-listed root is transitively depended on by
/// another (every `cargo build/check/clippy --workspace` invocation
/// in a multi-crate workspace).  The aggregator's transitive deps
/// realise each root drv exactly once at its natural store path.
///
/// Returns the registered aggregator's `.drv` store path.
pub(crate) fn construct_aggregator_drv(
    pname: &str,
    intent: &str,
    root_drvs: &[(String, String, UnitKind)],
    diagnostic_drvs: &[String],
    system: &str,
) -> Result<String> {
    let (bash_path, bash_store) = which_bash()?;
    let mkdir_path = which_command_no_deref("mkdir")?
        .to_string_lossy()
        .to_string();
    let coreutils_store = std::path::PathBuf::from(&mkdir_path)
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("Cannot derive coreutils store path from mkdir"))?
        .to_string_lossy()
        .to_string();

    let json = aggregator_drv_json(
        pname,
        intent,
        root_drvs,
        diagnostic_drvs,
        system,
        &bash_path,
        &bash_store,
        &coreutils_store,
    )?;
    register_standalone(NixDaemonConn::connect().ok().as_mut(), &json)
}

/// Register `drv`, a derivation outside the unit graph, over `conn`, or with
/// `nix derivation add` when there is no daemon or it fails. Returns the
/// `.drv` path.
fn register_standalone(
    conn: Option<&mut NixDaemonConn>,
    json: &serde_json::Value,
) -> Result<String> {
    let name = json["name"].as_str().context("derivation has no name")?;
    let drv = vendor_farm::PlannedDrv::new(name, json)?;
    if let Some(conn) = conn {
        match vendor_farm::register_planned_over(conn, std::slice::from_ref(&drv)) {
            Ok(_) => return Ok(drv.path),
            Err(e) => info!("Daemon registration of {name} failed: {e:#}, using the CLI"),
        }
    }
    let path = nix_derivation_add(json)?;
    anyhow::ensure!(
        path == drv.path,
        "nix derivation add registered {name} at {path}, expected {}",
        drv.path
    );
    Ok(path)
}

/// The derivation IR that `construct_aggregator_drv` registers, with the
/// tool paths passed in so it can be built without probing `PATH`.
#[allow(clippy::too_many_arguments)]
fn aggregator_drv_json(
    pname: &str,
    intent: &str,
    root_drvs: &[(String, String, UnitKind)],
    diagnostic_drvs: &[String],
    system: &str,
    bash_path: &str,
    bash_store: &str,
    coreutils_store: &str,
) -> Result<serde_json::Value> {
    let mut input_drvs = serde_json::Map::new();
    let mut placeholders: Vec<String> = Vec::with_capacity(root_drvs.len());
    let mut target_names: Vec<String> = Vec::with_capacity(root_drvs.len());
    for (drv_path, target_name, _) in root_drvs {
        placeholders.push(downstream_placeholder(drv_path, "out")?);
        input_drvs.insert(
            drv_path.clone(),
            serde_json::json!({"outputs": ["out"], "dynamicOutputs": {}}),
        );
        target_names.push(target_name.clone());
    }

    // Aggregator build script: symlink each root drv's realised output
    // path into `$out/root-N`.  Symlink rather than copy keeps the
    // aggregator's NAR small and avoids file-mode quirks; consumers walk
    // the symlinks transparently.
    //
    // Alongside each symlink, write `$out/root-N.target_name` text
    // files carrying cargo's canonical target name as reported by
    // `unit.target.name()`.  These are the single source of truth for
    // the `buildPackage` install step's renaming logic: it no longer
    // has to guess the canonical filename from the per-unit hash-
    // suffixed output, eliminating the `_→-` translation flaw that
    // corrupts bins with genuinely underscored target names.
    let mut script = format!(
        "set -e\n\
         source \"$NIX_ATTRS_SH_FILE\"\n\
         out=${{outputs[out]}}\n\
         {coreutils}/bin/mkdir -p \"$out\"\n\
         for i in \"${{!rootOuts[@]}}\"; do\n\
           {coreutils}/bin/ln -s \"${{rootOuts[$i]}}\" \"$out/root-$i\"\n\
           printf '%s' \"${{rootNames[$i]}}\" > \"$out/root-$i.target_name\"\n\
         done\n",
        coreutils = coreutils_store
    );
    // A remote builder hands back only this output, never the outputs of
    // the units it built on the way, so their diagnostics are copied in as
    // `diagnostics-N`, in plan order. A copy, unlike a symlink, keeps the
    // unit outputs out of this output's closure, and each store path in it
    // becomes its hash-free path so it does not keep an input alive either.
    let mut diagnostic_placeholders: Vec<String> = Vec::with_capacity(diagnostic_drvs.len());
    for drv_path in diagnostic_drvs {
        diagnostic_placeholders.push(downstream_placeholder(drv_path, "out")?);
        input_drvs.insert(
            drv_path.clone(),
            serde_json::json!({"outputs": ["out"], "dynamicOutputs": {}}),
        );
    }
    if !diagnostic_drvs.is_empty() {
        script.push_str(&format!(
            "for i in \"${{!diagnosticOuts[@]}}\"; do\n\
               if [ -f \"${{diagnosticOuts[$i]}}/diagnostics\" ]; then\n\
                 while IFS= read -r __line || [ -n \"$__line\" ]; do printf '%s\\n' \"${{__line//{store}\\/{hash}-/{virtual}/}}\"; done < \"${{diagnosticOuts[$i]}}/diagnostics\" > \"$out/diagnostics-$i\"\n\
               fi\n\
             done\n",
            store = store_paths::store_dir().replace('/', "\\/"),
            hash = "[0-9a-z]".repeat(32),
            virtual = references::VIRTUAL_ROOT,
        ));
    }

    let mut attrs = serde_json::json!({
        "outputChecks": {"out": {"allowedReferences": placeholders}},
        "preferLocalBuild": true,
        "rootNames": target_names,
        "rootOuts": placeholders,
    });
    if !diagnostic_drvs.is_empty() {
        attrs["diagnosticOuts"] = diagnostic_placeholders.into();
    }

    Ok(serde_json::json!({
        "name": format!("{}-{}-aggregator", pname, intent),
        "system": system,
        "builder": bash_path,
        "args": ["-c", script],
        "outputs": {"out": {"hashAlgo": "sha256", "method": "nar"}},
        "inputDrvs": input_drvs,
        "inputSrcs": sorted_srcs([coreutils_store, bash_store]),
        "env": structured_env(attrs),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_in(config: Option<&str>, explicit: Option<&str>) -> Result<TargetConfig> {
        let dir = tempfile::tempdir().unwrap();
        if let Some(config) = config {
            std::fs::create_dir(dir.path().join(".cargo")).unwrap();
            std::fs::write(dir.path().join(".cargo/config.toml"), config).unwrap();
        }
        // nixpkgs' build environment sets `CARGO_BUILD_TARGET`, which
        // Cargo prefers over the configuration under test.
        TargetConfig::resolve_in_env(explicit, dir.path(), HashMap::new())
    }

    /// A relative `[env]` value becomes a path inside the source, and a
    /// plain one stays as written.
    #[test]
    fn config_env_separates_source_paths_from_literals() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cargo")).unwrap();
        std::fs::write(
            dir.path().join(".cargo/config.toml"),
            "[env]\nPLAIN = \"x\"\nDATA = { value = \"data\", relative = true }\n",
        )
        .unwrap();
        assert_eq!(
            config_env(dir.path(), HashMap::new()).unwrap(),
            vec![
                ("DATA".to_string(), ConfigEnvValue::Source("data".into())),
                ("PLAIN".to_string(), ConfigEnvValue::Literal("x".into())),
            ]
        );
    }

    /// A linker is read for its own triple, from the configuration file or
    /// from `CARGO_TARGET_<TRIPLE>_LINKER`, and a bare name stays bare.
    #[test]
    fn config_linker_reads_the_triple_s_table_and_variable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cargo")).unwrap();
        std::fs::write(
            dir.path().join(".cargo/config.toml"),
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n",
        )
        .unwrap();
        let linker = |env: &[(&str, &str)], triple: &str| {
            let env = env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            config_linker(dir.path(), env, triple).unwrap()
        };
        assert_eq!(
            linker(&[], "x86_64-unknown-linux-gnu"),
            Some(PathBuf::from("clang"))
        );
        assert_eq!(linker(&[], "aarch64-unknown-linux-gnu"), None);
        assert_eq!(
            linker(
                &[("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "/x/gcc")],
                "aarch64-unknown-linux-gnu"
            ),
            Some(PathBuf::from("/x/gcc"))
        );
    }

    /// A target set by `[build] target` is the target, as in Cargo.
    #[test]
    fn resolve_target_reads_build_target_from_config() {
        let target = resolve_in(
            Some("[build]\ntarget = \"aarch64-unknown-linux-gnu\"\n"),
            None,
        )
        .unwrap();
        assert_eq!(target.target_triple, "aarch64-unknown-linux-gnu");
        assert!(target.is_cross());
    }

    /// The install step decides Windows handling from the explicit target,
    /// so a Windows target the configuration alone selects is refused.
    #[test]
    fn resolve_target_refuses_windows_target_from_config() {
        let err =
            resolve_in(Some("[build]\ntarget = \"x86_64-pc-windows-msvc\"\n"), None).unwrap_err();
        assert!(err.to_string().contains("x86_64-pc-windows-msvc"), "{err}");
        assert!(
            resolve_in(
                Some("[build]\ntarget = \"x86_64-pc-windows-msvc\"\n"),
                Some("x86_64-pc-windows-msvc"),
            )
            .is_ok()
        );
    }

    #[test]
    fn resolve_target_prefers_explicit_target() {
        let target = resolve_in(
            Some("[build]\ntarget = \"aarch64-unknown-linux-gnu\"\n"),
            Some("riscv64gc-unknown-linux-gnu"),
        )
        .unwrap();
        assert_eq!(target.target_triple, "riscv64gc-unknown-linux-gnu");
    }

    #[test]
    fn resolve_target_without_config_is_native() {
        assert!(!resolve_in(None, None).unwrap().is_cross());
    }

    /// cargo-schnee plans one target, so a list of several is refused
    /// rather than reduced to one.
    #[test]
    fn resolve_target_refuses_several_targets() {
        let err = resolve_in(
            Some("[build]\ntarget = [\"aarch64-unknown-linux-gnu\", \"riscv64gc-unknown-linux-gnu\"]\n"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("one target"), "{err}");
    }

    #[test]
    fn aggregator_drv_is_built_locally_and_substitutable() {
        let roots = vec![(
            "/nix/store/00000000000000000000000000000000-app.drv".to_string(),
            "app".to_string(),
            UnitKind::Compile,
        )];
        let json = aggregator_drv_json(
            "app",
            "build",
            &roots,
            &[],
            "x86_64-linux",
            "/nix/store/11111111111111111111111111111111-bash/bin/bash",
            "/nix/store/11111111111111111111111111111111-bash",
            "/nix/store/22222222222222222222222222222222-coreutils",
        )
        .unwrap();
        let attrs = structured_attrs(&json);
        assert!(attrs.get("allowSubstitutes").is_none());
        assert_eq!(attrs["preferLocalBuild"], true);
    }

    /// The attributes a derivation hands its builder as structured
    /// attributes.
    fn structured_attrs(json: &serde_json::Value) -> serde_json::Value {
        serde_json::from_str(json["env"]["__json"].as_str().unwrap()).unwrap()
    }

    /// Without a daemon the aggregator goes through `nix derivation add`,
    /// which must store its structured attributes at the path computed
    /// here. Needs a Nix store.
    #[test]
    #[ignore]
    fn aggregator_registers_through_the_cli_at_its_computed_path() {
        let tools =
            vendor_farm::BuildTools::from_path("x86_64-linux").expect("bash and coreutils on PATH");
        let json = aggregator_drv_json(
            "app",
            "build",
            &[],
            &[],
            "x86_64-linux",
            &tools.bash_path,
            &tools.bash_store,
            &tools.coreutils_store,
        )
        .unwrap();
        register_standalone(None, &json).unwrap();
    }

    /// The aggregator's `allowedReferences` is the one attribute Nix reads
    /// that grows with the plan, and structured attributes keep it out of
    /// the builder's environment as an output check.
    #[test]
    fn aggregator_allows_references_to_its_roots_only() {
        let root = "/nix/store/00000000000000000000000000000000-app.drv".to_string();
        let lib = "/nix/store/33333333333333333333333333333333-lib.drv".to_string();
        let json = aggregator_drv_json(
            "app",
            "build",
            &[(root.clone(), "app".to_string(), UnitKind::Compile)],
            std::slice::from_ref(&lib),
            "x86_64-linux",
            "/nix/store/11111111111111111111111111111111-bash/bin/bash",
            "/nix/store/11111111111111111111111111111111-bash",
            "/nix/store/22222222222222222222222222222222-coreutils",
        )
        .unwrap();
        assert_eq!(
            json["env"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["__json", "out"]
        );
        assert_eq!(
            structured_attrs(&json)["outputChecks"]["out"]["allowedReferences"],
            serde_json::json!([downstream_placeholder(&root, "out").unwrap()])
        );
    }

    /// The aggregator goes over the daemon like every unit, without a
    /// `nix derivation add` process.
    #[test]
    fn aggregator_is_registered_over_the_daemon() {
        use super::daemon::fake::{self, Request};
        let roots = vec![(
            "/nix/store/00000000000000000000000000000000-app.drv".to_string(),
            "app".to_string(),
            UnitKind::Compile,
        )];
        let json = aggregator_drv_json(
            "app",
            "build",
            &roots,
            &[],
            "x86_64-linux",
            "/nix/store/11111111111111111111111111111111-bash/bin/bash",
            "/nix/store/11111111111111111111111111111111-bash",
            "/nix/store/22222222222222222222222222222222-coreutils",
        )
        .unwrap();
        let (mut conn, handle) = fake::connect(std::collections::HashSet::new());
        let path = register_standalone(Some(&mut conn), &json).unwrap();
        drop(conn);
        let requests = handle.join().unwrap();
        assert!(path.ends_with("-app-build-aggregator.drv"), "{path}");
        assert!(requests.iter().any(|r| matches!(
            r,
            Request::AddTextToStore { name, .. } if name == "app-build-aggregator.drv"
        )));
    }

    /// A remote builder copies back only the aggregator's output, so the
    /// diagnostics of every local unit travel inside it.
    #[test]
    fn aggregator_carries_the_diagnostics_of_local_units() {
        let roots = vec![(
            "/nix/store/00000000000000000000000000000000-app.drv".to_string(),
            "app".to_string(),
            UnitKind::Compile,
        )];
        let lib = "/nix/store/33333333333333333333333333333333-lib.drv".to_string();
        let json = aggregator_drv_json(
            "app",
            "build",
            &roots,
            std::slice::from_ref(&lib),
            "x86_64-linux",
            "/nix/store/11111111111111111111111111111111-bash/bin/bash",
            "/nix/store/11111111111111111111111111111111-bash",
            "/nix/store/22222222222222222222222222222222-coreutils",
        )
        .unwrap();
        assert!(json["inputDrvs"].get(&lib).is_some());
        assert_eq!(
            structured_attrs(&json)["diagnosticOuts"],
            serde_json::json!([downstream_placeholder(&lib, "out").unwrap()])
        );
        assert!(json["args"][1].as_str().unwrap().contains("diagnostics-$i"));
    }

    /// A build of a thousand-crate graph hands the aggregator the
    /// diagnostics of every unit. Bash must still start once the store has
    /// rewritten each placeholder, and the aggregator links every root.
    #[test]
    fn aggregator_of_a_large_build_runs() {
        let tools =
            vendor_farm::BuildTools::from_path("x86_64-linux").expect("bash and coreutils on PATH");
        let drv = |name: String| format!("/nix/store/{}-{name}.drv", "d".repeat(32));
        let roots: Vec<(String, String, UnitKind)> = (0..1500)
            .map(|i| {
                (
                    drv(format!("tool-{i:04}-0.1.0-tool-{i:04}")),
                    format!("tool-{i:04}"),
                    UnitKind::Compile,
                )
            })
            .collect();
        let diagnostics: Vec<String> = (0..3000)
            .map(|i| drv(format!("dependency-{i:04}-1.0.0-dependency")))
            .collect();
        let json = aggregator_drv_json(
            "app",
            "build",
            &roots,
            &diagnostics,
            "x86_64-linux",
            &tools.bash_path,
            &tools.bash_store,
            &tools.coreutils_store,
        )
        .unwrap();
        execve::testing::assert_fits_execve(&json);

        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let run = execve::testing::run_resolved(&json, &out);
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(out.join("root-1499.target_name")).unwrap(),
            "tool-1499"
        );
        assert!(std::fs::read_link(out.join("root-1499")).is_ok());
    }

    #[test]
    fn chunk_round_robin_distributes_evenly() {
        let chunks = chunk_round_robin(vec![0, 1, 2, 3, 4, 5, 6, 7], 4);
        assert_eq!(chunks, vec![vec![0, 4], vec![1, 5], vec![2, 6], vec![3, 7]]);
    }

    #[test]
    fn chunk_round_robin_handles_uneven_input() {
        // 5 items into 3 chunks: round-robin gives 2/2/1.
        let chunks = chunk_round_robin(vec!['a', 'b', 'c', 'd', 'e'], 3);
        assert_eq!(chunks, vec![vec!['a', 'd'], vec!['b', 'e'], vec!['c']]);
    }

    #[test]
    fn chunk_round_robin_handles_overprovisioned_workers() {
        // More chunks than items: trailing chunks are empty.
        let chunks = chunk_round_robin(vec![1, 2], 4);
        assert_eq!(chunks, vec![vec![1], vec![2], vec![], vec![]]);
    }

    #[test]
    fn chunk_round_robin_handles_empty_input() {
        let chunks: Vec<Vec<i32>> = chunk_round_robin(vec![], 3);
        assert_eq!(chunks, vec![Vec::<i32>::new(); 3]);
    }

    #[test]
    fn git_sources_get_vendored_source_overrides() {
        // A lock with a default-branch git dep, a crates.io dep, and a
        // branch-pinned git dep. The offline planner needs a `[source."git+…"]`
        // redirect for each git source, or cargo tries to fetch it over the
        // (sandbox-forbidden) network.
        let lock = "\
[[package]]
name = \"euc\"
version = \"0.6.0\"
source = \"git+https://github.com/zesterer/euc#e8f7aeece8f7aeece8f7aeece8f7aeece8f7aeec\"

[[package]]
name = \"clipline\"
version = \"0.2.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
checksum = \"deadbeefdeadbeef\"

[[package]]
name = \"pinned\"
version = \"2.0.0\"
source = \"git+https://example.com/pinned?branch=main#abc123abc123abc123abc123abc123abc123abcd\"
";
        let cfg = git_source_overrides(lock);

        // Default-branch git dep: keyed by its url, no ref line.
        assert!(cfg.contains("[source.\"git+https://github.com/zesterer/euc\"]"));
        assert!(cfg.contains("git = \"https://github.com/zesterer/euc\""));

        // Branch-pinned git dep: the `?branch=` ref is carried over.
        assert!(cfg.contains("[source.\"git+https://example.com/pinned?branch=main\"]"));
        assert!(cfg.contains("branch = \"main\""));

        // Both git sources redirect to vendored copies …
        assert_eq!(
            cfg.matches("replace-with = \"vendored-sources\"").count(),
            2
        );
        // … and the crates.io registry dep is left to the existing crates-io redirect.
        assert!(!cfg.contains("crates.io-index"));
    }
}

#[cfg(test)]
mod resolution_scope_tests {
    use super::*;

    fn manifest(body: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    #[test]
    fn target_key_wins_over_default() {
        let (_d, p) = manifest(
            "[workspace.metadata.schnee.resolution]\n\
             default = \"workspace\"\n\
             x86_64-pc-windows-msvc = { packages = [\"a\", \"b\"] }\n",
        );
        let scope = read_resolution_scope(&p, "x86_64-pc-windows-msvc").unwrap();
        assert_eq!(scope.key, "x86_64-pc-windows-msvc");
        assert_eq!(
            scope.spec,
            ResolutionSpec::Packages(vec!["a".into(), "b".into()]),
        );
    }

    #[test]
    fn unknown_key_falls_back_to_default() {
        let (_d, p) = manifest("[workspace.metadata.schnee.resolution]\ndefault = \"workspace\"\n");
        let scope = read_resolution_scope(&p, "aarch64-unknown-linux-gnu").unwrap();
        assert_eq!(scope.key, "default");
        assert_eq!(scope.spec, ResolutionSpec::Workspace);
        assert_eq!(
            scope.manifest_key(),
            "workspace.metadata.schnee.resolution.default",
        );
    }

    #[test]
    fn exclude_subtracts_from_packages() {
        let (_d, p) = manifest(
            "[workspace.metadata.schnee.resolution]\n\
             default = { packages = [\"a\", \"b\", \"c\"], exclude = [\"b\"] }\n",
        );
        let scope = read_resolution_scope(&p, "default").unwrap();
        assert_eq!(
            scope.spec,
            ResolutionSpec::Packages(vec!["a".into(), "c".into()]),
        );
    }

    #[test]
    fn exclude_alone_opts_out_of_the_workspace() {
        let (_d, p) = manifest(
            "[workspace.metadata.schnee.resolution]\n\
             default = { exclude = [\"slow\"] }\n",
        );
        let scope = read_resolution_scope(&p, "default").unwrap();
        assert_eq!(scope.spec, ResolutionSpec::Exclude(vec!["slow".into()]));
    }

    /// A member declaring its own scope would reintroduce the divergence
    /// the scope exists to remove, so only the workspace table is read.
    #[test]
    fn package_table_is_not_read() {
        let (_d, p) = manifest("[package.metadata.schnee.resolution]\ndefault = \"workspace\"\n");
        let err = read_resolution_scope(&p, "default")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("[workspace.metadata.schnee.resolution]"),
            "{err}"
        );
    }

    #[test]
    fn missing_key_and_no_default_is_an_error() {
        let (_d, p) = manifest(
            "[workspace.metadata.schnee.resolution]\nx86_64-pc-windows-msvc = \"workspace\"\n",
        );
        let err = read_resolution_scope(&p, "aarch64-apple-darwin")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`default` key"), "{err}");
    }

    #[test]
    fn unknown_field_is_rejected() {
        let (_d, p) =
            manifest("[workspace.metadata.schnee.resolution]\ndefault = { members = [\"a\"] }\n");
        let err = read_resolution_scope(&p, "default")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn only_workspace_is_an_accepted_string() {
        let (_d, p) = manifest("[workspace.metadata.schnee.resolution]\ndefault = \"all\"\n");
        let err = read_resolution_scope(&p, "default")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"workspace\""), "{err}");
    }

    #[test]
    fn cache_component_names_key_and_selection() {
        let scope = ResolutionScope {
            key: "x86_64-pc-windows-msvc".into(),
            spec: ResolutionSpec::Packages(vec!["a".into(), "b".into()]),
        };
        assert_eq!(
            scope.cache_component(),
            "scope:x86_64-pc-windows-msvc:packages=a,b",
        );
    }
}

#[cfg(test)]
mod narrow_tests {
    use super::*;

    fn scope() -> ResolutionScope {
        ResolutionScope {
            key: "x86_64-pc-windows-msvc".into(),
            spec: ResolutionSpec::Workspace,
        }
    }

    /// A known `-sys` crate's module is checked under its own name, which
    /// differs from the crate's `links` key, and an unknown `links` key is
    /// not guessed at.
    #[test]
    fn missing_system_libraries_checks_known_modules_only() {
        let pkg_config = util::which_command_no_deref("pkg-config")
            .expect("pkg-config is on PATH in the development shell")
            .to_string_lossy()
            .into_owned();
        let mut dbus = unit("dbus-sys", "libdbus-sys", UnitKind::BuildScriptRun, false);
        dbus.links = Some("dbus".into());
        let mut probe = unit("probe-sys", "probe", UnitKind::BuildScriptRun, false);
        probe.links = Some("pkg_config_probe".into());
        let units = [dbus, probe];

        let with = tempfile::tempdir().unwrap();
        std::fs::write(
            with.path().join("dbus-1.pc"),
            "Name: dbus\nDescription: d\nVersion: 1.0\n",
        )
        .unwrap();
        let without = tempfile::tempdir().unwrap();
        let missing =
            |dir: &Path| missing_system_libraries(&units, &pkg_config, &dir.to_string_lossy());
        assert!(missing(with.path()).is_empty());
        assert_eq!(
            missing(without.path()),
            [("dbus-1".to_string(), "libdbus-sys".to_string())]
        );
    }

    fn primary(unit: &NixUnit) -> bool {
        unit.cargo_envs
            .iter()
            .any(|(k, v)| k == "CARGO_PRIMARY_PACKAGE" && v == "1")
    }

    /// Cargo sets `CARGO_PRIMARY_PACKAGE` for rustc on every unit of a
    /// selected package, including its tests and build script, and for no
    /// rustdoc, build-script run or dependency.
    #[test]
    fn primary_package_marks_rustc_units_of_root_packages() {
        let mut units = vec![
            unit("app-bin", "app", UnitKind::Compile, true),
            unit("app-test", "app", UnitKind::TestCompile, false),
            unit("app-bs", "app", UnitKind::BuildScriptCompile, false),
            unit("app-run", "app", UnitKind::BuildScriptRun, false),
            unit("app-doc", "app", UnitKind::Doc, false),
            unit("dep-lib", "dep", UnitKind::Compile, false),
        ];
        mark_primary_packages(&mut units);
        let marked: Vec<&str> = units
            .iter()
            .filter(|u| primary(u))
            .map(|u| u.key.as_str())
            .collect();
        assert_eq!(marked, ["app-bin", "app-test", "app-bs"]);
    }

    fn unit(key: &str, pkg: &str, kind: UnitKind, is_root: bool) -> NixUnit {
        NixUnit {
            key: key.to_string(),
            drv_name: key.to_string(),
            kind,
            source_file: String::new(),
            crate_name: pkg.replace('-', "_"),
            crate_types: vec!["lib".to_string()],
            edition: "2021".to_string(),
            features: vec![],
            dep_extern: vec![],
            all_dep_keys: vec![],
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: String::new(),
            original_manifest_dir: String::new(),
            cargo_envs: vec![("CARGO_PKG_NAME".to_string(), pkg.to_string())],
            extra_filename: String::new(),
            needs_linker: false,
            passes_link_libs: true,
            is_local: true,
            links: None,
            links_dep_keys: vec![],
            is_root,
            target_name: pkg.to_string(),
            target_kind: String::new(),
            for_host: false,
            compile_test: false,
            bin_exes: Vec::new(),
            profile: Default::default(),
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        }
    }

    fn keys(units: &[NixUnit]) -> Vec<&str> {
        units.iter().map(|u| u.key.as_str()).collect()
    }

    /// Two scope roots sharing a dependency: asking for one keeps the
    /// shared dep and drops the sibling's exclusive subtree.
    #[test]
    fn siblings_are_pruned_but_shared_deps_survive() {
        let mut a = unit("a", "a", UnitKind::Compile, true);
        a.dep_extern = vec![("shared".into(), "shared".into())];
        let mut b = unit("b", "b", UnitKind::Compile, true);
        b.dep_extern = vec![
            ("shared".into(), "shared".into()),
            ("only_b".into(), "only-b".into()),
        ];
        let units = vec![
            a,
            b,
            unit("shared", "shared", UnitKind::Compile, false),
            unit("only-b", "only-b", UnitKind::Compile, false),
        ];
        let kept = narrow_to_requested_roots(units, &["a".to_string()], &[], &scope()).unwrap();
        assert_eq!(keys(&kept), vec!["a", "shared"]);
        assert!(kept[0].is_root);
        assert!(!kept[1].is_root);
    }

    /// `all_dep_keys` skips BuildScriptRun units and `links_dep_keys` is
    /// populated only on them, so a walk over either alone loses edges.
    #[test]
    fn links_deps_are_followed_off_build_script_runs() {
        let mut root = unit("root", "root", UnitKind::Compile, true);
        root.build_script_dep = Some("run".into());
        let mut run = unit("run", "root", UnitKind::BuildScriptRun, false);
        run.build_script_compile_key = Some("bsc".into());
        run.links_dep_keys = vec![("sys-run".into(), "z".into())];
        let units = vec![
            root,
            run,
            unit("bsc", "root", UnitKind::BuildScriptCompile, false),
            unit("sys-run", "z-sys", UnitKind::BuildScriptRun, false),
            unit("unrelated", "unrelated", UnitKind::Compile, false),
        ];
        let kept = narrow_to_requested_roots(units, &["root".to_string()], &[], &scope()).unwrap();
        assert_eq!(keys(&kept), vec!["root", "run", "bsc", "sys-run"]);
    }

    /// A links dep that resolves to nothing would silently cost the build
    /// script its `DEP_*` environment, so it is an error, not a skip.
    #[test]
    fn dangling_links_dep_is_an_error() {
        let mut root = unit("root", "root", UnitKind::Compile, true);
        root.build_script_dep = Some("run".into());
        let mut run = unit("run", "root", UnitKind::BuildScriptRun, false);
        run.links_dep_keys = vec![("gone".into(), "z".into())];
        let err = narrow_to_requested_roots(vec![root, run], &["root".to_string()], &[], &scope())
            .unwrap_err()
            .to_string();
        assert!(err.contains("DEP_*"), "{err}");
    }

    #[test]
    fn requesting_a_non_scope_package_names_the_manifest_key() {
        let units = vec![unit("a", "a", UnitKind::Compile, true)];
        let err = narrow_to_requested_roots(units, &["b".to_string()], &[], &scope())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("workspace.metadata.schnee.resolution.x86_64-pc-windows-msvc"),
            "{err}",
        );
    }

    /// No `-p` means "every root in the scope", so nothing is narrowed.
    #[test]
    fn empty_request_keeps_the_whole_scope() {
        let units = vec![
            unit("a", "a", UnitKind::Compile, true),
            unit("orphan", "orphan", UnitKind::Compile, false),
        ];
        let kept = narrow_to_requested_roots(units, &[], &[], &scope()).unwrap();
        assert_eq!(keys(&kept), vec!["a", "orphan"]);
    }

    /// Excluding everything that was requested selects nothing, which is an
    /// error.  Treating it as "no request" would invert the selection and
    /// build every root in the scope except the excluded one.
    #[test]
    fn requesting_and_excluding_the_same_package_is_an_error() {
        let units = vec![
            unit("a", "a", UnitKind::Compile, true),
            unit("b", "b", UnitKind::Compile, true),
        ];
        let err =
            narrow_to_requested_roots(units, &["a".to_string()], &["a".to_string()], &scope())
                .unwrap_err()
                .to_string();
        assert!(err.contains("selects nothing to build"), "{err}");
    }
}

#[cfg(test)]
mod add_source_tests {
    use super::daemon::fake::{self, Request};
    use super::*;

    fn tree() -> (tempfile::TempDir, SourceTree) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("my-crate");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"my-crate\"\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        let tree = SourceTree::from_dir_excluding(&dir, &[]).unwrap();
        (tmp, tree)
    }

    #[test]
    fn add_source_tree_skips_a_tree_the_store_holds() {
        let (_tmp, tree) = tree();
        let expected = crate::nar::compute_nar_store_path("my-crate", &tree.nar().unwrap());
        let (conn, handle) = fake::connect(HashSet::from([expected.clone()]));
        let mut conn = Some(conn);

        assert_eq!(
            add_source_tree(&mut conn, "my-crate", &tree).unwrap(),
            expected
        );

        drop(conn);
        assert_eq!(
            handle.join().unwrap(),
            vec![Request::QueryValidPaths(vec![expected])]
        );
    }

    #[test]
    fn add_source_tree_sends_a_new_tree_as_a_source_nar() {
        let (_tmp, tree) = tree();
        let nar = tree.nar().unwrap();
        let expected = crate::nar::compute_nar_store_path("my-crate", &nar);
        let (conn, handle) = fake::connect(HashSet::new());
        let mut conn = Some(conn);

        assert_eq!(
            add_source_tree(&mut conn, "my-crate", &tree).unwrap(),
            expected
        );

        drop(conn);
        assert_eq!(
            handle.join().unwrap(),
            vec![
                Request::QueryValidPaths(vec![expected]),
                Request::AddToStore {
                    name: "my-crate".into(),
                    method: "fixed:r:sha256".into(),
                    references: vec![],
                    nar,
                },
            ]
        );
    }
}
