use super::link_tools::LinkTool;
use super::pipeline::PipelineRole;
use super::references::{Contract, Policy, Remap, normalised};
use super::util::{TEST_MANIFEST_DIR_FD, collect_store_paths, shell_quote, test_manifest_dir};
use super::{NixUnit, TargetConfig, UnitKind};
use crate::nix_encoding::{extract_hash_part, nix_base32_encode};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tracing::debug;

/// The `--json` value for rustc and rustdoc: rendered diagnostics plus one
/// notice per written artefact.
const JSON_FLAGS: &str = "--json=diagnostic-rendered-ansi,artifacts";

/// Built-in lookup table mapping `links` values to env vars that tell -sys crates
/// to use pkg-config instead of building bundled C code, and to the pkg-config
/// module that has to be on `PKG_CONFIG_PATH` for that to work. Without the
/// module the crate builds its bundled sources, as it chose to.
const SYS_PKG_CONFIG_ENVS: &[(&str, &str, &str)] = &[
    ("cubeb", "LIBCUBEB_SYS_USE_PKG_CONFIG", "libcubeb"),
    ("git2", "LIBGIT2_NO_VENDOR", "libgit2"),
    ("openssl", "OPENSSL_NO_VENDOR", "openssl"),
    ("sqlite3", "LIBSQLITE3_SYS_USE_PKG_CONFIG", "sqlite3"),
    ("ssh2", "LIBSSH2_SYS_USE_PKG_CONFIG", "libssh2"),
    ("z", "LIBZ_SYS_USE_PKG_CONFIG", "zlib"),
    ("zip", "LIBZIP_SYS_USE_PKG_CONFIG", "libzip"),
    ("zstd", "ZSTD_SYS_USE_PKG_CONFIG", "libzstd"),
];

/// `links` values of `-sys` crates that build no bundled copy, with the
/// pkg-config module their build script needs, which is not named after
/// the `links` value.
const REQUIRED_PKG_CONFIG_MODULES: &[(&str, &str)] = &[("dbus", "dbus-1")];

/// The pkg-config module the build script of a crate with `links` value
/// `links` asks for, when cargo-schnee knows it.
pub(super) fn pkg_config_module(links: &str) -> Option<&'static str> {
    SYS_PKG_CONFIG_ENVS
        .iter()
        .find(|(k, _, _)| *k == links)
        .map(|(_, _, module)| *module)
        .or_else(|| {
            REQUIRED_PKG_CONFIG_MODULES
                .iter()
                .find(|(k, _)| *k == links)
                .map(|(_, module)| *module)
        })
}

/// Keys of the build-script-run units whose `cargo:rustc-link-search`
/// directives reach `unit`'s linker. Their `cargo:rustc-link-lib` ones do
/// not: rustc records each library in the rlib of the crate whose build
/// script named it, and bundles a static one into it.
///
/// Cargo passes a linker only the directives printed by build scripts of the
/// same compile kind.  `all_dep_keys` crosses that boundary, because a proc
/// macro is an ordinary `--extern` dep and the closure walk pulls in its
/// entire host subtree.  Without this filter a cross target unit receives
/// host library search paths ahead of its own target ones, and rustc resolves
/// `-l static=foo` against the host directory first, so it hands the target
/// linker a host-format archive.  The unit's own build script is left out,
/// because both call sites read it separately.
fn linked_build_script_keys<'a>(
    unit: &NixUnit,
    units: &'a [NixUnit],
    key_to_idx: &HashMap<String, usize>,
) -> Vec<&'a str> {
    unit.all_dep_keys
        .iter()
        .filter_map(|dep_key| key_to_idx.get(dep_key))
        .map(|&dep_idx| &units[dep_idx])
        .filter(|dep| dep.for_host == unit.for_host)
        .filter_map(|dep| dep.build_script_dep.as_deref())
        .filter(|bs_key| unit.build_script_dep.as_deref() != Some(*bs_key))
        .collect()
}

/// Store paths of the vendored crates whose files `unit` reads while it
/// builds, beyond the source files its script names.
///
/// A build-script run reads its own crate, and its binary may have baked in
/// the `CARGO_MANIFEST_DIR` of a build dependency. A linking unit follows
/// `cargo:rustc-link-search` paths into the crates whose build scripts it
/// replays, such as pre-built `.lib` files. Listing these crates instead of
/// the vendor farm keeps a `Cargo.lock` bump from moving units that read
/// none of the bumped crates.
fn vendored_crates_read_by(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
) -> HashSet<String> {
    let lookup = |key: &str| key_to_idx.get(key).map(|&i| &units[i]);
    let mut read: Vec<&NixUnit> = Vec::new();
    if unit.kind == UnitKind::BuildScriptRun {
        read.push(unit);
        if let Some(compile) = unit.build_script_compile_key.as_deref().and_then(lookup) {
            read.extend(compile.all_dep_keys.iter().filter_map(|k| lookup(k)));
        }
        read.extend(unit.links_dep_keys.iter().filter_map(|(k, _)| lookup(k)));
    }
    if unit.needs_linker && unit.kind != UnitKind::BuildScriptRun {
        read.extend(unit.build_script_dep.as_deref().and_then(lookup));
        read.extend(
            linked_build_script_keys(unit, units, key_to_idx)
                .into_iter()
                .filter_map(lookup),
        );
    }
    let store_dir = super::store_paths::store_dir();
    read.into_iter()
        .filter(|u| !u.is_local)
        .filter_map(|u| super::store_paths::store_path_of(&u.manifest_dir, &store_dir))
        .map(str::to_string)
        .collect()
}

/// Packages whose presence among a build script's dependencies shows that
/// running the script may run pkg-config.  `cmake` and `autotools` drive
/// build systems that call it themselves.
const PKG_CONFIG_BUILD_DEPS: &[&str] = &[
    "autotools",
    "cmake",
    "metadeps",
    "pkg-config",
    "system-deps",
];

/// Whether `unit` is a build-script run that may read the shell's
/// `PKG_CONFIG_PATH`, so that the path and the closure of every package on it
/// become its inputs.
///
/// Which `.pc` files a script reads is known only once it runs, so every
/// script that can reach pkg-config gets all of them: one whose package
/// declares `links`, as a crate that links a native library does, one that
/// depends on a crate that runs pkg-config, and one of a package that
/// `pkg-config-packages` names. Every other unit is left out, so a change to
/// the shell moves only these. A linking unit needs none of it: the library
/// paths it links against are named in the output of a build-script run it
/// depends on, and Nix mounts the store paths an output references.
fn reads_pkg_config(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    opted_in: &[String],
) -> bool {
    let package = |u: &NixUnit| {
        u.cargo_envs
            .iter()
            .find(|(k, _)| k == "CARGO_PKG_NAME")
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    unit.kind == UnitKind::BuildScriptRun
        && (unit.links.is_some()
            || opted_in.contains(&package(unit))
            || unit
                .build_script_compile_key
                .as_ref()
                .and_then(|key| key_to_idx.get(key))
                .is_some_and(|&idx| {
                    units[idx]
                        .all_dep_keys
                        .iter()
                        .filter_map(|dep_key| key_to_idx.get(dep_key))
                        .any(|&dep_idx| {
                            PKG_CONFIG_BUILD_DEPS.contains(&package(&units[dep_idx]).as_str())
                        })
                }))
}

/// Packages whose presence among a build script's dependencies shows that
/// running the script spawns work that honours a job server.  A crate that
/// reads `CARGO_MAKEFLAGS` itself, such as `cc` with its `parallel` feature,
/// does so through `jobserver`.  `cmake` and `autotools` hand
/// `CARGO_MAKEFLAGS` to the `make` they run without that crate.
const JOBSERVER_BUILD_DEPS: &[&str] = &["autotools", "cmake", "jobserver"];

/// Whether `unit`'s derivation sets `__jobserver`, which makes a Nix with
/// the `jobserver` experimental feature hand the builder a job server shared
/// by all builds on the machine in `CARGO_MAKEFLAGS`.
///
/// rustc takes a token for each codegen unit it optimises beyond the first,
/// so every unit that runs codegen opts in.  Check units emit metadata only
/// and rustdoc runs no codegen, so neither would ever take a token.  A build
/// script run opts in only when its dependencies show it spawns work that
/// takes tokens, because the script binary itself never does.
fn joins_jobserver(unit: &NixUnit, units: &[NixUnit], key_to_idx: &HashMap<String, usize>) -> bool {
    if unit.pipeline == PipelineRole::Metadata {
        return false;
    }
    match unit.kind {
        UnitKind::Compile | UnitKind::TestCompile | UnitKind::BuildScriptCompile => true,
        UnitKind::Check | UnitKind::Doc => false,
        UnitKind::BuildScriptRun => unit
            .build_script_compile_key
            .as_ref()
            .and_then(|key| key_to_idx.get(key))
            .is_some_and(|&idx| {
                units[idx]
                    .all_dep_keys
                    .iter()
                    .filter_map(|dep_key| key_to_idx.get(dep_key))
                    .any(|&dep_idx| is_jobserver_build_dep(&units[dep_idx]))
            }),
    }
}

fn is_jobserver_build_dep(unit: &NixUnit) -> bool {
    unit.cargo_envs
        .iter()
        .any(|(k, v)| k == "CARGO_PKG_NAME" && JOBSERVER_BUILD_DEPS.contains(&v.as_str()))
}

/// What Cargo itself contributes to a unit's environment beyond the
/// package: the tools it names, with the store paths a unit needs to run
/// them, and the channel that decides how it treats `RUSTC_BOOTSTRAP`.
#[derive(Default)]
pub(super) struct CargoContext {
    /// `CARGO`, set when `cargo` is on the planner's `PATH`.
    pub(super) cargo: Option<String>,
    /// The closure of `cargo`.
    pub(super) cargo_closure: Vec<String>,
    /// `RUSTDOC`, which Cargo names to build scripts.
    pub(super) rustdoc: String,
    /// The closure of `rustdoc`.
    pub(super) rustdoc_closure: Vec<String>,
    /// Whether rustc is a nightly or dev build. Cargo then ignores a build
    /// script's `cargo::rustc-env=RUSTC_BOOTSTRAP` with a warning, where a
    /// stable or beta Cargo fails the build.
    pub(super) nightly: bool,
    /// The `[env]` table, which Cargo applies to every process it starts
    /// without replacing a variable it sets itself.
    pub(super) config_env: Vec<(String, String)>,
    /// The store holding the project paths `config_env` names, which every
    /// unit takes as an input.
    pub(super) config_env_store: Option<String>,
    /// The `bin` directories of `nativeBuildInputs` and what they
    /// propagate, which Cargo's build scripts inherit on `PATH`.
    pub(super) tool_dirs: Vec<String>,
    /// The closure of the packages `tool_dirs` belong to.
    pub(super) tool_closure: Vec<String>,
    /// Whether linked outputs carry a GNU build ID, which stdenv's
    /// `separateDebugInfo` needs to file their debug info by.
    pub(super) link_build_id: bool,
    /// `RUSTC_LINKER` for a build script whose `TARGET` is the cross target,
    /// set when `CARGO_TARGET_<TRIPLE>_LINKER` configures that linker.
    pub(super) target_linker: Option<String>,
    /// The closure of `target_linker`.
    pub(super) target_linker_closure: Vec<String>,
    /// The linker Cargo's configuration sets for the host triple, which
    /// Cargo gives to every unit built for the host, and to every unit of a
    /// build without a cross target.
    pub(super) host_linker: Option<String>,
    /// The closure of `host_linker`.
    pub(super) host_linker_closure: Vec<String>,
    /// Each tool a `-fuse-ld=` among the units' rustflags names, with its
    /// closure.
    pub(super) link_tools: Vec<(LinkTool, Vec<String>)>,
    /// The `bin` directories of `linkerInputs` and what they propagate,
    /// which every linking unit has on `PATH`.
    pub(super) linker_input_dirs: Vec<String>,
    /// The closure of the packages `linker_input_dirs` belong to.
    pub(super) linker_input_closure: Vec<String>,
}

impl CargoContext {
    /// The configured linker Cargo names to `unit`'s build script as
    /// `RUSTC_LINKER`.
    fn linker_for(&self, unit: &NixUnit) -> Option<&str> {
        if unit.for_host {
            self.host_linker.as_deref()
        } else {
            self.target_linker.as_deref()
        }
    }

    /// The closure of `linker_for`.
    fn linker_closure_for(&self, unit: &NixUnit) -> &[String] {
        if unit.for_host {
            &self.host_linker_closure
        } else {
            &self.target_linker_closure
        }
    }

    /// The tools `unit`'s own rustflags name through `-fuse-ld=`. The
    /// lookup of `ld.<name>` holds for an ELF target, so a unit built for a
    /// cross target of another object format has none.
    fn link_tools_for<'a>(
        &'a self,
        unit: &NixUnit,
        target: &TargetConfig,
    ) -> impl Iterator<Item = &'a (LinkTool, Vec<String>)> {
        let elf = unit.for_host || !(target.is_msvc() || target.target_triple.contains("apple"));
        let values = if elf {
            super::link_tools::fuse_ld_values(&unit.profile.rustflags)
        } else {
            Vec::new()
        };
        self.link_tools
            .iter()
            .filter(move |(tool, _)| values.contains(&tool.value))
    }

    /// `PATH` of a unit that links: the C compiler's directory, then the
    /// directory of each tool its link names, then those of `linkerInputs`.
    /// The other tools of `nativeBuildInputs` stay out, so a change to them
    /// leaves the unit's derivation alone.
    fn link_path(&self, cc_bin_dir: &str, unit: &NixUnit, target: &TargetConfig) -> String {
        let mut dirs = vec![cc_bin_dir];
        let named = self
            .link_tools_for(unit, target)
            .filter_map(|(tool, _)| tool.bin_dir.as_deref());
        for dir in named.chain(self.linker_input_dirs.iter().map(String::as_str)) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs.join(":")
    }

    /// The store paths a linking `unit` needs for its link beyond the C
    /// compiler: the configured linker, each tool its link names, and
    /// `linkerInputs`, with their closures.
    fn link_closure(&self, unit: &NixUnit, target: &TargetConfig) -> Vec<String> {
        let linker: &[String] = if unit.for_host {
            &self.host_linker_closure
        } else {
            &[]
        };
        let named = self
            .link_tools_for(unit, target)
            .flat_map(|(_, closure)| closure.iter().cloned());
        linker
            .iter()
            .cloned()
            .chain(named)
            .chain(self.linker_input_closure.iter().cloned())
            .collect()
    }
}

/// Variables Cargo gives rustc for a test target but not the test binary
/// when it runs.
const COMPILE_ONLY_VARS: &[&str] = &[
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_TARGET_TMPDIR",
    "CARGO_PRIMARY_PACKAGE",
];

/// Shell fragment that records what a test binary needs from Cargo when it
/// runs. `$out/schnee-test-env` holds the variables `cargo test` sets, as
/// NUL-separated `NAME=value` entries read from this unit's own environment,
/// so they carry the values rustc saw. `$out/schnee-test-package-dir` holds
/// the package's directory relative to the project root, in which the
/// runner runs the binary.
fn test_runtime_env_fragment(
    unit: &NixUnit,
    src_store: &str,
    config_env_names: &[String],
    coreutils_bin_dir: &str,
) -> String {
    let mut names: Vec<String> = Vec::new();
    names.extend(
        unit.cargo_envs
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| !COMPILE_ONLY_VARS.contains(&k.as_str())),
    );
    names.extend(
        [
            "CARGO",
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "OUT_DIR",
        ]
        .map(String::from),
    );
    names.extend(
        unit.bin_exes
            .iter()
            .map(|(name, _)| format!("CARGO_BIN_EXE_{name}")),
    );
    let package_dir = unit
        .manifest_dir
        .strip_prefix(src_store)
        .unwrap_or("")
        .trim_start_matches('/');
    let quoted = |names: &[String]| {
        names
            .iter()
            .map(|n| shell_quote(n))
            .collect::<Vec<_>>()
            .join(" ")
    };
    // Later entries win, so the order is Cargo's: the `[env]` table, then
    // the build script's `cargo::rustc-env` pairs with their store paths as
    // the build script wrote them, then Cargo's own variables.
    format!(
        r#"{{ for _n in {config}; do if _v=$({printenv} "$_n"); then printf '%s=%s\0' "$_n" "$_v"; fi; done; [ ${{#_rt_orig[@]}} -eq 0 ] || printf '%s\0' "${{_rt_orig[@]}}"; for _n in {names}; do if _v=$({printenv} "$_n"); then printf '%s=%s\0' "$_n" "$_v"; fi; done; }} > $out/schnee-test-env && printf '%s' {dir} > $out/schnee-test-package-dir && "#,
        config = quoted(config_env_names),
        names = quoted(&names),
        printenv = shell_quote(&format!("{coreutils_bin_dir}/printenv")),
        dir = shell_quote(package_dir),
    )
}

/// The linker rustc gets for a unit that links for the cross target.
pub(super) fn target_linker(target: &TargetConfig, cc_bin_dir: &str) -> String {
    if target.is_msvc() {
        format!("{}/lld-link", cc_bin_dir)
    } else {
        format!("{}/{}-gcc", cc_bin_dir, target.target_triple)
    }
}

/// Build the derivation JSON for a single unit.
#[allow(clippy::too_many_arguments)]
pub(super) fn construct_derivation(
    units: &[NixUnit],
    idx: usize,
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
    bash_path: &str,
    // Store root containing `bash_path`'s binary.  Must be in `inputSrcs`
    // so the sandbox bind-mounts the builder; see `util::which_bash`.
    bash_store: &str,
    rustc_path: &str,
    rustdoc_path: &str,
    proc_macro_rlib: &str,
    resolved_sysroot: &str,
    mkdir_path: &str,
    coreutils_store: &str,
    cc_bin_dir: &str,
    cc_closure: &[String],
    system: &str,
    rustc_closure: &[String],
    pkg_config_bin: &Option<String>,
    pkg_config_path: &str,
    sys_build_closure: &[String],
    target: &TargetConfig,
    cfg_envs: &[(String, String)],
    host_cfg_envs: &[(String, String)],
    custom_sys_env: &[(String, String)],
    // Packages whose build scripts `[workspace.metadata.schnee]
    // pkg-config-packages` lets reach pkg-config.
    pkg_config_packages: &[String],
    passthru_envs: &[(String, String)],
    native_lib_dirs: &[String],
    native_lib_closure: &[String],
    src_store: &str,
    document_private_items: bool,
    passthru_closure: &[String],
    // When `Some`, swap rustc for clippy-driver on local (workspace) compile
    // units.  Dep units keep using rustc so their per-unit derivations stay
    // byte-identical to a regular check / build run.
    clippy_path: Option<&str>,
    // clippy-driver's nix store closure.  Only added to inputSrcs of units
    // that actually use clippy_path so dep units are unaffected.
    clippy_closure: &[String],
    // Lint args forwarded to clippy-driver after the rustc command line.
    // Only applied to units that actually run clippy so dep-unit derivation
    // hashes stay stable when the caller toggles deny-warnings on or off.
    clippy_lint_args: &[String],
    // `--remap-path-prefix` rules to inject into every compile unit's rustc
    // command line.  Each pair is `(src_relative, replacement)` where
    // `src_relative` is interpreted relative to `src_store` — empty string
    // remaps the project-src root itself.  Sorted shortest-first inside
    // `build_compile_script` so rustc's "last matching wins" rule resolves
    // longer (more specific) entries on top of shorter ones.
    path_prefix_remaps: &[(String, String)],
    // Store paths of caller-supplied setup scripts, in rule order, sourced
    // into the unit's sandbox right before the driver / build-script
    // invocation.  Empty for units no rule matches, keeping those units'
    // derivations byte-identical to a run without rules.  The paths land
    // in `inputSrcs` via the `collect_store_paths` scan of the script
    // text, so the scripts and their reference closures are mounted with
    // no extra plumbing.
    setup_scripts: &[String],
    references: &Policy<'_>,
    cargo_context: &CargoContext,
) -> Result<serde_json::Value> {
    let unit = &units[idx];
    let coreutils_bin_dir = format!("{}/bin", coreutils_store);
    let contract = super::references::contract(unit, references)?;
    let check = super::references::check_fragment(references.tool_drv, target, &contract)?;
    let rustc_remaps = rustc_remaps(unit, dep_drv_map, src_store, resolved_sysroot)?;

    // Decide whether this unit should be linted.  Doc and BuildScriptRun
    // are excluded — Doc runs rustdoc, BuildScriptRun executes a binary.
    // Only local (workspace) units swap; deps keep their cached rustc drvs.
    let use_clippy = clippy_path.is_some()
        && unit.is_local
        && !matches!(unit.kind, UnitKind::Doc | UnitKind::BuildScriptRun);
    let effective_rustc = if use_clippy {
        clippy_path.unwrap()
    } else {
        rustc_path
    };

    let pkg_config = reads_pkg_config(unit, units, key_to_idx, pkg_config_packages);
    let config_env_names: Vec<String> = cargo_context
        .config_env
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    // Bash cannot export a name such as `CARGO_BIN_EXE_my-tool`, but it
    // passes one it inherits on to the compiler or build script, so such
    // variables are set on the derivation itself.
    let (passthru_exports, passthru_inherited): (Vec<_>, Vec<_>) = passthru_envs
        .iter()
        .cloned()
        .partition(|(name, _)| is_shell_name(name));
    let script = match unit.kind {
        UnitKind::BuildScriptRun => build_run_script(
            &c_remaps(
                unit,
                dep_drv_map,
                [
                    cc_closure,
                    if pkg_config { sys_build_closure } else { &[] },
                    passthru_closure,
                ],
                vendored_crates_read_by(unit, units, key_to_idx),
            )?,
            unit,
            units,
            key_to_idx,
            dep_drv_map,
            mkdir_path,
            coreutils_store,
            rustc_path,
            cc_bin_dir,
            if pkg_config { pkg_config_bin } else { &None },
            if pkg_config { pkg_config_path } else { "" },
            target,
            cfg_envs,
            host_cfg_envs,
            custom_sys_env,
            &passthru_exports,
            src_store,
            setup_scripts,
            cargo_context,
        )?,
        UnitKind::Doc => build_doc_script(
            unit,
            units,
            key_to_idx,
            dep_drv_map,
            rustdoc_path,
            resolved_sysroot,
            &coreutils_bin_dir,
            target,
            document_private_items,
            &rustc_remaps,
            path_prefix_remaps,
            src_store,
            setup_scripts,
        )?,
        _ => build_compile_script(
            unit,
            units,
            key_to_idx,
            dep_drv_map,
            effective_rustc,
            proc_macro_rlib,
            resolved_sysroot,
            &coreutils_bin_dir,
            cc_bin_dir,
            target,
            native_lib_dirs,
            if use_clippy { clippy_lint_args } else { &[] },
            &rustc_remaps,
            path_prefix_remaps,
            src_store,
            &config_env_names,
            cargo_context,
            setup_scripts,
            &check,
        )?,
    };

    // env
    let mut env = serde_json::Map::new();
    env.insert(
        "out".into(),
        serde_json::Value::String(self_placeholder("out")),
    );
    if unit.kind != UnitKind::BuildScriptRun
        && let Some(cargo) = &cargo_context.cargo
    {
        env.insert("CARGO".into(), serde_json::Value::String(cargo.clone()));
    }
    // The script exports every variable Cargo sets, so those replace an
    // `[env]` value of the same name, as in Cargo.
    for (name, value) in &cargo_context.config_env {
        env.entry(name.clone())
            .or_insert(serde_json::Value::String(value.clone()));
    }
    env.insert(
        "preferLocalBuild".into(),
        serde_json::Value::String("1".into()),
    );
    // Set on every machine, so that a unit keeps one derivation path whether
    // or not the daemon that builds it knows the attribute.  A Nix without
    // the `jobserver` experimental feature passes it through as a plain
    // environment variable.
    if joins_jobserver(unit, units, key_to_idx) {
        env.insert("__jobserver".into(), serde_json::Value::String("1".into()));
    }
    match &contract {
        Contract::Allowed(allowed) => {
            env.insert(
                "allowedReferences".into(),
                serde_json::Value::String(allowed.join(" ")),
            );
        }
        Contract::Linked(allowed) => {
            env.insert(
                "schneeRuntimeReferences".into(),
                serde_json::Value::String(allowed.join(" ")),
            );
        }
        Contract::Unchecked => {}
    }
    let inherited = match unit.kind {
        UnitKind::BuildScriptRun => passthru_inherited,
        _ => bin_exe_envs(unit, units, key_to_idx, dep_drv_map, target)?,
    };
    for (name, value) in inherited {
        env.insert(name, serde_json::Value::String(value));
    }

    // inputDrvs
    let mut input_drvs = serde_json::Map::new();
    for (_ext_name, dep_key) in &unit.dep_extern {
        if let Some(drv) = dep_drv_map.get(dep_key) {
            input_drvs
                .entry(drv.clone())
                .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
        }
    }
    for dep_key in &unit.all_dep_keys {
        if let Some(drv) = dep_drv_map.get(dep_key) {
            input_drvs
                .entry(drv.clone())
                .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
        }
    }
    if let Some(ref bs_key) = unit.build_script_dep
        && let Some(drv) = dep_drv_map.get(bs_key)
    {
        input_drvs
            .entry(drv.clone())
            .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
    }
    if let Some(ref bs_compile_key) = unit.build_script_compile_key
        && let Some(drv) = dep_drv_map.get(bs_compile_key)
    {
        input_drvs
            .entry(drv.clone())
            .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
    }
    for dep_key in unit.bin_exes.iter().filter_map(|(_, k)| k.as_ref()) {
        if let Some(drv) = dep_drv_map.get(dep_key) {
            input_drvs
                .entry(drv.clone())
                .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
        }
    }
    // Links deps (other BuildScriptRun units this depends on for DEP_* env vars)
    for (dep_key, _links_name) in &unit.links_dep_keys {
        if let Some(drv) = dep_drv_map.get(dep_key) {
            input_drvs
                .entry(drv.clone())
                .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
        }
    }
    if contract != Contract::Unchecked {
        input_drvs
            .entry(references.tool_drv.to_string())
            .or_insert_with(|| serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}));
    }
    // For linking: add every build-script-run output whose link directives
    // this unit replays.  The script builder walks the same set, so an output
    // that cannot change the compiler invocation is not an input either.
    if unit.needs_linker && unit.kind != UnitKind::BuildScriptRun {
        for bs_key in linked_build_script_keys(unit, units, key_to_idx) {
            if let Some(drv) = dep_drv_map.get(bs_key) {
                input_drvs.entry(drv.clone()).or_insert_with(
                    || serde_json::json!({"dynamicOutputs": {}, "outputs": ["out"]}),
                );
            }
        }
    }

    // inputSrcs — include tool closures and paths referenced by the script
    let mut input_srcs: HashSet<String> = HashSet::new();
    // Rustc closure includes rust-std (needed for sysroot libs like libproc_macro)
    for path in rustc_closure {
        input_srcs.insert(path.clone());
    }
    if cargo_context.cargo.is_some() {
        input_srcs.extend(cargo_context.cargo_closure.iter().cloned());
    }
    input_srcs.extend(cargo_context.config_env_store.iter().cloned());
    if unit.kind == UnitKind::BuildScriptRun {
        input_srcs.extend(cargo_context.rustdoc_closure.iter().cloned());
        input_srcs.extend(cargo_context.tool_closure.iter().cloned());
        if cargo_context.linker_for(unit).is_some() {
            input_srcs.extend(cargo_context.linker_closure_for(unit).iter().cloned());
        }
    } else if unit.needs_linker {
        input_srcs.extend(cargo_context.link_closure(unit, target));
    }
    // clippy-driver's closure is added only to local units that actually run
    // clippy.  Adding it unconditionally would invalidate dep unit caches.
    if use_clippy {
        for path in clippy_closure {
            input_srcs.insert(path.clone());
        }
    }
    input_srcs.insert(coreutils_store.to_string());
    // The builder shells out via `bash_path`; its containing store root
    // must be bind-mounted into the sandbox or the build fails before any
    // user code runs.
    input_srcs.insert(bash_store.to_string());

    if unit.needs_linker || unit.kind == UnitKind::BuildScriptRun {
        for path in cc_closure {
            input_srcs.insert(path.clone());
        }
    }
    if pkg_config {
        for path in sys_build_closure {
            input_srcs.insert(path.clone());
        }
    }
    if links_for_target(unit, target) {
        for path in native_lib_closure {
            input_srcs.insert(path.clone());
        }
    }

    input_srcs.extend(vendored_crates_read_by(unit, units, key_to_idx));
    // passthruEnv values may reference store paths whose closures must be
    // available in build-script-run sandboxes (e.g. LIBCLANG_PATH).
    if unit.kind == UnitKind::BuildScriptRun {
        for path in passthru_closure {
            input_srcs.insert(path.clone());
        }
    }

    collect_store_paths(&script, &mut input_srcs);

    let mut input_srcs_vec: Vec<String> = input_srcs.into_iter().collect();
    input_srcs_vec.sort();

    let args = super::execve::bash_args(script, &input_drvs, &mut env)?;

    Ok(serde_json::json!({
        "name": unit.drv_name,
        "system": system,
        "builder": bash_path,
        "args": args,
        "env": env,
        "inputDrvs": input_drvs,
        "inputSrcs": input_srcs_vec,
        "outputs": { "out": { "hashAlgo": "sha256", "method": "nar" } }
    }))
}

/// Whether Bash accepts `name` in `export`.
fn is_shell_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `CARGO_BIN_EXE_<name>` for each binary in `unit.bin_exes`. A linked
/// binary is named by its path in its unit's output. One this plan does not
/// link gets the `placeholder:<name>` value Cargo gives it in a check, so
/// that `env!` still compiles.
fn bin_exe_envs(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
    target: &TargetConfig,
) -> Result<Vec<(String, String)>> {
    let exe_suffix = if target.is_windows() { ".exe" } else { "" };
    unit.bin_exes
        .iter()
        .map(|(name, key)| {
            let linked = key.as_ref().and_then(|k| Some((k, dep_drv_map.get(k)?)));
            let value = match linked {
                Some((key, drv)) => format!(
                    "{}/{}{exe_suffix}",
                    downstream_placeholder(drv, "out")?,
                    units[key_to_idx[key]].output_lib_filename(),
                ),
                None => format!("placeholder:{name}"),
            };
            Ok((format!("CARGO_BIN_EXE_{name}"), value))
        })
        .collect()
}

/// The inputs rustc or rustdoc may name in `unit`'s output: its sources,
/// the sysroot whose `rust-src` component the standard library's debug
/// info points into, and the build script output `include!` reads from.
/// Dependency outputs are left out, because only the linker sees them.
fn rustc_remaps(
    unit: &NixUnit,
    dep_drv_map: &HashMap<String, String>,
    src_store: &str,
    sysroot: &str,
) -> Result<Vec<Remap>> {
    let store_dir = super::store_paths::store_dir();
    let mut remaps: Vec<Remap> = [src_store, &unit.manifest_dir, &unit.source_file, sysroot]
        .into_iter()
        .filter_map(|p| super::store_paths::store_path_of(p, &store_dir))
        .filter_map(Remap::store)
        .collect();
    if let Some(drv) = unit
        .build_script_dep
        .as_ref()
        .and_then(|k| dep_drv_map.get(k))
    {
        remaps.push(Remap::output_of(drv)?);
    }
    Ok(normalised(remaps))
}

/// The inputs a C or C++ compiler run by `unit`, a build script run, may
/// name in its objects: the toolchain and the headers of `closures`, the
/// crates the script reads, the outputs of the build scripts it takes
/// `DEP_*` variables from, and its own `OUT_DIR`.
fn c_remaps<const N: usize>(
    unit: &NixUnit,
    dep_drv_map: &HashMap<String, String>,
    closures: [&[String]; N],
    vendored: HashSet<String>,
) -> Result<Vec<Remap>> {
    let mut remaps: Vec<Remap> = closures
        .into_iter()
        .flatten()
        .map(String::as_str)
        .chain(vendored.iter().map(String::as_str))
        .filter_map(Remap::store)
        .collect();
    for (key, _) in &unit.links_dep_keys {
        if let Some(drv) = dep_drv_map.get(key) {
            remaps.push(Remap::output_of(drv)?);
        }
    }
    remaps.push(Remap::own_output(unit));
    Ok(normalised(remaps))
}

/// Build the `--remap-path-prefix` argument tokens for a unit.
///
/// `path_prefix_remaps` are `(src_relative, replacement)` pairs expressed
/// relative to the *project-src* root, so callers need not know the build's
/// content-addressed hash. `src_store` is the unit's actual source store,
/// which `assign_per_crate_src_stores` shapes like the project.
///
/// rustc resolves overlapping remaps "last matching wins", so emit shortest
/// `src_relative` first and let longer (more specific) entries override.
///
fn remap_args(path_prefix_remaps: &[(String, String)], src_store: &str) -> Vec<String> {
    let mut sorted: Vec<&(String, String)> = path_prefix_remaps.iter().collect();
    sorted.sort_by_key(|(src_relative, _)| src_relative.len());
    let mut out = Vec::new();
    for (src_relative, replacement) in sorted {
        let from = if src_relative.is_empty() {
            src_store.to_string()
        } else {
            format!("{}/{}", src_store, src_relative)
        };
        out.push("--remap-path-prefix".into());
        out.push(shell_quote(&format!("{}={}", from, replacement)));
    }
    out
}

/// Shell fragment sourcing each caller-supplied setup script in rule
/// order, with `SCHNEE_AUX_DIR` — the unit's auxiliary output channel —
/// exported first.  Callers place it after the cargo env exports and the
/// `mkdir` that creates `$out`, immediately before the driver invocation,
/// so a script's exports persist into the driver and an EXIT trap it sets
/// fires after the work completes.  Empty when no rule matched, keeping
/// non-matching units byte-identical to a run without rules.
fn setup_source_fragment(setup_scripts: &[String]) -> String {
    if setup_scripts.is_empty() {
        return String::new();
    }
    let mut s = String::from("export SCHNEE_AUX_DIR=$out/schnee-aux && ");
    for script in setup_scripts {
        s.push_str(&format!(". {} && ", shell_quote(script)));
    }
    s
}

/// `--target` for a target unit of a cross build. Host units, which are
/// proc macros, build scripts and their dependencies, take no `--target`.
fn target_args(unit: &NixUnit, target: &TargetConfig) -> Vec<String> {
    if target.is_cross() && !unit.for_host {
        vec!["--target".into(), target.target_triple.clone()]
    } else {
        Vec::new()
    }
}

/// Whether `unit` links an artefact for the target, which is what the
/// native library directories are for. Build scripts and proc macros link
/// for the host, and a native build marks every unit as a host unit.
fn links_for_target(unit: &NixUnit, target: &TargetConfig) -> bool {
    unit.needs_linker
        && unit.kind != UnitKind::BuildScriptCompile
        && !is_proc_macro(unit)
        && !(target.is_cross() && unit.for_host)
}

fn is_proc_macro(unit: &NixUnit) -> bool {
    unit.crate_types.iter().any(|ct| ct == "proc-macro")
}

/// `--crate-type` for each crate type of `unit`. A proc-macro crate also
/// needs `--extern proc_macro`, because the sysroot `proc_macro` crate is
/// only in scope when passed explicitly.
fn crate_type_args(unit: &NixUnit) -> Vec<String> {
    let mut parts: Vec<String> = unit
        .crate_types
        .iter()
        .flat_map(|ct| ["--crate-type".to_string(), ct.clone()])
        .collect();
    if is_proc_macro(unit) {
        parts.push("--extern".into());
        parts.push("proc_macro".into());
    }
    parts
}

/// `--extern` for each direct dependency and `-L dependency=` for each
/// transitive one, pointing at the outputs of their derivations.
fn dep_args(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for (extern_name, dep_key) in &unit.dep_extern {
        if let Some(dep_drv) = dep_drv_map.get(dep_key) {
            let dep_unit = &units[key_to_idx[dep_key]];
            let placeholder = downstream_placeholder(dep_drv, "out")?;
            let filename = dep_unit.output_lib_filename();
            parts.push("--extern".into());
            parts.push(format!("{}={}/{}", extern_name, placeholder, filename));
        } else {
            tracing::warn!(
                "dep_drv_map miss for {}: --extern {} (key {}) will be OMITTED",
                unit.key,
                extern_name,
                dep_key,
            );
        }
    }
    for dep_key in &unit.all_dep_keys {
        if let Some(dep_drv) = dep_drv_map.get(dep_key) {
            let placeholder = downstream_placeholder(dep_drv, "out")?;
            parts.push("-L".into());
            parts.push(format!("dependency={}", placeholder));
        }
    }
    Ok(parts)
}

/// Build the shell script for a regular compilation or build-script compilation.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_compile_script(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
    rustc_path: &str,
    _proc_macro_rlib: &str,
    resolved_sysroot: &str,
    coreutils_bin_dir: &str,
    cc_bin_dir: &str,
    target: &TargetConfig,
    native_lib_dirs: &[String],
    // Extra rustc / clippy-driver flags appended after every other
    // arg.  Used to forward post-`--` clippy lint flags such as
    // `--deny warnings`; empty for normal compile units.
    extra_rustc_args: &[String],
    // Inputs rustc reports under hash-free paths, see `rustc_remaps`.
    remaps: &[Remap],
    // `--remap-path-prefix` rules.  See `construct_derivation` doc.
    path_prefix_remaps: &[(String, String)],
    // Project-src store path; remaps with `src_relative = ""` rewrite this
    // root, longer entries rewrite subdirectories.
    src_store: &str,
    // Names of the `[env]` table, which a test binary sees when it runs.
    config_env_names: &[String],
    tools: &CargoContext,
    // Matched setup script store paths.  See `construct_derivation` doc.
    setup_scripts: &[String],
    // Runs `schnee-refs` once rustc succeeds, empty for an unchecked unit.
    check: &str,
) -> Result<String> {
    let mut parts = vec![
        // Source file
        shell_quote(&unit.source_file),
        // --sysroot pointing to the rustc toolchain root. This makes the sysroot
        // explicit rather than relying on rustc deriving it from its binary path,
        // which may not work reliably in Nix sandboxes.
        "--sysroot".into(),
        resolved_sysroot.to_string(),
        // --crate-name
        "--crate-name".into(),
        unit.crate_name.clone(),
        // --edition
        "--edition".into(),
        unit.edition.clone(),
    ];

    let target_flags = target_args(unit, target);
    if !target_flags.is_empty() {
        parts.extend(target_flags);
        // Explicitly tell rustc which linker to use for the target.
        if unit.needs_linker {
            parts.push("-C".into());
            parts.push(format!("linker={}", target_linker(target, cc_bin_dir)));
            if target.is_msvc() {
                // Statically link the MSVC CRT — the runtime DLLs
                // (vcruntime140.dll, ucrtbase.dll) aren't available when
                // cross-compiling from Linux.
                parts.push("-C".into());
                parts.push("target-feature=+crt-static".into());
            }
        }
    } else if unit.needs_linker
        && let Some(linker) = &tools.host_linker
    {
        parts.push("-C".into());
        parts.push(format!("linker={}", shell_quote(linker)));
    }
    if tools.link_build_id && unit.needs_linker && !target.is_msvc() {
        parts.push("-C".into());
        parts.push("link-arg=-Wl,--build-id".into());
    }
    if links_for_target(unit, target) {
        for lib_dir in native_lib_dirs {
            parts.push("-L".into());
            parts.push(format!("native={}", lib_dir));
        }
    }

    let is_proc_macro = is_proc_macro(unit);
    parts.extend(crate_type_args(unit));
    // Matches Cargo, which links proc macros against a dynamic libstd.
    if is_proc_macro {
        parts.push("-C".into());
        parts.push("prefer-dynamic".into());
    }

    // --test for test harness units (test and bench both use
    // CompileMode::Test) AND for any Check unit pulled in via
    // `--all-targets` whose mode is `CompileMode::Check { test: true }`
    // — integration tests need rustc to synthesise a `main` and the
    // harness even in check/clippy intent.
    if unit.kind == UnitKind::TestCompile || unit.compile_test {
        parts.push("--test".into());
    }

    // --emit: check units emit metadata only (no codegen/link),
    // proc-macro crates don't emit metadata (matching cargo).  Nothing
    // reads dep-info, which lists every input by its store path.
    parts.push("--emit".into());
    if unit.kind == UnitKind::Check {
        parts.push("metadata".into());
    } else if is_proc_macro {
        parts.push("link".into());
    } else {
        parts.push("metadata,link".into());
    }

    // --out-dir $out
    parts.push("--out-dir".into());
    parts.push("$out".into());

    // --cfg feature="X"
    for feat in &unit.features {
        parts.push("--cfg".into());
        parts.push(shell_quote(&format!("feature=\"{}\"", feat)));
    }

    // --cap-lints allow for dependency crates (matches cargo behavior)
    if !unit.is_local {
        parts.push("--cap-lints".into());
        parts.push("allow".into());
    }

    // Emit JSON diagnostics with ANSI colors pre-baked by rustc.
    // cargo-schnee parses these and renders via cargo's Shell::print_ansi_stderr().
    // The artifact notices mark when the `.rmeta` is written, which a build
    // profile shows inside the unit's span, and the renderer skips them.
    parts.push("--error-format=json".into());
    parts.push(JSON_FLAGS.into());

    // -C extra-filename and -C metadata
    parts.push("-C".into());
    parts.push(format!("extra-filename={}", unit.extra_filename));
    parts.push("-C".into());
    // metadata = extra_filename without leading dash
    parts.push(format!("metadata={}", &unit.extra_filename[1..]));

    parts.extend(unit.profile.rustc_args.iter().cloned());
    parts.extend(unit.profile.rustflags.iter().map(|f| shell_quote(f)));
    if unit.pipeline == PipelineRole::Metadata {
        parts.push("-Z".into());
        parts.push("no-codegen".into());
    }

    parts.extend(dep_args(unit, units, key_to_idx, dep_drv_map)?);

    // `--remap-path-prefix`: rewrite source paths in diagnostics, debug
    // info, and macro expansions.  Each `(src_relative, replacement)` is
    // interpreted relative to `src_store` so callers don't have to know the
    // per-build content-addressed hash; empty `src_relative` rewrites the
    // project-src root itself.  rustc resolves multiple remaps with
    // "last matching wins" — sort shortest-first so longer (more specific)
    // entries override shorter ones for paths that match both.  The
    // caller's rules come after the hash-free ones so they win.
    parts.extend(super::references::rustc_args(remaps));
    parts.extend(remap_args(path_prefix_remaps, src_store));

    // Caller-supplied flags forwarded to clippy-driver (or rustc).  For
    // clippy units this is e.g. `["--deny", "warnings"]` from
    // `cargo schnee clippy -- --deny warnings`; empty for regular
    // compile units.  Appended last so the deny level applies on top of
    // any allow level set by earlier flags.
    for arg in extra_rustc_args {
        parts.push(shell_quote(arg));
    }

    // Build the script
    let mut script = String::new();

    // PATH for linker
    if unit.needs_linker {
        script.push_str(&format!(
            "export PATH={} && ",
            shell_quote(&tools.link_path(cc_bin_dir, unit, target))
        ));
    }

    // Initialize EXTRA_ARGS for build script directives
    // A `cargo:rustc-env` name Bash cannot export reaches the compiler
    // through `env` from `_bs_env`.
    script.push_str(&format!(
        r#"EXTRA_ARGS="" && _bs_env=() && declare -A _env_fd=() && _next_fd={} && "#,
        super::references::RUSTC_ENV_FD_BASE
    ));
    if unit.kind == UnitKind::TestCompile {
        script.push_str(r#"_rt_orig=() && "#);
    }

    // Parse build script output if we depend on one
    if let Some(ref bs_key) = unit.build_script_dep
        && let Some(bs_drv) = dep_drv_map.get(bs_key)
    {
        let bs_placeholder = downstream_placeholder(bs_drv, "out")?;
        let link_lib = if unit.passes_link_libs {
            r#"cargo:rustc-link-lib=*) EXTRA_ARGS="$EXTRA_ARGS -l ${line#cargo:rustc-link-lib=}" ;; "#
        } else {
            ""
        };
        // Read cargo: directives from own build script output
        script.push_str(&format!(
            r#"export OUT_DIR={ph}/out_dir && if [ -f {ph}/output ]; then while IFS= read -r line; do case "$line" in cargo:rustc-cfg=*) EXTRA_ARGS="$EXTRA_ARGS --cfg ${{line#cargo:rustc-cfg=}}" ;; cargo:rustc-env=*) {env_case};; {link_lib}cargo:rustc-link-search=*) EXTRA_ARGS="$EXTRA_ARGS -L ${{line#cargo:rustc-link-search=}}" ;; esac; done < {ph}/output; fi && "#,
            ph = bs_placeholder,
            env_case = super::references::rustc_env_case(
                &super::store_paths::store_dir(),
                unit.kind == UnitKind::TestCompile,
            ),
        ));
    }

    // For linking: read `cargo:rustc-link-search` from the transitive
    // dependencies of this unit's own compile kind, which is the set cargo
    // propagates to the final linker invocation.
    if unit.needs_linker {
        for bs_key in linked_build_script_keys(unit, units, key_to_idx) {
            if let Some(bs_drv) = dep_drv_map.get(bs_key) {
                let bs_placeholder = downstream_placeholder(bs_drv, "out")?;
                script.push_str(&format!(
                    r#"if [ -f {ph}/output ]; then while IFS= read -r line; do case "$line" in cargo:rustc-link-search=*) EXTRA_ARGS="$EXTRA_ARGS -L ${{line#cargo:rustc-link-search=}}" ;; esac; done < {ph}/output; fi && "#,
                    ph = bs_placeholder,
                ));
            }
        }
    }

    // Set cargo env vars
    for (k, v) in &unit.cargo_envs {
        script.push_str(&format!("export {}={} && ", k, shell_quote(v)));
    }
    // A test binary bakes in `test_manifest_dir()`, which the test runner
    // later points at the writable checkout. Here it resolves to the store
    // path for rustc and the proc macros it loads.
    let test_manifest_path;
    let manifest_dir_for_compile = if unit.kind == UnitKind::TestCompile {
        test_manifest_path = test_manifest_dir();
        script.push_str(&format!(
            "exec {TEST_MANIFEST_DIR_FD}<{} && ",
            shell_quote(&unit.manifest_dir),
        ));
        &test_manifest_path
    } else {
        &unit.manifest_dir
    };
    script.push_str(&format!(
        "export CARGO_MANIFEST_DIR={} && ",
        shell_quote(manifest_dir_for_compile)
    ));
    script.push_str(&format!(
        "export CARGO_MANIFEST_PATH={}/Cargo.toml && ",
        shell_quote(manifest_dir_for_compile)
    ));

    let mkdir_path = format!("{}/mkdir", coreutils_bin_dir);
    // The mkdir stays ahead of the setup hook so `$out` (and thereby
    // SCHNEE_AUX_DIR's parent) exists before the first script sources.
    script.push_str(&format!("{} -p $out && ", shell_quote(&mkdir_path)));
    if unit.kind == UnitKind::TestCompile {
        script.push_str(&test_runtime_env_fragment(
            unit,
            src_store,
            config_env_names,
            coreutils_bin_dir,
        ));
    }
    script.push_str(&setup_source_fragment(setup_scripts));
    if unit.pipeline != PipelineRole::Off {
        script.push_str("export RUSTC_BOOTSTRAP=1 && ");
    }
    // `$out/diagnostics` keeps rustc's `stderr` for replay on cached builds.
    // `tee` also passes each line on as rustc writes it, because the build
    // log's timestamps are what a profile reads the `rmeta` notification of
    // `--json=artifacts` from.  rustc's `stdout` goes around the pipe on
    // descriptor 3.
    script.push_str(&format!(
        "{{ {} \"${{_bs_env[@]}}\" {} {} $EXTRA_ARGS 2>&1 1>&3 3>&- | {} $out/diagnostics >&2 3>&-; __rs=${{PIPESTATUS[0]}}; }} 3>&1; ",
        shell_quote(&format!("{coreutils_bin_dir}/env")),
        shell_quote(rustc_path),
        parts.join(" "),
        shell_quote(&format!("{}/tee", coreutils_bin_dir)),
    ));
    // `-Z no-codegen` still writes an `.rlib` without object code.  A
    // consumer resolving a transitive crate through `-L dependency=` could
    // pick it over the `.rmeta`, so it must not reach `$out`.
    if unit.pipeline == PipelineRole::Metadata {
        script.push_str(&format!(
            "{} -f $out/lib{}{}.rlib; ",
            shell_quote(&format!("{}/rm", coreutils_bin_dir)),
            unit.crate_name,
            unit.extra_filename,
        ));
    }
    script.push_str(check);
    script.push_str("exit $__rs");

    Ok(script)
}

/// Build the shell script for a rustdoc documentation derivation.
#[allow(clippy::too_many_arguments)]
fn build_doc_script(
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
    rustdoc_path: &str,
    resolved_sysroot: &str,
    coreutils_bin_dir: &str,
    target: &TargetConfig,
    document_private_items: bool,
    remaps: &[Remap],
    path_prefix_remaps: &[(String, String)],
    src_store: &str,
    // Matched setup script store paths.  See `construct_derivation` doc.
    setup_scripts: &[String],
) -> Result<String> {
    let mut parts = vec![
        // Source file
        shell_quote(&unit.source_file),
        // --sysroot
        "--sysroot".into(),
        resolved_sysroot.to_string(),
        // --crate-name
        "--crate-name".into(),
        unit.crate_name.clone(),
        // --edition
        "--edition".into(),
        unit.edition.clone(),
    ];

    // The dependencies of a target unit are compiled for the target, so
    // rustdoc must document it for the target too.
    parts.extend(target_args(unit, target));
    parts.extend(crate_type_args(unit));

    // --output: rustdoc writes HTML to this directory
    parts.push("--output".into());
    parts.push("$out/doc".into());

    // --cfg feature="X"
    for feat in &unit.features {
        parts.push("--cfg".into());
        parts.push(shell_quote(&format!("feature=\"{}\"", feat)));
    }

    // --cap-lints allow for dependency crates
    if !unit.is_local {
        parts.push("--cap-lints".into());
        parts.push("allow".into());
    }

    // JSON diagnostics
    parts.push("--error-format=json".into());
    parts.push(JSON_FLAGS.into());

    // --document-private-items if requested
    if document_private_items && unit.is_local {
        parts.push("--document-private-items".into());
    }

    // -C metadata (rustdoc uses this for cross-crate link stability)
    parts.push("-C".into());
    parts.push(format!("metadata={}", &unit.extra_filename[1..]));

    // `--remap-path-prefix`: rewrite source paths in rustdoc diagnostics so
    // they match the repo, same as the compile path. Without this, doc lints
    // surface raw `<store>/...` paths no downstream mapper can resolve.
    //
    // Unlike rustc, where `--remap-path-prefix` is stable, rustdoc gates the
    // flag behind `-Z unstable-options`. The pinned toolchain reports as
    // stable, so `RUSTC_BOOTSTRAP` is exported below to let rustdoc accept the
    // unstable flag. Only emit the gate when there are remaps to apply.
    let mut remap = super::references::rustc_args(remaps);
    remap.extend(remap_args(path_prefix_remaps, src_store));
    let needs_unstable_options = !remap.is_empty();
    if needs_unstable_options {
        parts.push("-Z".into());
        parts.push("unstable-options".into());
    }
    parts.extend(remap);
    parts.extend(unit.profile.rustdocflags.iter().map(|f| shell_quote(f)));

    parts.extend(dep_args(unit, units, key_to_idx, dep_drv_map)?);

    // Build the script
    let mut script = String::new();

    // Initialize EXTRA_ARGS for build script directives
    // A `cargo:rustc-env` name Bash cannot export reaches the compiler
    // through `env` from `_bs_env`.
    script.push_str(&format!(
        r#"EXTRA_ARGS="" && _bs_env=() && declare -A _env_fd=() && _next_fd={} && "#,
        super::references::RUSTC_ENV_FD_BASE
    ));

    // Let the stable-reporting toolchain accept the `-Z unstable-options`
    // gate that rustdoc requires for `--remap-path-prefix`.
    if needs_unstable_options {
        script.push_str("export RUSTC_BOOTSTRAP=1 && ");
    }

    // Parse build script output if we depend on one
    if let Some(ref bs_key) = unit.build_script_dep
        && let Some(bs_drv) = dep_drv_map.get(bs_key)
    {
        let bs_placeholder = downstream_placeholder(bs_drv, "out")?;
        script.push_str(&format!(
            r#"export OUT_DIR={ph}/out_dir && if [ -f {ph}/output ]; then while IFS= read -r line; do case "$line" in cargo:rustc-cfg=*) EXTRA_ARGS="$EXTRA_ARGS --cfg ${{line#cargo:rustc-cfg=}}" ;; cargo:rustc-env=*) {env_case};; esac; done < {ph}/output; fi && "#,
            ph = bs_placeholder,
            env_case = super::references::rustc_env_case(&super::store_paths::store_dir(), false),
        ));
    }

    // Set cargo env vars
    for (k, v) in &unit.cargo_envs {
        script.push_str(&format!("export {}={} && ", k, shell_quote(v)));
    }
    script.push_str(&format!(
        "export CARGO_MANIFEST_DIR={} && ",
        shell_quote(&unit.manifest_dir)
    ));
    script.push_str(&format!(
        "export CARGO_MANIFEST_PATH={}/Cargo.toml && ",
        shell_quote(&unit.manifest_dir)
    ));

    let mkdir_path = format!("{}/mkdir", coreutils_bin_dir);
    let cat_path = format!("{}/cat", coreutils_bin_dir);
    // The mkdir stays ahead of the setup hook so `$out` (and thereby
    // SCHNEE_AUX_DIR's parent) exists before the first script sources.
    script.push_str(&format!("{} -p $out/doc && ", shell_quote(&mkdir_path)));
    script.push_str(&setup_source_fragment(setup_scripts));
    script.push_str(&format!(
        "{} \"${{_bs_env[@]}}\" {} {}",
        shell_quote(&format!("{coreutils_bin_dir}/env")),
        shell_quote(rustdoc_path),
        parts.join(" "),
    ));

    // Append $EXTRA_ARGS and capture diagnostics
    script.push_str(&format!(
        " $EXTRA_ARGS 2>$out/diagnostics; __rs=$?; {} $out/diagnostics >&2; exit $__rs",
        shell_quote(&cat_path),
    ));

    Ok(script)
}

/// Shell fragment that follows a local build script's run. A local build
/// script sees only its package directory and the files its package's
/// `extra-includes` names, so for each path the script names in
/// `rerun-if-changed` that its sandbox lacks, it prints the path and the
/// key that would provide it. It then exits with the script's status.
const MISSING_INPUT_REPORT: &str = concat!(
    r#"; _bs_rc=$?; if [ -f $out/output ]; then while IFS= read -r _line; do"#,
    r#" case "$_line" in cargo:rerun-if-changed=*|cargo::rerun-if-changed=*)"#,
    r#" _p="${_line#*rerun-if-changed=}"; [ -e "$_p" ] ||"#,
    r#" echo "cargo-schnee: the build script of $CARGO_PKG_NAME names $_p, which is not in"#,
    r#" its sandbox. A build script sees only its package directory and the files that"#,
    r#" [package.metadata.schnee] extra-includes in its Cargo.toml names." >&2 ;;"#,
    r#" esac; done < $out/output; fi; [ $_bs_rc -eq 0 ]"#,
);

/// Shell fragment that rewrites a build script's `output` once it has run.
/// It maps workdir paths back to the original Nix store path, so that
/// `rustc-link-search` directives survive to the linking derivation. It
/// also rewrites `cargo::` directives into the `cargo:` form, which is the
/// only form the parsers of `output` read. `cargo::metadata=KEY=VALUE`
/// becomes `cargo:KEY=VALUE`, and `cargo::error=` has no `cargo:` form, so it
/// stays as written. The fragment uses pure bash because `sed` is not in the
/// sandbox `PATH`.
///
/// As in Cargo, a `cargo::error=` fails the run once the whole output is
/// read, and a `RUSTC_BOOTSTRAP` never reaches rustc: a nightly Cargo warns
/// and goes on, and any other Cargo fails the build.
fn output_rewrite(nightly: bool) -> String {
    let bootstrap = if nightly {
        r#"printf 'warning: Cannot set `RUSTC_BOOTSTRAP=%s` from the build script of `%s`.\n' "${_line#*RUSTC_BOOTSTRAP=}" "$CARGO_PKG_NAME" >&2; continue"#
    } else {
        r#"printf 'error: Cannot set `RUSTC_BOOTSTRAP=%s` from the build script of `%s`.\nnote: Crates cannot set `RUSTC_BOOTSTRAP` themselves, as doing so would subvert the stability guarantees of Rust for your project.\n' "${_line#*RUSTC_BOOTSTRAP=}" "$CARGO_PKG_NAME" >&2; exit 1"#
    };
    format!(
        r#" && for _e in "$out"/* "$out"/.[!.]*; do [ -e "$_e" ] || [ -L "$_e" ] || continue; case "${{_e##*/}}" in out_dir|output|schnee-aux) ;; *) rm -rf -- "$_e" ;; esac; done && _bs_err= && _tmp=$out/output.tmp && while IFS= read -r _line; do case "$_line" in cargo:rustc-env=RUSTC_BOOTSTRAP=*|cargo::rustc-env=RUSTC_BOOTSTRAP=*) {bootstrap} ;; cargo::error=*) printf 'error: %s\n' "${{_line#cargo::error=}}" >&2; _bs_err=1 ;; esac;{OUTPUT_REWRITE} && [ -z "$_bs_err" ]"#
    )
}

/// The body of [`output_rewrite`]'s loop after the `RUSTC_BOOTSTRAP` check.
const OUTPUT_REWRITE: &str = concat!(
    r#" case "$_line" in"#,
    r#" cargo::metadata=*) _line="cargo:${_line#cargo::metadata=}" ;;"#,
    r#" cargo::error=*) ;;"#,
    r#" cargo::*) _line="cargo:${_line#cargo::}" ;;"#,
    r#" esac;"#,
    r#" printf '%s\n' "${_line//$_bs_workdir/$_orig_manifest_dir}";"#,
    r#" done < $out/output > $_tmp && mv $_tmp $out/output"#,
);

/// Build the shell script for running a build script.
#[allow(clippy::too_many_arguments)]
fn build_run_script(
    // Inputs C and C++ compilers report under hash-free paths, see `c_remaps`.
    c_remaps: &[Remap],
    unit: &NixUnit,
    units: &[NixUnit],
    key_to_idx: &HashMap<String, usize>,
    dep_drv_map: &HashMap<String, String>,
    mkdir_path: &str,
    coreutils_store: &str,
    rustc_path: &str,
    cc_bin_dir: &str,
    pkg_config_bin: &Option<String>,
    pkg_config_path: &str,
    target: &TargetConfig,
    cfg_envs: &[(String, String)],
    host_cfg_envs: &[(String, String)],
    custom_sys_env: &[(String, String)],
    passthru_envs: &[(String, String)],
    src_store: &str,
    // Matched setup script store paths.  See `construct_derivation` doc.
    setup_scripts: &[String],
    tools: &CargoContext,
) -> Result<String> {
    // The build script compile derivation provides the binary
    let bs_compile_key = unit
        .build_script_compile_key
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("BuildScriptRun {} has no compile key", unit.key))?;
    let bs_compile_drv = dep_drv_map.get(bs_compile_key).ok_or_else(|| {
        anyhow::anyhow!("Build script compile drv not found for {}", bs_compile_key)
    })?;
    let bs_compile_unit = &units[key_to_idx[bs_compile_key]];
    let bs_binary = bs_compile_unit.output_lib_filename();
    let bs_placeholder = downstream_placeholder(bs_compile_drv, "out")?;

    let mut script = String::new();
    script.push_str(&format!(
        "{} -p $out $out/out_dir && ",
        shell_quote(mkdir_path)
    ));

    // Set PATH so build scripts can find cc, ar, coreutils (tr, etc.), pkg-config
    let coreutils_bin = format!("{}/bin", coreutils_store);
    let mut path_dirs = vec![cc_bin_dir.to_string(), coreutils_bin];
    // Cargo names rustc and rustdoc by their bare names unless the user
    // configures a path, so a build script that writes them into its crate
    // puts no store path there. They resolve through `PATH`.
    for tool in [rustc_path, tools.rustdoc.as_str()] {
        if let Some(dir) = Path::new(tool)
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
        {
            let dir = dir.to_string_lossy().into_owned();
            if !path_dirs.contains(&dir) {
                path_dirs.push(dir);
            }
        }
    }
    if let Some(pkg_config) = pkg_config_bin
        && let Some(dir) = PathBuf::from(pkg_config).parent()
    {
        path_dirs.push(dir.to_string_lossy().to_string());
    }
    for dir in &tools.tool_dirs {
        if !path_dirs.contains(dir) {
            path_dirs.push(dir.clone());
        }
    }
    script.push_str(&format!("export PATH={} && ", path_dirs.join(":")));

    // Set PKG_CONFIG_PATH for -sys crate build scripts
    if !pkg_config_path.is_empty() {
        script.push_str(&format!(
            "export PKG_CONFIG_PATH={} && ",
            shell_quote(pkg_config_path)
        ));
    }

    // Tell -sys crates to use pkg-config instead of building bundled C code,
    // but only for the specific build script that needs it.
    // In cross builds, only host build scripts (for_host) should use the host
    // pkg-config — target build scripts need target-specific libraries.
    if let Some(links) = unit.links.as_deref()
        && !pkg_config_path.is_empty()
        && (unit.for_host || !target.is_cross())
    {
        // Check custom overrides first, then built-in table
        let env_var = custom_sys_env
            .iter()
            .find(|(k, _)| k == links)
            .map(|(_, v)| v.as_str())
            .or_else(|| {
                SYS_PKG_CONFIG_ENVS
                    .iter()
                    .find(|(k, _, module)| {
                        *k == links
                            && pkg_config_path
                                .split(':')
                                .any(|dir| Path::new(dir).join(format!("{module}.pc")).exists())
                    })
                    .map(|(_, v, _)| *v)
            });
        if let Some(var) = env_var {
            script.push_str(&format!("export {}=1 && ", var));
        }
    }

    // Set standard build script env vars.
    // Host-compiled crates (proc-macros and their deps) see TARGET == HOST,
    // matching cargo's behavior during cross-compilation.
    let effective_target = if unit.for_host {
        &target.host_triple
    } else {
        &target.target_triple
    };
    script.push_str("export OUT_DIR=$out/out_dir && ");
    script.push_str("export RUSTC=rustc && ");
    // cargo-schnee runs rustc without a wrapper, so `RUSTC_WRAPPER` and
    // `RUSTC_WORKSPACE_WRAPPER` stay unset, as Cargo leaves them when none
    // is configured.
    script.push_str(&format!(
        "export CARGO_ENCODED_RUSTFLAGS={} && ",
        shell_quote(&unit.profile.rustflags.join("\x1f"))
    ));
    script.push_str("export RUSTDOC=rustdoc && ");
    if let Some(cargo) = &tools.cargo {
        script.push_str(&format!("export CARGO={} && ", shell_quote(cargo)));
    }
    if let Some(linker) = tools.linker_for(unit) {
        script.push_str(&format!("export RUSTC_LINKER={} && ", shell_quote(linker)));
    }
    script.push_str(&format!("export HOST={} && ", target.host_triple));
    script.push_str(&format!("export TARGET={} && ", effective_target));
    // The builder's core count, read when the script runs, so that the
    // derivation path does not depend on the machine.
    script.push_str(
        "export NUM_JOBS=$(( ${NIX_BUILD_CORES:-0} > 0 ? ${NIX_BUILD_CORES:-0} : $(nproc) )) && ",
    );
    script.push_str(&format!("export OPT_LEVEL={} && ", unit.profile.opt_level));
    script.push_str(&format!("export DEBUG={} && ", unit.profile.debug));
    script.push_str(&format!("export PROFILE={} && ", unit.profile.root));

    // Cargo target cfg vars (extracted from rustc --print cfg via cargo internals).
    // Host-compiled crates use the host's cfg values, not the cross target's.
    let effective_cfg_envs = if unit.for_host {
        host_cfg_envs
    } else {
        cfg_envs
    };
    for (key, val) in effective_cfg_envs {
        script.push_str(&format!("export {}={} && ", key, shell_quote(val)));
    }
    script.push_str(&format!(
        "export CARGO_CFG_FEATURE={} && ",
        shell_quote(&unit.features.join(","))
    ));
    // Cargo derives `debug_assertions` from the profile, not from the
    // target, so `extract_cfg_envs` leaves it out and it is set here.
    if unit.profile.debug_assertions {
        script.push_str("export CARGO_CFG_DEBUG_ASSERTIONS= && ");
    }

    // Package env vars
    for (k, v) in &unit.cargo_envs {
        script.push_str(&format!("export {}={} && ", k, shell_quote(v)));
    }
    script.push_str(&format!(
        "export CARGO_MANIFEST_DIR={} && ",
        shell_quote(&unit.manifest_dir)
    ));
    script.push_str(&format!(
        "export CARGO_MANIFEST_PATH={}/Cargo.toml && ",
        shell_quote(&unit.manifest_dir)
    ));
    if let Some(links) = unit.links.as_deref() {
        script.push_str(&format!("export CARGO_MANIFEST_LINKS={} && ", links));
    }

    // CARGO_FEATURE_<NAME>=1 for each enabled feature
    for feat in &unit.features {
        let feat_env = feat.to_uppercase().replace('-', "_");
        script.push_str(&format!("export CARGO_FEATURE_{}=1 && ", feat_env));
    }

    // Passthrough env vars forwarded from the outer Nix derivation
    for (k, v) in passthru_envs {
        script.push_str(&format!("export {}={} && ", k, shell_quote(v)));
    }
    script.push_str(&super::references::c_flag_exports(c_remaps, target));

    // DEP_<LINKS>_<KEY> env vars from dependency build scripts
    for (dep_key, links_name) in &unit.links_dep_keys {
        if let Some(dep_drv) = dep_drv_map.get(dep_key) {
            let dep_placeholder = downstream_placeholder(dep_drv, "out")?;
            let links_upper = links_name.to_uppercase().replace('-', "_");
            script.push_str(&format!(
                r#"if [ -f {ph}/output ]; then while IFS= read -r line; do case "$line" in cargo:[!:]*=*) key="${{line#cargo:}}"; key="${{key%%=*}}"; val="${{line#*=}}"; case "$key" in rustc-flags|rustc-link-lib|rustc-link-search|rustc-link-arg*|rustc-cdylib-link-arg|rustc-cfg|rustc-check-cfg|rustc-env|rerun-if-changed|rerun-if-env-changed|warning) ;; *) export "DEP_{links}_$(echo "$key" | tr '[:lower:]-' '[:upper:]_')=$val" ;; esac ;; esac; done < {ph}/output; fi && "#,
                ph = dep_placeholder,
                links = links_upper,
            ));
        }
    }

    // Create a writable copy of the manifest dir so build scripts that read
    // files relative to CWD (cargo convention) AND scripts that write temp
    // files relative to CWD (e.g. embedded DB engines) both work.
    script.push_str("export HOME=$TMPDIR && ");
    // Remember the original (Nix store) manifest dir so we can rewrite
    // workdir paths back to it in the build script output.
    script.push_str("_orig_manifest_dir=$CARGO_MANIFEST_DIR && ");

    // Build scripts access files relative to CARGO_MANIFEST_DIR. For nested
    // crates (manifest_dir = src_store + "/my-crate"), the workdir must
    // mirror the workspace layout so that relative paths to sibling
    // directories like "../spec/" resolve correctly. We copy the full
    // workspace source tree into $TMPDIR/workdir/ and set the workdir to
    // the crate's subdirectory within it.
    //
    // When extra-includes reference files outside the project directory,
    // they are mapped under .parent/ in the source store. .parent/ content
    // is moved to $TMPDIR/ so that paths traversing above the workspace
    // root still resolve.  The dot-prefix prevents Cargo's member globs
    // (e.g. members = ["*"]) from treating it as a workspace member.
    let has_parent = PathBuf::from(src_store).join(".parent").is_dir();
    let crate_rel = unit
        .manifest_dir
        .strip_prefix(src_store)
        .map(|s| s.trim_start_matches('/'))
        .filter(|s| !s.is_empty());
    if let Some(crate_rel) = crate_rel {
        // Nested crate: copy the full workspace source so sibling paths
        // like "../spec/" resolve from the crate's workdir.
        script.push_str(&format!(
            "_bs_workdir=$TMPDIR/workdir/{cr} && \
             cp -r --no-preserve=mode {src}/. $TMPDIR/workdir/ && ",
            cr = crate_rel,
            src = shell_quote(src_store),
        ));
        if has_parent {
            // Move .parent/ content one level above the workspace root
            // so that paths traversing above it still resolve.
            script.push_str(concat!(
                "cp -r --no-preserve=mode $TMPDIR/workdir/.parent/. $TMPDIR/ && ",
                "rm -rf $TMPDIR/workdir/.parent && ",
            ));
        }
    } else {
        script.push_str("_bs_workdir=$TMPDIR/workdir && ");
        script.push_str("cp -r --no-preserve=mode $CARGO_MANIFEST_DIR/. $_bs_workdir && ");
        // For workspace root crates (manifest_dir == src_store), .parent/
        // was included in the copy above; move it one level up.
        // Only applies when the crate is actually local; vendored deps
        // whose manifest_dir is in the vendor store never contain .parent/.
        if has_parent && unit.manifest_dir == src_store {
            script.push_str(concat!(
                "cp -r --no-preserve=mode $_bs_workdir/.parent/. $TMPDIR/ && ",
                "rm -rf $_bs_workdir/.parent && ",
            ));
        }
    }

    // Update CARGO_MANIFEST_DIR to the writable copy so build scripts that
    // read assets via std::env::var("CARGO_MANIFEST_DIR") get a writable path.
    script.push_str("export CARGO_MANIFEST_DIR=$_bs_workdir && ");
    script.push_str("export CARGO_MANIFEST_PATH=$_bs_workdir/Cargo.toml && ");
    // Build scripts that copy files from Nix store paths (vendor deps) can
    // end up with read-only (444/555) permissions on destinations, because
    // fs::copy preserves source permissions via fchmod. When multiple threads
    // copy to the same location, the second thread can't overwrite a 444 file.
    // This LD_PRELOAD shim ensures all files/dirs always retain owner-write.
    script.push_str(concat!(
        r#"cat > $TMPDIR/_wdirs.c << 'WDIRS_EOF'"#,
        "\n",
        "#define _GNU_SOURCE\n",
        "#include <dlfcn.h>\n",
        "#include <sys/stat.h>\n",
        "int chmod(const char *p, mode_t m) {\n",
        "  int (*f)(const char*,mode_t)=dlsym(RTLD_NEXT,\"chmod\");\n",
        "  return f(p,m|0200); }\n",
        "int fchmod(int d, mode_t m) {\n",
        "  int (*f)(int,mode_t)=dlsym(RTLD_NEXT,\"fchmod\");\n",
        "  return f(d,m|0200); }\n",
        "int fchmodat(int d,const char *p, mode_t m, int fl) {\n",
        "  int (*f)(int,const char*,mode_t,int)=dlsym(RTLD_NEXT,\"fchmodat\");\n",
        "  return f(d,p,m|0200,fl); }\n",
        "int mkdir(const char *p, mode_t m) {\n",
        "  int (*f)(const char*,mode_t)=dlsym(RTLD_NEXT,\"mkdir\");\n",
        "  return f(p,m|0200); }\n",
        "int mkdirat(int d, const char *p, mode_t m) {\n",
        "  int (*f)(int,const char*,mode_t)=dlsym(RTLD_NEXT,\"mkdirat\");\n",
        "  return f(d,p,m|0200); }\n",
        "WDIRS_EOF\n",
    ));
    script.push_str("cc -shared -fPIC -o $TMPDIR/_wdirs.so $TMPDIR/_wdirs.c -ldl && ");
    // Setup hook: `$out` already exists (mkdir at the top of this script)
    // and every cargo env export — including the workdir-rewritten
    // CARGO_MANIFEST_DIR — is in place, so scripts see the same
    // environment the build script binary is about to run under.
    script.push_str(&setup_source_fragment(setup_scripts));
    // Cargo's `target` directory holds `CACHEDIR.TAG`, and crates such as
    // `cxx-build` look for it above `OUT_DIR` to find a writable target
    // directory. `$out` is that directory here, and `output_rewrite`
    // removes what the script leaves in it.
    script.push_str(
        r#"printf 'Signature: 8a477f597d28d172789f06886806bc55\n' > $out/CACHEDIR.TAG && "#,
    );
    script.push_str(&format!(
        "cd $_bs_workdir && LD_PRELOAD=$TMPDIR/_wdirs.so {}/{} > $out/output",
        bs_placeholder, bs_binary,
    ));
    if unit.is_local {
        script.push_str(MISSING_INPUT_REPORT);
    }
    script.push_str(&output_rewrite(tools.nightly));

    Ok(script)
}

pub(super) fn nix_store_closure(store_path: &str) -> Result<Vec<String>> {
    let output = Command::new("nix-store")
        .arg("-qR")
        .arg(store_path)
        .output()
        .context("Failed to run nix-store -qR")?;
    if !output.status.success() {
        anyhow::bail!(
            "nix-store -qR failed for {}: {}",
            store_path,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(|s| s.to_string())
        .collect())
}

pub(super) fn nix_derivation_add(json: &serde_json::Value) -> Result<String> {
    use super::derivation_format::{NixDerivation, StoreDir, TargetNix};
    let target = TargetNix::detect()?;
    let store = StoreDir::detect();
    let derivation = NixDerivation::from_ir(json, target, &store)?;
    let json_str = serde_json::to_string(&derivation)?;
    debug!("nix derivation add input ({:?}): {}", target, json_str);
    let mut child = Command::new("nix")
        .args([
            "derivation",
            "add",
            "--extra-experimental-features",
            "nix-command ca-derivations",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn nix derivation add")?;
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .context("stdin not piped")?
            .write_all(json_str.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        anyhow::bail!(
            "nix derivation add failed: {}\nJSON: {}",
            String::from_utf8_lossy(&output.stderr),
            json_str
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

pub(super) fn downstream_placeholder(drv_store_path: &str, output_name: &str) -> Result<String> {
    let hash_part = extract_hash_part(drv_store_path)?;
    let basename = drv_store_path
        .strip_prefix("/nix/store/")
        .unwrap_or(drv_store_path);
    anyhow::ensure!(
        basename.len() > 33,
        "malformed drv store path (too short): {}",
        drv_store_path
    );
    let drv_name = &basename[33..];
    let drv_name = drv_name.strip_suffix(".drv").unwrap_or(drv_name);
    let output_path_name = if output_name == "out" {
        drv_name.to_string()
    } else {
        format!("{}-{}", drv_name, output_name)
    };
    let input = format!("nix-upstream-output:{}:{}", hash_part, output_path_name);
    let digest = Sha256::digest(input.as_bytes());
    Ok(format!("/{}", nix_base32_encode(&digest)))
}

/// The `env` of a derivation that hands `attrs` to its builder as
/// structured attributes. Nix then sets no attribute as an environment
/// variable, so no attribute is subject to the `execve` size limit, and
/// writes them to `.attrs.json` and to `.attrs.sh`, which a Bash builder
/// sources. `__json` is compact with sorted keys, the form Nix writes it in,
/// so a derivation Nix reads and writes again keeps its bytes.
pub(super) fn structured_env(
    attrs: serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let mut env = serde_json::Map::new();
    env.insert("__json".into(), attrs.to_string().into());
    env.insert("out".into(), self_placeholder("out").into());
    env
}

/// `srcs` in the order Nix writes `inputSrcs` in, so that a derivation
/// `nix derivation add` registers lands at the path computed here.
pub(super) fn sorted_srcs<const N: usize>(srcs: [&str; N]) -> Vec<&str> {
    let mut srcs = srcs.to_vec();
    srcs.sort_unstable();
    srcs
}

pub(super) fn self_placeholder(output_name: &str) -> String {
    let input = format!("nix-output:{}", output_name);
    let digest = Sha256::digest(input.as_bytes());
    format!("/{}", nix_base32_encode(&digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A policy under which no unit reaches a root, so no unit is checked.
    fn test_policy() -> Policy<'static> {
        Policy {
            tool_drv: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-schnee-refs.drv",
            known: &[],
            runtime_units: Box::leak(Box::default()),
        }
    }

    #[test]
    fn missing_input_report_names_the_absent_path_and_keeps_the_status() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("build.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join("output"),
            "cargo:rerun-if-changed=build.rs\ncargo:rerun-if-changed=../spec/api.json\n",
        )
        .unwrap();
        let run = |status: i32| {
            Command::new("bash")
                .arg("-c")
                .arg(format!("(exit {status}){MISSING_INPUT_REPORT}"))
                .current_dir(dir)
                .env("out", dir)
                .env("CARGO_PKG_NAME", "app")
                .output()
                .unwrap()
        };

        let failed = run(101);
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(!failed.status.success());
        assert!(
            stderr.contains("the build script of app names ../spec/api.json"),
            "{stderr}"
        );
        assert!(stderr.contains("extra-includes"), "{stderr}");
        assert!(!stderr.contains("names build.rs"), "{stderr}");
        assert!(run(0).status.success());
    }

    /// Run [`output_rewrite`] over a build script output that sets
    /// `RUSTC_BOOTSTRAP`, returning the run and the rewritten output.
    fn rewrite_bootstrap(nightly: bool) -> (std::process::Output, String) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(
            dir.join("output"),
            "cargo:rustc-env=KEEP=1\ncargo::rustc-env=RUSTC_BOOTSTRAP=1\n",
        )
        .unwrap();
        let run = Command::new("bash")
            .arg("-c")
            .arg(format!("true{}", output_rewrite(nightly)))
            .env("out", dir)
            .env("_bs_workdir", "/work")
            .env("_orig_manifest_dir", "/nix/store/src")
            .env("CARGO_PKG_NAME", "probe")
            .output()
            .unwrap();
        let output = std::fs::read_to_string(dir.join("output")).unwrap_or_default();
        (run, output)
    }

    /// What a build script leaves in its target directory, which is `$out`,
    /// is removed, so no output refers to it.
    #[test]
    fn output_rewrite_removes_what_the_script_left_in_its_target_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("output"), "cargo:rustc-cfg=kept\n").unwrap();
        std::fs::write(dir.join("CACHEDIR.TAG"), "Signature: x\n").unwrap();
        for sub in ["out_dir", "schnee-aux", "cxxbridge/rust"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::os::unix::fs::symlink("/nonexistent", dir.join(".dangling")).unwrap();
        let run = Command::new("bash")
            .arg("-c")
            .arg(format!("true{}", output_rewrite(false)))
            .env("out", dir)
            .env("_bs_workdir", "/work")
            .env("_orig_manifest_dir", "/nix/store/src")
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        let mut left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["out_dir", "output", "schnee-aux"]);
    }

    /// Cargo fails a build script's run on `cargo::error=`, after printing
    /// every one of them.
    #[test]
    fn output_rewrite_fails_on_cargo_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(
            dir.join("output"),
            "cargo::error=first\ncargo:rustc-cfg=kept\ncargo::error=second\n",
        )
        .unwrap();
        let run = Command::new("bash")
            .arg("-c")
            .arg(format!("true{}", output_rewrite(false)))
            .env("out", dir)
            .env("_bs_workdir", "/work")
            .env("_orig_manifest_dir", "/nix/store/src")
            .output()
            .unwrap();
        assert!(!run.status.success());
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("error: first\nerror: second\n"), "{stderr}");
    }

    /// A stable Cargo refuses a build script's `RUSTC_BOOTSTRAP`.
    #[test]
    fn output_rewrite_fails_on_rustc_bootstrap_for_stable() {
        let (run, _) = rewrite_bootstrap(false);
        assert!(!run.status.success());
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            stderr.contains(
                "error: Cannot set `RUSTC_BOOTSTRAP=1` from the build script of `probe`."
            ),
            "{stderr}"
        );
    }

    /// A nightly Cargo drops a build script's `RUSTC_BOOTSTRAP` with a
    /// warning and keeps every other directive.
    #[test]
    fn output_rewrite_drops_rustc_bootstrap_for_nightly() {
        let (run, output) = rewrite_bootstrap(true);
        assert!(run.status.success(), "{run:?}");
        assert_eq!(output, "cargo:rustc-env=KEEP=1\n");
        assert!(
            String::from_utf8_lossy(&run.stderr)
                .contains("warning: Cannot set `RUSTC_BOOTSTRAP=1`")
        );
    }

    #[test]
    fn output_rewrite_maps_double_colon_directives_to_single_colon() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(
            dir.join("output"),
            concat!(
                "cargo::rustc-cfg=probe_cfg\n",
                "cargo::rustc-env=PROBE_ENV=a=b\n",
                "cargo::metadata=root=/work/lib\n",
                "cargo:rustc-link-search=native=/work/lib\n",
                "not a directive\n",
            ),
        )
        .unwrap();
        let run = Command::new("bash")
            .arg("-c")
            .arg(format!("true{}", output_rewrite(false)))
            .env("out", dir)
            .env("_bs_workdir", "/work")
            .env("_orig_manifest_dir", "/nix/store/src")
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");

        assert_eq!(
            std::fs::read_to_string(dir.join("output")).unwrap(),
            concat!(
                "cargo:rustc-cfg=probe_cfg\n",
                "cargo:rustc-env=PROBE_ENV=a=b\n",
                "cargo:root=/nix/store/src/lib\n",
                "cargo:rustc-link-search=native=/nix/store/src/lib\n",
                "not a directive\n",
            )
        );
    }

    #[test]
    fn build_doc_script_cross_target_unit_takes_target() {
        let target = TargetConfig::with_target("aarch64-unknown-linux-gnu");
        let mut host_unit = make_doc_unit("my-macros", &[], &[], true);
        host_unit.for_host = true;
        let target_unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![target_unit, host_unit];
        let key_to_idx = HashMap::from([
            ("my-lib-doc".to_string(), 0_usize),
            ("my-macros-doc".to_string(), 1_usize),
        ]);
        let script = |unit: &NixUnit| {
            build_doc_script(
                unit,
                &units,
                &key_to_idx,
                &HashMap::new(),
                "/nix/store/rustdoc-bin/bin/rustdoc",
                "/nix/store/rust-sysroot",
                "/nix/store/coreutils/bin",
                &target,
                false,
                &[],
                &[],
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
                &[],
            )
            .unwrap()
        };

        assert!(script(&units[0]).contains("--target aarch64-unknown-linux-gnu"));
        assert!(!script(&units[1]).contains("--target"));
    }

    // The project-src root remap that the consumer expresses via
    // `sourceRootPrefix = "crates"`: rewrite the project-src store root to
    // `crates`.
    fn root_remap() -> Vec<(String, String)> {
        vec![(String::new(), "crates".to_string())]
    }

    #[test]
    fn remap_non_sliced_root_maps_store_to_replacement() {
        let args = remap_args(&root_remap(), "/nix/store/h-project-src");
        assert_eq!(
            args,
            vec![
                "--remap-path-prefix".to_string(),
                shell_quote("/nix/store/h-project-src=crates"),
            ]
        );
    }

    #[test]
    fn remap_sorts_shortest_src_relative_first() {
        // rustc resolves overlapping remaps "last matching wins", so the
        // most specific (longest src_relative) must be emitted last.
        let remaps = vec![
            ("aa/bb".to_string(), "deep".to_string()),
            (String::new(), "root".to_string()),
        ];
        let args = remap_args(&remaps, "/nix/store/h-src");
        assert_eq!(args[1], shell_quote("/nix/store/h-src=root"));
        assert_eq!(args[3], shell_quote("/nix/store/h-src/aa/bb=deep"));
    }

    #[test]
    fn self_placeholder_format() {
        let ph = self_placeholder("out");
        assert_eq!(ph.len(), 53);
        assert!(ph.starts_with('/'));
    }

    #[test]
    fn self_placeholder_deterministic() {
        assert_eq!(self_placeholder("out"), self_placeholder("out"));
    }

    #[test]
    fn self_placeholder_differs_by_name() {
        assert_ne!(self_placeholder("out"), self_placeholder("dev"));
    }

    #[test]
    fn downstream_placeholder_format() {
        let drv_path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo.drv";
        let ph = downstream_placeholder(drv_path, "out").unwrap();
        assert_eq!(ph.len(), 53);
        assert!(ph.starts_with('/'));
    }

    #[test]
    fn downstream_placeholder_differs_by_output() {
        let drv_path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo.drv";
        let out = downstream_placeholder(drv_path, "out").unwrap();
        let dev = downstream_placeholder(drv_path, "dev").unwrap();
        assert_ne!(out, dev);
    }

    #[test]
    fn downstream_placeholder_short_path() {
        assert!(downstream_placeholder("/nix/store/short", "out").is_err());
    }

    // -- build_doc_script tests --------------------------------------------------

    fn make_doc_unit(
        name: &str,
        features: &[&str],
        deps: &[(&str, &str)],
        is_local: bool,
    ) -> NixUnit {
        NixUnit {
            key: format!("{}-doc", name),
            drv_name: format!("{}-0.1.0-{}-doc", name, name),
            kind: UnitKind::Doc,
            source_file: format!("/nix/store/fake-src/{}/src/lib.rs", name),
            crate_name: name.replace('-', "_"),
            crate_types: vec!["lib".to_string()],
            edition: "2021".into(),
            features: features.iter().map(|f| f.to_string()).collect(),
            dep_extern: deps
                .iter()
                .map(|(ext, key)| (ext.to_string(), key.to_string()))
                .collect(),
            all_dep_keys: Vec::new(),
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: format!("/nix/store/fake-src/{}", name),
            original_manifest_dir: String::new(),
            cargo_envs: vec![("CARGO_PKG_NAME".into(), name.into())],
            extra_filename: "-abc123".into(),
            needs_linker: false,
            passes_link_libs: true,
            is_local,
            links: None,
            links_dep_keys: Vec::new(),
            is_root: true,
            target_name: name.to_string(),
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

    #[test]
    fn build_doc_script_basic_structure() {
        let unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        // Must invoke rustdoc, not rustc
        assert!(script.contains("/nix/store/rustdoc-bin/bin/rustdoc"));
        assert!(!script.contains("rustc"));
        // Must include --output $out/doc
        assert!(script.contains("--output $out/doc"));
        // Must include --crate-name
        assert!(script.contains("--crate-name my_lib"));
        // Must include --edition
        assert!(script.contains("--edition 2021"));
        // Must include --crate-type
        assert!(script.contains("--crate-type lib"));
        // Must include --sysroot
        assert!(script.contains("--sysroot /nix/store/rust-sysroot"));
        // Must create $out/doc directory
        assert!(script.contains("mkdir"));
        assert!(script.contains("$out/doc"));
        // Must NOT have --emit (rustdoc doesn't use it)
        assert!(!script.contains("--emit"));
        // Must NOT have optimization flags
        assert!(!script.contains("opt-level"));
        // Must capture diagnostics
        assert!(script.contains("diagnostics"));
        // Must NOT have --document-private-items
        assert!(!script.contains("--document-private-items"));
        // With no remaps there is nothing to gate, so no unstable opt-in.
        assert!(!script.contains("-Z unstable-options"));
        assert!(!script.contains("RUSTC_BOOTSTRAP"));
        assert!(!script.contains("--extern proc_macro"));
    }

    #[test]
    fn build_doc_script_proc_macro_externs_sysroot_proc_macro() {
        let mut unit = make_doc_unit("my-macros", &[], &[], true);
        unit.crate_types = vec!["proc-macro".to_string()];
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-macros-doc".to_string(), 0_usize)]);

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &HashMap::new(),
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        assert!(script.contains("--crate-type proc-macro"));
        assert!(script.contains("--extern proc_macro"));
    }

    #[test]
    fn build_doc_script_remap_opts_into_unstable_options() {
        let unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &root_remap(),
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        // rustdoc gates `--remap-path-prefix` behind `-Z unstable-options`,
        // which the stable-reporting toolchain only accepts with
        // `RUSTC_BOOTSTRAP` set.
        assert!(script.contains("--remap-path-prefix"));
        assert!(script.contains("-Z unstable-options"));
        assert!(script.contains("export RUSTC_BOOTSTRAP=1 &&"));
    }

    #[test]
    fn build_doc_script_private_items() {
        let unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            true,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        assert!(script.contains("--document-private-items"));
    }

    #[test]
    fn build_doc_script_private_items_skipped_for_deps() {
        let unit = make_doc_unit("serde", &[], &[], false);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("serde-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            true,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        // --document-private-items should only apply to local crates
        assert!(!script.contains("--document-private-items"));
    }

    #[test]
    fn build_doc_script_with_features() {
        let unit = make_doc_unit("my-lib", &["serde", "async"], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        assert!(script.contains(r#"--cfg 'feature="serde"'"#));
        assert!(script.contains(r#"--cfg 'feature="async"'"#));
    }

    #[test]
    fn build_doc_script_cap_lints_for_deps() {
        let unit = make_doc_unit("serde", &[], &[], false);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("serde-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        assert!(script.contains("--cap-lints allow"));
    }

    // -- unit setup script tests ---------------------------------------------

    const SETUP_A: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-setup-a.sh";
    const SETUP_B: &str = "/nix/store/cccccccccccccccccccccccccccccccc-setup-b.sh";
    const SRC_STORE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src";

    fn make_check_unit(name: &str) -> NixUnit {
        let mut unit = make_doc_unit(name, &[], &[], true);
        unit.kind = UnitKind::Check;
        unit.key = format!("{}-check", name);
        unit
    }

    fn check_script(setup_scripts: &[String]) -> String {
        let units = vec![make_check_unit("my-lib")];
        let key_to_idx = HashMap::from([("my-lib-check".to_string(), 0_usize)]);
        build_compile_script(
            &units[0],
            &units,
            &key_to_idx,
            &HashMap::new(),
            "/nix/store/rustc-bin/bin/rustc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            "/nix/store/cc/bin",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
            setup_scripts,
            "",
        )
        .unwrap()
    }

    #[test]
    fn compile_script_requests_artifact_notices() {
        assert!(check_script(&[]).contains(" --json=diagnostic-rendered-ansi,artifacts "));
    }

    #[test]
    fn check_script_sources_setup_between_envs_and_driver() {
        // The sourcing fragment sits after the CARGO_MANIFEST_DIR export
        // and before the driver invocation, with `mkdir -p $out` and the
        // SCHNEE_AUX_DIR export preceding it — so a script's exports are
        // readable, $out exists, and its exports reach the driver.
        let script = check_script(&[SETUP_A.to_string()]);
        let manifest = script.find("export CARGO_MANIFEST_DIR=").unwrap();
        let mkdir = script
            .find("/nix/store/coreutils/bin/mkdir -p $out && ")
            .unwrap();
        let aux = script
            .find("export SCHNEE_AUX_DIR=$out/schnee-aux && ")
            .unwrap();
        let source = script.find(&format!(". {} && ", SETUP_A)).unwrap();
        let driver = script.find("/nix/store/rustc-bin/bin/rustc").unwrap();
        assert!(manifest < mkdir, "mkdir must follow the cargo env exports");
        assert!(mkdir < aux, "$out must exist before SCHNEE_AUX_DIR is set");
        assert!(
            aux < source,
            "SCHNEE_AUX_DIR must be exported before sourcing"
        );
        assert!(
            source < driver,
            "scripts must source before the driver runs"
        );
    }

    #[test]
    fn check_script_sources_two_scripts_in_list_order() {
        let script = check_script(&[SETUP_A.to_string(), SETUP_B.to_string()]);
        let a = script.find(&format!(". {} && ", SETUP_A)).unwrap();
        let b = script.find(&format!(". {} && ", SETUP_B)).unwrap();
        assert!(a < b, "matched scripts must source in rule order");
    }

    #[test]
    fn check_script_without_setup_is_byte_identical_to_pre_feature_shape() {
        // No matched scripts: no hook artefacts at all, and the mkdir
        // stays directly adjacent to the driver invocation — the exact
        // pre-feature byte layout.
        let script = check_script(&[]);
        assert!(!script.contains("SCHNEE_AUX_DIR"));
        assert!(script.contains(
            "/nix/store/coreutils/bin/mkdir -p $out && { /nix/store/coreutils/bin/env \"${_bs_env[@]}\" /nix/store/rustc-bin/bin/rustc"
        ));
        // And the with-scripts variant differs only by the inserted
        // fragment: removing it restores the byte-identical script.
        let with = check_script(&[SETUP_A.to_string()]);
        let fragment = format!("export SCHNEE_AUX_DIR=$out/schnee-aux && . {} && ", SETUP_A);
        assert_eq!(with.replacen(&fragment, "", 1), script);
    }

    #[test]
    fn doc_script_sources_setup_between_mkdir_and_rustdoc() {
        let unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &HashMap::new(),
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            SRC_STORE,
            &[SETUP_A.to_string()],
        )
        .unwrap();
        let mkdir = script
            .find("/nix/store/coreutils/bin/mkdir -p $out/doc && ")
            .unwrap();
        let aux = script
            .find("export SCHNEE_AUX_DIR=$out/schnee-aux && ")
            .unwrap();
        let source = script.find(&format!(". {} && ", SETUP_A)).unwrap();
        let driver = script.find("/nix/store/rustdoc-bin/bin/rustdoc").unwrap();
        assert!(mkdir < aux && aux < source && source < driver);
    }

    #[test]
    fn run_script_sources_setup_before_build_script_binary() {
        let mut bs_compile = make_doc_unit("my-lib", &[], &[], true);
        bs_compile.kind = UnitKind::BuildScriptCompile;
        bs_compile.key = "my-lib-bsc".into();
        bs_compile.crate_name = "build_script_build".into();
        bs_compile.crate_types = vec!["bin".into()];
        let mut run = make_doc_unit("my-lib", &[], &[], true);
        run.kind = UnitKind::BuildScriptRun;
        run.key = "my-lib-bsr".into();
        run.build_script_compile_key = Some("my-lib-bsc".into());
        let units = vec![bs_compile, run];
        let key_to_idx = HashMap::from([
            ("my-lib-bsc".to_string(), 0_usize),
            ("my-lib-bsr".to_string(), 1_usize),
        ]);
        let dep_drv_map = HashMap::from([(
            "my-lib-bsc".to_string(),
            "/nix/store/dddddddddddddddddddddddddddddddd-bs.drv".to_string(),
        )]);
        let script = build_run_script(
            &[],
            &units[1],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/cc/bin",
            &None,
            "",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[SETUP_A.to_string()],
            &CargoContext::default(),
        )
        .unwrap();
        let mkdir = script
            .find("/nix/store/coreutils/bin/mkdir -p $out $out/out_dir && ")
            .unwrap();
        let manifest = script.rfind("export CARGO_MANIFEST_DIR=").unwrap();
        let aux = script
            .find("export SCHNEE_AUX_DIR=$out/schnee-aux && ")
            .unwrap();
        let source = script.find(&format!(". {} && ", SETUP_A)).unwrap();
        let exec = script.find("cd $_bs_workdir && LD_PRELOAD=").unwrap();
        assert!(mkdir < aux, "$out must exist before SCHNEE_AUX_DIR is set");
        assert!(
            manifest < aux,
            "the hook must follow the workdir-rewritten CARGO_MANIFEST_DIR export"
        );
        assert!(aux < source && source < exec);
    }

    #[test]
    fn run_script_without_setup_has_no_hook_artefacts() {
        let mut bs_compile = make_doc_unit("my-lib", &[], &[], true);
        bs_compile.kind = UnitKind::BuildScriptCompile;
        bs_compile.key = "my-lib-bsc".into();
        bs_compile.crate_types = vec!["bin".into()];
        let mut run = make_doc_unit("my-lib", &[], &[], true);
        run.kind = UnitKind::BuildScriptRun;
        run.key = "my-lib-bsr".into();
        run.build_script_compile_key = Some("my-lib-bsc".into());
        let units = vec![bs_compile, run];
        let key_to_idx = HashMap::from([
            ("my-lib-bsc".to_string(), 0_usize),
            ("my-lib-bsr".to_string(), 1_usize),
        ]);
        let dep_drv_map = HashMap::from([(
            "my-lib-bsc".to_string(),
            "/nix/store/dddddddddddddddddddddddddddddddd-bs.drv".to_string(),
        )]);
        let script = build_run_script(
            &[],
            &units[1],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/cc/bin",
            &None,
            "",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
        )
        .unwrap();
        assert!(!script.contains("SCHNEE_AUX_DIR"));
        assert!(script.contains("_wdirs.c -ldl && printf 'Signature: "));
        assert!(script.contains("> $out/CACHEDIR.TAG && cd $_bs_workdir"));
    }

    /// Cargo hands a build script its job count. A derivation path must not
    /// depend on the machine, so the count is read from the builder at run
    /// time rather than written into the script.
    #[test]
    fn run_script_takes_num_jobs_from_the_builder() {
        let mut bs_compile = make_doc_unit("my-lib", &[], &[], true);
        bs_compile.kind = UnitKind::BuildScriptCompile;
        bs_compile.key = "my-lib-bsc".into();
        bs_compile.crate_types = vec!["bin".into()];
        let mut run = make_doc_unit("my-lib", &[], &[], true);
        run.kind = UnitKind::BuildScriptRun;
        run.key = "my-lib-bsr".into();
        run.build_script_compile_key = Some("my-lib-bsc".into());
        let units = vec![bs_compile, run];
        let key_to_idx = HashMap::from([
            ("my-lib-bsc".to_string(), 0_usize),
            ("my-lib-bsr".to_string(), 1_usize),
        ]);
        let dep_drv_map = HashMap::from([(
            "my-lib-bsc".to_string(),
            "/nix/store/dddddddddddddddddddddddddddddddd-bs.drv".to_string(),
        )]);
        let script = build_run_script(
            &[],
            &units[1],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/cc/bin",
            &None,
            "",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
        )
        .unwrap();
        let jobs = |cores: &str| {
            let fragment = script
                .split(" && ")
                .find(|part| part.contains("NUM_JOBS="))
                .expect("the script exports NUM_JOBS");
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(format!("{fragment} && echo $NUM_JOBS"))
                .env("NIX_BUILD_CORES", cores)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        assert_eq!(jobs("12"), "12");
        assert_eq!(jobs("3"), "3");
        assert_ne!(jobs("0"), "0");
    }

    /// The run script of a build script compiled for the host when
    /// `for_host` is set, and for the cross target otherwise.
    fn run_script_with_tools(for_host: bool, tools: &CargoContext) -> String {
        let mut bs_compile = make_doc_unit("my-lib", &[], &[], true);
        bs_compile.kind = UnitKind::BuildScriptCompile;
        bs_compile.key = "my-lib-bsc".into();
        bs_compile.crate_types = vec!["bin".into()];
        let mut run = make_doc_unit("my-lib", &[], &[], true);
        run.kind = UnitKind::BuildScriptRun;
        run.key = "my-lib-bsr".into();
        run.build_script_compile_key = Some("my-lib-bsc".into());
        run.for_host = for_host;
        let units = vec![bs_compile, run];
        let key_to_idx = HashMap::from([
            ("my-lib-bsc".to_string(), 0_usize),
            ("my-lib-bsr".to_string(), 1_usize),
        ]);
        let dep_drv_map = HashMap::from([(
            "my-lib-bsc".to_string(),
            "/nix/store/dddddddddddddddddddddddddddddddd-bs.drv".to_string(),
        )]);
        build_run_script(
            &[],
            &units[1],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/cc/bin",
            &None,
            "",
            &TargetConfig::with_target("aarch64-unknown-linux-gnu"),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            tools,
        )
        .unwrap()
    }

    fn test_tools() -> CargoContext {
        CargoContext {
            cargo: Some("/nix/store/cargo-bin/bin/cargo".into()),
            rustdoc: "/nix/store/rustdoc-bin/bin/rustdoc".into(),
            cargo_closure: vec![],
            rustdoc_closure: vec![],
            nightly: false,
            config_env: vec![],
            config_env_store: None,
            tool_dirs: vec![],
            tool_closure: vec![],
            link_build_id: false,
            target_linker: Some("/nix/store/cross-cc/bin/aarch64-unknown-linux-gnu-gcc".into()),
            target_linker_closure: vec![],
            host_linker: None,
            host_linker_closure: vec![],
            link_tools: vec![],
            linker_input_dirs: vec![],
            linker_input_closure: vec![],
        }
    }

    /// Cargo sets these for every build script, and av-scenechange's
    /// unwraps `CARGO_ENCODED_RUSTFLAGS`.
    #[test]
    fn run_script_exports_cargo_tool_variables() {
        let script = run_script_with_tools(false, &test_tools());
        for export in [
            "export CARGO_ENCODED_RUSTFLAGS='' && ",
            "export RUSTDOC=rustdoc && ",
            "export RUSTC=rustc && ",
            "export CARGO=/nix/store/cargo-bin/bin/cargo && ",
            "export RUSTC_LINKER=/nix/store/cross-cc/bin/aarch64-unknown-linux-gnu-gcc && ",
            "export CARGO_CFG_FEATURE='' && ",
        ] {
            assert!(script.contains(export), "missing {export:?} in {script}");
        }
        assert!(!script.contains("RUSTC_WRAPPER"));
        assert!(!script.contains("RUSTC_WORKSPACE_WRAPPER"));
    }

    /// A host unit's build script sees no linker unless Cargo's
    /// configuration sets one for the host triple.
    #[test]
    fn host_run_script_names_only_a_configured_host_linker() {
        let script = run_script_with_tools(true, &test_tools());
        assert!(!script.contains("RUSTC_LINKER"), "{script}");
        let tools = CargoContext {
            host_linker: Some("/nix/store/clang/bin/clang".into()),
            ..test_tools()
        };
        let script = run_script_with_tools(true, &tools);
        assert!(
            script.contains("export RUSTC_LINKER=/nix/store/clang/bin/clang && "),
            "{script}"
        );
    }

    /// Without `cargo` on the planner's `PATH`, `CARGO` stays unset rather
    /// than naming a binary the sandbox cannot run.
    #[test]
    fn run_script_without_cargo_leaves_cargo_unset() {
        let tools = CargoContext {
            cargo: None,
            ..test_tools()
        };
        let script = run_script_with_tools(false, &tools);
        assert!(!script.contains("export CARGO="), "{script}");
    }

    #[test]
    fn build_doc_script_no_cap_lints_for_local() {
        let unit = make_doc_unit("my-lib", &[], &[], true);
        let units = vec![unit];
        let key_to_idx = HashMap::from([("my-lib-doc".to_string(), 0_usize)]);
        let dep_drv_map = HashMap::new();

        let script = build_doc_script(
            &units[0],
            &units,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            &TargetConfig::native(),
            false,
            &[],
            &[],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project-src",
            &[],
        )
        .unwrap();

        assert!(!script.contains("--cap-lints"));
    }

    // -- TestCompile CARGO_MANIFEST_DIR symlink tests ----------------------------

    fn make_test_compile_unit(name: &str, project_root: &str) -> NixUnit {
        NixUnit {
            key: format!("{}-test", name),
            drv_name: format!("{}-0.1.0-{}-test", name, name),
            kind: UnitKind::TestCompile,
            source_file: format!(
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{}/src/lib.rs",
                name
            ),
            crate_name: name.replace('-', "_"),
            crate_types: vec!["lib".to_string()],
            edition: "2021".into(),
            features: Vec::new(),
            dep_extern: Vec::new(),
            all_dep_keys: Vec::new(),
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: format!("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{}", name),
            original_manifest_dir: format!("{}/{}", project_root, name),
            cargo_envs: vec![("CARGO_PKG_NAME".into(), name.into())],
            extra_filename: "-abc123".into(),
            needs_linker: true,
            passes_link_libs: true,
            is_local: true,
            links: None,
            links_dep_keys: Vec::new(),
            is_root: true,
            target_name: name.to_string(),
            target_kind: String::new(),
            for_host: false,
            compile_test: true,
            bin_exes: Vec::new(),
            profile: Default::default(),
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        }
    }

    fn test_compile_script(unit: &NixUnit) -> String {
        let units = vec![unit.clone()];
        build_compile_script(
            &units[0],
            &units,
            &HashMap::new(),
            &HashMap::new(),
            "/nix/store/rustc-bin/bin/rustc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            "/nix/store/cc/bin",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-my-lib",
            &[],
            &CargoContext::default(),
            &[],
            "",
        )
        .unwrap()
    }

    /// The manifest dir a test binary bakes in must not depend on
    /// where the checkout happens to live, or the same source compiled from
    /// two directories produces two derivations and neither can reuse the
    /// other's build.
    #[test]
    fn test_compile_script_ignores_checkout_location() {
        let a = make_test_compile_unit("my-lib", "/home/dev/workspace-1");
        let b = make_test_compile_unit("my-lib", "/home/dev/workspace-2");
        assert_eq!(test_compile_script(&a), test_compile_script(&b));
    }

    /// The compile step reaches the crate's store path through the
    /// descriptor, and never writes outside the sandbox's own tree.
    #[test]
    fn test_compile_script_opens_the_store_path_on_the_descriptor() {
        let unit = make_test_compile_unit("my-lib", "/home/dev/workspace-1");
        let script = test_compile_script(&unit);
        assert!(
            script.contains(&format!(
                "exec {TEST_MANIFEST_DIR_FD}<{} && ",
                shell_quote(&unit.manifest_dir)
            )),
            "{script}"
        );
        assert!(
            script.contains(&format!(
                "export CARGO_MANIFEST_DIR={} && ",
                shell_quote(&test_manifest_dir())
            )),
            "{script}"
        );
        assert!(!script.contains("/tmp"), "{script}");
    }

    // -- cross-compile link directive scoping ------------------------------

    const HOST_BS_DRV: &str = "/nix/store/dddddddddddddddddddddddddddddddd-sys-host-bs.drv";
    const TARGET_BS_DRV: &str = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-sys-target-bs.drv";

    /// A cross build in which a `-sys` crate is planned twice, once for the
    /// host because a proc macro needs it and once for the requested target.
    /// The target bin reaches the host build-script-run unit through
    /// `all_dep_keys`, because the proc macro is an ordinary `--extern` dep
    /// and the closure walk does not stop at it.
    ///
    /// The two build scripts print different directives, since the host one
    /// resolves the system library through the host pkg-config while the
    /// target one builds the bundled copy.
    fn cross_units() -> (
        Vec<NixUnit>,
        HashMap<String, usize>,
        HashMap<String, String>,
    ) {
        let mut host_sys = make_doc_unit("sys-host", &[], &[], false);
        host_sys.key = "sys-host".into();
        host_sys.kind = UnitKind::Compile;
        host_sys.for_host = true;
        host_sys.build_script_dep = Some("sys-host-bs".into());

        let mut target_sys = make_doc_unit("sys-target", &[], &[], false);
        target_sys.key = "sys-target".into();
        target_sys.kind = UnitKind::Compile;
        target_sys.build_script_dep = Some("sys-target-bs".into());

        let mut app = make_doc_unit("app", &[], &[("mymacro", "sys-host")], true);
        app.key = "app".into();
        app.kind = UnitKind::Compile;
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        app.all_dep_keys = vec!["sys-host".into(), "sys-target".into()];

        let units = vec![app, host_sys, target_sys];
        let key_to_idx = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        let dep_drv_map = HashMap::from([
            ("sys-host-bs".to_string(), HOST_BS_DRV.to_string()),
            ("sys-target-bs".to_string(), TARGET_BS_DRV.to_string()),
        ]);
        (units, key_to_idx, dep_drv_map)
    }

    /// A linking unit asks the linker for a GNU build ID only when
    /// `separateDebugInfo` needs one.
    #[test]
    fn link_build_id_reaches_linking_units_when_asked() {
        let mut app = make_doc_unit("app", &[], &[], true);
        app.kind = UnitKind::Compile;
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        let units = vec![app];
        let key_to_idx = HashMap::from([(units[0].key.clone(), 0_usize)]);
        let script = |build_id: bool| {
            build_compile_script(
                &units[0],
                &units,
                &key_to_idx,
                &HashMap::new(),
                "/nix/store/rustc-bin/bin/rustc",
                "",
                "/nix/store/rust-sysroot",
                "/nix/store/coreutils/bin",
                "/nix/store/cc/bin",
                &TargetConfig::native(),
                &[],
                &[],
                &[],
                &[],
                SRC_STORE,
                &[],
                &CargoContext {
                    link_build_id: build_id,
                    ..CargoContext::default()
                },
                &[],
                "",
            )
            .unwrap()
        };
        assert!(script(true).contains("-C link-arg=-Wl,--build-id"));
        assert!(!script(false).contains("--build-id"));
    }

    /// A linker that Cargo's configuration sets for the host triple reaches
    /// a linking unit together with the tool its rustflags name and with
    /// `linkerInputs`. The other tools of `nativeBuildInputs` reach no
    /// linking unit, and a unit that does not link gets none of this.
    #[test]
    fn linking_units_take_the_linker_and_the_tools_their_link_names() {
        let mut app = make_doc_unit("app", &[], &[], true);
        app.kind = UnitKind::Compile;
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        app.for_host = true;
        app.profile.rustflags = vec!["-C".into(), "link-arg=-fuse-ld=mold".into()];
        let mut plain = app.clone();
        plain.key = "plain".into();
        plain.profile.rustflags = vec![];
        let mut lib = make_doc_unit("lib", &[], &[], true);
        lib.kind = UnitKind::Compile;
        lib.for_host = true;
        let units = vec![app, plain, lib];
        let key_to_idx: HashMap<String, usize> = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        let tool = |value: &str| {
            (
                LinkTool {
                    value: value.into(),
                    bin_dir: Some(format!("/nix/store/{value}/bin")),
                    path: format!("/nix/store/{value}/bin/ld.{value}"),
                },
                vec![format!("/nix/store/{value}")],
            )
        };
        let tools = CargoContext {
            host_linker: Some("/nix/store/clang/bin/clang".into()),
            host_linker_closure: vec!["/nix/store/clang".into()],
            tool_dirs: vec!["/nix/store/protobuf/bin".into()],
            tool_closure: vec!["/nix/store/protobuf".into()],
            link_tools: vec![tool("lld"), tool("mold")],
            linker_input_dirs: vec!["/nix/store/declared/bin".into()],
            linker_input_closure: vec!["/nix/store/declared".into()],
            ..CargoContext::default()
        };
        let script = |idx: usize| {
            build_compile_script(
                &units[idx],
                &units,
                &key_to_idx,
                &HashMap::new(),
                "/nix/store/rustc-bin/bin/rustc",
                "",
                "/nix/store/rust-sysroot",
                "/nix/store/coreutils/bin",
                "/nix/store/cc/bin",
                &TargetConfig::native(),
                &[],
                &[],
                &[],
                &[],
                SRC_STORE,
                &[],
                &tools,
                &[],
                "",
            )
            .unwrap()
        };
        let linking = script(0);
        assert!(
            linking.contains("-C linker=/nix/store/clang/bin/clang"),
            "{linking}"
        );
        assert!(
            linking.contains(
                "export PATH=/nix/store/cc/bin:/nix/store/mold/bin:/nix/store/declared/bin && "
            ),
            "{linking}"
        );
        assert_eq!(
            tools.link_closure(&units[0], &TargetConfig::native()),
            ["/nix/store/clang", "/nix/store/mold", "/nix/store/declared"]
        );
        let unnamed = script(1);
        assert!(
            unnamed.contains("export PATH=/nix/store/cc/bin:/nix/store/declared/bin && "),
            "{unnamed}"
        );
        let library = script(2);
        assert!(!library.contains("linker="), "{library}");
        assert!(!library.contains("/nix/store/declared/bin"), "{library}");
        for script in [&linking, &unnamed, &library] {
            assert!(!script.contains("protobuf"), "{script}");
        }
    }

    /// `ld.<name>` is the lookup for an ELF target, so a unit built for a
    /// Windows target takes no tool from a `-fuse-ld=` flag.
    #[test]
    fn cross_target_unit_of_another_object_format_names_no_link_tool() {
        let mut app = make_doc_unit("app", &[], &[], true);
        app.needs_linker = true;
        app.for_host = false;
        app.profile.rustflags = vec!["-Clink-arg=-fuse-ld=lld".into()];
        let tools = CargoContext {
            link_tools: vec![(
                LinkTool {
                    value: "lld".into(),
                    bin_dir: Some("/nix/store/lld/bin".into()),
                    path: "/nix/store/lld/bin/ld.lld".into(),
                },
                vec!["/nix/store/lld".into()],
            )],
            ..CargoContext::default()
        };
        let msvc = TargetConfig::with_target("x86_64-pc-windows-msvc");
        assert!(tools.link_closure(&app, &msvc).is_empty());
        let elf = TargetConfig::with_target("aarch64-unknown-linux-gnu");
        assert_eq!(tools.link_closure(&app, &elf), ["/nix/store/lld"]);
    }

    fn cross_link_script(units: &[NixUnit], dep_drv_map: &HashMap<String, String>) -> String {
        let key_to_idx = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        build_compile_script(
            &units[0],
            units,
            &key_to_idx,
            dep_drv_map,
            "/nix/store/rustc-bin/bin/rustc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            "/nix/store/cc/bin",
            &TargetConfig::with_target("aarch64-unknown-linux-gnu"),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
            &[],
            "",
        )
        .unwrap()
    }

    /// A host build script's `cargo:rustc-link-search` must not reach the
    /// cross linker, because rustc searches `-L` directories in the order it
    /// receives them and would resolve the archive out of the host one.
    #[test]
    fn cross_link_unit_skips_host_build_script_directives() {
        let (units, _, dep_drv_map) = cross_units();
        let script = cross_link_script(&units, &dep_drv_map);
        let host = downstream_placeholder(HOST_BS_DRV, "out").unwrap();
        let target = downstream_placeholder(TARGET_BS_DRV, "out").unwrap();
        assert!(
            script.contains(&target),
            "the target build script's directives must still be read"
        );
        assert!(
            !script.contains(&host),
            "a host build script's link directives must not reach the cross linker"
        );
    }

    /// The inputs and the script must name the same build scripts, or the
    /// derivation depends on an output it never reads and rebuilds when that
    /// output changes.
    #[test]
    fn linked_build_script_keys_scopes_to_compile_kind() {
        let (units, key_to_idx, _) = cross_units();
        assert_eq!(
            linked_build_script_keys(&units[0], &units, &key_to_idx),
            vec!["sys-target-bs"]
        );
    }

    /// A native build plans one compile kind, so every build script in the
    /// closure still reaches the linker and no derivation hash moves.
    #[test]
    fn native_link_unit_keeps_every_build_script() {
        let (mut units, key_to_idx, _) = cross_units();
        for unit in &mut units {
            unit.for_host = true;
        }
        assert_eq!(
            linked_build_script_keys(&units[0], &units, &key_to_idx),
            vec!["sys-host-bs", "sys-target-bs"]
        );
    }

    // -- job server opt-in tests ------------------------------------------------

    const BS_COMPILE_DRV: &str = "/nix/store/dddddddddddddddddddddddddddddddd-bs.drv";

    fn jobserver_attr(units: &[NixUnit], idx: usize) -> Option<String> {
        let key_to_idx: HashMap<String, usize> = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        let dep_drv_map = units
            .iter()
            .filter(|u| u.kind == UnitKind::BuildScriptCompile)
            .map(|u| (u.key.clone(), BS_COMPILE_DRV.to_string()))
            .collect();
        let drv = construct_derivation(
            units,
            idx,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/bash/bin/bash",
            "/nix/store/bash",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/cc/bin",
            &[],
            "x86_64-linux",
            &[],
            &None,
            "",
            &[],
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            false,
            &[],
            None,
            &[],
            &[],
            &[],
            &[],
            &test_policy(),
            &CargoContext::default(),
        )
        .unwrap();
        drv["env"]["__jobserver"].as_str().map(str::to_string)
    }

    /// The derivation of `units[idx]`, with `passthru_envs` forwarded and
    /// every unit registered under a distinct derivation path.
    fn drv_of(
        units: &[NixUnit],
        idx: usize,
        passthru_envs: &[(String, String)],
    ) -> serde_json::Value {
        let key_to_idx: HashMap<String, usize> = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        let dep_drv_map: HashMap<String, String> = units
            .iter()
            .map(|u| (u.key.clone(), drv_path_of(&u.key)))
            .collect();
        construct_derivation(
            units,
            idx,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/bash/bin/bash",
            "/nix/store/bash",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/cc/bin",
            &[],
            "x86_64-linux",
            &[],
            &None,
            "",
            &[],
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            passthru_envs,
            &[],
            &[],
            SRC_STORE,
            false,
            &[],
            None,
            &[],
            &[],
            &[],
            &[],
            &test_policy(),
            &CargoContext::default(),
        )
        .unwrap()
    }

    fn drv_path_of(key: &str) -> String {
        format!("/nix/store/{}-{}.drv", "d".repeat(32), key)
    }

    /// `inputSrcs` of `units[idx]`.
    fn input_srcs_of(units: &[NixUnit], idx: usize) -> Vec<String> {
        drv_of(units, idx, &[])["inputSrcs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    /// An integration test names each binary of its package through
    /// `CARGO_BIN_EXE_<name>`, whose hyphen Bash cannot export, so the
    /// variable is a derivation attribute pointing into the binary's
    /// output.
    #[test]
    fn integration_test_reads_package_binaries_from_derivation_env() {
        let mut tool = unit_of_kind("tool", UnitKind::Compile);
        tool.crate_name = "app_tool".into();
        tool.crate_types = vec!["bin".into()];
        let mut test = unit_of_kind("runs", UnitKind::TestCompile);
        test.bin_exes = vec![
            ("app-tool".into(), Some("tool".into())),
            ("perf-only".into(), None),
        ];
        let drv = drv_of(&[tool.clone(), test], 1, &[]);

        let placeholder = downstream_placeholder(&drv_path_of("tool"), "out").unwrap();
        assert_eq!(
            drv["env"]["CARGO_BIN_EXE_app-tool"],
            format!("{placeholder}/{}", tool.output_lib_filename())
        );
        assert_eq!(
            drv["env"]["CARGO_BIN_EXE_perf-only"],
            "placeholder:perf-only"
        );
        assert!(drv["inputDrvs"].get(drv_path_of("tool")).is_some(), "{drv}");
        assert!(
            !drv["args"][1]
                .as_str()
                .unwrap()
                .contains("export CARGO_BIN_EXE")
        );
    }

    /// A passthrough variable whose name Bash cannot export reaches the
    /// build script through the derivation's environment. One Bash accepts
    /// stays an export, so its derivation does not move.
    #[test]
    fn hyphenated_passthru_env_is_a_derivation_attribute() {
        let mut units = build_script_units(&[]);
        let passthru = [
            ("MY_FLAG".to_string(), "a".to_string()),
            ("MY-FLAG".to_string(), "b".to_string()),
        ];
        let drv = drv_of(&units, 1, &passthru);
        let script = drv["args"][1].as_str().unwrap();
        assert!(script.contains("export MY_FLAG=a && "), "{script}");
        assert!(!script.contains("MY-FLAG"), "{script}");
        assert_eq!(drv["env"]["MY-FLAG"], "b");
        assert!(drv["env"].get("MY_FLAG").is_none());

        units[1].kind = UnitKind::Compile;
        assert!(drv_of(&units, 1, &passthru)["env"].get("MY-FLAG").is_none());
    }

    /// A lock bump that changes one crate moves only the units that read
    /// that crate, so no unit lists the vendor farm itself. A build-script
    /// run reads its own crate and its build dependencies, and a linking
    /// unit reads the crates whose build scripts point its linker at them.
    #[test]
    fn units_read_their_crates_not_the_vendor_farm() {
        let store = |c: char, name: &str| format!("/nix/store/{}-{name}", c.to_string().repeat(32));
        let vendor = store('v', "vendor");
        let vendored = |key: &str, kind: UnitKind, dir: &str| {
            let mut u = unit_of_kind(key, kind);
            u.is_local = false;
            u.manifest_dir = dir.to_string();
            u.source_file = format!("{dir}/src/lib.rs");
            u
        };
        let cc = vendored("cc", UnitKind::Compile, &store('a', "cc-1.0.0"));
        let unrelated = vendored(
            "unrelated",
            UnitKind::Compile,
            &store('b', "unrelated-1.0.0"),
        );
        let sys = store('c', "sys-1.0.0");
        let mut bsc = vendored("sys-bsc", UnitKind::BuildScriptCompile, &sys);
        bsc.crate_types = vec!["bin".into()];
        bsc.all_dep_keys = vec!["cc".into()];
        let mut bsr = vendored("sys-bsr", UnitKind::BuildScriptRun, &sys);
        bsr.build_script_compile_key = Some("sys-bsc".into());
        let mut lib = vendored("sys", UnitKind::Compile, &sys);
        lib.build_script_dep = Some("sys-bsr".into());
        let mut app = unit_of_kind("app", UnitKind::Compile);
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        app.dep_extern = vec![("sys".into(), "sys".into())];
        app.all_dep_keys = vec!["sys".into()];
        let units = vec![cc, unrelated, bsc, bsr, lib, app];

        let run = input_srcs_of(&units, 3);
        assert!(run.contains(&sys), "{run:?}");
        assert!(run.contains(&store('a', "cc-1.0.0")), "{run:?}");
        assert!(!run.contains(&vendor), "{run:?}");
        assert!(!run.contains(&store('b', "unrelated-1.0.0")), "{run:?}");

        let link = input_srcs_of(&units, 5);
        assert!(link.contains(&sys), "{link:?}");
        assert!(!link.contains(&vendor), "{link:?}");
        assert!(!link.contains(&store('b', "unrelated-1.0.0")), "{link:?}");
    }

    const PKG_CONFIG_DIR: &str = "/nix/store/ssssssssssssssssssssssssssssssss-openssl-dev";

    /// The derivation of `units[idx]` in a shell whose `PKG_CONFIG_PATH`
    /// names `PKG_CONFIG_DIR`, with the workspace opting `opted_in` in.
    fn with_pkg_config(units: &[NixUnit], idx: usize, opted_in: &[String]) -> serde_json::Value {
        with_pkg_config_path(
            units,
            idx,
            opted_in,
            &format!("{PKG_CONFIG_DIR}/lib/pkgconfig"),
        )
    }

    /// [`with_pkg_config`] with `PKG_CONFIG_PATH` set to `pkg_config_path`.
    fn with_pkg_config_path(
        units: &[NixUnit],
        idx: usize,
        opted_in: &[String],
        pkg_config_path: &str,
    ) -> serde_json::Value {
        let key_to_idx: HashMap<String, usize> = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        let dep_drv_map: HashMap<String, String> = units
            .iter()
            .map(|u| {
                let drv = format!("/nix/store/{}-{}.drv", "d".repeat(32), u.key);
                (u.key.clone(), drv)
            })
            .collect();
        construct_derivation(
            units,
            idx,
            &key_to_idx,
            &dep_drv_map,
            "/nix/store/bash/bin/bash",
            "/nix/store/bash",
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/rustdoc-bin/bin/rustdoc",
            "",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin/mkdir",
            "/nix/store/coreutils",
            "/nix/store/cc/bin",
            &[],
            "x86_64-linux",
            &[],
            &Some("/nix/store/pkg-config/bin/pkg-config".into()),
            pkg_config_path,
            &[PKG_CONFIG_DIR.to_string()],
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            opted_in,
            &[],
            &[],
            &[],
            SRC_STORE,
            false,
            &[],
            None,
            &[],
            &[],
            &[],
            &[],
            &test_policy(),
            &CargoContext::default(),
        )
        .unwrap()
    }

    /// Cargo hands a build script's `cargo:rustc-link-lib` directives to the
    /// package's library only, and its binary links them through the rlib.
    /// Its `cargo:rustc-link-search` directories reach both.
    #[test]
    fn binary_of_a_library_package_links_its_build_script_libraries_through_the_rlib() {
        let mut units = build_script_units(&[]);
        let mut bin = unit_of_kind("my-bin", UnitKind::Compile);
        bin.crate_types = vec!["bin".into()];
        bin.needs_linker = true;
        bin.build_script_dep = Some("my-lib-bsr".into());
        units.push(bin);
        let script = |units: &[NixUnit]| {
            drv_of(units, 2, &[])["args"][1]
                .as_str()
                .unwrap()
                .to_string()
        };

        units[2].passes_link_libs = false;
        let without_lib = script(&units);
        assert!(
            !without_lib.contains("cargo:rustc-link-lib="),
            "{without_lib}"
        );
        assert!(
            without_lib.contains("cargo:rustc-link-search="),
            "{without_lib}"
        );

        units[2].passes_link_libs = true;
        assert!(script(&units).contains("cargo:rustc-link-lib="));
    }

    /// A `-sys` crate that can build its library from bundled sources is
    /// told to use pkg-config only when pkg-config can find the library.
    /// `libsqlite3-sys` with `bundled` otherwise asks the linker for a
    /// system `-lsqlite3` that no input provides.
    #[test]
    fn sys_crate_uses_pkg_config_only_when_its_library_is_on_the_path() {
        let mut units = build_script_units(&[]);
        units[1].links = Some("sqlite3".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let script = |units: &[NixUnit]| {
            with_pkg_config_path(units, 1, &[], &path)["args"][1]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(!script(&units).contains("LIBSQLITE3_SYS_USE_PKG_CONFIG"));

        std::fs::write(dir.path().join("sqlite3.pc"), "").unwrap();
        assert!(script(&units).contains("export LIBSQLITE3_SYS_USE_PKG_CONFIG=1 && "));
    }

    fn reads_pkg_config_inputs(drv: &serde_json::Value) -> bool {
        let srcs = drv["inputSrcs"].as_array().unwrap();
        let script = drv["args"][1].as_str().unwrap();
        let in_srcs = srcs.iter().any(|s| s == PKG_CONFIG_DIR);
        assert_eq!(
            in_srcs,
            script.contains("export PKG_CONFIG_PATH="),
            "{script}"
        );
        in_srcs
    }

    /// A linking unit finds a system library through the build-script output
    /// that names it, whose references Nix mounts, so the shell's
    /// `PKG_CONFIG_PATH` is no input of it.
    #[test]
    fn linking_units_take_no_pkg_config_inputs() {
        let mut app = unit_of_kind("app", UnitKind::Compile);
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        assert!(!reads_pkg_config_inputs(&with_pkg_config(&[app], 0, &[])));
    }

    /// Only a build script that can reach pkg-config sees the shell's
    /// `PKG_CONFIG_PATH`: one with a pkg-config driving build dependency, one
    /// of a package that declares `links`, or one the workspace opts in.
    #[test]
    fn build_scripts_take_pkg_config_inputs_when_they_can_reach_it() {
        let plain = build_script_units(&["cc"]);
        assert!(!reads_pkg_config_inputs(&with_pkg_config(&plain, 2, &[])));

        let probing = build_script_units(&["pkg-config"]);
        assert!(reads_pkg_config_inputs(&with_pkg_config(&probing, 2, &[])));

        let mut linking = build_script_units(&["cc"]);
        linking[2].links = Some("ssl".into());
        assert!(reads_pkg_config_inputs(&with_pkg_config(&linking, 2, &[])));

        let opted_in = with_pkg_config(&plain, 2, &["my-lib-bsr".to_string()]);
        assert!(reads_pkg_config_inputs(&opted_in));
    }

    fn unit_of_kind(name: &str, kind: UnitKind) -> NixUnit {
        let mut unit = make_doc_unit(name, &[], &[], true);
        unit.key = name.to_string();
        unit.kind = kind;
        unit
    }

    /// A build script's compile and run units, preceded by one dependency of
    /// the script for each package in `build_deps`.
    fn build_script_units(build_deps: &[&str]) -> Vec<NixUnit> {
        let mut units: Vec<NixUnit> = build_deps
            .iter()
            .map(|dep| unit_of_kind(dep, UnitKind::Compile))
            .collect();
        let mut bs_compile = unit_of_kind("my-lib-bsc", UnitKind::BuildScriptCompile);
        bs_compile.crate_types = vec!["bin".into()];
        bs_compile.all_dep_keys = build_deps.iter().map(|dep| dep.to_string()).collect();
        let mut run = unit_of_kind("my-lib-bsr", UnitKind::BuildScriptRun);
        run.build_script_compile_key = Some("my-lib-bsc".into());
        units.push(bs_compile);
        units.push(run);
        units
    }

    #[test]
    fn codegen_units_opt_into_jobserver() {
        for kind in [
            UnitKind::Compile,
            UnitKind::TestCompile,
            UnitKind::BuildScriptCompile,
        ] {
            let units = vec![unit_of_kind("my-lib", kind)];
            assert_eq!(jobserver_attr(&units, 0).as_deref(), Some("1"), "{kind:?}");
        }
    }

    #[test]
    fn units_without_codegen_stay_out_of_jobserver() {
        for kind in [UnitKind::Check, UnitKind::Doc] {
            let units = vec![unit_of_kind("my-lib", kind)];
            assert_eq!(jobserver_attr(&units, 0), None, "{kind:?}");
        }
    }

    #[test]
    fn build_script_run_opts_in_through_its_dependencies() {
        for dep in ["jobserver", "cmake", "autotools"] {
            let units = build_script_units(&["cc", dep]);
            let run = units.len() - 1;
            assert_eq!(jobserver_attr(&units, run).as_deref(), Some("1"), "{dep}");
        }
    }

    /// `cc` without its `parallel` feature compiles one object at a time and
    /// never reads the job server.
    #[test]
    fn build_script_run_without_jobserver_dependency_stays_out() {
        for deps in [&[][..], &["cc"][..]] {
            let units = build_script_units(deps);
            let run = units.len() - 1;
            assert_eq!(jobserver_attr(&units, run), None, "{deps:?}");
        }
    }

    fn find_on_path(name: &str) -> PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("{name} is not on PATH"))
    }

    /// Runs a generated compile script with a real rustc against a job server
    /// FIFO in the form a Nix job server passes, and watches the FIFO with inotify.  rustc
    /// reads a token for its second codegen unit, so a read proves rustc
    /// joined the pool, and the byte count afterwards proves it gave every
    /// token back.
    #[cfg(target_os = "linux")]
    #[test]
    fn compile_script_rustc_takes_tokens_from_jobserver() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        const TOKENS: &[u8] = b"++++";

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib.rs");
        let body: String = (0..64)
            .map(|i| {
                format!(
                    "pub mod m{i} {{ pub fn f(x: u64) -> u64 {{ (0..x).map(|v| v.wrapping_mul({i})).sum() }} }}\n"
                )
            })
            .collect();
        std::fs::write(&src, body).unwrap();

        let fifo = dir.path().join("jobserver");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        // Holding a read-write descriptor keeps the tokens in the FIFO while
        // no other process has it open.
        let mut pool = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        std::io::Write::write_all(&mut pool, TOKENS).unwrap();

        let inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(inotify >= 0);
        assert!(unsafe { libc::inotify_add_watch(inotify, fifo_c.as_ptr(), libc::IN_ACCESS) } >= 0);

        let rustc = find_on_path("rustc");
        let sysroot = Command::new(&rustc)
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let sysroot = String::from_utf8(sysroot.stdout).unwrap();
        let coreutils = find_on_path("cat").parent().unwrap().to_path_buf();

        let mut unit = unit_of_kind("pool-probe", UnitKind::Compile);
        unit.source_file = src.to_string_lossy().into_owned();
        unit.manifest_dir = dir.path().to_string_lossy().into_owned();
        let units = vec![unit];
        let key_to_idx = HashMap::from([("pool-probe".to_string(), 0_usize)]);
        let script = build_compile_script(
            &units[0],
            &units,
            &key_to_idx,
            &HashMap::new(),
            rustc.to_str().unwrap(),
            "",
            sysroot.trim(),
            coreutils.to_str().unwrap(),
            "/nix/store/cc/bin",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
            &[],
            "",
        )
        .unwrap();

        let out = dir.path().join("out");
        let status = Command::new(find_on_path("bash"))
            .current_dir(dir.path())
            .arg("-c")
            .arg(&script)
            .env("out", &out)
            .env(
                "CARGO_MAKEFLAGS",
                format!("--jobserver-auth=fifo:{}", fifo.display()),
            )
            .status()
            .unwrap();
        let diagnostics = std::fs::read_to_string(out.join("diagnostics")).unwrap_or_default();
        assert!(status.success(), "rustc failed:\n{diagnostics}");
        assert!(
            !diagnostics.contains("failed to connect to jobserver"),
            "rustc rejected the job server:\n{diagnostics}"
        );

        let mut events = [0_u8; 4096];
        let n = unsafe { libc::read(inotify, events.as_mut_ptr().cast(), events.len()) };
        unsafe { libc::close(inotify) };
        assert!(n > 0, "rustc never read a token from the job server");

        let mut returned = Vec::new();
        let _ = pool.read_to_end(&mut returned);
        assert_eq!(returned, TOKENS, "rustc kept or forged tokens");
    }

    /// A stand-in rustc writes one line to `stderr` and then waits until the
    /// test has read that line from the script's `stderr`.  The line must
    /// therefore arrive while rustc still runs, and it must also land in
    /// `$out/diagnostics` exactly once, next to rustc's exit status.
    #[test]
    fn compile_script_streams_stderr_while_rustc_runs() {
        use std::io::BufRead;

        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let rustc = dir.path().join("rustc");
        std::fs::write(
            &rustc,
            format!(
                "#!{}\necho '{{\"artifact\":\"x.rmeta\",\"emit\":\"metadata\"}}' >&2\nwhile [ ! -e {} ]; do sleep 0.05; done\necho out\nexit 3\n",
                find_on_path("bash").display(),
                go.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let coreutils = find_on_path("tee").parent().unwrap().to_path_buf();

        let units = vec![unit_of_kind("stream-probe", UnitKind::Compile)];
        let key_to_idx = HashMap::from([("stream-probe".to_string(), 0_usize)]);
        let script = build_compile_script(
            &units[0],
            &units,
            &key_to_idx,
            &HashMap::new(),
            rustc.to_str().unwrap(),
            "",
            "/nix/store/rust-sysroot",
            coreutils.to_str().unwrap(),
            "/nix/store/cc/bin",
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
            &[],
            "",
        )
        .unwrap();

        let out = dir.path().join("out");
        let mut child = Command::new(find_on_path("bash"))
            .current_dir(dir.path())
            .arg("-c")
            .arg(&script)
            .env("out", &out)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Releases the stand-in if the line never streams, so a regression
        // fails the test instead of hanging it.
        let watchdog_go = go.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            let _ = std::fs::write(watchdog_go, "");
        });
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        assert!(!go.exists(), "the line arrived only after rustc exited");
        assert!(line.contains("x.rmeta"), "{line:?}");
        std::fs::write(&go, "").unwrap();

        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "out\n");
        assert_eq!(
            std::fs::read_to_string(out.join("diagnostics")).unwrap(),
            "{\"artifact\":\"x.rmeta\",\"emit\":\"metadata\"}\n"
        );
    }

    // -- pipelined compilation tests --------------------------------------------

    fn compile_script_of(
        units: &[NixUnit],
        idx: usize,
        dep_drv_map: &HashMap<String, String>,
    ) -> String {
        compile_script_with(
            units,
            idx,
            dep_drv_map,
            "/nix/store/rustc-bin/bin/rustc",
            "/nix/store/rust-sysroot",
            "/nix/store/coreutils/bin",
            "/nix/store/cc/bin",
        )
    }

    fn compile_script_with(
        units: &[NixUnit],
        idx: usize,
        dep_drv_map: &HashMap<String, String>,
        rustc: &str,
        sysroot: &str,
        coreutils: &str,
        cc: &str,
    ) -> String {
        let key_to_idx = units
            .iter()
            .enumerate()
            .map(|(i, u)| (u.key.clone(), i))
            .collect();
        build_compile_script(
            &units[idx],
            units,
            &key_to_idx,
            dep_drv_map,
            rustc,
            "",
            sysroot,
            coreutils,
            cc,
            &TargetConfig::native(),
            &[],
            &[],
            &[],
            &[],
            SRC_STORE,
            &[],
            &CargoContext::default(),
            &[],
            "",
        )
        .unwrap()
    }

    #[test]
    fn metadata_half_skips_codegen_and_drops_the_rlib_stub() {
        let mut unit = unit_of_kind("my-lib", UnitKind::Compile);
        unit.pipeline = PipelineRole::Metadata;
        let script = compile_script_of(&[unit], 0, &HashMap::new());
        assert!(script.contains(" -Z no-codegen "));
        assert!(script.contains("export RUSTC_BOOTSTRAP=1 && "));
        assert!(
            script
                .contains("/nix/store/coreutils/bin/rm -f $out/libmy_lib-abc123.rlib; exit $__rs")
        );
    }

    #[test]
    fn whole_unit_of_pipelined_build_sets_rustc_bootstrap_only() {
        let mut unit = unit_of_kind("my-lib", UnitKind::Compile);
        unit.pipeline = PipelineRole::Whole;
        let script = compile_script_of(&[unit.clone()], 0, &HashMap::new());
        assert!(script.contains("export RUSTC_BOOTSTRAP=1 && "));
        assert!(!script.contains("no-codegen"));
        assert!(!script.contains("/rm "));

        unit.pipeline = PipelineRole::Off;
        let script = compile_script_of(&[unit], 0, &HashMap::new());
        assert!(!script.contains("RUSTC_BOOTSTRAP"));
    }

    /// Builds a split library's halves, a library against the metadata half
    /// and a binary against the link halves, with the real rustc and the
    /// scripts cargo-schnee generates, and runs the binary.  The crate hash
    /// of both halves must agree, or the final link fails with E0460.
    #[cfg(target_os = "linux")]
    #[test]
    fn split_library_links_into_a_binary() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path.to_string_lossy().into_owned()
        };
        let mut a = unit_of_kind("a", UnitKind::Compile);
        a.source_file = write(
            "a.rs",
            "pub fn f() -> u32 { 40 }\n#[inline] pub fn g<T: Into<u32>>(x: T) -> u32 { x.into() }\n",
        );
        a.pipeline = PipelineRole::Whole;
        let mut a_meta = a.clone();
        a_meta.key = "a#meta".into();
        a_meta.pipeline = PipelineRole::Metadata;
        let mut b = unit_of_kind("b", UnitKind::Compile);
        b.source_file = write("b.rs", "pub fn h() -> u32 { a::f() + a::g(2u8) }\n");
        b.dep_extern = vec![("a".into(), "a#meta".into())];
        b.all_dep_keys = vec!["a#meta".into()];
        b.pipeline = PipelineRole::Whole;
        let mut c = unit_of_kind("c", UnitKind::Compile);
        c.source_file = write("c.rs", "fn main() { println!(\"{}\", b::h()); }\n");
        c.crate_types = vec!["bin".into()];
        c.needs_linker = true;
        c.dep_extern = vec![("b".into(), "b".into())];
        c.all_dep_keys = vec!["a".into(), "b".into()];
        c.pipeline = PipelineRole::Whole;
        let units = vec![a, a_meta, b, c];

        let drv = |n: char| format!("/nix/store/{}-{n}.drv", n.to_string().repeat(32));
        let dep_drv_map: HashMap<String, String> = [("a", 'a'), ("a#meta", 'm'), ("b", 'b')]
            .into_iter()
            .map(|(k, n)| (k.to_string(), drv(n)))
            .collect();
        let rustc = find_on_path("rustc");
        let sysroot = Command::new(&rustc)
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let sysroot = String::from_utf8(sysroot.stdout).unwrap();
        let coreutils = find_on_path("tee").parent().unwrap().to_path_buf();
        let cc = find_on_path("cc").parent().unwrap().to_path_buf();

        let mut outs: HashMap<String, PathBuf> = HashMap::new();
        for idx in [1, 2, 0, 3] {
            let mut script = compile_script_with(
                &units,
                idx,
                &dep_drv_map,
                rustc.to_str().unwrap(),
                sysroot.trim(),
                coreutils.to_str().unwrap(),
                cc.to_str().unwrap(),
            );
            for (key, path) in &outs {
                let placeholder = downstream_placeholder(&dep_drv_map[key], "out").unwrap();
                script = script.replace(&placeholder, &path.to_string_lossy());
            }
            let out = dir.path().join(format!("out-{idx}"));
            // `fresh_unit_graph` tests move the process's working directory
            // into a temporary directory that may already be gone.
            let status = Command::new(find_on_path("bash"))
                .current_dir(dir.path())
                .arg("-c")
                .arg(&script)
                .env("out", &out)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            let diagnostics = std::fs::read_to_string(out.join("diagnostics")).unwrap_or_default();
            assert!(
                status.success(),
                "{} failed:\n{diagnostics}",
                units[idx].key
            );
            outs.insert(units[idx].key.clone(), out);
        }

        assert!(!outs["a#meta"].join("liba-abc123.rlib").exists());
        assert!(outs["a#meta"].join("liba-abc123.rmeta").exists());
        let run = Command::new(outs["c"].join("c-abc123")).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
    }

    /// A binary of a crate graph the size of a gpui application names one
    /// dependency output per crate. Every argument and environment string
    /// the builder receives must stay under `MAX_ARG_STRLEN` once the
    /// store has replaced each placeholder with its realised path, or
    /// `execve` of Bash fails with `E2BIG`.
    #[test]
    fn large_link_unit_fits_execve_once_resolved() {
        let mut units: Vec<NixUnit> = (0..1200)
            .map(|i| {
                let mut dep = unit_of_kind(
                    &format!("dependency-crate-{i:04}-1.0.0-lib"),
                    UnitKind::Compile,
                );
                dep.crate_name = format!("dependency_crate_{i:04}");
                dep
            })
            .collect();
        let mut app = unit_of_kind("app-0.1.0-app", UnitKind::Compile);
        app.crate_types = vec!["bin".into()];
        app.needs_linker = true;
        app.all_dep_keys = units.iter().map(|u| u.key.clone()).collect();
        app.dep_extern = units
            .iter()
            .map(|u| (u.crate_name.clone(), u.key.clone()))
            .collect();
        units.push(app);
        let drv = drv_of(&units, units.len() - 1, &[]);
        super::super::execve::testing::assert_fits_execve(&drv);
    }
}
