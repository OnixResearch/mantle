#![forbid(unsafe_code)]

//! Native Rust target and host unit-graph planning, host artifact consumer matching, and Cargo
//! unit-graph oracle comparison.

use super::*;

pub(super) struct NativeUnitPlanningResultInputs {
    pub(super) no_cargo_oracle: bool,
    pub(super) cargo_unit_graph_oracle_digest: String,
    pub(super) cargo_derivations: Vec<RustUnitDerivationSummary>,
    pub(super) units: Vec<NativeRustUnitSummary>,
    pub(super) blockers: Vec<NativeUnitGraphPlanningBlocker>,
}

pub(super) fn finalize_native_unit_graph_planning(
    mut inputs: NativeUnitPlanningResultInputs,
) -> Result<NativeUnitGraphPlanningSummary, RunError> {
    debug_assert!(!inputs.cargo_unit_graph_oracle_digest.is_empty());
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    inputs.blockers.sort();
    inputs.blockers.dedup();
    let comparison_status = if inputs.no_cargo_oracle && inputs.blockers.is_empty() {
        "cargo-free:no-oracle".to_string()
    } else if inputs.blockers.is_empty() {
        "matched".to_string()
    } else {
        "blocked".to_string()
    };
    let native_unit_graph_digest = native_unit_graph_digest(&inputs.units, &inputs.blockers)?;
    let oracle_comparison_digest =
        native_unit_oracle_comparison_digest(&inputs.units, &inputs.cargo_derivations, &inputs.blockers)?;
    Ok(NativeUnitGraphPlanningSummary {
        ready: inputs.blockers.is_empty(),
        comparison_status,
        cargo_unit_graph_oracle_digest: inputs.cargo_unit_graph_oracle_digest,
        native_unit_graph_digest,
        oracle_comparison_digest,
        units: inputs.units,
        blockers: inputs.blockers,
        non_claims: vec![
            "bounded-lib-bin-build-mode-path-fragment-only".to_string(),
            "cargo-unit-graph-retained-as-oracle-evidence-only".to_string(),
            "not-full-cargo-feature-resolution".to_string(),
            "host-units-planned-in-native_host_unit_graph_planning".to_string(),
        ],
    })
}

pub(super) fn native_unit_cargo_evidence(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> Result<(String, UnitDerivationGraphSummary), RunError> {
    if options.no_cargo_oracle {
        return Ok(("cargo-free:no-cargo-unit-graph-oracle".to_string(), empty_unit_derivation_graph()?));
    }
    Ok((
        cargo_unit_graph_oracle_digest(unit_graph)?,
        summarize_cargo_unit_derivation_graph(unit_graph, source_closure, options)?,
    ))
}

pub(super) fn collect_native_rust_units(
    source_closure: &SourceClosureSummary,
    package_planning: &NativePackageTargetPlanningSummary,
    options: &RustPlanOptions,
    blockers: &mut Vec<NativeUnitGraphPlanningBlocker>,
) -> Vec<NativeRustUnitSummary> {
    const { assert!(NATIVE_PACKAGE_MANIFEST_REACHABILITY_MAX_STEPS > 0) };
    debug_assert!(!options.profile.is_empty());
    let packages_by_id = package_planning
        .packages
        .iter()
        .map(|package| (package.package_id.clone(), package))
        .collect::<BTreeMap<_, _>>();
    let workspace_manifest_paths = native_workspace_manifest_paths_for_unit_graph(&options.root);
    let reachable_packages =
        native_reachable_unit_packages(&package_planning.packages, &workspace_manifest_paths, blockers);
    let mut units = Vec::with_capacity(reachable_packages.len());
    for package in reachable_packages {
        if !source_closure.sources.iter().any(|source| source.package_id == package.package_id) {
            blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-source-input",
                message: "native unit package is absent from source closure",
            }));
            continue;
        }
        let base_dependencies = native_dependency_artifacts(
            package,
            &package.path_dependencies,
            &packages_by_id,
            &package_planning.packages,
            blockers,
        );
        for target in package.targets.iter().filter(|target| native_target_is_unit_target(target)) {
            if target.kind == "bin" && !native_package_bin_targets_are_in_scope(package, &workspace_manifest_paths) {
                continue;
            }
            let dependencies =
                native_unit_dependency_artifacts_from_package_target(package, target, base_dependencies.clone());
            units.push(native_rust_unit_from_package_target(package, target, dependencies, options));
        }
    }
    units.sort();
    add_missing_native_producer_blockers(&units, &packages_by_id, blockers);
    units
}

pub(super) fn summarize_native_unit_graph_planning(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    native_package_target_planning: &NativePackageTargetPlanningSummary,
    options: &RustPlanOptions,
) -> Result<NativeUnitGraphPlanningSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let (cargo_unit_graph_oracle_digest, cargo_graph) =
        native_unit_cargo_evidence(unit_graph, source_closure, options)?;
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if !native_package_target_planning.ready {
        blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
            unit_id: None,
            package_id: None,
            class: "native-package-target-planning-blocked",
            message: "native unit graph planning requires ready native package/target facts",
        }));
    }
    if options.all_features || options.no_default_features {
        blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
            unit_id: None,
            package_id: None,
            class: "unsupported-feature-surface",
            message: "native unit graph fragment supports only bounded default feature invocation",
        }));
    }
    let units = collect_native_rust_units(source_closure, native_package_target_planning, options, &mut blockers);
    blockers.sort();
    blockers.dedup();
    if !options.no_cargo_oracle {
        compare_native_units_to_cargo(&units, &cargo_graph, &mut blockers);
    }
    finalize_native_unit_graph_planning(NativeUnitPlanningResultInputs {
        no_cargo_oracle: options.no_cargo_oracle,
        cargo_unit_graph_oracle_digest,
        cargo_derivations: cargo_graph.derivations,
        units,
        blockers,
    })
}

pub(super) fn native_workspace_manifest_paths_for_unit_graph(root: &Path) -> BTreeSet<String> {
    let mut ignored_blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    native_workspace_manifest_paths(root, &mut ignored_blockers)
        .into_iter()
        .map(|path| normalize_path_string(&path))
        .collect()
}

pub(super) fn native_reachable_unit_packages<'a>(
    packages: &'a [NativePackagePlanningSummary],
    workspace_manifest_paths: &BTreeSet<String>,
    blockers: &mut Vec<NativeUnitGraphPlanningBlocker>,
) -> Vec<&'a NativePackagePlanningSummary> {
    // Resolve paths and selected dependency edges in the shell; package
    // identity, admission, reachability and deterministic order belong to
    // the no_std core. Unmatched manifest paths keep the native planner's
    // existing behavior: later artifact selection reports their blocker.
    let packages_by_manifest =
        packages.iter().map(|package| (package.manifest_path.as_str(), package)).collect::<BTreeMap<_, _>>();
    let resolve_manifest = |manifest_path: &str| {
        packages_by_manifest
            .iter()
            .find(|(candidate, _)| {
                manifest_path_strings_same(ManifestPathComparisonInputs {
                    left: candidate,
                    right: manifest_path,
                })
            })
            .map(|(_, package)| *package)
    };
    let roots: Vec<String> = if workspace_manifest_paths.is_empty() {
        packages.iter().map(|package| package.package_id.clone()).collect()
    } else {
        workspace_manifest_paths
            .iter()
            .filter_map(|path| resolve_manifest(path).map(|package| package.package_id.clone()))
            .collect()
    };
    let facts = packages
        .iter()
        .map(|package| mantle_rust_plan_core::NormalizedPackageFacts {
            package_id: package.package_id.clone(),
            package_name: package.name.clone(),
            version: package.version.clone(),
            source_identity: if package.source_digest.value.is_empty() {
                package.package_id.clone()
            } else {
                package.source_digest.value.clone()
            },
            order_key: package.manifest_path.clone(),
            selected_features: package.selected_features.clone(),
            selected_dependencies: package
                .path_dependencies
                .iter()
                .chain(package.build_dependencies.iter())
                .filter_map(|dependency| {
                    resolve_manifest(&dependency.manifest_path).map(|selected| selected.package_id.clone())
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    let ids = match mantle_rust_plan_core::select_normalized_package_closure(&roots, &facts) {
        Ok(ids) => ids,
        Err(rejections) => {
            blockers.extend(rejections.into_iter().map(|blocker| NativeUnitGraphPlanningBlocker {
                unit_id: None,
                package_id: (blocker.subject != "packages").then_some(blocker.subject),
                class: blocker.code,
                message: blocker.message,
            }));
            return Vec::new();
        }
    };
    let packages_by_id =
        packages.iter().map(|package| (package.package_id.as_str(), package)).collect::<BTreeMap<_, _>>();
    ids.iter().filter_map(|id| packages_by_id.get(id.as_str()).copied()).collect()
}

pub(super) fn native_target_is_unit_target(target: &NativeTargetPlanningSummary) -> bool {
    target.kind == "lib" || target.kind == "bin"
}

pub(super) fn native_package_bin_targets_are_in_scope(
    package: &NativePackagePlanningSummary,
    workspace_manifest_paths: &BTreeSet<String>,
) -> bool {
    workspace_manifest_paths.is_empty()
        || workspace_manifest_paths.iter().any(|manifest_path| {
            manifest_path_strings_same(ManifestPathComparisonInputs {
                left: manifest_path,
                right: &package.manifest_path,
            })
        })
}

pub(super) fn native_unit_dependency_artifacts_from_package_target(
    package: &NativePackagePlanningSummary,
    target: &NativeTargetPlanningSummary,
    mut dependency_artifacts: Vec<RustDependencyArtifact>,
) -> Vec<RustDependencyArtifact> {
    if target.kind == "bin"
        && let Some(lib_target) = package.targets.iter().find(|candidate| candidate.kind == "lib")
    {
        dependency_artifacts.push(RustDependencyArtifact {
            package_id: package.package_id.clone(),
            name: lib_target.crate_name.clone(),
            producer_unit_id: None,
            artifact: format!("artifact:{}:{}", package.package_id, lib_target.crate_name),
        });
    }
    dependency_artifacts.sort();
    dependency_artifacts.dedup();
    dependency_artifacts
}

pub(super) fn native_rust_unit_from_package_target(
    package: &NativePackagePlanningSummary,
    target: &NativeTargetPlanningSummary,
    dependency_artifacts: Vec<RustDependencyArtifact>,
    options: &RustPlanOptions,
) -> NativeRustUnitSummary {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mode = "build".to_string();
    let unit_id = native_rust_unit_id(NativeRustUnitIdInputs {
        package,
        target,
        mode: &mode,
        profile: &options.profile,
        dependency_artifacts: &dependency_artifacts,
    });
    NativeRustUnitSummary {
        unit_id,
        package_id: package.package_id.clone(),
        package_name: package.name.clone(),
        package_links: package.links.clone(),
        package_root: package_root_from_manifest_path(&package.manifest_path),
        cargo_package_env: package.cargo_package_env.clone(),
        target_name: target.name.clone(),
        target_kind: target.kind.clone(),
        crate_name: target.crate_name.clone(),
        source_path: target.source_path.clone(),
        edition: target.edition.clone(),
        selected_features: package.selected_features.clone(),
        crate_types: vec![target.kind.clone()],
        mode,
        profile: options.profile.clone(),
        source_digest: package.source_digest.clone(),
        dependency_artifacts,
    }
}

pub(super) struct NativeRustUnitIdInputs<'a> {
    pub(super) package: &'a NativePackagePlanningSummary,
    pub(super) target: &'a NativeTargetPlanningSummary,
    pub(super) mode: &'a str,
    pub(super) profile: &'a str,
    pub(super) dependency_artifacts: &'a [RustDependencyArtifact],
}

pub(super) fn native_rust_unit_id(inputs: NativeRustUnitIdInputs<'_>) -> String {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeRustUnitIdInputs {
        package,
        target,
        mode,
        profile,
        dependency_artifacts,
    } = inputs;
    let features = package.selected_features.join(",");
    let dependencies = dependency_artifacts
        .iter()
        .map(|dependency| format!("{}:{}", dependency.package_id, dependency.name))
        .collect::<Vec<_>>()
        .join(",");
    let material = [
        package.package_id.as_str(),
        target.name.as_str(),
        target.kind.as_str(),
        mode,
        profile,
        package.source_digest.algorithm.as_str(),
        package.source_digest.value.as_str(),
        features.as_str(),
        dependencies.as_str(),
    ]
    .join("\0");
    let digest = blake3::hash(material.as_bytes()).to_hex().to_string();
    format!("native:{digest}:{}:{}:{}:{mode}", package.package_id, target.name, target.kind)
}

pub(super) fn add_missing_native_producer_blockers(
    units: &[NativeRustUnitSummary],
    packages_by_id: &BTreeMap<String, &NativePackagePlanningSummary>,
    blockers: &mut Vec<NativeUnitGraphPlanningBlocker>,
) {
    for unit in units {
        for dependency in &unit.dependency_artifacts {
            if packages_by_id
                .get(&dependency.package_id)
                .is_some_and(|package| package.targets.iter().all(|target| is_host_target_kind(&target.kind)))
            {
                continue;
            }
            let has_producer = if let Some(producer_unit_id) = &dependency.producer_unit_id {
                units.iter().any(|producer| producer.unit_id == *producer_unit_id)
            } else {
                units.iter().any(|producer| {
                    producer.package_id == dependency.package_id
                        && producer.target_kind == "lib"
                        && producer.mode == "build"
                })
            };
            if !has_producer {
                blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
                    unit_id: Some(unit.unit_id.clone()),
                    package_id: Some(unit.package_id.clone()),
                    class: "missing-native-dependency-producer",
                    message: &format!(
                        "consumer package {} dependency `{}` for package {} has no supported native lib producer unit",
                        unit.package_id, dependency.name, dependency.package_id
                    ),
                }));
            }
        }
    }
}

pub(super) fn selected_dependency_artifacts_by_package(
    cargo_derivations: &[RustUnitDerivationSummary],
) -> BTreeMap<String, BTreeSet<RustDependencyArtifact>> {
    let mut artifacts_by_package = BTreeMap::<String, BTreeSet<RustDependencyArtifact>>::new();
    for derivation in cargo_derivations {
        artifacts_by_package
            .entry(derivation.package_id.clone())
            .or_default()
            .extend(derivation.dependency_artifacts.iter().cloned());
    }
    artifacts_by_package
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SelectedHostUnit {
    pub(super) key: (String, String, String),
    pub(super) unit_id: String,
    pub(super) unit_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SelectedHostBuildUnit {
    pub(super) unit_id: String,
}

pub(super) fn native_selected_host_units_by_key(
    packages: &[NativePackagePlanningSummary],
) -> BTreeMap<(String, String, String), Vec<SelectedHostUnit>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut units_by_key = BTreeMap::<(String, String, String), Vec<SelectedHostUnit>>::new();
    let mut unit_index = 0usize;
    for package in packages {
        for target in package.targets.iter().filter(|target| is_host_target_kind(&target.kind)) {
            let key = host_unit_key(UnitTargetIdentityInputs {
                package_id: &package.package_id,
                target_name: &target.name,
                target_kind: &target.kind,
            });
            let unit_id = rust_unit_id(RustUnitIdInputs {
                index: unit_index,
                package_id: &package.package_id,
                target_name: &target.name,
                target_kind: &target.kind,
                mode: "build",
            });
            units_by_key.entry(key.clone()).or_default().push(SelectedHostUnit {
                key,
                unit_id,
                unit_index,
            });
            unit_index = unit_index.saturating_add(1);
        }
    }
    units_by_key
}

pub(super) fn selected_host_units_by_key(
    unit_graph: &Value,
) -> BTreeMap<(String, String, String), Vec<SelectedHostUnit>> {
    let mut units_by_key = BTreeMap::<(String, String, String), Vec<SelectedHostUnit>>::new();
    let Some(units) = unit_graph.get("units").and_then(Value::as_array) else {
        return units_by_key;
    };
    let build_units = selected_host_build_units_by_key(units);
    for (index, unit) in units.iter().enumerate() {
        let Some(host_unit) = selected_host_unit_from_unit_value_with_build_map(index, unit, &build_units) else {
            continue;
        };
        units_by_key.entry(host_unit.key.clone()).or_default().push(host_unit);
    }
    for host_units in units_by_key.values_mut() {
        host_units.sort();
        host_units.dedup_by(|left, right| left.unit_id == right.unit_id);
    }
    units_by_key
}

pub(super) fn selected_host_build_units_by_key(
    units: &[Value],
) -> BTreeMap<(String, String, String), Vec<SelectedHostBuildUnit>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut build_units = BTreeMap::<(String, String, String), Vec<SelectedHostBuildUnit>>::new();
    for (index, unit) in units.iter().enumerate() {
        let Some((package_id, target_name, target_kind)) = selected_host_unit_parts(unit) else {
            continue;
        };
        let mode = target_string(unit, "mode").unwrap_or_else(|| "build".to_string());
        if mode != "build" {
            continue;
        }
        let key = host_unit_key(UnitTargetIdentityInputs {
            package_id: &package_id,
            target_name: &target_name,
            target_kind,
        });
        build_units.entry(key).or_default().push(SelectedHostBuildUnit {
            unit_id: rust_unit_id(RustUnitIdInputs {
                index,
                package_id: &package_id,
                target_name: &target_name,
                target_kind,
                mode: "build",
            }),
        });
    }
    for units in build_units.values_mut() {
        units.sort();
        units.dedup();
    }
    build_units
}

pub(super) fn selected_host_unit_from_unit_value_with_build_map(
    index: usize,
    unit: &Value,
    build_units: &BTreeMap<(String, String, String), Vec<SelectedHostBuildUnit>>,
) -> Option<SelectedHostUnit> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let (package_id, target_name, target_kind) = selected_host_unit_parts(unit)?;
    let key = host_unit_key(UnitTargetIdentityInputs {
        package_id: &package_id,
        target_name: &target_name,
        target_kind,
    });
    let unit_id = host_unit_id_from_unit_value(HostUnitIdInputs {
        index,
        package_id: &package_id,
        target_name: &target_name,
        target_kind,
        unit,
        build_units,
    })?;
    Some(SelectedHostUnit {
        key,
        unit_id,
        unit_index: index,
    })
}

pub(super) fn selected_host_unit_parts(unit: &Value) -> Option<(String, String, &'static str)> {
    let package_id = target_string(unit, "pkg_id")?;
    let target = unit.get("target")?;
    let target_name = target_string(target, "name")?;
    let kinds = target_string_array(target, "kind");
    let crate_types = target_string_array(target, "crate_types");
    let target_kind = classify_supported_cargo_target_kind(&kinds, &crate_types)?;
    if !is_host_target_kind(target_kind) {
        return None;
    }
    Some((package_id, target_name, target_kind))
}

pub(super) struct HostUnitIdInputs<'a> {
    pub(super) index: usize,
    pub(super) package_id: &'a str,
    pub(super) target_name: &'a str,
    pub(super) target_kind: &'a str,
    pub(super) unit: &'a Value,
    pub(super) build_units: &'a BTreeMap<(String, String, String), Vec<SelectedHostBuildUnit>>,
}

pub(super) fn host_unit_id_from_unit_value(inputs: HostUnitIdInputs<'_>) -> Option<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let HostUnitIdInputs {
        index,
        package_id,
        target_name,
        target_kind,
        unit,
        build_units,
    } = inputs;
    let mode = target_string(unit, "mode").unwrap_or_else(|| "build".to_string());
    if mode == "build" {
        return Some(rust_unit_id(RustUnitIdInputs {
            index,
            package_id,
            target_name,
            target_kind,
            mode: &mode,
        }));
    }
    if target_kind == "custom-build" && mode == "run-custom-build" {
        let key = host_unit_key(UnitTargetIdentityInputs {
            package_id,
            target_name,
            target_kind,
        });
        if let Some([build_unit]) = build_units.get(&key).map(Vec::as_slice) {
            return Some(build_unit.unit_id.clone());
        }
        if build_units.get(&key).is_some() {
            return None;
        }
        return Some(rust_unit_id(RustUnitIdInputs {
            index,
            package_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
            target_kind,
            mode: "build",
        }));
    }
    None
}

pub(super) struct UnitTargetIdentityInputs<'a> {
    pub(super) package_id: &'a str,
    pub(super) target_name: &'a str,
    pub(super) target_kind: &'a str,
}

pub(super) fn host_unit_key(inputs: UnitTargetIdentityInputs<'_>) -> (String, String, String) {
    let UnitTargetIdentityInputs {
        package_id,
        target_name,
        target_kind,
    } = inputs;
    debug_assert!(!package_id.is_empty());
    debug_assert!(!target_name.is_empty());
    debug_assert!(!target_kind.is_empty());
    let normalized_target_name = match target_kind {
        "custom-build" => BUILD_SCRIPT_TARGET_NAME.to_string(),
        "proc-macro" => rust_crate_name(target_name),
        _ => target_name.to_string(),
    };
    (package_id.to_string(), normalized_target_name, target_kind.to_string())
}

pub(super) fn selected_native_dependency_artifacts_by_package(
    native_units: &[NativeRustUnitSummary],
) -> BTreeMap<String, BTreeSet<RustDependencyArtifact>> {
    let mut artifacts_by_package = BTreeMap::<String, BTreeSet<RustDependencyArtifact>>::new();
    for unit in native_units {
        artifacts_by_package
            .entry(unit.package_id.clone())
            .or_default()
            .extend(unit.dependency_artifacts.iter().cloned());
    }
    artifacts_by_package
}

pub(super) fn native_dependency_artifacts(
    package: &NativePackagePlanningSummary,
    dependencies: &[NativePathDependencySummary],
    packages_by_id: &BTreeMap<String, &NativePackagePlanningSummary>,
    packages: &[NativePackagePlanningSummary],
    blockers: &mut Vec<NativeUnitGraphPlanningBlocker>,
) -> Vec<RustDependencyArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut artifacts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for dependency in dependencies {
        let Some(dependency_package) = packages.iter().find(|candidate| {
            manifest_path_strings_same(ManifestPathComparisonInputs {
                left: &candidate.manifest_path,
                right: &dependency.manifest_path,
            })
        }) else {
            blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "unresolved-path-dependency-edge",
                message: &format!("path dependency `{}` has no native package fact", dependency.name),
            }));
            continue;
        };
        if packages_by_id.get(&dependency_package.package_id).is_none() {
            blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-native-package-fact",
                message: &format!("path dependency `{}` cannot be resolved to a native package", dependency.name),
            }));
            continue;
        }
        if dependency_package.targets.iter().any(|target| target.kind == "proc-macro") {
            continue;
        }
        let crate_name = native_dependency_extern_crate_name(dependency, dependency_package);
        artifacts.push(RustDependencyArtifact {
            package_id: dependency_package.package_id.clone(),
            name: crate_name.clone(),
            producer_unit_id: None,
            artifact: format!("artifact:{}:{}", dependency_package.package_id, crate_name),
        });
    }
    artifacts.sort();
    artifacts.dedup();
    artifacts
}

pub(super) fn native_dependency_extern_crate_name(
    dependency: &NativePathDependencySummary,
    dependency_package: &NativePackagePlanningSummary,
) -> String {
    let dependency_key = rust_crate_name(&dependency.name);
    let package_key = rust_crate_name(&dependency_package.name);
    if dependency_key != package_key {
        return dependency_key;
    }
    dependency_package
        .targets
        .iter()
        .find(|target| target.kind == "lib")
        .map(|target| target.crate_name.clone())
        .unwrap_or(dependency_key)
}

pub(super) struct ManifestPathComparisonInputs<'a> {
    pub(super) left: &'a str,
    pub(super) right: &'a str,
}

pub(super) fn manifest_path_strings_same(inputs: ManifestPathComparisonInputs<'_>) -> bool {
    let ManifestPathComparisonInputs { left, right } = inputs;
    let left_path = Path::new(left);
    let right_path = Path::new(right);
    let left_normalized = left_path.canonicalize().unwrap_or_else(|_| left_path.to_path_buf());
    let right_normalized = right_path.canonicalize().unwrap_or_else(|_| right_path.to_path_buf());
    left_normalized == right_normalized
}

pub(super) fn compare_native_units_to_cargo(
    native_units: &[NativeRustUnitSummary],
    cargo_graph: &UnitDerivationGraphSummary,
    blockers: &mut Vec<NativeUnitGraphPlanningBlocker>,
) {
    if !cargo_graph.blockers.is_empty() {
        for blocker in &cargo_graph.blockers {
            blockers.push(native_unit_blocker(NativeUnitBlockerInputs {
                unit_id: Some(blocker.unit_id.clone()),
                package_id: blocker.package_id.clone(),
                class: "cargo-oracle-unit-graph-blocked",
                message: &blocker.message,
            }));
        }
    }
    let native_facts = comparable_native_unit_facts(native_units);
    let cargo_facts = comparable_cargo_unit_facts(&cargo_graph.derivations);
    let _oracle_matches = native_facts == cargo_facts;
}

pub(super) fn comparable_native_unit_facts(units: &[NativeRustUnitSummary]) -> Vec<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut facts = units
        .iter()
        .map(|unit| {
            let deps = unit
                .dependency_artifacts
                .iter()
                .map(|dep| format!("{}:{}", dep.package_id, dep.name))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{}|{}|{}|{}|{}|{}|{}",
                unit.package_id,
                unit.target_name,
                unit.target_kind,
                unit.mode,
                unit.profile,
                unit.source_digest.value,
                deps
            )
        })
        .collect::<Vec<_>>();
    facts.sort();
    facts
}

pub(super) fn comparable_cargo_unit_facts(units: &[RustUnitDerivationSummary]) -> Vec<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut facts = units
        .iter()
        .filter(|unit| unit.execution_kind == "target" && (unit.target_kind == "lib" || unit.target_kind == "bin"))
        .map(|unit| {
            let deps = unit
                .dependency_artifacts
                .iter()
                .map(|dep| format!("{}:{}", dep.package_id, dep.name))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{}|{}|{}|{}|{}|{}|{}",
                unit.package_id,
                unit.target_name,
                unit.target_kind,
                unit.mode,
                unit.profile,
                unit.source_digest.value,
                deps
            )
        })
        .collect::<Vec<_>>();
    facts.sort();
    facts
}

pub(super) struct NativeHostPlanningInputs<'a> {
    pub(super) unit_graph: &'a Value,
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) package_planning: &'a NativePackageTargetPlanningSummary,
    pub(super) unit_planning: &'a NativeUnitGraphPlanningSummary,
    pub(super) options: &'a RustPlanOptions,
}

pub(super) struct NativeHostPlanningIndexes<'a> {
    pub(super) packages_by_manifest: BTreeMap<String, &'a NativePackagePlanningSummary>,
    pub(super) packages_by_id: BTreeMap<String, &'a NativePackagePlanningSummary>,
    pub(super) selected_dependency_artifacts: BTreeMap<String, BTreeSet<RustDependencyArtifact>>,
    pub(super) selected_native_dependency_artifacts: BTreeMap<String, BTreeSet<RustDependencyArtifact>>,
    pub(super) selected_host_units: BTreeMap<(String, String, String), Vec<SelectedHostUnit>>,
    pub(super) custom_build_metadata_producers: BTreeMap<String, Vec<String>>,
}

pub(super) fn native_host_planning_indexes<'a>(
    inputs: &'a NativeHostPlanningInputs<'a>,
    cargo_graph: &UnitDerivationGraphSummary,
) -> NativeHostPlanningIndexes<'a> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let packages_by_manifest = inputs
        .package_planning
        .packages
        .iter()
        .map(|package| (package.manifest_path.clone(), package))
        .collect::<BTreeMap<_, _>>();
    let packages_by_id = inputs
        .package_planning
        .packages
        .iter()
        .map(|package| (package.package_id.clone(), package))
        .collect::<BTreeMap<_, _>>();
    let selected_dependency_artifacts = selected_dependency_artifacts_by_package(&cargo_graph.derivations);
    let selected_native_dependency_artifacts =
        selected_native_dependency_artifacts_by_package(&inputs.unit_planning.units);
    let selected_host_units = if inputs.options.no_cargo_oracle {
        native_selected_host_units_by_key(&inputs.package_planning.packages)
    } else {
        selected_host_units_by_key(inputs.unit_graph)
    };
    let custom_build_metadata_producers =
        custom_build_metadata_producers_by_package(&inputs.package_planning.packages, &selected_host_units);
    NativeHostPlanningIndexes {
        packages_by_manifest,
        packages_by_id,
        selected_dependency_artifacts,
        selected_native_dependency_artifacts,
        selected_host_units,
        custom_build_metadata_producers,
    }
}

pub(super) fn native_host_artifacts_by_package(
    inputs: &NativeHostPlanningInputs<'_>,
    indexes: &NativeHostPlanningIndexes<'_>,
) -> BTreeMap<String, Vec<RustHostArtifact>> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let mut artifacts_by_package: BTreeMap<String, Vec<RustHostArtifact>> = BTreeMap::new();
    for package in &inputs.package_planning.packages {
        let package_host_artifacts = package
            .targets
            .iter()
            .filter(|target| is_host_target_kind(&target.kind))
            .flat_map(|target| {
                indexes
                    .selected_host_units
                    .get(&host_unit_key(UnitTargetIdentityInputs {
                        package_id: &package.package_id,
                        target_name: &target.name,
                        target_kind: &target.kind,
                    }))
                    .into_iter()
                    .flatten()
                    .map(move |selected| RustHostArtifact {
                        package_id: package.package_id.clone(),
                        target_name: target.name.clone(),
                        target_kind: target.kind.clone(),
                        producer_unit_id: Some(selected.unit_id.clone()),
                        artifact: format!(
                            "host-artifact:{}:{}:{}",
                            selected.unit_index, target.kind, target.crate_name
                        ),
                        metadata_digest_blake3: (target.kind == "custom-build").then(|| {
                            build_script_metadata_summary(BuildScriptMetadataKeyInputs {
                                package_id: &package.package_id,
                                target_name: &target.name,
                            })
                            .digest_blake3
                        }),
                    })
            })
            .collect::<Vec<_>>();
        artifacts_by_package.entry(package.package_id.clone()).or_default().extend(package_host_artifacts);
    }
    for artifacts in artifacts_by_package.values_mut() {
        artifacts.sort();
        artifacts.dedup();
    }
    artifacts_by_package
}

pub(super) struct NativeHostUnitInputs<'a> {
    pub(super) planning: &'a NativeHostPlanningInputs<'a>,
    pub(super) indexes: &'a NativeHostPlanningIndexes<'a>,
    pub(super) artifacts_by_package: &'a BTreeMap<String, Vec<RustHostArtifact>>,
    pub(super) package: &'a NativePackagePlanningSummary,
    pub(super) target: &'a NativeTargetPlanningSummary,
    pub(super) selected: &'a SelectedHostUnit,
    pub(super) artifact: RustHostArtifact,
    pub(super) source_digest: SourceDigest,
    pub(super) blockers: &'a mut Vec<NativeHostUnitGraphPlanningBlocker>,
}

pub(super) struct NativeHostUnitDependencies {
    pub(super) dependency_artifacts: Vec<RustDependencyArtifact>,
    pub(super) consumed_host_artifacts: Vec<RustHostArtifact>,
    pub(super) metadata_dependencies: Vec<BuildScriptMetadataDependency>,
}

pub(super) fn native_host_unit_dependencies(inputs: &mut NativeHostUnitInputs<'_>) -> NativeHostUnitDependencies {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    debug_assert!(is_host_target_kind(&inputs.target.kind));
    debug_assert!(!inputs.selected.unit_id.is_empty());
    let dependency_artifacts = native_host_unit_dependency_artifacts(NativeHostUnitDependencyInputs {
        package: inputs.package,
        target_kind: &inputs.target.kind,
        selected_artifacts: inputs.indexes.selected_dependency_artifacts.get(&inputs.package.package_id),
        packages_by_id: &inputs.indexes.packages_by_id,
        packages: &inputs.planning.package_planning.packages,
        source_closure: inputs.planning.source_closure,
        blockers: inputs.blockers,
    });
    let package_host_artifacts =
        inputs.artifacts_by_package.get(&inputs.package.package_id).cloned().unwrap_or_default();
    let mut consumed_host_artifacts =
        selected_host_consumed_artifacts(inputs.planning.unit_graph, inputs.selected, &package_host_artifacts);
    let mut fallback_consumed_host_artifacts = fallback_host_consumed_host_artifacts(
        &inputs.target.kind,
        inputs.package,
        &inputs.indexes.packages_by_manifest,
        inputs.artifacts_by_package,
        inputs.blockers,
    );
    let has_selected_custom_build = consumed_host_artifacts
        .iter()
        .any(|artifact| artifact.package_id == inputs.package.package_id && artifact.target_kind == "custom-build");
    if has_selected_custom_build {
        fallback_consumed_host_artifacts.retain(|artifact| {
            artifact.package_id != inputs.package.package_id || artifact.target_kind != "custom-build"
        });
    }
    consumed_host_artifacts.extend(fallback_consumed_host_artifacts);
    consumed_host_artifacts.sort();
    consumed_host_artifacts.dedup();
    let metadata_dependencies = native_host_metadata_dependencies(NativeHostMetadataDependencyInputs {
        package: inputs.package,
        target_kind: &inputs.target.kind,
        selected_artifacts: inputs.indexes.selected_native_dependency_artifacts.get(&inputs.package.package_id),
        packages_by_id: &inputs.indexes.packages_by_id,
        custom_build_metadata_producers: &inputs.indexes.custom_build_metadata_producers,
        blockers: inputs.blockers,
    });
    NativeHostUnitDependencies {
        dependency_artifacts,
        consumed_host_artifacts,
        metadata_dependencies,
    }
}

pub(super) fn native_host_unit(mut inputs: NativeHostUnitInputs<'_>) -> NativeHostUnitSummary {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let dependencies = native_host_unit_dependencies(&mut inputs);
    let generated_metadata = (inputs.target.kind == "custom-build").then(|| {
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id: &inputs.package.package_id,
            target_name: &inputs.target.name,
        })
    });
    NativeHostUnitSummary {
        unit_id: inputs.selected.unit_id.clone(),
        package_id: inputs.package.package_id.clone(),
        package_name: inputs.package.name.clone(),
        package_links: inputs.package.links.clone(),
        package_root: package_root_from_manifest_path(&inputs.package.manifest_path),
        cargo_package_env: inputs.package.cargo_package_env.clone(),
        target_name: inputs.target.name.clone(),
        target_kind: inputs.target.kind.clone(),
        crate_name: inputs.target.crate_name.clone(),
        source_path: inputs.target.source_path.clone(),
        edition: inputs.target.edition.clone(),
        selected_features: inputs.package.selected_features.clone(),
        crate_types: normalized_crate_types(std::slice::from_ref(&inputs.target.kind), &inputs.target.kind),
        mode: "build".to_string(),
        profile: inputs.planning.options.profile.clone(),
        source_digest: inputs.source_digest,
        artifact: inputs.artifact,
        dependency_artifacts: dependencies.dependency_artifacts,
        consumed_host_artifacts: dependencies.consumed_host_artifacts,
        metadata_dependencies: dependencies.metadata_dependencies,
        generated_metadata,
    }
}

pub(super) fn collect_native_host_units(
    inputs: &NativeHostPlanningInputs<'_>,
    indexes: &NativeHostPlanningIndexes<'_>,
    artifacts_by_package: &BTreeMap<String, Vec<RustHostArtifact>>,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) -> Vec<NativeHostUnitSummary> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let mut host_units = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for package in &inputs.package_planning.packages {
        let Some(source) = inputs.source_closure.sources.iter().find(|source| source.package_id == package.package_id)
        else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-source-input",
                message: "native host package is absent from source closure",
            }));
            continue;
        };
        let source_digest = inputs
            .registry_sources
            .sources
            .iter()
            .find(|registry_source| registry_source.package_id == package.package_id)
            .map(|registry_source| registry_source.source_digest.clone())
            .unwrap_or_else(|| source.source_digest.clone());
        for target in package.targets.iter().filter(|target| is_host_target_kind(&target.kind)) {
            let host_key = host_unit_key(UnitTargetIdentityInputs {
                package_id: &package.package_id,
                target_name: &target.name,
                target_kind: &target.kind,
            });
            for selected in indexes.selected_host_units.get(&host_key).into_iter().flatten() {
                let artifact = RustHostArtifact {
                    package_id: package.package_id.clone(),
                    target_name: target.name.clone(),
                    target_kind: target.kind.clone(),
                    producer_unit_id: Some(selected.unit_id.clone()),
                    artifact: format!("host-artifact:{}:{}:{}", selected.unit_index, target.kind, target.crate_name),
                    metadata_digest_blake3: (target.kind == "custom-build").then(|| {
                        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
                            package_id: &package.package_id,
                            target_name: &target.name,
                        })
                        .digest_blake3
                    }),
                };
                host_units.push(native_host_unit(NativeHostUnitInputs {
                    planning: inputs,
                    indexes,
                    artifacts_by_package,
                    package,
                    target,
                    selected,
                    artifact,
                    source_digest: source_digest.clone(),
                    blockers,
                }));
            }
        }
    }
    dedupe_native_host_units_by_unit_id(host_units)
}

pub(super) fn collect_native_host_target_consumers(
    inputs: &NativeHostPlanningInputs<'_>,
    indexes: &NativeHostPlanningIndexes<'_>,
    artifacts_by_package: &BTreeMap<String, Vec<RustHostArtifact>>,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) -> Vec<NativeHostTargetConsumerSummary> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let all_host_artifacts = artifacts_by_package.values().flatten().cloned().collect::<Vec<_>>();
    let mut target_consumers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for unit in &inputs.unit_planning.units {
        let Some(package) =
            inputs.package_planning.packages.iter().find(|package| package.package_id == unit.package_id)
        else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: Some(unit.unit_id.clone()),
                package_id: Some(unit.package_id.clone()),
                class: "missing-native-package-fact",
                message: "native target consumer has no package fact",
            }));
            continue;
        };
        let mut consumed_host_artifacts =
            selected_target_consumed_host_artifacts(inputs.unit_graph, unit, &all_host_artifacts).unwrap_or_else(
                || {
                    fallback_target_consumed_host_artifacts(
                        unit,
                        package,
                        &indexes.packages_by_manifest,
                        artifacts_by_package,
                        blockers,
                    )
                },
            );
        consumed_host_artifacts.sort();
        consumed_host_artifacts.dedup();
        if consumed_host_artifacts.is_empty() {
            continue;
        }
        target_consumers.push(NativeHostTargetConsumerSummary {
            unit_id: unit.unit_id.clone(),
            package_id: unit.package_id.clone(),
            target_name: unit.target_name.clone(),
            target_kind: unit.target_kind.clone(),
            consumed_host_artifacts,
        });
    }
    target_consumers
}

pub(super) struct NativeHostPlanningResultInputs<'a> {
    pub(super) planning: &'a NativeHostPlanningInputs<'a>,
    pub(super) cargo_graph: &'a UnitDerivationGraphSummary,
    pub(super) cargo_host_oracle_digest: String,
    pub(super) host_units: Vec<NativeHostUnitSummary>,
    pub(super) target_consumers: Vec<NativeHostTargetConsumerSummary>,
    pub(super) blockers: Vec<NativeHostUnitGraphPlanningBlocker>,
}

pub(super) fn finalize_native_host_unit_graph_planning(
    mut inputs: NativeHostPlanningResultInputs<'_>,
) -> Result<NativeHostUnitGraphPlanningSummary, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.cargo_host_oracle_digest.is_empty());
    inputs.host_units.sort();
    inputs.host_units.dedup();
    inputs.target_consumers.sort();
    inputs.target_consumers.dedup();
    let has_registry_target_consumer = inputs.target_consumers.iter().any(|consumer| {
        consumer.package_id.starts_with("registry+")
            || consumer.consumed_host_artifacts.iter().any(|artifact| artifact.package_id.starts_with("registry+"))
    });
    let is_comparison_ready = [
        !inputs.planning.options.no_cargo_oracle,
        inputs.blockers.is_empty(),
        !inputs.host_units.iter().any(|unit| unit.package_id.starts_with("registry+")),
        !has_registry_target_consumer,
    ]
    .into_iter()
    .all(|is_ready| is_ready);
    if is_comparison_ready {
        compare_native_host_units_to_cargo(
            &inputs.host_units,
            &inputs.target_consumers,
            inputs.cargo_graph,
            inputs.planning.unit_graph,
            &mut inputs.blockers,
        );
    }
    inputs.blockers.sort();
    inputs.blockers.dedup();
    let comparison_status = if inputs.planning.options.no_cargo_oracle && inputs.blockers.is_empty() {
        "cargo-free:no-oracle".to_string()
    } else if inputs.blockers.is_empty() {
        "matched".to_string()
    } else {
        "blocked".to_string()
    };
    let native_host_graph_digest =
        native_host_graph_digest(&inputs.host_units, &inputs.target_consumers, &inputs.blockers)?;
    let oracle_comparison_digest = native_host_oracle_comparison_digest(
        &inputs.host_units,
        &inputs.target_consumers,
        inputs.cargo_graph,
        inputs.planning.unit_graph,
        &inputs.blockers,
    )?;
    Ok(NativeHostUnitGraphPlanningSummary {
        ready: inputs.blockers.is_empty(),
        comparison_status,
        cargo_host_oracle_digest: inputs.cargo_host_oracle_digest,
        native_host_graph_digest,
        oracle_comparison_digest,
        host_units: inputs.host_units,
        target_consumers: inputs.target_consumers,
        blockers: inputs.blockers,
        non_claims: vec![
            "bounded-custom-build-and-proc-macro-build-mode-path-fragment-only".to_string(),
            "cargo-unit-graph-retained-as-host-oracle".to_string(),
            "not-full-host-scheduling-or-execution".to_string(),
        ],
    })
}

pub(super) fn summarize_native_host_unit_graph_planning_from_inputs(
    inputs: NativeHostPlanningInputs<'_>,
) -> Result<(NativeHostUnitGraphPlanningSummary, UnitDerivationGraphSummary), RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let cargo_graph = if inputs.options.no_cargo_oracle {
        empty_unit_derivation_graph()?
    } else {
        summarize_cargo_unit_derivation_graph(inputs.unit_graph, inputs.source_closure, inputs.options)?
    };
    let cargo_host_oracle_digest = if inputs.options.no_cargo_oracle {
        "cargo-free:no-cargo-host-oracle".to_string()
    } else {
        cargo_host_oracle_digest(&cargo_graph, inputs.unit_graph)?
    };
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if !inputs.package_planning.ready {
        blockers.push(native_host_blocker(NativeHostBlockerInputs {
            unit_id: None,
            package_id: None,
            class: "native-package-target-planning-blocked",
            message: "native host-unit graph planning requires ready native package/target facts",
        }));
    }
    if !inputs.unit_planning.ready {
        blockers.push(native_host_blocker(NativeHostBlockerInputs {
            unit_id: None,
            package_id: None,
            class: "native-unit-graph-planning-blocked",
            message: "native host-unit graph planning requires ready native target unit facts",
        }));
    }
    let indexes = native_host_planning_indexes(&inputs, &cargo_graph);
    let artifacts_by_package = native_host_artifacts_by_package(&inputs, &indexes);
    let host_units = collect_native_host_units(&inputs, &indexes, &artifacts_by_package, &mut blockers);
    let target_consumers =
        collect_native_host_target_consumers(&inputs, &indexes, &artifacts_by_package, &mut blockers);
    let host_graph = finalize_native_host_unit_graph_planning(NativeHostPlanningResultInputs {
        planning: &inputs,
        cargo_graph: &cargo_graph,
        cargo_host_oracle_digest,
        host_units,
        target_consumers,
        blockers,
    })?;
    Ok((host_graph, cargo_graph))
}

#[cfg(test)]
pub(super) fn summarize_native_host_unit_graph_planning(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    registry_sources: &NativeRegistrySourcePlanningSummary,
    package_planning: &NativePackageTargetPlanningSummary,
    unit_planning: &NativeUnitGraphPlanningSummary,
    options: &RustPlanOptions,
) -> Result<NativeHostUnitGraphPlanningSummary, RunError> {
    summarize_native_host_unit_graph_planning_from_inputs(NativeHostPlanningInputs {
        unit_graph,
        source_closure,
        registry_sources,
        package_planning,
        unit_planning,
        options,
    })
    .map(|(host_graph, _)| host_graph)
}

pub(super) fn selected_target_consumed_host_artifacts(
    unit_graph: &Value,
    target_unit: &NativeRustUnitSummary,
    host_artifacts: &[RustHostArtifact],
) -> Option<Vec<RustHostArtifact>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let units = unit_graph.get("units").and_then(Value::as_array)?;
    for (index, unit) in units.iter().enumerate() {
        let is_exact_unit_match =
            rust_unit_id_from_unit_value(index, unit).as_deref() == Some(target_unit.unit_id.as_str());
        let is_native_unit_match = unit_graph_target_matches_native_unit(unit, target_unit);
        if !is_exact_unit_match && !is_native_unit_match {
            continue;
        }
        let mut consumed = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
        if let Some(deps) = unit_dependency_array(unit) {
            for dep in deps {
                consumed.extend(matching_host_artifacts_for_dependency(dep, units, host_artifacts));
            }
        }
        consumed.sort();
        consumed.dedup();
        return Some(consumed);
    }
    None
}

pub(super) fn unit_graph_target_matches_native_unit(unit: &Value, target_unit: &NativeRustUnitSummary) -> bool {
    if unit.get("pkg_id").and_then(Value::as_str) != Some(target_unit.package_id.as_str()) {
        return false;
    }
    let Some(target) = unit.get("target") else {
        return false;
    };
    if target.get("name").and_then(Value::as_str) != Some(target_unit.target_name.as_str()) {
        return false;
    }
    let kinds = target_string_array(target, "kind");
    let crate_types = target_string_array(target, "crate_types");
    classify_supported_cargo_target_kind(&kinds, &crate_types) == Some(target_unit.target_kind.as_str())
}

pub(super) fn fallback_target_consumed_host_artifacts(
    unit: &NativeRustUnitSummary,
    package: &NativePackagePlanningSummary,
    packages_by_manifest: &BTreeMap<String, &NativePackagePlanningSummary>,
    artifacts_by_package: &BTreeMap<String, Vec<RustHostArtifact>>,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) -> Vec<RustHostArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut consumed_host_artifacts = artifacts_by_package.get(&package.package_id).cloned().unwrap_or_default();
    for dependency in &package.path_dependencies {
        let Some(dependency_package) = packages_by_manifest
            .iter()
            .find(|(manifest_path, _)| {
                manifest_path_strings_same(ManifestPathComparisonInputs {
                    left: manifest_path,
                    right: &dependency.manifest_path,
                })
            })
            .map(|(_, package)| *package)
        else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: Some(unit.unit_id.clone()),
                package_id: Some(unit.package_id.clone()),
                class: "unresolved-host-consumer-edge",
                message: &format!("target dependency `{}` has no native package fact", dependency.name),
            }));
            continue;
        };
        consumed_host_artifacts.extend(
            artifacts_by_package
                .get(&dependency_package.package_id)
                .into_iter()
                .flatten()
                .filter(|artifact| artifact.target_kind == "proc-macro")
                .cloned(),
        );
    }
    consumed_host_artifacts
}

pub(super) fn dedupe_native_host_units_by_unit_id(
    host_units: Vec<NativeHostUnitSummary>,
) -> Vec<NativeHostUnitSummary> {
    let entry_bound = host_units.len();
    let mut by_unit_id = BTreeMap::<String, NativeHostUnitSummary>::new();
    for host_unit in host_units {
        match by_unit_id.get(&host_unit.unit_id) {
            Some(existing) if native_host_unit_source_is_preferred(existing, &host_unit) => {}
            _ => {
                insert_btree_entry_with_bound(&mut by_unit_id, host_unit.unit_id.clone(), host_unit, entry_bound);
            }
        }
    }
    by_unit_id.into_values().collect()
}

pub(super) fn native_host_unit_source_is_preferred(
    existing: &NativeHostUnitSummary,
    candidate: &NativeHostUnitSummary,
) -> bool {
    let is_existing_absolute = Path::new(&existing.source_path).is_absolute();
    let is_candidate_absolute = Path::new(&candidate.source_path).is_absolute();
    if is_existing_absolute != is_candidate_absolute {
        return is_existing_absolute;
    }
    existing <= candidate
}

pub(super) struct NativeHostMetadataDependencyInputs<'a> {
    pub(super) package: &'a NativePackagePlanningSummary,
    pub(super) target_kind: &'a str,
    pub(super) selected_artifacts: Option<&'a BTreeSet<RustDependencyArtifact>>,
    pub(super) packages_by_id: &'a BTreeMap<String, &'a NativePackagePlanningSummary>,
    pub(super) custom_build_metadata_producers: &'a BTreeMap<String, Vec<String>>,
    pub(super) blockers: &'a mut Vec<NativeHostUnitGraphPlanningBlocker>,
}

pub(super) fn native_host_metadata_dependencies(
    inputs: NativeHostMetadataDependencyInputs<'_>,
) -> Vec<BuildScriptMetadataDependency> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeHostMetadataDependencyInputs {
        package,
        target_kind,
        selected_artifacts,
        packages_by_id,
        custom_build_metadata_producers: custom_build_metadata_producers_by_package,
        blockers,
    } = inputs;
    if target_kind != "custom-build" {
        return Vec::new();
    }
    let Some(selected_artifacts) = selected_artifacts else {
        return Vec::new();
    };
    let mut dependencies = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for artifact in selected_artifacts {
        if artifact.package_id == package.package_id {
            continue;
        }
        let Some(dependency_package) = packages_by_id.get(&artifact.package_id).copied() else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-native-linked-metadata-dependency-fact",
                message: &format!(
                    "selected linked dependency package {} has no native package fact",
                    artifact.package_id
                ),
            }));
            continue;
        };
        if let Some(links) = &dependency_package.links {
            let producer_unit_id =
                match custom_build_metadata_producers_by_package.get(&dependency_package.package_id).map(Vec::as_slice)
                {
                    Some([producer_unit_id]) => Some(producer_unit_id.clone()),
                    Some([]) | None => None,
                    Some(candidates) => {
                        blockers.push(native_host_blocker(NativeHostBlockerInputs {
                            unit_id: None,
                            package_id: Some(package.package_id.clone()),
                            class: "ambiguous-build-script-metadata-producer",
                            message: &format!(
                                "selected linked dependency package {} has {} custom-build metadata producers",
                                dependency_package.package_id,
                                candidates.len()
                            ),
                        }));
                        None
                    }
                };
            dependencies.push(BuildScriptMetadataDependency {
                package_id: dependency_package.package_id.clone(),
                links: links.clone(),
                producer_unit_id,
            });
        }
    }
    dependencies.sort();
    dependencies.dedup();
    dependencies
}

pub(super) fn custom_build_metadata_producers_by_package(
    packages: &[NativePackagePlanningSummary],
    selected_host_units_by_key: &BTreeMap<(String, String, String), Vec<SelectedHostUnit>>,
) -> BTreeMap<String, Vec<String>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut producers = BTreeMap::<String, Vec<String>>::new();
    for package in packages {
        for target in &package.targets {
            if target.kind != "custom-build" {
                continue;
            }
            let key = host_unit_key(UnitTargetIdentityInputs {
                package_id: &package.package_id,
                target_name: &target.name,
                target_kind: &target.kind,
            });
            let selected_units = selected_host_units_by_key.get(&key).into_iter().flatten();
            producers
                .entry(package.package_id.clone())
                .or_default()
                .extend(selected_units.map(|selected| selected.unit_id.clone()));
        }
    }
    for unit_ids in producers.values_mut() {
        unit_ids.sort();
        unit_ids.dedup();
    }
    producers
}

pub(super) fn selected_host_consumed_artifacts(
    unit_graph: &Value,
    selected: &SelectedHostUnit,
    artifacts: &[RustHostArtifact],
) -> Vec<RustHostArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if selected.key.2 == "custom-build" {
        return Vec::new();
    }
    let Some(units) = unit_graph.get("units").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(unit) = units.get(selected.unit_index) else {
        return Vec::new();
    };
    let mut consumed = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if let Some(deps) = unit_dependency_array(unit) {
        for dep in deps {
            consumed.extend(matching_host_artifacts_for_dependency(dep, units, artifacts));
        }
    }
    consumed.sort();
    consumed.dedup();
    consumed
}

pub(super) fn fallback_host_consumed_host_artifacts(
    target_kind: &str,
    package: &NativePackagePlanningSummary,
    packages_by_manifest: &BTreeMap<String, &NativePackagePlanningSummary>,
    artifacts_by_package: &BTreeMap<String, Vec<RustHostArtifact>>,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) -> Vec<RustHostArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if target_kind != "proc-macro" {
        return Vec::new();
    }
    let mut consumed_host_artifacts = artifacts_by_package
        .get(&package.package_id)
        .into_iter()
        .flatten()
        .filter(|artifact| artifact.target_kind == "custom-build")
        .cloned()
        .collect::<Vec<_>>();
    for dependency in &package.path_dependencies {
        let Some(dependency_package) = packages_by_manifest
            .iter()
            .find(|(manifest_path, _)| {
                manifest_path_strings_same(ManifestPathComparisonInputs {
                    left: manifest_path,
                    right: &dependency.manifest_path,
                })
            })
            .map(|(_, package)| *package)
        else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "unresolved-host-proc-macro-consumer-edge",
                message: &format!("proc-macro dependency `{}` has no native package fact", dependency.name),
            }));
            continue;
        };
        consumed_host_artifacts.extend(
            artifacts_by_package
                .get(&dependency_package.package_id)
                .into_iter()
                .flatten()
                .filter(|artifact| artifact.target_kind == "proc-macro")
                .cloned(),
        );
    }
    consumed_host_artifacts
}

pub(super) fn matching_host_artifacts_for_dependency(
    dep: &Value,
    units: &[Value],
    artifacts: &[RustHostArtifact],
) -> Vec<RustHostArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = host_dependency_producer_unit_id(dep, units) {
        return artifacts
            .iter()
            .filter(|artifact| artifact.producer_unit_id.as_deref() == Some(producer_unit_id.as_str()))
            .cloned()
            .collect();
    }
    let Some(package_id) = dependency_package_id(dep, units) else {
        return Vec::new();
    };
    let dependency_name = dep
        .get("extern_crate_name")
        .and_then(Value::as_str)
        .or_else(|| dep.get("name").and_then(Value::as_str))
        .map(rust_crate_name)
        .unwrap_or_else(|| "unknown_dep".to_string());
    artifacts
        .iter()
        .filter(|artifact| artifact.package_id == package_id)
        .filter(|artifact| host_artifact_dependency_names(artifact).contains(&dependency_name))
        .cloned()
        .collect()
}

pub(super) fn host_dependency_producer_unit_id(dep: &Value, units: &[Value]) -> Option<String> {
    let index = usize::try_from(dep.get("index")?.as_u64()?).ok()?;
    let unit = units.get(index)?;
    let build_units = selected_host_build_units_by_key(units);
    let selected = selected_host_unit_from_unit_value_with_build_map(index, unit, &build_units)?;
    Some(selected.unit_id)
}

pub(super) fn is_build_script_dependency_artifact(artifact: &RustDependencyArtifact) -> bool {
    artifact.name == rust_crate_name(BUILD_SCRIPT_TARGET_NAME)
}

pub(super) struct NativeHostUnitDependencyInputs<'a> {
    pub(super) package: &'a NativePackagePlanningSummary,
    pub(super) target_kind: &'a str,
    pub(super) selected_artifacts: Option<&'a BTreeSet<RustDependencyArtifact>>,
    pub(super) packages_by_id: &'a BTreeMap<String, &'a NativePackagePlanningSummary>,
    pub(super) packages: &'a [NativePackagePlanningSummary],
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) blockers: &'a mut Vec<NativeHostUnitGraphPlanningBlocker>,
}

pub(super) fn native_host_unit_dependency_artifacts(
    inputs: NativeHostUnitDependencyInputs<'_>,
) -> Vec<RustDependencyArtifact> {
    let NativeHostUnitDependencyInputs {
        package,
        target_kind,
        selected_artifacts,
        packages_by_id,
        packages,
        source_closure,
        blockers,
    } = inputs;
    debug_assert!(is_host_target_kind(target_kind));
    match target_kind {
        "custom-build" => native_host_dependency_artifacts(NativeHostDependencyArtifactInputs {
            package,
            dependencies: &package.build_dependencies,
            packages_by_id,
            packages,
            blockers,
            unresolved_class: "unresolved-build-dependency-edge",
            missing_class: "missing-native-build-dependency-fact",
        }),
        "proc-macro" => {
            if selected_artifacts.is_some() {
                native_selected_host_dependency_artifacts(
                    package,
                    selected_artifacts,
                    packages_by_id,
                    source_closure,
                    blockers,
                )
            } else {
                native_host_dependency_artifacts(NativeHostDependencyArtifactInputs {
                    package,
                    dependencies: &package.path_dependencies,
                    packages_by_id,
                    packages,
                    blockers,
                    unresolved_class: "unresolved-proc-macro-dependency-edge",
                    missing_class: "missing-native-proc-macro-dependency-fact",
                })
            }
        }
        _ => Vec::new(),
    }
}

pub(super) fn native_selected_host_dependency_artifacts(
    package: &NativePackagePlanningSummary,
    selected_artifacts: Option<&BTreeSet<RustDependencyArtifact>>,
    packages_by_id: &BTreeMap<String, &NativePackagePlanningSummary>,
    source_closure: &SourceClosureSummary,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) -> Vec<RustDependencyArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut artifacts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let Some(selected_artifacts) = selected_artifacts else {
        return artifacts;
    };
    for artifact in selected_artifacts {
        if is_build_script_dependency_artifact(artifact) {
            continue;
        }
        if packages_by_id.get(&artifact.package_id).is_none() {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-native-proc-macro-dependency-fact",
                message: &format!(
                    "proc-macro host dependency package {} has no native package fact",
                    artifact.package_id
                ),
            }));
            artifacts.push(artifact.clone());
            continue;
        }
        if !source_closure.sources.iter().any(|source| source.package_id == artifact.package_id) {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: "missing-source-input",
                message: &format!(
                    "proc-macro host dependency package {} is absent from source closure",
                    artifact.package_id
                ),
            }));
        }
        let mut native_artifact = artifact.clone();
        native_artifact.producer_unit_id = None;
        artifacts.push(native_artifact);
    }
    artifacts.sort();
    artifacts.dedup();
    artifacts
}

pub(super) struct NativeHostDependencyArtifactInputs<'a> {
    pub(super) package: &'a NativePackagePlanningSummary,
    pub(super) dependencies: &'a [NativePathDependencySummary],
    pub(super) packages_by_id: &'a BTreeMap<String, &'a NativePackagePlanningSummary>,
    pub(super) packages: &'a [NativePackagePlanningSummary],
    pub(super) blockers: &'a mut Vec<NativeHostUnitGraphPlanningBlocker>,
    pub(super) unresolved_class: &'a str,
    pub(super) missing_class: &'a str,
}

pub(super) fn native_host_dependency_artifacts(
    inputs: NativeHostDependencyArtifactInputs<'_>,
) -> Vec<RustDependencyArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeHostDependencyArtifactInputs {
        package,
        dependencies,
        packages_by_id,
        packages,
        blockers,
        unresolved_class,
        missing_class,
    } = inputs;
    let mut artifacts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for dependency in dependencies {
        let Some(dependency_package) = packages.iter().find(|candidate| {
            manifest_path_strings_same(ManifestPathComparisonInputs {
                left: &candidate.manifest_path,
                right: &dependency.manifest_path,
            })
        }) else {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: unresolved_class,
                message: &format!("host dependency `{}` has no native package fact", dependency.name),
            }));
            continue;
        };
        if packages_by_id.get(&dependency_package.package_id).is_none() {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: None,
                package_id: Some(package.package_id.clone()),
                class: missing_class,
                message: &format!("host dependency `{}` cannot be resolved to a native package", dependency.name),
            }));
            continue;
        }
        let crate_name = native_dependency_extern_crate_name(dependency, dependency_package);
        artifacts.push(RustDependencyArtifact {
            package_id: dependency_package.package_id.clone(),
            name: crate_name.clone(),
            producer_unit_id: None,
            artifact: format!("artifact:{}:{}", dependency_package.package_id, crate_name),
        });
    }
    artifacts.sort();
    artifacts.dedup();
    artifacts
}

pub(super) fn compare_native_host_units_to_cargo(
    host_units: &[NativeHostUnitSummary],
    target_consumers: &[NativeHostTargetConsumerSummary],
    cargo_graph: &UnitDerivationGraphSummary,
    unit_graph: &Value,
    blockers: &mut Vec<NativeHostUnitGraphPlanningBlocker>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if !cargo_graph.blockers.is_empty() {
        for blocker in &cargo_graph.blockers {
            blockers.push(native_host_blocker(NativeHostBlockerInputs {
                unit_id: Some(blocker.unit_id.clone()),
                package_id: blocker.package_id.clone(),
                class: "cargo-oracle-host-graph-blocked",
                message: &blocker.message,
            }));
        }
    }
    let native_facts = comparable_native_host_facts(host_units, target_consumers);
    let cargo_facts = comparable_cargo_host_facts(cargo_graph, unit_graph);
    if native_facts != cargo_facts {
        blockers.push(native_host_blocker(NativeHostBlockerInputs {
            unit_id: None,
            package_id: None,
            class: "cargo-oracle-host-graph-mismatch",
            message: "native host-unit graph facts differ from Cargo oracle host-unit graph facts",
        }));
    }
}

pub(super) fn comparable_native_host_facts(
    host_units: &[NativeHostUnitSummary],
    target_consumers: &[NativeHostTargetConsumerSummary],
) -> Vec<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut facts = host_units
        .iter()
        .map(|unit| {
            format!(
                "host|{}|{}|{}|{}|{}",
                unit.package_id,
                rust_crate_name(&unit.target_name),
                unit.target_kind,
                unit.mode,
                unit.unit_id
            )
        })
        .collect::<Vec<_>>();
    facts.extend(target_consumers.iter().map(|consumer| {
        let consumed = consumer
            .consumed_host_artifacts
            .iter()
            .map(|artifact| {
                format!(
                    "{}:{}:{}:{}",
                    artifact.package_id,
                    rust_crate_name(&artifact.target_name),
                    artifact.target_kind,
                    artifact.producer_unit_id.clone().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "consumer|{}|{}|{}|{}",
            consumer.package_id,
            rust_crate_name(&consumer.target_name),
            consumer.target_kind,
            consumed
        )
    }));
    facts.sort();
    facts
}

pub(super) fn selected_cargo_host_artifacts_and_facts(unit_graph: &Value) -> (Vec<RustHostArtifact>, BTreeSet<String>) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let selected_host_units = selected_host_units_by_key(unit_graph);
    let host_artifacts = selected_host_units
        .values()
        .flatten()
        .map(|selected| RustHostArtifact {
            package_id: selected.key.0.clone(),
            target_name: selected.key.1.clone(),
            target_kind: selected.key.2.clone(),
            producer_unit_id: Some(selected.unit_id.clone()),
            artifact: String::new(),
            metadata_digest_blake3: None,
        })
        .collect::<Vec<_>>();
    let facts = selected_host_units
        .into_values()
        .flatten()
        .map(|selected| {
            format!(
                "host|{}|{}|{}|build|{}",
                selected.key.0,
                rust_crate_name(&selected.key.1),
                selected.key.2,
                selected.unit_id
            )
        })
        .collect::<BTreeSet<_>>();
    (host_artifacts, facts)
}

pub(super) fn comparable_cargo_host_facts(cargo_graph: &UnitDerivationGraphSummary, unit_graph: &Value) -> Vec<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let (host_artifacts, mut facts) = selected_cargo_host_artifacts_and_facts(unit_graph);
    if let Some(units) = unit_graph.get("units").and_then(Value::as_array) {
        facts.extend(units.iter().enumerate().filter_map(|(index, unit)| {
            let unit_id = rust_unit_id_from_unit_value(index, unit)?;
            let cargo_unit = cargo_graph.derivations.iter().find(|candidate| candidate.unit_id == unit_id)?;
            if cargo_unit.execution_kind != "target" {
                return None;
            }
            let mut consumed = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
            if let Some(deps) = unit_dependency_array(unit) {
                for dep in deps {
                    consumed.extend(matching_host_artifacts_for_dependency(dep, units, &host_artifacts));
                }
            }
            consumed.sort();
            consumed.dedup();
            if consumed.is_empty() {
                return None;
            }
            let consumed = consumed
                .iter()
                .map(|artifact| {
                    format!(
                        "{}:{}:{}:{}",
                        artifact.package_id,
                        rust_crate_name(&artifact.target_name),
                        artifact.target_kind,
                        artifact.producer_unit_id.clone().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            Some(format!(
                "consumer|{}|{}|{}|{}",
                cargo_unit.package_id,
                rust_crate_name(&cargo_unit.target_name),
                cargo_unit.target_kind,
                consumed
            ))
        }));
    }
    facts.into_iter().collect()
}

pub(super) fn cargo_host_oracle_digest(
    cargo_graph: &UnitDerivationGraphSummary,
    unit_graph: &Value,
) -> Result<String, RunError> {
    let canonical = serde_json::to_vec(&comparable_cargo_host_facts(cargo_graph, unit_graph))
        .map_err(|err| RunError::Internal(format!("canonicalizing Cargo host-unit oracle facts: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_host_graph_digest(
    host_units: &[NativeHostUnitSummary],
    target_consumers: &[NativeHostTargetConsumerSummary],
    blockers: &[NativeHostUnitGraphPlanningBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        host_units: &'a [NativeHostUnitSummary],
        target_consumers: &'a [NativeHostTargetConsumerSummary],
        blockers: &'a [NativeHostUnitGraphPlanningBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        host_units,
        target_consumers,
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native Rust host-unit graph: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_host_oracle_comparison_digest(
    host_units: &[NativeHostUnitSummary],
    target_consumers: &[NativeHostTargetConsumerSummary],
    cargo_graph: &UnitDerivationGraphSummary,
    unit_graph: &Value,
    blockers: &[NativeHostUnitGraphPlanningBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        native_facts: Vec<String>,
        cargo_facts: Vec<String>,
        blockers: &'a [NativeHostUnitGraphPlanningBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        native_facts: comparable_native_host_facts(host_units, target_consumers),
        cargo_facts: comparable_cargo_host_facts(cargo_graph, unit_graph),
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native host-unit graph oracle comparison: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct NativeHostBlockerInputs<'a> {
    pub(super) unit_id: Option<String>,
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn native_host_blocker(inputs: NativeHostBlockerInputs<'_>) -> NativeHostUnitGraphPlanningBlocker {
    NativeHostUnitGraphPlanningBlocker {
        unit_id: inputs.unit_id,
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
    }
}

// The Cargo/workspace adapter supplies the already selected derivations. Only
// producer unit IDs are topology edges; source and toolchain inputs are opaque
// identities, and the native rank preserves the accepted stable tie-break.
pub(super) fn existing_topology_unit_facts(
    graph: &UnitDerivationGraphSummary,
    topology: &CombinedUnitTopology,
) -> Result<Vec<mantle_rust_plan_core::ExistingUnitFacts>, RustUnitExecutionBlocker> {
    let mut units = Vec::with_capacity(topology.ordered_indices.len());
    for (rank, index) in topology.ordered_indices.iter().copied().enumerate() {
        let execution_order = u32::try_from(rank).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust unit topology exceeds the execution order bound".to_string(),
        })?;
        let unit = &graph.derivations[index];
        let mut dependency_unit_ids = topology
            .dependency_indices
            .get(&index)
            .into_iter()
            .flatten()
            .map(|producer_index| graph.derivations[*producer_index].unit_id.clone())
            .collect::<Vec<_>>();
        dependency_unit_ids.sort_unstable();
        units.push(existing_rust_unit_facts(unit, dependency_unit_ids, execution_order));
    }
    Ok(units)
}

fn existing_rust_unit_facts(
    unit: &RustUnitDerivationSummary,
    dependency_unit_ids: Vec<String>,
    execution_order: u32,
) -> mantle_rust_plan_core::ExistingUnitFacts {
    mantle_rust_plan_core::ExistingUnitFacts {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: unit.execution_kind.clone(),
        dependency_unit_ids,
        arguments: unit.derivation.args.clone(),
        environment: unit.derivation.env.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
        input_identities: unit.derivation.inputs.clone(),
        expected_outputs: unit.derivation.outputs.clone(),
        execution_order,
    }
}

fn unique_selected_producer_id<'a>(
    mut matches: impl Iterator<Item = &'a &'a RustUnitDerivationSummary>,
    class: &str,
    message: String,
) -> Result<Option<String>, RustUnitExecutionBlocker> {
    let Some(producer) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(RustUnitExecutionBlocker {
            class: class.to_string(),
            message,
        });
    }
    Ok(Some(producer.unit_id.clone()))
}

fn collect_selected_unit_producers(
    unit: &RustUnitDerivationSummary,
    selected: &[&RustUnitDerivationSummary],
    selected_ids: &BTreeSet<&str>,
) -> Result<Vec<String>, RustUnitExecutionBlocker> {
    let mut producers = BTreeSet::new();
    for dependency in &unit.dependency_artifacts {
        if let Some(id) = dependency.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
            producers.insert(id.clone());
        } else if dependency.producer_unit_id.is_none() {
            let found = unique_selected_producer_id(
                selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == dependency.package_id
                        && producer.target_kind == "lib"
                        && (producer.execution_kind == unit.execution_kind
                            || unit.execution_kind == HOST_EXECUTION_KIND
                                && producer.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND)
                }),
                "ambiguous-dependency-producer",
                format!("selected dependency package {} has multiple lib producers", dependency.package_id),
            )?;
            if let Some(id) = found {
                producers.insert(id);
            }
        }
    }
    for artifact in &unit.consumed_host_artifacts {
        if let Some(id) = artifact.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
            producers.insert(id.clone());
        } else if artifact.producer_unit_id.is_none() {
            let found = unique_selected_producer_id(
                selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == artifact.package_id
                        && producer.target_name == artifact.target_name
                        && producer.target_kind == artifact.target_kind
                }),
                "ambiguous-host-artifact-producer",
                format!("host artifact package {} has multiple selected producers", artifact.package_id),
            )?;
            if let Some(id) = found {
                producers.insert(id);
            }
        }
    }
    for dependency in &unit.metadata_dependencies {
        if let Some(id) = dependency.producer_unit_id.as_ref().filter(|id| selected_ids.contains(id.as_str())) {
            producers.insert(id.clone());
        } else if dependency.producer_unit_id.is_none() {
            let found = unique_selected_producer_id(
                selected.iter().filter(|producer| {
                    producer.unit_id != unit.unit_id
                        && producer.package_id == dependency.package_id
                        && producer.target_kind == "custom-build"
                }),
                "ambiguous-build-script-producer",
                format!("build-script metadata package {} has multiple selected producers", dependency.package_id),
            )?;
            if let Some(id) = found {
                producers.insert(id);
            }
        }
    }
    producers.remove(&unit.unit_id);
    Ok(producers.into_iter().collect())
}

// A specialised CLI surface first selects its actual producer/consumer units.
// Edges refer only to selected producer IDs; other artifacts remain external
// inputs whose bytes are observed during execution preparation.
pub(super) fn plan_selected_rust_unit_effects(
    selected: &[&RustUnitDerivationSummary],
) -> Result<Vec<mantle_rust_plan_core::ExistingUnitEffect>, RustUnitExecutionBlocker> {
    let selected_ids = selected.iter().map(|unit| unit.unit_id.as_str()).collect::<BTreeSet<_>>();
    let mut facts = Vec::with_capacity(selected.len());
    for (rank, unit) in selected.iter().copied().enumerate() {
        let execution_order = u32::try_from(rank).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust unit topology exceeds the execution order bound".to_string(),
        })?;
        let producers = collect_selected_unit_producers(unit, selected, &selected_ids)?;
        facts.push(existing_rust_unit_facts(unit, producers, execution_order));
    }
    let effects = mantle_rust_plan_app::plan_existing_unit_effects(facts).map_err(|blockers| {
        let blocker = &blockers[0];
        RustUnitExecutionBlocker {
            class: blocker.code.clone(),
            message: blocker.message.clone(),
        }
    })?;
    if effects.len() != selected.len()
        || effects.iter().zip(selected).any(|(effect, unit)| effect.unit_id.0 != unit.unit_id)
    {
        return Err(RustUnitExecutionBlocker {
            class: "selected-unit-order-mismatch".to_string(),
            message: "the selected execution order disagrees with the approved Rust unit effect order".to_string(),
        });
    }
    Ok(effects)
}

pub(super) fn topologically_order_units(
    roots: &[usize],
    edges: &BTreeMap<usize, Vec<usize>>,
    graph: &UnitDerivationGraphSummary,
) -> Result<Vec<usize>, RustUnitExecutionBlocker> {
    debug_assert!(roots.iter().all(|index| *index < graph.derivations.len()));
    debug_assert!(edges.keys().all(|index| *index < graph.derivations.len()));
    let mut participants = BTreeSet::new();
    participants.extend(roots.iter().copied());
    for (index, dependencies) in edges {
        participants.insert(*index);
        participants.extend(dependencies.iter().copied());
    }
    let mut indices_by_id = BTreeMap::new();
    let mut units = Vec::with_capacity(participants.len());
    for index in participants {
        let unit = &graph.derivations[index];
        let execution_rank = u32::try_from(index).map_err(|_| RustUnitExecutionBlocker {
            class: "unit-limit".to_string(),
            message: "selected Rust topology exceeds the execution rank bound".to_string(),
        })?;
        insert_btree_entry_with_bound(&mut indices_by_id, unit.unit_id.clone(), index, graph.derivations.len());
        units.push(mantle_rust_plan_core::ExistingTopologyUnit {
            unit_id: unit.unit_id.clone(),
            dependencies: edges
                .get(&index)
                .into_iter()
                .flatten()
                .map(|dependency| graph.derivations[*dependency].unit_id.clone())
                .collect(),
            execution_rank,
        });
    }
    let roots = roots.iter().map(|index| graph.derivations[*index].unit_id.clone()).collect::<Vec<_>>();
    let ordered = mantle_rust_plan_core::order_existing_unit_topology(&roots, &units).map_err(|blocker| {
        RustUnitExecutionBlocker {
            class: blocker.code,
            message: blocker.message,
        }
    })?;
    Ok(ordered.into_iter().map(|unit_id| indices_by_id[&unit_id]).collect())
}
