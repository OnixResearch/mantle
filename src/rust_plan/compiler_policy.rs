#![forbid(unsafe_code)]

//! Rust compiler policy selection, provider manifest and artifact verification, adapter report
//! validation, and audit fallback handling.

use super::*;

pub(crate) fn rust_compiler_policy_selection(
    mode: &str,
    provider_manifest: Option<PathBuf>,
    expected_provider_manifest_digest: Option<String>,
) -> Result<RustCompilerPolicySelection, RunError> {
    let mode = RustCompilerPolicyMode::parse(mode)?;
    if mode.is_plain() {
        return Ok(RustCompilerPolicySelection {
            mode,
            provider_manifest: None,
            expected_provider_manifest_digest: None,
        });
    }
    Ok(RustCompilerPolicySelection {
        mode,
        provider_manifest,
        expected_provider_manifest_digest,
    })
}

pub(super) fn resolve_compiler_policy_invocation(
    selection: &RustCompilerPolicySelection,
    rustc: &Path,
    output_root: &Path,
    unit: &RustUnitDerivationSummary,
    toolchain: &RustToolchainIdentity,
) -> Result<Result<Option<RustCompilerPolicyInvocation>, RustCompilerPolicyResolutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if selection.mode.is_plain() {
        return Ok(Ok(None));
    }
    let Some(manifest_path) = selection.provider_manifest.as_ref() else {
        return Ok(Err(compiler_policy_resolution_blocker(CompilerPolicyResolutionBlockerInputs {
            selection,
            class: "compiler-policy-missing-provider-manifest",
            message: "compiler-policy mode requires a provider manifest",
        })?));
    };
    let manifest_bytes = match fs::read(manifest_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(Err(compiler_policy_resolution_blocker(CompilerPolicyResolutionBlockerInputs {
                selection,
                class: "compiler-policy-missing-provider-manifest",
                message: &format!("reading compiler-policy provider manifest {}: {err}", manifest_path.display()),
            })?));
        }
    };
    let manifest_digest = compiler_policy_digest_bytes(&manifest_bytes);
    if let Some(expected_digest) = &selection.expected_provider_manifest_digest {
        let Some(expected_digest) = normalize_compiler_policy_digest(expected_digest) else {
            return Ok(Err(compiler_policy_resolution_blocker(CompilerPolicyResolutionBlockerInputs {
                selection,
                class: "compiler-policy-invalid-provider-manifest-digest",
                message: "expected compiler-policy provider manifest digest must be b3:<64 lowercase hex> or raw 64 lowercase hex",
            })?));
        };
        if expected_digest != manifest_digest {
            return Ok(Err(compiler_policy_resolution_blocker(CompilerPolicyResolutionBlockerInputs {
                selection,
                class: "compiler-policy-provider-manifest-digest-mismatch",
                message: "compiler-policy provider manifest digest does not match the operator-selected digest",
            })?));
        }
    }
    let manifest = match serde_json::from_slice::<RustCompilerPolicyProviderManifest>(&manifest_bytes) {
        Ok(manifest) => manifest,
        Err(err) => {
            return Ok(Err(compiler_policy_resolution_blocker(CompilerPolicyResolutionBlockerInputs {
                selection,
                class: "compiler-policy-invalid-provider-manifest",
                message: &format!("parsing compiler-policy provider manifest {}: {err}", manifest_path.display()),
            })?));
        }
    };
    match validate_compiler_policy_manifest(selection.mode, rustc, toolchain, &manifest, &manifest_digest)? {
        Ok(identity) => {
            let policy_output_path = compiler_policy_report_path(output_root, unit);
            Ok(Ok(Some(RustCompilerPolicyInvocation {
                executable: PathBuf::from(&manifest.driver.path),
                environment: manifest.required_environment,
                report_path: policy_output_path,
                receipt: compiler_policy_receipt(identity, COMPILER_POLICY_STATUS_NOT_RUN, None),
            })))
        }
        Err(blocker) => Ok(Err(blocker)),
    }
}

#[derive(Debug, Clone)]
pub(super) struct RustCompilerPolicyResolutionBlocker {
    pub(super) receipt: RustCompilerPolicyExecutionReceipt,
    pub(super) blocker: RustUnitExecutionBlocker,
}

pub(super) fn compiler_policy_manifest_compatibility_blocker(
    mode: RustCompilerPolicyMode,
    rustc: &Path,
    toolchain: &RustToolchainIdentity,
    manifest: &RustCompilerPolicyProviderManifest,
    manifest_digest: &str,
) -> Result<Option<RustCompilerPolicyResolutionBlocker>, RunError> {
    debug_assert!(!manifest_digest.is_empty());
    debug_assert!(!rustc.as_os_str().is_empty());
    if manifest.provider.is_empty() || manifest.profile.is_empty() || manifest.adapter_kind.is_empty() {
        return compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode,
            manifest,
            provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
            class: "compiler-policy-invalid-provider-manifest",
            message: "compiler-policy provider, profile, and adapter kind must be non-empty",
        })
        .map(Some);
    }
    if manifest.compatible_rustc.version_verbose != toolchain.version_verbose {
        return compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode,
            manifest,
            provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
            class: "compiler-policy-toolchain-mismatch",
            message: "compiler-policy provider manifest was produced for a different rustc -vV identity",
        })
        .map(Some);
    }
    if let Some(expected_digest) = &manifest.compatible_rustc.executable_blake3
        && let Some(actual_digest) = readable_path_digest(rustc)?
        && normalize_compiler_policy_digest(expected_digest).as_deref() != Some(actual_digest.as_str())
    {
        return compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode,
            manifest,
            provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
            class: "compiler-policy-toolchain-mismatch",
            message: "compiler-policy provider manifest rustc executable digest does not match selected rustc",
        })
        .map(Some);
    }
    Ok(None)
}

pub(super) struct CompilerPolicyArtifactVerificationInputs<'a> {
    pub(super) mode: RustCompilerPolicyMode,
    pub(super) manifest: &'a RustCompilerPolicyProviderManifest,
    pub(super) manifest_digest: &'a str,
    pub(super) field: &'a str,
    pub(super) artifact: &'a RustCompilerPolicyManifestArtifact,
}

pub(super) fn verified_compiler_policy_artifact(
    inputs: CompilerPolicyArtifactVerificationInputs<'_>,
) -> Result<Result<String, RustCompilerPolicyResolutionBlocker>, RunError> {
    match verify_compiler_policy_artifact(inputs.field, inputs.artifact) {
        Ok(digest) => Ok(Ok(digest)),
        Err(blocker) => compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode: inputs.mode,
            manifest: inputs.manifest,
            provider_manifest_digest_blake3: Some(inputs.manifest_digest.to_string()),
            class: &blocker.class,
            message: &blocker.message,
        })
        .map(Err),
    }
}

pub(super) struct CompilerPolicyArtifactDigests {
    pub(super) driver: String,
    pub(super) lint_library: String,
    pub(super) config: String,
    pub(super) standards_policy: Option<String>,
}

pub(super) fn compiler_policy_artifact_digests(
    mode: RustCompilerPolicyMode,
    manifest: &RustCompilerPolicyProviderManifest,
    manifest_digest: &str,
) -> Result<Result<CompilerPolicyArtifactDigests, RustCompilerPolicyResolutionBlocker>, RunError> {
    debug_assert!(!manifest_digest.is_empty());
    debug_assert!(!manifest.provider.is_empty());
    let verify = |field, artifact| {
        verified_compiler_policy_artifact(CompilerPolicyArtifactVerificationInputs {
            mode,
            manifest,
            manifest_digest,
            field,
            artifact,
        })
    };
    let driver = match verify("driver", &manifest.driver)? {
        Ok(digest) => digest,
        Err(blocker) => return Ok(Err(blocker)),
    };
    let lint_library = match verify("lint_library", &manifest.lint_library)? {
        Ok(digest) => digest,
        Err(blocker) => return Ok(Err(blocker)),
    };
    let config = match verify("config", &manifest.config)? {
        Ok(digest) => digest,
        Err(blocker) => return Ok(Err(blocker)),
    };
    let standards_policy = match &manifest.standards_policy {
        Some(artifact) => match verify("standards_policy", artifact)? {
            Ok(digest) => Some(digest),
            Err(blocker) => return Ok(Err(blocker)),
        },
        None if mode == RustCompilerPolicyMode::Required => {
            let blocker = compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
                mode,
                manifest,
                provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
                class: "compiler-policy-missing-standards-policy",
                message: "required compiler-policy mode requires a declared standards policy artifact",
            })?;
            return Ok(Err(blocker));
        }
        None => None,
    };
    Ok(Ok(CompilerPolicyArtifactDigests {
        driver,
        lint_library,
        config,
        standards_policy,
    }))
}

pub(super) fn validate_compiler_policy_manifest(
    mode: RustCompilerPolicyMode,
    rustc: &Path,
    toolchain: &RustToolchainIdentity,
    manifest: &RustCompilerPolicyProviderManifest,
    manifest_digest: &str,
) -> Result<Result<RustCompilerPolicyIdentity, RustCompilerPolicyResolutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if let Some(blocker) =
        compiler_policy_manifest_compatibility_blocker(mode, rustc, toolchain, manifest, manifest_digest)?
    {
        return Ok(Err(blocker));
    }
    let artifact_digests = match compiler_policy_artifact_digests(mode, manifest, manifest_digest)? {
        Ok(digests) => digests,
        Err(blocker) => return Ok(Err(blocker)),
    };
    if manifest.claims.is_empty() {
        return Ok(Err(compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode,
            manifest,
            provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
            class: "compiler-policy-invalid-provider-manifest",
            message: "compiler-policy provider manifest must declare bounded claims",
        })?));
    }
    if !manifest.non_claims.iter().any(|claim| claim == "program-correctness") {
        return Ok(Err(compiler_policy_resolution_blocker_for_manifest(CompilerPolicyManifestBlockerInputs {
            mode,
            manifest,
            provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
            class: "compiler-policy-invalid-provider-manifest",
            message: "compiler-policy provider manifest must explicitly avoid program-correctness claims",
        })?));
    }
    let adapter_environment_digest_blake3 = rust_derivation_env_digest(&manifest.required_environment)?;
    Ok(Ok(RustCompilerPolicyIdentity {
        mode: mode.as_str().to_string(),
        provider: manifest.provider.clone(),
        profile: manifest.profile.clone(),
        adapter_kind: manifest.adapter_kind.clone(),
        provider_manifest_digest_blake3: Some(manifest_digest.to_string()),
        driver_digest_blake3: Some(artifact_digests.driver),
        lint_library_digest_blake3: Some(artifact_digests.lint_library),
        config_digest_blake3: Some(artifact_digests.config),
        standards_policy_digest_blake3: artifact_digests.standards_policy,
        adapter_executable: normalize_path_string(Path::new(&manifest.driver.path)),
        adapter_environment_digest_blake3,
    }))
}

pub(super) fn verify_compiler_policy_artifact(
    field: &str,
    artifact: &RustCompilerPolicyManifestArtifact,
) -> Result<String, RustUnitExecutionBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some(declared_digest) = normalize_compiler_policy_digest(&artifact.blake3) else {
        return Err(RustUnitExecutionBlocker {
            class: "compiler-policy-invalid-digest".to_string(),
            message: format!("compiler-policy {field} digest must be b3:<64 lowercase hex> or raw 64 lowercase hex"),
        });
    };
    let path = Path::new(&artifact.path);
    let actual_digest = compiler_policy_digest_path(path).map_err(|err| RustUnitExecutionBlocker {
        class: "compiler-policy-missing-material".to_string(),
        message: format!("reading compiler-policy {field} artifact {}: {err}", path.display()),
    })?;
    if actual_digest != declared_digest {
        return Err(RustUnitExecutionBlocker {
            class: "compiler-policy-digest-mismatch".to_string(),
            message: format!("compiler-policy {field} artifact digest does not match provider manifest"),
        });
    }
    Ok(actual_digest)
}

pub(super) fn readable_path_digest(path: &Path) -> Result<Option<String>, RunError> {
    match compiler_policy_digest_path(path) {
        Ok(digest) => Ok(Some(digest)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(RunError::Internal(format!("reading {} for compiler-policy digest: {err}", path.display()))),
    }
}

pub(super) struct CompilerPolicyResolutionBlockerInputs<'a> {
    pub(super) selection: &'a RustCompilerPolicySelection,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn compiler_policy_resolution_blocker(
    inputs: CompilerPolicyResolutionBlockerInputs<'_>,
) -> Result<RustCompilerPolicyResolutionBlocker, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let CompilerPolicyResolutionBlockerInputs {
        selection,
        class,
        message,
    } = inputs;
    let adapter_executable = selection
        .provider_manifest
        .as_deref()
        .map(normalize_path_string)
        .unwrap_or_else(|| "unresolved".to_string());
    let identity = RustCompilerPolicyIdentity {
        mode: selection.mode.as_str().to_string(),
        provider: "unresolved".to_string(),
        profile: "unresolved".to_string(),
        adapter_kind: "unresolved".to_string(),
        provider_manifest_digest_blake3: None,
        driver_digest_blake3: None,
        lint_library_digest_blake3: None,
        config_digest_blake3: None,
        standards_policy_digest_blake3: None,
        adapter_executable,
        adapter_environment_digest_blake3: rust_derivation_env_digest(&BTreeMap::new())?,
    };
    Ok(RustCompilerPolicyResolutionBlocker {
        receipt: compiler_policy_receipt(identity, COMPILER_POLICY_STATUS_NOT_RUN, None),
        blocker: RustUnitExecutionBlocker {
            class: class.to_string(),
            message: message.to_string(),
        },
    })
}

pub(super) struct CompilerPolicyManifestBlockerInputs<'a> {
    pub(super) mode: RustCompilerPolicyMode,
    pub(super) manifest: &'a RustCompilerPolicyProviderManifest,
    pub(super) provider_manifest_digest_blake3: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn compiler_policy_resolution_blocker_for_manifest(
    inputs: CompilerPolicyManifestBlockerInputs<'_>,
) -> Result<RustCompilerPolicyResolutionBlocker, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let CompilerPolicyManifestBlockerInputs {
        mode,
        manifest,
        provider_manifest_digest_blake3,
        class,
        message,
    } = inputs;
    let identity = RustCompilerPolicyIdentity {
        mode: mode.as_str().to_string(),
        provider: empty_to_unresolved(&manifest.provider),
        profile: empty_to_unresolved(&manifest.profile),
        adapter_kind: empty_to_unresolved(&manifest.adapter_kind),
        provider_manifest_digest_blake3,
        driver_digest_blake3: normalize_compiler_policy_digest(&manifest.driver.blake3),
        lint_library_digest_blake3: normalize_compiler_policy_digest(&manifest.lint_library.blake3),
        config_digest_blake3: normalize_compiler_policy_digest(&manifest.config.blake3),
        standards_policy_digest_blake3: manifest
            .standards_policy
            .as_ref()
            .and_then(|artifact| normalize_compiler_policy_digest(&artifact.blake3)),
        adapter_executable: normalize_path_string(Path::new(&manifest.driver.path)),
        adapter_environment_digest_blake3: rust_derivation_env_digest(&manifest.required_environment)?,
    };
    Ok(RustCompilerPolicyResolutionBlocker {
        receipt: compiler_policy_receipt(identity, COMPILER_POLICY_STATUS_NOT_RUN, None),
        blocker: RustUnitExecutionBlocker {
            class: class.to_string(),
            message: message.to_string(),
        },
    })
}

pub(super) fn empty_to_unresolved(value: &str) -> String {
    if value.is_empty() {
        return "unresolved".to_string();
    }
    value.to_string()
}

pub(super) fn compiler_policy_receipt(
    identity: RustCompilerPolicyIdentity,
    invocation_status: &str,
    waiver_summary: Option<RustCompilerPolicyWaiverSummary>,
) -> RustCompilerPolicyExecutionReceipt {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let compliance_claim = if invocation_status == COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN
        || invocation_status == COMPILER_POLICY_STATUS_NOT_RUN
    {
        COMPILER_POLICY_CLAIM_NO_COMPLIANCE.to_string()
    } else {
        COMPILER_POLICY_CLAIM_CONFIGURED_PROFILE.to_string()
    };
    let standards_gate = identity.standards_policy_digest_blake3.as_ref().map(|policy_digest_blake3| {
        RustCompilerPolicyStandardsGateReceipt {
            scope: COMPILER_POLICY_STANDARDS_SCOPE_UNIT_SOURCE.to_string(),
            policy_digest_blake3: policy_digest_blake3.clone(),
            status: COMPILER_POLICY_STANDARDS_STATUS_ARTIFACT_VERIFIED.to_string(),
            waiver_summary: None,
        }
    });
    RustCompilerPolicyExecutionReceipt {
        identity,
        invocation_status: invocation_status.to_string(),
        compliance_claim,
        non_claims: COMPILER_POLICY_NON_CLAIMS.iter().map(|claim| (*claim).to_string()).collect(),
        standards_gate,
        waiver_summary,
    }
}

pub(super) fn compiler_policy_receipt_with_status(
    mut receipt: RustCompilerPolicyExecutionReceipt,
    invocation_status: &str,
) -> RustCompilerPolicyExecutionReceipt {
    receipt.invocation_status = invocation_status.to_string();
    receipt.compliance_claim = if invocation_status == COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN
        || invocation_status == COMPILER_POLICY_STATUS_NOT_RUN
    {
        COMPILER_POLICY_CLAIM_NO_COMPLIANCE.to_string()
    } else {
        COMPILER_POLICY_CLAIM_CONFIGURED_PROFILE.to_string()
    };
    receipt
}

pub(super) fn compiler_policy_receipt_from_report(
    invocation: &RustCompilerPolicyInvocation,
    invocation_status: &str,
    fail_closed: bool,
) -> Result<Result<RustCompilerPolicyExecutionReceipt, RustUnitExecutionBlocker>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut receipt = compiler_policy_receipt_with_status(invocation.receipt.clone(), invocation_status);
    if !invocation.report_path.exists() {
        return Ok(Ok(receipt));
    }
    let bytes = fs::read(&invocation.report_path).map_err(|err| {
        RunError::Internal(format!(
            "reading compiler-policy adapter report {}: {err}",
            invocation.report_path.display()
        ))
    })?;
    let policy_evidence = match serde_json::from_slice::<RustCompilerPolicyAdapterReport>(&bytes) {
        Ok(policy_evidence) => policy_evidence,
        Err(err) if fail_closed => {
            return Ok(Err(RustUnitExecutionBlocker {
                class: "compiler-policy-invalid-adapter-report".to_string(),
                message: format!("compiler-policy adapter report is not valid JSON: {err}"),
            }));
        }
        Err(_err) => return Ok(Ok(receipt)),
    };
    if let Some(waiver_summary) = policy_evidence.waiver_summary {
        receipt.waiver_summary = Some(waiver_summary);
    }
    if let Some(standards_gate) = policy_evidence.standards_gate {
        receipt.standards_gate = Some(standards_gate);
    }
    Ok(Ok(receipt))
}

pub(super) fn compiler_policy_report_path(output_root: &Path, unit: &RustUnitDerivationSummary) -> PathBuf {
    output_root
        .join(COMPILER_POLICY_REPORT_DIR)
        .join(format!("{}.json", safe_path_component(&unit.unit_id)))
}

pub(super) fn normalize_compiler_policy_digest(value: &str) -> Option<String> {
    let hex = value.strip_prefix(COMPILER_POLICY_DIGEST_PREFIX).unwrap_or(value);
    if hex.len() != BLAKE3_HEX_CHARS {
        return None;
    }
    if !hex.chars().all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()) {
        return None;
    }
    Some(format!("{COMPILER_POLICY_DIGEST_PREFIX}{hex}"))
}

pub(super) fn compiler_policy_digest_bytes(bytes: &[u8]) -> String {
    format!("{COMPILER_POLICY_DIGEST_PREFIX}{}", blake3::hash(bytes).to_hex())
}

pub(super) fn compiler_policy_digest_path(path: &Path) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{COMPILER_POLICY_DIGEST_PREFIX}{}", hasher.finalize().to_hex()))
}

pub(super) fn prepare_unit_output_dir(unit_output_dir: &Path) -> Result<(), RunError> {
    if unit_output_dir.exists() {
        fs::remove_dir_all(unit_output_dir).map_err(|err| {
            RunError::Internal(format!("removing prior Rust unit output {}: {err}", unit_output_dir.display()))
        })?;
    }
    fs::create_dir_all(unit_output_dir)
        .map_err(|err| RunError::Internal(format!("creating Rust unit output {}: {err}", unit_output_dir.display())))
}

pub(super) struct CompilerPolicyBlockedReceiptInputs<'a> {
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) toolchain: RustToolchainIdentity,
    pub(super) environment_digest_blake3: String,
    pub(super) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) compiler_policy: RustCompilerPolicyExecutionReceipt,
    pub(super) blocker: RustUnitExecutionBlocker,
}

pub(super) fn compiler_policy_blocked_execution_receipt(
    inputs: CompilerPolicyBlockedReceiptInputs<'_>,
) -> Result<RustUnitExecutionReceipt, RunError> {
    finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: inputs.unit,
        execution_status: "blocked",
        rebuild_reason: "not-run-compiler-policy-blocker",
        toolchain: inputs.toolchain,
        environment_digest_blake3: inputs.environment_digest_blake3,
        dependency_artifact_digests: inputs.dependency_artifact_digests,
        host_artifact_digests: inputs.host_artifact_digests,
        output_artifact_digests: Vec::new(),
        compiler_policy: Some(inputs.compiler_policy),
        blocker: Some(inputs.blocker),
    })
}

pub(super) struct RustUnitExecutionInputs {
    pub(super) output_dir: PathBuf,
    pub(super) toolchain: RustToolchainIdentity,
    pub(super) environment_digest_blake3: String,
    pub(super) dependency_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) host_artifact_digests: Vec<RustExecutionArtifactDigest>,
    pub(super) compiler_policy_invocation: Option<RustCompilerPolicyInvocation>,
    pub(super) compiler_policy_receipt: Option<RustCompilerPolicyExecutionReceipt>,
    pub(super) local_cache_action: Option<RustUnitAction>,
    pub(super) local_cache_report: Option<RustCacheReport>,
    pub(super) shared_cache_report: Option<SharedRustCacheReport>,
}

pub(super) type RequiredExecutionArtifactDigests =
    Result<(Vec<RustExecutionArtifactDigest>, Vec<RustExecutionArtifactDigest>), RustUnitExecutionBlocker>;

pub(super) fn required_execution_artifact_digests(
    unit: &RustUnitDerivationSummary,
) -> Result<RequiredExecutionArtifactDigests, RunError> {
    let dependency_paths =
        unit.dependency_artifacts.iter().map(|artifact| artifact.artifact.as_str()).collect::<Vec<_>>();
    let dependency_digests = match artifact_digests(&dependency_paths, "missing-dependency-artifact")? {
        Ok(digests) => digests,
        Err(blocker) => return Ok(Err(blocker)),
    };
    let host_paths = unit.consumed_host_artifacts.iter().map(|artifact| artifact.artifact.as_str()).collect::<Vec<_>>();
    let host_digests = match artifact_digests(&host_paths, "missing-host-artifact")? {
        Ok(digests) => digests,
        Err(blocker) => return Ok(Err(blocker)),
    };
    Ok(Ok((dependency_digests, host_digests)))
}

fn validate_wait_diagnostics_options(options: &RustUnitExecutionOptions) -> Result<(), RunError> {
    if options.wait_diagnostics.is_some() && !options.compiler_policy.mode.is_plain() {
        return Err(RunError::Build(
            "native wait diagnostics require direct admitted rustc execution, not compiler-policy adapters".into(),
        ));
    }
    if let Some(runtime) = &options.wait_diagnostics {
        let runtime = runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if runtime.compiler_path != options.rustc {
            return Err(RunError::Build("native wait compiler differs from its admitted content pin".into()));
        }
    }
    Ok(())
}

fn blocked_unit_execution_receipt(
    unit: &RustUnitDerivationSummary,
    class: &str,
    message: &str,
) -> Result<RustUnitExecutionReceipt, RunError> {
    blocked_execution_receipt(BlockedExecutionReceiptInputs {
        unit: Some(unit),
        class,
        message,
    })
}

fn validate_rust_unit_execution_prerequisites(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
) -> Result<Result<RustToolchainIdentity, RustUnitExecutionReceipt>, RunError> {
    if unit.derivation.builder != "rustc" {
        return blocked_unit_execution_receipt(
            unit,
            "unsupported-builder",
            "only rustc-backed Rust unit derivations are supported by this execution rail",
        )
        .map(Err);
    }
    if !tool_exists(&options.rustc) {
        let message = format!("rustc tool is not available: {}", options.rustc.display());
        return blocked_unit_execution_receipt(unit, "missing-toolchain", &message).map(Err);
    }
    let toolchain = match rustc_toolchain_identity(&options.rustc)? {
        Ok(identity) => identity,
        Err(blocker) => return blocked_unit_execution_receipt(unit, &blocker.class, &blocker.message).map(Err),
    };
    let source_path = rustc_materialized_source_path(&unit.derivation.args).ok_or_else(|| {
        RunError::Internal(format!("unit {} lacks a rustc source path in reviewable args", unit.unit_id))
    })?;
    if !source_path.is_file() {
        let message = format!("declared Rust source is not readable: {}", source_path.display());
        return blocked_unit_execution_receipt(unit, "missing-source-material", &message).map(Err);
    }
    if unit.derivation.outputs.is_empty() {
        return blocked_unit_execution_receipt(
            unit,
            "missing-declared-output",
            "unit derivation does not declare any output artifact paths",
        )
        .map(Err);
    }
    Ok(Ok(toolchain))
}

pub(super) fn prepare_rust_unit_execution_inputs(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
) -> Result<Result<RustUnitExecutionInputs, RustUnitExecutionReceipt>, RunError> {
    const { assert!(RECEIPT_SCHEMA_VERSION > 0) };
    debug_assert!(!options.rustc.as_os_str().is_empty());
    debug_assert!(!unit.unit_id.is_empty());
    validate_wait_diagnostics_options(options)?;
    let toolchain = match validate_rust_unit_execution_prerequisites(unit, options)? {
        Ok(toolchain) => toolchain,
        Err(receipt) => return Ok(Err(receipt)),
    };
    let (dependency_artifact_digests, host_artifact_digests) = match required_execution_artifact_digests(unit)? {
        Ok(digests) => digests,
        Err(blocker) => return blocked_unit_execution_receipt(unit, &blocker.class, &blocker.message).map(Err),
    };
    Ok(Ok(RustUnitExecutionInputs {
        output_dir: options.output_root.join(safe_path_component(&unit.unit_id)),
        toolchain,
        environment_digest_blake3: rust_derivation_env_digest(&unit.derivation.env)?,
        dependency_artifact_digests,
        host_artifact_digests,
        compiler_policy_invocation: None,
        compiler_policy_receipt: None,
        local_cache_action: None,
        local_cache_report: None,
        shared_cache_report: None,
    }))
}

pub(super) fn apply_rust_unit_compiler_policy(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<Option<RustUnitExecutionReceipt>, RunError> {
    debug_assert!(inputs.compiler_policy_invocation.is_none());
    debug_assert!(inputs.compiler_policy_receipt.is_none());
    let resolution = resolve_compiler_policy_invocation(
        &options.compiler_policy,
        &options.rustc,
        &options.output_root,
        unit,
        &inputs.toolchain,
    )?;
    match resolution {
        Ok(invocation) => {
            inputs.compiler_policy_receipt = invocation.as_ref().map(|policy| policy.receipt.clone());
            inputs.compiler_policy_invocation = invocation;
            Ok(None)
        }
        Err(policy_blocker) if options.compiler_policy.mode == RustCompilerPolicyMode::Audit => {
            inputs.compiler_policy_receipt = Some(compiler_policy_receipt_with_status(
                policy_blocker.receipt,
                COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN,
            ));
            Ok(None)
        }
        Err(policy_blocker) => compiler_policy_blocked_execution_receipt(CompilerPolicyBlockedReceiptInputs {
            unit,
            toolchain: inputs.toolchain.clone(),
            environment_digest_blake3: inputs.environment_digest_blake3.clone(),
            dependency_artifact_digests: inputs.dependency_artifact_digests.clone(),
            host_artifact_digests: inputs.host_artifact_digests.clone(),
            compiler_policy: policy_blocker.receipt,
            blocker: policy_blocker.blocker,
        })
        .map(Some),
    }
}

pub(super) fn observed_compiler_attempt(
    effect: mantle_rust_plan_core::ResolvedUnitEffect,
    output: &std::process::Output,
    receipt: Option<&RustUnitExecutionReceipt>,
    output_dir: &Path,
) -> Result<(mantle_rust_plan_app::ProcessAttempt, mantle_rust_plan_core::Blake3Digest), RunError> {
    let output_identities = if output.status.success() {
        let artifacts = if let Some(receipt) = receipt.filter(|receipt| !receipt.output_artifact_digests.is_empty()) {
            Cow::Borrowed(receipt.output_artifact_digests.as_slice())
        } else {
            Cow::Owned(digest_output_artifacts(output_dir)?)
        };
        if artifacts.is_empty() {
            Vec::new()
        } else {
            let digest = mantle_rust_plan_core::hash_legacy_receipt_preimage(&artifacts)
                .map_err(|error| RunError::Internal(error.to_string()))?;
            effect.facts.expected_outputs.iter().map(|name| (name.clone(), digest.clone())).collect()
        }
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
    let identity = mantle_rust_plan_core::classify_resolved_process_observation(&effect, &observation)
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.message)))?;
    Ok((mantle_rust_plan_app::ProcessAttempt { effect, observation }, identity))
}
pub(super) type RustCompilerAuditFallback = (mantle_rust_plan_core::ResolvedUnitEffect, std::process::Output);

pub(super) struct FailedRustCompilerExecutionInputs<'a> {
    pub(super) unit: &'a RustUnitDerivationSummary,
    pub(super) options: &'a RustUnitExecutionOptions,
    pub(super) inputs: &'a mut RustUnitExecutionInputs,
    pub(super) planned: &'a mantle_rust_plan_core::ExistingUnitEffect,
    pub(super) prior: &'a mantle_rust_plan_app::ProcessAttempt,
    pub(super) prior_identity: mantle_rust_plan_core::Blake3Digest,
    pub(super) output: &'a std::process::Output,
}

fn failed_compiler_policy_receipt(
    unit: &RustUnitDerivationSummary,
    inputs: &RustUnitExecutionInputs,
    compiler_policy: Option<RustCompilerPolicyExecutionReceipt>,
    stderr: &[u8],
) -> Result<RustUnitExecutionReceipt, RunError> {
    let diagnostic = redacted_diagnostic(stderr);
    failed_execution_receipt(FailedExecutionReceiptInputs {
        unit,
        toolchain: inputs.toolchain.clone(),
        dependency_artifact_digests: inputs.dependency_artifact_digests.clone(),
        host_artifact_digests: inputs.host_artifact_digests.clone(),
        compiler_policy,
        diagnostic: &diagnostic,
    })
}

fn execute_audit_fallback(
    request: FailedRustCompilerExecutionInputs<'_>,
    invocation_receipt: RustCompilerPolicyExecutionReceipt,
) -> Result<(Option<RustUnitExecutionReceipt>, Option<RustCompilerAuditFallback>), RunError> {
    let mut facts = request.prior.effect.facts.clone();
    if facts.arguments.first() != Some(&rust_process_word(request.options.rustc.as_os_str())) {
        return blocked_unit_execution_receipt(
            request.unit,
            "audit-fallback-compiler",
            "admitted compiler-policy invocation does not contain its selected rustc executable",
        )
        .map(|receipt| (Some(receipt), None));
    }
    facts.arguments.remove(0);
    facts.executable = rust_process_word(request.options.rustc.as_os_str());
    facts.environment = rust_topology_child_env(
        &request.unit.derivation.env,
        std::env::var_os(RUST_TOPOLOGY_TOOL_PATH_ENV),
        &inherited_rust_topology_compile_env(),
    )
    .into_iter()
    .map(|(name, value)| (name, rust_process_word(&value)))
    .collect();
    facts.attempt = 1;
    facts.prior_attempt_identity = Some(request.prior_identity);
    let fallback = match mantle_rust_plan_core::admit_resolved_unit_effect(
        request.planned,
        facts,
        Some(&request.prior.observation),
    ) {
        Ok(effect) => effect,
        Err(blockers) => {
            let blocker = &blockers[0];
            return blocked_unit_execution_receipt(request.unit, &blocker.code, &blocker.message)
                .map(|receipt| (Some(receipt), None));
        }
    };
    prepare_unit_output_dir(&request.inputs.output_dir)?;
    let fallback_output = execute_admitted_rust_process(&fallback, request.unit, None, request.options)?;
    if !fallback_output.status.success() {
        let policy = request
            .inputs
            .compiler_policy_receipt
            .clone()
            .map(|receipt| compiler_policy_receipt_with_status(receipt, COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN));
        let receipt = failed_compiler_policy_receipt(request.unit, request.inputs, policy, &fallback_output.stderr)?;
        return Ok((Some(receipt), Some((fallback, fallback_output))));
    }
    request.inputs.compiler_policy_receipt =
        Some(compiler_policy_receipt_with_status(invocation_receipt, COMPILER_POLICY_STATUS_AUDIT_FAILED_OPEN));
    Ok((None, Some((fallback, fallback_output))))
}

pub(super) fn failed_rust_compiler_execution(
    request: FailedRustCompilerExecutionInputs<'_>,
) -> Result<(Option<RustUnitExecutionReceipt>, Option<RustCompilerAuditFallback>), RunError> {
    debug_assert!(!request.output.status.success());
    let Some(invocation) = request.inputs.compiler_policy_invocation.as_ref() else {
        return failed_compiler_policy_receipt(
            request.unit,
            request.inputs,
            request.inputs.compiler_policy_receipt.clone(),
            &request.output.stderr,
        )
        .map(|receipt| (Some(receipt), None));
    };
    let invocation_receipt = invocation.receipt.clone();
    if request.options.compiler_policy.mode != RustCompilerPolicyMode::Audit {
        let policy = request
            .inputs
            .compiler_policy_receipt
            .clone()
            .map(|receipt| compiler_policy_receipt_with_status(receipt, COMPILER_POLICY_STATUS_FAILED));
        return failed_compiler_policy_receipt(request.unit, request.inputs, policy, &request.output.stderr)
            .map(|receipt| (Some(receipt), None));
    }
    execute_audit_fallback(request, invocation_receipt)
}

pub(super) fn validate_successful_compiler_policy_report(
    unit: &RustUnitDerivationSummary,
    options: &RustUnitExecutionOptions,
    inputs: &mut RustUnitExecutionInputs,
) -> Result<Option<RustUnitExecutionReceipt>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some(invocation) = inputs.compiler_policy_invocation.as_ref() else {
        return Ok(None);
    };
    match compiler_policy_receipt_from_report(
        invocation,
        COMPILER_POLICY_STATUS_PASSED,
        options.compiler_policy.mode.is_fail_closed(),
    )? {
        Ok(receipt) => {
            inputs.compiler_policy_receipt = Some(receipt);
            Ok(None)
        }
        Err(blocker) => compiler_policy_blocked_execution_receipt(CompilerPolicyBlockedReceiptInputs {
            unit,
            toolchain: inputs.toolchain.clone(),
            environment_digest_blake3: inputs.environment_digest_blake3.clone(),
            dependency_artifact_digests: inputs.dependency_artifact_digests.clone(),
            host_artifact_digests: inputs.host_artifact_digests.clone(),
            compiler_policy: compiler_policy_receipt_with_status(
                invocation.receipt.clone(),
                COMPILER_POLICY_STATUS_FAILED,
            ),
            blocker,
        })
        .map(Some),
    }
}
