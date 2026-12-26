#![forbid(unsafe_code)]

//! Native and Cargo unit-derivation lowering, deterministic path remaps, rustc metadata
//! disambiguators, and host-dependency derivations.

use super::*;

pub(super) fn summarize_native_unit_derivation_graph(
    native_unit_graph: &NativeUnitGraphPlanningSummary,
    native_host_unit_graph: Option<&NativeHostUnitGraphPlanningSummary>,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> Result<UnitDerivationGraphSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let consumed_hosts_by_unit = native_host_unit_graph
        .map(|host_graph| {
            host_graph
                .target_consumers
                .iter()
                .map(|consumer| (consumer.unit_id.clone(), consumer.consumed_host_artifacts.clone()))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let mut derivations = native_unit_graph
        .units
        .iter()
        .map(|unit| {
            native_unit_derivation(
                unit,
                consumed_hosts_by_unit.get(&unit.unit_id).cloned().unwrap_or_default(),
                source_closure,
                options,
            )
        })
        .collect::<Vec<_>>();
    if let Some(host_graph) = native_host_unit_graph {
        derivations.extend(
            host_graph.host_units.iter().map(|unit| native_host_unit_derivation(unit, source_closure, options)),
        );
        add_host_dependency_derivations(&mut derivations, &options.host_triple);
    }
    derivations = dedupe_unit_derivations_by_unit_id(derivations);
    derivations.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    let blockers = Vec::new();
    let digest_blake3 = unit_derivation_graph_digest(&derivations, &blockers)?;
    let host_unit_count = derivations.iter().filter(|derivation| derivation.execution_kind == "host").count();
    let host_artifact_count = derivations
        .iter()
        .filter(|derivation| derivation.execution_kind == "host")
        .map(|derivation| usize::from(is_host_target_kind(&derivation.target_kind)))
        .sum();
    Ok(UnitDerivationGraphSummary {
        derivation_count: derivations.len(),
        host_unit_count,
        host_artifact_count,
        ready: true,
        digest_blake3,
        derivations,
        blockers,
    })
}

pub(super) fn dedupe_unit_derivations_by_unit_id(
    derivations: Vec<RustUnitDerivationSummary>,
) -> Vec<RustUnitDerivationSummary> {
    let entry_bound = derivations.len();
    let mut by_unit_id = BTreeMap::<String, RustUnitDerivationSummary>::new();
    for derivation in derivations {
        match by_unit_id.get(&derivation.unit_id) {
            Some(existing) if rust_derivation_source_is_preferred(existing, &derivation) => {}
            _ => {
                insert_btree_entry_with_bound(&mut by_unit_id, derivation.unit_id.clone(), derivation, entry_bound);
            }
        }
    }
    by_unit_id.into_values().collect()
}

pub(super) fn rust_derivation_source_is_preferred(
    existing: &RustUnitDerivationSummary,
    candidate: &RustUnitDerivationSummary,
) -> bool {
    let is_existing_absolute = rustc_source_path(&existing.derivation.args).is_some_and(|path| path.is_absolute());
    let is_candidate_absolute = rustc_source_path(&candidate.derivation.args).is_some_and(|path| path.is_absolute());
    if is_existing_absolute != is_candidate_absolute {
        return is_existing_absolute;
    }
    let _ = candidate;
    true
}

pub(super) fn append_rustc_metadata_args(args: &mut Vec<String>, metadata: &str) {
    debug_assert!(!metadata.is_empty());
    debug_assert!(metadata.bytes().all(|byte| byte.is_ascii_hexdigit()));
    args.push(RUSTC_CODEGEN_OPTION_FLAG.to_string());
    args.push(format!("{RUSTC_METADATA_ARG_PREFIX}{metadata}"));
}

pub(super) fn replace_rustc_metadata_arg(args: &mut [String], metadata: &str) {
    debug_assert!(!metadata.is_empty());
    debug_assert!(metadata.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let mut is_replaced = false;
    for arg in args {
        if arg.starts_with(RUSTC_METADATA_ARG_PREFIX) {
            *arg = format!("{RUSTC_METADATA_ARG_PREFIX}{metadata}");
            is_replaced = true;
        }
    }
    debug_assert!(is_replaced);
}

#[cfg(test)]
pub(super) fn replace_profile_codegen_args(args: &mut [String], profile: &str, dual_use: bool) {
    debug_assert!(!args.is_empty());
    debug_assert!(!profile.is_empty());
    if let Ok(policy) = resolve_build_override_policy(profile, dual_use) {
        replace_profile_codegen_args_with_settings(args, &policy.settings);
    }
}

pub(super) fn replace_profile_codegen_args_with_settings(args: &mut [String], settings: &CargoProfileSettings) {
    debug_assert!(!args.is_empty());
    debug_assert!(!settings.opt_level.is_empty());
    let replacements = profile_codegen_args(settings);
    let mut replaced_count = 0usize;
    let (replacement_pairs, _) = replacements.as_chunks::<RUSTC_CODEGEN_ARGUMENT_PAIR_WIDTH>();
    for replacement in replacement_pairs {
        debug_assert_eq!(replacement[0], RUSTC_CODEGEN_OPTION_FLAG);
        let Some((key, _)) = replacement[1].split_once('=') else {
            continue;
        };
        for arg in args.iter_mut() {
            if arg.starts_with(key) && arg.as_bytes().get(key.len()) == Some(&b'=') {
                *arg = replacement[1].clone();
                replaced_count = replaced_count.saturating_add(1);
                break;
            }
        }
    }
    debug_assert_eq!(replaced_count, PROFILE_CODEGEN_SETTING_COUNT);
}

pub(super) struct RetaggedRustcMetadataInputs<'a> {
    pub(super) base_metadata: &'a str,
    pub(super) execution_kind: &'a str,
    pub(super) mode: &'a str,
    pub(super) profile_material: &'a str,
}

pub(super) fn retagged_rustc_metadata_hash(inputs: RetaggedRustcMetadataInputs<'_>) -> String {
    let RetaggedRustcMetadataInputs {
        base_metadata,
        execution_kind,
        mode,
        profile_material,
    } = inputs;
    debug_assert!(!base_metadata.is_empty());
    debug_assert!(!execution_kind.is_empty());
    debug_assert!(!mode.is_empty());
    debug_assert!(!profile_material.is_empty());
    let material = [base_metadata, execution_kind, mode, profile_material].join("\0");
    let hex = blake3::hash(material.as_bytes()).to_hex().to_string();
    debug_assert!(hex.len() >= RUSTC_METADATA_HEX_CHARS);
    hex[..RUSTC_METADATA_HEX_CHARS].to_string()
}

pub(crate) fn deterministic_release_path_remaps(
    root: &Path,
    execution_output_root: Option<&Path>,
) -> Vec<RustPathRemap> {
    debug_assert!(root.is_absolute());
    let mut remaps = vec![RustPathRemap {
        from: normalize_path_string(root),
        to: DETERMINISTIC_RELEASE_SOURCE_PREFIX.to_string(),
    }];
    if let Some(output_root) = execution_output_root {
        let absolute_output_root = absolute_path_from(output_root, root);
        remaps.push(RustPathRemap {
            from: normalize_path_string(&absolute_output_root),
            to: DETERMINISTIC_RELEASE_EXECUTION_PREFIX.to_string(),
        });
    }
    normalize_path_remaps(&mut remaps);
    remaps
}

pub(crate) fn deterministic_release_path_remaps_with_c_compiler(
    root: &Path,
    execution_output_root: Option<&Path>,
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> Vec<RustPathRemap> {
    let mut remaps = deterministic_release_path_remaps(root, execution_output_root);
    append_receipt_bound_c_compiler_path_remaps(&mut remaps, selected_c_compiler);
    remaps
}

pub(super) fn append_receipt_bound_c_compiler_path_remaps(
    remaps: &mut Vec<RustPathRemap>,
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) {
    let Some(route) = selected_c_compiler else {
        return;
    };
    let Some(root) = receipt_bound_c_compiler_toolchain_root(route) else {
        return;
    };
    remaps.push(RustPathRemap {
        from: normalize_path_string(&root),
        to: DETERMINISTIC_RELEASE_PROVIDER_C_TOOLCHAIN_PREFIX.to_string(),
    });
    normalize_path_remaps(remaps);
}

pub(super) fn receipt_bound_c_compiler_toolchain_root(
    route: &crate::source_toolchain_closure::ReceiptBoundCCompilerRoute,
) -> Option<PathBuf> {
    let path = Path::new(&route.execution_path);
    if !path.is_absolute() {
        return None;
    }
    let parent = path.parent()?;
    if parent.file_name() == Some(OsStr::new(PROVIDER_BIN_DIR_NAME)) {
        return parent.parent().map(Path::to_path_buf);
    }
    Some(parent.to_path_buf())
}

pub(super) fn normalize_path_remaps(remaps: &mut Vec<RustPathRemap>) {
    remaps.sort();
    remaps.dedup();
}

pub(super) fn remaps_by_specificity(remaps: &[RustPathRemap]) -> Vec<&RustPathRemap> {
    let mut ordered = remaps.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        right
            .from
            .len()
            .cmp(&left.from.len())
            .then_with(|| left.from.cmp(&right.from))
            .then_with(|| left.to.cmp(&right.to))
    });
    ordered
}

pub(super) fn append_rustc_path_remap_args(args: &mut Vec<String>, remaps: &[RustPathRemap]) {
    for remap in remaps_by_specificity(remaps) {
        debug_assert!(!remap.from.is_empty());
        debug_assert!(!remap.to.is_empty());
        args.push(RUSTC_REMAP_PATH_PREFIX_FLAG.to_string());
        args.push(format!("{}{}{}", remap.from, RUSTC_REMAP_SEPARATOR, remap.to));
    }
}

pub(super) fn remap_normalized_path_string(path: &Path, remaps: &[RustPathRemap]) -> String {
    remap_normalized_text(&normalize_path_string(path), remaps)
}

pub(super) fn remap_normalized_text(value: &str, remaps: &[RustPathRemap]) -> String {
    debug_assert!(!value.is_empty());
    for remap in remaps_by_specificity(remaps) {
        debug_assert!(!remap.from.is_empty());
        debug_assert!(!remap.to.is_empty());
        if value == remap.from {
            return remap.to.clone();
        }
        let prefix = format!("{}/", remap.from);
        if let Some(suffix) = value.strip_prefix(&prefix) {
            return format!("{}/{suffix}", remap.to);
        }
    }
    value.to_string()
}

pub(super) fn execution_source_closure_digest(
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> String {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if !options.deterministic_release_paths {
        return source_closure.digest_blake3.clone();
    }
    let sources = source_closure
        .sources
        .iter()
        .cloned()
        .map(|mut source| {
            source.manifest_path = remap_normalized_text(&source.manifest_path, &options.path_remaps);
            source
        })
        .collect::<Vec<_>>();
    match source_closure_digest(&sources, &source_closure.blockers) {
        Ok(digest) => digest,
        Err(error) => blake3::hash(
            format!("deterministic-source-closure-serialization-error:{}:{error}", source_closure.digest_blake3)
                .as_bytes(),
        )
        .to_hex()
        .to_string(),
    }
}

pub(super) fn rustc_linker_arg(linker: &Path, options: &RustPlanOptions) -> String {
    if options.deterministic_release_paths {
        return format!("linker={DETERMINISTIC_RELEASE_LINKER}");
    }
    format!("linker={}", normalize_path_string(linker))
}

pub(super) fn reviewable_rustc_source_path(source_path: &str, options: &RustPlanOptions) -> String {
    let normalized = normalize_path_string(Path::new(source_path));
    if !options.deterministic_release_paths {
        return normalized;
    }
    for remap in &options.path_remaps {
        debug_assert!(!remap.from.is_empty());
        let prefix = format!("{}/", remap.from);
        if let Some(relative) = normalized.strip_prefix(&prefix) {
            return relative.to_string();
        }
    }
    normalized
}

pub(super) struct CompileTimeManifestDirInputs<'a> {
    pub(super) package_root: &'a str,
    pub(super) target_kind: &'a str,
    pub(super) options: &'a RustPlanOptions,
}

pub(super) fn compile_time_manifest_dir(inputs: CompileTimeManifestDirInputs<'_>) -> String {
    let CompileTimeManifestDirInputs {
        package_root,
        target_kind,
        options,
    } = inputs;
    let path = Path::new(package_root);
    if target_kind == "custom-build" {
        return normalize_path_string(path);
    }
    if options.deterministic_release_paths {
        return remap_normalized_path_string(path, &options.path_remaps);
    }
    normalize_path_string(path)
}

pub(super) fn insert_deterministic_release_compile_env(env: &mut BTreeMap<String, String>, options: &RustPlanOptions) {
    if !options.deterministic_release_paths {
        return;
    }
    env.insert(SNIX_BUILD_SANDBOX_SHELL_ENV.to_string(), DETERMINISTIC_RELEASE_SANDBOX_SHELL.to_string());
}

pub(super) fn c_compiler_family_supports_prefix_map(compiler_family: &str) -> bool {
    C_PREFIX_MAP_COMPILER_FAMILIES.contains(&compiler_family)
}

pub(super) fn c_prefix_map_candidate(remap: &RustPathRemap) -> bool {
    !remap.from.is_empty() && !remap.to.is_empty() && remap.from != remap.to && Path::new(&remap.from).is_absolute()
}

pub(super) fn remaps_by_c_prefix_application_order(remaps: &[RustPathRemap]) -> Vec<&RustPathRemap> {
    let mut ordered = remaps_by_specificity(remaps);
    ordered.reverse();
    ordered
}

pub(super) fn c_prefix_map_flags(
    remaps: &[RustPathRemap],
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) -> Option<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let route = selected_c_compiler?;
    if !c_compiler_family_supports_prefix_map(&route.compiler_family) {
        return None;
    }
    let mut flags = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut seen = BTreeSet::new();
    for remap in remaps_by_c_prefix_application_order(remaps) {
        if !c_prefix_map_candidate(remap) {
            continue;
        }
        for prefix in C_PREFIX_MAP_FLAG_PREFIXES {
            let flag = format!("{prefix}={}={}", remap.from, remap.to);
            if seen.insert(flag.clone()) {
                flags.push(flag);
            }
        }
    }
    if flags.is_empty() {
        return None;
    }
    Some(flags.join(ENV_FLAG_SEPARATOR_STR))
}

pub(super) struct AppendEnvFlagsInputs<'a> {
    pub(super) env: &'a mut BTreeMap<String, String>,
    pub(super) key: &'a str,
    pub(super) flags: &'a str,
}

pub(super) fn append_env_flags(inputs: AppendEnvFlagsInputs<'_>) {
    let AppendEnvFlagsInputs { env, key, flags } = inputs;
    debug_assert!(!key.is_empty());
    debug_assert!(!flags.is_empty());
    match env.get_mut(key) {
        Some(value) if !value.is_empty() => {
            value.push(ENV_FLAG_SEPARATOR);
            value.push_str(flags);
        }
        _ => {
            env.insert(key.to_string(), flags.to_string());
        }
    }
}

pub(super) fn append_c_prefix_map_env(env: &mut BTreeMap<String, String>, flags: &str) {
    debug_assert!(!flags.is_empty());
    for key in C_PREFIX_MAP_ENV_KEYS {
        append_env_flags(AppendEnvFlagsInputs { env, key, flags });
    }
}

pub(super) fn append_deterministic_c_prefix_map_env(
    env: &mut BTreeMap<String, String>,
    rustc_args: &[String],
    selected_c_compiler: Option<&crate::source_toolchain_closure::ReceiptBoundCCompilerRoute>,
) {
    let remaps = rustc_reviewable_path_remaps(rustc_args);
    let Some(flags) = c_prefix_map_flags(&remaps, selected_c_compiler) else {
        return;
    };
    append_c_prefix_map_env(env, &flags);
}

pub(super) struct RustcMetadataDisambiguatorInputs<'a> {
    pub(super) package_id: &'a str,
    pub(super) target_name: &'a str,
    pub(super) target_kind: &'a str,
    pub(super) mode: &'a str,
    pub(super) profile: &'a str,
    pub(super) source_digest: &'a SourceDigest,
    pub(super) selected_features: &'a [String],
    pub(super) crate_types: &'a [String],
}

pub(super) fn rustc_unit_metadata_disambiguator(inputs: RustcMetadataDisambiguatorInputs<'_>) -> String {
    let settings = resolved_profile_policy(inputs.profile).settings;
    rustc_unit_metadata_disambiguator_with_settings(inputs, &settings)
}

pub(super) fn rustc_unit_metadata_disambiguator_with_settings(
    inputs: RustcMetadataDisambiguatorInputs<'_>,
    settings: &CargoProfileSettings,
) -> String {
    let RustcMetadataDisambiguatorInputs {
        package_id,
        target_name,
        target_kind,
        mode,
        profile,
        source_digest,
        selected_features,
        crate_types,
    } = inputs;
    debug_assert!(!package_id.is_empty());
    debug_assert!(!target_name.is_empty());
    debug_assert!(!target_kind.is_empty());
    debug_assert!(!mode.is_empty());
    debug_assert!(!profile.is_empty());
    debug_assert!(!source_digest.value.is_empty());
    let profile_material = profile_metadata_material(profile, settings);
    let mut features = selected_features.to_vec();
    features.sort();
    let mut crate_types = crate_types.to_vec();
    crate_types.sort();
    let material = [
        package_id,
        target_name,
        target_kind,
        mode,
        profile_material.as_str(),
        source_digest.algorithm.as_str(),
        source_digest.value.as_str(),
        &features.join(","),
        &crate_types.join(","),
    ]
    .join("\0");
    let hex = blake3::hash(material.as_bytes()).to_hex().to_string();
    debug_assert!(hex.len() >= RUSTC_METADATA_HEX_CHARS);
    hex[..RUSTC_METADATA_HEX_CHARS].to_string()
}

pub(super) struct NativeRustcArgsInputs<'a> {
    pub(super) package_id: &'a str,
    pub(super) package_name: &'a str,
    pub(super) package_root: &'a str,
    pub(super) target_name: &'a str,
    pub(super) target_kind: &'a str,
    pub(super) crate_name: &'a str,
    pub(super) edition: &'a str,
    pub(super) source_path: &'a str,
    pub(super) mode: &'a str,
    pub(super) source_digest: &'a SourceDigest,
    pub(super) selected_features: &'a [String],
    pub(super) crate_types: &'a [String],
    pub(super) dependencies: &'a [RustDependencyArtifact],
    pub(super) execution_kind: &'a str,
    pub(super) is_proc_macro: bool,
    pub(super) needs_linker: bool,
}

pub(super) fn native_rustc_args(
    inputs: NativeRustcArgsInputs<'_>,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> (Vec<String>, String) {
    debug_assert!(!inputs.package_id.is_empty());
    debug_assert!(!inputs.crate_name.is_empty());
    let mut args = vec![
        "--crate-name".to_string(),
        inputs.crate_name.to_string(),
        "--edition".to_string(),
        inputs.edition.to_string(),
        reviewable_rustc_source_path(inputs.source_path, options),
        "--emit=link".to_string(),
    ];
    for crate_type in rustc_crate_types(inputs.crate_types, inputs.target_kind) {
        args.push("--crate-type".to_string());
        args.push(crate_type);
    }
    let profile_policy = resolved_unit_manifest_profile(
        options,
        source_closure,
        RecordedProfilePolicyInputs {
            package_id: inputs.package_id,
            package_name: Some(inputs.package_name),
            package_root: Some(inputs.package_root),
            execution_kind: inputs.execution_kind,
        },
        false,
    );
    let profile_settings = profile_policy
        .build_override
        .as_ref()
        .map_or(&profile_policy.settings, |build_override| &build_override.settings);
    append_resolved_profile_codegen_args(&mut args, profile_settings);
    let rustc_metadata_hash = rustc_unit_metadata_disambiguator_with_settings(
        RustcMetadataDisambiguatorInputs {
            package_id: inputs.package_id,
            target_name: inputs.target_name,
            target_kind: inputs.target_kind,
            mode: inputs.mode,
            profile: &options.profile,
            source_digest: inputs.source_digest,
            selected_features: inputs.selected_features,
            crate_types: inputs.crate_types,
        },
        profile_settings,
    );
    append_rustc_metadata_args(&mut args, &rustc_metadata_hash);
    append_rustc_feature_cfg_args(&mut args, inputs.selected_features);
    append_cap_lints_args(&mut args, inputs.package_id, source_closure);
    if inputs.is_proc_macro {
        args.push(RUSTC_EXTERN_FLAG.to_string());
        args.push(RUSTC_PROC_MACRO_EXTERN.to_string());
    }
    if inputs.needs_linker
        && let Some(linker) = resolve_tool_path("cc")
    {
        args.push(RUSTC_CODEGEN_OPTION_FLAG.to_string());
        args.push(rustc_linker_arg(&linker, options));
    }
    for dependency in inputs.dependencies {
        args.push(RUSTC_EXTERN_FLAG.to_string());
        args.push(format!("{}={}", dependency.name, dependency.artifact));
    }
    append_rustc_path_remap_args(&mut args, &options.path_remaps);
    (args, rustc_metadata_hash)
}

pub(super) struct NativeRustEnvInputs<'a> {
    pub(super) package_id: &'a str,
    pub(super) package_name: &'a str,
    pub(super) package_root: &'a str,
    pub(super) package_links: Option<&'a str>,
    pub(super) cargo_package_env: &'a BTreeMap<String, String>,
    pub(super) target_kind: &'a str,
    pub(super) execution_kind: &'a str,
    pub(super) mode: &'a str,
}

pub(super) fn native_rust_env(
    inputs: NativeRustEnvInputs<'_>,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> BTreeMap<String, String> {
    debug_assert!(!inputs.package_name.is_empty());
    debug_assert!(!inputs.execution_kind.is_empty());
    let mut env = BTreeMap::new();
    env.insert("CRATE_KIND".to_string(), inputs.target_kind.to_string());
    env.insert(RUST_UNIT_EXECUTION_KIND_ENV.to_string(), inputs.execution_kind.to_string());
    env.insert("MODE".to_string(), inputs.mode.to_string());
    env.insert("PACKAGE_ID".to_string(), inputs.package_id.to_string());
    env.insert("PROFILE".to_string(), options.profile.clone());
    env.insert(BUILD_SCRIPT_HOST_ENV.to_string(), options.host_triple.clone());
    env.insert("SOURCE_CLOSURE_DIGEST".to_string(), execution_source_closure_digest(source_closure, options));
    append_profile_build_override_markers(&mut env, inputs.execution_kind, false);
    append_recorded_profile_policies(
        &mut env,
        RecordedProfilePolicyInputs {
            package_id: inputs.package_id,
            package_name: Some(inputs.package_name),
            package_root: Some(inputs.package_root),
            execution_kind: inputs.execution_kind,
        },
        source_closure,
        options,
    );
    append_cargo_package_env(&mut env, inputs.cargo_package_env);
    env.insert(BUILD_SCRIPT_CARGO_PKG_NAME_ENV.to_string(), inputs.package_name.to_string());
    env.insert(
        BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(),
        compile_time_manifest_dir(CompileTimeManifestDirInputs {
            package_root: inputs.package_root,
            target_kind: inputs.target_kind,
            options,
        }),
    );
    insert_deterministic_release_compile_env(&mut env, options);
    if let Some(links) = inputs.package_links {
        env.insert(PACKAGE_LINKS_ENV.to_string(), links.to_string());
    }
    if let Some(target) = options.targets.first() {
        env.insert("TARGET".to_string(), target.clone());
    }
    env
}

pub(super) fn native_derivation_inputs(
    package_id: &str,
    source_digest: &SourceDigest,
    dependencies: &[RustDependencyArtifact],
    host_artifacts: &[RustHostArtifact],
) -> Vec<String> {
    let mut inputs = vec![format!("source:{package_id}:{}", source_digest.value)];
    inputs.extend(dependencies.iter().map(|dependency| dependency.artifact.clone()));
    inputs.extend(host_artifacts.iter().map(|artifact| artifact.artifact.clone()));
    inputs.sort();
    inputs.dedup();
    inputs
}

pub(super) fn native_target_rustc_args_inputs(unit: &NativeRustUnitSummary) -> NativeRustcArgsInputs<'_> {
    NativeRustcArgsInputs {
        package_id: &unit.package_id,
        package_name: &unit.package_name,
        package_root: &unit.package_root,
        target_name: &unit.target_name,
        target_kind: &unit.target_kind,
        crate_name: &unit.crate_name,
        edition: &unit.edition,
        source_path: &unit.source_path,
        mode: &unit.mode,
        source_digest: &unit.source_digest,
        selected_features: &unit.selected_features,
        crate_types: &unit.crate_types,
        dependencies: &unit.dependency_artifacts,
        execution_kind: TARGET_EXECUTION_KIND,
        is_proc_macro: false,
        needs_linker: unit.target_kind == "bin",
    }
}

pub(super) fn native_host_rustc_args_inputs(unit: &NativeHostUnitSummary) -> NativeRustcArgsInputs<'_> {
    NativeRustcArgsInputs {
        package_id: &unit.package_id,
        package_name: &unit.package_name,
        package_root: &unit.package_root,
        target_name: &unit.target_name,
        target_kind: &unit.target_kind,
        crate_name: &unit.crate_name,
        edition: &unit.edition,
        source_path: &unit.source_path,
        mode: &unit.mode,
        source_digest: &unit.source_digest,
        selected_features: &unit.selected_features,
        crate_types: &unit.crate_types,
        dependencies: &unit.dependency_artifacts,
        execution_kind: HOST_EXECUTION_KIND,
        is_proc_macro: unit.target_kind == "proc-macro",
        needs_linker: true,
    }
}

pub(super) fn native_unit_derivation(
    unit: &NativeRustUnitSummary,
    consumed_host_artifacts: Vec<RustHostArtifact>,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> RustUnitDerivationSummary {
    debug_assert!(!unit.package_name.is_empty());
    debug_assert!(!unit.package_root.is_empty());
    debug_assert!(!unit.cargo_package_env.is_empty());
    let (args, rustc_metadata_hash) = native_rustc_args(native_target_rustc_args_inputs(unit), source_closure, options);
    let args_digest = blake3::hash(args.join("\0").as_bytes()).to_hex().to_string();
    let env = native_rust_env(
        NativeRustEnvInputs {
            package_id: &unit.package_id,
            package_name: &unit.package_name,
            package_root: &unit.package_root,
            package_links: unit.package_links.as_deref(),
            cargo_package_env: &unit.cargo_package_env,
            target_kind: &unit.target_kind,
            execution_kind: TARGET_EXECUTION_KIND,
            mode: &unit.mode,
        },
        source_closure,
        options,
    );
    let inputs = native_derivation_inputs(
        &unit.package_id,
        &unit.source_digest,
        &unit.dependency_artifacts,
        &consumed_host_artifacts,
    );
    RustUnitDerivationSummary {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: TARGET_EXECUTION_KIND.to_string(),
        selected_triple: active_rust_target(options),
        rustc_metadata_hash,
        crate_types: unit.crate_types.clone(),
        mode: unit.mode.clone(),
        profile: options.profile.clone(),
        source_digest: unit.source_digest.clone(),
        dependency_artifacts: unit.dependency_artifacts.clone(),
        consumed_host_artifacts,
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: derivation_name(&unit.target_name, native_unit_index(&unit.unit_id)),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args,
            outputs: vec!["out".to_string()],
            env,
            inputs,
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: args_digest,
    }
}

pub(super) fn native_host_unit_derivation(
    unit: &NativeHostUnitSummary,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> RustUnitDerivationSummary {
    debug_assert!(!unit.package_name.is_empty());
    debug_assert!(!unit.package_root.is_empty());
    debug_assert!(!unit.cargo_package_env.is_empty());
    let (args, rustc_metadata_hash) = native_rustc_args(native_host_rustc_args_inputs(unit), source_closure, options);
    let args_digest = blake3::hash(args.join("\0").as_bytes()).to_hex().to_string();
    let env = native_rust_env(
        NativeRustEnvInputs {
            package_id: &unit.package_id,
            package_name: &unit.package_name,
            package_root: &unit.package_root,
            package_links: unit.package_links.as_deref(),
            cargo_package_env: &unit.cargo_package_env,
            target_kind: &unit.target_kind,
            execution_kind: HOST_EXECUTION_KIND,
            mode: &unit.mode,
        },
        source_closure,
        options,
    );
    let inputs = native_derivation_inputs(
        &unit.package_id,
        &unit.source_digest,
        &unit.dependency_artifacts,
        &unit.consumed_host_artifacts,
    );
    RustUnitDerivationSummary {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: HOST_EXECUTION_KIND.to_string(),
        selected_triple: options.host_triple.clone(),
        rustc_metadata_hash,
        crate_types: unit.crate_types.clone(),
        mode: unit.mode.clone(),
        profile: options.profile.clone(),
        source_digest: unit.source_digest.clone(),
        dependency_artifacts: unit.dependency_artifacts.clone(),
        consumed_host_artifacts: unit.consumed_host_artifacts.clone(),
        metadata_dependencies: unit.metadata_dependencies.clone(),
        generated_metadata: unit.generated_metadata.clone(),
        derivation: ReviewableRustDerivation {
            name: derivation_name(&unit.target_name, native_unit_index(&unit.unit_id)),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args,
            outputs: vec!["out".to_string()],
            env,
            inputs,
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: args_digest,
    }
}

pub(super) fn add_host_dependency_derivations(derivations: &mut Vec<RustUnitDerivationSummary>, host_triple: &str) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let target_libs_by_unit_id = target_lib_derivations_by_unit_id(derivations);
    let target_libs_by_package = target_lib_derivation_ids_by_package(derivations);
    let required_target_ids =
        host_dependency_target_unit_ids(derivations, &target_libs_by_unit_id, &target_libs_by_package);
    let dual_use_target_ids =
        target_dependency_target_unit_ids(derivations, &target_libs_by_unit_id, &target_libs_by_package);
    if required_target_ids.is_empty() {
        return;
    }
    let host_id_by_target_id = required_target_ids
        .iter()
        .map(|target_id| (target_id.clone(), host_dependency_unit_id(target_id)))
        .collect::<BTreeMap<_, _>>();
    let host_id_by_package = target_libs_by_package
        .iter()
        .filter(|(_package_id, target_id)| required_target_ids.contains(*target_id))
        .map(|(package_id, target_id)| (package_id.clone(), host_dependency_unit_id(target_id)))
        .collect::<BTreeMap<_, _>>();
    for derivation in derivations.iter_mut() {
        if is_supported_host_unit(derivation) {
            remap_dependency_artifacts_to_host_variants(
                &mut derivation.dependency_artifacts,
                &host_id_by_target_id,
                &host_id_by_package,
            );
        }
    }
    for target_id in required_target_ids {
        let Some(target_unit) = target_libs_by_unit_id.get(&target_id) else {
            continue;
        };
        let is_dual_use = dual_use_target_ids.contains(&target_id);
        let host_unit = host_dependency_derivation(
            target_unit,
            &host_id_by_target_id,
            &host_id_by_package,
            is_dual_use,
            host_triple,
        );
        derivations.push(host_unit);
    }
}

pub(super) fn target_lib_derivations_by_unit_id(
    derivations: &[RustUnitDerivationSummary],
) -> BTreeMap<String, RustUnitDerivationSummary> {
    derivations
        .iter()
        .filter(|unit| is_supported_target_unit(unit) && unit.target_kind == "lib")
        .map(|unit| (unit.unit_id.clone(), unit.clone()))
        .collect()
}

pub(super) fn target_lib_derivation_ids_by_package(
    derivations: &[RustUnitDerivationSummary],
) -> BTreeMap<String, String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut by_package = BTreeMap::new();
    let mut ambiguous_packages = BTreeSet::new();
    for unit in derivations.iter().filter(|unit| is_supported_target_unit(unit) && unit.target_kind == "lib") {
        match by_package.get(&unit.package_id) {
            Some(existing_unit_id) if existing_unit_id != &unit.unit_id => {
                ambiguous_packages.insert(unit.package_id.clone());
            }
            Some(_existing_unit_id) => {}
            None => {
                insert_btree_entry_with_bound(
                    &mut by_package,
                    unit.package_id.clone(),
                    unit.unit_id.clone(),
                    derivations.len(),
                );
            }
        }
    }
    for package_id in ambiguous_packages {
        by_package.remove(&package_id);
    }
    by_package
}

pub(super) fn host_dependency_target_unit_ids(
    derivations: &[RustUnitDerivationSummary],
    target_libs_by_unit_id: &BTreeMap<String, RustUnitDerivationSummary>,
    target_libs_by_package: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut queue = VecDeque::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for unit in derivations.iter().filter(|unit| is_supported_host_unit(unit)) {
        enqueue_host_dependency_targets(
            &unit.dependency_artifacts,
            target_libs_by_unit_id,
            target_libs_by_package,
            &mut queue,
        );
    }
    let mut required = BTreeSet::new();
    while let Some(unit_id) = queue.pop_front() {
        if !required.insert(unit_id.clone()) {
            continue;
        }
        let Some(unit) = target_libs_by_unit_id.get(&unit_id) else {
            continue;
        };
        enqueue_host_dependency_targets(
            &unit.dependency_artifacts,
            target_libs_by_unit_id,
            target_libs_by_package,
            &mut queue,
        );
    }
    required
}

pub(super) fn target_dependency_target_unit_ids(
    derivations: &[RustUnitDerivationSummary],
    target_libs_by_unit_id: &BTreeMap<String, RustUnitDerivationSummary>,
    target_libs_by_package: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut dual_use = BTreeSet::new();
    for unit in derivations.iter().filter(|unit| is_supported_target_unit(unit)) {
        for dependency in &unit.dependency_artifacts {
            if let Some(unit_id) =
                target_lib_unit_id_for_dependency(dependency, target_libs_by_unit_id, target_libs_by_package)
            {
                dual_use.insert(unit_id);
            }
        }
    }
    dual_use
}

pub(super) fn enqueue_host_dependency_targets(
    dependencies: &[RustDependencyArtifact],
    target_libs_by_unit_id: &BTreeMap<String, RustUnitDerivationSummary>,
    target_libs_by_package: &BTreeMap<String, String>,
    queue: &mut VecDeque<String>,
) {
    for dependency in dependencies {
        if let Some(unit_id) =
            target_lib_unit_id_for_dependency(dependency, target_libs_by_unit_id, target_libs_by_package)
        {
            queue.push_back(unit_id);
        }
    }
}

pub(super) fn target_lib_unit_id_for_dependency(
    dependency: &RustDependencyArtifact,
    target_libs_by_unit_id: &BTreeMap<String, RustUnitDerivationSummary>,
    target_libs_by_package: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(producer_unit_id) = &dependency.producer_unit_id
        && target_libs_by_unit_id.contains_key(producer_unit_id)
    {
        return Some(producer_unit_id.clone());
    }
    target_libs_by_package.get(&dependency.package_id).cloned()
}

fn apply_host_dependency_profile_policy(
    host_unit: &mut RustUnitDerivationSummary,
    base_metadata: &str,
    dual_use: bool,
) {
    let host_policy_key = if dual_use {
        PROFILE_DUAL_HOST_POLICY_ENV
    } else {
        PROFILE_HOST_POLICY_ENV
    };
    let recorded_host_policy = host_unit
        .derivation
        .env
        .get(host_policy_key)
        .and_then(|serialized| serde_json::from_str::<CargoProfilePolicy>(serialized).ok());
    let fallback_policy = if recorded_host_policy.is_none() {
        resolve_unit_profile_policy(&host_unit.profile, true, dual_use).ok()
    } else {
        None
    };
    let policy = recorded_host_policy.as_ref().or(fallback_policy.as_ref());
    let settings = policy.map(|policy| {
        policy.build_override.as_ref().map_or(&policy.settings, |build_override| &build_override.settings)
    });
    let profile_material = settings.map_or_else(
        || {
            if host_unit.profile.is_empty() {
                DEFAULT_CARGO_PROFILE.to_string()
            } else {
                host_unit.profile.clone()
            }
        },
        |settings| profile_metadata_material(&host_unit.profile, settings),
    );
    host_unit.rustc_metadata_hash = retagged_rustc_metadata_hash(RetaggedRustcMetadataInputs {
        base_metadata,
        execution_kind: HOST_DEPENDENCY_EXECUTION_KIND,
        mode: HOST_DEPENDENCY_MODE,
        profile_material: &profile_material,
    });
    replace_rustc_metadata_arg(&mut host_unit.derivation.args, &host_unit.rustc_metadata_hash);
    if let Some(settings) = settings {
        replace_profile_codegen_args_with_settings(&mut host_unit.derivation.args, settings);
    }
    if let Some(policy) = recorded_host_policy
        && let Ok(serialized) = serde_json::to_string(&policy)
    {
        host_unit.derivation.env.insert(PROFILE_POLICY_ENV.to_string(), serialized);
    }
}

pub(super) fn host_dependency_derivation(
    target_unit: &RustUnitDerivationSummary,
    host_id_by_target_id: &BTreeMap<String, String>,
    host_id_by_package: &BTreeMap<String, String>,
    dual_use: bool,
    host_triple: &str,
) -> RustUnitDerivationSummary {
    debug_assert!(is_supported_target_unit(target_unit));
    debug_assert_eq!(target_unit.target_kind, "lib");
    let mut host_unit = target_unit.clone();
    host_unit.unit_id = host_dependency_unit_id(&target_unit.unit_id);
    host_unit.execution_kind = HOST_DEPENDENCY_EXECUTION_KIND.to_string();
    host_unit.selected_triple = host_triple.to_string();
    host_unit.mode = HOST_DEPENDENCY_MODE.to_string();
    apply_host_dependency_profile_policy(&mut host_unit, &target_unit.rustc_metadata_hash, dual_use);
    host_unit.rustc_args_digest_blake3 =
        blake3::hash(host_unit.derivation.args.join("\0").as_bytes()).to_hex().to_string();
    host_unit.derivation.name = format!("{}-host", target_unit.derivation.name);
    host_unit.derivation.env.insert("CRATE_KIND".to_string(), HOST_DEPENDENCY_CRATE_KIND.to_string());
    host_unit
        .derivation
        .env
        .insert(RUST_UNIT_EXECUTION_KIND_ENV.to_string(), HOST_DEPENDENCY_EXECUTION_KIND.to_string());
    host_unit.derivation.env.insert("MODE".to_string(), HOST_DEPENDENCY_MODE.to_string());
    append_profile_build_override_markers(&mut host_unit.derivation.env, HOST_DEPENDENCY_EXECUTION_KIND, dual_use);
    remap_dependency_artifacts_to_host_variants(
        &mut host_unit.dependency_artifacts,
        host_id_by_target_id,
        host_id_by_package,
    );
    refresh_derivation_dependency_inputs(&mut host_unit);
    host_unit
}

pub(super) fn remap_dependency_artifacts_to_host_variants(
    dependencies: &mut [RustDependencyArtifact],
    host_id_by_target_id: &BTreeMap<String, String>,
    host_id_by_package: &BTreeMap<String, String>,
) {
    for dependency in dependencies {
        if let Some(producer_unit_id) = &dependency.producer_unit_id {
            if let Some(host_unit_id) = host_id_by_target_id.get(producer_unit_id) {
                dependency.producer_unit_id = Some(host_unit_id.clone());
            }
            continue;
        }
        if let Some(host_unit_id) = host_id_by_package.get(&dependency.package_id) {
            dependency.producer_unit_id = Some(host_unit_id.clone());
        }
    }
}

pub(super) fn refresh_derivation_dependency_inputs(unit: &mut RustUnitDerivationSummary) {
    let mut inputs = vec![format!("source:{}:{}", unit.package_id, unit.source_digest.value)];
    inputs.extend(unit.dependency_artifacts.iter().map(|dependency| dependency.artifact.clone()));
    inputs.extend(unit.consumed_host_artifacts.iter().map(|artifact| artifact.artifact.clone()));
    inputs.sort();
    inputs.dedup();
    unit.derivation.inputs = inputs;
}

pub(super) fn host_dependency_unit_id(target_unit_id: &str) -> String {
    debug_assert!(!target_unit_id.is_empty());
    format!("{target_unit_id}{HOST_DEPENDENCY_UNIT_ID_SUFFIX}")
}

pub(super) fn append_cargo_package_env(env: &mut BTreeMap<String, String>, package_env: &BTreeMap<String, String>) {
    for (key, value) in package_env {
        debug_assert!(key.starts_with("CARGO_PKG_") || key == BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV);
        env.insert(key.clone(), value.clone());
    }
}

pub(super) fn native_unit_index(unit_id: &str) -> usize {
    unit_id.split(':').next().and_then(|value| value.parse::<usize>().ok()).unwrap_or(0)
}

pub(super) fn cargo_unit_graph_oracle_digest(unit_graph: &Value) -> Result<String, RunError> {
    let canonical = serde_json::to_vec(unit_graph)
        .map_err(|err| RunError::Internal(format!("canonicalizing Cargo unit graph oracle: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_unit_graph_digest(
    units: &[NativeRustUnitSummary],
    blockers: &[NativeUnitGraphPlanningBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        units: &'a [NativeRustUnitSummary],
        blockers: &'a [NativeUnitGraphPlanningBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable { units, blockers })
        .map_err(|err| RunError::Internal(format!("canonicalizing native Rust unit graph: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_unit_oracle_comparison_digest(
    native_units: &[NativeRustUnitSummary],
    cargo_units: &[RustUnitDerivationSummary],
    blockers: &[NativeUnitGraphPlanningBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        native_facts: Vec<String>,
        cargo_facts: Vec<String>,
        blockers: &'a [NativeUnitGraphPlanningBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        native_facts: comparable_native_unit_facts(native_units),
        cargo_facts: comparable_cargo_unit_facts(cargo_units),
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native unit graph oracle comparison: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct NativeUnitBlockerInputs<'a> {
    pub(super) unit_id: Option<String>,
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn native_unit_blocker(inputs: NativeUnitBlockerInputs<'_>) -> NativeUnitGraphPlanningBlocker {
    NativeUnitGraphPlanningBlocker {
        unit_id: inputs.unit_id,
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
    }
}

#[cfg(test)]
pub(super) fn summarize_unit_derivation_graph(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> Result<UnitDerivationGraphSummary, RunError> {
    summarize_unit_derivation_graph_with_native(unit_graph, source_closure, options, None, None)
}

pub(super) fn summarize_unit_derivation_graph_with_native(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
    native_unit_graph: Option<&NativeUnitGraphPlanningSummary>,
    native_host_unit_graph: Option<&NativeHostUnitGraphPlanningSummary>,
) -> Result<UnitDerivationGraphSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(native_unit_graph) = native_unit_graph {
        if !native_unit_graph.ready {
            return blocked_unit_derivation_graph_from_native(native_unit_graph, native_host_unit_graph);
        }
        if let Some(native_host_unit_graph) = native_host_unit_graph {
            if !native_host_unit_graph.ready {
                return blocked_unit_derivation_graph_from_native(native_unit_graph, Some(native_host_unit_graph));
            }
            return summarize_native_unit_derivation_graph(
                native_unit_graph,
                Some(native_host_unit_graph),
                source_closure,
                options,
            );
        }
        return summarize_native_unit_derivation_graph(native_unit_graph, None, source_closure, options);
    }
    summarize_cargo_unit_derivation_graph(unit_graph, source_closure, options)
}

pub(super) fn blocked_unit_derivation_graph_from_native(
    native_unit_graph: &NativeUnitGraphPlanningSummary,
    native_host_unit_graph: Option<&NativeHostUnitGraphPlanningSummary>,
) -> Result<UnitDerivationGraphSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut blockers = native_unit_graph
        .blockers
        .iter()
        .map(|blocker| UnitDerivationBlocker {
            unit_id: blocker.unit_id.clone().unwrap_or_else(|| "native-unit-graph".to_string()),
            package_id: blocker.package_id.clone(),
            class: blocker.class.clone(),
            message: blocker.message.clone(),
        })
        .collect::<Vec<_>>();
    if let Some(native_host_unit_graph) = native_host_unit_graph {
        blockers.extend(native_host_unit_graph.blockers.iter().map(|blocker| UnitDerivationBlocker {
            unit_id: blocker.unit_id.clone().unwrap_or_else(|| "native-host-unit-graph".to_string()),
            package_id: blocker.package_id.clone(),
            class: blocker.class.clone(),
            message: blocker.message.clone(),
        }));
    }
    blockers.sort_by(|left, right| left.unit_id.cmp(&right.unit_id).then(left.class.cmp(&right.class)));
    blockers.dedup_by(|left, right| {
        left.unit_id == right.unit_id
            && left.package_id == right.package_id
            && left.class == right.class
            && left.message == right.message
    });
    let digest_blake3 = unit_derivation_graph_digest(&[], &blockers)?;
    Ok(UnitDerivationGraphSummary {
        derivation_count: 0,
        host_unit_count: 0,
        host_artifact_count: 0,
        ready: false,
        digest_blake3,
        derivations: Vec::new(),
        blockers,
    })
}

pub(super) fn summarize_cargo_unit_derivation_graph(
    unit_graph: &Value,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> Result<UnitDerivationGraphSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut derivations = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut blockers = source_closure
        .blockers
        .iter()
        .map(|blocker| UnitDerivationBlocker {
            unit_id: blocker.package_id.clone(),
            package_id: Some(blocker.package_id.clone()),
            class: "source-closure-blocked".to_string(),
            message: blocker.message.clone(),
        })
        .collect::<Vec<_>>();
    let Some(units) = unit_graph.get("units").and_then(Value::as_array) else {
        blockers.push(UnitDerivationBlocker {
            unit_id: "unit-graph".to_string(),
            package_id: None,
            class: "missing-units".to_string(),
            message: "Cargo unit graph did not contain a units array".to_string(),
        });
        let digest_blake3 = unit_derivation_graph_digest(&derivations, &blockers)?;
        return Ok(UnitDerivationGraphSummary {
            derivation_count: 0,
            host_unit_count: 0,
            host_artifact_count: 0,
            ready: false,
            digest_blake3,
            derivations,
            blockers,
        });
    };

    let host_artifacts = host_artifacts_by_package(units);
    for (index, unit) in units.iter().enumerate() {
        if is_custom_build_run_unit(unit) {
            continue;
        }
        match summarize_unit_derivation(CargoUnitDerivationInputs {
            index,
            unit,
            units,
            source_closure,
            options,
            host_artifacts: &host_artifacts,
        }) {
            Ok(derivation) => derivations.push(derivation),
            Err(blocker) => blockers.push(blocker),
        }
    }
    derivations.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    blockers.sort_by(|left, right| left.unit_id.cmp(&right.unit_id).then(left.class.cmp(&right.class)));
    let digest_blake3 = unit_derivation_graph_digest(&derivations, &blockers)?;
    let host_unit_count = derivations.iter().filter(|derivation| derivation.execution_kind == "host").count();
    let host_artifact_count = host_artifacts.values().map(Vec::len).sum();
    Ok(UnitDerivationGraphSummary {
        derivation_count: derivations.len(),
        host_unit_count,
        host_artifact_count,
        ready: blockers.is_empty(),
        digest_blake3,
        derivations,
        blockers,
    })
}

pub(super) struct CargoUnitDerivationInputs<'a> {
    pub(super) index: usize,
    pub(super) unit: &'a Value,
    pub(super) units: &'a [Value],
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) options: &'a RustPlanOptions,
    pub(super) host_artifacts: &'a BTreeMap<String, Vec<RustHostArtifact>>,
}

pub(super) struct CargoUnitFacts {
    pub(super) package_id: String,
    pub(super) target_name: String,
    pub(super) target_kind: String,
    pub(super) execution_kind: String,
    pub(super) crate_types: Vec<String>,
    pub(super) edition: String,
    pub(super) source_path: String,
    pub(super) selected_features: Vec<String>,
    pub(super) mode: String,
    pub(super) source_digest: SourceDigest,
}

pub(super) fn cargo_unit_facts(
    inputs: &CargoUnitDerivationInputs<'_>,
) -> Result<CargoUnitFacts, UnitDerivationBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let package_id = required_unit_string(inputs.unit, "pkg_id", inputs.index)?;
    let target = inputs.unit.get("target").ok_or_else(|| {
        unit_blocker(UnitBlockerInputs {
            index: inputs.index,
            package_id: Some(package_id.clone()),
            class: "missing-target",
            message: "unit lacks a target object",
        })
    })?;
    let target_name = required_target_string(target, "name", inputs.index, &package_id)?;
    let mode = target_string(inputs.unit, "mode").unwrap_or_else(|| "build".to_string());
    if mode != "build" {
        return Err(unit_blocker(UnitBlockerInputs {
            index: inputs.index,
            package_id: Some(package_id.clone()),
            class: "unsupported-unit-mode",
            message: "only Cargo build-mode units are supported before explicit test/doctest/run derivation modeling lands",
        }));
    }
    let target_kind = select_supported_target_kind(target, inputs.index, &package_id)?;
    let execution_kind = if is_host_target_kind(&target_kind) {
        HOST_EXECUTION_KIND
    } else {
        TARGET_EXECUTION_KIND
    }
    .to_string();
    let source =
        inputs.source_closure.sources.iter().find(|source| source.package_id == package_id).ok_or_else(|| {
            unit_blocker(UnitBlockerInputs {
                index: inputs.index,
                package_id: Some(package_id.clone()),
                class: "missing-source-input",
                message: "unit package is absent from source closure",
            })
        })?;
    Ok(CargoUnitFacts {
        package_id,
        target_name,
        target_kind,
        execution_kind,
        crate_types: target_string_array(target, "crate_types"),
        edition: target_string(target, "edition").unwrap_or_else(|| DEFAULT_RUST_EDITION.to_string()),
        source_path: required_target_string(target, "src_path", inputs.index, &source.package_id)?,
        selected_features: unit_string_array(inputs.unit, "features"),
        mode,
        source_digest: source.source_digest.clone(),
    })
}

pub(super) fn cargo_unit_rustc_args(
    facts: &CargoUnitFacts,
    dependency_artifacts: &[RustDependencyArtifact],
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> (Vec<String>, String) {
    debug_assert!(!facts.package_id.is_empty());
    debug_assert!(!facts.target_name.is_empty());
    let mut args = vec![
        "--crate-name".to_string(),
        rust_crate_name(&facts.target_name),
        "--edition".to_string(),
        facts.edition.clone(),
        reviewable_rustc_source_path(&facts.source_path, options),
        "--emit=link".to_string(),
    ];
    for crate_type in rustc_crate_types(&facts.crate_types, &facts.target_kind) {
        args.push("--crate-type".to_string());
        args.push(crate_type);
    }
    let profile_policy = resolved_unit_manifest_profile(
        options,
        source_closure,
        RecordedProfilePolicyInputs {
            package_id: &facts.package_id,
            package_name: None,
            package_root: None,
            execution_kind: &facts.execution_kind,
        },
        false,
    );
    let profile_settings = profile_policy
        .build_override
        .as_ref()
        .map_or(&profile_policy.settings, |build_override| &build_override.settings);
    append_resolved_profile_codegen_args(&mut args, profile_settings);
    if (is_host_target_kind(&facts.target_kind) || facts.target_kind == "bin")
        && let Some(linker) = resolve_tool_path("cc")
    {
        args.push(RUSTC_CODEGEN_OPTION_FLAG.to_string());
        args.push(rustc_linker_arg(&linker, options));
    }
    let rustc_metadata_hash = rustc_unit_metadata_disambiguator_with_settings(
        RustcMetadataDisambiguatorInputs {
            package_id: &facts.package_id,
            target_name: &facts.target_name,
            target_kind: &facts.target_kind,
            mode: &facts.mode,
            profile: &options.profile,
            source_digest: &facts.source_digest,
            selected_features: &facts.selected_features,
            crate_types: &facts.crate_types,
        },
        profile_settings,
    );
    append_rustc_metadata_args(&mut args, &rustc_metadata_hash);
    append_rustc_feature_cfg_args(&mut args, &facts.selected_features);
    append_cap_lints_args(&mut args, &facts.package_id, source_closure);
    for dependency in dependency_artifacts {
        args.push(RUSTC_EXTERN_FLAG.to_string());
        args.push(format!("{}={}", dependency.name, dependency.artifact));
    }
    append_rustc_path_remap_args(&mut args, &options.path_remaps);
    (args, rustc_metadata_hash)
}

pub(super) fn cargo_unit_env(
    facts: &CargoUnitFacts,
    source_closure: &SourceClosureSummary,
    options: &RustPlanOptions,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("CRATE_KIND".to_string(), facts.target_kind.clone()),
        (RUST_UNIT_EXECUTION_KIND_ENV.to_string(), facts.execution_kind.clone()),
        ("MODE".to_string(), facts.mode.clone()),
        ("PACKAGE_ID".to_string(), facts.package_id.clone()),
        ("PROFILE".to_string(), options.profile.clone()),
        ("SOURCE_CLOSURE_DIGEST".to_string(), execution_source_closure_digest(source_closure, options)),
    ]);
    append_profile_build_override_markers(&mut env, &facts.execution_kind, false);
    append_recorded_profile_policies(
        &mut env,
        RecordedProfilePolicyInputs {
            package_id: &facts.package_id,
            package_name: None,
            package_root: None,
            execution_kind: &facts.execution_kind,
        },
        source_closure,
        options,
    );
    insert_deterministic_release_compile_env(&mut env, options);
    if let Some(target) = options.targets.first() {
        env.insert("TARGET".to_string(), target.clone());
    }
    env
}

pub(super) fn summarize_unit_derivation(
    inputs: CargoUnitDerivationInputs<'_>,
) -> Result<RustUnitDerivationSummary, UnitDerivationBlocker> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.options.profile.is_empty());
    let facts = cargo_unit_facts(&inputs)?;
    let dependency_artifacts = unit_dependency_artifacts(inputs.unit, inputs.units);
    let consumed_host_artifacts = if facts.execution_kind == HOST_EXECUTION_KIND {
        Vec::new()
    } else {
        consumed_host_artifacts(inputs.unit, inputs.units, inputs.host_artifacts)
    };
    let generated_metadata = (facts.target_kind == "custom-build").then(|| {
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id: &facts.package_id,
            target_name: &facts.target_name,
        })
    });
    let (args, rustc_metadata_hash) =
        cargo_unit_rustc_args(&facts, &dependency_artifacts, inputs.source_closure, inputs.options);
    let args_digest = blake3::hash(args.join("\0").as_bytes()).to_hex().to_string();
    let env = cargo_unit_env(&facts, inputs.source_closure, inputs.options);
    let derivation_inputs = native_derivation_inputs(
        &facts.package_id,
        &facts.source_digest,
        &dependency_artifacts,
        &consumed_host_artifacts,
    );
    let unit_id = rust_unit_id(RustUnitIdInputs {
        index: inputs.index,
        package_id: &facts.package_id,
        target_name: &facts.target_name,
        target_kind: &facts.target_kind,
        mode: &facts.mode,
    });
    Ok(RustUnitDerivationSummary {
        unit_id: unit_id.clone(),
        package_id: facts.package_id,
        target_name: facts.target_name.clone(),
        target_kind: facts.target_kind,
        execution_kind: facts.execution_kind.clone(),
        selected_triple: selected_triple_for_execution_kind(&facts.execution_kind, inputs.options),
        rustc_metadata_hash,
        crate_types: facts.crate_types,
        mode: facts.mode,
        profile: inputs.options.profile.clone(),
        source_digest: facts.source_digest,
        dependency_artifacts,
        consumed_host_artifacts,
        metadata_dependencies: Vec::new(),
        generated_metadata,
        derivation: ReviewableRustDerivation {
            name: derivation_name(&facts.target_name, inputs.index),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args,
            outputs: vec!["out".to_string()],
            env,
            inputs: derivation_inputs,
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: args_digest,
    })
}

pub(super) fn select_supported_target_kind(
    target: &Value,
    index: usize,
    package_id: &str,
) -> Result<String, UnitDerivationBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let kinds = target_string_array(target, "kind");
    let crate_types = target_string_array(target, "crate_types");
    if let Some(target_kind) = classify_supported_cargo_target_kind(&kinds, &crate_types) {
        return Ok(target_kind.to_string());
    }
    let class = if kinds.is_empty() {
        "missing-target-kind"
    } else {
        "unsupported-target-kind"
    };
    let message = if kinds.is_empty() {
        "unit target lacks a kind array".to_string()
    } else {
        format!(
            "target kinds [{}] are outside Mantle's currently supported lib/bin Rust derivation subset",
            kinds.join(",")
        )
    };
    Err(unit_blocker(UnitBlockerInputs {
        index,
        package_id: Some(package_id.to_string()),
        class,
        message: &message,
    }))
}

pub(super) fn classify_supported_cargo_target_kind(kinds: &[String], crate_types: &[String]) -> Option<&'static str> {
    let is_proc_macro_crate_type = crate_types.iter().any(|crate_type| crate_type == "proc-macro");
    let is_lib_shaped_kind = kinds.iter().any(|kind| kind == "lib" || kind == "rlib");
    let classified = [
        (kinds.iter().any(|kind| kind == "custom-build"), "custom-build"),
        (
            kinds.iter().any(|kind| kind == "proc-macro") || (is_proc_macro_crate_type && is_lib_shaped_kind),
            "proc-macro",
        ),
        (is_lib_shaped_kind, "lib"),
        (kinds.iter().any(|kind| kind == "bin"), "bin"),
    ]
    .into_iter()
    .find_map(|(is_kind, kind)| is_kind.then_some(kind));
    if is_proc_macro_crate_type && is_lib_shaped_kind {
        debug_assert_ne!(classified, Some("lib"));
        debug_assert_ne!(classified, Some("bin"));
    }
    if let Some(kind) = classified {
        debug_assert!(!kind.is_empty());
    }
    classified
}

pub(super) fn host_artifacts_by_package(units: &[Value]) -> BTreeMap<String, Vec<RustHostArtifact>> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut artifacts: BTreeMap<String, Vec<RustHostArtifact>> = BTreeMap::new();
    for (index, unit) in units.iter().enumerate() {
        if is_custom_build_run_unit(unit) {
            continue;
        }
        let Some(package_id) = target_string(unit, "pkg_id") else {
            continue;
        };
        let Some(target) = unit.get("target") else {
            continue;
        };
        let kinds = target_string_array(target, "kind");
        let crate_types = target_string_array(target, "crate_types");
        let Some(target_kind) = classify_supported_cargo_target_kind(&kinds, &crate_types) else {
            continue;
        };
        if !is_host_target_kind(target_kind) {
            continue;
        }
        let target_name = target_string(target, "name").unwrap_or_else(|| format!("host-unit-{index}"));
        let metadata_digest_blake3 = (target_kind == "custom-build").then(|| {
            build_script_metadata_summary(BuildScriptMetadataKeyInputs {
                package_id: &package_id,
                target_name: &target_name,
            })
            .digest_blake3
        });
        artifacts.entry(package_id.clone()).or_default().push(RustHostArtifact {
            package_id: package_id.clone(),
            target_name: target_name.clone(),
            target_kind: target_kind.to_string(),
            producer_unit_id: rust_unit_id_from_unit_value(index, unit),
            artifact: format!("host-artifact:{index}:{target_kind}:{}", rust_crate_name(&target_name)),
            metadata_digest_blake3,
        });
    }
    for values in artifacts.values_mut() {
        values.sort();
        values.dedup();
    }
    artifacts
}

pub(super) fn is_custom_build_run_unit(unit: &Value) -> bool {
    let mode = target_string(unit, "mode").unwrap_or_else(|| "build".to_string());
    if mode == "build" {
        return false;
    }
    unit.get("target")
        .map(|target| target_string_array(target, "kind").iter().any(|kind| kind == "custom-build"))
        .unwrap_or(false)
}

pub(super) fn unit_dependency_array(unit: &Value) -> Option<&Vec<Value>> {
    unit.get("deps")
        .and_then(Value::as_array)
        .or_else(|| unit.get("dependencies").and_then(Value::as_array))
}

pub(super) fn consumed_host_artifacts(
    unit: &Value,
    units: &[Value],
    host_artifacts: &BTreeMap<String, Vec<RustHostArtifact>>,
) -> Vec<RustHostArtifact> {
    let mut artifacts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    if let Some(package_id) = target_string(unit, "pkg_id") {
        artifacts.extend(host_artifacts.get(&package_id).into_iter().flatten().cloned());
    }
    if let Some(deps) = unit_dependency_array(unit) {
        for dep in deps {
            if let Some(package_id) = dependency_package_id(dep, units) {
                artifacts.extend(host_artifacts.get(package_id).into_iter().flatten().cloned());
            }
        }
    }
    artifacts.sort();
    artifacts.dedup();
    artifacts
}

pub(super) struct BuildScriptMetadataKeyInputs<'a> {
    pub(super) package_id: &'a str,
    pub(super) target_name: &'a str,
}

pub(super) fn build_script_metadata_summary(inputs: BuildScriptMetadataKeyInputs<'_>) -> BuildScriptMetadataSummary {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let BuildScriptMetadataKeyInputs {
        package_id,
        target_name,
    } = inputs;
    let out_dir = format!("host-metadata:{package_id}:{target_name}:OUT_DIR");
    let rustc_cfg = Vec::new();
    let rustc_env = BTreeMap::new();
    let rustc_link_lib = Vec::new();
    let rustc_link_search = Vec::new();
    let rerun_if_changed = Vec::new();
    let metadata = BTreeMap::new();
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
    .unwrap_or_default();
    BuildScriptMetadataSummary {
        out_dir,
        rustc_cfg,
        rustc_env,
        rustc_link_lib,
        rustc_link_search,
        rerun_if_changed,
        metadata,
        digest_blake3: blake3::hash(&canonical).to_hex().to_string(),
    }
}

pub(super) fn is_host_target_kind(target_kind: &str) -> bool {
    matches!(target_kind, "custom-build" | "proc-macro")
}

pub(super) fn unit_dependency_artifacts(unit: &Value, units: &[Value]) -> Vec<RustDependencyArtifact> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut artifacts = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let Some(deps) = unit_dependency_array(unit) else {
        return artifacts;
    };
    for dep in deps {
        if dependency_producer_target_kind(dep, units).is_some_and(|target_kind| is_host_target_kind(&target_kind)) {
            continue;
        }
        let Some(package_id) = dependency_package_id(dep, units) else {
            continue;
        };
        let name = dep
            .get("extern_crate_name")
            .and_then(Value::as_str)
            .or_else(|| dep.get("name").and_then(Value::as_str))
            .map(rust_crate_name)
            .unwrap_or_else(|| "unknown_dep".to_string());
        let artifact = format!("artifact:{package_id}:{name}");
        artifacts.push(RustDependencyArtifact {
            package_id: package_id.to_string(),
            name,
            producer_unit_id: dependency_producer_unit_id(dep, units),
            artifact,
        });
    }
    artifacts.sort_by(|left, right| left.package_id.cmp(&right.package_id).then(left.name.cmp(&right.name)));
    artifacts.dedup();
    artifacts
}

pub(super) fn dependency_package_id<'a>(dep: &'a Value, units: &'a [Value]) -> Option<&'a str> {
    dep.get("pkg_id")
        .and_then(Value::as_str)
        .or_else(|| dep.get("package_id").and_then(Value::as_str))
        .or_else(|| {
            let index = dep.get("index").and_then(Value::as_u64)?;
            let unit = units.get(usize::try_from(index).ok()?)?;
            unit.get("pkg_id").and_then(Value::as_str)
        })
}

pub(super) fn dependency_producer_unit_id(dep: &Value, units: &[Value]) -> Option<String> {
    let index = usize::try_from(dep.get("index")?.as_u64()?).ok()?;
    let unit = units.get(index)?;
    rust_unit_id_from_unit_value(index, unit)
}

pub(super) fn dependency_producer_target_kind(dep: &Value, units: &[Value]) -> Option<String> {
    let index = usize::try_from(dep.get("index")?.as_u64()?).ok()?;
    let unit = units.get(index)?;
    let target = unit.get("target")?;
    let kinds = target_string_array(target, "kind");
    let crate_types = target_string_array(target, "crate_types");
    classify_supported_cargo_target_kind(&kinds, &crate_types).map(str::to_string)
}

pub(super) fn normalized_crate_types(crate_types: &[String], target_kind: &str) -> Vec<String> {
    let mut normalized = if crate_types.is_empty() {
        vec![target_kind.to_string()]
    } else {
        crate_types.to_vec()
    };
    normalized.sort();
    normalized.dedup();
    normalized
}

pub(super) fn rustc_crate_types(crate_types: &[String], target_kind: &str) -> Vec<String> {
    if target_kind == "custom-build" {
        return vec!["bin".to_string()];
    }
    normalized_crate_types(crate_types, target_kind)
}

pub(super) fn rustc_feature_cfg_arg(feature: &str) -> String {
    debug_assert!(!feature.is_empty());
    let escaped = feature.replace('\\', "\\\\").replace('"', "\\\"");
    format!("feature=\"{escaped}\"")
}

pub(super) fn append_rustc_feature_cfg_args(args: &mut Vec<String>, selected_features: &[String]) {
    for feature in selected_features {
        args.push(RUSTC_CFG_FLAG.to_string());
        args.push(rustc_feature_cfg_arg(feature));
    }
}

pub(super) fn append_cap_lints_args(args: &mut Vec<String>, package_id: &str, source_closure: &SourceClosureSummary) {
    let Some(source_kind) = source_closure
        .sources
        .iter()
        .find(|source| source.package_id == package_id)
        .map(|source| &source.kind)
    else {
        return;
    };
    append_cap_lints_args_for_source_kind(args, source_kind);
}

pub(super) fn append_cap_lints_args_for_source_kind(args: &mut Vec<String>, source_kind: &SourceKind) {
    if !source_kind_needs_cap_lints(source_kind) {
        return;
    }
    args.push(RUSTC_CAP_LINTS_FLAG.to_string());
    args.push(RUSTC_CAP_LINTS_ALLOW.to_string());
}

pub(super) fn source_kind_needs_cap_lints(source_kind: &SourceKind) -> bool {
    matches!(source_kind, SourceKind::Registry | SourceKind::Git)
}

pub(super) struct RustUnitIdInputs<'a> {
    pub(super) index: usize,
    pub(super) package_id: &'a str,
    pub(super) target_name: &'a str,
    pub(super) target_kind: &'a str,
    pub(super) mode: &'a str,
}

pub(super) fn rust_unit_id(inputs: RustUnitIdInputs<'_>) -> String {
    format!(
        "{}:{}:{}:{}:{}",
        inputs.index, inputs.package_id, inputs.target_name, inputs.target_kind, inputs.mode
    )
}

pub(super) fn rust_unit_id_from_unit_value(index: usize, unit: &Value) -> Option<String> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if is_custom_build_run_unit(unit) {
        return None;
    }
    let package_id = target_string(unit, "pkg_id")?;
    let target = unit.get("target")?;
    let target_name = target_string(target, "name")?;
    let kinds = target_string_array(target, "kind");
    let crate_types = target_string_array(target, "crate_types");
    let target_kind = classify_supported_cargo_target_kind(&kinds, &crate_types)?;
    let mode = target_string(unit, "mode").unwrap_or_else(|| "build".to_string());
    if mode != "build" {
        return None;
    }
    Some(rust_unit_id(RustUnitIdInputs {
        index,
        package_id: &package_id,
        target_name: &target_name,
        target_kind,
        mode: &mode,
    }))
}

pub(super) fn rustc_crate_name_from_args(args: &[String]) -> Option<String> {
    args.windows(RUSTC_EXTERN_ARG_PAIR_WIDTH).find_map(|window| {
        if window[0] == "--crate-name" {
            return Some(window[1].clone());
        }
        None
    })
}

pub(super) fn derivation_name(target_name: &str, index: usize) -> String {
    format!("rust-unit-{index}-{}", rust_crate_name(target_name))
}

pub(super) fn rust_crate_name(name: &str) -> String {
    name.replace('-', "_")
}

pub(super) fn required_unit_string(unit: &Value, field: &str, index: usize) -> Result<String, UnitDerivationBlocker> {
    target_string(unit, field).ok_or_else(|| {
        unit_blocker(UnitBlockerInputs {
            index,
            package_id: None,
            class: &format!("missing-{field}"),
            message: &format!("unit lacks `{field}`"),
        })
    })
}

pub(super) fn required_target_string(
    target: &Value,
    field: &str,
    index: usize,
    package_id: &str,
) -> Result<String, UnitDerivationBlocker> {
    target_string(target, field).ok_or_else(|| {
        unit_blocker(UnitBlockerInputs {
            index,
            package_id: Some(package_id.to_string()),
            class: &format!("missing-target-{field}"),
            message: &format!("unit target lacks `{field}`"),
        })
    })
}

pub(super) fn target_string(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(ToString::to_string)
}

pub(super) fn unit_string_array(value: &Value, field: &str) -> Vec<String> {
    target_string_array(value, field)
}

pub(super) fn target_string_array(value: &Value, field: &str) -> Vec<String> {
    let mut values = value
        .get(field)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(ToString::to_string).collect::<Vec<_>>())
        .unwrap_or_default();
    values.sort();
    values.dedup();
    values
}

pub(super) struct UnitBlockerInputs<'a> {
    pub(super) index: usize,
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn unit_blocker(inputs: UnitBlockerInputs<'_>) -> UnitDerivationBlocker {
    UnitDerivationBlocker {
        unit_id: inputs.index.to_string(),
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
    }
}

pub(super) fn empty_unit_derivation_graph() -> Result<UnitDerivationGraphSummary, RunError> {
    let derivations = Vec::new();
    let blockers = Vec::new();
    Ok(UnitDerivationGraphSummary {
        derivation_count: 0,
        host_unit_count: 0,
        host_artifact_count: 0,
        ready: true,
        digest_blake3: unit_derivation_graph_digest(&derivations, &blockers)?,
        derivations,
        blockers,
    })
}

pub(super) fn unit_derivation_graph_digest(
    derivations: &[RustUnitDerivationSummary],
    blockers: &[UnitDerivationBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        derivations: &'a [RustUnitDerivationSummary],
        blockers: &'a [UnitDerivationBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable { derivations, blockers })
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust unit derivation graph: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}
