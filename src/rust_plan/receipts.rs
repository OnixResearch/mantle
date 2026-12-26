#![forbid(unsafe_code)]

//! Rust unit and topology execution receipt builders, replay evidence, toolchain identity
//! inspection, and artifact digest helpers.

use super::*;

pub(super) fn is_supported_target_unit(unit: &RustUnitDerivationSummary) -> bool {
    unit.execution_kind == "target" && matches!(unit.target_kind.as_str(), "lib" | "bin")
}

pub(super) fn is_supported_host_unit(unit: &RustUnitDerivationSummary) -> bool {
    unit.execution_kind == "host" && matches!(unit.target_kind.as_str(), "proc-macro" | "custom-build")
}

pub(super) fn is_supported_host_dependency_unit(unit: &RustUnitDerivationSummary) -> bool {
    unit.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND && unit.target_kind == "lib"
}

pub(super) fn produced_host_artifact_path(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
) -> Result<Result<PathBuf, RustUnitExecutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let output_dir = options.output_root.join(safe_path_component(&unit.unit_id));
    if !output_dir.is_dir() {
        return Ok(Err(RustUnitExecutionBlocker {
            class: "missing-produced-host-artifact".to_string(),
            message: format!("host output directory is missing: {}", output_dir.display()),
        }));
    }
    let mut files = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_output_files(&output_dir, &mut files)?;
    let crate_name = rust_crate_name(&unit.target_name);
    let artifact = if unit.target_kind == "proc-macro" {
        files.into_iter().find(|path| {
            matches!(path.extension().and_then(OsStr::to_str), Some("so" | "dylib" | "dll"))
                && path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.contains(&crate_name))
        })
    } else {
        files.into_iter().find(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name == crate_name || name.contains(&crate_name))
        })
    }
    .ok_or_else(|| RustUnitExecutionBlocker {
        class: "missing-produced-host-artifact".to_string(),
        message: format!("host unit {} did not emit a matching artifact", unit.unit_id),
    });
    Ok(artifact)
}

pub(super) fn produced_library_artifact_path(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
) -> Result<Result<PathBuf, RustUnitExecutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let output_dir = options.output_root.join(safe_path_component(&unit.unit_id));
    if !output_dir.is_dir() {
        return Ok(Err(RustUnitExecutionBlocker {
            class: "missing-produced-dependency-artifact".to_string(),
            message: format!("producer output directory is missing: {}", output_dir.display()),
        }));
    }
    let mut files = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_output_files(&output_dir, &mut files)?;
    let crate_prefix = format!("lib{}", rust_crate_name(&unit.target_name));
    let artifact = files
        .into_iter()
        .find(|path| {
            path.extension().and_then(OsStr::to_str) == Some("rlib")
                && path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.starts_with(&crate_prefix))
        })
        .ok_or_else(|| RustUnitExecutionBlocker {
            class: "missing-produced-dependency-artifact".to_string(),
            message: format!("producer unit {} did not emit a matching .rlib artifact", unit.unit_id),
        });
    Ok(artifact)
}

pub(super) fn bind_dependency_artifact(
    consumer: &RustUnitDerivationSummary,
    dependency: &RustDependencyArtifact,
    produced_artifact: &Path,
) -> Result<RustUnitDerivationSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let produced_artifact = normalize_path_string(&rustc_artifact_path(produced_artifact));
    let mut bound = consumer.clone();
    for artifact in &mut bound.dependency_artifacts {
        if artifact.package_id == dependency.package_id
            && artifact.name == dependency.name
            && artifact.artifact == dependency.artifact
        {
            artifact.artifact = produced_artifact.clone();
        }
    }
    for input in &mut bound.derivation.inputs {
        if input == &dependency.artifact {
            *input = produced_artifact.clone();
        }
    }
    let expected_extern = format!("{}={}", dependency.name, dependency.artifact);
    let rewritten_extern = format!("{}={produced_artifact}", dependency.name);
    let mut is_replaced = false;
    for arg in &mut bound.derivation.args {
        if arg == &expected_extern {
            *arg = rewritten_extern.clone();
            is_replaced = true;
        }
    }
    if !is_replaced {
        return Err(RunError::Internal(format!(
            "consumer unit {} lacks expected dependency extern {}",
            consumer.unit_id, expected_extern
        )));
    }
    bound.rustc_args_digest_blake3 = blake3::hash(bound.derivation.args.join("\0").as_bytes()).to_hex().to_string();
    Ok(bound)
}

pub(super) fn dependency_chain_receipt(
    execution_status: &str,
    unit_executions: Vec<RustUnitExecutionReceipt>,
    blocker: Option<RustUnitExecutionBlocker>,
) -> Result<RustUnitDependencyChainExecutionReceipt, RunError> {
    let mut receipt = RustUnitDependencyChainExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: execution_status.to_string(),
        claim: "bounded explicit Rust dependency edge only; not full Cargo compatibility or a general scheduler"
            .to_string(),
        unit_executions,
        blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_unit_dependency_chain_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_unit_dependency_chain_execution_receipt_hash(
    receipt: &RustUnitDependencyChainExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust dependency-chain execution receipt: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn target_topology_receipt(
    execution_status: &str,
    unit_executions: Vec<RustUnitExecutionReceipt>,
    blocker: Option<RustUnitExecutionBlocker>,
) -> Result<RustUnitTargetTopologyExecutionReceipt, RunError> {
    let mut receipt = RustUnitTargetTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: execution_status.to_string(),
        claim: "bounded target-only Rust unit topology; not full Cargo compatibility, host artifact execution, or a general scheduler"
            .to_string(),
        unit_executions,
        blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_unit_target_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_unit_target_topology_execution_receipt_hash(
    receipt: &RustUnitTargetTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust target-topology execution receipt: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn host_artifact_topology_receipt(
    execution_status: &str,
    unit_executions: Vec<RustUnitExecutionReceipt>,
    build_script_metadata_runs: Vec<BuildScriptMetadataRunReceipt>,
    blocker: Option<RustUnitExecutionBlocker>,
) -> Result<RustUnitHostArtifactTopologyExecutionReceipt, RunError> {
    let mut receipt = RustUnitHostArtifactTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: execution_status.to_string(),
        claim: "bounded Rust host-artifact topology with build-script metadata; not full Cargo compatibility, native-link probing, or a general scheduler"
            .to_string(),
        unit_executions,
        build_script_metadata_runs,
        blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_unit_host_artifact_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_unit_host_artifact_topology_execution_receipt_hash(
    receipt: &RustUnitHostArtifactTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable).map_err(|err| {
        RunError::Internal(format!("canonicalizing Rust host-artifact topology execution receipt: {err}"))
    })?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn topology_receipt(
    execution_status: &str,
    unit_executions: Vec<RustUnitExecutionReceipt>,
    build_script_metadata_runs: Vec<BuildScriptMetadataRunReceipt>,
    blocker: Option<RustUnitExecutionBlocker>,
) -> Result<RustUnitTopologyExecutionReceipt, RunError> {
    let mut receipt = RustUnitTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: execution_status.to_string(),
        claim: "bounded unified Rust unit topology with target dependencies, host artifacts, and build-script metadata; not full Cargo compatibility, parallel scheduling, or a general scheduler"
            .to_string(),
        unit_executions,
        build_script_metadata_runs,
        blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_unit_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_unit_topology_execution_receipt_hash(
    receipt: &RustUnitTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust topology execution receipt: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn native_package_test_edition(package: &NativePackagePlanningSummary) -> String {
    package
        .targets
        .first()
        .map(|target| target.edition.clone())
        .unwrap_or_else(|| DEFAULT_RUST_EDITION.to_string())
}

pub(super) fn dev_dependency_lib_derivation(
    package: &NativePackagePlanningSummary,
    dependency_name: &str,
) -> Result<RustUnitDerivationSummary, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let libs = package.targets.iter().filter(|target| target.kind == "lib").collect::<Vec<_>>();
    if libs.len() != 1 {
        return Err(RustUnitExecutionBlocker {
            class: "missing-dev-dependency-artifact".to_string(),
            message: format!("dev dependency `{dependency_name}` has no supported lib derivation"),
        });
    }
    let target = libs[0];
    let unit_id = format!("native-dev-dependency-lib:{}:{}", package.package_id, target.name);
    let mut args = vec![
        "--crate-name".to_string(),
        target.crate_name.clone(),
        "--edition".to_string(),
        target.edition.clone(),
        target.source_path.clone(),
        "--emit=link".to_string(),
        "--crate-type".to_string(),
        "lib".to_string(),
    ];
    append_profile_codegen_args(&mut args, CARGO_PROFILE_TEST, CargoProfileUnitRole::Target);
    let rustc_metadata_hash = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: &package.package_id,
        target_name: &target.name,
        target_kind: "lib",
        mode: "build",
        profile: CARGO_PROFILE_TEST,
        source_digest: &package.source_digest,
        selected_features: &[],
        crate_types: &["lib".to_string()],
    });
    append_rustc_metadata_args(&mut args, &rustc_metadata_hash);
    let args_digest = blake3::hash(args.join("\0").as_bytes()).to_hex().to_string();
    let mut env = BTreeMap::new();
    env.insert("CRATE_KIND".to_string(), "lib".to_string());
    env.insert("MODE".to_string(), "build".to_string());
    env.insert("PACKAGE_ID".to_string(), package.package_id.clone());
    env.insert("PROFILE".to_string(), CARGO_PROFILE_TEST.to_string());
    Ok(RustUnitDerivationSummary {
        unit_id,
        package_id: package.package_id.clone(),
        target_name: target.name.clone(),
        target_kind: "lib".to_string(),
        execution_kind: TARGET_EXECUTION_KIND.to_string(),
        selected_triple: host_target_triple(),
        rustc_metadata_hash,
        crate_types: vec!["lib".to_string()],
        mode: "build".to_string(),
        profile: CARGO_PROFILE_TEST.to_string(),
        source_digest: package.source_digest.clone(),
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: derivation_name(&target.name, 0),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args,
            outputs: vec!["out".to_string()],
            env,
            inputs: vec![format!("source:{}:{}", package.package_id, package.source_digest.value)],
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: args_digest,
    })
}

pub(super) struct DevDependencyTopologyReceiptInputs<'a> {
    pub(super) execution_status: &'a str,
    pub(super) package_id: Option<String>,
    pub(super) test_target: Option<String>,
    pub(super) dev_dependency_packages: Vec<String>,
    pub(super) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(super) blocker: Option<RustUnitExecutionBlocker>,
}

pub(super) fn dev_dependency_test_topology_receipt(
    inputs: DevDependencyTopologyReceiptInputs<'_>,
) -> Result<RustDevDependencyTestTopologyExecutionReceipt, RunError> {
    let mut receipt = RustDevDependencyTestTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: inputs.execution_status.to_string(),
        claim: "bounded native Rust dev-dependency test topology; explicit harness=false test target only, not full cargo test compatibility or Cargo orchestration".to_string(),
        package_id: inputs.package_id,
        test_target: inputs.test_target,
        dev_dependency_packages: inputs.dev_dependency_packages,
        unit_executions: inputs.unit_executions,
        blocker: inputs.blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_dev_dependency_test_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_dev_dependency_test_topology_execution_receipt_hash(
    receipt: &RustDevDependencyTestTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable).map_err(|err| {
        RunError::Internal(format!("canonicalizing Rust dev-dependency test topology execution receipt: {err}"))
    })?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct WorkspaceDependencyTopologyReceiptInputs<'a> {
    pub(super) execution_status: &'a str,
    pub(super) workspace_root: Option<String>,
    pub(super) member_package_id: Option<String>,
    pub(super) inherited_dependency_packages: Vec<String>,
    pub(super) unit_executions: Vec<RustUnitExecutionReceipt>,
    pub(super) blocker: Option<RustUnitExecutionBlocker>,
}

pub(super) fn workspace_dependency_topology_receipt(
    inputs: WorkspaceDependencyTopologyReceiptInputs<'_>,
) -> Result<RustWorkspaceDependencyTopologyExecutionReceipt, RunError> {
    let mut receipt = RustWorkspaceDependencyTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: inputs.execution_status.to_string(),
        claim: "bounded native registry workspace-dependency topology; explicit workspace inheritance facts only, not Cargo orchestration, Cargo resolver fallback, registry cache fallback, or network/index access".to_string(),
        workspace_root: inputs.workspace_root,
        member_package_id: inputs.member_package_id,
        inherited_dependency_packages: inputs.inherited_dependency_packages,
        unit_executions: inputs.unit_executions,
        blocker: inputs.blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_workspace_dependency_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_workspace_dependency_topology_execution_receipt_hash(
    receipt: &RustWorkspaceDependencyTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable).map_err(|err| {
        RunError::Internal(format!("canonicalizing Rust workspace-dependency topology execution receipt: {err}"))
    })?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn patch_source_topology_receipt(
    execution_status: &str,
    consumer_package_id: Option<String>,
    patch_source_packages: Vec<String>,
    unit_executions: Vec<RustUnitExecutionReceipt>,
    blocker: Option<RustUnitExecutionBlocker>,
) -> Result<RustPatchSourceTopologyExecutionReceipt, RunError> {
    let mut receipt = RustPatchSourceTopologyExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        execution_status: execution_status.to_string(),
        claim: "bounded native registry patch-source topology; explicit local [patch.crates-io] source facts only, not Cargo orchestration, Cargo resolver fallback, registry cache fallback, or network/index access".to_string(),
        consumer_package_id,
        patch_source_packages,
        unit_executions,
        blocker,
        receipt_hash: String::new(),
    };
    receipt.receipt_hash = rust_patch_source_topology_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_patch_source_topology_execution_receipt_hash(
    receipt: &RustPatchSourceTopologyExecutionReceipt,
) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable).map_err(|err| {
        RunError::Internal(format!("canonicalizing Rust patch-source topology execution receipt: {err}"))
    })?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn missing_blocked_unit_derivation() -> RustUnitDerivationSummary {
    RustUnitDerivationSummary {
        unit_id: "missing".to_string(),
        package_id: "missing".to_string(),
        target_name: "missing".to_string(),
        target_kind: "missing".to_string(),
        execution_kind: TARGET_EXECUTION_KIND.to_string(),
        selected_triple: host_target_triple(),
        rustc_metadata_hash: "missing".to_string(),
        crate_types: Vec::new(),
        mode: "build".to_string(),
        profile: String::new(),
        source_digest: SourceDigest {
            algorithm: "missing".to_string(),
            value: "missing".to_string(),
        },
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: String::new(),
            builder: "rustc".to_string(),
            system: String::new(),
            args: Vec::new(),
            outputs: Vec::new(),
            env: BTreeMap::new(),
            inputs: Vec::new(),
            addressing_mode: String::new(),
        },
        rustc_args_digest_blake3: "missing".to_string(),
    }
}

pub(super) fn blocked_unit_derivation_from(unit: &RustUnitDerivationSummary) -> RustUnitDerivationSummary {
    RustUnitDerivationSummary {
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: unit.execution_kind.clone(),
        selected_triple: unit.selected_triple.clone(),
        rustc_metadata_hash: unit.rustc_metadata_hash.clone(),
        crate_types: Vec::new(),
        mode: "build".to_string(),
        profile: String::new(),
        source_digest: unit.source_digest.clone(),
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: String::new(),
            builder: "rustc".to_string(),
            system: String::new(),
            args: Vec::new(),
            outputs: Vec::new(),
            env: unit.derivation.env.clone(),
            inputs: Vec::new(),
            addressing_mode: String::new(),
        },
        rustc_args_digest_blake3: unit.rustc_args_digest_blake3.clone(),
    }
}

pub(super) fn blocked_unit_derivation(unit: Option<&RustUnitDerivationSummary>) -> RustUnitDerivationSummary {
    unit.map_or_else(missing_blocked_unit_derivation, blocked_unit_derivation_from)
}

pub(super) struct BlockedExecutionReceiptInputs<'a> {
    pub(super) unit: Option<&'a RustUnitDerivationSummary>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn blocked_execution_receipt(
    inputs: BlockedExecutionReceiptInputs<'_>,
) -> Result<RustUnitExecutionReceipt, RunError> {
    let BlockedExecutionReceiptInputs { unit, class, message } = inputs;
    debug_assert!(!class.is_empty());
    debug_assert!(!message.is_empty());
    let unit = blocked_unit_derivation(unit);
    let environment_digest_blake3 = rust_derivation_env_digest(&unit.derivation.env)?;
    finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: &unit,
        execution_status: "blocked",
        rebuild_reason: "not-run-preflight-blocker",
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3,
        dependency_artifact_digests: Vec::new(),
        host_artifact_digests: Vec::new(),
        output_artifact_digests: Vec::new(),
        compiler_policy: None,
        blocker: Some(RustUnitExecutionBlocker {
            class: class.to_string(),
            message: message.to_string(),
        }),
    })
}

pub(super) struct FailedExecutionReceiptInputs<'a> {
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) toolchain: RustToolchainIdentity,
    pub(super) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) compiler_policy: Option<RustCompilerPolicyExecutionReceipt>,
    pub(super) diagnostic: &'a str,
}

pub(super) fn failed_execution_receipt(
    inputs: FailedExecutionReceiptInputs<'_>,
) -> Result<RustUnitExecutionReceipt, RunError> {
    finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: inputs.unit,
        execution_status: "failed",
        rebuild_reason: "rustc-exit-nonzero",
        toolchain: inputs.toolchain,
        environment_digest_blake3: rust_derivation_env_digest(&inputs.unit.derivation.env)?,
        dependency_artifact_digests: inputs.dependency_artifact_digests,
        host_artifact_digests: inputs.host_artifact_digests,
        output_artifact_digests: Vec::new(),
        compiler_policy: inputs.compiler_policy,
        blocker: Some(RustUnitExecutionBlocker {
            class: "rustc-failed".to_string(),
            message: inputs.diagnostic.to_string(),
        }),
    })
}

pub(super) fn normalized_blake3_hex(value: &str) -> Option<String> {
    mantle_rust_plan_core::normalize_blake3_hex(value)
}

pub(super) fn rust_unit_toolchain_policy_digest(
    unit: &RustUnitDerivationSummary,
    compiler_policy: Option<&RustCompilerPolicyExecutionReceipt>,
) -> Result<String, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(env_digest) = unit
        .derivation
        .env
        .get(RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV)
        .and_then(|value| normalized_blake3_hex(value))
    {
        return Ok(env_digest);
    }
    if let Some(policy) = compiler_policy {
        if let Some(manifest_digest) =
            policy.identity.provider_manifest_digest_blake3.as_deref().and_then(normalized_blake3_hex)
        {
            return Ok(manifest_digest);
        }
        let canonical = serde_json::to_vec(&policy.identity)
            .map_err(|err| RunError::Internal(format!("canonicalizing Rust compiler policy identity: {err}")))?;
        return Ok(blake3::hash(&canonical).to_hex().to_string());
    }
    #[derive(Serialize)]
    struct PlainToolchainPolicy<'a> {
        role: &'a str,
        selected_triple: &'a str,
        builder: &'a str,
    }
    let canonical = serde_json::to_vec(&PlainToolchainPolicy {
        role: &unit.execution_kind,
        selected_triple: &unit.selected_triple,
        builder: &unit.derivation.builder,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing plain Rust toolchain policy: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) fn consumed_artifact_role_evidence(
    unit: &RustUnitDerivationSummary,
) -> Vec<RustConsumedArtifactRoleEvidence> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut evidence = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    evidence.extend(unit.dependency_artifacts.iter().map(|artifact| {
        let role = dependency_artifact_role(unit, artifact);
        let selected_triple = if role == TARGET_EXECUTION_KIND {
            unit.selected_triple.clone()
        } else {
            host_target_triple()
        };
        RustConsumedArtifactRoleEvidence {
            package_id: artifact.package_id.clone(),
            name: artifact.name.clone(),
            producer_unit_id: artifact.producer_unit_id.clone(),
            role,
            selected_triple,
        }
    }));
    evidence.extend(unit.consumed_host_artifacts.iter().map(|artifact| RustConsumedArtifactRoleEvidence {
        package_id: artifact.package_id.clone(),
        name: artifact.target_name.clone(),
        producer_unit_id: artifact.producer_unit_id.clone(),
        role: HOST_EXECUTION_KIND.to_string(),
        selected_triple: host_target_triple(),
    }));
    evidence.sort_by(|left, right| {
        left.package_id
            .cmp(&right.package_id)
            .then(left.name.cmp(&right.name))
            .then(left.producer_unit_id.cmp(&right.producer_unit_id))
    });
    evidence
}

pub(super) fn dependency_artifact_role(unit: &RustUnitDerivationSummary, artifact: &RustDependencyArtifact) -> String {
    if artifact
        .producer_unit_id
        .as_deref()
        .is_some_and(|unit_id| unit_id.ends_with(HOST_DEPENDENCY_UNIT_ID_SUFFIX))
    {
        return HOST_DEPENDENCY_EXECUTION_KIND.to_string();
    }
    if unit.execution_kind == HOST_EXECUTION_KIND || unit.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND {
        return HOST_DEPENDENCY_EXECUTION_KIND.to_string();
    }
    TARGET_EXECUTION_KIND.to_string()
}

pub(super) fn rust_unit_artifact_identity_digest(
    unit: &RustUnitDerivationSummary,
    toolchain_policy_digest_blake3: &str,
    consumed_roles: &[RustConsumedArtifactRoleEvidence],
) -> Result<String, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    #[derive(Serialize)]
    struct ArtifactIdentity<'a> {
        unit_id: &'a str,
        package_id: &'a str,
        target_name: &'a str,
        target_kind: &'a str,
        execution_kind: &'a str,
        selected_triple: &'a str,
        mode: &'a str,
        profile: &'a str,
        source_digest: &'a SourceDigest,
        rustc_metadata_hash: &'a str,
        toolchain_policy_digest_blake3: &'a str,
        consumed_artifact_roles: &'a [RustConsumedArtifactRoleEvidence],
    }
    let canonical = serde_json::to_vec(&ArtifactIdentity {
        unit_id: &unit.unit_id,
        package_id: &unit.package_id,
        target_name: &unit.target_name,
        target_kind: &unit.target_kind,
        execution_kind: &unit.execution_kind,
        selected_triple: &unit.selected_triple,
        mode: &unit.mode,
        profile: &unit.profile,
        source_digest: &unit.source_digest,
        rustc_metadata_hash: &unit.rustc_metadata_hash,
        toolchain_policy_digest_blake3,
        consumed_artifact_roles: consumed_roles,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing Rust artifact identity: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct FinalizedExecutionReceiptInputs<'a> {
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) execution_status: &'a str,
    pub(super) rebuild_reason: &'a str,
    pub(super) toolchain: RustToolchainIdentity,
    pub(super) environment_digest_blake3: String,
    pub(super) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) output_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) compiler_policy: Option<RustCompilerPolicyExecutionReceipt>,
    pub(super) blocker: Option<RustUnitExecutionBlocker>,
}

pub(super) fn finalized_execution_receipt(
    inputs: FinalizedExecutionReceiptInputs<'_>,
) -> Result<RustUnitExecutionReceipt, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let FinalizedExecutionReceiptInputs {
        unit,
        execution_status,
        rebuild_reason,
        toolchain,
        environment_digest_blake3,
        dependency_artifact_digests,
        host_artifact_digests,
        output_artifact_digests,
        compiler_policy,
        blocker,
    } = inputs;
    let consumed_artifact_roles = consumed_artifact_role_evidence(unit);
    let toolchain_policy_digest_blake3 = rust_unit_toolchain_policy_digest(unit, compiler_policy.as_ref())?;
    let artifact_identity_digest_blake3 =
        rust_unit_artifact_identity_digest(unit, &toolchain_policy_digest_blake3, &consumed_artifact_roles)?;
    let mut receipt = RustUnitExecutionReceipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        unit_id: unit.unit_id.clone(),
        package_id: unit.package_id.clone(),
        target_name: unit.target_name.clone(),
        target_kind: unit.target_kind.clone(),
        execution_kind: unit.execution_kind.clone(),
        selected_triple: unit.selected_triple.clone(),
        rustc_metadata_hash: unit.rustc_metadata_hash.clone(),
        toolchain_policy_digest_blake3,
        artifact_identity_digest_blake3,
        consumed_artifact_roles,
        execution_status: execution_status.to_string(),
        rebuild_reason: rebuild_reason.to_string(),
        source_digest: unit.source_digest.clone(),
        toolchain,
        rustc_args_digest_blake3: unit.rustc_args_digest_blake3.clone(),
        environment_digest_blake3,
        declared_outputs: sorted_strings(unit.derivation.outputs.clone()),
        dependency_artifact_digests,
        host_artifact_digests,
        output_artifact_digests,
        local_cache: None,
        shared_cache: None,
        compiler_policy,
        profile_policy: profile_policy_for_receipt(unit)?,
        blocker,
        diagnostic_context: None,
        replay_evidence: None,
        receipt_hash: String::new(),
    };
    if rust_unit_receipt_needs_replay_evidence(&receipt) {
        receipt.diagnostic_context = Some(rust_unit_diagnostic_context(&receipt));
        receipt.replay_evidence = Some(rust_unit_replay_evidence(&receipt)?);
    }
    receipt.receipt_hash = rust_unit_execution_receipt_hash(&receipt)?;
    Ok(receipt)
}

pub(super) fn rust_unit_receipt_needs_replay_evidence(receipt: &RustUnitExecutionReceipt) -> bool {
    receipt.execution_status != "success" || receipt.blocker.is_some()
}

pub(super) fn rust_unit_diagnostic_context(receipt: &RustUnitExecutionReceipt) -> RustUnitDiagnosticContext {
    debug_assert!(!receipt.unit_id.is_empty());
    debug_assert!(!receipt.package_id.is_empty());
    RustUnitDiagnosticContext {
        unit_id: receipt.unit_id.clone(),
        package_id: receipt.package_id.clone(),
        target_name: receipt.target_name.clone(),
        target_kind: receipt.target_kind.clone(),
        execution_kind: receipt.execution_kind.clone(),
        selected_triple: receipt.selected_triple.clone(),
        blocker_class: receipt
            .blocker
            .as_ref()
            .map(|blocker| blocker.class.clone())
            .unwrap_or_else(|| "none".to_string()),
        artifact_roles: receipt.consumed_artifact_roles.clone(),
    }
}

pub(super) fn rust_unit_replay_evidence(
    receipt: &RustUnitExecutionReceipt,
) -> Result<RustUnitReplayEvidence, RunError> {
    debug_assert!(rust_unit_receipt_needs_replay_evidence(receipt));
    debug_assert_eq!(receipt.artifact_identity_digest_blake3.len(), BLAKE3_HEX_CHARS);
    Ok(RustUnitReplayEvidence {
        schema_version: RECEIPT_SCHEMA_VERSION,
        unit_id: receipt.unit_id.clone(),
        package_id: receipt.package_id.clone(),
        target_name: receipt.target_name.clone(),
        target_kind: receipt.target_kind.clone(),
        execution_kind: receipt.execution_kind.clone(),
        selected_triple: receipt.selected_triple.clone(),
        rustc_metadata_hash: receipt.rustc_metadata_hash.clone(),
        source_digest: receipt.source_digest.clone(),
        rustc_args_digest_blake3: receipt.rustc_args_digest_blake3.clone(),
        environment_digest_blake3: receipt.environment_digest_blake3.clone(),
        toolchain_policy_digest_blake3: receipt.toolchain_policy_digest_blake3.clone(),
        artifact_identity_digest_blake3: receipt.artifact_identity_digest_blake3.clone(),
        declared_output_count: replay_item_count(receipt.declared_outputs.len(), "declared outputs")?,
        dependency_artifact_count: replay_item_count(
            receipt.dependency_artifact_digests.len(),
            "dependency artifacts",
        )?,
        host_artifact_count: replay_item_count(receipt.host_artifact_digests.len(), "host artifacts")?,
        output_artifact_count: replay_item_count(receipt.output_artifact_digests.len(), "output artifacts")?,
        consumed_artifact_role_count: replay_item_count(
            receipt.consumed_artifact_roles.len(),
            "consumed artifact roles",
        )?,
        declared_outputs_digest_blake3: canonical_blake3_digest(&receipt.declared_outputs, "declared outputs")?,
        dependency_artifacts_digest_blake3: canonical_blake3_digest(
            &receipt.dependency_artifact_digests,
            "dependency artifact digests",
        )?,
        host_artifacts_digest_blake3: canonical_blake3_digest(&receipt.host_artifact_digests, "host artifact digests")?,
        output_artifacts_digest_blake3: canonical_blake3_digest(
            &receipt.output_artifact_digests,
            "output artifact digests",
        )?,
        consumed_artifact_roles_digest_blake3: canonical_blake3_digest(
            &receipt.consumed_artifact_roles,
            "consumed artifact roles",
        )?,
        blocker_class: receipt
            .blocker
            .as_ref()
            .map(|blocker| blocker.class.clone())
            .unwrap_or_else(|| "none".to_string()),
    })
}

pub(super) fn replay_item_count(len: usize, label: &str) -> Result<u32, RunError> {
    let count =
        u32::try_from(len).map_err(|_| RunError::Internal(format!("{label} exceed replay evidence count capacity")))?;
    if count > RUST_UNIT_REPLAY_EVIDENCE_MAX_BOUNDARY_ITEMS {
        return Err(RunError::Internal(format!("{label} exceed replay evidence bounded item limit")));
    }
    Ok(count)
}

pub(super) fn canonical_blake3_digest<T: Serialize>(value: &T, label: &str) -> Result<String, RunError> {
    let canonical = serde_json::to_vec(value)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust unit replay evidence {label}: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

#[cfg(test)]
pub(super) fn replay_evidence_facts(
    evidence: &RustUnitReplayEvidence,
) -> mantle_rust_plan_core::ReplayEvidenceFacts<'_> {
    mantle_rust_plan_core::ReplayEvidenceFacts {
        schema_version: evidence.schema_version,
        unit_id: &evidence.unit_id,
        package_id: &evidence.package_id,
        blocker_class: &evidence.blocker_class,
        rustc_args_digest_blake3: &evidence.rustc_args_digest_blake3,
        environment_digest_blake3: &evidence.environment_digest_blake3,
        toolchain_policy_digest_blake3: &evidence.toolchain_policy_digest_blake3,
        artifact_identity_digest_blake3: &evidence.artifact_identity_digest_blake3,
        declared_outputs_digest_blake3: &evidence.declared_outputs_digest_blake3,
        dependency_artifacts_digest_blake3: &evidence.dependency_artifacts_digest_blake3,
        host_artifacts_digest_blake3: &evidence.host_artifacts_digest_blake3,
        output_artifacts_digest_blake3: &evidence.output_artifacts_digest_blake3,
        consumed_artifact_roles_digest_blake3: &evidence.consumed_artifact_roles_digest_blake3,
        declared_output_count: evidence.declared_output_count,
        dependency_artifact_count: evidence.dependency_artifact_count,
        host_artifact_count: evidence.host_artifact_count,
        output_artifact_count: evidence.output_artifact_count,
        consumed_artifact_role_count: evidence.consumed_artifact_role_count,
    }
}

#[cfg(test)]
pub(super) fn rust_unit_replay_evidence_from_json(bytes: &[u8]) -> Result<RustUnitReplayEvidence, String> {
    mantle_rust_plan_core::parse_rust_unit_replay_evidence_json(bytes, replay_evidence_facts)
        .map_err(|err| err.to_string())
}

pub(super) fn rust_derivation_env_digest(env: &BTreeMap<String, String>) -> Result<String, RunError> {
    let canonical = serde_json::to_vec(env)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust unit environment digest: {err}")))?;
    let digest = blake3::hash(&canonical).to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    Ok(digest)
}

pub(super) fn rust_unit_execution_receipt_hash(receipt: &RustUnitExecutionReceipt) -> Result<String, RunError> {
    let mut hashable = receipt.clone();
    hashable.receipt_hash.clear();
    let canonical = serde_json::to_vec(&hashable)
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust unit execution receipt: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(crate) fn rust_unit_local_cache_selection(
    cache: Arc<RustCache>,
    policy: LocalCachePolicy,
    rustc: &Path,
) -> Result<RustUnitLocalCacheSelection, RunError> {
    crunch_rust_cache_core::validate_local_cache_policy(&policy)
        .map_err(|error| RunError::Internal(String::from(error.code())))?;
    let compiler = resolve_tool_path(rustc)
        .ok_or_else(|| RunError::Internal(format!("resolving Rust compiler for local cache: {}", rustc.display())))?;
    let compiler_digest_blake3 = digest_artifact_path(&compiler)?.blake3;
    let output = Command::new(&compiler)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|error| RunError::Internal(format!("querying Rust sysroot for local cache: {error}")))?;
    if !output.status.success() {
        return Err(RunError::Internal("rustc --print sysroot failed for local cache identity".to_string()));
    }
    let sysroot_text = String::from_utf8(output.stdout)
        .map_err(|error| RunError::Internal(format!("Rust sysroot path is not UTF-8: {error}")))?;
    let sysroot = PathBuf::from(sysroot_text.trim());
    if !sysroot.is_dir() {
        return Err(RunError::Internal(format!("Rust sysroot is not a directory: {}", sysroot.display())));
    }
    let toolchain_closure_digest_blake3 = hash_path_source_tree(&sysroot).map_err(RunError::Internal)?;
    let execution_platform_digest_blake3 = rust_cache_execution_platform_digest()?;
    let selection = RustUnitLocalCacheSelection {
        cache,
        policy,
        shared: None,
        compiler_digest_blake3,
        toolchain_closure_digest_blake3,
        execution_platform_digest_blake3,
        sysroot,
    };
    assert_eq!(selection.compiler_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert_eq!(selection.toolchain_closure_digest_blake3.len(), BLAKE3_HEX_CHARS);
    Ok(selection)
}

pub(super) fn rust_cache_execution_platform_digest() -> Result<String, RunError> {
    #[derive(Serialize)]
    struct ExecutionPlatform<'a> {
        os: &'a str,
        architecture: &'a str,
        pointer_width_bits: u32,
    }
    let canonical = serde_json::to_vec(&ExecutionPlatform {
        os: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        pointer_width_bits: usize::BITS,
    })
    .map_err(|error| RunError::Internal(format!("canonicalizing local cache execution platform: {error}")))?;
    let digest = blake3::hash(&canonical).to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(!canonical.is_empty());
    Ok(digest)
}

pub(super) fn rustc_toolchain_identity(
    tool: &Path,
) -> Result<Result<RustToolchainIdentity, RustUnitExecutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let output = Command::new(tool)
        .arg("-vV")
        .output()
        .map_err(|err| RunError::Internal(format!("querying rustc toolchain identity {}: {err}", tool.display())))?;
    if !output.status.success() {
        return Ok(Err(RustUnitExecutionBlocker {
            class: "missing-toolchain-identity".to_string(),
            message: format!("rustc -vV failed for {}", tool.display()),
        }));
    }
    let version_verbose = String::from_utf8(output.stdout)
        .map_err(|err| RunError::Internal(format!("rustc -vV emitted non-UTF-8 output: {err}")))?
        .trim()
        .to_string();
    Ok(Ok(RustToolchainIdentity {
        tool: tool.file_name().and_then(OsStr::to_str).unwrap_or("rustc").to_string(),
        version_digest_blake3: blake3::hash(version_verbose.as_bytes()).to_hex().to_string(),
        version_verbose,
    }))
}

pub(super) fn missing_toolchain_identity() -> RustToolchainIdentity {
    RustToolchainIdentity {
        tool: "missing".to_string(),
        version_verbose: "missing".to_string(),
        version_digest_blake3: "missing".to_string(),
    }
}

pub(super) fn rustc_source_path(args: &[String]) -> Option<PathBuf> {
    args.iter().find(|arg| !arg.starts_with('-') && arg.ends_with(".rs")).map(PathBuf::from)
}

pub(super) fn artifact_digests(
    paths: &[&str],
    missing_class: &str,
) -> Result<Result<Vec<RustExecutionArtifactDigest>, RustUnitExecutionBlocker>, RunError> {
    let mut digests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for path in paths {
        let artifact_path = Path::new(path);
        if !artifact_path.is_file() {
            return Ok(Err(RustUnitExecutionBlocker {
                class: missing_class.to_string(),
                message: format!("declared artifact is not readable: {path}"),
            }));
        }
        digests.push(digest_artifact_path(artifact_path)?);
    }
    digests.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(Ok(digests))
}

pub(super) fn digest_output_artifacts(output_dir: &Path) -> Result<Vec<RustExecutionArtifactDigest>, RunError> {
    let mut paths = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_output_files(output_dir, &mut paths)?;
    let mut digests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for path in paths {
        if path.file_name().and_then(OsStr::to_str) == Some(RUST_UNIT_EXECUTION_RECEIPT_FILE) {
            continue;
        }
        let relative_path = path.strip_prefix(output_dir).unwrap_or(&path);
        let receipt_path = format!("declared-output/{}", normalize_path_string(relative_path));
        digests.push(digest_artifact_path_with_receipt_path(&path, receipt_path)?);
    }
    digests.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(digests)
}

pub(super) fn collect_output_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), RunError> {
    const { assert!(MAX_RUST_OUTPUT_TREE_ENTRIES > 0) };
    let mut directories = Vec::with_capacity(1);
    directories.push(directory.to_path_buf());
    debug_assert_eq!(directories.len(), 1);
    let mut visited_entries = 0usize;

    while let Some(current_directory) = directories.pop() {
        let entries = fs::read_dir(&current_directory).map_err(|err| {
            RunError::Internal(format!("reading Rust unit output {}: {err}", current_directory.display()))
        })?;
        for entry in entries {
            visited_entries = visited_entries
                .checked_add(1)
                .ok_or_else(|| RunError::Internal("Rust unit output entry count overflowed".to_string()))?;
            if visited_entries > MAX_RUST_OUTPUT_TREE_ENTRIES {
                return Err(RunError::Internal(format!(
                    "Rust unit output tree exceeds {MAX_RUST_OUTPUT_TREE_ENTRIES} entries"
                )));
            }
            let entry = entry.map_err(|err| {
                RunError::Internal(format!("reading Rust unit output {}: {err}", current_directory.display()))
            })?;
            let file_type = entry.file_type().map_err(|err| {
                RunError::Internal(format!("reading Rust unit output metadata {}: {err}", entry.path().display()))
            })?;
            if file_type.is_dir() {
                directories.push(entry.path());
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    debug_assert!(visited_entries <= MAX_RUST_OUTPUT_TREE_ENTRIES);
    Ok(())
}

pub(super) fn digest_artifact_path(path: &Path) -> Result<RustExecutionArtifactDigest, RunError> {
    digest_artifact_path_with_receipt_path(path, normalize_path_string(path))
}

pub(super) fn digest_artifact_path_with_receipt_path(
    path: &Path,
    receipt_path: String,
) -> Result<RustExecutionArtifactDigest, RunError> {
    let mut file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("reading artifact {}: {err}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|err| RunError::Internal(format!("reading artifact {}: {err}", path.display())))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(RustExecutionArtifactDigest {
        path: receipt_path,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

pub(super) fn safe_path_component(value: &str) -> String {
    const {
        assert!(SAFE_PATH_COMPONENT_BYTES_MAX > BLAKE3_HEX_CHARS);
        assert!(SAFE_PATH_COMPONENT_BYTES_MAX > BLAKE3_HEX_CHARS + PATH_COMPONENT_DIGEST_SEPARATOR_BYTES);
    }
    let sanitized = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.len() <= SAFE_PATH_COMPONENT_BYTES_MAX {
        return sanitized;
    }

    let prefix_bytes_max = SAFE_PATH_COMPONENT_BYTES_MAX - BLAKE3_HEX_CHARS - PATH_COMPONENT_DIGEST_SEPARATOR_BYTES;
    let digest = blake3::hash(value.as_bytes()).to_hex();
    let bounded = format!("{}-{digest}", &sanitized[..prefix_bytes_max]);
    assert_eq!(bounded.len(), SAFE_PATH_COMPONENT_BYTES_MAX);
    assert!(bounded.is_ascii());
    bounded
}

pub(super) fn tool_exists(tool: &Path) -> bool {
    if tool.components().count() > 1 || tool.is_absolute() {
        return tool.is_file();
    }
    resolve_tool_path(tool).is_some()
}

pub(super) fn resolve_tool_path(tool: impl AsRef<Path>) -> Option<PathBuf> {
    let tool = tool.as_ref();
    if tool.components().count() > 1 || tool.is_absolute() {
        return tool.is_file().then(|| tool.to_path_buf());
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(tool))
        .find(|candidate| candidate.is_file())
}

pub(super) fn redacted_diagnostic(stderr: &[u8]) -> String {
    mantle_rust_plan_core::redacted_diagnostic(stderr)
}

pub(super) fn summarize_unit_graph(unit_graph: Value) -> Result<UnitGraphSummary, RunError> {
    let normalized = normalize_json_value(unit_graph);
    let canonical = serde_json::to_vec(&normalized)
        .map_err(|err| RunError::Internal(format!("canonicalizing unit graph JSON: {err}")))?;
    let unit_count = normalized.get("units").and_then(Value::as_array).map_or(0, Vec::len);
    let root_count = normalized.get("roots").and_then(Value::as_array).map_or(0, Vec::len);
    Ok(UnitGraphSummary {
        unit_count,
        root_count,
        digest_blake3: blake3::hash(&canonical).to_hex().to_string(),
    })
}

enum JsonNormalizeFrame {
    Array {
        remaining: std::vec::IntoIter<Value>,
        normalized: Vec<Value>,
    },
    Object {
        remaining: std::vec::IntoIter<(String, Value)>,
        current_key: String,
        normalized: serde_json::Map<String, Value>,
    },
}

enum JsonNormalizeStep {
    Descend(Value),
    Ascend(Value),
}

enum JsonNormalizeAdvance {
    NextChild { frame: JsonNormalizeFrame, next: Value },
    Completed(Value),
}

fn enter_json_normalize_value(value: Value) -> (Option<JsonNormalizeFrame>, JsonNormalizeStep) {
    match value {
        Value::Array(values) => {
            let count = values.len();
            let mut remaining = values.into_iter();
            if let Some(first) = remaining.next() {
                (
                    Some(JsonNormalizeFrame::Array {
                        remaining,
                        normalized: Vec::with_capacity(count),
                    }),
                    JsonNormalizeStep::Descend(first),
                )
            } else {
                (None, JsonNormalizeStep::Ascend(Value::Array(Vec::new())))
            }
        }
        Value::Object(map) => {
            let count = map.len();
            let mut entries = Vec::with_capacity(count);
            entries.extend(map);
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut remaining = entries.into_iter();
            if let Some((first_key, first_value)) = remaining.next() {
                (
                    Some(JsonNormalizeFrame::Object {
                        remaining,
                        current_key: first_key,
                        normalized: serde_json::Map::with_capacity(count),
                    }),
                    JsonNormalizeStep::Descend(first_value),
                )
            } else {
                (None, JsonNormalizeStep::Ascend(Value::Object(serde_json::Map::new())))
            }
        }
        other => (None, JsonNormalizeStep::Ascend(other)),
    }
}

fn advance_json_normalize_frame(mut frame: JsonNormalizeFrame, child: Value) -> JsonNormalizeAdvance {
    match &mut frame {
        JsonNormalizeFrame::Array { remaining, normalized } => {
            normalized.push(child);
            if let Some(next) = remaining.next() {
                return JsonNormalizeAdvance::NextChild { frame, next };
            }
        }
        JsonNormalizeFrame::Object {
            remaining,
            current_key,
            normalized,
        } => {
            let key = std::mem::take(current_key);
            normalized.insert(key, child);
            if let Some((next_key, next)) = remaining.next() {
                *current_key = next_key;
                return JsonNormalizeAdvance::NextChild { frame, next };
            }
        }
    }
    let completed = match frame {
        JsonNormalizeFrame::Array { normalized, .. } => Value::Array(normalized),
        JsonNormalizeFrame::Object { normalized, .. } => Value::Object(normalized),
    };
    JsonNormalizeAdvance::Completed(completed)
}

pub(super) fn normalize_json_value(value: Value) -> Value {
    let mut stack = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut step = JsonNormalizeStep::Descend(value);
    loop {
        step = match step {
            JsonNormalizeStep::Descend(current) => {
                let (frame, next_step) = enter_json_normalize_value(current);
                if let Some(frame) = frame {
                    stack.push(frame);
                }
                next_step
            }
            JsonNormalizeStep::Ascend(completed) => {
                let Some(frame) = stack.pop() else {
                    return completed;
                };
                match advance_json_normalize_frame(frame, completed) {
                    JsonNormalizeAdvance::NextChild { frame, next } => {
                        stack.push(frame);
                        JsonNormalizeStep::Descend(next)
                    }
                    JsonNormalizeAdvance::Completed(value) => JsonNormalizeStep::Ascend(value),
                }
            }
        };
    }
}

pub(super) fn receipt_hash(receipt: &RustPlanReceipt) -> Result<String, RunError> {
    debug_assert!(receipt.receipt_hash.is_empty());
    mantle_rust_plan_core::hash_legacy_receipt_preimage(receipt).map_err(|error| RunError::Internal(error.to_string()))
}

pub(super) fn sorted_strings(mut strings: Vec<String>) -> Vec<String> {
    strings.sort();
    strings.dedup();
    strings
}

pub(super) fn rustc_artifact_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path)
}

pub(super) fn normalize_path_string(path: &Path) -> String {
    path.components().as_path().to_string_lossy().replace('\\', "/")
}
