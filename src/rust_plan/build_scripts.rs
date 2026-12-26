#![forbid(unsafe_code)]

//! Produced artifact binding, build-script child environment synthesis, admitted build-script
//! execution, and Cargo metadata directive validation.

use super::*;

#[derive(Debug, Clone, Default)]
pub(super) struct ProducedArtifactIndex {
    pub(super) by_unit_id: BTreeMap<String, PathBuf>,
    pub(super) by_package: BTreeMap<String, Vec<ProducedPackageArtifact>>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ProducedHostArtifactIndex {
    pub(super) by_unit_id: BTreeMap<String, PathBuf>,
    pub(super) by_package: BTreeMap<String, Vec<ProducedHostPackageArtifact>>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ProducedBuildScriptMetadataIndex {
    pub(super) by_unit_id: BTreeMap<String, BuildScriptMetadataSummary>,
    pub(super) by_package: BTreeMap<String, Vec<ProducedBuildScriptMetadata>>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct BuildScriptMetadataProducerIndex {
    pub(super) by_unit_id: BTreeMap<String, usize>,
    pub(super) by_package: BTreeMap<String, Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProducedPackageArtifact {
    pub(super) unit_id: String,
    pub(super) target_kind: String,
    pub(super) crate_name: String,
    pub(super) path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProducedHostPackageArtifact {
    pub(super) unit_id: String,
    pub(super) target_name: String,
    pub(super) target_kind: String,
    pub(super) path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProducedBuildScriptMetadata {
    pub(super) unit_id: String,
    pub(super) target_name: String,
    pub(super) metadata: BuildScriptMetadataSummary,
}

impl ProducedArtifactIndex {
    pub(super) fn record_unit(&mut self, unit: &RustUnitDerivationSummary, path: PathBuf) {
        debug_assert!(!unit.unit_id.is_empty());
        debug_assert!(!unit.package_id.is_empty());
        debug_assert!(!unit.target_name.is_empty());
        let artifact = ProducedPackageArtifact {
            unit_id: unit.unit_id.clone(),
            target_kind: unit.target_kind.clone(),
            crate_name: rustc_crate_name_from_args(&unit.derivation.args)
                .unwrap_or_else(|| rust_crate_name(&unit.target_name)),
            path: path.clone(),
        };
        self.by_unit_id.insert(unit.unit_id.clone(), path.clone());
        let package_artifacts = self.by_package.entry(unit.package_id.clone()).or_default();
        package_artifacts.retain(|candidate| candidate.unit_id != artifact.unit_id);
        package_artifacts.push(artifact);
        package_artifacts.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    }

    pub(super) fn extend_from(&mut self, other: &ProducedArtifactIndex) {
        for (unit_id, path) in &other.by_unit_id {
            self.by_unit_id.insert(unit_id.clone(), path.clone());
        }
        for (package_id, artifacts) in &other.by_package {
            let package_artifacts = self.by_package.entry(package_id.clone()).or_default();
            for artifact in artifacts {
                package_artifacts.retain(|candidate| candidate.unit_id != artifact.unit_id);
                package_artifacts.push(artifact.clone());
            }
            package_artifacts.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
        }
    }
}

impl ProducedHostArtifactIndex {
    pub(super) fn record_unit(&mut self, unit: &RustUnitDerivationSummary, path: PathBuf) {
        debug_assert!(!unit.unit_id.is_empty());
        debug_assert!(!unit.package_id.is_empty());
        debug_assert!(is_supported_host_unit(unit));
        let artifact = ProducedHostPackageArtifact {
            unit_id: unit.unit_id.clone(),
            target_name: unit.target_name.clone(),
            target_kind: unit.target_kind.clone(),
            path: path.clone(),
        };
        self.by_unit_id.insert(unit.unit_id.clone(), path);
        let package_artifacts = self.by_package.entry(unit.package_id.clone()).or_default();
        package_artifacts.retain(|candidate| candidate.unit_id != artifact.unit_id);
        package_artifacts.push(artifact);
        package_artifacts.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    }
}

impl ProducedBuildScriptMetadataIndex {
    pub(super) fn record_unit(&mut self, unit: &RustUnitDerivationSummary, metadata: BuildScriptMetadataSummary) {
        debug_assert!(!unit.unit_id.is_empty());
        debug_assert!(!unit.package_id.is_empty());
        debug_assert_eq!(unit.target_kind, "custom-build");
        let produced = ProducedBuildScriptMetadata {
            unit_id: unit.unit_id.clone(),
            target_name: build_script_alias_name(unit),
            metadata: metadata.clone(),
        };
        self.by_unit_id.insert(unit.unit_id.clone(), metadata);
        let package_metadata = self.by_package.entry(unit.package_id.clone()).or_default();
        package_metadata.retain(|candidate| candidate.unit_id != produced.unit_id);
        package_metadata.push(produced);
        package_metadata.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    }
}

pub(super) fn bind_all_dependency_artifacts(
    unit: &RustUnitDerivationSummary,
    produced_artifacts: &BTreeMap<String, PathBuf>,
) -> Result<RustUnitDerivationSummary, RunError> {
    let mut bound = unit.clone();
    for dependency in &unit.dependency_artifacts {
        if Path::new(&dependency.artifact).is_file() {
            continue;
        }
        let produced_artifact = produced_artifacts.get(&dependency.package_id).ok_or_else(|| {
            RunError::Internal(format!(
                "unit {} reached execution before dependency package {} was produced",
                unit.unit_id, dependency.package_id
            ))
        })?;
        bound = bind_dependency_artifact(&bound, dependency, produced_artifact)?;
    }
    append_dependency_search_paths(&mut bound, produced_artifacts);
    Ok(bound)
}

pub(super) fn bind_all_dependency_artifacts_with_index(
    unit: &RustUnitDerivationSummary,
    produced_artifacts: &ProducedArtifactIndex,
) -> Result<RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    let mut bound = unit.clone();
    for dependency in &unit.dependency_artifacts {
        if Path::new(&dependency.artifact).is_file() {
            continue;
        }
        let produced_artifact = select_produced_dependency_artifact(unit, dependency, produced_artifacts)?;
        bound = bind_dependency_artifact(&bound, dependency, produced_artifact).map_err(|err| {
            RustUnitExecutionBlocker {
                class: "dependency-binding-failed".to_string(),
                message: err.to_string(),
            }
        })?;
    }
    Ok(bound)
}

pub(super) fn select_produced_dependency_artifact<'a>(
    unit: &RustUnitDerivationSummary,
    dependency: &RustDependencyArtifact,
    produced_artifacts: &'a ProducedArtifactIndex,
) -> Result<&'a Path, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &dependency.producer_unit_id {
        return produced_artifacts.by_unit_id.get(producer_unit_id).map(PathBuf::as_path).ok_or_else(|| {
            RustUnitExecutionBlocker {
                class: "missing-dependency-producer".to_string(),
                message: format!(
                    "unit {} reached execution before selected dependency producer unit {} was produced",
                    unit.unit_id, producer_unit_id
                ),
            }
        });
    }
    let candidates = produced_artifacts
        .by_package
        .get(&dependency.package_id)
        .map(|artifacts| matching_produced_dependency_artifacts(artifacts, dependency))
        .unwrap_or_default();
    match candidates.as_slice() {
        [] => Err(RustUnitExecutionBlocker {
            class: "missing-dependency-producer".to_string(),
            message: format!(
                "unit {} reached execution before dependency package {} was produced",
                unit.unit_id, dependency.package_id
            ),
        }),
        [candidate] => Ok(candidate.path.as_path()),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-dependency-producer".to_string(),
            message: format!(
                "unit {} dependency {} has {} package-only producer candidates for package {}",
                unit.unit_id,
                dependency.name,
                candidates.len(),
                dependency.package_id
            ),
        }),
    }
}

pub(super) fn matching_produced_dependency_artifacts<'a>(
    artifacts: &'a [ProducedPackageArtifact],
    dependency: &RustDependencyArtifact,
) -> Vec<&'a ProducedPackageArtifact> {
    let exact = artifacts.iter().filter(|artifact| artifact.crate_name == dependency.name).collect::<Vec<_>>();
    if !exact.is_empty() {
        return exact;
    }
    match artifacts {
        [single] => vec![single],
        _ => Vec::new(),
    }
}

pub(super) fn append_selected_dependency_search_paths(
    unit: &mut RustUnitDerivationSummary,
    graph: &UnitDerivationGraphSummary,
    produced_artifacts: &ProducedArtifactIndex,
) -> Result<(), RustUnitExecutionBlocker> {
    let search_artifacts = selected_dependency_search_artifacts(unit, graph, produced_artifacts)?;
    append_dependency_search_paths_from_paths(unit, search_artifacts.iter());
    Ok(())
}

pub(super) fn selected_dependency_search_artifacts(
    unit: &RustUnitDerivationSummary,
    graph: &UnitDerivationGraphSummary,
    produced_artifacts: &ProducedArtifactIndex,
) -> Result<Vec<PathBuf>, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut units_by_id = BTreeMap::new();
    for candidate in &graph.derivations {
        insert_btree_entry_with_bound(&mut units_by_id, candidate.unit_id.clone(), candidate, graph.derivations.len());
    }
    let mut stack = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for dependency in &unit.dependency_artifacts {
        stack.extend(dependency_producer_unit_ids(unit, dependency, produced_artifacts)?);
    }
    let mut visited = BTreeSet::new();
    let mut paths = BTreeSet::new();
    while let Some(unit_id) = stack.pop() {
        if !visited.insert(unit_id.clone()) {
            continue;
        }
        if visited.len() > graph.derivations.len() {
            return Err(RustUnitExecutionBlocker {
                class: "dependency-cycle".to_string(),
                message: format!("dependency search closure for unit {} exceeded graph size", unit.unit_id),
            });
        }
        if let Some(path) = produced_artifacts.by_unit_id.get(&unit_id) {
            paths.insert(path.clone());
        }
        let Some(producer) = units_by_id.get(&unit_id) else {
            continue;
        };
        for host_artifact in &producer.consumed_host_artifacts {
            if host_artifact.target_kind == "proc-macro"
                && let Some(path) = select_produced_host_search_artifact(unit, host_artifact, produced_artifacts)?
            {
                paths.insert(path);
            }
        }
        for dependency in &producer.dependency_artifacts {
            stack.extend(dependency_producer_unit_ids(unit, dependency, produced_artifacts)?);
        }
    }
    Ok(paths.into_iter().collect())
}

pub(super) fn select_produced_host_search_artifact(
    unit: &RustUnitDerivationSummary,
    host_artifact: &RustHostArtifact,
    produced_artifacts: &ProducedArtifactIndex,
) -> Result<Option<PathBuf>, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &host_artifact.producer_unit_id {
        return Ok(produced_artifacts.by_unit_id.get(producer_unit_id).cloned());
    }
    let candidates = produced_artifacts
        .by_package
        .get(&host_artifact.package_id)
        .map(|artifacts| {
            artifacts
                .iter()
                .filter(|artifact| artifact.target_kind == host_artifact.target_kind)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    match candidates.as_slice() {
        [] => Ok(None),
        [candidate] => Ok(Some(candidate.path.clone())),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-host-search-producer".to_string(),
            message: format!(
                "unit {} host artifact {} has {} package-only search candidates for package {}",
                unit.unit_id,
                host_artifact.target_kind,
                candidates.len(),
                host_artifact.package_id
            ),
        }),
    }
}

pub(super) fn dependency_producer_unit_ids(
    unit: &RustUnitDerivationSummary,
    dependency: &RustDependencyArtifact,
    produced_artifacts: &ProducedArtifactIndex,
) -> Result<Vec<String>, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &dependency.producer_unit_id {
        return Ok(vec![producer_unit_id.clone()]);
    }
    let candidates = produced_artifacts
        .by_package
        .get(&dependency.package_id)
        .map(|artifacts| matching_produced_dependency_artifacts(artifacts, dependency))
        .unwrap_or_default();
    match candidates.as_slice() {
        [] => Ok(Vec::new()),
        [candidate] => Ok(vec![candidate.unit_id.clone()]),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-dependency-producer".to_string(),
            message: format!(
                "unit {} dependency {} has {} package-only search candidates for package {}",
                unit.unit_id,
                dependency.name,
                candidates.len(),
                dependency.package_id
            ),
        }),
    }
}

#[cfg(test)]
pub(super) fn bind_target_unit_artifacts(
    unit: &RustUnitDerivationSummary,
    produced_host_artifacts: &BTreeMap<String, PathBuf>,
    produced_metadata: &BTreeMap<String, BuildScriptMetadataSummary>,
    produced_target_artifacts: &BTreeMap<String, PathBuf>,
    produced_proc_macro_artifacts: &BTreeMap<String, PathBuf>,
) -> Result<RustUnitDerivationSummary, RunError> {
    debug_assert!(is_supported_target_unit(unit));
    let mut executable_unit = bind_all_host_artifacts(unit, produced_host_artifacts)?;
    executable_unit = bind_all_build_script_metadata(&executable_unit, produced_metadata)?;
    if !executable_unit.dependency_artifacts.is_empty() {
        executable_unit = bind_all_dependency_artifacts(&executable_unit, produced_target_artifacts)?;
    }
    append_dependency_search_paths(&mut executable_unit, produced_proc_macro_artifacts);
    Ok(executable_unit)
}

#[cfg(test)]
pub(super) fn bind_all_host_artifacts(
    unit: &RustUnitDerivationSummary,
    produced_host_artifacts: &BTreeMap<String, PathBuf>,
) -> Result<RustUnitDerivationSummary, RunError> {
    let mut bound = unit.clone();
    for host_artifact in &unit.consumed_host_artifacts {
        let produced_artifact = produced_host_artifacts.get(&host_artifact.package_id).ok_or_else(|| {
            RunError::Internal(format!(
                "unit {} reached execution before host artifact package {} was produced",
                unit.unit_id, host_artifact.package_id
            ))
        })?;
        let produced_artifact_string = normalize_path_string(&rustc_artifact_path(produced_artifact));
        bind_host_artifact_material(&mut bound, host_artifact, &produced_artifact_string);
        let host_dependency_names = host_artifact_dependency_names(host_artifact);
        let host_crate_name = rust_crate_name(&host_artifact.target_name);
        let matching_dependencies = bound
            .dependency_artifacts
            .iter()
            .filter(|dependency| {
                dependency.package_id == host_artifact.package_id && host_dependency_names.contains(&dependency.name)
            })
            .cloned()
            .collect::<Vec<_>>();
        for dependency in matching_dependencies {
            bound = bind_dependency_artifact(&bound, &dependency, produced_artifact)?;
        }
        if host_artifact.target_kind == "proc-macro" {
            ensure_host_artifact_extern_arg(HostArtifactExternArgInputs {
                args: &mut bound.derivation.args,
                crate_name: &host_crate_name,
                produced_artifact: &produced_artifact_string,
            });
        }
    }
    refresh_rustc_args_digest(&mut bound);
    Ok(bound)
}

pub(super) fn bind_all_host_artifacts_with_index(
    unit: &RustUnitDerivationSummary,
    produced_host_artifacts: &ProducedHostArtifactIndex,
) -> Result<RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut bound = unit.clone();
    for host_artifact in &unit.consumed_host_artifacts {
        let produced_artifact = select_produced_host_artifact(unit, host_artifact, produced_host_artifacts)?;
        let produced_artifact_string = normalize_path_string(&rustc_artifact_path(produced_artifact));
        bind_host_artifact_material(&mut bound, host_artifact, &produced_artifact_string);
        let host_dependency_names = host_artifact_dependency_names(host_artifact);
        let host_crate_name = rust_crate_name(&host_artifact.target_name);
        let matching_dependencies = bound
            .dependency_artifacts
            .iter()
            .filter(|dependency| {
                dependency.package_id == host_artifact.package_id && host_dependency_names.contains(&dependency.name)
            })
            .cloned()
            .collect::<Vec<_>>();
        for dependency in matching_dependencies {
            bound = bind_dependency_artifact(&bound, &dependency, produced_artifact).map_err(|err| {
                RustUnitExecutionBlocker {
                    class: "host-dependency-binding-failed".to_string(),
                    message: err.to_string(),
                }
            })?;
        }
        if host_artifact.target_kind == "proc-macro" {
            ensure_host_artifact_extern_arg(HostArtifactExternArgInputs {
                args: &mut bound.derivation.args,
                crate_name: &host_crate_name,
                produced_artifact: &produced_artifact_string,
            });
        }
    }
    refresh_rustc_args_digest(&mut bound);
    Ok(bound)
}

pub(super) fn select_produced_host_artifact<'a>(
    unit: &RustUnitDerivationSummary,
    host_artifact: &RustHostArtifact,
    produced_host_artifacts: &'a ProducedHostArtifactIndex,
) -> Result<&'a Path, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(producer_unit_id) = &host_artifact.producer_unit_id {
        return produced_host_artifacts.by_unit_id.get(producer_unit_id).map(PathBuf::as_path).ok_or_else(|| {
            RustUnitExecutionBlocker {
                class: "missing-host-artifact-producer".to_string(),
                message: format!(
                    "unit {} reached execution before selected host producer unit {} was produced",
                    unit.unit_id, producer_unit_id
                ),
            }
        });
    }
    let candidates = produced_host_artifacts
        .by_package
        .get(&host_artifact.package_id)
        .map(|artifacts| {
            artifacts
                .iter()
                .filter(|artifact| artifact.target_kind == host_artifact.target_kind)
                .filter(|artifact| {
                    rust_crate_name(&artifact.target_name) == rust_crate_name(&host_artifact.target_name)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    match candidates.as_slice() {
        [] => Err(RustUnitExecutionBlocker {
            class: "missing-host-artifact-producer".to_string(),
            message: format!(
                "unit {} reached execution before host artifact package {} was produced",
                unit.unit_id, host_artifact.package_id
            ),
        }),
        [candidate] => Ok(candidate.path.as_path()),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-host-artifact-producer".to_string(),
            message: format!(
                "unit {} host artifact {} has {} package-only candidates for package {}",
                unit.unit_id,
                host_artifact.target_kind,
                candidates.len(),
                host_artifact.package_id
            ),
        }),
    }
}

pub(super) fn host_artifact_dependency_names(host_artifact: &RustHostArtifact) -> BTreeSet<String> {
    debug_assert!(!host_artifact.target_name.is_empty());
    debug_assert!(!host_artifact.target_kind.is_empty());
    let mut names = BTreeSet::from([rust_crate_name(&host_artifact.target_name)]);
    if host_artifact.target_kind == "custom-build" {
        names.insert(BUILD_SCRIPT_BUILD_CRATE_NAME.to_string());
        names.insert(BUILD_SCRIPT_MAIN_CRATE_NAME.to_string());
    }
    names
}

pub(super) fn bind_host_artifact_material(
    unit: &mut RustUnitDerivationSummary,
    host_artifact: &RustHostArtifact,
    produced_artifact: &str,
) {
    debug_assert!(!host_artifact.package_id.is_empty());
    debug_assert!(!host_artifact.artifact.is_empty());
    debug_assert!(!produced_artifact.is_empty());
    for artifact in &mut unit.consumed_host_artifacts {
        let is_artifact_identity_match = [
            artifact.package_id == host_artifact.package_id,
            artifact.target_name == host_artifact.target_name,
            artifact.target_kind == host_artifact.target_kind,
            artifact.artifact == host_artifact.artifact,
        ]
        .into_iter()
        .all(|is_match| is_match);
        if is_artifact_identity_match {
            artifact.artifact = produced_artifact.to_string();
        }
    }
    for input in &mut unit.derivation.inputs {
        if input == &host_artifact.artifact {
            *input = produced_artifact.to_string();
        }
    }
}

pub(super) struct HostArtifactExternArgInputs<'a> {
    pub(super) args: &'a mut Vec<String>,
    pub(super) crate_name: &'a str,
    pub(super) produced_artifact: &'a str,
}

pub(super) fn ensure_host_artifact_extern_arg(inputs: HostArtifactExternArgInputs<'_>) {
    let HostArtifactExternArgInputs {
        args,
        crate_name,
        produced_artifact,
    } = inputs;
    debug_assert!(!crate_name.is_empty());
    debug_assert!(!produced_artifact.is_empty());
    let extern_arg = format!("{crate_name}={produced_artifact}");
    if has_rustc_extern_arg(args, crate_name) {
        return;
    }
    args.push(RUSTC_EXTERN_FLAG.to_string());
    args.push(extern_arg);
}

pub(super) fn has_rustc_extern_arg(args: &[String], crate_name: &str) -> bool {
    debug_assert!(!crate_name.is_empty());
    let crate_prefix = format!("{crate_name}=");
    args.windows(RUSTC_EXTERN_ARG_PAIR_WIDTH)
        .any(|window| window[0] == RUSTC_EXTERN_FLAG && window[1].starts_with(&crate_prefix))
}

pub(super) fn refresh_rustc_args_digest(unit: &mut RustUnitDerivationSummary) {
    unit.rustc_args_digest_blake3 = blake3::hash(unit.derivation.args.join("\0").as_bytes()).to_hex().to_string();
}

pub(super) fn bind_all_build_script_metadata_with_index(
    unit: &RustUnitDerivationSummary,
    produced_metadata: &ProducedBuildScriptMetadataIndex,
) -> Result<RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    let mut bound = unit.clone();
    for metadata_dependency in &unit.metadata_dependencies {
        let metadata = select_produced_build_script_metadata(unit, metadata_dependency, produced_metadata)?;
        append_dep_metadata_env(&mut bound.derivation.env, metadata_dependency, &metadata);
    }
    for host_artifact in &unit.consumed_host_artifacts {
        if host_artifact.target_kind != "custom-build" {
            continue;
        }
        let metadata = select_produced_host_build_script_metadata(unit, host_artifact, produced_metadata)?;
        apply_build_script_metadata_to_unit(&mut bound, &metadata);
    }
    bound.rustc_args_digest_blake3 = blake3::hash(bound.derivation.args.join("\0").as_bytes()).to_hex().to_string();
    Ok(bound)
}

pub(super) fn select_produced_build_script_metadata(
    unit: &RustUnitDerivationSummary,
    metadata_dependency: &BuildScriptMetadataDependency,
    produced_metadata: &ProducedBuildScriptMetadataIndex,
) -> Result<BuildScriptMetadataSummary, RustUnitExecutionBlocker> {
    if let Some(producer_unit_id) = &metadata_dependency.producer_unit_id {
        return produced_metadata.by_unit_id.get(producer_unit_id).cloned().ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} reached execution before selected build-script metadata producer {} was produced",
                unit.unit_id, producer_unit_id
            ),
        });
    }
    select_package_build_script_metadata(unit, &metadata_dependency.package_id, produced_metadata)
}

pub(super) fn select_produced_host_build_script_metadata(
    unit: &RustUnitDerivationSummary,
    host_artifact: &RustHostArtifact,
    produced_metadata: &ProducedBuildScriptMetadataIndex,
) -> Result<BuildScriptMetadataSummary, RustUnitExecutionBlocker> {
    if let Some(producer_unit_id) = &host_artifact.producer_unit_id {
        return produced_metadata.by_unit_id.get(producer_unit_id).cloned().ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} reached execution before selected build-script metadata producer {} was produced",
                unit.unit_id, producer_unit_id
            ),
        });
    }
    select_package_build_script_metadata(unit, &host_artifact.package_id, produced_metadata)
}

pub(super) fn select_package_build_script_metadata(
    unit: &RustUnitDerivationSummary,
    package_id: &str,
    produced_metadata: &ProducedBuildScriptMetadataIndex,
) -> Result<BuildScriptMetadataSummary, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let candidates = produced_metadata.by_package.get(package_id).cloned().unwrap_or_default();
    let candidates = collapse_build_script_alias_metadata_candidates(candidates);
    match candidates.as_slice() {
        [] => Err(RustUnitExecutionBlocker {
            class: "missing-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} reached execution before build-script metadata package {} was produced",
                unit.unit_id, package_id
            ),
        }),
        [candidate] => Ok(candidate.metadata.clone()),
        _ => Err(RustUnitExecutionBlocker {
            class: "ambiguous-build-script-metadata-producer".to_string(),
            message: format!(
                "unit {} build-script metadata package {} has {} package-only candidates",
                unit.unit_id,
                package_id,
                candidates.len()
            ),
        }),
    }
}

pub(super) fn collapse_build_script_alias_metadata_candidates(
    candidates: Vec<ProducedBuildScriptMetadata>,
) -> Vec<ProducedBuildScriptMetadata> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut alias_candidates_by_name = BTreeMap::<String, Vec<ProducedBuildScriptMetadata>>::new();
    let mut collapsed = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for candidate in candidates {
        if is_build_script_target_alias(&candidate.target_name) {
            alias_candidates_by_name.entry(candidate.target_name.clone()).or_default().push(candidate);
        } else {
            collapsed.push(candidate);
        }
    }
    if should_collapse_build_script_alias_groups(&alias_candidates_by_name) {
        if let Some(preferred) = preferred_build_script_alias_metadata_candidate(&alias_candidates_by_name) {
            collapsed.push(preferred);
        }
    } else {
        collapsed.extend(alias_candidates_by_name.into_values().flatten());
    }
    collapsed.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    collapsed
}

pub(super) fn preferred_build_script_alias_metadata_candidate(
    alias_candidates_by_name: &BTreeMap<String, Vec<ProducedBuildScriptMetadata>>,
) -> Option<ProducedBuildScriptMetadata> {
    alias_candidates_by_name
        .values()
        .filter_map(|candidates| candidates.first().cloned())
        .min_by_key(|candidate| (build_script_alias_preference(&candidate.target_name), candidate.unit_id.clone()))
}

pub(super) fn apply_build_script_metadata_to_unit(
    unit: &mut RustUnitDerivationSummary,
    metadata: &BuildScriptMetadataSummary,
) {
    unit.derivation.env.insert("OUT_DIR".to_string(), metadata.out_dir.clone());
    for (key, value) in &metadata.rustc_env {
        unit.derivation.env.insert(key.clone(), value.clone());
    }
    for cfg in &metadata.rustc_cfg {
        unit.derivation.args.push("--cfg".to_string());
        unit.derivation.args.push(cfg.clone());
    }
    for search in &metadata.rustc_link_search {
        unit.derivation.args.push("-L".to_string());
        unit.derivation.args.push(search.clone());
    }
    for lib in &metadata.rustc_link_lib {
        unit.derivation.args.push("-l".to_string());
        unit.derivation.args.push(lib.clone());
    }
}

#[cfg(test)]
pub(super) fn bind_all_build_script_metadata(
    unit: &RustUnitDerivationSummary,
    produced_metadata: &BTreeMap<String, BuildScriptMetadataSummary>,
) -> Result<RustUnitDerivationSummary, RunError> {
    let mut bound = unit.clone();
    for metadata_dependency in &unit.metadata_dependencies {
        let metadata = produced_metadata.get(&metadata_dependency.package_id).ok_or_else(|| {
            RunError::Internal(format!(
                "unit {} reached execution before linked build-script metadata package {} was produced",
                unit.unit_id, metadata_dependency.package_id
            ))
        })?;
        append_dep_metadata_env(&mut bound.derivation.env, metadata_dependency, metadata);
    }
    for host_artifact in &unit.consumed_host_artifacts {
        if host_artifact.target_kind != "custom-build" {
            continue;
        }
        let metadata = produced_metadata.get(&host_artifact.package_id).ok_or_else(|| {
            RunError::Internal(format!(
                "unit {} reached execution before build-script metadata package {} was produced",
                unit.unit_id, host_artifact.package_id
            ))
        })?;
        bound.derivation.env.insert("OUT_DIR".to_string(), metadata.out_dir.clone());
        for (key, value) in &metadata.rustc_env {
            bound.derivation.env.insert(key.clone(), value.clone());
        }
        for cfg in &metadata.rustc_cfg {
            bound.derivation.args.push("--cfg".to_string());
            bound.derivation.args.push(cfg.clone());
        }
        for search in &metadata.rustc_link_search {
            bound.derivation.args.push("-L".to_string());
            bound.derivation.args.push(search.clone());
        }
        for lib in &metadata.rustc_link_lib {
            bound.derivation.args.push("-l".to_string());
            bound.derivation.args.push(lib.clone());
        }
    }
    bound.rustc_args_digest_blake3 = blake3::hash(bound.derivation.args.join("\0").as_bytes()).to_hex().to_string();
    Ok(bound)
}

pub(super) fn append_dep_metadata_env(
    env: &mut BTreeMap<String, String>,
    dependency: &BuildScriptMetadataDependency,
    metadata: &BuildScriptMetadataSummary,
) {
    let prefix = format!("{}{}", BUILD_SCRIPT_DEP_ENV_PREFIX, cargo_metadata_env_component(&dependency.links));
    for (key, value) in &metadata.metadata {
        let name = format!("{prefix}_{}", cargo_metadata_env_component(key));
        env.insert(name, value.clone());
    }
}

pub(super) fn cargo_metadata_env_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn rustc_reviewable_path_remaps(args: &[String]) -> Vec<RustPathRemap> {
    args.windows(RUSTC_EXTERN_ARG_PAIR_WIDTH)
        .filter_map(|window| {
            if window[0] != "--remap-path-prefix" {
                return None;
            }
            let (from, to) = window[1].split_once('=')?;
            Some(RustPathRemap {
                from: from.to_string(),
                to: to.to_string(),
            })
        })
        .collect()
}

pub(super) fn rustc_source_root_from_remaps(args: &[String]) -> Option<PathBuf> {
    rustc_reviewable_path_remaps(args)
        .into_iter()
        .find(|remap| remap.to == DETERMINISTIC_RELEASE_SOURCE_PREFIX)
        .map(|remap| PathBuf::from(remap.from))
}

pub(super) fn rustc_materialized_source_path(args: &[String]) -> Option<PathBuf> {
    let source_path = rustc_source_path(args)?;
    if source_path.is_absolute() {
        return Some(source_path);
    }
    rustc_source_root_from_remaps(args)
        .map_or(Some(source_path.clone()), |source_root| Some(source_root.join(source_path)))
}

pub(super) fn rust_topology_child_env(
    explicit_env: &BTreeMap<String, String>,
    inherited_path: Option<OsString>,
    inherited_compile_env: &BTreeMap<String, OsString>,
) -> BTreeMap<String, OsString> {
    let entry_bound = explicit_env.len().saturating_add(inherited_compile_env.len()).saturating_add(1);
    let mut env = BTreeMap::new();
    if let Some(path) = inherited_path
        && !path.is_empty()
    {
        insert_btree_entry_with_bound(&mut env, RUST_TOPOLOGY_TOOL_PATH_ENV.to_string(), path, entry_bound);
    }
    for (key, value) in inherited_compile_env {
        debug_assert!(RUST_TOPOLOGY_COMPILE_ENV_ALLOWLIST.contains(&key.as_str()));
        debug_assert!(!value.is_empty());
        insert_btree_entry_with_bound(&mut env, key.clone(), value.clone(), entry_bound);
    }
    for (key, value) in explicit_env {
        debug_assert!(!key.is_empty());
        insert_btree_entry_with_bound(&mut env, key.clone(), OsString::from(value), entry_bound);
    }
    env
}

pub(super) fn allowed_rust_topology_compile_env(candidates: &BTreeMap<String, OsString>) -> BTreeMap<String, OsString> {
    let mut allowed = BTreeMap::new();
    for key in RUST_TOPOLOGY_COMPILE_ENV_ALLOWLIST {
        let Some(value) = candidates.get(*key) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        insert_btree_entry_with_bound(
            &mut allowed,
            (*key).to_string(),
            value.clone(),
            RUST_TOPOLOGY_COMPILE_ENV_ALLOWLIST.len(),
        );
    }
    allowed
}

pub(super) fn inherited_rust_topology_compile_env() -> BTreeMap<String, OsString> {
    let candidates = RUST_TOPOLOGY_COMPILE_ENV_ALLOWLIST
        .iter()
        .filter_map(|key| std::env::var_os(key).map(|value| ((*key).to_string(), value)))
        .collect::<BTreeMap<_, _>>();
    allowed_rust_topology_compile_env(&candidates)
}

pub(super) fn build_script_package_root(unit: &RustUnitDerivationSummary) -> Option<PathBuf> {
    let source_parent =
        rustc_materialized_source_path(&unit.derivation.args).and_then(|path| path.parent().map(Path::to_path_buf));
    let manifest_dir = unit
        .derivation
        .env
        .get(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV)
        .map(PathBuf::from)
        .filter(|path| path.exists());
    if unit.target_kind == "custom-build" {
        return manifest_dir.or(source_parent);
    }
    manifest_dir.or(source_parent)
}

pub(super) fn absolute_path_from(path: &Path, base: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    base.join(path)
}

pub(super) fn build_script_out_dir(output_root: &Path, invocation_dir: &Path, unit_id: &str) -> PathBuf {
    let absolute_output_root = absolute_path_from(output_root, invocation_dir);
    absolute_output_root.join(safe_path_component(unit_id)).join(BUILD_SCRIPT_OUT_DIR_NAME)
}

pub(super) fn build_script_child_env(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    out_dir: &Path,
    package_root: Option<&Path>,
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> BTreeMap<String, String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut env = BTreeMap::new();
    append_build_script_dependency_env(&mut env, &unit.derivation.env);
    append_build_script_package_env(&mut env, &unit.derivation.env);
    env.extend(build_script_feature_environment(unit));
    env.insert(BUILD_SCRIPT_OUT_DIR_ENV.to_string(), normalize_path_string(out_dir));
    env.insert(
        BUILD_SCRIPT_CARGO_PKG_NAME_ENV.to_string(),
        unit.derivation
            .env
            .get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV)
            .cloned()
            .unwrap_or_else(|| rust_crate_name(&unit.target_name)),
    );
    env.insert(BUILD_SCRIPT_RUSTC_ENV.to_string(), normalize_path_string(&options.rustc));
    env.insert(BUILD_SCRIPT_HOST_ENV.to_string(), host_target_triple());
    let target = unit.derivation.env.get(BUILD_SCRIPT_TARGET_ENV).cloned().unwrap_or_else(host_target_triple);
    append_build_script_target_cfg_env(&mut env, &target);
    append_recorded_build_script_profile_env(&mut env, unit);
    env.insert(BUILD_SCRIPT_TARGET_ENV.to_string(), target);
    env.insert(BUILD_SCRIPT_PROFILE_ENV.to_string(), unit.profile.clone());
    if let Some(root) = package_root {
        env.insert(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(), normalize_path_string(root));
    }
    append_deterministic_c_prefix_map_env(&mut env, &unit.derivation.args, selected_c_compiler);
    env
}

/// Cargo exposes each selected feature to the original build script as well as
/// compiling that script with its feature cfg. Derive both views from the same
/// source-owned compiler arguments, never from ambient feature variables.
pub(crate) fn build_script_feature_environment(unit: &RustUnitDerivationSummary) -> BTreeMap<String, String> {
    let entry_bound = unit.derivation.args.len();
    let mut environment = BTreeMap::new();
    for (index, argument) in unit.derivation.args.iter().enumerate() {
        let cfg = if argument == RUSTC_CFG_FLAG {
            unit.derivation.args.get(index + 1).map(String::as_str)
        } else {
            argument.strip_prefix("--cfg=")
        };
        let Some(feature) = cfg
            .and_then(|cfg| cfg.strip_prefix("feature="))
            .and_then(|quoted| serde_json::from_str::<String>(quoted).ok())
        else {
            continue;
        };
        insert_btree_entry_with_bound(
            &mut environment,
            format!("CARGO_FEATURE_{}", feature.to_uppercase().replace('-', "_")),
            "1".to_string(),
            entry_bound,
        );
    }
    environment
}

pub(super) fn append_build_script_dependency_env(
    env: &mut BTreeMap<String, String>,
    source: &BTreeMap<String, String>,
) {
    for (key, value) in source {
        if key.starts_with(BUILD_SCRIPT_DEP_ENV_PREFIX) {
            env.insert(key.clone(), value.clone());
        }
    }
}

pub(super) fn append_build_script_package_env(env: &mut BTreeMap<String, String>, source: &BTreeMap<String, String>) {
    for (key, value) in source {
        if key.starts_with("CARGO_PKG_") || key == BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV {
            env.insert(key.clone(), value.clone());
        }
    }
}

pub(super) fn append_build_script_target_cfg_env(env: &mut BTreeMap<String, String>, target: &str) {
    for (key, value) in build_script_target_cfg_env(target) {
        debug_assert!(key.starts_with("CARGO_CFG_"));
        env.insert(key, value);
    }
}

pub(super) fn append_build_script_profile_env(env: &mut BTreeMap<String, String>, profile: &str, dual_use: bool) {
    for (key, value) in build_script_profile_env(profile, dual_use) {
        debug_assert!(!key.is_empty());
        env.insert(key, value);
    }
}

pub(super) fn append_recorded_build_script_profile_env(
    env: &mut BTreeMap<String, String>,
    unit: &RustUnitDerivationSummary,
) {
    let recorded = unit
        .derivation
        .env
        .get(PROFILE_POLICY_ENV)
        .and_then(|serialized| serde_json::from_str::<CargoProfilePolicy>(serialized).ok())
        .and_then(|policy| policy.build_override);
    if let Some(build_override) = recorded {
        for (key, value) in build_override.environment {
            env.insert(key, value);
        }
    } else {
        append_build_script_profile_env(env, &unit.profile, false);
    }
}

pub(super) fn append_profile_build_override_markers(
    env: &mut BTreeMap<String, String>,
    execution_kind: &str,
    dual_use: bool,
) {
    if !unit_uses_profile_build_override(execution_kind) {
        return;
    }
    env.insert(PROFILE_BUILD_OVERRIDE_ENV.to_string(), true.to_string());
    env.insert(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV.to_string(), dual_use.to_string());
}

pub(super) struct BuildScriptAdmissionContext<'a> {
    pub(super) planned: &'a mantle_rust_plan_core::ExistingUnitEffect,
    pub(super) primary: &'a mantle_rust_plan_core::ResolvedUnitEffect,
    pub(super) observed_compiler: Option<&'a mantle_rust_plan_core::ResolvedProcessObservation>,
    pub(super) restored_compiler: Option<&'a mantle_rust_plan_core::RestoredCompilerArtifactObservation>,
}

pub(super) fn admitted_build_script_effect(
    context: &BuildScriptAdmissionContext<'_>,
    executable: &Path,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<Result<mantle_rust_plan_core::ResolvedUnitEffect, RustUnitExecutionBlocker>, RunError> {
    let mut input_identities = context.primary.facts.input_identities.clone();
    input_identities.push(digest_artifact_path(executable)?.blake3);
    let (prior_identity, observed_compiler) = if let Some(observation) = context.observed_compiler {
        let identity = mantle_rust_plan_core::classify_resolved_process_observation(context.primary, observation)
            .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.message)))?;
        (identity, Some(observation))
    } else {
        let restored = context.restored_compiler.ok_or_else(|| {
            RunError::Internal("cached build script is missing restored compiler evidence".to_string())
        })?;
        input_identities.push(restored.cache_receipt_identity.as_str().to_string());
        input_identities.push(restored.output_artifact_set_identity.as_str().to_string());
        let identity =
            mantle_rust_plan_core::classify_restored_compiler_artifact(context.planned, context.primary, restored)
                .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.message)))?;
        (identity, None)
    };
    let child_env = rust_topology_child_env(
        environment,
        std::env::var_os(RUST_TOPOLOGY_TOOL_PATH_ENV),
        &inherited_rust_topology_compile_env(),
    );
    let facts = mantle_rust_plan_core::ResolvedUnitFacts {
        effect_id: context.planned.effect_id.clone(),
        unit_id: context.planned.unit_id.clone(),
        role: mantle_rust_plan_core::ProcessEffectRole::BuildScriptRun,
        attempt: 0,
        prior_attempt_identity: Some(prior_identity),
        executable: rust_process_word(executable.as_os_str()),
        toolchain_identity: context.primary.facts.toolchain_identity.clone(),
        arguments: Vec::new(),
        environment: child_env.into_iter().map(|(key, value)| (key, rust_process_word(&value))).collect(),
        working_directory: Some(rust_process_word(cwd.as_os_str())),
        input_identities,
        expected_outputs: vec!["OUT_DIR".to_string(), "metadata-stdout".to_string()],
        dependency_observations: context.primary.facts.dependency_observations.clone(),
    };
    let result = if let Some(restored) = context.restored_compiler {
        mantle_rust_plan_core::admit_resolved_build_script_after_cache(
            context.planned,
            facts,
            context.primary,
            restored,
        )
    } else {
        mantle_rust_plan_core::admit_resolved_unit_effect(context.planned, facts, observed_compiler)
    };
    Ok(result.map_err(|blockers| {
        let blocker = &blockers[0];
        RustUnitExecutionBlocker {
            class: blocker.code.clone(),
            message: blocker.message.clone(),
        }
    }))
}

pub(super) struct BuildScriptExecutionOutcome {
    pub(super) receipt: Result<BuildScriptMetadataRunReceipt, RustUnitExecutionBlocker>,
    pub(super) process_attempt: Option<mantle_rust_plan_app::ProcessAttempt>,
    pub(super) metadata_parse_failed: bool,
}

pub(super) fn observed_build_script_attempt(
    effect: mantle_rust_plan_core::ResolvedUnitEffect,
    output: &std::process::Output,
    out_dir: &Path,
    receipt: Option<&BuildScriptMetadataRunReceipt>,
) -> Result<mantle_rust_plan_app::ProcessAttempt, RunError> {
    let output_identities = if output.status.success() {
        let out_dir_identity = if let Some(receipt) = receipt {
            mantle_rust_plan_core::hash_legacy_receipt_preimage(&receipt.out_dir_artifact_digests)
        } else {
            mantle_rust_plan_core::hash_legacy_receipt_preimage(&digest_build_script_out_dir(out_dir)?)
        }
        .map_err(|error| RunError::Internal(error.to_string()))?;
        let stdout_identity = receipt.map_or_else(
            || blake3::hash(&output.stdout).to_hex().to_string(),
            |receipt| receipt.stdout_digest_blake3.clone(),
        );
        vec![
            ("OUT_DIR".to_string(), out_dir_identity),
            ("metadata-stdout".to_string(), stdout_identity),
        ]
    } else {
        Vec::new()
    };
    let observation = mantle_rust_plan_core::ResolvedProcessObservation {
        effect_id: effect.facts.effect_id.clone(),
        unit_id: effect.facts.unit_id.clone(),
        resolved_blake3: effect.resolved_blake3.clone(),
        role: effect.facts.role,
        attempt: effect.facts.attempt,
        status: if output.status.success() {
            mantle_rust_plan_core::UnitObservationStatus::Succeeded
        } else {
            mantle_rust_plan_core::UnitObservationStatus::Failed
        },
        exit_code: output.status.code(),
        output_identities,
    };
    mantle_rust_plan_core::classify_resolved_process_observation(&effect, &observation)
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.message)))?;
    Ok(mantle_rust_plan_app::ProcessAttempt { effect, observation })
}

fn build_script_blocked_outcome(blocker: RustUnitExecutionBlocker) -> BuildScriptExecutionOutcome {
    BuildScriptExecutionOutcome {
        receipt: Err(blocker),
        process_attempt: None,
        metadata_parse_failed: false,
    }
}

fn prepare_build_script_out_dir(output_root: &Path, invocation_dir: &Path, unit_id: &str) -> Result<PathBuf, RunError> {
    let out_dir = build_script_out_dir(output_root, invocation_dir, unit_id);
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir).map_err(|err| {
            RunError::Internal(format!("removing prior build-script OUT_DIR {}: {err}", out_dir.display()))
        })?;
    }
    fs::create_dir_all(&out_dir)
        .map_err(|err| RunError::Internal(format!("creating build-script OUT_DIR {}: {err}", out_dir.display())))?;
    Ok(out_dir)
}

fn build_script_output_receipt(
    unit: &RustUnitDerivationSummary,
    output: &std::process::Output,
    out_dir: &Path,
    selected_c_compiler: Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> Result<Result<BuildScriptMetadataRunReceipt, RustUnitExecutionBlocker>, RunError> {
    if !output.status.success() {
        let diagnostic = redacted_diagnostic(&output.stderr);
        return Ok(Err(build_script_run_failure_blocker(unit, &diagnostic, selected_c_compiler.as_ref())));
    }
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return Ok(Err(RustUnitExecutionBlocker {
            class: "malformed-build-script-metadata".to_string(),
            message: "build-script stdout was not valid UTF-8".to_string(),
        }));
    };
    match parse_build_script_metadata(stdout, out_dir) {
        Ok(metadata) => {
            let out_dir_artifact_digests = digest_build_script_out_dir(out_dir)?;
            Ok(Ok(build_script_metadata_run_receipt(
                unit,
                metadata,
                out_dir_artifact_digests,
                &output.stdout,
                selected_c_compiler,
            )))
        }
        Err(blocker) => Ok(Err(blocker)),
    }
}

pub(super) fn run_build_script_metadata(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    executable: &Path,
    admission: &BuildScriptAdmissionContext<'_>,
) -> Result<BuildScriptExecutionOutcome, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if !executable.is_file() {
        return Ok(build_script_blocked_outcome(RustUnitExecutionBlocker {
            class: "missing-build-script-executable".to_string(),
            message: format!("custom-build unit {} did not produce an executable", unit.unit_id),
        }));
    }
    let invocation_dir = std::env::current_dir()
        .map_err(|err| RunError::Internal(format!("reading current directory for build-script execution: {err}")))?;
    let out_dir = prepare_build_script_out_dir(&options.output_root, &invocation_dir, &unit.unit_id)?;
    let selected_c_compiler = match source_built_c_compiler_route_from_env() {
        Ok(route) => route,
        Err(blocker) => return Ok(build_script_blocked_outcome(blocker)),
    };
    let executable_path = executable.canonicalize().unwrap_or_else(|_| executable.to_path_buf());
    let package_root = build_script_package_root(unit);
    let child_env =
        build_script_child_env(unit, options, &out_dir, package_root.as_deref(), selected_c_compiler.as_ref());
    let admitted = match admitted_build_script_effect(
        admission,
        &executable_path,
        package_root.as_deref().unwrap_or(&invocation_dir),
        &child_env,
    )? {
        Ok(effect) => effect,
        Err(blocker) => return Ok(build_script_blocked_outcome(blocker)),
    };
    let output = execute_admitted_rust_process(&admitted, unit, None, options)?;
    let receipt = build_script_output_receipt(unit, &output, &out_dir, selected_c_compiler)?;
    let is_metadata_parse_failed = output.status.success() && receipt.is_err();
    let process_attempt = Some(observed_build_script_attempt(admitted, &output, &out_dir, receipt.as_ref().ok())?);
    Ok(BuildScriptExecutionOutcome {
        receipt,
        process_attempt,
        metadata_parse_failed: is_metadata_parse_failed,
    })
}

pub(crate) fn receipt_bound_c_compiler_route_from_cli_json(
    text: Option<&str>,
) -> Result<Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>, RunError> {
    let Some(text) = text else {
        return Ok(None);
    };
    match source_built_c_compiler_route_from_json(text) {
        Ok(route) => Ok(route),
        Err(blocker) => Err(RunError::Build(format!(
            "receipt-bound C compiler route argument rejected: {}: {}",
            blocker.class, blocker.message
        ))),
    }
}

pub(crate) fn set_receipt_bound_c_compiler_route_override(
    route: Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> Result<(), RunError> {
    let Some(route) = route else {
        return Ok(());
    };
    RECEIPT_BOUND_C_COMPILER_ROUTE_OVERRIDE
        .set(route)
        .map_err(|_| RunError::Internal("receipt-bound C compiler route was already initialized".to_string()))
}

pub(super) fn source_built_c_compiler_route_from_env()
-> Result<Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>, RustUnitExecutionBlocker> {
    if let Some(route) = RECEIPT_BOUND_C_COMPILER_ROUTE_OVERRIDE.get() {
        return Ok(Some(route.clone()));
    }
    let Some(value) = std::env::var_os(crate::source_toolchain_closure::SOURCE_BUILT_C_COMPILER_ROUTE_ENV) else {
        return Ok(None);
    };
    let Some(text) = value.to_str() else {
        return Err(RustUnitExecutionBlocker {
            class: "source-built-c-compiler-route-invalid".to_string(),
            message: "receipt-bound C compiler route was not valid UTF-8".to_string(),
        });
    };
    source_built_c_compiler_route_from_json(text)
}

pub(super) fn source_built_c_compiler_route_from_json(
    text: &str,
) -> Result<Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if text.trim().is_empty() {
        return Err(RustUnitExecutionBlocker {
            class: "source-built-c-compiler-route-invalid".to_string(),
            message: "receipt-bound C compiler route was empty".to_string(),
        });
    }
    let route =
        serde_json::from_str::<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>(text).map_err(|err| {
            RustUnitExecutionBlocker {
                class: "source-built-c-compiler-route-invalid".to_string(),
                message: format!("receipt-bound C compiler route JSON was invalid: {err}"),
            }
        })?;
    crate::source_toolchain_closure::validate_receipt_bound_c_compiler_route(&route).map_err(|err| {
        RustUnitExecutionBlocker {
            class: "source-built-c-compiler-route-invalid".to_string(),
            message: format!("receipt-bound C compiler route was invalid: {}", err.message()),
        }
    })?;
    Ok(Some(route))
}

pub(super) fn build_script_run_failure_blocker(
    unit: &RustUnitDerivationSummary,
    diagnostic: &str,
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> RustUnitExecutionBlocker {
    if aws_lc_memcmp_guard_reported(unit, diagnostic) {
        return RustUnitExecutionBlocker {
            class: UNSUPPORTED_COMPILER_GUARD_BLOCKER_CLASS.to_string(),
            message: aws_lc_memcmp_guard_blocker_message(unit, diagnostic, selected_c_compiler),
        };
    }
    RustUnitExecutionBlocker {
        class: BUILD_SCRIPT_RUN_FAILED_BLOCKER_CLASS.to_string(),
        message: diagnostic.to_string(),
    }
}

pub(super) fn aws_lc_memcmp_guard_reported(unit: &RustUnitDerivationSummary, diagnostic: &str) -> bool {
    package_matches_aws_lc_sys(unit)
        && diagnostic.contains(AWS_LC_MEMCMP_GUARD_BANNER)
        && diagnostic.contains(AWS_LC_MEMCMP_GUARD_FUNCTION)
        && diagnostic.contains(AWS_LC_MEMCMP_GUARD_BUG_ID)
}

pub(super) fn package_matches_aws_lc_sys(unit: &RustUnitDerivationSummary) -> bool {
    if unit.package_id.contains(AWS_LC_SYS_PACKAGE_NAME) {
        return true;
    }
    unit.derivation
        .env
        .get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV)
        .is_some_and(|name| name == AWS_LC_SYS_PACKAGE_NAME)
}

pub(super) fn aws_lc_memcmp_guard_blocker_message(
    unit: &RustUnitDerivationSummary,
    diagnostic: &str,
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> String {
    let compiler = selected_c_compiler.map_or_else(
        || "selected receipt-bound C compiler route unavailable".to_string(),
        receipt_bound_c_compiler_route_summary,
    );
    format!(
        "aws-lc-sys compiler guard blocked provider-backed topology execution for unit {}; package={}; {}; guard diagnostic: {}",
        unit.unit_id, unit.package_id, compiler, diagnostic
    )
}

pub(super) fn receipt_bound_c_compiler_route_summary(
    route: &crate::source_toolchain_closure::ReceiptBoundCCompilerRoute,
) -> String {
    format!(
        "selected_compiler role={:?} name={} family={} path={} digest={} source={}:{}:{} build_receipt={}:{}:{}",
        route.role,
        route.name,
        route.compiler_family,
        route.execution_path,
        route.content_digest_blake3,
        format_toolchain_source_kind(route.source.kind),
        route.source.name,
        route.source.digest_blake3,
        format_toolchain_build_receipt_kind(route.build_receipt.kind),
        route.build_receipt.name,
        route.build_receipt.digest_blake3
    )
}

pub(super) fn format_toolchain_source_kind(kind: crate::source_toolchain_closure::ToolchainSourceKind) -> &'static str {
    match kind {
        crate::source_toolchain_closure::ToolchainSourceKind::Tarball => "tarball",
        crate::source_toolchain_closure::ToolchainSourceKind::Git => "git",
        crate::source_toolchain_closure::ToolchainSourceKind::LocalTree => "local-tree",
        crate::source_toolchain_closure::ToolchainSourceKind::Generated => "generated",
    }
}

pub(super) fn format_toolchain_build_receipt_kind(
    kind: crate::source_toolchain_closure::ToolchainBuildReceiptKind,
) -> &'static str {
    match kind {
        crate::source_toolchain_closure::ToolchainBuildReceiptKind::MantleRustTopology => "mantle-rust-topology",
        crate::source_toolchain_closure::ToolchainBuildReceiptKind::MantleDerivation => "mantle-derivation",
        crate::source_toolchain_closure::ToolchainBuildReceiptKind::ExternalAttestedBuild => "external-attested-build",
    }
}

pub(super) fn build_script_metadata_run_receipt(
    unit: &RustUnitDerivationSummary,
    metadata: BuildScriptMetadataSummary,
    out_dir_artifact_digests: Vec<RustExecutionArtifactDigest>,
    stdout: &[u8],
    selected_c_compiler: Option<crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> BuildScriptMetadataRunReceipt {
    BuildScriptMetadataRunReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        execution_status: "success".to_string(),
        out_dir: metadata.out_dir,
        rustc_cfg: metadata.rustc_cfg,
        rustc_env: metadata.rustc_env,
        rustc_link_lib: metadata.rustc_link_lib,
        rustc_link_search: metadata.rustc_link_search,
        rerun_if_changed: metadata.rerun_if_changed,
        metadata: metadata.metadata,
        out_dir_artifact_digests,
        stdout_digest_blake3: blake3::hash(stdout).to_hex().to_string(),
        metadata_digest_blake3: metadata.digest_blake3,
        selected_c_compiler,
        blocker: None,
    }
}

pub(super) fn parse_build_script_metadata(
    stdout: &str,
    out_dir: &Path,
) -> Result<BuildScriptMetadataSummary, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let metadata_entry_bound = stdout.lines().count();
    let mut rustc_cfg = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut rustc_env = BTreeMap::new();
    let mut rustc_link_lib = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut rustc_link_search = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut rerun_if_changed = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut metadata = BTreeMap::new();
    for (line_index, line) in stdout.lines().enumerate() {
        let Some(payload) = cargo_metadata_payload(line) else {
            continue;
        };
        if let Some(value) = payload.strip_prefix("rustc-cfg=") {
            push_metadata_value(&mut rustc_cfg, value, line_index)?;
            continue;
        }
        if let Some(value) = payload.strip_prefix("rustc-env=") {
            let Some((key, env_value)) = value.split_once('=') else {
                return Err(malformed_build_script_metadata(line_index, "rustc-env must be KEY=VALUE"));
            };
            if key.is_empty() {
                return Err(malformed_build_script_metadata(line_index, "rustc-env key must not be empty"));
            }
            insert_btree_entry_with_bound(&mut rustc_env, key.to_string(), env_value.to_string(), metadata_entry_bound);
            continue;
        }
        if let Some(value) = payload.strip_prefix("rustc-link-lib=") {
            validate_rustc_link_lib_metadata(value, line_index)?;
            push_metadata_value(&mut rustc_link_lib, value, line_index)?;
            continue;
        }
        if let Some(value) = payload.strip_prefix("rustc-link-search=") {
            validate_rustc_link_search_metadata(value, line_index)?;
            push_metadata_value(&mut rustc_link_search, value, line_index)?;
            continue;
        }
        if let Some(value) = payload.strip_prefix("rerun-if-changed=") {
            push_metadata_value(&mut rerun_if_changed, value, line_index)?;
            continue;
        }
        if cargo_metadata_directive_is_ignored(payload) {
            continue;
        }
        if let Some((key, value)) = payload.split_once('=') {
            validate_build_script_metadata_key(key, line_index)?;
            insert_btree_entry_with_bound(&mut metadata, key.to_string(), value.to_string(), metadata_entry_bound);
        }
    }
    rustc_cfg.sort();
    rustc_cfg.dedup();
    rustc_link_lib.sort();
    rustc_link_lib.dedup();
    rustc_link_search.sort();
    rustc_link_search.dedup();
    rerun_if_changed.sort();
    rerun_if_changed.dedup();
    build_script_metadata_summary_from_parts(BuildScriptMetadataParts {
        out_dir: normalize_path_string(out_dir),
        rustc_cfg,
        rustc_env,
        rustc_link_lib,
        rustc_link_search,
        rerun_if_changed,
        metadata,
    })
}

pub(super) fn cargo_metadata_payload(line: &str) -> Option<&str> {
    line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:"))
}

pub(super) fn cargo_metadata_directive_is_ignored(payload: &str) -> bool {
    payload.starts_with("warning=")
        || payload.starts_with("rerun-if-env-changed=")
        || payload.starts_with("rustc-check-cfg=")
        || payload.starts_with("rustc-link-arg=")
}

pub(super) fn validate_build_script_metadata_key(key: &str, line_index: usize) -> Result<(), RustUnitExecutionBlocker> {
    if key.is_empty() {
        return Err(malformed_build_script_metadata(line_index, "metadata key must not be empty"));
    }
    if key.starts_with("rustc-") || key.starts_with("rerun-") || key.starts_with("warning") {
        return Err(malformed_build_script_metadata(line_index, "metadata key uses a reserved cargo prefix"));
    }
    if !key.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')) {
        return Err(malformed_build_script_metadata(
            line_index,
            "metadata key must contain only ASCII alnum, underscore, or hyphen",
        ));
    }
    Ok(())
}

pub(super) fn validate_rustc_link_lib_metadata(value: &str, line_index: usize) -> Result<(), RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if value.is_empty() {
        return Err(malformed_build_script_metadata(line_index, "metadata value must not be empty"));
    }
    if contains_metadata_whitespace(value) {
        return Err(malformed_build_script_metadata(line_index, "rustc-link-lib must not contain whitespace"));
    }
    let name = if let Some((prefix, name)) = value.split_once('=') {
        validate_rustc_link_lib_prefix(prefix, line_index)?;
        name
    } else {
        value
    };
    if name.contains(':') || name.contains(',') {
        return Err(malformed_build_script_metadata(
            line_index,
            "rustc-link-lib renames and comma-separated names are not supported by this bounded rail",
        ));
    }
    if !is_safe_link_name(name) {
        return Err(malformed_build_script_metadata(line_index, "rustc-link-lib name must be a safe token"));
    }
    Ok(())
}

pub(super) fn validate_rustc_link_lib_prefix(prefix: &str, line_index: usize) -> Result<(), RustUnitExecutionBlocker> {
    let (kind, modifiers) = prefix.split_once(':').map_or((prefix, None), |(kind, modifiers)| (kind, Some(modifiers)));
    if !rustc_link_lib_kind_is_supported(kind) {
        return Err(malformed_build_script_metadata(line_index, "unsupported rustc-link-lib kind"));
    }
    if let Some(modifiers) = modifiers {
        validate_rustc_link_lib_modifiers(modifiers, line_index)?;
    }
    Ok(())
}

pub(super) fn rustc_link_lib_kind_is_supported(kind: &str) -> bool {
    matches!(kind, RUSTC_LINK_LIB_KIND_STATIC | RUSTC_LINK_LIB_KIND_DYLIB | RUSTC_LINK_LIB_KIND_FRAMEWORK)
}

pub(super) fn validate_rustc_link_lib_modifiers(
    modifiers: &str,
    line_index: usize,
) -> Result<(), RustUnitExecutionBlocker> {
    if modifiers.is_empty() {
        return Err(malformed_build_script_metadata(line_index, "rustc-link-lib modifiers must not be empty"));
    }
    for modifier in modifiers.split(',') {
        if !is_safe_link_modifier(modifier) {
            return Err(malformed_build_script_metadata(line_index, "rustc-link-lib modifier must be a safe token"));
        }
    }
    Ok(())
}

pub(super) fn validate_rustc_link_search_metadata(
    value: &str,
    line_index: usize,
) -> Result<(), RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if value.is_empty() {
        return Err(malformed_build_script_metadata(line_index, "metadata value must not be empty"));
    }
    if contains_metadata_whitespace(value) {
        return Err(malformed_build_script_metadata(line_index, "rustc-link-search must not contain whitespace"));
    }
    let path = if let Some((kind, path)) = value.split_once('=') {
        if !matches!(kind, "dependency" | "crate" | "native" | "framework" | "all") {
            return Err(malformed_build_script_metadata(line_index, "unsupported rustc-link-search kind"));
        }
        path
    } else {
        value
    };
    if path.is_empty() || path.contains("..") {
        return Err(malformed_build_script_metadata(
            line_index,
            "rustc-link-search path must be non-empty and must not contain parent traversal",
        ));
    }
    Ok(())
}

pub(super) fn contains_metadata_whitespace(value: &str) -> bool {
    value.chars().any(char::is_whitespace)
}

pub(super) fn is_safe_link_name(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '+'))
}

pub(super) fn is_safe_link_modifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(prefix) = chars.next() else {
        return false;
    };
    if prefix != RUSTC_LINK_LIB_MODIFIER_ENABLE && prefix != RUSTC_LINK_LIB_MODIFIER_DISABLE {
        return false;
    }
    let token = chars.as_str();
    !token.is_empty() && token.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

pub(super) fn push_metadata_value(
    values: &mut Vec<String>,
    value: &str,
    line_index: usize,
) -> Result<(), RustUnitExecutionBlocker> {
    if value.is_empty() {
        return Err(malformed_build_script_metadata(line_index, "metadata value must not be empty"));
    }
    values.push(value.to_string());
    Ok(())
}

pub(super) fn malformed_build_script_metadata(line_index: usize, reason: &str) -> RustUnitExecutionBlocker {
    RustUnitExecutionBlocker {
        class: "malformed-build-script-metadata".to_string(),
        message: format!("build-script metadata line {} is malformed: {reason}", line_index.saturating_add(1)),
    }
}

pub(super) struct BuildScriptMetadataParts {
    pub(super) out_dir: String,
    pub(super) rustc_cfg: Vec<String>,
    pub(super) rustc_env: BTreeMap<String, String>,
    pub(super) rustc_link_lib: Vec<String>,
    pub(super) rustc_link_search: Vec<String>,
    pub(super) rerun_if_changed: Vec<String>,
    pub(super) metadata: BTreeMap<String, String>,
}

pub(super) fn build_script_metadata_summary_from_parts(
    parts: BuildScriptMetadataParts,
) -> Result<BuildScriptMetadataSummary, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let BuildScriptMetadataParts {
        out_dir,
        rustc_cfg,
        rustc_env,
        rustc_link_lib,
        rustc_link_search,
        rerun_if_changed,
        metadata,
    } = parts;
    #[derive(Serialize)]
    struct Hashable<'a> {
        out_dir: &'a str,
        rustc_cfg: &'a [String],
        rustc_env: &'a BTreeMap<String, String>,
        rustc_link_lib: &'a [String],
        rustc_link_search: &'a [String],
        rerun_if_changed: &'a [String],
        metadata: &'a BTreeMap<String, String>,
    }
    let canonical = serde_json::to_vec(&Hashable {
        out_dir: &out_dir,
        rustc_cfg: &rustc_cfg,
        rustc_env: &rustc_env,
        rustc_link_lib: &rustc_link_lib,
        rustc_link_search: &rustc_link_search,
        rerun_if_changed: &rerun_if_changed,
        metadata: &metadata,
    })
    .map_err(|err| RustUnitExecutionBlocker {
        class: "malformed-build-script-metadata".to_string(),
        message: format!("canonicalizing build-script metadata failed: {err}"),
    })?;
    Ok(BuildScriptMetadataSummary {
        out_dir,
        rustc_cfg,
        rustc_env,
        rustc_link_lib,
        rustc_link_search,
        rerun_if_changed,
        metadata,
        digest_blake3: blake3::hash(&canonical).to_hex().to_string(),
    })
}

pub(super) fn build_script_metadata_from_run(run: &BuildScriptMetadataRunReceipt) -> BuildScriptMetadataSummary {
    BuildScriptMetadataSummary {
        out_dir: run.out_dir.clone(),
        rustc_cfg: run.rustc_cfg.clone(),
        rustc_env: run.rustc_env.clone(),
        rustc_link_lib: run.rustc_link_lib.clone(),
        rustc_link_search: run.rustc_link_search.clone(),
        rerun_if_changed: run.rerun_if_changed.clone(),
        metadata: run.metadata.clone(),
        digest_blake3: run.metadata_digest_blake3.clone(),
    }
}

pub(super) fn digest_build_script_out_dir(out_dir: &Path) -> Result<Vec<RustExecutionArtifactDigest>, RunError> {
    let mut files = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_output_files(out_dir, &mut files)?;
    let mut digests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for file in files {
        let bytes = fs::read(&file).map_err(|err| {
            RunError::Internal(format!("reading build-script OUT_DIR artifact {}: {err}", file.display()))
        })?;
        let relative = file.strip_prefix(out_dir).unwrap_or(file.as_path());
        digests.push(RustExecutionArtifactDigest {
            path: format!("out-dir/{}", normalize_path_string(relative)),
            blake3: blake3::hash(&bytes).to_hex().to_string(),
        });
    }
    digests.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(digests)
}

pub(super) fn append_dependency_search_paths(
    unit: &mut RustUnitDerivationSummary,
    produced_artifacts: &BTreeMap<String, PathBuf>,
) {
    append_dependency_search_paths_from_paths(unit, produced_artifacts.values());
}

#[cfg(test)]
pub(super) fn append_all_produced_dependency_search_paths(
    unit: &mut RustUnitDerivationSummary,
    produced_target_artifacts: &[PathBuf],
    produced_proc_macro_artifacts: &[PathBuf],
) {
    append_dependency_search_paths_from_paths(
        unit,
        produced_target_artifacts.iter().chain(produced_proc_macro_artifacts.iter()),
    );
}

pub(super) fn append_dependency_search_paths_from_paths<'a>(
    unit: &mut RustUnitDerivationSummary,
    produced_artifacts: impl IntoIterator<Item = &'a PathBuf>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let existing_search_args = rustc_dependency_search_args(&unit.derivation.args);
    let mut new_search_args = BTreeSet::new();
    for produced_artifact in produced_artifacts {
        if let Some(parent) = produced_artifact.parent() {
            let search_arg =
                format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(&rustc_artifact_path(parent)));
            if !existing_search_args.contains(&search_arg) {
                new_search_args.insert(search_arg);
            }
        }
    }
    if new_search_args.is_empty() {
        return;
    }
    for search_arg in new_search_args {
        unit.derivation.args.push(RUSTC_LINK_SEARCH_FLAG.to_string());
        unit.derivation.args.push(search_arg);
    }
    refresh_rustc_args_digest(unit);
}

pub(super) fn rustc_dependency_search_args(args: &[String]) -> BTreeSet<String> {
    args.windows(RUSTC_EXTERN_ARG_PAIR_WIDTH)
        .filter_map(|window| {
            if window[0] == RUSTC_LINK_SEARCH_FLAG && window[1].starts_with(RUSTC_DEPENDENCY_SEARCH_PREFIX) {
                return Some(window[1].clone());
            }
            None
        })
        .collect()
}
