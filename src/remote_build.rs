// machine-artifact-public: remote.execution-reports
// machine-artifact-public: remote.attempt-future
// machine-artifact-public: remote.observability-future
// machine-artifact-public: remote.transfer-future
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::process::Stdio;
use std::task::Context;
use std::task::Poll;
use std::thread;
use std::time::Duration;

use crunch_build::distributed::CanonicalRemoteTransferManifest;
use crunch_build::distributed::EXTERNAL_BATCH_NON_CLAIM;
pub use crunch_build::distributed::ExternalBatchJobState;
pub use crunch_build::distributed::ExternalBatchLimits;
pub use crunch_build::distributed::ExternalBatchOperation;
pub use crunch_build::distributed::ExternalBatchOperationInput;
pub use crunch_build::distributed::ExternalBatchOperationKind;
pub use crunch_build::distributed::ExternalBatchOperationResponse;
pub use crunch_build::distributed::ExternalBatchReconcileDecision;
use crunch_build::distributed::ExternalBatchReconcileFacts;
use crunch_build::distributed::MAX_REMOTE_LOCALITY_OBSERVATIONS;
use crunch_build::distributed::REMOTE_LOCALITY_SUMMARY_SCHEMA;
pub use crunch_build::distributed::RemoteAttemptLogCurrentAttemptFacts;
pub use crunch_build::distributed::RemoteAttemptLogDigest;
pub use crunch_build::distributed::RemoteAttemptLogManifest;
pub use crunch_build::distributed::RemoteAttemptLogPolicy;
pub use crunch_build::distributed::RemoteAttemptLogReplayPlan;
pub use crunch_build::distributed::RemoteAttemptLogReplayRequest;
pub use crunch_build::distributed::RemoteAttemptLogScope;
pub use crunch_build::distributed::RemoteLocalityProbeObservation;
pub use crunch_build::distributed::RemoteLocalityReasonCode;
pub use crunch_build::distributed::RemoteLocalityScope;
pub use crunch_build::distributed::RemoteResourceAvailability;
pub use crunch_build::distributed::RemoteResourceLease;
pub use crunch_build::distributed::RemoteResourceLeaseScope;
use crunch_build::distributed::RemoteResourceRecoveryDisposition;
pub use crunch_build::distributed::RemoteResourceRequirements;
use crunch_build::distributed::RemoteTelemetryBuffer;
use crunch_build::distributed::RemoteTelemetryCapabilityClass;
use crunch_build::distributed::RemoteTelemetryCategory;
use crunch_build::distributed::RemoteTelemetryEvent;
use crunch_build::distributed::RemoteTelemetryMeasurementKind;
use crunch_build::distributed::RemoteTelemetryPhaseClass;
use crunch_build::distributed::RemoteTelemetryPolicy;
use crunch_build::distributed::RemoteTelemetryReasonClass;
use crunch_build::distributed::RemoteTelemetryReasonCode;
use crunch_build::distributed::RemoteTelemetryResultClass;
use crunch_build::distributed::RemoteTelemetryRetryClass;
use crunch_build::distributed::RemoteTelemetryRouteClass;
use crunch_build::distributed::RemoteTelemetryTransferClass;
use crunch_build::distributed::RemoteTransferAcknowledgement;
use crunch_build::distributed::RemoteTransferAcknowledgementFacts;
use crunch_build::distributed::RemoteTransferArtifactId;
use crunch_build::distributed::RemoteTransferArtifactKind;
use crunch_build::distributed::RemoteTransferChunkDemand;
use crunch_build::distributed::RemoteTransferCreditGrant;
use crunch_build::distributed::RemoteTransferCreditState;
use crunch_build::distributed::RemoteTransferDemand;
use crunch_build::distributed::RemoteTransferDigest;
use crunch_build::distributed::RemoteTransferManifest;
use crunch_build::distributed::RemoteTransferPolicy;
use crunch_build::distributed::RemoteTransferReasonCode;
use crunch_build::distributed::RemoteTransferReceiverFacts;
pub use crunch_build::distributed::RemoteVerifiedLocalitySummary;
use crunch_build::distributed::RemoteWorkerPlacementFacts;
pub use crunch_build::distributed::RemoteWorkerResourceInventory;
use crunch_build::distributed::acknowledge_remote_transfer_chunk;
use crunch_build::distributed::canonical_remote_resource_requirements;
use crunch_build::distributed::canonical_remote_worker_resource_inventory;
use crunch_build::distributed::canonicalize_remote_transfer_manifest;
use crunch_build::distributed::normalize_remote_verified_locality;
use crunch_build::distributed::plan_external_batch_followup;
use crunch_build::distributed::plan_external_batch_operation;
use crunch_build::distributed::plan_remote_resource_availability;
use crunch_build::distributed::plan_remote_resource_lease_recovery;
use crunch_build::distributed::plan_remote_resource_lease_release;
use crunch_build::distributed::plan_remote_resource_reservation;
use crunch_build::distributed::rank_remote_worker_placement_candidates;
use crunch_build::distributed::remote_resource_remaining_capacity;
use crunch_build::distributed::validate_remote_resource_lease_snapshot;
use crunch_remote_core::attempt::RemoteAssignmentNonce;
use crunch_remote_core::attempt::RemoteAttemptApplyDisposition;
use crunch_remote_core::attempt::RemoteAttemptAssignmentInput;
use crunch_remote_core::attempt::RemoteAttemptAuthorizationFacts;
use crunch_remote_core::attempt::RemoteAttemptFailureClass;
use crunch_remote_core::attempt::RemoteAttemptId;
use crunch_remote_core::attempt::RemoteAttemptPhase;
use crunch_remote_core::attempt::RemoteAttemptReasonCode;
use crunch_remote_core::attempt::RemoteAttemptReport;
use crunch_remote_core::attempt::RemoteAttemptReportPayload;
use crunch_remote_core::attempt::RemoteAttemptRetryPolicy;
use crunch_remote_core::attempt::RemoteAttemptState;
use crunch_remote_core::attempt::RemoteAttemptTimeFacts;
use crunch_remote_core::attempt::RemoteEventId;
use crunch_remote_core::attempt::RemoteFenceGeneration;
use crunch_remote_core::attempt::RemoteJobId;
use crunch_remote_core::attempt::decide_remote_attempt_retry;
use crunch_remote_core::attempt::derive_remote_attempt_id;
use crunch_remote_core::attempt::plan_remote_attempt_assignment_from_input;
use crunch_remote_core::attempt::plan_remote_attempt_report;
use fs2::FileExt;
use nix_compat::store_path::StorePath;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Deserialize;
use serde::Serialize;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncWrite;
use zeroize::Zeroize as _;

use crate::errors::RunError;

pub(crate) mod attenuated_admission;
pub(crate) mod authority_caveats;
pub mod gateway;
pub mod operation;
pub mod usage;
pub mod usage_child;
#[cfg(test)]
use crate::external_batch_dispatch::ConfiguredExternalBatchDispatcher;
use crate::external_batch_dispatch::ExternalBatchDispatcher;
use crate::remote_credential_state::load_ticket_state;
use crate::remote_credential_state::save_ticket_state;
pub use crate::remote_credentials::RemoteTicket;
pub use crate::remote_credentials::RemoteTicketState;
pub use crate::remote_credentials::RemoteTicketView;
use crate::remote_credentials::TicketAuthorization;
use crate::remote_credentials::TicketIssueInput;
use crate::remote_credentials::TicketPolicyFacts;
use crate::remote_credentials::TicketVerifierKey;
use crate::remote_credentials::redacted_ticket_view;
use crate::remote_telemetry_export::RemoteTelemetryAdapterHealth;
use crate::remote_telemetry_export::RemoteTelemetryAdapterStatus;
use crate::remote_telemetry_export::RemoteTelemetryExportReport;
use crate::remote_trace_context::REMOTE_TRACE_CONTEXT_CAPABILITY;
use crate::remote_trace_context::RemoteTraceContext;
use crate::remote_trace_context::RemoteTraceContextHealth;
use crate::remote_trace_context::accept_remote_trace_context;

pub(crate) mod coordinator_merge;
mod coordinator_policy;
pub mod demand;
pub mod endpoint;
pub mod endpoint_config;
pub mod endpoint_service;
pub mod iroh_p2p_transport;
pub mod live_state;
mod planning;
mod policy;
pub mod pool_config;
pub mod pool_factory;
pub mod pool_goal_executor;
mod wire;

pub use coordinator_policy::*;
pub use planning::*;
pub use policy::*;
pub use wire::*;

pub const REMOTE_PROTOCOL_ALPN: &str = "mantle-remote-build/1";
pub const REMOTE_OBSERVABILITY_NON_CLAIM: &str = "remote observability is diagnostic only and does not prove build success, output validity, reproducibility, release eligibility, or physical-target determinism";
pub const REMOTE_PROTOCOL_VERSION: u32 = 1;
pub const MAX_REMOTE_CAPABILITIES: usize = 32;
pub const MAX_REMOTE_INPUT_REFS: usize = 1_000_000;
pub const MAX_REMOTE_EXPECTED_OUTPUTS: usize = 128;
pub const MAX_REMOTE_BUILD_PAYLOAD_BYTES: usize = 1_048_576;
pub const MAX_REMOTE_CLOSURE_ENTRIES: usize = 4_096;
pub const MAX_REMOTE_CLOSURE_BYTES: usize = 67_108_864;
pub const MAX_REMOTE_FRAME_BYTES: usize = 1_048_576;
const MAX_REMOTE_PATHINFO_READ_BYTES: u64 = 1_048_577;
const REMOTE_JSON_BYTE_ARRAY_MAX_CHARS_PER_BYTE: usize = 4;
const REMOTE_INLINE_NAR_FRAME_METADATA_RESERVE_BYTES: usize = 4_096;
const REMOTE_INLINE_NAR_FRAME_BUDGET_BYTES: usize = MAX_REMOTE_FRAME_BYTES / REMOTE_JSON_BYTE_ARRAY_MAX_CHARS_PER_BYTE;
const _: () = assert!(REMOTE_INLINE_NAR_FRAME_BUDGET_BYTES >= REMOTE_INLINE_NAR_FRAME_METADATA_RESERVE_BYTES);
pub const MAX_REMOTE_INLINE_NAR_PAYLOAD_BYTES: usize =
    REMOTE_INLINE_NAR_FRAME_BUDGET_BYTES.saturating_sub(REMOTE_INLINE_NAR_FRAME_METADATA_RESERVE_BYTES);
pub const MAX_REMOTE_STDIO_STDERR_BYTES: usize = 65_536;
pub const MAX_REMOTE_STDIO_FRAME_COUNT: usize = 4_096;
pub const MAX_REMOTE_STDIO_INPUT_BYTES: usize = 4_194_304;
pub const MAX_REMOTE_STATUS_ITEMS: usize = 4_096;
pub const MAX_REMOTE_EXECUTOR_ARGS: usize = 512;
pub const MAX_REMOTE_EXECUTOR_ENV_VARS: usize = 512;
pub const MAX_REMOTE_EXECUTOR_ENV_VALUE_BYTES: usize = 65_536;
pub const MAX_REMOTE_UPLOAD_BYTES: u64 = crate::remote_credentials::TICKET_UPLOAD_BYTES_MAX;
pub const MAX_REMOTE_TRANSFER_TOTAL_BYTES: u64 = MAX_REMOTE_UPLOAD_BYTES;
pub const MAX_REMOTE_TRANSFER_ARTIFACTS: usize = MAX_REMOTE_STATUS_ITEMS;
pub const MAX_REMOTE_INPUT_UPLOAD_ARTIFACTS: usize = MAX_REMOTE_STATUS_ITEMS;
pub const MAX_REMOTE_BUILD_TIME_SECS: u64 = crate::remote_credentials::TICKET_BUILD_TIME_SECS_MAX;
pub const DEFAULT_TICKET_TTL_SECS: u64 = 3_600;
pub const DEFAULT_TICKET_USES: u32 = 1;
pub const DEFAULT_TICKET_BUILD_TIME_SECS: u64 = 3_600;
pub const DEFAULT_REMOTE_STDIO_TIMEOUT_SECS: u64 = DEFAULT_TICKET_BUILD_TIME_SECS;
pub const DEFAULT_TICKET_UPLOAD_BYTES: u64 = 1_073_741_824;
pub const DEFAULT_REMOTE_CONCURRENCY: u32 = 1;
const COORDINATOR_STATE_FILE: &str = "remote-coordinator-state.json";
const COORDINATOR_MUTATION_LOCK_FILE: &str = "remote-coordinator-mutation.lock";
const COORDINATOR_MUTATION_LOCK_WAIT: Duration = Duration::from_secs(5);
const COORDINATOR_MUTATION_LOCK_POLL: Duration = Duration::from_millis(10);
#[cfg(unix)]
const COORDINATOR_LOCK_FILE_MODE: u32 = 0o600;
const SECRET_REDACTION: &str = "<redacted>";
const TEMP_FILE_EXTENSION: &str = "tmp";
const REMOTE_FRAME_HEADER_BYTES: usize = std::mem::size_of::<u32>();
const REMOTE_TICKET_CREDENTIAL_BYTES_MAX: u64 = 256;
const REMOTE_TICKET_CREDENTIAL_READ_TIMEOUT_MS: u64 = 5_000;
const REMOTE_TICKET_CREDENTIAL_READ_CHUNK_BYTES: usize = 256;
const REMOTE_LOOPBACK_OUTPUT_BYTES: u64 = 64;
const REMOTE_SESSION_NON_CLAIM: &str = "loopback remote-build session evidence proves protocol control flow only; it does not prove production P2P transport, sandbox execution, or artifact correctness";
const STDERR_TRUNCATION_MARKER: &str = "\n<stderr-truncated>";
const BLAKE3_HEX_LENGTH_CHARS: usize = 64;
const STORE_PATH_HASH_CHARS: usize = 32;
const REMOTE_ACTION_SPEC_SCHEMA: &str = "mantle-remote-action-v1";
const DEFAULT_REMOTE_ACTION_SYSTEM: &str = "x86_64-linux";
const REMOTE_FAILURE_WORKSPACE_DIR: &str = "remote-failure-workspaces";
const REMOTE_FAILURE_WORKSPACE_SCAN_MAX: usize = 2;
const REMOTE_LOCAL_EXECUTOR_THREADS: usize = 2;
const REMOTE_FAILURE_CLEANUP_ENTRIES_MAX: usize = 4_096;
#[cfg(unix)]
const REMOTE_FAILURE_CLEANUP_DIRECTORY_MODE: u32 = 0o700;
#[cfg(unix)]
const REMOTE_FAILURE_CLEANUP_FILE_MODE: u32 = 0o600;
const REMOTE_CLIENT_REQUEST_ID_LABEL: &str = "remote-client-request";
const REMOTE_CLIENT_SESSION_ID_LABEL: &str = "remote-client-session";
const REMOTE_TRANSFER_ARTIFACTS_PER_PATHINFO_OUTPUT: usize = 2;
const MAX_REMOTE_WORKER_CONCURRENCY: u32 = 1_024;
const MAX_REMOTE_LOG_CHUNKS: usize = 1_024;
const MAX_REMOTE_LOG_BYTES: u64 = 1_048_576;
const MIN_REMOTE_ATTEMPT_LOG_SHELL_PAYLOAD_BYTES: u64 = 10;
const MAX_REMOTE_STATUS_DIAGNOSTIC_BYTES: usize = 512;
const LEGACY_LOG_MIGRATION_CLASSIFICATION: &str = "legacy-unbound-diagnostics-discarded";
const LEGACY_LOG_MIGRATION_COUNT_MAX_U64: u64 = 4_294_967_295;
const LEGACY_LOG_MIGRATION_COUNT_MAX_U32: u32 = 4_294_967_295;
const LEGACY_LOG_MIGRATION_PAYLOAD_BYTES_MAX: u64 = 18_446_744_073_709_551_615;
const LEGACY_LOG_MIGRATION_NON_CLAIM: &str =
    "legacy mutable log vectors are not immutable attempt-log history and were not rehashed or promoted";
const REMOTE_COORDINATOR_JOB_ID_LABEL: &str = "remote-coordinator-job";
const REMOTE_ASSIGNMENT_NONCE_LABEL: &str = "remote-assignment-nonce";
const EXTERNAL_BATCH_PLAN_REPORT_SCHEMA: &str = "mantle-external-batch-plan-v1";
const EXTERNAL_BATCH_COMPOSITION_EVIDENCE_SCHEMA: &str = "mantle-external-batch-composition-v1";
const REMOTE_RESOURCE_STATUS_NON_CLAIMS: [&str; 5] = [
    "resource leases authorize scheduling capacity only",
    "named tokens do not prove tool identity or license compliance",
    "locality is receiver-verified for one manifest policy and worker generation",
    "no global placement optimality",
    "no output trust or release reproducibility",
];
const REMOTE_ASSIGNMENT_NONCE_BYTES: usize = 32;
const LEGACY_MISSING_ATTEMPT_ID: &str = "legacy-missing-attempt-id";
const REMOTE_CHILD_POLL_INTERVAL_MS: u64 = 10;
const MILLISECONDS_PER_SECOND: u64 = 1_000;
const REMOTE_CHILD_TEARDOWN_TIMEOUT_SECS: u64 = 5;
const DEFAULT_REMOTE_ATTEMPT_MAX: u32 = 3;
const DEFAULT_REMOTE_RETRY_DELAY_SECS: u64 = 5;
const DEFAULT_REMOTE_ATTEMPT_TIMEOUT_SECS: u64 = 3_600;
const MAX_REMOTE_STDIO_COMPAT_OUTPUT_BYTES: usize = 67_108_864;
const REMOTE_TRANSFER_LEASE_DURATION_SECS: u64 = 3_600;
const REMOTE_TRANSFER_SPOOL_DIR: &str = "remote-transfer-spool";
const REMOTE_INPUT_NAR_ARTIFACT_DOMAIN: &str = "remote-input-nar-artifact-v1";
const REMOTE_OUTPUT_NAR_ARTIFACT_DOMAIN: &str = "remote-output-nar-artifact-v1";
const REMOTE_OUTPUT_PATHINFO_ARTIFACT_DOMAIN: &str = "remote-output-pathinfo-artifact-v1";
const REMOTE_PRODUCTION_TRANSFER_NON_CLAIM: &str = "bounded transfer completion proves verified transport bytes only; ordinary signed PathInfo, requested identity, builder trust, attestation, and output import remain separate";
const SSH_STDIO_FIXED_ARG_COUNT: usize = 2;
const REMOTE_UPLOAD_PROOF_PREFIX: &str = "proof:";
const REMOTE_UPLOAD_SECRET_DESCRIPTOR_PREFIX: &str = "secret-descriptor:";
const REMOTE_OPERATOR_E2E_RAIL_SCHEMA: &str = "mantle-remote-build-operator-e2e-rail-v1";
const REMOTE_OPERATOR_E2E_RAIL_NON_CLAIM: &str = "remote-build e2e rail proves deterministic fixture composition only; it does not prove production P2P deployment, release reproducibility, or general package-manager compatibility";
const REMOTE_E2E_ROUTE_PLANNED_PHASE: &str = "route-planned";
const REMOTE_E2E_HANDSHAKE_COMPLETE_PHASE: &str = "handshake-complete";
const REMOTE_E2E_INPUT_SYNC_COMPLETE_PHASE: &str = "input-sync-complete";
const REMOTE_E2E_EXECUTION_COMPLETE_PHASE: &str = "remote-execution-complete";
const REMOTE_E2E_OUTPUT_ADMISSION_COMPLETE_PHASE: &str = "output-admission-complete";

fn absent_remote_value<T>() -> Option<T> {
    None
}

fn empty_remote_values<T>() -> Vec<T> {
    Vec::new()
}

fn empty_remote_map<K, V>() -> BTreeMap<K, V> {
    BTreeMap::new()
}

fn remote_false() -> bool {
    false
}

fn remote_zero_u64() -> u64 {
    0
}

fn default_remote_failure_debug_policy() -> crunch_build::distributed::RemoteFailureDebugPolicy {
    use crunch_build::distributed::RemoteFailureCaptureFailureMode;
    use crunch_build::distributed::RemoteFailureCapturePolicy;
    use crunch_build::distributed::RemoteFailureCaptureSensitivity;

    let policy = crunch_build::distributed::RemoteFailureDebugPolicy {
        policy_name: crunch_build::distributed::REMOTE_FAILURE_DEBUG_POLICY_NAME.to_string(),
        metadata_bytes_max: crunch_build::distributed::MAX_REMOTE_FAILURE_METADATA_BYTES,
        object_bytes_max: crunch_build::distributed::MAX_REMOTE_FAILURE_OBJECT_BYTES,
        retention_secs: crunch_build::distributed::DEFAULT_REMOTE_FAILURE_RETENTION_SECS,
        replay_enabled: false,
        capture: RemoteFailureCapturePolicy {
            enabled: false,
            allowed_relative_paths: Vec::new(),
            sensitivity: RemoteFailureCaptureSensitivity::RestrictedDiagnostic,
            file_count_max: crunch_build::distributed::MAX_REMOTE_FAILURE_CAPTURE_FILES,
            total_bytes_max: crunch_build::distributed::MAX_REMOTE_FAILURE_CAPTURE_TOTAL_BYTES,
            file_bytes_max: crunch_build::distributed::MAX_REMOTE_FAILURE_CAPTURE_FILE_BYTES,
            depth_max: crunch_build::distributed::MAX_REMOTE_FAILURE_CAPTURE_DEPTH,
            failure_mode: RemoteFailureCaptureFailureMode::DiagnosticOnly,
        },
    };
    debug_assert!(policy.validate().is_ok());
    debug_assert!(!policy.policy_name.is_empty());
    policy
}

fn empty_remote_telemetry_buffer() -> RemoteTelemetryBuffer {
    RemoteTelemetryBuffer {
        events: Vec::new(),
        accepted_events: 0,
        dropped_events: 0,
        last_drop_reason: None,
    }
}

fn default_remote_telemetry_policy() -> RemoteTelemetryPolicy {
    RemoteTelemetryPolicy {
        event_capacity: crunch_build::distributed::DEFAULT_REMOTE_TELEMETRY_EVENT_CAPACITY,
        batch_size: crunch_build::distributed::DEFAULT_REMOTE_TELEMETRY_BATCH_SIZE,
    }
}

pub trait RemoteBuildExecutor {
    fn execute(
        &self,
        request: &ConcreteBuildRequest,
        plan: &RemoteExecutablePlan,
        input_upload: &RemoteInputUpload,
    ) -> Result<RemoteExecutionOutcome, String>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteFixtureExecutor;

impl RemoteBuildExecutor for RemoteFixtureExecutor {
    fn execute(
        &self,
        _request: &ConcreteBuildRequest,
        plan: &RemoteExecutablePlan,
        input_upload: &RemoteInputUpload,
    ) -> Result<RemoteExecutionOutcome, String> {
        execute_remote_fixture_plan(plan, &input_upload.refs)
    }
}

#[derive(Clone)]
pub struct RemoteLocalBuildExecutor {
    pub endpoint_id: String,
    pub coordinator_state_dir: PathBuf,
    pub state_dir: PathBuf,
    pub backend: crunch_store::StoreBackend,
    pub output_dir: PathBuf,
    pub store_prefix: String,
    pub keypair: crunch_build::KeyPair,
    pub trusted_keys: Vec<nix_compat::narinfo::VerifyingKey>,
    pub trust_unsigned: bool,
    pub verbose: bool,
}

impl RemoteLocalBuildExecutor {
    fn signing_key_id(&self) -> String {
        self.keypair.verifying_key.to_string()
    }

    fn execute_at_unix_s(
        &self,
        request: &ConcreteBuildRequest,
        plan: &RemoteExecutablePlan,
        input_upload: &RemoteInputUpload,
        created_unix_s: u64,
    ) -> Result<RemoteExecutionOutcome, String> {
        execute_remote_local_build(self, RemoteLocalBuildExecutionInput {
            request,
            plan,
            input_upload,
            created_unix_s,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProductionTransferClient {
    pub state_dir: PathBuf,
    pub transfer_policy: RemoteTransferPolicy,
    pub telemetry_policy: RemoteTelemetryPolicy,
    pub trusted_output_keys: Vec<String>,
    pub input_transfer: Option<crate::remote_transfer::PreparedRemoteTransfer>,
    pub interrupt_after_input_chunks: Option<u32>,
    pub interrupt_after_output_chunks: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStdioCommand {
    pub binding: RemoteTransportBinding,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub input_frames: Vec<RemoteFrame>,
    pub timeout_secs: u64,
    pub production_transfer: Option<RemoteProductionTransferClient>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteTicketAuthFacts<'a> {
    pub server_now_unix_s: u64,
    pub authenticated_client_endpoint: Option<&'a str>,
}

pub fn authorize_ticket(
    ticket: &RemoteTicket,
    request: &TicketAuthRequest,
    service_facts: RemoteTicketAuthFacts<'_>,
) -> TicketDecision {
    let facts = TicketPolicyFacts {
        ticket_id: &request.ticket_id,
        client_endpoint: service_facts.authenticated_client_endpoint,
        now_unix_s: service_facts.server_now_unix_s,
    };
    match crate::remote_credentials::authorize_ticket(ticket, &request.secret, &facts) {
        TicketAuthorization::Authorized => TicketDecision::Authorized,
        TicketAuthorization::Rejected(reason) => TicketDecision::Reject(reason.to_string()),
    }
}

fn execute_remote_fixture_plan(
    plan: &RemoteExecutablePlan,
    input_refs: &[String],
) -> Result<RemoteExecutionOutcome, String> {
    validate_remote_execution_plan(plan)?;
    let mut outputs = Vec::with_capacity(plan.expected_outputs.len());
    for expected in &plan.expected_outputs {
        outputs.push(fixture_execution_output(plan, input_refs, expected));
    }
    let output_size_bytes = sum_remote_execution_output_sizes(&outputs)?;
    let output_digest_blake3 = remote_execution_outputs_digest(&outputs)?;
    Ok(RemoteExecutionOutcome {
        request_id: plan.request_id.clone(),
        plan_digest_blake3: plan.plan_digest_blake3.clone(),
        output_digest_blake3,
        output_size_bytes,
        outputs,
    })
}

struct RemoteLocalBuildExecutionInput<'a> {
    request: &'a ConcreteBuildRequest,
    plan: &'a RemoteExecutablePlan,
    input_upload: &'a RemoteInputUpload,
    created_unix_s: u64,
}

fn execute_remote_local_build(
    executor: &RemoteLocalBuildExecutor,
    input: RemoteLocalBuildExecutionInput<'_>,
) -> Result<RemoteExecutionOutcome, String> {
    let RemoteLocalBuildExecutionInput {
        request,
        plan,
        input_upload,
        created_unix_s,
    } = input;
    validate_local_executor_input_refs(request, &input_upload.refs)?;
    if executor.store_prefix != request.store_prefix {
        return Err("remote-local-executor-store-prefix-mismatch".to_string());
    }
    validate_remote_execution_plan(plan)?;
    debug_assert_eq!(executor.store_prefix, request.store_prefix);
    debug_assert_eq!(plan.request_id, request.request_id);

    #[cfg(target_os = "linux")]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(REMOTE_LOCAL_EXECUTOR_THREADS)
            .enable_all()
            .build()
            .map_err(|err| format!("remote-local-executor-runtime: {err}"))?;
        rt.block_on(execute_remote_local_build_linux(executor, RemoteLocalBuildExecutionInput {
            request,
            plan,
            input_upload,
            created_unix_s,
        }))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = executor;
        let _ = request;
        let _ = plan;
        Err("remote-local-executor-unsupported-platform".to_string())
    }
}

#[cfg(target_os = "linux")]
async fn execute_remote_local_build_linux(
    executor: &RemoteLocalBuildExecutor,
    input: RemoteLocalBuildExecutionInput<'_>,
) -> Result<RemoteExecutionOutcome, String> {
    let RemoteLocalBuildExecutionInput {
        request,
        plan,
        input_upload,
        created_unix_s,
    } = input;
    remote_local_store_config(executor)
        .preflight_backend_identity()
        .map_err(|error| format!("remote-local-executor-open-store: {error}"))?;
    let _mutation_guard = crunch_store::StoreMutationGuard::acquire_wait(&executor.state_dir)
        .map_err(|err| format!("remote-local-executor-mutation-lock: {err}"))?;
    let (drv_path, mut known_paths) = local_derivation_registry(request, plan)?;
    let workspace_lease = acquire_remote_execution_workspace(executor, request, &drv_path, &mut known_paths)?;
    let mut store = crunch_store::StoreHandle::open(remote_local_store_config(executor))
        .await
        .map_err(|err| format!("remote-local-executor-open-store: {err}"))?;
    if executor.backend == crunch_store::StoreBackend::Casita {
        store
            .recover_casita_gc_under_guard(&_mutation_guard)
            .await
            .map_err(|err| format!("remote-local-executor-recover-casita-gc: {err}"))?;
    }
    materialize_remote_input_upload(&store, request, input_upload).await?;
    let workdir = crunch_pipeline::private_build_work_root(&executor.state_dir, "remote-executor")
        .map_err(|err| format!("remote-local-executor-workdir: {err}"))?;
    let failure_workspace_root = remote_failure_workspace_root(executor, request)?;
    let configured_failure_workspace_root = if request.failure_debug_policy.capture.enabled {
        Some(failure_workspace_root.clone())
    } else {
        None
    };
    let crunch_store::PipelineStoreParts {
        build_store,
        action_results,
        slice_admission,
        build_service_store,
        output_lookup: _output_lookup,
        root_registry: _root_registry,
    } = store.into_pipeline_store_parts();
    let bwrap_service = build_service_store.bubblewrap_build_service(workdir, configured_failure_workspace_root);
    let fetch_service = crunch_build::FetchBuildService::new(build_service_store);
    let dispatch = crunch_build::DispatchBuildService::new(fetch_service, bwrap_service);
    let workspace_evidence_collector = new_remote_workspace_report_collector();
    let build_service =
        crunch_build::StatefulWorkspaceBuildService::new(dispatch, &executor.state_dir, workspace_evidence_collector);
    let mut builder = crunch_build::Builder::from_store_parts(
        crunch_store::BuilderStoreParts {
            build_store,
            action_results,
            slice_admission,
        },
        build_service,
        executor.keypair.clone(),
        executor.trusted_keys.clone(),
        executor.trust_unsigned,
        executor.verbose,
    );
    builder.set_root_retention_source(Some(crunch_store::GcRootSource::Build));
    let build_result = builder.build(&drv_path, &mut known_paths).await;
    let outcome = match build_result {
        Ok(outcome) => {
            release_remote_execution_workspace(executor, workspace_lease)?;
            outcome
        }
        Err(error) => {
            let build_error = error.to_string();
            return Err(remote_local_build_failure(executor, RemoteLocalBuildFailureInput {
                request,
                failure_workspace_root: &failure_workspace_root,
                workspace_lease,
                build_error: &build_error,
                created_unix_s,
            }));
        }
    };
    debug_assert_eq!(outcome.outputs.len(), plan.expected_outputs.len());
    debug_assert!(remote_output_names_match_plan(&outcome, plan));
    remote_execution_outcome_from_build_outcome(request, plan, &outcome)
}

#[cfg(target_os = "linux")]
fn remote_output_names_match_plan(outcome: &crunch_build::BuildOutcome, plan: &RemoteExecutablePlan) -> bool {
    outcome
        .outputs
        .keys()
        .all(|name| plan.expected_outputs.iter().any(|expected| &expected.name == name))
}

#[cfg(target_os = "linux")]
fn new_remote_workspace_report_collector() -> crunch_build::WorkspaceReportCollector {
    new_default_remote_value()
}

#[cfg(target_os = "linux")]
fn new_default_remote_value<T: Default>() -> T {
    T::default()
}

#[cfg(target_os = "linux")]
fn remote_local_store_config(executor: &RemoteLocalBuildExecutor) -> crunch_store::StoreConfig {
    let config = crunch_store::StoreConfig {
        source_admission: None,
        backend: executor.backend,
        state_dir: executor.state_dir.clone(),
        output_dir: executor.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: executor.store_prefix.clone(),
        base_state_dirs: Vec::new(),
    };
    debug_assert_eq!(config.store_dir, executor.store_prefix);
    debug_assert_eq!(config.state_dir, executor.state_dir);
    config
}

#[cfg(target_os = "linux")]
struct RemoteLocalBuildFailureInput<'a> {
    request: &'a ConcreteBuildRequest,
    failure_workspace_root: &'a Path,
    workspace_lease: Option<crunch_build::WorkspaceLeaseRequest>,
    build_error: &'a str,
    created_unix_s: u64,
}

#[cfg(target_os = "linux")]
fn remote_local_build_failure(executor: &RemoteLocalBuildExecutor, input: RemoteLocalBuildFailureInput<'_>) -> String {
    let debug_ref = publish_remote_worker_failure_debug(
        executor,
        input.request,
        input.failure_workspace_root,
        input.created_unix_s,
    );
    let cleanup = cleanup_remote_failure_workspace(input.failure_workspace_root);
    let workspace_release = release_remote_execution_workspace(executor, input.workspace_lease);
    let mut message = format!("remote-local-executor-build: {}", input.build_error);
    append_remote_failure_debug_result(&mut message, debug_ref);
    if let Err(cleanup_error) = cleanup
        && cleanup_error.kind() != std::io::ErrorKind::NotFound
    {
        message.push_str("; remote-failure-workspace-cleanup-degraded");
    }
    if let Err(release_error) = workspace_release {
        append_redacted_remote_failure(
            &mut message,
            ("remote-workspace-release-degraded", "workspace-release-failed"),
            &release_error,
        );
    }
    debug_assert!(message.starts_with("remote-local-executor-build:"));
    debug_assert!(!message.contains("token="));
    message
}

#[cfg(target_os = "linux")]
fn append_remote_failure_debug_result(
    message: &mut String,
    debug_ref: Result<Option<crate::remote_failure_debug::RemoteFailureDebugPublishOutcome>, String>,
) {
    match debug_ref {
        Ok(Some(debug)) => {
            message.push_str("; worker_bundle_ref=");
            message.push_str(&debug.bundle_ref);
            message.push_str("; worker_capture_outcome=");
            message.push_str(&debug.capture_outcome_code);
            message.push_str("; worker_cleanup_status=");
            message.push_str(&debug.cleanup_status_code);
        }
        Ok(None) => {}
        Err(capture_error) => append_redacted_remote_failure(
            message,
            ("remote-failure-debug-capture-failed", "capture-failed"),
            &capture_error,
        ),
    }
}

#[cfg(target_os = "linux")]
fn append_redacted_remote_failure(message: &mut String, diagnostic: (&str, &str), raw_error: impl AsRef<str>) {
    let (label, redaction_fallback) = diagnostic;
    let safe_error = crunch_build::distributed::redact_remote_failure_diagnostic(raw_error.as_ref())
        .unwrap_or_else(|_| redaction_fallback.to_string());
    message.push_str("; ");
    message.push_str(label);
    message.push(':');
    message.push_str(&safe_error);
}

fn acquire_remote_execution_workspace(
    executor: &RemoteLocalBuildExecutor,
    request: &ConcreteBuildRequest,
    drv_path: &StorePath<String>,
    registry: &mut crunch_build::DerivationRegistry,
) -> Result<Option<crunch_build::WorkspaceLeaseRequest>, String> {
    let drv_abs = drv_path.to_absolute_path_with_prefix(&request.store_prefix);
    let entry = registry
        .get_by_drv_path_mut(&drv_abs)
        .ok_or_else(|| "remote-workspace-registry-entry-missing".to_string())?;
    let Some(raw_policy) = entry.derivation.environment.get(crunch_build::WORKSPACE_POLICY_ENV) else {
        return Ok(None);
    };
    let policy: crunch_build::WorkspacePolicy = serde_json::from_slice(raw_policy.as_ref())
        .map_err(|error| format!("remote-workspace-policy-invalid: {error}"))?;
    crunch_build::validate_workspace_policy(&policy)
        .map_err(|reason| format!("remote-workspace-policy-invalid: {}", reason.as_str()))?;
    if policy.mode != crunch_build::WorkspaceMode::MutableSession {
        return Ok(None);
    }
    let binding = request
        .production_attempt
        .as_ref()
        .ok_or_else(|| "remote-workspace-production-attempt-missing".to_string())?;
    validate_current_production_attempt(&executor.coordinator_state_dir, binding)?;
    let mut state = load_coordinator_state(&executor.coordinator_state_dir).map_err(|error| error.to_string())?;
    let registration = state
        .workspace_registrations
        .get(&executor.endpoint_id)
        .ok_or_else(|| "remote worker has no workspace registration".to_string())?;
    let owner = crunch_build::WorkspaceLeaseOwner {
        worker_id: executor.endpoint_id.clone(),
        authority_class: registration.authority_class.clone(),
        job_id: binding.job_id.as_str().to_string(),
        attempt_id: binding.attempt_id.as_str().to_string(),
        fence_generation: binding.fence_generation.get(),
    };
    let lease_request = crunch_build::WorkspaceLeaseRequest {
        workspace_id: policy.workspace_id.clone().ok_or_else(|| "remote workspace id missing".to_string())?,
        compatibility_digest_blake3: crunch_build::derive_workspace_compatibility_digest(&policy.compatibility)
            .map_err(|reason| reason.as_str().to_string())?,
        toolchain_refs: policy.compatibility.toolchain_refs.clone(),
        guest_path: policy.guest_path.clone(),
        quota: policy.quota.clone(),
        retention_class: "declared".to_string(),
        generation: binding.fence_generation.get(),
        owner,
        operation: crunch_build::WorkspaceLeaseOperation::Acquire,
    };
    let plan = apply_remote_workspace_lease(&mut state, &executor.endpoint_id, &lease_request)?;
    if plan.disposition != crunch_build::WorkspaceLeaseDisposition::Accepted {
        return Err(format!("remote workspace lease rejected: {}", plan.reason.as_str()));
    }
    let lease_binding = snix_build::buildservice::StatefulWorkspaceLeaseBinding {
        worker_id: lease_request.owner.worker_id.clone(),
        authority_class: lease_request.owner.authority_class.clone(),
        job_id: lease_request.owner.job_id.clone(),
        attempt_id: lease_request.owner.attempt_id.clone(),
        fence_generation: lease_request.owner.fence_generation,
    };
    let derivation = std::sync::Arc::make_mut(&mut entry.derivation);
    derivation.environment.insert(
        crunch_build::WORKSPACE_LEASE_ENV.to_string(),
        serde_json::to_vec(&lease_binding).map_err(|error| error.to_string())?.into(),
    );
    debug_assert_eq!(lease_request.owner.worker_id, executor.endpoint_id);
    debug_assert_eq!(lease_request.owner.fence_generation, binding.fence_generation.get());
    Ok(Some(lease_request))
}

fn release_remote_execution_workspace(
    executor: &RemoteLocalBuildExecutor,
    request: Option<crunch_build::WorkspaceLeaseRequest>,
) -> Result<(), String> {
    let Some(mut request) = request else {
        return Ok(());
    };
    request.operation = crunch_build::WorkspaceLeaseOperation::Release;
    let mut state = load_coordinator_state(&executor.coordinator_state_dir).map_err(|error| error.to_string())?;
    let plan = apply_remote_workspace_lease(&mut state, &executor.endpoint_id, &request)?;
    if plan.disposition != crunch_build::WorkspaceLeaseDisposition::Accepted {
        return Err(format!("remote workspace release rejected: {}", plan.reason.as_str()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn remote_failure_workspace_root(
    executor: &RemoteLocalBuildExecutor,
    request: &ConcreteBuildRequest,
) -> Result<PathBuf, String> {
    let attempt = request
        .production_attempt
        .as_ref()
        .ok_or_else(|| "remote-failure-workspace-attempt-missing".to_string())?;
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "domain", "mantle-remote-failure-workspace-v1");
    hash_labeled_str(&mut hasher, "request-id", &request.request_id);
    hash_labeled_str(&mut hasher, "attempt-id", attempt.attempt_id.as_str());
    hash_labeled_str(&mut hasher, "fence-generation", attempt.fence_generation.get().to_string());
    Ok(executor.state_dir.join(REMOTE_FAILURE_WORKSPACE_DIR).join(hasher.finalize().to_hex().as_str()))
}

#[cfg(target_os = "linux")]
fn publish_remote_worker_failure_debug(
    executor: &RemoteLocalBuildExecutor,
    request: &ConcreteBuildRequest,
    failure_workspace_root: &Path,
    created_unix_s: u64,
) -> Result<Option<crate::remote_failure_debug::RemoteFailureDebugPublishOutcome>, String> {
    if !request.failure_debug_policy.capture.enabled {
        return Ok(None);
    }
    let attempt = request
        .production_attempt
        .as_ref()
        .ok_or_else(|| "remote-failure-worker-attempt-missing".to_string())?
        .clone();
    let capture_root =
        sole_retained_failure_workspace(failure_workspace_root)?.map(|workspace| workspace.join("scratches"));
    let outcome = crate::remote_failure_debug::publish_remote_failure_debug_bundle(
        crate::remote_failure_debug::RemoteFailureDebugPublishRequest {
            state_dir: &executor.state_dir,
            capture_root: capture_root.as_deref(),
            facts: crate::remote_failure_debug::RemoteFailureDebugSourceFacts {
                request: request.clone(),
                attempt,
                immutable_log: None,
                route_class: "worker-local-execution".to_string(),
                worker_capability_classes: vec!["bubblewrap".to_string(), "pre-cleanup-capture".to_string()],
                sandbox_policy_class: "bubblewrap".to_string(),
                network_policy_class: "request-policy".to_string(),
                transfer_status_class: "input-transfer-complete".to_string(),
                admission_status_class: "not-admitted".to_string(),
                workspace_mode: crunch_build::distributed::RemoteFailureWorkspaceMode::Ephemeral,
                failure_phase: crunch_build::distributed::RemoteFailureDebugPhase::Execution,
                failure_reason_code: "sandbox-build-failed".to_string(),
                cleanup_status_code: "cleanup-attempted-after-capture".to_string(),
                created_unix_s,
            },
            policy: request.failure_debug_policy.clone(),
        },
    )?;
    debug_assert!(!outcome.bundle_ref.is_empty());
    debug_assert!(!outcome.capture_outcome_code.is_empty());
    Ok(Some(outcome))
}

#[cfg(target_os = "linux")]
fn sole_retained_failure_workspace(root: &Path) -> Result<Option<PathBuf>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("remote-failure-workspace-read-failed:{error}")),
    };
    let mut retained = Vec::with_capacity(REMOTE_FAILURE_WORKSPACE_SCAN_MAX);
    for entry in entries {
        if retained.len() >= REMOTE_FAILURE_WORKSPACE_SCAN_MAX {
            return Err("remote-failure-workspace-count-exceeded".to_string());
        }
        let path = entry.map_err(|error| format!("remote-failure-workspace-entry-failed:{error}"))?.path();
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("remote-failure-workspace-metadata-failed:{error}"))?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            retained.push(path);
        }
    }
    if retained.len() > 1 {
        return Err("remote-failure-workspace-ambiguous".to_string());
    }
    debug_assert!(retained.len() <= 1);
    debug_assert!(retained.len() <= REMOTE_FAILURE_WORKSPACE_SCAN_MAX);
    Ok(retained.pop())
}

#[cfg(target_os = "linux")]
fn cleanup_remote_failure_workspace(root: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if !root.exists() {
        return Ok(());
    }
    let mut pending = vec![root.to_path_buf()];
    debug_assert_eq!(pending.len(), 1);
    debug_assert_eq!(pending.last().map(PathBuf::as_path), Some(root));
    let mut visited = 0_usize;
    while let Some(path) = pending.pop() {
        if visited >= REMOTE_FAILURE_CLEANUP_ENTRIES_MAX {
            return Err(std::io::Error::other("remote failure cleanup entry limit exceeded"));
        }
        visited = visited.saturating_add(1);
        debug_assert!(visited <= REMOTE_FAILURE_CLEANUP_ENTRIES_MAX);
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(REMOTE_FAILURE_CLEANUP_DIRECTORY_MODE))?;
            pending.extend(std::fs::read_dir(&path)?.filter_map(Result::ok).map(|entry| entry.path()));
        } else if metadata.is_file() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(REMOTE_FAILURE_CLEANUP_FILE_MODE))?;
        }
    }
    std::fs::remove_dir_all(root)
}

fn local_derivation_registry(
    request: &ConcreteBuildRequest,
    plan: &RemoteExecutablePlan,
) -> Result<(StorePath<String>, crunch_build::DerivationRegistry), String> {
    let mut registry = crunch_build::DerivationRegistry::new(&request.store_prefix);
    let (declared, computed_abs) = match &request.payload {
        RemoteConcreteBuildPayload::Derivation { drv_path, drv_json } => {
            let declared = StorePath::from_absolute_path_with_prefix(drv_path.as_bytes(), &request.store_prefix)
                .map_err(|_| "remote-local-executor-drv-path-invalid".to_string())?;
            let drv: crunch_glue::CrunchDerivation = serde_json::from_str(drv_json)
                .map_err(|err| format!("remote-local-executor-derivation-json-invalid: {err}"))?;
            let mut conversion_cache = crunch_glue::ConversionCache::new(&request.store_prefix);
            let (computed, _) = crunch_glue::convert(&drv, &mut conversion_cache)
                .map_err(|err| format!("remote-local-executor-derivation-convert-invalid: {err}"))?;
            if declared != computed {
                return Err("remote-local-executor-drv-path-mismatch".to_string());
            }
            crunch_build::populate_registry(&mut registry, conversion_cache.iter_entries());
            (declared, computed.to_absolute_path_with_prefix(&request.store_prefix))
        }
        RemoteConcreteBuildPayload::NixDerivation {
            drv_path,
            drv_json: _,
            closure,
        } => {
            if closure.is_empty() {
                return Err("remote-local-executor-nix-derivation-closure-missing".to_string());
            }
            let declared = StorePath::from_absolute_path_with_prefix(drv_path.as_bytes(), &request.store_prefix)
                .map_err(|_| "remote-local-executor-drv-path-invalid".to_string())?;
            let mut entries = Vec::with_capacity(closure.len());
            let mut resolved_outputs = Vec::new();
            for entry in closure {
                let path = StorePath::from_absolute_path_with_prefix(entry.drv_path.as_bytes(), &request.store_prefix)
                    .map_err(|_| "remote-local-executor-closure-path-invalid".to_string())?;
                let derivation = parse_remote_derivation_json(&entry.derivation_json)?;
                let hdm = decode_hex_32(&entry.hash_derivation_modulo)
                    .ok_or_else(|| "remote-local-executor-closure-hdm-invalid".to_string())?;
                let is_ca = derivation.outputs.values().all(|output| output.path.is_none() && output.ca_hash.is_none());
                if is_ca {
                    let absolute = path.to_absolute_path_with_prefix(&request.store_prefix);
                    for output in &entry.outputs {
                        let resolved = StorePath::from_absolute_path_with_prefix(
                            output.logical_path.as_bytes(),
                            &request.store_prefix,
                        )
                        .map_err(|_| "remote-local-executor-closure-output-path-invalid".to_string())?;
                        resolved_outputs.push((absolute.clone(), output.name.clone(), resolved));
                    }
                }
                entries.push((path, hdm, derivation, is_ca, Vec::new(), None));
            }
            crunch_build::populate_registry(&mut registry, entries);
            for (drv_abs, output_name, resolved) in resolved_outputs {
                registry
                    .resolve_output(&drv_abs, &output_name, resolved)
                    .map_err(|error| format!("remote-local-executor-closure-output-registration: {error}"))?;
            }
            let declared_abs = declared.to_absolute_path_with_prefix(&request.store_prefix);
            if registry.get_by_drv_path(&declared_abs).is_none() {
                return Err("remote-local-executor-registry-root-missing".to_string());
            }
            (declared, declared_abs)
        }
        RemoteConcreteBuildPayload::Action { .. } => {
            return Err("remote-local-executor-action-unsupported".to_string());
        }
    };
    if !matches!(
        &plan.source,
        RemoteExecutablePlanSource::Derivation { computed_drv_path, .. }
            if computed_drv_path == &computed_abs
    ) {
        return Err("remote-local-executor-plan-source-mismatch".to_string());
    }
    if registry.get_by_drv_path(&computed_abs).is_none() {
        return Err("remote-local-executor-registry-root-missing".to_string());
    }
    debug_assert_eq!(declared.to_absolute_path_with_prefix(&request.store_prefix), computed_abs);
    debug_assert!(registry.get_by_drv_path(&computed_abs).is_some());
    Ok((declared, registry))
}

fn remote_execution_outcome_from_build_outcome(
    request: &ConcreteBuildRequest,
    plan: &RemoteExecutablePlan,
    outcome: &crunch_build::BuildOutcome,
) -> Result<RemoteExecutionOutcome, String> {
    let mut outputs = Vec::with_capacity(plan.expected_outputs.len());
    for expected in &plan.expected_outputs {
        let path_info = outcome
            .outputs
            .get(&expected.name)
            .ok_or_else(|| "remote-local-executor-output-missing".to_string())?;
        outputs.push(remote_execution_output_from_pathinfo(&request.store_prefix, expected, path_info, None)?);
    }
    remote_execution_outcome_from_outputs(request, plan, outputs)
}

fn remote_execution_outcome_from_outputs(
    request: &ConcreteBuildRequest,
    plan: &RemoteExecutablePlan,
    outputs: Vec<RemoteExecutionOutput>,
) -> Result<RemoteExecutionOutcome, String> {
    let output_size_bytes = sum_remote_execution_output_sizes(&outputs)?;
    let output_digest_blake3 = remote_execution_outputs_digest(&outputs)?;
    Ok(RemoteExecutionOutcome {
        request_id: request.request_id.clone(),
        plan_digest_blake3: plan.plan_digest_blake3.clone(),
        output_digest_blake3,
        output_size_bytes,
        outputs,
    })
}

fn remote_execution_output_from_pathinfo(
    store_prefix: &str,
    expected: &RemoteExpectedOutput,
    path_info: &PathInfo,
    nar_payload: Option<Vec<u8>>,
) -> Result<RemoteExecutionOutput, String> {
    let logical_path = path_info.store_path.to_absolute_path_with_prefix(store_prefix);
    if let Some(expected_logical_path) = &expected.logical_path
        && &logical_path != expected_logical_path
    {
        return Err("remote-local-executor-output-path-mismatch".to_string());
    }
    let content_digest_blake3 = remote_pathinfo_node_digest_blake3(path_info)?;
    let artifact_attestation_digest_blake3 =
        crunch_store::artifact_attestation_digest_for_pathinfo(store_prefix, path_info, &expected.name, None)
            .map_err(|err| format!("remote-local-executor-artifact-digest: {err}"))?
            .to_hex();
    let output = RemoteExecutionOutput {
        name: expected.name.clone(),
        logical_path,
        content_digest_blake3,
        size_bytes: path_info.nar_size,
        artifact_attestation_digest_blake3,
        path_info: Some(path_info.clone()),
        nar_payload,
    };
    debug_assert_eq!(output.name, expected.name);
    debug_assert_eq!(output.size_bytes, path_info.nar_size);
    Ok(output)
}

fn remote_pathinfo_node_digest_blake3(path_info: &PathInfo) -> Result<String, String> {
    let node_bytes =
        serde_json::to_vec(&path_info.node).map_err(|err| format!("remote-local-executor-node-digest-json: {err}"))?;
    Ok(blake3::hash(&node_bytes).to_hex().to_string())
}

pub fn bind_remote_production_dispatch(
    plan: &mut RemoteClientDispatchPlan,
    attempt: RemoteProductionAttemptBinding,
    transfer_policy: RemoteTransferPolicy,
    failure_debug_policy: crunch_build::distributed::RemoteFailureDebugPolicy,
    state_dir: &Path,
) -> Result<(), String> {
    transfer_policy.validate().map_err(|reason| reason.as_str().to_string())?;
    failure_debug_policy.validate().map_err(|reason| reason.as_str().to_string())?;
    let binding = plan.client.request.endpoint_binding.as_ref().ok_or("remote-production-endpoint-binding-required")?;
    binding.validate().map_err(|_| "remote-production-endpoint-binding-invalid".to_string())?;
    if binding.spec.kind != crunch_remote_core::endpoint::EndpointKind::BuilderTicket
        || binding.spec.name != plan.client.hello.endpoint_id
        || binding.spec.store_prefix != plan.client.request.store_prefix
    {
        return Err("remote-production-endpoint-binding-mismatch".into());
    }
    plan.client.request.production_attempt = Some(attempt);
    plan.client.request.transfer_policy = Some(transfer_policy);
    plan.client.request.failure_debug_policy = failure_debug_policy;
    let mut is_request_frame_updated = false;
    for frame in &mut plan.command.input_frames {
        if let RemoteFrame::BuildRequest { request } = frame {
            *request = plan.client.request.clone();
            is_request_frame_updated = true;
        }
    }
    if !is_request_frame_updated {
        return Err("remote-production-build-request-frame-missing".to_string());
    }
    plan.command.production_transfer = Some(RemoteProductionTransferClient {
        state_dir: state_dir.to_path_buf(),
        transfer_policy,
        telemetry_policy: default_remote_telemetry_policy(),
        trusted_output_keys: plan.client.trusted_output_keys.clone(),
        input_transfer: None,
        interrupt_after_input_chunks: None,
        interrupt_after_output_chunks: None,
    });
    assert!(plan.client.request.production_attempt.is_some());
    assert!(plan.client.request.transfer_policy.is_some());
    debug_assert!(plan.client.request.failure_debug_policy.validate().is_ok());
    Ok(())
}

pub fn set_remote_production_interrupt_after_input_chunks(
    command: &mut RemoteStdioCommand,
    chunk_count: u32,
) -> Result<(), String> {
    if chunk_count == 0 {
        return Err("remote-production-interrupt-chunk-count-zero".to_string());
    }
    let production = command
        .production_transfer
        .as_mut()
        .ok_or_else(|| "remote-production-transfer-context-missing".to_string())?;
    production.interrupt_after_input_chunks = Some(chunk_count);
    assert_eq!(production.interrupt_after_input_chunks, Some(chunk_count));
    assert!(chunk_count > 0);
    Ok(())
}

pub fn set_remote_production_interrupt_after_output_chunks(
    command: &mut RemoteStdioCommand,
    chunk_count: u32,
) -> Result<(), String> {
    if chunk_count == 0 {
        return Err("remote-production-interrupt-chunk-count-zero".to_string());
    }
    let production = command
        .production_transfer
        .as_mut()
        .ok_or_else(|| "remote-production-transfer-context-missing".to_string())?;
    production.interrupt_after_output_chunks = Some(chunk_count);
    assert_eq!(production.interrupt_after_output_chunks, Some(chunk_count));
    assert!(chunk_count > 0);
    Ok(())
}

pub fn set_remote_production_telemetry_policy(
    command: &mut RemoteStdioCommand,
    policy: RemoteTelemetryPolicy,
) -> Result<(), String> {
    policy.validate().map_err(|reason| reason.as_str().to_string())?;
    let production = command
        .production_transfer
        .as_mut()
        .ok_or_else(|| "remote-production-transfer-context-missing".to_string())?;
    production.telemetry_policy = policy;
    assert_eq!(production.telemetry_policy, policy);
    assert!(policy.batch_size <= policy.event_capacity);
    Ok(())
}

pub fn set_remote_diagnostic_trace_context(
    command: &mut RemoteStdioCommand,
    context: Option<RemoteTraceContext>,
) -> Result<(), String> {
    command.input_frames.retain(|frame| !matches!(frame, RemoteFrame::TraceContext { .. }));
    let hello_index = command
        .input_frames
        .iter()
        .position(|frame| matches!(frame, RemoteFrame::Hello { .. }))
        .ok_or_else(|| "remote-production-hello-frame-missing".to_string())?;
    let hello = match &mut command.input_frames[hello_index] {
        RemoteFrame::Hello { hello } => hello,
        _ => return Err("remote-production-hello-frame-index-invalid".to_string()),
    };
    if !hello.capabilities.iter().any(|capability| capability == REMOTE_TRACE_CONTEXT_CAPABILITY) {
        hello.capabilities.push(REMOTE_TRACE_CONTEXT_CAPABILITY.to_string());
    }
    if hello.capabilities.len() > MAX_REMOTE_CAPABILITIES {
        return Err(format!("capability count exceeds {MAX_REMOTE_CAPABILITIES}"));
    }
    let trace_index = hello_index.checked_add(1).ok_or_else(|| "remote-trace-frame-index-overflow".to_string())?;
    command.input_frames.insert(trace_index, RemoteFrame::TraceContext { context });
    assert!(matches!(command.input_frames.get(trace_index), Some(RemoteFrame::TraceContext { .. })));
    assert!(hello_index < trace_index);
    Ok(())
}

pub async fn prepare_remote_production_input_transfer(
    store: &crunch_store::OwnedTransferObjectStore,
    command: &mut RemoteStdioCommand,
    request: &ConcreteBuildRequest,
    source_state_dir: &Path,
) -> Result<(), String> {
    let production = command
        .production_transfer
        .as_mut()
        .ok_or_else(|| "remote-production-transfer-context-missing".to_string())?;
    let attempt = request.production_attempt.as_ref().ok_or_else(|| "remote-production-attempt-missing".to_string())?;
    let policy = request.transfer_policy.ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    if policy != production.transfer_policy {
        return Err("remote-production-transfer-policy-mismatch".to_string());
    }
    let spool_dir = production.state_dir.join(REMOTE_TRANSFER_SPOOL_DIR).join(&request.request_id).join("inputs");
    let mut artifacts = Vec::with_capacity(request.input_refs.len());
    for input_ref in &request.input_refs {
        artifacts.push(
            prepare_remote_input_nar_artifact(
                &RemoteInputNarPrepareContext {
                    store,
                    request,
                    source_state_dir,
                    spool_dir: &spool_dir,
                    policy,
                },
                input_ref,
            )
            .await?,
        );
    }
    if artifacts.is_empty() {
        production.input_transfer = None;
        return Ok(());
    }
    let prepared = crate::remote_transfer::prepare_remote_transfer(
        crate::remote_transfer::RemoteTransferBinding {
            job_id: attempt.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            fence_generation: attempt.fence_generation,
            store_prefix: request.store_prefix.clone(),
            requested_content_blake3: remote_input_requested_content_digest(request)?,
        },
        policy,
        artifacts,
    )?;
    production.input_transfer = Some(prepared);
    assert!(production.input_transfer.is_some());
    assert!(
        command
            .input_frames
            .iter()
            .all(|frame| { !matches!(frame, RemoteFrame::InputUpload { upload } if !upload.artifacts.is_empty()) })
    );
    Ok(())
}

struct RemoteInputNarPrepareContext<'a> {
    store: &'a crunch_store::OwnedTransferObjectStore,
    request: &'a ConcreteBuildRequest,
    source_state_dir: &'a Path,
    spool_dir: &'a Path,
    policy: RemoteTransferPolicy,
}

async fn prepare_remote_input_nar_artifact(
    context: &RemoteInputNarPrepareContext<'_>,
    input_ref: &str,
) -> Result<crate::remote_transfer::PreparedRemoteTransferArtifact, String> {
    let source_scratch;
    let host_path =
        match remote_input_ref_host_path(context.store.output_dir_str(), &context.request.store_prefix, input_ref) {
            Ok(path) => path,
            Err(reason) if reason == "remote-input-source-path-missing" => {
                source_scratch = tempfile::Builder::new()
                    .prefix("mantle-remote-streamed-source-input-")
                    .tempdir()
                    .map_err(|err| format!("remote-input-source-state-scratch-failed: {err}"))?;
                let is_materialized = crate::source_bundle::materialize_imported_source_record_for_store_path(
                    context.source_state_dir,
                    &context.request.store_prefix,
                    input_ref,
                    source_scratch.path(),
                )
                .map_err(|err| format!("remote-input-source-state-materialize-failed: {err}"))?;
                if !is_materialized {
                    return Err("remote-input-source-path-missing".to_string());
                }
                source_scratch.path().to_path_buf()
            }
            Err(reason) => return Err(reason),
        };
    let node = context
        .store
        .ingest_host_path(&host_path)
        .await
        .map_err(|err| format!("remote-input-source-ingest-failed: {err}"))?;
    let artifact = crate::remote_transfer::prepare_nar_node_transfer_artifact(
        context.store,
        &node,
        remote_input_nar_artifact_id(input_ref)?,
        context.spool_dir,
        true,
        context.policy,
    )
    .await?;
    debug_assert!(artifact.source_path.is_file());
    debug_assert!(artifact.descriptor.size_bytes > 0);
    Ok(artifact)
}

fn remote_input_nar_artifact_id(input_ref: &str) -> Result<RemoteTransferArtifactId, String> {
    RemoteTransferArtifactId::new(crunch_remote_core::identity::hashed_transfer_artifact_id(
        crunch_remote_core::identity::TransferArtifactIdentity {
            domain: REMOTE_INPUT_NAR_ARTIFACT_DOMAIN,
            identity: input_ref,
        },
    ))
    .map_err(|reason| reason.as_str().to_string())
}

fn remote_output_nar_artifact_id(
    output_name: &str,
    logical_path: impl AsRef<str>,
) -> Result<RemoteTransferArtifactId, String> {
    let identity = crunch_remote_core::identity::hashed_output_transfer_artifact_id(
        crunch_remote_core::identity::OutputTransferArtifactIdentity {
            domain: REMOTE_OUTPUT_NAR_ARTIFACT_DOMAIN,
            output_name,
            logical_path: logical_path.as_ref(),
        },
    )
    .ok_or_else(|| "remote-output-transfer-artifact-identity-length-overflow".to_string())?;
    RemoteTransferArtifactId::new(identity).map_err(|reason| reason.as_str().to_string())
}

fn remote_output_pathinfo_artifact_id(
    output_name: &str,
    logical_path: impl AsRef<str>,
) -> Result<RemoteTransferArtifactId, String> {
    let identity = crunch_remote_core::identity::hashed_output_transfer_artifact_id(
        crunch_remote_core::identity::OutputTransferArtifactIdentity {
            domain: REMOTE_OUTPUT_PATHINFO_ARTIFACT_DOMAIN,
            output_name,
            logical_path: logical_path.as_ref(),
        },
    )
    .ok_or_else(|| "remote-output-transfer-artifact-identity-length-overflow".to_string())?;
    RemoteTransferArtifactId::new(identity).map_err(|reason| reason.as_str().to_string())
}

fn remote_input_requested_content_digest(request: &ConcreteBuildRequest) -> Result<RemoteTransferDigest, String> {
    RemoteTransferDigest::new(crunch_remote_core::identity::production_input_requested_content_digest(
        &request.request_id,
        request.input_refs.iter().map(String::as_str),
    ))
    .map_err(|reason| reason.as_str().to_string())
}

pub async fn populate_remote_input_upload_artifacts_from_store(
    store: &crunch_store::StoreHandle,
    command: &mut RemoteStdioCommand,
    request: &ConcreteBuildRequest,
) -> Result<(), String> {
    let artifacts = plan_remote_input_upload_artifacts_from_store(store, request).await?;
    attach_remote_input_upload_artifacts(command, request, artifacts)
}

pub async fn populate_remote_input_upload_artifacts_from_store_or_source_state(
    store: &crunch_store::StoreHandle,
    command: &mut RemoteStdioCommand,
    request: &ConcreteBuildRequest,
    source_state_dir: &Path,
) -> Result<(), String> {
    let artifacts =
        plan_remote_input_upload_artifacts_from_store_or_source_state(store, request, source_state_dir).await?;
    attach_remote_input_upload_artifacts(command, request, artifacts)
}

fn attach_remote_input_upload_artifacts(
    command: &mut RemoteStdioCommand,
    request: &ConcreteBuildRequest,
    artifacts: Vec<RemoteInputUploadArtifact>,
) -> Result<(), String> {
    let artifact_count = artifacts.len();
    for frame in &mut command.input_frames {
        if let RemoteFrame::InputUpload { upload } = frame {
            upload.artifacts = artifacts;
            upload.byte_count = remote_input_upload_byte_count(&upload.refs, &upload.artifacts)?;
            validate_remote_input_upload_artifacts(
                &request.request_id,
                &upload.refs,
                &request.source_input_refs,
                &upload.artifacts,
            )?;
            let _summary = plan_remote_input_upload_privacy_summary(
                &upload.refs,
                &request.source_input_refs,
                &upload.artifacts,
                &RemoteInputUploadPrivacyPolicy::default(),
            )?;
            debug_assert_eq!(upload.artifacts.len(), artifact_count);
            debug_assert_eq!(upload.request_id, request.request_id);
            return Ok(());
        }
    }
    Err("remote-input-upload-frame-missing".to_string())
}

pub async fn plan_remote_input_upload_artifacts_from_store(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
) -> Result<Vec<RemoteInputUploadArtifact>, String> {
    plan_remote_input_upload_artifacts(store, request, None).await
}

pub async fn plan_remote_input_upload_artifacts_from_store_or_source_state(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    source_state_dir: &Path,
) -> Result<Vec<RemoteInputUploadArtifact>, String> {
    plan_remote_input_upload_artifacts(store, request, Some(source_state_dir)).await
}

async fn plan_remote_input_upload_artifacts(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    source_state_dir: Option<&Path>,
) -> Result<Vec<RemoteInputUploadArtifact>, String> {
    validate_source_input_refs(request)?;
    let mut artifacts = Vec::with_capacity(request.source_input_refs.len());
    for input_ref in &request.source_input_refs {
        let payload = render_remote_input_nar_payload_for_ref(store, request, input_ref, source_state_dir).await?;
        let size_bytes = remote_payload_size_bytes(payload.len())?;
        artifacts.push(RemoteInputUploadArtifact {
            request_id: request.request_id.clone(),
            input_ref: input_ref.clone(),
            artifact_kind: RemoteInputUploadArtifactKind::Nar,
            digest_blake3: blake3::hash(&payload).to_hex().to_string(),
            size_bytes,
            payload,
        });
    }
    Ok(artifacts)
}

fn remote_input_upload_byte_count(
    uploaded_refs: &[String],
    artifacts: &[RemoteInputUploadArtifact],
) -> Result<u64, String> {
    let mut total = remote_input_ref_upload_bytes(uploaded_refs)?;
    for artifact in artifacts {
        total = total
            .checked_add(artifact.size_bytes)
            .ok_or_else(|| "remote-input-upload-byte-count-overflow".to_string())?;
    }
    Ok(total)
}

fn remote_input_ref_host_path(
    output_dir: &str,
    store_prefix: &str,
    input_ref: impl AsRef<str>,
) -> Result<PathBuf, String> {
    let input_ref = input_ref.as_ref();
    let logical_path = PathBuf::from(input_ref);
    if logical_path.exists() {
        return Ok(logical_path);
    }
    let store_path = parse_remote_output_store_path(input_ref, store_prefix)?;
    let store_host_path = PathBuf::from(store_path.to_absolute_path_with_prefix(output_dir));
    if store_host_path.exists() {
        return Ok(store_host_path);
    }
    Err("remote-input-source-path-missing".to_string())
}

async fn render_remote_input_nar_payload_for_ref(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    input_ref: &str,
    source_state_dir: Option<&Path>,
) -> Result<Vec<u8>, String> {
    match remote_input_ref_host_path(store.output_dir_str(), &request.store_prefix, input_ref) {
        Ok(host_path) => render_remote_input_nar_payload(store, &host_path).await,
        Err(err) if err == "remote-input-source-path-missing" => {
            render_remote_input_nar_payload_from_source_state(store, request, input_ref, source_state_dir).await
        }
        Err(err) => Err(err),
    }
}

async fn render_remote_input_nar_payload_from_source_state(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    input_ref: &str,
    source_state_dir: Option<&Path>,
) -> Result<Vec<u8>, String> {
    let source_state_dir = source_state_dir.ok_or_else(|| "remote-input-source-path-missing".to_string())?;
    let scratch = tempfile::Builder::new()
        .prefix("mantle-remote-source-input-")
        .tempdir()
        .map_err(|err| format!("remote-input-source-state-scratch-failed: {err}"))?;
    let is_materialized = crate::source_bundle::materialize_imported_source_record_for_store_path(
        source_state_dir,
        &request.store_prefix,
        input_ref,
        scratch.path(),
    )
    .map_err(|err| format!("remote-input-source-state-materialize-failed: {err}"))?;
    if !is_materialized {
        return Err("remote-input-source-path-missing".to_string());
    }
    render_remote_input_nar_payload(store, scratch.path()).await
}

async fn render_remote_input_nar_payload(
    store: &crunch_store::StoreHandle,
    host_path: &Path,
) -> Result<Vec<u8>, String> {
    let node = store
        .transfer_objects()
        .ingest_host_path(host_path)
        .await
        .map_err(|err| format!("remote-input-source-ingest-failed: {err}"))?;
    let mut writer = BoundedAsyncVecWriter::new(MAX_REMOTE_INLINE_NAR_PAYLOAD_BYTES);
    store
        .render_nar(&node, &mut writer)
        .await
        .map_err(|err| format!("remote-input-nar-render-failed: {err}"))?;
    Ok(writer.into_inner())
}

async fn materialize_remote_input_upload(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    upload: &RemoteInputUpload,
) -> Result<(), String> {
    if upload.streamed {
        if !upload.artifacts.is_empty() {
            return Err("remote-streamed-input-inline-artifact-forbidden".to_string());
        }
        for input_ref in &upload.refs {
            remote_input_ref_host_path(store.output_dir_str(), &request.store_prefix, input_ref)
                .map_err(|_| "remote-streamed-input-materialization-missing".to_string())?;
        }
        assert!(upload.artifacts.is_empty());
        assert!(upload.refs.len() <= request.input_refs.len());
        return Ok(());
    }
    validate_remote_input_upload_artifacts(
        &request.request_id,
        &upload.refs,
        &request.source_input_refs,
        &upload.artifacts,
    )?;
    for artifact in &upload.artifacts {
        materialize_remote_input_artifact(store, &request.store_prefix, artifact).await?;
    }
    Ok(())
}

async fn materialize_remote_input_artifact(
    store: &crunch_store::StoreHandle,
    store_prefix: &str,
    artifact: &RemoteInputUploadArtifact,
) -> Result<(), String> {
    let store_path = parse_remote_output_store_path(&artifact.input_ref, store_prefix)?;
    let mut reader = std::io::Cursor::new(artifact.payload.as_slice());
    let (node, _nar_sha256, nar_size) = store
        .transfer_objects()
        .ingest_nar(&mut reader, &None)
        .await
        .map_err(|err| format!("remote-input-nar-ingest-failed: {err}"))?;
    if nar_size != artifact.size_bytes {
        return Err("remote-input-nar-size-mismatch".to_string());
    }
    export_remote_input_node(store, &store_path, &node).await
}

async fn materialize_streamed_remote_inputs(
    store: &crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    manifest: &crunch_build::distributed::CanonicalRemoteTransferManifest,
    receiver_root: &Path,
) -> Result<(), String> {
    let expected_ids = request
        .input_refs
        .iter()
        .map(|input_ref| remote_input_nar_artifact_id(input_ref))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let actual_ids = manifest
        .manifest
        .artifacts
        .iter()
        .map(|artifact| artifact.artifact_id.clone())
        .collect::<BTreeSet<_>>();
    if actual_ids != expected_ids {
        return Err("remote-streamed-input-manifest-set-mismatch".to_string());
    }
    for input_ref in &request.input_refs {
        let artifact_id = remote_input_nar_artifact_id(input_ref)?;
        let descriptor = manifest
            .manifest
            .artifacts
            .iter()
            .find(|artifact| artifact.artifact_id == artifact_id)
            .ok_or_else(|| "remote-streamed-input-artifact-missing".to_string())?;
        if descriptor.artifact_kind != RemoteTransferArtifactKind::Nar {
            return Err("remote-streamed-input-artifact-kind-mismatch".to_string());
        }
        let reader = crate::remote_transfer::open_remote_transfer_received_artifact(receiver_root, &artifact_id)
            .map_err(|err| format!("remote-streamed-input-open-failed: {err}"))?;
        let mut reader = tokio::fs::File::from_std(reader);
        let (node, nar_sha256, nar_size) = store
            .transfer_objects()
            .ingest_nar(&mut reader, &None)
            .await
            .map_err(|err| format!("remote-streamed-input-nar-ingest-failed: {err}"))?;
        if nar_size != descriptor.size_bytes {
            return Err("remote-streamed-input-nar-size-mismatch".to_string());
        }
        if descriptor
            .nar_sha256_hex
            .as_deref()
            .is_some_and(|expected| expected != data_encoding::HEXLOWER.encode(&nar_sha256))
        {
            return Err("remote-streamed-input-nar-sha256-mismatch".to_string());
        }
        let store_path = parse_remote_output_store_path(input_ref, &request.store_prefix)?;
        export_remote_input_node(store, &store_path, &node).await?;
    }
    assert_eq!(expected_ids.len(), request.input_refs.len());
    assert!(manifest.total_bytes <= request.transfer_policy.unwrap_or_default().total_bytes_max);
    Ok(())
}

async fn export_remote_input_node(
    store: &crunch_store::StoreHandle,
    store_path: &StorePath<String>,
    node: &snix_castore::Node,
) -> Result<(), String> {
    store
        .transfer_objects()
        .export_node_to_output(node, store_path.to_absolute_path_with_prefix(store.store_dir()).as_str())
        .await
        .map_err(|err| format!("remote-input-export-failed: {err}"))
}

struct PreparedRemoteProductionOutput {
    result: RemoteBuildFinished,
    transfer: crate::remote_transfer::PreparedRemoteTransfer,
}

async fn prepare_remote_production_output(
    executor: &RemoteLocalBuildExecutor,
    request: &ConcreteBuildRequest,
    execution: &RemoteExecutionOutcome,
) -> Result<PreparedRemoteProductionOutput, String> {
    let attempt = request.production_attempt.as_ref().ok_or_else(|| "remote-production-attempt-missing".to_string())?;
    let policy = request.transfer_policy.ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    let store = open_remote_local_executor_store(executor).await?;
    let spool_dir = executor.state_dir.join(REMOTE_TRANSFER_SPOOL_DIR).join(&request.request_id).join("outputs");
    let mut outputs = sign_remote_execution_outputs(&execution.outputs, &executor.signing_key_id())?;
    let mut artifacts = Vec::with_capacity(outputs.len().saturating_mul(REMOTE_TRANSFER_ARTIFACTS_PER_PATHINFO_OUTPUT));
    for output in &mut outputs {
        let path_info =
            output.path_info.as_ref().ok_or_else(|| "remote-production-output-pathinfo-missing".to_string())?;
        let pathinfo = crate::remote_transfer::prepare_pathinfo_transfer_artifact_with_id(
            path_info,
            remote_output_pathinfo_artifact_id(&output.name, &output.logical_path)?,
            &spool_dir,
            true,
            policy,
        )?;
        let nar = crate::remote_transfer::prepare_nar_transfer_artifact(
            &store.owned_transfer_objects(),
            path_info,
            remote_output_nar_artifact_id(&output.name, &output.logical_path)?,
            &spool_dir,
            true,
            policy,
        )
        .await?;
        output.nar_payload_digest_blake3 = Some(nar.descriptor.digest_blake3.as_str().to_string());
        output.nar_payload_size_bytes = Some(nar.descriptor.size_bytes);
        artifacts.push(pathinfo);
        artifacts.push(nar);
    }
    let output_digest_blake3 = remote_produced_outputs_content_digest(&outputs);
    let requested_content_blake3 =
        RemoteTransferDigest::new(output_digest_blake3.clone()).map_err(|reason| reason.as_str().to_string())?;
    let transfer = crate::remote_transfer::prepare_remote_transfer(
        crate::remote_transfer::RemoteTransferBinding {
            job_id: attempt.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            fence_generation: attempt.fence_generation,
            store_prefix: request.store_prefix.clone(),
            requested_content_blake3,
        },
        policy,
        artifacts,
    )?;
    let result = RemoteBuildFinished {
        request_id: request.request_id.clone(),
        output_digest_blake3,
        builder_signing_key_id: executor.signing_key_id(),
        store_prefix: request.store_prefix.clone(),
        outputs,
        usage: None,
    };
    validate_remote_produced_outputs(request, &result)?;
    assert!(!transfer.manifest.manifest.artifacts.is_empty());
    assert!(transfer.manifest.total_bytes > 0);
    Ok(PreparedRemoteProductionOutput { result, transfer })
}

async fn open_remote_local_executor_store(
    executor: &RemoteLocalBuildExecutor,
) -> Result<crunch_store::StoreHandle, String> {
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        source_admission: None,
        backend: executor.backend,
        state_dir: executor.state_dir.clone(),
        output_dir: executor.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: executor.store_prefix.clone(),
        base_state_dirs: Vec::new(),
    })
    .await
    .map_err(|err| format!("remote-local-executor-open-store: {err}"))
}

struct BoundedAsyncVecWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl BoundedAsyncVecWriter {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl AsyncWrite for BoundedAsyncVecWriter {
    fn poll_write(mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let remaining = self.max_bytes.saturating_sub(self.bytes.len());
        if buf.len() > remaining {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "remote output NAR payload exceeds frame limit",
            )));
        }
        self.bytes.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn validate_local_executor_input_refs(request: &ConcreteBuildRequest, input_refs: &[String]) -> Result<(), String> {
    if input_refs.len() > MAX_REMOTE_INPUT_REFS || request.input_refs.len() > MAX_REMOTE_INPUT_REFS {
        return Err(format!("input-ref-count-exceeds-{MAX_REMOTE_INPUT_REFS}"));
    }
    let requested = request.input_refs.iter().collect::<BTreeSet<_>>();
    let uploaded = input_refs.iter().collect::<BTreeSet<_>>();
    if requested.len() != request.input_refs.len() || uploaded.len() != input_refs.len() {
        return Err("remote-local-executor-input-refs-duplicate".to_string());
    }
    if requested != uploaded {
        return Err("remote-local-executor-input-refs-mismatch".to_string());
    }
    Ok(())
}

fn validate_remote_execution_plan(plan: &RemoteExecutablePlan) -> Result<(), String> {
    if plan.request_id.is_empty() || plan.plan_digest_blake3.is_empty() {
        return Err("remote-executor-plan-identity-empty".to_string());
    }
    if !is_blake3_hex_digest(&plan.plan_digest_blake3) {
        return Err("remote-executor-plan-digest-invalid".to_string());
    }
    validate_command_args(&plan.command_args)?;
    validate_command_env(&plan.command_env)?;
    validate_expected_outputs(&plan.expected_outputs, &plan.store_prefix)
}

fn fixture_execution_output(
    plan: &RemoteExecutablePlan,
    input_refs: &[String],
    expected: &RemoteExpectedOutput,
) -> RemoteExecutionOutput {
    let content_digest_blake3 = remote_fixture_output_content_digest(plan, input_refs, expected);
    let artifact_attestation_digest_blake3 =
        remote_fixture_artifact_attestation_digest(plan, expected, &content_digest_blake3);
    RemoteExecutionOutput {
        name: expected.name.clone(),
        logical_path: remote_fixture_output_logical_path(plan, input_refs, expected, &content_digest_blake3),
        content_digest_blake3,
        size_bytes: REMOTE_LOOPBACK_OUTPUT_BYTES,
        artifact_attestation_digest_blake3,
        path_info: None,
        nar_payload: None,
    }
}

fn remote_fixture_output_content_digest(
    plan: &RemoteExecutablePlan,
    input_refs: &[String],
    expected: &RemoteExpectedOutput,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "fixture-plan", &plan.plan_digest_blake3);
    hash_labeled_str(&mut hasher, "output-name", &expected.name);
    match &expected.logical_path {
        Some(logical_path) => hash_labeled_str(&mut hasher, "output-path", logical_path),
        None => hash_labeled_str(&mut hasher, "output-path-state", "content-addressed-unknown"),
    }
    for input_ref in input_refs {
        hash_labeled_str(&mut hasher, "input-ref", input_ref);
    }
    hasher.finalize().to_hex().to_string()
}

fn remote_fixture_output_logical_path(
    plan: &RemoteExecutablePlan,
    _input_refs: &[String],
    expected: &RemoteExpectedOutput,
    content_digest_blake3: &str,
) -> String {
    match &expected.logical_path {
        Some(logical_path) => logical_path.clone(),
        None => {
            let store_hash = content_digest_blake3.get(..STORE_PATH_HASH_CHARS).unwrap_or(content_digest_blake3);
            format!("{}/{}-{}", plan.store_prefix, store_hash, expected.name)
        }
    }
}

fn remote_fixture_artifact_attestation_digest(
    plan: &RemoteExecutablePlan,
    expected: &RemoteExpectedOutput,
    content_digest_blake3: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "fixture-artifact-plan", &plan.plan_digest_blake3);
    hash_labeled_str(&mut hasher, "output-name", &expected.name);
    hash_labeled_str(&mut hasher, "content-digest", content_digest_blake3);
    hasher.finalize().to_hex().to_string()
}

fn sum_remote_execution_output_sizes(outputs: &[RemoteExecutionOutput]) -> Result<u64, String> {
    crunch_remote_core::output::sum_execution_output_sizes(outputs.iter().map(|output| output.size_bytes))
        .map_err(|reason| reason.as_str().to_string())
}

fn remote_execution_outputs_digest(outputs: &[RemoteExecutionOutput]) -> Result<String, String> {
    let mut receipt = crunch_remote_core::receipt::OrderedOutputReceipt::new();
    for output in outputs {
        let (nar_payload_digest_blake3, nar_payload_size_bytes) = remote_nar_payload_summary(output)?;
        receipt.append(crunch_remote_core::receipt::OutputReceiptFields {
            name: &output.name,
            logical_path: &output.logical_path,
            content_digest_blake3: &output.content_digest_blake3,
            artifact_attestation_digest_blake3: &output.artifact_attestation_digest_blake3,
            size_bytes: output.size_bytes,
            nar_payload_digest_blake3: nar_payload_digest_blake3.as_deref(),
            nar_payload_size_bytes,
        });
    }
    Ok(blake3::Hash::from_bytes(receipt.finish()).to_hex().to_string())
}

fn sign_remote_execution_outputs(
    outputs: &[RemoteExecutionOutput],
    signing_key_id: &str,
) -> Result<Vec<RemoteProducedOutput>, String> {
    outputs
        .iter()
        .map(|output| {
            let (nar_payload_digest_blake3, nar_payload_size_bytes) = remote_nar_payload_summary(output)?;
            Ok(RemoteProducedOutput {
                name: output.name.clone(),
                logical_path: output.logical_path.clone(),
                content_digest_blake3: output.content_digest_blake3.clone(),
                size_bytes: output.size_bytes,
                path_info_signing_key_id: signing_key_id.to_string(),
                artifact_attestation_digest_blake3: output.artifact_attestation_digest_blake3.clone(),
                path_info: output.path_info.clone(),
                nar_payload_digest_blake3,
                nar_payload_size_bytes,
            })
        })
        .collect()
}

fn remote_nar_payload_summary(output: &RemoteExecutionOutput) -> Result<(Option<String>, Option<u64>), String> {
    let Some(payload) = &output.nar_payload else {
        return Ok((None, None));
    };
    let size_bytes = remote_payload_size_bytes(payload.len())?;
    if size_bytes != output.size_bytes {
        return Err("remote-output-nar-summary-size-mismatch".to_string());
    }
    Ok((Some(blake3::hash(payload).to_hex().to_string()), Some(size_bytes)))
}

fn plan_output_transfer_artifacts(
    request_id: &str,
    outputs: &[RemoteProducedOutput],
    execution_outputs: &[RemoteExecutionOutput],
) -> Result<Vec<RemoteOutputTransferArtifact>, String> {
    if request_id.is_empty() {
        return Err("remote-output-transfer-request-id-empty".to_string());
    }
    if outputs.len() > MAX_REMOTE_TRANSFER_ARTIFACTS {
        return Err(format!("remote-output-transfer-artifact-count-exceeds-{MAX_REMOTE_TRANSFER_ARTIFACTS}"));
    }
    let execution_by_name = execution_output_by_name(execution_outputs)?;
    let mut artifacts = Vec::with_capacity(outputs.len().saturating_mul(REMOTE_TRANSFER_ARTIFACTS_PER_PATHINFO_OUTPUT));
    for output in outputs {
        if let Some(path_info) = &output.path_info {
            artifacts.push(pathinfo_json_transfer_artifact(request_id, output, path_info)?);
        }
        if output.nar_payload_digest_blake3.is_some() {
            let execution = execution_by_name
                .get(output.name.as_str())
                .ok_or_else(|| "remote-output-transfer-execution-output-missing".to_string())?;
            artifacts.push(nar_transfer_artifact(request_id, output, execution)?);
        }
    }
    validate_remote_output_transfer_artifacts(request_id, outputs, &artifacts)?;
    debug_assert!(artifacts.len() <= MAX_REMOTE_TRANSFER_ARTIFACTS);
    debug_assert!(artifacts.iter().all(|artifact| artifact.request_id == request_id));
    Ok(artifacts)
}

fn execution_output_by_name(
    outputs: &[RemoteExecutionOutput],
) -> Result<BTreeMap<&str, &RemoteExecutionOutput>, String> {
    let mut by_name = BTreeMap::new();
    for output in outputs {
        if by_name.insert(output.name.as_str(), output).is_some() {
            return Err("remote-output-transfer-execution-output-duplicate".to_string());
        }
    }
    Ok(by_name)
}

fn nar_transfer_artifact(
    request_id: &str,
    output: &RemoteProducedOutput,
    execution: &RemoteExecutionOutput,
) -> Result<RemoteOutputTransferArtifact, String> {
    if execution.name != output.name {
        return Err("remote-output-transfer-nar-output-mismatch".to_string());
    }
    let payload = execution
        .nar_payload
        .clone()
        .ok_or_else(|| "remote-output-transfer-nar-payload-missing".to_string())?;
    let size_bytes = remote_payload_size_bytes(payload.len())?;
    if Some(size_bytes) != output.nar_payload_size_bytes {
        return Err("remote-output-transfer-nar-size-mismatch".to_string());
    }
    let digest_blake3 = blake3::hash(&payload).to_hex().to_string();
    if Some(digest_blake3.as_str()) != output.nar_payload_digest_blake3.as_deref() {
        return Err("remote-output-transfer-nar-digest-mismatch".to_string());
    }
    let artifact = RemoteOutputTransferArtifact {
        request_id: request_id.to_string(),
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        artifact_kind: RemoteOutputTransferArtifactKind::Nar,
        digest_blake3,
        size_bytes,
        payload,
    };
    debug_assert_eq!(artifact.output_name, execution.name);
    debug_assert_eq!(artifact.size_bytes, execution.size_bytes);
    Ok(artifact)
}

fn pathinfo_json_transfer_artifact(
    request_id: &str,
    output: &RemoteProducedOutput,
    path_info: &PathInfo,
) -> Result<RemoteOutputTransferArtifact, String> {
    let payload = serialize_remote_pathinfo_payload(path_info)?;
    let size_bytes = remote_payload_size_bytes(payload.len())?;
    if size_bytes > MAX_REMOTE_TRANSFER_TOTAL_BYTES {
        return Err("remote-output-transfer-artifact-too-large".to_string());
    }
    Ok(RemoteOutputTransferArtifact {
        request_id: request_id.to_string(),
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        artifact_kind: RemoteOutputTransferArtifactKind::PathInfoJson,
        digest_blake3: blake3::hash(&payload).to_hex().to_string(),
        size_bytes,
        payload,
    })
}

fn serialize_remote_pathinfo_payload(path_info: &PathInfo) -> Result<Vec<u8>, String> {
    serde_json::to_vec(path_info).map_err(|err| format!("remote-output-pathinfo-json-serialize-failed: {err}"))
}

fn remote_payload_size_bytes(payload_len: usize) -> Result<u64, String> {
    u64::try_from(payload_len).map_err(|_| "remote-output-transfer-payload-size-overflow".to_string())
}

pub fn validate_remote_output_transfer_artifacts(
    request_id: &str,
    outputs: &[RemoteProducedOutput],
    artifacts: &[RemoteOutputTransferArtifact],
) -> Result<(), String> {
    let expected = expected_remote_output_transfer_artifacts(outputs)?;
    let artifact_count = u64::try_from(artifacts.len()).map_err(|_| {
        output_transfer_artifact_blocker(
            crunch_remote_core::output::OutputTransferArtifactBlocker::ArtifactCountExceeded,
        )
    })?;
    let artifact_count_max = u64::try_from(MAX_REMOTE_TRANSFER_ARTIFACTS).map_err(|_| {
        output_transfer_artifact_blocker(
            crunch_remote_core::output::OutputTransferArtifactBlocker::ArtifactCountExceeded,
        )
    })?;
    let mut sequence = crunch_remote_core::output::OutputTransferArtifactSequence::new(
        request_id,
        crunch_remote_core::output::ArtifactTransferLimits {
            artifact_count,
            artifact_count_max,
            total_bytes_max: MAX_REMOTE_TRANSFER_TOTAL_BYTES,
        },
    )
    .map_err(output_transfer_artifact_blocker)?;
    for artifact in artifacts {
        let key = (artifact.output_name.as_str(), artifact.artifact_kind);
        let expected_artifact =
            expected.get(&key).map(|expected| crunch_remote_core::output::ExpectedOutputTransferArtifactFacts {
                output_name: &expected.output_name,
                logical_path: &expected.logical_path,
                kind: core_output_transfer_artifact_kind(expected.artifact_kind),
                digest_blake3: &expected.digest_blake3,
                size_bytes: expected.size_bytes,
            });
        sequence
            .observe(
                crunch_remote_core::output::OutputTransferArtifactFacts {
                    request_id: &artifact.request_id,
                    output_name: &artifact.output_name,
                    logical_path: &artifact.logical_path,
                    kind: core_output_transfer_artifact_kind(artifact.artifact_kind),
                    digest_blake3: &artifact.digest_blake3,
                    size_bytes: artifact.size_bytes,
                    payload: &artifact.payload,
                },
                expected_artifact,
            )
            .map_err(output_transfer_artifact_blocker)?;
    }
    let expected_count = u64::try_from(expected.len()).map_err(|_| {
        output_transfer_artifact_blocker(
            crunch_remote_core::output::OutputTransferArtifactBlocker::ArtifactCountExceeded,
        )
    })?;
    sequence.finish(expected_count).map_err(output_transfer_artifact_blocker)
}

fn core_output_transfer_artifact_kind(
    kind: RemoteOutputTransferArtifactKind,
) -> crunch_remote_core::output::OutputTransferArtifactKind {
    match kind {
        RemoteOutputTransferArtifactKind::PathInfoJson => {
            crunch_remote_core::output::OutputTransferArtifactKind::PathInfoJson
        }
        RemoteOutputTransferArtifactKind::Nar => crunch_remote_core::output::OutputTransferArtifactKind::Nar,
    }
}

fn output_transfer_artifact_blocker(reason: crunch_remote_core::output::OutputTransferArtifactBlocker) -> String {
    if reason == crunch_remote_core::output::OutputTransferArtifactBlocker::ArtifactCountExceeded {
        format!("remote-output-transfer-artifact-count-exceeds-{MAX_REMOTE_TRANSFER_ARTIFACTS}")
    } else {
        reason.as_str().to_string()
    }
}

fn expected_remote_output_transfer_artifacts(
    outputs: &[RemoteProducedOutput],
) -> Result<BTreeMap<(&str, RemoteOutputTransferArtifactKind), ExpectedRemoteOutputTransferArtifact>, String> {
    let mut expected = BTreeMap::new();
    for output in outputs {
        if let Some(path_info) = &output.path_info {
            insert_expected_transfer_artifact(
                &mut expected,
                output,
                expected_pathinfo_transfer_artifact(output, path_info)?,
            )?;
        }
        if output.nar_payload_digest_blake3.is_some() || output.nar_payload_size_bytes.is_some() {
            insert_expected_transfer_artifact(&mut expected, output, expected_nar_transfer_artifact(output)?)?;
        }
    }
    Ok(expected)
}

fn insert_expected_transfer_artifact<'a>(
    expected: &mut BTreeMap<(&'a str, RemoteOutputTransferArtifactKind), ExpectedRemoteOutputTransferArtifact>,
    output: &'a RemoteProducedOutput,
    artifact: ExpectedRemoteOutputTransferArtifact,
) -> Result<(), String> {
    let key = (output.name.as_str(), artifact.artifact_kind);
    if expected.insert(key, artifact).is_some() {
        return Err("remote-output-transfer-expected-artifact-duplicate".to_string());
    }
    Ok(())
}

fn expected_pathinfo_transfer_artifact(
    output: &RemoteProducedOutput,
    path_info: &PathInfo,
) -> Result<ExpectedRemoteOutputTransferArtifact, String> {
    let payload = serialize_remote_pathinfo_payload(path_info)?;
    let size_bytes = remote_payload_size_bytes(payload.len())?;
    Ok(ExpectedRemoteOutputTransferArtifact {
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        artifact_kind: RemoteOutputTransferArtifactKind::PathInfoJson,
        digest_blake3: blake3::hash(&payload).to_hex().to_string(),
        size_bytes,
    })
}

fn expected_nar_transfer_artifact(
    output: &RemoteProducedOutput,
) -> Result<ExpectedRemoteOutputTransferArtifact, String> {
    let digest_blake3 = output
        .nar_payload_digest_blake3
        .clone()
        .ok_or_else(|| "remote-output-transfer-nar-digest-missing".to_string())?;
    let size_bytes =
        output.nar_payload_size_bytes.ok_or_else(|| "remote-output-transfer-nar-size-missing".to_string())?;
    if output.path_info.is_none() {
        return Err("remote-output-transfer-nar-pathinfo-missing".to_string());
    }
    Ok(ExpectedRemoteOutputTransferArtifact {
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        artifact_kind: RemoteOutputTransferArtifactKind::Nar,
        digest_blake3,
        size_bytes,
    })
}

fn remote_produced_outputs_content_digest(outputs: &[RemoteProducedOutput]) -> String {
    let mut receipt = crunch_remote_core::receipt::OrderedOutputReceipt::new();
    for output in outputs {
        receipt.append(remote_produced_output_receipt_fields(output));
    }
    blake3::Hash::from_bytes(receipt.finish()).to_hex().to_string()
}

/// Revalidate retained result metadata against its canonical ordered output
/// receipt and FULL trusted public keys. This grants no content availability:
/// callers must separately check current signed action/content admission.
pub fn validate_retained_remote_produced_outputs(
    outputs: &[RemoteProducedOutput],
    expected_output_digest: &str,
    store_prefix: &str,
    trusted_output_keys: &[String],
) -> Result<(), String> {
    if outputs.is_empty()
        || outputs.len() > MAX_REMOTE_EXPECTED_OUTPUTS
        || !is_blake3_hex_digest(expected_output_digest)
        || remote_produced_outputs_content_digest(outputs) != expected_output_digest
    {
        return Err("remote-retained-output-receipt-mismatch".into());
    }
    if trusted_output_keys.is_empty() || trusted_output_keys.len() > MAX_REMOTE_CAPABILITIES {
        return Err("remote-retained-output-trust-invalid".into());
    }
    let keys = trusted_output_keys
        .iter()
        .map(|encoded| {
            nix_compat::narinfo::VerifyingKey::parse(encoded)
                .map_err(|_| "remote-retained-output-trust-invalid".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (index, output) in outputs.iter().enumerate() {
        if output.name.is_empty()
            || outputs[..index]
                .iter()
                .any(|other| other.name == output.name || other.logical_path == output.logical_path)
        {
            return Err("remote-retained-output-identity-invalid".into());
        }
        let path = parse_remote_output_store_path(&output.logical_path, store_prefix)?;
        let info = output.path_info.as_ref().ok_or("remote-retained-output-pathinfo-missing")?;
        validate_remote_output_pathinfo(output, info, &path, store_prefix)?;
        if output.content_digest_blake3 != remote_pathinfo_node_digest_blake3(info)?
            || output.size_bytes != info.nar_size
        {
            return Err("remote-retained-output-content-binding-mismatch".into());
        }
        if !keys
            .iter()
            .zip(trusted_output_keys)
            .filter(|(_, encoded)| encoded.as_str() == output.path_info_signing_key_id)
            .any(|(key, _)| {
                crunch_build::verify_pathinfo_signatures_with_store_dir(info, std::slice::from_ref(key), store_prefix)
                    .is_trusted()
            })
        {
            return Err("remote-retained-output-signature-untrusted".into());
        }
    }
    Ok(())
}

fn remote_produced_output_receipt_fields(
    output: &RemoteProducedOutput,
) -> crunch_remote_core::receipt::OutputReceiptFields<'_> {
    crunch_remote_core::receipt::OutputReceiptFields {
        name: &output.name,
        logical_path: &output.logical_path,
        content_digest_blake3: &output.content_digest_blake3,
        artifact_attestation_digest_blake3: &output.artifact_attestation_digest_blake3,
        size_bytes: output.size_bytes,
        nar_payload_digest_blake3: output.nar_payload_digest_blake3.as_deref(),
        nar_payload_size_bytes: output.nar_payload_size_bytes,
    }
}

fn remote_produced_output_facts(output: &RemoteProducedOutput) -> crunch_remote_core::output::ProducedOutputFacts<'_> {
    crunch_remote_core::output::ProducedOutputFacts {
        receipt: remote_produced_output_receipt_fields(output),
        path_info_signing_key_id: &output.path_info_signing_key_id,
        pathinfo_present: output.path_info.is_some(),
    }
}

fn validate_remote_execution_outcome(
    outcome: &RemoteExecutionOutcome,
    request: &ConcreteBuildRequest,
    plan: &RemoteExecutablePlan,
) -> Result<(), String> {
    crunch_remote_core::output::validate_execution_outcome_scope(
        crunch_remote_core::output::ExecutionOutcomeScopeFacts {
            expected_request_id: &request.request_id,
            actual_request_id: &outcome.request_id,
            expected_plan_digest_blake3: &plan.plan_digest_blake3,
            actual_plan_digest_blake3: &outcome.plan_digest_blake3,
            reported_output_digest_blake3: &outcome.output_digest_blake3,
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let observed_digest_blake3 = remote_execution_outputs_digest(&outcome.outputs)?;
    crunch_remote_core::output::validate_execution_output_digest(
        crunch_remote_core::output::ExecutionOutputDigestFacts {
            reported: &outcome.output_digest_blake3,
            observed: &observed_digest_blake3,
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let observed_size_bytes = sum_remote_execution_output_sizes(&outcome.outputs)?;
    crunch_remote_core::output::validate_execution_output_size(crunch_remote_core::output::ExecutionOutputSizeFacts {
        reported: outcome.output_size_bytes,
        observed: observed_size_bytes,
    })
    .map_err(|reason| reason.as_str().to_string())?;
    crunch_remote_core::output::validate_execution_output_facts(
        request.expected_outputs.iter().map(|expected| crunch_remote_core::receipt::ExpectedOutputFacts {
            name: &expected.name,
            logical_path: expected.logical_path.as_deref(),
        }),
        outcome.outputs.iter().map(|output| {
            (
                crunch_remote_core::output::ExecutionOutputFacts {
                    name: &output.name,
                    logical_path: &output.logical_path,
                    content_digest_blake3: &output.content_digest_blake3,
                    artifact_attestation_digest_blake3: &output.artifact_attestation_digest_blake3,
                    nar_payload_present: output.nar_payload.is_some(),
                    pathinfo_present: output.path_info.is_some(),
                },
                output,
            )
        }),
        &request.store_prefix,
        |output| remote_nar_payload_summary(output).map(|_| ()),
    )
    .map_err(|reason| match reason {
        crunch_remote_core::output::ExecutionOutputValidationError::Decision(reason) => reason.as_str().to_string(),
        crunch_remote_core::output::ExecutionOutputValidationError::Inspect(reason) => reason,
    })
}

fn validate_remote_execution_output_pathinfos(
    outputs: &[RemoteExecutionOutput],
    signing_key_id: &str,
    store_prefix: impl AsRef<str>,
) -> Result<(), String> {
    let store_prefix = store_prefix.as_ref();
    if signing_key_id.is_empty() {
        return Err("remote-execution-builder-signing-key-empty".to_string());
    }
    if !store_prefix.starts_with('/') {
        return Err("remote-execution-store-prefix-not-absolute".to_string());
    }

    for output in outputs {
        if let Some(path_info) = &output.path_info {
            validate_remote_execution_output_pathinfo(output, path_info, signing_key_id, store_prefix)?;
        }
    }
    Ok(())
}

fn validate_remote_execution_output_pathinfo(
    output: &RemoteExecutionOutput,
    path_info: &PathInfo,
    signing_key_id: &str,
    store_prefix: impl AsRef<str>,
) -> Result<(), String> {
    let store_prefix = store_prefix.as_ref();
    let store_path = parse_remote_output_store_path(&output.logical_path, store_prefix)?;
    validate_remote_pathinfo_binding(RemotePathInfoBindingInput {
        output_name: &output.name,
        artifact_attestation_digest_blake3: &output.artifact_attestation_digest_blake3,
        path_info,
        store_path: &store_path,
        store_prefix,
        signing_key_id,
        error_labels: RemotePathInfoErrorLabels {
            store_path_mismatch: "remote-execution-output-pathinfo-store-path-mismatch",
            unsigned: "remote-execution-output-pathinfo-unsigned",
            signing_key_mismatch: "remote-execution-output-pathinfo-signing-key-mismatch",
            artifact_digest_failed: "remote-execution-output-artifact-attestation-digest-failed",
            artifact_digest_mismatch: "remote-execution-output-artifact-attestation-digest-mismatch",
        },
    })
}

pub fn redeem_after_queue(ticket: &mut RemoteTicket, request_validated: bool) -> Result<(), String> {
    if !request_validated {
        return Ok(());
    }
    ticket.uses_remaining = crate::remote_credentials::redeem_ticket_use(ticket.uses_remaining)?;
    debug_assert!(ticket.uses_remaining < crate::remote_credentials::TICKET_USES_MAX);
    debug_assert!(ticket.uses_remaining <= crate::remote_credentials::TICKET_USES_MAX);
    Ok(())
}

pub fn derive_missing_inputs(declared_refs: &[String], present_refs: &[String]) -> Result<Vec<String>, String> {
    crunch_remote_core::admission::plan_missing_inputs(declared_refs, present_refs)
        .map_err(crunch_remote_core::admission::InputAdmissionError::diagnostic)
}

pub fn decide_output_trust(
    signing_key_id: &str,
    trusted_key_ids: &[String],
    store_prefix_matches: bool,
) -> OutputTrustDecision {
    match crunch_remote_core::output::match_output_key(
        signing_key_id,
        trusted_key_ids.iter().map(String::as_str),
        store_prefix_matches,
    ) {
        Ok(matched) => OutputTrustDecision::Accept {
            key_id: signing_key_id.to_string(),
            trust_basis: RemoteOutputTrustBasis {
                key_id: signing_key_id.to_string(),
                key_material_digest_blake3: matched
                    .key_material_digest_blake3
                    .map(|digest| blake3::Hash::from_bytes(digest).to_hex().to_string()),
            },
        },
        Err(reason) => OutputTrustDecision::Reject(reason.as_str().to_string()),
    }
}

pub fn validate_worker_registration(registration: &RemoteWorkerRegistration) -> Result<(), String> {
    let _endpoint_id = crate::remote_nominal::RemoteEndpointId::new(&registration.endpoint_id)
        .map_err(|error| format!("remote-worker-endpoint-{}", error.as_str()))?;
    crunch_remote_core::admission::validate_worker_registration_header(
        registration.protocol_version == REMOTE_PROTOCOL_VERSION,
        registration.worker_generation,
        crunch_remote_core::admission::WorkerConcurrency {
            concurrency: registration.concurrency,
            max_concurrency: MAX_REMOTE_WORKER_CONCURRENCY,
        },
    )
    .map_err(crunch_remote_core::admission::WorkerRegistrationError::diagnostic)?;
    validate_non_empty_bounded_unique_strings("remote-worker-system", &registration.systems, MAX_REMOTE_CAPABILITIES)?;
    validate_bounded_unique_strings("remote-worker-feature", &registration.feature_labels, MAX_REMOTE_CAPABILITIES)?;
    validate_non_empty_bounded_unique_strings(
        "remote-worker-sandbox",
        &registration.sandbox_modes,
        MAX_REMOTE_CAPABILITIES,
    )?;
    validate_non_empty_bounded_unique_strings(
        "remote-worker-network",
        &registration.network_modes,
        MAX_REMOTE_CAPABILITIES,
    )?;
    validate_non_empty_bounded_unique_strings(
        "remote-worker-store-prefix",
        &registration.logical_store_prefixes,
        MAX_REMOTE_CAPABILITIES,
    )?;
    validate_non_empty_bounded_unique_strings(
        "remote-worker-signing-key",
        &registration.output_signing_key_ids,
        MAX_REMOTE_CAPABILITIES,
    )?;
    if let Some(inventory) = &registration.resource_inventory {
        canonical_remote_worker_resource_inventory(inventory).map_err(|reason| reason.as_str().to_string())?;
    }
    let max_count = u64::try_from(MAX_REMOTE_STATUS_ITEMS)
        .map_err(|_| format!("remote-worker-resume-summary-count-exceeds-{MAX_REMOTE_STATUS_ITEMS}"))?;
    let count = u64::try_from(registration.resumable_jobs.len()).map_err(|_| {
        crunch_remote_core::admission::WorkerRegistrationError::ResumeSummaryCountExceeded(max_count).diagnostic()
    })?;
    crunch_remote_core::admission::validate_worker_resume_count(crunch_remote_core::admission::WorkerResumeCount {
        count,
        max_count,
    })
    .map_err(crunch_remote_core::admission::WorkerRegistrationError::diagnostic)?;
    for summary in &registration.resumable_jobs {
        validate_worker_resume_summary(summary)?;
    }
    debug_assert!(registration.concurrency <= MAX_REMOTE_WORKER_CONCURRENCY);
    debug_assert!(registration.resumable_jobs.len() <= MAX_REMOTE_STATUS_ITEMS);
    Ok(())
}

fn validate_worker_resume_summary(summary: &RemoteWorkerResumeSummary) -> Result<(), String> {
    crunch_remote_core::admission::validate_worker_resume_summary(crunch_remote_core::admission::WorkerResumeFacts {
        job_id: summary.job_id.as_str(),
        attempt_id: summary.attempt_id.as_str(),
        legacy_missing_attempt_id: LEGACY_MISSING_ATTEMPT_ID,
        normalized_build_key: &summary.normalized_build_key,
        fence_generation: summary.fence_generation.get(),
    })
    .map_err(crunch_remote_core::admission::WorkerRegistrationError::diagnostic)
}

fn validate_bounded_unique_strings(label: &str, values: &[String], max_len: usize) -> Result<(), String> {
    let max_count = u64::try_from(max_len).map_err(|_| format!("{label}-count-exceeds-{max_len}"))?;
    crunch_remote_core::admission::validate_bounded_unique_strings(values.iter().map(String::as_str), max_count, false)
        .map_err(|reason| reason.diagnostic(label))
}

fn validate_non_empty_bounded_unique_strings(label: &str, values: &[String], max_len: usize) -> Result<(), String> {
    let max_count = u64::try_from(max_len).map_err(|_| format!("{label}-count-exceeds-{max_len}"))?;
    crunch_remote_core::admission::validate_bounded_unique_strings(values.iter().map(String::as_str), max_count, true)
        .map_err(|reason| reason.diagnostic(label))
}

pub fn validate_coordinator_build_request(
    request: &RemoteCoordinatorBuildRequest,
) -> Result<RemoteExecutablePlan, String> {
    let required_features_max = u64::try_from(MAX_REMOTE_CAPABILITIES)
        .map_err(|_| format!("remote-coordinator-required-feature-count-exceeds-{MAX_REMOTE_CAPABILITIES}"))?;
    let live_output_claims_max = u64::try_from(MAX_REMOTE_EXPECTED_OUTPUTS)
        .map_err(|_| format!("remote-coordinator-live-output-claim-count-exceeds-{MAX_REMOTE_EXPECTED_OUTPUTS}"))?;
    crunch_remote_core::admission::validate_coordinator_declaration(
        crunch_remote_core::admission::CoordinatorDeclarationFacts {
            required_system: &request.required_system,
            required_sandbox_mode: &request.required_sandbox_mode,
            required_network_mode: &request.required_network_mode,
            trusted_output_key_count: request.trusted_output_keys.len(),
            required_features: request.required_features.iter().map(String::as_str),
            required_features_max,
            live_output_claims: request.live_output_claims.iter().map(String::as_str),
            live_output_claims_max,
        },
    )
    .map_err(crunch_remote_core::admission::CoordinatorRequestError::diagnostic)?;
    let canonical_scheduler_resources = request
        .resource_requirements
        .as_ref()
        .map(|requirements| {
            canonical_remote_resource_requirements(requirements).map_err(|reason| reason.as_str().to_string())
        })
        .transpose()?;
    crunch_remote_core::admission::validate_coordinator_runtime_limits(
        crunch_remote_core::admission::CoordinatorRuntimeLimits {
            locality_scope: request
                .locality_scope
                .as_ref()
                .map(|scope| (scope.manifest_digest_blake3.as_str(), scope.policy_digest_blake3.as_str())),
            uploaded_bytes: request.request.upload_bytes,
            max_uploaded_bytes: MAX_REMOTE_UPLOAD_BYTES,
            build_time_limit_secs: request.request.build_time_limit_secs,
            max_build_time_limit_secs: MAX_REMOTE_BUILD_TIME_SECS,
        },
    )
    .map_err(crunch_remote_core::admission::CoordinatorRequestError::diagnostic)?;
    let plan = plan_remote_executable_request(&request.request)?;
    // Admission reserves the outer declaration; execution receives the nested
    // declaration. Neither may weaken or change the other's resource promise.
    if request.resource_requirements != request.request.resource_requirements {
        let canonical_executable_resources = request
            .request
            .resource_requirements
            .as_ref()
            .map(|requirements| {
                canonical_remote_resource_requirements(requirements).map_err(|reason| reason.as_str().to_string())
            })
            .transpose()?;
        if canonical_scheduler_resources != canonical_executable_resources {
            return Err("remote-coordinator-resource-requirements-mismatch".to_string());
        }
    }
    debug_assert_eq!(plan.request_id, request.request.request_id);
    debug_assert!(request.request.build_time_limit_secs <= MAX_REMOTE_BUILD_TIME_SECS);
    Ok(plan)
}

pub fn normalized_remote_build_key(request: &RemoteCoordinatorBuildRequest) -> Result<String, String> {
    let plan = validate_coordinator_build_request(request)?;
    let source = match &plan.source {
        RemoteExecutablePlanSource::Action {
            action_id,
            schema,
            spec_digest_blake3,
        } => crunch_remote_core::identity::BuildKeySource::Action {
            action_id,
            schema,
            spec_digest_blake3,
        },
        RemoteExecutablePlanSource::Derivation {
            declared_drv_path,
            computed_drv_path,
            drv_name,
            drv_digest_blake3,
        } => crunch_remote_core::identity::BuildKeySource::Derivation {
            declared_drv_path,
            computed_drv_path,
            drv_name,
            drv_digest_blake3,
        },
    };
    let canonical_resources = request
        .resource_requirements
        .as_ref()
        .map(|requirements| {
            canonical_remote_resource_requirements(requirements).map_err(|reason| reason.as_str().to_string())
        })
        .transpose()?;
    let normalized_key_blake3 = crunch_remote_core::identity::normalized_remote_build_key(
        crunch_remote_core::identity::NormalizedBuildKeyFacts {
            store_prefix: &request.request.store_prefix,
            source,
            system: &plan.system,
            command_args: plan.command_args.iter().map(String::as_str),
            command_env: plan.command_env.iter().map(|(name, value)| (name.as_str(), value.as_str())),
            input_refs: request.request.input_refs.iter().map(String::as_str),
            source_input_refs: request.request.source_input_refs.iter().map(String::as_str),
            expected_outputs: request.request.expected_outputs.iter().map(|output| {
                crunch_remote_core::identity::ExpectedOutputKeyFacts {
                    name: &output.name,
                    logical_path: output.logical_path.as_deref(),
                }
            }),
            failure_replay: request
                .request
                .failure_replay
                .as_ref()
                .map(|replay| (replay.source_bundle_blake3.as_str(), replay.execution_blake3.as_str())),
            required_system: &request.required_system,
            required_features: request.required_features.iter().map(String::as_str),
            required_sandbox_mode: &request.required_sandbox_mode,
            required_network_mode: &request.required_network_mode,
            semantic_accelerator_classes: canonical_resources
                .iter()
                .flat_map(|resource| resource.semantic_accelerator_classes.iter().map(String::as_str)),
        },
    );
    debug_assert!(is_blake3_hex_digest(&normalized_key_blake3));
    debug_assert_eq!(normalized_key_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
    Ok(normalized_key_blake3)
}

pub fn apply_worker_registration(
    state: &mut RemoteCoordinatorState,
    registration: RemoteWorkerRegistration,
) -> Result<Vec<RemoteJobId>, String> {
    let (candidate, adopted, endpoint_id, worker_generation) = worker_registration_candidate(state, registration)?;
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    debug_assert!(state.workers.contains_key(&endpoint_id));
    debug_assert!(state.verified_locality_observations.values().all(|summary| {
        summary.worker_endpoint_id != endpoint_id || summary.worker_generation == worker_generation
    }));
    Ok(adopted)
}

/// The same validated registration projection serves admission and readonly plans.
fn worker_registration_candidate(
    state: &RemoteCoordinatorState,
    registration: RemoteWorkerRegistration,
) -> Result<(RemoteCoordinatorState, Vec<RemoteJobId>, String, u64), String> {
    validate_worker_registration(&registration)?;
    let adopted = validate_worker_resume_summaries(state, &registration)?;
    let mut candidate = state.clone();
    let endpoint_id = registration.endpoint_id.clone();
    let worker_generation = registration.worker_generation;
    if let Some(policy) = registration.workspace_policy.as_ref() {
        crate::remote_farm_config::validate_remote_workspace_policy(policy)?;
        candidate.workspace_registrations.insert(endpoint_id.clone(), policy.clone());
    } else {
        candidate.workspace_registrations.remove(&endpoint_id);
    }
    candidate.workers.insert(endpoint_id.clone(), registration);
    candidate.verified_locality_observations.retain(|_, summary| {
        summary.worker_endpoint_id != endpoint_id || summary.worker_generation == worker_generation
    });
    validate_coordinator_resource_state(&candidate)?;
    debug_assert!(candidate.workers.contains_key(&endpoint_id));
    debug_assert!(candidate.verified_locality_observations.values().all(|summary| {
        summary.worker_endpoint_id != endpoint_id || summary.worker_generation == worker_generation
    }));
    Ok((candidate, adopted, endpoint_id, worker_generation))
}

// r[impl external_batch_dispatchers.diagnostics]
pub fn external_batch_plan_report(operation: &ExternalBatchOperation) -> ExternalBatchPlanReport {
    ExternalBatchPlanReport {
        schema: EXTERNAL_BATCH_PLAN_REPORT_SCHEMA,
        dispatch_id_blake3: operation.dispatch_id_blake3.clone(),
        dispatcher_profile_ref_blake3: operation.dispatcher_profile_ref_blake3.clone(),
        provider_class: bounded_untrusted_text(&operation.provider_class),
        worker_bootstrap_ref_blake3: operation.worker_bootstrap_ref_blake3.clone(),
        semantic_capability_class: operation.semantic_capability_class.clone(),
        resources: operation.resources.clone(),
        startup_timeout_secs: operation.limits.startup_timeout_secs,
        terminal_timeout_secs: operation.limits.terminal_timeout_secs,
        non_claims: vec![EXTERNAL_BATCH_NON_CLAIM.to_string()],
    }
}

struct ExternalBatchSubmitInput<'a> {
    request: &'a RemoteCoordinatorBuildRequest,
    profile: &'a crate::remote_farm_config::RemoteBatchDispatcherProfile,
    expected_worker_endpoint_id: &'a str,
    allocation_attempt: u32,
    dispatcher: &'a dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
}

pub type ExternalBatchAllocationSubmitFn = fn(
    &mut RemoteCoordinatorState,
    &RemoteCoordinatorBuildRequest,
    &crate::remote_farm_config::RemoteBatchDispatcherProfile,
    &str,
    u32,
    &dyn ExternalBatchDispatcher,
    u64,
) -> Result<ExternalBatchOperationResponse, String>;

pub const SUBMIT_EXTERNAL_BATCH_ALLOCATION: ExternalBatchAllocationSubmitFn =
    |state, request, profile, expected_worker_endpoint_id, allocation_attempt, dispatcher, observed_unix_s| {
        submit_external_batch_allocation_core(state, ExternalBatchSubmitInput {
            request,
            profile,
            expected_worker_endpoint_id,
            allocation_attempt,
            dispatcher,
            observed_unix_s,
        })
    };
pub use SUBMIT_EXTERNAL_BATCH_ALLOCATION as submit_external_batch_allocation;

fn submit_external_batch_allocation_core(
    state: &mut RemoteCoordinatorState,
    input: ExternalBatchSubmitInput<'_>,
) -> Result<ExternalBatchOperationResponse, String> {
    let operation = plan_external_batch_allocation(
        input.request,
        input.profile,
        input.expected_worker_endpoint_id,
        input.allocation_attempt,
    )?;
    if let Some(existing) = state.external_batch_attempts.get(&operation.dispatch_id_blake3) {
        if existing.submit_operation != operation {
            return Err("external-batch-idempotency-conflict".to_string());
        }
        if existing.in_flight_operation.is_some() {
            return Err("external-batch-submit-outcome-unknown-reconcile-required".to_string());
        }
        return existing
            .last_response
            .as_ref()
            .filter(|response| response.state != ExternalBatchJobState::Unknown)
            .cloned()
            .ok_or_else(|| "external-batch-submit-outcome-unknown-reconcile-required".to_string());
    }
    if state.external_batch_attempts.len() >= MAX_REMOTE_STATUS_ITEMS {
        return Err("external-batch-state-attempt-limit-exceeded".to_string());
    }
    let record = ExternalBatchCoordinatorRecord {
        submit_operation: operation.clone(),
        last_operation: operation.clone(),
        last_response: None,
        in_flight_operation: Some(operation.clone()),
        reconcile_attempts: 0,
        worker_registered: false,
        coordinator_job_id: None,
        resource_lease_id_blake3: None,
        output_admission_digest_blake3: None,
    };
    let mut reserved = state.clone();
    reserved.external_batch_attempts.insert(operation.dispatch_id_blake3.clone(), record);
    persist_coordinator_candidate(&reserved)?;
    *state = reserved;
    let response = input.dispatcher.submit(&operation, input.observed_unix_s)?;
    crunch_build::distributed::validate_external_batch_response(&operation, &response)?;
    let mut observed = state.clone();
    let record = observed
        .external_batch_attempts
        .get_mut(&operation.dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    record.last_response = Some(response.clone());
    record.in_flight_operation = None;
    persist_coordinator_candidate(&observed)?;
    *state = observed;
    assert!(state.external_batch_attempts.contains_key(&response.dispatch_id_blake3));
    assert!(!state.external_batch_attempts[&response.dispatch_id_blake3].worker_registered);
    Ok(response)
}

fn plan_external_batch_allocation(
    request: &RemoteCoordinatorBuildRequest,
    profile: &crate::remote_farm_config::RemoteBatchDispatcherProfile,
    expected_worker_endpoint_id: &str,
    allocation_attempt: u32,
) -> Result<ExternalBatchOperation, String> {
    if allocation_attempt == 0 || allocation_attempt > profile.max_reconcile_attempts {
        return Err("external-batch-allocation-attempt-invalid".to_string());
    }
    let normalized_build_key = normalized_remote_build_key(request)?;
    let identity = crunch_remote_core::identity::external_batch_allocation_identity(
        crunch_remote_core::identity::ExternalBatchAllocationFacts {
            normalized_build_key: &normalized_build_key,
            adapter_instance_id: &profile.instance_id,
            dispatcher_generation: profile.generation,
            allocation_attempt,
        },
    );
    let job_id =
        RemoteJobId::new(format!("external-batch-{identity}")).map_err(|reason| reason.as_str().to_string())?;
    let attempt_id = RemoteAttemptId::new(format!("external-batch-attempt-{allocation_attempt}-{identity}"))
        .map_err(|reason| reason.as_str().to_string())?;
    let fence_generation =
        RemoteFenceGeneration::new(u64::from(allocation_attempt)).map_err(|reason| reason.as_str().to_string())?;
    let resource_requirements = request
        .resource_requirements
        .clone()
        .ok_or_else(|| "external-batch-resource-requirements-missing".to_string())?;
    let operation = plan_external_batch_operation(ExternalBatchOperationInput {
        kind: ExternalBatchOperationKind::Submit,
        adapter_instance_id: profile.instance_id.clone(),
        dispatcher_profile_ref_blake3: crate::remote_farm_config::remote_batch_dispatcher_profile_ref(profile)?,
        provider_class: profile.provider_class.clone(),
        worker_bootstrap_ref_blake3: crate::remote_farm_config::remote_batch_worker_bootstrap_ref(profile)?,
        semantic_capability_class: external_batch_semantic_capability_class(request),
        dispatcher_generation: profile.generation,
        normalized_build_key,
        job_id,
        attempt_id,
        fence_generation,
        expected_worker_endpoint_id: expected_worker_endpoint_id.to_string(),
        resource_requirements,
        limits: ExternalBatchLimits {
            startup_timeout_secs: profile.startup_timeout_secs,
            terminal_timeout_secs: profile.terminal_timeout_secs,
            max_reconcile_attempts: profile.max_reconcile_attempts,
        },
        external_job_id: None,
    })?;
    debug_assert_eq!(operation.expected_worker_endpoint_id, expected_worker_endpoint_id);
    debug_assert_eq!(operation.fence_generation.get(), u64::from(allocation_attempt));
    Ok(operation)
}

fn external_batch_semantic_capability_class(request: &RemoteCoordinatorBuildRequest) -> String {
    let digest = crunch_remote_core::identity::external_batch_semantic_capability_class(
        crunch_remote_core::identity::ExternalBatchSemanticCapabilityFacts {
            required_system: &request.required_system,
            required_features: request.required_features.iter().map(String::as_str),
            required_sandbox_mode: &request.required_sandbox_mode,
            required_network_mode: &request.required_network_mode,
        },
    );
    debug_assert!(is_blake3_hex_digest(&digest));
    debug_assert!(!request.required_system.is_empty());
    digest
}

pub fn observe_external_batch_allocation(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    dispatcher: &dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
) -> Result<ExternalBatchOperationResponse, String> {
    run_external_batch_followup(
        state,
        dispatch_id_blake3,
        ExternalBatchOperationKind::Observe,
        dispatcher,
        observed_unix_s,
    )
}

pub fn cancel_external_batch_allocation(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    dispatcher: &dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
) -> Result<ExternalBatchOperationResponse, String> {
    run_external_batch_followup(
        state,
        dispatch_id_blake3,
        ExternalBatchOperationKind::Cancel,
        dispatcher,
        observed_unix_s,
    )
}

pub fn reconcile_external_batch_allocation(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    dispatcher: &dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
    overall_deadline_exceeded: bool,
) -> Result<ExternalBatchReconcileDecision, String> {
    let response = run_external_batch_followup(
        state,
        dispatch_id_blake3,
        ExternalBatchOperationKind::Reconcile,
        dispatcher,
        observed_unix_s,
    )?;
    let record = state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    let decision = crunch_build::distributed::decide_external_batch_reconciliation(
        &record.last_operation,
        &response,
        ExternalBatchReconcileFacts {
            worker_registered: record.worker_registered,
            reconcile_attempt: record.reconcile_attempts,
            overall_deadline_exceeded,
        },
    )?;
    assert_eq!(record.last_response.as_ref(), Some(&response));
    assert!(record.reconcile_attempts > 0);
    Ok(decision)
}

fn run_external_batch_followup(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    kind: ExternalBatchOperationKind,
    dispatcher: &dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
) -> Result<ExternalBatchOperationResponse, String> {
    if kind == ExternalBatchOperationKind::Submit {
        return Err("external-batch-followup-kind-submit".to_string());
    }
    let record = state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .cloned()
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    if record.in_flight_operation.is_some() && kind != ExternalBatchOperationKind::Reconcile {
        return Err("external-batch-operation-outcome-unknown-reconcile-required".to_string());
    }
    let external_job_id = record.last_response.as_ref().and_then(|response| response.external_job_id.clone());
    let operation = plan_external_batch_followup(&record.submit_operation, kind, external_job_id)?;
    let mut reserved = state.clone();
    let reserved_record = reserved
        .external_batch_attempts
        .get_mut(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    if kind == ExternalBatchOperationKind::Reconcile {
        reserved_record.reconcile_attempts = reserved_record
            .reconcile_attempts
            .checked_add(1)
            .ok_or_else(|| "external-batch-reconcile-attempt-overflow".to_string())?;
        if reserved_record.reconcile_attempts > reserved_record.submit_operation.limits.max_reconcile_attempts {
            return Err("external-batch-reconcile-attempt-limit-exceeded".to_string());
        }
    }
    reserved_record.in_flight_operation = Some(operation.clone());
    persist_coordinator_candidate(&reserved)?;
    *state = reserved;
    let response = match kind {
        ExternalBatchOperationKind::Submit => unreachable!("submit rejected before reservation"),
        ExternalBatchOperationKind::Observe => dispatcher.observe(&operation, observed_unix_s)?,
        ExternalBatchOperationKind::Cancel => dispatcher.cancel(&operation, observed_unix_s)?,
        ExternalBatchOperationKind::Reconcile => dispatcher.reconcile(&operation, observed_unix_s)?,
    };
    crunch_build::distributed::validate_external_batch_response(&operation, &response)?;
    if let Some(previous) = record.last_response.as_ref() {
        crunch_build::distributed::validate_external_batch_state_transition(previous.state, response.state)?;
    }
    let mut observed = state.clone();
    let observed_record = observed
        .external_batch_attempts
        .get_mut(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    observed_record.last_operation = operation;
    observed_record.last_response = Some(response.clone());
    observed_record.in_flight_operation = None;
    persist_coordinator_candidate(&observed)?;
    *state = observed;
    assert_eq!(state.external_batch_attempts[dispatch_id_blake3].last_response.as_ref(), Some(&response));
    assert_eq!(state.external_batch_attempts[dispatch_id_blake3].last_operation.operation, kind);
    Ok(response)
}

// r[impl external_batch_dispatchers.worker_handoff]
pub fn register_external_batch_worker(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    registration: RemoteWorkerRegistration,
) -> Result<Vec<RemoteJobId>, String> {
    let record = state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    if record.in_flight_operation.is_some() {
        return Err("external-batch-operation-outcome-unknown-reconcile-required".to_string());
    }
    let response = record.last_response.as_ref().ok_or_else(|| "external-batch-response-unobserved".to_string())?;
    if response.state == ExternalBatchJobState::Unknown {
        return Err("external-batch-operation-outcome-unknown-reconcile-required".to_string());
    }
    if response.state.is_terminal() {
        return Err("external-batch-terminal-allocation-worker-rejected".to_string());
    }
    if registration.endpoint_id != record.submit_operation.expected_worker_endpoint_id {
        return Err("external-batch-worker-endpoint-mismatch".to_string());
    }
    if registration.worker_generation != record.submit_operation.dispatcher_generation {
        return Err("external-batch-worker-generation-mismatch".to_string());
    }
    let mut candidate = state.clone();
    candidate
        .external_batch_attempts
        .get_mut(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?
        .worker_registered = true;
    let adopted = apply_worker_registration(&mut candidate, registration)?;
    *state = candidate;
    assert!(state.external_batch_attempts[dispatch_id_blake3].worker_registered);
    assert!(
        state.workers.contains_key(
            &state.external_batch_attempts[dispatch_id_blake3].submit_operation.expected_worker_endpoint_id
        )
    );
    Ok(adopted)
}

struct ExternalBatchTransferAuthorizationInput<'a> {
    dispatch_id_blake3: &'a str,
    worker_endpoint_id: &'a str,
}

pub const AUTHORIZE_EXTERNAL_BATCH_TRANSFER: fn(&RemoteCoordinatorState, &str, &str) -> Result<(), String> =
    |state, dispatch_id_blake3, worker_endpoint_id| {
        authorize_external_batch_transfer_core(state, ExternalBatchTransferAuthorizationInput {
            dispatch_id_blake3,
            worker_endpoint_id,
        })
    };
pub use AUTHORIZE_EXTERNAL_BATCH_TRANSFER as authorize_external_batch_transfer;

fn authorize_external_batch_transfer_core(
    state: &RemoteCoordinatorState,
    input: ExternalBatchTransferAuthorizationInput<'_>,
) -> Result<(), String> {
    let record = state
        .external_batch_attempts
        .get(input.dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    if !record.worker_registered {
        return Err("external-batch-worker-not-registered".to_string());
    }
    if input.worker_endpoint_id != record.submit_operation.expected_worker_endpoint_id {
        return Err("external-batch-worker-endpoint-mismatch".to_string());
    }
    let worker = state
        .workers
        .get(input.worker_endpoint_id)
        .ok_or_else(|| "external-batch-state-registered-worker-missing".to_string())?;
    if worker.worker_generation != record.submit_operation.dispatcher_generation {
        return Err("external-batch-worker-generation-mismatch".to_string());
    }
    debug_assert!(record.worker_registered);
    debug_assert_eq!(worker.endpoint_id, input.worker_endpoint_id);
    Ok(())
}

struct ExternalBatchTerminationInput<'a> {
    dispatch_id_blake3: &'a str,
    binding: &'a RemoteProductionAttemptBinding,
    cause: RemoteCoordinatorTerminationCause,
    dispatcher: &'a dyn ExternalBatchDispatcher,
    observed_unix_s: u64,
}

pub type ExternalBatchAssignedAttemptTerminationFn = fn(
    &mut RemoteCoordinatorState,
    &str,
    &RemoteProductionAttemptBinding,
    RemoteCoordinatorTerminationCause,
    &dyn ExternalBatchDispatcher,
    u64,
) -> Result<ExternalBatchOperationResponse, String>;

pub const TERMINATE_EXTERNAL_BATCH_ASSIGNED_ATTEMPT: ExternalBatchAssignedAttemptTerminationFn =
    |state, dispatch_id_blake3, binding, cause, dispatcher, observed_unix_s| {
        terminate_external_batch_assigned_attempt_core(state, ExternalBatchTerminationInput {
            dispatch_id_blake3,
            binding,
            cause,
            dispatcher,
            observed_unix_s,
        })
    };
pub use TERMINATE_EXTERNAL_BATCH_ASSIGNED_ATTEMPT as terminate_external_batch_assigned_attempt;

fn terminate_external_batch_assigned_attempt_core(
    state: &mut RemoteCoordinatorState,
    input: ExternalBatchTerminationInput<'_>,
) -> Result<ExternalBatchOperationResponse, String> {
    let response =
        cancel_external_batch_allocation(state, input.dispatch_id_blake3, input.dispatcher, input.observed_unix_s)?;
    terminate_coordinator_attempt(state, input.binding, input.cause)?;
    assert_eq!(response.state, ExternalBatchJobState::Cancelled);
    assert_eq!(state.jobs[&input.binding.job_id].phase, RemoteCoordinatorJobPhase::Lost);
    Ok(response)
}

pub fn admit_external_batch_coordinator_dispatch(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    request: &RemoteCoordinatorBuildRequest,
    retry_policy: RemoteAttemptRetryPolicy,
    time: RemoteAttemptTimeFacts,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    let operation = &state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?
        .submit_operation;
    authorize_external_batch_transfer(state, dispatch_id_blake3, &operation.expected_worker_endpoint_id)?;
    let request_resources = request
        .resource_requirements
        .as_ref()
        .ok_or_else(|| "external-batch-request-mismatch".to_string())?;
    if operation.normalized_build_key != normalized_remote_build_key(request)?
        || operation.resources != crunch_build::distributed::project_external_batch_resources(request_resources)?
        || operation.semantic_capability_class != external_batch_semantic_capability_class(request)
    {
        return Err("external-batch-request-mismatch".to_string());
    }
    let selected =
        select_coordinator_worker(state, request)?.ok_or_else(|| "external-batch-worker-not-eligible".to_string())?;
    if selected.worker_endpoint_id != operation.expected_worker_endpoint_id {
        return Err("external-batch-worker-not-selected".to_string());
    }
    let decision = admit_coordinator_dispatch(state, request, retry_policy, time)?;
    let coordinator_job_id = match &decision {
        RemoteCoordinatorDispatchDecision::Dispatch {
            worker_endpoint_id,
            job_id,
            ..
        } if worker_endpoint_id == &selected.worker_endpoint_id => job_id.clone(),
        RemoteCoordinatorDispatchDecision::AttachExisting { job_id, .. }
        | RemoteCoordinatorDispatchDecision::RedeliverResult { job_id, .. } => job_id.clone(),
        _ => return Err("external-batch-coordinator-assignment-mismatch".to_string()),
    };
    bind_external_batch_coordinator_job(state, dispatch_id_blake3, &coordinator_job_id)?;
    debug_assert_eq!(
        state.external_batch_attempts[dispatch_id_blake3].coordinator_job_id.as_ref(),
        Some(&coordinator_job_id)
    );
    debug_assert!(state.jobs.contains_key(&coordinator_job_id));
    Ok(decision)
}

fn bind_external_batch_coordinator_job(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    coordinator_job_id: &RemoteJobId,
) -> Result<(), String> {
    let job = state
        .jobs
        .get(coordinator_job_id)
        .cloned()
        .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let mut candidate = state.clone();
    let record = candidate
        .external_batch_attempts
        .get_mut(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    record.coordinator_job_id = Some(coordinator_job_id.clone());
    record.resource_lease_id_blake3 = job.resource_lease_id_blake3;
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    assert_eq!(
        state.external_batch_attempts[dispatch_id_blake3].coordinator_job_id.as_ref(),
        Some(coordinator_job_id)
    );
    assert_eq!(
        state.external_batch_attempts[dispatch_id_blake3].resource_lease_id_blake3,
        state.jobs[coordinator_job_id].resource_lease_id_blake3
    );
    Ok(())
}

pub fn external_batch_composition_evidence(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    binding: &RemoteProductionAttemptBinding,
    admission: &RemoteOutputAdmissionReport,
) -> Result<ExternalBatchCompositionEvidence, String> {
    let record = state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    let endpoint_id = &record.submit_operation.expected_worker_endpoint_id;
    authorize_external_batch_transfer(state, dispatch_id_blake3, endpoint_id)?;
    let job = state.jobs.get(&binding.job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    if job.normalized_build_key != record.submit_operation.normalized_build_key
        || job.assigned_worker_endpoint_id.as_deref() != Some(endpoint_id)
    {
        return Err("external-batch-composition-assignment-mismatch".to_string());
    }
    let current = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| "external-batch-composition-current-attempt-missing".to_string())?;
    if current.attempt_id != binding.attempt_id || current.fence_generation != binding.fence_generation {
        return Err("external-batch-composition-attempt-fence-mismatch".to_string());
    }
    if !job.output_admission_completed {
        return Err("external-batch-composition-output-not-admitted".to_string());
    }
    if !is_blake3_hex_digest(&admission.output_digest_blake3) {
        return Err("external-batch-composition-output-digest-invalid".to_string());
    }
    if record.in_flight_operation.is_some() {
        return Err("external-batch-operation-outcome-unknown-reconcile-required".to_string());
    }
    let response = record.last_response.as_ref().ok_or_else(|| "external-batch-response-unobserved".to_string())?;
    if response.state == ExternalBatchJobState::Unknown {
        return Err("external-batch-operation-outcome-unknown-reconcile-required".to_string());
    }
    let external_job_id = response
        .external_job_id
        .clone()
        .ok_or_else(|| "external-batch-external-job-id-missing".to_string())?;
    let worker_endpoint_id = endpoint_id.clone();
    let dispatcher_profile_ref_blake3 = record.submit_operation.dispatcher_profile_ref_blake3.clone();
    let provider_class = record.submit_operation.provider_class.clone();
    let queue_state = response.state;
    let resources = record.submit_operation.resources.clone();
    let resource_lease_id_blake3 = record.resource_lease_id_blake3.clone();
    let mut candidate = state.clone();
    candidate
        .external_batch_attempts
        .get_mut(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?
        .output_admission_digest_blake3 = Some(admission.output_digest_blake3.clone());
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    let evidence = ExternalBatchCompositionEvidence {
        schema: EXTERNAL_BATCH_COMPOSITION_EVIDENCE_SCHEMA,
        dispatch_id_blake3: dispatch_id_blake3.to_string(),
        dispatcher_profile_ref_blake3,
        provider_class,
        external_job_id,
        queue_state,
        resources,
        worker_endpoint_id,
        worker_registered: true,
        coordinator_job_id: binding.job_id.clone(),
        resource_lease_id_blake3,
        transfer_mode: admission.transfer.mode,
        output_admission_digest_blake3: admission.output_digest_blake3.clone(),
        output_trust_key_id: admission.trust_basis.key_id.clone(),
        non_claims: vec![
            EXTERNAL_BATCH_NON_CLAIM.to_string(),
            "output admission remains governed by the ordinary signed-output trust path".to_string(),
        ],
    };
    debug_assert_eq!(evidence.output_admission_digest_blake3, admission.output_digest_blake3);
    debug_assert_eq!(evidence.coordinator_job_id, binding.job_id);
    Ok(evidence)
}

struct RemoteWorkerLocalityProbeInput<'a> {
    worker_endpoint_id: &'a str,
    worker_generation: u64,
    receiver_root: &'a Path,
    manifest: &'a CanonicalRemoteTransferManifest,
    admission: crate::remote_transfer::RemoteTransferAdmissionFacts,
}

pub type RemoteWorkerLocalityProbeFn = fn(
    &mut RemoteCoordinatorState,
    &str,
    u64,
    &Path,
    &CanonicalRemoteTransferManifest,
    crate::remote_transfer::RemoteTransferAdmissionFacts,
) -> Result<RemoteVerifiedLocalitySummary, String>;

pub const PROBE_AND_RECORD_REMOTE_WORKER_LOCALITY: RemoteWorkerLocalityProbeFn =
    |state, worker_endpoint_id, worker_generation, receiver_root, manifest, admission| {
        probe_and_record_remote_worker_locality_core(state, RemoteWorkerLocalityProbeInput {
            worker_endpoint_id,
            worker_generation,
            receiver_root,
            manifest,
            admission,
        })
    };
pub use PROBE_AND_RECORD_REMOTE_WORKER_LOCALITY as probe_and_record_remote_worker_locality;
const _: () = {
    let _observability_api = remote_build_observability_report;
    let _operator_rail_api = remote_operator_e2e_rail_report;
    let _batch_submit_api = submit_external_batch_allocation;
    let _batch_termination_api = terminate_external_batch_assigned_attempt;
    let _locality_probe_api = probe_and_record_remote_worker_locality;
};

fn probe_and_record_remote_worker_locality_core(
    state: &mut RemoteCoordinatorState,
    input: RemoteWorkerLocalityProbeInput<'_>,
) -> Result<RemoteVerifiedLocalitySummary, String> {
    let receiver_facts =
        crate::remote_transfer::probe_remote_transfer_receiver(input.receiver_root, input.manifest, input.admission)?;
    record_receiver_verified_worker_locality(
        state,
        input.worker_endpoint_id,
        input.worker_generation,
        input.manifest,
        receiver_facts,
    )
}

fn record_receiver_verified_worker_locality(
    state: &mut RemoteCoordinatorState,
    worker_endpoint_id: &str,
    worker_generation: u64,
    manifest: &CanonicalRemoteTransferManifest,
    receiver_facts: RemoteTransferReceiverFacts,
) -> Result<RemoteVerifiedLocalitySummary, String> {
    let worker = state
        .workers
        .get(worker_endpoint_id)
        .ok_or_else(|| "remote-coordinator-worker-unknown".to_string())?;
    if worker.worker_generation != worker_generation {
        return Err(RemoteLocalityReasonCode::WorkerGenerationStale.as_str().to_string());
    }
    let observation = RemoteLocalityProbeObservation {
        worker_endpoint_id: worker_endpoint_id.to_string(),
        worker_generation,
        scope: RemoteLocalityScope {
            manifest_digest_blake3: manifest.digest_blake3.as_str().to_string(),
            policy_digest_blake3: manifest.manifest.policy_digest_blake3.as_str().to_string(),
        },
        receiver_probe_verified: true,
        receiver_facts,
    };
    let summary = normalize_remote_verified_locality(worker_endpoint_id, worker_generation, manifest, &observation)
        .map_err(|reason| reason.as_str().to_string())?;
    let key = verified_locality_observation_key(&summary);
    let mut candidate = state.clone();
    if !candidate.verified_locality_observations.contains_key(&key)
        && candidate.verified_locality_observations.len() >= MAX_REMOTE_LOCALITY_OBSERVATIONS
    {
        return Err("remote-locality-observation-limit-exceeded".to_string());
    }
    candidate.verified_locality_observations.insert(key, summary.clone());
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    assert_eq!(summary.worker_endpoint_id, worker_endpoint_id);
    assert_eq!(summary.worker_generation, worker_generation);
    Ok(summary)
}

fn verified_locality_observation_key(summary: &RemoteVerifiedLocalitySummary) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "worker", &summary.worker_endpoint_id);
    hash_labeled_str(&mut hasher, "generation", summary.worker_generation.to_string());
    hash_labeled_str(&mut hasher, "manifest", &summary.scope.manifest_digest_blake3);
    hash_labeled_str(&mut hasher, "policy", &summary.scope.policy_digest_blake3);
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert!(is_blake3_hex_digest(&digest));
    debug_assert!(!summary.worker_endpoint_id.is_empty());
    digest
}

struct RemoteProductionDispatchInput<'a> {
    request: &'a ConcreteBuildRequest,
    endpoint_id: &'a str,
    worker_generation: u64,
    worker_concurrency: u32,
    resource_inventory: Option<RemoteWorkerResourceInventory>,
    trusted_output_keys: &'a [String],
    now_unix_s: u64,
}

pub type RemoteProductionDispatchAdmissionFn = fn(
    &mut RemoteCoordinatorState,
    &ConcreteBuildRequest,
    &str,
    u64,
    u32,
    Option<RemoteWorkerResourceInventory>,
    &[String],
    u64,
) -> Result<RemoteProductionAttemptBinding, String>;

pub const ADMIT_REMOTE_PRODUCTION_DISPATCH: RemoteProductionDispatchAdmissionFn =
    |state,
     request,
     endpoint_id,
     worker_generation,
     worker_concurrency,
     resource_inventory,
     trusted_output_keys,
     now_unix_s| {
        admit_remote_production_dispatch_core(state, RemoteProductionDispatchInput {
            request,
            endpoint_id,
            worker_generation,
            worker_concurrency,
            resource_inventory,
            trusted_output_keys,
            now_unix_s,
        })
    };
pub use ADMIT_REMOTE_PRODUCTION_DISPATCH as admit_remote_production_dispatch;

fn admit_remote_production_dispatch_core(
    state: &mut RemoteCoordinatorState,
    input: RemoteProductionDispatchInput<'_>,
) -> Result<RemoteProductionAttemptBinding, String> {
    let executable = plan_remote_executable_request(input.request)?;
    let registration = production_worker_registration(state, &input, &executable.system);
    apply_worker_registration(state, registration)?;
    let coordinator_request =
        production_coordinator_request(input.request, input.trusted_output_keys, &executable.system);
    let deadline_unix_s = input
        .now_unix_s
        .checked_add(input.request.build_time_limit_secs)
        .ok_or_else(|| "remote-production-attempt-deadline-overflow".to_string())?;
    let decision = admit_coordinator_dispatch(
        state,
        &coordinator_request,
        RemoteAttemptRetryPolicy {
            max_attempts: DEFAULT_REMOTE_ATTEMPT_MAX,
            retry_delay_secs: DEFAULT_REMOTE_RETRY_DELAY_SECS,
            attempt_timeout_secs: DEFAULT_REMOTE_ATTEMPT_TIMEOUT_SECS,
        },
        RemoteAttemptTimeFacts {
            now_unix_s: input.now_unix_s,
            failure_observed_unix_s: input.now_unix_s,
            overall_deadline_unix_s: deadline_unix_s,
        },
    )?;
    let binding = match decision {
        RemoteCoordinatorDispatchDecision::Dispatch {
            job_id,
            attempt_id,
            fence_generation,
            ..
        } => RemoteProductionAttemptBinding {
            job_id,
            attempt_id,
            fence_generation,
        },
        RemoteCoordinatorDispatchDecision::AttachExisting { job_id, .. } => {
            current_production_attempt_binding(state, &job_id, input.endpoint_id)?
        }
        RemoteCoordinatorDispatchDecision::RedeliverResult { .. } => {
            return Err("remote-production-result-redelivery-requires-stored-transcript".to_string());
        }
        RemoteCoordinatorDispatchDecision::Pending { reason }
        | RemoteCoordinatorDispatchDecision::Reject { reason } => return Err(reason),
    };
    start_remote_production_attempt_if_queued(state, &binding, input.now_unix_s)?;
    assert!(binding.fence_generation.get() > 0);
    assert!(!binding.attempt_id.as_str().is_empty());
    Ok(binding)
}

fn production_worker_registration(
    state: &RemoteCoordinatorState,
    input: &RemoteProductionDispatchInput<'_>,
    system: &str,
) -> RemoteWorkerRegistration {
    let registration = RemoteWorkerRegistration {
        endpoint_id: input.endpoint_id.to_string(),
        protocol_version: REMOTE_PROTOCOL_VERSION,
        worker_generation: input.worker_generation,
        systems: vec![system.to_string()],
        feature_labels: Vec::new(),
        sandbox_modes: vec!["native".to_string()],
        network_modes: vec!["none".to_string()],
        logical_store_prefixes: vec![input.request.store_prefix.clone()],
        concurrency: input.worker_concurrency,
        resource_inventory: input.resource_inventory.clone(),
        output_signing_key_ids: input.trusted_output_keys.to_vec(),
        resumable_jobs: Vec::new(),
        workspace_policy: state.workspace_registrations.get(input.endpoint_id).cloned(),
    };
    debug_assert_eq!(registration.endpoint_id, input.endpoint_id);
    debug_assert_eq!(registration.systems.len(), 1);
    registration
}

fn production_coordinator_request(
    concrete: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    system: &str,
) -> RemoteCoordinatorBuildRequest {
    let mut live_output_claims = Vec::with_capacity(concrete.expected_outputs.len());
    live_output_claims.extend(concrete.expected_outputs.iter().filter_map(|output| output.logical_path.clone()));
    let request = RemoteCoordinatorBuildRequest {
        request: concrete.clone(),
        required_system: system.to_string(),
        required_features: Vec::new(),
        required_sandbox_mode: "native".to_string(),
        required_network_mode: "none".to_string(),
        resource_requirements: concrete.resource_requirements.clone(),
        locality_scope: concrete.locality_scope.clone(),
        trusted_output_keys: trusted_output_keys.to_vec(),
        live_output_claims,
        // Preserve an unmet requirement long enough for the owning shell to
        // publish it. Production still returns the blocker immediately; this
        // flag does not introduce a pending queue or retry loop.
        wait_for_worker: true,
    };
    debug_assert_eq!(request.required_system, system);
    debug_assert!(request.live_output_claims.len() <= concrete.expected_outputs.len());
    request
}

fn current_production_attempt_binding(
    state: &RemoteCoordinatorState,
    job_id: &RemoteJobId,
    endpoint_id: &str,
) -> Result<RemoteProductionAttemptBinding, String> {
    let job = state.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    if job.assigned_worker_endpoint_id.as_deref() != Some(endpoint_id) {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    Ok(RemoteProductionAttemptBinding {
        job_id: job_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        fence_generation: attempt.fence_generation,
    })
}

pub fn start_remote_production_attempt_if_queued(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    now_unix_s: u64,
) -> Result<(), String> {
    let phase = state
        .jobs
        .get(&binding.job_id)
        .and_then(|job| job.current_attempt.as_ref())
        .map(|attempt| attempt.phase)
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if phase != RemoteAttemptPhase::Queued {
        return Ok(());
    }
    let attempt_start = production_attempt_report(binding, "start", now_unix_s, RemoteAttemptReportPayload::Start)?;
    let applied = apply_coordinator_attempt_report(
        state,
        &attempt_start,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: false,
        },
        RemoteLogRetentionPolicy::default(),
    )?;
    if applied.disposition != RemoteAttemptApplyDisposition::Applied {
        return Err(applied.reason_code.as_str().to_string());
    }
    debug_assert_eq!(state.jobs[&binding.job_id].phase, RemoteCoordinatorJobPhase::Running);
    debug_assert_eq!(
        state.jobs[&binding.job_id].current_attempt.as_ref().map(|attempt| attempt.phase),
        Some(RemoteAttemptPhase::Running),
    );
    Ok(())
}

fn production_attempt_report(
    binding: &RemoteProductionAttemptBinding,
    label: &str,
    event_number: u64,
    payload: RemoteAttemptReportPayload,
) -> Result<RemoteAttemptReport, String> {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "job", binding.job_id.as_str());
    hash_labeled_str(&mut hasher, "attempt", binding.attempt_id.as_str());
    hash_labeled_str(&mut hasher, "label", label);
    hash_labeled_str(&mut hasher, "event-number", event_number.to_string());
    let event_id =
        RemoteEventId::new(hasher.finalize().to_hex().to_string()).map_err(|reason| reason.as_str().to_string())?;
    RemoteAttemptReport::new(
        binding.job_id.clone(),
        binding.attempt_id.clone(),
        binding.fence_generation,
        event_id,
        payload,
    )
    .map_err(|reason| reason.as_str().to_string())
}

fn bound_remote_attempt_effect_session(
    binding: &RemoteProductionAttemptBinding,
) -> Result<crunch_remote_core::effect::EffectSession<'_>, String> {
    crunch_remote_core::effect::EffectSession::for_attempt(
        binding.attempt_id.as_str(),
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &binding.job_id,
            attempt_id: &binding.attempt_id,
            fence_generation: binding.fence_generation,
        },
    )
    .map_err(|reason| format!("remote-effect-{reason:?}"))
}

pub fn append_remote_production_observability_log(
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    request_id: &str,
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    telemetry: &RemoteTelemetryBuffer,
) -> Result<RemoteAttemptLogControlSummary, String> {
    session
        .require_attempt(&binding.job_id, &binding.attempt_id, binding.fence_generation)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let job = state.jobs.get(&binding.job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if attempt.attempt_id != binding.attempt_id || attempt.fence_generation != binding.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    let cursor = job.immutable_log.as_ref().map_or(0, |log| log.next_cursor);
    let payload = remote_observability_log_payload(telemetry)?;
    let mut port = ProductionTelemetryLogPort {
        state,
        binding,
        request_id,
        cursor,
        label: "observability-log",
        missing_summary: "remote-observability-log-summary-missing",
        published_summary: None,
    };
    crunch_remote_app::publish_telemetry(session, &mut port, request_id, payload.as_bytes())
        .map_err(remote_application_error)?;
    port.published_summary.take().ok_or_else(|| "remote-observability-log-summary-missing".to_string())
}

struct ProductionTelemetryLogPort<'a> {
    state: &'a mut RemoteCoordinatorState,
    binding: &'a RemoteProductionAttemptBinding,
    request_id: &'a str,
    cursor: u64,
    label: &'static str,
    missing_summary: &'static str,
    published_summary: Option<RemoteAttemptLogControlSummary>,
}

impl crunch_remote_app::TelemetryPort for ProductionTelemetryLogPort<'_> {
    fn publish(&mut self, request_id: &str, event: &[u8]) -> Result<u64, crunch_remote_app::PortError> {
        let mut publish = || -> Result<RemoteAttemptLogControlSummary, String> {
            if request_id != self.request_id {
                return Err("remote-observability-log-attempt-binding-mismatch".to_string());
            }
            let payload =
                std::str::from_utf8(event).map_err(|_| "remote-observability-log-encoding-invalid".to_string())?;
            let attempt_log_append = production_attempt_report(
                self.binding,
                self.label,
                self.cursor,
                RemoteAttemptReportPayload::LogAppend {
                    cursor: self.cursor,
                    bytes: payload.to_string(),
                },
            )?;
            let mut candidate = self.state.clone();
            apply_fenced_log_append(
                &mut candidate,
                &attempt_log_append,
                self.cursor,
                payload,
                RemoteLogRetentionPolicy::default(),
            )?;
            persist_coordinator_candidate(&candidate)?;
            *self.state = candidate;
            let summary = self
                .state
                .jobs
                .get(&self.binding.job_id)
                .and_then(|job| job.immutable_log.clone())
                .ok_or_else(|| self.missing_summary.to_string())?;
            assert!(summary.next_cursor > self.cursor);
            assert!(summary.head_record_blake3.is_some());
            Ok(summary)
        };
        let summary = publish().map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Telemetry,
            reason,
        })?;
        self.published_summary = Some(summary);
        Ok(event.len() as u64)
    }
}

pub fn append_external_batch_attempt_diagnostic(
    state: &mut RemoteCoordinatorState,
    dispatch_id_blake3: &str,
    binding: &RemoteProductionAttemptBinding,
) -> Result<RemoteAttemptLogControlSummary, String> {
    let job = state.jobs.get(&binding.job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if attempt.attempt_id != binding.attempt_id || attempt.fence_generation != binding.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    let record = state
        .external_batch_attempts
        .get(dispatch_id_blake3)
        .ok_or_else(|| "external-batch-attempt-unknown".to_string())?;
    if record.coordinator_job_id.as_ref() != Some(&binding.job_id) {
        return Err("external-batch-diagnostic-coordinator-job-mismatch".to_string());
    }
    let status = external_batch_attempt_status(record);
    let status_bytes =
        serde_json::to_vec(&status).map_err(|error| format!("external-batch-diagnostic-serialize-failed: {error}"))?;
    let payload = serde_json::to_string(&serde_json::json!({
        "schema": "mantle-external-batch-immutable-diagnostic-v1",
        "dispatch_id_blake3": status.dispatch_id_blake3,
        "status_digest_blake3": blake3::hash(&status_bytes).to_hex().to_string(),
        "state": status.state,
        "worker_registered": status.worker_registered,
        "output_admission_completed": status.output_admission_completed,
        "non_claim": EXTERNAL_BATCH_NON_CLAIM,
    }))
    .map_err(|error| format!("external-batch-diagnostic-serialize-failed: {error}"))?;
    if payload.len() > MAX_REMOTE_STATUS_DIAGNOSTIC_BYTES {
        return Err("external-batch-diagnostic-payload-too-large".to_string());
    }
    let cursor = job.immutable_log.as_ref().map_or(0, |log| log.next_cursor);
    let mut session = bound_remote_attempt_effect_session(binding)?;
    let mut port = ProductionTelemetryLogPort {
        state,
        binding,
        request_id: binding.attempt_id.as_str(),
        cursor,
        label: "external-batch-diagnostic",
        missing_summary: "external-batch-diagnostic-summary-missing",
        published_summary: None,
    };
    crunch_remote_app::publish_telemetry(&mut session, &mut port, binding.attempt_id.as_str(), payload.as_bytes())
        .map_err(remote_application_error)?;
    port.published_summary.take().ok_or_else(|| "external-batch-diagnostic-summary-missing".to_string())
}

pub fn append_remote_rejected_production_observability_log(
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    request_id: &str,
    state_dir: &Path,
    binding: &RemoteProductionAttemptBinding,
    telemetry: &RemoteTelemetryBuffer,
) -> Result<RemoteAttemptLogControlSummary, String> {
    session
        .require_attempt(&binding.job_id, &binding.attempt_id, binding.fence_generation)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let scope = rejected_observability_log_scope(binding)?;
    let policy = immutable_attempt_log_policy(RemoteLogRetentionPolicy::default())?;
    let manifest = crate::remote_attempt_log_store::load_remote_attempt_log_manifest(state_dir, &scope, policy)?;
    let cursor = manifest.next_cursor;
    let payload = remote_observability_log_payload(telemetry)?;
    let current = RemoteAttemptLogCurrentAttemptFacts {
        scope,
        phase: RemoteAttemptPhase::Superseded,
    };
    let mut port = ProductionRejectedTelemetryPort {
        state_dir,
        binding,
        request_id,
        cursor,
        current,
        policy,
        published_summary: None,
    };
    crunch_remote_app::publish_telemetry(session, &mut port, request_id, payload.as_bytes())
        .map_err(remote_application_error)?;
    port.published_summary.take().ok_or_else(|| "remote-observability-log-summary-missing".to_string())
}

struct ProductionRejectedTelemetryPort<'a> {
    state_dir: &'a Path,
    binding: &'a RemoteProductionAttemptBinding,
    request_id: &'a str,
    cursor: u64,
    current: RemoteAttemptLogCurrentAttemptFacts,
    policy: RemoteAttemptLogPolicy,
    published_summary: Option<RemoteAttemptLogControlSummary>,
}

impl crunch_remote_app::TelemetryPort for ProductionRejectedTelemetryPort<'_> {
    fn publish(&mut self, request_id: &str, event: &[u8]) -> Result<u64, crunch_remote_app::PortError> {
        let publish = || -> Result<RemoteAttemptLogControlSummary, String> {
            if request_id != self.request_id {
                return Err("remote-observability-log-attempt-binding-mismatch".to_string());
            }
            let payload =
                std::str::from_utf8(event).map_err(|_| "remote-observability-log-encoding-invalid".to_string())?;
            let attempt_log_append = production_attempt_report(
                self.binding,
                "stale-observability-log",
                self.cursor,
                RemoteAttemptReportPayload::LogAppend {
                    cursor: self.cursor,
                    bytes: payload.to_string(),
                },
            )?;
            let stored = crate::remote_attempt_log_store::append_remote_attempt_log(
                self.state_dir,
                &self.current,
                attempt_log_append.identity.event_id,
                self.cursor,
                event,
                self.policy,
            )?;
            let summary = remote_attempt_log_control_summary(&stored.manifest, RemoteLogRetentionPolicy::default());
            assert!(summary.next_cursor > self.cursor);
            assert_ne!(summary.scope.attempt_id, self.binding.attempt_id);
            Ok(summary)
        };
        let summary = publish().map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Telemetry,
            reason,
        })?;
        self.published_summary = Some(summary);
        Ok(event.len() as u64)
    }
}
struct ProductionTelemetryExportPort<'a> {
    request_id: &'a str,
    config: &'a crate::remote_telemetry_export::RemoteTelemetryExportConfig,
    report: Option<RemoteTelemetryExportReport>,
}

impl crunch_remote_app::TelemetryEventsPort<crunch_build::distributed::RemoteTelemetryEvent>
    for ProductionTelemetryExportPort<'_>
{
    fn publish_events(
        &mut self,
        request_id: &str,
        events: &[crunch_build::distributed::RemoteTelemetryEvent],
    ) -> Result<u32, crunch_remote_app::PortError> {
        if request_id != self.request_id {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Telemetry,
                reason: "remote-telemetry-export-attempt-binding-mismatch".to_string(),
            });
        }
        let report = crate::remote_telemetry_export::export_remote_telemetry(self.config, events);
        let failed = [report.intake.status, report.prometheus.status, report.otlp.status]
            .contains(&RemoteTelemetryAdapterStatus::Failed);
        self.report = Some(report);
        if failed {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Telemetry,
                reason: "remote-telemetry-export-adapter-failed".to_string(),
            });
        }
        u32::try_from(events.len()).map_err(|_| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Telemetry,
            reason: "remote-telemetry-export-event-count-overflow".to_string(),
        })
    }
}

pub fn export_remote_production_telemetry(
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    request_id: &str,
    config: &crate::remote_telemetry_export::RemoteTelemetryExportConfig,
    events: &[crunch_build::distributed::RemoteTelemetryEvent],
) -> RemoteTelemetryExportReport {
    let mut port = ProductionTelemetryExportPort {
        request_id,
        config,
        report: None,
    };
    let effect = crunch_remote_app::publish_event_batch(session, &mut port, request_id, events);
    if let Some(report) = port.report {
        return report;
    }
    let reason = effect
        .err()
        .map_or_else(|| "remote-telemetry-export-observation-missing".to_string(), remote_application_error);
    let failed = crate::remote_telemetry_export::RemoteTelemetryAdapterHealth {
        status: RemoteTelemetryAdapterStatus::Failed,
        reason_code: reason,
    };
    RemoteTelemetryExportReport {
        schema: crate::remote_telemetry_export::REMOTE_TELEMETRY_EXPORT_REPORT_SCHEMA.to_string(),
        events_received: events.len() as u64,
        metrics_admitted: 0,
        metrics_rejected: events.len() as u64,
        events_dropped: events.len() as u64,
        intake: failed.clone(),
        prometheus: failed.clone(),
        otlp: failed,
        non_claim: crate::remote_telemetry_export::REMOTE_TELEMETRY_EXPORT_NON_CLAIM.to_string(),
    }
}

fn rejected_observability_log_scope(binding: &RemoteProductionAttemptBinding) -> Result<RemoteAttemptLogScope, String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle-rejected-remote-observability-v1\0");
    hash_labeled_str(&mut hasher, "job", binding.job_id.as_str());
    hash_labeled_str(&mut hasher, "attempt", binding.attempt_id.as_str());
    hash_labeled_str(&mut hasher, "fence", binding.fence_generation.get().to_string());
    let digest = hasher.finalize().to_hex().to_string();
    let job_id = RemoteJobId::new(format!("rejected-job-{digest}")).map_err(|reason| reason.as_str().to_string())?;
    let attempt_id =
        RemoteAttemptId::new(format!("rejected-attempt-{digest}")).map_err(|reason| reason.as_str().to_string())?;
    debug_assert_ne!(attempt_id, binding.attempt_id);
    debug_assert!(binding.fence_generation.get() > 0);
    Ok(RemoteAttemptLogScope {
        job_id,
        attempt_id,
        fence_generation: binding.fence_generation,
    })
}

fn remote_observability_log_payload(telemetry: &RemoteTelemetryBuffer) -> Result<String, String> {
    let payload = serde_json::to_string(&serde_json::json!({
        "schema": "mantle-remote-observability-log-v1",
        "events": telemetry.events,
        "accepted_events": telemetry.accepted_events,
        "dropped_events": telemetry.dropped_events,
        "non_claim": REMOTE_OBSERVABILITY_NON_CLAIM,
    }))
    .map_err(|error| format!("serializing remote observability log summary: {error}"))?;
    debug_assert!(!payload.is_empty());
    debug_assert!(payload.contains("mantle-remote-observability-log-v1"));
    Ok(payload)
}

pub fn update_remote_production_observability_health(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    health: RemoteAttemptObservabilityHealth,
) -> Result<(), String> {
    let mut candidate = state.clone();
    let job = candidate
        .jobs
        .get_mut(&binding.job_id)
        .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if attempt.attempt_id != binding.attempt_id || attempt.fence_generation != binding.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    job.observability_health = Some(health);
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    debug_assert!(state.jobs[&binding.job_id].observability_health.is_some());
    debug_assert_eq!(
        state.jobs[&binding.job_id].current_attempt.as_ref().map(|attempt| &attempt.attempt_id),
        Some(&binding.attempt_id)
    );
    Ok(())
}

pub fn remote_observability_adapter_health(
    status: RemoteTelemetryAdapterStatus,
    reason_code: &str,
) -> RemoteTelemetryAdapterHealth {
    RemoteTelemetryAdapterHealth {
        status,
        reason_code: bounded_untrusted_text(reason_code),
    }
}

/// Fence a transfer only when this host already knows the job. A worker that has
/// never seen the client's coordinator state executes the action as a stateless
/// executor; workspace and lease paths keep the strict check.
pub fn validate_current_production_attempt_if_known(
    state_dir: &Path,
    expected: &RemoteProductionAttemptBinding,
) -> Result<(), String> {
    let state = load_coordinator_state(state_dir).map_err(|err| err.to_string())?;
    if !state.jobs.contains_key(&expected.job_id) {
        return Ok(());
    }
    validate_current_production_attempt(state_dir, expected)
}

pub fn validate_current_production_attempt(
    state_dir: &Path,
    expected: &RemoteProductionAttemptBinding,
) -> Result<(), String> {
    let state = load_coordinator_state(state_dir).map_err(|err| err.to_string())?;
    let job = state
        .jobs
        .get(&expected.job_id)
        .ok_or_else(|| RemoteAttemptReasonCode::JobIdentityMismatch.as_str().to_string())?;
    let current = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if current.attempt_id != expected.attempt_id || current.fence_generation != expected.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    if matches!(current.phase, RemoteAttemptPhase::Failed | RemoteAttemptPhase::Superseded) {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    assert_eq!(current.job_id, expected.job_id);
    assert!(current.fence_generation.get() > 0);
    Ok(())
}

fn validate_worker_resume_summaries(
    state: &RemoteCoordinatorState,
    registration: &RemoteWorkerRegistration,
) -> Result<Vec<RemoteJobId>, String> {
    let mut adopted = Vec::with_capacity(registration.resumable_jobs.len());
    for summary in &registration.resumable_jobs {
        validate_worker_resume_claim(state, registration, summary)?;
        adopted.push(summary.job_id.clone());
    }
    Ok(adopted)
}

fn validate_worker_resume_claim(
    state: &RemoteCoordinatorState,
    registration: &RemoteWorkerRegistration,
    summary: &RemoteWorkerResumeSummary,
) -> Result<(), String> {
    let job = state.jobs.get(&summary.job_id).ok_or_else(|| "remote-worker-resume-unknown-job".to_string())?;
    let attempt = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if job.normalized_build_key != summary.normalized_build_key {
        return Err("remote-worker-resume-key-conflict".to_string());
    }
    if job.assigned_worker_endpoint_id.as_deref() != Some(registration.endpoint_id.as_str()) {
        return Err(RemoteAttemptReasonCode::ResumeStateConflict.as_str().to_string());
    }
    if attempt.attempt_id != summary.attempt_id || attempt.fence_generation != summary.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    let log_next_cursor = job.immutable_log.as_ref().map_or(0, |log| log.next_cursor);
    if job.phase != summary.phase
        || job.result_available != summary.result_available
        || log_next_cursor != summary.log_next_cursor
    {
        return Err(RemoteAttemptReasonCode::ResumeStateConflict.as_str().to_string());
    }
    debug_assert_eq!(attempt.attempt_id, summary.attempt_id);
    debug_assert_eq!(job.assigned_worker_endpoint_id.as_deref(), Some(registration.endpoint_id.as_str()));
    Ok(())
}

fn coordinator_request_uses_mutable_workspace(request: &RemoteCoordinatorBuildRequest) -> Result<bool, String> {
    match &request.request.payload {
        RemoteConcreteBuildPayload::Derivation { drv_json, .. } => {
            let derivation: crunch_glue::CrunchDerivation = serde_json::from_str(drv_json)
                .map_err(|error| format!("remote-workspace-derivation-invalid: {error}"))?;
            let Some(policy_json) = derivation.env.get(crunch_glue::WORKSPACE_POLICY_ENV) else {
                return Ok(false);
            };
            let policy: crunch_build::WorkspacePolicy = serde_json::from_str(policy_json)
                .map_err(|error| format!("remote-workspace-policy-invalid: {error}"))?;
            crunch_build::validate_workspace_policy(&policy)
                .map_err(|reason| format!("remote-workspace-policy-invalid: {}", reason.as_str()))?;
            Ok(policy.mode == crunch_build::WorkspaceMode::MutableSession)
        }
        RemoteConcreteBuildPayload::NixDerivation { drv_json, .. } => {
            let derivation = parse_remote_derivation_json(drv_json)?;
            let Some(policy_bytes) = derivation.environment.get(crunch_glue::WORKSPACE_POLICY_ENV) else {
                return Ok(false);
            };
            let policy: crunch_build::WorkspacePolicy = serde_json::from_slice(policy_bytes.as_ref())
                .map_err(|error| format!("remote-workspace-policy-invalid: {error}"))?;
            crunch_build::validate_workspace_policy(&policy)
                .map_err(|reason| format!("remote-workspace-policy-invalid: {}", reason.as_str()))?;
            Ok(policy.mode == crunch_build::WorkspaceMode::MutableSession)
        }
        RemoteConcreteBuildPayload::Action { spec_json, .. } => {
            let value: serde_json::Value =
                serde_json::from_str(spec_json).map_err(|error| format!("remote-workspace-action-invalid: {error}"))?;
            Ok(value.pointer("/workspace/mode").and_then(serde_json::Value::as_str) == Some("mutable-session"))
        }
    }
}

fn mutable_workspace_job_key(identity: (&str, &str, &RemoteAssignmentNonce)) -> String {
    let (shared_key, request_id, assignment_nonce) = identity;
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "domain", "mantle-mutable-workspace-job-v1");
    hash_labeled_str(&mut hasher, "shared-key-non-claim", shared_key);
    hash_labeled_str(&mut hasher, "request-id", request_id);
    hash_labeled_str(&mut hasher, "assignment-nonce", assignment_nonce.as_str());
    hasher.finalize().to_hex().to_string()
}

fn plan_coordinator_dispatch(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
    assignment_nonce: &RemoteAssignmentNonce,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    debug_assert!(!request.request.request_id.is_empty());
    debug_assert!(!assignment_nonce.as_str().is_empty());
    let shared_key = normalized_remote_build_key(request)?;
    let is_mutable_workspace = coordinator_request_uses_mutable_workspace(request)?;
    let normalized_key = if is_mutable_workspace {
        mutable_workspace_job_key((&shared_key, &request.request.request_id, assignment_nonce))
    } else {
        shared_key
    };
    if !is_mutable_workspace {
        if let Some(reason) = conflicting_live_output_claim(state, request, &normalized_key) {
            return Ok(RemoteCoordinatorDispatchDecision::Reject { reason });
        }
        if let Some(decision) = existing_job_decision(state, &normalized_key) {
            return Ok(decision);
        }
    }
    let Some(worker) = select_coordinator_worker(state, request)? else {
        return Ok(no_worker_dispatch_decision(state, request));
    };
    new_dispatch_decision(&worker, normalized_key, assignment_nonce)
}

fn new_dispatch_decision(
    placement: &CoordinatorWorkerPlacement,
    normalized_build_key: String,
    assignment_nonce: &RemoteAssignmentNonce,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    let job_id = coordinator_job_id(&normalized_build_key, assignment_nonce)?;
    let fence_generation = RemoteFenceGeneration::INITIAL;
    let attempt_id =
        derive_remote_attempt_id(&job_id, assignment_nonce, fence_generation, &placement.worker_endpoint_id)
            .map_err(|reason| reason.as_str().to_string())?;
    Ok(RemoteCoordinatorDispatchDecision::Dispatch {
        worker_endpoint_id: placement.worker_endpoint_id.clone(),
        job_id,
        attempt_id,
        fence_generation,
        normalized_build_key,
        resource_fit: placement.resource_fit,
        locality: placement.locality.clone(),
    })
}

fn no_worker_dispatch_decision(
    state: &RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
) -> RemoteCoordinatorDispatchDecision {
    let reason = no_matching_worker_reason(state, request);
    if request.wait_for_worker {
        return RemoteCoordinatorDispatchDecision::Pending { reason };
    }
    RemoteCoordinatorDispatchDecision::Reject { reason }
}

pub fn admit_coordinator_dispatch(
    state: &mut RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
    retry_policy: RemoteAttemptRetryPolicy,
    time: RemoteAttemptTimeFacts,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    let assignment_nonce = generate_remote_assignment_nonce(&request.request.request_id)?;
    admit_coordinator_dispatch_with_nonce(state, request, retry_policy, time, assignment_nonce)
}

fn admit_coordinator_dispatch_with_nonce(
    state: &mut RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
    retry_policy: RemoteAttemptRetryPolicy,
    time: RemoteAttemptTimeFacts,
    assignment_nonce: RemoteAssignmentNonce,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    debug_assert!(!request.request.request_id.is_empty());
    debug_assert!(!assignment_nonce.as_str().is_empty());
    let decision = plan_coordinator_dispatch(state, request, &assignment_nonce)?;
    let RemoteCoordinatorDispatchDecision::Dispatch {
        worker_endpoint_id,
        job_id,
        attempt_id,
        fence_generation,
        normalized_build_key,
        ..
    } = &decision
    else {
        // Observation is diagnostic and cannot change the admission result.
        if let Err(error) = demand::observe_dispatch(&mut state.worker_demands, request, &decision) {
            eprintln!("remote worker demand observation degraded: {error}");
        }
        return Ok(decision);
    };
    let placement = coordinator_worker_placement_candidates(state, request)?
        .into_iter()
        .find(|placement| placement.worker_endpoint_id == *worker_endpoint_id)
        .ok_or_else(|| "remote-worker-placement-selection-missing".to_string())?;
    let mut summary = queued_job_summary(QueuedJobSummaryInput {
        job_id,
        normalized_key: normalized_build_key,
        worker_endpoint_id,
        assignment_nonce,
        request,
        retry_policy,
        time,
    })?;
    if summary.current_attempt.as_ref().map(|attempt| &attempt.attempt_id) != Some(attempt_id)
        || summary.current_attempt.as_ref().map(|attempt| attempt.fence_generation) != Some(*fence_generation)
    {
        return Err("remote-coordinator-attempt-plan-mismatch".to_string());
    }
    let mut candidate = state.clone();
    install_job_resource_reservation(&mut candidate, &mut summary, request, &placement)?;
    for claim in &summary.live_output_claims {
        candidate.live_output_claims.insert(claim.clone(), normalized_build_key.clone());
    }
    candidate.jobs.insert(job_id.clone(), summary);
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    state
        .worker_demands
        .retract(&request.request.request_id, crunch_remote_core::demand::Retraction::Placed);
    debug_assert!(state.jobs.contains_key(job_id));
    debug_assert_eq!(state.jobs[job_id].assigned_worker_endpoint_id.as_ref(), Some(worker_endpoint_id));
    Ok(decision)
}

struct QueuedJobSummaryInput<'a> {
    job_id: &'a RemoteJobId,
    normalized_key: &'a str,
    worker_endpoint_id: &'a str,
    assignment_nonce: RemoteAssignmentNonce,
    request: &'a RemoteCoordinatorBuildRequest,
    retry_policy: RemoteAttemptRetryPolicy,
    time: RemoteAttemptTimeFacts,
}

fn queued_job_summary(input: QueuedJobSummaryInput<'_>) -> Result<RemoteCoordinatorJobSummary, String> {
    let QueuedJobSummaryInput {
        job_id,
        normalized_key,
        worker_endpoint_id,
        assignment_nonce,
        request,
        retry_policy,
        time,
    } = input;
    let current_attempt = plan_remote_attempt_assignment_from_input(RemoteAttemptAssignmentInput {
        job_id,
        worker_endpoint_id,
        assignment_nonce,
        previous: None,
        retry_policy,
        time,
    })
    .map_err(|reason| reason.as_str().to_string())?;
    let summary = RemoteCoordinatorJobSummary {
        job_id: job_id.clone(),
        normalized_build_key: normalized_key.to_string(),
        assigned_worker_endpoint_id: Some(worker_endpoint_id.to_string()),
        phase: RemoteCoordinatorJobPhase::Queued,
        live_output_claims: if coordinator_request_uses_mutable_workspace(request)? {
            Vec::new()
        } else {
            request.live_output_claims.clone()
        },
        result_available: false,
        lost_phase: None,
        immutable_log: None,
        observability_health: None,
        failure_debug: None,
        short_error: None,
        current_attempt: Some(current_attempt),
        transfer_checkpoint: None,
        transferred_bytes: 0,
        output_admission_completed: false,
        last_attempt_reason_code: None,
        last_attempt_failure_class: None,
        resource_requirements: request.resource_requirements.clone(),
        resource_lease_id_blake3: None,
        resource_fit: None,
        locality: None,
    };
    debug_assert_eq!(summary.job_id, *job_id);
    debug_assert_eq!(summary.assigned_worker_endpoint_id.as_deref(), Some(worker_endpoint_id));
    Ok(summary)
}

fn install_job_resource_reservation(
    state: &mut RemoteCoordinatorState,
    summary: &mut RemoteCoordinatorJobSummary,
    request: &RemoteCoordinatorBuildRequest,
    placement: &CoordinatorWorkerPlacement,
) -> Result<(), String> {
    summary.resource_fit = Some(placement.resource_fit);
    summary.locality = placement.locality.clone();
    let Some(requirements) = &request.resource_requirements else {
        debug_assert_eq!(placement.resource_fit, crunch_build::ResourceFitClass::Unknown);
        debug_assert!(summary.resource_lease_id_blake3.is_none());
        return Ok(());
    };
    let worker = state
        .workers
        .get(&placement.worker_endpoint_id)
        .ok_or_else(|| "remote-coordinator-worker-unknown".to_string())?;
    let inventory = worker
        .resource_inventory
        .as_ref()
        .ok_or_else(|| "remote-worker-resource-inventory-missing".to_string())?;
    let attempt = summary
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    let scope = RemoteResourceLeaseScope {
        worker_endpoint_id: placement.worker_endpoint_id.clone(),
        worker_generation: worker.worker_generation,
        job_id: summary.job_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        fence_generation: attempt.fence_generation,
    };
    let active_leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
    let plan = plan_remote_resource_reservation(scope, inventory, requirements, &active_leases)
        .map_err(|reason| reason.as_str().to_string())?;
    if plan.resource_fit != placement.resource_fit {
        return Err("remote-resource-placement-drift".to_string());
    }
    summary.resource_lease_id_blake3 = Some(plan.lease.lease_id_blake3.clone());
    state.resource_leases.insert(plan.lease.lease_id_blake3.clone(), plan.lease);
    assert!(summary.resource_lease_id_blake3.is_some());
    assert_eq!(summary.resource_fit, Some(placement.resource_fit));
    Ok(())
}

struct ReassignCoordinatorAttemptInput<'a> {
    job_id: &'a RemoteJobId,
    worker_endpoint_id: &'a str,
    failure_class: RemoteAttemptFailureClass,
    retry_policy: RemoteAttemptRetryPolicy,
    time: RemoteAttemptTimeFacts,
    assignment_nonce: RemoteAssignmentNonce,
}

pub type CoordinatorAttemptReassignmentFn = fn(
    &mut RemoteCoordinatorState,
    &RemoteJobId,
    &str,
    RemoteAttemptFailureClass,
    RemoteAttemptRetryPolicy,
    RemoteAttemptTimeFacts,
) -> Result<RemoteCoordinatorDispatchDecision, String>;

pub const REASSIGN_COORDINATOR_ATTEMPT: CoordinatorAttemptReassignmentFn =
    |state, job_id, worker_endpoint_id, failure_class, retry_policy, time| {
        let assignment_nonce = generate_remote_assignment_nonce(job_id.as_str())?;
        reassign_coordinator_attempt_core(state, ReassignCoordinatorAttemptInput {
            job_id,
            worker_endpoint_id,
            failure_class,
            retry_policy,
            time,
            assignment_nonce,
        })
    };
pub use REASSIGN_COORDINATOR_ATTEMPT as reassign_coordinator_attempt;
const _: CoordinatorAttemptReassignmentFn = reassign_coordinator_attempt;

fn reassign_coordinator_attempt_core(
    state: &mut RemoteCoordinatorState,
    input: ReassignCoordinatorAttemptInput<'_>,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    let ReassignCoordinatorAttemptInput {
        job_id,
        worker_endpoint_id,
        failure_class,
        retry_policy,
        time,
        assignment_nonce,
    } = input;
    let job = state.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let previous = job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if previous.phase == RemoteAttemptPhase::Failed
        && job.last_attempt_failure_class != Some(RemoteAttemptFailureClass::Retryable)
    {
        return Ok(RemoteCoordinatorDispatchDecision::Reject {
            reason: RemoteAttemptReasonCode::RetryFailureTerminal.as_str().to_string(),
        });
    }
    let retry = decide_remote_attempt_retry(previous, failure_class, retry_policy, time);
    if !retry.retry_allowed {
        return Ok(RemoteCoordinatorDispatchDecision::Reject {
            reason: retry.reason_code.as_str().to_string(),
        });
    }
    require_registered_worker(state, worker_endpoint_id)?;
    let next = plan_remote_attempt_assignment_from_input(RemoteAttemptAssignmentInput {
        job_id,
        worker_endpoint_id,
        assignment_nonce,
        previous: Some(previous),
        retry_policy,
        time,
    })
    .map_err(|reason| reason.as_str().to_string())?;
    let normalized_build_key = job.normalized_build_key.clone();
    let mut candidate = state.clone();
    release_current_job_resource_lease(&mut candidate, job_id, previous)?;
    install_reassigned_attempt(&mut candidate, job_id, worker_endpoint_id, next)?;
    install_reassigned_resource_lease(&mut candidate, job_id, worker_endpoint_id)?;
    let updated_job = candidate.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let updated_attempt = updated_job
        .current_attempt
        .as_ref()
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    let decision = dispatch_decision_from_attempt(
        CoordinatorDispatchIdentity {
            worker_endpoint_id,
            normalized_build_key: &normalized_build_key,
        },
        updated_attempt,
        updated_job.resource_fit.unwrap_or(crunch_build::ResourceFitClass::Unknown),
        updated_job.locality.clone(),
    );
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    debug_assert_eq!(state.jobs[job_id].phase, RemoteCoordinatorJobPhase::Queued);
    debug_assert_eq!(state.jobs[job_id].assigned_worker_endpoint_id.as_deref(), Some(worker_endpoint_id));
    Ok(decision)
}

fn require_registered_worker(state: &RemoteCoordinatorState, worker_endpoint_id: &str) -> Result<(), String> {
    if state.workers.contains_key(worker_endpoint_id) {
        return Ok(());
    }
    Err("remote-coordinator-worker-unknown".to_string())
}

struct CoordinatorDispatchIdentity<'a> {
    worker_endpoint_id: &'a str,
    normalized_build_key: &'a str,
}

fn dispatch_decision_from_attempt(
    identity: CoordinatorDispatchIdentity<'_>,
    attempt: &RemoteAttemptState,
    resource_fit: crunch_build::ResourceFitClass,
    locality: Option<RemoteVerifiedLocalitySummary>,
) -> RemoteCoordinatorDispatchDecision {
    RemoteCoordinatorDispatchDecision::Dispatch {
        worker_endpoint_id: identity.worker_endpoint_id.to_string(),
        job_id: attempt.job_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        fence_generation: attempt.fence_generation,
        normalized_build_key: identity.normalized_build_key.to_string(),
        resource_fit,
        locality,
    }
}

fn install_reassigned_attempt(
    state: &mut RemoteCoordinatorState,
    job_id: &RemoteJobId,
    worker_endpoint_id: &str,
    attempt: RemoteAttemptState,
) -> Result<(), String> {
    let job = state.jobs.get_mut(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let is_worker_changed = job.assigned_worker_endpoint_id.as_deref() != Some(worker_endpoint_id);
    job.assigned_worker_endpoint_id = Some(worker_endpoint_id.to_string());
    job.phase = RemoteCoordinatorJobPhase::Queued;
    job.result_available = false;
    job.lost_phase = None;
    job.immutable_log = None;
    job.short_error = None;
    job.current_attempt = Some(attempt);
    job.transfer_checkpoint = None;
    job.transferred_bytes = 0;
    job.output_admission_completed = false;
    job.last_attempt_reason_code = Some(RemoteAttemptReasonCode::Superseded);
    job.last_attempt_failure_class = None;
    job.resource_lease_id_blake3 = None;
    job.resource_fit = None;
    if is_worker_changed {
        job.locality = None;
    }
    debug_assert_eq!(job.phase, RemoteCoordinatorJobPhase::Queued);
    debug_assert!(job.current_attempt.is_some());
    Ok(())
}

fn release_current_job_resource_lease(
    state: &mut RemoteCoordinatorState,
    job_id: &RemoteJobId,
    current_attempt: &RemoteAttemptState,
) -> Result<(), String> {
    let job = state.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let Some(lease_id) = job.resource_lease_id_blake3.as_deref() else {
        if job.resource_requirements.is_some() {
            return Err("remote-resource-current-lease-missing".to_string());
        }
        return Ok(());
    };
    let lease = state
        .resource_leases
        .get(lease_id)
        .cloned()
        .ok_or_else(|| "remote-resource-current-lease-missing".to_string())?;
    let worker_endpoint_id = job
        .assigned_worker_endpoint_id
        .clone()
        .ok_or_else(|| "remote-resource-current-worker-missing".to_string())?;
    let worker_generation = state
        .workers
        .get(&worker_endpoint_id)
        .map(|worker| worker.worker_generation)
        .ok_or_else(|| "remote-resource-current-worker-missing".to_string())?;
    let scope = RemoteResourceLeaseScope {
        worker_endpoint_id,
        worker_generation,
        job_id: job_id.clone(),
        attempt_id: current_attempt.attempt_id.clone(),
        fence_generation: current_attempt.fence_generation,
    };
    let release = plan_remote_resource_lease_release(&lease, &scope).map_err(|reason| reason.as_str().to_string())?;
    state.resource_leases.remove(&release.lease_id_blake3);
    debug_assert!(!state.resource_leases.contains_key(&release.lease_id_blake3));
    debug_assert_eq!(release.released, lease.reserved);
    Ok(())
}

fn install_reassigned_resource_lease(
    state: &mut RemoteCoordinatorState,
    job_id: &RemoteJobId,
    worker_endpoint_id: &str,
) -> Result<(), String> {
    let (requirements, attempt) = {
        let job = state.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
        (job.resource_requirements.clone(), job.current_attempt.clone())
    };
    let Some(requirements) = requirements else {
        return Ok(());
    };
    let attempt = attempt.ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    let worker = state
        .workers
        .get(worker_endpoint_id)
        .ok_or_else(|| "remote-coordinator-worker-unknown".to_string())?;
    let inventory = worker
        .resource_inventory
        .as_ref()
        .ok_or_else(|| "remote-worker-resource-inventory-missing".to_string())?;
    let scope = RemoteResourceLeaseScope {
        worker_endpoint_id: worker_endpoint_id.to_string(),
        worker_generation: worker.worker_generation,
        job_id: job_id.clone(),
        attempt_id: attempt.attempt_id,
        fence_generation: attempt.fence_generation,
    };
    let active_leases = state.resource_leases.values().cloned().collect::<Vec<_>>();
    let plan = plan_remote_resource_reservation(scope, inventory, &requirements, &active_leases)
        .map_err(|reason| reason.as_str().to_string())?;
    let job = state.jobs.get_mut(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    job.resource_lease_id_blake3 = Some(plan.lease.lease_id_blake3.clone());
    job.resource_fit = Some(plan.resource_fit);
    state.resource_leases.insert(plan.lease.lease_id_blake3.clone(), plan.lease);
    assert!(job.resource_lease_id_blake3.is_some());
    assert_ne!(job.resource_fit, Some(crunch_build::ResourceFitClass::Unknown));
    Ok(())
}

struct ProductionAttemptTransitionPort<'a> {
    state: &'a mut RemoteCoordinatorState,
    log_policy: RemoteLogRetentionPolicy,
}

impl crunch_remote_app::AttemptTransitionPort for ProductionAttemptTransitionPort<'_> {
    fn persist_transition(
        &mut self,
        report: &RemoteAttemptReport,
        plan: &crunch_remote_core::attempt::RemoteAttemptApplyPlan,
    ) -> Result<(), crunch_remote_app::PortError> {
        let mut candidate = self.state.clone();
        apply_attempt_plan_to_candidate(&mut candidate, report, &plan.next_state, plan.reason_code, self.log_policy)
            .and_then(|()| persist_coordinator_candidate(&candidate))
            .map_err(|reason| crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::AttemptPersistence,
                reason,
            })?;
        *self.state = candidate;
        Ok(())
    }
}

pub fn apply_coordinator_attempt_report(
    state: &mut RemoteCoordinatorState,
    report: &RemoteAttemptReport,
    authorization: RemoteAttemptAuthorizationFacts,
    log_policy: RemoteLogRetentionPolicy,
) -> Result<RemoteCoordinatorAttemptApplyResult, String> {
    let Some(job) = state.jobs.get(&report.identity.job_id) else {
        return Ok(rejected_attempt_apply_result(RemoteAttemptReasonCode::JobIdentityMismatch));
    };
    let Some(current) = job.current_attempt.as_ref() else {
        return Ok(rejected_attempt_apply_result(RemoteAttemptReasonCode::LegacyStateRejected));
    };
    // r[impl remote_builds.transient_handle_introduction]
    // A resource-scoped attempt report cannot install its own missing lease.
    // Verify the assignment before hashing or applying a transient report.
    if current.phase.is_live() && job.resource_requirements.is_some() {
        validate_job_resource_linkage(state, job)?;
    }
    let plan = plan_remote_attempt_report(current, report, authorization);
    if plan.disposition != RemoteAttemptApplyDisposition::Applied {
        return Ok(RemoteCoordinatorAttemptApplyResult {
            disposition: plan.disposition,
            reason_code: plan.reason_code,
            output_admission_allowed: false,
        });
    }
    let mut session = crunch_remote_core::effect::EffectSession::for_attempt(
        report.identity.attempt_id.as_str(),
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &report.identity.job_id,
            attempt_id: &report.identity.attempt_id,
            fence_generation: report.identity.fence_generation,
        },
    )
    .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    {
        let mut port = ProductionAttemptTransitionPort { state, log_policy };
        crunch_remote_app::apply_attempt_transition(&mut session, &mut port, report, &plan)
            .map_err(remote_application_error)?;
    }
    debug_assert_eq!(state.jobs[&report.identity.job_id].current_attempt.as_ref(), Some(&plan.next_state));
    debug_assert_eq!(plan.disposition, RemoteAttemptApplyDisposition::Applied);
    Ok(RemoteCoordinatorAttemptApplyResult {
        disposition: plan.disposition,
        reason_code: plan.reason_code,
        output_admission_allowed: plan.output_admission_allowed,
    })
}

fn rejected_attempt_apply_result(reason_code: RemoteAttemptReasonCode) -> RemoteCoordinatorAttemptApplyResult {
    RemoteCoordinatorAttemptApplyResult {
        disposition: RemoteAttemptApplyDisposition::Rejected,
        reason_code,
        output_admission_allowed: false,
    }
}

fn apply_attempt_plan_to_candidate(
    state: &mut RemoteCoordinatorState,
    report: &RemoteAttemptReport,
    next_attempt: &RemoteAttemptState,
    reason_code: RemoteAttemptReasonCode,
    log_policy: RemoteLogRetentionPolicy,
) -> Result<(), String> {
    if let RemoteAttemptReportPayload::LogAppend { cursor, bytes } = &report.payload {
        apply_fenced_log_append(state, report, *cursor, bytes, log_policy)?;
    }
    let is_live_output_claim_release_required = matches!(&report.payload, RemoteAttemptReportPayload::Failure { .. });
    let (normalized_build_key, live_output_claims) = {
        let job = state
            .jobs
            .get_mut(&report.identity.job_id)
            .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
        apply_attempt_payload_to_job(job, &report.payload, next_attempt);
        job.last_attempt_reason_code = Some(reason_code);
        (job.normalized_build_key.clone(), job.live_output_claims.clone())
    };
    if next_attempt.phase.is_terminal() {
        release_current_job_resource_lease(state, &report.identity.job_id, next_attempt)?;
        let job = state
            .jobs
            .get_mut(&report.identity.job_id)
            .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
        job.resource_lease_id_blake3 = None;
    }
    if is_live_output_claim_release_required {
        for claim in live_output_claims {
            if state.live_output_claims.get(&claim) == Some(&normalized_build_key) {
                state.live_output_claims.remove(&claim);
            }
        }
    }
    debug_assert!(
        !next_attempt.phase.is_terminal() || state.jobs[&report.identity.job_id].resource_lease_id_blake3.is_none()
    );
    debug_assert_eq!(state.jobs[&report.identity.job_id].current_attempt.as_ref(), Some(next_attempt));
    Ok(())
}

fn apply_fenced_log_append(
    state: &mut RemoteCoordinatorState,
    report: &RemoteAttemptReport,
    cursor: u64,
    bytes: &str,
    log_policy: RemoteLogRetentionPolicy,
) -> Result<(), String> {
    let state_dir = state
        .state_dir
        .as_deref()
        .ok_or_else(|| RemoteAttemptReasonCode::PersistenceUnconfigured.as_str().to_string())?;
    let current_attempt = state
        .jobs
        .get(&report.identity.job_id)
        .and_then(|job| job.current_attempt.as_ref())
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    let current = RemoteAttemptLogCurrentAttemptFacts {
        scope: RemoteAttemptLogScope {
            job_id: current_attempt.job_id.clone(),
            attempt_id: current_attempt.attempt_id.clone(),
            fence_generation: current_attempt.fence_generation,
        },
        phase: current_attempt.phase,
    };
    let immutable_policy = immutable_attempt_log_policy(log_policy)?;
    let stored = crate::remote_attempt_log_store::append_remote_attempt_log(
        state_dir,
        &current,
        report.identity.event_id.clone(),
        cursor,
        bytes.as_bytes(),
        immutable_policy,
    )?;
    let summary = remote_attempt_log_control_summary(&stored.manifest, log_policy);
    let job = state
        .jobs
        .get_mut(&report.identity.job_id)
        .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    job.immutable_log = Some(summary);
    debug_assert!(job.immutable_log.is_some());
    debug_assert_eq!(job.immutable_log.as_ref().map(|log| log.next_cursor), Some(stored.manifest.next_cursor));
    Ok(())
}

fn immutable_attempt_log_policy(log_policy: RemoteLogRetentionPolicy) -> Result<RemoteAttemptLogPolicy, String> {
    validate_log_policy(log_policy)?;
    let retained_count =
        u32::try_from(log_policy.max_chunks).map_err(|_| "remote-log-chunk-limit-overflow".to_string())?;
    let payload_bytes_max = log_policy.max_bytes.max(MIN_REMOTE_ATTEMPT_LOG_SHELL_PAYLOAD_BYTES);
    let record_payload_bytes_max = u32::try_from(
        payload_bytes_max.min(u64::from(crunch_build::distributed::DEFAULT_REMOTE_ATTEMPT_LOG_RECORD_PAYLOAD_BYTES)),
    )
    .map_err(|_| "remote-log-record-payload-limit-overflow".to_string())?;
    let policy = RemoteAttemptLogPolicy {
        record_payload_bytes_max,
        segment_record_count_max: 1,
        segment_payload_bytes_max: payload_bytes_max,
        retained_segment_count_max: retained_count,
        retained_record_count_max: retained_count,
        retained_payload_bytes_max: payload_bytes_max,
        replay_record_count_max: retained_count,
        replay_payload_bytes_max: payload_bytes_max,
        manifest_segment_count_max: crunch_build::distributed::DEFAULT_REMOTE_ATTEMPT_LOG_MANIFEST_SEGMENTS,
        event_identity_count_max: crunch_build::distributed::DEFAULT_REMOTE_ATTEMPT_LOG_EVENT_IDENTITIES,
    };
    policy.validate().map_err(|reason| reason.as_str().to_string())?;
    debug_assert_eq!(policy.segment_record_count_max, 1);
    debug_assert!(policy.retained_segment_count_max <= policy.manifest_segment_count_max);
    Ok(policy)
}

fn remote_attempt_log_control_summary(
    manifest: &RemoteAttemptLogManifest,
    retention_policy: RemoteLogRetentionPolicy,
) -> RemoteAttemptLogControlSummary {
    RemoteAttemptLogControlSummary {
        scope: manifest.scope.clone(),
        retention_policy,
        retained_start_cursor: manifest.retained_start_cursor,
        next_cursor: manifest.next_cursor,
        retained_record_count: manifest.retained_record_count,
        retained_payload_bytes: manifest.retained_payload_bytes,
        head_record_blake3: manifest.head_record_blake3.clone(),
        head_segment_blake3: manifest.head_segment_blake3.clone(),
        manifest_blake3: manifest.manifest_blake3.clone(),
        truncation_anchor_blake3: manifest.truncation_anchor.as_ref().map(|anchor| anchor.anchor_blake3.clone()),
        truncated: manifest.truncation_anchor.is_some(),
    }
}

fn apply_attempt_payload_to_job(
    job: &mut RemoteCoordinatorJobSummary,
    payload: &RemoteAttemptReportPayload,
    next_attempt: &RemoteAttemptState,
) {
    job.phase = coordinator_phase_for_attempt(next_attempt.phase);
    job.current_attempt = Some(next_attempt.clone());
    match payload {
        RemoteAttemptReportPayload::TransferCheckpoint {
            checkpoint,
            transferred_bytes,
        } => {
            job.transfer_checkpoint = Some(*checkpoint);
            job.transferred_bytes = *transferred_bytes;
        }
        RemoteAttemptReportPayload::ResultReady { .. } => {
            job.result_available = false;
            job.output_admission_completed = true;
        }
        RemoteAttemptReportPayload::Completion { .. } => {
            job.result_available = true;
            job.output_admission_completed = true;
        }
        RemoteAttemptReportPayload::Failure {
            reason_code,
            failure_class,
        } => {
            job.result_available = false;
            job.output_admission_completed = false;
            job.short_error = Some(reason_code.as_str().to_string());
            job.last_attempt_failure_class = Some(*failure_class);
        }
        _ => {}
    }
    debug_assert_eq!(job.current_attempt.as_ref(), Some(next_attempt));
    debug_assert_eq!(job.phase, coordinator_phase_for_attempt(next_attempt.phase));
}

pub fn register_remote_workspace_policy(
    state: &mut RemoteCoordinatorState,
    endpoint_id: &str,
    policy: crate::remote_farm_config::RemoteWorkspacePolicy,
) -> Result<(), String> {
    if endpoint_id.is_empty() || !state.workers.contains_key(endpoint_id) {
        return Err("workspace registration requires a known worker endpoint".to_string());
    }
    crate::remote_farm_config::validate_remote_workspace_policy(&policy)?;
    let mut candidate = state.clone();
    candidate.workspace_registrations.insert(endpoint_id.to_string(), policy);
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    Ok(())
}

pub fn apply_remote_workspace_lease(
    state: &mut RemoteCoordinatorState,
    endpoint_id: &str,
    request: &crunch_build::WorkspaceLeaseRequest,
) -> Result<crunch_build::WorkspaceLeasePlan, String> {
    let registration = state
        .workspace_registrations
        .get(endpoint_id)
        .ok_or_else(|| "remote worker has no workspace registration".to_string())?;
    validate_registered_workspace_request(endpoint_id, registration, request)?;
    let current = state.workspace_leases.get(&request.workspace_id);
    let plan = crunch_build::plan_workspace_lease(current, request);
    if plan.disposition != crunch_build::WorkspaceLeaseDisposition::Accepted {
        return Ok(plan);
    }
    let mut candidate = state.clone();
    let next_lease = plan.next.clone().ok_or_else(|| "accepted workspace lease has no next state".to_string())?;
    candidate.workspace_leases.insert(request.workspace_id.clone(), next_lease);
    let mut session = crunch_remote_core::effect::EffectSession::new(&request.owner.job_id)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let mut port = ProductionWorkspaceLeasePort {
        state,
        request,
        candidate: Some(candidate),
    };
    match request.operation {
        crunch_build::WorkspaceLeaseOperation::Acquire => {
            crunch_remote_app::reserve_lease(&mut session, &mut port, &request.owner.job_id, &request.toolchain_refs)
        }
        crunch_build::WorkspaceLeaseOperation::Renew => {
            crunch_remote_app::renew_lease(&mut session, &mut port, &request.owner.job_id, &request.toolchain_refs)
        }
        crunch_build::WorkspaceLeaseOperation::Release => {
            crunch_remote_app::release_lease(&mut session, &mut port, &request.owner.job_id)
        }
        crunch_build::WorkspaceLeaseOperation::Quarantine => {
            crunch_remote_app::quarantine_lease(&mut session, &mut port, &request.owner.job_id)
        }
    }
    .map_err(remote_application_error)?;
    debug_assert_eq!(plan.disposition, crunch_build::WorkspaceLeaseDisposition::Accepted);
    debug_assert!(state.workspace_leases.contains_key(&request.workspace_id));
    Ok(plan)
}

struct ProductionWorkspaceLeasePort<'a> {
    state: &'a mut RemoteCoordinatorState,
    request: &'a crunch_build::WorkspaceLeaseRequest,
    candidate: Option<RemoteCoordinatorState>,
}

impl ProductionWorkspaceLeasePort<'_> {
    fn commit(
        &mut self,
        request_id: &str,
        operation: crunch_build::WorkspaceLeaseOperation,
    ) -> Result<(), crunch_remote_app::PortError> {
        if request_id != self.request.owner.job_id || operation != self.request.operation {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Lease,
                reason: "remote-workspace-lease-command-binding-mismatch".to_string(),
            });
        }
        let candidate = self.candidate.take().ok_or_else(|| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Lease,
            reason: "remote-workspace-lease-candidate-already-committed".to_string(),
        })?;
        persist_coordinator_candidate(&candidate).map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Lease,
            reason,
        })?;
        *self.state = candidate;
        Ok(())
    }
}

impl crunch_remote_app::LeasePort for ProductionWorkspaceLeasePort<'_> {
    fn reserve(&mut self, request_id: &str, refs: &[String]) -> Result<(), crunch_remote_app::PortError> {
        if refs != self.request.toolchain_refs {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Lease,
                reason: "remote-workspace-lease-toolchain-ref-binding-mismatch".to_string(),
            });
        }
        self.commit(request_id, crunch_build::WorkspaceLeaseOperation::Acquire)
    }

    fn renew(&mut self, request_id: &str, refs: &[String]) -> Result<(), crunch_remote_app::PortError> {
        if refs != self.request.toolchain_refs {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Lease,
                reason: "remote-workspace-lease-toolchain-ref-binding-mismatch".to_string(),
            });
        }
        self.commit(request_id, crunch_build::WorkspaceLeaseOperation::Renew)
    }

    fn release(&mut self, request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        self.commit(request_id, crunch_build::WorkspaceLeaseOperation::Release)
    }

    fn quarantine(&mut self, request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        self.commit(request_id, crunch_build::WorkspaceLeaseOperation::Quarantine)
    }
}

pub fn bind_and_acquire_remote_workspace(
    state: &mut RemoteCoordinatorState,
    job_id: &RemoteJobId,
    request: &mut snix_build::buildservice::StatefulWorkspaceRequest,
) -> Result<crunch_build::WorkspaceLeasePlan, String> {
    if request.mode != snix_build::buildservice::StatefulWorkspaceMode::MutableSession {
        return Err("remote workspace binding requires mutable-session mode".to_string());
    }
    let job = state.jobs.get(job_id).ok_or_else(|| "remote workspace job is unknown".to_string())?;
    let worker_id = job
        .assigned_worker_endpoint_id
        .clone()
        .ok_or_else(|| "remote workspace job has no assigned worker".to_string())?;
    let attempt = job
        .current_attempt
        .clone()
        .ok_or_else(|| "remote workspace job has no current attempt".to_string())?;
    let authority_class = state
        .workspace_registrations
        .get(&worker_id)
        .ok_or_else(|| "remote worker has no workspace registration".to_string())?
        .authority_class
        .clone();
    request.generation = attempt.fence_generation.get();
    request.lease = Some(snix_build::buildservice::StatefulWorkspaceLeaseBinding {
        worker_id: worker_id.clone(),
        authority_class,
        job_id: job_id.as_str().to_string(),
        attempt_id: attempt.attempt_id.as_str().to_string(),
        fence_generation: attempt.fence_generation.get(),
    });
    let lease = request.lease.as_ref().ok_or_else(|| "lease binding assignment failed".to_string())?;
    let core_request = crunch_build::WorkspaceLeaseRequest {
        workspace_id: request.workspace_id.clone().ok_or_else(|| "workspace id missing".to_string())?,
        compatibility_digest_blake3: request.compatibility_digest_blake3.clone(),
        toolchain_refs: request.toolchain_refs.clone(),
        guest_path: request.guest_path.display().to_string(),
        quota: crunch_build::WorkspaceQuotaPolicy {
            bytes_max: request.quota_bytes_max,
            files_max: request.quota_files_max,
            snapshots_max: request.quota_snapshots_max,
        },
        retention_class: request.retention_class.clone(),
        generation: request.generation,
        owner: crunch_build::WorkspaceLeaseOwner {
            worker_id: lease.worker_id.clone(),
            authority_class: lease.authority_class.clone(),
            job_id: lease.job_id.clone(),
            attempt_id: lease.attempt_id.clone(),
            fence_generation: lease.fence_generation,
        },
        operation: crunch_build::WorkspaceLeaseOperation::Acquire,
    };
    let plan = apply_remote_workspace_lease(state, &worker_id, &core_request)?;
    debug_assert_eq!(core_request.owner.worker_id, worker_id);
    debug_assert_eq!(core_request.owner.fence_generation, request.generation);
    Ok(plan)
}

fn persist_coordinator_candidate(state: &RemoteCoordinatorState) -> Result<(), String> {
    validate_external_batch_state(state)?;
    validate_coordinator_resource_state(state)?;
    let Some(state_dir) = state.state_dir.as_deref() else {
        if state.allow_volatile_test_state {
            return Ok(());
        }
        return Err(RemoteAttemptReasonCode::PersistenceUnconfigured.as_str().to_string());
    };
    let mut session = crunch_remote_core::effect::EffectSession::new(REMOTE_COORDINATOR_STATE_EFFECT_ID)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    crunch_remote_app::persist_attempt(
        &mut session,
        &mut ProductionCoordinatorPersistencePort {
            state_dir,
            loaded: None,
            pending_snapshot: Some(state),
        },
        REMOTE_COORDINATOR_STATE_EFFECT_ID,
    )
    .map_err(|error| {
        format!("{}: {}", RemoteAttemptReasonCode::PersistenceFailed.as_str(), remote_application_error(error))
    })
}

struct ProductionRandomIdentifierPort;

impl crunch_remote_app::RandomIdentifierPort for ProductionRandomIdentifierPort {
    fn random_bytes(&mut self, output: &mut [u8]) -> Result<(), crunch_remote_app::PortError> {
        OsRng.try_fill_bytes(output).map_err(|error| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::RandomIdentifier,
            reason: format!("remote-assignment-nonce-generation-failed: {error}"),
        })
    }
}

fn generate_remote_assignment_nonce(request_id: &str) -> Result<RemoteAssignmentNonce, String> {
    let mut entropy = [0_u8; REMOTE_ASSIGNMENT_NONCE_BYTES];
    let mut session = crunch_remote_core::effect::EffectSession::new(request_id)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    crunch_remote_app::generate_identifier(&mut session, &mut ProductionRandomIdentifierPort, request_id, &mut entropy)
        .map_err(remote_application_error)?;
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "kind", REMOTE_ASSIGNMENT_NONCE_LABEL);
    hasher.update(&entropy);
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert!(is_blake3_hex_digest(&digest));
    debug_assert_eq!(entropy.len(), REMOTE_ASSIGNMENT_NONCE_BYTES);
    RemoteAssignmentNonce::new(digest).map_err(|reason| reason.as_str().to_string())
}

pub fn remote_cli_now_unix_s(request_id: &str) -> Result<u64, String> {
    let mut session = crunch_remote_core::effect::EffectSession::new(request_id)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    crunch_remote_app::observe_clock(&mut session, &mut ProductionClockPort, request_id)
        .map_err(remote_application_error)
}

pub fn remote_cli_random_bytes(request_id: &str, output: &mut [u8]) -> Result<(), String> {
    let mut session = crunch_remote_core::effect::EffectSession::new(request_id)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    crunch_remote_app::generate_identifier(&mut session, &mut ProductionRandomIdentifierPort, request_id, output)
        .map_err(remote_application_error)
}

pub fn remote_live_owner_nonce() -> Result<String, String> {
    const REQUEST_ID: &str = "remote-live-owner";
    let mut session = crunch_remote_core::effect::EffectSession::new(REQUEST_ID)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let now_unix_s = crunch_remote_app::observe_clock(&mut session, &mut ProductionClockPort, REQUEST_ID)
        .map_err(remote_application_error)?;
    let mut entropy = [0_u8; REMOTE_ASSIGNMENT_NONCE_BYTES];
    crunch_remote_app::generate_identifier(&mut session, &mut ProductionRandomIdentifierPort, REQUEST_ID, &mut entropy)
        .map_err(remote_application_error)?;
    Ok(format!("{now_unix_s}-{}", blake3::hash(&entropy).to_hex()))
}

pub fn replay_coordinator_attempt_log(
    state: &RemoteCoordinatorState,
    job_id: &RemoteJobId,
    request: RemoteAttemptLogReplayRequest,
) -> Result<RemoteAttemptLogReplayPlan, String> {
    let state_dir = state
        .state_dir
        .as_deref()
        .ok_or_else(|| RemoteAttemptReasonCode::PersistenceUnconfigured.as_str().to_string())?;
    let job = state.jobs.get(job_id).ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let summary = job.immutable_log.as_ref().ok_or_else(|| "attempt-log-not-recorded".to_string())?;
    let policy = immutable_attempt_log_policy(summary.retention_policy)?;
    let replay =
        crate::remote_attempt_log_store::replay_remote_attempt_log(state_dir, &summary.scope, request, policy)?;
    let manifest =
        crate::remote_attempt_log_store::load_remote_attempt_log_manifest(state_dir, &summary.scope, policy)?;
    if remote_attempt_log_control_summary(&manifest, summary.retention_policy) != *summary {
        return Err("attempt-log-coordinator-summary-mismatch".to_string());
    }
    Ok(replay)
}

pub fn terminate_coordinator_attempt(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    cause: RemoteCoordinatorTerminationCause,
) -> Result<(), String> {
    mark_coordinator_attempt_lost_with_diagnostic(state, binding, cause.failure_phase(), cause.as_str())
}

pub fn mark_coordinator_attempt_lost(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    lost_phase: RemoteFailurePhase,
) -> Result<(), String> {
    mark_coordinator_attempt_lost_with_diagnostic(
        state,
        binding,
        lost_phase,
        RemoteAttemptReasonCode::Superseded.as_str(),
    )
}

fn mark_coordinator_attempt_lost_with_diagnostic(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    lost_phase: RemoteFailurePhase,
    diagnostic: &str,
) -> Result<(), String> {
    let current = state
        .jobs
        .get(&binding.job_id)
        .and_then(|job| job.current_attempt.as_ref())
        .ok_or_else(|| RemoteAttemptReasonCode::LegacyStateRejected.as_str().to_string())?;
    if current.attempt_id != binding.attempt_id || current.fence_generation != binding.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    let current = current.clone();
    let mut candidate = state.clone();
    release_current_job_resource_lease(&mut candidate, &binding.job_id, &current)?;
    let job = candidate
        .jobs
        .get_mut(&binding.job_id)
        .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let mut superseded = current;
    superseded.phase = RemoteAttemptPhase::Superseded;
    job.current_attempt = Some(superseded);
    job.phase = RemoteCoordinatorJobPhase::Lost;
    job.lost_phase = Some(lost_phase);
    job.result_available = false;
    job.output_admission_completed = false;
    job.resource_lease_id_blake3 = None;
    job.last_attempt_reason_code = Some(RemoteAttemptReasonCode::Superseded);
    job.short_error = Some(diagnostic.to_string());
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    assert_eq!(state.jobs[&binding.job_id].phase, RemoteCoordinatorJobPhase::Lost);
    assert!(state.jobs[&binding.job_id].resource_lease_id_blake3.is_none());
    Ok(())
}

fn write_remote_control_frame(writer: &mut impl Write, frame: &RemoteFrame) -> Result<(), String> {
    write_remote_frame(&mut *writer, frame)?;
    writer.flush().map_err(|err| format!("flushing remote control frame: {err}"))
}

struct ProductionControlTransport<'a, W: Write>(&'a mut W);

impl<W: Write> crunch_remote_app::TransportPort for ProductionControlTransport<'_, W> {
    fn send(&mut self, payload: &[u8]) -> Result<u64, crunch_remote_app::PortError> {
        self.0.write_all(payload).map_err(|err| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Transport,
            reason: format!("writing remote frame: {err}"),
        })?;
        self.0.flush().map_err(|err| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Transport,
            reason: format!("flushing remote control frame: {err}"),
        })?;
        Ok(payload.len() as u64)
    }
}

fn write_remote_production_control_frame(
    writer: &mut impl Write,
    frame: &RemoteFrame,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<(), String> {
    let encoded = encode_remote_frame_zeroizing(frame)?;
    crunch_remote_app::send(session, &mut ProductionControlTransport(writer), &encoded)
        .map_err(remote_application_error)
}

/// The executor's failed observation closes the session to dependent effects;
/// its declared failure transition still reports the outcome to the client.
fn write_remote_production_failure_report(
    writer: &mut impl Write,
    error: RemoteProtocolErrorFrame,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<(), String> {
    let encoded = encode_remote_frame_zeroizing(&RemoteFrame::Error { error })?;
    crunch_remote_app::send_failure_report(session, &mut ProductionControlTransport(writer), &encoded)
        .map_err(remote_application_error)
}

fn read_expected_remote_frame(reader: &mut impl Read, expected: RemoteFrameKind) -> Result<RemoteFrame, String> {
    let frame = read_remote_frame(&mut *reader)?;
    if frame.kind() != expected {
        return Err(format!(
            "unexpected-remote-control-frame expected={} actual={}",
            expected.as_str(),
            frame.kind().as_str()
        ));
    }
    Ok(frame)
}

fn command_client_frames(
    command: &RemoteStdioCommand,
) -> Result<
    (
        RemoteHello,
        Option<RemoteTraceContext>,
        TicketAuthRequest,
        ConcreteBuildRequest,
        RemoteInputManifest,
    ),
    String,
> {
    let mut hello = None;
    let mut trace_context = None;
    let mut is_trace_frame_seen = false;
    let mut auth = None;
    let mut request = None;
    let mut input_manifest = None;
    for frame in &command.input_frames {
        match frame {
            RemoteFrame::Hello { hello: value } => hello = Some(value.clone()),
            RemoteFrame::TraceContext { context } => {
                is_trace_frame_seen = true;
                trace_context = context.clone();
            }
            RemoteFrame::AuthTicket { auth: value } => auth = Some(value.clone()),
            RemoteFrame::BuildRequest { request: value } => request = Some(value.clone()),
            RemoteFrame::InputManifest { manifest: value } => input_manifest = Some(value.clone()),
            _ => {}
        }
    }
    let hello = hello.ok_or_else(|| "remote-production-hello-frame-missing".to_string())?;
    let is_trace_negotiated = hello.capabilities.iter().any(|capability| capability == REMOTE_TRACE_CONTEXT_CAPABILITY);
    if is_trace_negotiated != is_trace_frame_seen {
        return Err("remote-production-trace-capability-frame-mismatch".to_string());
    }
    debug_assert_eq!(is_trace_negotiated, is_trace_frame_seen);
    debug_assert!(!hello.endpoint_id.is_empty());
    Ok((
        hello,
        trace_context,
        auth.ok_or_else(|| "remote-production-auth-frame-missing".to_string())?,
        request.ok_or_else(|| "remote-production-build-request-frame-missing".to_string())?,
        input_manifest.ok_or_else(|| "remote-production-input-manifest-frame-missing".to_string())?,
    ))
}

struct RemoteTransferSendInput<'a> {
    prepared: &'a crate::remote_transfer::PreparedRemoteTransfer,
    policy: RemoteTransferPolicy,
    direction: crate::remote_transfer::RemoteTransferDirection,
    demand_frame: RemoteTransferDemandFrame,
    interrupt_after_chunks: Option<u32>,
}

fn send_prepared_remote_transfer(
    reader: &mut impl Read,
    writer: &mut impl Write,
    input: RemoteTransferSendInput<'_>,
) -> Result<crate::remote_transfer::RemoteTransferShellReport, String> {
    send_prepared_remote_transfer_with_fence_validator(reader, writer, input, &mut || Ok(()))
}

fn send_prepared_remote_transfer_with_fence_validator(
    reader: &mut impl Read,
    writer: &mut impl Write,
    input: RemoteTransferSendInput<'_>,
    validate_fence: &mut impl FnMut() -> Result<(), String>,
) -> Result<crate::remote_transfer::RemoteTransferShellReport, String> {
    send_prepared_remote_transfer_with_observer(reader, writer, input, validate_fence, &mut |_| {})
}

fn send_prepared_remote_transfer_with_observer(
    reader: &mut impl Read,
    writer: &mut impl Write,
    input: RemoteTransferSendInput<'_>,
    validate_fence: &mut impl FnMut() -> Result<(), String>,
    observe: &mut impl FnMut(RemoteProductionTelemetryFact),
) -> Result<crate::remote_transfer::RemoteTransferShellReport, String> {
    let RemoteTransferSendInput {
        prepared,
        policy,
        direction,
        demand_frame,
        interrupt_after_chunks,
    } = input;
    if demand_frame.direction != direction
        || demand_frame.demand.scope != crunch_build::distributed::remote_transfer_scope(&prepared.manifest)
    {
        return Err("remote-transfer-demand-scope-mismatch".to_string());
    }
    let initial_transferred_bytes = demand_frame.sender_state.transferred_bytes;
    let demanded_chunks = u32::try_from(demand_frame.demand.missing_chunks.len())
        .map_err(|_| "remote-transfer-demand-count-overflow".to_string())?;
    if demanded_chunks > 0 {
        observe(RemoteProductionTelemetryFact::TransferDemand {
            chunks: demanded_chunks,
        });
    }
    if initial_transferred_bytes > 0 {
        observe(RemoteProductionTelemetryFact::TransferResumed {
            bytes: initial_transferred_bytes,
        });
    }
    let sender_state = send_demanded_remote_chunks(
        reader,
        writer,
        RemoteTransferChunkSendInput {
            prepared,
            policy,
            direction,
            demand: &demand_frame.demand,
            sender_state: demand_frame.sender_state,
            interrupt_after_chunks,
        },
        validate_fence,
        observe,
    )?;
    validate_fence()?;
    let complete = read_expected_remote_frame(reader, RemoteFrameKind::TransferComplete)?;
    let RemoteFrame::TransferComplete {
        direction: complete_direction,
        report,
    } = complete
    else {
        return Err("remote-transfer-complete-frame-invalid".to_string());
    };
    if complete_direction != direction || report.manifest_digest_blake3 != prepared.manifest.digest_blake3.as_str() {
        return Err("remote-transfer-completion-manifest-mismatch".to_string());
    }
    validate_fence()?;
    let completed_bytes = report.transferred_bytes.saturating_add(report.reused_bytes);
    if completed_bytes > 0 {
        observe(RemoteProductionTelemetryFact::TransferCompleted {
            bytes: completed_bytes,
            mode: RemoteTransferMode::Streaming,
        });
    }
    assert!(sender_state.in_flight.is_empty());
    assert!(report.transferred_bytes >= initial_transferred_bytes);
    Ok(report)
}

struct RemoteTransferChunkSendInput<'a> {
    prepared: &'a crate::remote_transfer::PreparedRemoteTransfer,
    policy: RemoteTransferPolicy,
    direction: crate::remote_transfer::RemoteTransferDirection,
    demand: &'a RemoteTransferDemand,
    sender_state: RemoteTransferCreditState,
    interrupt_after_chunks: Option<u32>,
}

fn send_demanded_remote_chunks(
    reader: &mut impl Read,
    writer: &mut impl Write,
    input: RemoteTransferChunkSendInput<'_>,
    validate_fence: &mut impl FnMut() -> Result<(), String>,
    observe: &mut impl FnMut(RemoteProductionTelemetryFact),
) -> Result<RemoteTransferCreditState, String> {
    let mut sender_state = input.sender_state;
    let mut sent_chunks = 0_u32;
    for missing in &input.demand.missing_chunks {
        let frame = read_expected_remote_frame(reader, RemoteFrameKind::TransferCredit)?;
        let RemoteFrame::TransferCredit { transfer } = frame else {
            return Err("remote-transfer-credit-frame-invalid".to_string());
        };
        if transfer.direction != input.direction || transfer.missing != *missing {
            observe(RemoteProductionTelemetryFact::TransferCutoff { accepted: false });
            return Err("remote-transfer-credit-demand-mismatch".to_string());
        }
        validate_fence()?;
        let credit_bytes = transfer.grant.bytes;
        let reserved = match crate::remote_transfer::write_remote_transfer_data_chunk(
            &mut *writer,
            input.prepared,
            input.policy,
            input.demand,
            &sender_state,
            transfer.grant,
            missing,
        ) {
            Ok(reserved) => reserved,
            Err(reason) => {
                observe(RemoteProductionTelemetryFact::TransferCutoff { accepted: false });
                return Err(reason);
            }
        };
        if credit_bytes > 0 {
            observe(RemoteProductionTelemetryFact::TransferCredit { bytes: credit_bytes });
        }
        let acknowledgement_frame = read_expected_remote_frame(reader, RemoteFrameKind::TransferAcknowledgement)?;
        let RemoteFrame::TransferAcknowledgement {
            direction: acknowledgement_direction,
            acknowledgement,
        } = acknowledgement_frame
        else {
            return Err("remote-transfer-acknowledgement-frame-invalid".to_string());
        };
        if acknowledgement_direction != input.direction {
            return Err("remote-transfer-acknowledgement-direction-mismatch".to_string());
        }
        let progress_step = reserved
            .last_progress_step
            .checked_add(1)
            .ok_or_else(|| RemoteTransferReasonCode::ArithmeticOverflow.as_str().to_string())?;
        sender_state = acknowledge_remote_transfer_chunk(
            input.policy,
            &input.demand.scope,
            &reserved,
            RemoteTransferAcknowledgementFacts {
                acknowledgement: &acknowledgement,
                observed_digest_blake3: &missing.chunk.digest_blake3,
                progress_step,
            },
        )
        .map_err(|reason| reason.as_str().to_string())?;
        sent_chunks =
            sent_chunks.checked_add(1).ok_or_else(|| "remote-transfer-sent-chunk-count-overflow".to_string())?;
        if input.interrupt_after_chunks.is_some_and(|limit| sent_chunks >= limit) {
            return Err("remote-production-input-transfer-interrupted-after-checkpoint".to_string());
        }
    }
    debug_assert!(sender_state.in_flight.is_empty());
    if let Ok(demanded_chunk_count) = u32::try_from(input.demand.missing_chunks.len()) {
        debug_assert!(sent_chunks <= demanded_chunk_count);
    }
    Ok(sender_state)
}

struct RemoteTransferReceiveInput<'a> {
    direction: crate::remote_transfer::RemoteTransferDirection,
    state_dir: Option<&'a Path>,
    attempt: Option<&'a RemoteProductionAttemptBinding>,
    interrupt_after_chunks: Option<u32>,
}

fn receive_remote_transfer_interactively(
    reader: &mut impl Read,
    writer: &mut impl Write,
    session: &mut crate::remote_transfer::RemoteTransferReceiveSession,
    input: RemoteTransferReceiveInput<'_>,
) -> Result<Option<crate::remote_transfer::RemoteTransferShellReport>, String> {
    let RemoteTransferReceiveInput {
        direction,
        state_dir,
        attempt,
        interrupt_after_chunks,
    } = input;
    let mut validate_fence = || {
        if let (Some(state_dir), Some(attempt)) = (state_dir, attempt) {
            validate_current_production_attempt_if_known(state_dir, attempt)?;
        }
        Ok(())
    };
    let transfer_result = receive_remote_transfer_interactively_with_fence_validator(
        reader,
        writer,
        session,
        RemoteTransferReceiveInput {
            direction,
            state_dir,
            attempt,
            interrupt_after_chunks,
        },
        &mut validate_fence,
    );
    let sender_state = session.sender_credit_state();
    debug_assert!(sender_state.in_flight.is_empty());
    debug_assert_eq!(sender_state.granted_chunks_remaining, 0);
    transfer_result
}

fn receive_remote_transfer_interactively_with_fence_validator(
    reader: &mut impl Read,
    writer: &mut impl Write,
    session: &mut crate::remote_transfer::RemoteTransferReceiveSession,
    input: RemoteTransferReceiveInput<'_>,
    validate_fence: &mut impl FnMut() -> Result<(), String>,
) -> Result<Option<crate::remote_transfer::RemoteTransferShellReport>, String> {
    let demand = RemoteTransferDemandFrame {
        direction: input.direction,
        demand: session.demand().clone(),
        sender_state: session.sender_credit_state(),
    };
    write_remote_control_frame(writer, &RemoteFrame::TransferDemand {
        transfer: demand.clone(),
    })?;
    let missing_chunks = session.demand().missing_chunks.clone();
    let mut received_chunks = 0_u32;
    for missing in &missing_chunks {
        validate_fence()?;
        let grant = session.credit_for_chunk(missing)?;
        write_remote_control_frame(writer, &RemoteFrame::TransferCredit {
            transfer: RemoteTransferCreditFrame {
                direction: input.direction,
                missing: missing.clone(),
                grant,
            },
        })?;
        let acknowledgement = session.receive_chunk(&mut *reader)?;
        if let Err(reason) = validate_fence() {
            session.invalidate_fenced_progress().map_err(|invalidation| {
                format!("{reason}; remote-transfer-fence-invalidation-failed: {invalidation}")
            })?;
            return Err(reason);
        }
        received_chunks = received_chunks
            .checked_add(1)
            .ok_or_else(|| "remote-transfer-received-chunk-count-overflow".to_string())?;
        if input.interrupt_after_chunks.is_some_and(|limit| received_chunks >= limit) {
            return Err("remote-production-transfer-interrupted-after-checkpoint".to_string());
        }
        write_remote_control_frame(writer, &RemoteFrame::TransferAcknowledgement {
            direction: input.direction,
            acknowledgement,
        })?;
    }
    if let Ok(missing_chunk_count) = u32::try_from(missing_chunks.len()) {
        debug_assert!(received_chunks <= missing_chunk_count);
    }
    debug_assert_eq!(session.demand().scope, demand.demand.scope);
    Ok(None)
}

fn record_production_fact(
    telemetry: &mut RemoteTelemetryBuffer,
    policy: RemoteTelemetryPolicy,
    fact: RemoteProductionTelemetryFact,
) {
    *telemetry = record_remote_production_telemetry(telemetry, fact, policy);
    if let Ok(event_capacity) = usize::try_from(policy.event_capacity) {
        debug_assert!(telemetry.events.len() <= event_capacity);
    }
    if let Ok(event_count) = u64::try_from(telemetry.events.len()) {
        debug_assert!(telemetry.accepted_events >= event_count);
    }
}

fn record_transfer_demand_and_resume(
    telemetry: &mut RemoteTelemetryBuffer,
    policy: RemoteTelemetryPolicy,
    demand: &RemoteTransferDemandFrame,
) {
    let Ok(chunks) = u32::try_from(demand.demand.missing_chunks.len()) else {
        debug_assert!(u32::try_from(demand.demand.missing_chunks.len()).is_err());
        return;
    };
    if chunks > 0 {
        record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferDemand { chunks });
        let Some(bytes) = demand
            .demand
            .missing_chunks
            .iter()
            .try_fold(0_u64, |total, chunk| total.checked_add(u64::from(chunk.chunk.size_bytes)))
        else {
            debug_assert!(!demand.demand.missing_chunks.is_empty());
            return;
        };
        if bytes > 0 {
            record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferCredit { bytes });
        }
    }
    if demand.sender_state.transferred_bytes > 0 {
        record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferResumed {
            bytes: demand.sender_state.transferred_bytes,
        });
    }
    if let Ok(chunk_count) = usize::try_from(chunks) {
        debug_assert_eq!(chunk_count, demand.demand.missing_chunks.len());
    }
}

fn record_transfer_demand_and_resume_from_session(
    telemetry: &mut RemoteTelemetryBuffer,
    policy: RemoteTelemetryPolicy,
    session: &crate::remote_transfer::RemoteTransferReceiveSession,
    direction: crate::remote_transfer::RemoteTransferDirection,
) {
    let demand = RemoteTransferDemandFrame {
        direction,
        demand: session.demand().clone(),
        sender_state: session.sender_credit_state(),
    };
    record_transfer_demand_and_resume(telemetry, policy, &demand);
}

fn record_transfer_completion(
    telemetry: &mut RemoteTelemetryBuffer,
    policy: RemoteTelemetryPolicy,
    report: &crate::remote_transfer::RemoteTransferShellReport,
    mode: RemoteTransferMode,
    fallback_reason: Option<&str>,
) {
    let bytes = report.transferred_bytes.saturating_add(report.reused_bytes);
    if report.disposition == crate::remote_transfer::RemoteTransferShellDisposition::AlreadyPresent {
        record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferCutoff { accepted: true });
    }
    if bytes > 0 {
        record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferCompleted { bytes, mode });
        if fallback_reason.is_some() {
            record_production_fact(telemetry, policy, RemoteProductionTelemetryFact::TransferFallback { bytes });
        }
    }
    debug_assert!(fallback_reason.is_none() || mode != RemoteTransferMode::Streaming);
    debug_assert!(report.transferred_bytes <= bytes);
}

struct RemoteProductionClientIo<'a> {
    stdin: &'a mut std::process::ChildStdin,
    stdout: &'a mut std::process::ChildStdout,
}

struct RemoteProductionClientContext<'a> {
    production: &'a RemoteProductionTransferClient,
    request: &'a ConcreteBuildRequest,
    attempt: &'a RemoteProductionAttemptBinding,
    auth: &'a TicketAuthRequest,
    policy: RemoteTransferPolicy,
}

struct RemoteProductionClientProgress {
    frames: Vec<RemoteFrame>,
    telemetry: RemoteTelemetryBuffer,
    trace_context_health: Option<RemoteTraceContextHealth>,
}

fn run_remote_production_client_protocol(
    mut stdin: std::process::ChildStdin,
    mut stdout: std::process::ChildStdout,
    command: RemoteStdioCommand,
    production: RemoteProductionTransferClient,
) -> Result<RemoteStdioTranscript, String> {
    let (hello, trace_context, auth, request, input_manifest) = command_client_frames(&command)?;
    let attempt = request.production_attempt.as_ref().ok_or_else(|| "remote-production-attempt-missing".to_string())?;
    let policy = request.transfer_policy.ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    if policy != production.transfer_policy {
        return Err("remote-production-transfer-policy-mismatch".to_string());
    }
    let context = RemoteProductionClientContext {
        production: &production,
        request: &request,
        attempt,
        auth: &auth,
        policy,
    };
    let mut effect_session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &request.request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &attempt.job_id,
            attempt_id: &attempt.attempt_id,
            fence_generation: attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::ClientProtocol,
    )
    .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let (progress, streaming_output) = {
        let mut io = RemoteProductionClientIo {
            stdin: &mut stdin,
            stdout: &mut stdout,
        };
        let mut progress = open_remote_production_client(
            &mut io,
            &context,
            hello,
            trace_context,
            input_manifest,
            &mut effect_session,
        )?;
        let streaming_output = receive_remote_production_output(&mut io, &context, &mut progress, &mut effect_session)?;
        (progress, streaming_output)
    };
    drop(stdin);
    let transcript = RemoteStdioTranscript {
        binding: command.binding,
        frames: progress.frames,
        stderr_summary: String::new(),
        telemetry: progress.telemetry,
        streaming_output: Some(streaming_output),
        trace_context_health: progress.trace_context_health,
    };
    debug_assert_eq!(transcript.binding, command.binding);
    debug_assert!(transcript.streaming_output.is_some());
    Ok(transcript)
}

fn open_remote_production_client(
    io: &mut RemoteProductionClientIo<'_>,
    context: &RemoteProductionClientContext<'_>,
    hello: RemoteHello,
    trace_context: Option<RemoteTraceContext>,
    input_manifest: RemoteInputManifest,
    effect_session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<RemoteProductionClientProgress, String> {
    validate_current_production_attempt(&context.production.state_dir, context.attempt)?;
    let is_trace_negotiated = hello.capabilities.iter().any(|capability| capability == REMOTE_TRACE_CONTEXT_CAPABILITY);
    write_remote_production_control_frame(&mut io.stdin, &RemoteFrame::Hello { hello }, effect_session)?;
    if is_trace_negotiated {
        write_remote_production_control_frame(
            &mut io.stdin,
            &RemoteFrame::TraceContext { context: trace_context },
            effect_session,
        )?;
    }
    write_remote_production_control_frame(
        &mut io.stdin,
        &RemoteFrame::AuthTicket {
            auth: context.auth.clone(),
        },
        effect_session,
    )?;
    write_remote_production_control_frame(
        &mut io.stdin,
        &RemoteFrame::BuildRequest {
            request: context.request.clone(),
        },
        effect_session,
    )?;
    write_remote_production_control_frame(
        &mut io.stdin,
        &RemoteFrame::InputManifest {
            manifest: input_manifest,
        },
        effect_session,
    )?;
    let auth_ok = read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::AuthOk)?;
    let mut progress = RemoteProductionClientProgress {
        frames: Vec::with_capacity(MAX_REMOTE_STDIO_FRAME_COUNT),
        telemetry: empty_remote_telemetry_buffer(),
        trace_context_health: None,
    };
    progress.frames.push(auth_ok);
    if is_trace_negotiated {
        let acknowledgement_frame = read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::TraceContextAck)?;
        let health = match &acknowledgement_frame {
            RemoteFrame::TraceContextAck { acknowledgement } => acknowledgement.health.clone(),
            _ => return Err("remote-trace-context-ack-frame-invalid".to_string()),
        };
        progress.frames.push(acknowledgement_frame);
        progress.trace_context_health = Some(health);
    }
    progress.frames.push(read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::MissingInputs)?);
    send_remote_production_inputs(io, context, &mut progress, effect_session)?;
    debug_assert!(progress.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    debug_assert_eq!(progress.trace_context_health.is_some(), is_trace_negotiated);
    Ok(progress)
}

struct ProductionClientInputTransferPort<'a> {
    reader: &'a mut std::process::ChildStdout,
    writer: &'a mut std::process::ChildStdin,
    request_id: &'a str,
    prepared: &'a crate::remote_transfer::PreparedRemoteTransfer,
    state_dir: &'a Path,
    attempt: &'a RemoteProductionAttemptBinding,
    telemetry: &'a mut RemoteTelemetryBuffer,
    telemetry_policy: RemoteTelemetryPolicy,
    policy: RemoteTransferPolicy,
    interrupt_after_chunks: Option<u32>,
    demand: RemoteTransferDemandFrame,
    completed: Option<crate::remote_transfer::RemoteTransferShellReport>,
}

impl crunch_remote_app::InputTransferPort for ProductionClientInputTransferPort<'_> {
    fn receive(&mut self, request_id: &str, bytes_max: u64) -> Result<u64, crunch_remote_app::PortError> {
        if request_id != self.request_id
            || bytes_max != self.prepared.manifest.total_bytes
            || self.prepared.manifest.manifest.job_id != self.attempt.job_id
            || self.prepared.manifest.manifest.attempt_id != self.attempt.attempt_id
            || self.prepared.manifest.manifest.fence_generation != self.attempt.fence_generation
        {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::InputTransfer,
                reason: "remote-input-transfer-command-binding-mismatch".to_string(),
            });
        }
        let mut validate_upload_fence = || validate_current_production_attempt(self.state_dir, self.attempt);
        let mut observe = |fact| record_production_fact(&mut *self.telemetry, self.telemetry_policy, fact);
        let report = send_prepared_remote_transfer_with_observer(
            &mut *self.reader,
            &mut *self.writer,
            RemoteTransferSendInput {
                prepared: self.prepared,
                policy: self.policy,
                direction: crate::remote_transfer::RemoteTransferDirection::Upload,
                demand_frame: self.demand.clone(),
                interrupt_after_chunks: self.interrupt_after_chunks,
            },
            &mut validate_upload_fence,
            &mut observe,
        )
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::InputTransfer,
            reason,
        })?;
        if !matches!(
            report.disposition,
            crate::remote_transfer::RemoteTransferShellDisposition::Completed
                | crate::remote_transfer::RemoteTransferShellDisposition::AlreadyPresent
        ) || report.output_admission_claimed
        {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::InputTransfer,
                reason: "remote-input-transfer-incomplete".to_string(),
            });
        }
        let bytes = report.transferred_bytes;
        self.completed = Some(report);
        Ok(bytes)
    }
}

fn send_remote_production_inputs(
    io: &mut RemoteProductionClientIo<'_>,
    context: &RemoteProductionClientContext<'_>,
    progress: &mut RemoteProductionClientProgress,
    effect_session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<(), String> {
    let Some(input_transfer) = context.production.input_transfer.as_ref() else {
        if context.request.input_refs.is_empty() {
            return Ok(());
        }
        return Err("remote-production-input-transfer-missing".to_string());
    };
    let transfer_frame = RemoteTransferManifestFrame {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        manifest: input_transfer.manifest.manifest.clone(),
        manifest_digest_blake3: input_transfer.manifest.digest_blake3.clone(),
        actual_mode: RemoteTransferMode::Streaming,
        fallback_reason: None,
    };
    write_remote_production_control_frame(
        &mut io.stdin,
        &RemoteFrame::TransferManifest {
            transfer: transfer_frame,
        },
        effect_session,
    )?;
    let demand_frame = read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::TransferDemand)?;
    let demand = match demand_frame {
        RemoteFrame::TransferDemand { transfer } => transfer,
        _ => return Err("remote-transfer-demand-frame-invalid".to_string()),
    };
    let mut port = ProductionClientInputTransferPort {
        reader: io.stdout,
        writer: io.stdin,
        request_id: &context.request.request_id,
        prepared: input_transfer,
        state_dir: &context.production.state_dir,
        attempt: context.attempt,
        telemetry: &mut progress.telemetry,
        telemetry_policy: context.production.telemetry_policy,
        policy: context.policy,
        interrupt_after_chunks: context.production.interrupt_after_input_chunks,
        demand,
        completed: None,
    };
    crunch_remote_app::receive_inputs(
        effect_session,
        &mut port,
        &context.request.request_id,
        crunch_remote_app::TransferEffectLimits {
            bytes_max: input_transfer.manifest.total_bytes,
            time_secs_max: context.request.build_time_limit_secs,
        },
    )
    .map_err(remote_application_error)?;
    let complete = port.completed.take().ok_or_else(|| "remote-input-transfer-verified-receipt-missing".to_string())?;
    progress.frames.push(RemoteFrame::TransferComplete {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        report: complete,
    });
    debug_assert!(!progress.frames.is_empty());
    debug_assert!(progress.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    Ok(())
}

fn receive_remote_production_output(
    io: &mut RemoteProductionClientIo<'_>,
    context: &RemoteProductionClientContext<'_>,
    progress: &mut RemoteProductionClientProgress,
    effect_session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<RemoteStreamingOutputReceipt, String> {
    progress.frames.push(read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::BuildQueued)?);
    progress.frames.push(read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::BuildStarted)?);
    let telemetry_policy = context.production.telemetry_policy;
    record_production_fact(&mut progress.telemetry, telemetry_policy, RemoteProductionTelemetryFact::ExecutionStarted);
    let finished_frame = read_remote_frame(&mut io.stdout)?;
    if let RemoteFrame::Error { error } = &finished_frame {
        // Unauthenticated usage is never recorded, and it cannot turn the
        // worker's execution failure into a different failure.
        let usage_recorded = match &error.usage {
            Some(report) => gateway::record_failed_usage(
                &context.production.state_dir,
                context.attempt,
                &context.request.request_id,
                report,
                &context.production.trusted_output_keys,
            ),
            None => Ok(()),
        };
        // Only the worker's validated debug reference is relayed from the frame.
        let worker_debug = crate::remote_failure_debug::parse_remote_worker_failure_debug_report(&error.message)
            .map_or_else(String::new, |reference| reference.render_fields());
        return Err(match usage_recorded {
            Ok(()) => format!("remote-worker-execution-failed{worker_debug}"),
            Err(reason) => format!("remote-worker-execution-failed{worker_debug}; failed-usage-unrecorded={reason}"),
        });
    }
    let result = match &finished_frame {
        RemoteFrame::BuildFinished { result } => result.clone(),
        _ => return Err("remote-build-finished-frame-invalid".to_string()),
    };
    prevalidate_remote_streaming_output_metadata(context.request, &context.production.trusted_output_keys, &result)?;
    record_production_fact(
        &mut progress.telemetry,
        telemetry_policy,
        RemoteProductionTelemetryFact::ExecutionCompleted,
    );
    progress.frames.push(finished_frame);
    let manifest_frame = read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::TransferManifest)?;
    let output_transfer = match &manifest_frame {
        RemoteFrame::TransferManifest { transfer } => transfer.clone(),
        _ => return Err("remote-transfer-manifest-frame-invalid".to_string()),
    };
    validate_output_transfer_manifest_frame(context.request, &result, &output_transfer, context.policy)?;
    progress.frames.push(manifest_frame);
    let receipt = receive_remote_production_output_transfer(io, context, progress, &output_transfer, effect_session)?;
    progress
        .frames
        .push(read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::OutputTransferDone)?);
    progress.frames.push(read_expected_remote_frame(&mut io.stdout, RemoteFrameKind::Done)?);
    debug_assert!(progress.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    debug_assert!(is_blake3_hex_digest(receipt.manifest_digest_blake3.as_str()));
    Ok(receipt)
}

struct ProductionClientOutputTransferPort<'a, 'request> {
    reader: &'a mut std::process::ChildStdout,
    writer: &'a mut std::process::ChildStdin,
    context: &'a RemoteProductionClientContext<'request>,
    progress: &'a mut RemoteProductionClientProgress,
    output_transfer: &'a RemoteTransferManifestFrame,
    verified: Option<(RemoteStreamingOutputReceipt, crate::remote_transfer::RemoteTransferShellReport)>,
}

impl crunch_remote_app::OutputTransferPort for ProductionClientOutputTransferPort<'_, '_> {
    fn transfer(
        &mut self,
        request_id: &str,
        bytes_max: u64,
    ) -> Result<crunch_remote_app::OutputTransferFacts, crunch_remote_app::PortError> {
        if request_id != self.context.request.request_id || bytes_max != self.context.policy.total_bytes_max {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::OutputTransfer,
                reason: "remote-output-transfer-command-binding-mismatch".to_string(),
            });
        }
        let (receipt, report) = receive_remote_production_output_transfer_runtime(
            &mut RemoteProductionClientIo {
                stdin: &mut *self.writer,
                stdout: &mut *self.reader,
            },
            self.context,
            &mut *self.progress,
            self.output_transfer,
        )
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::OutputTransfer,
            reason,
        })?;
        let facts = crunch_remote_app::OutputTransferFacts {
            transferred_bytes: report.transferred_bytes,
            reused_bytes: report.reused_bytes,
        };
        self.verified = Some((receipt, report));
        Ok(facts)
    }
}

fn receive_remote_production_output_transfer(
    io: &mut RemoteProductionClientIo<'_>,
    context: &RemoteProductionClientContext<'_>,
    progress: &mut RemoteProductionClientProgress,
    output_transfer: &RemoteTransferManifestFrame,
    effect_session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<RemoteStreamingOutputReceipt, String> {
    let mut port = ProductionClientOutputTransferPort {
        reader: io.stdout,
        writer: io.stdin,
        context,
        progress,
        output_transfer,
        verified: None,
    };
    crunch_remote_app::transfer_outputs(
        effect_session,
        &mut port,
        &context.request.request_id,
        crunch_remote_app::TransferEffectLimits {
            bytes_max: context.policy.total_bytes_max,
            time_secs_max: context.request.build_time_limit_secs,
        },
    )
    .map_err(remote_application_error)?;
    let (receipt, report) =
        port.verified.take().ok_or_else(|| "remote-output-transfer-verified-receipt-missing".to_string())?;
    write_remote_production_control_frame(
        &mut io.stdin,
        &RemoteFrame::TransferComplete {
            direction: crate::remote_transfer::RemoteTransferDirection::Download,
            report,
        },
        effect_session,
    )?;
    Ok(receipt)
}

fn receive_remote_production_output_transfer_runtime(
    io: &mut RemoteProductionClientIo<'_>,
    context: &RemoteProductionClientContext<'_>,
    progress: &mut RemoteProductionClientProgress,
    output_transfer: &RemoteTransferManifestFrame,
) -> Result<(RemoteStreamingOutputReceipt, crate::remote_transfer::RemoteTransferShellReport), String> {
    validate_current_production_attempt(&context.production.state_dir, context.attempt)?;
    let canonical = canonicalize_remote_transfer_manifest(output_transfer.manifest.clone(), context.policy)
        .map_err(|reason| reason.as_str().to_string())?;
    let receiver_root = crate::remote_transfer::remote_transfer_receiver_root(
        &context.production.state_dir,
        &canonical.manifest.session_id,
    );
    let lease_expires_unix_s = context
        .auth
        .now_unix_s
        .checked_add(REMOTE_TRANSFER_LEASE_DURATION_SECS)
        .ok_or_else(|| "remote-transfer-lease-expiry-overflow".to_string())?;
    let mut session = crate::remote_transfer::begin_remote_transfer_receive(
        output_transfer.manifest.clone(),
        &output_transfer.manifest_digest_blake3,
        context.policy,
        &context.production.state_dir,
        &receiver_root,
        crate::remote_transfer::RemoteTransferRunOptions {
            direction: crate::remote_transfer::RemoteTransferDirection::Download,
            interrupt_after_chunks: None,
            now_unix_s: context.auth.now_unix_s,
            lease_expires_unix_s,
            admission: crate::remote_transfer::RemoteTransferAdmissionFacts {
                required_closure_metadata_verified: true,
                path_info_admitted: true,
            },
        },
    )?;
    let telemetry_policy = context.production.telemetry_policy;
    record_transfer_demand_and_resume_from_session(
        &mut progress.telemetry,
        telemetry_policy,
        &session,
        crate::remote_transfer::RemoteTransferDirection::Download,
    );
    receive_remote_transfer_interactively(&mut io.stdout, &mut io.stdin, &mut session, RemoteTransferReceiveInput {
        direction: crate::remote_transfer::RemoteTransferDirection::Download,
        state_dir: Some(&context.production.state_dir),
        attempt: Some(context.attempt),
        interrupt_after_chunks: context.production.interrupt_after_output_chunks,
    })?;
    let report = finish_remote_production_output_transfer(context, progress, output_transfer, session)?;
    let receipt = RemoteStreamingOutputReceipt {
        manifest: output_transfer.manifest.clone(),
        manifest_digest_blake3: output_transfer.manifest_digest_blake3.clone(),
        receiver_root,
    };
    debug_assert!(receipt.receiver_root.is_absolute());
    debug_assert!(is_blake3_hex_digest(receipt.manifest_digest_blake3.as_str()));
    Ok((receipt, report))
}

fn finish_remote_production_output_transfer(
    context: &RemoteProductionClientContext<'_>,
    progress: &mut RemoteProductionClientProgress,
    output_transfer: &RemoteTransferManifestFrame,
    mut session: crate::remote_transfer::RemoteTransferReceiveSession,
) -> Result<crate::remote_transfer::RemoteTransferShellReport, String> {
    validate_current_production_attempt(&context.production.state_dir, context.attempt)?;
    let transfer_receipt = session.finish()?;
    if !matches!(
        transfer_receipt.disposition,
        crate::remote_transfer::RemoteTransferShellDisposition::Completed
            | crate::remote_transfer::RemoteTransferShellDisposition::AlreadyPresent
    ) || transfer_receipt.output_admission_claimed
    {
        return Err("remote-output-transfer-incomplete".to_string());
    }
    if let Err(reason) = validate_current_production_attempt(&context.production.state_dir, context.attempt) {
        session
            .invalidate_fenced_progress()
            .map_err(|invalidation| format!("{reason}; remote-transfer-fence-invalidation-failed: {invalidation}"))?;
        return Err(reason);
    }
    validate_current_production_attempt(&context.production.state_dir, context.attempt)?;
    record_transfer_completion(
        &mut progress.telemetry,
        context.production.telemetry_policy,
        &transfer_receipt,
        output_transfer.actual_mode,
        output_transfer.fallback_reason.as_deref(),
    );
    debug_assert_eq!(output_transfer.direction, crate::remote_transfer::RemoteTransferDirection::Download);
    debug_assert!(progress.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    Ok(transfer_receipt)
}

fn drain_bounded_pipe(mut reader: impl Read, retained_bytes_max: usize) -> Result<(Vec<u8>, bool), String> {
    const PIPE_DRAIN_BUFFER_BYTES: usize = 16_384;
    let mut retained = Vec::with_capacity(retained_bytes_max);
    let mut is_exceeded = false;
    let mut is_eof = false;
    let mut buffer = [0_u8; PIPE_DRAIN_BUFFER_BYTES];
    for _ in 0..MAX_REMOTE_STDIO_FRAME_COUNT {
        let read_bytes = reader.read(&mut buffer).map_err(|err| format!("draining child pipe: {err}"))?;
        if read_bytes == 0 {
            is_eof = true;
            break;
        }
        let remaining = retained_bytes_max.saturating_sub(retained.len());
        let retained_now = read_bytes.min(remaining);
        retained.extend_from_slice(&buffer[..retained_now]);
        is_exceeded |= retained_now < read_bytes;
    }
    if !is_eof {
        return Err("draining child pipe exceeded read bound".to_string());
    }
    assert!(retained.len() <= retained_bytes_max);
    if is_exceeded {
        assert_eq!(retained.len(), retained_bytes_max);
    }
    Ok((retained, is_exceeded))
}

#[cfg(unix)]
fn configure_remote_child_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: setpgid is async-signal-safe and touches only the child process.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == 0 {
                return Ok(());
            }
            Err(std::io::Error::last_os_error())
        });
    }
}

#[cfg(not(unix))]
fn configure_remote_child_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn terminate_remote_child_tree(child: &mut std::process::Child) -> Result<(), RunError> {
    let process_group = i32::try_from(child.id())
        .map_err(|_| RunError::Internal("stdio remote child pid does not fit process-group id".to_string()))?;
    let result = unsafe { libc::kill(-process_group, libc::SIGKILL) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(RunError::Internal(format!("killing stdio remote child process group: {error}")));
        }
    }
    child.wait().map_err(|error| RunError::Internal(format!("reaping stdio remote child: {error}")))?;
    assert!(child.try_wait().is_ok_and(|status| status.is_some()));
    assert!(process_group > 0);
    Ok(())
}

#[cfg(not(unix))]
fn terminate_remote_child_tree(child: &mut std::process::Child) -> Result<(), RunError> {
    child.kill().map_err(|error| RunError::Internal(format!("killing stdio remote child: {error}")))?;
    child.wait().map_err(|error| RunError::Internal(format!("reaping stdio remote child: {error}")))?;
    Ok(())
}

fn wait_for_remote_child_teardown(child: &mut std::process::Child) -> Result<std::process::ExitStatus, RunError> {
    let timeout_ms = REMOTE_CHILD_TEARDOWN_TIMEOUT_SECS
        .checked_mul(MILLISECONDS_PER_SECOND)
        .ok_or_else(|| RunError::Internal("stdio remote child teardown timeout overflow".to_string()))?;
    let poll_attempts = timeout_ms
        .checked_div(REMOTE_CHILD_POLL_INTERVAL_MS)
        .and_then(|attempts| attempts.checked_add(1))
        .ok_or_else(|| RunError::Internal("stdio remote child teardown poll bound invalid".to_string()))?;
    for _ in 0..poll_attempts {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| RunError::Internal(format!("polling stdio remote child teardown: {error}")))?
        {
            assert!(poll_attempts > 0);
            assert!(child.id() > 0);
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(REMOTE_CHILD_POLL_INTERVAL_MS));
    }
    terminate_remote_child_tree(child)?;
    Err(RunError::Internal(format!(
        "stdio remote child teardown timed out after {REMOTE_CHILD_TEARDOWN_TIMEOUT_SECS} seconds phase={:?}",
        RemoteFailurePhase::TransportSetup
    )))
}

fn run_production_stdio_remote_child(
    mut child: std::process::Child,
    command: &RemoteStdioCommand,
    production: &RemoteProductionTransferClient,
) -> Result<RemoteStdioTranscript, RunError> {
    debug_assert!(command.timeout_secs > 0);
    debug_assert!(command.timeout_secs <= MAX_REMOTE_BUILD_TIME_SECS);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| RunError::Internal("stdio remote child stdin missing".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunError::Internal("stdio remote child stdout missing".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RunError::Internal("stdio remote child stderr missing".to_string()))?;
    let (protocol_tx, protocol_rx) = std::sync::mpsc::sync_channel(1);
    let command_owned = command.clone();
    let production_owned = production.clone();
    thread::spawn(move || {
        let result = run_remote_production_client_protocol(stdin, stdout, command_owned, production_owned);
        let _delivery_result = protocol_tx.send(result);
    });
    let (stderr_tx, stderr_rx) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        let _delivery_result = stderr_tx.send(drain_bounded_pipe(stderr, MAX_REMOTE_STDIO_STDERR_BYTES));
    });
    let protocol_deadline = std::time::Instant::now() + Duration::from_secs(command.timeout_secs);
    let protocol_result = loop {
        let cancel = match gateway::local_cancel_requested(command) {
            Ok(cancel) => cancel,
            Err(error) => {
                terminate_remote_child_tree(&mut child)?;
                return Err(error);
            }
        };
        if cancel {
            terminate_remote_child_tree(&mut child)?;
            gateway::confirm_local_teardown(command)?;
            return Err(RunError::Internal("gateway-attempt-cancelled-after-teardown".into()));
        }
        if std::time::Instant::now() >= protocol_deadline {
            terminate_remote_child_tree(&mut child)?;
            return Err(RunError::Internal(format!(
                "stdio remote child timed out after {} seconds phase={:?}",
                command.timeout_secs,
                RemoteFailurePhase::TransportSetup
            )));
        }
        match protocol_rx.recv_timeout(Duration::from_millis(REMOTE_CHILD_POLL_INTERVAL_MS)) {
            Ok(result) => break result,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break Err("remote-production-protocol-thread-disconnected".to_string());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let status = if protocol_result.is_err() {
        terminate_remote_child_tree(&mut child)?;
        None
    } else {
        Some(wait_for_remote_child_teardown(&mut child)?)
    };
    let teardown_timeout_secs = Duration::from_secs(REMOTE_CHILD_TEARDOWN_TIMEOUT_SECS);
    let (stderr, stderr_exceeded) = stderr_rx
        .recv_timeout(teardown_timeout_secs)
        .map_err(|_| RunError::Internal("stdio remote child stderr teardown timed out".to_string()))?
        .map_err(RunError::Internal)?;
    if let Some(status) = status
        && !status.success()
    {
        return Err(RunError::Internal(format!(
            "stdio remote child exited {status} phase={:?}; stderr={}",
            RemoteFailurePhase::TransportSetup,
            bounded_stderr_summary(&stderr)
        )));
    }
    finalize_remote_child_transcript(protocol_result, stderr, stderr_exceeded, command.binding)
}

fn finalize_remote_child_transcript(
    protocol_result: Result<RemoteStdioTranscript, String>,
    stderr: Vec<u8>,
    is_stderr_exceeded: bool,
    binding: RemoteTransportBinding,
) -> Result<RemoteStdioTranscript, RunError> {
    let mut transcript = protocol_result.map_err(|reason| {
        RunError::Internal(format!(
            "stdio remote child failed phase={:?}: {reason}; stderr={}",
            RemoteFailurePhase::TransportSetup,
            bounded_stderr_summary(&stderr)
        ))
    })?;
    if is_stderr_exceeded {
        transcript.stderr_summary = format!("{}{}", String::from_utf8_lossy(&stderr), STDERR_TRUNCATION_MARKER);
    } else {
        transcript.stderr_summary = String::from_utf8_lossy(&stderr).to_string();
    }
    let stderr_summary_limit_bytes = MAX_REMOTE_STDIO_STDERR_BYTES
        .checked_add(STDERR_TRUNCATION_MARKER.len())
        .ok_or_else(|| RunError::Internal("stdio stderr summary limit overflow".to_string()))?;
    debug_assert_eq!(transcript.binding, binding);
    debug_assert!(transcript.stderr_summary.len() <= stderr_summary_limit_bytes);
    Ok(transcript)
}

struct ProductionClientExchangePort<'a> {
    command: &'a RemoteStdioCommand,
    transcript: Option<RemoteStdioTranscript>,
    kill: Option<RemoteChildKillSlot>,
}

impl crunch_remote_app::ClientExchangePort for ProductionClientExchangePort<'_> {
    fn exchange<'a>(
        &mut self,
        exchange: crunch_remote_app::ClientExchangeCommand<'a>,
    ) -> Result<crunch_remote_app::ClientExchangeFacts<'a>, crunch_remote_app::PortError> {
        let run = || -> Result<RemoteStdioTranscript, String> {
            if exchange.timeout_secs != self.command.timeout_secs
                || exchange.frames_max != u32::try_from(MAX_REMOTE_STDIO_FRAME_COUNT).unwrap_or(u32::MAX)
            {
                return Err("remote-transport-exchange-command-limits-mismatch".to_string());
            }
            let request = self.command.input_frames.iter().find_map(|frame| match frame {
                RemoteFrame::BuildRequest { request } => Some(request),
                _ => None,
            });
            if let Some(request) = request {
                if request.request_id != exchange.request_id {
                    return Err("remote-transport-exchange-request-mismatch".to_string());
                }
                if self.command.production_transfer.is_some() && request.production_attempt.is_none() {
                    return Err("remote-transport-exchange-production-attempt-missing".to_string());
                }
                if let Some(attempt) = request.production_attempt.as_ref()
                    && (attempt.job_id != *exchange.job_id
                        || attempt.attempt_id != *exchange.attempt_id
                        || attempt.fence_generation != exchange.fence_generation)
                {
                    return Err("remote-transport-exchange-attempt-fence-mismatch".to_string());
                }
            } else if self.command.production_transfer.is_some() {
                return Err("remote-transport-exchange-production-request-missing".to_string());
            }
            let transcript =
                run_stdio_remote_child_physical(self.command, self.kill.as_ref()).map_err(|error| error.to_string())?;
            if let Some(streaming) = transcript.streaming_output.as_ref() {
                let manifest = &streaming.manifest;
                if manifest.job_id != *exchange.job_id
                    || manifest.attempt_id != *exchange.attempt_id
                    || manifest.fence_generation != exchange.fence_generation
                {
                    return Err("remote-transport-exchange-receipt-fence-mismatch".to_string());
                }
                let (result, _) = extract_streaming_output_frames(&transcript.frames, exchange.request_id)?;
                if result.request_id != exchange.request_id {
                    return Err("remote-transport-exchange-result-request-mismatch".to_string());
                }
            } else if self.command.production_transfer.is_some() {
                return Err("remote-transport-exchange-streaming-receipt-missing".to_string());
            }
            Ok(transcript)
        };
        let transcript = run().map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Transport,
            reason,
        })?;
        let final_receipt_received = matches!(
            transcript.frames.last(),
            Some(RemoteFrame::Done { request_id }) if request_id == exchange.request_id
        );
        let received_frames = u32::try_from(transcript.frames.len()).map_err(|_| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Transport,
            reason: "remote-transport-exchange-frame-count-overflow".to_string(),
        })?;
        self.transcript = Some(transcript);
        Ok(crunch_remote_app::ClientExchangeFacts {
            request_id: exchange.request_id,
            job_id: exchange.job_id,
            attempt_id: exchange.attempt_id,
            fence_generation: exchange.fence_generation,
            received_frames,
            final_receipt_received,
            child_exit_success: true,
        })
    }
}

/// Shared slot where a transport runner publishes its child pid so an operator
/// cancellation can terminate the process group.
pub type RemoteChildKillSlot = std::sync::Arc<std::sync::Mutex<Option<i32>>>;

fn register_remote_child_pid(kill: Option<&RemoteChildKillSlot>, child: &std::process::Child) {
    if let Some(slot) = kill {
        let pid = i32::try_from(child.id()).ok();
        if let Ok(mut current) = slot.lock() {
            *current = pid;
        }
    }
}

fn clear_remote_child_pid(kill: Option<&RemoteChildKillSlot>) {
    if let Some(slot) = kill
        && let Ok(mut current) = slot.lock()
    {
        *current = None;
    }
}

pub fn run_stdio_remote_child(
    command: &RemoteStdioCommand,
    request_id: &str,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<RemoteStdioTranscript, RunError> {
    run_stdio_remote_child_with_kill(command, request_id, session, None)
}

pub fn run_stdio_remote_child_with_kill(
    command: &RemoteStdioCommand,
    request_id: &str,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    kill: Option<&RemoteChildKillSlot>,
) -> Result<RemoteStdioTranscript, RunError> {
    let binding = session
        .binding()
        .ok_or_else(|| RunError::Internal("remote-transport-exchange-unbound-attempt".to_string()))?;
    let mut port = ProductionClientExchangePort {
        command,
        transcript: None,
        kill: kill.cloned(),
    };
    crunch_remote_app::exchange_client(session, &mut port, crunch_remote_app::ClientExchangeCommand {
        request_id,
        job_id: binding.job_id,
        attempt_id: binding.attempt_id,
        fence_generation: binding.fence_generation,
        timeout_secs: command.timeout_secs,
        frames_max: u32::try_from(MAX_REMOTE_STDIO_FRAME_COUNT).unwrap_or(u32::MAX),
    })
    .map_err(|error| RunError::Internal(remote_application_error(error)))?;
    port.transcript
        .take()
        .ok_or_else(|| RunError::Internal("remote-transport-exchange-transcript-missing".to_string()))
}

fn run_stdio_remote_child_physical(
    command: &RemoteStdioCommand,
    kill: Option<&RemoteChildKillSlot>,
) -> Result<RemoteStdioTranscript, RunError> {
    if command.timeout_secs == 0 || command.timeout_secs > MAX_REMOTE_BUILD_TIME_SECS {
        return Err(RunError::Internal(format!(
            "stdio remote child timeout out of bounds: {} seconds",
            command.timeout_secs
        )));
    }
    let mut process = Command::new(&command.program);
    process.args(&command.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_remote_child_process_group(&mut process);
    let mut child = process.spawn().map_err(|err| {
        RunError::Internal(format!("spawning stdio remote child {}: {err}", command.program.display()))
    })?;
    register_remote_child_pid(kill, &child);
    if let Some(production) = command.production_transfer.as_ref() {
        let result = run_production_stdio_remote_child(child, command, production);
        clear_remote_child_pid(kill);
        return result;
    }
    if let Some(mut stdin) = child.stdin.take() {
        for frame in &command.input_frames {
            write_remote_frame(&mut stdin, frame).map_err(RunError::Internal)?;
        }
    }
    let output = match wait_for_stdio_child_output(child, command.timeout_secs, &command.program) {
        Ok(output) => output,
        Err(error) => {
            clear_remote_child_pid(kill);
            return Err(error);
        }
    };
    clear_remote_child_pid(kill);
    let child_output = RemoteStdioChildOutput {
        stdout: output.stdout,
        stderr: output.stderr,
        status_success: output.status.success(),
    };
    let transcript = validate_stdio_child_output_for_binding(&child_output, command.binding).map_err(|failure| {
        RunError::Internal(format!(
            "stdio remote child failed phase={:?} retry={:?}: {}; stderr={}",
            failure.phase,
            failure.retry_class,
            failure.reason,
            bounded_stderr_summary(&child_output.stderr)
        ))
    })?;
    debug_assert_eq!(transcript.binding, command.binding);
    debug_assert!(transcript.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    Ok(transcript)
}

fn wait_for_stdio_child_output(
    mut child: std::process::Child,
    timeout_secs: u64,
    program: &Path,
) -> Result<std::process::Output, RunError> {
    let timeout_ms = timeout_secs
        .checked_mul(MILLISECONDS_PER_SECOND)
        .ok_or_else(|| RunError::Internal("stdio remote child timeout overflow".to_string()))?;
    let poll_attempts = timeout_ms
        .checked_div(REMOTE_CHILD_POLL_INTERVAL_MS)
        .and_then(|attempts| attempts.checked_add(1))
        .ok_or_else(|| RunError::Internal("stdio remote child poll bound invalid".to_string()))?;
    for _ in 0..poll_attempts {
        if child
            .try_wait()
            .map_err(|err| RunError::Internal(format!("polling stdio remote child {}: {err}", program.display())))?
            .is_some()
        {
            debug_assert!(poll_attempts > 0);
            debug_assert!(child.id() > 0);
            return child.wait_with_output().map_err(|err| {
                RunError::Internal(format!("collecting stdio remote child {} output: {err}", program.display()))
            });
        }
        thread::sleep(Duration::from_millis(REMOTE_CHILD_POLL_INTERVAL_MS));
    }
    terminate_remote_child_tree(&mut child)?;
    Err(RunError::Internal(format!(
        "stdio remote child timed out after {timeout_secs} seconds phase={:?}",
        RemoteFailurePhase::TransportSetup
    )))
}

#[cfg(unix)]
pub fn read_remote_ticket_credential_from_owned_fd(fd: i32) -> Result<RemoteTicketCredential, String> {
    read_remote_ticket_credential_from_owned_fd_with_timeout(
        fd,
        std::time::Duration::from_millis(REMOTE_TICKET_CREDENTIAL_READ_TIMEOUT_MS),
    )
}

#[cfg(unix)]
fn read_remote_ticket_credential_from_owned_fd_with_timeout(
    fd: i32,
    timeout: std::time::Duration,
) -> Result<RemoteTicketCredential, String> {
    use std::io::IsTerminal as _;
    use std::os::fd::FromRawFd as _;

    if fd <= libc::STDERR_FILENO {
        return Err("remote-ticket-input-fd-reserved".to_string());
    }
    // SAFETY: The caller explicitly transfers this descriptor to the command.
    let file = unsafe { File::from_raw_fd(fd) };
    if file.is_terminal() {
        return Err("remote-ticket-input-terminal-forbidden".to_string());
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err("remote-ticket-input-nonblocking-setup-failed".to_string());
    }
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "remote-ticket-input-deadline-overflow".to_string())?;
    let credential_capacity = usize::try_from(REMOTE_TICKET_CREDENTIAL_BYTES_MAX)
        .map_err(|_| "remote-ticket-input-size-invalid".to_string())?;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(credential_capacity));
    let allocation_capacity = bytes.capacity();
    assert!(allocation_capacity >= credential_capacity);
    let mut chunk = zeroize::Zeroizing::new([0_u8; REMOTE_TICKET_CREDENTIAL_READ_CHUNK_BYTES]);
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err("remote-ticket-input-read-timeout".to_string());
        }
        let remaining_ms = deadline.saturating_duration_since(now).as_millis().max(1);
        let poll_timeout_ms = i32::try_from(remaining_ms.min(i32::MAX as u128)).unwrap_or(i32::MAX);
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        let poll_result = unsafe { libc::poll(&mut poll_fd, 1, poll_timeout_ms) };
        if poll_result == 0 {
            return Err("remote-ticket-input-read-timeout".to_string());
        }
        if poll_result < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("remote-ticket-input-poll-failed".to_string());
        }
        if poll_fd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err("remote-ticket-input-poll-failed".to_string());
        }
        let read_count = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read_count == 0 {
            break;
        }
        if read_count < 0 {
            let kind = std::io::Error::last_os_error().kind();
            if matches!(kind, std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) {
                continue;
            }
            return Err("remote-ticket-input-read-failed".to_string());
        }
        let read_count = usize::try_from(read_count).map_err(|_| "remote-ticket-input-size-invalid".to_string())?;
        let next_len =
            bytes.len().checked_add(read_count).ok_or_else(|| "remote-ticket-input-size-invalid".to_string())?;
        if next_len > credential_capacity {
            return Err("remote-ticket-input-size-limit-exceeded".to_string());
        }
        bytes.extend_from_slice(&chunk[..read_count]);
        assert_eq!(bytes.capacity(), allocation_capacity);
    }
    drop(file);
    let value = std::str::from_utf8(&bytes).map_err(|_| "remote-ticket-input-utf8-invalid".to_string())?;
    let value = value.strip_suffix('\n').unwrap_or(value);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return Err("remote-ticket-input-format-invalid".to_string());
    }
    parse_remote_ticket_credential(value)
}

#[cfg(not(unix))]
pub fn read_remote_ticket_credential_from_owned_fd(_fd: i32) -> Result<RemoteTicketCredential, String> {
    Err("remote-ticket-input-fd-unsupported".to_string())
}

pub fn plan_remote_builder_frames(
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client_frames: &[RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
) -> Result<RemoteBuilderFrameResponse, String> {
    let executor = RemoteFixtureExecutor;
    plan_remote_builder_frames_with_executor(builder, ticket, client_frames, client_transfer, &executor)
}

pub fn plan_remote_builder_frames_with_executor(
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client_frames: &[RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
    executor: &dyn RemoteBuildExecutor,
) -> Result<RemoteBuilderFrameResponse, String> {
    let authenticated_client_endpoint = ticket.bound_client_endpoint.clone();
    let service_facts = RemoteTicketAuthFacts {
        server_now_unix_s: ticket.created_unix_s.saturating_add(1),
        authenticated_client_endpoint: authenticated_client_endpoint.as_deref(),
    };
    plan_remote_builder_frames_with_executor_and_auth_facts(
        builder,
        ticket,
        client_frames,
        client_transfer,
        executor,
        service_facts,
    )
}

struct RemoteBuilderAdmission<'a> {
    request: &'a ConcreteBuildRequest,
    input_upload: RemoteInputUpload,
    client_transfer: RemoteTransferCapabilities,
    phase: RemoteProtocolPhase,
    response_frames: Vec<RemoteFrame>,
    missing: Vec<String>,
    ticket_uses_remaining: u32,
}

fn admit_remote_builder_frames_with_auth_facts<'a>(
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client_frames: &'a [RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
    service_facts: RemoteTicketAuthFacts<'_>,
) -> Result<RemoteBuilderAdmission<'a>, String> {
    let mut phase = RemoteProtocolPhase::Open;
    let mut frames = client_frames.iter();
    let hello = take_hello(&mut frames, &mut phase)?;
    let accepted = expect_accepted_hello(hello, builder)?;
    take_auth(&mut frames, &mut phase, ticket, service_facts)?;
    let auth_ok = RemoteFrame::AuthOk {
        auth: RemoteAuthOk {
            builder_signing_keys: vec![builder.signing_key_id.clone()],
            accepted_capabilities: accepted.accepted_capabilities,
        },
    };
    phase = validate_remote_transition(phase, RemoteFrameDirection::BuilderToClient, &auth_ok)?;
    let request = take_build_request(&mut frames, &mut phase, ticket)?;
    let manifest = take_input_manifest(&mut frames, &mut phase, request)?;
    let missing = derive_missing_inputs(&manifest.input_refs, &builder.present_input_refs)?;
    let missing_frame = RemoteFrame::MissingInputs {
        request_id: request.request_id.clone(),
        refs: missing.clone(),
    };
    phase = validate_remote_transition(phase, RemoteFrameDirection::BuilderToClient, &missing_frame)?;
    let input_upload = take_input_upload(&mut frames, &mut phase, request, &missing, ticket)?;
    reject_extra_client_frames(frames.next())?;
    redeem_after_queue(ticket, true)?;
    Ok(RemoteBuilderAdmission {
        request,
        input_upload,
        client_transfer,
        phase,
        response_frames: vec![auth_ok, missing_frame],
        missing,
        ticket_uses_remaining: ticket.uses_remaining,
    })
}

fn execute_remote_builder_admission(
    builder: &RemoteLoopbackBuilder,
    admission: RemoteBuilderAdmission<'_>,
    executor: &dyn RemoteBuildExecutor,
) -> Result<RemoteBuilderFrameResponse, String> {
    let response = build_response_frames(BuildResponseFramesInput {
        builder,
        request: admission.request,
        input_upload: &admission.input_upload,
        client_transfer: admission.client_transfer,
        phase: admission.phase,
        response_frames: admission.response_frames,
        missing: admission.missing,
        ticket_uses_remaining: admission.ticket_uses_remaining,
        executor,
    })?;
    debug_assert_eq!(response.output_digest_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
    debug_assert!(!response.response_frames.is_empty());
    Ok(response)
}

fn plan_remote_builder_frames_with_executor_and_auth_facts(
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client_frames: &[RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
    executor: &dyn RemoteBuildExecutor,
    service_facts: RemoteTicketAuthFacts<'_>,
) -> Result<RemoteBuilderFrameResponse, String> {
    let admission =
        admit_remote_builder_frames_with_auth_facts(builder, ticket, client_frames, client_transfer, service_facts)?;
    execute_remote_builder_admission(builder, admission, executor)
}

pub fn serve_stdio_remote_once(
    reader: impl Read,
    mut writer: impl Write,
    builder: &RemoteLoopbackBuilder,
    ticket: &mut RemoteTicket,
    client_transfer: RemoteTransferCapabilities,
) -> Result<RemoteBuilderFrameResponse, String> {
    let input = read_bounded_stdio_input(reader)?;
    let client_frames = decode_remote_frame_stream(&input)?;
    let response = plan_remote_builder_frames(builder, ticket, &client_frames, client_transfer)?;
    write_remote_response_frames(&mut writer, &response)?;
    Ok(response)
}

pub fn plan_stdio_remote_once_from_state(
    reader: impl Read,
    builder: &RemoteLoopbackBuilder,
    state: &mut RemoteTicketState,
    client_transfer: RemoteTransferCapabilities,
) -> Result<RemoteBuilderFrameResponse, String> {
    let input = read_bounded_stdio_input(reader)?;
    let client_frames = decode_remote_frame_stream(&input)?;
    plan_remote_builder_frames_from_state(builder, state, &client_frames, client_transfer)
}

pub fn plan_stdio_remote_once_from_state_with_executor(
    reader: impl Read,
    builder: &RemoteLoopbackBuilder,
    state: &mut RemoteTicketState,
    client_transfer: RemoteTransferCapabilities,
    executor: &dyn RemoteBuildExecutor,
) -> Result<RemoteBuilderFrameResponse, String> {
    let input = read_bounded_stdio_input(reader)?;
    let client_frames = decode_remote_frame_stream(&input)?;
    plan_remote_builder_frames_from_state_with_executor(builder, state, &client_frames, client_transfer, executor)
}

pub fn plan_remote_builder_frames_from_state(
    builder: &RemoteLoopbackBuilder,
    state: &mut RemoteTicketState,
    client_frames: &[RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
) -> Result<RemoteBuilderFrameResponse, String> {
    let executor = RemoteFixtureExecutor;
    plan_remote_builder_frames_from_state_with_executor(builder, state, client_frames, client_transfer, &executor)
}

pub fn plan_remote_builder_frames_from_state_with_executor(
    builder: &RemoteLoopbackBuilder,
    state: &mut RemoteTicketState,
    client_frames: &[RemoteFrame],
    client_transfer: RemoteTransferCapabilities,
    executor: &dyn RemoteBuildExecutor,
) -> Result<RemoteBuilderFrameResponse, String> {
    let ticket_id = request_ticket_id_from_frames(client_frames)?;
    let ticket = state.tickets.get_mut(ticket_id).ok_or_else(|| format!("unknown-remote-ticket-{ticket_id}"))?;
    plan_remote_builder_frames_with_executor(builder, ticket, client_frames, client_transfer, executor)
}

pub fn write_remote_response_frames(
    mut writer: impl Write,
    response: &RemoteBuilderFrameResponse,
) -> Result<(), String> {
    for frame in &response.response_frames {
        write_remote_frame(&mut writer, frame)?;
    }
    Ok(())
}

struct FencedRemoteStdioOutputInput<'a> {
    binding: &'a RemoteProductionAttemptBinding,
    worker_authorized: bool,
    request: &'a ConcreteBuildRequest,
    trusted_output_keys: &'a [String],
    transcript: &'a RemoteStdioTranscript,
    event_number: u64,
}

pub type FencedRemoteStdioOutputAdmissionFn = fn(
    &mut RemoteCoordinatorState,
    &RemoteProductionAttemptBinding,
    bool,
    &ConcreteBuildRequest,
    &[String],
    &RemoteStdioTranscript,
    u64,
) -> Result<RemoteOutputAdmissionReport, String>;

pub const ADMIT_FENCED_REMOTE_STDIO_OUTPUT: FencedRemoteStdioOutputAdmissionFn =
    |state, binding, worker_authorized, request, trusted_output_keys, transcript, event_number| {
        admit_fenced_remote_stdio_output_core(state, FencedRemoteStdioOutputInput {
            binding,
            worker_authorized,
            request,
            trusted_output_keys,
            transcript,
            event_number,
        })
    };
pub use ADMIT_FENCED_REMOTE_STDIO_OUTPUT as admit_fenced_remote_stdio_output;

fn admit_fenced_remote_stdio_output_core(
    state: &mut RemoteCoordinatorState,
    input: FencedRemoteStdioOutputInput<'_>,
) -> Result<RemoteOutputAdmissionReport, String> {
    let FencedRemoteStdioOutputInput {
        binding,
        worker_authorized,
        request,
        trusted_output_keys,
        transcript,
        event_number,
    } = input;
    let (result, _) = extract_streaming_output_frames(&transcript.frames, &request.request_id)?;
    let result_ready_event =
        production_attempt_report(binding, "result-ready", event_number, RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: result.output_digest_blake3.clone(),
        })?;
    let preflight = preflight_fenced_output_report(state, &result_ready_event, worker_authorized);
    if preflight.disposition == RemoteAttemptApplyDisposition::Rejected {
        return Err(preflight.reason_code.as_str().to_string());
    }
    let admission = validate_remote_stdio_output_import(request, trusted_output_keys, transcript)?;
    if admission.output_digest_blake3 != result.output_digest_blake3 {
        return Err(RemoteAttemptReasonCode::ResultDigestMismatch.as_str().to_string());
    }
    if preflight.disposition == RemoteAttemptApplyDisposition::Applied {
        let applied = apply_coordinator_attempt_report(
            state,
            &result_ready_event,
            RemoteAttemptAuthorizationFacts {
                worker_authorized,
                output_admission_authorized: true,
            },
            RemoteLogRetentionPolicy::default(),
        )?;
        if !applied.output_admission_allowed {
            return Err("remote-fenced-output-admission-invariant".to_string());
        }
    }
    assert_eq!(admission.output_digest_blake3, result.output_digest_blake3);
    assert!(preflight.output_admission_allowed);
    Ok(admission)
}

pub fn mark_remote_production_result_ready(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    output_digest_blake3: &str,
    event_number: u64,
) -> Result<(), String> {
    let ready_event =
        production_attempt_report(binding, "result-ready", event_number, RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: output_digest_blake3.to_string(),
        })?;
    let applied = apply_coordinator_attempt_report(
        state,
        &ready_event,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: true,
        },
        RemoteLogRetentionPolicy::default(),
    )?;
    if applied.disposition != RemoteAttemptApplyDisposition::Applied {
        return Err(applied.reason_code.as_str().to_string());
    }
    Ok(())
}

pub fn complete_remote_production_attempt(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    output_digest_blake3: &str,
    event_number: u64,
) -> Result<(), String> {
    let completion_event =
        production_attempt_report(binding, "completion", event_number, RemoteAttemptReportPayload::Completion {
            output_digest_blake3: output_digest_blake3.to_string(),
        })?;
    let applied = apply_coordinator_attempt_report(
        state,
        &completion_event,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: true,
        },
        RemoteLogRetentionPolicy::default(),
    )?;
    if applied.disposition != RemoteAttemptApplyDisposition::Applied {
        return Err(applied.reason_code.as_str().to_string());
    }
    Ok(())
}

pub fn fail_remote_production_attempt(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    event_number: u64,
) -> Result<(), String> {
    fail_remote_production_attempt_with_class(state, binding, event_number, RemoteAttemptFailureClass::Retryable)
}

pub fn fail_remote_production_attempt_terminal(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    event_number: u64,
) -> Result<(), String> {
    fail_remote_production_attempt_with_class(state, binding, event_number, RemoteAttemptFailureClass::Terminal)
}

fn fail_remote_production_attempt_with_class(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    event_number: u64,
    failure_class: RemoteAttemptFailureClass,
) -> Result<(), String> {
    let reason_code = if failure_class == RemoteAttemptFailureClass::Retryable {
        RemoteAttemptReasonCode::RetryAllowed
    } else {
        RemoteAttemptReasonCode::RetryFailureTerminal
    };
    let failure_event =
        production_attempt_report(binding, "failure", event_number, RemoteAttemptReportPayload::Failure {
            failure_class,
            reason_code,
        })?;
    let applied = apply_coordinator_attempt_report(
        state,
        &failure_event,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: false,
        },
        RemoteLogRetentionPolicy::default(),
    )?;
    if applied.disposition != RemoteAttemptApplyDisposition::Applied {
        return Err(applied.reason_code.as_str().to_string());
    }
    debug_assert_eq!(applied.disposition, RemoteAttemptApplyDisposition::Applied);
    debug_assert!(!applied.output_admission_allowed);
    Ok(())
}

pub fn record_remote_failure_debug_status(
    state: &mut RemoteCoordinatorState,
    binding: &RemoteProductionAttemptBinding,
    status: RemoteFailureDebugStatus,
) -> Result<(), String> {
    let mut candidate = state.clone();
    let job = candidate
        .jobs
        .get_mut(&binding.job_id)
        .ok_or_else(|| "remote-coordinator-job-unknown".to_string())?;
    let current = job.current_attempt.as_ref().ok_or_else(|| "remote-coordinator-attempt-missing".to_string())?;
    if current.attempt_id != binding.attempt_id || current.fence_generation != binding.fence_generation {
        return Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string());
    }
    job.failure_debug = Some(status);
    persist_coordinator_candidate(&candidate)?;
    *state = candidate;
    Ok(())
}

struct FencedRemoteBuilderResponseInput<'a> {
    report: &'a RemoteAttemptReport,
    worker_authorized: bool,
    log_policy: RemoteLogRetentionPolicy,
    request: &'a ConcreteBuildRequest,
    trusted_output_keys: &'a [String],
    response: &'a RemoteBuilderFrameResponse,
}

pub type FencedRemoteBuilderResponseAdmissionFn = fn(
    &mut RemoteCoordinatorState,
    &RemoteAttemptReport,
    bool,
    RemoteLogRetentionPolicy,
    &ConcreteBuildRequest,
    &[String],
    &RemoteBuilderFrameResponse,
) -> Result<RemoteFencedOutputAdmissionDecision, String>;

pub const ADMIT_FENCED_REMOTE_BUILDER_RESPONSE: FencedRemoteBuilderResponseAdmissionFn =
    |state, report, worker_authorized, log_policy, request, trusted_output_keys, response| {
        admit_fenced_remote_builder_response_core(state, FencedRemoteBuilderResponseInput {
            report,
            worker_authorized,
            log_policy,
            request,
            trusted_output_keys,
            response,
        })
    };
pub use ADMIT_FENCED_REMOTE_BUILDER_RESPONSE as admit_fenced_remote_builder_response;
const _: FencedRemoteBuilderResponseAdmissionFn = admit_fenced_remote_builder_response;

fn admit_fenced_remote_builder_response_core(
    state: &mut RemoteCoordinatorState,
    input: FencedRemoteBuilderResponseInput<'_>,
) -> Result<RemoteFencedOutputAdmissionDecision, String> {
    let FencedRemoteBuilderResponseInput {
        report,
        worker_authorized,
        log_policy,
        request,
        trusted_output_keys,
        response,
    } = input;
    let preflight = preflight_fenced_output_report(state, report, worker_authorized);
    if preflight.disposition == RemoteAttemptApplyDisposition::Rejected {
        return Ok(RemoteFencedOutputAdmissionDecision::NoAdmission { attempt: preflight });
    }
    if preflight.disposition == RemoteAttemptApplyDisposition::AlreadyApplied
        && !already_applied_output_result_is_redeliverable(state, report)
    {
        return Ok(RemoteFencedOutputAdmissionDecision::NoAdmission { attempt: preflight });
    }
    let RemoteAttemptReportPayload::ResultReady { output_digest_blake3 } = &report.payload else {
        return Err("remote-fenced-output-report-kind-invalid".to_string());
    };
    if output_digest_blake3 != &response.output_digest_blake3 {
        return Err(RemoteAttemptReasonCode::ResultDigestMismatch.as_str().to_string());
    }
    let admission = validate_remote_builder_response_output_import(request, trusted_output_keys, response)?;
    let attempt = if preflight.disposition == RemoteAttemptApplyDisposition::Applied {
        let applied = apply_coordinator_attempt_report(
            state,
            report,
            RemoteAttemptAuthorizationFacts {
                worker_authorized,
                output_admission_authorized: true,
            },
            log_policy,
        )?;
        if !applied.output_admission_allowed {
            return Err("remote-fenced-output-admission-invariant".to_string());
        }
        applied
    } else {
        preflight
    };
    debug_assert_eq!(admission.output_digest_blake3, *output_digest_blake3);
    debug_assert!(matches!(
        attempt.disposition,
        RemoteAttemptApplyDisposition::Applied | RemoteAttemptApplyDisposition::AlreadyApplied
    ));
    Ok(RemoteFencedOutputAdmissionDecision::Admit {
        attempt,
        admission: Box::new(admission),
    })
}

fn already_applied_output_result_is_redeliverable(
    state: &RemoteCoordinatorState,
    report: &RemoteAttemptReport,
) -> bool {
    let RemoteAttemptReportPayload::ResultReady { output_digest_blake3 } = &report.payload else {
        return false;
    };
    let Some(job) = state.jobs.get(&report.identity.job_id) else {
        return false;
    };
    let Some(attempt) = job.current_attempt.as_ref() else {
        return false;
    };
    let is_phase_redeliverable =
        matches!(attempt.phase, RemoteAttemptPhase::FinishedUndelivered | RemoteAttemptPhase::Completed);
    is_phase_redeliverable
        && job.output_admission_completed
        && attempt.result_digest_blake3.as_deref() == Some(output_digest_blake3.as_str())
}

fn preflight_fenced_output_report(
    state: &RemoteCoordinatorState,
    report: &RemoteAttemptReport,
    worker_authorized: bool,
) -> RemoteCoordinatorAttemptApplyResult {
    let Some(job) = state.jobs.get(&report.identity.job_id) else {
        return rejected_attempt_apply_result(RemoteAttemptReasonCode::JobIdentityMismatch);
    };
    let Some(current) = job.current_attempt.as_ref() else {
        return rejected_attempt_apply_result(RemoteAttemptReasonCode::LegacyStateRejected);
    };
    let plan = plan_remote_attempt_report(current, report, RemoteAttemptAuthorizationFacts {
        worker_authorized,
        output_admission_authorized: true,
    });
    RemoteCoordinatorAttemptApplyResult {
        disposition: plan.disposition,
        reason_code: plan.reason_code,
        output_admission_allowed: plan.output_admission_allowed,
    }
}

pub async fn import_admitted_remote_outputs(
    store: &mut crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    admission: &RemoteOutputAdmissionReport,
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
) -> Result<RemoteOutputImportReport, String> {
    if admission.streamed_manifest.is_some() {
        return Err("remote-streamed-output-requires-receiver-root".to_string());
    }
    let actions = plan_remote_output_import_actions(request, admission)?;
    let mut session = crunch_remote_core::effect::EffectSession::new(&admission.request_id)
        .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    persist_remote_output_actions(&mut session, store, admission, actions, is_root, root_source).await
}

struct AdmittedRemoteStdioOutputImportInput<'a, 'session> {
    session: &'a mut crunch_remote_core::effect::EffectSession<'session>,
    store: &'a mut crunch_store::StoreHandle,
    request: &'a ConcreteBuildRequest,
    admission: &'a RemoteOutputAdmissionReport,
    transcript: &'a RemoteStdioTranscript,
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
}

pub async fn import_admitted_remote_stdio_outputs(
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    store: &mut crunch_store::StoreHandle,
    request: &ConcreteBuildRequest,
    admission: &RemoteOutputAdmissionReport,
    transcript: &RemoteStdioTranscript,
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
) -> Result<RemoteOutputImportReport, String> {
    import_admitted_remote_stdio_outputs_core(AdmittedRemoteStdioOutputImportInput {
        session,
        store,
        request,
        admission,
        transcript,
        is_root,
        root_source,
    })
    .await
}

async fn import_admitted_remote_stdio_outputs_core(
    input: AdmittedRemoteStdioOutputImportInput<'_, '_>,
) -> Result<RemoteOutputImportReport, String> {
    let Some(streaming) = input.transcript.streaming_output.as_ref() else {
        if input.admission.streamed_manifest.is_some() {
            return Err("remote-streamed-output-requires-receiver-root".to_string());
        }
        let actions = plan_remote_output_import_actions(input.request, input.admission)?;
        return persist_remote_output_actions(
            input.session,
            input.store,
            input.admission,
            actions,
            input.is_root,
            input.root_source,
        )
        .await;
    };
    let policy = input
        .request
        .transfer_policy
        .ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    validate_streamed_output_receiver_files(
        &RemoteBuildFinished {
            request_id: input.admission.request_id.clone(),
            output_digest_blake3: input.admission.output_digest_blake3.clone(),
            builder_signing_key_id: input.admission.builder_signing_key_id.clone(),
            store_prefix: input.admission.store_prefix.clone(),
            outputs: input.admission.outputs.clone(),
            usage: None,
        },
        streaming,
        policy,
    )?;
    let mut actions = Vec::with_capacity(input.admission.outputs.len());
    for output in &input.admission.outputs {
        let mut action = plan_streamed_remote_output_import_action(input.request, output, streaming)?;
        if action.nar_payload.is_some() {
            return Err("remote-production-inline-output-payload-forbidden".to_string());
        }
        action.nar_payload = None;
        actions.push(action);
    }
    let output_receipt = persist_remote_output_actions(
        input.session,
        input.store,
        input.admission,
        actions,
        input.is_root,
        input.root_source,
    )
    .await?;
    debug_assert_eq!(output_receipt.request_id, input.admission.request_id);
    debug_assert_eq!(output_receipt.outputs.len(), input.admission.outputs.len());
    Ok(output_receipt)
}

async fn persist_remote_output_actions(
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    store: &mut crunch_store::StoreHandle,
    admission: &RemoteOutputAdmissionReport,
    actions: Vec<RemoteOutputImportAction>,
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
) -> Result<RemoteOutputImportReport, String> {
    let mut port = ProductionStoreAdmissionPort {
        store,
        admission,
        actions: &actions,
        is_root,
        root_source,
        admitted: None,
    };
    if let Some(manifest) = admission.streamed_manifest.as_ref() {
        session
            .require_attempt(&manifest.job_id, &manifest.attempt_id, manifest.fence_generation)
            .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    }
    crunch_remote_app::admit_outputs(
        session,
        &mut port,
        &admission.request_id,
        actions.iter().map(remote_output_action_facts),
    )
    .await
    .map_err(remote_application_error)?;
    port.admitted.take().ok_or_else(|| "remote-output-store-admission-receipt-missing".to_string())
}

fn remote_output_action_facts(action: &RemoteOutputImportAction) -> crunch_remote_app::OutputFacts<'_> {
    crunch_remote_app::OutputFacts {
        name: &action.output_name,
        logical_path: &action.logical_path,
        nar_sha256: &action.path_info.nar_sha256,
        nar_size_bytes: action.path_info.nar_size,
    }
}

struct ProductionStoreAdmissionPort<'a> {
    store: &'a mut crunch_store::StoreHandle,
    admission: &'a RemoteOutputAdmissionReport,
    actions: &'a [RemoteOutputImportAction],
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
    admitted: Option<RemoteOutputImportReport>,
}

impl crunch_remote_app::StoreAdmissionPort for ProductionStoreAdmissionPort<'_> {
    async fn admit<'a>(
        &mut self,
        request_id: &str,
        mut outputs: impl ExactSizeIterator<Item = crunch_remote_app::OutputFacts<'a>>,
    ) -> Result<crunch_remote_app::StoreAdmissionFacts, crunch_remote_app::StoreAdmissionFailure> {
        let output_bindings_match = outputs.len() == self.actions.len()
            && self.actions.iter().all(|action| {
                let Some(facts) = outputs.next() else {
                    return false;
                };
                facts.name == action.output_name
                    && facts.logical_path == action.logical_path
                    && facts.nar_sha256 == &action.path_info.nar_sha256
                    && facts.nar_size_bytes == action.path_info.nar_size
            })
            && outputs.next().is_none();
        if request_id != self.admission.request_id || !output_bindings_match {
            return Err(crunch_remote_app::StoreAdmissionFailure {
                error: crunch_remote_app::PortError {
                    capability: crunch_remote_app::Capability::StoreAdmission,
                    reason: "remote-output-store-admission-command-binding-mismatch".to_string(),
                },
                persisted_outputs: 0,
                current_output_may_be_durable: false,
            });
        }
        let store_substitution = remote_transfer_to_store_report(&self.admission.transfer);
        let mut output_receipts = Vec::with_capacity(self.actions.len());
        for action in self.actions {
            let stored = persist_remote_output_action(self.store, action, self.is_root, self.root_source)
                .await
                .map_err(|reason| crunch_remote_app::StoreAdmissionFailure {
                    error: crunch_remote_app::PortError {
                        capability: crunch_remote_app::Capability::StoreAdmission,
                        reason,
                    },
                    persisted_outputs: u32::try_from(output_receipts.len()).unwrap_or(u32::MAX),
                    current_output_may_be_durable: true,
                })?;
            self.store
                .record_verified_output_substitution_report(&action.store_path, store_substitution.clone());
            output_receipts.push(imported_remote_output_report(self.store, action, &stored));
        }
        let count = u32::try_from(output_receipts.len()).map_err(|_| crunch_remote_app::StoreAdmissionFailure {
            error: crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::StoreAdmission,
                reason: "remote-output-store-admission-count-overflow".to_string(),
            },
            persisted_outputs: u32::MAX,
            current_output_may_be_durable: true,
        })?;
        self.admitted = Some(RemoteOutputImportReport {
            request_id: self.admission.request_id.clone(),
            store_prefix: self.admission.store_prefix.clone(),
            outputs: output_receipts,
            transfer: self.admission.transfer.clone(),
        });
        Ok(crunch_remote_app::StoreAdmissionFacts {
            persisted_outputs: count,
        })
    }
}

pub(crate) fn plan_streamed_remote_output_import_action(
    request: &ConcreteBuildRequest,
    output: &RemoteProducedOutput,
    streaming: &RemoteStreamingOutputReceipt,
) -> Result<RemoteOutputImportAction, String> {
    let path_info = output.path_info.clone().ok_or_else(|| "remote-output-pathinfo-missing".to_string())?;
    let store_path = parse_remote_output_store_path(&output.logical_path, &request.store_prefix)?;
    validate_remote_output_pathinfo(output, &path_info, &store_path, &request.store_prefix)?;
    let nar_id = remote_output_nar_artifact_id(&output.name, &output.logical_path)?;
    let nar_path = crate::remote_transfer::remote_transfer_received_artifact_path(&streaming.receiver_root, &nar_id);
    crate::remote_transfer::open_remote_transfer_authority_file(&nar_path)
        .map_err(|_| "remote-output-streamed-nar-missing".to_string())?;
    let action = RemoteOutputImportAction {
        output_name: output.name.clone(),
        logical_path: output.logical_path.clone(),
        store_path,
        final_node: path_info.node.clone(),
        path_info,
        path_info_signing_key_id: output.path_info_signing_key_id.clone(),
        artifact_attestation_digest_blake3: output.artifact_attestation_digest_blake3.clone(),
        nar_payload: None,
        nar_path: Some(nar_path),
    };
    debug_assert_eq!(action.output_name, output.name);
    debug_assert!(action.nar_path.is_some());
    Ok(action)
}

async fn ingest_remote_output_nar_payload(
    store: &crunch_store::StoreHandle,
    action: &RemoteOutputImportAction,
) -> Result<(), String> {
    if action.nar_payload.is_some() && action.nar_path.is_some() {
        return Err("remote-output-nar-source-ambiguous".to_string());
    }
    let transfers = store.transfer_objects();
    let result = if let Some(payload) = &action.nar_payload {
        let mut reader = std::io::Cursor::new(payload.as_slice());
        transfers.ingest_nar(&mut reader, &action.path_info.ca).await
    } else if let Some(path) = &action.nar_path {
        let reader = crate::remote_transfer::open_remote_transfer_authority_file(path)
            .map_err(|err| format!("remote-output-streamed-nar-open-failed: {err}"))?;
        let mut reader = tokio::fs::File::from_std(reader);
        transfers.ingest_nar(&mut reader, &action.path_info.ca).await
    } else {
        return Ok(());
    };
    let (node, nar_sha256, nar_size) = result.map_err(|err| format!("remote-output-nar-ingest-failed: {err}"))?;
    if node != action.final_node {
        return Err("remote-output-nar-node-mismatch".to_string());
    }
    if nar_sha256 != action.path_info.nar_sha256 {
        return Err("remote-output-nar-sha256-mismatch".to_string());
    }
    if nar_size != action.path_info.nar_size {
        return Err("remote-output-nar-size-mismatch".to_string());
    }
    debug_assert_eq!(node, action.final_node);
    debug_assert_eq!(nar_size, action.path_info.nar_size);
    Ok(())
}

async fn persist_remote_output_action(
    store: &mut crunch_store::StoreHandle,
    action: &RemoteOutputImportAction,
    is_root: bool,
    root_source: Option<crunch_store::GcRootSource>,
) -> Result<PathInfo, String> {
    ingest_remote_output_nar_payload(store, action).await?;
    store
        .persist_and_export_signed_output(crunch_store::PersistOutputRequest {
            output_name: &action.output_name,
            output_path: &action.store_path,
            path_info: action.path_info.clone(),
            final_node: action.final_node.clone(),
            provenance: None,
            is_root,
            root_source,
        })
        .await
        .map_err(|err| format!("remote-output-persist-failed: {err}"))
}

fn imported_remote_output_report(
    store: &crunch_store::StoreHandle,
    action: &RemoteOutputImportAction,
    stored: &PathInfo,
) -> RemoteImportedOutput {
    debug_assert_eq!(stored.store_path, action.store_path, "persisted remote output path must match action");
    let artifact_path =
        crunch_store::artifact_attestation_file_path(store.state_dir(), store.store_dir(), &action.store_path);
    RemoteImportedOutput {
        name: action.output_name.clone(),
        logical_path: action.logical_path.clone(),
        path_info_signing_key_id: action.path_info_signing_key_id.clone(),
        artifact_attestation_digest_blake3: action.artifact_attestation_digest_blake3.clone(),
        artifact_attestation_path: artifact_path.display().to_string(),
    }
}

pub fn revoke_ticket(state: &mut RemoteTicketState, id: &str) -> Result<RemoteTicketView, RunError> {
    let ticket = state.tickets.get_mut(id).ok_or_else(|| RunError::Internal(format!("unknown remote ticket {id}")))?;
    ticket.revoked = true;
    Ok(redacted_ticket_view(ticket))
}

fn coordinator_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(COORDINATOR_STATE_FILE)
}

#[derive(Debug)]
pub struct RemoteCoordinatorMutationGuard {
    _file: File,
}

#[cfg(test)]
fn acquire_remote_coordinator_mutation_guard(state_dir: &Path) -> Result<RemoteCoordinatorMutationGuard, String> {
    let file = open_coordinator_mutation_lock(state_dir)?;
    FileExt::try_lock_exclusive(&file).map_err(|err| format!("remote-coordinator-mutation-lock-busy: {err}"))?;
    Ok(RemoteCoordinatorMutationGuard { _file: file })
}

impl RemoteCoordinatorMutationGuard {
    /// Serialize short gateway transactions without making transient local
    /// contention a host failure. Never hold this across worker execution.
    pub fn acquire_wait(state_dir: &Path) -> Result<Self, String> {
        debug_assert!(!COORDINATOR_MUTATION_LOCK_POLL.is_zero());
        debug_assert!(COORDINATOR_MUTATION_LOCK_WAIT >= COORDINATOR_MUTATION_LOCK_POLL);
        let file = open_coordinator_mutation_lock(state_dir)?;
        let started = std::time::Instant::now();
        loop {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < COORDINATOR_MUTATION_LOCK_WAIT =>
                {
                    thread::sleep(COORDINATOR_MUTATION_LOCK_POLL);
                }
                Err(error) => return Err(format!("remote-coordinator-mutation-lock-busy: {error}")),
            }
        }
    }
}

fn open_coordinator_mutation_lock(state_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(state_dir).map_err(|err| format!("creating coordinator state dir: {err}"))?;
    let path = state_dir.join(COORDINATOR_MUTATION_LOCK_FILE);
    let file = open_coordinator_lock_no_follow(&path)?;
    let metadata = file.metadata().map_err(|err| format!("reading coordinator mutation lock metadata: {err}"))?;
    if !metadata.is_file() {
        return Err("remote-coordinator-mutation-lock-not-regular".to_string());
    }
    assert!(metadata.is_file());
    assert_eq!(path.parent(), Some(state_dir));
    Ok(file)
}

#[cfg(unix)]
fn open_coordinator_lock_no_follow(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(COORDINATOR_LOCK_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|err| format!("opening coordinator mutation lock without symlink following: {err}"))
}

#[cfg(not(unix))]
fn open_coordinator_lock_no_follow(path: &Path) -> Result<File, String> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err("remote-coordinator-mutation-lock-symlink-rejected".to_string());
    }
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| format!("opening coordinator mutation lock: {err}"))
}

const REMOTE_COORDINATOR_STATE_EFFECT_ID: &str = "remote-coordinator-state";

struct ProductionCoordinatorPersistencePort<'a> {
    state_dir: &'a Path,
    loaded: Option<RemoteCoordinatorState>,
    pending_snapshot: Option<&'a RemoteCoordinatorState>,
}

impl crunch_remote_app::AttemptPersistencePort for ProductionCoordinatorPersistencePort<'_> {
    fn load(&mut self, _request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        self.loaded =
            Some(load_coordinator_state_from_disk(self.state_dir).map_err(|error| crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::AttemptPersistence,
                reason: error.message().to_string(),
            })?);
        Ok(())
    }

    fn persist(&mut self, _request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        let snapshot = self.pending_snapshot.ok_or_else(|| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::AttemptPersistence,
            reason: "remote-coordinator-state-snapshot-missing".to_string(),
        })?;
        save_coordinator_state(self.state_dir, snapshot).map_err(|error| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::AttemptPersistence,
            reason: error.to_string(),
        })
    }
}

pub fn load_coordinator_state(state_dir: &Path) -> Result<RemoteCoordinatorState, RunError> {
    let mut session = crunch_remote_core::effect::EffectSession::new(REMOTE_COORDINATOR_STATE_EFFECT_ID)
        .map_err(|reason| RunError::Internal(format!("remote-effect-{reason:?}")))?;
    let mut port = ProductionCoordinatorPersistencePort {
        state_dir,
        loaded: None,
        pending_snapshot: None,
    };
    crunch_remote_app::load_attempt(&mut session, &mut port, REMOTE_COORDINATOR_STATE_EFFECT_ID)
        .map_err(|error| RunError::Internal(remote_application_error(error)))?;
    port.loaded
        .take()
        .ok_or_else(|| RunError::Internal("remote-coordinator-state-loaded-snapshot-missing".to_string()))
}

fn load_coordinator_state_from_disk(state_dir: &Path) -> Result<RemoteCoordinatorState, RunError> {
    let path = coordinator_state_path(state_dir);
    if !path.exists() {
        let state = RemoteCoordinatorState {
            state_dir: Some(state_dir.to_path_buf()),
            ..RemoteCoordinatorState::default()
        };
        debug_assert_eq!(state.state_dir.as_deref(), Some(state_dir));
        debug_assert!(state.jobs.is_empty());
        return Ok(state);
    }
    let bytes = fs::read(&path)
        .map_err(|err| RunError::Internal(format!("reading coordinator state {}: {err}", path.display())))?;
    let legacy_log_migration = legacy_log_migration_summary(&bytes, &path)?;
    let mut state: RemoteCoordinatorState = serde_json::from_slice(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing coordinator state {}: {err}", path.display())))?;
    state.state_dir = Some(state_dir.to_path_buf());
    let mut is_migrated = migrate_legacy_coordinator_state(&mut state);
    if let Some(summary) = legacy_log_migration {
        state.legacy_log_migration = Some(summary);
        is_migrated = true;
    }
    if reconcile_coordinator_resource_leases(&mut state)? {
        is_migrated = true;
    }
    if reconcile_coordinator_log_summaries(state_dir, &mut state)? {
        is_migrated = true;
    }
    validate_external_batch_state(&state).map_err(RunError::Internal)?;
    gateway::validate(&state.gateway_attempts, &state).map_err(RunError::Internal)?;
    if is_migrated {
        save_coordinator_state(state_dir, &state)?;
    }
    debug_assert_eq!(state.state_dir.as_deref(), Some(state_dir));
    debug_assert!(state.state_dir.is_some());
    Ok(state)
}

fn reconcile_coordinator_resource_leases(state: &mut RemoteCoordinatorState) -> Result<bool, RunError> {
    let mut is_changed = false;
    let lease_ids = state.resource_leases.keys().cloned().collect::<Vec<_>>();
    for lease_id in lease_ids {
        let lease = state
            .resource_leases
            .get(&lease_id)
            .cloned()
            .ok_or_else(|| RunError::Internal("resource lease disappeared during recovery".to_string()))?;
        let current = state.jobs.get(&lease.scope.job_id).and_then(|job| job.current_attempt.as_ref());
        let current_scope = current.and_then(|attempt| {
            state.jobs.get(&lease.scope.job_id).and_then(|job| {
                let worker_endpoint_id = job.assigned_worker_endpoint_id.as_ref()?;
                let worker_generation = state.workers.get(worker_endpoint_id)?.worker_generation;
                Some(RemoteResourceLeaseScope {
                    worker_endpoint_id: worker_endpoint_id.clone(),
                    worker_generation,
                    job_id: job.job_id.clone(),
                    attempt_id: attempt.attempt_id.clone(),
                    fence_generation: attempt.fence_generation,
                })
            })
        });
        let recovery =
            plan_remote_resource_lease_recovery(&lease, current_scope.as_ref(), current.map(|attempt| attempt.phase))
                .map_err(|reason| RunError::Internal(reason.as_str().to_string()))?;
        if recovery.disposition == RemoteResourceRecoveryDisposition::Release {
            state.resource_leases.remove(&lease_id);
            if let Some(job) = state.jobs.get_mut(&lease.scope.job_id)
                && job.resource_lease_id_blake3.as_deref() == Some(lease_id.as_str())
            {
                job.resource_lease_id_blake3 = None;
            }
            is_changed = true;
        }
    }
    let missing_live_leases = state
        .jobs
        .values()
        .filter(|job| job.resource_requirements.is_some())
        .filter(|job| job.current_attempt.as_ref().is_some_and(|attempt| attempt.phase.is_live()))
        .filter(|job| job.resource_lease_id_blake3.is_none())
        .map(|job| job.job_id.clone())
        .collect::<Vec<_>>();
    for job_id in missing_live_leases {
        if let Some(job) = state.jobs.get_mut(&job_id) {
            fail_closed_coordinator_job(job, RemoteAttemptReasonCode::DurableStateInvalid);
            is_changed = true;
        }
    }
    validate_coordinator_resource_state(state).map_err(RunError::Internal)?;
    debug_assert!(missing_live_leases_are_resolved(state));
    debug_assert!(state.resource_leases.len() <= crunch_build::distributed::MAX_REMOTE_RESOURCE_LEASES);
    Ok(is_changed)
}

fn missing_live_leases_are_resolved(state: &RemoteCoordinatorState) -> bool {
    state.jobs.values().all(|job| {
        job.resource_requirements.is_none()
            || !job.current_attempt.as_ref().is_some_and(|attempt| attempt.phase.is_live())
            || job.resource_lease_id_blake3.is_some()
    })
}

fn legacy_log_migration_summary(
    bytes: &[u8],
    path: &Path,
) -> Result<Option<RemoteLegacyLogMigrationSummary>, RunError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| RunError::Internal(format!("parsing coordinator state {}: {error}", path.display())))?;
    let Some(logs) = value.get("logs").and_then(serde_json::Value::as_object) else {
        return Ok(None);
    };
    if logs.is_empty() {
        return Ok(None);
    }
    let mut chunk_count = 0_u64;
    let mut payload_bytes = 0_u64;
    let mut is_count_saturated = false;
    for chunks in logs.values().filter_map(serde_json::Value::as_array) {
        let observed_chunk_count = match u64::try_from(chunks.len()) {
            Ok(count) => count,
            Err(_) => {
                is_count_saturated = true;
                LEGACY_LOG_MIGRATION_COUNT_MAX_U64
            }
        };
        chunk_count = bounded_legacy_migration_add(
            BoundedLegacyMigrationAddInput {
                current: chunk_count,
                observed: observed_chunk_count,
                maximum: LEGACY_LOG_MIGRATION_COUNT_MAX_U64,
            },
            &mut is_count_saturated,
        );
        for chunk in chunks {
            let observed_bytes = chunk
                .get("bytes")
                .and_then(serde_json::Value::as_str)
                .and_then(|text| u64::try_from(text.len()).ok())
                .unwrap_or(0);
            payload_bytes = bounded_legacy_migration_add(
                BoundedLegacyMigrationAddInput {
                    current: payload_bytes,
                    observed: observed_bytes,
                    maximum: LEGACY_LOG_MIGRATION_PAYLOAD_BYTES_MAX,
                },
                &mut is_count_saturated,
            );
        }
    }
    let legacy_job_count = match u32::try_from(logs.len()) {
        Ok(count) => count,
        Err(_) => {
            is_count_saturated = true;
            LEGACY_LOG_MIGRATION_COUNT_MAX_U32
        }
    };
    let legacy_chunk_count = match u32::try_from(chunk_count) {
        Ok(count) => count,
        Err(_) => {
            is_count_saturated = true;
            LEGACY_LOG_MIGRATION_COUNT_MAX_U32
        }
    };
    let summary = RemoteLegacyLogMigrationSummary {
        legacy_job_count,
        legacy_chunk_count,
        legacy_payload_bytes: payload_bytes,
        count_saturated: is_count_saturated,
        classification: LEGACY_LOG_MIGRATION_CLASSIFICATION.to_string(),
        non_claim: LEGACY_LOG_MIGRATION_NON_CLAIM.to_string(),
    };
    debug_assert!(!summary.classification.is_empty());
    debug_assert!(!summary.non_claim.is_empty());
    Ok(Some(summary))
}

struct BoundedLegacyMigrationAddInput {
    current: u64,
    observed: u64,
    maximum: u64,
}

fn bounded_legacy_migration_add(input: BoundedLegacyMigrationAddInput, is_saturated: &mut bool) -> u64 {
    debug_assert!(input.current <= input.maximum);
    debug_assert!(input.maximum > 0);
    let Some(next) = input.current.checked_add(input.observed) else {
        *is_saturated = true;
        return input.maximum;
    };
    if next > input.maximum {
        *is_saturated = true;
        return input.maximum;
    }
    next
}

fn reconcile_coordinator_log_summaries(state_dir: &Path, state: &mut RemoteCoordinatorState) -> Result<bool, RunError> {
    let mut is_changed = false;
    for job in state.jobs.values_mut() {
        let Some(attempt) = job.current_attempt.as_ref() else {
            continue;
        };
        let retention_policy = job.immutable_log.as_ref().map(|summary| summary.retention_policy).unwrap_or_default();
        let policy = immutable_attempt_log_policy(retention_policy)
            .map_err(|error| RunError::Internal(format!("reconciling attempt-log policy: {error}")))?;
        let scope = RemoteAttemptLogScope {
            job_id: attempt.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            fence_generation: attempt.fence_generation,
        };
        let manifest = crate::remote_attempt_log_store::load_remote_attempt_log_manifest(state_dir, &scope, policy)
            .map_err(|error| RunError::Internal(format!("reconciling immutable attempt log: {error}")))?;
        let observed = remote_attempt_log_control_summary(&manifest, retention_policy);
        if job.immutable_log.as_ref() == Some(&observed) {
            continue;
        }
        // An attempt that has appended no record keeps no summary on disk. Its
        // empty summary is derived on every load, so filling it in is not a
        // durable change: a read must not advance the persisted revision that
        // other holders of this coordinator state are fenced against.
        let is_unlogged_attempt = job.immutable_log.is_none() && manifest.next_cursor == 0;
        if !is_unlogged_attempt {
            is_changed = true;
        }
        job.immutable_log = Some(observed);
    }
    debug_assert!(state.jobs.len() <= MAX_REMOTE_STATUS_ITEMS);
    debug_assert!(state.jobs.values().all(|job| job.current_attempt.is_none() || job.immutable_log.is_some()));
    Ok(is_changed)
}

pub fn save_coordinator_state(state_dir: &Path, state: &RemoteCoordinatorState) -> Result<(), RunError> {
    let save = coordinator_merge::begin_save(state_dir, state)?;
    gateway::validate(&state.gateway_attempts, state).map_err(RunError::Internal)?;
    let path = coordinator_state_path(state_dir);
    let parent = path
        .parent()
        .ok_or_else(|| RunError::Internal("coordinator state path has no parent".to_string()))?;
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating coordinator state dir {}: {err}", parent.display())))?;
    let rendered = serde_json::to_string_pretty(&save.snapshot())
        .map_err(|err| RunError::Internal(format!("serializing coordinator state: {err}")))?;
    let tmp = path.with_extension(TEMP_FILE_EXTENSION);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|err| RunError::Internal(format!("opening coordinator state temp {}: {err}", tmp.display())))?;
    file.write_all(format!("{rendered}\n").as_bytes())
        .map_err(|err| RunError::Internal(format!("writing coordinator state temp {}: {err}", tmp.display())))?;
    file.sync_all()
        .map_err(|err| RunError::Internal(format!("syncing coordinator state temp {}: {err}", tmp.display())))?;
    drop(file);
    fs::rename(&tmp, &path)
        .map_err(|err| RunError::Internal(format!("committing coordinator state {}: {err}", path.display())))?;
    sync_coordinator_state_parent(parent)?;
    // The save lock is released by `commit`, so observe the committed files
    // while the lock still serializes the next writer.
    debug_assert!(path.exists());
    debug_assert!(!tmp.exists());
    save.commit();
    Ok(())
}

#[cfg(unix)]
fn sync_coordinator_state_parent(parent: &Path) -> Result<(), RunError> {
    let directory = fs::File::open(parent)
        .map_err(|err| RunError::Internal(format!("opening coordinator state dir {}: {err}", parent.display())))?;
    directory
        .sync_all()
        .map_err(|err| RunError::Internal(format!("syncing coordinator state dir {}: {err}", parent.display())))
}

#[cfg(not(unix))]
fn sync_coordinator_state_parent(_parent: &Path) -> Result<(), RunError> {
    Ok(())
}

pub fn cmd_remote(
    action: crate::RemoteAction,
    ctx: &crate::RunContext,
    endpoint_binding_config: Option<&Path>,
) -> Result<(), RunError> {
    let output_dir = &ctx.store;
    let state_dir = &ctx.resolved_state_dir;
    let store_prefix = ctx.store_prefix.as_str();
    let backend = ctx.store_backend;
    let json_output = ctx.json;
    match action {
        #[cfg(target_os = "linux")]
        crate::RemoteAction::Gateway { action } => crate::nix_gateway::api_host::command(ctx, action),
        crate::RemoteAction::UsageExecutor => usage_child::run_stdio_executor_child().map_err(RunError::Internal),
        crate::RemoteAction::Ticket { action } => cmd_remote_ticket(action, state_dir, json_output),
        crate::RemoteAction::Status {
            endpoint_id,
            concurrency,
        } => cmd_remote_status(endpoint_id, concurrency, state_dir, json_output),
        crate::RemoteAction::Debug { action } => {
            crate::remote_failure_debug::cmd_remote_failure_debug(action, state_dir, json_output)
        }
        crate::RemoteAction::Live { action } => crate::run_remote_live_command(ctx, action),
        crate::RemoteAction::Pool { action } => crate::remote_build::pool_config::cmd_remote_pool(action, json_output),
        crate::RemoteAction::Serve {
            endpoint_id,
            binding,
            signing_key_id,
            executor,
            present_input_refs,
            execution_state_dir,
            usage_cgroup_root,
            secret_manifest,
            secret_profile,
            secret_provider,
        } => cmd_remote_serve(RemoteServeCommandInput {
            endpoint_id,
            binding,
            fixture_signing_key_id: signing_key_id,
            executor,
            present_input_refs,
            output_dir,
            state_dir,
            endpoint_binding_config,
            execution_state_dir: execution_state_dir.as_deref().unwrap_or(state_dir),
            usage_cgroup_root,
            backend,
            store_prefix,
            json_output,
            secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest {
                manifest_path: secret_manifest,
                profile: secret_profile,
                provider: secret_provider,
            },
        }),
    }
}

struct RemoteServeExecutorInput<'a> {
    executor: crate::RemoteServeExecutor,
    endpoint_id: &'a str,
    fixture_signing_key_id: String,
    output_dir: &'a Path,
    coordinator_state_dir: &'a Path,
    state_dir: &'a Path,
    backend: crunch_store::StoreBackend,
    store_prefix: &'a str,
}

fn remote_serve_executor(
    input: RemoteServeExecutorInput<'_>,
    keypair: crunch_build::KeyPair,
) -> Result<(String, Option<RemoteLocalBuildExecutor>), RunError> {
    let signing_key_id = keypair.verifying_key.name().to_string();
    let is_default_fixture_key = input.fixture_signing_key_id == "builder-key";
    if !is_default_fixture_key && input.fixture_signing_key_id != signing_key_id {
        return Err(RunError::Internal("remote-builder-signing-key-override-forbidden".to_string()));
    }
    match input.executor {
        crate::RemoteServeExecutor::Fixture => Ok((signing_key_id, None)),
        crate::RemoteServeExecutor::LocalBuild => {
            let trusted_keys = vec![keypair.verifying_key.clone()];
            let local = RemoteLocalBuildExecutor {
                endpoint_id: input.endpoint_id.to_string(),
                coordinator_state_dir: input.coordinator_state_dir.to_path_buf(),
                state_dir: input.state_dir.to_path_buf(),
                backend: input.backend,
                output_dir: input.output_dir.to_path_buf(),
                store_prefix: input.store_prefix.to_string(),
                keypair,
                trusted_keys,
                trust_unsigned: false,
                verbose: false,
            };
            Ok((local.signing_key_id(), Some(local)))
        }
    }
}

fn validate_input_transfer_manifest_frame(
    request: &ConcreteBuildRequest,
    transfer: &RemoteTransferManifestFrame,
    policy: RemoteTransferPolicy,
) -> Result<crunch_build::distributed::CanonicalRemoteTransferManifest, String> {
    let mode = core_transfer_mode(transfer.actual_mode);
    crunch_remote_core::transfer::validate_production_input_manifest_mode(
        transfer.direction == crate::remote_transfer::RemoteTransferDirection::Upload,
        mode,
        transfer.fallback_reason.is_some(),
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let canonical = canonicalize_remote_transfer_manifest(transfer.manifest.clone(), policy)
        .map_err(|reason| reason.as_str().to_string())?;
    crunch_remote_core::transfer::validate_production_input_manifest_scope(
        crunch_remote_core::transfer::ProductionInputManifestFacts {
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
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let expected_content = remote_input_requested_content_digest(request)?;
    crunch_remote_core::transfer::validate_production_input_manifest_content_binding(
        crunch_remote_core::transfer::ProductionContentBinding {
            expected_content_blake3: expected_content.as_str(),
            actual_content_blake3: canonical.manifest.requested_content_blake3.as_str(),
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let expected_ids = request
        .input_refs
        .iter()
        .map(|input_ref| remote_input_nar_artifact_id(input_ref))
        .collect::<Result<Vec<_>, _>>()?;
    crunch_remote_core::transfer::validate_production_input_manifest_artifacts(
        expected_ids.iter().map(RemoteTransferArtifactId::as_str),
        canonical
            .manifest
            .artifacts
            .iter()
            .map(|artifact| (artifact.artifact_id.as_str(), artifact.artifact_kind == RemoteTransferArtifactKind::Nar)),
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let artifact_count = usize::try_from(canonical.artifact_count)
        .map_err(|_| "remote-input-transfer-artifact-count-overflow".to_string())?;
    assert_eq!(artifact_count, request.input_refs.len());
    assert!(canonical.total_bytes <= policy.total_bytes_max);
    Ok(canonical)
}

struct RemoteProductionServerContext<'a> {
    builder: &'a RemoteLoopbackBuilder,
    verifier_key: &'a std::sync::Arc<TicketVerifierKey>,
    executor: &'a RemoteLocalBuildExecutor,
    secret_request: Option<&'a crate::remote_service_secrets::RemoteServiceSecretRequest>,
    usage_cgroup_root: Option<&'a Path>,
    credential_state_dir: &'a Path,
    binding_config: Option<&'a endpoint_config::RemoteEndpointBindingConfig>,
    execution_state_dir: &'a Path,
    authenticated_client_endpoint: Option<String>,
    /// Operator-loaded authority for holder-attenuated presentations. Absent
    /// means a presented grant fails closed; bearer-only admission is unchanged.
    attenuation_verifier: Option<&'a crate::nix_gateway::authority::GatewayVerifier>,
}

struct RemoteProductionServerOpening {
    hello: RemoteHello,
    server_now_unix_s: u64,
    max_upload_bytes: u64,
    request: ConcreteBuildRequest,
    policy: RemoteTransferPolicy,
    missing: Vec<String>,
    accepted_capabilities: Vec<String>,
    is_trace_negotiated: bool,
    trace_context_health: RemoteTraceContextHealth,
}

struct CommittedRemoteTicketAdmission {
    server_now_unix_s: u64,
    max_upload_bytes: u64,
}

fn serve_stdio_remote_production_once(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: RemoteProductionServerContext<'_>,
) -> Result<(), String> {
    let mut commit = |auth: &TicketAuthRequest,
                      request: &ConcreteBuildRequest,
                      admission: &endpoint::EndpointAdmissionGuard,
                      session: &mut crunch_remote_core::effect::EffectSession<'_>| {
        commit_remote_ticket_admission(&context, auth, request, session, admission)
    };
    serve_stdio_remote_production_once_with_commit(reader, writer, &context, &mut commit)
}

fn serve_stdio_remote_production_once_with_commit(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: &RemoteProductionServerContext<'_>,
    commit: &mut impl FnMut(
        &TicketAuthRequest,
        &ConcreteBuildRequest,
        &endpoint::EndpointAdmissionGuard,
        &mut crunch_remote_core::effect::EffectSession<'_>,
    ) -> Result<CommittedRemoteTicketAdmission, String>,
) -> Result<(), String> {
    let opening_plan = operation::plan(operation::RemoteOperation::ServerOpening).map_err(|error| error.to_string())?;
    let mut opening = read_remote_production_opening(reader, context)?;
    operation::classify(&opening_plan, operation::RemoteOperationFacts::ServerOpening {
        expected_endpoint: &context.builder.endpoint_id,
        observed_endpoint: &opening.2.binding().spec.name,
        expected_prefix: &context.builder.store_prefix,
        observed_prefix: &opening.1.request.store_prefix,
        request_id: &opening.1.request.request_id,
        outputs: opening.1.request.expected_outputs.len(),
    })
    .map_err(|error| error.to_string())?;
    let attempt = opening
        .1
        .request
        .production_attempt
        .as_ref()
        .ok_or_else(|| "remote-production-attempt-missing".to_string())?;
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &opening.1.request.request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &attempt.job_id,
            attempt_id: &attempt.attempt_id,
            fence_generation: attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Worker,
    )
    .map_err(|reason| format!("remote-effect-{reason:?}"))?;
    let committed = commit(&opening.0, &opening.1.request, &opening.2, &mut session)?;
    opening.1.server_now_unix_s = committed.server_now_unix_s;
    opening.1.max_upload_bytes = committed.max_upload_bytes;
    write_remote_production_admission(writer, context.builder, &opening.1, &mut session)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|err| format!("remote production runtime: {err}"))?;
    let uploaded_bytes = receive_remote_production_inputs(reader, writer, context, &opening.1, &runtime, &mut session)?;
    send_remote_production_result(
        reader,
        writer,
        context,
        RemoteProductionResultInput {
            opening: &opening.1,
            runtime: &runtime,
            uploaded_bytes,
        },
        &mut session,
        &mut ProductionClockPort,
    )?;
    debug_assert!(!opening.1.request.request_id.is_empty());
    debug_assert!(uploaded_bytes <= MAX_REMOTE_UPLOAD_BYTES);
    Ok(())
}

fn read_remote_production_opening(
    reader: &mut impl Read,
    context: &RemoteProductionServerContext<'_>,
) -> Result<(TicketAuthRequest, RemoteProductionServerOpening, endpoint::EndpointAdmissionGuard), String> {
    let builder = context.builder;
    let hello = match read_expected_remote_frame(reader, RemoteFrameKind::Hello)? {
        RemoteFrame::Hello { hello } => hello,
        _ => return Err("remote-hello-frame-invalid".to_string()),
    };
    let accepted = expect_accepted_hello(&hello, builder)?;
    let is_trace_negotiated = accepted
        .accepted_capabilities
        .iter()
        .any(|capability| capability == REMOTE_TRACE_CONTEXT_CAPABILITY);
    let trace_context_health = read_remote_server_trace_context(reader, is_trace_negotiated)?;
    let auth = match read_expected_remote_frame(reader, RemoteFrameKind::AuthTicket)? {
        RemoteFrame::AuthTicket { auth } => auth,
        _ => return Err("remote-auth-ticket-frame-invalid".to_string()),
    };
    let request = match read_expected_remote_frame(reader, RemoteFrameKind::BuildRequest)? {
        RemoteFrame::BuildRequest { request } => request,
        _ => return Err("remote-build-request-frame-invalid".to_string()),
    };
    let config = context.binding_config.ok_or("remote-production-endpoint-binding-config-required")?;
    let presented = request.endpoint_binding.as_ref().ok_or("remote-production-endpoint-binding-required")?;
    if presented.spec.name != builder.endpoint_id || request.store_prefix != builder.store_prefix {
        return Err("remote-production-endpoint-binding-mismatch".into());
    }
    let now = remote_cli_now_unix_s(&request.request_id)?;
    let admission = config.admit_build(presented, now, &builder.store_prefix).map_err(|error| error.to_string())?;
    let policy = request.transfer_policy.ok_or_else(|| "remote-production-transfer-policy-missing".to_string())?;
    policy.validate().map_err(|reason| reason.as_str().to_string())?;
    let input_manifest = match read_expected_remote_frame(reader, RemoteFrameKind::InputManifest)? {
        RemoteFrame::InputManifest { manifest } => manifest,
        _ => return Err("remote-input-manifest-frame-invalid".to_string()),
    };
    validate_input_manifest(&input_manifest, &request)?;
    let missing = derive_missing_inputs(&input_manifest.input_refs, &builder.present_input_refs)?;
    Ok((
        auth,
        RemoteProductionServerOpening {
            hello,
            server_now_unix_s: 0,
            max_upload_bytes: 0,
            request,
            policy,
            missing,
            accepted_capabilities: accepted.accepted_capabilities,
            is_trace_negotiated,
            trace_context_health,
        },
        admission,
    ))
}

fn write_remote_production_admission(
    writer: &mut impl Write,
    builder: &RemoteLoopbackBuilder,
    opening: &RemoteProductionServerOpening,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<(), String> {
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::AuthOk {
            auth: RemoteAuthOk {
                builder_signing_keys: vec![builder.signing_key_id.clone()],
                accepted_capabilities: opening.accepted_capabilities.clone(),
            },
        },
        session,
    )?;
    if opening.is_trace_negotiated {
        write_remote_production_control_frame(
            writer,
            &RemoteFrame::TraceContextAck {
                acknowledgement: RemoteTraceContextAck {
                    health: opening.trace_context_health.clone(),
                },
            },
            session,
        )?;
    }
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::MissingInputs {
            request_id: opening.request.request_id.clone(),
            refs: opening.missing.clone(),
        },
        session,
    )?;
    debug_assert!(!opening.trace_context_health.reason_code.is_empty());
    debug_assert!(opening.missing.len() <= MAX_REMOTE_INPUT_REFS);
    Ok(())
}

fn commit_remote_ticket_admission(
    context: &RemoteProductionServerContext<'_>,
    auth: &TicketAuthRequest,
    request: &ConcreteBuildRequest,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    admission: &endpoint::EndpointAdmissionGuard,
) -> Result<CommittedRemoteTicketAdmission, String> {
    if request.endpoint_binding.as_ref() != Some(admission.binding()) {
        return Err("remote-production-endpoint-binding-mismatch".into());
    }
    let attenuation = attenuated_admission::AttenuationAdmission {
        verifier: context.attenuation_verifier,
        endpoint_id: &admission.binding().spec.name,
        project_scope: &admission.binding().spec.scope,
    };
    commit_remote_ticket_admission_for_state(
        context.credential_state_dir,
        context.verifier_key,
        context.authenticated_client_endpoint.as_deref(),
        auth,
        request,
        session,
        Some(&attenuation),
    )
}

struct ProductionTicketPersistencePort<'a> {
    state_dir: &'a Path,
    request_id: &'a str,
    loaded: Option<RemoteTicketState>,
    pending_snapshot: Option<&'a RemoteTicketState>,
}

impl crunch_remote_app::AttemptPersistencePort for ProductionTicketPersistencePort<'_> {
    fn load(&mut self, request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        self.check_request(request_id)?;
        self.loaded = Some(load_ticket_state(self.state_dir).map_err(|error| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::AttemptPersistence,
            reason: error.to_string(),
        })?);
        Ok(())
    }

    fn persist(&mut self, request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        self.check_request(request_id)?;
        let snapshot = self.pending_snapshot.ok_or_else(|| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::AttemptPersistence,
            reason: "remote-ticket-state-snapshot-missing".to_string(),
        })?;
        save_ticket_state(self.state_dir, snapshot).map_err(|error| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::AttemptPersistence,
            reason: error.to_string(),
        })
    }
}

impl ProductionTicketPersistencePort<'_> {
    fn check_request(&self, request_id: &str) -> Result<(), crunch_remote_app::PortError> {
        if request_id != self.request_id {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::AttemptPersistence,
                reason: "remote-ticket-persistence-command-binding-mismatch".to_string(),
            });
        }
        Ok(())
    }
}

struct ProductionClockPort;

impl crunch_remote_app::ClockObservationPort for ProductionClockPort {
    fn now_unix_s(&mut self) -> Result<u64, crunch_remote_app::PortError> {
        crate::unix_time_now_s().map_err(|error| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Clock,
            reason: error.to_string(),
        })
    }
}

struct ProductionTicketVerificationPort<'a> {
    request_id: &'a str,
    ticket: &'a RemoteTicket,
    auth: &'a TicketAuthRequest,
    now_unix_s: u64,
    authenticated_client_endpoint: Option<&'a str>,
}

impl crunch_remote_app::CredentialVerificationPort for ProductionTicketVerificationPort<'_> {
    fn verify(&mut self, request_id: &str, credential: &[u8]) -> Result<(), crunch_remote_app::PortError> {
        if request_id != self.request_id || credential != self.auth.secret.as_bytes() {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Credentials,
                reason: "remote-ticket-credential-command-binding-mismatch".to_string(),
            });
        }
        expect_authorized_ticket(self.ticket, self.auth, RemoteTicketAuthFacts {
            server_now_unix_s: self.now_unix_s,
            authenticated_client_endpoint: self.authenticated_client_endpoint,
        })
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Credentials,
            reason,
        })
    }
}

fn commit_remote_ticket_admission_for_state(
    credential_state_dir: &Path,
    verifier_key: &std::sync::Arc<TicketVerifierKey>,
    authenticated_client_endpoint: Option<&str>,
    auth: &TicketAuthRequest,
    request: &ConcreteBuildRequest,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    attenuation: Option<&attenuated_admission::AttenuationAdmission<'_>>,
) -> Result<CommittedRemoteTicketAdmission, String> {
    let _guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(credential_state_dir)
        .map_err(|error| error.to_string())?;
    let mut persistence = ProductionTicketPersistencePort {
        state_dir: credential_state_dir,
        request_id: &request.request_id,
        loaded: None,
        pending_snapshot: None,
    };
    crunch_remote_app::load_attempt(session, &mut persistence, &request.request_id)
        .map_err(remote_application_error)?;
    let mut state =
        persistence.loaded.take().ok_or_else(|| "remote-ticket-state-loaded-snapshot-missing".to_string())?;
    state.bind_active_verifier_key(verifier_key);
    let server_now_unix_s = crunch_remote_app::observe_clock(session, &mut ProductionClockPort, &request.request_id)
        .map_err(remote_application_error)?;
    let ticket = state
        .tickets
        .get(&auth.ticket_id)
        .ok_or_else(|| format!("unknown-remote-ticket-{}", auth.ticket_id))?;
    crunch_remote_app::verify_credentials(
        session,
        &mut ProductionTicketVerificationPort {
            request_id: &request.request_id,
            ticket,
            auth,
            now_unix_s: server_now_unix_s,
            authenticated_client_endpoint,
        },
        &request.request_id,
        auth.secret.as_bytes(),
    )
    .map_err(remote_application_error)?;
    validate_concrete_request(request, ticket)?;
    let admitted_chain =
        admit_attenuated_presentation_before_redemption(attenuation, auth, request, server_now_unix_s)?;
    let max_upload_bytes = ticket.max_upload_bytes;
    let redeemed = redeem_and_commit_ticket_state(&mut state, &auth.ticket_id, &mut |candidate| {
        let mut persistence = ProductionTicketPersistencePort {
            state_dir: credential_state_dir,
            request_id: &request.request_id,
            loaded: None,
            pending_snapshot: Some(candidate),
        };
        crunch_remote_app::persist_attempt(session, &mut persistence, &request.request_id)
            .map_err(|_| "remote-ticket-state-commit-failed".to_string())
    });
    if let Err(error) = redeemed {
        if admitted_chain.is_some() {
            tracing::debug!(
                target: "mantle::remote::attenuation",
                reason = "redemption-failed-after-verified-grant-nonce-consumed",
                "attenuated admission aborted"
            );
        }
        return Err(error);
    }
    if let Some(chain) = admitted_chain.as_ref() {
        log_attenuated_admission(chain);
    }
    Ok(CommittedRemoteTicketAdmission {
        server_now_unix_s,
        max_upload_bytes,
    })
}

/// A presented holder-attenuated grant must verify against this exact request
/// with the receiver's own clock and authority before the ticket is redeemed.
/// Legacy bearer admission (no presentation) is untouched: attenuation is
/// advisory, not enforcing. A denial returns one constant string in the protocol
/// (no job, path, caveat or reason). The reason code is emitted ONLY at `debug`
/// level: the default stderr stays silent, because under ssh-stdio the client
/// relays the remote's stderr to the sender, so debug logging must not be enabled
/// where the peer is untrusted. A verified grant has consumed its holder nonce
/// even if redemption then fails.
// r[impl mantle.authority_attenuation.attenuated_remote_grant]
fn admit_attenuated_presentation_before_redemption(
    attenuation: Option<&attenuated_admission::AttenuationAdmission<'_>>,
    auth: &TicketAuthRequest,
    request: &ConcreteBuildRequest,
    server_now_unix_s: u64,
) -> Result<Option<authority_caveats::EffectiveCaveatChain>, String> {
    let Some(presentation) = auth.attenuated_grant.as_ref() else {
        return Ok(None);
    };
    let outcome = match attenuation {
        Some(attenuation) => {
            attenuated_admission::admit_presented_grant(attenuation, presentation, request, server_now_unix_s)
        }
        None => Err(attenuated_admission::DenialReason::NoOperatorAuthority),
    };
    match outcome {
        Ok(chain) => Ok(Some(chain)),
        Err(reason) => {
            // Debug level only; never include the request id, caveats or paths.
            tracing::debug!(target: "mantle::remote::attenuation", reason = reason.code(), "attenuated grant denied");
            Err(attenuated_admission::ATTENUATED_GRANT_DENIED.to_string())
        }
    }
}

/// A presented grant must never be silently ignored by an admission path that
/// cannot enforce it (fixture executor, loopback, frame-level admission).
fn refuse_presentation_on_non_enforcing_path(auth: &TicketAuthRequest) -> Result<(), String> {
    if auth.attenuated_grant.is_none() {
        return Ok(());
    }
    tracing::debug!(
        target: "mantle::remote::attenuation",
        reason = attenuated_admission::DenialReason::UnenforcedPath.code(),
        "attenuated grant denied"
    );
    Err(attenuated_admission::ATTENUATED_GRANT_DENIED.to_string())
}

/// Audit line for an admitted grant, emitted only after the ticket redemption
/// committed, at `info` level (default stderr is `warn`, so it is silent unless
/// the operator raises the level). The report is redacted but contains the
/// grant's own patterns; under ssh-stdio a raised level is relayed to the peer.
fn log_attenuated_admission(chain: &authority_caveats::EffectiveCaveatChain) {
    if let Ok(report) = serde_json::to_string(chain) {
        tracing::info!(
            target: "mantle::remote::attenuation",
            effective_caveat_chain = %report,
            "attenuated grant admitted"
        );
    }
    debug_assert!(chain.caveats.len() <= crunch_remote_core::caveat::MAX_CHAIN);
}

fn read_remote_server_trace_context(
    reader: &mut impl Read,
    is_trace_negotiated: bool,
) -> Result<RemoteTraceContextHealth, String> {
    if !is_trace_negotiated {
        return Ok(accept_remote_trace_context(false, None, None).1);
    }
    let context = match read_expected_remote_frame(reader, RemoteFrameKind::TraceContext)? {
        RemoteFrame::TraceContext { context } => context,
        _ => return Err("remote-trace-context-frame-invalid".to_string()),
    };
    let health = match context {
        Some(context) => accept_remote_trace_context(true, Some(&context.traceparent), context.tracestate.as_deref()).1,
        None => accept_remote_trace_context(true, None, None).1,
    };
    debug_assert!(!health.reason_code.is_empty());
    debug_assert!(is_trace_negotiated);
    Ok(health)
}

fn receive_remote_production_inputs(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: &RemoteProductionServerContext<'_>,
    opening: &RemoteProductionServerOpening,
    runtime: &tokio::runtime::Runtime,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<u64, String> {
    let max_upload_bytes = opening.max_upload_bytes;
    let uploaded_bytes = if opening.request.input_refs.is_empty() {
        0
    } else {
        let mut port = ProductionInputTransferPort {
            reader,
            writer,
            context,
            opening,
            runtime,
        };
        crunch_remote_app::receive_inputs(
            session,
            &mut port,
            &opening.request.request_id,
            crunch_remote_app::TransferEffectLimits {
                bytes_max: max_upload_bytes,
                time_secs_max: 0,
            },
        )
        .map_err(remote_application_error)?
    };
    validate_missing_uploads(&opening.missing, &opening.missing, uploaded_bytes, max_upload_bytes)?;
    debug_assert!(uploaded_bytes <= max_upload_bytes);
    Ok(uploaded_bytes)
}

struct ProductionInputTransferPort<'a, R: Read, W: Write> {
    reader: &'a mut R,
    writer: &'a mut W,
    context: &'a RemoteProductionServerContext<'a>,
    opening: &'a RemoteProductionServerOpening,
    runtime: &'a tokio::runtime::Runtime,
}

impl<R: Read, W: Write> crunch_remote_app::InputTransferPort for ProductionInputTransferPort<'_, R, W> {
    fn receive(&mut self, request_id: &str, bytes_max: u64) -> Result<u64, crunch_remote_app::PortError> {
        if request_id != self.opening.request.request_id || bytes_max != self.opening.max_upload_bytes {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::InputTransfer,
                reason: "remote-input-transfer-command-binding-mismatch".to_string(),
            });
        }
        receive_remote_production_input_transfer(
            self.reader,
            self.writer,
            self.context,
            RemoteProductionInputTransferInput {
                opening: self.opening,
                runtime: self.runtime,
                max_upload_bytes: bytes_max,
            },
        )
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::InputTransfer,
            reason,
        })
    }
}

fn redeem_and_commit_ticket_state(
    state: &mut RemoteTicketState,
    ticket_id: &str,
    commit_ticket_state: &mut impl FnMut(&RemoteTicketState) -> Result<(), String>,
) -> Result<(), String> {
    let ticket = state.tickets.get_mut(ticket_id).ok_or_else(|| "remote-production-ticket-disappeared".to_string())?;
    let uses_before = ticket.uses_remaining;
    redeem_after_queue(ticket, true)?;
    if commit_ticket_state(state).is_err() {
        let ticket =
            state.tickets.get_mut(ticket_id).ok_or_else(|| "remote-production-ticket-disappeared".to_string())?;
        ticket.uses_remaining = uses_before;
        return Err("remote-ticket-state-commit-failed".to_string());
    }
    debug_assert_eq!(
        state.tickets.get(ticket_id).and_then(|ticket| ticket.uses_remaining.checked_add(1)),
        Some(uses_before)
    );
    Ok(())
}

struct RemoteProductionInputTransferInput<'a> {
    opening: &'a RemoteProductionServerOpening,
    runtime: &'a tokio::runtime::Runtime,
    max_upload_bytes: u64,
}

fn receive_remote_production_input_transfer(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: &RemoteProductionServerContext<'_>,
    input: RemoteProductionInputTransferInput<'_>,
) -> Result<u64, String> {
    let opening = input.opening;
    let transfer = match read_expected_remote_frame(reader, RemoteFrameKind::TransferManifest)? {
        RemoteFrame::TransferManifest { transfer } => transfer,
        _ => return Err("remote-transfer-manifest-frame-invalid".to_string()),
    };
    let canonical = validate_input_transfer_manifest_frame(&opening.request, &transfer, opening.policy)?;
    if !crunch_remote_core::transfer::upload_within_ticket_and_global_limit(
        crunch_remote_core::transfer::UploadByteLimits {
            uploaded_bytes: canonical.total_bytes,
            ticket_max_bytes: input.max_upload_bytes,
            global_max_bytes: MAX_REMOTE_UPLOAD_BYTES,
        },
    ) {
        return Err("upload-byte-limit-exceeded".to_string());
    }
    let receiver_root = crate::remote_transfer::remote_transfer_receiver_root(
        context.execution_state_dir,
        &canonical.manifest.session_id,
    );
    let lease_expires_unix_s = opening
        .server_now_unix_s
        .checked_add(REMOTE_TRANSFER_LEASE_DURATION_SECS)
        .ok_or_else(|| "remote-transfer-lease-expiry-overflow".to_string())?;
    let mut session = crate::remote_transfer::begin_remote_transfer_receive(
        transfer.manifest,
        &transfer.manifest_digest_blake3,
        opening.policy,
        context.execution_state_dir,
        &receiver_root,
        crate::remote_transfer::RemoteTransferRunOptions {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            interrupt_after_chunks: None,
            now_unix_s: opening.server_now_unix_s,
            lease_expires_unix_s,
            admission: crate::remote_transfer::RemoteTransferAdmissionFacts {
                required_closure_metadata_verified: true,
                path_info_admitted: true,
            },
        },
    )?;
    receive_remote_transfer_interactively(reader, writer, &mut session, RemoteTransferReceiveInput {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        state_dir: None,
        attempt: None,
        interrupt_after_chunks: None,
    })?;
    let runtime_transfer_receipt = session.finish()?;
    write_remote_control_frame(writer, &RemoteFrame::TransferComplete {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        report: runtime_transfer_receipt.clone(),
    })?;
    remote_local_store_config(context.executor)
        .preflight_backend_identity()
        .map_err(|err| format!("remote-streamed-input-open-store: {err}"))?;
    let mutation_guard = crunch_store::StoreMutationGuard::acquire_wait(&context.executor.state_dir)
        .map_err(|err| format!("remote-streamed-input-mutation-lock: {err}"))?;
    let mut store = input.runtime.block_on(open_remote_local_executor_store(context.executor))?;
    if context.executor.backend == crunch_store::StoreBackend::Casita {
        input
            .runtime
            .block_on(store.recover_casita_gc_under_guard(&mutation_guard))
            .map_err(|err| format!("remote-streamed-input-recover-casita-gc: {err}"))?;
    }
    input
        .runtime
        .block_on(materialize_streamed_remote_inputs(&store, &opening.request, &canonical, &receiver_root))?;
    debug_assert!(runtime_transfer_receipt.transferred_bytes <= input.max_upload_bytes);
    debug_assert!(canonical.total_bytes <= input.max_upload_bytes);
    Ok(runtime_transfer_receipt.transferred_bytes)
}

struct ProductionExecutorPort<'a> {
    executor: &'a RemoteLocalBuildExecutor,
    request: &'a ConcreteBuildRequest,
    plan: &'a RemoteExecutablePlan,
    upload: &'a RemoteInputUpload,
    builder_signing_key_id: &'a str,
    created_unix_s: u64,
    verified_outcome: Option<RemoteExecutionOutcome>,
    secret_request: Option<&'a crate::remote_service_secrets::RemoteServiceSecretRequest>,
    usage_cgroup_root: Option<&'a Path>,
    verified_usage: Option<usage::RemoteUsageCompletion>,
}

impl crunch_remote_app::ExecutorPort for ProductionExecutorPort<'_> {
    fn launch(
        &mut self,
        command: crunch_remote_app::ExecutorCommand<'_>,
    ) -> Result<crunch_remote_app::ExecutionFacts, crunch_remote_app::PortError> {
        if command.request_id != self.request.request_id
            || command.plan_digest_blake3 != self.plan.plan_digest_blake3
            || command.upload_bytes != self.upload.byte_count
            || command.expected_outputs != u32::try_from(self.request.expected_outputs.len()).unwrap_or(u32::MAX)
            || command.timeout_secs != self.request.build_time_limit_secs
        {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Executor,
                reason: "remote-executor-command-binding-mismatch".to_string(),
            });
        }
        let execution = match self.secret_request {
            Some(secrets) => usage_child::execute_measured(
                self.executor,
                self.request,
                self.plan,
                self.upload,
                self.created_unix_s,
                secrets,
                self.usage_cgroup_root,
            )
            .and_then(|measured| {
                self.verified_usage = Some(measured.completion);
                measured.outcome
            }),
            // In-process protocol fixtures do not pretend to have production
            // child observations. Only the real stdio worker supplies secrets.
            None => self.executor.execute_at_unix_s(self.request, self.plan, self.upload, self.created_unix_s),
        };
        let output = execution.map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Executor,
            reason,
        })?;
        validate_remote_execution_outcome(&output, self.request, self.plan)
            .and_then(|()| {
                validate_remote_execution_output_pathinfos(
                    &output.outputs,
                    self.builder_signing_key_id,
                    &self.request.store_prefix,
                )
            })
            .map_err(|reason| crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Executor,
                reason,
            })?;
        let output_digest_blake3 = *blake3::Hash::from_hex(&output.output_digest_blake3)
            .map_err(|_| crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::Executor,
                reason: "remote-execution-output-digest-invalid".to_string(),
            })?
            .as_bytes();
        let outputs = u32::try_from(output.outputs.len()).map_err(|_| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Executor,
            reason: "remote-execution-output-count-exceeded".to_string(),
        })?;
        self.verified_outcome = Some(output);
        Ok(crunch_remote_app::ExecutionFacts {
            outputs,
            output_digest_blake3,
        })
    }
}

fn remote_application_error(error: crunch_remote_app::ApplicationError) -> String {
    match error {
        crunch_remote_app::ApplicationError::Port(error) => error.reason,
        crunch_remote_app::ApplicationError::Decision(reason) => format!("remote-effect-{reason:?}"),
    }
}

struct RemoteProductionResultInput<'a> {
    opening: &'a RemoteProductionServerOpening,
    runtime: &'a tokio::runtime::Runtime,
    uploaded_bytes: u64,
}

fn send_remote_production_result(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: &RemoteProductionServerContext<'_>,
    input: RemoteProductionResultInput<'_>,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    clock: &mut impl crunch_remote_app::ClockObservationPort,
) -> Result<(), String> {
    let opening = input.opening;
    let attempt = opening
        .request
        .production_attempt
        .as_ref()
        .ok_or_else(|| "remote-production-attempt-missing".to_string())?;
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::BuildQueued {
            request_id: opening.request.request_id.clone(),
            session_id: attempt.attempt_id.as_str().to_string(),
        },
        session,
    )?;
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::BuildStarted {
            request_id: opening.request.request_id.clone(),
        },
        session,
    )?;
    let plan = plan_remote_executable_request(&opening.request)?;
    let upload = RemoteInputUpload {
        request_id: opening.request.request_id.clone(),
        refs: opening.missing.clone(),
        byte_count: input.uploaded_bytes,
        artifacts: Vec::new(),
        streamed: true,
    };
    let created_unix_s = crunch_remote_app::observe_clock(session, clock, &opening.request.request_id)
        .map_err(remote_application_error)?;
    let mut executor_port = ProductionExecutorPort {
        executor: context.executor,
        request: &opening.request,
        plan: &plan,
        upload: &upload,
        builder_signing_key_id: &context.builder.signing_key_id,
        created_unix_s,
        verified_outcome: None,
        secret_request: context.secret_request,
        usage_cgroup_root: context.usage_cgroup_root,
        verified_usage: None,
    };
    let facts = crunch_remote_app::execute(session, &mut executor_port, crunch_remote_app::ExecutorCommand {
        request_id: &opening.request.request_id,
        plan_digest_blake3: &plan.plan_digest_blake3,
        expected_outputs: u32::try_from(opening.request.expected_outputs.len())
            .map_err(|_| "remote-expected-output-count-exceeded".to_string())?,
        upload_bytes: input.uploaded_bytes,
        timeout_secs: opening.request.build_time_limit_secs,
    });
    let facts = match facts {
        Ok(facts) => facts,
        Err(error) => {
            let report = executor_port
                .verified_usage
                .take()
                .map(|completion| {
                    completion
                        .bind_result(&usage::failure_result_digest(attempt, &opening.request.request_id))
                        .and_then(|usage| usage.sign(&context.executor.keypair))
                })
                .transpose()?;
            let worker_debug = match &error {
                crunch_remote_app::ApplicationError::Port(port) => {
                    crate::remote_failure_debug::parse_remote_worker_failure_debug_report(&port.reason)
                }
                crunch_remote_app::ApplicationError::Decision(_) => None,
            };
            write_remote_production_failure_report(
                writer,
                RemoteProtocolErrorFrame {
                    phase: RemoteFailurePhase::BuildExecution,
                    retry_class: RemoteRetryClass::BuildOutcome,
                    message: format!(
                        "remote-executor-failed{}",
                        worker_debug.map_or_else(String::new, |reference| reference.render_fields())
                    ),
                    usage: report,
                },
                session,
            )?;
            return Err(remote_application_error(error));
        }
    };
    let execution = executor_port
        .verified_outcome
        .take()
        .ok_or_else(|| "remote-execution-verified-outcome-missing".to_string())?;
    debug_assert_eq!(facts.outputs as usize, execution.outputs.len());
    let mut prepared =
        input
            .runtime
            .block_on(prepare_remote_production_output(context.executor, &opening.request, &execution))?;
    prepared.result.usage = executor_port
        .verified_usage
        .take()
        .map(|completion| {
            completion
                .bind_result(&prepared.result.output_digest_blake3)
                .and_then(|usage| usage.sign(&context.executor.keypair))
        })
        .transpose()?;
    send_remote_production_output_transfer(reader, writer, context, opening, &prepared, session)?;
    debug_assert!(is_blake3_hex_digest(&execution.output_digest_blake3));
    debug_assert_eq!(execution.outputs.len(), opening.request.expected_outputs.len());
    Ok(())
}

fn send_remote_production_output_transfer(
    reader: &mut impl Read,
    writer: &mut impl Write,
    context: &RemoteProductionServerContext<'_>,
    opening: &RemoteProductionServerOpening,
    prepared: &PreparedRemoteProductionOutput,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<(), String> {
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::BuildFinished {
            result: prepared.result.clone(),
        },
        session,
    )?;
    let client_transfer = remote_transfer_capabilities_from_labels(&opening.hello.capabilities);
    let (actual_mode, fallback_reason) =
        production_output_transfer_selection(client_transfer, context.builder.transfer_capabilities)?;
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::TransferManifest {
            transfer: RemoteTransferManifestFrame {
                direction: crate::remote_transfer::RemoteTransferDirection::Download,
                manifest: prepared.transfer.manifest.manifest.clone(),
                manifest_digest_blake3: prepared.transfer.manifest.digest_blake3.clone(),
                actual_mode,
                fallback_reason: fallback_reason.clone(),
            },
        },
        session,
    )?;
    let demand = match read_expected_remote_frame(reader, RemoteFrameKind::TransferDemand)? {
        RemoteFrame::TransferDemand { transfer } => transfer,
        _ => return Err("remote-transfer-demand-frame-invalid".to_string()),
    };
    let mut port = ProductionOutputTransferPort {
        reader,
        writer,
        opening,
        prepared,
        demand,
        builder_signing_key_id: &context.builder.signing_key_id,
        actual_mode,
        fallback_reason,
        wire_report: None,
    };
    crunch_remote_app::transfer_outputs(
        session,
        &mut port,
        &opening.request.request_id,
        crunch_remote_app::TransferEffectLimits {
            bytes_max: opening.policy.total_bytes_max,
            time_secs_max: 0,
        },
    )
    .map_err(remote_application_error)?;
    let transfer_receipt = port
        .wire_report
        .take()
        .ok_or_else(|| "remote-output-transfer-verified-receipt-missing".to_string())?;
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::OutputTransferDone {
            report: transfer_receipt,
        },
        session,
    )?;
    write_remote_production_control_frame(
        writer,
        &RemoteFrame::Done {
            request_id: opening.request.request_id.clone(),
        },
        session,
    )?;
    debug_assert!(is_blake3_hex_digest(&prepared.result.output_digest_blake3));
    debug_assert_eq!(prepared.result.request_id, opening.request.request_id);
    Ok(())
}

struct ProductionOutputTransferPort<'a, R: Read, W: Write> {
    reader: &'a mut R,
    writer: &'a mut W,
    opening: &'a RemoteProductionServerOpening,
    prepared: &'a PreparedRemoteProductionOutput,
    demand: RemoteTransferDemandFrame,
    builder_signing_key_id: &'a str,
    actual_mode: RemoteTransferMode,
    fallback_reason: Option<String>,
    wire_report: Option<RemoteTransferReport>,
}

impl<R: Read, W: Write> crunch_remote_app::OutputTransferPort for ProductionOutputTransferPort<'_, R, W> {
    fn transfer(
        &mut self,
        request_id: &str,
        bytes_max: u64,
    ) -> Result<crunch_remote_app::OutputTransferFacts, crunch_remote_app::PortError> {
        if request_id != self.opening.request.request_id || bytes_max != self.opening.policy.total_bytes_max {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::OutputTransfer,
                reason: "remote-output-transfer-command-binding-mismatch".to_string(),
            });
        }
        let receipt = send_prepared_remote_transfer(self.reader, self.writer, RemoteTransferSendInput {
            prepared: &self.prepared.transfer,
            policy: self.opening.policy,
            direction: crate::remote_transfer::RemoteTransferDirection::Download,
            demand_frame: self.demand.clone(),
            interrupt_after_chunks: None,
        })
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::OutputTransfer,
            reason,
        })?;
        if receipt.manifest_digest_blake3 != self.prepared.transfer.manifest.digest_blake3.as_str() {
            return Err(crunch_remote_app::PortError {
                capability: crunch_remote_app::Capability::OutputTransfer,
                reason: "remote-output-transfer-manifest-digest-mismatch".to_string(),
            });
        }
        let report = production_transfer_report_from_runtime(
            &receipt,
            self.builder_signing_key_id,
            self.actual_mode,
            self.fallback_reason.take(),
        )
        .map_err(|reason| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::OutputTransfer,
            reason,
        })?;
        let facts = crunch_remote_app::OutputTransferFacts {
            transferred_bytes: receipt.transferred_bytes,
            reused_bytes: receipt.reused_bytes,
        };
        self.wire_report = Some(report);
        Ok(facts)
    }
}

struct RemoteServeCommandInput<'a> {
    endpoint_id: String,
    binding: crate::RemoteServeBinding,
    fixture_signing_key_id: String,
    executor: crate::RemoteServeExecutor,
    present_input_refs: Vec<String>,
    output_dir: &'a Path,
    state_dir: &'a Path,
    endpoint_binding_config: Option<&'a Path>,
    execution_state_dir: &'a Path,
    backend: crunch_store::StoreBackend,
    store_prefix: &'a str,
    json_output: bool,
    secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest,
    usage_cgroup_root: Option<PathBuf>,
}

fn cmd_remote_serve(input: RemoteServeCommandInput<'_>) -> Result<(), RunError> {
    match input.binding {
        crate::RemoteServeBinding::Metadata => {
            // This is protocol metadata, not an observed service start or request.
            print_json_or_human(&remote_serve_metadata_json((&input.endpoint_id, "metadata-only")), input.json_output)
        }
        crate::RemoteServeBinding::StdioOnce => {
            let binding_config = if input.executor == crate::RemoteServeExecutor::LocalBuild {
                let path = input
                    .endpoint_binding_config
                    .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))?;
                let config = endpoint_config::RemoteEndpointBindingConfig::load(path)?;
                let startup_now = remote_cli_now_unix_s("remote-serve-startup").map_err(RunError::Internal)?;
                let binding = config
                    .build_endpoint(&input.endpoint_id)
                    .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-mismatch".into()))?;
                config.admit_build(&binding.endpoint_binding, startup_now, input.store_prefix)?;
                Some(config)
            } else {
                None
            };
            if input.executor == crate::RemoteServeExecutor::LocalBuild {
                crunch_store::StoreConfig::new(
                    input.backend,
                    input.execution_state_dir.to_path_buf(),
                    input.output_dir.to_path_buf(),
                    input.store_prefix.to_string(),
                )
                .preflight_backend_identity()
                .map_err(|error| RunError::Internal(format!("remote-local-executor-open-store: {error}")))?;
            }
            let service_keys =
                crate::remote_service_secrets::resolve_remote_service_keys_bounded(&input.secret_request)?;
            let (builder_signing_key_id, local_executor) = remote_serve_executor(
                RemoteServeExecutorInput {
                    executor: input.executor,
                    endpoint_id: &input.endpoint_id,
                    fixture_signing_key_id: input.fixture_signing_key_id,
                    output_dir: input.output_dir,
                    coordinator_state_dir: input.state_dir,
                    state_dir: input.execution_state_dir,
                    backend: input.backend,
                    store_prefix: input.store_prefix,
                },
                service_keys.result_signing_key,
            )?;
            let builder = RemoteLoopbackBuilder {
                endpoint_id: input.endpoint_id,
                store_prefix: input.store_prefix.to_string(),
                supported_capabilities: vec![
                    "delta".to_string(),
                    "full".to_string(),
                    "streaming".to_string(),
                    REMOTE_TRACE_CONTEXT_CAPABILITY.to_string(),
                ],
                present_input_refs: input.present_input_refs,
                signing_key_id: builder_signing_key_id,
                transfer_capabilities: RemoteTransferCapabilities::delta_and_full().with_streaming(),
            };
            let readiness_socket = crate::build_cmd::configured_live_socket()?;
            let mut readiness = readiness_socket.and_then(|socket| {
                let nonce = remote_live_owner_nonce().ok()?;
                // Retain 192 nonce bits without exceeding the readiness label bound.
                let (_, entropy_digest) = nonce.rsplit_once('-')?;
                let id = format!("remote-stdio-{entropy_digest:.48}");
                crate::remote_build::live_state::daemon::ReadinessPublisher::start_service(
                    &socket,
                    id,
                    crunch_service_readiness_core::RestartPolicy::Never,
                )
                .ok()
            });
            let attenuation_verifier = attenuated_admission::open_operator_authority(input.state_dir)?;
            let result = match local_executor {
                Some(local_executor) => serve_stdio_remote_production_once(
                    &mut std::io::stdin().lock(),
                    &mut std::io::stdout().lock(),
                    RemoteProductionServerContext {
                        builder: &builder,
                        verifier_key: &service_keys.verifier_key,
                        executor: &local_executor,
                        secret_request: Some(&input.secret_request),
                        usage_cgroup_root: input.usage_cgroup_root.as_deref(),
                        credential_state_dir: input.state_dir,
                        binding_config: binding_config.as_ref(),
                        execution_state_dir: input.execution_state_dir,
                        authenticated_client_endpoint: None,
                        attenuation_verifier: attenuation_verifier.as_ref(),
                    },
                )
                .map_err(|err| RunError::Internal(format!("remote production stdio serve once: {err}"))),
                None => serve_stdio_remote_fixture_once(input.state_dir, &service_keys.verifier_key, &builder),
            }
            .and_then(|()| {
                std::io::stdout()
                    .lock()
                    .flush()
                    .map_err(|error| RunError::Internal(format!("remote stdio serve once response flush: {error}")))
            });
            if let Some(reporter) = readiness.as_mut() {
                if result.is_ok() {
                    let _ = reporter.ready_after_successful_request();
                }
                let _ = reporter.exited(result.is_ok());
            }
            result
        }
    }
}

fn serve_stdio_remote_fixture_once(
    state_dir: &Path,
    verifier_key: &std::sync::Arc<TicketVerifierKey>,
    builder: &RemoteLoopbackBuilder,
) -> Result<(), RunError> {
    let operation_plan = operation::plan(operation::RemoteOperation::ServeFixture)?;
    let input = read_bounded_stdio_input(std::io::stdin().lock()).map_err(RunError::Internal)?;
    let client_frames = decode_remote_frame_stream(&input).map_err(RunError::Internal)?;
    let admission = {
        let _guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
        let mut state = load_ticket_state(state_dir)?;
        state.bind_active_verifier_key(verifier_key);
        let ticket_id = request_ticket_id_from_frames(&client_frames).map_err(RunError::Internal)?;
        let server_now_unix_s = remote_cli_now_unix_s(ticket_id).map_err(RunError::Internal)?;
        let ticket = state
            .tickets
            .get_mut(ticket_id)
            .ok_or_else(|| RunError::Internal(format!("unknown-remote-ticket-{ticket_id}")))?;
        let admission = admit_remote_builder_frames_with_auth_facts(
            builder,
            ticket,
            &client_frames,
            RemoteTransferCapabilities::delta_and_full(),
            RemoteTicketAuthFacts {
                server_now_unix_s,
                authenticated_client_endpoint: None,
            },
        )
        .map_err(|error| RunError::Internal(format!("remote fixture stdio serve once: {error}")))?;
        save_ticket_state(state_dir, &state)?;
        admission
    };
    let request = admission.request;
    let response = execute_remote_builder_admission(builder, admission, &RemoteFixtureExecutor)
        .map_err(|error| RunError::Internal(format!("remote fixture stdio serve once: {error}")))?;
    operation::classify_fixture_response(&operation_plan, request, &builder.signing_key_id, &response)?;
    write_remote_response_frames(std::io::stdout().lock(), &response)
        .map_err(|error| RunError::Internal(format!("remote fixture stdio serve once response: {error}")))
}

fn remote_serve_metadata_json(input: (&str, &str)) -> serde_json::Value {
    let (endpoint_id, status) = input;
    serde_json::json!({
        "protocol": REMOTE_PROTOCOL_ALPN,
        "endpoint_id": endpoint_id,
        "frame_encoding": "u32be-length-prefixed-json",
        "supported_bindings": [
            RemoteTransportBinding::Loopback.as_str(),
            RemoteTransportBinding::Stdio.as_str(),
            RemoteTransportBinding::SshStdio.as_str(),
            RemoteTransportBinding::P2p.as_str(),
        ],
        "status": status,
        "diagnostic": "remote serve metadata is stable; stdio-once is a supported framed stdio binding; ssh-stdio reuses the same frame contract; production P2P listener dispatch remains gated"
    })
}

fn cmd_remote_status(
    endpoint_id: String,
    concurrency: u32,
    state_dir: &Path,
    json_output: bool,
) -> Result<(), RunError> {
    let operation_plan = operation::plan(operation::RemoteOperation::Status)?;
    let ticket_state = load_ticket_state(state_dir)?;
    let tickets = ticket_state.tickets.values().cloned().collect::<Vec<_>>();
    let coordinator_state = load_coordinator_state(state_dir)?;
    let snapshot = coordinator_status_snapshot(&endpoint_id, concurrency, &coordinator_state, &[], &tickets)
        .map_err(RunError::Internal)?;
    operation::classify(&operation_plan, operation::RemoteOperationFacts::StatusSnapshot {
        expected_endpoint: &endpoint_id,
        observed_endpoint: &snapshot.endpoint_id,
        source_jobs: coordinator_state.jobs.len(),
        reported_jobs: snapshot.queued_jobs.len() + snapshot.active_jobs.len() + snapshot.recent_jobs.len(),
        source_workers: coordinator_state.workers.len(),
        reported_workers: snapshot.workers.len(),
        source_tickets: ticket_state.tickets.len(),
        reported_tickets: snapshot.tickets.len(),
    })?;
    print_json_or_human(&snapshot, json_output)
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct TicketCreationReport {
    ticket: RemoteTicketView,
    delivery: TicketDeliveryReport,
    /// A legacy bearer ticket carries no holder caveats and is never described
    /// as delegated; the chain is reported for every issued grant.
    effective_caveat_chain: authority_caveats::EffectiveCaveatChain,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct TicketDeliveryReport {
    target: &'static str,
    delivered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TicketDeliveryTarget {
    CallerOwnedFileDescriptor(i32),
    InteractiveOperatorTerminal,
}

impl TicketDeliveryTarget {
    fn label(self) -> &'static str {
        match self {
            Self::CallerOwnedFileDescriptor(_) => "caller-owned-fd",
            Self::InteractiveOperatorTerminal => "interactive-operator-terminal",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct RemoteKeyRotationReport {
    active_ticket_verifier_key_id: String,
    active_result_signing_key_id: String,
    invalidated_ticket_ids: Vec<String>,
}

fn cmd_remote_ticket(action: crate::RemoteTicketAction, state_dir: &Path, json_output: bool) -> Result<(), RunError> {
    let operation_plan = operation::plan(match &action {
        crate::RemoteTicketAction::Create { .. } => operation::RemoteOperation::TicketCreate,
        crate::RemoteTicketAction::List => operation::RemoteOperation::TicketList,
        crate::RemoteTicketAction::Inspect { .. } => operation::RemoteOperation::TicketInspect,
        crate::RemoteTicketAction::Revoke { .. } => operation::RemoteOperation::TicketRevoke,
        crate::RemoteTicketAction::MigrateLegacy { dry_run: true, .. } => {
            operation::RemoteOperation::TicketMigratePreview
        }
        crate::RemoteTicketAction::MigrateLegacy { dry_run: false, .. } => operation::RemoteOperation::TicketMigrate,
        crate::RemoteTicketAction::RotateKeys { .. } => operation::RemoteOperation::RotateKeys,
    })?;
    match action {
        crate::RemoteTicketAction::Create {
            display_name,
            ttl_secs,
            uses,
            max_build_time_secs,
            max_upload_bytes,
            bound_client_endpoint,
            ticket_fd,
            interactive_operator_terminal_reveal,
            secret_manifest,
            secret_profile,
            secret_provider,
        } => create_and_deliver_remote_ticket(
            &operation_plan,
            state_dir,
            json_output,
            ticket_delivery_target(ticket_fd, interactive_operator_terminal_reveal)?,
            TicketIssueInput {
                display_name,
                now_unix_s: remote_cli_now_unix_s("remote-ticket-create").map_err(RunError::Internal)?,
                ttl_secs,
                uses,
                max_build_time_secs,
                max_upload_bytes,
                bound_client_endpoint,
            },
            crate::remote_service_secrets::RemoteServiceSecretRequest {
                manifest_path: secret_manifest,
                profile: secret_profile,
                provider: secret_provider,
            },
        ),
        crate::RemoteTicketAction::List => {
            let state = load_ticket_state(state_dir)?;
            let views = state.tickets.values().map(redacted_ticket_view).collect::<Vec<_>>();
            operation::classify(&operation_plan, operation::RemoteOperationFacts::Snapshot {
                source_records: state.tickets.len(),
                reported_records: views.len(),
            })?;
            print_json_or_human(&views, json_output)
        }
        crate::RemoteTicketAction::Inspect { id } => {
            let state = load_ticket_state(state_dir)?;
            let ticket =
                state.tickets.get(&id).ok_or_else(|| RunError::Internal(format!("unknown remote ticket {id}")))?;
            operation::classify(&operation_plan, operation::RemoteOperationFacts::Identity {
                expected: &id,
                observed: &ticket.id,
            })?;
            print_json_or_human(&redacted_ticket_view(ticket), json_output)
        }
        crate::RemoteTicketAction::Revoke { id } => {
            let _ticket_state_guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
            let mut state = load_ticket_state(state_dir)?;
            let view = revoke_ticket(&mut state, &id)?;
            save_ticket_state(state_dir, &state)?;
            operation::classify_ticket_state(&operation_plan, &state, &load_ticket_state(state_dir)?)?;
            print_json_or_human(&view, json_output)
        }
        crate::RemoteTicketAction::MigrateLegacy {
            invalidate_legacy_tickets,
            dry_run,
        } => {
            let report = crate::remote_credential_state::migrate_legacy_ticket_state(
                state_dir,
                invalidate_legacy_tickets,
                dry_run,
            )?;
            let persisted = if dry_run {
                None
            } else {
                Some(load_ticket_state(state_dir)?)
            };
            let missing_invalidations = persisted.as_ref().map_or_else(
                || usize::from(report.invalidated_ticket_count as usize != report.invalidated_ticket_ids.len()),
                |state| {
                    report
                        .invalidated_ticket_ids
                        .iter()
                        .filter(|id| !state.invalidated_legacy_ticket_ids.contains(*id))
                        .count()
                },
            );
            operation::classify(&operation_plan, operation::RemoteOperationFacts::Migration {
                dry_run,
                executed: report.executed,
                missing_invalidations,
                schema: persisted.as_ref().map_or(report.next_schema_version, |state| state.schema_version),
                expected_schema: crate::remote_credentials::REMOTE_TICKET_STATE_SCHEMA_VERSION,
            })?;
            print_json_or_human(&report, json_output)
        }
        crate::RemoteTicketAction::RotateKeys {
            secret_manifest,
            secret_profile,
            secret_provider,
        } => rotate_remote_service_keys(
            &operation_plan,
            state_dir,
            json_output,
            crate::remote_service_secrets::RemoteServiceSecretRequest {
                manifest_path: secret_manifest,
                profile: secret_profile,
                provider: secret_provider,
            },
        ),
    }
}

fn create_and_deliver_remote_ticket(
    operation_plan: &operation::RemoteOperationPlan,
    state_dir: &Path,
    json_output: bool,
    delivery_target: TicketDeliveryTarget,
    input: TicketIssueInput,
    secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest,
) -> Result<(), RunError> {
    validate_remote_ticket_resource_limits(&input)?;
    let service_keys = crate::remote_service_secrets::resolve_remote_service_keys_bounded(&secret_request)?;
    let _ticket_state_guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
    let mut state = load_ticket_state(state_dir)?;
    state.bind_active_verifier_key(&service_keys.verifier_key);
    let previous_state = state.clone();
    let mut entropy = [0_u8; crate::remote_credentials::TICKET_ENTROPY_BYTES];
    if remote_cli_random_bytes("remote-ticket-create", &mut entropy).is_err() {
        entropy.zeroize();
        return Err(RunError::Internal("remote-ticket-os-randomness-failed".to_string()));
    }
    let planned = crate::remote_credentials::plan_ticket_issue(&state, input, &entropy, &service_keys.verifier_key);
    entropy.zeroize();
    let plan = planned.map_err(RunError::Internal)?;
    let view = crate::remote_credentials::apply_ticket_issue(&mut state, &plan).map_err(RunError::Internal)?;
    save_ticket_state(state_dir, &state)?;
    if plan.with_bearer_credential(|credential| deliver_ticket(delivery_target, credential)).is_err() {
        save_ticket_state(state_dir, &previous_state)
            .map_err(|_| RunError::Internal("remote-ticket-delivery-failed-and-state-rollback-failed".to_string()))?;
        return Err(RunError::Internal("remote-ticket-delivery-failed".to_string()));
    }
    operation::classify_ticket_state(operation_plan, &state, &load_ticket_state(state_dir)?)?;
    let report = TicketCreationReport {
        ticket: view,
        delivery: TicketDeliveryReport {
            target: delivery_target.label(),
            delivered: true,
        },
        effective_caveat_chain: authority_caveats::EffectiveCaveatChain::legacy_bearer(),
    };
    print_json_or_human(&report, json_output)
}

fn validate_remote_ticket_resource_limits(input: &TicketIssueInput) -> Result<(), RunError> {
    if input.max_build_time_secs > MAX_REMOTE_BUILD_TIME_SECS {
        return Err(RunError::Internal("remote-ticket-build-time-limit-exceeded".to_string()));
    }
    if input.max_upload_bytes > MAX_REMOTE_UPLOAD_BYTES {
        return Err(RunError::Internal("remote-ticket-upload-limit-exceeded".to_string()));
    }
    Ok(())
}

fn rotate_remote_service_keys(
    operation_plan: &operation::RemoteOperationPlan,
    state_dir: &Path,
    json_output: bool,
    secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest,
) -> Result<(), RunError> {
    let service_keys = crate::remote_service_secrets::resolve_remote_service_keys_bounded(&secret_request)?;
    let _ticket_state_guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
    let mut state = load_ticket_state(state_dir)?;
    let active_key_id = service_keys.verifier_key.id().to_string();
    let retiring_key_ids = state.tickets.values().map(|ticket| ticket.verifier_key_id.clone()).collect::<BTreeSet<_>>();
    let mut invalidated_ticket_ids = Vec::new();
    for retiring_key_id in retiring_key_ids {
        invalidated_ticket_ids.extend(
            crate::remote_credentials::invalidate_tickets_for_key(&mut state, &retiring_key_id)
                .map_err(RunError::Internal)?,
        );
    }
    state.bind_active_verifier_key(&service_keys.verifier_key);
    invalidated_ticket_ids.sort();
    save_ticket_state(state_dir, &state)?;
    operation::classify_ticket_state(operation_plan, &state, &load_ticket_state(state_dir)?)?;
    let report = RemoteKeyRotationReport {
        active_ticket_verifier_key_id: active_key_id,
        active_result_signing_key_id: service_keys.result_signing_key.verifying_key.name().to_string(),
        invalidated_ticket_ids,
    };
    print_json_or_human(&report, json_output)
}

fn ticket_delivery_target(
    ticket_fd: Option<i32>,
    interactive_operator_terminal_reveal: bool,
) -> Result<TicketDeliveryTarget, RunError> {
    match (ticket_fd, interactive_operator_terminal_reveal) {
        (Some(fd), false) => Ok(TicketDeliveryTarget::CallerOwnedFileDescriptor(fd)),
        (None, true) => Ok(TicketDeliveryTarget::InteractiveOperatorTerminal),
        _ => Err(RunError::Internal("remote-ticket-delivery-target-invalid".to_string())),
    }
}

fn deliver_ticket(target: TicketDeliveryTarget, credential: &str) -> Result<(), RunError> {
    match target {
        TicketDeliveryTarget::CallerOwnedFileDescriptor(fd) => deliver_ticket_to_owned_fd(fd, credential),
        TicketDeliveryTarget::InteractiveOperatorTerminal => deliver_ticket_to_operator_terminal(credential),
    }
}

#[cfg(unix)]
fn deliver_ticket_to_owned_fd(fd: i32, credential: &str) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    use std::os::fd::FromRawFd as _;

    if fd <= libc::STDERR_FILENO {
        return Err(RunError::Internal("remote-ticket-delivery-fd-reserved".to_string()));
    }
    // SAFETY: The caller explicitly transfers this child-process descriptor to the command.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if file.is_terminal() {
        return Err(RunError::Internal("remote-ticket-terminal-delivery-forbidden".to_string()));
    }
    file.write_all(credential.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.flush())
        .map_err(|_| RunError::Internal("remote-ticket-delivery-write-failed".to_string()))?;
    Ok(())
}

#[cfg(not(unix))]
fn deliver_ticket_to_owned_fd(_fd: i32, _credential: &str) -> Result<(), RunError> {
    Err(RunError::Internal("remote-ticket-delivery-fd-unsupported".to_string()))
}

#[cfg(unix)]
fn deliver_ticket_to_operator_terminal(credential: &str) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut terminal = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/dev/tty")
        .map_err(|_| RunError::Internal("remote-ticket-operator-terminal-unavailable".to_string()))?;
    if !terminal.is_terminal() {
        return Err(RunError::Internal("remote-ticket-operator-terminal-invalid".to_string()));
    }
    terminal
        .write_all(credential.as_bytes())
        .and_then(|()| terminal.write_all(b"\n"))
        .and_then(|()| terminal.flush())
        .map_err(|_| RunError::Internal("remote-ticket-operator-terminal-write-failed".to_string()))
}

#[cfg(not(unix))]
fn deliver_ticket_to_operator_terminal(_credential: &str) -> Result<(), RunError> {
    Err(RunError::Internal("remote-ticket-operator-terminal-unsupported".to_string()))
}

fn print_json_or_human(value: &impl Serialize, json_output: bool) -> Result<(), RunError> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("serializing remote output: {err}")))?;
    if json_output {
        println!("{rendered}");
        return Ok(());
    }
    println!("{rendered}");
    Ok(())
}

#[cfg(test)]
mod tests;
