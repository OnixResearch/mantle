#![forbid(unsafe_code)]

//! Pure remote-coordinator state types, worker placement, resource/batch validation, and status
//! snapshots.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteCoordinatorJobPhase {
    Queued,
    Running,
    Finished,
    Lost,
}

impl RemoteCoordinatorJobPhase {
    pub(super) fn is_live(self) -> bool {
        core_coordinator_job_phase(self).is_live()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WorkerResumeSummaryWire")]
pub struct RemoteWorkerResumeSummary {
    pub job_id: RemoteJobId,
    pub attempt_id: RemoteAttemptId,
    pub fence_generation: RemoteFenceGeneration,
    pub normalized_build_key: String,
    pub phase: RemoteCoordinatorJobPhase,
    pub result_available: bool,
    pub log_next_cursor: u64,
}

#[derive(Deserialize)]
struct WorkerResumeSummaryWire {
    job_id: RemoteJobId,
    #[serde(default = "absent_remote_value")]
    attempt_id: Option<RemoteAttemptId>,
    #[serde(default = "legacy_missing_fence_generation")]
    fence_generation: RemoteFenceGeneration,
    normalized_build_key: String,
    phase: RemoteCoordinatorJobPhase,
    result_available: bool,
    log_next_cursor: u64,
}

impl TryFrom<WorkerResumeSummaryWire> for RemoteWorkerResumeSummary {
    type Error = String;

    fn try_from(raw: WorkerResumeSummaryWire) -> Result<Self, Self::Error> {
        let attempt_id = match raw.attempt_id {
            Some(attempt_id) => attempt_id,
            None => RemoteAttemptId::new(LEGACY_MISSING_ATTEMPT_ID)
                .map_err(|err| format!("legacy-missing-attempt-id-invalid: {err:?}"))?,
        };
        Ok(Self {
            job_id: raw.job_id,
            attempt_id,
            fence_generation: raw.fence_generation,
            normalized_build_key: raw.normalized_build_key,
            phase: raw.phase,
            result_available: raw.result_available,
            log_next_cursor: raw.log_next_cursor,
        })
    }
}

pub(super) fn legacy_missing_fence_generation() -> RemoteFenceGeneration {
    RemoteFenceGeneration::INITIAL
}

pub(super) fn legacy_worker_generation() -> u64 {
    RemoteFenceGeneration::INITIAL.get()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkerRegistration {
    pub endpoint_id: String,
    pub protocol_version: u32,
    /// Monotonic worker incarnation and locality-fact generation. Workers must
    /// advance it before restart or any destructive content-cache transition.
    #[serde(default = "legacy_worker_generation")]
    pub worker_generation: u64,
    pub systems: Vec<String>,
    pub feature_labels: Vec<String>,
    pub sandbox_modes: Vec<String>,
    pub network_modes: Vec<String>,
    pub logical_store_prefixes: Vec<String>,
    pub concurrency: u32,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_inventory: Option<RemoteWorkerResourceInventory>,
    pub output_signing_key_ids: Vec<String>,
    pub resumable_jobs: Vec<RemoteWorkerResumeSummary>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub workspace_policy: Option<crate::remote_farm_config::RemoteWorkspacePolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCoordinatorBuildRequest {
    pub request: ConcreteBuildRequest,
    pub required_system: String,
    pub required_features: Vec<String>,
    pub required_sandbox_mode: String,
    pub required_network_mode: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_requirements: Option<RemoteResourceRequirements>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub locality_scope: Option<RemoteLocalityScope>,
    pub trusted_output_keys: Vec<String>,
    pub live_output_claims: Vec<String>,
    pub wait_for_worker: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteFailureDebugStatus {
    pub bundle_ref: String,
    pub capture_outcome_code: String,
    pub cleanup_status_code: String,
    pub immutable_log_available: bool,
    pub non_claim: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub worker_bundle_ref: Option<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub replay_attempt_identity: Option<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub replay_comparison_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCoordinatorJobSummary {
    pub job_id: RemoteJobId,
    pub normalized_build_key: String,
    pub assigned_worker_endpoint_id: Option<String>,
    pub phase: RemoteCoordinatorJobPhase,
    pub live_output_claims: Vec<String>,
    pub result_available: bool,
    pub lost_phase: Option<RemoteFailurePhase>,
    #[serde(default = "absent_remote_value")]
    pub immutable_log: Option<RemoteAttemptLogControlSummary>,
    #[serde(default = "absent_remote_value")]
    pub observability_health: Option<RemoteAttemptObservabilityHealth>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub failure_debug: Option<RemoteFailureDebugStatus>,
    pub short_error: Option<String>,
    #[serde(default = "absent_remote_value")]
    pub current_attempt: Option<RemoteAttemptState>,
    #[serde(default = "absent_remote_value")]
    pub transfer_checkpoint: Option<u64>,
    #[serde(default = "remote_zero_u64")]
    pub transferred_bytes: u64,
    #[serde(default = "remote_false")]
    pub output_admission_completed: bool,
    #[serde(default = "absent_remote_value")]
    pub last_attempt_reason_code: Option<RemoteAttemptReasonCode>,
    /// Persisted failure authority for the current attempt; an operator cannot
    /// upgrade a terminal failure into a retry by supplying a new class later.
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub last_attempt_failure_class: Option<RemoteAttemptFailureClass>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_requirements: Option<RemoteResourceRequirements>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_lease_id_blake3: Option<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_fit: Option<crunch_build::ResourceFitClass>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub locality: Option<RemoteVerifiedLocalitySummary>,
}

// r[impl external_batch_dispatchers.fenced_lifecycle]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalBatchCoordinatorRecord {
    pub submit_operation: ExternalBatchOperation,
    pub last_operation: ExternalBatchOperation,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub last_response: Option<ExternalBatchOperationResponse>,
    /// Persisted before invoking the provider; a crash or failed response save
    /// leaves this operation unknown until explicitly reconciled.
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub in_flight_operation: Option<ExternalBatchOperation>,
    pub reconcile_attempts: u32,
    pub worker_registered: bool,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub coordinator_job_id: Option<RemoteJobId>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_lease_id_blake3: Option<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub output_admission_digest_blake3: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalBatchAttemptStatus {
    pub dispatch_id_blake3: String,
    pub adapter_instance_id: String,
    pub dispatcher_profile_ref_blake3: String,
    pub provider_class: String,
    pub dispatcher_generation: u64,
    pub allocation_job_id: RemoteJobId,
    pub allocation_attempt_id: RemoteAttemptId,
    pub allocation_fence_generation: RemoteFenceGeneration,
    pub external_job_id: Option<String>,
    pub state: ExternalBatchJobState,
    pub resources: crunch_build::distributed::ExternalBatchResourceProjection,
    pub worker_endpoint_id: String,
    pub worker_registered: bool,
    pub coordinator_job_id: Option<RemoteJobId>,
    pub resource_lease_id_blake3: Option<String>,
    pub output_admission_completed: bool,
    pub reconcile_attempts: u32,
    pub reason_code: String,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalBatchPlanReport {
    pub schema: &'static str,
    pub dispatch_id_blake3: String,
    pub dispatcher_profile_ref_blake3: String,
    pub provider_class: String,
    pub worker_bootstrap_ref_blake3: String,
    pub semantic_capability_class: String,
    pub resources: crunch_build::distributed::ExternalBatchResourceProjection,
    pub startup_timeout_secs: u64,
    pub terminal_timeout_secs: u64,
    pub non_claims: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalBatchCompositionEvidence {
    pub schema: &'static str,
    pub dispatch_id_blake3: String,
    pub dispatcher_profile_ref_blake3: String,
    pub provider_class: String,
    pub external_job_id: String,
    pub queue_state: ExternalBatchJobState,
    pub resources: crunch_build::distributed::ExternalBatchResourceProjection,
    pub worker_endpoint_id: String,
    pub worker_registered: bool,
    pub coordinator_job_id: RemoteJobId,
    pub resource_lease_id_blake3: Option<String>,
    pub transfer_mode: RemoteTransferMode,
    pub output_admission_digest_blake3: String,
    pub output_trust_key_id: String,
    pub non_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(test), derive(Default))]
pub struct RemoteCoordinatorState {
    #[serde(default, skip_serializing)]
    pub(crate) persistence_revision: coordinator_merge::CoordinatorRevision,
    pub workers: BTreeMap<String, RemoteWorkerRegistration>,
    pub jobs: BTreeMap<RemoteJobId, RemoteCoordinatorJobSummary>,
    pub live_output_claims: BTreeMap<String, String>,
    #[serde(default = "empty_remote_map")]
    pub resource_leases: BTreeMap<String, RemoteResourceLease>,
    #[serde(default = "empty_remote_map")]
    pub verified_locality_observations: BTreeMap<String, RemoteVerifiedLocalitySummary>,
    #[serde(default = "empty_remote_map")]
    pub workspace_registrations: BTreeMap<String, crate::remote_farm_config::RemoteWorkspacePolicy>,
    #[serde(default = "empty_remote_map")]
    pub workspace_leases: BTreeMap<String, crunch_build::WorkspaceLeaseRecord>,
    #[serde(default = "empty_remote_map")]
    pub external_batch_attempts: BTreeMap<String, ExternalBatchCoordinatorRecord>,
    #[serde(default = "empty_remote_map")]
    pub gateway_attempts: BTreeMap<String, gateway::GatewayAttemptRecord>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub legacy_log_migration: Option<RemoteLegacyLogMigrationSummary>,
    /// When set, mutations auto-save to this directory for durability.
    #[serde(skip)]
    pub state_dir: Option<PathBuf>,
    /// Process-local diagnostic facts, never persisted as coordinator authority.
    #[serde(skip)]
    pub worker_demands: crunch_remote_core::demand::DemandBook,
    #[serde(skip)]
    pub(super) allow_volatile_test_state: bool,
}

// In tests, allow_volatile_test_state defaults to true (non-derivable); non-test builds derive
// Default.
#[cfg(test)]
impl Default for RemoteCoordinatorState {
    fn default() -> Self {
        Self {
            persistence_revision: coordinator_merge::CoordinatorRevision::default(),
            workers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            live_output_claims: BTreeMap::new(),
            resource_leases: BTreeMap::new(),
            verified_locality_observations: BTreeMap::new(),
            workspace_registrations: BTreeMap::new(),
            workspace_leases: BTreeMap::new(),
            external_batch_attempts: BTreeMap::new(),
            gateway_attempts: BTreeMap::new(),
            legacy_log_migration: None,
            state_dir: None,
            worker_demands: crunch_remote_core::demand::DemandBook::default(),
            allow_volatile_test_state: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "kebab-case")]
pub enum RemoteCoordinatorDispatchDecision {
    Dispatch {
        worker_endpoint_id: String,
        job_id: RemoteJobId,
        attempt_id: RemoteAttemptId,
        fence_generation: RemoteFenceGeneration,
        normalized_build_key: String,
        resource_fit: crunch_build::ResourceFitClass,
        locality: Option<Box<RemoteVerifiedLocalitySummary>>,
    },
    AttachExisting {
        job_id: RemoteJobId,
        normalized_build_key: String,
    },
    RedeliverResult {
        job_id: RemoteJobId,
        normalized_build_key: String,
    },
    Pending {
        reason: String,
    },
    Reject {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCoordinatorAttemptApplyResult {
    pub disposition: RemoteAttemptApplyDisposition,
    pub reason_code: RemoteAttemptReasonCode,
    pub output_admission_allowed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteFencedOutputAdmissionDecision {
    NoAdmission {
        attempt: RemoteCoordinatorAttemptApplyResult,
    },
    Admit {
        attempt: RemoteCoordinatorAttemptApplyResult,
        admission: Box<RemoteOutputAdmissionReport>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAttemptLogControlSummary {
    pub scope: RemoteAttemptLogScope,
    pub retention_policy: RemoteLogRetentionPolicy,
    pub retained_start_cursor: u64,
    pub next_cursor: u64,
    pub retained_record_count: u32,
    pub retained_payload_bytes: u64,
    pub head_record_blake3: Option<RemoteAttemptLogDigest>,
    pub head_segment_blake3: Option<RemoteAttemptLogDigest>,
    pub manifest_blake3: RemoteAttemptLogDigest,
    pub truncation_anchor_blake3: Option<RemoteAttemptLogDigest>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLegacyLogMigrationSummary {
    pub legacy_job_count: u32,
    pub legacy_chunk_count: u32,
    pub legacy_payload_bytes: u64,
    pub count_saturated: bool,
    pub classification: String,
    pub non_claim: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLogRetentionPolicy {
    pub max_chunks: usize,
    pub max_bytes: u64,
}

impl Default for RemoteLogRetentionPolicy {
    fn default() -> Self {
        Self {
            max_chunks: MAX_REMOTE_LOG_CHUNKS,
            max_bytes: MAX_REMOTE_LOG_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCoordinatorJobStatus {
    pub job_id: RemoteJobId,
    pub phase: RemoteCoordinatorJobPhase,
    pub worker_endpoint_id: Option<String>,
    pub short_error: Option<String>,
    pub immutable_log: Option<RemoteAttemptLogControlSummary>,
    pub observability_health: Option<RemoteAttemptObservabilityHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_debug: Option<RemoteFailureDebugStatus>,
    pub attempt_id: Option<RemoteAttemptId>,
    pub fence_generation: Option<RemoteFenceGeneration>,
    pub attempt_phase: Option<RemoteAttemptPhase>,
    pub attempt_reason_code: Option<RemoteAttemptReasonCode>,
    pub resource_requirements: Option<RemoteResourceRequirements>,
    pub resource_lease_id_blake3: Option<String>,
    pub resource_fit: Option<crunch_build::ResourceFitClass>,
    pub locality: Option<RemoteVerifiedLocalitySummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteWorkerStatus {
    pub endpoint_id: String,
    pub worker_generation: u64,
    pub systems: Vec<String>,
    pub feature_labels: Vec<String>,
    pub sandbox_modes: Vec<String>,
    pub network_modes: Vec<String>,
    pub logical_store_prefixes: Vec<String>,
    pub concurrency: u32,
    pub resource_inventory: Option<RemoteWorkerResourceInventory>,
    pub resource_remaining: Option<RemoteResourceAvailability>,
    pub output_signing_key_count: u32,
    pub resumable_job_count: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workspace_modes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_authority_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteFailureStatus {
    pub job_id: RemoteJobId,
    pub phase: RemoteCoordinatorJobPhase,
    pub lost_phase: Option<RemoteFailurePhase>,
    pub retry_class: RemoteRetryClass,
    pub short_error: Option<String>,
    pub attempt_reason_code: Option<RemoteAttemptReasonCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_debug: Option<RemoteFailureDebugStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteLogCursorStatus {
    pub job_id: RemoteJobId,
    pub attempt_id: Option<RemoteAttemptId>,
    pub fence_generation: Option<RemoteFenceGeneration>,
    pub retained_start_cursor: u64,
    pub next_cursor: u64,
    pub retained_record_count: u32,
    pub retained_payload_bytes: u64,
    pub head_record_blake3: Option<RemoteAttemptLogDigest>,
    pub head_segment_blake3: Option<RemoteAttemptLogDigest>,
    pub manifest_blake3: Option<RemoteAttemptLogDigest>,
    pub truncation_anchor_blake3: Option<RemoteAttemptLogDigest>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteCoordinatorStatusSnapshot {
    pub endpoint_id: String,
    pub configured_concurrency: u32,
    pub worker_count: u32,
    pub workers: Vec<RemoteWorkerStatus>,
    pub queued_jobs: Vec<RemoteCoordinatorJobStatus>,
    pub active_jobs: Vec<RemoteCoordinatorJobStatus>,
    pub recent_jobs: Vec<RemoteCoordinatorJobStatus>,
    pub recent_failures: Vec<RemoteFailureStatus>,
    pub log_cursors: Vec<RemoteLogCursorStatus>,
    pub attempt_reason_codes: Vec<RemoteAttemptReasonCode>,
    pub resource_leases: Vec<RemoteResourceLease>,
    pub external_batch_attempts: Vec<ExternalBatchAttemptStatus>,
    pub tickets: Vec<RemoteTicketView>,
    pub non_claims: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteReconnectDecision {
    SameSession,
    NewSession,
    BackoffRequired,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteLeaseReleaseDecision {
    Retain,
    Release,
}

pub(super) fn coordinator_phase_for_attempt(phase: RemoteAttemptPhase) -> RemoteCoordinatorJobPhase {
    match crunch_remote_core::attempt::coordinator_phase_for_attempt(phase) {
        crunch_remote_core::attempt::CoordinatorAttemptPhase::Queued => RemoteCoordinatorJobPhase::Queued,
        crunch_remote_core::attempt::CoordinatorAttemptPhase::Running => RemoteCoordinatorJobPhase::Running,
        crunch_remote_core::attempt::CoordinatorAttemptPhase::Finished => RemoteCoordinatorJobPhase::Finished,
        crunch_remote_core::attempt::CoordinatorAttemptPhase::Lost => RemoteCoordinatorJobPhase::Lost,
    }
}

pub(super) const fn core_coordinator_job_phase(
    phase: RemoteCoordinatorJobPhase,
) -> crunch_remote_core::attempt::CoordinatorAttemptPhase {
    match phase {
        RemoteCoordinatorJobPhase::Queued => crunch_remote_core::attempt::CoordinatorAttemptPhase::Queued,
        RemoteCoordinatorJobPhase::Running => crunch_remote_core::attempt::CoordinatorAttemptPhase::Running,
        RemoteCoordinatorJobPhase::Finished => crunch_remote_core::attempt::CoordinatorAttemptPhase::Finished,
        RemoteCoordinatorJobPhase::Lost => crunch_remote_core::attempt::CoordinatorAttemptPhase::Lost,
    }
}

pub(super) fn validate_coordinator_resource_state(state: &RemoteCoordinatorState) -> Result<(), String> {
    let inventories = state
        .workers
        .iter()
        .filter_map(|(endpoint_id, worker)| {
            worker.resource_inventory.clone().map(|inventory| (endpoint_id.clone(), inventory))
        })
        .collect::<BTreeMap<_, _>>();
    let leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
    validate_remote_resource_lease_snapshot(&inventories, &leases).map_err(|reason| reason.as_str().to_string())?;
    for job in state.jobs.values() {
        validate_job_resource_linkage(state, job)?;
        if let Some(locality) = &job.locality {
            validate_verified_locality_summary(locality)?;
            validate_locality_worker_binding(state, locality)?;
        }
    }
    for locality in state.verified_locality_observations.values() {
        validate_verified_locality_summary(locality)?;
        validate_locality_worker_binding(state, locality)?;
    }
    debug_assert_eq!(leases.len(), state.resource_leases.len());
    debug_assert!(state.verified_locality_observations.len() <= MAX_REMOTE_LOCALITY_OBSERVATIONS);
    Ok(())
}

pub(super) fn validate_job_resource_linkage(
    state: &RemoteCoordinatorState,
    job: &RemoteCoordinatorJobSummary,
) -> Result<(), String> {
    let is_live_lease_required = job.current_attempt.as_ref().is_some_and(|attempt| attempt.phase.is_live())
        && job.resource_requirements.is_some();
    if !is_live_lease_required {
        if job.resource_lease_id_blake3.is_some() {
            return Err("remote-resource-terminal-lease-retained".to_string());
        }
        return Ok(());
    }
    let lease_id = job
        .resource_lease_id_blake3
        .as_deref()
        .ok_or_else(|| "remote-resource-current-lease-missing".to_string())?;
    let lease = state
        .resource_leases
        .get(lease_id)
        .ok_or_else(|| "remote-resource-current-lease-missing".to_string())?;
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    let worker = job
        .assigned_worker_endpoint_id
        .as_deref()
        .ok_or_else(|| "remote-resource-current-worker-missing".to_string())?;
    let worker_generation = state
        .workers
        .get(worker)
        .map(|registration| registration.worker_generation)
        .ok_or_else(|| "remote-resource-current-worker-missing".to_string())?;
    if lease.scope.worker_endpoint_id != worker {
        return Err("remote-resource-job-lease-scope-mismatch".to_string());
    }
    if lease.scope.worker_generation != worker_generation {
        return Err("remote-resource-job-lease-scope-mismatch".to_string());
    }
    if lease.scope.job_id != job.job_id {
        return Err("remote-resource-job-lease-scope-mismatch".to_string());
    }
    if lease.scope.attempt_id != attempt.attempt_id {
        return Err("remote-resource-job-lease-scope-mismatch".to_string());
    }
    if lease.scope.fence_generation != attempt.fence_generation {
        return Err("remote-resource-job-lease-scope-mismatch".to_string());
    }
    if job.resource_fit.is_none() {
        return Err("remote-resource-fit-summary-missing".to_string());
    }
    debug_assert_eq!(lease.lease_id_blake3, lease_id);
    debug_assert!(job.resource_requirements.is_some());
    Ok(())
}

pub(super) fn validate_locality_worker_binding(
    state: &RemoteCoordinatorState,
    summary: &RemoteVerifiedLocalitySummary,
) -> Result<(), String> {
    let current_generation = state
        .workers
        .get(&summary.worker_endpoint_id)
        .map(|worker| worker.worker_generation)
        .ok_or_else(|| RemoteLocalityReasonCode::WorkerGenerationStale.as_str().to_string())?;
    if current_generation != summary.worker_generation {
        return Err(RemoteLocalityReasonCode::WorkerGenerationStale.as_str().to_string());
    }
    debug_assert!(current_generation > 0);
    debug_assert!(!summary.worker_endpoint_id.is_empty());
    Ok(())
}

pub(super) fn validate_verified_locality_summary(summary: &RemoteVerifiedLocalitySummary) -> Result<(), String> {
    if summary.schema != REMOTE_LOCALITY_SUMMARY_SCHEMA {
        return Err("remote-locality-summary-invalid".to_string());
    }
    if summary.worker_endpoint_id.is_empty() || summary.worker_generation == 0 {
        return Err("remote-locality-summary-invalid".to_string());
    }
    if !is_blake3_hex_digest(&summary.scope.manifest_digest_blake3) {
        return Err("remote-locality-summary-invalid".to_string());
    }
    if !is_blake3_hex_digest(&summary.scope.policy_digest_blake3) {
        return Err("remote-locality-summary-invalid".to_string());
    }
    let objects = summary
        .verified_present_object_count
        .checked_add(summary.missing_object_count)
        .ok_or_else(|| "remote-locality-object-count-overflow".to_string())?;
    let bytes = summary
        .verified_present_bytes
        .checked_add(summary.missing_bytes)
        .ok_or_else(|| "remote-locality-byte-count-overflow".to_string())?;
    if objects != summary.demanded_object_count || bytes != summary.demanded_bytes {
        return Err("remote-locality-summary-accounting-mismatch".to_string());
    }
    if summary.content_locality == crunch_build::ContentLocalityClass::FullyPresent
        && (summary.missing_object_count != 0
            || summary.missing_bytes != 0
            || summary.transfer_cost != crunch_build::TransferCostClass::None)
    {
        return Err("remote-locality-full-summary-invalid".to_string());
    }
    if summary.non_claims.is_empty() || summary.non_claims.len() > MAX_REMOTE_CAPABILITIES {
        return Err("remote-locality-non-claims-invalid".to_string());
    }
    debug_assert_eq!(objects, summary.demanded_object_count);
    debug_assert_eq!(bytes, summary.demanded_bytes);
    Ok(())
}

pub(super) fn validate_registered_workspace_request(
    endpoint_id: &str,
    policy: &crate::remote_farm_config::RemoteWorkspacePolicy,
    request: &crunch_build::WorkspaceLeaseRequest,
) -> Result<(), String> {
    if !policy.modes.contains(&crate::remote_farm_config::RemoteWorkspaceMode::MutableSession) {
        return Err("remote worker does not admit mutable-session workspaces".to_string());
    }
    if request.owner.worker_id != endpoint_id {
        return Err(crunch_build::WorkspaceReasonCode::WorkerMismatch.as_str().to_string());
    }
    if request.owner.authority_class != policy.authority_class {
        return Err(crunch_build::WorkspaceReasonCode::AuthorityMismatch.as_str().to_string());
    }
    if !policy.guest_paths.contains(&request.guest_path) {
        return Err(crunch_build::WorkspaceReasonCode::GuestPathInvalid.as_str().to_string());
    }
    let is_within_quota = request.quota.bytes_max <= policy.bytes_max
        && request.quota.files_max <= policy.files_max
        && request.quota.snapshots_max <= policy.snapshots_max;
    if !is_within_quota {
        return Err(crunch_build::WorkspaceReasonCode::QuotaExceeded.as_str().to_string());
    }
    debug_assert_eq!(request.owner.worker_id, endpoint_id);
    debug_assert!(policy.guest_paths.contains(&request.guest_path));
    Ok(())
}

pub(super) fn validate_external_batch_state(state: &RemoteCoordinatorState) -> Result<(), String> {
    if state.external_batch_attempts.len() > MAX_REMOTE_STATUS_ITEMS {
        return Err("external-batch-state-attempt-limit-exceeded".to_string());
    }
    let mut external_jobs = Vec::with_capacity(state.external_batch_attempts.len());
    for (dispatch_id, record) in &state.external_batch_attempts {
        if dispatch_id != &record.submit_operation.dispatch_id_blake3 {
            return Err("external-batch-state-dispatch-key-mismatch".to_string());
        }
        if record.submit_operation.operation != ExternalBatchOperationKind::Submit {
            return Err("external-batch-state-submit-operation-invalid".to_string());
        }
        if record.last_operation.dispatch_id_blake3 != *dispatch_id {
            return Err("external-batch-state-last-operation-mismatch".to_string());
        }
        if let Some(response) = record.last_response.as_ref() {
            crunch_build::distributed::validate_external_batch_response(&record.last_operation, response)?;
        } else if record.last_operation != record.submit_operation || record.in_flight_operation.is_none() {
            return Err("external-batch-state-unobserved-response-without-submit-reservation".to_string());
        }
        if record.reconcile_attempts > record.submit_operation.limits.max_reconcile_attempts {
            return Err("external-batch-state-reconcile-attempt-limit-exceeded".to_string());
        }
        if let Some(pending) = record.in_flight_operation.as_ref() {
            let expected = if pending.operation == ExternalBatchOperationKind::Submit {
                record.submit_operation.clone()
            } else {
                plan_external_batch_followup(
                    &record.submit_operation,
                    pending.operation,
                    pending.external_job_id.clone(),
                )?
            };
            if pending != &expected {
                return Err("external-batch-state-in-flight-operation-mismatch".to_string());
            }
        }
        if let Some(external_job_id) =
            record.last_response.as_ref().and_then(|response| response.external_job_id.as_deref())
        {
            let external_key = format!(
                "{}:{}:{}",
                record.submit_operation.adapter_instance_id,
                record.submit_operation.dispatcher_generation,
                external_job_id
            );
            let other_dispatch = external_jobs
                .iter()
                .find(|(known_key, _)| known_key == &external_key)
                .map(|(_, known_dispatch)| known_dispatch);
            let is_locator_conflict = other_dispatch.is_some_and(|other| other != dispatch_id);
            if is_locator_conflict {
                return Err("external-batch-state-external-job-id-conflict".to_string());
            }
            external_jobs.push((external_key, dispatch_id.clone()));
        }
        if record.worker_registered {
            let worker = state
                .workers
                .get(&record.submit_operation.expected_worker_endpoint_id)
                .ok_or_else(|| "external-batch-state-registered-worker-missing".to_string())?;
            if worker.worker_generation != record.submit_operation.dispatcher_generation {
                return Err("external-batch-state-worker-generation-mismatch".to_string());
            }
        }
        validate_external_batch_coordinator_link(state, record)?;
    }
    debug_assert_eq!(external_jobs.len(), external_jobs.iter().map(|(key, _)| key).collect::<BTreeSet<_>>().len());
    debug_assert!(state.external_batch_attempts.len() <= MAX_REMOTE_STATUS_ITEMS);
    Ok(())
}

pub(super) fn validate_external_batch_coordinator_link(
    state: &RemoteCoordinatorState,
    record: &ExternalBatchCoordinatorRecord,
) -> Result<(), String> {
    let Some(job_id) = record.coordinator_job_id.as_ref() else {
        if record.resource_lease_id_blake3.is_some() || record.output_admission_digest_blake3.is_some() {
            return Err("external-batch-state-unbound-coordinator-facts".to_string());
        }
        return Ok(());
    };
    let job = state.jobs.get(job_id).ok_or_else(|| "external-batch-state-coordinator-job-missing".to_string())?;
    if job.normalized_build_key != record.submit_operation.normalized_build_key
        || job.assigned_worker_endpoint_id.as_deref()
            != Some(record.submit_operation.expected_worker_endpoint_id.as_str())
    {
        return Err("external-batch-state-coordinator-job-mismatch".to_string());
    }
    let is_current_attempt_live = job.current_attempt.as_ref().is_some_and(|attempt| attempt.phase.is_live());
    if is_current_attempt_live && record.resource_lease_id_blake3 != job.resource_lease_id_blake3 {
        return Err("external-batch-state-resource-lease-mismatch".to_string());
    }
    if record.output_admission_digest_blake3.is_some() && !job.output_admission_completed {
        return Err("external-batch-state-output-admission-mismatch".to_string());
    }
    debug_assert_eq!(job.normalized_build_key, record.submit_operation.normalized_build_key);
    debug_assert_eq!(
        job.assigned_worker_endpoint_id.as_deref(),
        Some(record.submit_operation.expected_worker_endpoint_id.as_str())
    );
    Ok(())
}

pub(super) fn conflicting_live_output_claim(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
    normalized_key: &str,
) -> Option<String> {
    for claim in &request.live_output_claims {
        if let Some(owner_key) = state.live_output_claims.get(claim)
            && owner_key != normalized_key
        {
            return Some("live-output-claim-conflict".to_string());
        }
    }
    None
}

pub(super) fn existing_job_decision(
    state: &RemoteCoordinatorState,
    normalized_key: &str,
) -> Option<RemoteCoordinatorDispatchDecision> {
    state
        .jobs
        .values()
        .find(|job| job.normalized_build_key == normalized_key)
        .map(existing_job_to_dispatch_decision)
}

pub(super) fn existing_job_to_dispatch_decision(
    job: &RemoteCoordinatorJobSummary,
) -> RemoteCoordinatorDispatchDecision {
    match job.phase {
        RemoteCoordinatorJobPhase::Finished if job.result_available => {
            RemoteCoordinatorDispatchDecision::RedeliverResult {
                job_id: job.job_id.clone(),
                normalized_build_key: job.normalized_build_key.clone(),
            }
        }
        RemoteCoordinatorJobPhase::Lost => RemoteCoordinatorDispatchDecision::Reject {
            reason: job
                .last_attempt_reason_code
                .map(RemoteAttemptReasonCode::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "restart-state-unavailable-phase-{}",
                        job.lost_phase.map(RemoteFailurePhase::as_status_label).unwrap_or("unknown")
                    )
                }),
        },
        _ => RemoteCoordinatorDispatchDecision::AttachExisting {
            job_id: job.job_id.clone(),
            normalized_build_key: job.normalized_build_key.clone(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CoordinatorWorkerPlacement {
    pub(super) worker_endpoint_id: String,
    pub(super) resource_fit: crunch_build::ResourceFitClass,
    pub(super) locality: Option<RemoteVerifiedLocalitySummary>,
}

pub(super) fn select_coordinator_worker(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
) -> Result<Option<CoordinatorWorkerPlacement>, String> {
    let placements = coordinator_worker_placement_candidates(state, request)?;
    if placements.is_empty() {
        return Ok(None);
    }
    let facts = placements
        .iter()
        .map(|placement| RemoteWorkerPlacementFacts {
            worker_endpoint_id: placement.worker_endpoint_id.clone(),
            resource_fit: placement.resource_fit,
            content_locality: placement
                .locality
                .as_ref()
                .map_or(crunch_build::ContentLocalityClass::Unknown, |summary| summary.content_locality),
            transfer_cost: placement
                .locality
                .as_ref()
                .map_or(crunch_build::TransferCostClass::Unknown, |summary| summary.transfer_cost),
        })
        .collect::<Vec<_>>();
    let scheduling_policy = crunch_build::SchedulingPolicy {
        schema: crunch_build::scheduling::SCHEDULING_POLICY_SCHEMA.to_string(),
        policy_id: crunch_build::scheduling::DEFAULT_SCHEDULING_POLICY_ID.to_string(),
        preference_order: vec![
            crunch_build::scheduling::PreferenceField::KnownGraph,
            crunch_build::scheduling::PreferenceField::ResourceFit,
            crunch_build::scheduling::PreferenceField::LocalityTransfer,
        ],
        aged_after_epochs: crunch_build::scheduling::DEFAULT_AGED_AFTER_EPOCHS,
        protected_after_epochs: crunch_build::scheduling::DEFAULT_PROTECTED_AFTER_EPOCHS,
    };
    let ranked = rank_remote_worker_placement_candidates(&scheduling_policy, &facts)
        .map_err(|reason| reason.as_str().to_string())?;
    let selected = &ranked[0].worker_endpoint_id;
    let placement = placements
        .into_iter()
        .find(|placement| &placement.worker_endpoint_id == selected)
        .ok_or_else(|| "remote-worker-placement-selection-missing".to_string())?;
    debug_assert!(!placement.worker_endpoint_id.is_empty());
    // Constrained describes post-reservation headroom, not failed admission.
    debug_assert_eq!(
        request.resource_requirements.is_some(),
        placement.resource_fit != crunch_build::ResourceFitClass::Unknown
    );
    Ok(Some(placement))
}

pub(super) fn coordinator_worker_placement_candidates(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
) -> Result<Vec<CoordinatorWorkerPlacement>, String> {
    let active_leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
    let mut placements = Vec::with_capacity(state.workers.len());
    for worker in state.workers.values() {
        if worker_satisfies_request(worker, request).is_err()
            || active_jobs_for_worker(state, &worker.endpoint_id) >= worker.concurrency
        {
            continue;
        }
        let resource_fit = match (&request.resource_requirements, &worker.resource_inventory) {
            (Some(requirements), Some(inventory)) => {
                match plan_remote_resource_availability(&worker.endpoint_id, inventory, requirements, &active_leases) {
                    Ok(plan) => plan.resource_fit,
                    Err(_) => continue,
                }
            }
            (Some(_), None) => continue,
            (None, _) => crunch_build::ResourceFitClass::Unknown,
        };
        placements.push(CoordinatorWorkerPlacement {
            worker_endpoint_id: worker.endpoint_id.clone(),
            resource_fit,
            locality: matching_verified_locality(state, worker, request),
        });
    }
    debug_assert!(placements.len() <= state.workers.len());
    debug_assert!(placements.iter().all(|placement| !placement.worker_endpoint_id.is_empty()));
    Ok(placements)
}

pub(super) fn matching_verified_locality(
    state: &RemoteCoordinatorState,
    worker: &RemoteWorkerRegistration,
    request: &RemoteCoordinatorBuildRequest,
) -> Option<RemoteVerifiedLocalitySummary> {
    let scope = request.locality_scope.as_ref()?;
    state
        .verified_locality_observations
        .values()
        .find(|summary| {
            summary.worker_endpoint_id == worker.endpoint_id
                && summary.worker_generation == worker.worker_generation
                && summary.scope == *scope
        })
        .cloned()
}

pub(super) fn no_matching_worker_reason(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
) -> String {
    debug_assert!(state.workers.len() <= MAX_REMOTE_STATUS_ITEMS);
    debug_assert!(!request.required_system.is_empty());
    if state.workers.is_empty() {
        return "no-workers-registered".to_string();
    }
    for worker in state.workers.values() {
        if let Err(reason) = worker_satisfies_request(worker, request) {
            return reason;
        }
        if active_jobs_for_worker(state, &worker.endpoint_id) >= worker.concurrency {
            return "worker-concurrency-limit".to_string();
        }
        if request.resource_requirements.is_some() && worker.resource_inventory.is_none() {
            return "remote-worker-resource-inventory-missing".to_string();
        }
        if let (Some(requirements), Some(inventory)) = (&request.resource_requirements, &worker.resource_inventory) {
            let leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
            if let Err(reason) =
                plan_remote_resource_availability(&worker.endpoint_id, inventory, requirements, &leases)
            {
                return reason.as_str().to_string();
            }
        }
    }
    "capability-mismatch".to_string()
}

pub(super) fn worker_satisfies_request(
    worker: &RemoteWorkerRegistration,
    request: &RemoteCoordinatorBuildRequest,
) -> Result<(), String> {
    validate_worker_registration(worker)?;
    validate_coordinator_build_request(request)?;
    require_member("system", &worker.systems, &request.required_system)?;
    require_all_members("feature", &worker.feature_labels, &request.required_features)?;
    require_member("sandbox", &worker.sandbox_modes, &request.required_sandbox_mode)?;
    require_member("network", &worker.network_modes, &request.required_network_mode)?;
    require_member("store-prefix", &worker.logical_store_prefixes, &request.request.store_prefix)?;
    if !worker.output_signing_key_ids.iter().any(|key| request.trusted_output_keys.contains(key)) {
        return Err("output-trust-mismatch".to_string());
    }
    Ok(())
}

pub(super) fn require_member(label: &str, available: &[String], required: &str) -> Result<(), String> {
    if available.iter().any(|value| value == required) {
        return Ok(());
    }
    Err(format!("remote-worker-{label}-mismatch"))
}

pub(super) fn require_all_members(label: &str, available: &[String], required: &[String]) -> Result<(), String> {
    for value in required {
        require_member(label, available, value)?;
    }
    Ok(())
}

pub(super) fn active_jobs_for_worker(state: &RemoteCoordinatorState, endpoint_id: &str) -> u32 {
    state
        .jobs
        .values()
        .filter(|job| job.assigned_worker_endpoint_id.as_deref() == Some(endpoint_id))
        .filter(|job| job.phase.is_live())
        .count()
        .try_into()
        .unwrap_or(MAX_REMOTE_WORKER_CONCURRENCY)
}

pub(super) fn coordinator_job_id(
    normalized_key: &str,
    assignment_nonce: &RemoteAssignmentNonce,
) -> Result<RemoteJobId, String> {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "kind", REMOTE_COORDINATOR_JOB_ID_LABEL);
    hash_labeled_str(&mut hasher, "normalized-key", normalized_key);
    hash_labeled_str(&mut hasher, "assignment-nonce", assignment_nonce.as_str());
    let digest = hasher.finalize().to_hex().to_string();
    RemoteJobId::new(digest).map_err(|reason| reason.as_str().to_string())
}

pub(super) fn validate_log_policy(policy: RemoteLogRetentionPolicy) -> Result<(), String> {
    if policy.max_chunks == 0 || policy.max_chunks > MAX_REMOTE_LOG_CHUNKS {
        return Err("remote-log-chunk-limit-invalid".to_string());
    }
    if policy.max_bytes == 0 || policy.max_bytes > MAX_REMOTE_LOG_BYTES {
        return Err("remote-log-byte-limit-invalid".to_string());
    }
    Ok(())
}

pub fn coordinator_status_snapshot(
    endpoint_id: &str,
    configured_concurrency: u32,
    state: &RemoteCoordinatorState,
    transient_attempt_reason_codes: &[RemoteAttemptReasonCode],
    tickets: &[RemoteTicket],
) -> Result<RemoteCoordinatorStatusSnapshot, String> {
    if endpoint_id.is_empty() {
        return Err("remote-status-endpoint-empty".to_string());
    }
    if configured_concurrency == 0 || configured_concurrency > MAX_REMOTE_WORKER_CONCURRENCY {
        return Err("remote-status-concurrency-invalid".to_string());
    }
    validate_coordinator_resource_state(state)?;
    if state.jobs.len() > MAX_REMOTE_STATUS_ITEMS
        || state.external_batch_attempts.len() > MAX_REMOTE_STATUS_ITEMS
        || tickets.len() > MAX_REMOTE_STATUS_ITEMS
    {
        return Err(format!("remote-status-item-count-exceeds-{MAX_REMOTE_STATUS_ITEMS}"));
    }
    let mut queued_jobs = Vec::with_capacity(state.jobs.len());
    let mut active_jobs = Vec::with_capacity(state.jobs.len());
    let mut recent_jobs = Vec::with_capacity(state.jobs.len());
    let mut recent_failures = Vec::with_capacity(state.jobs.len());
    let mut log_cursors = Vec::with_capacity(state.jobs.len());
    for job in state.jobs.values() {
        push_status_job(&mut queued_jobs, &mut active_jobs, &mut recent_jobs, state, job)?;
        push_status_failure(&mut recent_failures, job);
        log_cursors.push(coordinator_log_cursor_status(state, job)?);
    }
    let snapshot = RemoteCoordinatorStatusSnapshot {
        endpoint_id: endpoint_id.to_string(),
        configured_concurrency,
        worker_count: bounded_runtime_count_u32(state.workers.len())?,
        workers: state
            .workers
            .values()
            .map(|worker| remote_worker_status(state, worker))
            .collect::<Result<Vec<_>, _>>()?,
        queued_jobs,
        active_jobs,
        recent_jobs,
        recent_failures,
        log_cursors,
        attempt_reason_codes: transient_attempt_reason_codes
            .iter()
            .copied()
            .chain(state.jobs.values().filter_map(|job| job.last_attempt_reason_code))
            .take(MAX_REMOTE_STATUS_ITEMS)
            .collect(),
        resource_leases: state.resource_leases.values().take(MAX_REMOTE_STATUS_ITEMS).cloned().collect(),
        external_batch_attempts: state.external_batch_attempts.values().map(external_batch_attempt_status).collect(),
        tickets: tickets.iter().map(redacted_ticket_view).collect(),
        non_claims: REMOTE_RESOURCE_STATUS_NON_CLAIMS
            .iter()
            .copied()
            .chain(std::iter::once(EXTERNAL_BATCH_NON_CLAIM))
            .map(str::to_string)
            .collect(),
    };
    debug_assert_eq!(snapshot.endpoint_id, endpoint_id);
    debug_assert_eq!(snapshot.log_cursors.len(), state.jobs.len());
    Ok(snapshot)
}

pub(super) fn external_batch_attempt_status(record: &ExternalBatchCoordinatorRecord) -> ExternalBatchAttemptStatus {
    ExternalBatchAttemptStatus {
        dispatch_id_blake3: record.submit_operation.dispatch_id_blake3.clone(),
        adapter_instance_id: bounded_untrusted_text(&record.submit_operation.adapter_instance_id),
        dispatcher_profile_ref_blake3: record.submit_operation.dispatcher_profile_ref_blake3.clone(),
        provider_class: bounded_untrusted_text(&record.submit_operation.provider_class),
        dispatcher_generation: record.submit_operation.dispatcher_generation,
        allocation_job_id: record.submit_operation.job_id.clone(),
        allocation_attempt_id: record.submit_operation.attempt_id.clone(),
        allocation_fence_generation: record.submit_operation.fence_generation,
        external_job_id: record
            .last_response
            .as_ref()
            .and_then(|response| response.external_job_id.as_deref())
            .map(bounded_untrusted_text),
        state: if record.in_flight_operation.is_some() {
            ExternalBatchJobState::Unknown
        } else {
            record.last_response.as_ref().map_or(ExternalBatchJobState::Unknown, |response| response.state)
        },
        resources: record.submit_operation.resources.clone(),
        worker_endpoint_id: bounded_untrusted_text(&record.submit_operation.expected_worker_endpoint_id),
        worker_registered: record.worker_registered,
        coordinator_job_id: record.coordinator_job_id.clone(),
        resource_lease_id_blake3: record.resource_lease_id_blake3.clone(),
        output_admission_completed: record.output_admission_digest_blake3.is_some(),
        reconcile_attempts: record.reconcile_attempts,
        reason_code: if record.in_flight_operation.is_some() {
            "external-batch-operation-outcome-unknown".to_string()
        } else {
            record.last_response.as_ref().map_or_else(
                || "external-batch-response-unobserved".to_string(),
                |response| bounded_untrusted_text(&response.reason_code),
            )
        },
    }
}

pub(super) fn remote_worker_status(
    state: &RemoteCoordinatorState,
    worker: &RemoteWorkerRegistration,
) -> Result<RemoteWorkerStatus, String> {
    let resource_remaining = match &worker.resource_inventory {
        Some(inventory) => Some(
            remote_resource_remaining_capacity(
                &worker.endpoint_id,
                inventory,
                &state.resource_leases.values().cloned().collect::<Vec<_>>(),
            )
            .map_err(|reason| reason.as_str().to_string())?,
        ),
        None => None,
    };
    let status = RemoteWorkerStatus {
        endpoint_id: worker.endpoint_id.clone(),
        worker_generation: worker.worker_generation,
        systems: bounded_string_list(&worker.systems),
        feature_labels: bounded_string_list(&worker.feature_labels),
        sandbox_modes: bounded_string_list(&worker.sandbox_modes),
        network_modes: bounded_string_list(&worker.network_modes),
        logical_store_prefixes: bounded_string_list(&worker.logical_store_prefixes),
        concurrency: worker.concurrency,
        resource_inventory: worker.resource_inventory.clone(),
        resource_remaining,
        output_signing_key_count: bounded_runtime_count_u32(worker.output_signing_key_ids.len())?,
        resumable_job_count: bounded_runtime_count_u32(worker.resumable_jobs.len())?,
        workspace_modes: worker
            .workspace_policy
            .as_ref()
            .map(|policy| policy.modes.iter().map(|mode| mode.as_str().to_string()).collect())
            .unwrap_or_default(),
        workspace_authority_class: worker
            .workspace_policy
            .as_ref()
            .map(|policy| bounded_untrusted_text(&policy.authority_class)),
    };
    debug_assert_eq!(status.endpoint_id, worker.endpoint_id);
    debug_assert_eq!(status.worker_generation, worker.worker_generation);
    Ok(status)
}

pub(super) fn bounded_string_list(values: &[String]) -> Vec<String> {
    values.iter().take(MAX_REMOTE_STATUS_ITEMS).map(|value| bounded_untrusted_text(value)).collect()
}

pub(super) fn push_status_failure(recent_failures: &mut Vec<RemoteFailureStatus>, job: &RemoteCoordinatorJobSummary) {
    if job.phase != RemoteCoordinatorJobPhase::Lost && job.short_error.is_none() {
        return;
    }
    recent_failures.push(RemoteFailureStatus {
        job_id: job.job_id.clone(),
        phase: job.phase,
        lost_phase: job.lost_phase,
        retry_class: RemoteRetryClass::Terminal,
        short_error: job.short_error.as_deref().map(bounded_untrusted_text),
        attempt_reason_code: job.last_attempt_reason_code,
        failure_debug: job.failure_debug.clone(),
    });
}

pub(super) fn coordinator_log_cursor_status(
    _state: &RemoteCoordinatorState,
    job: &RemoteCoordinatorJobSummary,
) -> Result<RemoteLogCursorStatus, String> {
    let summary = job.immutable_log.as_ref();
    Ok(RemoteLogCursorStatus {
        job_id: job.job_id.clone(),
        attempt_id: summary.map(|value| value.scope.attempt_id.clone()),
        fence_generation: summary.map(|value| value.scope.fence_generation),
        retained_start_cursor: summary.map_or(0, |value| value.retained_start_cursor),
        next_cursor: summary.map_or(0, |value| value.next_cursor),
        retained_record_count: summary.map_or(0, |value| value.retained_record_count),
        retained_payload_bytes: summary.map_or(0, |value| value.retained_payload_bytes),
        head_record_blake3: summary.and_then(|value| value.head_record_blake3.clone()),
        head_segment_blake3: summary.and_then(|value| value.head_segment_blake3.clone()),
        manifest_blake3: summary.map(|value| value.manifest_blake3.clone()),
        truncation_anchor_blake3: summary.and_then(|value| value.truncation_anchor_blake3.clone()),
        truncated: summary.is_some_and(|value| value.truncated),
    })
}

pub(super) fn bounded_untrusted_text(value: &str) -> String {
    if text_looks_secret_bearing(value) {
        return SECRET_REDACTION.to_string();
    }
    let sanitized = value.chars().map(|ch| if ch.is_control() { '�' } else { ch }).collect::<String>();
    if sanitized.len() <= MAX_REMOTE_STATUS_DIAGNOSTIC_BYTES {
        return sanitized;
    }
    let mut bounded = String::new();
    for ch in sanitized.chars() {
        if bounded.len().saturating_add(ch.len_utf8()) > MAX_REMOTE_STATUS_DIAGNOSTIC_BYTES {
            break;
        }
        bounded.push(ch);
    }
    bounded.push_str("<truncated>");
    bounded
}

pub(super) fn text_looks_secret_bearing(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("token=")
        || lower.contains("secret")
        || lower.contains("private-key")
        || lower.contains("/home/")
}

pub(super) fn push_status_job(
    queued: &mut Vec<RemoteCoordinatorJobStatus>,
    active: &mut Vec<RemoteCoordinatorJobStatus>,
    recent: &mut Vec<RemoteCoordinatorJobStatus>,
    state: &RemoteCoordinatorState,
    job: &RemoteCoordinatorJobSummary,
) -> Result<(), String> {
    let status = coordinator_job_status(state, job)?;
    match job.phase {
        RemoteCoordinatorJobPhase::Queued => queued.push(status),
        RemoteCoordinatorJobPhase::Running => active.push(status),
        RemoteCoordinatorJobPhase::Finished | RemoteCoordinatorJobPhase::Lost => recent.push(status),
    }
    Ok(())
}

pub(super) fn coordinator_job_status(
    _state: &RemoteCoordinatorState,
    job: &RemoteCoordinatorJobSummary,
) -> Result<RemoteCoordinatorJobStatus, String> {
    Ok(RemoteCoordinatorJobStatus {
        job_id: job.job_id.clone(),
        phase: job.phase,
        worker_endpoint_id: job.assigned_worker_endpoint_id.clone(),
        short_error: job.short_error.as_deref().map(bounded_untrusted_text),
        immutable_log: job.immutable_log.clone(),
        observability_health: job.observability_health.clone(),
        failure_debug: job.failure_debug.clone(),
        attempt_id: job.current_attempt.as_ref().map(|attempt| attempt.attempt_id.clone()),
        fence_generation: job.current_attempt.as_ref().map(|attempt| attempt.fence_generation),
        attempt_phase: job.current_attempt.as_ref().map(|attempt| attempt.phase),
        attempt_reason_code: job.last_attempt_reason_code,
        resource_requirements: job.resource_requirements.clone(),
        resource_lease_id_blake3: job.resource_lease_id_blake3.clone(),
        resource_fit: job.resource_fit,
        locality: job.locality.clone(),
    })
}

pub(super) fn bounded_runtime_count_u32(count: usize) -> Result<u32, String> {
    u32::try_from(count).map_err(|_| "remote-status-count-overflow".to_string())
}

pub const DECIDE_REMOTE_RECONNECT: fn(&str, &str, u32, u32) -> RemoteReconnectDecision =
    |active_session_id, candidate_session_id, attempts, max_attempts| {
        match crunch_remote_core::recovery::decide_reconnect(crunch_remote_core::recovery::ReconnectFacts {
            active_session_id,
            candidate_session_id,
            attempts,
            max_attempts,
        }) {
            crunch_remote_core::recovery::ReconnectDecision::SameSession => RemoteReconnectDecision::SameSession,
            crunch_remote_core::recovery::ReconnectDecision::NewSession => RemoteReconnectDecision::NewSession,
            crunch_remote_core::recovery::ReconnectDecision::BackoffRequired => {
                RemoteReconnectDecision::BackoffRequired
            }
        }
    };
pub use DECIDE_REMOTE_RECONNECT as decide_remote_reconnect;
const _: fn(&str, &str, u32, u32) -> RemoteReconnectDecision = decide_remote_reconnect;

#[cfg(test)]
pub fn decide_session_lease_release(phase: RemoteCoordinatorJobPhase) -> RemoteLeaseReleaseDecision {
    let phase = match phase {
        RemoteCoordinatorJobPhase::Queued => crunch_remote_core::recovery::CoordinatorJobPhase::Queued,
        RemoteCoordinatorJobPhase::Running => crunch_remote_core::recovery::CoordinatorJobPhase::Running,
        RemoteCoordinatorJobPhase::Finished => crunch_remote_core::recovery::CoordinatorJobPhase::Finished,
        RemoteCoordinatorJobPhase::Lost => crunch_remote_core::recovery::CoordinatorJobPhase::Lost,
    };
    match crunch_remote_core::recovery::decide_lease_release(phase) {
        crunch_remote_core::recovery::LeaseReleaseDecision::Retain => RemoteLeaseReleaseDecision::Retain,
        crunch_remote_core::recovery::LeaseReleaseDecision::Release => RemoteLeaseReleaseDecision::Release,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteCoordinatorTerminationCause {
    Cancellation,
    Timeout,
    WorkerLoss,
}

impl RemoteCoordinatorTerminationCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancellation => "remote-attempt-cancelled",
            Self::Timeout => "remote-attempt-timed-out",
            Self::WorkerLoss => "remote-worker-lost",
        }
    }

    pub(super) fn failure_phase(self) -> RemoteFailurePhase {
        match self {
            Self::Cancellation => RemoteFailurePhase::Queue,
            Self::Timeout => RemoteFailurePhase::BuildExecution,
            Self::WorkerLoss => RemoteFailurePhase::TransportSetup,
        }
    }
}

pub(super) fn migrate_legacy_coordinator_state(state: &mut RemoteCoordinatorState) -> bool {
    let mut is_migrated = false;
    for job in state.jobs.values_mut() {
        if coordinator_job_attempt_is_valid(job) {
            continue;
        }
        let reason_code = if job.current_attempt.is_some() {
            RemoteAttemptReasonCode::DurableStateInvalid
        } else {
            RemoteAttemptReasonCode::LegacyStateRejected
        };
        fail_closed_coordinator_job(job, reason_code);
        is_migrated = true;
    }
    if is_migrated {
        rebuild_live_output_claims(state);
    }
    debug_assert!(state.jobs.values().all(coordinator_job_attempt_is_valid));
    debug_assert!(state.live_output_claims.len() <= MAX_REMOTE_STATUS_ITEMS);
    is_migrated
}

pub(super) fn coordinator_job_attempt_is_valid(job: &RemoteCoordinatorJobSummary) -> bool {
    let Some(attempt) = job.current_attempt.as_ref() else {
        return crunch_remote_core::attempt::persisted_missing_coordinator_attempt_is_valid(
            core_coordinator_job_phase(job.phase),
            job.last_attempt_reason_code,
        );
    };
    crunch_remote_core::attempt::persisted_remote_attempt_is_valid(
        &job.job_id,
        job.assigned_worker_endpoint_id.as_deref(),
        attempt,
    ) && coordinator_attempt_projection_matches(job, attempt)
}

pub(super) fn coordinator_attempt_projection_matches(
    job: &RemoteCoordinatorJobSummary,
    attempt: &RemoteAttemptState,
) -> bool {
    crunch_remote_core::attempt::persisted_coordinator_attempt_projection_matches(
        crunch_remote_core::attempt::CoordinatorAttemptProjectionFacts {
            phase: core_coordinator_job_phase(job.phase),
            result_available: job.result_available,
            output_admission_completed: job.output_admission_completed,
            transfer_checkpoint: job.transfer_checkpoint,
            transferred_bytes: job.transferred_bytes,
        },
        attempt,
    )
}

pub(super) fn fail_closed_coordinator_job(job: &mut RemoteCoordinatorJobSummary, reason_code: RemoteAttemptReasonCode) {
    job.assigned_worker_endpoint_id = None;
    job.phase = RemoteCoordinatorJobPhase::Lost;
    job.result_available = false;
    job.immutable_log = None;
    job.current_attempt = None;
    job.transfer_checkpoint = None;
    job.transferred_bytes = 0;
    job.output_admission_completed = false;
    job.last_attempt_reason_code = Some(reason_code);
    job.short_error = Some(reason_code.as_str().to_string());
    job.resource_lease_id_blake3 = None;
    job.resource_fit = None;
    job.locality = None;
    debug_assert_eq!(job.phase, RemoteCoordinatorJobPhase::Lost);
    debug_assert!(job.current_attempt.is_none());
}

pub(super) fn rebuild_live_output_claims(state: &mut RemoteCoordinatorState) {
    let live_keys = state
        .jobs
        .values()
        .filter(|job| job.phase.is_live())
        .map(|job| job.normalized_build_key.clone())
        .collect::<BTreeSet<_>>();
    state.live_output_claims.retain(|_, owner_key| live_keys.contains(owner_key));
}
