use super::profile::{UnitProfile, lto_modes};
use super::util::sanitize_drv_name;
use super::{NixUnit, UnitKind};
use anyhow::Result;
use cargo::core::FeatureValue;
use cargo::core::compiler::{CompileKind, CompileMode, Unit};
use cargo::core::dependency::DepKind;
use cargo::util::command_prelude::UserIntent;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

/// Extract NixUnit structs from the BuildContext's unit graph.
/// Returns units in topological order (dependencies before dependents).
pub(super) fn extract_units_from_bcx(
    bcx: &cargo::core::compiler::BuildContext<'_, '_>,
    roots: &[Unit],
    src: &Path,
    vendor_dir: &Path,
    user_intent: UserIntent,
) -> Result<Vec<NixUnit>> {
    let src_str = src.to_string_lossy();
    let vendor_str = vendor_dir.to_string_lossy();

    // Assign keys and deduplicate units that compile identically.
    // Cargo can create multiple Unit entries for the same crate with different
    // dep_hash/profile values — they compile to the same output, so we merge them.
    let mut key_map: HashMap<Unit, String> = HashMap::new();
    let is_doc_intent = user_intent.is_doc();
    let mut all_units: Vec<Unit> = bcx
        .unit_graph
        .keys()
        .filter(|u| {
            // Filter out modes that cargo-schnee cannot handle.
            // Doctest and Docscrape are always filtered (not needed).
            // Doc units are kept only when the user intent is Doc.
            if matches!(u.mode, CompileMode::Doctest | CompileMode::Docscrape) {
                return false;
            }
            if u.mode == CompileMode::Doc && !is_doc_intent {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    let lto = lto_modes(bcx)?;
    let profiles = all_units
        .iter()
        .map(|u| match lto.get(u) {
            Some(&mode) => Ok((u.clone(), UnitProfile::new(bcx, u, mode))),
            None => Err(anyhow::anyhow!(
                "Cargo computed no LTO mode for {}",
                u.pkg.name()
            )),
        })
        .collect::<Result<HashMap<Unit, UnitProfile>>>()?;
    all_units.sort_by_cached_key(|u| compilation_identity(u, &profiles[u]));

    // Group units by their "compilation identity" (what affects rustc output).
    // Cargo can produce multiple Unit entries with the same identity but different
    // dep_hash values — we merge them and collect all dep variants for later
    // deterministic resolution.
    let mut identity_to_key: HashMap<String, String> = HashMap::new();
    let mut deduped_units: Vec<Unit> = Vec::new();
    let mut deduped_set: HashSet<String> = HashSet::new();
    // Collect ALL cargo Units per identity, so we can merge their deps later
    let mut identity_all_units: HashMap<String, Vec<Unit>> = HashMap::new();

    for unit in &all_units {
        let identity = compilation_identity(unit, &profiles[unit]);
        identity_all_units
            .entry(identity.clone())
            .or_default()
            .push(unit.clone());
        if let Some(existing_key) = identity_to_key.get(&identity) {
            // Duplicate — map to the same key as the existing unit
            key_map.insert(unit.clone(), existing_key.clone());
        } else {
            let key = make_unit_key(unit, &profiles[unit]);
            identity_to_key.insert(identity, key.clone());
            key_map.insert(unit.clone(), key.clone());
            if deduped_set.insert(key) {
                deduped_units.push(unit.clone());
            }
        }
    }

    // Build set of root unit keys (units the user requested to build)
    let root_keys: HashSet<String> = roots
        .iter()
        .filter_map(|u| key_map.get(u).cloned())
        .collect();

    // Topological sort on deduplicated units
    let topo_units = toposort(&deduped_units, &bcx.unit_graph, &key_map)?;

    let mut nix_units = Vec::new();

    for unit in &topo_units {
        let key = key_map[unit].clone();
        let profile = profiles[unit].clone();
        let identity = compilation_identity(unit, &profile);

        // Determine unit kind
        let kind = if unit.mode == CompileMode::RunCustomBuild {
            UnitKind::BuildScriptRun
        } else if unit.target.is_custom_build() {
            UnitKind::BuildScriptCompile
        } else if unit.mode == CompileMode::Doc {
            UnitKind::Doc
        } else if unit.mode == CompileMode::Test {
            UnitKind::TestCompile
        } else if matches!(unit.mode, CompileMode::Check { .. }) {
            UnitKind::Check
        } else {
            UnitKind::Compile
        };

        // `cargo check --all-targets` pulls integration tests and
        // benches into the unit graph as `CompileMode::Check { test: true }`,
        // and ALSO emits a `Check { test: true }` lib unit alongside the
        // existing `Check { test: false }` lib so cargo can link the
        // integration tests against the test variant (cfg(test) active,
        // dev-deps in scope) while bins keep linking the non-test
        // variant.  These are two distinct cargo units with different
        // dep sets and rmeta outputs; cargo-schnee must mirror them as
        // two distinct NixUnits.  `make_unit_key` /
        // `compilation_identity` distinguish them via the test bool so
        // cargo's edges resolve to the right side.
        //
        // `--test` then applies whenever `Check { test: true }`: it's
        // what activates `#[cfg(test)]` and the test harness, regardless
        // of target kind.
        let compile_test = matches!(unit.mode, CompileMode::Check { test: true });

        // Source file
        let source_file = unit
            .target
            .src_path()
            .path()
            .map(|p| p.to_path_buf())
            .ok_or_else(|| anyhow::anyhow!("Metabuild targets not supported: {}", key))?;

        // Map source file to nix store path
        let source_file_str = map_to_store_path(
            &source_file.to_string_lossy(),
            &src_str,
            &vendor_str,
            unit.pkg.root(),
        );

        // Crate name: rustc expects underscores
        let crate_name = unit.target.name().replace('-', "_");

        // Crate types from target kind
        let crate_types = target_kind_to_crate_types(unit);

        // Edition
        let edition = unit.target.edition().to_string();

        // Features → cfg flags (sorted for deterministic output)
        let mut features: Vec<String> = unit.features.iter().map(|f| f.to_string()).collect();
        features.sort();

        // Dependencies: merge from ALL cargo Units with the same identity.
        // Cargo may create multiple Units for the same crate (different dep_hash)
        // that reference different variants of their deps (e.g., libc with different
        // features). Since the compilation output is identical regardless of which
        // variant is linked, we canonicalize by picking the lexicographically smallest
        // dep key for each slot. This ensures deterministic derivation JSON across runs.
        let all_variants = identity_all_units
            .get(&identity)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let mut dep_extern_map: HashMap<String, String> = HashMap::new();
        let mut bin_keys: HashMap<String, String> = HashMap::new();
        let mut build_script_dep: Option<String> = None;
        let mut build_script_compile_key: Option<String> = None;
        let mut links_dep_map: HashMap<String, String> = HashMap::new();

        for variant_unit in all_variants {
            let deps = bcx
                .unit_graph
                .get(variant_unit)
                .cloned()
                .unwrap_or_default();
            for dep in &deps {
                // Skip deps on filtered-out modes (Doctest, Doc, Docscrape)
                let dep_key = match key_map.get(&dep.unit) {
                    Some(k) => k,
                    None => continue,
                };
                if dep.unit.mode == CompileMode::RunCustomBuild {
                    if kind == UnitKind::BuildScriptRun {
                        if let Some(links_name) = dep.unit.pkg.manifest().links() {
                            links_dep_map
                                .entry(links_name.to_string())
                                .and_modify(|existing| {
                                    if *dep_key < *existing {
                                        *existing = dep_key.clone();
                                    }
                                })
                                .or_insert_with(|| dep_key.clone());
                        }
                    } else {
                        build_script_dep = Some(match build_script_dep {
                            Some(ref existing) if *dep_key < *existing => dep_key.clone(),
                            Some(ref existing) => existing.clone(),
                            None => dep_key.clone(),
                        });
                    }
                } else if dep.unit.target.is_custom_build() {
                    build_script_compile_key = Some(match build_script_compile_key {
                        Some(ref existing) if *dep_key < *existing => dep_key.clone(),
                        Some(ref existing) => existing.clone(),
                        None => dep_key.clone(),
                    });
                } else if dep.unit.target.is_bin() {
                    // Cargo links the package's binaries for an integration
                    // test or bench to run, not to link against.
                    keep_smallest(&mut bin_keys, dep.unit.target.name().to_string(), dep_key);
                } else {
                    keep_smallest(
                        &mut dep_extern_map,
                        dep.extern_crate_name.to_string(),
                        dep_key,
                    );
                }
            }
        }

        // tracing's macros are lazy — the format args are not evaluated
        // unless the event is enabled — so the explicit log_enabled
        // gate that the `log` crate needed is no longer required.
        let mut dep_names: Vec<&str> = dep_extern_map.keys().map(|s| s.as_str()).collect();
        dep_names.sort();
        tracing::debug!(
            "dep_extern_map for {} after first pass ({} entries): {:?}",
            key,
            dep_extern_map.len(),
            dep_names,
        );

        // Fix missing optional deps activated by features but absent from the
        // unit graph edge list.  This happens when optional deps are declared
        // under always-false platform gates like
        // [target.'cfg(any())'.dependencies] — cargo omits the dependency edge
        // even when a feature explicitly activates it via `dep:` syntax.
        if kind != UnitKind::BuildScriptRun {
            // Build a map of feature -> [(extern_name, dep_unit_key)] from the
            // manifest's feature definitions and the full unit graph.
            let mut feature_dep_activations: HashMap<String, Vec<(String, String)>> =
                HashMap::new();
            let summary = unit.pkg.manifest().summary();
            let linked_dep_kind = if unit.target.is_custom_build() {
                DepKind::Build
            } else {
                DepKind::Normal
            };
            for feat in &unit.features {
                let fvs = match summary.features().get(feat) {
                    Some(v) => v,
                    None => continue,
                };
                for fv in fvs {
                    let dep_toml_name = match fv {
                        FeatureValue::Dep { dep_name } => *dep_name,
                        FeatureValue::DepFeature {
                            dep_name,
                            weak: false,
                            ..
                        } => *dep_name,
                        _ => continue,
                    };
                    let extern_name = dep_toml_name.as_str().replace('-', "_");
                    // Look up the actual crate name (may differ with
                    // `package = "..."` in the dep spec).  Features are
                    // package-wide, but a build script links only the
                    // `[build-dependencies]` and every other target only the
                    // `[dependencies]`.  A dep of the other table is not this
                    // unit's dep, whatever the feature activates.
                    let Some(dep_spec) =
                        unit.pkg.dependencies().iter().find(|d| {
                            d.name_in_toml() == dep_toml_name && d.kind() == linked_dep_kind
                        })
                    else {
                        continue;
                    };
                    let pkg_name = dep_spec.package_name();
                    let is_platform_gated = dep_spec.platform().is_some();
                    // Find the matching lib Unit in the full graph, honouring
                    // the consumer's compile kind.
                    match find_linkable_lib_unit(&all_units, pkg_name.as_str(), unit) {
                        LibUnitLookup::Found(candidate) => {
                            let dep_key = key_map[candidate].clone();
                            let already_present = dep_extern_map.contains_key(&extern_name);
                            tracing::debug!(
                                "Feature dep:{} for {} → extern={}, pkg={}, dep_key={}, \
                                 already_in_dep_extern={}",
                                dep_toml_name,
                                key,
                                extern_name,
                                pkg_name,
                                dep_key,
                                already_present,
                            );
                            feature_dep_activations
                                .entry(feat.to_string())
                                .or_default()
                                .push((extern_name, dep_key));
                        }
                        LibUnitLookup::WrongKind => {
                            // The crate is in the graph, but only compiled for
                            // a compile kind this unit cannot link.  A host
                            // consumer reaching it stays quiet.  A target
                            // consumer reaching this arm
                            // is not routine: the unit compiles with no
                            // `--extern` for a dep its features activated, and
                            // the only symptom is E0463 inside the unit's own
                            // derivation, where this planner's reasoning is no
                            // longer visible.
                            if matches!(unit.kind, CompileKind::Target(_)) {
                                tracing::warn!(
                                    "Feature-activated dep {} (dep:{}) exists only as a host \
                                     unit, so {} gets no --extern for it",
                                    extern_name,
                                    dep_toml_name,
                                    key,
                                );
                            } else {
                                tracing::debug!(
                                    "Feature-activated dep {} (dep:{}) is only built for another \
                                     compile kind, not linkable into {}",
                                    extern_name,
                                    dep_toml_name,
                                    key,
                                );
                            }
                        }
                        LibUnitLookup::Absent if is_platform_gated => {
                            // Dep is behind a target-specific gate (e.g.
                            // cfg(windows)) and absent from the unit graph on
                            // this platform — expected, not actionable.
                            tracing::debug!(
                                "Feature-activated dep {} (dep:{}) not in unit graph for {} \
                                 (platform-gated, expected)",
                                extern_name,
                                dep_toml_name,
                                key,
                            );
                        }
                        LibUnitLookup::Absent => {
                            tracing::warn!(
                                "Feature-activated dep {} (dep:{}) not found in unit graph for {}",
                                extern_name,
                                dep_toml_name,
                                key,
                            );
                        }
                    }
                }
            }

            for (extern_name, dep_key) in
                find_missing_feature_deps(&dep_extern_map, &features, &feature_dep_activations)
            {
                tracing::info!(
                    "Adding missing optional dep {} -> {} for {} \
                     (feature-activated, possibly behind platform gate)",
                    extern_name,
                    dep_key,
                    key,
                );
                dep_extern_map.insert(extern_name, dep_key);
            }
        }

        let mut dep_extern: Vec<(String, String)> = dep_extern_map.into_iter().collect();
        let mut bin_exes: Vec<(String, Option<String>)> =
            if unit.target.is_test() || unit.target.is_bench() {
                unit.pkg
                    .targets()
                    .iter()
                    .filter(|t| t.is_bin())
                    .map(|t| {
                        let name = t.binary_filename().unwrap_or_else(|| t.name().to_string());
                        (name, bin_keys.get(t.name()).cloned())
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let mut links_dep_keys: Vec<(String, String)> = links_dep_map
            .into_iter()
            .map(|(links_name, dep_key)| (dep_key, links_name))
            .collect();

        // Sort dependency lists for deterministic derivation JSON ordering.
        // cargo's unit graph may iterate HashMap entries in non-deterministic order.
        dep_extern.sort_by(|a, b| a.0.cmp(&b.0));
        links_dep_keys.sort_by(|a, b| a.1.cmp(&b.1));
        bin_exes.sort();

        // Extra-filename hash
        let extra_filename = compute_extra_filename(
            &unit.pkg.name(),
            &unit.pkg.version().to_string(),
            unit.target.name(),
            target_kind_name(&unit.target),
            &features,
            &crate_types,
            &profile.identity(),
        );

        // Manifest dir — map to store path
        let original_manifest_dir = unit.pkg.root().to_string_lossy().to_string();
        let manifest_dir = map_to_store_path(
            &original_manifest_dir,
            &src_str,
            &vendor_str,
            unit.pkg.root(),
        );

        // Standard cargo env vars
        let cargo_envs = compute_cargo_envs(unit);

        let needs_linker = kind != UnitKind::Check
            && kind != UnitKind::Doc
            && (kind == UnitKind::TestCompile
                || crate_types.iter().any(|ct| {
                    ct == "proc-macro" || ct == "bin" || ct == "cdylib" || ct == "dylib"
                }));

        let is_root = root_keys.contains(&key);
        // Populated for every unit, not only roots: a scope-wide graph is
        // narrowed to a caller's roots after the fact, and a unit that is
        // a non-root here can be a root for a sibling invocation reading
        // the same cached graph.  Nothing in `derivation.rs` reads this,
        // so filling it in moves no derivation hash.
        let target_name = unit.target.name().to_string();
        let for_host = matches!(unit.kind, CompileKind::Host);

        // For `Check { test: true }` units, append `-test` to the drv
        // name so the test and non-test variants of the same target
        // don't collide in diagnostics or `$out` filenames.  Compilation
        // identity already distinguishes them, so the keys differ; this
        // just keeps human-readable names unique too.
        nix_units.push(NixUnit {
            key,
            drv_name: sanitize_drv_name(&format!(
                "{}-{}-{}{}{}",
                unit.pkg.name(),
                unit.pkg.version(),
                unit.target.name(),
                mode_suffix_for_drv_name(&kind),
                check_test_suffix(compile_test, kind),
            )),
            kind,
            source_file: source_file_str,
            crate_name,
            crate_types,
            edition,
            features,
            dep_extern,
            all_dep_keys: Vec::new(), // computed below
            build_script_dep,
            build_script_compile_key,
            manifest_dir,
            original_manifest_dir,
            cargo_envs,
            extra_filename,
            needs_linker,
            passes_link_libs: unit.target.is_lib()
                || !unit.pkg.targets().iter().any(|t| t.is_lib()),
            is_local: unit.pkg.package_id().source_id().is_path(),
            links: unit.pkg.manifest().links().map(|s| s.to_string()),
            links_dep_keys,
            is_root,
            target_name,
            target_kind: target_kind_name(&unit.target).to_string(),
            for_host,
            compile_test,
            bin_exes,
            sliced_crate_rel: None,
            profile,
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        });
    }

    // Feature unification: when the same crate appears with different feature sets
    // (e.g., host vs target feature split in v2 resolver), merge them into one
    // compilation with the union of all features. Without this, transitive consumers
    // may link against different feature variants of the same crate, causing type
    // mismatches (e.g., proc_macro2::Span from variant A != proc_macro2::Span from B).
    unify_feature_variants(&mut nix_units);

    // Validate: every dep_extern key must reference an existing NixUnit.
    {
        let valid_keys: HashSet<&str> = nix_units.iter().map(|u| u.key.as_str()).collect();
        for u in &nix_units {
            for (ext_name, dep_key) in &u.dep_extern {
                if !valid_keys.contains(dep_key.as_str()) {
                    tracing::warn!(
                        "Stale dep_extern after unification: {} has {} -> key {} \
                         which does NOT match any NixUnit",
                        u.key,
                        ext_name,
                        dep_key,
                    );
                }
            }
        }
    }

    // Compute transitive dependency closure (only for Compile units, for -L paths)
    let key_to_idx: HashMap<String, usize> = nix_units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.key.clone(), i))
        .collect();

    for i in 0..nix_units.len() {
        if nix_units[i].kind == UnitKind::BuildScriptRun {
            continue;
        }
        let mut all_deps = HashSet::new();
        let mut stack: Vec<String> = nix_units[i]
            .dep_extern
            .iter()
            .map(|(_, k)| k.clone())
            .collect();
        while let Some(dep_key) = stack.pop() {
            if !all_deps.insert(dep_key.clone()) {
                continue;
            }
            if let Some(&idx) = key_to_idx.get(&dep_key) {
                for (_, transitive_key) in &nix_units[idx].dep_extern {
                    stack.push(transitive_key.clone());
                }
            }
        }
        let mut all: Vec<String> = all_deps.into_iter().collect();
        all.sort();
        nix_units[i].all_dep_keys = all;
    }

    Ok(nix_units)
}

pub(super) fn mode_suffix_for_drv_name(kind: &UnitKind) -> &'static str {
    match kind {
        UnitKind::BuildScriptCompile => "-build-script",
        UnitKind::BuildScriptRun => "-run-build-script",
        UnitKind::TestCompile => "-test",
        UnitKind::Check => "-check",
        UnitKind::Doc => "-doc",
        UnitKind::Compile => "",
    }
}

/// Returns "-test" when this is a `Check { test: true }` unit, "" otherwise.
/// Used everywhere a key, drv name, or grouping identity needs to distinguish
/// the two `Check` variants (see `compilation_identity` for the full
/// rationale).  Returns "" for non-`Check` units even when `compile_test` is
/// set, since the test bit only collapses semantically inside `Check` mode —
/// `TestCompile` and others already encode their test-ness in the kind.
fn check_test_suffix(compile_test: bool, kind: UnitKind) -> &'static str {
    if compile_test && kind == UnitKind::Check {
        "-test"
    } else {
        ""
    }
}

/// Compute a "compilation identity" for a unit — units with the same identity
/// produce identical rustc output and can be deduplicated. The profile is part
/// of it because Cargo compiles a crate shared by a proc macro and a library
/// twice, once with the build-override profile and once with the main one.
fn compilation_identity(unit: &Unit, profile: &UnitProfile) -> String {
    let mode_suffix = match unit.mode {
        CompileMode::RunCustomBuild => "-run",
        CompileMode::Test => "-test",
        CompileMode::Check { test: true } => "-check-test",
        CompileMode::Check { test: false } => "-check",
        CompileMode::Doc => "-doc",
        CompileMode::Doctest => "-doctest",
        CompileMode::Docscrape => "-docscrape",
        _ if unit.target.is_custom_build() => "-build-script",
        _ => "",
    };
    // For cross-compilation, the same crate may appear as both Host and Target —
    // these are distinct compilations and must not be deduplicated.
    let kind_suffix = match unit.kind {
        CompileKind::Host => "-host",
        CompileKind::Target(_) => "",
    };
    let mut crate_types: Vec<String> = unit
        .target
        .rustc_crate_types()
        .into_iter()
        .map(|ct| ct.as_str().to_string())
        .collect();
    crate_types.sort();
    let mut feats: Vec<&str> = unit.features.iter().map(|f| f.as_str()).collect();
    feats.sort();
    format!(
        "{}-{}-{}:{}{}{}-{}-{:?}-{}-{}",
        unit.pkg.name(),
        unit.pkg.version(),
        unit.target.name(),
        target_kind_name(&unit.target),
        mode_suffix,
        kind_suffix,
        unit.target.edition(),
        crate_types,
        feats.join(","),
        profile.identity(),
    )
}

/// The kind of `target` as one word, for identities and file names. Cargo
/// hashes the kind into a unit's metadata, so a binary and an integration
/// test of the same name compile apart.
pub(super) fn target_kind_name(target: &cargo::core::manifest::Target) -> &'static str {
    use cargo::core::manifest::TargetKind;
    match target.kind() {
        TargetKind::Lib(_) => "lib",
        TargetKind::Bin => "bin",
        TargetKind::Test => "test",
        TargetKind::Bench => "bench",
        TargetKind::ExampleLib(_) | TargetKind::ExampleBin => "example",
        TargetKind::CustomBuild => "build-script",
    }
}

/// Generate a deterministic unique key for a unit.
/// Uses SHA-256 of the compilation identity to guarantee stability across runs
/// (DefaultHasher uses randomized SipHash seeds, breaking nix derivation caching).
fn make_unit_key(unit: &Unit, profile: &UnitProfile) -> String {
    let identity = compilation_identity(unit, profile);
    let hash = Sha256::digest(identity.as_bytes());
    let short_hash = format!(
        "{:016x}",
        u64::from_le_bytes(hash[..8].try_into().expect("SHA-256 produces ≥8 bytes"))
    );

    let mode_suffix = match unit.mode {
        CompileMode::RunCustomBuild => "-run",
        CompileMode::Test => "-test",
        CompileMode::Check { test: true } => "-check-test",
        CompileMode::Check { test: false } => "-check",
        CompileMode::Doc => "-doc",
        CompileMode::Doctest => "-doctest",
        CompileMode::Docscrape => "-docscrape",
        _ if unit.target.is_custom_build() => "-build-script",
        _ => "",
    };
    let crate_types = target_kind_to_crate_types(unit);
    let type_suffix = if crate_types.iter().any(|ct| ct == "proc-macro") {
        "-pm"
    } else {
        ""
    };
    sanitize_drv_name(&format!(
        "{}-{}-{}{}{}-{}",
        unit.pkg.name(),
        unit.pkg.version(),
        unit.target.name(),
        mode_suffix,
        type_suffix,
        short_hash,
    ))
}

/// Convert a target kind to the rustc --crate-type strings.
pub(super) fn target_kind_to_crate_types(unit: &Unit) -> Vec<String> {
    unit.target
        .rustc_crate_types()
        .into_iter()
        .map(|ct| ct.as_str().to_string())
        .collect()
}

/// Map a filesystem path to a nix store path reference.
pub(super) fn map_to_store_path(
    path: &str,
    src_str: &str,
    vendor_str: &str,
    pkg_root: &Path,
) -> String {
    // If it's under src (project source), keep as-is (already a store path)
    if path.starts_with(src_str) {
        return path.to_string();
    }
    // If it's under vendor dir, keep as-is
    if path.starts_with(vendor_str) {
        return path.to_string();
    }
    // Try to map via package root (for vendored crates)
    let pkg_root_str = pkg_root.to_string_lossy();
    if path.starts_with(pkg_root_str.as_ref()) {
        return path.to_string();
    }
    path.to_string()
}

/// A vendored crate's stable identity: name + version + source checksum.
/// Referencing each unit's dependency by this per-crate identity — one
/// content-addressed FOD per crate — decouples the lock axis: a `Cargo.lock`
/// bump that changes one crate leaves every other crate's identity, and thus
/// every non-dependent unit's input, untouched.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Change 2 of docs/input-decoupling-spec.md, proven by its test but not wired in yet"
    )
)]
pub(super) fn per_crate_vendor_id(name: &str, version: &str, checksum: &str) -> String {
    format!("{name}-{version}-{checksum}")
}

/// The aggregate vendor identity cargo-schnee references today: a hash over the
/// whole lock. Any single entry change moves it, so every dependency unit's
/// input moves — the coupling the per-crate identity replaces.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Change 2 of docs/input-decoupling-spec.md, the baseline its test compares against"
    )
)]
pub(super) fn aggregate_vendor_id(entries: &[(String, String, String)]) -> String {
    let mut h = Sha256::new();
    for (name, version, checksum) in entries {
        for field in [name, version, checksum] {
            h.update(field.as_bytes());
            h.update(b"\0");
        }
    }
    format!("{:x}", h.finalize())
}

/// Compute deterministic extra-filename hash for a unit.
/// Includes features, crate types and the profile to avoid StableCrateId
/// collisions when the same crate is compiled with different configurations.
/// A consumer can see both profile variants of a crate through
/// `-L dependency=`, one through a proc macro and one through a library.
pub(super) fn compute_extra_filename(
    pkg_name: &str,
    pkg_version: &str,
    target_name: &str,
    target_kind: &str,
    features: &[String],
    crate_types: &[String],
    profile_identity: &str,
) -> String {
    let input = format!(
        "{}-{}-{}:{}-{}-{}-{}",
        pkg_name,
        pkg_version,
        target_name,
        target_kind,
        features.join(","),
        crate_types.join(","),
        profile_identity,
    );
    let hash = Sha256::digest(input.as_bytes());
    format!(
        "-{:016x}",
        u64::from_le_bytes(hash[..8].try_into().expect("SHA-256 produces ≥8 bytes"))
    )
}

/// Compute standard CARGO_PKG_* env vars from unit info.
pub(super) fn compute_cargo_envs(unit: &Unit) -> Vec<(String, String)> {
    let pkg = &unit.pkg;
    let manifest = pkg.manifest();
    let metadata = manifest.metadata();
    let mut envs = vec![
        ("CARGO_PKG_NAME".into(), pkg.name().to_string()),
        ("CARGO_PKG_VERSION".into(), pkg.version().to_string()),
        (
            "CARGO_PKG_VERSION_MAJOR".into(),
            pkg.version().major.to_string(),
        ),
        (
            "CARGO_PKG_VERSION_MINOR".into(),
            pkg.version().minor.to_string(),
        ),
        (
            "CARGO_PKG_VERSION_PATCH".into(),
            pkg.version().patch.to_string(),
        ),
        (
            "CARGO_PKG_VERSION_PRE".into(),
            pkg.version().pre.to_string(),
        ),
    ];
    if unit.target.is_test() || unit.target.is_bench() {
        envs.push((
            "CARGO_TARGET_TMPDIR".into(),
            super::util::test_target_tmpdir(),
        ));
    }
    // Cargo names the crate and binary to rustc only, so a build-script run
    // sees neither.
    if !unit.mode.is_run_custom_build() {
        envs.push(("CARGO_CRATE_NAME".into(), unit.target.crate_name()));
        if unit.target.is_executable() {
            let name = unit
                .target
                .binary_filename()
                .unwrap_or_else(|| unit.target.name().to_string());
            envs.push(("CARGO_BIN_NAME".into(), name));
        }
    }
    // Cargo sets every metadata variable, empty for a field the manifest
    // leaves out, so a build script or `env!` may read any of them.
    envs.extend(
        metadata
            .env_vars()
            .map(|(key, value)| (key.to_string(), value.into_owned())),
    );
    envs
}

/// Topological sort of units based on the unit graph.
pub(super) fn toposort(
    units: &[Unit],
    unit_graph: &HashMap<Unit, Vec<cargo::core::compiler::unit_graph::UnitDep>>,
    key_map: &HashMap<Unit, String>,
) -> Result<Vec<Unit>> {
    let mut in_degree: HashMap<String, usize> = HashMap::new();
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    let key_to_unit: HashMap<String, Unit> = units
        .iter()
        .map(|u| (key_map[u].clone(), u.clone()))
        .collect();

    for unit in units {
        let key = &key_map[unit];
        in_degree.entry(key.clone()).or_insert(0);
        adj.entry(key.clone()).or_default();
    }

    for unit in units {
        let key = &key_map[unit];
        if let Some(deps) = unit_graph.get(unit) {
            for dep in deps {
                if let Some(dep_key) = key_map.get(&dep.unit) {
                    adj.entry(dep_key.clone()).or_default().push(key.clone());
                    *in_degree.entry(key.clone()).or_insert(0) += 1;
                }
            }
        }
    }

    let mut queue: BTreeSet<String> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(k, _)| k.clone())
        .collect();

    let mut result = Vec::new();
    while let Some(key) = queue.pop_first() {
        if let Some(unit) = key_to_unit.get(&key) {
            result.push(unit.clone());
        }
        if let Some(dependents) = adj.get(&key) {
            for dep_key in dependents {
                if let Some(deg) = in_degree.get_mut(dep_key) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.insert(dep_key.clone());
                    }
                }
            }
        }
    }

    if result.len() != units.len() {
        let sorted_keys: HashSet<String> = result.iter().map(|u| key_map[u].clone()).collect();
        let stuck: Vec<_> = units
            .iter()
            .filter(|u| !sorted_keys.contains(&key_map[u]))
            .map(|u| {
                let key = &key_map[u];
                let deps_str: String = unit_graph
                    .get(u)
                    .map(|deps| {
                        deps.iter()
                            .filter_map(|d| key_map.get(&d.unit))
                            .map(|k| {
                                let status = if sorted_keys.contains(k) {
                                    "ok"
                                } else {
                                    "STUCK"
                                };
                                format!("{}({})", k, status)
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!(
                    "  {} [in_degree={}] -> [{}]",
                    key,
                    in_degree.get(key).unwrap_or(&0),
                    deps_str
                )
            })
            .collect();
        anyhow::bail!(
            "Topological sort failed: cycle detected ({} of {} units sorted)\nStuck units:\n{}",
            result.len(),
            units.len(),
            stuck.join("\n")
        );
    }

    Ok(result)
}

/// Outcome of looking up the lib unit a feature-activated optional dependency
/// resolves to.
enum LibUnitLookup<'a> {
    /// A lib unit exists that the consumer may legitimately link.
    Found(&'a Unit),
    /// A lib unit exists, but only for a compile kind the consumer cannot
    /// link.
    WrongKind,
    /// No lib unit for that package is in the graph at all.
    Absent,
}

/// Find the lib unit of `pkg_name` that `consumer` is allowed to link.
///
/// Cargo's unit graphs contain no host-to-target edges.  A unit compiled for
/// the host links host artefacts only, and a unit compiled for a target links
/// target artefacts plus host-built proc macros — the one direction in which
/// the kinds legitimately mix.  Matching `consumer.kind` exactly, with that
/// single exception, reproduces cargo's own rule.  There is deliberately no
/// fallback to the other kind: rustc cannot open an rlib built for a
/// different target, so an inexact match is never better than no match.
///
/// The proc-macro exception matters because callers reach here for both
/// `Host` build-script compiles and `Target` lib compiles, and the latter
/// must still be able to pick up a proc macro, which cargo always builds for
/// the host.
///
/// Without the kind filter, sort order decides instead.  `all_units` is
/// sorted by [`compilation_identity`], whose `-host` infix sorts *after* the
/// target form, so a plain `find` returns the target unit on every cross
/// build and hands host build-script compiles rlibs rustc cannot load.
fn find_linkable_lib_unit<'a>(
    all_units: &'a [Unit],
    pkg_name: &str,
    consumer: &Unit,
) -> LibUnitLookup<'a> {
    let is_lib_of_pkg = |c: &Unit| {
        c.pkg.name().as_str() == pkg_name
            && c.target.is_lib()
            && !c.target.is_custom_build()
            && c.mode != CompileMode::RunCustomBuild
    };
    let linkable_by =
        |c: &Unit| c.kind == consumer.kind || (c.target.for_host() && c.kind == CompileKind::Host);

    let mut candidates = all_units.iter().filter(|c| is_lib_of_pkg(c)).peekable();
    if candidates.peek().is_none() {
        return LibUnitLookup::Absent;
    }
    match candidates.find(|c| linkable_by(c)) {
        Some(candidate) => LibUnitLookup::Found(candidate),
        None => LibUnitLookup::WrongKind,
    }
}

/// Return `(extern_name, dep_key)` pairs for optional deps that are activated
/// by features but missing from `dep_extern`.
///
/// This handles the case where an optional dependency is declared under an
/// always-false platform gate (e.g. `[target.'cfg(any())'.dependencies]`) and
/// Cargo omits the unit-graph edge even though a feature explicitly activates
/// the dep via `dep:` syntax.
///
/// `feature_dep_activations` maps each enabled feature name to the list of
/// `(extern_name, dep_unit_key)` pairs it can provide.  Only entries whose
/// `extern_name` is absent from `dep_extern` are returned.
fn find_missing_feature_deps(
    dep_extern: &HashMap<String, String>,
    enabled_features: &[String],
    feature_dep_activations: &HashMap<String, Vec<(String, String)>>,
) -> Vec<(String, String)> {
    let mut result = Vec::new();
    for feat in enabled_features {
        if let Some(activations) = feature_dep_activations.get(feat) {
            for (extern_name, dep_key) in activations {
                if !dep_extern.contains_key(extern_name)
                    && !result.iter().any(|(e, _)| e == extern_name)
                {
                    result.push((extern_name.clone(), dep_key.clone()));
                }
            }
        }
    }
    result
}

/// Record `key` under `name`, keeping the lexicographically smallest key
/// when several cargo units with one identity name different variants of a
/// dependency, so the derivation JSON is the same on every run.
fn keep_smallest(map: &mut HashMap<String, String>, name: String, key: &str) {
    map.entry(name)
        .and_modify(|existing| {
            if key < existing.as_str() {
                *existing = key.to_string();
            }
        })
        .or_insert_with(|| key.to_string());
}

/// Compute topological levels for parallel derivation registration.
///
/// Returns a list of levels, where each level is a list of indices into
/// `nix_units`.  All dependencies of a unit at level L are guaranteed to be at
/// levels < L, so levels can be processed sequentially (within a level units
/// are independent).
///
/// Uses iterative convergence rather than a single forward pass because
/// `dep_extern` may contain edges not present in Cargo's unit graph (e.g.
/// `cfg(any())`-gated deps injected by `find_missing_feature_deps`).  The
/// toposort order may therefore place a dependency *after* its dependent,
/// and a single pass would read the dependency's uninitialised level.
///
/// Complexity: O(n * d) per iteration where n = number of units and d = max
/// edges per unit.  The loop converges in at most O(depth) iterations where
/// depth is the longest dependency chain, giving O(n * d * depth) worst case.
/// In practice crate graphs are wide rather than deep, so this converges in
/// very few iterations (typically 1-3 beyond the initial pass).
pub(super) fn compute_topo_levels(nix_units: &[NixUnit]) -> Vec<Vec<usize>> {
    let key_to_idx: HashMap<String, usize> = nix_units
        .iter()
        .enumerate()
        .map(|(i, u)| (u.key.clone(), i))
        .collect();

    let mut unit_level: Vec<usize> = vec![0; nix_units.len()];
    loop {
        let mut changed = false;
        for i in 0..nix_units.len() {
            let unit = &nix_units[i];
            let mut max_dep: usize = 0;
            // A linking unit whose libraries were compiled against split
            // metadata halves reaches their link halves only through
            // `all_dep_keys`, and each is an input that must be registered
            // before it.
            let deps = unit
                .dep_extern
                .iter()
                .map(|(_, k)| k)
                .chain(&unit.all_dep_keys)
                .chain(unit.bin_exes.iter().filter_map(|(_, k)| k.as_ref()));
            for dep_key in deps {
                if let Some(&dep_idx) = key_to_idx.get(dep_key) {
                    max_dep = max_dep.max(unit_level[dep_idx] + 1);
                }
            }
            if let Some(ref key) = unit.build_script_dep
                && let Some(&dep_idx) = key_to_idx.get(key)
            {
                max_dep = max_dep.max(unit_level[dep_idx] + 1);
            }
            if let Some(ref key) = unit.build_script_compile_key
                && let Some(&dep_idx) = key_to_idx.get(key)
            {
                max_dep = max_dep.max(unit_level[dep_idx] + 1);
            }
            for (key, _) in &unit.links_dep_keys {
                if let Some(&dep_idx) = key_to_idx.get(key) {
                    max_dep = max_dep.max(unit_level[dep_idx] + 1);
                }
            }
            if max_dep > unit_level[i] {
                unit_level[i] = max_dep;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let max_level = unit_level.iter().max().copied().unwrap_or(0);
    (0..=max_level)
        .map(|l| {
            (0..nix_units.len())
                .filter(|&i| unit_level[i] == l)
                .collect()
        })
        .collect()
}

/// Compute a grouping key for feature unification.  Two NixUnits with the same
/// group key differ only in their feature sets and should be merged.
fn feature_agnostic_group_key(u: &NixUnit) -> String {
    let mode_suffix = match u.kind {
        UnitKind::BuildScriptRun => "-run",
        UnitKind::BuildScriptCompile => "-build-script",
        UnitKind::TestCompile => "-test",
        UnitKind::Check => "-check",
        UnitKind::Doc => "-doc",
        UnitKind::Compile => "",
    };
    // For Check units the test bool distinguishes two distinct cargo
    // unit graph nodes (lib in `cfg(test)` mode vs without).  They must
    // not unify across that split — see compilation_identity.
    let kind_suffix = if u.for_host { "-host" } else { "" };
    let mut ct = u.crate_types.clone();
    ct.sort();
    // Variants with different profiles stay apart, as they do in Cargo, so
    // a build dependency keeps its build-override profile.
    format!(
        "{}/{}/{}{}{}{}/{}:{:?}:{}",
        u.crate_name,
        u.edition,
        u.source_file,
        mode_suffix,
        check_test_suffix(u.compile_test, u.kind),
        kind_suffix,
        u.manifest_dir,
        ct,
        u.profile.identity(),
    )
}

/// Merge NixUnits that differ only in features into a single unit with the
/// union of all features.  This prevents inconsistent `--extern` edges when
/// cargo's v2 resolver produces separate host/target feature sets for the same
/// crate (e.g. proc_macro2 with and without `span-locations`).
fn unify_feature_variants(nix_units: &mut Vec<NixUnit>) {
    use tracing::info;

    // Group indices by a feature-agnostic key.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, u) in nix_units.iter().enumerate() {
        let gk = feature_agnostic_group_key(u);
        groups.entry(gk).or_default().push(i);
    }

    // Find groups that need merging (>1 member = same crate, different features).
    let mut redirect: HashMap<String, String> = HashMap::new(); // old_key → new_key
    let mut remove_indices: HashSet<usize> = HashSet::new();

    for indices in groups.values() {
        if indices.len() <= 1 {
            continue;
        }

        // Compute union of features across all variants.
        let mut unified_features: BTreeSet<String> = BTreeSet::new();
        for &idx in indices {
            for f in &nix_units[idx].features {
                unified_features.insert(f.clone());
            }
        }
        let unified: Vec<String> = unified_features.into_iter().collect();

        // Pick the first index as the survivor; mark the rest for removal.
        let survivor = indices[0];
        for &idx in &indices[1..] {
            redirect.insert(nix_units[idx].key.clone(), String::new()); // placeholder
            remove_indices.insert(idx);
        }

        let u = &nix_units[survivor];
        info!(
            "Feature unification: merging {} variants of {} (features: {:?} → {:?})",
            indices.len(),
            u.crate_name,
            indices
                .iter()
                .map(|&i| &nix_units[i].features)
                .collect::<Vec<_>>(),
            unified,
        );

        // Recompute key and extra_filename with unified features.
        let pkg_version = u
            .cargo_envs
            .iter()
            .find(|(k, _)| k == "CARGO_PKG_VERSION")
            .map(|(_, v)| v.as_str())
            .unwrap_or("0.0.0");
        // `unit.target.name()`, which `make_unit_key` and
        // `compute_extra_filename` see, with its hyphens.
        let target_name_field = u.target_name.as_str();
        // pkg_name is resolved below; declare it early so extra_filename can use it.
        let pkg_name = u
            .cargo_envs
            .iter()
            .find(|(k, _)| k == "CARGO_PKG_NAME")
            .map(|(_, v)| v.as_str())
            .unwrap_or(&u.crate_name);
        let new_extra_filename = compute_extra_filename(
            pkg_name,
            pkg_version,
            target_name_field,
            &u.target_kind,
            &unified,
            &u.crate_types,
            &u.profile.identity(),
        );

        // Compute new key from a synthetic identity string.
        let mode_suffix = match u.kind {
            UnitKind::BuildScriptRun => "-run",
            UnitKind::BuildScriptCompile => "-build-script",
            UnitKind::TestCompile => "-test",
            UnitKind::Check => "-check",
            UnitKind::Doc => "-doc",
            UnitKind::Compile => "",
        };
        // Mirrors compilation_identity: a Check unit's `test: true` mode
        // is distinct from `test: false`.  Without this the two groups'
        // survivors would collide on the new key.
        let test_suffix = check_test_suffix(u.compile_test, u.kind);
        let kind_suffix = if u.for_host { "-host" } else { "" };
        let mut crate_types_sorted = u.crate_types.clone();
        crate_types_sorted.sort();
        let unified_identity = format!(
            "{}-{}-{}:{}{}{}{}-{}-{:?}-{}-{}",
            pkg_name,
            pkg_version,
            target_name_field,
            u.target_kind,
            mode_suffix,
            test_suffix,
            kind_suffix,
            u.edition,
            crate_types_sorted,
            unified.join(","),
            u.profile.identity(),
        );
        let hash = Sha256::digest(unified_identity.as_bytes());
        let short_hash = format!(
            "{:016x}",
            u64::from_le_bytes(hash[..8].try_into().expect("SHA-256 produces ≥8 bytes"))
        );
        let type_suffix = if u.crate_types.iter().any(|ct| ct == "proc-macro") {
            "-pm"
        } else {
            ""
        };
        // Use target_name_field directly (not .replace('_', "-")) to match
        // make_unit_key which uses unit.target.name() without conversion.
        let new_key = sanitize_drv_name(&format!(
            "{}-{}-{}{}{}{}-{}",
            pkg_name,
            pkg_version,
            target_name_field,
            mode_suffix,
            test_suffix,
            type_suffix,
            short_hash,
        ));

        // Update redirect map with the actual new key.
        let old_survivor_key = nix_units[survivor].key.clone();
        redirect.insert(old_survivor_key, new_key.clone());
        for &idx in &indices[1..] {
            redirect.insert(nix_units[idx].key.clone(), new_key.clone());
        }

        // Merge is_root from all variants.  `target_name` needs no merge:
        // `feature_agnostic_group_key` keys on crate name, source file and
        // manifest dir, so every variant in a group is the same cargo
        // target and already carries the same name.
        let merged_is_root = indices.iter().any(|&idx| nix_units[idx].is_root);

        // Merge dep_extern: union across all variants, preferring the smallest key
        // (which will be redirected later).
        let mut merged_dep_extern: HashMap<String, String> = HashMap::new();
        for &idx in indices {
            for (ext_name, dep_key) in &nix_units[idx].dep_extern {
                merged_dep_extern
                    .entry(ext_name.clone())
                    .and_modify(|existing| {
                        if *dep_key < *existing {
                            *existing = dep_key.clone();
                        }
                    })
                    .or_insert_with(|| dep_key.clone());
            }
        }
        let mut merged_dep_extern_vec: Vec<(String, String)> =
            merged_dep_extern.into_iter().collect();
        merged_dep_extern_vec.sort_by(|a, b| a.0.cmp(&b.0));

        // Apply to survivor.
        let u = &mut nix_units[survivor];
        u.key = new_key;
        u.features = unified;
        u.extra_filename = new_extra_filename;
        u.is_root = merged_is_root;
        u.dep_extern = merged_dep_extern_vec;
    }

    if redirect.is_empty() {
        return;
    }

    // Apply redirects to ALL units' dependency edges (including the survivor itself,
    // since its deps may reference keys that were merged).
    let apply = |key: &str| -> String {
        redirect
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_string())
    };
    for u in nix_units.iter_mut() {
        for (_, dep_key) in &mut u.dep_extern {
            *dep_key = apply(dep_key);
        }
        if let Some(ref mut k) = u.build_script_dep {
            *k = apply(k);
        }
        if let Some(ref mut k) = u.build_script_compile_key {
            *k = apply(k);
        }
        for (dep_key, _) in &mut u.links_dep_keys {
            *dep_key = apply(dep_key);
        }
        for dep_key in u.bin_exes.iter_mut().filter_map(|(_, k)| k.as_mut()) {
            *dep_key = apply(dep_key);
        }
    }

    // Remove merged-away units (iterate in reverse to keep indices stable).
    let mut sorted_removes: Vec<usize> = remove_indices.into_iter().collect();
    sorted_removes.sort_unstable_by(|a, b| b.cmp(a));
    for idx in sorted_removes {
        nix_units.remove(idx);
    }

    // Deduplicate dep_extern entries that now point to the same key after redirects.
    for u in nix_units.iter_mut() {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut deduped = Vec::new();
        for (ext_name, dep_key) in u.dep_extern.drain(..) {
            if seen.contains_key(&dep_key) {
                // Same dep_key for different extern names — keep both (this is valid:
                // a crate can re-export under multiple extern names).
                deduped.push((ext_name, dep_key));
            } else {
                seen.insert(dep_key.clone(), deduped.len());
                deduped.push((ext_name, dep_key));
            }
        }
        u.dep_extern = deduped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Change 2 (lock axis): a vendored crate's per-crate identity is a function
    /// of only its own (name, version, checksum), so a `Cargo.lock` bump that
    /// touches one crate leaves the others' identities — and any unit that does
    /// not depend on the changed crate — untouched. The aggregate identity
    /// cargo-schnee references today moves on any entry change, coupling all.
    #[test]
    fn vendor_identity_decouples_per_crate() {
        let lock_v1 = vec![
            ("serde".to_string(), "1.0.0".to_string(), "aaa".to_string()),
            ("tokio".to_string(), "1.0.0".to_string(), "bbb".to_string()),
        ];
        // Bump only tokio.
        let lock_v2 = vec![
            ("serde".to_string(), "1.0.0".to_string(), "aaa".to_string()),
            ("tokio".to_string(), "1.1.0".to_string(), "ccc".to_string()),
        ];

        let serde_before = per_crate_vendor_id("serde", "1.0.0", "aaa");
        let serde_after = per_crate_vendor_id("serde", "1.0.0", "aaa");
        let tokio_before = per_crate_vendor_id("tokio", "1.0.0", "bbb");
        let tokio_after = per_crate_vendor_id("tokio", "1.1.0", "ccc");

        assert_eq!(
            serde_before, serde_after,
            "serde's vendor identity is unchanged by a tokio bump"
        );
        assert_ne!(tokio_before, tokio_after, "tokio's own identity changes");
        assert_ne!(
            aggregate_vendor_id(&lock_v1),
            aggregate_vendor_id(&lock_v2),
            "the aggregate vendor id couples every crate to any lock change (the bug being fixed)"
        );
    }

    /// Build a minimal NixUnit for testing.  Only the fields relevant to
    /// feature-unification and dependency tracking are populated.
    fn make_unit(name: &str, version: &str, features: &[&str], deps: &[(&str, &str)]) -> NixUnit {
        let feats: Vec<String> = features.iter().map(|f| f.to_string()).collect();
        let crate_types = vec!["lib".to_string()];
        let extra_filename =
            compute_extra_filename(name, version, name, "", &feats, &crate_types, "");
        let identity = format!(
            "{}-{}-{}-{}-{:?}-{}",
            name,
            version,
            name,
            "2021",
            crate_types,
            feats.join(","),
        );
        let hash = Sha256::digest(identity.as_bytes());
        let short_hash = format!(
            "{:016x}",
            u64::from_le_bytes(hash[..8].try_into().expect("8 bytes"))
        );
        let key = sanitize_drv_name(&format!("{}-{}-{}-{}", name, version, name, short_hash));
        NixUnit {
            key,
            drv_name: format!("{}-{}-{}", name, version, name),
            kind: UnitKind::Compile,
            source_file: format!("/nix/store/fake/{}/src/lib.rs", name),
            crate_name: name.replace('-', "_"),
            crate_types,
            edition: "2021".into(),
            features: feats,
            dep_extern: deps
                .iter()
                .map(|(ext, key)| (ext.to_string(), key.to_string()))
                .collect(),
            all_dep_keys: Vec::new(),
            build_script_dep: None,
            build_script_compile_key: None,
            manifest_dir: format!("/nix/store/fake/{}", name),
            original_manifest_dir: format!("/fake/project/{}", name),
            cargo_envs: vec![
                ("CARGO_PKG_NAME".into(), name.into()),
                ("CARGO_PKG_VERSION".into(), version.into()),
                ("CARGO_CRATE_NAME".into(), name.replace('-', "_")),
            ],
            extra_filename,
            needs_linker: false,
            passes_link_libs: true,
            is_local: false,
            links: None,
            links_dep_keys: Vec::new(),
            is_root: false,
            target_name: name.replace('-', "_"),
            target_kind: String::new(),
            for_host: false,
            compile_test: false,
            bin_exes: Vec::new(),
            sliced_crate_rel: None,
            profile: Default::default(),
            pipeline: Default::default(),
            drv_path: None,
            drv_json: None,
        }
    }

    // -- feature_agnostic_group_key -------------------------------------------

    #[test]
    fn group_key_same_for_different_features() {
        let a = make_unit("proc-macro2", "1.0.106", &["default"], &[]);
        let b = make_unit(
            "proc-macro2",
            "1.0.106",
            &["default", "span-locations"],
            &[],
        );
        assert_eq!(
            feature_agnostic_group_key(&a),
            feature_agnostic_group_key(&b)
        );
    }

    #[test]
    fn group_key_differs_for_different_crates() {
        let a = make_unit("proc-macro2", "1.0.106", &["default"], &[]);
        let b = make_unit("quote", "1.0.40", &["default"], &[]);
        assert_ne!(
            feature_agnostic_group_key(&a),
            feature_agnostic_group_key(&b)
        );
    }

    #[test]
    fn group_key_differs_for_host_vs_target() {
        let mut a = make_unit("proc-macro2", "1.0.106", &["default"], &[]);
        let b = make_unit("proc-macro2", "1.0.106", &["default"], &[]);
        a.for_host = true;
        assert_ne!(
            feature_agnostic_group_key(&a),
            feature_agnostic_group_key(&b)
        );
    }

    #[test]
    fn group_key_differs_for_different_kinds() {
        let mut a = make_unit("foo", "1.0.0", &[], &[]);
        let b = make_unit("foo", "1.0.0", &[], &[]);
        a.kind = UnitKind::TestCompile;
        assert_ne!(
            feature_agnostic_group_key(&a),
            feature_agnostic_group_key(&b)
        );
    }

    // -- unify_feature_variants: no-op when no duplicates ---------------------

    #[test]
    fn unify_noop_when_no_duplicates() {
        let mut units = vec![
            make_unit("serde", "1.0.0", &["default", "derive"], &[]),
            make_unit("quote", "1.0.0", &["default"], &[]),
        ];
        let keys_before: Vec<String> = units.iter().map(|u| u.key.clone()).collect();
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 2);
        let keys_after: Vec<String> = units.iter().map(|u| u.key.clone()).collect();
        assert_eq!(keys_before, keys_after);
    }

    // -- unify_feature_variants: merges feature variants ----------------------

    #[test]
    fn unify_merges_feature_variants() {
        let mut units = vec![
            make_unit("proc-macro2", "1.0.106", &["default", "proc-macro"], &[]),
            make_unit(
                "proc-macro2",
                "1.0.106",
                &["default", "proc-macro", "span-locations"],
                &[],
            ),
        ];
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 1, "should merge into one unit");
        assert_eq!(
            units[0].features,
            vec!["default", "proc-macro", "span-locations"],
            "features should be the union"
        );
    }

    #[test]
    fn unify_merges_non_subset_features() {
        // Features {A, B} and {A, C} → {A, B, C}
        let mut units = vec![
            make_unit("foo", "1.0.0", &["a", "b"], &[]),
            make_unit("foo", "1.0.0", &["a", "c"], &[]),
        ];
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].features, vec!["a", "b", "c"]);
    }

    // -- unify_feature_variants: dependency edge consistency -------------------

    #[test]
    fn unify_redirects_dep_edges() {
        // Simulate the proc_macro2 scenario:
        //   pm2_v1 (key "pm2-v1") — features {default}
        //   pm2_v2 (key "pm2-v2") — features {default, span-locations}
        //   quote  depends on pm2_v1
        //   attr   depends on pm2_v2
        // After unification, both quote and attr should point to the SAME pm2 key.
        let mut pm2_v1 = make_unit("proc-macro2", "1.0.0", &["default"], &[]);
        pm2_v1.key = "pm2-v1".into();
        let mut pm2_v2 = make_unit("proc-macro2", "1.0.0", &["default", "span-locations"], &[]);
        pm2_v2.key = "pm2-v2".into();

        let mut quote = make_unit("quote", "1.0.0", &["default"], &[("proc_macro2", "pm2-v1")]);
        quote.key = "quote-key".into();

        let mut attr = make_unit(
            "proc-macro-error-attr2",
            "2.0.0",
            &["default"],
            &[("proc_macro2", "pm2-v2"), ("quote", "quote-key")],
        );
        attr.key = "attr-key".into();

        let mut units = vec![pm2_v1, pm2_v2, quote, attr];
        unify_feature_variants(&mut units);

        // pm2 variants merged into one
        let pm2_units: Vec<_> = units
            .iter()
            .filter(|u| u.crate_name == "proc_macro2")
            .collect();
        assert_eq!(pm2_units.len(), 1, "pm2 should be merged into one unit");
        let merged_pm2_key = &pm2_units[0].key;

        // Both quote and attr should now reference the same pm2 key
        let quote_unit = units.iter().find(|u| u.crate_name == "quote").unwrap();
        let attr_unit = units
            .iter()
            .find(|u| u.crate_name == "proc_macro_error_attr2")
            .unwrap();

        let quote_pm2_dep = quote_unit
            .dep_extern
            .iter()
            .find(|(name, _)| name == "proc_macro2")
            .map(|(_, k)| k.as_str());
        let attr_pm2_dep = attr_unit
            .dep_extern
            .iter()
            .find(|(name, _)| name == "proc_macro2")
            .map(|(_, k)| k.as_str());

        assert_eq!(
            quote_pm2_dep,
            Some(merged_pm2_key.as_str()),
            "quote's proc_macro2 dep should point to merged key"
        );
        assert_eq!(
            attr_pm2_dep,
            Some(merged_pm2_key.as_str()),
            "attr's proc_macro2 dep should point to merged key"
        );
        assert_eq!(
            quote_pm2_dep, attr_pm2_dep,
            "quote and attr must agree on which proc_macro2 they link"
        );
    }

    #[test]
    fn unify_preserves_root_status() {
        let mut a = make_unit("my-bin", "0.1.0", &["feat-a"], &[]);
        a.is_root = true;
        a.target_name = "my-bin".into();
        let b = make_unit("my-bin", "0.1.0", &["feat-a", "feat-b"], &[]);

        let mut units = vec![a, b];
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 1);
        assert!(units[0].is_root, "root status should be preserved");
        assert_eq!(units[0].target_name, "my-bin");
    }

    #[test]
    fn unify_does_not_merge_host_and_target() {
        let mut host = make_unit("proc-macro2", "1.0.0", &["default"], &[]);
        host.for_host = true;
        let target = make_unit("proc-macro2", "1.0.0", &["default", "span-locations"], &[]);

        let mut units = vec![host, target];
        unify_feature_variants(&mut units);
        assert_eq!(
            units.len(),
            2,
            "host and target variants must NOT be merged"
        );
    }

    #[test]
    fn unify_redirects_build_script_dep() {
        let mut bs_v1 = make_unit("proc-macro2", "1.0.0", &["default"], &[]);
        bs_v1.key = "pm2-bs-v1".into();
        bs_v1.kind = UnitKind::BuildScriptRun;
        let mut bs_v2 = make_unit("proc-macro2", "1.0.0", &["default", "span-locations"], &[]);
        bs_v2.key = "pm2-bs-v2".into();
        bs_v2.kind = UnitKind::BuildScriptRun;

        let mut consumer = make_unit("proc-macro2", "1.0.0", &["default"], &[]);
        consumer.key = "pm2-lib".into();
        consumer.build_script_dep = Some("pm2-bs-v1".into());

        let mut units = vec![bs_v1, bs_v2, consumer];
        unify_feature_variants(&mut units);

        let lib_unit = units.iter().find(|u| u.kind == UnitKind::Compile).unwrap();
        let bs_units: Vec<_> = units
            .iter()
            .filter(|u| u.kind == UnitKind::BuildScriptRun)
            .collect();
        assert_eq!(bs_units.len(), 1, "build script variants should merge");
        assert_eq!(
            lib_unit.build_script_dep.as_deref(),
            Some(bs_units[0].key.as_str()),
            "build_script_dep should be redirected to the merged key"
        );
    }

    // -- compute_extra_filename -----------------------------------------------

    #[test]
    fn extra_filename_differs_with_features() {
        let a = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &["a".into()],
            &["lib".into()],
            "",
        );
        let b = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &["a".into(), "b".into()],
            &["lib".into()],
            "",
        );
        assert_ne!(
            a, b,
            "different features must produce different extra_filename"
        );
    }

    /// A binary and an integration test of the same name compile apart, as
    /// Cargo's metadata hash keeps them.
    #[test]
    fn extra_filename_differs_with_target_kind() {
        let types = ["bin".to_string()];
        let bin = compute_extra_filename("dup", "0.1.0", "dup", "bin", &[], &types, "");
        let test = compute_extra_filename("dup", "0.1.0", "dup", "test", &[], &types, "");
        assert_ne!(bin, test);
    }

    /// A consumer can reach the build-override and the main variant of one
    /// crate through `-L dependency=`, so they need distinct filenames.
    #[test]
    fn extra_filename_differs_with_profile() {
        let feats = ["x".to_string()];
        let types = ["lib".to_string()];
        let a = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &feats,
            &types,
            "|0|false|release",
        );
        let b = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &feats,
            &types,
            "-C opt-level=3|3|false|release",
        );
        assert_ne!(a, b);
    }

    #[test]
    fn extra_filename_deterministic() {
        let a = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &["x".into()],
            &["lib".into()],
            "",
        );
        let b = compute_extra_filename(
            "foo",
            "1.0.0",
            "foo",
            "",
            &["x".into()],
            &["lib".into()],
            "",
        );
        assert_eq!(a, b);
    }

    // -- find_missing_feature_deps (cfg(any()) optional dep fix) ---------------

    #[test]
    fn missing_feature_deps_adds_cfg_any_dep() {
        // Simulate indexmap: features=["serde"] activates dep:serde_core and
        // dep:serde, but cargo omits both from the unit graph because serde is
        // under [target.'cfg(any())'.dependencies].
        let mut dep_extern = HashMap::new();
        dep_extern.insert("equivalent".into(), "equivalent-key".into());
        dep_extern.insert("hashbrown".into(), "hashbrown-key".into());

        let features = vec!["default".into(), "std".into(), "serde".into()];

        let mut activations = HashMap::new();
        activations.insert(
            "serde".into(),
            vec![
                ("serde_core".into(), "serde-core-key".into()),
                ("serde".into(), "serde-key".into()),
            ],
        );

        let additions = find_missing_feature_deps(&dep_extern, &features, &activations);

        assert_eq!(
            additions.len(),
            2,
            "both serde and serde_core should be added"
        );
        assert!(
            additions
                .iter()
                .any(|(e, k)| e == "serde" && k == "serde-key"),
            "serde should be added"
        );
        assert!(
            additions
                .iter()
                .any(|(e, k)| e == "serde_core" && k == "serde-core-key"),
            "serde_core should be added"
        );
    }

    #[test]
    fn missing_feature_deps_skips_already_present() {
        // If serde is already in dep_extern (normal case without cfg(any())),
        // no additions should be made.
        let mut dep_extern = HashMap::new();
        dep_extern.insert("serde".into(), "serde-key".into());

        let features = vec!["serde".into()];
        let mut activations = HashMap::new();
        activations.insert(
            "serde".into(),
            vec![("serde".into(), "serde-different-key".into())],
        );

        let additions = find_missing_feature_deps(&dep_extern, &features, &activations);
        assert!(
            additions.is_empty(),
            "should not duplicate a dep that already exists"
        );
    }

    #[test]
    fn missing_feature_deps_noop_when_no_dep_features() {
        let dep_extern = HashMap::new();
        let features = vec!["default".into(), "std".into()];
        let activations = HashMap::new();

        let additions = find_missing_feature_deps(&dep_extern, &features, &activations);
        assert!(additions.is_empty());
    }

    #[test]
    fn missing_feature_deps_no_duplicate_across_features() {
        // Two features both activate the same dep — it should only appear once.
        let dep_extern = HashMap::new();
        let features = vec!["feat_a".into(), "feat_b".into()];
        let mut activations = HashMap::new();
        activations.insert("feat_a".into(), vec![("serde".into(), "serde-key".into())]);
        activations.insert(
            "feat_b".into(),
            vec![("serde".into(), "serde-key-alt".into())],
        );

        let additions = find_missing_feature_deps(&dep_extern, &features, &activations);
        assert_eq!(additions.len(), 1, "serde should appear only once");
        assert_eq!(additions[0].0, "serde");
    }

    // -- compute_topo_levels --------------------------------------------------

    #[test]
    fn topo_levels_basic_chain() {
        // A → B → C  (linear chain)
        let mut c = make_unit("c", "1.0.0", &[], &[]);
        c.key = "c-key".into();
        let mut b = make_unit("b", "1.0.0", &[], &[("c", "c-key")]);
        b.key = "b-key".into();
        let mut a = make_unit("a", "1.0.0", &[], &[("b", "b-key")]);
        a.key = "a-key".into();

        // Units in correct topo order
        let units = vec![c, b, a];
        let levels = compute_topo_levels(&units);
        assert_eq!(levels.len(), 3);
        assert_eq!(levels[0], vec![0]); // c
        assert_eq!(levels[1], vec![1]); // b
        assert_eq!(levels[2], vec![2]); // a
    }

    #[test]
    fn topo_levels_parallel_deps() {
        // A depends on both B and C (independent)
        let mut b = make_unit("b", "1.0.0", &[], &[]);
        b.key = "b-key".into();
        let mut c = make_unit("c", "1.0.0", &[], &[]);
        c.key = "c-key".into();
        let mut a = make_unit("a", "1.0.0", &[], &[("b", "b-key"), ("c", "c-key")]);
        a.key = "a-key".into();

        let units = vec![b, c, a];
        let levels = compute_topo_levels(&units);
        assert_eq!(levels.len(), 2);
        assert_eq!(levels[0], vec![0, 1]); // b, c at level 0
        assert_eq!(levels[1], vec![2]); // a at level 1
    }

    /// Regression test for the cfg(any()) dep_drv_map miss bug.
    ///
    /// Simulates the indexmap/serde scenario: indexmap depends on serde via a
    /// cfg(any())-gated dep (injected by find_missing_feature_deps), but the
    /// toposort (based on Cargo's unit graph edges) puts indexmap BEFORE serde
    /// because there's no Cargo edge between them.
    ///
    /// A single-pass level computation would read serde's uninitialised level
    /// (0), placing indexmap and serde at the same level.  The iterative
    /// algorithm must place serde strictly before indexmap.
    #[test]
    fn topo_levels_cfg_any_dep_before_dependent() {
        // serde_core (no deps)
        let mut serde_core = make_unit("serde_core", "1.0.228", &[], &[]);
        serde_core.key = "serde_core-key".into();

        // serde depends on serde_core
        let mut serde = make_unit("serde", "1.0.228", &[], &[("serde_core", "serde_core-key")]);
        serde.key = "serde-key".into();

        // equivalent (no deps, indexmap's normal dep)
        let mut equivalent = make_unit("equivalent", "1.0.2", &[], &[]);
        equivalent.key = "equivalent-key".into();

        // hashbrown (no deps, indexmap's normal dep)
        let mut hashbrown = make_unit("hashbrown", "0.15.0", &[], &[]);
        hashbrown.key = "hashbrown-key".into();

        // indexmap depends on equivalent, hashbrown (from Cargo edges) AND
        // serde, serde_core (from cfg(any()) fix — NOT in Cargo's edges).
        let mut indexmap = make_unit(
            "indexmap",
            "2.13.0",
            &["serde"],
            &[
                ("equivalent", "equivalent-key"),
                ("hashbrown", "hashbrown-key"),
                ("serde", "serde-key"),
                ("serde_core", "serde_core-key"),
            ],
        );
        indexmap.key = "indexmap-key".into();

        // Simulate toposort order where indexmap appears BEFORE serde
        // (lexicographic: "equivalent" < "hashbrown" < "indexmap" < "serde" < "serde_core")
        // but serde_core and serde are NOT connected to indexmap in Cargo's graph.
        // A realistic toposort might produce: [equivalent, hashbrown, indexmap, serde_core, serde]
        let units = vec![equivalent, hashbrown, indexmap, serde_core, serde];

        let levels = compute_topo_levels(&units);

        // Find which level each unit is at
        let level_of =
            |idx: usize| -> usize { levels.iter().position(|l| l.contains(&idx)).unwrap() };

        let equivalent_level = level_of(0);
        let hashbrown_level = level_of(1);
        let indexmap_level = level_of(2);
        let serde_core_level = level_of(3);
        let serde_level = level_of(4);

        // serde_core must be before serde
        assert!(
            serde_core_level < serde_level,
            "serde_core (level {}) must be before serde (level {})",
            serde_core_level,
            serde_level,
        );
        // serde must be before indexmap (the critical invariant)
        assert!(
            serde_level < indexmap_level,
            "serde (level {}) must be before indexmap (level {})",
            serde_level,
            indexmap_level,
        );
        // equivalent and hashbrown must be before indexmap
        assert!(
            equivalent_level < indexmap_level,
            "equivalent (level {}) must be before indexmap (level {})",
            equivalent_level,
            indexmap_level,
        );
        assert!(
            hashbrown_level < indexmap_level,
            "hashbrown (level {}) must be before indexmap (level {})",
            hashbrown_level,
            indexmap_level,
        );
    }

    /// Verify that the iterative level computation handles deeply chained
    /// reverse-ordered deps (worst case for convergence).
    #[test]
    fn topo_levels_reverse_order_chain() {
        // Units in REVERSE dependency order: a → b → c → d
        // Array order: [a, b, c, d]  (worst case for single-pass)
        let mut d = make_unit("d", "1.0.0", &[], &[]);
        d.key = "d-key".into();
        let mut c = make_unit("c", "1.0.0", &[], &[("d", "d-key")]);
        c.key = "c-key".into();
        let mut b = make_unit("b", "1.0.0", &[], &[("c", "c-key")]);
        b.key = "b-key".into();
        let mut a = make_unit("a", "1.0.0", &[], &[("b", "b-key")]);
        a.key = "a-key".into();

        // Reverse order: a is first, d is last
        let units = vec![a, b, c, d];
        let levels = compute_topo_levels(&units);

        assert_eq!(levels.len(), 4, "4 levels for a 4-unit chain");
        // d at level 0, c at level 1, b at level 2, a at level 3
        assert!(levels[0].contains(&3), "d (idx 3) should be at level 0");
        assert!(levels[1].contains(&2), "c (idx 2) should be at level 1");
        assert!(levels[2].contains(&1), "b (idx 1) should be at level 2");
        assert!(levels[3].contains(&0), "a (idx 0) should be at level 3");
    }

    /// Verify unified key format matches make_unit_key format for crates
    /// with underscores in their name (regression for the serde_core
    /// key format mismatch).
    #[test]
    fn unify_preserves_underscores_in_key() {
        let a = make_unit("serde_core", "1.0.228", &["result"], &[]);
        let b = make_unit("serde_core", "1.0.228", &["alloc", "result"], &[]);

        // Record original key prefix pattern (should contain "serde_core")
        assert!(
            a.key.contains("serde_core"),
            "original key should preserve underscores: {}",
            a.key,
        );

        let mut consumer = make_unit("serde", "1.0.228", &[], &[("serde_core", &a.key)]);
        consumer.key = "serde-key".into();

        let mut units = vec![a, b, consumer];
        unify_feature_variants(&mut units);

        let serde_core_unit = units.iter().find(|u| u.crate_name == "serde_core").unwrap();
        // The unified key must still contain "serde_core" (not "serde-core")
        assert!(
            serde_core_unit.key.contains("serde_core"),
            "unified key should preserve underscores: {}",
            serde_core_unit.key,
        );
        assert!(
            !serde_core_unit.key.contains("serde-core"),
            "unified key should NOT convert underscores to hyphens: {}",
            serde_core_unit.key,
        );
    }

    /// A merged unit keeps the target name in its key as `make_unit_key`
    /// writes it, hyphens included, as for a `build-script-build` target.
    #[test]
    fn unify_keeps_hyphens_of_the_target_name() {
        let variant = |features: &[&str]| {
            let mut u = make_unit("cli-tool", "1.0.0", features, &[]);
            u.target_name = "build-script-build".into();
            u.kind = UnitKind::BuildScriptCompile;
            u.crate_types = vec!["bin".into()];
            u
        };
        let mut units = vec![variant(&["a"]), variant(&["a", "b"])];
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 1);
        assert!(
            units[0]
                .key
                .starts_with("cli-tool-1.0.0-build-script-build-build-script-"),
            "{}",
            units[0].key
        );
    }

    /// A crate built with the build-override profile for a proc macro and
    /// with the main profile for a library stays two units, as in Cargo.
    #[test]
    fn unify_keeps_profile_variants_apart() {
        let a = make_unit("syn", "2.0.0", &["full"], &[]);
        let mut b = make_unit("syn", "2.0.0", &["full", "visit"], &[]);
        b.profile.rustc_args = vec!["-C".into(), "opt-level=3".into()];
        b.key = "syn-opt".into();
        let mut units = vec![a, b];
        unify_feature_variants(&mut units);
        assert_eq!(units.len(), 2);
        assert_ne!(units[0].extra_filename, units[1].extra_filename);
    }

    // -- Doc kind tests ---------------------------------------------------------

    #[test]
    fn group_key_differs_for_doc_vs_compile() {
        let a = make_unit("foo", "1.0.0", &[], &[]);
        let mut b = make_unit("foo", "1.0.0", &[], &[]);
        b.kind = UnitKind::Doc;
        assert_ne!(
            feature_agnostic_group_key(&a),
            feature_agnostic_group_key(&b)
        );
    }

    #[test]
    fn mode_suffix_doc() {
        assert_eq!(mode_suffix_for_drv_name(&UnitKind::Doc), "-doc");
    }

    #[test]
    fn doc_unit_does_not_need_linker() {
        let mut u = make_unit("foo", "1.0.0", &[], &[]);
        u.kind = UnitKind::Doc;
        u.crate_types = vec!["bin".to_string()];
        // Even bin crate-type Doc units should not need a linker
        assert!(!u.needs_linker);
    }

    #[test]
    fn doc_output_lib_filename() {
        let mut u = make_unit("my-lib", "1.0.0", &[], &[]);
        u.kind = UnitKind::Doc;
        let filename = u.output_lib_filename();
        assert_eq!(filename, "doc/my_lib");
    }
}

#[cfg(test)]
mod build_script_dep_tests {
    use super::super::profile::tests::PLANNER;
    use super::super::{TargetConfig, TargetSelection, fresh_unit_graph};
    use super::*;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nserde = { path = \"serde\", features = [\"derive\"] }\n",
        ),
        ("src/main.rs", "fn main() {}\n"),
        (
            "serde/Cargo.toml",
            "[package]\nname = \"serde\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nserde_derive = { path = \"../serde_derive\", optional = true }\n\n\
             [features]\nderive = [\"serde_derive\"]\n",
        ),
        ("serde/build.rs", "fn main() {}\n"),
        ("serde/src/lib.rs", ""),
        (
            "serde_derive/Cargo.toml",
            "[package]\nname = \"serde_derive\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [lib]\nproc-macro = true\n",
        ),
        ("serde_derive/src/lib.rs", ""),
        (
            "Cargo.lock",
            "version = 4\n\n\
             [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde\",\n]\n\n\
             [[package]]\nname = \"serde\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde_derive\",\n]\n\n\
             [[package]]\nname = \"serde_derive\"\nversion = \"0.1.0\"\n",
        ),
    ];

    /// serde's `derive` feature activates `serde_derive`, a regular dependency.
    /// Cargo compiles serde's build script against its `[build-dependencies]`
    /// only, so the build script must not wait for `serde_derive` and its
    /// closure.
    #[test]
    fn feature_activated_regular_dep_stays_out_of_build_script() {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in FILES {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let vendor = tempfile::tempdir().unwrap();
        let _planner = PLANNER.lock().unwrap_or_else(|e| e.into_inner());
        let (units, _, _) = fresh_unit_graph(
            dir.path(),
            vendor.path(),
            "release",
            &TargetConfig::native(),
            UserIntent::Build,
            &[],
            &[],
            &[],
            false,
            &TargetSelection::default(),
            None,
        )
        .unwrap();

        let serde_unit = |kind: UnitKind| {
            units
                .iter()
                .find(|u| {
                    u.kind == kind
                        && u.cargo_envs
                            .iter()
                            .any(|(k, v)| k == "CARGO_PKG_NAME" && v == "serde")
                })
                .unwrap()
        };
        let names_derive = |key: &String| key.starts_with("serde_derive-");

        let build_script = serde_unit(UnitKind::BuildScriptCompile);
        assert!(
            !build_script.dep_extern.iter().any(|(_, k)| names_derive(k)),
            "{:?}",
            build_script.dep_extern
        );
        assert!(
            !build_script.all_dep_keys.iter().any(names_derive),
            "{:?}",
            build_script.all_dep_keys
        );

        let lib = serde_unit(UnitKind::Compile);
        assert!(lib.dep_extern.iter().any(|(_, k)| names_derive(k)));
    }
}

#[cfg(test)]
mod target_selection_tests {
    use super::super::profile::tests::PLANNER;
    use super::super::{TargetConfig, TargetSelection, fresh_unit_graph};
    use super::*;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [features]\nperf-harness = []\n\n\
             [[bin]]\nname = \"app-tool\"\npath = \"src/main.rs\"\n\n\
             [[bin]]\nname = \"perf-only\"\npath = \"src/perf.rs\"\n\
             required-features = [\"perf-harness\"]\n",
        ),
        ("src/lib.rs", ""),
        ("src/main.rs", "fn main() {}\n"),
        ("src/perf.rs", "fn main() {}\n"),
        ("tests/runs.rs", "#[test]\nfn t() {}\n"),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
        ),
    ];

    fn plan(intent: UserIntent, targets: &TargetSelection) -> Result<Vec<NixUnit>> {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in FILES {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let vendor = tempfile::tempdir().unwrap();
        let _planner = PLANNER.lock().unwrap_or_else(|e| e.into_inner());
        fresh_unit_graph(
            dir.path(),
            vendor.path(),
            "dev",
            &TargetConfig::native(),
            intent,
            &[],
            &[],
            &[],
            false,
            targets,
            None,
        )
        .map(|(units, _, _)| units)
    }

    fn named<'a>(units: &'a [NixUnit], kind: UnitKind, target: &str) -> Option<&'a NixUnit> {
        units
            .iter()
            .find(|u| u.kind == kind && u.target_name == target)
    }

    /// Plain Cargo skips a binary whose required features are off when no
    /// target flag names it.
    #[test]
    fn default_selection_skips_binary_missing_required_features() {
        let units = plan(UserIntent::Build, &TargetSelection::default()).unwrap();
        assert!(named(&units, UnitKind::Compile, "app-tool").is_some());
        assert!(named(&units, UnitKind::Compile, "perf-only").is_none());
    }

    #[test]
    fn bin_selects_one_binary() {
        let units = plan(
            UserIntent::Build,
            &TargetSelection::bins(["app-tool".into()]),
        )
        .unwrap();
        let roots: Vec<_> = units
            .iter()
            .filter(|u| u.is_root)
            .map(|u| &u.target_name)
            .collect();
        assert_eq!(roots, ["app-tool"]);
    }

    /// Cargo fails a plan that names a binary whose required features are
    /// off, rather than skipping it.
    #[test]
    fn bin_naming_binary_missing_required_features_fails() {
        let err = plan(
            UserIntent::Build,
            &TargetSelection::bins(["perf-only".into()]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("perf-harness"), "{err}");
    }

    #[test]
    fn lib_selects_only_library_tests() {
        let lib = TargetSelection {
            lib: true,
            ..TargetSelection::default()
        };
        let units = plan(UserIntent::Test, &lib).unwrap();
        let roots: Vec<_> = units
            .iter()
            .filter(|u| u.is_root)
            .map(|u| (u.kind, u.target_name.as_str()))
            .collect();
        assert_eq!(roots, [(UnitKind::TestCompile, "app")]);
    }

    /// An integration test reads `CARGO_BIN_EXE_<name>` for every binary of
    /// its package. The linked binary is not a library, so it is no
    /// `--extern` of the test.
    #[test]
    fn integration_test_carries_package_binaries() {
        let units = plan(UserIntent::Test, &TargetSelection::default()).unwrap();
        let tool = named(&units, UnitKind::Compile, "app-tool").unwrap();
        let test = named(&units, UnitKind::TestCompile, "runs").unwrap();
        assert_eq!(
            test.bin_exes,
            vec![
                ("app-tool".to_string(), Some(tool.key.clone())),
                ("perf-only".to_string(), None),
            ]
        );
        assert!(
            !test.dep_extern.iter().any(|(_, k)| k == &tool.key),
            "{:?}",
            test.dep_extern
        );
    }
}
