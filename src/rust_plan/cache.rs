#![forbid(unsafe_code)]

//! Local and shared Rust unit cache action normalization, restore/publish orchestration, and
//! existing output reuse verification.

use super::*;

pub(super) fn prepare_local_cache_action(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &RustUnitExecutionInputs,
) -> Result<Option<RustUnitAction>, RunError> {
    let Some(selection) = options.local_cache.as_ref() else {
        return Ok(None);
    };
    let compiler = resolve_tool_path(&options.rustc)
        .ok_or_else(|| RunError::Internal("local Rust cache compiler is no longer available".to_string()))?;
    let current_compiler_digest = digest_artifact_path(&compiler)?.blake3;
    if current_compiler_digest != selection.compiler_digest_blake3 {
        return Err(RunError::Internal("local Rust cache compiler content changed after selection".to_string()));
    }
    let replacements = rust_cache_path_replacements(unit, options, inputs, selection);
    let semantic_arguments = unit
        .derivation
        .args
        .iter()
        .map(|argument| normalize_rust_cache_argument(argument, &replacements))
        .collect::<Vec<_>>();
    let admitted_environment = rust_cache_admitted_environment(&unit.derivation.env, &replacements)?;
    let dependency_artifacts = rust_cache_dependency_identities(unit, &inputs.dependency_artifact_digests)?;
    let host_artifacts = rust_cache_host_identities(unit, &inputs.host_artifact_digests)?;
    let compiler_policy_digest_blake3 =
        rust_unit_toolchain_policy_digest(unit, inputs.compiler_policy_receipt.as_ref())?;
    let action = crunch_rust_cache_core::canonical_rust_action(RustUnitActionInput {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        crate_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: unit.execution_kind.clone(),
        host_triple: host_target_triple(),
        target_triple: unit.selected_triple.clone(),
        profile: unit.profile.clone(),
        mode: unit.mode.clone(),
        features: rust_cache_features(&unit.derivation.args),
        source_digest_blake3: rust_cache_source_identity_digest(&unit.source_digest)?,
        compiler_digest_blake3: selection.compiler_digest_blake3.clone(),
        compiler_version_digest_blake3: inputs.toolchain.version_digest_blake3.clone(),
        toolchain_closure_digest_blake3: selection.toolchain_closure_digest_blake3.clone(),
        execution_platform_digest_blake3: selection.execution_platform_digest_blake3.clone(),
        semantic_arguments,
        admitted_environment,
        dependency_artifacts,
        host_artifacts,
        build_script_facts: rust_cache_build_script_facts(unit)?,
        native_link_facts: rust_cache_native_link_facts(unit, &replacements),
        compiler_policy_digest_blake3,
    })
    .map_err(|error| RunError::Internal(format!("local Rust cache action ineligible: {error}")))?;
    assert_eq!(action.input.unit_id, unit.unit_id);
    assert_eq!(action.input.source_digest_blake3.len(), BLAKE3_HEX_CHARS);
    Ok(Some(action))
}

pub(super) fn rust_cache_source_identity_digest(source: &SourceDigest) -> Result<String, RunError> {
    let canonical = serde_json::to_vec(source)
        .map_err(|error| RunError::Internal(format!("canonicalizing local cache source identity: {error}")))?;
    let digest = blake3::hash(&canonical).to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(!source.algorithm.is_empty());
    Ok(digest)
}

pub(super) fn rust_cache_path_replacements(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &RustUnitExecutionInputs,
    selection: &RustUnitLocalCacheSelection,
) -> Vec<(String, String)> {
    const BASE_REPLACEMENT_SLOTS: usize = 6;
    let mut replacements = Vec::with_capacity(
        BASE_REPLACEMENT_SLOTS
            .saturating_add(unit.dependency_artifacts.len())
            .saturating_add(unit.consumed_host_artifacts.len()),
    );
    if let Some(source) = rustc_materialized_source_path(&unit.derivation.args) {
        replacements.push((normalize_path_string(&source), "@source".to_string()));
        if let Some(parent) = source.parent() {
            replacements.push((normalize_path_string(parent), "@source-root".to_string()));
        }
        if let Some(manifest_root) = unit.derivation.env.get(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV) {
            let manifest_root = Path::new(manifest_root);
            if manifest_root.is_absolute() && source.starts_with(manifest_root) {
                replacements.push((normalize_path_string(manifest_root), "@manifest-root".to_string()));
            }
        }
    }
    replacements.push((normalize_path_string(&options.output_root), "@execution-output".to_string()));
    replacements.push((normalize_path_string(&inputs.output_dir), "@unit-output".to_string()));
    replacements.push((normalize_path_string(&selection.sysroot), "@toolchain-root".to_string()));
    for artifact in unit.dependency_artifacts.iter().map(|artifact| (&artifact.artifact, &artifact.name)) {
        replacements.push((artifact.0.clone(), format!("@dependency:{}", artifact.1)));
    }
    for artifact in unit.consumed_host_artifacts.iter().map(|artifact| (&artifact.artifact, &artifact.target_name)) {
        replacements.push((artifact.0.clone(), format!("@host-artifact:{}", artifact.1)));
    }
    replacements.retain(|(source, _)| source.len() > 1);
    replacements.sort_by(|left, right| right.0.len().cmp(&left.0.len()).then(left.0.cmp(&right.0)));
    replacements.dedup_by(|left, right| left.0 == right.0);
    assert!(replacements.iter().all(|(source, target)| !source.is_empty() && !target.is_empty()));
    assert!(replacements.windows(2).all(|pair| pair[0].0.len() >= pair[1].0.len()));
    replacements
}

pub(super) fn normalize_rust_cache_argument(argument: &str, replacements: &[(String, String)]) -> RustSemanticArgument {
    let normalized = normalize_rust_cache_text(argument, replacements);
    let has_absolute_path = contains_absolute_path_text(&normalized);
    let semantic = RustSemanticArgument {
        value: normalized,
        contains_absolute_path: has_absolute_path,
        absolute_paths_classified: false,
    };
    assert!(!semantic.absolute_paths_classified);
    semantic
}

pub(super) fn rust_cache_admitted_environment(
    environment: &BTreeMap<String, String>,
    replacements: &[(String, String)],
) -> Result<BTreeMap<String, String>, RunError> {
    let entry_bound = environment.len().saturating_add(1);
    let mut normalized = BTreeMap::new();
    for (name, value) in environment {
        if name.is_empty() {
            return Err(RunError::Internal("local Rust cache environment name is empty".to_string()));
        }
        // The effective child-environment digest still binds presence and value, including empty values.
        if value.is_empty() {
            continue;
        }
        let value = normalize_rust_cache_text(value, replacements);
        if contains_absolute_path_text(&value) {
            return Err(RunError::Internal(format!(
                "local Rust cache environment contains unclassified absolute path in {name}"
            )));
        }
        insert_btree_entry_with_bound(&mut normalized, name.clone(), value, entry_bound);
    }
    let effective = rust_topology_child_env(
        environment,
        std::env::var_os(RUST_TOPOLOGY_TOOL_PATH_ENV),
        &inherited_rust_topology_compile_env(),
    );
    insert_btree_entry_with_bound(
        &mut normalized,
        RUST_CACHE_EFFECTIVE_ENV_DIGEST_KEY.to_string(),
        rust_cache_effective_environment_digest(&effective)?,
        entry_bound,
    );
    assert!(normalized.len() <= entry_bound);
    assert!(normalized.keys().all(|name| !name.is_empty()));
    Ok(normalized)
}

pub(super) fn rust_cache_effective_environment_digest(
    environment: &BTreeMap<String, OsString>,
) -> Result<String, RunError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(RUST_CACHE_EFFECTIVE_ENV_DOMAIN);
    for (name, value) in environment {
        let name = name.as_bytes();
        let value = value.as_encoded_bytes();
        let name_len = u64::try_from(name.len())
            .map_err(|_| RunError::Internal("effective environment name length is unrepresentable".to_string()))?;
        let value_len = u64::try_from(value.len())
            .map_err(|_| RunError::Internal("effective environment value length is unrepresentable".to_string()))?;
        hasher.update(&name_len.to_le_bytes());
        hasher.update(name);
        hasher.update(&value_len.to_le_bytes());
        hasher.update(value);
    }
    let digest = hasher.finalize().to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    Ok(digest)
}

pub(super) fn normalize_rust_cache_text(value: &str, replacements: &[(String, String)]) -> String {
    let mut normalized = value.to_string();
    for (source, target) in replacements {
        if target == "@manifest-root" {
            if let Some(suffix) = normalized.strip_prefix(source)
                && (suffix.is_empty() || suffix.starts_with('/'))
            {
                normalized.replace_range(..source.len(), target);
            }
        } else {
            normalized = normalized.replace(source, target);
        }
    }
    assert!(normalized.len() <= value.len().saturating_add(replacements.len().saturating_mul(BLAKE3_HEX_CHARS)));
    normalized
}

pub(super) fn contains_absolute_path_text(value: &str) -> bool {
    let has_root_token = value
        .split(|character: char| character.is_ascii_whitespace() || matches!(character, '=' | ',' | ';'))
        .any(|token| token.starts_with('/'));
    let has_assignment_root = value.contains("=/");
    debug_assert!(!has_assignment_root || value.contains('/'));
    has_root_token || has_assignment_root
}

pub(super) fn rust_cache_dependency_identities(
    unit: &RustUnitDerivationSummary,
    digests: &[RustExecutionArtifactDigest],
) -> Result<Vec<RustArtifactIdentity>, RunError> {
    let mut identities = Vec::with_capacity(unit.dependency_artifacts.len());
    for artifact in &unit.dependency_artifacts {
        let digest = required_cache_artifact_digest(&artifact.artifact, digests)?;
        identities.push(RustArtifactIdentity {
            role: dependency_artifact_role(unit, artifact),
            name: artifact.name.clone(),
            digest_blake3: digest,
        });
    }
    identities.sort();
    assert_eq!(identities.len(), unit.dependency_artifacts.len());
    assert!(identities.iter().all(|identity| !identity.digest_blake3.is_empty()));
    Ok(identities)
}

pub(super) fn rust_cache_host_identities(
    unit: &RustUnitDerivationSummary,
    digests: &[RustExecutionArtifactDigest],
) -> Result<Vec<RustArtifactIdentity>, RunError> {
    let mut identities = Vec::with_capacity(unit.consumed_host_artifacts.len());
    for artifact in &unit.consumed_host_artifacts {
        let digest = required_cache_artifact_digest(&artifact.artifact, digests)?;
        identities.push(RustArtifactIdentity {
            role: HOST_EXECUTION_KIND.to_string(),
            name: artifact.target_name.clone(),
            digest_blake3: digest,
        });
    }
    identities.sort();
    assert_eq!(identities.len(), unit.consumed_host_artifacts.len());
    assert!(identities.iter().all(|identity| identity.role == HOST_EXECUTION_KIND));
    Ok(identities)
}

pub(super) fn required_cache_artifact_digest(
    artifact_path: &str,
    digests: &[RustExecutionArtifactDigest],
) -> Result<String, RunError> {
    let normalized = normalize_path_string(Path::new(artifact_path));
    let digest = digests
        .iter()
        .find(|digest| digest.path == normalized)
        .map(|digest| digest.blake3.clone())
        .ok_or_else(|| RunError::Internal(format!("local Rust cache artifact digest missing for {artifact_path}")))?;
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(!normalized.is_empty());
    Ok(digest)
}

pub(super) fn rust_cache_features(arguments: &[String]) -> Vec<String> {
    let mut features = arguments
        .windows(RUSTC_EXTERN_ARG_PAIR_WIDTH)
        .filter(|pair| pair[0] == RUSTC_CFG_FLAG)
        .filter_map(|pair| pair[1].strip_prefix("feature=\"").and_then(|value| value.strip_suffix('"')))
        .map(str::to_string)
        .collect::<Vec<_>>();
    features.sort();
    features.dedup();
    assert!(features.len() <= arguments.len());
    assert!(features.windows(2).all(|pair| pair[0] < pair[1]));
    features
}

pub(super) fn rust_cache_build_script_facts(unit: &RustUnitDerivationSummary) -> Result<Vec<RustBuildFact>, RunError> {
    let mut facts = Vec::with_capacity(
        unit.metadata_dependencies.len().saturating_add(usize::from(unit.generated_metadata.is_some())),
    );
    if let Some(metadata) = &unit.generated_metadata {
        facts.push(RustBuildFact {
            name: "generated-metadata".to_string(),
            value_digest_blake3: metadata.digest_blake3.clone(),
        });
    }
    for dependency in &unit.metadata_dependencies {
        let canonical = serde_json::to_vec(dependency)
            .map_err(|error| RunError::Internal(format!("canonicalizing build-script dependency: {error}")))?;
        facts.push(RustBuildFact {
            name: format!("metadata-dependency:{}:{}", dependency.package_id, dependency.links),
            value_digest_blake3: blake3::hash(&canonical).to_hex().to_string(),
        });
    }
    facts.sort();
    facts.dedup();
    assert!(facts.len() <= unit.metadata_dependencies.len().saturating_add(1));
    assert!(facts.iter().all(|fact| fact.value_digest_blake3.len() == BLAKE3_HEX_CHARS));
    Ok(facts)
}

pub(super) fn rust_cache_native_link_facts(
    unit: &RustUnitDerivationSummary,
    replacements: &[(String, String)],
) -> Vec<RustBuildFact> {
    let mut facts = unit
        .derivation
        .args
        .iter()
        .filter(|argument| argument.starts_with("-l") || argument.starts_with("-L") || argument.contains("linker="))
        .map(|argument| normalize_rust_cache_text(argument, replacements))
        .enumerate()
        .map(|(index, value)| RustBuildFact {
            name: format!("native-link-argument-{index}"),
            value_digest_blake3: blake3::hash(value.as_bytes()).to_hex().to_string(),
        })
        .collect::<Vec<_>>();
    facts.sort();
    facts.dedup();
    assert!(facts.len() <= unit.derivation.args.len());
    assert!(facts.iter().all(|fact| fact.value_digest_blake3.len() == BLAKE3_HEX_CHARS));
    facts
}

pub(super) fn local_cache_rejection(error: &RunError) -> RustCacheReport {
    RustCacheReport {
        disposition: crunch_rust_cache::CACHE_DISPOSITION_REJECTED.to_string(),
        reason_codes: vec![format!("local-cache-action-ineligible:{error}")],
        selected_result_ref: None,
        candidate_count: 0,
        artifact_count: 0,
        restored_bytes: 0,
        reused_bytes: 0,
        compiler_executed: false,
    }
}

pub(super) fn local_cache_output_reuse_report() -> RustCacheReport {
    RustCacheReport {
        disposition: RUST_CACHE_OUTPUT_REUSE.to_string(),
        reason_codes: vec![RUST_CACHE_OUTPUT_REUSE.to_string()],
        selected_result_ref: None,
        candidate_count: 0,
        artifact_count: 0,
        restored_bytes: 0,
        reused_bytes: 0,
        compiler_executed: false,
    }
}

pub(super) fn attach_local_cache_report(
    mut receipt: RustUnitExecutionReceipt,
    report: RustCacheReport,
) -> Result<RustUnitExecutionReceipt, RunError> {
    receipt.local_cache = Some(report);
    receipt.receipt_hash = rust_unit_execution_receipt_hash(&receipt)?;
    assert!(receipt.local_cache.is_some());
    assert_eq!(receipt.receipt_hash.len(), BLAKE3_HEX_CHARS);
    Ok(receipt)
}

pub(super) fn attach_shared_cache_report(
    mut receipt: RustUnitExecutionReceipt,
    report: SharedRustCacheReport,
) -> Result<RustUnitExecutionReceipt, RunError> {
    receipt.shared_cache = Some(report);
    receipt.receipt_hash = rust_unit_execution_receipt_hash(&receipt)?;
    assert!(receipt.shared_cache.is_some());
    assert_eq!(receipt.receipt_hash.len(), BLAKE3_HEX_CHARS);
    Ok(receipt)
}

pub(super) fn finalize_successful_rust_unit_execution(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: RustUnitExecutionInputs,
    rebuild_reason: &str,
    publish_cache_result: bool,
) -> Result<RustUnitExecutionReceipt, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!inputs.output_dir.as_os_str().is_empty());
    let cache_action = inputs.local_cache_action.clone();
    let output_dir = inputs.output_dir.clone();
    let output_artifact_digests = digest_output_artifacts(&inputs.output_dir)?;
    if output_artifact_digests.is_empty() {
        if let Some(compiler_policy) = inputs.compiler_policy_receipt {
            return compiler_policy_blocked_execution_receipt(CompilerPolicyBlockedReceiptInputs {
                unit,
                toolchain: inputs.toolchain,
                environment_digest_blake3: inputs.environment_digest_blake3,
                dependency_artifact_digests: inputs.dependency_artifact_digests,
                host_artifact_digests: inputs.host_artifact_digests,
                compiler_policy,
                blocker: RustUnitExecutionBlocker {
                    class: "missing-declared-output".to_string(),
                    message: "rustc completed but produced no declared output artifacts".to_string(),
                },
            });
        }
        return blocked_execution_receipt(BlockedExecutionReceiptInputs {
            unit: Some(unit),
            class: "missing-declared-output",
            message: "rustc completed but produced no declared output artifacts",
        });
    }
    let mut receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit,
        execution_status: "success",
        rebuild_reason,
        toolchain: inputs.toolchain,
        environment_digest_blake3: inputs.environment_digest_blake3,
        dependency_artifact_digests: inputs.dependency_artifact_digests,
        host_artifact_digests: inputs.host_artifact_digests,
        output_artifact_digests,
        compiler_policy: inputs.compiler_policy_receipt,
        blocker: None,
    })?;
    if let Some(report) = inputs.local_cache_report {
        receipt = attach_local_cache_report(receipt, report)?;
    }
    if let Some(report) = inputs.shared_cache_report {
        receipt = attach_shared_cache_report(receipt, report)?;
    }
    if publish_cache_result {
        let published = publish_local_cache_result(options, cache_action.as_ref(), &output_dir, &receipt)?;
        if let Some(publication) = publish_shared_cache_result(options, published.as_ref())? {
            let shared_report = receipt
                .shared_cache
                .get_or_insert_with(|| SharedRustCacheReport::rejected("shared-cache-lookup-not-recorded"));
            shared_report.publications.push(publication);
            receipt.receipt_hash = rust_unit_execution_receipt_hash(&receipt)?;
        }
    }
    write_rust_unit_execution_receipt(&output_dir, &receipt)?;
    Ok(receipt)
}

pub(super) fn publish_local_cache_result(
    options: &RustUnitExecutionOptions,
    action: Option<&RustUnitAction>,
    output_dir: &Path,
    receipt: &RustUnitExecutionReceipt,
) -> Result<Option<crunch_rust_cache_core::RustUnitResult>, RunError> {
    let Some(action) = action else {
        return Ok(None);
    };
    let Some(selection) = options.local_cache.as_ref() else {
        return Ok(None);
    };
    let producer_receipt_ref = format!("{RUST_CACHE_RECEIPT_REF_PREFIX}{}", receipt.receipt_hash);
    let request = crunch_rust_cache::PublishRequest {
        action,
        output_dir,
        producer_receipt_ref: &producer_receipt_ref,
        policy: &selection.policy,
    };
    let result = match selection.cache.publish_blocking(request) {
        Ok(result) => result,
        Err(crunch_rust_cache::Error::Authority(error)) => {
            return Err(RunError::Build(format!("publishing retained Rust unit: {error}")));
        }
        Err(_) => return Ok(None),
    };
    assert_eq!(producer_receipt_ref.len(), RUST_CACHE_RECEIPT_REF_PREFIX.len() + BLAKE3_HEX_CHARS);
    assert!(!receipt.receipt_hash.is_empty());
    Ok(Some(result))
}

pub(super) fn publish_shared_cache_result(
    options: &RustUnitExecutionOptions,
    result: Option<&crunch_rust_cache_core::RustUnitResult>,
) -> Result<Option<SharedPublicationObservation>, RunError> {
    let Some(local) = options.local_cache.as_ref() else {
        return Ok(None);
    };
    let Some(shared) = local.shared.as_ref() else {
        return Ok(None);
    };
    let Some(source) = shared.publication_source.as_ref() else {
        return Ok(None);
    };
    let Some(result) = result else {
        return Ok(Some(SharedPublicationObservation::rejected(
            source.source_id().to_string(),
            "shared-local-result-unavailable",
        )));
    };
    let Some(signing_key) = shared.signing_key.as_ref() else {
        return Ok(Some(SharedPublicationObservation::rejected_for_result(
            source.source_id().to_string(),
            result.result_ref.clone(),
            "shared-signing-key-unavailable",
        )));
    };
    let request = SharedPublishRequest {
        result,
        producer: shared.producer.clone(),
        signer_name: shared.signer_name.clone(),
        signing_key,
        policy: &shared.policy,
    };
    let publication = local.cache.publish_shared_blocking(source.as_ref(), request);
    assert!(shared.policy.publishes_enabled);
    assert!(!shared.signer_name.is_empty());
    Ok(Some(match publication {
        Ok(report) => SharedPublicationObservation::accepted(report),
        Err(crunch_rust_cache::Error::Authority(error)) => {
            return Err(RunError::Build(format!("publishing shared retained Rust unit: {error}")));
        }
        Err(_) => SharedPublicationObservation::rejected_for_result(
            source.source_id().to_string(),
            result.result_ref.clone(),
            "shared-publication-failed",
        ),
    }))
}

pub(super) fn try_restore_local_cache_result(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<Option<(RustUnitExecutionReceipt, mantle_rust_plan_app::CacheObservation)>, RunError> {
    let Some(selection) = options.local_cache.as_ref() else {
        return Ok(None);
    };
    let action = match prepare_local_cache_action(unit, options, inputs) {
        Ok(Some(action)) => action,
        Ok(None) => return Ok(None),
        Err(error) => {
            inputs.local_cache_report = Some(local_cache_rejection(&error));
            return Ok(None);
        }
    };
    inputs.local_cache_action = Some(action.clone());
    let report = match selection.cache.restore_blocking(&action, &inputs.output_dir, &selection.policy) {
        Ok(report) => report,
        Err(crunch_rust_cache::Error::Authority(error)) => {
            return Err(RunError::Build(format!("restoring retained Rust unit: {error}")));
        }
        Err(error) => RustCacheReport {
            disposition: crunch_rust_cache::CACHE_DISPOSITION_REJECTED.to_string(),
            reason_codes: vec![format!("local-cache-restore-error:{error}")],
            selected_result_ref: None,
            candidate_count: 0,
            artifact_count: 0,
            restored_bytes: 0,
            reused_bytes: 0,
            compiler_executed: false,
        },
    };
    let is_hit = report.disposition == crunch_rust_cache::CACHE_DISPOSITION_HIT;
    inputs.local_cache_report = Some(report);
    if is_hit {
        return finish_cache_restored_receipt(unit, options, inputs, RUST_CACHE_RESTORE_REBUILD_REASON)
            .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::RestoredLocal)));
    }
    try_restore_shared_cache_result(unit, options, selection, &action, inputs)
}

pub(super) fn try_restore_shared_cache_result(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    local_selection: &RustUnitLocalCacheSelection,
    action: &RustUnitAction,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<Option<(RustUnitExecutionReceipt, mantle_rust_plan_app::CacheObservation)>, RunError> {
    let Some(shared) = local_selection.shared.as_ref() else {
        return Ok(None);
    };
    let report = match local_selection.cache.restore_shared_blocking(SharedRestoreRequest {
        action,
        output_dir: &inputs.output_dir,
        local_policy: &local_selection.policy,
        shared_policy: &shared.policy,
        trust_policy: &shared.trust_policy,
        sources: &shared.sources,
    }) {
        Ok(report) => report,
        Err(crunch_rust_cache::Error::Authority(error)) => {
            return Err(RunError::Build(format!("restoring shared retained Rust unit: {error}")));
        }
        Err(_) => SharedRustCacheReport::rejected("shared-cache-restore-error"),
    };
    let is_hit = report.disposition == crunch_rust_cache::shared::SHARED_CACHE_HIT;
    let is_conflict = report.disposition == crunch_rust_cache::shared::SHARED_CACHE_CONFLICT;
    let should_block =
        (is_conflict && shared.policy.block_on_conflict) || (!is_hit && !shared.policy.execute_after_rejection);
    inputs.shared_cache_report = Some(report);
    if is_hit {
        return finish_cache_restored_receipt(unit, options, inputs, RUST_SHARED_CACHE_RESTORE_REBUILD_REASON)
            .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::RestoredShared)));
    }
    if should_block {
        return shared_cache_blocked_receipt(unit, options, inputs)
            .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::NotObserved)));
    }
    Ok(None)
}

pub(super) fn finish_cache_restored_receipt(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
    rebuild_reason: &str,
) -> Result<RustUnitExecutionReceipt, RunError> {
    let owned_inputs = std::mem::replace(inputs, empty_rust_unit_execution_inputs(options));
    let receipt = finalize_successful_rust_unit_execution(unit, options, owned_inputs, rebuild_reason, false)?;
    assert_eq!(receipt.execution_status, "success");
    assert_eq!(receipt.rebuild_reason, rebuild_reason);
    Ok(receipt)
}

pub(super) fn shared_cache_blocked_receipt(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<RustUnitExecutionReceipt, RunError> {
    let owned = std::mem::replace(inputs, empty_rust_unit_execution_inputs(options));
    let mut receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit,
        execution_status: "blocked",
        rebuild_reason: "not-run-shared-cache-blocker",
        toolchain: owned.toolchain,
        environment_digest_blake3: owned.environment_digest_blake3,
        dependency_artifact_digests: owned.dependency_artifact_digests,
        host_artifact_digests: owned.host_artifact_digests,
        output_artifact_digests: Vec::new(),
        compiler_policy: owned.compiler_policy_receipt,
        blocker: Some(RustUnitExecutionBlocker {
            class: "shared-cache-strong-reuse-blocked".to_string(),
            message: "shared Rust result policy rejected compiler fallback".to_string(),
        }),
    })?;
    if let Some(report) = owned.local_cache_report {
        receipt = attach_local_cache_report(receipt, report)?;
    }
    if let Some(report) = owned.shared_cache_report {
        receipt = attach_shared_cache_report(receipt, report)?;
    }
    assert_eq!(receipt.execution_status, "blocked");
    assert!(receipt.blocker.is_some());
    Ok(receipt)
}

pub(super) fn empty_rust_unit_execution_inputs(options: &RustUnitExecutionOptions) -> RustUnitExecutionInputs {
    let empty = RustUnitExecutionInputs {
        output_dir: options.output_root.join("unused-local-cache-input"),
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3: String::new(),
        dependency_artifact_digests: Vec::new(),
        host_artifact_digests: Vec::new(),
        compiler_policy_invocation: None,
        compiler_policy_receipt: None,
        local_cache_action: None,
        local_cache_report: None,
        shared_cache_report: None,
    };
    assert!(empty.dependency_artifact_digests.is_empty());
    assert!(empty.local_cache_action.is_none());
    empty
}

pub(super) fn prepare_rust_unit_for_cache(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
) -> Result<Result<RustUnitExecutionInputs, RustUnitExecutionReceipt>, RunError> {
    let mut inputs = match prepare_rust_unit_execution_inputs(unit, options)? {
        Ok(inputs) => inputs,
        Err(receipt) => return Ok(Err(receipt)),
    };
    if let Some(receipt) = apply_rust_unit_compiler_policy(unit, options, &mut inputs)? {
        return Ok(Err(receipt));
    }
    Ok(Ok(inputs))
}

pub(super) fn restore_or_miss_rust_unit(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<Option<(RustUnitExecutionReceipt, mantle_rust_plan_app::CacheObservation)>, RunError> {
    if let Some((mut receipt, cache)) = try_reuse_rust_unit_outputs(ReuseRustUnitOutputsInputs {
        unit,
        output_dir: &inputs.output_dir,
        toolchain: inputs.toolchain.clone(),
        environment_digest_blake3: inputs.environment_digest_blake3.clone(),
        dependency_artifact_digests: inputs.dependency_artifact_digests.clone(),
        host_artifact_digests: inputs.host_artifact_digests.clone(),
        compiler_policy: inputs.compiler_policy_receipt.clone(),
    })? {
        if options.local_cache.is_some() && cache == mantle_rust_plan_app::CacheObservation::ReusedOutput {
            receipt = attach_local_cache_report(receipt, local_cache_output_reuse_report())?;
            write_rust_unit_execution_receipt(&inputs.output_dir, &receipt)?;
        }
        return Ok(Some((receipt, cache)));
    }
    try_restore_local_cache_result(unit, options, inputs)
}

pub(super) fn execute_uncached_rust_unit(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    mut inputs: RustUnitExecutionInputs,
    planned: &mantle_rust_plan_core::ExistingUnitEffect,
    primary: mantle_rust_plan_core::ResolvedUnitEffect,
) -> Result<(RustUnitExecutionReceipt, Vec<mantle_rust_plan_app::ProcessAttempt>), RunError> {
    prepare_unit_output_dir(&inputs.output_dir)?;
    let output_dir = inputs.output_dir.clone();
    let output = execute_admitted_rust_process(
        &primary,
        unit,
        inputs.compiler_policy_invocation.as_ref().map(|policy| policy.report_path.as_path()),
        options,
    )?;
    let mut attempts = Vec::with_capacity(2);
    let (final_effect, final_output) = if output.status.success() {
        if let Some(receipt) = validate_successful_compiler_policy_report(unit, options, &mut inputs)? {
            let (attempt, _) = observed_compiler_attempt(primary, &output, Some(&receipt), &output_dir)?;
            attempts.push(attempt);
            return Ok((receipt, attempts));
        }
        (primary, output)
    } else {
        let (prior, identity) = observed_compiler_attempt(primary, &output, None, &output_dir)?;
        attempts.push(prior);
        let (terminal, fallback) = failed_rust_compiler_execution(FailedRustCompilerExecutionInputs {
            unit,
            options,
            inputs: &mut inputs,
            planned,
            prior: &attempts[0],
            prior_identity: identity,
            output: &output,
        })?;
        if let Some(receipt) = terminal {
            if let Some((effect, output)) = fallback {
                let (attempt, _) = observed_compiler_attempt(effect, &output, Some(&receipt), &output_dir)?;
                attempts.push(attempt);
            }
            return Ok((receipt, attempts));
        }
        fallback
            .ok_or_else(|| RunError::Internal("audit fallback produced no admitted compiler attempt".to_string()))?
    };
    if let Some(report) = inputs.local_cache_report.take() {
        inputs.local_cache_report = Some(report.compiler_executed());
    }
    if let Some(report) = inputs.shared_cache_report.take() {
        inputs.shared_cache_report = Some(report.compiler_executed());
    }
    let receipt =
        finalize_successful_rust_unit_execution(unit, options, inputs, RUST_CACHE_COMPILE_REBUILD_REASON, true)?;
    let (attempt, _) = observed_compiler_attempt(final_effect, &final_output, Some(&receipt), &output_dir)?;
    attempts.push(attempt);
    Ok((receipt, attempts))
}

pub(super) struct ReuseRustUnitOutputsInputs<'a> {
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) output_dir: &'a Path,
    pub(super) toolchain: RustToolchainIdentity,
    pub(super) environment_digest_blake3: String,
    pub(super) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) compiler_policy: Option<RustCompilerPolicyExecutionReceipt>,
}

pub(super) struct CachedReceiptMatchInputs<'a> {
    pub(super) prior: &'a RustUnitExecutionReceipt,
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) toolchain: &'a RustToolchainIdentity,
    pub(super) environment_digest_blake3: &'a str,
    pub(super) dependency_artifact_digests: &'a [RustExecutionArtifactDigest],
    pub(super) host_artifact_digests: &'a [RustExecutionArtifactDigest],
    pub(super) output_artifact_digests: &'a [RustExecutionArtifactDigest],
    pub(super) compiler_policy: Option<&'a RustCompilerPolicyExecutionReceipt>,
}

pub(super) fn cached_execution_receipt_matches(inputs: CachedReceiptMatchInputs<'_>) -> bool {
    debug_assert!(!inputs.unit.unit_id.is_empty());
    debug_assert!(!inputs.environment_digest_blake3.is_empty());
    let expected_outputs = sorted_strings(inputs.unit.derivation.outputs.clone());
    let expected_policy_identity = inputs.compiler_policy.map(|receipt| &receipt.identity);
    let prior_policy_identity = inputs.prior.compiler_policy.as_ref().map(|receipt| &receipt.identity);
    [
        inputs.prior.execution_status == "success",
        inputs.prior.unit_id == inputs.unit.unit_id,
        inputs.prior.package_id == inputs.unit.package_id,
        inputs.prior.target_name == inputs.unit.target_name,
        inputs.prior.target_kind == inputs.unit.target_kind,
        inputs.prior.source_digest == inputs.unit.source_digest,
        inputs.prior.toolchain == *inputs.toolchain,
        inputs.prior.rustc_args_digest_blake3 == inputs.unit.rustc_args_digest_blake3,
        inputs.prior.environment_digest_blake3 == inputs.environment_digest_blake3,
        inputs.prior.declared_outputs == expected_outputs,
        inputs.prior.dependency_artifact_digests == inputs.dependency_artifact_digests,
        inputs.prior.host_artifact_digests == inputs.host_artifact_digests,
        inputs.prior.output_artifact_digests == inputs.output_artifact_digests,
        prior_policy_identity == expected_policy_identity,
        inputs.prior.blocker.is_none(),
    ]
    .into_iter()
    .all(|is_match| is_match)
}

pub(super) fn read_prior_rust_unit_execution_receipt(receipt_path: &Path) -> Option<RustUnitExecutionReceipt> {
    fs::read(receipt_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RustUnitExecutionReceipt>(&bytes).ok())
}

pub(super) fn stale_cached_output_from_reuse_inputs(
    inputs: ReuseRustUnitOutputsInputs<'_>,
    output_artifact_digests: Vec<RustExecutionArtifactDigest>,
    message: &str,
) -> Result<RustUnitExecutionReceipt, RunError> {
    finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: inputs.unit,
        execution_status: "blocked",
        rebuild_reason: "not-run-stale-cached-output",
        toolchain: inputs.toolchain,
        environment_digest_blake3: inputs.environment_digest_blake3,
        dependency_artifact_digests: inputs.dependency_artifact_digests,
        host_artifact_digests: inputs.host_artifact_digests,
        output_artifact_digests,
        compiler_policy: inputs.compiler_policy,
        blocker: Some(RustUnitExecutionBlocker {
            class: "stale-cached-output".to_string(),
            message: message.to_string(),
        }),
    })
}

pub(super) fn try_reuse_rust_unit_outputs(
    inputs: ReuseRustUnitOutputsInputs<'_>,
) -> Result<Option<(RustUnitExecutionReceipt, mantle_rust_plan_app::CacheObservation)>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let receipt_path = inputs.output_dir.join(RUST_UNIT_EXECUTION_RECEIPT_FILE);
    if !receipt_path.exists() {
        return Ok(None);
    }
    let prior_receipt = match read_prior_rust_unit_execution_receipt(&receipt_path) {
        Some(receipt) => receipt,
        None => {
            return stale_cached_output_from_reuse_inputs(
                inputs,
                Vec::new(),
                "prior execution receipt is missing or malformed",
            )
            .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::NotObserved)));
        }
    };
    let current_output_artifact_digests = digest_output_artifacts(inputs.output_dir)?;
    if current_output_artifact_digests.is_empty() {
        return stale_cached_output_from_reuse_inputs(
            inputs,
            current_output_artifact_digests,
            "prior execution receipt exists but no declared output artifacts are readable",
        )
        .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::NotObserved)));
    }
    let has_matching_current_inputs = cached_execution_receipt_matches(CachedReceiptMatchInputs {
        prior: &prior_receipt,
        unit: inputs.unit,
        toolchain: &inputs.toolchain,
        environment_digest_blake3: &inputs.environment_digest_blake3,
        dependency_artifact_digests: &inputs.dependency_artifact_digests,
        host_artifact_digests: &inputs.host_artifact_digests,
        output_artifact_digests: &current_output_artifact_digests,
        compiler_policy: inputs.compiler_policy.as_ref(),
    });
    if !has_matching_current_inputs {
        return stale_cached_output_from_reuse_inputs(
            inputs,
            current_output_artifact_digests,
            "prior execution receipt does not match current explicit inputs, compiler-policy identity, or output artifact digests",
        )
        .map(|receipt| Some((receipt, mantle_rust_plan_app::CacheObservation::NotObserved)));
    }
    let receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: inputs.unit,
        execution_status: "success",
        rebuild_reason: "reused-explicit-unit-output",
        toolchain: inputs.toolchain,
        environment_digest_blake3: inputs.environment_digest_blake3,
        dependency_artifact_digests: inputs.dependency_artifact_digests,
        host_artifact_digests: inputs.host_artifact_digests,
        output_artifact_digests: current_output_artifact_digests,
        compiler_policy: prior_receipt.compiler_policy,
        blocker: None,
    })?;
    write_rust_unit_execution_receipt(inputs.output_dir, &receipt)?;
    Ok(Some((receipt, mantle_rust_plan_app::CacheObservation::ReusedOutput)))
}

pub(super) fn write_rust_unit_execution_receipt(
    unit_output_dir: &Path,
    receipt: &RustUnitExecutionReceipt,
) -> Result<(), RunError> {
    let receipt_path = unit_output_dir.join(RUST_UNIT_EXECUTION_RECEIPT_FILE);
    let bytes = serde_json::to_vec_pretty(receipt)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust unit execution receipt for cache: {err}")))?;
    fs::write(&receipt_path, bytes).map_err(|err| {
        RunError::Internal(format!("writing Rust unit execution receipt {}: {err}", receipt_path.display()))
    })
}
