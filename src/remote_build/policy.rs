#![forbid(unsafe_code)]

//! Pure remote-build admission, upload privacy, failure classification, telemetry, and
//! output-import policy.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteFailurePhase {
    TransportSetup,
    Authentication,
    RequestValidation,
    InputSync,
    Queue,
    BuildExecution,
    OutputImport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteRetryClass {
    Retryable,
    Terminal,
    BuildOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFailureClassification {
    pub phase: RemoteFailurePhase,
    pub retry_class: RemoteRetryClass,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLoopbackBuilder {
    pub endpoint_id: String,
    pub store_prefix: String,
    pub supported_capabilities: Vec<String>,
    pub present_input_refs: Vec<String>,
    pub signing_key_id: String,
    pub transfer_capabilities: RemoteTransferCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLoopbackClient {
    pub session_id: String,
    pub hello: RemoteHello,
    pub auth: TicketAuthRequest,
    pub request: ConcreteBuildRequest,
    pub input_manifest: RemoteInputManifest,
    pub uploaded_input_refs: Vec<String>,
    pub trusted_output_keys: Vec<String>,
    pub transfer_capabilities: RemoteTransferCapabilities,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionLeasePlan {
    pub session_id: String,
    pub leased_refs: Vec<String>,
    pub release_when_done: bool,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLoopbackSessionReport {
    pub schema: String,
    pub binding: RemoteTransportBinding,
    pub session_id: String,
    pub endpoint_id: String,
    pub accepted_capabilities: Vec<String>,
    pub missing_input_refs: Vec<String>,
    pub uploaded_input_refs: Vec<String>,
    pub output_digest_blake3: String,
    pub transfer: RemoteTransferReport,
    pub lease_plan: RemoteSessionLeasePlan,
    pub ticket_uses_remaining: u32,
    pub phases: Vec<RemoteProtocolPhase>,
    pub non_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStdioChildOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status_success: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStreamingOutputReceipt {
    pub manifest: RemoteTransferManifest,
    pub manifest_digest_blake3: RemoteTransferDigest,
    pub receiver_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStdioTranscript {
    pub binding: RemoteTransportBinding,
    pub frames: Vec<RemoteFrame>,
    pub stderr_summary: String,
    #[serde(default = "empty_remote_telemetry_buffer")]
    pub telemetry: RemoteTelemetryBuffer,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub streaming_output: Option<RemoteStreamingOutputReceipt>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub trace_context_health: Option<RemoteTraceContextHealth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBuilderFrameResponse {
    pub response_frames: Vec<RemoteFrame>,
    pub missing_input_refs: Vec<String>,
    pub execution_plan_digest_blake3: String,
    pub output_digest_blake3: String,
    pub outputs: Vec<RemoteProducedOutput>,
    pub transfer_artifacts: Vec<RemoteOutputTransferArtifact>,
    pub transfer: RemoteTransferReport,
    pub ticket_uses_remaining: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOutputTrustBasis {
    pub key_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_material_digest_blake3: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOutputAdmissionReport {
    pub request_id: String,
    pub output_digest_blake3: String,
    pub builder_signing_key_id: String,
    pub trust_basis: RemoteOutputTrustBasis,
    pub store_prefix: String,
    pub outputs: Vec<RemoteProducedOutput>,
    pub transfer_artifacts: Vec<RemoteOutputTransferArtifact>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub streamed_manifest: Option<RemoteTransferManifest>,
    pub transfer: RemoteTransferReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteOutputImportAction {
    pub output_name: String,
    pub logical_path: String,
    pub store_path: StorePath<String>,
    pub path_info: PathInfo,
    pub final_node: snix_castore::Node,
    pub path_info_signing_key_id: String,
    pub artifact_attestation_digest_blake3: String,
    pub nar_payload: Option<Vec<u8>>,
    pub nar_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteImportedOutput {
    pub name: String,
    pub logical_path: String,
    pub path_info_signing_key_id: String,
    pub artifact_attestation_digest_blake3: String,
    pub artifact_attestation_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOutputImportReport {
    pub request_id: String,
    pub store_prefix: String,
    pub outputs: Vec<RemoteImportedOutput>,
    pub transfer: RemoteTransferReport,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteStdioExchangeReport {
    pub binding: RemoteTransportBinding,
    pub frames: Vec<RemoteFrame>,
    pub stderr_summary: String,
    pub admission: RemoteOutputAdmissionReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTelemetryBufferHealth {
    pub accepted_events: u64,
    pub dropped_events: u64,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub last_drop_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAttemptObservabilityHealth {
    pub telemetry: RemoteTelemetryBufferHealth,
    pub exporters: RemoteTelemetryExportReport,
    pub trace_context: RemoteTraceContextHealth,
    pub immutable_log: RemoteTelemetryAdapterHealth,
    pub non_claim: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAttemptObservabilityReport {
    pub events: Vec<RemoteTelemetryEvent>,
    pub health: RemoteAttemptObservabilityHealth,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub immutable_log: Option<RemoteAttemptLogControlSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteClientImportedBuild {
    pub label: String,
    pub request_id: String,
    pub imported: RemoteOutputImportReport,
    pub observability: RemoteAttemptObservabilityReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteClientBuildReport {
    pub schema: String,
    pub builder: String,
    pub store_prefix: String,
    pub priority_decisions: Vec<crunch_build::scheduling::PriorityDecisionEvidence>,
    pub imported: Vec<RemoteClientImportedBuild>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketDecision {
    Authorized,
    Reject(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolDecision {
    Proceed(AcceptedHello),
    Reject(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTrustDecision {
    Accept {
        key_id: String,
        trust_basis: RemoteOutputTrustBasis,
    },
    Reject(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteBuildOutputObservability {
    pub output_name: String,
    pub logical_path: String,
    pub artifact_attestation_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteBuildObservabilityReport {
    pub selected_route: String,
    pub rejected_route_reasons: Vec<String>,
    pub endpoint_id: Option<String>,
    pub attempt_reason_codes: Vec<String>,
    pub upload_summary: RemoteInputUploadPrivacySummary,
    pub resource_lease: Option<RemoteResourceLease>,
    pub locality: Option<RemoteVerifiedLocalitySummary>,
    pub transfer: RemoteTransferReport,
    pub trust_basis: RemoteOutputTrustBasis,
    pub outputs: Vec<RemoteBuildOutputObservability>,
    pub non_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteOperatorE2eRailPhases {
    pub route: String,
    pub handshake: String,
    pub input_sync: String,
    pub execution: String,
    pub output_admission: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteOperatorE2eRailReport {
    pub schema: &'static str,
    pub selected_route: String,
    pub selected_reason_code: String,
    pub endpoint_id: Option<String>,
    pub phases: RemoteOperatorE2eRailPhases,
    pub upload_summary: RemoteInputUploadPrivacySummary,
    pub transfer: RemoteTransferReport,
    pub trust_basis: RemoteOutputTrustBasis,
    pub artifact_attestation_paths: Vec<String>,
    pub status: RemoteCoordinatorStatusSnapshot,
    pub build_report: RemoteBuildObservabilityReport,
    pub non_claims: Vec<String>,
}

#[cfg(test)]
pub fn plan_remote_input_upload_privacy_summary(
    uploaded_refs: &[String],
    source_input_refs: &[String],
    artifacts: &[RemoteInputUploadArtifact],
    policy: &RemoteInputUploadPrivacyPolicy,
) -> Result<RemoteInputUploadPrivacySummary, String> {
    if uploaded_refs.len() > policy.max_objects {
        return Err("remote-input-upload-object-count-exceeded".to_string());
    }
    let total_objects = bounded_runtime_count_u32(uploaded_refs.len())?;
    let total_bytes = remote_input_upload_byte_count(uploaded_refs, artifacts)?;
    if total_bytes > policy.max_bytes {
        return Err("remote-input-upload-byte-quota-exceeded".to_string());
    }
    let mut summary = RemoteInputUploadPrivacySummary {
        store_objects: 0,
        source_objects: 0,
        proof_objects: 0,
        secret_descriptor_objects: 0,
        total_objects,
        total_bytes,
    };
    for input_ref in uploaded_refs {
        let upload_class = classify_remote_input_upload_ref(input_ref, source_input_refs);
        if !policy.allowed_classes.contains(&upload_class) {
            return Err("remote-input-upload-class-disallowed".to_string());
        }
        increment_remote_input_upload_class_count(&mut summary, upload_class)?;
    }
    let classified_objects = summary
        .store_objects
        .saturating_add(summary.source_objects)
        .saturating_add(summary.proof_objects)
        .saturating_add(summary.secret_descriptor_objects);
    debug_assert_eq!(classified_objects, summary.total_objects);
    debug_assert!(summary.total_bytes <= policy.max_bytes);
    Ok(summary)
}

#[cfg(test)]
pub(super) fn classify_remote_input_upload_ref(
    input_ref: &str,
    source_input_refs: &[String],
) -> RemoteInputUploadClass {
    if source_input_refs.iter().any(|source_ref| source_ref == input_ref) {
        return RemoteInputUploadClass::Source;
    }
    if input_ref.starts_with(REMOTE_UPLOAD_PROOF_PREFIX) {
        return RemoteInputUploadClass::Proof;
    }
    if input_ref.starts_with(REMOTE_UPLOAD_SECRET_DESCRIPTOR_PREFIX) {
        return RemoteInputUploadClass::SecretDescriptor;
    }
    RemoteInputUploadClass::Store
}

#[cfg(test)]
pub(super) fn increment_remote_input_upload_class_count(
    summary: &mut RemoteInputUploadPrivacySummary,
    upload_class: RemoteInputUploadClass,
) -> Result<(), String> {
    let count = match upload_class {
        RemoteInputUploadClass::Store => &mut summary.store_objects,
        RemoteInputUploadClass::Source => &mut summary.source_objects,
        RemoteInputUploadClass::Proof => &mut summary.proof_objects,
        RemoteInputUploadClass::SecretDescriptor => &mut summary.secret_descriptor_objects,
    };
    *count = count.checked_add(1).ok_or_else(|| "remote-input-upload-class-count-overflow".to_string())?;
    Ok(())
}

pub(super) struct RemoteBuildObservabilityInput<'a> {
    selected_route: &'a str,
    rejected_route_reasons: &'a [String],
    endpoint_id: Option<&'a str>,
    attempt_reason_codes: &'a [RemoteAttemptReasonCode],
    upload_summary: RemoteInputUploadPrivacySummary,
    resource_lease: Option<&'a RemoteResourceLease>,
    locality: Option<&'a RemoteVerifiedLocalitySummary>,
    admission: &'a RemoteOutputAdmissionReport,
    import_report: &'a RemoteOutputImportReport,
    non_claims: &'a [String],
}

pub type RemoteBuildObservabilityReportFn = fn(
    &str,
    &[String],
    Option<&str>,
    &[RemoteAttemptReasonCode],
    RemoteInputUploadPrivacySummary,
    Option<&RemoteResourceLease>,
    Option<&RemoteVerifiedLocalitySummary>,
    &RemoteOutputAdmissionReport,
    &RemoteOutputImportReport,
    &[String],
) -> Result<RemoteBuildObservabilityReport, String>;

pub const REMOTE_BUILD_OBSERVABILITY_REPORT: RemoteBuildObservabilityReportFn =
    |selected_route,
     rejected_route_reasons,
     endpoint_id,
     attempt_reason_codes,
     upload_summary,
     resource_lease,
     locality,
     admission,
     import_report,
     non_claims| {
        remote_build_observability_report_core(RemoteBuildObservabilityInput {
            selected_route,
            rejected_route_reasons,
            endpoint_id,
            attempt_reason_codes,
            upload_summary,
            resource_lease,
            locality,
            admission,
            import_report,
            non_claims,
        })
    };
pub use REMOTE_BUILD_OBSERVABILITY_REPORT as remote_build_observability_report;

pub(super) fn remote_build_observability_report_core(
    input: RemoteBuildObservabilityInput<'_>,
) -> Result<RemoteBuildObservabilityReport, String> {
    let RemoteBuildObservabilityInput {
        selected_route,
        rejected_route_reasons,
        endpoint_id,
        attempt_reason_codes,
        upload_summary,
        resource_lease,
        locality,
        admission,
        import_report,
        non_claims,
    } = input;
    if selected_route.is_empty() {
        return Err("remote-observability-route-empty".to_string());
    }
    if admission.request_id != import_report.request_id {
        return Err("remote-observability-request-id-mismatch".to_string());
    }
    let outputs = import_report
        .outputs
        .iter()
        .map(|output| RemoteBuildOutputObservability {
            output_name: output.name.clone(),
            logical_path: output.logical_path.clone(),
            artifact_attestation_path: Some(output.artifact_attestation_path.clone()),
        })
        .collect::<Vec<_>>();
    if outputs.is_empty() {
        return Err("remote-observability-output-empty".to_string());
    }
    debug_assert_eq!(admission.request_id, import_report.request_id);
    debug_assert_eq!(outputs.len(), import_report.outputs.len());
    Ok(RemoteBuildObservabilityReport {
        selected_route: selected_route.to_string(),
        rejected_route_reasons: rejected_route_reasons.iter().map(|reason| bounded_untrusted_text(reason)).collect(),
        endpoint_id: endpoint_id.map(bounded_untrusted_text),
        attempt_reason_codes: attempt_reason_codes
            .iter()
            .take(MAX_REMOTE_STATUS_ITEMS)
            .map(|reason| reason.as_str().to_string())
            .collect(),
        upload_summary,
        resource_lease: resource_lease.cloned(),
        locality: locality.cloned(),
        transfer: import_report.transfer.clone(),
        trust_basis: admission.trust_basis.clone(),
        outputs,
        non_claims: non_claims.iter().map(|claim| bounded_untrusted_text(claim)).collect(),
    })
}

pub(super) struct RemoteOperatorE2eRailInput<'a> {
    route_plan: &'a crate::realization_routing::RoutePlanReport,
    transcript: &'a RemoteStdioTranscript,
    upload_summary: RemoteInputUploadPrivacySummary,
    admission: &'a RemoteOutputAdmissionReport,
    import_report: &'a RemoteOutputImportReport,
    status: RemoteCoordinatorStatusSnapshot,
    non_claims: &'a [String],
}

pub type RemoteOperatorE2eRailReportFn = fn(
    &crate::realization_routing::RoutePlanReport,
    &RemoteStdioTranscript,
    RemoteInputUploadPrivacySummary,
    &RemoteOutputAdmissionReport,
    &RemoteOutputImportReport,
    RemoteCoordinatorStatusSnapshot,
    &[String],
) -> Result<RemoteOperatorE2eRailReport, String>;

pub const REMOTE_OPERATOR_E2E_RAIL_REPORT: RemoteOperatorE2eRailReportFn =
    |route_plan, transcript, upload_summary, admission, import_report, status, non_claims| {
        remote_operator_e2e_rail_report_core(RemoteOperatorE2eRailInput {
            route_plan,
            transcript,
            upload_summary,
            admission,
            import_report,
            status,
            non_claims,
        })
    };
pub use REMOTE_OPERATOR_E2E_RAIL_REPORT as remote_operator_e2e_rail_report;

pub(super) fn remote_operator_e2e_rail_report_core(
    input: RemoteOperatorE2eRailInput<'_>,
) -> Result<RemoteOperatorE2eRailReport, String> {
    let RemoteOperatorE2eRailInput {
        route_plan,
        transcript,
        upload_summary,
        admission,
        import_report,
        status,
        non_claims,
    } = input;
    if route_plan.selected_route != crate::realization_routing::RouteClass::P2pRemoteBuilder {
        return Err("remote-e2e-route-not-remote-builder".to_string());
    }
    validate_remote_operator_e2e_frames(&transcript.frames)?;
    validate_remote_operator_e2e_status(&status)?;
    let selected_route = route_plan.selected_route.as_str().to_string();
    let rejected_route_reasons =
        route_plan.rejected_routes.iter().map(|rejection| rejection.reason_code.clone()).collect::<Vec<_>>();
    let rail_non_claims = remote_operator_e2e_non_claims(route_plan.non_claim, non_claims);
    let resource_lease = status.resource_leases.first();
    let locality = status
        .queued_jobs
        .iter()
        .chain(status.active_jobs.iter())
        .chain(status.recent_jobs.iter())
        .find_map(|job| job.locality.as_ref());
    let build_observability = remote_build_observability_report_core(RemoteBuildObservabilityInput {
        selected_route: &selected_route,
        rejected_route_reasons: &rejected_route_reasons,
        endpoint_id: Some(&status.endpoint_id),
        attempt_reason_codes: &status.attempt_reason_codes,
        upload_summary: upload_summary.clone(),
        resource_lease,
        locality,
        admission,
        import_report,
        non_claims: &rail_non_claims,
    })?;
    let artifact_attestation_paths = import_report
        .outputs
        .iter()
        .map(|output| output.artifact_attestation_path.clone())
        .collect::<Vec<_>>();
    if artifact_attestation_paths.is_empty() {
        return Err("remote-e2e-artifact-attestation-empty".to_string());
    }
    debug_assert_eq!(artifact_attestation_paths.len(), import_report.outputs.len());
    debug_assert_eq!(build_observability.selected_route, selected_route);
    Ok(RemoteOperatorE2eRailReport {
        schema: REMOTE_OPERATOR_E2E_RAIL_SCHEMA,
        selected_route,
        selected_reason_code: route_plan.selected_reason_code.clone(),
        endpoint_id: Some(status.endpoint_id.clone()),
        phases: RemoteOperatorE2eRailPhases {
            route: REMOTE_E2E_ROUTE_PLANNED_PHASE.to_string(),
            handshake: REMOTE_E2E_HANDSHAKE_COMPLETE_PHASE.to_string(),
            input_sync: REMOTE_E2E_INPUT_SYNC_COMPLETE_PHASE.to_string(),
            execution: REMOTE_E2E_EXECUTION_COMPLETE_PHASE.to_string(),
            output_admission: REMOTE_E2E_OUTPUT_ADMISSION_COMPLETE_PHASE.to_string(),
        },
        upload_summary,
        transfer: import_report.transfer.clone(),
        trust_basis: admission.trust_basis.clone(),
        artifact_attestation_paths,
        status,
        build_report: build_observability,
        non_claims: rail_non_claims,
    })
}

pub(super) fn validate_remote_operator_e2e_frames(frames: &[RemoteFrame]) -> Result<(), String> {
    require_remote_e2e_frame(frames, RemoteFrameKind::AuthOk, "remote-e2e-handshake-frame-missing")?;
    require_remote_e2e_frame(frames, RemoteFrameKind::MissingInputs, "remote-e2e-input-sync-frame-missing")?;
    require_remote_e2e_frame(frames, RemoteFrameKind::BuildStarted, "remote-e2e-build-started-frame-missing")?;
    require_remote_e2e_frame(frames, RemoteFrameKind::BuildFinished, "remote-e2e-build-finished-frame-missing")?;
    require_remote_e2e_frame(frames, RemoteFrameKind::OutputTransferDone, "remote-e2e-output-transfer-frame-missing")?;
    require_remote_e2e_frame(frames, RemoteFrameKind::Done, "remote-e2e-done-frame-missing")?;
    Ok(())
}

pub(super) fn require_remote_e2e_frame(
    frames: &[RemoteFrame],
    required: RemoteFrameKind,
    error: &'static str,
) -> Result<(), String> {
    if frames.iter().any(|frame| frame.kind() == required) {
        return Ok(());
    }
    Err(error.to_string())
}

pub(super) fn validate_remote_operator_e2e_status(status: &RemoteCoordinatorStatusSnapshot) -> Result<(), String> {
    if status.endpoint_id.is_empty() {
        return Err("remote-e2e-status-endpoint-empty".to_string());
    }
    if status.worker_count == 0 {
        return Err("remote-e2e-status-worker-empty".to_string());
    }
    if status.tickets.iter().any(|ticket| ticket.verifier_key_id.is_empty()) {
        return Err("remote-e2e-status-ticket-key-id-empty".to_string());
    }
    Ok(())
}

pub(super) fn remote_operator_e2e_non_claims(route_non_claim: &str, non_claims: &[String]) -> Vec<String> {
    let mut combined = Vec::with_capacity(non_claims.len().saturating_add(2));
    combined.push(bounded_untrusted_text(route_non_claim));
    combined.push(REMOTE_OPERATOR_E2E_RAIL_NON_CLAIM.to_string());
    combined.extend(non_claims.iter().map(|claim| bounded_untrusted_text(claim)));
    combined
}

#[cfg(test)]
pub fn validate_remote_source_upload_record(
    record: &crate::source_bundle::SourceRecord,
    store_prefix: &str,
    logical_store_path: impl AsRef<str>,
    declared_content_blake3: Option<&str>,
) -> Result<RemoteSourceUploadReadiness, String> {
    let logical_store_path = logical_store_path.as_ref();
    if record.kind != crate::source_bundle::SourceRecordKind::ToolchainSourceRoot {
        return Err("remote-input-source-kind-unsupported".to_string());
    }
    let Some(record_store_prefix) = record.store_prefix.as_deref() else {
        return Err("remote-input-source-store-prefix-missing".to_string());
    };
    if record_store_prefix != store_prefix {
        return Err("remote-input-source-store-prefix-mismatch".to_string());
    }
    if record.metadata.get("store_path").map(String::as_str) != Some(logical_store_path) {
        return Err("remote-input-source-identity-mismatch".to_string());
    }
    if record.files.is_empty() || record.content_blake3.is_empty() {
        return Err("remote-input-source-readiness-missing".to_string());
    }
    if let Some(expected) = declared_content_blake3
        && expected != record.content_blake3
    {
        return Err("remote-input-source-digest-stale".to_string());
    }
    debug_assert_eq!(record_store_prefix, store_prefix);
    debug_assert_eq!(record.metadata.get("store_path").map(String::as_str), Some(logical_store_path));
    Ok(RemoteSourceUploadReadiness {
        identity: record.identity.clone(),
        source_kind: "toolchain-source-root".to_string(),
        ready_class: "verified-imported-source-state".to_string(),
        content_blake3: record.content_blake3.clone(),
        store_prefix: record_store_prefix.to_string(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteProductionTelemetryFact {
    PrioritySelected { competing_goal_count: u32 },
    RouteSelected,
    QueueAdmitted,
    WorkerAssigned,
    FenceAccepted,
    StaleFenceRejected,
    ExecutionStarted,
    ExecutionCompleted,
    ExecutionFailed,
    TransferDemand { chunks: u32 },
    TransferCredit { bytes: u64 },
    TransferResumed { bytes: u64 },
    TransferCutoff { accepted: bool },
    TransferCompleted { bytes: u64, mode: RemoteTransferMode },
    TransferFallback { bytes: u64 },
    OutputAdmitted,
    OutputRejected,
}

pub fn remote_production_telemetry_event(
    fact: RemoteProductionTelemetryFact,
) -> Result<RemoteTelemetryEvent, RemoteTelemetryReasonCode> {
    if matches!(fact, RemoteProductionTelemetryFact::PrioritySelected {
        competing_goal_count: 0
    }) {
        return Err(RemoteTelemetryReasonCode::EventValueInvalid);
    }
    let fields = production_telemetry_fields(fact);
    debug_assert!(fields.value > 0);
    debug_assert_eq!(fields.route, RemoteTelemetryRouteClass::RemoteStdio);
    crunch_build::distributed::remote_telemetry_event(
        fields.category,
        fields.phase,
        fields.result,
        fields.route,
        fields.retry,
        fields.transfer,
        fields.reason,
        fields.capability,
        fields.measurement,
        fields.value,
    )
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ProductionTelemetryFields {
    category: RemoteTelemetryCategory,
    phase: RemoteTelemetryPhaseClass,
    result: RemoteTelemetryResultClass,
    route: RemoteTelemetryRouteClass,
    retry: RemoteTelemetryRetryClass,
    transfer: RemoteTelemetryTransferClass,
    reason: RemoteTelemetryReasonClass,
    capability: RemoteTelemetryCapabilityClass,
    measurement: RemoteTelemetryMeasurementKind,
    value: u64,
}

pub(super) fn production_telemetry_fields(fact: RemoteProductionTelemetryFact) -> ProductionTelemetryFields {
    let mut fields = ProductionTelemetryFields {
        category: RemoteTelemetryCategory::Execution,
        phase: RemoteTelemetryPhaseClass::Running,
        result: RemoteTelemetryResultClass::Accepted,
        route: RemoteTelemetryRouteClass::RemoteStdio,
        retry: RemoteTelemetryRetryClass::None,
        transfer: RemoteTelemetryTransferClass::None,
        reason: RemoteTelemetryReasonClass::AttemptTransition,
        capability: RemoteTelemetryCapabilityClass::Exact,
        measurement: RemoteTelemetryMeasurementKind::Occurrences,
        value: 1,
    };
    apply_production_telemetry_fact(&mut fields, fact);
    debug_assert!(fields.value > 0);
    debug_assert_eq!(fields.route, RemoteTelemetryRouteClass::RemoteStdio);
    fields
}

pub(super) fn apply_production_telemetry_fact(
    fields: &mut ProductionTelemetryFields,
    fact: RemoteProductionTelemetryFact,
) {
    match fact {
        RemoteProductionTelemetryFact::PrioritySelected { competing_goal_count } => {
            set_priority_telemetry_fields(fields, competing_goal_count);
        }
        RemoteProductionTelemetryFact::RouteSelected => set_route_telemetry_fields(fields),
        RemoteProductionTelemetryFact::QueueAdmitted => set_queue_telemetry_fields(fields),
        RemoteProductionTelemetryFact::WorkerAssigned => set_assignment_telemetry_fields(fields),
        RemoteProductionTelemetryFact::FenceAccepted => set_fence_telemetry_fields(fields, true),
        RemoteProductionTelemetryFact::StaleFenceRejected => set_fence_telemetry_fields(fields, false),
        RemoteProductionTelemetryFact::ExecutionStarted => {}
        RemoteProductionTelemetryFact::ExecutionCompleted => set_execution_telemetry_fields(fields, true),
        RemoteProductionTelemetryFact::ExecutionFailed => set_execution_telemetry_fields(fields, false),
        RemoteProductionTelemetryFact::TransferDemand { chunks } => {
            set_transfer_fields(fields, RemoteTelemetryReasonClass::TransferDemand, u64::from(chunks));
            fields.measurement = RemoteTelemetryMeasurementKind::Objects;
        }
        RemoteProductionTelemetryFact::TransferCredit { bytes } => {
            set_transfer_byte_fields(fields, RemoteTelemetryReasonClass::TransferCredit, bytes);
        }
        RemoteProductionTelemetryFact::TransferResumed { bytes } => {
            set_transfer_byte_fields(fields, RemoteTelemetryReasonClass::TransferResumed, bytes);
        }
        RemoteProductionTelemetryFact::TransferCutoff { accepted } => set_transfer_cutoff_fields(fields, accepted),
        RemoteProductionTelemetryFact::TransferCompleted { bytes, mode } => {
            set_transfer_completion_fields(fields, bytes, mode);
        }
        RemoteProductionTelemetryFact::TransferFallback { bytes } => set_transfer_fallback_fields(fields, bytes),
        RemoteProductionTelemetryFact::OutputAdmitted => set_output_telemetry_fields(fields, true),
        RemoteProductionTelemetryFact::OutputRejected => set_output_telemetry_fields(fields, false),
    }
}

pub(super) fn set_priority_telemetry_fields(fields: &mut ProductionTelemetryFields, competing_goal_count: u32) {
    fields.category = RemoteTelemetryCategory::Queue;
    fields.phase = RemoteTelemetryPhaseClass::Planning;
    fields.reason = RemoteTelemetryReasonClass::PrioritySelected;
    fields.measurement = RemoteTelemetryMeasurementKind::CandidateCount;
    fields.value = u64::from(competing_goal_count);
}

pub(super) fn set_route_telemetry_fields(fields: &mut ProductionTelemetryFields) {
    fields.category = RemoteTelemetryCategory::Route;
    fields.phase = RemoteTelemetryPhaseClass::Planning;
    fields.reason = RemoteTelemetryReasonClass::RouteSelected;
}

pub(super) fn set_queue_telemetry_fields(fields: &mut ProductionTelemetryFields) {
    fields.category = RemoteTelemetryCategory::Queue;
    fields.phase = RemoteTelemetryPhaseClass::Queued;
    fields.reason = RemoteTelemetryReasonClass::QueueAdmitted;
}

pub(super) fn set_assignment_telemetry_fields(fields: &mut ProductionTelemetryFields) {
    fields.category = RemoteTelemetryCategory::Assignment;
    fields.phase = RemoteTelemetryPhaseClass::Assigned;
    fields.reason = RemoteTelemetryReasonClass::WorkerAssigned;
}

pub(super) fn set_fence_telemetry_fields(fields: &mut ProductionTelemetryFields, is_accepted: bool) {
    fields.category = RemoteTelemetryCategory::RetryFencing;
    fields.result = if is_accepted {
        RemoteTelemetryResultClass::Accepted
    } else {
        RemoteTelemetryResultClass::Rejected
    };
    fields.retry = if is_accepted {
        RemoteTelemetryRetryClass::CurrentFence
    } else {
        RemoteTelemetryRetryClass::StaleFence
    };
    fields.reason = if is_accepted {
        RemoteTelemetryReasonClass::FenceAccepted
    } else {
        RemoteTelemetryReasonClass::FenceRejected
    };
}

pub(super) fn set_execution_telemetry_fields(fields: &mut ProductionTelemetryFields, is_succeeded: bool) {
    if is_succeeded {
        fields.result = RemoteTelemetryResultClass::Succeeded;
        fields.reason = RemoteTelemetryReasonClass::ExecutionCompleted;
        return;
    }
    fields.phase = RemoteTelemetryPhaseClass::Terminal;
    fields.result = RemoteTelemetryResultClass::Failed;
    fields.retry = RemoteTelemetryRetryClass::Terminal;
    fields.reason = RemoteTelemetryReasonClass::ExecutionFailed;
}

pub(super) fn set_transfer_byte_fields(
    fields: &mut ProductionTelemetryFields,
    reason: RemoteTelemetryReasonClass,
    bytes: u64,
) {
    set_transfer_fields(fields, reason, bytes);
    fields.measurement = RemoteTelemetryMeasurementKind::Bytes;
}

pub(super) fn set_transfer_cutoff_fields(fields: &mut ProductionTelemetryFields, is_accepted: bool) {
    set_transfer_fields(fields, RemoteTelemetryReasonClass::TransferCutoff, 1);
    fields.result = if is_accepted {
        RemoteTelemetryResultClass::Accepted
    } else {
        RemoteTelemetryResultClass::Dropped
    };
}

pub(super) fn set_transfer_completion_fields(
    fields: &mut ProductionTelemetryFields,
    bytes: u64,
    mode: RemoteTransferMode,
) {
    set_transfer_fields(fields, RemoteTelemetryReasonClass::TransferCompleted, bytes);
    fields.result = RemoteTelemetryResultClass::Succeeded;
    fields.measurement = RemoteTelemetryMeasurementKind::Bytes;
    fields.transfer = telemetry_transfer_class(mode);
}

pub(super) fn set_transfer_fallback_fields(fields: &mut ProductionTelemetryFields, bytes: u64) {
    set_transfer_fields(fields, RemoteTelemetryReasonClass::TransferFallback, bytes);
    fields.transfer = RemoteTelemetryTransferClass::Fallback;
    fields.capability = RemoteTelemetryCapabilityClass::Degraded;
    fields.measurement = RemoteTelemetryMeasurementKind::Bytes;
}

pub(super) fn set_output_telemetry_fields(fields: &mut ProductionTelemetryFields, is_admitted: bool) {
    fields.category = RemoteTelemetryCategory::Admission;
    fields.phase = if is_admitted {
        RemoteTelemetryPhaseClass::Admitting
    } else {
        RemoteTelemetryPhaseClass::Terminal
    };
    fields.result = if is_admitted {
        RemoteTelemetryResultClass::Accepted
    } else {
        RemoteTelemetryResultClass::Rejected
    };
    fields.retry = if is_admitted {
        RemoteTelemetryRetryClass::None
    } else {
        RemoteTelemetryRetryClass::Terminal
    };
    fields.reason = if is_admitted {
        RemoteTelemetryReasonClass::OutputAdmitted
    } else {
        RemoteTelemetryReasonClass::OutputRejected
    };
    debug_assert_eq!(fields.category, RemoteTelemetryCategory::Admission);
    debug_assert_eq!(fields.result == RemoteTelemetryResultClass::Accepted, is_admitted);
}

pub(super) fn set_transfer_fields(
    fields: &mut ProductionTelemetryFields,
    reason: RemoteTelemetryReasonClass,
    value: u64,
) {
    fields.category = RemoteTelemetryCategory::Transfer;
    fields.phase = RemoteTelemetryPhaseClass::Transferring;
    fields.transfer = RemoteTelemetryTransferClass::Streaming;
    fields.reason = reason;
    fields.value = value.max(1);
}

pub(super) fn telemetry_transfer_class(mode: RemoteTransferMode) -> RemoteTelemetryTransferClass {
    match mode {
        RemoteTransferMode::Delta => RemoteTelemetryTransferClass::Delta,
        RemoteTransferMode::Full => RemoteTelemetryTransferClass::Full,
        RemoteTransferMode::Streaming => RemoteTelemetryTransferClass::Streaming,
    }
}

pub fn record_remote_production_telemetry(
    buffer: &RemoteTelemetryBuffer,
    fact: RemoteProductionTelemetryFact,
    policy: RemoteTelemetryPolicy,
) -> RemoteTelemetryBuffer {
    match remote_production_telemetry_event(fact) {
        Ok(event) => crunch_build::distributed::record_remote_telemetry(buffer, event, policy),
        Err(_) => buffer.clone(),
    }
}

pub fn remote_telemetry_buffer_health(buffer: &RemoteTelemetryBuffer) -> RemoteTelemetryBufferHealth {
    RemoteTelemetryBufferHealth {
        accepted_events: buffer.accepted_events,
        dropped_events: buffer.dropped_events,
        last_drop_reason: buffer.last_drop_reason.map(|reason| reason.as_str().to_string()),
    }
}

impl RemoteFailurePhase {
    pub(super) fn as_status_label(self) -> &'static str {
        match self {
            Self::TransportSetup => "transport-setup",
            Self::Authentication => "authentication",
            Self::RequestValidation => "request-validation",
            Self::InputSync => "input-sync",
            Self::Queue => "queue",
            Self::BuildExecution => "build-execution",
            Self::OutputImport => "output-import",
        }
    }
}

pub fn validate_input_manifest(manifest: &RemoteInputManifest, request: &ConcreteBuildRequest) -> Result<(), String> {
    crunch_remote_core::admission::admit_input_manifest(
        crunch_remote_core::admission::ManifestFacts {
            request_id: &manifest.request_id,
            store_prefix: &manifest.store_prefix,
            input_refs: &manifest.input_refs,
            closure_refs_count: manifest.closure_refs.len(),
        },
        crunch_remote_core::admission::RequestedManifestFacts {
            request_id: &request.request_id,
            store_prefix: &request.store_prefix,
            input_refs: &request.input_refs,
        },
    )
    .map_err(crunch_remote_core::admission::InputAdmissionError::diagnostic)
}

pub(super) struct MissingUploadValidationInput<'a> {
    missing_refs: &'a [String],
    uploaded_refs: &'a [String],
    uploaded_bytes: u64,
    max_upload_bytes: u64,
}

pub type MissingUploadsValidationFn = fn(&[String], &[String], u64, u64) -> Result<(), String>;

pub const VALIDATE_MISSING_UPLOADS: MissingUploadsValidationFn =
    |missing_refs, uploaded_refs, uploaded_bytes, max_upload_bytes| {
        validate_missing_uploads_core(MissingUploadValidationInput {
            missing_refs,
            uploaded_refs,
            uploaded_bytes,
            max_upload_bytes,
        })
    };
pub use VALIDATE_MISSING_UPLOADS as validate_missing_uploads;

pub(super) fn validate_missing_uploads_core(input: MissingUploadValidationInput<'_>) -> Result<(), String> {
    crunch_remote_core::transfer::admit_missing_uploads(
        input.missing_refs,
        input.uploaded_refs,
        crunch_remote_core::transfer::UploadByteLimits {
            uploaded_bytes: input.uploaded_bytes,
            ticket_max_bytes: input.max_upload_bytes,
            global_max_bytes: MAX_REMOTE_UPLOAD_BYTES,
        },
    )
    .map_err(|reason| reason.as_str().to_string())
}

pub fn validate_remote_input_upload_artifacts(
    request_id: &str,
    uploaded_refs: &[String],
    source_input_refs: &[String],
    artifacts: &[RemoteInputUploadArtifact],
) -> Result<(), String> {
    let artifact_count_max = u32::try_from(MAX_REMOTE_INPUT_UPLOAD_ARTIFACTS)
        .map_err(|_| format!("input-upload-artifact-count-exceeds-{MAX_REMOTE_INPUT_UPLOAD_ARTIFACTS}"))?;
    crunch_remote_core::transfer::validate_input_upload_artifacts(
        request_id,
        uploaded_refs.iter().map(String::as_str),
        source_input_refs.iter().map(String::as_str),
        artifacts.iter().map(|artifact| crunch_remote_core::transfer::InputUploadArtifactFacts {
            request_id: &artifact.request_id,
            input_ref: &artifact.input_ref,
            digest_blake3: &artifact.digest_blake3,
            size_bytes: artifact.size_bytes,
            payload: &artifact.payload,
        }),
        crunch_remote_core::transfer::InputUploadArtifactLimits {
            artifact_count_max,
            total_bytes_max: MAX_REMOTE_UPLOAD_BYTES,
        },
    )
    .map_err(|reason| {
        if reason == crunch_remote_core::transfer::InputUploadArtifactBlocker::CountExceeded {
            format!("input-upload-artifact-count-exceeds-{MAX_REMOTE_INPUT_UPLOAD_ARTIFACTS}")
        } else {
            reason.as_str().to_string()
        }
    })
}

pub fn plan_output_transfer(
    client: RemoteTransferCapabilities,
    builder: RemoteTransferCapabilities,
    output_size_bytes: u64,
    verified_builder_key: &str,
) -> Result<RemoteTransferReport, String> {
    let selected =
        crunch_remote_core::transfer::select_fixture_output_transfer(client.into(), builder.into(), output_size_bytes)
            .map_err(|reason| reason.as_str().to_string())?;
    let mode = match selected.mode {
        crunch_remote_core::transfer::TransferMode::Delta => RemoteTransferMode::Delta,
        crunch_remote_core::transfer::TransferMode::Full => RemoteTransferMode::Full,
        crunch_remote_core::transfer::TransferMode::Streaming => RemoteTransferMode::Streaming,
    };
    Ok(RemoteTransferReport {
        mode,
        mode_label: mode.as_str().to_string(),
        transferred_bytes: selected.transferred_bytes,
        reused_bytes: selected.reused_bytes,
        fallback_reason: selected.fallback.map(|fallback| fallback.as_str().to_string()),
        verified_builder_key: verified_builder_key.to_string(),
    })
}

pub(super) fn prevalidate_remote_streaming_output_metadata(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    result: &RemoteBuildFinished,
) -> Result<(), String> {
    validate_remote_output_scope(request, result)?;
    validate_remote_produced_outputs(request, result)?;
    for output in &result.outputs {
        let path_info = output.path_info.as_ref().ok_or_else(|| "remote-output-pathinfo-missing".to_string())?;
        let store_path = parse_remote_output_store_path(&output.logical_path, &request.store_prefix)?;
        validate_remote_output_pathinfo(output, path_info, &store_path, &request.store_prefix)?;
    }
    match decide_output_trust(&result.builder_signing_key_id, trusted_output_keys, true) {
        OutputTrustDecision::Accept { .. } => {
            debug_assert_eq!(result.request_id, request.request_id);
            debug_assert_eq!(result.store_prefix, request.store_prefix);
            Ok(())
        }
        OutputTrustDecision::Reject(reason) => Err(reason),
    }
}

pub(super) fn validate_remote_output_scope(
    request: &ConcreteBuildRequest,
    result: &RemoteBuildFinished,
) -> Result<(), String> {
    crunch_remote_core::output::validate_output_scope(crunch_remote_core::output::OutputScopeFacts {
        expected_request_id: &request.request_id,
        request_id: &result.request_id,
        expected_store_prefix: &request.store_prefix,
        store_prefix: &result.store_prefix,
        output_digest_blake3: &result.output_digest_blake3,
    })
    .map_err(|reason| reason.as_str().to_string())
}

pub(super) fn validate_output_transfer_manifest_frame(
    request: &ConcreteBuildRequest,
    result: &RemoteBuildFinished,
    transfer: &RemoteTransferManifestFrame,
    policy: RemoteTransferPolicy,
) -> Result<(), String> {
    crunch_remote_core::transfer::validate_production_output_manifest_direction(
        transfer.direction == crate::remote_transfer::RemoteTransferDirection::Download,
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let canonical = canonicalize_remote_transfer_manifest(transfer.manifest.clone(), policy)
        .map_err(|reason| reason.as_str().to_string())?;
    crunch_remote_core::transfer::validate_production_output_manifest_binding(
        crunch_remote_core::transfer::ProductionOutputManifestFacts {
            canonical_digest_blake3: canonical.digest_blake3.as_str(),
            claimed_digest_blake3: transfer.manifest_digest_blake3.as_str(),
            expected_attempt: request.production_attempt.as_ref().map(|attempt| {
                crunch_remote_core::transfer::ProductionManifestAttempt {
                    job_id: attempt.job_id.as_str(),
                    attempt_id: attempt.attempt_id.as_str(),
                    fence_generation: attempt.fence_generation.get(),
                }
            }),
            actual_attempt: crunch_remote_core::transfer::ProductionManifestAttempt {
                job_id: canonical.manifest.job_id.as_str(),
                attempt_id: canonical.manifest.attempt_id.as_str(),
                fence_generation: canonical.manifest.fence_generation.get(),
            },
            expected_store_prefix: &request.store_prefix,
            actual_store_prefix: &canonical.manifest.store_prefix,
            expected_content_blake3: &result.output_digest_blake3,
            actual_content_blake3: canonical.manifest.requested_content_blake3.as_str(),
            output_count: result.outputs.len(),
            artifacts_per_output: REMOTE_TRANSFER_ARTIFACTS_PER_PATHINFO_OUTPUT,
            actual_artifact_count: canonical.manifest.artifacts.len(),
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    for output in &result.outputs {
        validate_output_transfer_manifest_artifacts(output, &canonical.manifest.artifacts)?;
    }
    crunch_remote_core::transfer::validate_production_output_manifest_mode(
        core_transfer_mode(transfer.actual_mode),
        transfer.fallback_reason.is_some(),
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let artifact_count = usize::try_from(canonical.artifact_count)
        .map_err(|_| "remote-output-transfer-artifact-count-conversion-failed".to_string())?;
    debug_assert_eq!(artifact_count, result.outputs.len() * REMOTE_TRANSFER_ARTIFACTS_PER_PATHINFO_OUTPUT);
    assert!(canonical.total_bytes > 0);
    Ok(())
}

pub(super) fn validate_output_transfer_manifest_artifacts(
    output: &RemoteProducedOutput,
    artifacts: &[crunch_build::distributed::RemoteTransferArtifact],
) -> Result<(), String> {
    let nar_id = remote_output_nar_artifact_id(&output.name, &output.logical_path)?;
    crunch_remote_core::transfer::validate_production_output_nar_artifact(
        artifacts
            .iter()
            .find(|artifact| artifact.artifact_id == nar_id)
            .map(production_output_manifest_artifact_facts),
        output.nar_payload_digest_blake3.as_deref(),
        output.nar_payload_size_bytes,
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let path_info = output.path_info.as_ref().ok_or_else(|| "remote-output-pathinfo-missing".to_string())?;
    let pathinfo_id = remote_output_pathinfo_artifact_id(&output.name, &output.logical_path)?;
    let pathinfo = artifacts.iter().find(|artifact| artifact.artifact_id == pathinfo_id).ok_or_else(|| {
        crunch_remote_core::transfer::ProductionOutputManifestBlocker::PathinfoManifestMissing
            .as_str()
            .to_string()
    })?;
    let pathinfo_bytes = serialize_remote_pathinfo_payload(path_info)?;
    crunch_remote_core::transfer::validate_production_output_pathinfo_artifact(
        Some(production_output_manifest_artifact_facts(pathinfo)),
        &pathinfo_bytes,
    )
    .map_err(|reason| reason.as_str().to_string())
}

pub(super) fn production_output_manifest_artifact_facts(
    artifact: &crunch_build::distributed::RemoteTransferArtifact,
) -> crunch_remote_core::transfer::ProductionOutputArtifactFacts<'_> {
    let kind = match artifact.artifact_kind {
        RemoteTransferArtifactKind::Nar => crunch_remote_core::transfer::ProductionOutputArtifactKind::Nar,
        RemoteTransferArtifactKind::PathInfo => crunch_remote_core::transfer::ProductionOutputArtifactKind::PathInfo,
        _ => crunch_remote_core::transfer::ProductionOutputArtifactKind::Other,
    };
    crunch_remote_core::transfer::ProductionOutputArtifactFacts {
        kind,
        digest_blake3: artifact.digest_blake3.as_str(),
        size_bytes: artifact.size_bytes,
    }
}

pub fn validate_remote_output_admission(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    result: &RemoteBuildFinished,
    transfer: &RemoteTransferReport,
    transfer_artifacts: &[RemoteOutputTransferArtifact],
) -> Result<RemoteOutputAdmissionReport, String> {
    validate_remote_output_scope(request, result)?;
    validate_remote_produced_outputs(request, result)?;
    validate_remote_output_transfer_artifacts(&request.request_id, &result.outputs, transfer_artifacts)?;
    validate_transfer_report(transfer)?;
    crunch_remote_core::output::validate_transfer_builder_key(crunch_remote_core::output::TransferBuilderKeyFacts {
        report_key: &transfer.verified_builder_key,
        result_key: &result.builder_signing_key_id,
    })
    .map_err(|reason| reason.as_str().to_string())?;
    match decide_output_trust(&result.builder_signing_key_id, trusted_output_keys, true) {
        OutputTrustDecision::Accept { key_id, trust_basis } => {
            let admission = RemoteOutputAdmissionReport {
                request_id: request.request_id.clone(),
                output_digest_blake3: result.output_digest_blake3.clone(),
                builder_signing_key_id: key_id,
                trust_basis,
                store_prefix: result.store_prefix.clone(),
                outputs: result.outputs.clone(),
                transfer_artifacts: transfer_artifacts.to_vec(),
                streamed_manifest: None,
                transfer: transfer.clone(),
            };
            debug_assert_eq!(admission.output_digest_blake3, result.output_digest_blake3);
            debug_assert_eq!(admission.transfer, *transfer);
            Ok(admission)
        }
        OutputTrustDecision::Reject(reason) => Err(reason),
    }
}

pub fn validate_remote_builder_response_output_import(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    response: &RemoteBuilderFrameResponse,
) -> Result<RemoteOutputAdmissionReport, String> {
    let output_frames = extract_output_import_frames(&response.response_frames, &request.request_id)?;
    if output_frames.transfer != &response.transfer {
        return Err("remote-output-transfer-report-mismatch".to_string());
    }
    if output_frames.result.outputs != response.outputs {
        return Err("remote-output-metadata-report-mismatch".to_string());
    }
    if output_frames.artifacts != response.transfer_artifacts {
        return Err("remote-output-transfer-artifact-report-mismatch".to_string());
    }
    validate_remote_output_admission(
        request,
        trusted_output_keys,
        output_frames.result,
        output_frames.transfer,
        &output_frames.artifacts,
    )
}

pub fn validate_remote_builder_frames_output_import(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    frames: &[RemoteFrame],
) -> Result<RemoteOutputAdmissionReport, String> {
    let output_frames = extract_output_import_frames(frames, &request.request_id)?;
    validate_remote_output_admission(
        request,
        trusted_output_keys,
        output_frames.result,
        output_frames.transfer,
        &output_frames.artifacts,
    )
}

pub fn validate_remote_stdio_output_import(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    transcript: &RemoteStdioTranscript,
) -> Result<RemoteOutputAdmissionReport, String> {
    let Some(streaming) = transcript.streaming_output.as_ref() else {
        return validate_remote_builder_frames_output_import(request, trusted_output_keys, &transcript.frames);
    };
    let (result, transfer) = extract_streaming_output_frames(&transcript.frames, &request.request_id)?;
    prevalidate_remote_streaming_output_metadata(request, trusted_output_keys, result)?;
    let policy = request.transfer_policy.ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    let manifest_frame = RemoteTransferManifestFrame {
        direction: crate::remote_transfer::RemoteTransferDirection::Download,
        manifest: streaming.manifest.clone(),
        manifest_digest_blake3: streaming.manifest_digest_blake3.clone(),
        actual_mode: transfer.mode,
        fallback_reason: transfer.fallback_reason.clone(),
    };
    validate_output_transfer_manifest_frame(request, result, &manifest_frame, policy)?;
    validate_streamed_output_receiver_files(result, streaming, policy)?;
    validate_transfer_report(transfer)?;
    crunch_remote_core::output::validate_transfer_builder_key(crunch_remote_core::output::TransferBuilderKeyFacts {
        report_key: &transfer.verified_builder_key,
        result_key: &result.builder_signing_key_id,
    })
    .map_err(|reason| reason.as_str().to_string())?;
    let OutputTrustDecision::Accept { key_id, trust_basis } =
        decide_output_trust(&result.builder_signing_key_id, trusted_output_keys, true)
    else {
        return Err("untrusted-output-key".to_string());
    };
    let admission = RemoteOutputAdmissionReport {
        request_id: request.request_id.clone(),
        output_digest_blake3: result.output_digest_blake3.clone(),
        builder_signing_key_id: key_id,
        trust_basis,
        store_prefix: result.store_prefix.clone(),
        outputs: result.outputs.clone(),
        transfer_artifacts: Vec::new(),
        streamed_manifest: Some(streaming.manifest.clone()),
        transfer: transfer.clone(),
    };
    debug_assert_eq!(admission.output_digest_blake3, result.output_digest_blake3);
    debug_assert_eq!(admission.transfer, *transfer);
    Ok(admission)
}

pub(super) fn extract_streaming_output_frames<'a>(
    frames: &'a [RemoteFrame],
    request_id: &str,
) -> Result<(&'a RemoteBuildFinished, &'a RemoteTransferReport), String> {
    let mut result = None;
    let mut transfer = None;
    let mut is_done = false;
    for frame in frames {
        match frame {
            RemoteFrame::BuildFinished { result: value } if result.replace(value).is_some() => {
                return Err("duplicate-build-finished-frame".to_string());
            }
            RemoteFrame::OutputTransferDone { report } if transfer.replace(report).is_some() => {
                return Err("duplicate-output-transfer-frame".to_string());
            }
            RemoteFrame::Done { request_id: value } => {
                if value != request_id || is_done {
                    return Err("remote-done-request-id-mismatch".to_string());
                }
                is_done = true;
            }
            RemoteFrame::OutputTransferArtifact { .. } => {
                return Err("remote-production-inline-output-artifact-forbidden".to_string());
            }
            RemoteFrame::Error { .. } => return Err("remote-builder-error-frame".to_string()),
            _ => {}
        }
    }
    if !is_done {
        return Err("missing-done-frame".to_string());
    }
    let result = result.ok_or_else(|| "missing-build-finished-frame".to_string())?;
    if result.request_id != request_id {
        return Err("remote-build-finished-request-id-mismatch".to_string());
    }
    let transfer = transfer.ok_or_else(|| "missing-output-transfer-frame".to_string())?;
    debug_assert_eq!(result.request_id, request_id);
    debug_assert!(is_done);
    Ok((result, transfer))
}

pub(super) fn validate_streamed_output_receiver_files(
    result: &RemoteBuildFinished,
    streaming: &RemoteStreamingOutputReceipt,
    policy: RemoteTransferPolicy,
) -> Result<(), String> {
    let canonical = canonicalize_remote_transfer_manifest(streaming.manifest.clone(), policy)
        .map_err(|reason| reason.as_str().to_string())?;
    let facts = crate::remote_transfer::probe_remote_transfer_receiver(
        &streaming.receiver_root,
        &canonical,
        crate::remote_transfer::RemoteTransferAdmissionFacts {
            required_closure_metadata_verified: true,
            path_info_admitted: true,
        },
    )?;
    if !facts.requested_content_identity_verified
        || facts.complete_artifact_ids.len() != canonical.manifest.artifacts.len()
    {
        return Err("remote-output-transfer-receiver-incomplete".to_string());
    }
    for output in &result.outputs {
        let path_info = output.path_info.as_ref().ok_or_else(|| "remote-output-pathinfo-missing".to_string())?;
        let pathinfo_id = remote_output_pathinfo_artifact_id(&output.name, &output.logical_path)?;
        let pathinfo_path =
            crate::remote_transfer::remote_transfer_received_artifact_path(&streaming.receiver_root, &pathinfo_id);
        let pathinfo_file = crate::remote_transfer::open_remote_transfer_authority_file(&pathinfo_path)
            .map_err(|err| format!("opening streamed PathInfo {}: {err}", pathinfo_path.display()))?;
        let mut observed_pathinfo = Vec::new();
        pathinfo_file
            .take(MAX_REMOTE_PATHINFO_READ_BYTES)
            .read_to_end(&mut observed_pathinfo)
            .map_err(|err| format!("reading streamed PathInfo {}: {err}", pathinfo_path.display()))?;
        if observed_pathinfo.len() > MAX_REMOTE_FRAME_BYTES {
            return Err("remote-output-streamed-pathinfo-too-large".to_string());
        }
        if observed_pathinfo != serialize_remote_pathinfo_payload(path_info)? {
            return Err("remote-output-streamed-pathinfo-mismatch".to_string());
        }
    }
    assert_eq!(facts.complete_artifact_ids.len(), canonical.manifest.artifacts.len());
    assert!(facts.requested_content_identity_verified);
    Ok(())
}

pub fn plan_remote_output_import_actions(
    request: &ConcreteBuildRequest,
    admission: &RemoteOutputAdmissionReport,
) -> Result<Vec<RemoteOutputImportAction>, String> {
    validate_admission_report_for_import(request, admission)?;
    let mut actions = Vec::with_capacity(admission.outputs.len());
    for output in &admission.outputs {
        actions.push(plan_remote_output_import_action(request, output, &admission.transfer_artifacts)?);
    }
    Ok(actions)
}

#[cfg(test)]
pub fn classify_remote_failure(phase: RemoteFailurePhase, reason: String) -> RemoteFailureClassification {
    use crunch_remote_core::failure::FailurePhase;
    use crunch_remote_core::failure::RetryClass;
    let core_phase = match phase {
        RemoteFailurePhase::TransportSetup => FailurePhase::TransportSetup,
        RemoteFailurePhase::Authentication => FailurePhase::Authentication,
        RemoteFailurePhase::RequestValidation => FailurePhase::RequestValidation,
        RemoteFailurePhase::InputSync => FailurePhase::InputSync,
        RemoteFailurePhase::Queue => FailurePhase::Queue,
        RemoteFailurePhase::BuildExecution => FailurePhase::BuildExecution,
        RemoteFailurePhase::OutputImport => FailurePhase::OutputImport,
    };
    let retry_class = match crunch_remote_core::failure::classify_failure(core_phase) {
        RetryClass::Retryable => RemoteRetryClass::Retryable,
        RetryClass::BuildOutcome => RemoteRetryClass::BuildOutcome,
        RetryClass::Terminal => RemoteRetryClass::Terminal,
    };
    remote_failure(phase, retry_class, reason)
}

pub(super) fn remote_failure(
    phase: RemoteFailurePhase,
    retry_class: RemoteRetryClass,
    reason: String,
) -> RemoteFailureClassification {
    RemoteFailureClassification {
        phase,
        retry_class,
        reason,
    }
}

pub(super) fn validate_admission_report_for_import(
    request: &ConcreteBuildRequest,
    admission: &RemoteOutputAdmissionReport,
) -> Result<(), String> {
    let result = RemoteBuildFinished {
        request_id: admission.request_id.clone(),
        output_digest_blake3: admission.output_digest_blake3.clone(),
        builder_signing_key_id: admission.builder_signing_key_id.clone(),
        store_prefix: admission.store_prefix.clone(),
        outputs: admission.outputs.clone(),
        usage: None,
    };
    let trusted = vec![admission.builder_signing_key_id.clone()];
    if admission.streamed_manifest.is_some() {
        prevalidate_remote_streaming_output_metadata(request, &trusted, &result)?;
        validate_transfer_report(&admission.transfer)?;
        return Ok(());
    }
    validate_remote_output_admission(request, &trusted, &result, &admission.transfer, &admission.transfer_artifacts)
        .map(|_| ())
}

pub(super) fn plan_remote_output_import_action(
    request: &ConcreteBuildRequest,
    output: &RemoteProducedOutput,
    transfer_artifacts: &[RemoteOutputTransferArtifact],
) -> Result<RemoteOutputImportAction, String> {
    let path_info = output.path_info.clone().ok_or_else(|| "remote-output-pathinfo-missing".to_string())?;
    let store_path = parse_remote_output_store_path(&output.logical_path, &request.store_prefix)?;
    validate_remote_output_pathinfo(output, &path_info, &store_path, &request.store_prefix)?;
    let nar_payload = remote_output_nar_payload_for_import(output, transfer_artifacts)?;
    Ok(RemoteOutputImportAction {
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        store_path,
        final_node: path_info.node.clone(),
        path_info,
        path_info_signing_key_id: output.path_info_signing_key_id.clone(),
        artifact_attestation_digest_blake3: output.artifact_attestation_digest_blake3.clone(),
        nar_payload,
        nar_path: None,
    })
}

pub(super) fn remote_output_nar_payload_for_import(
    output: &RemoteProducedOutput,
    transfer_artifacts: &[RemoteOutputTransferArtifact],
) -> Result<Option<Vec<u8>>, String> {
    if output.nar_payload_digest_blake3.is_none() && output.nar_payload_size_bytes.is_none() {
        return Ok(None);
    }
    let artifact = transfer_artifacts
        .iter()
        .find(|artifact| {
            artifact.output_name == output.name && artifact.artifact_kind == RemoteOutputTransferArtifactKind::Nar
        })
        .ok_or_else(|| "remote-output-nar-transfer-artifact-missing".to_string())?;
    if Some(artifact.digest_blake3.as_str()) != output.nar_payload_digest_blake3.as_deref() {
        return Err("remote-output-nar-transfer-digest-mismatch".to_string());
    }
    if Some(artifact.size_bytes) != output.nar_payload_size_bytes {
        return Err("remote-output-nar-transfer-size-mismatch".to_string());
    }
    Ok(Some(artifact.payload.clone()))
}

pub(super) struct RemoteStorePathInput<'a> {
    logical_path: &'a str,
    store_prefix: &'a str,
}

pub(super) const PARSE_REMOTE_OUTPUT_STORE_PATH: fn(&str, &str) -> Result<StorePath<String>, String> =
    |logical_path, store_prefix| {
        parse_remote_output_store_path_core(RemoteStorePathInput {
            logical_path,
            store_prefix,
        })
    };
pub(super) use PARSE_REMOTE_OUTPUT_STORE_PATH as parse_remote_output_store_path;

pub(super) fn parse_remote_output_store_path_core(
    input: RemoteStorePathInput<'_>,
) -> Result<StorePath<String>, String> {
    StorePath::from_absolute_path_with_prefix(input.logical_path.as_bytes(), input.store_prefix)
        .map_err(|_| "remote-output-store-path-invalid".to_string())
}

pub(super) fn validate_remote_output_pathinfo(
    output: &RemoteProducedOutput,
    path_info: &PathInfo,
    store_path: &StorePath<String>,
    store_prefix: &str,
) -> Result<(), String> {
    validate_remote_pathinfo_binding(RemotePathInfoBindingInput {
        output_name: &output.name,
        artifact_attestation_digest_blake3: &output.artifact_attestation_digest_blake3,
        path_info,
        store_path,
        store_prefix,
        signing_key_id: &output.path_info_signing_key_id,
        error_labels: RemotePathInfoErrorLabels {
            store_path_mismatch: "remote-output-pathinfo-store-path-mismatch",
            unsigned: "remote-output-pathinfo-unsigned",
            signing_key_mismatch: "remote-output-pathinfo-signing-key-mismatch",
            artifact_digest_failed: "remote-output-artifact-attestation-digest-failed",
            artifact_digest_mismatch: "remote-output-artifact-attestation-digest-mismatch",
        },
    })
}

#[derive(Clone, Copy)]
pub(super) struct RemotePathInfoErrorLabels {
    pub(super) store_path_mismatch: &'static str,
    pub(super) unsigned: &'static str,
    pub(super) signing_key_mismatch: &'static str,
    pub(super) artifact_digest_failed: &'static str,
    pub(super) artifact_digest_mismatch: &'static str,
}

pub(super) struct RemotePathInfoBindingInput<'a> {
    pub(super) output_name: &'a str,
    pub(super) artifact_attestation_digest_blake3: &'a str,
    pub(super) path_info: &'a PathInfo,
    pub(super) store_path: &'a StorePath<String>,
    pub(super) store_prefix: &'a str,
    pub(super) signing_key_id: &'a str,
    pub(super) error_labels: RemotePathInfoErrorLabels,
}

pub(super) fn validate_remote_pathinfo_binding(input: RemotePathInfoBindingInput<'_>) -> Result<(), String> {
    if input.path_info.store_path != *input.store_path {
        return Err(input.error_labels.store_path_mismatch.to_string());
    }
    if input.path_info.signatures.is_empty() {
        return Err(input.error_labels.unsigned.to_string());
    }
    if !pathinfo_has_signature_name(input.path_info, input.signing_key_id) {
        return Err(input.error_labels.signing_key_mismatch.to_string());
    }
    validate_remote_pathinfo_artifact_digest(&input)
}

pub(super) fn validate_remote_pathinfo_artifact_digest(input: &RemotePathInfoBindingInput<'_>) -> Result<(), String> {
    let digest = crunch_store::artifact_attestation_digest_for_pathinfo(
        input.store_prefix,
        input.path_info,
        input.output_name,
        None,
    )
    .map_err(|err| format!("{}: {err}", input.error_labels.artifact_digest_failed))?
    .to_hex();
    if digest != input.artifact_attestation_digest_blake3 {
        return Err(input.error_labels.artifact_digest_mismatch.to_string());
    }
    Ok(())
}

pub(super) fn pathinfo_has_signature_name(path_info: &PathInfo, signing_key_id: &str) -> bool {
    // Nix signature headers contain only names; output trust still matches public key material.
    let signing_key_name = signing_key_id.split_once(':').map_or(signing_key_id, |(name, _)| name);
    path_info.signatures.iter().any(|signature| signature.name().as_str() == signing_key_name)
}

pub(super) fn bounded_stderr_summary(stderr: &[u8]) -> String {
    let take_len = stderr.len().min(MAX_REMOTE_STDIO_STDERR_BYTES);
    let mut summary = String::from_utf8_lossy(&stderr[..take_len]).to_string();
    if stderr.len() > MAX_REMOTE_STDIO_STDERR_BYTES {
        summary.push_str(STDERR_TRUNCATION_MARKER);
    }
    summary
}

#[cfg(test)]
pub fn plan_session_lease(
    session_id: &str,
    uploaded_refs: &[String],
    output_refs: &[String],
) -> Result<RemoteSessionLeasePlan, String> {
    let plan = crunch_remote_core::lease::plan_session_lease(session_id, uploaded_refs, output_refs)
        .map_err(crunch_remote_core::lease::LeaseRefCountExceeded::diagnostic)?;
    Ok(RemoteSessionLeasePlan {
        session_id: plan.session_id,
        leased_refs: plan.leased_refs,
        release_when_done: plan.release_when_done,
    })
}

#[cfg(test)]
pub fn run_loopback_remote_session(
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client: &RemoteLoopbackClient,
) -> Result<RemoteLoopbackSessionReport, String> {
    validate_loopback_participants(builder, client)?;
    let accepted = expect_accepted_hello(&client.hello, builder)?;
    refuse_presentation_on_non_enforcing_path(&client.auth)?;
    expect_authorized_ticket(ticket, &client.auth, fixture_service_auth_facts(ticket))?;
    validate_concrete_request(&client.request, ticket)?;
    validate_input_manifest(&client.input_manifest, &client.request)?;
    let missing = derive_missing_inputs(&client.input_manifest.input_refs, &builder.present_input_refs)?;
    validate_missing_uploads(
        &missing,
        &client.uploaded_input_refs,
        client.request.upload_bytes,
        ticket.max_upload_bytes,
    )?;
    let output_digest = remote_loopback_output_digest(&client.request, &client.input_manifest.input_refs)?;
    let trusted_key = expect_output_trust(builder, client)?;
    redeem_after_queue(ticket, true)?;
    let transfer = plan_output_transfer(
        client.transfer_capabilities,
        builder.transfer_capabilities,
        REMOTE_LOOPBACK_OUTPUT_BYTES,
        &trusted_key,
    )?;
    let lease_plan =
        plan_session_lease(&client.session_id, &client.uploaded_input_refs, std::slice::from_ref(&output_digest))?;
    let session_receipt = RemoteLoopbackSessionReport {
        schema: "mantle-remote-loopback-session-v1".to_string(),
        binding: RemoteTransportBinding::Loopback,
        session_id: client.session_id.clone(),
        endpoint_id: builder.endpoint_id.clone(),
        accepted_capabilities: accepted.accepted_capabilities,
        missing_input_refs: missing,
        uploaded_input_refs: client.uploaded_input_refs.clone(),
        output_digest_blake3: output_digest,
        transfer,
        lease_plan,
        ticket_uses_remaining: ticket.uses_remaining,
        phases: vec![
            RemoteProtocolPhase::AwaitAuth,
            RemoteProtocolPhase::AwaitAuthOk,
            RemoteProtocolPhase::AwaitBuildRequest,
            RemoteProtocolPhase::AwaitInputManifest,
            RemoteProtocolPhase::AwaitMissingInputs,
            RemoteProtocolPhase::AwaitInputUpload,
            RemoteProtocolPhase::AwaitQueueAdmission,
            RemoteProtocolPhase::Queued,
            RemoteProtocolPhase::Building,
            RemoteProtocolPhase::AwaitOutputTransfer,
            RemoteProtocolPhase::Done,
        ],
        non_claims: vec![REMOTE_SESSION_NON_CLAIM.to_string()],
    };
    debug_assert_eq!(session_receipt.endpoint_id, builder.endpoint_id);
    debug_assert_eq!(session_receipt.ticket_uses_remaining, ticket.uses_remaining);
    Ok(session_receipt)
}

#[cfg(test)]
pub(super) fn validate_loopback_participants(
    builder: &RemoteLoopbackBuilder,
    client: &RemoteLoopbackClient,
) -> Result<(), String> {
    let _endpoint_id = crate::remote_nominal::RemoteEndpointId::new(&builder.endpoint_id)
        .map_err(|error| format!("remote-loopback-endpoint-{}", error.as_str()))?;
    let _session_id = crate::remote_nominal::RemoteProtocolSessionId::new(&client.session_id)
        .map_err(|error| format!("remote-loopback-session-{}", error.as_str()))?;
    if builder.store_prefix != client.request.store_prefix {
        return Err("remote-loopback-store-prefix-mismatch".to_string());
    }
    // r[impl remote_builds.transient_handle_introduction]
    if client.session_id != remote_client_session_id(&client.request.request_id) {
        return Err("remote-loopback-session-binding-mismatch".to_string());
    }
    Ok(())
}

pub(super) fn expect_accepted_hello(
    hello: &RemoteHello,
    builder: &RemoteLoopbackBuilder,
) -> Result<AcceptedHello, String> {
    match validate_hello(hello, &builder.endpoint_id, &builder.supported_capabilities) {
        ProtocolDecision::Proceed(accepted) => Ok(accepted),
        ProtocolDecision::Reject(reason) => Err(reason),
    }
}

pub(super) fn expect_authorized_ticket(
    ticket: &RemoteTicket,
    auth: &TicketAuthRequest,
    service_facts: RemoteTicketAuthFacts<'_>,
) -> Result<(), String> {
    match authorize_ticket(ticket, auth, service_facts) {
        TicketDecision::Authorized => Ok(()),
        TicketDecision::Reject(reason) => Err(reason),
    }
}

#[cfg(test)]
pub(super) fn expect_output_trust(
    builder: &RemoteLoopbackBuilder,
    client: &RemoteLoopbackClient,
) -> Result<String, String> {
    match decide_output_trust(
        &builder.signing_key_id,
        &client.trusted_output_keys,
        builder.store_prefix == client.request.store_prefix,
    ) {
        OutputTrustDecision::Accept { key_id, .. } => Ok(key_id),
        OutputTrustDecision::Reject(reason) => Err(reason),
    }
}

#[cfg(test)]
pub(super) fn remote_loopback_output_digest(
    request: &ConcreteBuildRequest,
    input_refs: &[String],
) -> Result<String, String> {
    let plan = plan_remote_executable_request(request)?;
    let executor = RemoteFixtureExecutor;
    let input_upload = RemoteInputUpload {
        request_id: request.request_id.clone(),
        refs: input_refs.to_vec(),
        byte_count: request.upload_bytes,
        artifacts: Vec::new(),
        streamed: false,
    };
    let execution = executor.execute(request, &plan, &input_upload)?;
    validate_remote_execution_outcome(&execution, request, &plan)?;
    Ok(execution.output_digest_blake3)
}

pub(super) fn take_hello<'a>(
    frames: &mut std::slice::Iter<'a, RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
) -> Result<&'a RemoteHello, String> {
    let frame = frames.next().ok_or_else(|| "missing-hello-frame".to_string())?;
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::ClientToBuilder, frame)?;
    match frame {
        RemoteFrame::Hello { hello } => Ok(hello),
        RemoteFrame::TraceContext { .. }
        | RemoteFrame::TraceContextAck { .. }
        | RemoteFrame::AuthTicket { .. }
        | RemoteFrame::AuthOk { .. }
        | RemoteFrame::BuildRequest { .. }
        | RemoteFrame::InputManifest { .. }
        | RemoteFrame::MissingInputs { .. }
        | RemoteFrame::InputUpload { .. }
        | RemoteFrame::TransferManifest { .. }
        | RemoteFrame::TransferDemand { .. }
        | RemoteFrame::TransferCredit { .. }
        | RemoteFrame::TransferAcknowledgement { .. }
        | RemoteFrame::TransferComplete { .. }
        | RemoteFrame::BuildQueued { .. }
        | RemoteFrame::BuildStarted { .. }
        | RemoteFrame::BuildFinished { .. }
        | RemoteFrame::OutputTransferArtifact { .. }
        | RemoteFrame::OutputTransferDone { .. }
        | RemoteFrame::Done { .. }
        | RemoteFrame::Error { .. } => Err("expected-hello-frame".to_string()),
    }
}

#[cfg(test)]
pub(super) fn fixture_service_auth_facts(ticket: &RemoteTicket) -> RemoteTicketAuthFacts<'_> {
    RemoteTicketAuthFacts {
        server_now_unix_s: ticket.created_unix_s.saturating_add(1),
        authenticated_client_endpoint: ticket.bound_client_endpoint.as_deref(),
    }
}

pub(super) fn take_auth(
    frames: &mut std::slice::Iter<'_, RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
    ticket: &RemoteTicket,
    service_facts: RemoteTicketAuthFacts<'_>,
) -> Result<(), String> {
    let frame = frames.next().ok_or_else(|| "missing-auth-ticket-frame".to_string())?;
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::ClientToBuilder, frame)?;
    let RemoteFrame::AuthTicket { auth } = frame else {
        return Err("expected-auth-ticket-frame".to_string());
    };
    refuse_presentation_on_non_enforcing_path(auth)?;
    expect_authorized_ticket(ticket, auth, service_facts)
}

pub(super) fn take_build_request<'a>(
    frames: &mut std::slice::Iter<'a, RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
    ticket: &RemoteTicket,
) -> Result<&'a ConcreteBuildRequest, String> {
    let frame = frames.next().ok_or_else(|| "missing-build-request-frame".to_string())?;
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::ClientToBuilder, frame)?;
    let RemoteFrame::BuildRequest { request } = frame else {
        return Err("expected-build-request-frame".to_string());
    };
    validate_concrete_request(request, ticket)?;
    Ok(request.as_ref())
}

pub(super) fn take_input_manifest<'a>(
    frames: &mut std::slice::Iter<'a, RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
    request: &ConcreteBuildRequest,
) -> Result<&'a RemoteInputManifest, String> {
    let frame = frames.next().ok_or_else(|| "missing-input-manifest-frame".to_string())?;
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::ClientToBuilder, frame)?;
    let RemoteFrame::InputManifest { manifest } = frame else {
        return Err("expected-input-manifest-frame".to_string());
    };
    validate_input_manifest(manifest, request)?;
    Ok(manifest)
}

pub(super) fn take_input_upload(
    frames: &mut std::slice::Iter<'_, RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
    request: &ConcreteBuildRequest,
    missing: &[String],
    ticket: &RemoteTicket,
) -> Result<RemoteInputUpload, String> {
    let frame = frames.next().ok_or_else(|| "missing-input-upload-frame".to_string())?;
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::ClientToBuilder, frame)?;
    let RemoteFrame::InputUpload { upload } = frame else {
        return Err("expected-input-upload-frame".to_string());
    };
    if upload.request_id != request.request_id {
        return Err("input-upload-request-id-mismatch".to_string());
    }
    validate_missing_uploads(missing, &upload.refs, upload.byte_count, ticket.max_upload_bytes)?;
    validate_remote_input_upload_artifacts(
        &request.request_id,
        &upload.refs,
        &request.source_input_refs,
        &upload.artifacts,
    )?;
    Ok(upload.clone())
}

pub(super) fn reject_extra_client_frames(extra: Option<&RemoteFrame>) -> Result<(), String> {
    if extra.is_some() {
        return Err("unexpected-extra-client-frame".to_string());
    }
    Ok(())
}

pub(super) fn request_ticket_id_from_frames(frames: &[RemoteFrame]) -> Result<&str, String> {
    for frame in frames {
        if let RemoteFrame::AuthTicket { auth } = frame {
            return Ok(&auth.ticket_id);
        }
    }
    Err("missing-auth-ticket-frame".to_string())
}

pub(super) struct BuildResponseFramesInput<'a> {
    pub(super) builder: &'a RemoteLoopbackBuilder,
    pub(super) request: &'a ConcreteBuildRequest,
    pub(super) input_upload: &'a RemoteInputUpload,
    pub(super) client_transfer: RemoteTransferCapabilities,
    pub(super) phase: RemoteProtocolPhase,
    pub(super) response_frames: Vec<RemoteFrame>,
    pub(super) missing: Vec<String>,
    pub(super) ticket_uses_remaining: u32,
    pub(super) executor: &'a dyn RemoteBuildExecutor,
}

pub(super) fn build_response_frames(input: BuildResponseFramesInput<'_>) -> Result<RemoteBuilderFrameResponse, String> {
    let BuildResponseFramesInput {
        builder,
        request,
        input_upload,
        client_transfer,
        mut phase,
        mut response_frames,
        missing,
        ticket_uses_remaining,
        executor,
    } = input;
    let plan = plan_remote_executable_request(request)?;
    push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::BuildQueued {
        request_id: request.request_id.clone(),
        session_id: request.request_id.clone(),
    })?;
    push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::BuildStarted {
        request_id: request.request_id.clone(),
    })?;
    let execution = executor.execute(request, &plan, input_upload)?;
    validate_remote_execution_outcome(&execution, request, &plan)?;
    validate_remote_execution_output_pathinfos(&execution.outputs, &builder.signing_key_id, &request.store_prefix)?;
    let outputs = sign_remote_execution_outputs(&execution.outputs, &builder.signing_key_id)?;
    push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::BuildFinished {
        result: RemoteBuildFinished {
            request_id: request.request_id.clone(),
            output_digest_blake3: execution.output_digest_blake3.clone(),
            builder_signing_key_id: builder.signing_key_id.clone(),
            store_prefix: request.store_prefix.clone(),
            outputs: outputs.clone(),
            usage: None,
        },
    })?;
    let transfer_artifacts = plan_output_transfer_artifacts(&request.request_id, &outputs, &execution.outputs)?;
    for artifact in &transfer_artifacts {
        push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::OutputTransferArtifact {
            artifact: artifact.clone(),
        })?;
    }
    let transfer = plan_output_transfer(
        client_transfer,
        builder.transfer_capabilities,
        execution.output_size_bytes,
        &builder.signing_key_id,
    )?;
    push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::OutputTransferDone {
        report: transfer.clone(),
    })?;
    push_builder_frame(&mut response_frames, &mut phase, RemoteFrame::Done {
        request_id: request.request_id.clone(),
    })?;
    let response = RemoteBuilderFrameResponse {
        response_frames,
        missing_input_refs: missing,
        execution_plan_digest_blake3: execution.plan_digest_blake3,
        output_digest_blake3: execution.output_digest_blake3,
        outputs,
        transfer_artifacts,
        transfer,
        ticket_uses_remaining,
    };
    debug_assert!(is_blake3_hex_digest(&response.output_digest_blake3));
    debug_assert!(!response.response_frames.is_empty());
    Ok(response)
}

pub(super) struct RemoteOutputImportFrames<'a> {
    pub(super) result: &'a RemoteBuildFinished,
    pub(super) transfer: &'a RemoteTransferReport,
    pub(super) artifacts: Vec<RemoteOutputTransferArtifact>,
}

pub(super) fn extract_output_import_frames<'a>(
    frames: &'a [RemoteFrame],
    expected_request_id: &str,
) -> Result<RemoteOutputImportFrames<'a>, String> {
    let mut result = None;
    let mut transfer = None;
    let mut artifacts = Vec::with_capacity(MAX_REMOTE_TRANSFER_ARTIFACTS);
    let mut is_done_seen = false;
    for frame in frames {
        match frame {
            RemoteFrame::BuildFinished { result: finished } if result.replace(finished).is_some() => {
                return Err("duplicate-build-finished-frame".to_string());
            }
            RemoteFrame::OutputTransferArtifact { artifact } => {
                if result.is_none() {
                    return Err("remote-output-transfer-artifact-before-build-result".to_string());
                }
                if transfer.is_some() || is_done_seen {
                    return Err("remote-output-transfer-artifact-after-transfer-done".to_string());
                }
                if artifact.request_id != expected_request_id {
                    return Err("remote-output-transfer-artifact-request-id-mismatch".to_string());
                }
                if artifacts.len() >= MAX_REMOTE_TRANSFER_ARTIFACTS {
                    return Err(format!(
                        "remote-output-transfer-artifact-count-exceeds-{MAX_REMOTE_TRANSFER_ARTIFACTS}"
                    ));
                }
                artifacts.push(artifact.clone());
            }
            RemoteFrame::OutputTransferDone { report } => {
                if result.is_none() {
                    return Err("remote-output-transfer-before-build-result".to_string());
                }
                if transfer.replace(report).is_some() {
                    return Err("duplicate-output-transfer-frame".to_string());
                }
            }
            RemoteFrame::Done { request_id } => {
                if request_id != expected_request_id {
                    return Err("remote-done-request-id-mismatch".to_string());
                }
                if transfer.is_none() {
                    return Err("remote-done-before-output-transfer".to_string());
                }
                if is_done_seen {
                    return Err("duplicate-done-frame".to_string());
                }
                is_done_seen = true;
            }
            RemoteFrame::Error { .. } => return Err("remote-builder-error-frame".to_string()),
            _ => {}
        }
    }
    if !is_done_seen {
        return Err("missing-done-frame".to_string());
    }
    let result = result.ok_or_else(|| "missing-build-finished-frame".to_string())?;
    let transfer = transfer.ok_or_else(|| "missing-output-transfer-frame".to_string())?;
    validate_remote_output_transfer_artifacts(expected_request_id, &result.outputs, &artifacts)?;
    let output_frames = RemoteOutputImportFrames {
        result,
        transfer,
        artifacts,
    };
    debug_assert_eq!(output_frames.result.request_id, expected_request_id);
    debug_assert!(output_frames.artifacts.len() <= MAX_REMOTE_TRANSFER_ARTIFACTS);
    Ok(output_frames)
}

pub(super) fn validate_remote_produced_outputs(
    request: &ConcreteBuildRequest,
    result: &RemoteBuildFinished,
) -> Result<(), String> {
    crunch_remote_core::output::validate_produced_output_metadata(
        request.expected_outputs.iter().map(|output| crunch_remote_core::receipt::ExpectedOutputFacts {
            name: &output.name,
            logical_path: output.logical_path.as_deref(),
        }),
        result.outputs.iter().map(remote_produced_output_facts),
        crunch_remote_core::output::ProducedOutputMetadataContext {
            reported_digest_blake3: &result.output_digest_blake3,
            builder_signing_key_id: &result.builder_signing_key_id,
            store_prefix: &request.store_prefix,
        },
    )
    .map_err(|reason| reason.as_str().to_string())
}
