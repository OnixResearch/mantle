#![forbid(unsafe_code)]

//! Native workspace/package/target manifest discovery, dependency feature resolution, semver/git
//! source matching, and target-cfg evaluation.

use super::*;

pub(super) struct NativePackagePlanningInputs<'a> {
    pub(super) root: &'a Path,
    pub(super) options: &'a RustPlanOptions,
    pub(super) unit_graph: &'a Value,
    pub(super) cargo_packages: &'a [CargoPackage],
    pub(super) workspace_members: &'a [String],
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
}

pub(super) fn native_package_manifest_paths(
    inputs: &NativePackagePlanningInputs<'_>,
    selected_package_ids: &BTreeSet<String>,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) -> Vec<PathBuf> {
    const { assert!(NATIVE_PACKAGE_MANIFEST_REACHABILITY_MAX_STEPS > 0) };
    debug_assert!(!inputs.root.as_os_str().is_empty());
    let mut manifest_paths = native_workspace_manifest_paths(inputs.root, blockers);
    manifest_paths.extend(
        inputs
            .source_closure
            .sources
            .iter()
            .filter(|source| source.kind == SourceKind::Path)
            .map(|source| PathBuf::from(&source.manifest_path)),
    );
    if inputs.registry_sources.ready {
        manifest_paths.extend(
            inputs
                .registry_sources
                .sources
                .iter()
                .filter(|source| !selected_package_ids.is_empty() && selected_package_ids.contains(&source.package_id))
                .map(|source| PathBuf::from(&source.manifest_path)),
        );
    }
    if inputs.git_sources.ready {
        manifest_paths.extend(
            inputs
                .git_sources
                .sources
                .iter()
                .filter(|source| !selected_package_ids.is_empty() && selected_package_ids.contains(&source.package_id))
                .map(|source| PathBuf::from(&source.manifest_path)),
        );
    }
    manifest_paths.sort();
    manifest_paths.dedup();
    manifest_paths
}

pub(super) struct NativePackagePlanningResultInputs<'a> {
    pub(super) options: &'a RustPlanOptions,
    pub(super) cargo_packages: &'a [CargoPackage],
    pub(super) cargo_workspace_packages: Vec<&'a CargoPackage>,
    pub(super) cargo_oracle_identity: String,
    pub(super) native_packages: Vec<NativePackagePlanningSummary>,
    pub(super) blockers: Vec<NativePackagePlanningBlocker>,
}

pub(super) fn finalize_native_package_target_planning(
    mut inputs: NativePackagePlanningResultInputs<'_>,
) -> Result<NativePackageTargetPlanningSummary, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.cargo_oracle_identity.is_empty());
    inputs.native_packages.sort_by(|left, right| left.manifest_path.cmp(&right.manifest_path));
    if !inputs.options.no_cargo_oracle {
        compare_native_packages_to_cargo(
            &inputs.native_packages,
            inputs.cargo_packages,
            &inputs.cargo_workspace_packages,
            &mut inputs.blockers,
        );
    }
    inputs.blockers.sort();
    inputs.blockers.dedup();
    let comparison_status = if inputs.options.no_cargo_oracle && inputs.blockers.is_empty() {
        "cargo-free:no-oracle".to_string()
    } else if inputs.blockers.is_empty() {
        "matched".to_string()
    } else {
        "blocked".to_string()
    };
    let digest_blake3 = native_package_target_digest(&inputs.native_packages, &inputs.blockers, &comparison_status)?;
    let root_manifest = normalize_path_string(&inputs.options.root.join("Cargo.toml"));
    let dependency_manifests = inputs
        .native_packages
        .iter()
        .filter(|package| package.manifest_path != root_manifest)
        .map(|package| {
            fs::read_to_string(&package.manifest_path)
                .map_err(|error| RunError::Internal(format!("reading {}: {error}", package.manifest_path)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let dependency_manifest_refs = dependency_manifests.iter().map(String::as_str).collect::<Vec<_>>();
    let mut non_claims = vec![
        "bounded-lib-bin-path-fragment-only".to_string(),
        "not-full-cargo-feature-resolution".to_string(),
        "not-full-cargo-compatibility".to_string(),
        "not-cargo-free-build-scheduling".to_string(),
    ];
    non_claims.extend(dependency_profile_non_claims(&dependency_manifest_refs));
    Ok(NativePackageTargetPlanningSummary {
        ready: inputs.blockers.is_empty(),
        comparison_status,
        cargo_oracle_identity: inputs.cargo_oracle_identity,
        digest_blake3,
        packages: inputs.native_packages,
        blockers: inputs.blockers,
        non_claims,
    })
}

pub(super) fn cargo_workspace_packages_for_native<'a>(
    cargo_packages: &'a [CargoPackage],
    workspace_members: &[String],
    native_packages: &[NativePackagePlanningSummary],
) -> Vec<&'a CargoPackage> {
    let workspace_member_set = workspace_members.iter().map(String::as_str).collect::<BTreeSet<_>>();
    cargo_packages
        .iter()
        .filter(|package| {
            workspace_member_set.contains(package.id.as_str())
                || native_packages.iter().any(|native_package| {
                    manifest_paths_same(&package.manifest_path, Path::new(&native_package.manifest_path))
                })
        })
        .collect()
}

pub(super) fn summarize_native_package_target_planning_from_inputs(
    inputs: NativePackagePlanningInputs<'_>,
) -> Result<NativePackageTargetPlanningSummary, RunError> {
    const { assert!(NATIVE_PACKAGE_MANIFEST_REACHABILITY_MAX_STEPS > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let options = inputs.options;
    let cargo_packages = inputs.cargo_packages;
    let workspace_members = inputs.workspace_members;
    let native_registry_source_planning = inputs.registry_sources;
    let native_git_source_planning = inputs.git_sources;
    let cargo_oracle_identity = if options.no_cargo_oracle {
        "cargo-free:no-cargo-package-target-oracle".to_string()
    } else {
        cargo_package_target_oracle_digest(cargo_packages, workspace_members)?
    };
    let mut selected_features_by_package = selected_features_by_package_from_unit_graph(inputs.unit_graph);
    let selected_package_ids = selected_package_ids_from_unit_graph(inputs.unit_graph);
    let workspace_member_set = workspace_members.iter().cloned().collect::<BTreeSet<_>>();
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let manifest_paths = native_package_manifest_paths(&inputs, &selected_package_ids, &mut blockers);
    let mut native_packages = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut visited_manifest_paths = BTreeSet::new();
    let mut queued_manifest_paths = VecDeque::from(manifest_paths);
    while let Some(manifest_path) = queued_manifest_paths.pop_front() {
        if visited_manifest_paths.len() >= NATIVE_PACKAGE_MANIFEST_REACHABILITY_MAX_STEPS {
            blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: None,
                class: "native-package-manifest-reachability-limit",
                message: "native package planning exceeded bounded manifest reachability limit",
            }));
            break;
        }
        let normalized_manifest_path = normalize_path_string(&manifest_path);
        if !visited_manifest_paths.insert(normalized_manifest_path.clone()) {
            continue;
        }
        match native_package_from_manifest(NativePackageManifestInputs {
            workspace_root: inputs.root,
            manifest_path: &manifest_path,
            options,
            source_closure: inputs.source_closure,
            registry_sources: native_registry_source_planning,
            git_sources: native_git_source_planning,
            selected_features_by_package: &selected_features_by_package,
            workspace_members: &workspace_member_set,
        }) {
            Ok(package) => {
                let mut context = DependencyFeatureQueueContext {
                    root: inputs.root,
                    source_closure: inputs.source_closure,
                    registry_sources: native_registry_source_planning,
                    git_sources: native_git_source_planning,
                    workspace_members: &workspace_member_set,
                    queued_manifest_paths: &mut queued_manifest_paths,
                    visited_manifest_paths: &mut visited_manifest_paths,
                    selected_features_by_package: &mut selected_features_by_package,
                };
                queue_native_dependency_manifest_paths(&package, &mut context, &mut blockers);
                upsert_native_package(&mut native_packages, package);
            }
            Err(blocker) => blockers.push(blocker),
        }
    }
    let cargo_workspace_packages =
        cargo_workspace_packages_for_native(cargo_packages, workspace_members, &native_packages);
    finalize_native_package_target_planning(NativePackagePlanningResultInputs {
        options,
        cargo_packages,
        cargo_workspace_packages,
        cargo_oracle_identity,
        native_packages,
        blockers,
    })
}

#[cfg(test)]
pub(super) fn summarize_native_package_target_planning(
    root: &Path,
    options: &RustPlanOptions,
    unit_graph: &Value,
    cargo_packages: &[CargoPackage],
    workspace_members: &[String],
    source_closure: &SourceClosureSummary,
    registry_sources: &NativeRegistrySourcePlanningSummary,
    git_sources: &NativeGitSourcePlanningSummary,
) -> Result<NativePackageTargetPlanningSummary, RunError> {
    summarize_native_package_target_planning_from_inputs(NativePackagePlanningInputs {
        root,
        options,
        unit_graph,
        cargo_packages,
        workspace_members,
        source_closure,
        registry_sources,
        git_sources,
    })
}

pub(super) struct DependencyFeatureQueueContext<'a> {
    pub(super) root: &'a Path,
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
    pub(super) workspace_members: &'a BTreeSet<String>,
    pub(super) queued_manifest_paths: &'a mut VecDeque<PathBuf>,
    pub(super) visited_manifest_paths: &'a mut BTreeSet<String>,
    pub(super) selected_features_by_package: &'a mut BTreeMap<String, Vec<String>>,
}

pub(super) fn queue_native_dependency_manifest_paths(
    package: &NativePackagePlanningSummary,
    context: &mut DependencyFeatureQueueContext<'_>,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let manifest = match read_native_manifest(Path::new(&package.manifest_path)) {
        Ok(manifest) => manifest,
        Err(message) => {
            blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(package.package_id.clone()),
                class: "unreadable-dependency-feature-manifest",
                message: &message,
            }));
            return;
        }
    };
    let has_bounded_dev_test =
        package_uses_bounded_dev_dependencies(&package.package_id, context.workspace_members, &manifest.test);
    let mut dependencies =
        package.path_dependencies.iter().chain(package.build_dependencies.iter()).collect::<Vec<_>>();
    if has_bounded_dev_test {
        dependencies.extend(package.dev_dependencies.iter());
    }
    for dependency in &dependencies {
        context.queued_manifest_paths.push_back(PathBuf::from(&dependency.manifest_path));
    }
    queue_dependency_feature_requests(&package.package_id, &manifest.dependencies, &dependencies, context, blockers);
    queue_dependency_feature_requests(
        &package.package_id,
        &manifest.build_dependencies,
        &dependencies,
        context,
        blockers,
    );
    if has_bounded_dev_test {
        queue_dependency_feature_requests(
            &package.package_id,
            &manifest.dev_dependencies,
            &dependencies,
            context,
            blockers,
        );
    }
    queue_target_cfg_dependency_feature_requests(package, &manifest.target, &dependencies, context, blockers);
    queue_parent_feature_dependency_requests(package, &manifest.features, &dependencies, context, blockers);
}

pub(super) fn package_uses_bounded_dev_dependencies(
    package_id: &str,
    workspace_members: &BTreeSet<String>,
    tests: &[NativeManifestTest],
) -> bool {
    debug_assert!(!package_id.is_empty());
    debug_assert!(workspace_members.len() <= MAX_SOURCE_TREE_ENTRIES);
    workspace_members.contains(package_id) && tests.iter().any(|test| !test.harness)
}

pub(super) fn queue_target_cfg_dependency_feature_requests(
    package: &NativePackagePlanningSummary,
    target_tables: &BTreeMap<String, NativeManifestTarget>,
    selected_dependencies: &[&NativePathDependencySummary],
    context: &mut DependencyFeatureQueueContext<'_>,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let selected_names = package
        .target_cfg_dependencies
        .iter()
        .filter(|dependency| dependency.decision == "selected")
        .map(|dependency| dependency.name.as_str())
        .collect::<BTreeSet<_>>();
    if selected_names.is_empty() {
        return;
    }
    for target in target_tables.values() {
        let selected_target_dependencies = target
            .dependencies
            .iter()
            .filter(|(name, _value)| selected_names.contains(name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        queue_dependency_feature_requests(
            &package.package_id,
            &selected_target_dependencies,
            selected_dependencies,
            context,
            blockers,
        );
    }
}

pub(super) fn upsert_native_package(
    native_packages: &mut Vec<NativePackagePlanningSummary>,
    package: NativePackagePlanningSummary,
) {
    let Some(existing) = native_packages.iter_mut().find(|existing| existing.package_id == package.package_id) else {
        native_packages.push(package);
        return;
    };
    *existing = package;
}

pub(super) fn queue_dependency_feature_requests(
    package_id: &str,
    dependency_table: &BTreeMap<String, toml::Value>,
    selected_dependencies: &[&NativePathDependencySummary],
    context: &mut DependencyFeatureQueueContext<'_>,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) {
    for (name, value) in dependency_table {
        let Some(dependency) = selected_dependencies.iter().find(|dependency| dependency.name == *name) else {
            continue;
        };
        let dependency_manifest_path = PathBuf::from(&dependency.manifest_path);
        match selected_features_for_dependency(&dependency_manifest_path, value) {
            Ok(features) => merge_dependency_feature_request(dependency_manifest_path, features, context),
            Err(message) => blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(package_id.to_string()),
                class: "unsupported-dependency-feature-request",
                message: &message,
            })),
        }
    }
}

pub(super) fn queue_parent_feature_dependency_requests(
    package: &NativePackagePlanningSummary,
    parent_feature_defs: &BTreeMap<String, Vec<String>>,
    selected_dependencies: &[&NativePathDependencySummary],
    context: &mut DependencyFeatureQueueContext<'_>,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) {
    let forwarded_features = forwarded_dependency_features(&package.selected_features, parent_feature_defs);
    for dependency in selected_dependencies {
        let Some(features) = forwarded_features.get(&dependency.name) else {
            continue;
        };
        let dependency_manifest_path = PathBuf::from(&dependency.manifest_path);
        match selected_features_for_forwarded_dependency(&dependency_manifest_path, features) {
            Ok(selected_features) => {
                merge_dependency_feature_request(dependency_manifest_path, selected_features, context);
            }
            Err(message) => blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(package.package_id.clone()),
                class: "unsupported-forwarded-dependency-feature-request",
                message: &message,
            })),
        }
    }
}

pub(super) fn forwarded_dependency_features(
    selected_parent_features: &[String],
    parent_feature_defs: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut forwarded = BTreeMap::new();
    for parent_feature in selected_parent_features {
        let Some(entries) = parent_feature_defs.get(parent_feature) else {
            continue;
        };
        for entry in entries {
            let Some((dependency, feature)) = forwarded_dependency_feature_entry(entry) else {
                continue;
            };
            let features: &mut Vec<String> = forwarded.entry(dependency).or_default();
            features.push(feature);
        }
    }
    for features in forwarded.values_mut() {
        features.sort();
        features.dedup();
    }
    forwarded
}

pub(super) fn forwarded_dependency_feature_entry(entry: &str) -> Option<(String, String)> {
    let (dependency, feature) = entry.split_once('/')?;
    let dependency = dependency.trim_start_matches("dep:").trim_end_matches('?');
    if dependency.is_empty() || feature.is_empty() {
        return None;
    }
    Some((dependency.to_string(), feature.to_string()))
}

pub(super) fn merge_dependency_feature_request(
    dependency_manifest_path: PathBuf,
    features: Vec<String>,
    context: &mut DependencyFeatureQueueContext<'_>,
) {
    let dependency_package_id = dependency_package_id_for_manifest(
        context.root,
        &dependency_manifest_path,
        context.source_closure,
        context.registry_sources,
        context.git_sources,
    );
    if merge_selected_features(context.selected_features_by_package, dependency_package_id, features) {
        context.visited_manifest_paths.remove(&normalize_path_string(&dependency_manifest_path));
        context.queued_manifest_paths.push_back(dependency_manifest_path);
    }
}

pub(super) fn dependency_package_id_for_manifest(
    root: &Path,
    manifest_path: &Path,
    source_closure: &SourceClosureSummary,
    native_registry_source_planning: &NativeRegistrySourcePlanningSummary,
    native_git_source_planning: &NativeGitSourcePlanningSummary,
) -> String {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(source) = source_closure
        .sources
        .iter()
        .find(|source| manifest_paths_same(&source.manifest_path, manifest_path))
    {
        return source.package_id.clone();
    }
    if let Some(source) = native_registry_source_planning
        .sources
        .iter()
        .find(|source| manifest_paths_same(&source.manifest_path, manifest_path))
    {
        return source.package_id.clone();
    }
    if let Some(source) = native_git_source_planning
        .sources
        .iter()
        .find(|source| manifest_paths_same(&source.manifest_path, manifest_path))
    {
        return source.package_id.clone();
    }
    match read_native_manifest(manifest_path) {
        Ok(manifest) => manifest
            .package
            .as_ref()
            .and_then(|package| {
                native_package_version(root, &package.name, &package.version).ok().map(|version| {
                    cargo_path_package_id(CargoPathPackageIdInputs {
                        name: &package.name,
                        version: &version,
                    })
                })
            })
            .unwrap_or_else(|| normalize_path_string(manifest_path)),
        Err(_) => normalize_path_string(manifest_path),
    }
}

pub(super) fn selected_features_for_dependency(
    manifest_path: &Path,
    value: &toml::Value,
) -> Result<Vec<String>, String> {
    let mut explicit_features = dependency_feature_list(value)?;
    let is_default_features_disabled = !dependency_default_features_enabled(value);
    if !is_default_features_disabled {
        explicit_features.push("default".to_string());
    }
    selected_features_for_dependency_request(manifest_path, explicit_features, is_default_features_disabled)
}

pub(super) fn selected_features_for_forwarded_dependency(
    manifest_path: &Path,
    features: &[String],
) -> Result<Vec<String>, String> {
    selected_features_for_dependency_request(manifest_path, features.to_vec(), true)
}

pub(super) fn selected_features_for_dependency_request(
    manifest_path: &Path,
    mut explicit_features: Vec<String>,
    no_default_features: bool,
) -> Result<Vec<String>, String> {
    let manifest = read_native_manifest(manifest_path)?;
    let optional_dependencies = native_optional_dependency_names(&manifest.dependencies);
    explicit_features.sort();
    explicit_features.dedup();
    Ok(resolve_native_features(NativeFeatureResolutionRequest {
        feature_defs: manifest.features,
        optional_dependencies,
        explicit_features,
        all_features: false,
        no_default_features,
    })
    .selected_features)
}

pub(super) fn dependency_default_features_enabled(value: &toml::Value) -> bool {
    value
        .as_table()
        .and_then(|table| table.get("default-features").or_else(|| table.get("default_features")))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true)
}

pub(super) fn dependency_feature_list(value: &toml::Value) -> Result<Vec<String>, String> {
    let Some(features) = value.as_table().and_then(|table| table.get("features")) else {
        return Ok(Vec::new());
    };
    let Some(array) = features.as_array() else {
        return Err("dependency features must be an array of strings".to_string());
    };
    let mut result = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for feature in array {
        let Some(feature) = feature.as_str() else {
            return Err("dependency features must be strings".to_string());
        };
        result.push(feature.to_string());
    }
    result.sort();
    result.dedup();
    Ok(result)
}

pub(super) fn merge_selected_features(
    selected_features_by_package: &mut BTreeMap<String, Vec<String>>,
    package_id: String,
    features: Vec<String>,
) -> bool {
    let entry = selected_features_by_package.entry(package_id).or_default();
    let original_len = entry.len();
    entry.extend(features);
    entry.sort();
    entry.dedup();
    entry.len() != original_len
}

pub(super) fn native_workspace_manifest_paths(
    root: &Path,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) -> Vec<PathBuf> {
    let root_manifest_path = root.join("Cargo.toml");
    let Ok(root_manifest) = read_native_manifest(&root_manifest_path) else {
        blockers.push(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "missing-native-root-manifest",
            message: &format!("native planner requires readable root manifest at {}", root_manifest_path.display()),
        }));
        return Vec::new();
    };
    native_workspace_manifest_paths_from_root_manifest(root, &root_manifest_path, &root_manifest, blockers)
}

pub(super) fn native_workspace_manifest_paths_from_root_manifest(
    root: &Path,
    root_manifest_path: &Path,
    root_manifest: &NativeManifest,
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) -> Vec<PathBuf> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut manifests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if root_manifest.package.is_some() {
        manifests.push(root_manifest_path.to_path_buf());
    }
    if let Some(workspace) = root_manifest.workspace.as_ref() {
        for member in &workspace.members {
            if workspace_member_has_unsupported_glob(member) {
                blockers.push(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unsupported-workspace-member-pattern",
            message: &format!("native planner supports explicit members or one-level `*` workspace member globs, got `{member}`"),
        }));
                continue;
            }
            if member.contains('*') {
                match expand_workspace_member_glob(root, member) {
                    Ok(paths) => manifests.extend(paths),
                    Err(blocker) => blockers.push(blocker),
                }
            } else {
                manifests.push(root.join(member).join("Cargo.toml"));
            }
        }
    }
    manifests.sort();
    manifests.dedup();
    manifests
}

pub(super) fn workspace_member_has_unsupported_glob(member: &str) -> bool {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if ['?', '[', ']'].iter().any(|token| member.contains(*token)) {
        return true;
    }
    if member.contains("**") {
        return true;
    }
    if !member.contains('*') {
        return false;
    }
    let Some((prefix, suffix)) = member.split_once('*') else {
        return true;
    };
    if !suffix.is_empty() {
        return true;
    }
    let Some(parent_prefix) = prefix.strip_suffix('/') else {
        return true;
    };
    parent_prefix.is_empty() || parent_prefix.contains('*')
}

pub(super) fn expand_workspace_member_glob(
    root: &Path,
    member: &str,
) -> Result<Vec<PathBuf>, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some((prefix, "")) = member.split_once('*') else {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unsupported-workspace-member-pattern",
            message: &format!("native planner cannot expand workspace member pattern `{member}`"),
        }));
    };
    let base = root.join(prefix.trim_end_matches('/'));
    let entries = fs::read_dir(&base).map_err(|err| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unreadable-workspace-member-glob-root",
            message: &format!("reading workspace member glob root {}: {err}", base.display()),
        })
    })?;
    let mut manifests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for entry in entries {
        let entry = entry.map_err(|err| {
            native_blocker(NativePackageBlockerInputs {
                package_id: None,
                class: "unreadable-workspace-member-glob-entry",
                message: &format!("reading workspace member glob entry {}: {err}", base.display()),
            })
        })?;
        let path = entry.path();
        if path.join("Cargo.toml").is_file() {
            manifests.push(path.join("Cargo.toml"));
        }
    }
    if manifests.is_empty() {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "empty-workspace-member-glob",
            message: &format!("workspace member glob `{member}` matched no readable manifests"),
        }));
    }
    manifests.sort();
    Ok(manifests)
}

pub(super) struct NativePackageManifestInputs<'a> {
    pub(super) workspace_root: &'a Path,
    pub(super) manifest_path: &'a Path,
    pub(super) options: &'a RustPlanOptions,
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
    pub(super) selected_features_by_package: &'a BTreeMap<String, Vec<String>>,
    /// Package identities of the planning root's own workspace. Cargo resolves
    /// their dev dependencies even when no test target is built.
    pub(super) workspace_members: &'a BTreeSet<String>,
}

pub(super) struct NativeManifestPackageIdInputs<'a> {
    pub(super) manifest_inputs: &'a NativePackageManifestInputs<'a>,
    pub(super) package_name: &'a str,
    pub(super) package_version: &'a str,
}

pub(super) fn native_manifest_package_id(inputs: NativeManifestPackageIdInputs<'_>) -> String {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeManifestPackageIdInputs {
        manifest_inputs: inputs,
        package_name,
        package_version,
    } = inputs;
    inputs
        .source_closure
        .sources
        .iter()
        .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
        .map(|source| source.package_id.clone())
        .or_else(|| {
            inputs
                .registry_sources
                .sources
                .iter()
                .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
                .map(|source| source.package_id.clone())
        })
        .or_else(|| {
            inputs
                .git_sources
                .sources
                .iter()
                .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
                .map(|source| source.package_id.clone())
        })
        .unwrap_or_else(|| {
            cargo_path_package_id(CargoPathPackageIdInputs {
                name: package_name,
                version: package_version,
            })
        })
}

pub(super) fn native_manifest_source_digest(inputs: &NativePackageManifestInputs<'_>) -> SourceDigest {
    inputs
        .registry_sources
        .sources
        .iter()
        .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
        .map(|source| source.source_digest.clone())
        .or_else(|| {
            inputs
                .git_sources
                .sources
                .iter()
                .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
                .map(|source| source.source_digest.clone())
        })
        .or_else(|| {
            inputs
                .source_closure
                .sources
                .iter()
                .find(|source| manifest_paths_same(&source.manifest_path, inputs.manifest_path))
                .map(|source| source.source_digest.clone())
        })
        .unwrap_or_else(|| SourceDigest {
            algorithm: "missing".to_string(),
            value: "missing".to_string(),
        })
}

pub(super) struct NativePackageDependencyInputs<'a> {
    pub(super) manifest_inputs: &'a NativePackageManifestInputs<'a>,
    pub(super) manifest: &'a NativeManifest,
    pub(super) source_root: &'a Path,
    pub(super) package_id: &'a str,
}

pub(super) struct NativePackageDependencies {
    pub(super) selected_features: Vec<String>,
    pub(super) path_dependencies: Vec<NativePathDependencySummary>,
    pub(super) build_dependencies: Vec<NativePathDependencySummary>,
    pub(super) dev_dependencies: Vec<NativePathDependencySummary>,
    pub(super) target_cfg_dependencies: Vec<NativeTargetCfgDependencySummary>,
    pub(super) workspace_dependencies: Vec<NativeWorkspaceDependencySummary>,
}

pub(super) fn native_package_workspace_dependencies(
    inputs: &NativePackageDependencyInputs<'_>,
    package_id: Option<String>,
) -> Result<(Vec<NativeWorkspaceDependencySummary>, Vec<NativePathDependencySummary>), NativePackagePlanningBlocker> {
    native_workspace_dependencies(NativeWorkspaceDependenciesInputs {
        workspace_root: inputs.manifest_inputs.workspace_root,
        member_package_id: inputs.package_id,
        dependencies: &inputs.manifest.dependencies,
        package_id,
        registry_sources: inputs.manifest_inputs.registry_sources,
        git_sources: inputs.manifest_inputs.git_sources,
    })
}

pub(super) fn native_package_dependencies(
    inputs: NativePackageDependencyInputs<'_>,
) -> Result<NativePackageDependencies, NativePackagePlanningBlocker> {
    debug_assert!(!inputs.package_id.is_empty());
    let optional_dependencies = native_optional_dependency_names(&inputs.manifest.dependencies);
    let selected_features = inputs
        .manifest_inputs
        .selected_features_by_package
        .get(inputs.package_id)
        .cloned()
        .unwrap_or_else(|| {
            native_selected_features(inputs.manifest_inputs.options, &inputs.manifest.features, &optional_dependencies)
        });
    let active_target = active_rust_target(inputs.manifest_inputs.options);
    let package_id = Some(inputs.package_id.to_string());
    let (target_cfg_dependencies, selected_target_cfg_dependencies) =
        native_target_cfg_dependencies(NativeTargetCfgDependenciesInputs {
            source_root: inputs.source_root,
            target_tables: &inputs.manifest.target,
            active_target: &active_target,
            feature_defs: &inputs.manifest.features,
            selected_features: &selected_features,
            package_id: package_id.clone(),
            registry_sources: inputs.manifest_inputs.registry_sources,
            git_sources: inputs.manifest_inputs.git_sources,
        })?;
    let mut path_dependencies = native_path_dependencies(NativePathDependenciesInputs {
        source_root: inputs.source_root,
        dependencies: &inputs.manifest.dependencies,
        feature_defs: &inputs.manifest.features,
        selected_features: &selected_features,
        package_id: package_id.clone(),
        registry_sources: inputs.manifest_inputs.registry_sources,
        git_sources: inputs.manifest_inputs.git_sources,
    })?;
    let build_dependencies = native_build_dependencies(NativePathDependenciesInputs {
        source_root: inputs.source_root,
        dependencies: &inputs.manifest.build_dependencies,
        feature_defs: &inputs.manifest.features,
        selected_features: &selected_features,
        package_id: package_id.clone(),
        registry_sources: inputs.manifest_inputs.registry_sources,
        git_sources: inputs.manifest_inputs.git_sources,
    })?;
    // Cargo resolves dev dependencies of the planning workspace's own members,
    // so their material stays strict; a dev dependency of a captured dependency
    // is inert for build-mode facts.
    let is_strict_dev_material = inputs.manifest_inputs.workspace_members.contains(inputs.package_id);
    let dev_dependencies = native_dev_dependencies(NativeDevDependenciesInputs {
        source_root: inputs.source_root,
        dependencies: &inputs.manifest.dev_dependencies,
        package_id: package_id.clone(),
        registry_sources: inputs.manifest_inputs.registry_sources,
        git_sources: inputs.manifest_inputs.git_sources,
        is_strict_material: is_strict_dev_material,
    })?;
    let (workspace_dependencies, selected_workspace_dependencies) =
        native_package_workspace_dependencies(&inputs, package_id)?;
    path_dependencies.extend(selected_target_cfg_dependencies);
    path_dependencies.extend(selected_workspace_dependencies);
    path_dependencies.sort();
    path_dependencies.dedup();
    Ok(NativePackageDependencies {
        selected_features,
        path_dependencies,
        build_dependencies,
        dev_dependencies,
        target_cfg_dependencies,
        workspace_dependencies,
    })
}

pub(super) fn native_package_from_manifest(
    inputs: NativePackageManifestInputs<'_>,
) -> Result<NativePackagePlanningSummary, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let manifest_path = inputs.manifest_path;
    let manifest = read_native_manifest(manifest_path).map_err(|message| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unreadable-manifest",
            message: &message,
        })
    })?;
    // A captured member inherits from its own repository workspace, not from
    // the planning root. Registry and path members keep inheriting from the
    // planning root unless they declare a nearer [workspace] manifest, so every
    // workspace-derived fact below (package version, edition, environment and
    // workspace dependency inheritance) uses the same root.
    let effective_root = effective_workspace_root(manifest_path, inputs.workspace_root);
    let inputs = NativePackageManifestInputs {
        workspace_root: effective_root.as_path(),
        ..inputs
    };
    let workspace_root = inputs.workspace_root;
    let Some(package) = manifest.package.as_ref() else {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "missing-package-section",
            message: &format!("manifest {} lacks [package]", manifest_path.display()),
        }));
    };
    let package_version = native_package_version(workspace_root, &package.name, &package.version)?;
    let package_edition = native_package_edition(workspace_root, &package.name, &package.edition)?;
    let workspace_package = native_cargo_package_env_workspace(workspace_root, package)?;
    let package_id = native_manifest_package_id(NativeManifestPackageIdInputs {
        manifest_inputs: &inputs,
        package_name: &package.name,
        package_version: &package_version,
    });
    let source_root = manifest_path.parent().ok_or_else(|| {
        native_blocker(NativePackageBlockerInputs {
            package_id: Some(package_id.clone()),
            class: "invalid-manifest-path",
            message: "manifest path has no parent directory",
        })
    })?;
    let targets = native_targets_for_manifest(NativeTargetsForManifestInputs {
        source_root,
        package_name: &package.name,
        package_version: &package_version,
        package_edition: &package_edition,
        manifest: &manifest,
    })?;
    let dependencies = native_package_dependencies(NativePackageDependencyInputs {
        manifest_inputs: &inputs,
        manifest: &manifest,
        source_root,
        package_id: &package_id,
    })?;
    let source_digest = native_manifest_source_digest(&inputs);
    Ok(NativePackagePlanningSummary {
        package_id,
        name: package.name.clone(),
        version: package_version.clone(),
        manifest_path: normalize_path_string(manifest_path),
        links: package.links.clone(),
        cargo_package_env: native_cargo_package_env(package, &workspace_package, &package_version),
        selected_features: dependencies.selected_features,
        targets,
        path_dependencies: dependencies.path_dependencies,
        build_dependencies: dependencies.build_dependencies,
        dev_dependencies: dependencies.dev_dependencies,
        target_cfg_dependencies: dependencies.target_cfg_dependencies,
        workspace_dependencies: dependencies.workspace_dependencies,
        source_digest,
    })
}

pub(super) fn native_cargo_package_env(
    package: &NativeManifestPackage,
    workspace_package: &NativeWorkspacePackage,
    package_version: &str,
) -> BTreeMap<String, String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let (major, minor, patch, pre) = cargo_package_version_components(package_version);
    BTreeMap::from([
        (
            CARGO_PKG_AUTHORS_ENV.to_string(),
            native_manifest_authors_env(&package.authors, &workspace_package.authors),
        ),
        (
            CARGO_PKG_DESCRIPTION_ENV.to_string(),
            native_manifest_string_env(&package.description, &workspace_package.description),
        ),
        (
            CARGO_PKG_HOMEPAGE_ENV.to_string(),
            native_manifest_string_env(&package.homepage, &workspace_package.homepage),
        ),
        (
            CARGO_PKG_LICENSE_ENV.to_string(),
            native_manifest_string_env(&package.license, &workspace_package.license),
        ),
        (
            CARGO_PKG_LICENSE_FILE_ENV.to_string(),
            native_manifest_string_env(&package.license_file, &workspace_package.license_file),
        ),
        (BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV.to_string(), package.links.clone().unwrap_or_default()),
        (BUILD_SCRIPT_CARGO_PKG_NAME_ENV.to_string(), package.name.clone()),
        (
            CARGO_PKG_README_ENV.to_string(),
            native_manifest_string_env(&package.readme, &workspace_package.readme),
        ),
        (
            CARGO_PKG_REPOSITORY_ENV.to_string(),
            native_manifest_string_env(&package.repository, &workspace_package.repository),
        ),
        (
            CARGO_PKG_RUST_VERSION_ENV.to_string(),
            native_manifest_string_env(&package.rust_version, &workspace_package.rust_version),
        ),
        (CARGO_PKG_VERSION_ENV.to_string(), package_version.to_string()),
        (CARGO_PKG_VERSION_MAJOR_ENV.to_string(), major),
        (CARGO_PKG_VERSION_MINOR_ENV.to_string(), minor),
        (CARGO_PKG_VERSION_PATCH_ENV.to_string(), patch),
        (CARGO_PKG_VERSION_PRE_ENV.to_string(), pre),
    ])
}

pub(super) fn cargo_package_version_components(version: &str) -> (String, String, String, String) {
    let (without_build, _) = version.split_once('+').unwrap_or((version, ""));
    let (core, pre) = without_build.split_once('-').unwrap_or((without_build, ""));
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or_default().to_string();
    let minor = parts.next().unwrap_or_default().to_string();
    let patch = parts.next().unwrap_or_default().to_string();
    (major, minor, patch, pre.to_string())
}

pub(super) fn native_cargo_package_env_workspace(
    workspace_root: &Path,
    package: &NativeManifestPackage,
) -> Result<NativeWorkspacePackage, NativePackagePlanningBlocker> {
    if !native_package_env_uses_workspace(package) {
        return Ok(NativeWorkspacePackage::default());
    }
    let root_manifest_path = workspace_root.join("Cargo.toml");
    let root_manifest = read_native_manifest(&root_manifest_path).map_err(|message| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unreadable-workspace-package-manifest",
            message: &message,
        })
    })?;
    Ok(root_manifest.workspace.map(|workspace| workspace.package).unwrap_or_default())
}

pub(super) fn native_package_env_uses_workspace(package: &NativeManifestPackage) -> bool {
    native_manifest_uses_workspace(&package.authors)
        || native_manifest_uses_workspace(&package.description)
        || native_manifest_uses_workspace(&package.homepage)
        || native_manifest_uses_workspace(&package.license)
        || native_manifest_uses_workspace(&package.license_file)
        || native_manifest_uses_workspace(&package.readme)
        || native_manifest_uses_workspace(&package.repository)
        || native_manifest_uses_workspace(&package.rust_version)
}

pub(super) fn native_manifest_string_env(value: &Option<toml::Value>, workspace_value: &Option<toml::Value>) -> String {
    native_manifest_env_value(value, workspace_value)
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub(super) fn native_manifest_authors_env(
    value: &Option<toml::Value>,
    workspace_value: &Option<toml::Value>,
) -> String {
    let Some(value) = native_manifest_env_value(value, workspace_value) else {
        return String::new();
    };
    if let Some(author) = value.as_str() {
        return author.to_string();
    }
    value.as_array().into_iter().flatten().filter_map(toml::Value::as_str).collect::<Vec<_>>().join(":")
}

pub(super) fn native_manifest_env_value<'a>(
    value: &'a Option<toml::Value>,
    workspace_value: &'a Option<toml::Value>,
) -> Option<&'a toml::Value> {
    let value = value.as_ref()?;
    if native_manifest_value_uses_workspace(value) {
        return workspace_value.as_ref();
    }
    Some(value)
}

pub(super) fn native_manifest_uses_workspace(value: &Option<toml::Value>) -> bool {
    value.as_ref().is_some_and(native_manifest_value_uses_workspace)
}

pub(super) fn native_manifest_value_uses_workspace(value: &toml::Value) -> bool {
    value
        .as_table()
        .is_some_and(|table| table.len() == 1 && table.get("workspace").and_then(toml::Value::as_bool) == Some(true))
}

pub(super) fn native_package_edition(
    workspace_root: &Path,
    package_name: &str,
    edition: &NativeManifestInheritedString,
) -> Result<String, NativePackagePlanningBlocker> {
    let workspace_value = if edition.value.is_none() && edition.workspace {
        let root_manifest_path = workspace_root.join("Cargo.toml");
        let root_manifest = read_native_manifest(&root_manifest_path).map_err(|message| {
            native_blocker(NativePackageBlockerInputs {
                package_id: None,
                class: "unreadable-workspace-package-manifest",
                message: &message,
            })
        })?;
        root_manifest.workspace.and_then(|workspace| workspace.package.edition)
    } else {
        None
    };
    mantle_rust_plan_core::resolve_native_package_edition(package_name, mantle_rust_plan_core::NativeInheritedValue {
        literal: edition.value.as_deref(),
        workspace: edition.workspace,
        workspace_value: workspace_value.as_deref(),
    })
    .map_err(|blocker| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: &blocker.code,
            message: &blocker.message,
        })
    })
}

/// Nearest ancestor manifest declaring `[workspace]`, bounded by the planning
/// root. Falling back to the planning root keeps ordinary path members exact.
pub(super) fn effective_workspace_root(manifest_path: &Path, planning_root: &Path) -> PathBuf {
    const { assert!(MAX_SOURCE_TREE_ENTRIES > 0) };
    let mut current = manifest_path.parent();
    let mut visited = 0usize;
    while let Some(directory) = current {
        visited = visited.saturating_add(1);
        if visited > MAX_SOURCE_TREE_ENTRIES {
            return planning_root.to_path_buf();
        }
        if directory == planning_root {
            return planning_root.to_path_buf();
        }
        let candidate = directory.join("Cargo.toml");
        if candidate.is_file()
            && let Ok(text) = fs::read_to_string(&candidate)
            && let Ok(manifest) = toml::from_str::<toml::Value>(&text)
            && manifest.get("workspace").is_some()
        {
            return directory.to_path_buf();
        }
        current = directory.parent();
    }
    planning_root.to_path_buf()
}

pub(super) fn native_package_version(
    workspace_root: &Path,
    package_name: &str,
    version: &NativeManifestInheritedString,
) -> Result<String, NativePackagePlanningBlocker> {
    let workspace_value = if version.value.is_none() && version.workspace {
        let root_manifest_path = workspace_root.join("Cargo.toml");
        let root_manifest = read_native_manifest(&root_manifest_path).map_err(|message| {
            native_blocker(NativePackageBlockerInputs {
                package_id: None,
                class: "unreadable-workspace-package-manifest",
                message: &message,
            })
        })?;
        root_manifest.workspace.and_then(|workspace| workspace.package.version)
    } else {
        None
    };
    mantle_rust_plan_core::resolve_native_package_version(package_name, mantle_rust_plan_core::NativeInheritedValue {
        literal: version.value.as_deref(),
        workspace: version.workspace,
        workspace_value: workspace_value.as_deref(),
    })
    .map_err(|blocker| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: &blocker.code,
            message: &blocker.message,
        })
    })
}

pub(super) fn parse_native_manifest_text(inputs: NativeTextParseInputs<'_>) -> Result<NativeManifest, String> {
    let NativeTextParseInputs { path_label, text } = inputs;
    debug_assert!(!path_label.is_empty());
    toml::from_str(text).map_err(|err| format!("parsing manifest {path_label}: {err}"))
}

pub(super) fn read_native_manifest(path: &Path) -> Result<NativeManifest, String> {
    let text = fs::read_to_string(path).map_err(|err| format!("reading manifest {}: {err}", path.display()))?;
    parse_native_manifest_text(NativeTextParseInputs {
        path_label: &path.display().to_string(),
        text: &text,
    })
}

pub(super) struct NativeTargetsForManifestInputs<'a> {
    pub(super) source_root: &'a Path,
    pub(super) package_name: &'a str,
    pub(super) package_version: &'a str,
    pub(super) package_edition: &'a str,
    pub(super) manifest: &'a NativeManifest,
}

pub(super) fn push_native_bin_targets(
    inputs: &NativeTargetsForManifestInputs<'_>,
    targets: &mut Vec<mantle_rust_plan_core::NativeTargetCandidate>,
) {
    if inputs.manifest.bin.is_empty() {
        let path = inputs.source_root.join("src/main.rs");
        if path.is_file() {
            push_native_target(PushNativeTargetInputs {
                targets,
                name: inputs.package_name,
                kind: "bin",
                path: &path,
                edition: inputs.package_edition,
            });
        }
    } else {
        for bin in &inputs.manifest.bin {
            let name = bin.name.as_deref().unwrap_or(inputs.package_name);
            let default_path = format!("src/bin/{name}.rs");
            let path = inputs.source_root.join(bin.path.as_deref().unwrap_or(&default_path));
            push_native_target(PushNativeTargetInputs {
                targets,
                name,
                kind: "bin",
                path: &path,
                edition: inputs.package_edition,
            });
        }
    }
}

fn push_native_build_and_lib_targets(
    inputs: &NativeTargetsForManifestInputs<'_>,
    targets: &mut Vec<mantle_rust_plan_core::NativeTargetCandidate>,
) {
    if let Some(build_script) = native_manifest_build_script(inputs.source_root, inputs.manifest) {
        let path = inputs.source_root.join(&build_script);
        let target_name = build_script_target_name(&build_script);
        push_native_target(PushNativeTargetInputs {
            targets,
            name: &target_name,
            kind: "custom-build",
            path: &path,
            edition: inputs.package_edition,
        });
    }
    if let Some(lib) = &inputs.manifest.lib {
        let kind = if lib.proc_macro { "proc-macro" } else { "lib" };
        let path = inputs.source_root.join(lib.path.as_deref().unwrap_or("src/lib.rs"));
        push_native_target(PushNativeTargetInputs {
            targets,
            name: lib.name.as_deref().unwrap_or(inputs.package_name),
            kind,
            path: &path,
            edition: inputs.package_edition,
        });
    } else {
        let path = inputs.source_root.join("src/lib.rs");
        if path.is_file() {
            push_native_target(PushNativeTargetInputs {
                targets,
                name: inputs.package_name,
                kind: "lib",
                path: &path,
                edition: inputs.package_edition,
            });
        }
    }
}

pub(super) fn native_targets_for_manifest(
    inputs: NativeTargetsForManifestInputs<'_>,
) -> Result<Vec<NativeTargetPlanningSummary>, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut targets = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    push_native_bin_targets(&inputs, &mut targets);
    push_native_build_and_lib_targets(&inputs, &mut targets);

    let package_id = cargo_path_package_id(CargoPathPackageIdInputs {
        name: inputs.package_name,
        version: inputs.package_version,
    });
    mantle_rust_plan_core::admit_native_targets(&package_id, targets)
        .map(|admitted| {
            admitted
                .into_iter()
                .map(|target| NativeTargetPlanningSummary {
                    name: target.name,
                    kind: target.kind,
                    crate_name: target.crate_name,
                    source_path: target.source_path,
                    edition: target.edition,
                })
                .collect()
        })
        .map_err(|blocker| {
            native_blocker(NativePackageBlockerInputs {
                package_id: (blocker.code != "missing-target-source").then_some(package_id),
                class: &blocker.code,
                message: &blocker.message,
            })
        })
}

pub(super) fn package_root_from_manifest_path(manifest_path: &str) -> String {
    Path::new(manifest_path).parent().map(normalize_path_string).unwrap_or_else(|| ".".to_string())
}

pub(super) fn native_manifest_build_script(source_root: &Path, manifest: &NativeManifest) -> Option<String> {
    let package_build = manifest.package.as_ref().and_then(|package| package.build.as_ref());
    if let Some(value) = package_build.or(manifest.build.as_ref()) {
        if value.as_bool() == Some(false) {
            return None;
        }
        if let Some(path) = value.as_str() {
            return Some(path.to_string());
        }
    }
    source_root.join("build.rs").is_file().then(|| "build.rs".to_string())
}

pub(super) fn build_script_target_name(_build_script: &str) -> String {
    BUILD_SCRIPT_TARGET_NAME.to_string()
}

pub(super) struct PushNativeTargetInputs<'a> {
    pub(super) targets: &'a mut Vec<mantle_rust_plan_core::NativeTargetCandidate>,
    pub(super) name: &'a str,
    pub(super) kind: &'a str,
    pub(super) path: &'a Path,
    pub(super) edition: &'a str,
}

pub(super) fn push_native_target(inputs: PushNativeTargetInputs<'_>) {
    let PushNativeTargetInputs {
        targets,
        name,
        kind,
        path,
        edition,
    } = inputs;
    let source = path.canonicalize().ok().filter(|source| source.is_file());
    let is_readable = source.is_some();
    targets.push(mantle_rust_plan_core::NativeTargetCandidate {
        name: name.to_string(),
        kind: kind.to_string(),
        source_path: source.as_deref().map(normalize_path_string).unwrap_or_default(),
        edition: edition.to_string(),
        source_failure_display: (!is_readable).then(|| path.display().to_string()),
    });
}

pub(super) struct NativePathDependenciesInputs<'a> {
    pub(super) source_root: &'a Path,
    pub(super) dependencies: &'a BTreeMap<String, toml::Value>,
    pub(super) feature_defs: &'a BTreeMap<String, Vec<String>>,
    pub(super) selected_features: &'a [String],
    pub(super) package_id: Option<String>,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
}

pub(super) fn native_path_dependencies(
    inputs: NativePathDependenciesInputs<'_>,
) -> Result<Vec<NativePathDependencySummary>, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativePathDependenciesInputs {
        source_root,
        dependencies,
        feature_defs,
        selected_features,
        package_id,
        registry_sources: native_registry_source_planning,
        git_sources: native_git_source_planning,
    } = inputs;
    let mut summaries = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (name, value) in dependencies {
        if dependency_uses_workspace(value) {
            continue;
        }
        if dependency_optional(value)
            && !mantle_rust_plan_core::native_optional_dependency_selected(name, feature_defs, selected_features)
        {
            continue;
        }
        let manifest_path = if let Some(path) = dependency_path(value) {
            source_root.join(path).join("Cargo.toml")
        } else {
            let resolved =
                native_dependency_source(name, value, native_registry_source_planning, native_git_source_planning)
                    .map_err(|err| {
                        native_blocker(NativePackageBlockerInputs {
                            package_id: package_id.clone(),
                            class: err.class,
                            message: &err.message,
                        })
                    })?;
            if let Some(source) = resolved {
                PathBuf::from(source)
            } else if dependency_optional(value) {
                continue;
            } else {
                return Err(native_blocker(NativePackageBlockerInputs {
                    package_id,
                    class: "unsupported-non-path-dependency",
                    message: &format!(
                        "dependency `{name}` is outside the bounded path, declared-registry, or captured-git dependency fragment"
                    ),
                }));
            }
        };
        if !manifest_path.is_file() {
            return Err(native_blocker(NativePackageBlockerInputs {
                package_id,
                class: "missing-path-dependency-manifest",
                message: &format!("dependency `{name}` manifest {} is not readable", manifest_path.display()),
            }));
        }
        summaries.push(NativePathDependencySummary {
            name: name.clone(),
            manifest_path: normalize_path_string(&manifest_path),
        });
    }
    summaries.sort();
    summaries.dedup();
    Ok(summaries)
}

pub(super) fn native_build_dependencies(
    inputs: NativePathDependenciesInputs<'_>,
) -> Result<Vec<NativePathDependencySummary>, NativePackagePlanningBlocker> {
    for (name, value) in inputs.dependencies {
        if dependency_has_unsupported_build_options(value) {
            return Err(native_blocker(NativePackageBlockerInputs {
                package_id: inputs.package_id.clone(),
                class: "unsupported-build-dependency-options",
                message: &format!("build dependency `{name}` uses unsupported target or workspace behavior"),
            }));
        }
    }
    native_path_dependencies(inputs)
}

pub(super) struct NativeDevDependenciesInputs<'a> {
    pub(super) source_root: &'a Path,
    pub(super) dependencies: &'a BTreeMap<String, toml::Value>,
    pub(super) package_id: Option<String>,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
    pub(super) is_strict_material: bool,
}

pub(super) fn native_dev_dependencies(
    inputs: NativeDevDependenciesInputs<'_>,
) -> Result<Vec<NativePathDependencySummary>, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    // Dev-dependency feature/default-feature/test resolver behavior is not part of the normal build
    // topology. Record only explicitly readable path or declared-registry source material for the
    // dedicated dev-test rails; otherwise ignore test-only dependencies so they cannot block build-mode
    // package/target facts or normal self execution.
    let mut summaries = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (name, value) in inputs.dependencies {
        let manifest_path = if let Some(path) = dependency_path(value) {
            inputs.source_root.join(path).join("Cargo.toml")
        } else {
            match native_dependency_source(name, value, inputs.registry_sources, inputs.git_sources) {
                Ok(Some(source)) => PathBuf::from(source),
                Ok(None) => continue,
                // Absent test-only material stays outside build-mode facts: the
                // dedicated dev-test rail selects and validates the dev
                // dependencies it actually needs, so a vendored crate pinning an
                // exact dev version the vendor set does not carry cannot block
                // ordinary planning. A contradiction between the declared and
                // captured source identity still blocks.
                // Inert dev material never blocks build-mode facts; a package
                // that owns a bounded dev test keeps it strict.
                Err(_) if !inputs.is_strict_material => continue,
                Err(error) => {
                    return Err(native_blocker(NativePackageBlockerInputs {
                        package_id: inputs.package_id.clone(),
                        class: error.class,
                        message: &error.message,
                    }));
                }
            }
        };
        if !manifest_path.is_file() {
            continue;
        }
        summaries.push(NativePathDependencySummary {
            name: name.clone(),
            manifest_path: normalize_path_string(&manifest_path),
        });
    }
    summaries.sort();
    summaries.dedup();
    Ok(summaries)
}

pub(super) fn dependency_has_unsupported_build_options(value: &toml::Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };
    ["target", "workspace"].iter().any(|key| table.contains_key(*key))
}

pub(super) fn dependency_optional(value: &toml::Value) -> bool {
    value
        .as_table()
        .and_then(|table| table.get("optional"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

pub(super) fn native_optional_dependency_names(dependencies: &BTreeMap<String, toml::Value>) -> BTreeSet<String> {
    dependencies
        .iter()
        .filter(|(_, value)| dependency_optional(value))
        .map(|(name, _)| name.clone())
        .collect()
}

pub(super) struct NativeWorkspaceDependenciesInputs<'a> {
    pub(super) workspace_root: &'a Path,
    pub(super) member_package_id: &'a str,
    pub(super) dependencies: &'a BTreeMap<String, toml::Value>,
    pub(super) package_id: Option<String>,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
}

pub(super) struct NativeWorkspaceDependencyInputs<'a> {
    pub(super) planning: &'a NativeWorkspaceDependenciesInputs<'a>,
    pub(super) name: &'a str,
    pub(super) value: &'a toml::Value,
    pub(super) inherited: &'a toml::Value,
}

pub(super) fn workspace_dependency_manifest_path(
    inputs: &NativeWorkspaceDependencyInputs<'_>,
) -> Result<PathBuf, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let manifest_path = if let Some(path) = dependency_path(inputs.inherited) {
        // `[workspace.dependencies]` paths are relative to the workspace root,
        // never to the member that inherits them.
        inputs.planning.workspace_root.join(path).join("Cargo.toml")
    } else {
        native_dependency_source(
            inputs.name,
            inputs.inherited,
            inputs.planning.registry_sources,
            inputs.planning.git_sources,
        )
        .map_err(|err| native_blocker(NativePackageBlockerInputs {
            package_id: inputs.planning.package_id.clone(),
            class: err.class,
            message: &err.message,
        }))?
        .map(PathBuf::from)
        .ok_or_else(|| {
            native_blocker(NativePackageBlockerInputs {
                package_id: inputs.planning.package_id.clone(),
                class: "unsupported-workspace-dependency-source",
                message: &format!(
                    "workspace dependency `{}` is outside the bounded path, declared-registry, or captured-git fragment",
                    inputs.name
                ),
            })
        })?
    };
    if !manifest_path.is_file() {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: inputs.planning.package_id.clone(),
            class: "missing-workspace-dependency-manifest",
            message: &format!(
                "workspace dependency `{}` manifest {} is not readable",
                inputs.name,
                manifest_path.display()
            ),
        }));
    }
    Ok(manifest_path)
}

pub(super) fn native_workspace_dependency(
    inputs: NativeWorkspaceDependencyInputs<'_>,
) -> Result<(NativeWorkspaceDependencySummary, NativePathDependencySummary), NativePackagePlanningBlocker> {
    debug_assert!(dependency_uses_workspace(inputs.value));
    debug_assert!(!inputs.name.is_empty());
    if dependency_has_unsupported_workspace_member_options(inputs.value)
        || dependency_has_unsupported_workspace_inherited_options(inputs.inherited)
    {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: inputs.planning.package_id.clone(),
            class: "unsupported-workspace-dependency-options",
            message: &format!("workspace dependency `{}` uses unsupported inherited platform behavior", inputs.name),
        }));
    }
    let mut inherited_features = dependency_features(inputs.inherited)?;
    // A member may add features to an inherited dependency; the effective set
    // is the union. A member may not contradict the inherited default-feature
    // decision.
    let member_default_features = dependency_default_features(inputs.value)?;
    let inherited_default_features = dependency_default_features(inputs.inherited)?;
    // A member `default-features` value takes precedence over the inherited one,
    // exactly as Cargo resolves an inherited dependency override.
    let effective_default_features = member_default_features.or(inherited_default_features);
    inherited_features.extend(dependency_features(inputs.value)?);
    inherited_features.sort();
    inherited_features.dedup();
    let manifest_path = workspace_dependency_manifest_path(&inputs)?;
    let normalized_manifest_path = normalize_path_string(&manifest_path);
    let summary = NativeWorkspaceDependencySummary {
        workspace_root: normalize_path_string(inputs.planning.workspace_root),
        member_package_id: inputs.planning.member_package_id.to_string(),
        dependency_key: inputs.name.to_string(),
        inherited_package_name: dependency_package_name(inputs.name, inputs.inherited).to_string(),
        inherited_features,
        inherited_default_features: effective_default_features,
        decision: "selected".to_string(),
        manifest_path: Some(normalized_manifest_path.clone()),
        blocker_class: None,
    };
    let selected = NativePathDependencySummary {
        name: inputs.name.to_string(),
        manifest_path: normalized_manifest_path,
    };
    Ok((summary, selected))
}

pub(super) fn native_workspace_dependencies(
    inputs: NativeWorkspaceDependenciesInputs<'_>,
) -> Result<(Vec<NativeWorkspaceDependencySummary>, Vec<NativePathDependencySummary>), NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if !inputs.dependencies.values().any(dependency_uses_workspace) {
        return Ok((Vec::new(), Vec::new()));
    }
    let workspace_manifest_path = inputs.workspace_root.join("Cargo.toml");
    let workspace_manifest = read_native_manifest(&workspace_manifest_path).map_err(|message| {
        native_blocker(NativePackageBlockerInputs {
            package_id: inputs.package_id.clone(),
            class: "unreadable-workspace-manifest",
            message: &message,
        })
    })?;
    let workspace_dependencies =
        workspace_manifest.workspace.as_ref().map(|workspace| &workspace.dependencies).ok_or_else(|| {
            native_blocker(NativePackageBlockerInputs {
                package_id: inputs.package_id.clone(),
                class: "missing-workspace-section",
                message: "workspace dependency inheritance requires a root [workspace] table",
            })
        })?;

    let mut summaries = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut selected = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (name, value) in inputs.dependencies {
        if !dependency_uses_workspace(value) {
            continue;
        }
        let inherited = workspace_dependencies.get(name).ok_or_else(|| {
            native_blocker(NativePackageBlockerInputs {
            package_id: inputs.package_id.clone(),
            class: "missing-workspace-dependency",
            message: &format!("dependency `{name}` uses workspace inheritance but root [workspace.dependencies] has no matching key"),
        })
        })?;
        let (summary, selected_dependency) = native_workspace_dependency(NativeWorkspaceDependencyInputs {
            planning: &inputs,
            name,
            value,
            inherited,
        })?;
        summaries.push(summary);
        selected.push(selected_dependency);
    }
    summaries.sort();
    summaries.dedup();
    selected.sort();
    selected.dedup();
    Ok((summaries, selected))
}

pub(super) fn dependency_uses_workspace(value: &toml::Value) -> bool {
    value
        .as_table()
        .and_then(|table| table.get("workspace"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

pub(super) fn dependency_has_unsupported_workspace_member_options(value: &toml::Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };
    // Additive features, a matching default-features decision and optionality
    // are supported; platform selection is not.
    ["target"].iter().any(|key| table.contains_key(*key))
}

pub(super) fn dependency_has_unsupported_workspace_inherited_options(value: &toml::Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };
    ["optional", "target", "workspace"].iter().any(|key| table.contains_key(*key))
}

pub(super) fn dependency_features(value: &toml::Value) -> Result<Vec<String>, NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some(features) = value.as_table().and_then(|table| table.get("features")) else {
        return Ok(Vec::new());
    };
    let Some(array) = features.as_array() else {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unsupported-workspace-dependency-options",
            message: "workspace dependency features must be an array of strings",
        }));
    };
    let mut out = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for feature in array {
        let Some(feature) = feature.as_str() else {
            return Err(native_blocker(NativePackageBlockerInputs {
                package_id: None,
                class: "unsupported-workspace-dependency-options",
                message: "workspace dependency features must be an array of strings",
            }));
        };
        out.push(feature.to_string());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

pub(super) fn dependency_default_features(value: &toml::Value) -> Result<Option<bool>, NativePackagePlanningBlocker> {
    let Some(default_features) = value.as_table().and_then(|table| table.get("default-features")) else {
        return Ok(None);
    };
    default_features.as_bool().map(Some).ok_or_else(|| {
        native_blocker(NativePackageBlockerInputs {
            package_id: None,
            class: "unsupported-workspace-dependency-options",
            message: "workspace dependency default-features must be a boolean",
        })
    })
}

pub(super) fn dependency_package_name<'a>(dependency_name: &'a str, value: &'a toml::Value) -> &'a str {
    value
        .as_table()
        .and_then(|table| table.get("package"))
        .and_then(toml::Value::as_str)
        .unwrap_or(dependency_name)
}

pub(super) struct NativeTargetCfgDependenciesInputs<'a> {
    pub(super) source_root: &'a Path,
    pub(super) target_tables: &'a BTreeMap<String, NativeManifestTarget>,
    pub(super) active_target: &'a str,
    pub(super) feature_defs: &'a BTreeMap<String, Vec<String>>,
    pub(super) selected_features: &'a [String],
    pub(super) package_id: Option<String>,
    pub(super) registry_sources: &'a NativeRegistrySourcePlanningSummary,
    pub(super) git_sources: &'a NativeGitSourcePlanningSummary,
}

pub(super) struct NativeTargetCfgDependencyInputs<'a> {
    pub(super) planning: &'a NativeTargetCfgDependenciesInputs<'a>,
    pub(super) cfg_expr: &'a str,
    pub(super) is_cfg_selected: bool,
    pub(super) name: &'a str,
    pub(super) value: &'a toml::Value,
}

fn resolve_target_cfg_dependency_manifest(
    inputs: &NativeTargetCfgDependencyInputs<'_>,
    is_optional: bool,
) -> Result<Option<PathBuf>, NativePackagePlanningBlocker> {
    let manifest_path = if let Some(path) = dependency_path(inputs.value) {
        Some(inputs.planning.source_root.join(path).join("Cargo.toml"))
    } else {
        native_dependency_source(
            inputs.name,
            inputs.value,
            inputs.planning.registry_sources,
            inputs.planning.git_sources,
        )
        .map_err(|err| {
            native_blocker(NativePackageBlockerInputs {
                package_id: inputs.planning.package_id.clone(),
                class: err.class,
                message: &err.message,
            })
        })?
        .map(PathBuf::from)
    };
    let Some(path) = manifest_path else {
        if !is_optional {
            return Err(native_blocker(NativePackageBlockerInputs {
                package_id: inputs.planning.package_id.clone(),
                class: "unsupported-target-cfg-dependency",
                message: &format!(
                    "target cfg dependency `{}` is outside the bounded path, declared-registry, or captured-git dependency fragment",
                    inputs.name
                ),
            }));
        }
        return Ok(None);
    };
    if !path.is_file() {
        return Err(native_blocker(NativePackageBlockerInputs {
            package_id: inputs.planning.package_id.clone(),
            class: "missing-target-cfg-dependency-manifest",
            message: &format!("target cfg dependency `{}` manifest {} is not readable", inputs.name, path.display()),
        }));
    }
    Ok(Some(path))
}

pub(super) fn native_target_cfg_dependency(
    inputs: NativeTargetCfgDependencyInputs<'_>,
) -> Result<(NativeTargetCfgDependencySummary, Option<NativePathDependencySummary>), NativePackagePlanningBlocker> {
    debug_assert!(!inputs.cfg_expr.is_empty());
    debug_assert!(!inputs.name.is_empty());
    let is_optional = dependency_optional(inputs.value);
    let eligibility = mantle_rust_plan_core::classify_native_dependency_from_selected_cfg(
        inputs.is_cfg_selected,
        inputs.name,
        is_optional,
        inputs.planning.feature_defs,
        inputs.planning.selected_features,
    );
    let manifest_path = if eligibility.is_dependency_selected {
        resolve_target_cfg_dependency_manifest(&inputs, is_optional)?
    } else {
        None
    };
    let is_dependency_selected = eligibility.is_dependency_selected && manifest_path.is_some();
    let normalized_manifest_path = manifest_path.as_ref().map(|path| normalize_path_string(path));
    let cfg_selection = if inputs.is_cfg_selected {
        mantle_rust_plan_core::TargetCfgSelection::Selected
    } else {
        mantle_rust_plan_core::TargetCfgSelection::NotSelected
    };
    let decision = mantle_rust_plan_core::classify_target_cfg_dependency(is_dependency_selected, cfg_selection);
    let fact = NativeTargetCfgDependencySummary {
        cfg: inputs.cfg_expr.to_string(),
        active_target: inputs.planning.active_target.to_string(),
        decision: decision.to_string(),
        name: inputs.name.to_string(),
        manifest_path: normalized_manifest_path.clone(),
        blocker_class: None,
    };
    let selected = normalized_manifest_path.filter(|_path| is_dependency_selected).map(|manifest_path| {
        NativePathDependencySummary {
            name: inputs.name.to_string(),
            manifest_path,
        }
    });
    Ok((fact, selected))
}

pub(super) fn native_target_cfg_dependencies(
    inputs: NativeTargetCfgDependenciesInputs<'_>,
) -> Result<(Vec<NativeTargetCfgDependencySummary>, Vec<NativePathDependencySummary>), NativePackagePlanningBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut cfg_facts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut selected_dependencies = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for (cfg_expr, target) in inputs.target_tables {
        let is_cfg_selected =
            mantle_rust_plan_core::evaluate_supported_target_cfg(mantle_rust_plan_core::NativeCfgEvaluationRequest {
                expression: cfg_expr,
                active_target: inputs.active_target,
            })
            .ok_or_else(|| {
                native_blocker(NativePackageBlockerInputs {
                    package_id: inputs.package_id.clone(),
                    class: "unsupported-target-cfg-surface",
                    message: &format!("target cfg `{cfg_expr}` is outside the bounded native target-cfg fragment"),
                })
            })?;
        for (name, value) in &target.dependencies {
            let (fact, selected) = native_target_cfg_dependency(NativeTargetCfgDependencyInputs {
                planning: &inputs,
                cfg_expr,
                is_cfg_selected,
                name,
                value,
            })?;
            cfg_facts.push(fact);
            selected_dependencies.extend(selected);
        }
    }
    cfg_facts.sort();
    cfg_facts.dedup();
    selected_dependencies.sort();
    selected_dependencies.dedup();
    Ok((cfg_facts, selected_dependencies))
}

pub(super) fn active_rust_target(options: &RustPlanOptions) -> String {
    options.targets.first().cloned().unwrap_or_else(|| options.host_triple.clone())
}

pub(super) fn selected_triple_for_execution_kind(execution_kind: &str, options: &RustPlanOptions) -> String {
    debug_assert!(!execution_kind.is_empty());
    let host = &options.host_triple;
    let target = options.targets.first().map(String::as_str).unwrap_or(host);
    mantle_rust_plan_core::select_native_execution_triple(execution_kind, mantle_rust_plan_core::NativeHostTarget {
        host,
        target,
    })
    .to_string()
}

pub(crate) fn host_target_triple() -> String {
    format!("{}-unknown-{}-gnu", std::env::consts::ARCH, match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    })
}

pub(super) fn build_script_profile_env(profile: &str, dual_use: bool) -> BTreeMap<String, String> {
    debug_assert!(!profile.is_empty());
    let Ok(policy) = resolve_build_override_policy(profile, dual_use) else {
        return BTreeMap::new();
    };
    let is_valid = validate_build_override_environment(profile, Some(dual_use), &policy.environment).is_ok();
    debug_assert!(is_valid, "resolved Cargo build-override environment must validate");
    if is_valid { policy.environment } else { BTreeMap::new() }
}

pub(super) fn build_script_target_cfg_env(active_target: &str) -> BTreeMap<String, String> {
    debug_assert!(!active_target.is_empty());
    let target = mantle_rust_plan_core::classify_native_target_triple(active_target);
    let mut env = BTreeMap::from([
        (CARGO_CFG_TARGET_ABI_ENV.to_string(), target.abi.to_string()),
        (CARGO_CFG_TARGET_ARCH_ENV.to_string(), target.arch.to_string()),
        (CARGO_CFG_TARGET_ENDIAN_ENV.to_string(), target.endian.to_string()),
        (CARGO_CFG_TARGET_ENV_ENV.to_string(), target.env.to_string()),
        (CARGO_CFG_TARGET_FAMILY_ENV.to_string(), target.family.to_string()),
        (CARGO_CFG_TARGET_FEATURE_ENV.to_string(), target.features.to_string()),
        (CARGO_CFG_TARGET_OS_ENV.to_string(), target.os.to_string()),
        (CARGO_CFG_TARGET_POINTER_WIDTH_ENV.to_string(), target.pointer_width.to_string()),
        (CARGO_CFG_TARGET_VENDOR_ENV.to_string(), target.vendor.to_string()),
    ]);
    if target.is_unix {
        env.insert(CARGO_CFG_UNIX_ENV.to_string(), String::new());
    }
    if target.os == "windows" {
        env.insert(CARGO_CFG_WINDOWS_ENV.to_string(), String::new());
    }
    debug_assert!(env.contains_key(CARGO_CFG_TARGET_ARCH_ENV));
    debug_assert!(env.contains_key(CARGO_CFG_TARGET_POINTER_WIDTH_ENV));
    env
}

pub(super) fn native_dependency_source<'a>(
    dependency_name: &str,
    value: &toml::Value,
    native_registry_source_planning: &'a NativeRegistrySourcePlanningSummary,
    native_git_source_planning: &'a NativeGitSourcePlanningSummary,
) -> Result<Option<&'a str>, DependencySourceResolutionError> {
    if dependency_git_url(value).is_some() {
        return git_dependency_source(dependency_name, value, native_git_source_planning)
            .map(|source| Some(source.manifest_path.as_str()));
    }
    registry_dependency_source(dependency_name, value, native_registry_source_planning)
        .map(|source| source.map(|source| source.manifest_path.as_str()))
}

pub(super) fn registry_dependency_source<'a>(
    dependency_name: &str,
    value: &toml::Value,
    native_registry_source_planning: &'a NativeRegistrySourcePlanningSummary,
) -> Result<Option<&'a NativeRegistrySourceSummary>, DependencySourceResolutionError> {
    debug_assert!(!dependency_name.is_empty());
    if !native_registry_source_planning.ready {
        return Ok(None);
    }
    let package_name = dependency_package_name(dependency_name, value);
    let candidates = native_registry_source_planning
        .sources
        .iter()
        .filter(|source| source.name == package_name)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(None);
    }
    if let Some(version_req) = dependency_version(value).map(str::trim).filter(|version| !version.is_empty()) {
        let normalized_req = dependency_exact_version(version_req);
        let matching = candidates
            .iter()
            .copied()
            .filter(|source| {
                registry_version_req_matches(RegistryVersionMatchInputs {
                    requirement: version_req,
                    source_version: &source.version,
                })
            })
            .collect::<Vec<_>>();
        if let Some(selected) = newest_registry_source(matching.as_slice()) {
            return Ok(Some(selected));
        }
        if version_req.starts_with('=') && candidates.len() > 1 {
            return Err(dependency_source_error(
                "missing-registry-dependency-version",
                format!(
                    "registry dependency `{dependency_name}` requested `{package_name}` version `{normalized_req}` but available versions are {}",
                    registry_candidate_versions(&candidates)
                ),
            ));
        }
    }
    Ok(Some(candidates[0]))
}

pub(super) fn dependency_exact_version(version_req: &str) -> &str {
    debug_assert!(!version_req.trim().is_empty());
    version_req.strip_prefix('=').map(str::trim).unwrap_or(version_req.trim())
}

pub(super) struct RegistryVersionMatchInputs<'a> {
    pub(super) requirement: &'a str,
    pub(super) source_version: &'a str,
}

pub(super) fn registry_version_req_matches(inputs: RegistryVersionMatchInputs<'_>) -> bool {
    let RegistryVersionMatchInputs {
        requirement: version_req,
        source_version,
    } = inputs;
    debug_assert!(!version_req.trim().is_empty());
    debug_assert!(!source_version.is_empty());
    let normalized_req = dependency_exact_version(version_req);
    if normalized_req == source_version {
        return true;
    }
    if version_req.trim().starts_with('=') {
        return false;
    }
    if let Some(matches) = registry_semver_range_req_matches(RegistryVersionMatchInputs {
        requirement: normalized_req,
        source_version,
    }) {
        return matches;
    }
    if let Some(matches) = registry_semver_caret_req_matches(RegistryVersionMatchInputs {
        requirement: normalized_req,
        source_version,
    }) {
        return matches;
    }
    registry_version_prefix_matches(RegistryVersionMatchInputs {
        requirement: normalized_req,
        source_version,
    })
}

pub(super) fn newest_registry_source<'a>(
    sources: &[&'a NativeRegistrySourceSummary],
) -> Option<&'a NativeRegistrySourceSummary> {
    sources
        .iter()
        .copied()
        .max_by(|left, right| semver_sort_key(&left.version).cmp(&semver_sort_key(&right.version)))
}

pub(super) fn semver_sort_key(version: &str) -> (u32, u32, u32) {
    semver_components(version)
        .map(|version| (version.major, version.minor, version.patch))
        .unwrap_or((0, 0, 0))
}

pub(super) fn registry_semver_range_req_matches(inputs: RegistryVersionMatchInputs<'_>) -> Option<bool> {
    let RegistryVersionMatchInputs {
        requirement: version_req,
        source_version,
    } = inputs;
    if !version_req.contains(',') && !version_req.contains('<') && !version_req.contains('>') {
        return None;
    }
    let source = semver_components(source_version)?;
    let mut has_comparator = false;
    for comparator in version_req.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        has_comparator = true;
        if !semver_comparator_matches(comparator, source)? {
            return Some(false);
        }
    }
    Some(has_comparator)
}

pub(super) fn semver_comparator_matches(comparator: &str, source: SemverComponents) -> Option<bool> {
    const SEMVER_COMPARATORS: &[&str] = &[">=", "<=", ">", "<", "="];
    let (operator, version) = SEMVER_COMPARATORS
        .iter()
        .find_map(|operator| comparator.strip_prefix(operator).map(|version| (*operator, version.trim())))?;
    let required = semver_components(version)?;
    let source_key = (source.major, source.minor, source.patch);
    let required_key = (required.major, required.minor, required.patch);
    Some(match operator {
        ">=" => source_key >= required_key,
        "<=" => source_key <= required_key,
        ">" => source_key > required_key,
        "<" => source_key < required_key,
        "=" => source_key == required_key,
        _ => false,
    })
}

pub(super) fn registry_semver_caret_req_matches(inputs: RegistryVersionMatchInputs<'_>) -> Option<bool> {
    let RegistryVersionMatchInputs {
        requirement: version_req,
        source_version,
    } = inputs;
    let req = semver_components(version_req)?;
    let source = semver_components(source_version)?;
    if !semver_source_meets_lower_bound(req, source) {
        return Some(false);
    }
    if req.major > 0 {
        return Some(source.major == req.major);
    }
    if req.minor > 0 {
        return Some(source.major == 0 && source.minor == req.minor);
    }
    Some(source.major == 0 && source.minor == 0 && source.patch == req.patch)
}

#[derive(Clone, Copy)]
pub(super) struct SemverComponents {
    pub(super) major: u32,
    pub(super) minor: u32,
    pub(super) patch: u32,
}

pub(super) fn semver_components(version: &str) -> Option<SemverComponents> {
    const SEMVER_MAJOR_INDEX: usize = 0;
    const SEMVER_MINOR_INDEX: usize = 1;
    const SEMVER_PATCH_INDEX: usize = 2;
    let core = version.split(['-', '+']).next()?;
    let parts = core.split('.').collect::<Vec<_>>();
    let major = parts.get(SEMVER_MAJOR_INDEX)?.parse::<u32>().ok()?;
    let minor = parts.get(SEMVER_MINOR_INDEX).and_then(|part| part.parse::<u32>().ok()).unwrap_or(0);
    let patch = parts.get(SEMVER_PATCH_INDEX).and_then(|part| part.parse::<u32>().ok()).unwrap_or(0);
    Some(SemverComponents { major, minor, patch })
}

pub(super) fn semver_source_meets_lower_bound(req: SemverComponents, source: SemverComponents) -> bool {
    (source.major, source.minor, source.patch) >= (req.major, req.minor, req.patch)
}

pub(super) fn registry_version_prefix_matches(inputs: RegistryVersionMatchInputs<'_>) -> bool {
    let RegistryVersionMatchInputs {
        requirement: version_prefix,
        source_version,
    } = inputs;
    debug_assert!(!version_prefix.is_empty());
    debug_assert!(!source_version.is_empty());
    let Some(suffix) = source_version.strip_prefix(version_prefix) else {
        return false;
    };
    suffix.starts_with('.') || suffix.starts_with('-') || suffix.starts_with('+')
}

pub(super) fn registry_candidate_versions(candidates: &[&NativeRegistrySourceSummary]) -> String {
    debug_assert!(!candidates.is_empty());
    let mut versions = candidates.iter().map(|source| source.version.clone()).collect::<Vec<_>>();
    versions.sort();
    versions.dedup();
    versions.join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DependencySourceResolutionError {
    pub(super) class: &'static str,
    pub(super) message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitDependencySelector<'a> {
    pub(super) package_name: &'a str,
    pub(super) package_version: Option<&'a str>,
    pub(super) normalized_url: &'a str,
    pub(super) reference: Option<GitDependencyReference<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GitDependencyReference<'a> {
    Revision(&'a str),
    Tag(&'a str),
    Branch(&'a str),
}

pub(super) fn git_dependency_source<'a>(
    dependency_name: &str,
    value: &toml::Value,
    native_git_source_planning: &'a NativeGitSourcePlanningSummary,
) -> Result<&'a NativeGitSourceSummary, DependencySourceResolutionError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if !native_git_source_planning.ready {
        return Err(dependency_source_error(
            "native-git-source-planning-blocked",
            "native git source facts are not ready for dependency resolution",
        ));
    }
    let selector = git_dependency_selector(dependency_name, value)?;
    let identity_matches = native_git_source_planning
        .sources
        .iter()
        .filter(|source| git_source_identity_matches(source, &selector))
        .collect::<Vec<_>>();
    if identity_matches.is_empty() {
        return Err(dependency_source_error(
            "missing-captured-git-source-fact",
            format!(
                "git dependency `{dependency_name}` has no captured source fact for package `{}` at {}",
                selector.package_name, selector.normalized_url
            ),
        ));
    }
    let reference_matches = identity_matches
        .iter()
        .copied()
        .filter(|source| git_source_reference_matches(source, &selector))
        .collect::<Vec<_>>();
    if reference_matches.is_empty() {
        return Err(dependency_source_error(
            "git-dependency-reference-mismatch",
            format!(
                "git dependency `{dependency_name}` requested source identity not present in captured source facts"
            ),
        ));
    }
    if reference_matches.len() != 1 {
        return Err(dependency_source_error(
            "ambiguous-captured-git-source-fact",
            format!(
                "git dependency `{dependency_name}` matches multiple captured source facts; add an exact rev, tag, branch, or package version"
            ),
        ));
    }
    Ok(reference_matches[0])
}

pub(super) fn dependency_git_url(value: &toml::Value) -> Option<&str> {
    value.as_table()?.get("git")?.as_str()
}

pub(super) fn dependency_version(value: &toml::Value) -> Option<&str> {
    value.as_str().or_else(|| value.as_table()?.get("version")?.as_str())
}

pub(super) fn git_dependency_selector<'a>(
    dependency_name: &'a str,
    value: &'a toml::Value,
) -> Result<GitDependencySelector<'a>, DependencySourceResolutionError> {
    let package_name = dependency_package_name(dependency_name, value);
    let package_version = dependency_version(value);
    let git_url = dependency_git_url(value).ok_or_else(|| {
        dependency_source_error("missing-git-dependency-url", format!("dependency `{dependency_name}` has no git URL"))
    })?;
    Ok(GitDependencySelector {
        package_name,
        package_version,
        normalized_url: normalized_git_dependency_url(git_url),
        reference: git_dependency_reference(value)?,
    })
}

pub(super) fn git_dependency_reference<'a>(
    value: &'a toml::Value,
) -> Result<Option<GitDependencyReference<'a>>, DependencySourceResolutionError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some(table) = value.as_table() else {
        return Ok(None);
    };
    let mut references = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if let Some(rev) = table.get("rev").and_then(toml::Value::as_str) {
        references.push(GitDependencyReference::Revision(rev));
    }
    if let Some(tag) = table.get("tag").and_then(toml::Value::as_str) {
        references.push(GitDependencyReference::Tag(tag));
    }
    if let Some(branch) = table.get("branch").and_then(toml::Value::as_str) {
        references.push(GitDependencyReference::Branch(branch));
    }
    if references.len() > 1 {
        return Err(dependency_source_error(
            "unsupported-git-dependency-reference",
            "git dependency declares multiple ref selectors; expected exactly one of rev, tag, or branch",
        ));
    }
    Ok(references.into_iter().next())
}

pub(super) fn git_source_identity_matches(
    source: &NativeGitSourceSummary,
    selector: &GitDependencySelector<'_>,
) -> bool {
    if source.name != selector.package_name {
        return false;
    }
    // A declared edge version is a requirement, not an identity. Only an exact
    // `=x` requirement can narrow the captured fact; a bare or range
    // requirement leaves identity bound by name, URL and the selected
    // revision, exactly as Cargo treats these git requirements.
    if let Some(package_version) = selector.package_version
        && package_version.starts_with('=')
        && source.version != dependency_exact_version(package_version)
    {
        return false;
    }
    normalized_git_source_url(&source.source) == Some(selector.normalized_url)
}

pub(super) fn git_source_reference_matches(
    source: &NativeGitSourceSummary,
    selector: &GitDependencySelector<'_>,
) -> bool {
    match &selector.reference {
        None => true,
        Some(GitDependencyReference::Revision(rev)) => source.resolved_revision == *rev,
        Some(GitDependencyReference::Tag(tag)) => {
            git_source_query_value(GitSourceQueryInputs {
                source: &source.source,
                key: "tag",
            }) == Some(*tag)
        }
        Some(GitDependencyReference::Branch(branch)) => {
            git_source_query_value(GitSourceQueryInputs {
                source: &source.source,
                key: "branch",
            }) == Some(*branch)
        }
    }
}

pub(super) struct GitSourceQueryInputs<'a, 'b> {
    pub(super) source: &'a str,
    pub(super) key: &'b str,
}

pub(super) fn git_source_query_value<'a>(inputs: GitSourceQueryInputs<'a, '_>) -> Option<&'a str> {
    let GitSourceQueryInputs { source, key } = inputs;
    let without_prefix = source.strip_prefix("git+")?;
    let without_revision = without_prefix.split_once('#').map(|(prefix, _)| prefix).unwrap_or(without_prefix);
    let (_, query) = without_revision.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (candidate_key, value) = pair.split_once('=')?;
        (candidate_key == key).then_some(value)
    })
}

pub(super) fn dependency_source_error(
    class: &'static str,
    message: impl Into<String>,
) -> DependencySourceResolutionError {
    DependencySourceResolutionError {
        class,
        message: message.into(),
    }
}

pub(super) fn normalized_git_dependency_url(url: &str) -> &str {
    url.split_once('?').map(|(prefix, _)| prefix).unwrap_or(url)
}

pub(super) fn normalized_git_source_url(source: &str) -> Option<&str> {
    let without_prefix = source.strip_prefix("git+")?;
    let without_revision = without_prefix.split_once('#').map(|(prefix, _)| prefix).unwrap_or(without_prefix);
    Some(normalized_git_dependency_url(without_revision))
}

pub(super) fn dependency_path(value: &toml::Value) -> Option<&str> {
    value.as_table()?.get("path")?.as_str()
}

pub(super) fn selected_package_ids_from_unit_graph(unit_graph: &Value) -> BTreeSet<String> {
    unit_graph
        .get("units")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|unit| unit.get("pkg_id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

pub(super) fn selected_features_by_package_from_unit_graph(unit_graph: &Value) -> BTreeMap<String, Vec<String>> {
    let mut features_by_package = BTreeMap::<String, BTreeSet<String>>::new();
    let Some(units) = unit_graph.get("units").and_then(Value::as_array) else {
        return BTreeMap::new();
    };
    for unit in units {
        let Some(package_id) = unit.get("pkg_id").and_then(Value::as_str) else {
            continue;
        };
        let entry = features_by_package.entry(package_id.to_string()).or_default();
        for feature in unit_string_array(unit, "features") {
            entry.insert(feature);
        }
    }
    features_by_package
        .into_iter()
        .map(|(package_id, features)| (package_id, features.into_iter().collect()))
        .collect()
}

pub(super) fn native_selected_features(
    options: &RustPlanOptions,
    feature_defs: &BTreeMap<String, Vec<String>>,
    optional_dependencies: &BTreeSet<String>,
) -> Vec<String> {
    resolve_native_features(NativeFeatureResolutionRequest {
        feature_defs: feature_defs.clone(),
        optional_dependencies: optional_dependencies.clone(),
        explicit_features: options.features.clone(),
        all_features: options.all_features,
        no_default_features: options.no_default_features,
    })
    .selected_features
}

pub(super) fn resolve_native_features(
    request: NativeFeatureResolutionRequest,
) -> mantle_rust_plan_core::NativeFeatureSelection {
    // Manifest parsing remains in this adapter. The bounded fixed point,
    // feature grammar, optional dependencies and blocker classification live
    // entirely in the pure core.
    let facts = mantle_rust_plan_core::NativeFeatureSelectionRequest {
        feature_definitions: request
            .feature_defs
            .into_iter()
            .map(|(name, entries)| mantle_rust_plan_core::NativeFeatureDefinition { name, entries })
            .collect(),
        optional_dependencies: request.optional_dependencies.into_iter().collect(),
        explicit_features: request.explicit_features,
        all_features: request.all_features,
        no_default_features: request.no_default_features,
    };
    mantle_rust_plan_core::resolve_native_feature_selection(&facts)
}

pub(super) fn compare_native_packages_to_cargo(
    native_packages: &[NativePackagePlanningSummary],
    all_cargo_packages: &[CargoPackage],
    required_cargo_packages: &[&CargoPackage],
    blockers: &mut Vec<NativePackagePlanningBlocker>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    for native in native_packages {
        let Some(cargo) = all_cargo_packages.iter().find(|package| {
            package.id == native.package_id
                || manifest_paths_same(&package.manifest_path, Path::new(&native.manifest_path))
        }) else {
            blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(native.package_id.clone()),
                class: "cargo-oracle-missing-package",
                message: "native package has no matching Cargo oracle workspace package",
            }));
            continue;
        };
        if native.name != cargo.name || native.version != cargo.version {
            blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(native.package_id.clone()),
                class: "cargo-oracle-package-identity-mismatch",
                message: "native package identity differs from Cargo oracle",
            }));
        }
    }
    for cargo in required_cargo_packages {
        if !native_packages.iter().any(|native| {
            native.package_id == cargo.id || manifest_paths_same(&native.manifest_path, Path::new(&cargo.manifest_path))
        }) {
            blockers.push(native_blocker(NativePackageBlockerInputs {
                package_id: Some(cargo.id.clone()),
                class: "native-missing-cargo-package",
                message: "Cargo oracle workspace package is absent from native planning fragment",
            }));
        }
    }
}

pub(super) fn manifest_paths_same(left: &str, right: &Path) -> bool {
    let left_path = Path::new(left);
    let left_normalized = left_path.canonicalize().unwrap_or_else(|_| left_path.to_path_buf());
    let right_normalized = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    left_normalized == right_normalized
}

pub(super) struct CargoPathPackageIdInputs<'a> {
    pub(super) name: &'a str,
    pub(super) version: &'a str,
}

pub(super) fn cargo_path_package_id(inputs: CargoPathPackageIdInputs<'_>) -> String {
    format!("path+native#{}@{}", inputs.name, inputs.version)
}

pub(super) struct NativePackageBlockerInputs<'a> {
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn native_blocker(inputs: NativePackageBlockerInputs<'_>) -> NativePackagePlanningBlocker {
    NativePackagePlanningBlocker {
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
    }
}

pub(super) fn cargo_package_target_oracle_digest(
    cargo_packages: &[CargoPackage],
    workspace_members: &[String],
) -> Result<String, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    #[derive(Serialize)]
    struct HashableTarget<'a> {
        name: &'a str,
        kind: &'a [String],
        src_path: &'a str,
    }
    #[derive(Serialize)]
    struct HashablePackage<'a> {
        id: &'a str,
        name: &'a str,
        version: &'a str,
        manifest_path: &'a str,
        targets: Vec<HashableTarget<'a>>,
        features: &'a BTreeMap<String, Vec<String>>,
    }
    let workspace_member_set: BTreeSet<&str> = workspace_members.iter().map(String::as_str).collect();
    let mut packages = cargo_packages
        .iter()
        .filter(|package| workspace_member_set.contains(package.id.as_str()))
        .map(|package| HashablePackage {
            id: &package.id,
            name: &package.name,
            version: &package.version,
            manifest_path: &package.manifest_path,
            targets: package
                .targets
                .iter()
                .map(|target| HashableTarget {
                    name: &target.name,
                    kind: &target.kind,
                    src_path: &target.src_path,
                })
                .collect(),
            features: &package.features,
        })
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.id.cmp(right.id));
    let canonical = serde_json::to_vec(&packages)
        .map_err(|err| RunError::Internal(format!("canonicalizing Cargo oracle target facts: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_package_target_digest(
    packages: &[NativePackagePlanningSummary],
    blockers: &[NativePackagePlanningBlocker],
    comparison_status: &str,
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        comparison_status: &'a str,
        packages: &'a [NativePackagePlanningSummary],
        blockers: &'a [NativePackagePlanningBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        comparison_status,
        packages,
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native Rust package/target planning fragment: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}
