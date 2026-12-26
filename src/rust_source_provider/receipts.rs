#![forbid(unsafe_code)]

//! Pure provider receipts, metadata, artifact descriptors, and bootstrap patch-plan builders.

use super::*;

pub(super) fn rustc_stage_provider_source_identities(
    boundary: &RustSourceProviderRustcStageBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    stage_label: &str,
) -> Result<Vec<RustProviderSourceIdentity>, RustSourceProviderError> {
    debug_assert!(boundary.sources.len() <= DIRECTORY_DIGEST_MAX_ENTRIES);
    debug_assert!(!boundary.stage_id.is_empty());
    let mut identities = Vec::with_capacity(boundary.sources.len().saturating_add(1));
    for source in &boundary.sources {
        let acquired = sources.iter().find(|acquired| acquired.id == source.id).ok_or_else(|| {
            RustSourceProviderError::Validate(format!(
                "{stage_label} candidate lacks source acquisition '{}'",
                source.id
            ))
        })?;
        identities.push(RustProviderSourceIdentity {
            id: source.id.clone(),
            kind: source.kind,
            name: source.name.clone(),
            digest_blake3: acquired.extracted_digest_blake3.clone(),
        });
    }
    identities.push(RustProviderSourceIdentity {
        id: format!("{}-bootstrap-provider", boundary.stage_id),
        kind: ToolchainSourceKind::Generated,
        name: "bootstrap-provider-candidate".to_string(),
        digest_blake3: boundary.bootstrap_provider_metadata_digest_blake3.clone(),
    });
    Ok(identities)
}

pub(super) fn rustc_stage1_provider_source_identities(
    boundary: &RustSourceProviderRustcStage1Boundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<Vec<RustProviderSourceIdentity>, RustSourceProviderError> {
    rustc_stage_provider_source_identities(boundary, sources, "rustc stage1")
}

pub(super) fn rustc_stage1_artifact_source_id(
    boundary: &RustSourceProviderRustcStage1Boundary,
) -> Result<String, RustSourceProviderError> {
    Ok(rustc_stage_build_source("rustc stage1", &boundary.stage_id, &boundary.sources)?.id.clone())
}

pub(super) fn rustc_stage1_provider_receipt_artifacts(
    candidate_dir: &Path,
    route: &LoadedRustSourceProviderRoute,
) -> Result<Vec<RustProviderReceiptArtifact>, RustSourceProviderError> {
    Ok(vec![
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Rustc,
            name: "rustc",
            relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Cargo,
            name: "cargo",
            relative_path: PROVIDER_CARGO_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::HostRustlib,
            name: "host-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.host_triple),
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::TargetRustlib,
            name: "target-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.target_triple),
        })?,
    ])
}

pub(super) fn rustc_stage1_provider_receipt(
    boundary: &RustSourceProviderRustcStage1Boundary,
    route: &LoadedRustSourceProviderRoute,
    build: &RustSourceProviderRustcStage1Build,
    sources: &[RustProviderSourceIdentity],
    artifacts: &[RustProviderReceiptArtifact],
) -> Result<RustSourceProviderBuildReceipt, RustSourceProviderError> {
    let patch_plan = rustc_stage1_patch_plan(boundary)?;
    Ok(RustSourceProviderBuildReceipt {
        schema: RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA.to_string(),
        receipt_id: RUSTC_STAGE1_PROVIDER_RECEIPT_ID.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        source_ids: sources.iter().map(|source| source.id.clone()).collect(),
        output_artifacts: artifacts.to_vec(),
        build_steps: rustc_stage1_provider_receipt_steps(boundary, build, &patch_plan)?,
    })
}

pub(super) fn rustc_stage1_provider_receipt_steps(
    boundary: &RustSourceProviderRustcStage1Boundary,
    build: &RustSourceProviderRustcStage1Build,
    patch_plan: &RustBootstrapPatchPlan,
) -> Result<Vec<RustProviderReceiptStep>, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert_eq!(build.stage_id, boundary.stage_id);
    debug_assert!(!patch_plan.operations.is_empty());
    let mut steps = vec![
        RustProviderReceiptStep {
            name: "acquire-rustc-stage1-source".to_string(),
            program: "mantle-rust-source-fetch".to_string(),
            arguments: boundary.source_ids.clone(),
        },
        RustProviderReceiptStep {
            name: "validate-bootstrap-provider".to_string(),
            program: "mantle-provider-validator".to_string(),
            arguments: vec![
                format!("metadata-digest={}", boundary.bootstrap_provider_metadata_digest_blake3),
                format!("policy-digest={}", boundary.bootstrap_provider_policy_digest_blake3),
            ],
        },
        RustProviderReceiptStep {
            name: "run-rustc-stage1".to_string(),
            program: RUSTC_STAGE1_SOURCE_BUILD_SCRIPT.to_string(),
            arguments: vec![
                format!("version={}", boundary.rust_version),
                format!("host={}", boundary.host_triple),
                format!("target={}", boundary.target_triple),
            ],
        },
        RustProviderReceiptStep {
            name: "record-rustc-stage1-products".to_string(),
            program: "mantle-provider-digest".to_string(),
            arguments: vec![
                "rustc".to_string(),
                "cargo".to_string(),
                "host-rustlib".to_string(),
                "target-rustlib".to_string(),
            ],
        },
    ];
    steps.push(stage_construction_identity_receipt_step(
        &build.plan_digest_blake3,
        &build.script_digest_blake3,
        build.parallel_job_count,
        boundary.full_source_context.as_ref(),
    )?);
    steps.push(rust_bootstrap_patch_plan_receipt_step(patch_plan));
    Ok(steps)
}

#[derive(Clone, Copy)]
pub(super) struct RustProviderArtifactsInput<'a> {
    pub(super) receipt_artifacts: &'a [RustProviderReceiptArtifact],
    pub(super) receipt_digest_blake3: &'a str,
    pub(super) artifact_source_id: &'a str,
}

#[derive(Clone, Copy)]
pub(super) struct RustProviderMetadataInput<'a> {
    pub(super) route: &'a LoadedRustSourceProviderRoute,
    pub(super) sources: &'a [RustProviderSourceIdentity],
    pub(super) artifacts: RustProviderArtifactsInput<'a>,
}

pub(super) fn rustc_stage1_provider_metadata(input: RustProviderMetadataInput<'_>) -> RustSourceProviderMetadata {
    RustSourceProviderMetadata {
        schema: crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_SCHEMA.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: input.route.plan.host_triple.clone(),
        target_triple: input.route.plan.target_triple.clone(),
        provenance: RustSourceProviderProvenance {
            source_built: true,
            uses_prebuilt_rust: false,
            build_recipe: RUSTC_STAGE1_PROVIDER_BUILD_RECIPE.to_string(),
        },
        sources: input.sources.to_vec(),
        build_receipts: vec![rustc_stage1_provider_receipt_identity(
            input.artifacts.receipt_digest_blake3,
        )],
        artifacts: rustc_stage1_provider_artifacts(input.artifacts),
    }
}

pub(super) fn rustc_stage1_provider_receipt_identity(receipt_digest_blake3: &str) -> RustProviderBuildReceiptIdentity {
    RustProviderBuildReceiptIdentity {
        id: RUSTC_STAGE1_PROVIDER_RECEIPT_ID.to_string(),
        kind: ToolchainBuildReceiptKind::ExternalAttestedBuild,
        name: RUSTC_STAGE1_PROVIDER_RECEIPT_NAME.to_string(),
        path: RUSTC_STAGE1_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        digest_blake3: receipt_digest_blake3.to_string(),
    }
}

pub(super) fn rustc_stage1_provider_artifacts(input: RustProviderArtifactsInput<'_>) -> Vec<RustProviderArtifact> {
    let mut artifacts: Vec<RustProviderArtifact> = input
        .receipt_artifacts
        .iter()
        .map(|artifact| RustProviderArtifact {
            role: artifact.role,
            name: artifact.name.clone(),
            path: artifact.path.clone(),
            content_digest_blake3: artifact.content_digest_blake3.clone(),
            source_id: input.artifact_source_id.to_string(),
            build_receipt_id: RUSTC_STAGE1_PROVIDER_RECEIPT_ID.to_string(),
        })
        .collect();
    artifacts.push(RustProviderArtifact {
        role: RustProviderRole::ProviderReceipt,
        name: RUSTC_STAGE1_PROVIDER_RECEIPT_NAME.to_string(),
        path: RUSTC_STAGE1_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        content_digest_blake3: input.receipt_digest_blake3.to_string(),
        source_id: input.artifact_source_id.to_string(),
        build_receipt_id: RUSTC_STAGE1_PROVIDER_RECEIPT_ID.to_string(),
    });
    debug_assert_eq!(artifacts.len(), input.receipt_artifacts.len().saturating_add(1));
    debug_assert!(!artifacts.is_empty());
    artifacts
}

pub(super) fn write_rustc_stage1_provider_candidate_manifest(
    boundary: &RustSourceProviderRustcStage1Boundary,
    candidate: &RustSourceProviderStageCandidate,
) -> Result<(), RustSourceProviderError> {
    let manifest = serde_json::json!({
        "schema": RUSTC_STAGE1_PROVIDER_CANDIDATE_SCHEMA,
        "stage_id": boundary.stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "bootstrap_stage_id": boundary.bootstrap_stage_id,
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": boundary.bootstrap_provider_policy_digest_blake3,
        },
        "candidate": candidate,
        "candidate_only": true,
        "final_output_written": false,
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    write_json_pretty(&boundary.provider_candidate_manifest_path, &manifest, "rustc stage1 provider candidate manifest")
}

pub(super) fn rustc_final_provider_source_identities(
    boundary: &RustSourceProviderRustcFinalBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<Vec<RustProviderSourceIdentity>, RustSourceProviderError> {
    rustc_stage_provider_source_identities(boundary, sources, "rustc final")
}

pub(super) fn rustc_final_artifact_source_id(
    boundary: &RustSourceProviderRustcFinalBoundary,
) -> Result<String, RustSourceProviderError> {
    Ok(rustc_stage_build_source("rustc final", &boundary.stage_id, &boundary.sources)?.id.clone())
}

pub(super) fn rustc_final_provider_receipt_artifacts(
    candidate_dir: &Path,
    route: &LoadedRustSourceProviderRoute,
) -> Result<Vec<RustProviderReceiptArtifact>, RustSourceProviderError> {
    Ok(vec![
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Rustc,
            name: "rustc",
            relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Cargo,
            name: "cargo",
            relative_path: PROVIDER_CARGO_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Rustdoc,
            name: "rustdoc",
            relative_path: PROVIDER_RUSTDOC_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::HostRustlib,
            name: "host-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.host_triple),
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::TargetRustlib,
            name: "target-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.target_triple),
        })?,
    ])
}

pub(super) fn rustc_final_provider_receipt(
    boundary: &RustSourceProviderRustcFinalBoundary,
    route: &LoadedRustSourceProviderRoute,
    build: &RustSourceProviderRustcFinalBuild,
    sources: &[RustProviderSourceIdentity],
    artifacts: &[RustProviderReceiptArtifact],
) -> Result<RustSourceProviderBuildReceipt, RustSourceProviderError> {
    let patch_plan = rustc_final_patch_plan(boundary)?;
    Ok(RustSourceProviderBuildReceipt {
        schema: RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA.to_string(),
        receipt_id: RUSTC_FINAL_PROVIDER_RECEIPT_ID.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        source_ids: sources.iter().map(|source| source.id.clone()).collect(),
        output_artifacts: artifacts.to_vec(),
        build_steps: rustc_final_provider_receipt_steps(boundary, build, &patch_plan)?,
    })
}

pub(super) fn rustc_final_provider_receipt_steps(
    boundary: &RustSourceProviderRustcFinalBoundary,
    build: &RustSourceProviderRustcFinalBuild,
    patch_plan: &RustBootstrapPatchPlan,
) -> Result<Vec<RustProviderReceiptStep>, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert_eq!(build.stage_id, boundary.stage_id);
    debug_assert!(!patch_plan.operations.is_empty());
    let mut steps = vec![
        RustProviderReceiptStep {
            name: "acquire-rust-final-source".to_string(),
            program: "mantle-rust-source-fetch".to_string(),
            arguments: boundary.source_ids.clone(),
        },
        RustProviderReceiptStep {
            name: "validate-bootstrap-provider".to_string(),
            program: "mantle-provider-validator".to_string(),
            arguments: vec![
                format!("metadata-digest={}", boundary.bootstrap_provider_metadata_digest_blake3),
                format!("policy-digest={}", boundary.bootstrap_provider_policy_digest_blake3),
            ],
        },
        RustProviderReceiptStep {
            name: "run-rust-final".to_string(),
            program: RUSTC_FINAL_SOURCE_BUILD_SCRIPT.to_string(),
            arguments: vec![
                format!("version={}", boundary.rust_version),
                format!("host={}", boundary.host_triple),
                format!("target={}", boundary.target_triple),
            ],
        },
        RustProviderReceiptStep {
            name: "record-rust-final-products".to_string(),
            program: "mantle-provider-digest".to_string(),
            arguments: vec![
                "rustc".to_string(),
                "cargo".to_string(),
                "rustdoc".to_string(),
                "host-rustlib".to_string(),
                "target-rustlib".to_string(),
            ],
        },
    ];
    steps.push(stage_construction_identity_receipt_step(
        &build.plan_digest_blake3,
        &build.script_digest_blake3,
        build.parallel_job_count,
        boundary.full_source_context.as_ref(),
    )?);
    steps.push(rust_bootstrap_patch_plan_receipt_step(patch_plan));
    Ok(steps)
}

pub(super) fn rustc_final_provider_metadata(input: RustProviderMetadataInput<'_>) -> RustSourceProviderMetadata {
    RustSourceProviderMetadata {
        schema: crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_SCHEMA.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: input.route.plan.host_triple.clone(),
        target_triple: input.route.plan.target_triple.clone(),
        provenance: RustSourceProviderProvenance {
            source_built: true,
            uses_prebuilt_rust: false,
            build_recipe: RUSTC_FINAL_PROVIDER_BUILD_RECIPE.to_string(),
        },
        sources: input.sources.to_vec(),
        build_receipts: vec![rustc_final_provider_receipt_identity(
            input.artifacts.receipt_digest_blake3,
        )],
        artifacts: rustc_final_provider_artifacts(input.artifacts),
    }
}

pub(super) fn rustc_final_provider_receipt_identity(receipt_digest_blake3: &str) -> RustProviderBuildReceiptIdentity {
    RustProviderBuildReceiptIdentity {
        id: RUSTC_FINAL_PROVIDER_RECEIPT_ID.to_string(),
        kind: ToolchainBuildReceiptKind::ExternalAttestedBuild,
        name: RUSTC_FINAL_PROVIDER_RECEIPT_NAME.to_string(),
        path: RUSTC_FINAL_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        digest_blake3: receipt_digest_blake3.to_string(),
    }
}

pub(super) fn rustc_final_provider_artifacts(input: RustProviderArtifactsInput<'_>) -> Vec<RustProviderArtifact> {
    let mut artifacts: Vec<RustProviderArtifact> = input
        .receipt_artifacts
        .iter()
        .map(|artifact| RustProviderArtifact {
            role: artifact.role,
            name: artifact.name.clone(),
            path: artifact.path.clone(),
            content_digest_blake3: artifact.content_digest_blake3.clone(),
            source_id: input.artifact_source_id.to_string(),
            build_receipt_id: RUSTC_FINAL_PROVIDER_RECEIPT_ID.to_string(),
        })
        .collect();
    artifacts.push(RustProviderArtifact {
        role: RustProviderRole::ProviderReceipt,
        name: RUSTC_FINAL_PROVIDER_RECEIPT_NAME.to_string(),
        path: RUSTC_FINAL_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        content_digest_blake3: input.receipt_digest_blake3.to_string(),
        source_id: input.artifact_source_id.to_string(),
        build_receipt_id: RUSTC_FINAL_PROVIDER_RECEIPT_ID.to_string(),
    });
    debug_assert_eq!(artifacts.len(), input.receipt_artifacts.len().saturating_add(1));
    debug_assert!(!artifacts.is_empty());
    artifacts
}

pub(super) fn write_rustc_final_provider_candidate_manifest(
    boundary: &RustSourceProviderRustcFinalBoundary,
    candidate: &RustSourceProviderStageCandidate,
    final_output_written: bool,
) -> Result<(), RustSourceProviderError> {
    debug_assert_eq!(boundary.stage_id, candidate.stage_id);
    debug_assert!(!candidate.metadata_digest_blake3.is_empty());
    let mut manifest = serde_json::json!({
        "schema": RUSTC_FINAL_PROVIDER_CANDIDATE_SCHEMA,
        "stage_id": boundary.stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "bootstrap_stage_id": boundary.bootstrap_stage_id,
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": boundary.bootstrap_provider_policy_digest_blake3,
        },
        "candidate": candidate,
        "candidate_only": !final_output_written,
        "final_output_path": boundary.output_dir.display().to_string(),
        "final_output_written": final_output_written,
    });
    if !final_output_written {
        manifest["next_blocked_reason"] = serde_json::Value::String(RUST_SOURCE_PROVIDER_BLOCKED_REASON.to_string());
    }
    write_json_pretty(&boundary.provider_candidate_manifest_path, &manifest, "rustc final provider candidate manifest")
}

pub(super) fn first_stage_provider_source_identities(
    boundary: &RustSourceProviderFirstStageBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<Vec<RustProviderSourceIdentity>, RustSourceProviderError> {
    let mut identities = Vec::with_capacity(boundary.sources.len());
    for source in &boundary.sources {
        let acquired = sources.iter().find(|acquired| acquired.id == source.id).ok_or_else(|| {
            RustSourceProviderError::Validate(format!("first-stage candidate lacks source acquisition '{}'", source.id))
        })?;
        identities.push(RustProviderSourceIdentity {
            id: source.id.clone(),
            kind: source.kind,
            name: source.name.clone(),
            digest_blake3: acquired.extracted_digest_blake3.clone(),
        });
    }
    Ok(identities)
}

pub(super) fn first_stage_provider_receipt_artifacts(
    candidate_dir: &Path,
    route: &LoadedRustSourceProviderRoute,
) -> Result<Vec<RustProviderReceiptArtifact>, RustSourceProviderError> {
    Ok(vec![
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Rustc,
            name: "rustc",
            relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::Cargo,
            name: "cargo",
            relative_path: PROVIDER_CARGO_RELATIVE_PATH,
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::HostRustlib,
            name: "host-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.host_triple),
        })?,
        provider_receipt_artifact(ProviderReceiptArtifactRequest {
            provider_dir: candidate_dir,
            role: RustProviderRole::TargetRustlib,
            name: "target-rustlib",
            relative_path: &provider_rustlib_relative_path(&route.plan.target_triple),
        })?,
    ])
}

pub(super) struct ProviderReceiptArtifactRequest<'a> {
    provider_dir: &'a Path,
    role: RustProviderRole,
    name: &'a str,
    relative_path: &'a str,
}

pub(super) fn provider_receipt_artifact(
    request: ProviderReceiptArtifactRequest<'_>,
) -> Result<RustProviderReceiptArtifact, RustSourceProviderError> {
    Ok(RustProviderReceiptArtifact {
        role: request.role,
        name: request.name.to_string(),
        path: request.relative_path.to_string(),
        content_digest_blake3: content_digest_blake3(&request.provider_dir.join(request.relative_path))?,
    })
}

pub(super) fn first_stage_provider_receipt(
    boundary: &RustSourceProviderFirstStageBoundary,
    route: &LoadedRustSourceProviderRoute,
    build: &RustSourceProviderFirstStageBuild,
    sources: &[RustProviderSourceIdentity],
    artifacts: &[RustProviderReceiptArtifact],
) -> Result<RustSourceProviderBuildReceipt, RustSourceProviderError> {
    let patch_plan = first_stage_patch_plan(boundary)?;
    Ok(RustSourceProviderBuildReceipt {
        schema: RUST_SOURCE_PROVIDER_RECEIPT_SCHEMA.to_string(),
        receipt_id: FIRST_STAGE_PROVIDER_RECEIPT_ID.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: route.plan.host_triple.clone(),
        target_triple: route.plan.target_triple.clone(),
        source_ids: sources.iter().map(|source| source.id.clone()).collect(),
        output_artifacts: artifacts.to_vec(),
        build_steps: first_stage_provider_receipt_steps(boundary, build, &patch_plan)?,
    })
}

pub(super) fn first_stage_provider_receipt_steps(
    boundary: &RustSourceProviderFirstStageBoundary,
    build: &RustSourceProviderFirstStageBuild,
    patch_plan: &RustBootstrapPatchPlan,
) -> Result<Vec<RustProviderReceiptStep>, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert_eq!(build.stage_id, boundary.stage_id);
    debug_assert!(!patch_plan.operations.is_empty());
    let mut steps = vec![
        RustProviderReceiptStep {
            name: "acquire-first-stage-sources".to_string(),
            program: "mantle-rust-source-fetch".to_string(),
            arguments: boundary.source_ids.clone(),
        },
        RustProviderReceiptStep {
            name: "build-mrustc".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![format!("CXXFLAGS={FIRST_STAGE_CXXFLAGS}")],
        },
        RustProviderReceiptStep {
            name: "build-minicargo".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![
                "-f".to_string(),
                FIRST_STAGE_MINICARGO_MAKEFILE.to_string(),
                FIRST_STAGE_MINICARGO_BINARY.to_string(),
            ],
        },
        RustProviderReceiptStep {
            name: "translate-rustc".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![
                "-f".to_string(),
                FIRST_STAGE_MINICARGO_MAKEFILE.to_string(),
                FIRST_STAGE_TRANSLATED_RUSTC_BINARY.to_string(),
            ],
        },
        RustProviderReceiptStep {
            name: "translate-cargo".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![
                "-f".to_string(),
                FIRST_STAGE_MINICARGO_MAKEFILE.to_string(),
                FIRST_STAGE_TRANSLATED_CARGO_BINARY.to_string(),
            ],
        },
        RustProviderReceiptStep {
            name: "build-rust-host-prefix".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![
                "-C".to_string(),
                FIRST_STAGE_RUN_RUSTC_DIR.to_string(),
                format!("host={}", boundary.host_triple),
            ],
        },
        RustProviderReceiptStep {
            name: "build-rust-target-rustlib".to_string(),
            program: FIRST_STAGE_MAKE_PROGRAM.to_string(),
            arguments: vec![
                "-C".to_string(),
                FIRST_STAGE_RUN_RUSTC_DIR.to_string(),
                format!("target={}", boundary.target_triple),
            ],
        },
    ];
    steps.push(stage_construction_identity_receipt_step(
        &build.plan_digest_blake3,
        &build.script_digest_blake3,
        build.parallel_job_count,
        boundary.full_source_context.as_ref(),
    )?);
    steps.push(rust_bootstrap_patch_plan_receipt_step(patch_plan));
    Ok(steps)
}

pub(super) fn stage_construction_identity_receipt_step(
    plan_digest_blake3: &str,
    script_digest_blake3: &str,
    parallel_job_count: u32,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<RustProviderReceiptStep, RustSourceProviderError> {
    assert_eq!(plan_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
    assert_eq!(script_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
    assert!(parallel_job_count > 0);
    assert!(parallel_job_count <= FULL_SOURCE_RUST_STAGE_PARALLEL_JOB_COUNT_MAX);
    let mut arguments = vec![
        format!("stage-plan-blake3={plan_digest_blake3}"),
        format!("script-blake3={script_digest_blake3}"),
        format!("parallel-jobs={parallel_job_count}"),
    ];
    if let Some(context) = full_source_context {
        let linux_headers = context
            .host_tools
            .manifest
            .support_inputs
            .iter()
            .find(|input| input.id == "linux-headers")
            .ok_or_else(|| {
                RustSourceProviderError::Validate("validated full-source context must bind Linux headers".to_string())
            })?;
        assert_eq!(linux_headers.content_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
        arguments.extend([
            format!("native-provider-id={}", context.admission.provider_id),
            format!("native-provider-metadata-blake3={}", context.admission.metadata_digest_blake3),
            format!("native-provider-output-blake3={}", context.admission.output_digest_blake3),
            format!("source-closure-blake3={}", context.admission.source_closure_manifest_blake3),
            format!("admission-report-blake3={}", context.admission.admission_report_digest_blake3),
            format!("host-tool-manifest-blake3={}", context.host_tools.manifest_digest_blake3),
            format!("linux-headers-blake3={}", linux_headers.content_digest_blake3),
        ]);
    }
    Ok(RustProviderReceiptStep {
        name: "record-stage-construction-identity".to_string(),
        program: "mantle-provider-digest".to_string(),
        arguments,
    })
}

pub(super) fn rust_bootstrap_patch_plan_receipt_step(patch_plan: &RustBootstrapPatchPlan) -> RustProviderReceiptStep {
    RustProviderReceiptStep {
        name: "record-rust-bootstrap-patch-plan".to_string(),
        program: "mantle-rust-bootstrap-patch-plan".to_string(),
        arguments: patch_plan.receipt_arguments(),
    }
}

pub(super) fn first_stage_provider_metadata(input: RustProviderMetadataInput<'_>) -> RustSourceProviderMetadata {
    RustSourceProviderMetadata {
        schema: crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_SCHEMA.to_string(),
        provider_id: RUST_SOURCE_PROVIDER_ID.to_string(),
        host_triple: input.route.plan.host_triple.clone(),
        target_triple: input.route.plan.target_triple.clone(),
        provenance: RustSourceProviderProvenance {
            source_built: true,
            uses_prebuilt_rust: false,
            build_recipe: FIRST_STAGE_PROVIDER_BUILD_RECIPE.to_string(),
        },
        sources: input.sources.to_vec(),
        build_receipts: vec![first_stage_provider_receipt_identity(
            input.artifacts.receipt_digest_blake3,
        )],
        artifacts: first_stage_provider_artifacts(input.artifacts),
    }
}

pub(super) fn first_stage_provider_receipt_identity(receipt_digest_blake3: &str) -> RustProviderBuildReceiptIdentity {
    RustProviderBuildReceiptIdentity {
        id: FIRST_STAGE_PROVIDER_RECEIPT_ID.to_string(),
        kind: ToolchainBuildReceiptKind::ExternalAttestedBuild,
        name: FIRST_STAGE_PROVIDER_RECEIPT_NAME.to_string(),
        path: FIRST_STAGE_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        digest_blake3: receipt_digest_blake3.to_string(),
    }
}

pub(super) fn first_stage_provider_artifacts(input: RustProviderArtifactsInput<'_>) -> Vec<RustProviderArtifact> {
    let mut artifacts: Vec<RustProviderArtifact> = input
        .receipt_artifacts
        .iter()
        .map(|artifact| RustProviderArtifact {
            role: artifact.role,
            name: artifact.name.clone(),
            path: artifact.path.clone(),
            content_digest_blake3: artifact.content_digest_blake3.clone(),
            source_id: input.artifact_source_id.to_string(),
            build_receipt_id: FIRST_STAGE_PROVIDER_RECEIPT_ID.to_string(),
        })
        .collect();
    artifacts.push(RustProviderArtifact {
        role: RustProviderRole::ProviderReceipt,
        name: FIRST_STAGE_PROVIDER_RECEIPT_NAME.to_string(),
        path: FIRST_STAGE_PROVIDER_RECEIPT_RELATIVE_PATH.to_string(),
        content_digest_blake3: input.receipt_digest_blake3.to_string(),
        source_id: input.artifact_source_id.to_string(),
        build_receipt_id: FIRST_STAGE_PROVIDER_RECEIPT_ID.to_string(),
    });
    debug_assert_eq!(artifacts.len(), input.receipt_artifacts.len().saturating_add(1));
    debug_assert!(!artifacts.is_empty());
    artifacts
}

pub(super) fn provider_rustlib_relative_path(triple: &str) -> String {
    format!("{PROVIDER_RUSTLIB_PREFIX}/{triple}/lib")
}

pub(super) fn write_first_stage_provider_candidate_manifest(
    boundary: &RustSourceProviderFirstStageBoundary,
    candidate: &RustSourceProviderStageCandidate,
) -> Result<(), RustSourceProviderError> {
    let manifest = serde_json::json!({
        "schema": FIRST_STAGE_PROVIDER_CANDIDATE_SCHEMA,
        "stage_id": boundary.stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "candidate": candidate,
        "candidate_only": true,
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    write_json_pretty(&boundary.provider_candidate_manifest_path, &manifest, "first-stage provider candidate manifest")
}

pub(super) fn first_stage_build_sources(
    boundary: &RustSourceProviderFirstStageBoundary,
) -> Result<RustSourceProviderFirstStageBuildSources, RustSourceProviderError> {
    let mrustc = select_first_stage_source(boundary, FIRST_STAGE_MRUSTC_SOURCE_PREFIX)?;
    let rust = select_first_stage_source(boundary, FIRST_STAGE_RUST_SOURCE_PREFIX)?;
    let mrustc_id = safe_source_component(&mrustc.id)?;
    let rust_id = safe_source_component(&rust.id)?;
    Ok(RustSourceProviderFirstStageBuildSources {
        mrustc_path: boundary.source_dir.join(&mrustc_id),
        rust_path: boundary.source_dir.join(&rust_id),
        mrustc_archive_path: boundary.archive_dir.join(format!("{mrustc_id}.{FIRST_STAGE_SOURCE_ARCHIVE_EXTENSION}")),
        rust_archive_path: boundary.archive_dir.join(format!("{rust_id}.{FIRST_STAGE_SOURCE_ARCHIVE_EXTENSION}")),
        mrustc_id,
        rust_id,
    })
}

pub(super) fn first_stage_patch_plan(
    boundary: &RustSourceProviderFirstStageBoundary,
) -> Result<RustBootstrapPatchPlan, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert!(!boundary.route_plan_digest_blake3.is_empty());
    let build_sources = first_stage_build_sources(boundary)?;
    let input = RustBootstrapPatchPlanInput {
        stage: RustBootstrapPatchStage::FirstStage,
        route_id: route_id_for_patch_plan(&boundary.route_plan_path),
        route_plan_digest_blake3: boundary.route_plan_digest_blake3.clone(),
        route_policy_digest_blake3: boundary.route_policy_digest_blake3.clone(),
        stage_id: boundary.stage_id.clone(),
        rust_version: boundary.rust_version.clone(),
        mrustc_version: Some(source_version_from_id(SourceVersionRequest {
            source_id: &build_sources.mrustc_id,
            expected_prefix: FIRST_STAGE_MRUSTC_SOURCE_PREFIX,
        })?),
        host_triple: boundary.host_triple.clone(),
        target_triple: boundary.target_triple.clone(),
        source_identities: patch_plan_source_identities(&boundary.sources),
        capabilities: patch_plan_capabilities(false),
    };
    derive_rust_bootstrap_patch_plan(input).map_err(patch_plan_error)
}

pub(super) fn rustc_stage1_patch_plan(
    boundary: &RustSourceProviderRustcStage1Boundary,
) -> Result<RustBootstrapPatchPlan, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert!(!boundary.bootstrap_provider_metadata_digest_blake3.is_empty());
    let input = RustBootstrapPatchPlanInput {
        stage: RustBootstrapPatchStage::RustBootstrap,
        route_id: route_id_for_patch_plan(&boundary.route_plan_path),
        route_plan_digest_blake3: boundary.route_plan_digest_blake3.clone(),
        route_policy_digest_blake3: boundary.route_policy_digest_blake3.clone(),
        stage_id: boundary.stage_id.clone(),
        rust_version: boundary.rust_version.clone(),
        mrustc_version: None,
        host_triple: boundary.host_triple.clone(),
        target_triple: boundary.target_triple.clone(),
        source_identities: rustc_stage_patch_plan_source_identities(RustcPatchIdentityInput {
            sources: &boundary.sources,
            stage_id: &boundary.stage_id,
            bootstrap_provider_metadata_digest_blake3: &boundary.bootstrap_provider_metadata_digest_blake3,
        }),
        capabilities: patch_plan_capabilities(false),
    };
    derive_rust_bootstrap_patch_plan(input).map_err(patch_plan_error)
}

pub(super) fn rustc_final_patch_plan(
    boundary: &RustSourceProviderRustcFinalBoundary,
) -> Result<RustBootstrapPatchPlan, RustSourceProviderError> {
    debug_assert!(!boundary.stage_id.is_empty());
    debug_assert!(!boundary.bootstrap_provider_metadata_digest_blake3.is_empty());
    let input = RustBootstrapPatchPlanInput {
        stage: RustBootstrapPatchStage::RustBootstrap,
        route_id: route_id_for_patch_plan(&boundary.route_plan_path),
        route_plan_digest_blake3: boundary.route_plan_digest_blake3.clone(),
        route_policy_digest_blake3: boundary.route_policy_digest_blake3.clone(),
        stage_id: boundary.stage_id.clone(),
        rust_version: boundary.rust_version.clone(),
        mrustc_version: None,
        host_triple: boundary.host_triple.clone(),
        target_triple: boundary.target_triple.clone(),
        source_identities: rustc_stage_patch_plan_source_identities(RustcPatchIdentityInput {
            sources: &boundary.sources,
            stage_id: &boundary.stage_id,
            bootstrap_provider_metadata_digest_blake3: &boundary.bootstrap_provider_metadata_digest_blake3,
        }),
        capabilities: patch_plan_capabilities(true),
    };
    derive_rust_bootstrap_patch_plan(input).map_err(patch_plan_error)
}

pub(super) fn route_id_for_patch_plan(path: &Path) -> String {
    path.file_stem()
        .and_then(OsStr::to_str)
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or("rust-source-route")
        .to_string()
}

pub(super) fn patch_plan_capabilities(rustdoc_tool: bool) -> RustBootstrapPatchCapabilities {
    RustBootstrapPatchCapabilities {
        source_built_provider: true,
        proc_macro_runtime: true,
        static_executable_linking: true,
        dynamic_tool_runtime: true,
        rustdoc_tool,
        provider_contract_version: crate::source_toolchain_closure::RUST_SOURCE_PROVIDER_SCHEMA.to_string(),
    }
}

pub(super) fn patch_plan_source_identities(
    sources: &[RustSourceProviderBootstrapSource],
) -> Vec<RustBootstrapPatchSourceIdentity> {
    sources
        .iter()
        .map(|source| RustBootstrapPatchSourceIdentity {
            id: source.id.clone(),
            name: source.name.clone(),
            digest_kind: "sha256".to_string(),
            digest: source.sha256_hex.clone(),
        })
        .collect()
}

pub(super) struct RustcPatchIdentityInput<'a> {
    sources: &'a [RustSourceProviderBootstrapSource],
    stage_id: &'a str,
    bootstrap_provider_metadata_digest_blake3: &'a str,
}

pub(super) fn rustc_stage_patch_plan_source_identities(
    input: RustcPatchIdentityInput<'_>,
) -> Vec<RustBootstrapPatchSourceIdentity> {
    let mut identities = patch_plan_source_identities(input.sources);
    identities.push(RustBootstrapPatchSourceIdentity {
        id: format!("{}-bootstrap-provider", input.stage_id),
        name: "bootstrap-provider-candidate".to_string(),
        digest_kind: "blake3".to_string(),
        digest: input.bootstrap_provider_metadata_digest_blake3.to_string(),
    });
    identities
}

pub(super) struct SourceVersionRequest<'a> {
    source_id: &'a str,
    expected_prefix: &'a str,
}

pub(super) fn source_version_from_id(request: SourceVersionRequest<'_>) -> Result<String, RustSourceProviderError> {
    request
        .source_id
        .strip_prefix(request.expected_prefix)
        .filter(|version| !version.trim().is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            RustSourceProviderError::Validate(format!(
                "source id '{}' lacks expected prefix '{}'",
                request.source_id, request.expected_prefix
            ))
        })
}

pub(super) fn patch_plan_error(
    err: crate::rust_bootstrap_patch_plan::RustBootstrapPatchPlanError,
) -> RustSourceProviderError {
    RustSourceProviderError::Validate(format!("rust bootstrap patch plan: {}", err.message()))
}
