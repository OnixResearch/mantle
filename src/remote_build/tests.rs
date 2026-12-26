use std::os::fd::IntoRawFd as _;
use std::os::unix::fs::PermissionsExt;

use crunch_build::distributed::RemoteAttemptLogReasonCode;
use crunch_build::distributed::RemoteNamedResourceQuantity;
use crunch_build::distributed::RemoteResourceReasonCode;
use crunch_build::distributed::RemoteResourceVector;
use zeroize::Zeroize;

use super::ticket_cli::TicketDeliveryTarget;
use super::ticket_cli::ticket_delivery_target;
use super::*;

mod attenuated_admission_tests;
mod coordinator_merge_tests;
mod endpoint_binding_tests;
mod external_batch_hardware_tests;
#[cfg(unix)]
mod source_binding_tests;

const CUSTOM_REMOTE_OUTPUT_BYTES: u64 = 777;
const TEST_TICKET_DELIVERY_FD: i32 = 9;
const FORGED_CLIENT_NOW_UNIX_S: u64 = 2;
const EXPIRED_TICKET_UNIX_S: u64 = 5;
const AUTHORITY_NOW_AFTER_EXPIRY_UNIX_S: u64 = 6;
const TEST_TICKET_FD_TIMEOUT_MS: u64 = 30;
const REMOTE_CLIENT_DISPATCH_FRAME_COUNT: usize = 5;
const ED25519_SIGNATURE_BYTES: usize = 64;
const SHA256_DIGEST_BYTES: usize = 32;
const BUILDER_SIGNATURE_FILL_BYTE: u8 = 3;
const OTHER_SIGNATURE_FILL_BYTE: u8 = 4;
const IMPORT_NAR_SHA256_FILL_BYTE: u8 = 7;
const IMPORT_NAR_SIZE_BYTES: u64 = 1;
const CORRUPTED_TRANSFER_PAYLOAD_BYTE: u8 = b'X';
const OPERATOR_RAIL_LOG_START_CURSOR: u64 = 0;
const OPERATOR_RAIL_LOG_NEXT_CURSOR: u64 = 1;
const TEST_ATTEMPT_NOW_UNIX_S: u64 = 100;
const TEST_ATTEMPT_DEADLINE_UNIX_S: u64 = 10_000;
const TEST_ATTEMPT_OUTPUT_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TEST_RETRY_NOW_UNIX_S: u64 = 110;
const TEST_RETRY_FAILURE_UNIX_S: u64 = 100;
const TEST_HEARTBEAT_OBSERVED_UNIX_S: u64 = 101;
const TEST_LOG_CURSOR: u64 = 0;
const TEST_INTERACTIVE_TRANSFER_BYTES: usize = 32_768;
const TEST_INTERACTIVE_PATTERN_MODULUS: usize = 251;
const TEST_INTERACTIVE_NOW_UNIX_S: u64 = 1_000;
const TEST_INTERACTIVE_LEASE_EXPIRES_UNIX_S: u64 = 2_000;
const TEST_TRANSFER_CHECKPOINT: u64 = 1;
const TEST_TRANSFERRED_BYTES: u64 = 64;
const TEST_RESOURCE_CPU_UNITS: u32 = 8;
const TEST_RESOURCE_MEMORY_BYTES: u64 = 16_384;
const TEST_RESOURCE_SCRATCH_BYTES: u64 = 32_768;
const TEST_RESOURCE_ACCELERATOR_COUNT: u32 = 1;
const TEST_RESOURCE_TOKEN_COUNT: u32 = 2;
const TEST_WORKER_CONCURRENCY: u32 = 4;
const TEST_EXTERNAL_BATCH_TIMEOUT_SECS: u64 = 10;
const TEST_EXTERNAL_BATCH_MAX_ATTEMPTS: u32 = 3;
const TEST_EXTERNAL_BATCH_OUTPUT_LIMIT_BYTES: u64 = 512;
const TEST_LOCALITY_ARTIFACT_BYTES: u64 = 8;
const TEST_LOCALITY_CHUNK_BYTES: u32 = 8;
const TRANSACTION_TICKET_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TRANSACTION_TICKET_TTL_SECS: u64 = 3_600;
const STALE_TRANSACTION_TICKET_USES: u32 = 2;
const CONCURRENT_CONTENDER_COUNT: usize = 2;
const EXTERNAL_LEGACY_TICKET_ID: &str = "legacy-observation";

fn fixture_log_control_summary(
    retained_start_cursor: u64,
    next_cursor: u64,
    truncated: bool,
) -> RemoteAttemptLogControlSummary {
    let digest = RemoteAttemptLogDigest::new("a".repeat(BLAKE3_HEX_LENGTH_CHARS)).unwrap();
    RemoteAttemptLogControlSummary {
        scope: RemoteAttemptLogScope {
            job_id: RemoteJobId::new("diagnostic-log-job").unwrap(),
            attempt_id: RemoteAttemptId::new("diagnostic-log-attempt").unwrap(),
            fence_generation: RemoteFenceGeneration::INITIAL,
        },
        retention_policy: RemoteLogRetentionPolicy::default(),
        retained_start_cursor,
        next_cursor,
        retained_record_count: 1,
        retained_payload_bytes: 3,
        head_record_blake3: Some(digest.clone()),
        head_segment_blake3: Some(digest.clone()),
        manifest_blake3: digest.clone(),
        truncation_anchor_blake3: truncated.then_some(digest),
        truncated,
    }
}

fn fixture_attempt_time(now_unix_s: u64) -> RemoteAttemptTimeFacts {
    RemoteAttemptTimeFacts {
        now_unix_s,
        failure_observed_unix_s: now_unix_s,
        overall_deadline_unix_s: TEST_ATTEMPT_DEADLINE_UNIX_S,
    }
}

fn fixture_assignment_nonce(label: &str) -> RemoteAssignmentNonce {
    RemoteAssignmentNonce::new(blake3::hash(label.as_bytes()).to_hex().to_string()).unwrap()
}

fn admit_fixture_dispatch(
    state: &mut RemoteCoordinatorState,
    request: &RemoteCoordinatorBuildRequest,
) -> Result<RemoteCoordinatorDispatchDecision, String> {
    let nonce_label = format!("fixture-dispatch-{}", state.jobs.len());
    admit_coordinator_dispatch_with_nonce(
        state,
        request,
        RemoteAttemptRetryPolicy::default(),
        fixture_attempt_time(TEST_ATTEMPT_NOW_UNIX_S),
        fixture_assignment_nonce(&nonce_label),
    )
}

fn fixture_attempt_report(
    state: &RemoteCoordinatorState,
    job_id: &RemoteJobId,
    event_id: &str,
    payload: RemoteAttemptReportPayload,
) -> RemoteAttemptReport {
    let attempt = state.jobs[job_id].current_attempt.as_ref().expect("fixture attempt exists");
    RemoteAttemptReport::new(
        job_id.clone(),
        attempt.attempt_id.clone(),
        attempt.fence_generation,
        RemoteEventId::new(event_id).expect("fixture event id is valid"),
        payload,
    )
    .expect("fixture report is canonical")
}

fn apply_fixture_attempt_report(
    state: &mut RemoteCoordinatorState,
    report: &RemoteAttemptReport,
) -> RemoteCoordinatorAttemptApplyResult {
    apply_coordinator_attempt_report(
        state,
        report,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: true,
        },
        RemoteLogRetentionPolicy::default(),
    )
    .expect("fixture report applies")
}

fn persisted_log_fixture(
    payloads: &[&str],
    retention: RemoteLogRetentionPolicy,
) -> (tempfile::TempDir, RemoteCoordinatorState, RemoteJobId) {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let dispatch = admit_fixture_dispatch(&mut state, &fixture_coordinator_request()).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "persisted-log-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    for (cursor, payload) in payloads.iter().enumerate() {
        let cursor = u64::try_from(cursor).expect("bounded fixture cursor fits u64");
        let report = fixture_attempt_report(
            &state,
            &job_id,
            &format!("persisted-log-{cursor}"),
            RemoteAttemptReportPayload::LogAppend {
                cursor,
                bytes: (*payload).to_string(),
            },
        );
        apply_coordinator_attempt_report(
            &mut state,
            &report,
            RemoteAttemptAuthorizationFacts {
                worker_authorized: true,
                output_admission_authorized: true,
            },
            retention,
        )
        .expect("persisted log append applies");
    }
    (temp, state, job_id)
}

fn assert_persisted_segment_tamper_rejected(mutate: impl FnOnce(&mut serde_json::Value)) {
    const REPLAY_BYTES_MAX: u64 = 1_024;
    let (temp, state, job_id) = persisted_log_fixture(&["diagnostic"], RemoteLogRetentionPolicy::default());
    let summary = state.jobs[&job_id].immutable_log.as_ref().expect("log summary exists");
    let manifest = crate::remote_attempt_log_store::load_remote_attempt_log_manifest(
        temp.path(),
        &summary.scope,
        immutable_attempt_log_policy(summary.retention_policy).unwrap(),
    )
    .unwrap();
    let segment = manifest.segments.first().expect("retained segment exists");
    let path = crate::remote_attempt_log_store::remote_attempt_log_segment_path(
        temp.path(),
        &summary.scope,
        &segment.segment_blake3,
    );
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    mutate(&mut value);
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let state_before = state.clone();
    let control_before = fs::read(coordinator_state_path(temp.path())).unwrap();
    let error = replay_coordinator_attempt_log(&state, &job_id, RemoteAttemptLogReplayRequest {
        from_cursor: summary.retained_start_cursor,
        record_count_max: 1,
        payload_bytes_max: REPLAY_BYTES_MAX,
    })
    .expect_err("tampered immutable segment fails closed");

    assert!(error.starts_with("attempt-log-"));
    assert_eq!(state, state_before);
    assert_eq!(fs::read(coordinator_state_path(temp.path())).unwrap(), control_before);
}

fn fixture_report_for_attempt(
    attempt: &RemoteAttemptState,
    event_id: &str,
    payload: RemoteAttemptReportPayload,
) -> RemoteAttemptReport {
    RemoteAttemptReport::new(
        attempt.job_id.clone(),
        attempt.attempt_id.clone(),
        attempt.fence_generation,
        RemoteEventId::new(event_id).expect("fixture event id is valid"),
        payload,
    )
    .expect("fixture report is canonical")
}

fn fixture_retry_time() -> RemoteAttemptTimeFacts {
    RemoteAttemptTimeFacts {
        now_unix_s: TEST_RETRY_NOW_UNIX_S,
        failure_observed_unix_s: TEST_RETRY_FAILURE_UNIX_S,
        overall_deadline_unix_s: TEST_ATTEMPT_DEADLINE_UNIX_S,
    }
}

fn register_second_fixture_worker(state: &mut RemoteCoordinatorState) {
    let mut worker = fixture_worker_registration();
    worker.endpoint_id = "builder-2".to_string();
    apply_worker_registration(state, worker).expect("second worker registers");
}

fn advance_current_fixture_attempt(
    state: &mut RemoteCoordinatorState,
    job_id: &RemoteJobId,
    target_phase: RemoteAttemptPhase,
) {
    assert!(matches!(
        target_phase,
        RemoteAttemptPhase::Queued
            | RemoteAttemptPhase::Running
            | RemoteAttemptPhase::Transferring
            | RemoteAttemptPhase::FinishedUndelivered
    ));
    assert!(!target_phase.is_terminal());
    if target_phase == RemoteAttemptPhase::Queued {
        return;
    }
    let start = fixture_attempt_report(state, job_id, "phase-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(state, &start);
    if target_phase == RemoteAttemptPhase::Running {
        return;
    }
    let transfer =
        fixture_attempt_report(state, job_id, "phase-transfer", RemoteAttemptReportPayload::TransferCheckpoint {
            checkpoint: TEST_TRANSFER_CHECKPOINT,
            transferred_bytes: TEST_TRANSFERRED_BYTES,
        });
    apply_fixture_attempt_report(state, &transfer);
    if target_phase == RemoteAttemptPhase::Transferring {
        return;
    }
    let ready = fixture_attempt_report(state, job_id, "phase-result", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(state, &ready);
}

fn complete_current_fixture_attempt(state: &mut RemoteCoordinatorState, job_id: &RemoteJobId) {
    let start = fixture_attempt_report(state, job_id, "current-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(state, &start);
    let ready = fixture_attempt_report(state, job_id, "current-result", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(state, &ready);
    let complete = fixture_attempt_report(state, job_id, "current-complete", RemoteAttemptReportPayload::Completion {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(state, &complete);
}

fn interactive_transfer_fixture(root: &Path) -> crate::remote_transfer::PreparedRemoteTransfer {
    let policy = RemoteTransferPolicy::default();
    let bytes = (0..TEST_INTERACTIVE_TRANSFER_BYTES)
        .map(|index| u8::try_from(index % TEST_INTERACTIVE_PATTERN_MODULUS).unwrap())
        .collect::<Vec<_>>();
    let artifact = crate::remote_transfer::prepare_inline_fixture_or_bootstrap_artifact(
        crate::remote_transfer::RemoteInlinePayloadCapability::Fixture,
        RemoteTransferArtifactId::new("fence-fixture").unwrap(),
        RemoteTransferArtifactKind::SourceBundle,
        &bytes,
        root,
        true,
        policy,
    )
    .unwrap();
    let requested_content_blake3 = artifact.descriptor.digest_blake3.clone();
    crate::remote_transfer::prepare_remote_transfer(
        crate::remote_transfer::RemoteTransferBinding {
            job_id: RemoteJobId::new("fence-job").unwrap(),
            attempt_id: RemoteAttemptId::new("fence-attempt").unwrap(),
            fence_generation: RemoteFenceGeneration::INITIAL,
            store_prefix: "/mantle/store".to_string(),
            requested_content_blake3,
        },
        policy,
        vec![artifact],
    )
    .unwrap()
}

fn interactive_receive_session(
    prepared: &crate::remote_transfer::PreparedRemoteTransfer,
    state_dir: &Path,
    receiver_root: &Path,
) -> crate::remote_transfer::RemoteTransferReceiveSession {
    crate::remote_transfer::begin_remote_transfer_receive(
        prepared.manifest.manifest.clone(),
        &prepared.manifest.digest_blake3,
        RemoteTransferPolicy::default(),
        state_dir,
        receiver_root,
        crate::remote_transfer::RemoteTransferRunOptions {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            interrupt_after_chunks: None,
            now_unix_s: TEST_INTERACTIVE_NOW_UNIX_S,
            lease_expires_unix_s: TEST_INTERACTIVE_LEASE_EXPIRES_UNIX_S,
            admission: crate::remote_transfer::RemoteTransferAdmissionFacts {
                required_closure_metadata_verified: true,
                path_info_admitted: true,
            },
        },
    )
    .unwrap()
}

#[test]
fn stale_final_chunk_invalidates_checkpoint_before_acknowledgement_or_completion() {
    let root = tempfile::tempdir().unwrap();
    let prepared = interactive_transfer_fixture(&root.path().join("spool"));
    let state_dir = root.path().join("state");
    let receiver_root = root.path().join("receiver");
    let mut session = interactive_receive_session(&prepared, &state_dir, &receiver_root);
    let demand = session.demand().clone();
    let missing = demand.missing_chunks[0].clone();
    let grant = session.credit_for_chunk(&missing).unwrap();
    let mut incoming = Vec::new();
    crate::remote_transfer::write_remote_transfer_data_chunk(
        &mut incoming,
        &prepared,
        RemoteTransferPolicy::default(),
        &demand,
        &session.sender_credit_state(),
        grant,
        &missing,
    )
    .unwrap();
    let mut validator_calls = 0_u32;
    let mut validate = || {
        validator_calls = validator_calls.checked_add(1).unwrap();
        if validator_calls == 1 {
            Ok(())
        } else {
            Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string())
        }
    };
    let mut control = Vec::new();
    let error = receive_remote_transfer_interactively_with_fence_validator(
        &mut std::io::Cursor::new(incoming),
        &mut control,
        &mut session,
        RemoteTransferReceiveInput {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            state_dir: None,
            attempt: None,
            interrupt_after_chunks: None,
        },
        &mut validate,
    )
    .unwrap_err();
    assert_eq!(error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert!(
        fs::symlink_metadata(crate::remote_transfer::remote_transfer_state_path(
            &state_dir,
            &prepared.manifest.manifest.session_id,
        ))
        .is_err()
    );
    assert!(fs::symlink_metadata(&receiver_root).is_err());
    let mut frames = std::io::Cursor::new(control);
    assert!(matches!(read_remote_frame(&mut frames).unwrap(), RemoteFrame::TransferDemand { .. }));
    assert!(matches!(read_remote_frame(&mut frames).unwrap(), RemoteFrame::TransferCredit { .. }));
    assert!(read_remote_frame(&mut frames).is_err());
    assert!(session.finish().is_err());
}

#[test]
fn stale_input_attempt_stops_before_source_read_or_data_disclosure() {
    let root = tempfile::tempdir().unwrap();
    let prepared = interactive_transfer_fixture(&root.path().join("spool"));
    let receiver = interactive_receive_session(&prepared, &root.path().join("state"), &root.path().join("receiver"));
    let demand = RemoteTransferDemandFrame {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        demand: receiver.demand().clone(),
        sender_state: receiver.sender_credit_state(),
    };
    let missing = demand.demand.missing_chunks[0].clone();
    let grant = receiver.credit_for_chunk(&missing).unwrap();
    let mut control = Vec::new();
    write_remote_control_frame(&mut control, &RemoteFrame::TransferCredit {
        transfer: RemoteTransferCreditFrame {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            missing,
            grant,
        },
    })
    .unwrap();
    let mut disclosed = Vec::new();
    let error = send_prepared_remote_transfer_with_fence_validator(
        &mut std::io::Cursor::new(control),
        &mut disclosed,
        RemoteTransferSendInput {
            prepared: &prepared,
            policy: RemoteTransferPolicy::default(),
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            demand_frame: demand,
            interrupt_after_chunks: None,
        },
        &mut || Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string()),
    )
    .unwrap_err();
    assert_eq!(error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert!(disclosed.is_empty());
    assert!(!receiver.demand().missing_chunks.is_empty());
}

#[test]
fn production_sender_rejects_excess_credit_before_source_disclosure() {
    let root = tempfile::tempdir().unwrap();
    let prepared = interactive_transfer_fixture(&root.path().join("spool"));
    let receiver = interactive_receive_session(&prepared, &root.path().join("state"), &root.path().join("receiver"));
    let demand = RemoteTransferDemandFrame {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        demand: receiver.demand().clone(),
        sender_state: receiver.sender_credit_state(),
    };
    let missing = demand.demand.missing_chunks[0].clone();
    let mut control = Vec::new();
    write_remote_control_frame(&mut control, &RemoteFrame::TransferCredit {
        transfer: RemoteTransferCreditFrame {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            missing: missing.clone(),
            grant: RemoteTransferCreditGrant {
                bytes: u64::from(missing.chunk.size_bytes).saturating_add(1),
                chunks: 1,
            },
        },
    })
    .unwrap();
    let mut disclosed = Vec::new();
    let mut observed = Vec::new();
    let error = send_prepared_remote_transfer_with_observer(
        &mut std::io::Cursor::new(control),
        &mut disclosed,
        RemoteTransferSendInput {
            prepared: &prepared,
            policy: RemoteTransferPolicy::default(),
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            demand_frame: demand,
            interrupt_after_chunks: None,
        },
        &mut || Ok(()),
        &mut |fact| observed.push(fact),
    )
    .unwrap_err();
    assert_eq!(error, RemoteTransferReasonCode::CreditGrantInvalid.as_str());
    assert!(disclosed.is_empty());
    assert!(matches!(observed.first(), Some(RemoteProductionTelemetryFact::TransferDemand { .. })));
    assert_eq!(observed.last(), Some(&RemoteProductionTelemetryFact::TransferCutoff { accepted: false }));
    assert!(!observed.iter().any(|fact| matches!(fact, RemoteProductionTelemetryFact::TransferCredit { .. })));
}

#[test]
fn already_present_transfer_emits_accepted_cutoff_before_completion() {
    let report = crate::remote_transfer::RemoteTransferShellReport {
        direction: crate::remote_transfer::RemoteTransferDirection::Download,
        disposition: crate::remote_transfer::RemoteTransferShellDisposition::AlreadyPresent,
        manifest_digest_blake3: blake3::hash(b"already-present").to_hex().to_string(),
        transferred_bytes: 0,
        reused_bytes: 1,
        chunks_sent: 0,
        sent_chunk_digests: Vec::new(),
        checkpoint_path: "diagnostic-checkpoint".to_string(),
        output_admission_claimed: true,
    };
    let mut telemetry = RemoteTelemetryBuffer::default();
    record_transfer_completion(
        &mut telemetry,
        RemoteTelemetryPolicy::default(),
        &report,
        RemoteTransferMode::Streaming,
        None,
    );

    let reasons = telemetry.events.iter().map(|event| event.reason).collect::<Vec<_>>();
    assert_eq!(reasons, vec![
        RemoteTelemetryReasonClass::TransferCutoff,
        RemoteTelemetryReasonClass::TransferCompleted
    ]);
    assert_eq!(telemetry.events[0].result, RemoteTelemetryResultClass::Accepted);
    assert_eq!(telemetry.events[0].value, 1);
}

#[test]
fn remote_root_priority_plan_orders_once_with_zero_pressure_evidence() {
    const CANDIDATE_COUNT: u32 = 2;
    let candidates = vec![
        RemoteRootPriorityCandidate {
            input_index: 0,
            root_identity_blake3: "b".repeat(BLAKE3_HEX_LENGTH_CHARS),
        },
        RemoteRootPriorityCandidate {
            input_index: 1,
            root_identity_blake3: "a".repeat(BLAKE3_HEX_LENGTH_CHARS),
        },
    ];
    let plan = plan_remote_root_priority(&crunch_build::scheduling::SchedulingPolicy::default(), &candidates).unwrap();

    assert_eq!(plan.ordered_input_indices, vec![1, 0]);
    assert_eq!(plan.evidence.competing_goal_count, CANDIDATE_COUNT);
    assert_eq!(plan.evidence.known_critical_path_nodes, 0);
    assert_eq!(plan.evidence.known_critical_path_work_units, 0);
    assert_eq!(plan.evidence.blocked_root_count, 0);
    assert_eq!(plan.evidence.history_basis, crunch_build::scheduling::HistoryBasis::StructuralFallbackMissing);
    assert_eq!(plan.evidence.selection_reason, crunch_build::scheduling::PrioritySelectionReason::StableGoalKey);
    assert_eq!(plan.evidence.selected_goal_key_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
    assert_ne!(plan.evidence.selected_goal_key_blake3, candidates[1].root_identity_blake3);
}

#[test]
fn remote_root_priority_plan_rejects_empty_duplicate_and_oversized_snapshots() {
    let policy = crunch_build::scheduling::SchedulingPolicy::default();
    assert_eq!(plan_remote_root_priority(&policy, &[]).unwrap_err(), "remote-root-priority-candidates-empty");
    let identity = blake3::hash(b"duplicate-root").to_hex().to_string();
    let duplicate_identity = vec![
        RemoteRootPriorityCandidate {
            input_index: 0,
            root_identity_blake3: identity.clone(),
        },
        RemoteRootPriorityCandidate {
            input_index: 1,
            root_identity_blake3: identity,
        },
    ];
    assert_eq!(
        plan_remote_root_priority(&policy, &duplicate_identity).unwrap_err(),
        "remote-root-priority-identity-duplicate"
    );
    let duplicate_index = vec![
        RemoteRootPriorityCandidate {
            input_index: 0,
            root_identity_blake3: blake3::hash(b"root-a").to_hex().to_string(),
        },
        RemoteRootPriorityCandidate {
            input_index: 0,
            root_identity_blake3: blake3::hash(b"root-b").to_hex().to_string(),
        },
    ];
    assert_eq!(
        plan_remote_root_priority(&policy, &duplicate_index).unwrap_err(),
        "remote-root-priority-input-index-duplicate"
    );
    let oversized_count = usize::try_from(crunch_build::scheduling::MAX_READY_GOALS).unwrap().checked_add(1).unwrap();
    let oversized = vec![duplicate_identity[0].clone(); oversized_count];
    assert_eq!(
        plan_remote_root_priority(&policy, &oversized).unwrap_err(),
        "remote-root-priority-candidate-limit-exceeded"
    );
}

#[test]
fn lifecycle_fact_mapping_distinguishes_success_failure_fence_and_admission() {
    let facts = [
        RemoteProductionTelemetryFact::RouteSelected,
        RemoteProductionTelemetryFact::QueueAdmitted,
        RemoteProductionTelemetryFact::WorkerAssigned,
        RemoteProductionTelemetryFact::FenceAccepted,
        RemoteProductionTelemetryFact::ExecutionStarted,
        RemoteProductionTelemetryFact::ExecutionCompleted,
        RemoteProductionTelemetryFact::ExecutionFailed,
        RemoteProductionTelemetryFact::OutputAdmitted,
        RemoteProductionTelemetryFact::OutputRejected,
    ];
    let events = facts.into_iter().map(|fact| remote_production_telemetry_event(fact).unwrap()).collect::<Vec<_>>();

    assert_eq!(events[3].category, RemoteTelemetryCategory::RetryFencing);
    assert_eq!(events[3].retry, RemoteTelemetryRetryClass::CurrentFence);
    assert_eq!(events[3].reason, RemoteTelemetryReasonClass::FenceAccepted);
    assert_eq!(events[6].result, RemoteTelemetryResultClass::Failed);
    assert_eq!(events[6].reason, RemoteTelemetryReasonClass::ExecutionFailed);
    assert_eq!(events[8].category, RemoteTelemetryCategory::Admission);
    assert_eq!(events[8].result, RemoteTelemetryResultClass::Rejected);
    assert_eq!(events[8].reason, RemoteTelemetryReasonClass::OutputRejected);
}

#[test]
fn immutable_observability_payload_contains_bounded_lifecycle_events() {
    let telemetry = record_remote_production_telemetry(
        &RemoteTelemetryBuffer::default(),
        RemoteProductionTelemetryFact::OutputAdmitted,
        RemoteTelemetryPolicy::default(),
    );
    let payload = remote_observability_log_payload(&telemetry).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let events = parsed["events"].as_array().expect("bounded lifecycle events are persisted");

    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reason"], "output-admitted");
    assert_eq!(parsed["accepted_events"], 1);
    assert_eq!(parsed["dropped_events"], 0);
}

#[test]
fn stale_input_final_chunk_is_rejected_before_transfer_completion() {
    let root = tempfile::tempdir().unwrap();
    let prepared = interactive_transfer_fixture(&root.path().join("spool"));
    let mut receiver =
        interactive_receive_session(&prepared, &root.path().join("state"), &root.path().join("receiver"));
    let demand = RemoteTransferDemandFrame {
        direction: crate::remote_transfer::RemoteTransferDirection::Upload,
        demand: receiver.demand().clone(),
        sender_state: receiver.sender_credit_state(),
    };
    let missing = demand.demand.missing_chunks[0].clone();
    let grant = receiver.credit_for_chunk(&missing).unwrap();
    let mut data = Vec::new();
    crate::remote_transfer::write_remote_transfer_data_chunk(
        &mut data,
        &prepared,
        RemoteTransferPolicy::default(),
        &demand.demand,
        &demand.sender_state,
        grant.clone(),
        &missing,
    )
    .unwrap();
    let acknowledgement = receiver.receive_chunk(std::io::Cursor::new(data)).unwrap();
    let report = receiver.finish().unwrap();
    let mut control = Vec::new();
    for frame in [
        RemoteFrame::TransferCredit {
            transfer: RemoteTransferCreditFrame {
                direction: crate::remote_transfer::RemoteTransferDirection::Upload,
                missing,
                grant,
            },
        },
        RemoteFrame::TransferAcknowledgement {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            acknowledgement,
        },
        RemoteFrame::TransferComplete {
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            report,
        },
    ] {
        write_remote_control_frame(&mut control, &frame).unwrap();
    }
    let control_len = u64::try_from(control.len()).unwrap();
    let mut reader = std::io::Cursor::new(control);
    let mut validator_calls = 0_u32;
    let mut validate = || {
        validator_calls = validator_calls.checked_add(1).unwrap();
        if validator_calls == 1 {
            Ok(())
        } else {
            Err(RemoteAttemptReasonCode::StaleReportRejected.as_str().to_string())
        }
    };
    let error = send_prepared_remote_transfer_with_fence_validator(
        &mut reader,
        &mut Vec::new(),
        RemoteTransferSendInput {
            prepared: &prepared,
            policy: RemoteTransferPolicy::default(),
            direction: crate::remote_transfer::RemoteTransferDirection::Upload,
            demand_frame: demand,
            interrupt_after_chunks: None,
        },
        &mut validate,
    )
    .unwrap_err();
    assert_eq!(error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert!(reader.position() < control_len);
}

#[cfg(unix)]
#[test]
fn coordinator_mutation_guard_is_exclusive_and_rejects_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let guard = acquire_remote_coordinator_mutation_guard(root.path()).unwrap();
    let busy = acquire_remote_coordinator_mutation_guard(root.path()).unwrap_err();
    assert!(busy.contains("remote-coordinator-mutation-lock-busy"));
    drop(guard);
    drop(acquire_remote_coordinator_mutation_guard(root.path()).unwrap());

    let hostile = root.path().join("hostile");
    fs::create_dir_all(&hostile).unwrap();
    let victim = root.path().join("victim");
    fs::write(&victim, b"unchanged").unwrap();
    symlink(&victim, hostile.join(COORDINATOR_MUTATION_LOCK_FILE)).unwrap();
    let rejected = acquire_remote_coordinator_mutation_guard(&hostile).unwrap_err();
    assert!(rejected.contains("without symlink following"));
    assert!(
        RemoteCoordinatorMutationGuard::acquire_wait(&hostile)
            .unwrap_err()
            .contains("without symlink following")
    );
    assert_eq!(fs::read(victim).unwrap(), b"unchanged");
}

#[test]
fn coordinator_mutation_wait_serializes_contending_transactions() {
    let root = tempfile::tempdir().unwrap();
    let guard = acquire_remote_coordinator_mutation_guard(root.path()).unwrap();
    let value = root.path().join("transaction-value");
    fs::write(&value, b"before").unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let waiter_root = root.path().to_path_buf();
    let waiter = thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _guard = RemoteCoordinatorMutationGuard::acquire_wait(&waiter_root).unwrap();
        result_tx.send(fs::read(waiter_root.join("transaction-value")).unwrap()).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(matches!(
        result_rx.recv_timeout(Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    fs::write(&value, b"after").unwrap();
    drop(guard);
    assert_eq!(result_rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"after");
    waiter.join().unwrap();
}

#[test]
fn trace_context_changes_only_diagnostic_health_not_authoritative_decisions() {
    const TRACEPARENT_A: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    const TRACEPARENT_B: &str = "00-4bf92f3577b34da6a3ce929d0e0e4737-00f067aa0ba902b8-00";
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let command = RemoteStdioCommand {
        binding: RemoteTransportBinding::Stdio,
        program: PathBuf::from("unused"),
        args: Vec::new(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: DEFAULT_REMOTE_STDIO_TIMEOUT_SECS,
        production_transfer: None,
    };
    let (context_a, health_a) = accept_remote_trace_context(true, Some(TRACEPARENT_A), None);
    let (context_b, health_b) = accept_remote_trace_context(true, Some(TRACEPARENT_B), None);
    let mut command_a = command.clone();
    let mut command_b = command;
    set_remote_diagnostic_trace_context(&mut command_a, context_a).unwrap();
    set_remote_diagnostic_trace_context(&mut command_b, context_b).unwrap();
    let (_, _, auth_a, request_a, _) = command_client_frames(&command_a).unwrap();
    let (_, _, auth_b, request_b, _) = command_client_frames(&command_b).unwrap();
    let mut coordinator_request_a = fixture_remote_operator_coordinator_request(&client);
    coordinator_request_a.request = request_a.clone();
    let mut coordinator_request_b = fixture_remote_operator_coordinator_request(&client);
    coordinator_request_b.request = request_b.clone();
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();
    let nonce = fixture_assignment_nonce("trace-invariance");
    let dispatch_a = plan_coordinator_dispatch(&state, &coordinator_request_a, &nonce).unwrap();
    let dispatch_b = plan_coordinator_dispatch(&state, &coordinator_request_b, &nonce).unwrap();
    let response = fixture_builder_response(&client);
    let admission_a =
        validate_remote_builder_response_output_import(&request_a, &client.trusted_output_keys, &response).unwrap();
    let admission_b =
        validate_remote_builder_response_output_import(&request_b, &client.trusted_output_keys, &response).unwrap();

    assert_ne!(health_a.context_digest_blake3, health_b.context_digest_blake3);
    assert_ne!(command_a.input_frames, command_b.input_frames);
    assert_eq!(command_a.binding, command_b.binding);
    assert_eq!(command_a.program, command_b.program);
    assert_eq!(command_a.args, command_b.args);
    assert_eq!(command_a.timeout_secs, command_b.timeout_secs);
    assert_eq!(command_a.production_transfer, command_b.production_transfer);
    assert_eq!(request_a, request_b);
    assert_eq!(
        plan_remote_executable_request(&request_a).unwrap().plan_digest_blake3,
        plan_remote_executable_request(&request_b).unwrap().plan_digest_blake3
    );
    assert_eq!(
        normalized_remote_build_key(&coordinator_request_a).unwrap(),
        normalized_remote_build_key(&coordinator_request_b).unwrap()
    );
    assert_eq!(
        authorize_ticket(&fixture_ticket(), &auth_a, fixture_auth_facts(2)),
        authorize_ticket(&fixture_ticket(), &auth_b, fixture_auth_facts(2))
    );
    assert_eq!(dispatch_a, dispatch_b);
    assert_eq!(admission_a.trust_basis, admission_b.trust_basis);
    assert_eq!(admission_a.builder_signing_key_id, admission_b.builder_signing_key_id);
    assert_eq!(admission_a.output_digest_blake3, admission_b.output_digest_blake3);
    assert_eq!(admission_a, admission_b);
}

#[test]
fn compatible_hello_reaches_authorization() {
    let hello = RemoteHello {
        alpn: REMOTE_PROTOCOL_ALPN.to_string(),
        version: REMOTE_PROTOCOL_VERSION,
        endpoint_id: "builder-1".to_string(),
        capabilities: vec!["delta".to_string(), "full".to_string()],
        workspace_policy: None,
    };
    let decision = validate_hello(&hello, "builder-1", &["delta".to_string()]);
    assert!(matches!(decision, ProtocolDecision::Proceed(_)));
}

#[test]
fn endpoint_nominal_admission_rejects_malformed_and_mismatched_roles() {
    let mut malformed = fixture_hello();
    malformed.endpoint_id = "builder\ncontrol".to_string();
    let malformed_decision = validate_hello(&malformed, "builder-1", &[]);

    let mismatch_decision = validate_hello(&fixture_hello(), "builder-2", &[]);

    assert!(matches!(malformed_decision, ProtocolDecision::Reject(reason) if reason.contains("control-character")));
    assert!(matches!(mismatch_decision, ProtocolDecision::Reject(reason) if reason == "endpoint identity mismatch"));
}

#[test]
fn request_nominal_admission_rejects_control_bearing_wire_value() {
    let mut request = fixture_request();
    request.request_id = "request\ncontrol".to_string();

    let error = validate_concrete_request(&request, &fixture_ticket()).unwrap_err();

    assert_eq!(error, "remote-request-id-control-character");
}

#[test]
fn protocol_mismatch_fails_closed() {
    let hello = RemoteHello {
        alpn: "wrong".to_string(),
        version: REMOTE_PROTOCOL_VERSION,
        endpoint_id: "builder-1".to_string(),
        capabilities: Vec::new(),
        workspace_policy: None,
    };
    let decision = validate_hello(&hello, "builder-1", &[]);
    assert!(matches!(decision, ProtocolDecision::Reject(reason) if reason.contains("unsupported ALPN")));
}

#[test]
fn malformed_request_does_not_consume_ticket() {
    let mut ticket = fixture_ticket();
    let request = ConcreteBuildRequest {
        request_id: "r1".to_string(),
        endpoint_binding: None,
        store_prefix: "/mantle/store".to_string(),
        input_refs: Vec::new(),
        source_input_refs: Vec::new(),
        upload_bytes: 0,
        build_time_limit_secs: 1,
        contains_raw_frontend_eval: true,
        payload: fixture_payload(),
        expected_outputs: fixture_expected_outputs(),
        production_attempt: None,
        transfer_policy: None,
        resource_requirements: None,
        locality_scope: None,
        failure_debug_policy: crunch_build::distributed::RemoteFailureDebugPolicy::default(),
        failure_replay: None,
    };
    assert!(validate_concrete_request(&request, &ticket).is_err());
    redeem_after_queue(&mut ticket, false).unwrap();
    assert_eq!(ticket.uses_remaining, 1);
}

#[test]
fn ci_boundary_concrete_request_passes_validation_without_frontend_eval() {
    // V12: a concrete build request from an external CI system passes
    // validation when it contains a valid derivation payload.
    // r[verify remote_builds.production_ci_build_separation]
    let ticket = fixture_ticket();
    let request = ConcreteBuildRequest {
        request_id: "ci-job-42".to_string(),
        contains_raw_frontend_eval: false,
        ..fixture_request()
    };
    validate_concrete_request(&request, &ticket).unwrap();
}

#[test]
fn ci_boundary_rejects_frontend_eval_before_coordinator_admission() {
    // V12: a request with CI-owned frontend eval fields is rejected
    // before it reaches the coordinator.
    // r[verify remote_builds.production_ci_build_separation]
    let ticket = fixture_ticket();
    let request = ConcreteBuildRequest {
        request_id: "eval-request".to_string(),
        contains_raw_frontend_eval: true,
        ..fixture_request()
    };
    let err = validate_concrete_request(&request, &ticket).unwrap_err();
    assert!(
        err.contains("contains-raw-frontend-eval") || err.contains("raw-frontend-evaluation-rejected"),
        "expected frontend eval rejection, got: {err}"
    );
}

#[test]
fn valid_request_redeems_ticket_once() {
    let mut ticket = fixture_ticket();
    let auth = TicketAuthRequest {
        ticket_id: ticket.id.clone(),
        secret: fixture_ticket_token().to_string(),
        client_endpoint: Some("client-a".to_string()),
        now_unix_s: 2,
        attenuated_grant: None,
    };
    assert_eq!(authorize_ticket(&ticket, &auth, fixture_auth_facts(2)), TicketDecision::Authorized);
    let request = ConcreteBuildRequest {
        request_id: "r1".to_string(),
        endpoint_binding: None,
        store_prefix: "/mantle/store".to_string(),
        input_refs: vec!["input-a".to_string()],
        source_input_refs: Vec::new(),
        upload_bytes: 1,
        build_time_limit_secs: 1,
        contains_raw_frontend_eval: false,
        payload: fixture_payload(),
        expected_outputs: fixture_expected_outputs(),
        production_attempt: None,
        transfer_policy: None,
        resource_requirements: None,
        locality_scope: None,
        failure_debug_policy: crunch_build::distributed::RemoteFailureDebugPolicy::default(),
        failure_replay: None,
    };
    validate_concrete_request(&request, &ticket).unwrap();
    redeem_after_queue(&mut ticket, true).unwrap();
    assert_eq!(ticket.uses_remaining, 0);
}

#[test]
fn production_redemption_requires_durable_commit_before_continuation() {
    let mut state = RemoteTicketState::default();
    let ticket_id = fixture_ticket().id.clone();
    state.tickets.insert(ticket_id.clone(), fixture_ticket());
    let mut failed_commit_observed_redeemed_state = false;
    let error = redeem_and_commit_ticket_state(&mut state, &ticket_id, &mut |candidate| {
        failed_commit_observed_redeemed_state = candidate.tickets[&ticket_id].uses_remaining == 0;
        Err("simulated-fsync-failure".to_string())
    })
    .unwrap_err();

    assert_eq!(error, "remote-ticket-state-commit-failed");
    assert!(failed_commit_observed_redeemed_state);
    assert_eq!(state.tickets[&ticket_id].uses_remaining, 1);

    let mut committed_uses = None;
    redeem_and_commit_ticket_state(&mut state, &ticket_id, &mut |candidate| {
        committed_uses = Some(candidate.tickets[&ticket_id].uses_remaining);
        Ok(())
    })
    .unwrap();
    assert_eq!(committed_uses, Some(0));
    assert_eq!(state.tickets[&ticket_id].uses_remaining, 0);
}

#[test]
fn production_persistence_failure_emits_no_success_frame() {
    let temp = tempfile::tempdir().unwrap();
    let builder = fixture_loopback_builder();
    let verifier_key = fixture_ticket_verifier_key();
    let executor = fixture_local_build_executor();
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    client.request.transfer_policy = Some(RemoteTransferPolicy::default());
    let binding_config = endpoint_binding_tests::provision(temp.path(), &builder);
    client.request.endpoint_binding = Some(binding_config.build_binding().unwrap().clone());
    client.request.production_attempt = Some(RemoteProductionAttemptBinding {
        job_id: RemoteJobId::new("ticket-commit-test-job".to_string()).unwrap(),
        attempt_id: RemoteAttemptId::new("ticket-commit-test-attempt".to_string()).unwrap(),
        fence_generation: RemoteFenceGeneration::INITIAL,
    });
    let frames = vec![
        RemoteFrame::Hello { hello: client.hello },
        RemoteFrame::AuthTicket { auth: client.auth },
        RemoteFrame::BuildRequest {
            request: Box::new(client.request),
        },
        RemoteFrame::InputManifest {
            manifest: client.input_manifest,
        },
    ];
    let encoded = encode_frame_stream(&frames);
    let mut reader = &encoded[..];
    let mut writer = Vec::new();
    let context = RemoteProductionServerContext {
        builder: &builder,
        verifier_key: &verifier_key,
        executor: &executor,
        secret_request: None,
        usage_cgroup_root: None,
        credential_state_dir: temp.path(),
        binding_config: Some(&binding_config),
        execution_state_dir: temp.path(),
        authenticated_client_endpoint: None,
        attenuation_verifier: None,
    };
    let mut is_request_admitted = false;
    let error = serve_stdio_remote_production_once_with_commit(
        &mut reader,
        &mut writer,
        &context,
        &mut |_auth, request, _admission, _session| {
            is_request_admitted = !request.request_id.is_empty();
            Err("remote-ticket-state-commit-failed".to_string())
        },
    )
    .unwrap_err();

    assert_eq!(error, "remote-ticket-state-commit-failed");
    assert!(is_request_admitted);
    assert!(writer.is_empty());
}

#[cfg(target_os = "linux")]
struct WorkerClockTestPort(Option<u64>);

#[cfg(target_os = "linux")]
impl crunch_remote_app::ClockObservationPort for WorkerClockTestPort {
    fn now_unix_s(&mut self) -> Result<u64, crunch_remote_app::PortError> {
        self.0.ok_or_else(|| crunch_remote_app::PortError {
            capability: crunch_remote_app::Capability::Clock,
            reason: "worker-clock-unavailable".to_string(),
        })
    }
}

#[cfg(target_os = "linux")]
struct RealWorkerClockCase {
    _temp: tempfile::TempDir,
    state_dir: PathBuf,
    signer_key_id: String,
    outcome: Result<(), String>,
    frames: Vec<RemoteFrame>,
    executor_launch_blocked: bool,
}

#[cfg(target_os = "linux")]
fn physical_test_derivation_request(name: &str, script: &str) -> ConcreteBuildRequest {
    let mut derivation = fixture_crunch_derivation(name, Vec::new());
    derivation.args = vec!["-c".to_string(), script.to_string()];
    let drv_json = serde_json::to_string(&derivation).expect("physical derivation serializes");
    let mut known_paths = crunch_glue::ConversionCache::new("/mantle/store");
    let (drv_path, nix_drv) =
        crunch_glue::convert(&derivation, &mut known_paths).expect("physical derivation converts");
    let expected_path = nix_drv.outputs["out"]
        .path
        .as_ref()
        .expect("input-addressed physical output")
        .to_absolute_path_with_prefix("/mantle/store");
    let mut request = fixture_request();
    request.input_refs.clear();
    request.upload_bytes = 0;
    request.build_time_limit_secs = 120;
    request.payload = RemoteConcreteBuildPayload::Derivation {
        drv_path: drv_path.to_absolute_path_with_prefix("/mantle/store"),
        drv_json,
    };
    request.expected_outputs = vec![RemoteExpectedOutput {
        name: "out".to_string(),
        logical_path: Some(expected_path),
    }];
    request.transfer_policy = Some(RemoteTransferPolicy::default());
    request
}

#[cfg(target_os = "linux")]
fn run_real_worker_clock_case(name: &str, script: &str, observed_unix_s: Option<u64>) -> RealWorkerClockCase {
    let temp = tempfile::tempdir().expect("isolated physical worker state");
    let mut executor = fixture_local_build_executor();
    executor.coordinator_state_dir = temp.path().join("coordinator");
    executor.state_dir = temp.path().join("state");
    executor.output_dir = temp.path().join("store");
    let signer_key_id = executor.signing_key_id();
    let mut builder = fixture_loopback_builder();
    builder.signing_key_id = signer_key_id.clone();
    let verifier_key = fixture_ticket_verifier_key();
    let mut request = physical_test_derivation_request(name, script);
    request.production_attempt = Some(RemoteProductionAttemptBinding {
        job_id: RemoteJobId::new(format!("worker-clock-job-{name}")).expect("physical worker job id"),
        attempt_id: RemoteAttemptId::new(format!("worker-clock-attempt-{name}")).expect("physical worker attempt id"),
        fence_generation: RemoteFenceGeneration::INITIAL,
    });
    request.failure_debug_policy.capture.enabled = true;
    let policy = request.transfer_policy.expect("physical request transfer policy");
    let hello = fixture_hello();
    let opening = RemoteProductionServerOpening {
        accepted_capabilities: hello.capabilities.clone(),
        hello,
        server_now_unix_s: 1,
        max_upload_bytes: 0,
        request,
        policy,
        missing: Vec::new(),
        is_trace_negotiated: false,
        trace_context_health: accept_remote_trace_context(false, None, None).1,
    };
    let context = RemoteProductionServerContext {
        builder: &builder,
        verifier_key: &verifier_key,
        executor: &executor,
        secret_request: None,
        usage_cgroup_root: None,
        credential_state_dir: temp.path(),
        binding_config: None,
        execution_state_dir: temp.path(),
        authenticated_client_endpoint: None,
        attenuation_verifier: None,
    };
    let attempt = opening.request.production_attempt.as_ref().expect("physical worker attempt");
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &opening.request.request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &attempt.job_id,
            attempt_id: &attempt.attempt_id,
            fence_generation: attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Worker,
    )
    .expect("physical Worker effect session");
    let runtime = tokio::runtime::Runtime::new().expect("physical worker runtime");
    let mut reader = &[][..];
    let mut writer = Vec::new();
    let mut clock = WorkerClockTestPort(observed_unix_s);
    let outcome = send_remote_production_result(
        &mut reader,
        &mut writer,
        &context,
        RemoteProductionResultInput {
            opening: &opening,
            runtime: &runtime,
            uploaded_bytes: 0,
            clock: &mut clock,
        },
        &mut session,
    );
    let frames = decode_remote_frame_stream(&writer).expect("physical worker frames stay valid");
    let executor_launch_blocked = session
        .plan(crunch_remote_core::effect::EffectKind::ExecutorLaunch, crunch_remote_core::effect::EffectLimits {
            bytes_max: 0,
            items_max: 1,
            time_secs_max: 0,
        })
        .is_err_and(|reason| reason == crunch_remote_core::effect::EffectBlocker::SessionFailed);
    RealWorkerClockCase {
        _temp: temp,
        state_dir: executor.state_dir.clone(),
        signer_key_id,
        outcome,
        frames,
        executor_launch_blocked,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn real_worker_clock_precedes_local_build_and_seals_failure_timestamp() {
    const OBSERVED_UNIX_S: u64 = 2_000_000_000;
    let unavailable = run_real_worker_clock_case("unavailable", "exit 23", None);
    assert!(unavailable.outcome.is_err());
    assert!(unavailable.executor_launch_blocked);
    assert!(!unavailable.state_dir.exists(), "failed clock must not launch the physical executor");
    assert!(
        unavailable
            .frames
            .iter()
            .all(|frame| { !matches!(frame, RemoteFrame::BuildFinished { .. } | RemoteFrame::Done { .. }) })
    );

    let failed_build = run_real_worker_clock_case("failed-build", "exit 23", Some(OBSERVED_UNIX_S));
    assert!(failed_build.outcome.is_err());
    assert!(failed_build.executor_launch_blocked);
    assert!(
        failed_build
            .frames
            .iter()
            .all(|frame| { !matches!(frame, RemoteFrame::BuildFinished { .. } | RemoteFrame::Done { .. }) })
    );
    let bundles = failed_build
        .state_dir
        .join(crate::remote_failure_debug::REMOTE_FAILURE_DEBUG_STORE_DIR)
        .join("bundles");
    let mut entries = std::fs::read_dir(bundles).unwrap_or_else(|error| {
        panic!("real executor failure did not publish a durable bundle ({:?}): {error}", failed_build.outcome)
    });
    let bundle_path = entries.next().expect("physical failure bundle exists").expect("failure bundle entry").path();
    assert!(entries.next().is_none(), "one physical build failure has one bundle");
    let (bundle, _) = crate::remote_failure_debug::load_and_validate_remote_failure_debug_bundle(&bundle_path)
        .expect("real failure bundle validates from disk");
    assert_eq!(bundle.created_unix_s, OBSERVED_UNIX_S);

    let accepted =
        run_real_worker_clock_case("accepted-build", "printf 'worker-output\\n' > \"$out\"", Some(OBSERVED_UNIX_S));
    assert!(accepted.outcome.is_err(), "no client transfer demand was supplied after the real build");
    let finished = accepted
        .frames
        .iter()
        .find_map(|frame| match frame {
            RemoteFrame::BuildFinished { result } => Some(result),
            _ => None,
        })
        .unwrap_or_else(|| panic!("real local executor did not produce a signed result: {:?}", accepted.outcome));
    assert_eq!(finished.builder_signing_key_id, accepted.signer_key_id);
    assert_eq!(finished.outputs.len(), 1);
    assert_eq!(finished.outputs[0].path_info_signing_key_id, accepted.signer_key_id);
    assert!(finished.outputs[0].path_info.as_ref().is_some_and(|info| !info.signatures.is_empty()));
    assert!(accepted.frames.iter().all(|frame| !matches!(frame, RemoteFrame::Done { .. })));
}

#[cfg(target_os = "linux")]
fn real_signed_worker_transcript(
    request: &ConcreteBuildRequest,
    worker_endpoint: &str,
    worker_root: &Path,
    receiver_state_dir: &Path,
) -> RemoteStdioTranscript {
    use std::os::unix::net::UnixStream;

    let mut executor = fixture_local_build_executor();
    executor.endpoint_id = worker_endpoint.to_string();
    executor.coordinator_state_dir = worker_root.join("coordinator");
    executor.state_dir = worker_root.join("state");
    executor.output_dir = worker_root.join("store");
    let mut builder = fixture_loopback_builder();
    builder.endpoint_id = worker_endpoint.to_string();
    builder.signing_key_id = executor.signing_key_id();
    let verifier_key = fixture_ticket_verifier_key();
    let mut hello = fixture_hello();
    hello.endpoint_id = worker_endpoint.to_string();
    let policy = request.transfer_policy.expect("physical transfer policy");
    let opening = RemoteProductionServerOpening {
        accepted_capabilities: hello.capabilities.clone(),
        hello,
        server_now_unix_s: 1,
        max_upload_bytes: 0,
        request: request.clone(),
        policy,
        missing: Vec::new(),
        is_trace_negotiated: false,
        trace_context_health: accept_remote_trace_context(false, None, None).1,
    };
    let context = RemoteProductionServerContext {
        builder: &builder,
        verifier_key: &verifier_key,
        executor: &executor,
        secret_request: None,
        usage_cgroup_root: None,
        credential_state_dir: worker_root,
        binding_config: None,
        execution_state_dir: worker_root,
        authenticated_client_endpoint: None,
        attenuation_verifier: None,
    };
    let attempt = request.production_attempt.as_ref().expect("physical attempt binding");
    let mut worker_session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &request.request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &attempt.job_id,
            attempt_id: &attempt.attempt_id,
            fence_generation: attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Worker,
    )
    .expect("bound physical Worker session");
    let (mut client, mut worker) = UnixStream::pair().expect("physical duplex control and data stream");
    let timeout = std::time::Duration::from_secs(180);
    client.set_read_timeout(Some(timeout)).expect("bounded client read");
    worker.set_read_timeout(Some(timeout)).expect("bounded worker read");
    std::thread::scope(|scope| {
        let worker_result = scope.spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("physical Worker runtime");
            let mut reader = worker.try_clone().expect("Worker duplex reader");
            let mut clock = WorkerClockTestPort(Some(2_000_000_000));
            send_remote_production_result(
                &mut reader,
                &mut worker,
                &context,
                RemoteProductionResultInput {
                    opening: &opening,
                    runtime: &runtime,
                    uploaded_bytes: 0,
                    clock: &mut clock,
                },
                &mut worker_session,
            )
        });
        let mut reader = client.try_clone().expect("client duplex reader");
        let mut frames = Vec::with_capacity(6);
        for kind in [
            RemoteFrameKind::BuildQueued,
            RemoteFrameKind::BuildStarted,
            RemoteFrameKind::BuildFinished,
            RemoteFrameKind::TransferManifest,
        ] {
            frames.push(read_expected_remote_frame(&mut reader, kind).expect("real Worker output frame"));
        }
        let RemoteFrame::TransferManifest { transfer } = frames.last().expect("physical output manifest") else {
            panic!("physical Worker did not send its manifest");
        };
        let transfer = transfer.clone();
        let receiver_root =
            crate::remote_transfer::remote_transfer_receiver_root(receiver_state_dir, &transfer.manifest.session_id);
        let mut receiver = crate::remote_transfer::begin_remote_transfer_receive(
            transfer.manifest.clone(),
            &transfer.manifest_digest_blake3,
            policy,
            receiver_state_dir,
            &receiver_root,
            crate::remote_transfer::RemoteTransferRunOptions {
                direction: crate::remote_transfer::RemoteTransferDirection::Download,
                interrupt_after_chunks: None,
                now_unix_s: 1,
                lease_expires_unix_s: 10_000,
                admission: crate::remote_transfer::RemoteTransferAdmissionFacts {
                    required_closure_metadata_verified: true,
                    path_info_admitted: true,
                },
            },
        )
        .expect("start physical output receiver");
        receive_remote_transfer_interactively(&mut reader, &mut client, &mut receiver, RemoteTransferReceiveInput {
            direction: crate::remote_transfer::RemoteTransferDirection::Download,
            state_dir: None,
            attempt: None,
            interrupt_after_chunks: None,
        })
        .expect("receive actual signed PathInfo and NAR chunks");
        let report = receiver.finish().expect("real output transfer completes");
        assert_eq!(report.disposition, crate::remote_transfer::RemoteTransferShellDisposition::Completed);
        drop(receiver);
        write_remote_control_frame(&mut client, &RemoteFrame::TransferComplete {
            direction: crate::remote_transfer::RemoteTransferDirection::Download,
            report,
        })
        .expect("acknowledge physical output transfer");
        frames.push(
            read_expected_remote_frame(&mut reader, RemoteFrameKind::OutputTransferDone)
                .expect("physical Worker confirms transfer"),
        );
        frames.push(read_expected_remote_frame(&mut reader, RemoteFrameKind::Done).expect("physical Worker finishes"));
        worker_result.join().expect("physical Worker thread survives").expect("physical Worker succeeds");
        RemoteStdioTranscript {
            binding: RemoteTransportBinding::Stdio,
            frames,
            stderr_summary: String::new(),
            telemetry: RemoteTelemetryBuffer::default(),
            streaming_output: Some(RemoteStreamingOutputReceipt {
                manifest: transfer.manifest,
                manifest_digest_blake3: transfer.manifest_digest_blake3,
                receiver_root,
            }),
            trace_context_health: None,
        }
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_signed_stdio_stale_result_is_rejected_before_import_and_successor_imports() {
    let temp = tempfile::tempdir().expect("isolated physical coordinator and stores");
    let coordinator_dir = temp.path().join("coordinator");
    let signer = fixture_local_build_executor().signing_key_id();
    let trusted = vec![signer.clone()];
    let script = r#"i=0; while [ "$i" -lt 4096 ]; do byte=$((i % 251)); high=$((byte / 64)); middle=$(( (byte / 8) % 8 )); low=$((byte % 8)); printf '%b' "\\0${high}${middle}${low}"; i=$((i + 1)); done > "$out""#;
    let mut request = physical_test_derivation_request("fenced-real-output", script);
    request.resource_requirements = Some(fixture_resource_requirements());
    let mut state = RemoteCoordinatorState {
        state_dir: Some(coordinator_dir.clone()),
        ..RemoteCoordinatorState::default()
    };
    let mut first_worker = fixture_worker_registration();
    first_worker.output_signing_key_ids = trusted.clone();
    first_worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, first_worker.clone()).expect("original worker registers");
    let mut dispatch_request = fixture_coordinator_request();
    dispatch_request.request = request.clone();
    dispatch_request.trusted_output_keys = trusted.clone();
    dispatch_request.resource_requirements = request.resource_requirements.clone();
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id, resource_fit, ..
    } = admit_fixture_dispatch(&mut state, &dispatch_request).expect("physical request dispatches")
    else {
        panic!("physical request must be assigned");
    };
    assert_eq!(resource_fit, crunch_build::ResourceFitClass::Exact);
    let original = state.jobs[&job_id].current_attempt.as_ref().expect("original attempt persists").clone();
    let original_lease_id =
        state.jobs[&job_id].resource_lease_id_blake3.as_ref().expect("original capacity reserved").clone();
    let original_lease = &state.resource_leases[&original_lease_id];
    assert_eq!(original_lease.scope.worker_endpoint_id, "builder-1");
    assert_eq!(original_lease.scope.job_id, job_id);
    assert_eq!(original_lease.scope.attempt_id, original.attempt_id);
    assert_eq!(original_lease.scope.fence_generation, original.fence_generation);
    assert_eq!(original_lease.reserved, request.resource_requirements.as_ref().unwrap().quantities);
    let original_binding = RemoteProductionAttemptBinding {
        job_id: job_id.clone(),
        attempt_id: original.attempt_id.clone(),
        fence_generation: original.fence_generation,
    };
    let mut original_request = request.clone();
    original_request.production_attempt = Some(original_binding.clone());
    let original_transcript = real_signed_worker_transcript(
        &original_request,
        "builder-1",
        &temp.path().join("worker-original"),
        &temp.path().join("receiver-original"),
    );
    validate_remote_stdio_output_import(&original_request, &trusted, &original_transcript)
        .expect("original signed physical output and completed receiver are valid");
    let RemoteFrame::BuildFinished {
        result: original_result,
    } = &original_transcript.frames[2]
    else {
        panic!("real original Worker must produce signed BuildFinished");
    };
    let store_path =
        original_result.outputs[0].path_info.as_ref().expect("signed original PathInfo").store_path.clone();
    assert!(!original_result.outputs[0].path_info.as_ref().unwrap().signatures.is_empty());
    first_worker.endpoint_id = "builder-2".to_string();
    apply_worker_registration(&mut state, first_worker).expect("successor worker registers");

    let before_backoff = state.clone();
    let persisted_before_backoff =
        std::fs::read(coordinator_state_path(&coordinator_dir)).expect("original durable lease");
    let retry_policy = RemoteAttemptRetryPolicy::default();
    let backoff = reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        retry_policy,
        RemoteAttemptTimeFacts {
            now_unix_s: TEST_RETRY_FAILURE_UNIX_S + retry_policy.retry_delay_secs - 1,
            ..fixture_retry_time()
        },
    )
    .expect("early retry produces a bounded denial");
    assert!(matches!(
        backoff,
        RemoteCoordinatorDispatchDecision::Reject { reason }
            if reason == RemoteAttemptReasonCode::RetryBackoffRequired.as_str()
    ));
    assert_eq!(state, before_backoff);
    assert_eq!(std::fs::read(coordinator_state_path(&coordinator_dir)).unwrap(), persisted_before_backoff);

    reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        retry_policy,
        fixture_retry_time(),
    )
    .expect("higher-fence successor persists");
    let successor_lease_id =
        state.jobs[&job_id].resource_lease_id_blake3.as_ref().expect("successor capacity reserved").clone();
    assert_ne!(successor_lease_id, original_lease_id);
    assert!(!state.resource_leases.contains_key(&original_lease_id));
    assert_eq!(state.resource_leases.len(), 1);
    assert_eq!(state.jobs[&job_id].resource_fit, Some(crunch_build::ResourceFitClass::Exact));
    let successor_lease = &state.resource_leases[&successor_lease_id];
    assert_eq!(successor_lease.scope.worker_endpoint_id, "builder-2");
    assert_eq!(successor_lease.scope.job_id, job_id);
    assert_eq!(successor_lease.scope.attempt_id, state.jobs[&job_id].current_attempt.as_ref().unwrap().attempt_id);
    assert_eq!(
        successor_lease.scope.fence_generation,
        state.jobs[&job_id].current_attempt.as_ref().unwrap().fence_generation
    );
    assert_eq!(successor_lease.reserved, request.resource_requirements.as_ref().unwrap().quantities);
    let mut restarted = load_coordinator_state(&coordinator_dir).expect("durable successor reloads");
    let successor = restarted.jobs[&job_id].current_attempt.as_ref().expect("successor attempt persists");
    assert_eq!(successor.job_id, original.job_id);
    assert!(successor.fence_generation > original.fence_generation);
    let successor_binding = RemoteProductionAttemptBinding {
        job_id: job_id.clone(),
        attempt_id: successor.attempt_id.clone(),
        fence_generation: successor.fence_generation,
    };
    let before = restarted.clone();
    let persisted_before = std::fs::read(coordinator_state_path(&coordinator_dir)).expect("durable successor bytes");
    let client_dir = temp.path().join("client");
    let mut store = remote_import_store(&client_dir).await;
    assert!(store.pathinfo_service().get(*store_path.digest()).await.unwrap().is_none());
    let exported = store_path.to_absolute_path_with_prefix(store.output_dir_str());
    assert!(std::fs::symlink_metadata(&exported).is_err());
    let error = admit_fenced_remote_stdio_output(
        &mut restarted,
        &original_binding,
        true,
        &original_request,
        &trusted,
        &original_transcript,
        TEST_RETRY_NOW_UNIX_S,
    )
    .expect_err("valid signed original result cannot pass a newer same-job fence");
    assert_eq!(error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert_eq!(restarted, before);
    assert!(restarted.resource_leases.contains_key(&successor_lease_id));
    assert_eq!(std::fs::read(coordinator_state_path(&coordinator_dir)).unwrap(), persisted_before);
    assert!(store.pathinfo_service().get(*store_path.digest()).await.unwrap().is_none());
    assert!(std::fs::symlink_metadata(&exported).is_err(), "stale output must not materialize");

    start_remote_production_attempt_if_queued(
        &mut restarted,
        &successor_binding,
        TEST_RETRY_NOW_UNIX_S.saturating_add(1),
    )
    .expect("current successor starts");
    let mut successor_request = request;
    successor_request.production_attempt = Some(successor_binding.clone());
    let successor_transcript = real_signed_worker_transcript(
        &successor_request,
        "builder-2",
        &temp.path().join("worker-successor"),
        &temp.path().join("receiver-successor"),
    );
    for transcript in [&original_transcript, &successor_transcript] {
        assert_eq!(transcript.frames.iter().map(RemoteFrame::kind).collect::<Vec<_>>(), [
            RemoteFrameKind::BuildQueued,
            RemoteFrameKind::BuildStarted,
            RemoteFrameKind::BuildFinished,
            RemoteFrameKind::TransferManifest,
            RemoteFrameKind::OutputTransferDone,
            RemoteFrameKind::Done,
        ]);
    }
    let admission = admit_fenced_remote_stdio_output(
        &mut restarted,
        &successor_binding,
        true,
        &successor_request,
        &trusted,
        &successor_transcript,
        TEST_RETRY_NOW_UNIX_S.saturating_add(1),
    )
    .expect("signed current higher-fence output admits");
    let RemoteFrame::BuildFinished {
        result: successor_result,
    } = &successor_transcript.frames[2]
    else {
        panic!("real successor Worker must produce signed BuildFinished");
    };
    assert_eq!(successor_result.builder_signing_key_id, signer);
    assert_eq!(admission.output_digest_blake3, successor_result.output_digest_blake3);
    assert_eq!(
        successor_result.outputs[0].path_info.as_ref().expect("signed successor PathInfo").store_path,
        store_path
    );
    let mut client_session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &successor_request.request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &successor_binding.job_id,
            attempt_id: &successor_binding.attempt_id,
            fence_generation: successor_binding.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .expect("bound current Client session");
    let imported = import_admitted_remote_stdio_outputs(AdmittedRemoteStdioOutputImportInput {
        session: &mut client_session,
        store: &mut store,
        request: &successor_request,
        admission: &admission,
        transcript: &successor_transcript,
        is_root: true,
        root_source: Some(crunch_store::GcRootSource::Build),
    })
    .await
    .expect("real signed current PathInfo and NAR import durably");
    let persisted = store
        .pathinfo_service()
        .get(*store_path.digest())
        .await
        .unwrap()
        .expect("signed PathInfo persisted");
    assert!(!persisted.signatures.is_empty());
    assert_eq!(imported.outputs[0].path_info_signing_key_id, signer);
    assert_eq!(imported.request_id, admission.request_id);
    assert_eq!(imported.transfer, admission.transfer);
    let expected_bytes = (0..4_096).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    assert_eq!(std::fs::read(exported).expect("physical output materializes"), expected_bytes);
    assert!(restarted.jobs[&job_id].output_admission_completed);
    complete_remote_production_attempt(
        &mut restarted,
        &successor_binding,
        &admission.output_digest_blake3,
        TEST_RETRY_NOW_UNIX_S + 2,
    )
    .expect("signed current output completes and releases reserved capacity");
    assert_eq!(restarted.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Finished);
    assert!(restarted.jobs[&job_id].resource_lease_id_blake3.is_none());
    assert!(restarted.resource_leases.is_empty());
    let durable = load_coordinator_state(&coordinator_dir).expect("completed signed job reloads");
    assert_eq!(durable.jobs[&job_id], restarted.jobs[&job_id]);
    assert!(durable.resource_leases.is_empty());

    // A duplicate completion (same or later event) must be refused and must
    // not change the finished job or resurrect a lease.
    let completed = restarted.jobs[&job_id].clone();
    let duplicate = complete_remote_production_attempt(
        &mut restarted,
        &successor_binding,
        &admission.output_digest_blake3,
        TEST_RETRY_NOW_UNIX_S + 2,
    )
    .expect_err("duplicate completion is refused");
    assert!(
        matches!(duplicate.as_str(), "terminal-attempt" | "already-applied" | "current-attempt-completed"),
        "unexpected duplicate-completion reason: {duplicate}"
    );
    assert_eq!(restarted.jobs[&job_id], completed);
    assert!(restarted.resource_leases.is_empty());
}

#[test]
fn production_concurrent_one_use_contenders_commit_exactly_once() {
    let temp = tempfile::tempdir().unwrap();
    let (verifier_key, auth, request) = persist_transaction_ticket(temp.path(), 1);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(CONCURRENT_CONTENDER_COUNT));
    let contenders = (0..CONCURRENT_CONTENDER_COUNT)
        .map(|_| {
            let state_dir = temp.path().to_path_buf();
            let verifier_key = verifier_key.clone();
            let auth = auth.clone();
            let request = request.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut session = crunch_remote_core::effect::EffectSession::new(&request.request_id).unwrap();
                commit_remote_ticket_admission_for_state(
                    CommitRemoteTicketAdmissionInput {
                        credential_state_dir: &state_dir,
                        verifier_key: &verifier_key,
                        authenticated_client_endpoint: None,
                        auth: &auth,
                        request: &request,
                        attenuation: None,
                    },
                    &mut session,
                )
            })
        })
        .collect::<Vec<_>>();
    let results = contenders.into_iter().map(|contender| contender.join().unwrap()).collect::<Vec<_>>();
    let committed_count = results.iter().filter(|result| result.is_ok()).count();
    let rejected_count = results.len().saturating_sub(committed_count);
    let state = load_ticket_state(temp.path()).unwrap();

    assert_eq!(committed_count, 1);
    assert_eq!(rejected_count, 1);
    assert_eq!(state.tickets[TRANSACTION_TICKET_ID].uses_remaining, 0);
}

#[test]
fn production_admission_reloads_state_and_preserves_intervening_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let (verifier_key, auth, request) = persist_transaction_ticket(temp.path(), STALE_TRANSACTION_TICKET_USES);
    let mut session = crunch_remote_core::effect::EffectSession::new(&request.request_id).unwrap();
    commit_remote_ticket_admission_for_state(
        CommitRemoteTicketAdmissionInput {
            credential_state_dir: temp.path(),
            verifier_key: &verifier_key,
            authenticated_client_endpoint: None,
            auth: &auth,
            request: &request,
            attenuation: None,
        },
        &mut session,
    )
    .unwrap();
    {
        let _guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(temp.path()).unwrap();
        let mut state = load_ticket_state(temp.path()).unwrap();
        state.invalidated_legacy_ticket_ids.insert(EXTERNAL_LEGACY_TICKET_ID.to_string());
        save_ticket_state(temp.path(), &state).unwrap();
    }
    let mut session = crunch_remote_core::effect::EffectSession::new(&request.request_id).unwrap();
    commit_remote_ticket_admission_for_state(
        CommitRemoteTicketAdmissionInput {
            credential_state_dir: temp.path(),
            verifier_key: &verifier_key,
            authenticated_client_endpoint: None,
            auth: &auth,
            request: &request,
            attenuation: None,
        },
        &mut session,
    )
    .unwrap();
    let state = load_ticket_state(temp.path()).unwrap();

    assert_eq!(state.tickets[TRANSACTION_TICKET_ID].uses_remaining, 0);
    assert!(state.invalidated_legacy_ticket_ids.contains(EXTERNAL_LEGACY_TICKET_ID));
}

#[test]
fn forged_client_time_and_endpoint_cannot_expand_ticket_authority() {
    let mut expired = fixture_ticket();
    expired.expires_unix_s = EXPIRED_TICKET_UNIX_S;
    let forged = TicketAuthRequest {
        ticket_id: expired.id.clone(),
        secret: fixture_ticket_token().to_string(),
        client_endpoint: Some("client-a".to_string()),
        now_unix_s: FORGED_CLIENT_NOW_UNIX_S,
        attenuated_grant: None,
    };

    assert_eq!(
        authorize_ticket(&expired, &forged, RemoteTicketAuthFacts {
            server_now_unix_s: AUTHORITY_NOW_AFTER_EXPIRY_UNIX_S,
            authenticated_client_endpoint: Some("client-a"),
        },),
        TicketDecision::Reject("ticket-expired".to_string())
    );
    let bound = fixture_ticket();
    assert_eq!(
        authorize_ticket(&bound, &forged, RemoteTicketAuthFacts {
            server_now_unix_s: 2,
            authenticated_client_endpoint: None,
        },),
        TicketDecision::Reject("ticket-client-endpoint-mismatch".to_string())
    );
    assert_eq!(
        authorize_ticket(&bound, &forged, RemoteTicketAuthFacts {
            server_now_unix_s: 2,
            authenticated_client_endpoint: Some("attacker-controlled-peer"),
        },),
        TicketDecision::Reject("ticket-client-endpoint-mismatch".to_string())
    );
}

#[test]
fn ticket_authorization_rejects_revoked_and_expired_tickets() {
    let mut revoked = fixture_ticket();
    revoked.revoked = true;
    let mut expired = fixture_ticket();
    expired.expires_unix_s = 2;
    let auth = TicketAuthRequest {
        ticket_id: revoked.id.clone(),
        secret: fixture_ticket_token().to_string(),
        client_endpoint: Some("client-a".to_string()),
        now_unix_s: 2,
        attenuated_grant: None,
    };

    assert_eq!(
        authorize_ticket(&revoked, &auth, fixture_auth_facts(2)),
        TicketDecision::Reject("ticket-revoked".to_string())
    );
    assert_eq!(
        authorize_ticket(&expired, &auth, fixture_auth_facts(2)),
        TicketDecision::Reject("ticket-expired".to_string())
    );
}

#[test]
fn concrete_request_requires_executable_payload_and_expected_outputs() {
    let ticket = fixture_ticket();
    let mut empty_payload = fixture_request();
    empty_payload.payload = RemoteConcreteBuildPayload::Action {
        action_id: "action-1".to_string(),
        spec_json: String::new(),
    };
    let mut empty_outputs = fixture_request();
    empty_outputs.expected_outputs = Vec::new();

    assert_eq!(
        validate_concrete_request(&empty_payload, &ticket).expect_err("empty payload is rejected"),
        "remote-build-payload-empty"
    );
    assert_eq!(
        validate_concrete_request(&empty_outputs, &ticket).expect_err("empty outputs are rejected"),
        "remote-expected-outputs-empty"
    );
}

#[test]
fn remote_output_digest_changes_when_payload_identity_changes() {
    let mut changed = fixture_request();
    changed.payload = RemoteConcreteBuildPayload::Action {
        action_id: "action-2".to_string(),
        spec_json: fixture_action_spec_json("action-2"),
    };
    let original_digest =
        remote_loopback_output_digest(&fixture_request(), &["input-a".to_string()]).expect("original digest plans");
    let changed_digest =
        remote_loopback_output_digest(&changed, &["input-a".to_string()]).expect("changed digest plans");

    assert_ne!(original_digest, changed_digest);
    assert_eq!(original_digest.len(), BLAKE3_HEX_LENGTH_CHARS);
}

#[test]
fn action_payload_plans_typed_executor_boundary() {
    let plan = plan_remote_executable_request(&fixture_request()).expect("action request plans");
    assert!(matches!(plan.source, RemoteExecutablePlanSource::Action { .. }));
    assert_eq!(plan.command_args, vec!["builtin:fixture".to_string(), "--emit".to_string()]);
    assert_eq!(plan.system, DEFAULT_REMOTE_ACTION_SYSTEM);
    assert_eq!(plan.expected_outputs, fixture_expected_outputs());
    assert_eq!(plan.plan_digest_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
}

#[test]
fn action_payload_rejects_untyped_json_before_queue_admission() {
    let mut request = fixture_request();
    request.payload = RemoteConcreteBuildPayload::Action {
        action_id: "action-1".to_string(),
        spec_json: "{\"builder\":\"builtin:fixture\"}".to_string(),
    };
    let err = plan_remote_executable_request(&request).expect_err("raw action JSON is not typed enough");
    assert!(err.contains("remote-action-spec-json-invalid"));
}

#[test]
fn derivation_payload_plans_executor_command_and_declared_output() {
    let request = fixture_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("derivation request plans");
    assert!(matches!(plan.source, RemoteExecutablePlanSource::Derivation { .. }));
    assert_eq!(plan.command_args, vec!["/bin/sh".to_string(), "-c".to_string(), "echo hi".to_string()]);
    assert_eq!(plan.command_env.get("outputs"), Some(&"out".to_string()));
    assert_eq!(plan.expected_outputs, request.expected_outputs);
}

#[test]
fn derivation_payload_rejects_stale_declared_output_path() {
    let mut request = fixture_derivation_request();
    request.expected_outputs[0].logical_path = Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-stale".to_string());
    let err = plan_remote_executable_request(&request).expect_err("stale output path fails");
    assert_eq!(err, "remote-derivation-output-path-mismatch");
}

#[test]
fn ca_derivation_payload_plans_without_predeclared_output_path() {
    let request = fixture_ca_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("CA derivation request plans");

    assert!(matches!(plan.source, RemoteExecutablePlanSource::Derivation { .. }));
    assert_eq!(plan.expected_outputs[0].name, "out");
    assert!(plan.expected_outputs[0].logical_path.is_none());
    assert!(plan.command_env.get("out").is_some_and(|path| path.starts_with("/mantle/store/")));
}

#[test]
fn ca_derivation_payload_rejects_predeclared_final_output_path() {
    let mut request = fixture_ca_derivation_request();
    request.expected_outputs[0].logical_path =
        Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ca-stale".to_string());
    let err = plan_remote_executable_request(&request).expect_err("CA final output path is unknown pre-build");

    assert_eq!(err, "remote-derivation-output-path-unexpected");
}

#[test]
fn local_derivation_registry_accepts_declared_derivation_payload() {
    let request = fixture_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("derivation request plans");
    let (drv_path, registry) = local_derivation_registry(&request, &plan).expect("registry builds from payload");
    let drv_abs = drv_path.to_absolute_path_with_prefix(&request.store_prefix);

    assert_eq!(drv_abs, fixture_derivation_drv_path(&request));
    assert!(registry.get_by_drv_path(&drv_abs).is_some());
}

#[test]
fn local_derivation_registry_rejects_action_payload() {
    let request = fixture_request();
    let plan = plan_remote_executable_request(&request).expect("action request plans");
    let err = match local_derivation_registry(&request, &plan) {
        Ok(_) => panic!("actions are not local derivation builds"),
        Err(err) => err,
    };

    assert_eq!(err, "remote-local-executor-action-unsupported");
}

#[test]
fn local_executor_accepts_declared_input_refs_after_upload_boundary() {
    let mut request = fixture_derivation_request();
    request.input_refs = vec!["/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-input.drv".to_string()];

    validate_local_executor_input_refs(&request, &request.input_refs).expect("declared uploaded refs are accepted");
}

#[test]
fn local_executor_rejects_input_refs_missing_from_upload_manifest() {
    let mut request = fixture_derivation_request();
    request.input_refs = vec!["/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-input.drv".to_string()];
    let err = validate_local_executor_input_refs(&request, &[]).expect_err("missing uploaded ref is rejected");

    assert_eq!(err, "remote-local-executor-input-refs-mismatch");
}

#[test]
fn build_outcome_maps_pathinfo_to_remote_execution_output() {
    let request = fixture_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("derivation request plans");
    let expected = plan.expected_outputs[0].clone();
    let mut outputs = BTreeMap::new();
    let expected_path = expected.logical_path.as_deref().expect("fixture expected output path is known");
    outputs.insert(expected.name.clone(), pathinfo_for_logical_path(expected_path));
    let outcome = fixture_build_outcome(&request, outputs);
    let remote = remote_execution_outcome_from_build_outcome(&request, &plan, &outcome)
        .expect("build outcome maps to remote outcome");

    assert_eq!(remote.request_id, request.request_id);
    assert_eq!(remote.plan_digest_blake3, plan.plan_digest_blake3);
    assert_eq!(remote.outputs.len(), 1);
    assert_eq!(remote.outputs[0].path_info, Some(pathinfo_for_logical_path(expected_path)));
    assert_eq!(remote.outputs[0].artifact_attestation_digest_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
}

#[test]
fn ca_build_outcome_binds_final_path_after_execution() {
    let request = fixture_ca_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("CA derivation request plans");
    let expected = plan.expected_outputs[0].clone();
    let final_path_info = importable_pathinfo();
    let final_logical_path = final_path_info.store_path.to_absolute_path_with_prefix(&request.store_prefix);
    let mut outputs = BTreeMap::new();
    outputs.insert(expected.name.clone(), final_path_info.clone());
    let outcome = fixture_build_outcome(&request, outputs);
    let remote = remote_execution_outcome_from_build_outcome(&request, &plan, &outcome)
        .expect("CA build outcome maps to final path");

    assert!(expected.logical_path.is_none());
    assert_eq!(remote.outputs.len(), 1);
    assert_eq!(remote.outputs[0].logical_path, final_logical_path);
    assert_eq!(remote.outputs[0].path_info, Some(final_path_info));
}

#[test]
fn build_outcome_rejects_unexpected_output_path() {
    let request = fixture_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("derivation request plans");
    let mut outputs = BTreeMap::new();
    outputs.insert("out".to_string(), importable_pathinfo());
    let outcome = fixture_build_outcome(&request, outputs);
    let err = remote_execution_outcome_from_build_outcome(&request, &plan, &outcome)
        .expect_err("wrong path does not satisfy derivation expectation");

    assert_eq!(err, "remote-local-executor-output-path-mismatch");
}

#[test]
fn secret_owners_and_internal_auth_frame_buffers_zeroize() {
    let mut auth = fixture_auth_request();
    let mut credential = RemoteTicketCredential {
        ticket_id: auth.ticket_id.clone(),
        secret: auth.secret.clone(),
    };
    let frame = RemoteFrame::AuthTicket { auth: auth.clone() };
    let mut encoded = encode_remote_frame_zeroizing(&frame).unwrap();
    let encoded_text = String::from_utf8_lossy(&encoded);

    assert!(encoded_text.contains(fixture_ticket_token()));
    assert!(!format!("{auth:?}").contains(fixture_ticket_token()));
    assert!(!format!("{credential:?}").contains(fixture_ticket_token()));
    auth.zeroize_secret();
    credential.zeroize_secret();
    encoded.zeroize();
    assert!(auth.secret.is_empty());
    assert!(credential.secret.is_empty());
    assert!(encoded.is_empty());
}

#[cfg(unix)]
#[test]
fn ticket_credential_fd_reader_accepts_once_and_rejects_invalid_oversized_and_terminal_inputs() {
    use std::io::Seek as _;
    use std::io::SeekFrom;

    let mut valid = tempfile::tempfile().unwrap();
    writeln!(valid, "ticket-1:{}", fixture_ticket_token()).unwrap();
    valid.seek(SeekFrom::Start(0)).unwrap();
    let credential = read_remote_ticket_credential_from_owned_fd(valid.into_raw_fd()).unwrap();
    assert_eq!(credential.ticket_id, "ticket-1");
    assert_eq!(credential.secret, fixture_ticket_token());

    let mut invalid = tempfile::tempfile().unwrap();
    invalid.write_all(b"not-a-ticket").unwrap();
    invalid.seek(SeekFrom::Start(0)).unwrap();
    assert!(read_remote_ticket_credential_from_owned_fd(invalid.into_raw_fd()).is_err());

    let mut oversized = tempfile::tempfile().unwrap();
    let oversized_bytes = usize::try_from(REMOTE_TICKET_CREDENTIAL_BYTES_MAX.checked_add(1).unwrap()).unwrap();
    oversized.write_all(&vec![b'x'; oversized_bytes]).unwrap();
    oversized.seek(SeekFrom::Start(0)).unwrap();
    assert_eq!(
        read_remote_ticket_credential_from_owned_fd(oversized.into_raw_fd()).unwrap_err(),
        "remote-ticket-input-size-limit-exceeded"
    );

    let terminal_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(terminal_fd > libc::STDERR_FILENO);
    assert_eq!(unsafe { libc::grantpt(terminal_fd) }, 0);
    assert_eq!(unsafe { libc::unlockpt(terminal_fd) }, 0);
    assert_eq!(unsafe { libc::isatty(terminal_fd) }, 1);
    assert_eq!(
        read_remote_ticket_credential_from_owned_fd(terminal_fd).unwrap_err(),
        "remote-ticket-input-terminal-forbidden"
    );

    let mut pipe_fds = [-1_i32; 2];
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    let timeout_error = read_remote_ticket_credential_from_owned_fd_with_timeout(
        pipe_fds[0],
        std::time::Duration::from_millis(TEST_TICKET_FD_TIMEOUT_MS),
    )
    .unwrap_err();
    assert_eq!(unsafe { libc::close(pipe_fds[1]) }, 0);
    assert_eq!(timeout_error, "remote-ticket-input-read-timeout");
}

#[test]
fn remote_ticket_credential_parses_bearer_token() {
    let credential =
        parse_remote_ticket_credential(&format!("ticket-1:{}", fixture_ticket_token())).expect("ticket parses");

    assert_eq!(credential.ticket_id, "ticket-1");
    assert_eq!(credential.secret, fixture_ticket_token());
}

#[test]
fn remote_ticket_credential_rejects_missing_secret() {
    let err = parse_remote_ticket_credential("ticket-1:").expect_err("empty secret rejected");

    assert_eq!(err, "remote-ticket-secret-empty");
}

#[test]
fn remote_stdio_client_dispatch_plans_derivation_payload_frames() {
    let input = fixture_remote_client_derivation_input();
    let options = fixture_remote_client_options();
    let plan = plan_remote_stdio_client_dispatch(input, &options).expect("client dispatch plans");

    assert_eq!(plan.label, "root");
    assert_eq!(plan.command.binding, RemoteTransportBinding::Stdio);
    assert_eq!(plan.command.program, PathBuf::from("/bin/mantle-remote"));
    assert_eq!(plan.command.args, vec!["serve".to_string()]);
    assert_eq!(plan.command.timeout_secs, DEFAULT_TICKET_BUILD_TIME_SECS);
    assert_eq!(plan.command.input_frames.len(), REMOTE_CLIENT_DISPATCH_FRAME_COUNT);
    assert_eq!(plan.client.hello.endpoint_id, "builder-1");
    assert_eq!(plan.client.trusted_output_keys, vec!["builder-key".to_string()]);
    assert!(matches!(plan.client.request.payload, RemoteConcreteBuildPayload::Derivation { .. }));
    assert!(plan.client.request.input_refs.is_empty());
    assert_eq!(plan.client.input_manifest.request_id, plan.client.request.request_id);
}

#[test]
fn remote_stdio_client_dispatch_frames_non_empty_input_refs_for_upload() {
    let input = fixture_remote_client_derivation_input_with_dep();
    let options = fixture_remote_client_options();
    let plan = plan_remote_stdio_client_dispatch(input, &options).expect("client dispatch plans input refs");
    let expected_upload_bytes =
        remote_input_ref_upload_bytes(&plan.client.request.input_refs).expect("fixture input upload bytes fit");

    assert!(!plan.client.request.input_refs.is_empty());
    assert_eq!(plan.client.request.upload_bytes, expected_upload_bytes);
    assert_eq!(plan.client.uploaded_input_refs, plan.client.request.input_refs);
    assert_eq!(plan.client.input_manifest.input_refs, plan.client.request.input_refs);
    assert!(matches!(
        plan.command.input_frames.last(),
        Some(RemoteFrame::InputUpload { upload })
            if upload.refs == plan.client.request.input_refs && upload.byte_count == expected_upload_bytes
    ));
}

#[test]
fn remote_stdio_client_dispatch_rejects_missing_trusted_keys() {
    let input = fixture_remote_client_derivation_input();
    let mut options = fixture_remote_client_options();
    options.trusted_output_keys.clear();
    let err = plan_remote_stdio_client_dispatch(input, &options).expect_err("trusted keys required");

    assert_eq!(err, "remote-client-trusted-output-keys-empty");
}

#[test]
fn ssh_stdio_command_planner_uses_explicit_argv() {
    let builder = plan_ssh_stdio_builder_command(RemoteSshStdioPlanRequest {
        endpoint_id: "builder-ssh".to_string(),
        ssh_program: PathBuf::from("ssh"),
        destination: "builder.example".to_string(),
        remote_program: "/opt/mantle/bin/mantle".to_string(),
        remote_args: vec![
            "remote".to_string(),
            "serve".to_string(),
            "--binding".to_string(),
            "stdio-once".to_string(),
        ],
    })
    .expect("ssh stdio command plans");

    assert_eq!(builder.endpoint_id, "builder-ssh");
    assert_eq!(builder.program, PathBuf::from("ssh"));
    assert_eq!(builder.args[0], "builder.example");
    assert_eq!(builder.args[1], "/opt/mantle/bin/mantle");
    assert!(builder.args.iter().any(|arg| arg == "stdio-once"));
}

#[test]
fn ssh_stdio_client_dispatch_reuses_stdio_frame_state_machine() {
    let input = fixture_remote_client_derivation_input();
    let mut options = fixture_remote_client_options();
    options.builder = plan_ssh_stdio_builder_command(RemoteSshStdioPlanRequest {
        endpoint_id: "builder-ssh".to_string(),
        ssh_program: PathBuf::from("ssh"),
        destination: "builder.example".to_string(),
        remote_program: "/opt/mantle/bin/mantle".to_string(),
        remote_args: vec!["remote".to_string(), "serve".to_string()],
    })
    .expect("ssh stdio command plans");
    let plan = plan_remote_ssh_stdio_client_dispatch(input, &options).expect("ssh stdio dispatch plans");

    assert_eq!(plan.command.binding, RemoteTransportBinding::SshStdio);
    assert_eq!(plan.command.program, PathBuf::from("ssh"));
    assert_eq!(plan.command.input_frames.len(), REMOTE_CLIENT_DISPATCH_FRAME_COUNT);
    assert!(matches!(plan.command.input_frames.first(), Some(RemoteFrame::Hello { .. })));
    assert!(matches!(plan.command.input_frames.last(), Some(RemoteFrame::InputUpload { .. })));
}

#[test]
fn stdio_child_timeout_is_phase_classified() {
    const TIMEOUT_TEST_SECS: u64 = 1;
    const SLEEP_TEST_SECS: u64 = 2;
    let command = RemoteStdioCommand {
        binding: RemoteTransportBinding::Stdio,
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".to_string(), format!("sleep {SLEEP_TEST_SECS}")],
        input_frames: Vec::new(),
        timeout_secs: TIMEOUT_TEST_SECS,
        production_transfer: None,
    };
    let job_id = RemoteJobId::new("child-timeout-job".to_string()).unwrap();
    let attempt_id = RemoteAttemptId::new("child-timeout-attempt".to_string()).unwrap();
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        "timeout-ssh",
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &job_id,
            attempt_id: &attempt_id,
            fence_generation: RemoteFenceGeneration::INITIAL,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .unwrap();
    let err = run_stdio_remote_child(&command, "timeout-ssh", &mut session).expect_err("sleeping child times out");
    let rendered = err.to_string();

    assert!(rendered.contains("timed out"));
    assert!(rendered.contains("TransportSetup"));
}

#[test]
fn production_child_teardown_preserves_nonzero_exit_for_rejection() {
    let mut child = Command::new("/bin/sh").args(["-c", "exit 23"]).spawn().expect("spawn real failing child");
    let status = wait_for_remote_child_teardown(&mut child).expect("observe real child exit");
    assert_eq!(status.code(), Some(23));
    assert!(!status.success());
}

#[test]
fn real_ssh_stdio_connection_refusal_never_becomes_remote_output_success() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve isolated localhost SSH port");
    let refused_port = listener.local_addr().expect("local listener address").port();
    drop(listener);
    let command = RemoteStdioCommand {
        binding: RemoteTransportBinding::SshStdio,
        program: PathBuf::from("ssh"),
        args: vec![
            "-F".to_string(),
            "/dev/null".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ConnectTimeout=1".to_string(),
            "-p".to_string(),
            refused_port.to_string(),
            "127.0.0.1".to_string(),
            "/bin/true".to_string(),
        ],
        input_frames: Vec::new(),
        timeout_secs: 3,
        production_transfer: None,
    };
    let job_id = RemoteJobId::new("refused-ssh-job".to_string()).unwrap();
    let attempt_id = RemoteAttemptId::new("refused-ssh-attempt".to_string()).unwrap();
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        "refused-ssh",
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &job_id,
            attempt_id: &attempt_id,
            fence_generation: RemoteFenceGeneration::INITIAL,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .unwrap();
    let error = run_stdio_remote_child(&command, "refused-ssh", &mut session)
        .expect_err("a refused real SSH process cannot admit outputs");
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("TransportSetup"), "unexpected SSH phase: {diagnostic}");
    assert!(diagnostic.contains("Connection refused"), "unexpected SSH refusal: {diagnostic}");
}

#[test]
fn ticket_delivery_target_requires_one_explicit_operator_action() {
    assert_eq!(
        ticket_delivery_target(Some(TEST_TICKET_DELIVERY_FD), false).unwrap(),
        TicketDeliveryTarget::CallerOwnedFileDescriptor(TEST_TICKET_DELIVERY_FD)
    );
    assert_eq!(ticket_delivery_target(None, true).unwrap(), TicketDeliveryTarget::InteractiveOperatorTerminal);
    assert!(ticket_delivery_target(None, false).is_err());
    assert!(ticket_delivery_target(Some(TEST_TICKET_DELIVERY_FD), true).is_err());
}

#[test]
fn status_view_omits_ticket_secret_and_verifier() {
    let ticket = fixture_ticket();
    let view = redacted_ticket_view(&ticket);
    let rendered = serde_json::to_string(&view).unwrap();

    assert_eq!(view.verifier_key_id, "ticket-key-1");
    assert!(!rendered.contains("secret"));
    assert!(!rendered.contains("verifier\""));
    assert!(!rendered.contains(fixture_ticket_token()));
}

#[test]
fn missing_inputs_are_derived_from_declared_refs() {
    let missing =
        derive_missing_inputs(&["a".to_string(), "b".to_string(), "c".to_string()], &["b".to_string()]).unwrap();
    assert_eq!(missing, vec!["a".to_string(), "c".to_string()]);
}

#[test]
fn output_trust_requires_trusted_key_and_prefix() {
    let trusted = vec!["builder-key".to_string()];
    assert!(matches!(decide_output_trust("builder-key", &trusted, true), OutputTrustDecision::Accept { .. }));
    assert!(matches!(
        decide_output_trust("other", &trusted, true),
        OutputTrustDecision::Reject(reason) if reason == "untrusted-output-key"
    ));
    assert!(matches!(
        decide_output_trust("builder-key", &trusted, false),
        OutputTrustDecision::Reject(reason) if reason == "store-prefix-mismatch"
    ));
}

#[test]
fn output_trust_uses_key_material_digest_when_available() {
    let trusted = vec!["builder-key:public-material-a".to_string()];
    let decision = decide_output_trust("builder-key:public-material-a", &trusted, true);

    let OutputTrustDecision::Accept { trust_basis, .. } = decision else {
        panic!("matching key material should admit output");
    };
    assert_eq!(trust_basis.key_id, "builder-key:public-material-a");
    assert_eq!(trust_basis.key_material_digest_blake3.as_deref().map(str::len), Some(BLAKE3_HEX_LENGTH_CHARS));
}

#[test]
fn output_trust_rejects_same_name_different_key_material() {
    let trusted = vec!["builder-key:public-material-a".to_string()];
    assert!(matches!(
        decide_output_trust("builder-key:public-material-b", &trusted, true),
        OutputTrustDecision::Reject(reason) if reason == "same-name-different-output-key"
    ));
    assert!(matches!(
        decide_output_trust("builder-key", &trusted, true),
        OutputTrustDecision::Reject(reason) if reason == "output-key-material-missing"
    ));
}

#[test]
fn length_prefixed_frame_roundtrip_and_stdio_pollution_rejected() {
    let frame = RemoteFrame::Hello { hello: fixture_hello() };
    let encoded = encode_remote_frame(&frame).expect("frame encodes");
    let decoded = decode_remote_frame(&encoded).expect("frame decodes");
    assert_eq!(decoded, frame);

    let polluted_stdout = b"human log on stdout\n";
    let err = decode_remote_frame(polluted_stdout).expect_err("unframed stdout is rejected");
    assert!(err.contains("remote-frame"));
}

#[test]
fn oversized_frame_length_is_rejected_before_payload_read() {
    let oversized_len = u32::try_from(MAX_REMOTE_FRAME_BYTES.saturating_add(1)).expect("test max fits u32");
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&oversized_len.to_be_bytes());
    let err = decode_remote_frame(&encoded).expect_err("oversized frame is rejected");
    assert!(err.contains("remote-frame-payload-exceeds"));
}

#[test]
fn remote_frame_read_write_helpers_roundtrip_one_frame() {
    let frame = RemoteFrame::Hello { hello: fixture_hello() };
    let mut encoded = Vec::new();
    write_remote_frame(&mut encoded, &frame).expect("frame writes");
    let decoded = read_remote_frame(std::io::Cursor::new(encoded)).expect("frame reads");
    assert_eq!(decoded, frame);
}

#[test]
fn stdio_child_output_decodes_frame_stream_and_keeps_stderr_diagnostic() {
    let hello = RemoteFrame::Hello { hello: fixture_hello() };
    let done = RemoteFrame::Done {
        request_id: "r1".to_string(),
    };
    let mut stdout = encode_remote_frame(&hello).expect("hello encodes");
    let done_encoded = encode_remote_frame(&done).expect("done encodes");
    stdout.extend_from_slice(&done_encoded);
    let output = RemoteStdioChildOutput {
        stdout: stdout.to_vec(),
        stderr: b"diagnostic on stderr\n".to_vec(),
        status_success: true,
    };
    let transcript = validate_stdio_child_output(&output).expect("stdio output validates");
    assert_eq!(transcript.binding, RemoteTransportBinding::Stdio);
    assert_eq!(transcript.frames, vec![hello, done]);
    assert!(transcript.stderr_summary.contains("diagnostic on stderr"));
}

#[test]
fn stdio_child_human_stdout_is_terminal_protocol_corruption() {
    let output = RemoteStdioChildOutput {
        stdout: b"human log on stdout\n".to_vec(),
        stderr: b"human log belongs here\n".to_vec(),
        status_success: true,
    };
    let failure = validate_stdio_child_output(&output).expect_err("human stdout corrupts protocol");
    assert_eq!(failure.phase, RemoteFailurePhase::RequestValidation);
    assert_eq!(failure.retry_class, RemoteRetryClass::Terminal);
    assert!(failure.reason.contains("remote-frame"));
}

#[test]
fn stdio_child_exit_failure_is_terminal_transport_setup() {
    let output = RemoteStdioChildOutput {
        stdout: Vec::new(),
        stderr: b"failed before handshake\n".to_vec(),
        status_success: false,
    };
    let failure = validate_stdio_child_output(&output).expect_err("failed child is rejected");
    assert_eq!(failure.phase, RemoteFailurePhase::TransportSetup);
    assert_eq!(failure.retry_class, RemoteRetryClass::Terminal);
    assert_eq!(failure.reason, "stdio-child-exit-failed");
}

#[test]
fn stdio_stderr_summary_is_bounded() {
    let oversized = vec![b'x'; MAX_REMOTE_STDIO_STDERR_BYTES.saturating_add(1)];
    let summary = bounded_stderr_summary(&oversized);
    assert!(summary.ends_with(STDERR_TRUNCATION_MARKER));
    assert!(summary.len() > MAX_REMOTE_STDIO_STDERR_BYTES);
}

#[test]
fn remote_operation_fixture_rejects_tampered_terminal_output() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let plan = operation::plan(operation::RemoteOperation::ServeFixture).unwrap();
    let mut response = plan_remote_builder_frames(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
    )
    .unwrap();
    operation::classify_fixture_response(&plan, &client.request, &builder.signing_key_id, &response).unwrap();
    response.outputs[0].logical_path.push_str("-forged");
    let error =
        operation::classify_fixture_response(&plan, &client.request, &builder.signing_key_id, &response).unwrap_err();
    assert!(error.to_string().contains("remote-output-metadata-report-mismatch"));
}

#[test]
fn remote_operation_ticket_readback_rejects_lost_revocation() {
    let directory = tempfile::tempdir().unwrap();
    let _guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(directory.path()).unwrap();
    let ticket = RemoteTicket::fixture(
        TRANSACTION_TICKET_ID,
        "readback",
        fixture_ticket_token(),
        &fixture_ticket_verifier_key(),
        1,
        10,
        1,
        10,
        10,
        Some("client-a".to_string()),
    );
    let id = ticket.id.clone();
    let mut state = RemoteTicketState::default();
    state.tickets.insert(id.clone(), ticket);
    save_ticket_state(directory.path(), &state).unwrap();
    let stale = load_ticket_state(directory.path()).unwrap();
    revoke_ticket(&mut state, &id).unwrap();
    let plan = operation::plan(operation::RemoteOperation::TicketRevoke).unwrap();
    assert!(operation::classify_ticket_state(&plan, &state, &stale).is_err());
    save_ticket_state(directory.path(), &state).unwrap();
    operation::classify_ticket_state(&plan, &state, &load_ticket_state(directory.path()).unwrap()).unwrap();
    assert!(load_ticket_state(directory.path()).unwrap().tickets[&id].revoked);
}

#[test]
fn stdio_server_once_exchanges_framed_request_and_response() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let input = encode_frame_stream(&remote_client_request_frames(&client));
    let mut stdout = Vec::new();
    let response = serve_stdio_remote_once(
        std::io::Cursor::new(input),
        &mut stdout,
        &builder,
        &mut ticket,
        client.transfer_capabilities,
    )
    .expect("stdio server exchange succeeds");
    let server_frames = decode_remote_frame_stream(&stdout).expect("server stdout decodes");

    assert_eq!(server_frames, response.response_frames);
    assert!(matches!(server_frames.first(), Some(RemoteFrame::AuthOk { .. })));
    assert!(matches!(server_frames.last(), Some(RemoteFrame::Done { .. })));
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("response is import-admissible");

    assert_eq!(response.missing_input_refs, vec!["input-a".to_string()]);
    assert_eq!(response.ticket_uses_remaining, 0);
    assert_eq!(ticket.uses_remaining, 0);
    assert_eq!(admission.output_digest_blake3, response.output_digest_blake3);
    assert_eq!(admission.builder_signing_key_id, "builder-key");
    assert_eq!(admission.transfer, response.transfer);
    assert_eq!(admission.outputs, response.outputs);
    assert_eq!(response.outputs.len(), fixture_expected_outputs().len());
    assert_eq!(response.outputs[0].path_info_signing_key_id, "builder-key");
    assert_eq!(
        Some(response.outputs[0].logical_path.as_str()),
        fixture_expected_outputs()[0].logical_path.as_deref()
    );
    assert_eq!(response.outputs[0].artifact_attestation_digest_blake3.len(), BLAKE3_HEX_LENGTH_CHARS);
}

#[test]
fn stdio_server_uses_executor_outcome_for_build_finished_metadata() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = FixedRemoteExecutor {
        output_size_bytes: CUSTOM_REMOTE_OUTPUT_BYTES,
        logical_path_override: None,
    };
    let response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("custom executor response plans");
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("custom executor output admits");

    assert_eq!(ticket.uses_remaining, 0);
    assert_eq!(
        response.execution_plan_digest_blake3,
        plan_remote_executable_request(&client.request).unwrap().plan_digest_blake3
    );
    assert_eq!(response.outputs[0].size_bytes, CUSTOM_REMOTE_OUTPUT_BYTES);
    assert_eq!(response.outputs[0].path_info_signing_key_id, "builder-key");
    assert_eq!(admission.output_digest_blake3, response.output_digest_blake3);
}

#[test]
fn executor_output_identity_mismatch_fails_after_queue_admission() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = FixedRemoteExecutor {
        output_size_bytes: CUSTOM_REMOTE_OUTPUT_BYTES,
        logical_path_override: Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-stale".to_string()),
    };
    let err = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect_err("executor output identity mismatch fails");

    assert_eq!(err, "remote-execution-output-identity-mismatch");
    assert_eq!(ticket.uses_remaining, 0);
}

#[test]
fn stdio_child_exchange_output_validates_import_admission() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let output = RemoteStdioChildOutput {
        stdout: encode_frame_stream(&response.response_frames).to_vec(),
        stderr: b"diagnostic\n".to_vec(),
        status_success: true,
    };
    let report = validate_stdio_child_exchange_output(&client.request, &client.trusted_output_keys, &output)
        .expect("stdio child exchange imports");

    assert_eq!(report.binding, RemoteTransportBinding::Stdio);
    assert_eq!(report.frames, response.response_frames);
    assert_eq!(report.stderr_summary, "diagnostic\n");
    assert_eq!(report.admission.output_digest_blake3, response.output_digest_blake3);
}

#[test]
fn stdio_child_exchange_output_classifies_untrusted_builder_key_as_output_import() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let output = RemoteStdioChildOutput {
        stdout: encode_frame_stream(&response.response_frames).to_vec(),
        stderr: Vec::new(),
        status_success: true,
    };
    let err = validate_stdio_child_exchange_output(&client.request, &["other-key".to_string()], &output)
        .expect_err("untrusted remote output must not import");

    assert_eq!(err.phase, RemoteFailurePhase::OutputImport);
    assert_eq!(err.retry_class, RemoteRetryClass::Terminal);
    assert_eq!(err.reason, "untrusted-output-key");
}

#[test]
fn remote_output_admission_rejects_untrusted_builder_key() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let err = validate_remote_builder_response_output_import(&client.request, &["other-key".to_string()], &response)
        .expect_err("untrusted remote output must not import");

    assert_eq!(err, "untrusted-output-key");
}

#[test]
fn remote_output_admission_rejects_transfer_key_mismatch() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut response = fixture_builder_response(&client);
    rewrite_response_transfer_key(&mut response, "other-key");
    let err = validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
        .expect_err("mismatched transfer key must not import");

    assert_eq!(err, "remote-transfer-builder-key-mismatch");
}

#[test]
fn remote_output_admission_rejects_malformed_digest() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut response = fixture_builder_response(&client);
    rewrite_response_digest(&mut response, "not-a-blake3-digest");
    let err = validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
        .expect_err("malformed output digest must not import");

    assert_eq!(err, "remote-output-digest-invalid");
}

#[tokio::test]
async fn stdio_executor_pathinfo_frames_import_durably() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = remote_import_store(temp.path()).await;
    let builder = fixture_loopback_builder();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let mut state = RemoteTicketState::default();
    state.tickets.insert("ticket-1".to_string(), fixture_ticket());
    let input = encode_frame_stream(&remote_client_request_frames(&client));

    let response = plan_stdio_remote_once_from_state_with_executor(
        std::io::Cursor::new(input),
        &builder,
        &mut state,
        client.transfer_capabilities,
        &executor,
    )
    .expect("executor pathinfo crosses stdio frame boundary");
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("framed pathinfo output admits");
    let report = import_admitted_remote_outputs(
        &mut store,
        &client.request,
        &admission,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .expect("framed pathinfo output imports");

    assert!(response.outputs[0].path_info.is_some());
    assert!(admission.outputs[0].path_info.is_some());
    assert_eq!(response.transfer_artifacts.len(), 1);
    assert_eq!(response.transfer_artifacts[0].artifact_kind, RemoteOutputTransferArtifactKind::PathInfoJson);
    assert_eq!(response.transfer_artifacts[0].output_name, "out");
    assert_eq!(report.outputs.len(), 1);
    assert_eq!(report.outputs[0].path_info_signing_key_id, "builder-key");
    assert!(store.take_output_substitution_report(&importable_store_path()).is_some());
}

#[tokio::test]
async fn source_input_upload_artifact_materializes_remote_input_bytes() {
    let client_temp = tempfile::tempdir().unwrap();
    let remote_temp = tempfile::tempdir().unwrap();
    let client_store = remote_import_store(client_temp.path()).await;
    let remote_store = remote_import_store(remote_temp.path()).await;
    let source_store_path = importable_store_path();
    let source_ref = source_store_path.to_absolute_path_with_prefix("/mantle/store");
    let client_source_path = source_store_path.to_absolute_path_with_prefix(client_store.output_dir_str());
    std::fs::create_dir_all(std::path::Path::new(&client_source_path).parent().unwrap()).unwrap();
    std::fs::write(&client_source_path, b"remote-source-bytes").unwrap();
    let mut client = fixture_loopback_client(vec![source_ref.clone()], vec!["builder-key".to_string()]);
    client.request.input_refs = vec![source_ref.clone()];
    client.request.source_input_refs = vec![source_ref.clone()];
    client.input_manifest.input_refs = vec![source_ref.clone()];
    client.input_manifest.closure_refs = vec![source_ref.clone()];
    let mut command = RemoteStdioCommand {
        binding: RemoteTransportBinding::Stdio,
        program: PathBuf::from("unused"),
        args: Vec::new(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: DEFAULT_REMOTE_STDIO_TIMEOUT_SECS,
        production_transfer: None,
    };

    populate_remote_input_upload_artifacts_from_store(&client_store, &mut command, &client.request)
        .await
        .expect("source input artifact is attached");
    let upload = command
        .input_frames
        .iter()
        .find_map(|frame| match frame {
            RemoteFrame::InputUpload { upload } => Some(upload.clone()),
            _ => None,
        })
        .expect("input upload frame present");
    materialize_remote_input_upload(&remote_store, &client.request, &upload)
        .await
        .expect("source input artifact materializes");
    let remote_source_path = source_store_path.to_absolute_path_with_prefix(remote_store.output_dir_str());

    assert_eq!(upload.artifacts.len(), 1);
    assert_eq!(upload.artifacts[0].artifact_kind, RemoteInputUploadArtifactKind::Nar);
    assert_eq!(upload.artifacts[0].input_ref, source_ref);
    assert_eq!(std::fs::read(remote_source_path).unwrap(), b"remote-source-bytes");
}

#[tokio::test]
async fn source_input_upload_reuses_imported_source_state_when_store_path_is_absent() {
    let client_temp = tempfile::tempdir().unwrap();
    let remote_temp = tempfile::tempdir().unwrap();
    let state_temp = tempfile::tempdir().unwrap();
    let payload_temp = tempfile::tempdir().unwrap();
    let client_store = remote_import_store(client_temp.path()).await;
    let remote_store = remote_import_store(remote_temp.path()).await;
    let source_store_path = importable_store_path();
    let source_ref = source_store_path.to_absolute_path_with_prefix("/mantle/store");
    let payload_root = payload_temp.path().join("payload");
    std::fs::create_dir_all(payload_root.join("bin")).unwrap();
    std::fs::write(payload_root.join("bin/tool"), b"source-state-tool").unwrap();
    let record = source_state_toolchain_record(&source_ref);
    let materialized_record = crate::source_bundle::materialize_source_record_from_path(&record, &payload_root, true)
        .expect("source-state record is materialized");
    write_imported_source_state_record(state_temp.path(), &materialized_record);
    let mut client = fixture_loopback_client(vec![source_ref.clone()], vec!["builder-key".to_string()]);
    client.request.input_refs = vec![source_ref.clone()];
    client.request.source_input_refs = vec![source_ref.clone()];
    client.input_manifest.input_refs = vec![source_ref.clone()];
    client.input_manifest.closure_refs = vec![source_ref.clone()];
    let mut command = RemoteStdioCommand {
        binding: RemoteTransportBinding::Stdio,
        program: PathBuf::from("unused"),
        args: Vec::new(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: DEFAULT_REMOTE_STDIO_TIMEOUT_SECS,
        production_transfer: None,
    };

    populate_remote_input_upload_artifacts_from_store_or_source_state(
        &client_store,
        &mut command,
        &client.request,
        state_temp.path(),
    )
    .await
    .expect("source-state source input artifact is attached");
    let upload = command
        .input_frames
        .iter()
        .find_map(|frame| match frame {
            RemoteFrame::InputUpload { upload } => Some(upload.clone()),
            _ => None,
        })
        .expect("input upload frame present");
    materialize_remote_input_upload(&remote_store, &client.request, &upload)
        .await
        .expect("source-state source input artifact materializes");
    let remote_source_path = source_store_path.to_absolute_path_with_prefix(remote_store.output_dir_str());

    assert_eq!(upload.artifacts.len(), 1);
    assert_eq!(upload.artifacts[0].artifact_kind, RemoteInputUploadArtifactKind::Nar);
    assert_eq!(upload.artifacts[0].input_ref, source_ref);
    assert_eq!(std::fs::read(Path::new(&remote_source_path).join("bin/tool")).unwrap(), b"source-state-tool");
}

fn source_state_toolchain_record(source_ref: &str) -> crate::source_bundle::SourceRecord {
    let mut metadata = BTreeMap::new();
    metadata.insert("source_kind".to_string(), "pre-existing-store-path".to_string());
    metadata.insert("store_path".to_string(), source_ref.to_string());
    crate::source_bundle::SourceRecord {
        kind: crate::source_bundle::SourceRecordKind::ToolchainSourceRoot,
        identity: "store-path-imported-toolchain".to_string(),
        store_prefix: Some("/mantle/store".to_string()),
        adapter: None,
        metadata,
        payload_bytes: 0,
        content_blake3: String::new(),
        files: Vec::new(),
        store_path_attestation: None,
    }
}

fn write_imported_source_state_record(state_dir: &Path, record: &crate::source_bundle::SourceRecord) {
    let records_dir = state_dir.join("source-bundles").join("records");
    std::fs::create_dir_all(&records_dir).unwrap();
    let record_path = records_dir.join(format!("{}.json", record.content_blake3));
    let record_json = serde_json::to_vec_pretty(record).unwrap();
    std::fs::write(record_path, record_json).unwrap();
}

fn source_upload_artifact(request_id: &str, input_ref: &str, payload: &[u8]) -> RemoteInputUploadArtifact {
    RemoteInputUploadArtifact {
        request_id: request_id.to_string(),
        input_ref: input_ref.to_string(),
        artifact_kind: RemoteInputUploadArtifactKind::Nar,
        digest_blake3: blake3::hash(payload).to_hex().to_string(),
        size_bytes: u64::try_from(payload.len()).unwrap(),
        payload: payload.to_vec(),
    }
}

fn ready_source_record(source_ref: &str) -> crate::source_bundle::SourceRecord {
    let mut record = source_state_toolchain_record(source_ref);
    record.payload_bytes = 1;
    record.content_blake3 = blake3::hash(b"ready-source").to_hex().to_string();
    record.files = vec![crate::source_bundle::SourceFileEntry {
        path: "bin/tool".to_string(),
        file_type: crate::source_bundle::SourceFileType::Regular,
        executable: true,
        size: 1,
        content_hex: None,
        symlink_target: None,
        chunk_index: None,
        chunk_count: None,
        blake3: crunch_store::Blake3Hex::from_bytes(blake3::hash(b"x").as_bytes()),
    }];
    record
}

#[test]
fn source_upload_privacy_summary_counts_classes_before_transfer() {
    let source_ref = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source".to_string();
    let store_ref = "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-store".to_string();
    let proof_ref = format!("{REMOTE_UPLOAD_PROOF_PREFIX}self-hosting-proof");
    let uploaded_refs = vec![store_ref, source_ref.clone(), proof_ref];
    let artifact = source_upload_artifact("request-1", &source_ref, b"source-payload");
    let summary = plan_remote_input_upload_privacy_summary(
        &uploaded_refs,
        std::slice::from_ref(&source_ref),
        std::slice::from_ref(&artifact),
        &RemoteInputUploadPrivacyPolicy::default(),
    )
    .expect("privacy summary plans");
    let expected_bytes = remote_input_upload_byte_count(&uploaded_refs, std::slice::from_ref(&artifact)).unwrap();

    assert_eq!(summary.store_objects, 1);
    assert_eq!(summary.source_objects, 1);
    assert_eq!(summary.proof_objects, 1);
    assert_eq!(summary.total_objects, u32::try_from(uploaded_refs.len()).unwrap());
    assert_eq!(summary.total_bytes, expected_bytes);
}

#[test]
fn source_upload_privacy_policy_rejects_secret_class_and_quota() {
    let secret_ref = format!("{REMOTE_UPLOAD_SECRET_DESCRIPTOR_PREFIX}signing-key");
    let secret_err = plan_remote_input_upload_privacy_summary(
        std::slice::from_ref(&secret_ref),
        &[],
        &[],
        &RemoteInputUploadPrivacyPolicy::default(),
    )
    .expect_err("secret descriptor class is disallowed by default");
    assert_eq!(secret_err, "remote-input-upload-class-disallowed");

    let source_ref = "/mantle/store/cccccccccccccccccccccccccccccccc-source".to_string();
    let artifact = source_upload_artifact("request-1", &source_ref, b"source-payload");
    let quota_policy = RemoteInputUploadPrivacyPolicy {
        allowed_classes: RemoteInputUploadPrivacyPolicy::default().allowed_classes,
        max_objects: MAX_REMOTE_INPUT_REFS,
        max_bytes: 1,
    };
    let quota_err = plan_remote_input_upload_privacy_summary(
        std::slice::from_ref(&source_ref),
        std::slice::from_ref(&source_ref),
        std::slice::from_ref(&artifact),
        &quota_policy,
    )
    .expect_err("source upload byte quota is enforced before transfer");
    assert_eq!(quota_err, "remote-input-upload-byte-quota-exceeded");
}

#[test]
fn source_upload_readiness_rejects_stale_or_unsupported_records() {
    let source_ref = "/mantle/store/dddddddddddddddddddddddddddddddd-source";
    let record = ready_source_record(source_ref);
    let readiness =
        validate_remote_source_upload_record(&record, "/mantle/store", source_ref, Some(&record.content_blake3))
            .expect("ready imported source is accepted");
    assert_eq!(readiness.ready_class, "verified-imported-source-state");
    assert_eq!(readiness.store_prefix, "/mantle/store");

    let stale = validate_remote_source_upload_record(&record, "/mantle/store", source_ref, Some("stale-digest"))
        .expect_err("stale source digest rejected");
    assert_eq!(stale, "remote-input-source-digest-stale");

    let mut unsupported = record;
    unsupported.kind = crate::source_bundle::SourceRecordKind::LocalPath;
    let unsupported_err = validate_remote_source_upload_record(&unsupported, "/mantle/store", source_ref, None)
        .expect_err("unsupported source kind rejected");
    assert_eq!(unsupported_err, "remote-input-source-kind-unsupported");
}

#[tokio::test]
async fn source_input_upload_without_store_or_source_state_fails_without_network_fetch() {
    let client_temp = tempfile::tempdir().unwrap();
    let client_store = remote_import_store(client_temp.path()).await;
    let source_ref = importable_store_path().to_absolute_path_with_prefix("/mantle/store");
    let mut client = fixture_loopback_client(vec![source_ref.clone()], vec!["builder-key".to_string()]);
    client.request.input_refs = vec![source_ref.clone()];
    client.request.source_input_refs = vec![source_ref];
    let err = plan_remote_input_upload_artifacts_from_store(&client_store, &client.request)
        .await
        .expect_err("missing source state fails closed");

    assert_eq!(err, "remote-input-source-path-missing");
}

#[tokio::test]
async fn source_input_upload_rejects_tampered_artifact_payload() {
    let client_temp = tempfile::tempdir().unwrap();
    let remote_temp = tempfile::tempdir().unwrap();
    let client_store = remote_import_store(client_temp.path()).await;
    let remote_store = remote_import_store(remote_temp.path()).await;
    let source_store_path = importable_store_path();
    let source_ref = source_store_path.to_absolute_path_with_prefix("/mantle/store");
    let client_source_path = source_store_path.to_absolute_path_with_prefix(client_store.output_dir_str());
    std::fs::create_dir_all(std::path::Path::new(&client_source_path).parent().unwrap()).unwrap();
    std::fs::write(&client_source_path, b"remote-source-bytes").unwrap();
    let mut client = fixture_loopback_client(vec![source_ref.clone()], vec!["builder-key".to_string()]);
    client.request.input_refs = vec![source_ref.clone()];
    client.request.source_input_refs = vec![source_ref.clone()];
    let mut command = RemoteStdioCommand {
        binding: RemoteTransportBinding::Stdio,
        program: PathBuf::from("unused"),
        args: Vec::new(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: DEFAULT_REMOTE_STDIO_TIMEOUT_SECS,
        production_transfer: None,
    };
    populate_remote_input_upload_artifacts_from_store(&client_store, &mut command, &client.request)
        .await
        .expect("source input artifact is attached");
    let mut upload = command
        .input_frames
        .iter()
        .find_map(|frame| match frame {
            RemoteFrame::InputUpload { upload } => Some(upload.clone()),
            _ => None,
        })
        .expect("input upload frame present");
    upload.artifacts[0].payload[0] = CORRUPTED_TRANSFER_PAYLOAD_BYTE;

    let err = materialize_remote_input_upload(&remote_store, &client.request, &upload)
        .await
        .expect_err("tampered source input artifact fails");
    assert_eq!(err, "input-upload-artifact-digest-mismatch");
}

#[tokio::test]
async fn full_nar_transfer_artifact_materializes_remote_output_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = remote_import_store(temp.path()).await;
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    client.transfer_capabilities = RemoteTransferCapabilities::full_only();
    let executor = PathInfoRemoteExecutor {
        path_info: importable_nar_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: Some(snix_store::fixtures::NAR_CONTENTS_SYMLINK.to_vec()),
    };

    let response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("pathinfo plus NAR response plans");
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("NAR-framed pathinfo output admits");
    let report = import_admitted_remote_outputs(
        &mut store,
        &client.request,
        &admission,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .expect("NAR-framed pathinfo output imports");
    let exported_path = importable_store_path().to_absolute_path_with_prefix(store.output_dir_str());
    let exported_target = std::fs::read_link(exported_path).expect("symlink output materialized");

    assert_eq!(response.transfer.mode, RemoteTransferMode::Full);
    assert!(
        response
            .transfer_artifacts
            .iter()
            .any(|artifact| artifact.artifact_kind == RemoteOutputTransferArtifactKind::Nar)
    );
    assert!(admission.outputs[0].nar_payload_digest_blake3.is_some());
    assert_eq!(report.outputs.len(), 1);
    assert_eq!(exported_target, std::path::PathBuf::from("/nix/store/somewhereelse"));
}

#[tokio::test]
async fn real_store_export_failure_after_pathinfo_persistence_never_admits_remote_output() {
    let temp = tempfile::tempdir().expect("local import state dir");
    let mut store = remote_import_store(temp.path()).await;
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    client.transfer_capabilities = RemoteTransferCapabilities::full_only();
    let executor = PathInfoRemoteExecutor {
        path_info: importable_nar_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: Some(snix_store::fixtures::NAR_CONTENTS_SYMLINK.to_vec()),
    };
    let response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("worker produces signed output");
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("signed output is admissible");
    let physical_root = temp.path().join("store");
    let relocated_root = temp.path().join("store-relocated");
    std::fs::create_dir_all(&physical_root).expect("physical output root exists");
    std::fs::rename(&physical_root, &relocated_root).expect("move real store output directory");
    std::fs::write(&physical_root, b"not a directory").expect("block physical output parent");

    let error = import_admitted_remote_outputs(
        &mut store,
        &client.request,
        &admission,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .expect_err("a real ENOTDIR export must not return a successful import receipt");
    assert!(error.contains("remote-output-persist-failed"), "unexpected store error: {error}");
    let persisted = store
        .path_info_with_layer(&importable_store_path())
        .await
        .expect("read partly durable PathInfo")
        .expect("PathInfo was persisted before physical export failed");
    assert_eq!(persisted.value.store_path, importable_store_path());
    std::fs::remove_file(&physical_root).expect("remove blocker");
    std::fs::rename(&relocated_root, &physical_root).expect("restore physical store directory");
    let destination = importable_store_path().to_absolute_path_with_prefix(store.output_dir_str());
    assert!(std::fs::symlink_metadata(destination).is_err(), "failed export never materializes an output");
}

#[test]
fn remote_output_import_rejects_tampered_transfer_artifact_payload() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let mut response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("pathinfo response plans");
    corrupt_first_transfer_artifact_payload(&mut response);

    let err = validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
        .expect_err("tampered transfer artifact payload fails import validation");

    assert_eq!(err, "remote-output-transfer-artifact-digest-mismatch");
}

#[test]
fn remote_output_transfer_rejects_duplicate_valid_pathinfo_artifact() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("pathinfo response plans");
    validate_remote_output_transfer_artifacts(
        &client.request.request_id,
        &response.outputs,
        &response.transfer_artifacts,
    )
    .expect("original transfer artifact is admitted");
    let mut duplicate = response.transfer_artifacts.clone();
    duplicate.push(duplicate[0].clone());
    assert_eq!(
        validate_remote_output_transfer_artifacts(&client.request.request_id, &response.outputs, &duplicate),
        Err("remote-output-transfer-artifact-duplicate".to_string())
    );
}

#[test]
fn remote_output_import_requires_transfer_artifact_for_framed_pathinfo() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let mut response = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect("pathinfo response plans");
    drop_first_transfer_artifact_frame(&mut response);

    let err = validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
        .expect_err("missing transfer artifact fails import validation");

    assert_eq!(err, "remote-output-transfer-artifact-missing");
}

#[test]
fn builder_rejects_executor_pathinfo_store_path_mismatch() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut path_info = importable_pathinfo();
    path_info.store_path = mismatched_store_path();
    let executor = PathInfoRemoteExecutor {
        path_info,
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };

    let err = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect_err("executor pathinfo store-path mismatch fails before build-finished frame");

    assert_eq!(err, "remote-execution-output-pathinfo-store-path-mismatch");
}

#[test]
fn builder_rejects_executor_pathinfo_without_signature() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut path_info = importable_pathinfo();
    path_info.signatures.clear();
    let executor = PathInfoRemoteExecutor {
        path_info,
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };

    let err = plan_remote_builder_frames_with_executor(
        &builder,
        &mut ticket,
        &remote_client_request_frames(&client),
        client.transfer_capabilities,
        &executor,
    )
    .expect_err("executor unsigned pathinfo fails before build-finished frame");

    assert_eq!(err, "remote-execution-output-pathinfo-unsigned");
}

#[tokio::test]
async fn durable_remote_output_import_persists_signed_pathinfo_attestation_and_report() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = remote_import_store(temp.path()).await;
    let request = fixture_request();
    let admission = importable_admission_report();
    let store_path = importable_store_path();

    let report =
        import_admitted_remote_outputs(&mut store, &request, &admission, true, Some(crunch_store::GcRootSource::Build))
            .await
            .expect("remote output imports durably");
    let stored_pathinfo = store.pathinfo_service().get(*store_path.digest()).await.unwrap().unwrap();
    let stored_attestation = store.get_artifact_attestation(&store_path).await.unwrap().unwrap();
    let substitution = store.take_output_substitution_report(&store_path).expect("substitution report");
    let exported_path = store_path.to_absolute_path_with_prefix(store.output_dir_str());

    assert_eq!(report.outputs.len(), 1);
    assert_eq!(report.outputs[0].artifact_attestation_digest_blake3, stored_attestation.digest.to_hex());
    assert_eq!(report.outputs[0].path_info_signing_key_id, "builder-key");
    assert_eq!(stored_pathinfo.store_path, store_path);
    assert_eq!(substitution.mode, crunch_store::OutputSubstitutionMode::Full);
    assert_eq!(substitution.transferred_bytes, admission.transfer.transferred_bytes);
    assert!(std::fs::symlink_metadata(exported_path).is_ok());
}

#[test]
fn durable_remote_output_import_rejects_missing_pathinfo_bundle() {
    let request = fixture_request();
    let mut admission = importable_admission_report();
    admission.outputs[0].path_info = None;
    admission.transfer_artifacts.clear();

    let err = plan_remote_output_import_actions(&request, &admission).expect_err("missing pathinfo fails");
    assert_eq!(err, "remote-output-pathinfo-missing");
}

#[test]
fn durable_remote_output_import_rejects_attestation_digest_mismatch() {
    let request = fixture_request();
    let mut admission = importable_admission_report();
    admission.outputs[0].artifact_attestation_digest_blake3 = blake3::hash(b"wrong-artifact").to_hex().to_string();
    admission.output_digest_blake3 = remote_produced_outputs_content_digest(&admission.outputs);

    let err = plan_remote_output_import_actions(&request, &admission).expect_err("wrong attestation digest fails");
    assert_eq!(err, "remote-output-artifact-attestation-digest-mismatch");
}

#[test]
fn durable_remote_output_import_rejects_pathinfo_signature_key_mismatch() {
    let request = fixture_request();
    let mut admission = importable_admission_report();
    let output_name = admission.outputs[0].name.clone();
    let path_info = admission.outputs[0].path_info.as_mut().expect("pathinfo fixture");
    path_info.signatures = vec![nix_compat::narinfo::Signature::new(
        "other-key".to_string(),
        [OTHER_SIGNATURE_FILL_BYTE; ED25519_SIGNATURE_BYTES],
    )];
    let digest =
        crunch_store::artifact_attestation_digest_for_pathinfo("/mantle/store", path_info, &output_name, None).unwrap();
    admission.outputs[0].artifact_attestation_digest_blake3 = digest.to_hex();
    admission.output_digest_blake3 = remote_produced_outputs_content_digest(&admission.outputs);
    admission.transfer_artifacts = vec![
        pathinfo_json_transfer_artifact(
            &admission.request_id,
            &admission.outputs[0],
            admission.outputs[0].path_info.as_ref().expect("pathinfo remains present"),
        )
        .expect("updated pathinfo transfer artifact"),
    ];

    let err = plan_remote_output_import_actions(&request, &admission).expect_err("wrong signature key fails");
    assert_eq!(err, "remote-output-pathinfo-signing-key-mismatch");
}

#[test]
fn stdio_server_rejects_incomplete_client_sequence_without_redeeming_ticket() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut frames = remote_client_request_frames(&client);
    frames.pop();
    let input = encode_frame_stream(&frames);
    let mut stdout = Vec::new();
    let err = serve_stdio_remote_once(
        std::io::Cursor::new(input),
        &mut stdout,
        &builder,
        &mut ticket,
        client.transfer_capabilities,
    )
    .expect_err("missing upload frame fails");

    assert_eq!(err, "missing-input-upload-frame");
    assert!(stdout.is_empty());
    assert_eq!(ticket.uses_remaining, 1);
}

#[test]
fn stdio_server_state_lookup_redeems_matching_ticket() {
    let builder = fixture_loopback_builder();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut state = RemoteTicketState::default();
    state.tickets.insert("ticket-1".to_string(), fixture_ticket());
    let input = encode_frame_stream(&remote_client_request_frames(&client));
    let response = plan_stdio_remote_once_from_state(
        std::io::Cursor::new(input),
        &builder,
        &mut state,
        client.transfer_capabilities,
    )
    .expect("state-backed stdio planning succeeds");
    let ticket = state.tickets.get("ticket-1").expect("ticket remains present");

    assert_eq!(response.ticket_uses_remaining, 0);
    assert_eq!(ticket.uses_remaining, 0);
    assert_eq!(response.missing_input_refs, vec!["input-a".to_string()]);
}

#[test]
fn stdio_server_state_lookup_rejects_unknown_ticket() {
    let builder = fixture_loopback_builder();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut state = RemoteTicketState::default();
    let input = encode_frame_stream(&remote_client_request_frames(&client));
    let err = plan_stdio_remote_once_from_state(
        std::io::Cursor::new(input),
        &builder,
        &mut state,
        client.transfer_capabilities,
    )
    .expect_err("unknown ticket fails");

    assert_eq!(err, "unknown-remote-ticket-ticket-1");
    assert!(state.tickets.is_empty());
}

#[test]
fn protocol_state_machine_rejects_out_of_order_build_request() {
    let request = fixture_request();
    let frame = RemoteFrame::BuildRequest {
        request: Box::new(request),
    };
    let err = validate_remote_transition(RemoteProtocolPhase::Open, RemoteFrameDirection::ClientToBuilder, &frame)
        .expect_err("build request before hello is invalid");
    assert!(err.contains("unexpected-remote-frame"));
}

#[test]
fn protocol_state_machine_accepts_loopback_order() {
    let sequence = [
        (RemoteFrameDirection::ClientToBuilder, RemoteFrame::Hello { hello: fixture_hello() }),
        (RemoteFrameDirection::ClientToBuilder, RemoteFrame::AuthTicket {
            auth: fixture_auth_request(),
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::AuthOk {
            auth: RemoteAuthOk {
                builder_signing_keys: vec!["builder-key".to_string()],
                accepted_capabilities: vec!["full".to_string()],
            },
        }),
        (RemoteFrameDirection::ClientToBuilder, RemoteFrame::BuildRequest {
            request: Box::new(fixture_request()),
        }),
        (RemoteFrameDirection::ClientToBuilder, RemoteFrame::InputManifest {
            manifest: fixture_manifest(),
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::MissingInputs {
            request_id: "r1".to_string(),
            refs: vec!["input-a".to_string()],
        }),
        (RemoteFrameDirection::ClientToBuilder, RemoteFrame::InputUpload {
            upload: RemoteInputUpload {
                request_id: "r1".to_string(),
                refs: vec!["input-a".to_string()],
                byte_count: 1,
                artifacts: Vec::new(),
                streamed: false,
            },
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::BuildQueued {
            request_id: "r1".to_string(),
            session_id: "session-1".to_string(),
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::BuildStarted {
            request_id: "r1".to_string(),
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::BuildFinished {
            result: RemoteBuildFinished {
                request_id: "r1".to_string(),
                output_digest_blake3: "digest".to_string(),
                builder_signing_key_id: "builder-key".to_string(),
                store_prefix: "/mantle/store".to_string(),
                outputs: Vec::new(),
                usage: None,
            },
        }),
        (RemoteFrameDirection::BuilderToClient, RemoteFrame::OutputTransferDone {
            report: full_transfer_report(REMOTE_LOOPBACK_OUTPUT_BYTES, "builder-key", None),
        }),
    ];
    let mut phase = RemoteProtocolPhase::Open;
    for (direction, frame) in sequence {
        phase = validate_remote_transition(phase, direction, &frame).expect("transition succeeds");
    }
    assert_eq!(phase, RemoteProtocolPhase::Done);
}

#[test]
fn loopback_session_uploads_missing_input_and_imports_trusted_output() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let report = run_loopback_remote_session(&builder, &mut ticket, &client).expect("loopback session succeeds");

    assert_eq!(report.binding, RemoteTransportBinding::Loopback);
    assert_eq!(report.missing_input_refs, vec!["input-a".to_string()]);
    assert_eq!(report.uploaded_input_refs, vec!["input-a".to_string()]);
    assert_eq!(report.transfer.mode, RemoteTransferMode::Delta);
    assert_eq!(report.ticket_uses_remaining, 0);
    assert_eq!(ticket.uses_remaining, 0);
    assert!(report.non_claims.iter().any(|claim| claim.contains("does not prove production P2P transport")));
}

#[test]
fn loopback_unknown_session_rejected_before_ticket_redemption() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    client.session_id = "unknown-session".to_string();
    let before = ticket.clone();
    // r[verify remote_builds.transient_handle_rejection]
    let error = run_loopback_remote_session(&builder, &mut ticket, &client)
        .expect_err("a session not established by this request cannot be used");
    assert_eq!(error, "remote-loopback-session-binding-mismatch");
    assert_eq!(ticket, before);
}

#[test]
fn untrusted_loopback_output_key_fails_before_ticket_redemption() {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["other-key".to_string()]);
    let err = run_loopback_remote_session(&builder, &mut ticket, &client).expect_err("untrusted output key fails");

    assert_eq!(err, "untrusted-output-key");
    assert_eq!(ticket.uses_remaining, 1);
}

#[test]
fn upload_set_mismatch_fails_before_queue_admission() {
    let missing = vec!["input-a".to_string()];
    let uploaded = vec!["input-b".to_string()];
    let err = validate_missing_uploads(&missing, &uploaded, 1, DEFAULT_TICKET_UPLOAD_BYTES)
        .expect_err("wrong upload set fails");
    assert_eq!(err, "uploaded-input-set-does-not-match-missing-set");
}

#[test]
fn delta_failure_falls_back_to_full_without_claiming_delta_hit() {
    let mut client = RemoteTransferCapabilities::delta_and_full();
    client.simulate_delta_failure = true;
    let report = plan_output_transfer(
        client,
        RemoteTransferCapabilities::delta_and_full(),
        REMOTE_LOOPBACK_OUTPUT_BYTES,
        "builder-key",
    )
    .expect("full fallback succeeds");

    assert_eq!(report.mode, RemoteTransferMode::Full);
    assert_eq!(report.fallback_reason.as_deref(), Some("delta-transfer-failed"));
    assert_eq!(report.reused_bytes, 0);
}

#[test]
fn failure_classification_and_session_lease_are_bounded() {
    let transport = classify_remote_failure(RemoteFailurePhase::TransportSetup, "connection-reset".to_string());
    let output = classify_remote_failure(RemoteFailurePhase::OutputImport, "untrusted-output-key".to_string());
    let lease = plan_session_lease("session-1", &["input-a".to_string()], &["output-a".to_string()])
        .expect("lease plan succeeds");

    assert_eq!(transport.retry_class, RemoteRetryClass::Retryable);
    assert_eq!(output.retry_class, RemoteRetryClass::Terminal);
    assert_eq!(lease.leased_refs, vec!["input-a".to_string(), "output-a".to_string()]);
    assert!(lease.release_when_done);
}

#[test]
fn coordinator_dispatch_registers_worker_and_dedupes_identical_requests() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    let first = admit_fixture_dispatch(&mut state, &request).expect("first request dispatches");
    let second = admit_fixture_dispatch(&mut state, &request).expect("identical request attaches");

    let RemoteCoordinatorDispatchDecision::Dispatch {
        worker_endpoint_id,
        job_id,
        normalized_build_key,
        ..
    } = first
    else {
        panic!("first coordinator request should dispatch");
    };
    assert_eq!(worker_endpoint_id, "builder-1");
    assert_eq!(state.jobs.len(), 1);
    assert_eq!(state.live_output_claims.get("claim-out"), Some(&normalized_build_key));
    assert!(
        matches!(second, RemoteCoordinatorDispatchDecision::AttachExisting { job_id: attached, .. } if attached == job_id)
    );
}

#[test]
fn coordinator_dispatch_accepts_constrained_headroom_without_overcommit() {
    let mut state = RemoteCoordinatorState::default();
    let mut inventory = fixture_resource_inventory();
    inventory.total.cpu_units = inventory.total.cpu_units.checked_mul(2).unwrap();
    let mut worker = fixture_worker_registration();
    worker.concurrency = TEST_WORKER_CONCURRENCY;
    worker.resource_inventory = Some(inventory);
    apply_worker_registration(&mut state, worker).unwrap();
    let first = fixture_quantified_coordinator_request("constrained-first", "constrained-first-out");
    let decision = admit_fixture_dispatch(&mut state, &first).unwrap();
    assert!(matches!(decision, RemoteCoordinatorDispatchDecision::Dispatch {
        resource_fit: crunch_build::ResourceFitClass::Constrained,
        ..
    }));
    assert_eq!(state.jobs.len(), 1);
    assert_eq!(state.resource_leases.len(), 1);
    let reserved = state.clone();
    let second = fixture_quantified_coordinator_request("constrained-second", "constrained-second-out");
    assert!(matches!(
        admit_fixture_dispatch(&mut state, &second).unwrap(),
        RemoteCoordinatorDispatchDecision::Reject { .. }
    ));
    assert_eq!(state, reserved, "rejected capacity must not change reservations");
}

#[test]
fn concurrent_resource_dispatches_commit_once_and_never_overcommit() {
    let temp = tempfile::tempdir().expect("temporary concurrent coordinator state");
    let mut initial = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let mut worker = fixture_worker_registration();
    worker.concurrency = TEST_WORKER_CONCURRENCY;
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut initial, worker).expect("quantified worker registers");
    let first_request = fixture_quantified_coordinator_request("resource-action-a", "resource-claim-a");
    let second_request = fixture_quantified_coordinator_request("resource-action-b", "resource-claim-b");
    let state_dir = temp.path().to_path_buf();
    let (committed_tx, committed_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let first_thread = std::thread::spawn(move || {
        let _guard = acquire_remote_coordinator_mutation_guard(&state_dir).expect("first mutation locks");
        let mut state = load_coordinator_state(&state_dir).expect("first mutation loads");
        let decision = admit_fixture_dispatch(&mut state, &first_request).expect("first resource request plans");
        committed_tx.send(decision).expect("commit signal sends");
        release_rx.recv().expect("release signal arrives");
    });
    let first = committed_rx.recv().expect("first resource request commits");
    let busy = acquire_remote_coordinator_mutation_guard(temp.path())
        .expect_err("concurrent mutation fails closed while committed state is locked");
    release_tx.send(()).expect("first mutation releases");
    first_thread.join().expect("first mutation thread joins");
    let _guard = acquire_remote_coordinator_mutation_guard(temp.path()).expect("retry mutation locks");
    let mut restarted = load_coordinator_state(temp.path()).expect("committed lease reloads");
    let second = admit_fixture_dispatch(&mut restarted, &second_request).expect("second resource request plans");
    let status = coordinator_status_snapshot("builder-1", TEST_WORKER_CONCURRENCY, &restarted, &[], &[])
        .expect("resource status renders");
    let before_shrink = restarted.clone();
    let mut shrunken = fixture_worker_registration();
    shrunken.concurrency = TEST_WORKER_CONCURRENCY;
    let mut shrunken_inventory = fixture_resource_inventory();
    shrunken_inventory.total.cpu_units = TEST_RESOURCE_CPU_UNITS.checked_sub(1).expect("fixture CPU shrinks");
    shrunken.resource_inventory = Some(shrunken_inventory);
    let shrink_error = apply_worker_registration(&mut restarted, shrunken)
        .expect_err("registration cannot shrink below current reservations");
    let mut new_generation = fixture_worker_registration();
    new_generation.concurrency = TEST_WORKER_CONCURRENCY;
    new_generation.resource_inventory = Some(fixture_resource_inventory());
    new_generation.worker_generation =
        new_generation.worker_generation.checked_add(1).expect("fixture worker generation advances");
    let generation_error = apply_worker_registration(&mut restarted, new_generation)
        .expect_err("new worker generation cannot inherit an old lease");

    assert!(matches!(first, RemoteCoordinatorDispatchDecision::Dispatch {
        resource_fit: crunch_build::ResourceFitClass::Exact,
        ..
    }));
    assert!(busy.contains("remote-coordinator-mutation-lock-busy"));
    assert!(
        matches!(second, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == RemoteResourceReasonCode::CpuUnavailable.as_str())
    );
    assert_eq!(restarted.resource_leases.len(), 1);
    assert_eq!(restarted.jobs.len(), 1);
    assert_eq!(status.resource_leases.len(), 1);
    assert!(status.queued_jobs[0].resource_requirements.is_some());
    assert_eq!(status.workers[0].resource_remaining.as_ref().expect("remaining capacity reports").cpu_units, 0);
    assert!(status.non_claims.iter().any(|claim| claim.contains("do not prove tool identity")));
    assert_eq!(shrink_error, RemoteResourceReasonCode::LeaseSnapshotOvercommitted.as_str());
    assert_eq!(generation_error, "remote-resource-job-lease-scope-mismatch");
    assert_eq!(restarted, before_shrink);
}

#[test]
fn production_session_binding_requires_assigned_job_and_worker() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &fixture_coordinator_request()).expect("job dispatches")
    else {
        panic!("fixture job must dispatch");
    };
    // r[verify remote_builds.transient_handle_introduction]
    let binding = current_production_attempt_binding(&state, &job_id, "builder-1")
        .expect("assignment introduces current production binding");
    // r[verify remote_builds.transient_handle_rejection]
    let unknown_job = RemoteJobId::new("unknown-job").unwrap();
    assert_eq!(
        current_production_attempt_binding(&state, &unknown_job, "builder-1").unwrap_err(),
        "remote-coordinator-job-unknown"
    );
    assert_eq!(
        current_production_attempt_binding(&state, &job_id, "unassigned-worker").unwrap_err(),
        RemoteAttemptReasonCode::StaleReportRejected.as_str()
    );
    assert_eq!(binding.job_id, job_id);
    assert_eq!(binding.attempt_id, state.jobs[&job_id].current_attempt.as_ref().unwrap().attempt_id);
}

#[test]
fn ordinary_resource_dispatch_rejects_conflicting_executable_before_reservation() {
    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).expect("quantified worker registers");
    let valid = fixture_quantified_coordinator_request("matching-declarations", "matching-declarations-claim");
    let mut conflicting = valid.clone();
    conflicting.request.resource_requirements.as_mut().unwrap().quantities.memory_bytes += 1;
    let before = state.clone();
    assert_eq!(
        admit_fixture_dispatch(&mut state, &conflicting),
        Err("remote-coordinator-resource-requirements-mismatch".to_string())
    );
    assert_eq!(state, before);
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &valid).expect("matching declarations dispatch")
    else {
        panic!("matching declarations must admit a quantified worker");
    };
    let lease_id = state.jobs[&job_id].resource_lease_id_blake3.as_ref().expect("valid dispatch reserves");
    assert!(state.resource_leases.contains_key(lease_id));
}

#[test]
fn resource_attempt_report_requires_preexisting_matching_lease() {
    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).expect("quantified worker registers");
    let request = fixture_quantified_coordinator_request("lease-admission", "lease-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &request).expect("assignment installs lease")
    else {
        panic!("resource request must dispatch");
    };
    let report = fixture_attempt_report(&state, &job_id, "lease-start", RemoteAttemptReportPayload::Start);
    let mut without_lease = state.clone();
    without_lease.resource_leases.clear();
    let before = without_lease.clone();
    // r[verify remote_builds.transient_handle_rejection]
    let error = apply_coordinator_attempt_report(
        &mut without_lease,
        &report,
        RemoteAttemptAuthorizationFacts {
            worker_authorized: true,
            output_admission_authorized: false,
        },
        RemoteLogRetentionPolicy::default(),
    )
    .expect_err("an attempt report cannot introduce a missing resource lease");
    assert_eq!(error, "remote-resource-current-lease-missing");
    assert_eq!(without_lease, before);

    let accepted = apply_fixture_attempt_report(&mut state, &report);
    assert_eq!(accepted.disposition, RemoteAttemptApplyDisposition::Applied);
    assert_eq!(state.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Running);
}

#[test]
fn production_missing_inventory_keeps_exact_blocker_and_only_observes_demand() {
    let mut state = RemoteCoordinatorState::default();
    let request = fixture_quantified_coordinator_request("production-demand", "production-demand-claim").request;
    let keys = fixture_worker_registration().output_signing_key_ids;
    for _ in 0..2 {
        let error =
            admit_remote_production_dispatch(&mut state, &request, "builder-1", 1, 64, None, &keys, 100).unwrap_err();
        assert_eq!(error, "remote-worker-resource-inventory-missing");
        let demand = state.worker_demands.facts().next().unwrap();
        assert_eq!(demand.job_id, request.request_id);
        assert_eq!(demand.blocker_reason, error);
        assert_eq!(state.worker_demands.facts().count(), 1);
        assert!(state.jobs.is_empty());
        assert!(state.resource_leases.is_empty());
        assert!(state.live_output_claims.is_empty());
    }
    demand::retract_worker_demand(
        &mut state,
        &request.request_id,
        crunch_remote_core::demand::Retraction::OwnerStopped,
    );
    assert_eq!(state.worker_demands.facts().count(), 0);
}

#[test]
fn worker_demand_production_never_infers_inventory_from_presence_or_concurrency() {
    let request = fixture_quantified_coordinator_request("demand-no-inference", "demand-no-inference-claim").request;
    let keys = fixture_worker_registration().output_signing_key_ids;
    for concurrency in [1, TEST_WORKER_CONCURRENCY] {
        let mut state = RemoteCoordinatorState::default();
        let error = admit_remote_production_dispatch(
            &mut state,
            &request,
            "builder-1",
            1,
            concurrency,
            None,
            &keys,
            TEST_ATTEMPT_NOW_UNIX_S,
        )
        .unwrap_err();
        assert_eq!(error, "remote-worker-resource-inventory-missing");
        assert_eq!(state.workers["builder-1"].concurrency, concurrency);
        assert!(state.workers["builder-1"].resource_inventory.is_none());
        let demand = state.worker_demands.facts().next().unwrap();
        assert_eq!(demand.blocker_reason, error);
        assert_eq!(demand.requirement.cpu_units, TEST_RESOURCE_CPU_UNITS);
        assert_eq!(demand.requirement.memory_bytes, TEST_RESOURCE_MEMORY_BYTES);
        assert_eq!(state.worker_demands.facts().count(), 1);
        assert!(state.jobs.is_empty());
        assert!(state.resource_leases.is_empty());
        assert!(state.workspace_leases.is_empty());
        assert!(state.live_output_claims.is_empty());
    }
}

#[test]
fn worker_demand_production_does_not_reuse_withdrawn_inventory_or_completed_history() {
    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).unwrap();
    let previous = fixture_quantified_coordinator_request("demand-history", "demand-history-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &previous).unwrap()
    else {
        panic!("explicit inventory must permit the historical job");
    };
    assert!(state.jobs[&job_id].resource_lease_id_blake3.is_some());
    complete_current_fixture_attempt(&mut state, &job_id);
    assert_eq!(state.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Finished);
    assert!(state.resource_leases.is_empty());
    let history = state.jobs.clone();
    let claims = state.live_output_claims.clone();
    let request = fixture_quantified_coordinator_request("demand-after-history", "demand-after-history-claim").request;
    let keys = fixture_worker_registration().output_signing_key_ids;
    // Production registration replaces the formerly quantified worker with
    // current presence/concurrency only; the finished job remains recorded.
    let error = admit_remote_production_dispatch(
        &mut state,
        &request,
        "builder-1",
        1,
        TEST_WORKER_CONCURRENCY,
        None,
        &keys,
        TEST_ATTEMPT_NOW_UNIX_S,
    )
    .unwrap_err();
    assert_eq!(error, "remote-worker-resource-inventory-missing");
    assert!(state.workers["builder-1"].resource_inventory.is_none());
    assert_eq!(state.jobs, history);
    assert_eq!(state.live_output_claims, claims);
    assert!(state.resource_leases.is_empty());
    assert!(state.workspace_leases.is_empty());
    assert_eq!(state.worker_demands.facts().count(), 1);
    let demand = state.worker_demands.facts().next().unwrap();
    assert_eq!(demand.job_id, request.request_id);
    assert_eq!(demand.blocker_reason, error);
    assert_eq!(demand.requirement.cpu_units, TEST_RESOURCE_CPU_UNITS);
}

#[test]
fn worker_demand_unrelated_fact_preserves_placement_order_and_resource_reservations() {
    let mut baseline = RemoteCoordinatorState::default();
    for endpoint_id in ["a-worker", "b-worker"] {
        let mut worker = fixture_worker_registration();
        worker.endpoint_id = endpoint_id.to_string();
        worker.concurrency = TEST_WORKER_CONCURRENCY;
        worker.resource_inventory = Some(fixture_resource_inventory());
        apply_worker_registration(&mut baseline, worker).unwrap();
    }
    let mut with_demand = baseline.clone();
    let mut unmet = fixture_quantified_coordinator_request("unrelated-demand", "unrelated-demand-claim");
    unmet.request.request_id = "unrelated-demand".to_string();
    unmet.wait_for_worker = true;
    unmet.resource_requirements.as_mut().unwrap().quantities.cpu_units =
        TEST_RESOURCE_CPU_UNITS.checked_add(1).unwrap();
    unmet.request.resource_requirements = unmet.resource_requirements.clone();
    assert_eq!(
        admit_fixture_dispatch(&mut with_demand, &unmet).unwrap(),
        RemoteCoordinatorDispatchDecision::Pending {
            reason: RemoteResourceReasonCode::CpuUnavailable.as_str().to_string(),
        }
    );
    assert_eq!(with_demand.worker_demands.facts().count(), 1);
    assert!(with_demand.jobs.is_empty());
    assert!(with_demand.resource_leases.is_empty());
    assert!(with_demand.workspace_leases.is_empty());
    assert!(with_demand.live_output_claims.is_empty());
    for (action_id, endpoint_id) in [("placed-first", "a-worker"), ("placed-second", "b-worker")] {
        let request = fixture_quantified_coordinator_request(action_id, action_id);
        let expected = admit_fixture_dispatch(&mut baseline, &request).unwrap();
        let actual = admit_fixture_dispatch(&mut with_demand, &request).unwrap();
        assert_eq!(actual, expected);
        let RemoteCoordinatorDispatchDecision::Dispatch {
            worker_endpoint_id,
            job_id,
            ..
        } = actual
        else {
            panic!("each available worker must receive one quantified job");
        };
        assert_eq!(worker_endpoint_id, endpoint_id);
        assert!(with_demand.jobs[&job_id].resource_lease_id_blake3.is_some());
        assert_eq!(with_demand.jobs, baseline.jobs);
        assert_eq!(with_demand.resource_leases, baseline.resource_leases);
        assert_eq!(with_demand.workspace_leases, baseline.workspace_leases);
        assert_eq!(with_demand.live_output_claims, baseline.live_output_claims);
    }
    let full_jobs = with_demand.jobs.clone();
    let full_reservations = with_demand.resource_leases.clone();
    let overflow = fixture_quantified_coordinator_request("placement-overflow", "placement-overflow-claim");
    let expected = admit_fixture_dispatch(&mut baseline, &overflow).unwrap();
    assert_eq!(admit_fixture_dispatch(&mut with_demand, &overflow).unwrap(), expected);
    assert_eq!(expected, RemoteCoordinatorDispatchDecision::Reject {
        reason: RemoteResourceReasonCode::CpuUnavailable.as_str().to_string(),
    });
    assert_eq!(with_demand.jobs, full_jobs);
    assert_eq!(with_demand.resource_leases, full_reservations);
    assert_eq!(with_demand.worker_demands.facts().next().unwrap().job_id, unmet.request.request_id);
    assert_eq!(baseline.worker_demands.facts().count(), 0);
}

#[test]
fn worker_demand_repeated_rounds_do_not_grant_capacity_and_registration_retracts() {
    let mut state = RemoteCoordinatorState::default();
    let mut request = fixture_quantified_coordinator_request("unmet-demand", "unmet-claim");
    request.wait_for_worker = true;
    let decision = admit_fixture_dispatch(&mut state, &request).unwrap();
    assert_eq!(decision, RemoteCoordinatorDispatchDecision::Pending {
        reason: "no-workers-registered".into()
    });
    let first = state.worker_demands.facts().next().unwrap().clone();
    assert_eq!(first.job_id, request.request.request_id);
    assert_eq!(first.blocker_reason, "no-workers-registered");
    assert_eq!(first.requirement.cpu_units, request.resource_requirements.as_ref().unwrap().quantities.cpu_units);
    for _ in 0..3 {
        assert_eq!(admit_fixture_dispatch(&mut state, &request).unwrap(), decision);
        assert_eq!(state.worker_demands.facts().collect::<Vec<_>>(), vec![&first]);
        assert!(state.jobs.is_empty());
        assert!(state.resource_leases.is_empty());
        assert!(state.live_output_claims.is_empty());
    }
    // Concurrency/presence is not a quantified inventory. Ordinary
    // registration without one leaves placement blocked and grants nothing.
    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();
    assert!(matches!(
        admit_fixture_dispatch(&mut state, &request).unwrap(),
        RemoteCoordinatorDispatchDecision::Pending { .. }
    ));
    assert_eq!(state.worker_demands.facts().count(), 1);
    assert!(state.resource_leases.is_empty());
    let mut registered = fixture_worker_registration();
    registered.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, registered).unwrap();
    assert!(matches!(
        admit_fixture_dispatch(&mut state, &request).unwrap(),
        RemoteCoordinatorDispatchDecision::Dispatch { .. }
    ));
    assert_eq!(state.worker_demands.facts().count(), 0);
    assert_eq!(state.resource_leases.len(), 1);
}

#[test]
fn worker_demand_changes_retract_and_scoped_projection_cannot_claim_another_owner() {
    use crunch_remote_core::demand::Retraction;
    let mut state = RemoteCoordinatorState::default();
    let mut request = fixture_quantified_coordinator_request("demand-change", "demand-change-claim");
    request.wait_for_worker = true;
    admit_fixture_dispatch(&mut state, &request).unwrap();
    let before = live_state::normalize_remote_live_facts("owner", &state, &BTreeSet::new()).unwrap();
    let previous = state.worker_demands.facts().next().unwrap().requirement_id_blake3.clone();
    request.resource_requirements.as_mut().unwrap().quantities.memory_bytes += 1;
    request.request.resource_requirements = request.resource_requirements.clone();
    admit_fixture_dispatch(&mut state, &request).unwrap();
    let next = state.worker_demands.facts().next().unwrap();
    assert_ne!(previous, next.requirement_id_blake3);
    let after = live_state::normalize_remote_live_facts("owner", &state, &BTreeSet::new()).unwrap();
    assert!(matches!(live_state::plan_remote_live_fact_changes(&before, &after).unwrap().as_slice(), [
        live_state::LiveBuildEmitAction::Retract { .. },
        live_state::LiveBuildEmitAction::Publish { .. }
    ]));
    let other = live_state::normalize_remote_live_facts_for_requests(
        "other",
        &state,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(other.facts().is_empty());
    for cause in [
        Retraction::Cancelled,
        Retraction::TimedOut,
        Retraction::RequirementChanged,
        Retraction::OwnerStopped,
    ] {
        admit_fixture_dispatch(&mut state, &request).unwrap();
        demand::retract_worker_demand(&mut state, &request.request.request_id, cause);
        assert_eq!(state.worker_demands.facts().count(), 0);
        assert!(state.resource_leases.is_empty());
    }
    // Diagnostic lifetime state is not resurrected from durable scheduling state.
    admit_fixture_dispatch(&mut state, &request).unwrap();
    let bytes = serde_json::to_vec(&state).unwrap();
    let restored: RemoteCoordinatorState = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(restored.worker_demands.facts().count(), 0);
}

#[test]
fn live_build_facts_track_discovery_dispatch_and_terminal_without_republishing_worker() {
    use live_state::LiveBuildEmitAction;
    use live_state::LiveBuildFactValue;
    use live_state::LiveGoalPhase;
    use live_state::LiveTerminalOutcome;

    let mut state = RemoteCoordinatorState::default();
    let empty = live_state::normalize_remote_live_facts("build-a", &state, &BTreeSet::new()).unwrap();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).unwrap();
    let present = BTreeSet::from(["builder-1".to_string()]);
    let registered = live_state::normalize_remote_live_facts("build-a", &state, &present).unwrap();
    assert!(matches!(live_state::plan_remote_live_fact_changes(&empty, &registered).unwrap().as_slice(), [
        LiveBuildEmitAction::Publish {
            fact: live_state::LiveBuildFact {
                value: LiveBuildFactValue::WorkerPresence { .. },
                ..
            },
            ..
        }
    ]));

    let request = fixture_quantified_coordinator_request("live-goal", "live-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &request).unwrap()
    else {
        panic!("fixture dispatch expected");
    };
    let discovered = live_state::normalize_remote_live_facts("build-a", &state, &present).unwrap();
    let discovery = live_state::plan_remote_live_fact_changes(&registered, &discovered).unwrap();
    assert_eq!(discovery.len(), 2);
    assert!(discovery.iter().any(|action| matches!(action, LiveBuildEmitAction::Publish {
        fact: live_state::LiveBuildFact {
            value: LiveBuildFactValue::Goal {
                phase: LiveGoalPhase::Discovered,
                ..
            },
            ..
        },
        ..
    })));
    assert!(discovery.iter().any(|action| matches!(action, LiveBuildEmitAction::Publish {
        fact: live_state::LiveBuildFact {
            value: LiveBuildFactValue::Reservation { .. },
            ..
        },
        ..
    })));

    let start = fixture_attempt_report(&state, &job_id, "live-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let dispatched = live_state::normalize_remote_live_facts("build-a", &state, &present).unwrap();
    let dispatch = live_state::plan_remote_live_fact_changes(&discovered, &dispatched).unwrap();
    assert!(matches!(dispatch.as_slice(), [LiveBuildEmitAction::Retract { .. }, LiveBuildEmitAction::Publish {
        fact: live_state::LiveBuildFact {
            value: LiveBuildFactValue::Goal {
                phase: LiveGoalPhase::Dispatched,
                ..
            },
            ..
        },
        ..
    }]));
    assert!(live_state::plan_remote_live_fact_changes(&dispatched, &dispatched).unwrap().is_empty());

    let ready = fixture_attempt_report(&state, &job_id, "live-ready", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(&mut state, &ready);
    let complete = fixture_attempt_report(&state, &job_id, "live-complete", RemoteAttemptReportPayload::Completion {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(&mut state, &complete);
    let finished = live_state::normalize_remote_live_facts("build-a", &state, &present).unwrap();
    let terminal = live_state::plan_remote_live_fact_changes(&dispatched, &finished).unwrap();
    // Terminal outcome is observed only after the active goal and lease retract.
    assert_eq!(terminal.len(), 3);
    assert!(matches!(terminal[0], LiveBuildEmitAction::Retract { .. }));
    assert!(matches!(terminal[1], LiveBuildEmitAction::Retract { .. }));
    assert!(matches!(terminal[2], LiveBuildEmitAction::Publish {
        fact: live_state::LiveBuildFact {
            value: LiveBuildFactValue::TerminalOutcome {
                outcome: LiveTerminalOutcome::Finished,
                ..
            },
            ..
        },
        ..
    }));
    assert_eq!(finished.facts().len(), 2);
}

#[test]
fn live_build_worker_loss_retracts_only_affected_facts_and_owner_stop_clears_rest() {
    use live_state::LiveBuildEmitAction;
    use live_state::LiveBuildFactValue;
    use live_state::LiveTerminalOutcome;

    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker.clone()).unwrap();
    worker.endpoint_id = "builder-2".to_string();
    apply_worker_registration(&mut state, worker).unwrap();
    let mut present = BTreeSet::from(["builder-1".to_string(), "builder-2".to_string()]);
    let request = fixture_quantified_coordinator_request("worker-loss-live", "worker-loss-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } =
        admit_fixture_dispatch(&mut state, &request).unwrap()
    else {
        panic!("fixture dispatch expected");
    };
    let start = fixture_attempt_report(&state, &job_id, "lost-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let before = live_state::normalize_remote_live_facts("build-loss", &state, &present).unwrap();
    let binding = current_production_attempt_binding(&state, &job_id, "builder-1").unwrap();
    terminate_coordinator_attempt(&mut state, &binding, RemoteCoordinatorTerminationCause::WorkerLoss).unwrap();
    present.remove("builder-1");
    let after = live_state::normalize_remote_live_facts("build-loss", &state, &present).unwrap();
    let actions = live_state::plan_remote_live_fact_changes(&before, &after).unwrap();
    assert_eq!(actions.len(), 4);
    assert!(actions[..3].iter().all(|action| matches!(action, LiveBuildEmitAction::Retract { .. })));
    assert!(matches!(actions[3], LiveBuildEmitAction::Publish {
        fact: live_state::LiveBuildFact {
            value: LiveBuildFactValue::TerminalOutcome {
                outcome: LiveTerminalOutcome::Lost,
                ..
            },
            ..
        },
        ..
    }));
    assert!(after.facts().values().any(|fact| matches!(
        &fact.value,
        LiveBuildFactValue::WorkerPresence { endpoint_id, .. } if endpoint_id == "builder-2"
    )));
    assert_eq!(live_state::plan_remote_live_owner_stop(&after).len(), 2);
    // A snapshot for another owner cannot withdraw this build's facts.
    let other = live_state::normalize_remote_live_facts("other-build", &state, &present).unwrap();
    assert_eq!(
        live_state::plan_remote_live_fact_changes(&after, &other),
        Err(live_state::LiveBuildFactError::MismatchedOwner)
    );
}

#[test]
fn live_build_fact_admission_rejects_unknown_workers_and_unbounded_counts() {
    let state = RemoteCoordinatorState::default();
    assert_eq!(
        live_state::normalize_remote_live_facts("build-a", &state, &BTreeSet::from(["unknown".to_string()])),
        Err(live_state::LiveBuildFactError::UnknownWorker)
    );
    assert_eq!(
        live_state::normalize_remote_live_facts("bad\nowner", &state, &BTreeSet::new()),
        Err(live_state::LiveBuildFactError::InvalidIdentity)
    );
    let too_many = (0..=live_state::MAX_LIVE_FACTS).map(|index| format!("worker-{index}")).collect();
    assert_eq!(
        live_state::normalize_remote_live_facts("build-a", &state, &too_many),
        Err(live_state::LiveBuildFactError::TooManyFacts)
    );
}

#[test]
fn live_build_fact_admission_rejects_a_lease_under_the_wrong_identity() {
    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).unwrap();
    let request = fixture_quantified_coordinator_request("lease-live", "lease-live-claim");
    assert!(matches!(
        admit_fixture_dispatch(&mut state, &request).unwrap(),
        RemoteCoordinatorDispatchDecision::Dispatch { .. }
    ));
    let (_, lease) = state.resource_leases.pop_first().expect("resource reservation");
    let wrong_id = "0".repeat(blake3::OUT_LEN * 2);
    assert_ne!(lease.lease_id_blake3, wrong_id);
    state.resource_leases.insert(wrong_id, lease);
    assert_eq!(
        live_state::normalize_remote_live_facts("build-a", &state, &BTreeSet::from(["builder-1".to_string()])),
        Err(live_state::LiveBuildFactError::MismatchedReservation)
    );
}

#[test]
fn live_build_owner_scope_does_not_republish_previous_runs_terminal_jobs() {
    let mut state = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).unwrap();
    let first = fixture_quantified_coordinator_request("previous-run-job", "previous-run-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id: old_job, .. } =
        admit_fixture_dispatch(&mut state, &first).unwrap()
    else {
        panic!("first request dispatches");
    };
    for (name, payload) in [
        ("previous-start", RemoteAttemptReportPayload::Start),
        ("previous-ready", RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        }),
        ("previous-complete", RemoteAttemptReportPayload::Completion {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        }),
    ] {
        let report = fixture_attempt_report(&state, &old_job, name, payload);
        apply_fixture_attempt_report(&mut state, &report);
    }
    let next = fixture_quantified_coordinator_request("current-run-job", "current-run-claim");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id: new_job, .. } =
        admit_fixture_dispatch(&mut state, &next).unwrap()
    else {
        panic!("second request dispatches");
    };
    let present = BTreeSet::from(["builder-1".to_string()]);
    let scoped = live_state::normalize_remote_live_facts_for_requests(
        "current-run",
        &state,
        &present,
        &BTreeSet::from([new_job.clone()]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(scoped.facts().values().any(|fact| matches!(
        &fact.value, live_state::LiveBuildFactValue::Goal { job_id, .. } if job_id == new_job.as_str()
    )));
    assert!(!scoped.facts().values().any(|fact| matches!(
        &fact.value, live_state::LiveBuildFactValue::TerminalOutcome { job_id, .. } if job_id == old_job.as_str()
    )));
    let full = live_state::normalize_remote_live_facts("current-run", &state, &present).unwrap();
    assert!(full.facts().values().any(|fact| matches!(
        &fact.value, live_state::LiveBuildFactValue::TerminalOutcome { job_id, .. } if job_id == old_job.as_str()
    )));
}

#[test]
fn resource_lease_restart_preserves_current_fence_and_stale_loss_cannot_release_it() {
    let temp = tempfile::tempdir().expect("temporary restart coordinator state");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let mut worker = fixture_worker_registration();
    worker.concurrency = TEST_WORKER_CONCURRENCY;
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut state, worker).expect("quantified worker registers");
    let request = fixture_quantified_coordinator_request("resource-action-restart", "resource-claim-restart");
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("resource request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("quantified request must dispatch");
    };
    let stale = current_production_attempt_binding(&state, &job_id, "builder-1").expect("initial binding exists");
    reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-1",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("resource retry commits replacement lease");
    let before_stale = state.clone();
    let stale_error = mark_coordinator_attempt_lost(&mut state, &stale, RemoteFailurePhase::BuildExecution)
        .expect_err("superseded attempt cannot release current capacity");
    assert_eq!(state, before_stale);
    let current = current_production_attempt_binding(&state, &job_id, "builder-1").expect("current binding exists");
    mark_coordinator_attempt_lost(&mut state, &current, RemoteFailurePhase::BuildExecution)
        .expect("current attempt releases capacity");
    let restarted = load_coordinator_state(temp.path()).expect("released state reloads");
    let remaining = remote_resource_remaining_capacity(
        "builder-1",
        restarted.workers["builder-1"].resource_inventory.as_ref().expect("inventory persists"),
        &[],
    )
    .expect("full capacity recomputes");

    assert_eq!(stale_error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert!(restarted.resource_leases.is_empty());
    assert_eq!(remaining.cpu_units, TEST_RESOURCE_CPU_UNITS);
    assert_eq!(restarted.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Lost);
}

#[test]
fn resource_leases_release_on_completion_cancellation_timeout_and_worker_loss() {
    let mut completed = RemoteCoordinatorState::default();
    let mut worker = fixture_worker_registration();
    worker.concurrency = TEST_WORKER_CONCURRENCY;
    worker.resource_inventory = Some(fixture_resource_inventory());
    apply_worker_registration(&mut completed, worker.clone()).expect("completion worker registers");
    let completion_request = fixture_quantified_coordinator_request("resource-complete", "resource-complete-claim");
    let completion_dispatch =
        admit_fixture_dispatch(&mut completed, &completion_request).expect("completion resource request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = completion_dispatch else {
        panic!("completion resource request must dispatch");
    };
    complete_current_fixture_attempt(&mut completed, &job_id);
    assert!(completed.resource_leases.is_empty());
    assert_eq!(completed.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Finished);

    let causes = [
        RemoteCoordinatorTerminationCause::Cancellation,
        RemoteCoordinatorTerminationCause::Timeout,
        RemoteCoordinatorTerminationCause::WorkerLoss,
    ];
    for cause in causes {
        let mut state = RemoteCoordinatorState::default();
        apply_worker_registration(&mut state, worker.clone()).expect("termination worker registers");
        let label = cause.as_str();
        let request = fixture_quantified_coordinator_request(label, &format!("{label}-claim"));
        let dispatch = admit_fixture_dispatch(&mut state, &request).expect("termination request dispatches");
        let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
            panic!("termination resource request must dispatch");
        };
        let binding =
            current_production_attempt_binding(&state, &job_id, "builder-1").expect("termination binding exists");
        terminate_coordinator_attempt(&mut state, &binding, cause).expect("termination releases capacity");

        assert!(state.resource_leases.is_empty());
        assert_eq!(state.jobs[&job_id].phase, RemoteCoordinatorJobPhase::Lost);
        assert_eq!(state.jobs[&job_id].short_error.as_deref(), Some(cause.as_str()));
    }
}

#[test]
fn scheduling_quantities_do_not_change_action_key_but_semantic_classes_do() {
    let baseline = fixture_quantified_coordinator_request("resource-identity", "resource-identity-claim");
    let mut quantity_only = baseline.clone();
    let reduced_cpu_units = TEST_RESOURCE_CPU_UNITS.checked_sub(1).expect("fixture CPU quantity reduces");
    quantity_only.resource_requirements.as_mut().expect("requirements exist").quantities.cpu_units = reduced_cpu_units;
    quantity_only.request.resource_requirements = quantity_only.resource_requirements.clone();
    let mut semantic_change = baseline.clone();
    let semantic_requirements = semantic_change.resource_requirements.as_mut().expect("requirements exist");
    semantic_requirements.quantities.accelerators[0].name = "amd-gfx942".to_string();
    semantic_requirements.semantic_accelerator_classes = vec!["amd-gfx942".to_string()];
    semantic_change.request.resource_requirements = semantic_change.resource_requirements.clone();
    let baseline_key = normalized_remote_build_key(&baseline).expect("baseline key derives");
    let quantity_key = normalized_remote_build_key(&quantity_only).expect("quantity key derives");
    let semantic_key = normalized_remote_build_key(&semantic_change).expect("semantic key derives");

    assert_eq!(baseline_key, quantity_key);
    assert_ne!(baseline_key, semantic_key);
    assert_ne!(baseline.resource_requirements, quantity_only.resource_requirements);
    assert_eq!(baseline.request.payload, semantic_change.request.payload);
}

#[test]
fn receiver_verified_locality_prefers_only_hard_eligible_current_generation() {
    let mut state = RemoteCoordinatorState::default();
    let mut first = fixture_worker_registration();
    first.endpoint_id = "a-worker".to_string();
    let mut local = fixture_worker_registration();
    local.endpoint_id = "b-worker".to_string();
    apply_worker_registration(&mut state, first).expect("first worker registers");
    apply_worker_registration(&mut state, local.clone()).expect("local worker registers");
    let manifest = fixture_locality_manifest();
    let artifact_id = manifest.manifest.artifacts[0].artifact_id.clone();
    let mut complete_artifacts = BTreeSet::new();
    complete_artifacts.insert(artifact_id);
    let summary = record_receiver_verified_worker_locality(
        &mut state,
        "b-worker",
        local.worker_generation,
        &manifest,
        RemoteTransferReceiverFacts {
            complete_artifact_ids: complete_artifacts,
            requested_content_identity_verified: true,
            required_closure_metadata_verified: true,
            path_info_admitted: true,
            ..RemoteTransferReceiverFacts::default()
        },
    )
    .expect("receiver locality verifies");
    let mut request = fixture_coordinator_request();
    request.locality_scope = Some(summary.scope.clone());
    request.request.locality_scope = request.locality_scope.clone();
    let preferred = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("locality-preferred"))
        .expect("locality placement plans");
    local.output_signing_key_ids = vec!["untrusted-builder-key".to_string()];
    apply_worker_registration(&mut state, local.clone()).expect("trust mismatch registration applies");
    let blocked = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("locality-blocked"))
        .expect("hard eligibility placement plans");
    local.output_signing_key_ids = vec!["builder-key".to_string()];
    local.worker_generation = local.worker_generation.checked_add(1).expect("worker generation advances");
    apply_worker_registration(&mut state, local).expect("new worker generation registers");
    let stale = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("locality-stale"))
        .expect("stale locality placement plans");
    assert!(state.verified_locality_observations.is_empty());
    let stale_key = verified_locality_observation_key(&summary);
    state.verified_locality_observations.insert(stale_key, summary.clone());
    let stale_status = coordinator_status_snapshot("a-worker", DEFAULT_REMOTE_CONCURRENCY, &state, &[], &[])
        .expect_err("stale durable locality cannot be reported as current");

    assert_eq!(summary.content_locality, crunch_build::ContentLocalityClass::FullyPresent);
    assert_eq!(summary.transfer_cost, crunch_build::TransferCostClass::None);
    assert!(
        matches!(preferred, RemoteCoordinatorDispatchDecision::Dispatch { worker_endpoint_id, .. } if worker_endpoint_id == "b-worker")
    );
    assert!(
        matches!(blocked, RemoteCoordinatorDispatchDecision::Dispatch { worker_endpoint_id, .. } if worker_endpoint_id == "a-worker")
    );
    assert_eq!(stale_status, RemoteLocalityReasonCode::WorkerGenerationStale.as_str());
    assert!(
        matches!(stale, RemoteCoordinatorDispatchDecision::Dispatch { worker_endpoint_id, .. } if worker_endpoint_id == "a-worker")
    );
}

#[test]
fn replay_execution_identity_forces_a_new_normalized_job_key() {
    let original = fixture_coordinator_request();
    let mut replay_a = original.clone();
    replay_a.request.failure_replay = Some(RemoteFailureReplayBinding {
        source_bundle_blake3: crunch_build::distributed::RemoteFailureDebugDigest::new(
            "a".repeat(BLAKE3_HEX_LENGTH_CHARS),
        )
        .unwrap(),
        execution_blake3: crunch_build::distributed::RemoteFailureDebugDigest::new("b".repeat(BLAKE3_HEX_LENGTH_CHARS))
            .unwrap(),
    });
    let mut replay_b = replay_a.clone();
    replay_b.request.failure_replay.as_mut().unwrap().execution_blake3 =
        crunch_build::distributed::RemoteFailureDebugDigest::new("c".repeat(BLAKE3_HEX_LENGTH_CHARS)).unwrap();
    let original_key = normalized_remote_build_key(&original).unwrap();
    let replay_a_key = normalized_remote_build_key(&replay_a).unwrap();
    let replay_b_key = normalized_remote_build_key(&replay_b).unwrap();

    assert_ne!(original_key, replay_a_key);
    assert_ne!(replay_a_key, replay_b_key);
    assert_ne!(original_key, replay_b_key);
}

#[test]
fn coordinator_state_reset_cannot_reissue_job_or_attempt_identity() {
    let request = fixture_coordinator_request();
    let mut first_state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut first_state, fixture_worker_registration()).unwrap();
    let first = admit_coordinator_dispatch_with_nonce(
        &mut first_state,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_attempt_time(TEST_ATTEMPT_NOW_UNIX_S),
        fixture_assignment_nonce("coordinator-incarnation-1"),
    )
    .unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id: first_job_id,
        attempt_id: first_attempt_id,
        ..
    } = first
    else {
        panic!("first coordinator incarnation must dispatch");
    };
    let first_attempt = first_state.jobs[&first_job_id].current_attempt.as_ref().unwrap().clone();
    let stale_report =
        fixture_report_for_attempt(&first_attempt, "stale-after-reset", RemoteAttemptReportPayload::Start);

    let mut replacement_state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut replacement_state, fixture_worker_registration()).unwrap();
    let replacement = admit_coordinator_dispatch_with_nonce(
        &mut replacement_state,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_attempt_time(TEST_ATTEMPT_NOW_UNIX_S),
        fixture_assignment_nonce("coordinator-incarnation-2"),
    )
    .unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id: replacement_job_id,
        attempt_id: replacement_attempt_id,
        ..
    } = replacement
    else {
        panic!("replacement coordinator incarnation must dispatch");
    };
    let before_stale = replacement_state.clone();
    let rejected = apply_fixture_attempt_report(&mut replacement_state, &stale_report);

    assert_ne!(first_job_id, replacement_job_id);
    assert_ne!(first_attempt_id, replacement_attempt_id);
    assert_eq!(rejected.reason_code, RemoteAttemptReasonCode::JobIdentityMismatch);
    assert_eq!(replacement_state, before_stale);
}

#[test]
fn coordinator_resume_summary_redelivers_finished_result() {
    let request = fixture_coordinator_request();
    let normalized_key = normalized_remote_build_key(&request).expect("request key");
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "resume-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let ready = fixture_attempt_report(&state, &job_id, "resume-result", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(&mut state, &ready);
    let complete = fixture_attempt_report(&state, &job_id, "resume-complete", RemoteAttemptReportPayload::Completion {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(&mut state, &complete);
    let attempt = state.jobs[&job_id].current_attempt.as_ref().expect("finished attempt exists");
    let mut worker = fixture_worker_registration();
    worker.resumable_jobs.push(RemoteWorkerResumeSummary {
        job_id: job_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        fence_generation: attempt.fence_generation,
        normalized_build_key: normalized_key.clone(),
        phase: RemoteCoordinatorJobPhase::Finished,
        result_available: true,
        log_next_cursor: 0,
    });
    let adopted = apply_worker_registration(&mut state, worker).expect("matching resume summary registers");
    let decision = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("resume-plan"))
        .expect("resumed request plans");

    assert_eq!(adopted, vec![job_id]);
    assert!(
        matches!(decision, RemoteCoordinatorDispatchDecision::RedeliverResult { normalized_build_key, .. } if normalized_build_key == normalized_key)
    );
}

#[test]
fn coordinator_resume_claim_cannot_overwrite_reassigned_durable_owner() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    register_second_fixture_worker(&mut state);
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let superseded = state.jobs[&job_id].current_attempt.as_ref().expect("attempt exists").clone();
    reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("replacement persists");
    let mut stale_worker = fixture_worker_registration();
    stale_worker.endpoint_id = "builder-2".to_string();
    stale_worker.resumable_jobs.push(RemoteWorkerResumeSummary {
        job_id: job_id.clone(),
        attempt_id: superseded.attempt_id,
        fence_generation: superseded.fence_generation,
        normalized_build_key: state.jobs[&job_id].normalized_build_key.clone(),
        phase: RemoteCoordinatorJobPhase::Running,
        result_available: false,
        log_next_cursor: 0,
    });
    let before = state.clone();
    let error = apply_worker_registration(&mut state, stale_worker)
        .expect_err("superseded resume claim cannot overwrite current owner");

    assert_eq!(error, RemoteAttemptReasonCode::StaleReportRejected.as_str());
    assert_eq!(state, before);
    assert_eq!(state.jobs[&job_id].assigned_worker_endpoint_id.as_deref(), Some("builder-2"));
}

#[test]
fn coordinator_restart_recovers_each_live_attempt_phase_and_retained_result_disposition() {
    let phases = [
        RemoteAttemptPhase::Queued,
        RemoteAttemptPhase::Running,
        RemoteAttemptPhase::Transferring,
        RemoteAttemptPhase::FinishedUndelivered,
    ];
    for phase in phases {
        let temp = tempfile::tempdir().expect("temp state dir");
        let mut state = RemoteCoordinatorState {
            state_dir: Some(temp.path().to_path_buf()),
            ..RemoteCoordinatorState::default()
        };
        apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
        let request = fixture_coordinator_request();
        let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
        let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
            panic!("fixture request must dispatch");
        };
        let expected = state.jobs[&job_id].current_attempt.as_ref().expect("attempt exists").clone();
        advance_current_fixture_attempt(&mut state, &job_id, phase);
        let restarted = load_coordinator_state(temp.path()).expect("attempt reloads");
        let job = &restarted.jobs[&job_id];
        let attempt = job.current_attempt.as_ref().expect("fenced attempt survives restart");

        assert_eq!(attempt.attempt_id, expected.attempt_id);
        assert_eq!(attempt.fence_generation, expected.fence_generation);
        assert_eq!(attempt.phase, phase);
        assert_eq!(job.output_admission_completed, phase == RemoteAttemptPhase::FinishedUndelivered);
        assert!(!job.result_available);
    }
}

#[test]
fn coordinator_duplicate_current_report_is_durable_idempotent_no_op() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "idempotent-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let log = fixture_attempt_report(&state, &job_id, "idempotent-log", RemoteAttemptReportPayload::LogAppend {
        cursor: TEST_LOG_CURSOR,
        bytes: "one durable line".to_string(),
    });
    let first = apply_fixture_attempt_report(&mut state, &log);
    let expected_state = state.clone();
    let durable_before = fs::read(coordinator_state_path(temp.path())).expect("durable state exists");
    let duplicate = apply_fixture_attempt_report(&mut state, &log);
    let durable_after = fs::read(coordinator_state_path(temp.path())).expect("durable state remains");

    assert_eq!(first.disposition, RemoteAttemptApplyDisposition::Applied);
    assert_eq!(duplicate.disposition, RemoteAttemptApplyDisposition::AlreadyApplied);
    assert_eq!(duplicate.reason_code, RemoteAttemptReasonCode::AlreadyApplied);
    assert_eq!(state, expected_state);
    assert_eq!(durable_after, durable_before);
}

#[test]
fn coordinator_conflicting_event_digest_changes_no_mutable_surface() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "conflict-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let log = fixture_attempt_report(&state, &job_id, "shared-event", RemoteAttemptReportPayload::LogAppend {
        cursor: TEST_LOG_CURSOR,
        bytes: "accepted".to_string(),
    });
    apply_fixture_attempt_report(&mut state, &log);
    let before_conflict = state.clone();
    let attempt = state.jobs[&job_id].current_attempt.as_ref().expect("attempt exists").clone();
    let conflict =
        fixture_report_for_attempt(&attempt, "shared-event", RemoteAttemptReportPayload::TransferCheckpoint {
            checkpoint: TEST_TRANSFER_CHECKPOINT,
            transferred_bytes: TEST_TRANSFERRED_BYTES,
        });
    let rejected = apply_fixture_attempt_report(&mut state, &conflict);

    assert_eq!(rejected.disposition, RemoteAttemptApplyDisposition::Rejected);
    assert_eq!(rejected.reason_code, RemoteAttemptReasonCode::EventDigestConflict);
    assert!(!rejected.output_admission_allowed);
    assert_eq!(state, before_conflict);
}

#[test]
fn coordinator_fenced_output_admission_redelivers_after_restart_and_revalidates() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_remote_operator_coordinator_request(&client);
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "admission-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let result = fixture_attempt_report(&state, &job_id, "admission-result", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: response.output_digest_blake3.clone(),
    });
    let admitted = admit_fenced_remote_builder_response(
        &mut state,
        &result,
        true,
        RemoteLogRetentionPolicy::default(),
        &client.request,
        &client.trusted_output_keys,
        &response,
    )
    .expect("current fenced output admits");
    assert!(matches!(admitted, RemoteFencedOutputAdmissionDecision::Admit { .. }));
    assert!(state.jobs[&job_id].output_admission_completed);
    assert!(!state.jobs[&job_id].result_available);

    let mut restarted = load_coordinator_state(temp.path()).expect("admitted result reloads");
    let before_redelivery = restarted.clone();
    let redelivered = admit_fenced_remote_builder_response(
        &mut restarted,
        &result,
        true,
        RemoteLogRetentionPolicy::default(),
        &client.request,
        &client.trusted_output_keys,
        &response,
    )
    .expect("valid duplicate reconstructs admission after restart");
    assert!(matches!(redelivered, RemoteFencedOutputAdmissionDecision::Admit {
        attempt: RemoteCoordinatorAttemptApplyResult {
            disposition: RemoteAttemptApplyDisposition::AlreadyApplied,
            ..
        },
        ..
    }));
    assert_eq!(restarted, before_redelivery);

    let mut invalid_duplicate_response = response;
    invalid_duplicate_response.output_digest_blake3 = "invalid".to_string();
    let error = admit_fenced_remote_builder_response(
        &mut restarted,
        &result,
        true,
        RemoteLogRetentionPolicy::default(),
        &client.request,
        &client.trusted_output_keys,
        &invalid_duplicate_response,
    )
    .expect_err("duplicate response is cryptographically revalidated");
    assert_eq!(error, RemoteAttemptReasonCode::ResultDigestMismatch.as_str());
    assert_eq!(restarted, before_redelivery);
}

#[test]
fn coordinator_stale_output_result_is_rejected_before_cryptographic_admission() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let mut response = fixture_builder_response(&client);
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    register_second_fixture_worker(&mut state);
    let request = fixture_remote_operator_coordinator_request(&client);
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let superseded = state.jobs[&job_id].current_attempt.as_ref().expect("attempt exists").clone();
    reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("replacement persists");
    let stale =
        fixture_report_for_attempt(&superseded, "stale-output-result", RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: response.output_digest_blake3.clone(),
        });
    response.output_digest_blake3 = "cryptographically-invalid".to_string();
    let before = state.clone();
    let decision = admit_fenced_remote_builder_response(
        &mut state,
        &stale,
        true,
        RemoteLogRetentionPolicy::default(),
        &client.request,
        &[],
        &response,
    )
    .expect("stale fence rejects before output validation");

    assert!(matches!(decision, RemoteFencedOutputAdmissionDecision::NoAdmission {
        attempt: RemoteCoordinatorAttemptApplyResult {
            reason_code: RemoteAttemptReasonCode::StaleReportRejected,
            ..
        }
    }));
    assert_eq!(state, before);
}

#[test]
fn coordinator_restart_reassignment_fences_every_stale_mutation_and_completion_race() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    register_second_fixture_worker(&mut state);
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let superseded = state.jobs[&job_id].current_attempt.as_ref().expect("attempt exists").clone();
    let replacement = reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("replacement persists");
    let RemoteCoordinatorDispatchDecision::Dispatch { fence_generation, .. } = replacement else {
        panic!("retry must dispatch");
    };
    assert!(fence_generation > superseded.fence_generation);
    let mut restarted = load_coordinator_state(temp.path()).expect("coordinator restarts");
    assert_eq!(restarted.jobs[&job_id].current_attempt.as_ref().unwrap().fence_generation, fence_generation);
    reject_all_superseded_report_kinds(&mut restarted, &superseded);
    complete_current_fixture_attempt(&mut restarted, &job_id);
    let completed = restarted.clone();
    let late_completion = fixture_report_for_attempt(
        &superseded,
        "late-after-current-completion",
        RemoteAttemptReportPayload::Completion {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        },
    );
    let rejected = apply_fixture_attempt_report(&mut restarted, &late_completion);
    let status = coordinator_status_snapshot(
        "coordinator-1",
        DEFAULT_REMOTE_CONCURRENCY,
        &restarted,
        &[rejected.reason_code],
        &[],
    )
    .expect("stale rejection renders in status");
    assert_eq!(rejected.reason_code, RemoteAttemptReasonCode::StaleReportRejected);
    assert_eq!(status.attempt_reason_codes[0], RemoteAttemptReasonCode::StaleReportRejected);
    assert_eq!(restarted, completed);
    let durable = load_coordinator_state(temp.path()).expect("completed attempt reloads");
    assert_eq!(durable.jobs[&job_id].current_attempt.as_ref().unwrap().phase, RemoteAttemptPhase::Completed);
    assert_eq!(
        durable.jobs[&job_id].last_attempt_reason_code,
        Some(RemoteAttemptReasonCode::CurrentAttemptCompleted)
    );
}

#[test]
fn terminal_output_import_failure_survives_restart_and_cannot_be_overridden_by_retry_claim() {
    let temp = tempfile::tempdir().expect("terminal output state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id,
        attempt_id,
        fence_generation,
        ..
    } = dispatch
    else {
        panic!("fixture request must dispatch");
    };
    let binding = RemoteProductionAttemptBinding {
        job_id: job_id.clone(),
        attempt_id,
        fence_generation,
    };
    start_remote_production_attempt_if_queued(&mut state, &binding, TEST_ATTEMPT_NOW_UNIX_S)
        .expect("fenced attempt starts");
    let ready =
        fixture_attempt_report(&state, &job_id, "terminal-import-result", RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        });
    apply_fixture_attempt_report(&mut state, &ready);
    assert_eq!(state.jobs[&job_id].current_attempt.as_ref().unwrap().phase, RemoteAttemptPhase::FinishedUndelivered,);

    fail_remote_production_attempt_terminal(&mut state, &binding, TEST_ATTEMPT_NOW_UNIX_S.saturating_add(1))
        .expect("partial store failure terminalizes its exact attempt");
    let mut restarted = load_coordinator_state(temp.path()).expect("failure class survives coordinator restart");
    let failed = &restarted.jobs[&job_id];
    assert_eq!(failed.current_attempt.as_ref().unwrap().phase, RemoteAttemptPhase::Failed);
    assert_eq!(failed.last_attempt_failure_class, Some(RemoteAttemptFailureClass::Terminal));
    assert_eq!(failed.last_attempt_reason_code, Some(RemoteAttemptReasonCode::CurrentAttemptApplied));
    assert!(!failed.result_available);
    let terminal = restarted.clone();
    let proposed_retry = reassign_coordinator_attempt(
        &mut restarted,
        &job_id,
        "builder-1",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("a rejected retry is a decision, not a state mutation");
    assert!(matches!(
        proposed_retry,
        RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "retry-failure-terminal"
    ));
    let repeated_request = admit_fixture_dispatch(&mut restarted, &request).expect("same build consults terminal job");
    assert!(matches!(repeated_request, RemoteCoordinatorDispatchDecision::Reject { .. }));
    assert_eq!(restarted, terminal);
}

fn reject_all_superseded_report_kinds(state: &mut RemoteCoordinatorState, superseded: &RemoteAttemptState) {
    let payloads = [
        RemoteAttemptReportPayload::Start,
        RemoteAttemptReportPayload::Heartbeat {
            observed_unix_s: TEST_HEARTBEAT_OBSERVED_UNIX_S,
        },
        RemoteAttemptReportPayload::LogAppend {
            cursor: TEST_LOG_CURSOR,
            bytes: "late log".to_string(),
        },
        RemoteAttemptReportPayload::TransferCheckpoint {
            checkpoint: TEST_TRANSFER_CHECKPOINT,
            transferred_bytes: TEST_TRANSFERRED_BYTES,
        },
        RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        },
        RemoteAttemptReportPayload::Failure {
            failure_class: RemoteAttemptFailureClass::Retryable,
            reason_code: RemoteAttemptReasonCode::RetryAllowed,
        },
        RemoteAttemptReportPayload::Completion {
            output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
        },
    ];
    for (event_index, payload) in payloads.into_iter().enumerate() {
        let before = state.clone();
        let event_id = format!("superseded-event-{event_index}");
        let report = fixture_report_for_attempt(superseded, &event_id, payload);
        let result = apply_fixture_attempt_report(state, &report);
        assert_eq!(result.reason_code, RemoteAttemptReasonCode::StaleReportRejected);
        assert!(!result.output_admission_allowed);
        assert_eq!(state, &before);
    }
}

#[test]
fn coordinator_unconfigured_persistence_exposes_no_assignment_or_claim() {
    let mut state = RemoteCoordinatorState {
        allow_volatile_test_state: false,
        ..RemoteCoordinatorState::default()
    };
    let worker = fixture_worker_registration();
    state.workers.insert(worker.endpoint_id.clone(), worker);
    let request = fixture_coordinator_request();
    let before = state.clone();
    let error = admit_fixture_dispatch(&mut state, &request).expect_err("missing persistence rejects dispatch");

    assert_eq!(error, RemoteAttemptReasonCode::PersistenceUnconfigured.as_str());
    assert_eq!(state, before);
    assert!(state.jobs.is_empty());
    assert!(state.live_output_claims.is_empty());
}

#[test]
fn coordinator_persistence_failure_exposes_no_assignment_or_claim() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let blocked_state_path = temp.path().join("not-a-directory");
    fs::write(&blocked_state_path, "blocked").expect("blocking file writes");
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("in-memory worker registers");
    state.state_dir = Some(blocked_state_path);
    let request = fixture_coordinator_request();
    let before = state.clone();
    let error = admit_fixture_dispatch(&mut state, &request).expect_err("failed persistence rejects dispatch");

    assert!(error.starts_with(RemoteAttemptReasonCode::PersistenceFailed.as_str()));
    assert_eq!(state, before);
    assert!(state.jobs.is_empty());
    assert!(state.live_output_claims.is_empty());
}

#[test]
fn coordinator_load_migrates_legacy_unfenced_result_fail_closed() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let job_id = "legacy-job";
    let legacy = serde_json::json!({
        "workers": {},
        "jobs": {
            (job_id): {
                "job_id": job_id,
                "normalized_build_key": "a".repeat(BLAKE3_HEX_LENGTH_CHARS),
                "assigned_worker_endpoint_id": "legacy-worker",
                "phase": "finished",
                "live_output_claims": ["legacy-output"],
                "result_available": true,
                "lost_phase": null,
                "log_start_cursor": 0,
                "log_next_cursor": 0,
                "short_error": null
            }
        },
        "live_output_claims": { "legacy-output": "a".repeat(BLAKE3_HEX_LENGTH_CHARS) },
        "logs": {
            (job_id): [{
                "cursor": 7,
                "bytes": "legacy diagnostic bytes",
                "event_id": null,
                "payload_digest": null
            }]
        }
    });
    fs::write(
        coordinator_state_path(temp.path()),
        serde_json::to_vec_pretty(&legacy).expect("legacy state renders"),
    )
    .expect("legacy state writes");
    let state = load_coordinator_state(temp.path()).expect("legacy state migrates");
    let job_id = RemoteJobId::new(job_id).expect("legacy job id");
    let job = &state.jobs[&job_id];
    let persisted = fs::read_to_string(coordinator_state_path(temp.path())).expect("migration persists");

    assert_eq!(job.phase, RemoteCoordinatorJobPhase::Lost);
    assert!(!job.result_available);
    assert!(job.current_attempt.is_none());
    assert_eq!(job.last_attempt_reason_code, Some(RemoteAttemptReasonCode::LegacyStateRejected));
    let migration = state.legacy_log_migration.as_ref().expect("legacy logs receive a bounded non-claim summary");
    let persisted_json: serde_json::Value = serde_json::from_str(&persisted).expect("migrated state parses");
    assert!(state.live_output_claims.is_empty());
    assert!(persisted.contains("legacy-state-rejected"));
    assert_eq!(migration.legacy_job_count, 1);
    assert_eq!(migration.legacy_chunk_count, 1);
    assert_eq!(migration.classification, LEGACY_LOG_MIGRATION_CLASSIFICATION);
    assert_eq!(migration.non_claim, LEGACY_LOG_MIGRATION_NON_CLAIM);
    assert!(persisted_json.get("logs").is_none());
    assert!(job.immutable_log.is_none());
}

#[test]
fn coordinator_load_of_unlogged_attempt_keeps_the_persisted_revision() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let dispatch = admit_fixture_dispatch(&mut state, &fixture_coordinator_request()).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let persisted = fs::read(coordinator_state_path(temp.path())).expect("dispatched state persists");

    let loaded = load_coordinator_state(temp.path()).expect("reader loads the dispatched state");

    assert!(loaded.jobs[&job_id].immutable_log.is_some(), "the empty attempt-log summary is derived");
    assert_eq!(fs::read(coordinator_state_path(temp.path())).expect("state after read"), persisted);
    assert_eq!(loaded.persistence_revision.get(), state.persistence_revision.get());
    save_coordinator_state(temp.path(), &state).expect("the writer holding the read revision still commits");
}

#[test]
fn coordinator_load_rejects_corrupt_fenced_projection_fail_closed() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let mut encoded = serde_json::to_value(&state).expect("coordinator state serializes");
    let encoded_job = encoded["jobs"]
        .as_object_mut()
        .and_then(|jobs| jobs.values_mut().next())
        .expect("encoded job exists");
    encoded_job["current_attempt"]["fence_generation"] = serde_json::Value::from(0_u64);
    fs::write(
        coordinator_state_path(temp.path()),
        serde_json::to_vec_pretty(&encoded).expect("corrupt state renders"),
    )
    .expect("corrupt state writes");
    let loaded = load_coordinator_state(temp.path()).expect("corrupt state fails closed");
    let job = &loaded.jobs[&job_id];

    assert_eq!(job.phase, RemoteCoordinatorJobPhase::Lost);
    assert!(job.current_attempt.is_none());
    assert_eq!(job.last_attempt_reason_code, Some(RemoteAttemptReasonCode::DurableStateInvalid));
    assert!(!job.result_available);
}

#[test]
fn coordinator_load_rejects_legacy_attempt_without_assignment_nonce() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let mut encoded = serde_json::to_value(&state).unwrap();
    let encoded_job = encoded["jobs"].as_object_mut().unwrap().values_mut().next().unwrap();
    encoded_job["current_attempt"].as_object_mut().unwrap().remove("assignment_nonce");
    fs::write(coordinator_state_path(temp.path()), serde_json::to_vec_pretty(&encoded).unwrap()).unwrap();

    let loaded = load_coordinator_state(temp.path()).expect("legacy attempt fails closed");
    let job = &loaded.jobs[&job_id];

    assert_eq!(job.phase, RemoteCoordinatorJobPhase::Lost);
    assert!(job.current_attempt.is_none());
    assert_eq!(job.last_attempt_reason_code, Some(RemoteAttemptReasonCode::DurableStateInvalid));
}

#[test]
fn coordinator_load_rejects_attempt_id_not_derived_from_durable_nonce() {
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();
    let request = fixture_coordinator_request();
    let dispatch = admit_fixture_dispatch(&mut state, &request).unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let mut encoded = serde_json::to_value(&state).unwrap();
    let encoded_job = encoded["jobs"].as_object_mut().unwrap().values_mut().next().unwrap();
    encoded_job["current_attempt"]["assignment_nonce"] =
        serde_json::Value::String(fixture_assignment_nonce("tampered-nonce").as_str().to_string());
    fs::write(coordinator_state_path(temp.path()), serde_json::to_vec_pretty(&encoded).unwrap()).unwrap();

    let loaded = load_coordinator_state(temp.path()).expect("mismatched attempt derivation fails closed");
    let job = &loaded.jobs[&job_id];

    assert_eq!(job.phase, RemoteCoordinatorJobPhase::Lost);
    assert!(job.current_attempt.is_none());
    assert_eq!(job.last_attempt_reason_code, Some(RemoteAttemptReasonCode::DurableStateInvalid));
}

#[test]
fn coordinator_rejects_untrusted_worker_key_without_using_coordinator_as_trust_root() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let mut request = fixture_coordinator_request();
    request.trusted_output_keys = vec!["other-key".to_string()];
    let decision = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("untrusted-plan"))
        .expect("untrusted worker plans terminally");

    assert!(
        matches!(decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "output-trust-mismatch")
    );
    assert_eq!(
        worker_satisfies_request(state.workers.get("builder-1").unwrap(), &request),
        Err("output-trust-mismatch".to_string())
    );
}

#[test]
fn coordinator_rejects_conflicting_live_output_claim_instead_of_deduping() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    admit_fixture_dispatch(&mut state, &request).expect("first request dispatches");
    let mut conflict = fixture_coordinator_request();
    conflict.request.payload = RemoteConcreteBuildPayload::Action {
        action_id: "action-2".to_string(),
        spec_json: fixture_action_spec_json("action-2"),
    };
    let decision = plan_coordinator_dispatch(&state, &conflict, &fixture_assignment_nonce("conflict-plan"))
        .expect("conflict plans");

    assert!(
        matches!(decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "live-output-claim-conflict")
    );
}

#[test]
fn coordinator_rejects_capability_store_prefix_resource_and_upload_mismatches() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");

    let mut feature_mismatch = fixture_coordinator_request();
    feature_mismatch.required_features = vec!["gpu".to_string()];
    let feature_decision =
        plan_coordinator_dispatch(&state, &feature_mismatch, &fixture_assignment_nonce("feature-plan"))
            .expect("feature mismatch plans");
    assert!(
        matches!(feature_decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "remote-worker-feature-mismatch")
    );

    let mut prefix_state = RemoteCoordinatorState::default();
    let mut prefix_worker = fixture_worker_registration();
    prefix_worker.logical_store_prefixes = vec!["/nix/store".to_string()];
    apply_worker_registration(&mut prefix_state, prefix_worker).expect("prefix worker registers");
    let store_prefix_mismatch = fixture_coordinator_request();
    let store_decision =
        plan_coordinator_dispatch(&prefix_state, &store_prefix_mismatch, &fixture_assignment_nonce("store-plan"))
            .expect("store mismatch plans");
    assert!(
        matches!(store_decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "remote-worker-store-prefix-mismatch")
    );

    let first = fixture_coordinator_request();
    admit_fixture_dispatch(&mut state, &first).expect("first request dispatches");
    let mut second = fixture_coordinator_request();
    second.request.payload = RemoteConcreteBuildPayload::Action {
        action_id: "action-2".to_string(),
        spec_json: fixture_action_spec_json("action-2"),
    };
    second.live_output_claims = vec!["claim-second".to_string()];
    let resource_decision = plan_coordinator_dispatch(&state, &second, &fixture_assignment_nonce("resource-plan"))
        .expect("resource mismatch plans");
    assert!(
        matches!(resource_decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "worker-concurrency-limit")
    );

    let mut oversized_upload = fixture_coordinator_request();
    oversized_upload.request.upload_bytes = MAX_REMOTE_UPLOAD_BYTES.saturating_add(1);
    let upload_error = validate_coordinator_build_request(&oversized_upload).expect_err("oversized upload rejected");
    assert_eq!(upload_error, "remote-coordinator-upload-byte-limit-exceeded");
}

#[test]
fn coordinator_immutable_log_restarts_replays_and_retains_bounded_segments() {
    const APPEND_COUNT: u64 = 4;
    const RETAINED_COUNT: usize = 2;
    const RETAINED_BYTES: u64 = 64;
    let temp = tempfile::tempdir().expect("temp state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let dispatch = admit_fixture_dispatch(&mut state, &fixture_coordinator_request()).expect("request dispatches");
    let RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } = dispatch else {
        panic!("fixture request must dispatch");
    };
    let start = fixture_attempt_report(&state, &job_id, "immutable-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let retention = RemoteLogRetentionPolicy {
        max_chunks: RETAINED_COUNT,
        max_bytes: RETAINED_BYTES,
    };
    for cursor in 0..APPEND_COUNT {
        let report = fixture_attempt_report(
            &state,
            &job_id,
            &format!("immutable-log-{cursor}"),
            RemoteAttemptReportPayload::LogAppend {
                cursor,
                bytes: format!("line-{cursor}"),
            },
        );
        let applied = apply_coordinator_attempt_report(
            &mut state,
            &report,
            RemoteAttemptAuthorizationFacts {
                worker_authorized: true,
                output_admission_authorized: true,
            },
            retention,
        )
        .expect("immutable log report applies");
        assert_eq!(applied.disposition, RemoteAttemptApplyDisposition::Applied);
    }
    let restarted = load_coordinator_state(temp.path()).expect("coordinator and immutable log restart");
    let summary = restarted.jobs[&job_id].immutable_log.as_ref().expect("immutable log summary persists");
    let replay = replay_coordinator_attempt_log(&restarted, &job_id, RemoteAttemptLogReplayRequest {
        from_cursor: summary.retained_start_cursor,
        record_count_max: u32::try_from(RETAINED_COUNT).unwrap(),
        payload_bytes_max: RETAINED_BYTES,
    })
    .expect("retained immutable log replays");

    assert_eq!(summary.next_cursor, APPEND_COUNT);
    assert_eq!(summary.retained_start_cursor, APPEND_COUNT - u64::try_from(RETAINED_COUNT).unwrap());
    assert_eq!(summary.retained_record_count, u32::try_from(RETAINED_COUNT).unwrap());
    assert!(summary.truncated);
    assert!(summary.truncation_anchor_blake3.is_some());
    assert_eq!(replay.records.len(), RETAINED_COUNT);
    assert_eq!(replay.next_cursor, APPEND_COUNT);
    assert!(!replay.has_more);
}

#[test]
fn coordinator_replay_rejects_sequence_cursor_previous_digest_event_and_payload_tamper() {
    let digest = "b".repeat(BLAKE3_HEX_LENGTH_CHARS);
    assert_persisted_segment_tamper_rejected(|value| {
        value["records"][0]["sequence"] = serde_json::Value::from(1_u64);
    });
    assert_persisted_segment_tamper_rejected(|value| {
        value["records"][0]["cursor"] = serde_json::Value::from(1_u64);
    });
    assert_persisted_segment_tamper_rejected(|value| {
        value["records"][0]["previous_record_blake3"] = serde_json::Value::String(digest);
    });
    assert_persisted_segment_tamper_rejected(|value| {
        value["records"][0]["event_id"] = serde_json::Value::String("changed-event".to_string());
    });
    assert_persisted_segment_tamper_rejected(|value| {
        value["records"][0]["payload"] = serde_json::json!([116, 97, 109, 112, 101, 114]);
    });
}

#[test]
fn coordinator_replay_rejects_tampered_anchor_and_after_head_cursor_without_state_mutation() {
    const RETAINED_CHUNKS: usize = 2;
    const RETAINED_BYTES: u64 = 128;
    let retention = RemoteLogRetentionPolicy {
        max_chunks: RETAINED_CHUNKS,
        max_bytes: RETAINED_BYTES,
    };
    let (temp, state, job_id) = persisted_log_fixture(&["one", "two", "three"], retention);
    let summary = state.jobs[&job_id].immutable_log.as_ref().expect("log summary exists");
    let anchor_digest = summary.truncation_anchor_blake3.as_ref().expect("retention anchor exists");
    let anchor_path =
        crate::remote_attempt_log_store::remote_attempt_log_anchor_path(temp.path(), &summary.scope, anchor_digest);
    let state_before = state.clone();
    let control_before = fs::read(coordinator_state_path(temp.path())).unwrap();
    let after_head = replay_coordinator_attempt_log(&state, &job_id, RemoteAttemptLogReplayRequest {
        from_cursor: summary.next_cursor.checked_add(1).unwrap(),
        record_count_max: u32::try_from(RETAINED_CHUNKS).unwrap(),
        payload_bytes_max: RETAINED_BYTES,
    })
    .expect_err("after-head cursor fails closed");
    fs::write(&anchor_path, b"{}").unwrap();
    let anchor_error = replay_coordinator_attempt_log(&state, &job_id, RemoteAttemptLogReplayRequest {
        from_cursor: summary.retained_start_cursor,
        record_count_max: u32::try_from(RETAINED_CHUNKS).unwrap(),
        payload_bytes_max: RETAINED_BYTES,
    })
    .expect_err("tampered anchor fails closed");

    assert_eq!(after_head, RemoteAttemptLogReasonCode::CursorAfterHead.as_str());
    assert!(anchor_error.contains("anchor-parse-failed") || anchor_error.contains("anchor-content-mismatch"));
    assert_eq!(state, state_before);
    assert_eq!(fs::read(coordinator_state_path(temp.path())).unwrap(), control_before);
}

#[test]
fn stale_fence_log_append_never_touches_superseded_attempt_manifest() {
    let (temp, mut state, job_id) = persisted_log_fixture(&["current"], RemoteLogRetentionPolicy::default());
    register_second_fixture_worker(&mut state);
    let superseded = state.jobs[&job_id].current_attempt.as_ref().unwrap().clone();
    let old_scope = state.jobs[&job_id].immutable_log.as_ref().unwrap().scope.clone();
    let manifest_path = crate::remote_attempt_log_store::remote_attempt_log_manifest_path(temp.path(), &old_scope);
    let manifest_before = fs::read(&manifest_path).unwrap();
    reassign_coordinator_attempt(
        &mut state,
        &job_id,
        "builder-2",
        RemoteAttemptFailureClass::Retryable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("replacement attempt persists");
    let stale = fixture_report_for_attempt(&superseded, "stale-fence-log", RemoteAttemptReportPayload::LogAppend {
        cursor: 1,
        bytes: "must-not-append".to_string(),
    });
    let state_before = state.clone();
    let control_before = fs::read(coordinator_state_path(temp.path())).unwrap();
    let rejected = apply_fixture_attempt_report(&mut state, &stale);
    let telemetry = record_remote_production_telemetry(
        &RemoteTelemetryBuffer::default(),
        RemoteProductionTelemetryFact::StaleFenceRejected,
        RemoteTelemetryPolicy::default(),
    );
    let rejected_binding = RemoteProductionAttemptBinding {
        job_id: superseded.job_id.clone(),
        attempt_id: superseded.attempt_id.clone(),
        fence_generation: superseded.fence_generation,
    };
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        "stale-fence-log",
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &rejected_binding.job_id,
            attempt_id: &rejected_binding.attempt_id,
            fence_generation: rejected_binding.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::FailureObservability,
    )
    .unwrap();
    let diagnostic = append_remote_rejected_production_observability_log(
        &mut session,
        "stale-fence-log",
        temp.path(),
        &rejected_binding,
        &telemetry,
    )
    .expect("stale-fence rejection diagnostic persists separately");

    assert_eq!(rejected.disposition, RemoteAttemptApplyDisposition::Rejected);
    assert_eq!(rejected.reason_code, RemoteAttemptReasonCode::StaleReportRejected);
    assert_eq!(telemetry.events[0].retry, RemoteTelemetryRetryClass::StaleFence);
    assert_eq!(telemetry.events[0].reason, RemoteTelemetryReasonClass::FenceRejected);
    assert_ne!(diagnostic.scope, old_scope);
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(fs::read(coordinator_state_path(temp.path())).unwrap(), control_before);
    assert_eq!(state, state_before);
}

#[test]
fn worker_transfer_fence_ignores_unknown_jobs_but_rejects_known_mismatches() {
    let temp = tempfile::tempdir().unwrap();
    let unknown = RemoteProductionAttemptBinding {
        job_id: RemoteJobId::new("unknown-job").unwrap(),
        attempt_id: RemoteAttemptId::new("unknown-attempt").unwrap(),
        fence_generation: RemoteFenceGeneration::INITIAL,
    };
    validate_current_production_attempt_if_known(temp.path(), &unknown)
        .expect("an unknown job is not a local worker fence");

    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let current = state
        .jobs
        .values()
        .next()
        .and_then(|job| job.current_attempt.clone())
        .expect("dispatched job has an attempt");
    save_coordinator_state(temp.path(), &state).expect("coordinator state persists");

    let known = RemoteProductionAttemptBinding {
        job_id: current.job_id.clone(),
        attempt_id: current.attempt_id.clone(),
        fence_generation: current.fence_generation,
    };
    validate_current_production_attempt_if_known(temp.path(), &known).expect("current attempt passes");
    let stale = RemoteProductionAttemptBinding {
        attempt_id: RemoteAttemptId::new("stale-attempt").unwrap(),
        ..known
    };
    assert!(
        validate_current_production_attempt_if_known(temp.path(), &stale).is_err(),
        "a known job with a different attempt is still fenced"
    );
}

#[test]
fn coordinator_status_redacts_ticket_secrets_and_splits_phases() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("worker registers");
    let request = fixture_coordinator_request();
    admit_fixture_dispatch(&mut state, &request).expect("request dispatches");
    let ticket = fixture_ticket();
    let snapshot = coordinator_status_snapshot("coordinator-1", 1, &state, &[], std::slice::from_ref(&ticket))
        .expect("status snapshot renders");
    let rendered = serde_json::to_string(&snapshot).expect("status serializes");

    assert_eq!(snapshot.worker_count, 1);
    assert_eq!(snapshot.workers[0].output_signing_key_count, 1);
    assert_eq!(snapshot.queued_jobs.len(), 1);
    assert!(snapshot.queued_jobs[0].attempt_id.is_some());
    assert_eq!(snapshot.queued_jobs[0].fence_generation, Some(RemoteFenceGeneration::INITIAL));
    assert_eq!(snapshot.log_cursors.len(), 1);
    assert!(snapshot.active_jobs.is_empty());
    assert_eq!(snapshot.tickets[0].verifier_key_id, "ticket-key-1");
    assert!(!rendered.contains("\"secret\""));
    assert!(!rendered.contains("\"verifier\""));
    assert!(!rendered.contains(fixture_ticket_token()));
}

#[test]
fn coordinator_status_bounds_failure_text_and_log_cursors() {
    let request = fixture_coordinator_request();
    let normalized_key = normalized_remote_build_key(&request).expect("request key");
    let mut state = RemoteCoordinatorState::default();
    let job_id = RemoteJobId::new("lost-job").expect("fixture job id");
    state.jobs.insert(job_id.clone(), RemoteCoordinatorJobSummary {
        job_id: job_id.clone(),
        normalized_build_key: normalized_key,
        assigned_worker_endpoint_id: Some("worker-secret".to_string()),
        phase: RemoteCoordinatorJobPhase::Lost,
        live_output_claims: Vec::new(),
        result_available: false,
        lost_phase: Some(RemoteFailurePhase::TransportSetup),
        immutable_log: Some(fixture_log_control_summary(7, 9, true)),
        observability_health: None,
        failure_debug: Some(RemoteFailureDebugStatus {
            bundle_ref: format!("remote-failure-debug:{}", "a".repeat(BLAKE3_HEX_LENGTH_CHARS)),
            capture_outcome_code: "metadata-only".to_string(),
            cleanup_status_code: "cleanup-complete".to_string(),
            immutable_log_available: true,
            non_claim: crunch_build::distributed::REMOTE_FAILURE_DEBUG_NON_CLAIM.to_string(),
            worker_bundle_ref: None,
            replay_attempt_identity: None,
            replay_comparison_class: None,
        }),
        short_error: Some(format!("diagnostic\u{0007}{}", "x".repeat(MAX_REMOTE_STATUS_DIAGNOSTIC_BYTES))),
        current_attempt: None,
        transfer_checkpoint: None,
        transferred_bytes: 0,
        output_admission_completed: false,
        last_attempt_reason_code: Some(RemoteAttemptReasonCode::LegacyStateRejected),
        last_attempt_failure_class: None,
        resource_requirements: None,
        resource_lease_id_blake3: None,
        resource_fit: None,
        locality: None,
    });
    let snapshot = coordinator_status_snapshot("coordinator-1", 1, &state, &[], &[]).expect("status snapshot renders");
    let rendered = serde_json::to_string(&snapshot).expect("status serializes");

    assert_eq!(snapshot.recent_failures.len(), 1);
    assert_eq!(snapshot.recent_failures[0].lost_phase, Some(RemoteFailurePhase::TransportSetup));
    assert_eq!(snapshot.log_cursors[0].retained_start_cursor, 7);
    assert_eq!(snapshot.log_cursors[0].next_cursor, 9);
    assert!(snapshot.log_cursors[0].truncated);
    assert!(snapshot.recent_failures[0].short_error.as_ref().unwrap().contains("<truncated>"));
    assert_eq!(snapshot.recent_failures[0].failure_debug.as_ref().unwrap().capture_outcome_code, "metadata-only");
    assert!(snapshot.recent_jobs[0].failure_debug.is_some());
    assert!(!rendered.contains('\u{0007}'));
    assert!(!rendered.contains("/home/"));
    assert_eq!(bounded_untrusted_text("authorization bearer SHOULD_NOT_LEAK"), SECRET_REDACTION);
}

#[test]
fn remote_build_observability_report_names_route_transfer_trust_and_attestation() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("remote output admits");
    let import_report = RemoteOutputImportReport {
        request_id: admission.request_id.clone(),
        store_prefix: admission.store_prefix.clone(),
        outputs: vec![RemoteImportedOutput {
            name: "out".to_string(),
            logical_path: "/mantle/store/imported-out".to_string(),
            path_info_signing_key_id: "builder-key".to_string(),
            artifact_attestation_digest_blake3: "a".repeat(BLAKE3_HEX_LENGTH_CHARS),
            artifact_attestation_path: "/state/attestations/artifacts/imported.json".to_string(),
        }],
        transfer: admission.transfer.clone(),
    };
    const OBSERVABILITY_UPLOAD_BYTES: u64 = 7;
    let upload_summary = RemoteInputUploadPrivacySummary {
        store_objects: 1,
        source_objects: 0,
        proof_objects: 0,
        secret_descriptor_objects: 0,
        total_objects: 1,
        total_bytes: OBSERVABILITY_UPLOAD_BYTES,
    };
    let report = remote_build_observability_report(
        "p2p-remote-builder",
        &["local-preflight-failed".to_string()],
        Some("builder-1"),
        &[RemoteAttemptReasonCode::StaleReportRejected],
        upload_summary,
        None,
        None,
        &admission,
        &import_report,
        &[REMOTE_SESSION_NON_CLAIM.to_string()],
    )
    .expect("observability report builds");

    assert_eq!(report.selected_route, "p2p-remote-builder");
    assert_eq!(report.endpoint_id.as_deref(), Some("builder-1"));
    assert_eq!(report.attempt_reason_codes, vec!["stale-report-rejected".to_string()]);
    assert_eq!(report.transfer.mode, RemoteTransferMode::Delta);
    assert_eq!(report.trust_basis.key_id, "builder-key");
    assert_eq!(
        report.outputs[0].artifact_attestation_path.as_deref(),
        Some("/state/attestations/artifacts/imported.json")
    );
    assert!(report.non_claims.iter().any(|claim| claim.contains("protocol control flow only")));
}

#[test]
fn remote_build_observability_rejects_mismatched_import_claims() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let response = fixture_builder_response(&client);
    let admission =
        validate_remote_builder_response_output_import(&client.request, &client.trusted_output_keys, &response)
            .expect("remote output admits");
    let import_report = RemoteOutputImportReport {
        request_id: "other-request".to_string(),
        store_prefix: admission.store_prefix.clone(),
        outputs: Vec::new(),
        transfer: admission.transfer.clone(),
    };
    let upload_summary = RemoteInputUploadPrivacySummary {
        store_objects: 0,
        source_objects: 0,
        proof_objects: 0,
        secret_descriptor_objects: 0,
        total_objects: 0,
        total_bytes: 0,
    };
    let err = remote_build_observability_report(
        "p2p-remote-builder",
        &[],
        None,
        &[],
        upload_summary,
        None,
        None,
        &admission,
        &import_report,
        &[],
    )
    .expect_err("mismatched import report rejected");

    assert_eq!(err, "remote-observability-request-id-mismatch");
}

#[tokio::test]
async fn operator_remote_build_e2e_rail_composes_route_stdio_input_admission_and_reports() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = remote_import_store(temp.path()).await;
    let builder = fixture_loopback_builder();
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let route_plan = fixture_remote_operator_route_plan(&client);
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let mut state = RemoteTicketState::default();
    state.tickets.insert("ticket-1".to_string(), fixture_ticket());
    let request_frames = encode_frame_stream(&remote_client_request_frames(&client));
    let response = plan_stdio_remote_once_from_state_with_executor(
        std::io::Cursor::new(request_frames),
        &builder,
        &mut state,
        client.transfer_capabilities,
        &executor,
    )
    .expect("operator rail remote response plans");
    let mut stdout = Vec::new();
    write_remote_response_frames(&mut stdout, &response).expect("response frames serialize");
    let child_output = RemoteStdioChildOutput {
        stdout,
        stderr: b"remote fixture log\n".to_vec(),
        status_success: true,
    };
    let transcript = validate_stdio_child_output(&child_output).expect("stdio transcript validates");
    let admission =
        validate_remote_builder_frames_output_import(&client.request, &client.trusted_output_keys, &transcript.frames)
            .expect("operator rail remote output admits");
    let import_report = import_admitted_remote_outputs(
        &mut store,
        &client.request,
        &admission,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .expect("operator rail remote output imports");
    let upload_summary = plan_remote_input_upload_privacy_summary(
        &client.uploaded_input_refs,
        &client.request.source_input_refs,
        &[],
        &RemoteInputUploadPrivacyPolicy::default(),
    )
    .expect("operator rail upload summary plans");
    let status = fixture_remote_operator_status(&client);
    let report = remote_operator_e2e_rail_report(
        &route_plan,
        &transcript,
        upload_summary,
        &admission,
        &import_report,
        status,
        &[REMOTE_SESSION_NON_CLAIM.to_string()],
    )
    .expect("operator rail report builds");
    let rendered = serde_json::to_string(&report).expect("operator rail report serializes");

    assert_eq!(report.schema, REMOTE_OPERATOR_E2E_RAIL_SCHEMA);
    assert_eq!(report.selected_route, "p2p-remote-builder");
    assert_eq!(report.selected_reason_code, "builder-capability-and-output-trust-match");
    assert_eq!(report.phases.handshake, REMOTE_E2E_HANDSHAKE_COMPLETE_PHASE);
    assert_eq!(report.phases.execution, REMOTE_E2E_EXECUTION_COMPLETE_PHASE);
    assert_eq!(report.upload_summary.store_objects, 1);
    assert_eq!(report.transfer.mode, RemoteTransferMode::Delta);
    assert_eq!(report.trust_basis.key_id, "builder-key");
    assert_eq!(report.artifact_attestation_paths.len(), 1);
    assert_eq!(report.status.worker_count, 1);
    assert_eq!(report.build_report.outputs.len(), 1);
    assert!(report.non_claims.iter().any(|claim| claim.contains("fixture composition only")));
    assert!(rendered.contains("remote-execution-complete"));
    assert!(!rendered.contains("secret-1"));
    assert!(!rendered.contains("private-key"));
}

#[test]
fn operator_remote_build_e2e_rail_rejects_cross_seam_failures() {
    let client = fixture_loopback_client(vec!["input-a".to_string()], vec!["other-key".to_string()]);
    let response = fixture_builder_response(&client);
    let child_output = RemoteStdioChildOutput {
        stdout: encode_frame_stream(&response.response_frames).to_vec(),
        stderr: Vec::new(),
        status_success: true,
    };
    let untrusted = validate_stdio_child_exchange_output(&client.request, &client.trusted_output_keys, &child_output)
        .expect_err("missing output trust fails before import");
    assert_eq!(untrusted.phase, RemoteFailurePhase::OutputImport);
    assert_eq!(untrusted.reason, "untrusted-output-key");

    let route = fixture_remote_operator_route_plan_without_output_trust(&client);
    assert_eq!(route.selected_route, crate::realization_routing::RouteClass::PreflightError);
    assert!(route.rejected_routes.iter().any(|rejection| rejection.reason_code == "output-trust-missing"));

    let polluted = validate_stdio_child_output(&RemoteStdioChildOutput {
        stdout: b"human stdout should fail framing\n".to_vec(),
        stderr: Vec::new(),
        status_success: true,
    })
    .expect_err("unframed stdout fails protocol validation");
    assert_eq!(polluted.phase, RemoteFailurePhase::RequestValidation);

    let source_ref = "/mantle/store/dddddddddddddddddddddddddddddddd-source";
    let record = ready_source_record(source_ref);
    let stale = validate_remote_source_upload_record(&record, "/mantle/store", source_ref, Some("stale-digest"))
        .expect_err("stale source state is rejected");
    assert_eq!(stale, "remote-input-source-digest-stale");

    let secret_ref = format!("{REMOTE_UPLOAD_SECRET_DESCRIPTOR_PREFIX}signing-key");
    let privacy = plan_remote_input_upload_privacy_summary(
        std::slice::from_ref(&secret_ref),
        &[],
        &[],
        &RemoteInputUploadPrivacyPolicy::default(),
    )
    .expect_err("secret descriptor upload is rejected");
    assert_eq!(privacy, "remote-input-upload-class-disallowed");

    let fallback = crunch_build::distributed::classify_remote_build_service_failure(
        crunch_build::distributed::RemoteBuildFallbackPolicy::Never,
        RemoteFailurePhase::OutputImport.as_status_label(),
        "untrusted-output-key",
    );
    assert!(matches!(fallback, crunch_build::distributed::RemoteFailureDecision::ReturnFailure(_)));
}

#[test]
fn coordinator_lost_restart_state_reports_phase_and_session_guards_backoff() {
    let request = fixture_coordinator_request();
    let normalized_key = normalized_remote_build_key(&request).expect("request key");
    let mut state = RemoteCoordinatorState::default();
    let job_id = RemoteJobId::new("lost-job").expect("fixture job id");
    state.jobs.insert(job_id.clone(), RemoteCoordinatorJobSummary {
        job_id,
        normalized_build_key: normalized_key,
        assigned_worker_endpoint_id: None,
        phase: RemoteCoordinatorJobPhase::Lost,
        live_output_claims: Vec::new(),
        result_available: false,
        lost_phase: Some(RemoteFailurePhase::BuildExecution),
        immutable_log: None,
        observability_health: None,
        failure_debug: None,
        short_error: Some("worker restart lost job".to_string()),
        current_attempt: None,
        transfer_checkpoint: None,
        transferred_bytes: 0,
        output_admission_completed: false,
        last_attempt_reason_code: None,
        last_attempt_failure_class: None,
        resource_requirements: None,
        resource_lease_id_blake3: None,
        resource_fit: None,
        locality: None,
    });
    let decision =
        plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("lost-plan")).expect("lost job decision");

    assert!(
        matches!(decision, RemoteCoordinatorDispatchDecision::Reject { reason } if reason == "restart-state-unavailable-phase-build-execution")
    );
    assert_eq!(decide_remote_reconnect("session-a", "session-a", 0, 1), RemoteReconnectDecision::SameSession);
    assert_eq!(decide_remote_reconnect("session-a", "session-b", 1, 1), RemoteReconnectDecision::BackoffRequired);
    assert_eq!(decide_session_lease_release(RemoteCoordinatorJobPhase::Running), RemoteLeaseReleaseDecision::Retain);
    assert_eq!(
        decide_session_lease_release(RemoteCoordinatorJobPhase::Finished),
        RemoteLeaseReleaseDecision::Release
    );
}

struct PathInfoRemoteExecutor {
    path_info: PathInfo,
    artifact_attestation_digest_blake3: Option<String>,
    nar_payload: Option<Vec<u8>>,
}

impl RemoteBuildExecutor for PathInfoRemoteExecutor {
    fn execute(
        &self,
        _request: &ConcreteBuildRequest,
        plan: &RemoteExecutablePlan,
        _input_upload: &RemoteInputUpload,
    ) -> Result<RemoteExecutionOutcome, String> {
        let outputs = plan
            .expected_outputs
            .iter()
            .map(|expected| pathinfo_executor_output(plan, expected, self))
            .collect::<Result<Vec<_>, _>>()?;
        let output_digest_blake3 = remote_execution_outputs_digest(&outputs)?;
        let output_size_bytes = sum_remote_execution_output_sizes(&outputs)?;
        Ok(RemoteExecutionOutcome {
            request_id: plan.request_id.clone(),
            plan_digest_blake3: plan.plan_digest_blake3.clone(),
            output_digest_blake3,
            output_size_bytes,
            outputs,
        })
    }
}

fn pathinfo_executor_output(
    plan: &RemoteExecutablePlan,
    expected: &RemoteExpectedOutput,
    executor: &PathInfoRemoteExecutor,
) -> Result<RemoteExecutionOutput, String> {
    let artifact_attestation_digest_blake3 = match &executor.artifact_attestation_digest_blake3 {
        Some(digest) => digest.clone(),
        None => crunch_store::artifact_attestation_digest_for_pathinfo(
            &plan.store_prefix,
            &executor.path_info,
            &expected.name,
            None,
        )
        .map_err(|err| format!("test-artifact-attestation-digest-failed: {err}"))?
        .to_hex(),
    };
    Ok(RemoteExecutionOutput {
        name: expected.name.clone(),
        logical_path: expected
            .logical_path
            .clone()
            .unwrap_or_else(|| executor.path_info.store_path.to_absolute_path_with_prefix(&plan.store_prefix)),
        content_digest_blake3: blake3::hash(format!("pathinfo:{}", plan.plan_digest_blake3).as_bytes())
            .to_hex()
            .to_string(),
        size_bytes: executor.path_info.nar_size,
        artifact_attestation_digest_blake3,
        path_info: Some(executor.path_info.clone()),
        nar_payload: executor.nar_payload.clone(),
    })
}

struct FixedRemoteExecutor {
    output_size_bytes: u64,
    logical_path_override: Option<String>,
}

impl RemoteBuildExecutor for FixedRemoteExecutor {
    fn execute(
        &self,
        _request: &ConcreteBuildRequest,
        plan: &RemoteExecutablePlan,
        _input_upload: &RemoteInputUpload,
    ) -> Result<RemoteExecutionOutcome, String> {
        let outputs = plan
            .expected_outputs
            .iter()
            .map(|expected| fixed_executor_output(plan, expected, self))
            .collect::<Vec<_>>();
        let output_digest_blake3 = remote_execution_outputs_digest(&outputs)?;
        let output_size_bytes = sum_remote_execution_output_sizes(&outputs)?;
        Ok(RemoteExecutionOutcome {
            request_id: plan.request_id.clone(),
            plan_digest_blake3: plan.plan_digest_blake3.clone(),
            output_digest_blake3,
            output_size_bytes,
            outputs,
        })
    }
}

fn fixed_executor_output(
    plan: &RemoteExecutablePlan,
    expected: &RemoteExpectedOutput,
    executor: &FixedRemoteExecutor,
) -> RemoteExecutionOutput {
    let content_digest_blake3 = blake3::hash(format!("fixed:{}:{}", plan.plan_digest_blake3, expected.name).as_bytes())
        .to_hex()
        .to_string();
    let logical_path =
        executor.logical_path_override.clone().or_else(|| expected.logical_path.clone()).unwrap_or_else(|| {
            let store_hash = content_digest_blake3.get(..STORE_PATH_HASH_CHARS).unwrap_or(&content_digest_blake3);
            format!("{}/{}-{}", plan.store_prefix, store_hash, expected.name)
        });
    let artifact_attestation_digest_blake3 =
        blake3::hash(format!("fixed-artifact:{}:{}", content_digest_blake3, logical_path).as_bytes())
            .to_hex()
            .to_string();
    RemoteExecutionOutput {
        name: expected.name.clone(),
        logical_path,
        content_digest_blake3,
        size_bytes: executor.output_size_bytes,
        artifact_attestation_digest_blake3,
        path_info: None,
        nar_payload: None,
    }
}

fn encode_frame_stream(frames: &[RemoteFrame]) -> zeroize::Zeroizing<Vec<u8>> {
    let mut encoded = zeroize::Zeroizing::new(Vec::new());
    for frame in frames {
        let frame_bytes = encode_remote_frame(frame).expect("test frame encodes");
        encoded.extend_from_slice(&frame_bytes);
    }
    encoded
}

fn fixture_builder_response(client: &RemoteLoopbackClient) -> RemoteBuilderFrameResponse {
    let builder = fixture_loopback_builder();
    let mut ticket = fixture_ticket();
    plan_remote_builder_frames(
        &builder,
        &mut ticket,
        &remote_client_request_frames(client),
        client.transfer_capabilities,
    )
    .expect("fixture builder response plans")
}

fn rewrite_response_transfer_key(response: &mut RemoteBuilderFrameResponse, key: &str) {
    response.transfer.verified_builder_key = key.to_string();
    for frame in &mut response.response_frames {
        if let RemoteFrame::OutputTransferDone { report } = frame {
            report.verified_builder_key = key.to_string();
        }
    }
}

fn rewrite_response_digest(response: &mut RemoteBuilderFrameResponse, digest: &str) {
    response.output_digest_blake3 = digest.to_string();
    for frame in &mut response.response_frames {
        if let RemoteFrame::BuildFinished { result } = frame {
            result.output_digest_blake3 = digest.to_string();
        }
    }
}

fn corrupt_first_transfer_artifact_payload(response: &mut RemoteBuilderFrameResponse) {
    if let Some(artifact) = response.transfer_artifacts.first_mut()
        && let Some(byte) = artifact.payload.first_mut()
    {
        *byte = CORRUPTED_TRANSFER_PAYLOAD_BYTE;
    }
    for frame in &mut response.response_frames {
        if let RemoteFrame::OutputTransferArtifact { artifact } = frame {
            if let Some(byte) = artifact.payload.first_mut() {
                *byte = CORRUPTED_TRANSFER_PAYLOAD_BYTE;
            }
            return;
        }
    }
}

fn drop_first_transfer_artifact_frame(response: &mut RemoteBuilderFrameResponse) {
    if !response.transfer_artifacts.is_empty() {
        response.transfer_artifacts.remove(0);
    }
    if let Some(index) = response
        .response_frames
        .iter()
        .position(|frame| matches!(frame, RemoteFrame::OutputTransferArtifact { .. }))
    {
        response.response_frames.remove(index);
    }
}

async fn remote_import_store(root: &std::path::Path) -> crunch_store::StoreHandle {
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        source_admission: None,
        backend: crunch_store::StoreBackend::Snix,
        state_dir: root.join("state"),
        output_dir: root.join("store"),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: "/mantle/store".to_string(),
        base_state_dirs: Vec::new(),
    })
    .await
    .expect("remote import store opens")
}

fn importable_admission_report() -> RemoteOutputAdmissionReport {
    let output = importable_produced_output();
    let transfer = full_transfer_report(output.size_bytes, "builder-key", None);
    let transfer_artifacts = vec![
        pathinfo_json_transfer_artifact("r1", &output, output.path_info.as_ref().unwrap())
            .expect("pathinfo transfer artifact"),
    ];
    RemoteOutputAdmissionReport {
        request_id: "r1".to_string(),
        output_digest_blake3: remote_produced_outputs_content_digest(std::slice::from_ref(&output)),
        builder_signing_key_id: "builder-key".to_string(),
        trust_basis: RemoteOutputTrustBasis {
            key_id: "builder-key".to_string(),
            key_material_digest_blake3: None,
        },
        store_prefix: "/mantle/store".to_string(),
        outputs: vec![output],
        transfer_artifacts,
        streamed_manifest: None,
        transfer,
    }
}

fn importable_produced_output() -> RemoteProducedOutput {
    let path_info = importable_pathinfo();
    let artifact_digest =
        crunch_store::artifact_attestation_digest_for_pathinfo("/mantle/store", &path_info, "out", None)
            .expect("artifact digest")
            .to_hex();
    RemoteProducedOutput {
        name: "out".to_string(),
        logical_path: fixture_expected_outputs()[0]
            .logical_path
            .clone()
            .expect("fixture expected output path is known"),
        content_digest_blake3: blake3::hash(b"remote-output-content").to_hex().to_string(),
        size_bytes: path_info.nar_size,
        path_info_signing_key_id: "builder-key".to_string(),
        artifact_attestation_digest_blake3: artifact_digest,
        path_info: Some(path_info),
        nar_payload_digest_blake3: None,
        nar_payload_size_bytes: None,
    }
}

fn importable_pathinfo() -> PathInfo {
    PathInfo {
        store_path: importable_store_path(),
        node: snix_castore::Node::Symlink {
            target: snix_castore::SymlinkTarget::try_from("remote-target").unwrap(),
        },
        references: vec![],
        nar_size: IMPORT_NAR_SIZE_BYTES,
        nar_sha256: [IMPORT_NAR_SHA256_FILL_BYTE; SHA256_DIGEST_BYTES],
        signatures: vec![builder_signature()],
        deriver: None,
        ca: None,
    }
}

fn importable_nar_pathinfo() -> PathInfo {
    let mut path_info = (*snix_store::fixtures::PATH_INFO_SYMLINK).clone();
    path_info.store_path = importable_store_path();
    path_info.signatures = vec![builder_signature()];
    path_info
}

fn builder_signature() -> nix_compat::narinfo::Signature<String> {
    nix_compat::narinfo::Signature::new(
        "builder-key".to_string(),
        [BUILDER_SIGNATURE_FILL_BYTE; ED25519_SIGNATURE_BYTES],
    )
}

fn pathinfo_for_logical_path(logical_path: &str) -> PathInfo {
    let mut path_info = importable_pathinfo();
    path_info.store_path = StorePath::from_absolute_path_with_prefix(logical_path.as_bytes(), "/mantle/store")
        .expect("fixture output path parses");
    path_info
}

fn importable_store_path() -> StorePath<String> {
    let logical_path =
        fixture_expected_outputs()[0].logical_path.clone().expect("fixture expected output path is known");
    StorePath::from_absolute_path_with_prefix(logical_path.as_bytes(), "/mantle/store")
        .expect("fixture output path parses")
}

fn mismatched_store_path() -> StorePath<String> {
    StorePath::from_absolute_path_with_prefix(b"/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-other", "/mantle/store")
        .expect("mismatched fixture output path parses")
}

fn persist_transaction_ticket(
    state_dir: &Path,
    uses_remaining: u32,
) -> (
    std::sync::Arc<crate::remote_credentials::TicketVerifierKey>,
    TicketAuthRequest,
    ConcreteBuildRequest,
) {
    let verifier_key = fixture_ticket_verifier_key();
    let created_unix_s = crate::unix_time_now_s().unwrap();
    let expires_unix_s = created_unix_s.checked_add(TRANSACTION_TICKET_TTL_SECS).unwrap();
    let ticket = RemoteTicket::fixture(
        TRANSACTION_TICKET_ID,
        "transaction-test",
        fixture_ticket_token(),
        &verifier_key,
        created_unix_s,
        expires_unix_s,
        uses_remaining,
        MAX_REMOTE_BUILD_TIME_SECS,
        MAX_REMOTE_UPLOAD_BYTES,
        None,
    );
    let mut state = RemoteTicketState::default();
    state.bind_active_verifier_key(&verifier_key);
    state.tickets.insert(TRANSACTION_TICKET_ID.to_string(), ticket);
    save_ticket_state(state_dir, &state).unwrap();
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    client.auth.ticket_id = TRANSACTION_TICKET_ID.to_string();
    client.auth.secret = fixture_ticket_token().to_string();
    client.auth.client_endpoint = None;
    (verifier_key, client.auth, client.request)
}

fn fixture_ticket() -> RemoteTicket {
    let key = fixture_ticket_verifier_key();
    RemoteTicket::fixture(
        "ticket-1",
        "test",
        fixture_ticket_token(),
        &key,
        1,
        10,
        1,
        10,
        10,
        Some("client-a".to_string()),
    )
}

fn fixture_ticket_verifier_key() -> std::sync::Arc<crate::remote_credentials::TicketVerifierKey> {
    std::sync::Arc::new(
        crate::remote_credentials::TicketVerifierKey::parse("ticket-key-1:QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE")
            .expect("fixture verifier key is canonical"),
    )
}

fn fixture_ticket_token() -> &'static str {
    "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI"
}

fn fixture_hello() -> RemoteHello {
    RemoteHello {
        alpn: REMOTE_PROTOCOL_ALPN.to_string(),
        version: REMOTE_PROTOCOL_VERSION,
        endpoint_id: "builder-1".to_string(),
        capabilities: vec!["delta".to_string(), "full".to_string()],
        workspace_policy: None,
    }
}

fn fixture_auth_facts(server_now_unix_s: u64) -> RemoteTicketAuthFacts<'static> {
    RemoteTicketAuthFacts {
        server_now_unix_s,
        authenticated_client_endpoint: Some("client-a"),
    }
}

fn fixture_auth_request() -> TicketAuthRequest {
    TicketAuthRequest {
        ticket_id: "ticket-1".to_string(),
        secret: fixture_ticket_token().to_string(),
        client_endpoint: Some("client-a".to_string()),
        now_unix_s: 2,
        attenuated_grant: None,
    }
}

fn fixture_request() -> ConcreteBuildRequest {
    ConcreteBuildRequest {
        request_id: "r1".to_string(),
        endpoint_binding: None,
        store_prefix: "/mantle/store".to_string(),
        input_refs: vec!["input-a".to_string()],
        source_input_refs: Vec::new(),
        upload_bytes: 1,
        build_time_limit_secs: 1,
        contains_raw_frontend_eval: false,
        payload: fixture_payload(),
        expected_outputs: fixture_expected_outputs(),
        production_attempt: None,
        transfer_policy: None,
        resource_requirements: None,
        locality_scope: None,
        failure_debug_policy: crunch_build::distributed::RemoteFailureDebugPolicy::default(),
        failure_replay: None,
    }
}

fn fixture_payload() -> RemoteConcreteBuildPayload {
    RemoteConcreteBuildPayload::Action {
        action_id: "action-1".to_string(),
        spec_json: fixture_action_spec_json("action-1"),
    }
}

fn fixture_action_spec_json(action_id: &str) -> String {
    serde_json::json!({
        "schema": REMOTE_ACTION_SPEC_SCHEMA,
        "action_id": action_id,
        "builder": "builtin:fixture",
        "args": ["--emit"],
        "outputs": ["out"]
    })
    .to_string()
}

#[test]
fn nix_derivation_payload_plans_from_the_worker_visible_derivation() {
    let request = fixture_nix_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("nix derivation payload plans");
    match &plan.source {
        RemoteExecutablePlanSource::Derivation {
            declared_drv_path,
            computed_drv_path,
            drv_name,
            drv_digest_blake3,
        } => {
            assert_eq!(declared_drv_path, computed_drv_path);
            assert_eq!(drv_name, "remote-fixture");
            assert_eq!(drv_digest_blake3.len(), 64);
        }
        other => panic!("unexpected plan source: {other:?}"),
    }
    assert_eq!(plan.command_args, vec!["/bin/sh".to_string(), "-c".to_string(), "echo hi".to_string()]);
    assert_eq!(plan.system, "x86_64-linux");
}

#[test]
fn request_dispatch_plans_a_pool_goal_without_a_nickel_closure() {
    let request = fixture_nix_derivation_request();
    let options = fixture_remote_client_options();
    let dispatch = plan_remote_stdio_request_dispatch(request.clone(), &options).expect("pool goal plans");
    assert_eq!(dispatch.label, "remote-pool-goal");
    assert_eq!(dispatch.command.binding, RemoteTransportBinding::Stdio);
    assert_eq!(dispatch.client.request.request_id, request.request_id);
    assert_eq!(dispatch.client.request.store_prefix, options.store_prefix);

    let mut drifted = options.clone();
    drifted.store_prefix = "/other/store".to_string();
    let error = plan_remote_stdio_request_dispatch(request, &drifted).expect_err("prefix drift denies");
    assert!(error.contains("remote-request-store-prefix-mismatch"), "{error}");
}

#[test]
fn nix_derivation_payload_rejects_drift_and_malformed_json() {
    let mut drifted = fixture_nix_derivation_request();
    if let RemoteConcreteBuildPayload::NixDerivation { drv_path, closure, .. } = &mut drifted.payload {
        let other = "/mantle/store/00000000000000000000000000000000-other.drv".to_string();
        *drv_path = other.clone();
        closure[0].drv_path = other;
    }
    let drift_error = plan_remote_executable_request(&drifted).expect_err("drifted path rejected");
    assert!(drift_error.contains("remote-nix-derivation-closure-path-mismatch"), "{drift_error}");

    let mut malformed = fixture_nix_derivation_request();
    if let RemoteConcreteBuildPayload::NixDerivation { drv_json, .. } = &mut malformed.payload {
        *drv_json = "{".to_string();
    }
    let json_error = plan_remote_executable_request(&malformed).expect_err("malformed json rejected");
    assert!(json_error.contains("remote-nix-derivation-json-invalid"), "{json_error}");

    let request = fixture_nix_derivation_request();
    let plan = plan_remote_executable_request(&request).expect("plan for local executor");
    let (root, registry) = local_derivation_registry(&request, &plan).expect("closure registers");
    let root_abs = root.to_absolute_path_with_prefix("/mantle/store");
    assert!(registry.get_by_drv_path(&root_abs).is_some());
    assert!(registry.get_hdm_by_drv_path(&root_abs).is_some());

    let mut without_closure = fixture_nix_derivation_request();
    if let RemoteConcreteBuildPayload::NixDerivation { closure, .. } = &mut without_closure.payload {
        closure.clear();
    }
    let error = plan_remote_executable_request(&without_closure).expect_err("missing closure denied");
    assert!(error.contains("remote-nix-derivation-closure-missing"), "{error}");

    let mut drifted_closure = fixture_nix_derivation_request();
    if let RemoteConcreteBuildPayload::NixDerivation { closure, .. } = &mut drifted_closure.payload {
        closure[0].hash_derivation_modulo = "a".repeat(64);
    }
    let error = plan_remote_executable_request(&drifted_closure).expect_err("drifted closure denied");
    assert!(error.contains("remote-nix-derivation-closure-hdm-mismatch"), "{error}");
}

fn fixture_derivation_request() -> ConcreteBuildRequest {
    let (drv_json, drv_path, nix_drv) = fixture_derivation_parts();
    let out_path = nix_drv.outputs["out"]
        .path
        .as_ref()
        .expect("input-addressed output path")
        .to_absolute_path_with_prefix("/mantle/store");
    ConcreteBuildRequest {
        payload: RemoteConcreteBuildPayload::Derivation {
            drv_path: drv_path.to_absolute_path_with_prefix("/mantle/store"),
            drv_json,
        },
        expected_outputs: vec![RemoteExpectedOutput {
            name: "out".to_string(),
            logical_path: Some(out_path),
        }],
        ..fixture_request()
    }
}

fn fixture_nix_derivation_request() -> ConcreteBuildRequest {
    let (_, drv_path, nix_drv) = fixture_derivation_parts();
    let out_path = nix_drv.outputs["out"]
        .path
        .as_ref()
        .expect("input-addressed output path")
        .to_absolute_path_with_prefix("/mantle/store");
    let drv_json = serde_json::to_string(&nix_drv).expect("nix derivation serializes");
    let drv_abs = drv_path.to_absolute_path_with_prefix("/mantle/store");
    let hdm = nix_drv.hash_derivation_modulo_with_store_dir(|_| [0u8; 32], "/mantle/store");
    ConcreteBuildRequest {
        payload: RemoteConcreteBuildPayload::NixDerivation {
            drv_path: drv_abs.clone(),
            drv_json: drv_json.clone(),
            closure: vec![RemoteClosureEntry {
                drv_path: drv_abs,
                hash_derivation_modulo: data_encoding::HEXLOWER.encode(&hdm),
                derivation_json: drv_json,
                outputs: Vec::new(),
            }],
        },
        expected_outputs: vec![RemoteExpectedOutput {
            name: "out".to_string(),
            logical_path: Some(out_path),
        }],
        ..fixture_request()
    }
}

fn fixture_ca_derivation_request() -> ConcreteBuildRequest {
    let (drv_json, drv_path, nix_drv) = fixture_ca_derivation_parts();
    assert!(nix_drv.outputs["out"].path.is_none());
    ConcreteBuildRequest {
        payload: RemoteConcreteBuildPayload::Derivation {
            drv_path: drv_path.to_absolute_path_with_prefix("/mantle/store"),
            drv_json,
        },
        expected_outputs: vec![RemoteExpectedOutput {
            name: "out".to_string(),
            logical_path: None,
        }],
        ..fixture_request()
    }
}

fn fixture_remote_client_derivation_input() -> RemoteClientDerivationInput {
    let drv_json = fixture_derivation_json();
    let drv: crunch_glue::CrunchDerivation = serde_json::from_str(&drv_json).expect("fixture drv parses");
    remote_client_input_from_derivation("root", drv)
}

fn fixture_remote_client_derivation_input_with_dep() -> RemoteClientDerivationInput {
    let dep = fixture_crunch_derivation("remote-dep", Vec::new());
    let root = fixture_crunch_derivation("remote-root", vec![crunch_glue::Input::Derivation(Box::new(dep))]);
    remote_client_input_from_derivation("root", root)
}

fn remote_client_input_from_derivation(label: &str, drv: crunch_glue::CrunchDerivation) -> RemoteClientDerivationInput {
    let mut known_paths = crunch_glue::ConversionCache::new("/mantle/store");
    let (drv_path, nix_derivation) = crunch_glue::convert(&drv, &mut known_paths).expect("fixture drv converts");
    RemoteClientDerivationInput {
        label: label.to_string(),
        drv_path,
        crunch_derivation: drv,
        nix_derivation,
    }
}

fn fixture_crunch_derivation(name: &str, inputs: Vec<crunch_glue::Input>) -> crunch_glue::CrunchDerivation {
    crunch_glue::CrunchDerivation {
        name: name.to_string(),
        builder: "/bin/sh".to_string(),
        system: "x86_64-linux".to_string(),
        args: vec!["-c".to_string(), "echo hi".to_string()],
        outputs: vec!["out".to_string()],
        dynamic_plan_outputs: Vec::new(),
        env: std::collections::HashMap::new(),
        inputs,
        fixed_output: None,
        addressing_mode: "input-addressed".to_string(),
        provenance: None,
    }
}

fn fixture_remote_client_options() -> RemoteClientBuildOptions {
    RemoteClientBuildOptions {
        endpoint_binding: Some(endpoint_binding_tests::descriptor("builder-1", "/mantle/store")),
        store_prefix: "/mantle/store".to_string(),
        ticket: RemoteTicketCredential {
            ticket_id: "ticket-1".to_string(),
            secret: fixture_ticket_token().to_string(),
        },
        builder: RemoteStdioBuilderCommand {
            endpoint_id: "builder-1".to_string(),
            program: PathBuf::from("/bin/mantle-remote"),
            args: vec!["serve".to_string()],
        },
        trusted_output_keys: vec!["builder-key".to_string()],
        now_unix_s: 2,
        build_time_limit_secs: DEFAULT_TICKET_BUILD_TIME_SECS,
        client_endpoint: None,
        transfer_capabilities: RemoteTransferCapabilities::delta_and_full(),
    }
}

fn fixture_derivation_parts() -> (String, StorePath<String>, nix_compat::derivation::Derivation) {
    let drv_json = fixture_derivation_json();
    let drv: crunch_glue::CrunchDerivation = serde_json::from_str(&drv_json).expect("fixture drv parses");
    let mut known_paths = crunch_glue::ConversionCache::new("/mantle/store");
    let (drv_path, nix_drv) = crunch_glue::convert(&drv, &mut known_paths).expect("fixture drv converts");
    (drv_json, drv_path, nix_drv)
}

fn fixture_ca_derivation_parts() -> (String, StorePath<String>, nix_compat::derivation::Derivation) {
    let drv_json = fixture_ca_derivation_json();
    let drv: crunch_glue::CrunchDerivation = serde_json::from_str(&drv_json).expect("fixture CA drv parses");
    let mut known_paths = crunch_glue::ConversionCache::new("/mantle/store");
    let (drv_path, nix_drv) = crunch_glue::convert(&drv, &mut known_paths).expect("fixture CA drv converts");
    (drv_json, drv_path, nix_drv)
}

#[test]
fn content_addressed_derivation_json_round_trips_through_the_pool_parser() {
    let (_, _, nix_drv) = fixture_ca_derivation_parts();
    assert!(nix_drv.outputs.values().any(|output| output.path.is_none()));
    let json = serde_json::to_string(&nix_drv).expect("CA derivation serializes");
    assert!(json.contains("\"path\":null"), "unset CA output path is null: {json}");
    let parsed = parse_remote_derivation_json(&json).expect("CA derivation parses");
    assert_eq!(parsed, nix_drv);
}

fn fixture_derivation_drv_path(request: &ConcreteBuildRequest) -> String {
    match &request.payload {
        RemoteConcreteBuildPayload::Derivation { drv_path, .. } => drv_path.clone(),
        RemoteConcreteBuildPayload::NixDerivation { drv_path, .. } => drv_path.clone(),
        RemoteConcreteBuildPayload::Action { .. } => panic!("fixture expected derivation payload"),
    }
}

fn fixture_build_outcome(
    request: &ConcreteBuildRequest,
    outputs: BTreeMap<String, PathInfo>,
) -> crunch_build::BuildOutcome {
    let drv_path = StorePath::from_absolute_path_with_prefix(
        fixture_derivation_drv_path(request).as_bytes(),
        &request.store_prefix,
    )
    .expect("fixture drv path parses");
    crunch_build::BuildOutcome {
        drv_path,
        outputs,
        substitutions: BTreeMap::new(),
        cached: false,
        log: None,
        sandbox_timing: None,
    }
}

fn fixture_derivation_json() -> String {
    serde_json::json!({
        "name": "remote-fixture",
        "builder": "/bin/sh",
        "args": ["-c", "echo hi"],
        "outputs": ["out"],
        "addressing_mode": "input-addressed"
    })
    .to_string()
}

fn fixture_ca_derivation_json() -> String {
    serde_json::json!({
        "name": "remote-ca-fixture",
        "builder": "/bin/sh",
        "args": ["-c", "echo hi > $out"],
        "outputs": ["out"],
        "addressing_mode": "content-addressed"
    })
    .to_string()
}

fn fixture_local_build_executor() -> RemoteLocalBuildExecutor {
    RemoteLocalBuildExecutor {
        endpoint_id: "builder-1".to_string(),
        coordinator_state_dir: std::env::temp_dir().join("mantle-remote-build-test-coordinator-state"),
        backend: crunch_store::StoreBackend::Snix,
        state_dir: std::env::temp_dir().join("mantle-remote-build-test-state"),
        output_dir: std::env::temp_dir().join("mantle-remote-build-test-store"),
        store_prefix: "/mantle/store".to_string(),
        keypair: fixture_keypair(),
        trusted_keys: Vec::new(),
        trust_unsigned: false,
        verbose: false,
    }
}

fn fixture_keypair() -> crunch_build::KeyPair {
    crunch_build::load_keypair(
        "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
    )
    .expect("fixture keypair parses")
}

fn fixture_expected_outputs() -> Vec<RemoteExpectedOutput> {
    vec![RemoteExpectedOutput {
        name: "out".to_string(),
        logical_path: Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fixture".to_string()),
    }]
}

fn fixture_manifest() -> RemoteInputManifest {
    RemoteInputManifest {
        request_id: "r1".to_string(),
        store_prefix: "/mantle/store".to_string(),
        input_refs: vec!["input-a".to_string()],
        closure_refs: vec!["input-a".to_string()],
    }
}

fn fixture_loopback_builder() -> RemoteLoopbackBuilder {
    RemoteLoopbackBuilder {
        endpoint_id: "builder-1".to_string(),
        store_prefix: "/mantle/store".to_string(),
        supported_capabilities: vec!["delta".to_string(), "full".to_string()],
        present_input_refs: Vec::new(),
        signing_key_id: "builder-key".to_string(),
        transfer_capabilities: RemoteTransferCapabilities::delta_and_full(),
    }
}

fn fixture_loopback_client(uploaded_input_refs: Vec<String>, trusted_output_keys: Vec<String>) -> RemoteLoopbackClient {
    let request = fixture_request();
    RemoteLoopbackClient {
        session_id: remote_client_session_id(&request.request_id),
        hello: fixture_hello(),
        auth: fixture_auth_request(),
        request,
        input_manifest: fixture_manifest(),
        uploaded_input_refs,
        trusted_output_keys,
        transfer_capabilities: RemoteTransferCapabilities::delta_and_full(),
    }
}

fn fixture_locality_manifest() -> CanonicalRemoteTransferManifest {
    let policy = RemoteTransferPolicy::default();
    let policy_digest =
        crunch_build::distributed::canonical_remote_transfer_policy_digest(policy).expect("locality policy digest");
    let artifact_id =
        crunch_build::distributed::RemoteTransferArtifactId::new("locality-artifact").expect("locality artifact id");
    let artifact_digest =
        crunch_build::distributed::RemoteTransferDigest::new(blake3::hash(b"locality-artifact").to_hex().to_string())
            .expect("locality artifact digest");
    let chunk_digest =
        crunch_build::distributed::RemoteTransferDigest::new(blake3::hash(b"locality-chunk").to_hex().to_string())
            .expect("locality chunk digest");
    crunch_build::distributed::canonicalize_remote_transfer_manifest(
        crunch_build::distributed::RemoteTransferManifest {
            schema: crunch_build::distributed::REMOTE_TRANSFER_MANIFEST_SCHEMA.to_string(),
            session_id: crunch_build::distributed::RemoteTransferSessionId::new(
                blake3::hash(b"locality-session").to_hex().to_string(),
            )
            .expect("locality session id"),
            job_id: RemoteJobId::new("locality-job").expect("locality job id"),
            attempt_id: RemoteAttemptId::new("locality-attempt").expect("locality attempt id"),
            fence_generation: RemoteFenceGeneration::INITIAL,
            policy_digest_blake3: policy_digest,
            store_prefix: "/mantle/store".to_string(),
            requested_content_blake3: crunch_build::distributed::RemoteTransferDigest::new(
                blake3::hash(b"locality-request").to_hex().to_string(),
            )
            .expect("requested content digest"),
            artifacts: vec![crunch_build::distributed::RemoteTransferArtifact {
                artifact_id,
                artifact_kind: crunch_build::distributed::RemoteTransferArtifactKind::CastoreBlob,
                digest_blake3: artifact_digest,
                size_bytes: TEST_LOCALITY_ARTIFACT_BYTES,
                required_for_completion: true,
                nar_sha256_hex: None,
                chunks: vec![crunch_build::distributed::RemoteTransferChunkDescriptor {
                    index: 0,
                    offset_bytes: 0,
                    size_bytes: TEST_LOCALITY_CHUNK_BYTES,
                    digest_blake3: chunk_digest,
                }],
            }],
        },
        policy,
    )
    .expect("locality manifest canonicalizes")
}

fn fixture_resource_inventory() -> RemoteWorkerResourceInventory {
    RemoteWorkerResourceInventory {
        total: RemoteResourceVector {
            cpu_units: TEST_RESOURCE_CPU_UNITS,
            memory_bytes: TEST_RESOURCE_MEMORY_BYTES,
            scratch_bytes: TEST_RESOURCE_SCRATCH_BYTES,
            accelerators: vec![RemoteNamedResourceQuantity {
                name: "nvidia-sm90".to_string(),
                quantity: TEST_RESOURCE_ACCELERATOR_COUNT,
            }],
            named_tokens: vec![RemoteNamedResourceQuantity {
                name: "linker-seat".to_string(),
                quantity: TEST_RESOURCE_TOKEN_COUNT,
            }],
        },
    }
}

fn fixture_resource_requirements() -> RemoteResourceRequirements {
    RemoteResourceRequirements {
        quantities: fixture_resource_inventory().total,
        semantic_accelerator_classes: vec!["nvidia-sm90".to_string()],
    }
}

fn fixture_worker_registration() -> RemoteWorkerRegistration {
    RemoteWorkerRegistration {
        endpoint_id: "builder-1".to_string(),
        protocol_version: REMOTE_PROTOCOL_VERSION,
        worker_generation: legacy_worker_generation(),
        systems: vec![DEFAULT_REMOTE_ACTION_SYSTEM.to_string()],
        feature_labels: vec!["kvm".to_string()],
        sandbox_modes: vec!["bwrap".to_string()],
        network_modes: vec!["off".to_string()],
        logical_store_prefixes: vec!["/mantle/store".to_string()],
        concurrency: 1,
        resource_inventory: None,
        output_signing_key_ids: vec!["builder-key".to_string()],
        resumable_jobs: Vec::new(),
        workspace_policy: None,
    }
}

fn fixture_quantified_coordinator_request(action_id: &str, claim: &str) -> RemoteCoordinatorBuildRequest {
    let mut request = fixture_coordinator_request();
    request.request.payload = RemoteConcreteBuildPayload::Action {
        action_id: action_id.to_string(),
        spec_json: fixture_action_spec_json(action_id),
    };
    request.request.resource_requirements = Some(fixture_resource_requirements());
    request.resource_requirements = request.request.resource_requirements.clone();
    request.live_output_claims = vec![claim.to_string()];
    request
}

fn fixture_coordinator_request() -> RemoteCoordinatorBuildRequest {
    RemoteCoordinatorBuildRequest {
        request: fixture_request(),
        required_system: DEFAULT_REMOTE_ACTION_SYSTEM.to_string(),
        required_features: vec!["kvm".to_string()],
        required_sandbox_mode: "bwrap".to_string(),
        required_network_mode: "off".to_string(),
        resource_requirements: None,
        locality_scope: None,
        trusted_output_keys: vec!["builder-key".to_string()],
        live_output_claims: vec!["claim-out".to_string()],
        wait_for_worker: false,
    }
}

fn fixture_remote_operator_route_plan(client: &RemoteLoopbackClient) -> crate::realization_routing::RoutePlanReport {
    fixture_remote_operator_route_plan_with_trust(client, true)
}

fn fixture_remote_operator_route_plan_without_output_trust(
    client: &RemoteLoopbackClient,
) -> crate::realization_routing::RoutePlanReport {
    fixture_remote_operator_route_plan_with_trust(client, false)
}

fn fixture_remote_operator_route_plan_with_trust(
    client: &RemoteLoopbackClient,
    has_output_trust: bool,
) -> crate::realization_routing::RoutePlanReport {
    let upload_objects = u32::try_from(client.uploaded_input_refs.len()).expect("fixture upload count fits");
    let upload_summary = crate::realization_routing::UploadSummary::try_new(
        vec![crate::realization_routing::UploadClass::StoreObject],
        upload_objects,
        client.request.upload_bytes,
    )
    .expect("operator route upload summary is bounded");
    let trusted_output_key_count = if has_output_trust { 1 } else { 0 };
    let remote_facts = crate::realization_routing::RemoteBuilderPlanFacts {
        endpoint_id: "builder-1".to_string(),
        builder_configured: true,
        ticket_configured: true,
        concrete_inputs: true,
        capabilities_match: true,
        source_inputs_ready: true,
        upload_summary,
        trusted_output_key_count,
    };
    crate::realization_routing::plan_realization_route(crate::realization_routing::RoutePlannerInput::new(
        crate::realization_routing::RoutePolicy {
            network: crate::realization_routing::NetworkPolicy::Online,
            requested_claim_strength: crate::realization_routing::ClaimStrength::Practical,
            upload_policy: crate::realization_routing::UploadPolicy::allow_sources_and_store_objects(),
        },
        vec![
            crate::realization_routing::RouteCandidateFacts::rejected(
                crate::realization_routing::RouteClass::CachedLocal,
                "local-output-missing",
            ),
            crate::realization_routing::RouteCandidateFacts::rejected(
                crate::realization_routing::RouteClass::TrustedSubstitute,
                "trusted-substitute-missing",
            ),
            crate::realization_routing::RouteCandidateFacts::rejected(
                crate::realization_routing::RouteClass::ArchiveImport,
                "not-configured",
            ),
            crate::realization_routing::RouteCandidateFacts::rejected(
                crate::realization_routing::RouteClass::SourceBundle,
                "source-inputs-present-or-fetchable",
            ),
            crate::realization_routing::remote_builder_candidate_from_facts(&remote_facts),
            crate::realization_routing::RouteCandidateFacts::rejected(
                crate::realization_routing::RouteClass::LocalBuild,
                "operator-rail-selects-remote",
            ),
            crate::realization_routing::RouteCandidateFacts::eligible(
                crate::realization_routing::RouteClass::PreflightError,
                "no-route-eligible",
            ),
        ],
    ))
}

fn fixture_remote_operator_status(client: &RemoteLoopbackClient) -> RemoteCoordinatorStatusSnapshot {
    let temp = tempfile::tempdir().expect("operator rail state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    apply_worker_registration(&mut state, fixture_worker_registration()).expect("operator rail worker registers");
    let request = fixture_remote_operator_coordinator_request(client);
    let decision = admit_fixture_dispatch(&mut state, &request).expect("operator rail dispatch admits");
    let job_id = match decision {
        RemoteCoordinatorDispatchDecision::Dispatch { job_id, .. } => job_id,
        _ => panic!("operator rail request should dispatch"),
    };
    let start = fixture_attempt_report(&state, &job_id, "operator-start", RemoteAttemptReportPayload::Start);
    apply_fixture_attempt_report(&mut state, &start);
    let log = fixture_attempt_report(&state, &job_id, "operator-log", RemoteAttemptReportPayload::LogAppend {
        cursor: OPERATOR_RAIL_LOG_START_CURSOR,
        bytes: "remote fixture log".to_string(),
    });
    apply_fixture_attempt_report(&mut state, &log);
    let ready = fixture_attempt_report(&state, &job_id, "operator-result", RemoteAttemptReportPayload::ResultReady {
        output_digest_blake3: TEST_ATTEMPT_OUTPUT_DIGEST.to_string(),
    });
    apply_fixture_attempt_report(&mut state, &ready);
    assert_eq!(
        state.jobs[&job_id].immutable_log.as_ref().map(|log| log.next_cursor),
        Some(OPERATOR_RAIL_LOG_NEXT_CURSOR)
    );
    coordinator_status_snapshot("builder-1", DEFAULT_REMOTE_CONCURRENCY, &state, &[], &[fixture_ticket()])
        .expect("operator rail status renders")
}

#[test]
fn remote_workspace_registration_and_fenced_lease_survive_restart() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let registration = crate::remote_farm_config::RemoteWorkspacePolicy {
        modes: vec![
            crate::remote_farm_config::RemoteWorkspaceMode::None,
            crate::remote_farm_config::RemoteWorkspaceMode::MutableSession,
        ],
        authority_class: "tenant-a".to_string(),
        ..crate::remote_farm_config::RemoteWorkspacePolicy::default()
    };
    let mut worker = fixture_worker_registration();
    worker.workspace_policy = Some(registration);
    apply_worker_registration(&mut state, worker).unwrap();
    let status = remote_worker_status(&state, &state.workers["builder-1"]).unwrap();
    assert!(status.workspace_modes.contains(&"mutable-session".to_string()));
    assert_eq!(status.workspace_authority_class.as_deref(), Some("tenant-a"));
    let request = crunch_build::WorkspaceLeaseRequest {
        workspace_id: "cargo-cache".to_string(),
        compatibility_digest_blake3: "a".repeat(BLAKE3_HEX_LENGTH_CHARS),
        toolchain_refs: vec!["mantle-object://blake3/rust".to_string()],
        guest_path: crunch_build::DEFAULT_WORKSPACE_GUEST_PATH.to_string(),
        quota: crunch_build::WorkspaceQuotaPolicy::default(),
        retention_class: "recent".to_string(),
        generation: 1,
        owner: crunch_build::WorkspaceLeaseOwner {
            worker_id: "builder-1".to_string(),
            authority_class: "tenant-a".to_string(),
            job_id: "job-a".to_string(),
            attempt_id: "attempt-a".to_string(),
            fence_generation: 2,
        },
        operation: crunch_build::WorkspaceLeaseOperation::Acquire,
    };
    let acquired = apply_remote_workspace_lease(&mut state, "builder-1", &request).unwrap();
    assert_eq!(acquired.disposition, crunch_build::WorkspaceLeaseDisposition::Accepted);
    let mut restarted = load_coordinator_state(temp.path()).unwrap();
    assert_eq!(restarted.workspace_leases["cargo-cache"].owner.as_ref().unwrap().attempt_id, "attempt-a");
    let mut stale = request.clone();
    stale.owner.fence_generation = 1;
    stale.operation = crunch_build::WorkspaceLeaseOperation::Renew;
    let before = restarted.clone();
    let rejected = apply_remote_workspace_lease(&mut restarted, "builder-1", &stale).unwrap();
    assert_eq!(rejected.disposition, crunch_build::WorkspaceLeaseDisposition::Rejected);
    assert_eq!(restarted, before);
}

#[test]
fn worker_reregistration_without_workspace_policy_revokes_stale_authority() {
    let mut state = RemoteCoordinatorState::default();
    let mut admitted = fixture_worker_registration();
    admitted.workspace_policy = Some(crate::remote_farm_config::RemoteWorkspacePolicy {
        modes: vec![crate::remote_farm_config::RemoteWorkspaceMode::MutableSession],
        authority_class: "tenant-a".to_string(),
        ..crate::remote_farm_config::RemoteWorkspacePolicy::default()
    });
    apply_worker_registration(&mut state, admitted).unwrap();
    assert!(state.workspace_registrations.contains_key("builder-1"));

    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();

    assert!(!state.workspace_registrations.contains_key("builder-1"));
    assert!(state.workers["builder-1"].workspace_policy.is_none());
}

#[test]
fn remote_workspace_binding_uses_current_job_attempt_and_fence() {
    let mut state = RemoteCoordinatorState::default();
    let policy = crate::remote_farm_config::RemoteWorkspacePolicy {
        modes: vec![crate::remote_farm_config::RemoteWorkspaceMode::MutableSession],
        authority_class: "tenant-a".to_string(),
        ..crate::remote_farm_config::RemoteWorkspacePolicy::default()
    };
    let mut worker = fixture_worker_registration();
    worker.workspace_policy = Some(policy);
    apply_worker_registration(&mut state, worker).unwrap();
    let decision = admit_fixture_dispatch(&mut state, &fixture_coordinator_request()).unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id,
        attempt_id,
        fence_generation,
        ..
    } = decision
    else {
        panic!("fixture dispatch expected");
    };
    let mut workspace = snix_build::buildservice::StatefulWorkspaceRequest {
        mode: snix_build::buildservice::StatefulWorkspaceMode::MutableSession,
        workspace_id: Some("cargo-cache-bound".to_string()),
        guest_path: crunch_build::DEFAULT_WORKSPACE_GUEST_PATH.into(),
        snapshot_input_name: None,
        compatibility_digest_blake3: "b".repeat(BLAKE3_HEX_LENGTH_CHARS),
        toolchain_refs: Vec::new(),
        quota_bytes_max: crunch_build::DEFAULT_WORKSPACE_BYTES_MAX,
        quota_files_max: crunch_build::DEFAULT_WORKSPACE_FILES_MAX,
        quota_snapshots_max: crunch_build::DEFAULT_WORKSPACE_SNAPSHOTS_MAX,
        retention_class: "recent".to_string(),
        retention_workspace_count_max: crunch_build::DEFAULT_WORKSPACE_COUNT_MAX,
        retention_idle_generations_max: crunch_build::DEFAULT_WORKSPACE_IDLE_GENERATIONS_MAX,
        retention_age_generations_max: crunch_build::DEFAULT_WORKSPACE_AGE_GENERATIONS_MAX,
        retention_quarantine_count_max: crunch_build::DEFAULT_WORKSPACE_QUARANTINE_COUNT_MAX,
        generation: 1,
        lease: None,
        sensitive_paths: Vec::new(),
        secret_markers: Vec::new(),
        scan_depth_max: crunch_build::DEFAULT_WORKSPACE_SCAN_DEPTH_MAX,
        path_bytes_max: crunch_build::DEFAULT_WORKSPACE_PATH_BYTES_MAX,
        snapshot_enabled: false,
        clean_rebuild_enabled: false,
        clean_rebuild_require_declared_inputs: true,
        runtime_host_path: None,
    };
    let plan = bind_and_acquire_remote_workspace(&mut state, &job_id, &mut workspace).unwrap();
    assert_eq!(plan.disposition, crunch_build::WorkspaceLeaseDisposition::Accepted);
    let lease = workspace.lease.unwrap();
    assert_eq!(lease.worker_id, "builder-1");
    assert_eq!(lease.job_id, job_id.as_str());
    assert_eq!(lease.attempt_id, attempt_id.as_str());
    assert_eq!(lease.fence_generation, fence_generation.get());
}

#[test]
fn mutable_workspace_jobs_never_attach_or_publish_live_output_claims() {
    let mut state = RemoteCoordinatorState::default();
    apply_worker_registration(&mut state, fixture_worker_registration()).unwrap();
    let mut request = fixture_coordinator_request();
    let RemoteConcreteBuildPayload::Action { spec_json, .. } = &mut request.request.payload else {
        panic!("fixture action expected");
    };
    let mut spec: serde_json::Value = serde_json::from_str(spec_json).unwrap();
    spec["workspace"] = serde_json::json!({"mode": "mutable-session"});
    *spec_json = serde_json::to_string(&spec).unwrap();
    let first = admit_coordinator_dispatch_with_nonce(
        &mut state,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
        fixture_assignment_nonce("mutable-first"),
    )
    .unwrap();
    let second = plan_coordinator_dispatch(&state, &request, &fixture_assignment_nonce("mutable-second")).unwrap();
    let RemoteCoordinatorDispatchDecision::Dispatch {
        normalized_build_key: first_key,
        ..
    } = first
    else {
        panic!("first mutable request dispatches");
    };
    assert!(!matches!(
        second,
        RemoteCoordinatorDispatchDecision::AttachExisting { .. }
            | RemoteCoordinatorDispatchDecision::RedeliverResult { .. }
    ));
    let shared_key = normalized_remote_build_key(&request).unwrap();
    let second_key = mutable_workspace_job_key((
        &shared_key,
        &request.request.request_id,
        &fixture_assignment_nonce("mutable-second"),
    ));
    assert_ne!(first_key, second_key);
    assert!(state.live_output_claims.is_empty());
    assert!(state.jobs.values().all(|job| job.live_output_claims.is_empty()));
}

struct FakeExternalBatchDispatcher {
    submit_calls: std::cell::Cell<u32>,
    followup_calls: std::cell::Cell<u32>,
    submit_state: ExternalBatchJobState,
    followup_state: ExternalBatchJobState,
    external_job_id: String,
    stale_fence: bool,
}

impl FakeExternalBatchDispatcher {
    fn valid() -> Self {
        Self {
            submit_calls: std::cell::Cell::new(0),
            followup_calls: std::cell::Cell::new(0),
            submit_state: ExternalBatchJobState::Submitted,
            followup_state: ExternalBatchJobState::Running,
            external_job_id: "fake-scheduler-42".to_string(),
            stale_fence: false,
        }
    }

    fn response(
        &self,
        operation: &ExternalBatchOperation,
        state: ExternalBatchJobState,
        observed_unix_s: u64,
    ) -> ExternalBatchOperationResponse {
        let fence_generation = if self.stale_fence {
            operation.fence_generation.advance().expect("fake stale fence advances")
        } else {
            operation.fence_generation
        };
        ExternalBatchOperationResponse {
            schema: crunch_build::distributed::EXTERNAL_BATCH_PROTOCOL_SCHEMA.to_string(),
            operation: operation.operation,
            operation_id_blake3: operation.operation_id_blake3.clone(),
            dispatch_id_blake3: operation.dispatch_id_blake3.clone(),
            adapter_instance_id: operation.adapter_instance_id.clone(),
            dispatcher_generation: operation.dispatcher_generation,
            job_id: operation.job_id.clone(),
            attempt_id: operation.attempt_id.clone(),
            fence_generation,
            state,
            external_job_id: Some(self.external_job_id.clone()),
            reason_code: "fake-scheduler-state".to_string(),
            observed_unix_s,
            non_claim: EXTERNAL_BATCH_NON_CLAIM.to_string(),
        }
    }
}

impl ExternalBatchDispatcher for FakeExternalBatchDispatcher {
    fn submit(
        &self,
        operation: &ExternalBatchOperation,
        observed_unix_s: u64,
    ) -> Result<ExternalBatchOperationResponse, String> {
        self.submit_calls.set(self.submit_calls.get().saturating_add(1));
        Ok(self.response(operation, self.submit_state, observed_unix_s))
    }

    fn observe(
        &self,
        operation: &ExternalBatchOperation,
        observed_unix_s: u64,
    ) -> Result<ExternalBatchOperationResponse, String> {
        self.followup_calls.set(self.followup_calls.get().saturating_add(1));
        Ok(self.response(operation, self.followup_state, observed_unix_s))
    }

    fn cancel(
        &self,
        operation: &ExternalBatchOperation,
        observed_unix_s: u64,
    ) -> Result<ExternalBatchOperationResponse, String> {
        self.followup_calls.set(self.followup_calls.get().saturating_add(1));
        Ok(self.response(operation, ExternalBatchJobState::Cancelled, observed_unix_s))
    }

    fn reconcile(
        &self,
        operation: &ExternalBatchOperation,
        observed_unix_s: u64,
    ) -> Result<ExternalBatchOperationResponse, String> {
        self.followup_calls.set(self.followup_calls.get().saturating_add(1));
        Ok(self.response(operation, self.followup_state, observed_unix_s))
    }
}

fn fixture_batch_dispatcher_profile() -> crate::remote_farm_config::RemoteBatchDispatcherProfile {
    let command = crate::remote_farm_config::RemoteBatchDispatcherCommandProfile {
        program: PathBuf::from("/bin/true"),
        expected_digest_blake3: blake3::hash(b"fixture").to_hex().to_string(),
        args: Vec::new(),
        timeout_secs: TEST_EXTERNAL_BATCH_TIMEOUT_SECS,
        stdout_limit_bytes: TEST_EXTERNAL_BATCH_OUTPUT_LIMIT_BYTES,
        stderr_limit_bytes: TEST_EXTERNAL_BATCH_OUTPUT_LIMIT_BYTES,
    };
    crate::remote_farm_config::RemoteBatchDispatcherProfile {
        instance_id: "fake-batch".to_string(),
        generation: 1,
        adapter: crate::remote_farm_config::RemoteBatchDispatcherAdapter::DirectProcessV1,
        protocol_schema: crunch_build::distributed::EXTERNAL_BATCH_PROTOCOL_SCHEMA.to_string(),
        allowed_operations: vec![
            ExternalBatchOperationKind::Submit,
            ExternalBatchOperationKind::Observe,
            ExternalBatchOperationKind::Cancel,
            ExternalBatchOperationKind::Reconcile,
        ],
        provider_class: "fake".to_string(),
        submit: command.clone(),
        observe: command.clone(),
        cancel: command.clone(),
        reconcile: command,
        worker_program: PathBuf::from("/bin/true"),
        worker_program_digest_blake3: blake3::hash(b"fixture-worker").to_hex().to_string(),
        worker_args: Vec::new(),
        environment_handles: Vec::new(),
        bootstrap_policy: crate::remote_farm_config::RemoteBatchBootstrapPolicy::DirectWorkerExecV1,
        redact_provider_output: true,
        startup_timeout_secs: TEST_EXTERNAL_BATCH_TIMEOUT_SECS,
        terminal_timeout_secs: TEST_EXTERNAL_BATCH_TIMEOUT_SECS,
        max_reconcile_attempts: TEST_EXTERNAL_BATCH_MAX_ATTEMPTS,
    }
}

fn fixture_multiprocess_slurm_profile(
    temp: &tempfile::TempDir,
) -> crate::remote_farm_config::RemoteBatchDispatcherProfile {
    let script = temp.path().join("fake-slurm-cli");
    std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$1\" in\n submit) printf '4242;fixture\\n' ;;\n observe|reconcile) printf 'RUNNING\\n' ;;\n cancel) exit 0 ;;\n *) exit 64 ;;\nesac\n",
        )
        .expect("fake Slurm CLI writes");
    let mut permissions = std::fs::metadata(&script).expect("fake Slurm metadata").permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("fake Slurm mode applies");
    let digest = blake3::hash(&std::fs::read(&script).expect("fake Slurm bytes read")).to_hex().to_string();
    let mut profile = fixture_batch_dispatcher_profile();
    profile.adapter = crate::remote_farm_config::RemoteBatchDispatcherAdapter::SlurmCliV1;
    for (command, operation) in [
        (&mut profile.submit, "submit"),
        (&mut profile.observe, "observe"),
        (&mut profile.cancel, "cancel"),
        (&mut profile.reconcile, "reconcile"),
    ] {
        command.program = script.clone();
        command.expected_digest_blake3 = digest.clone();
        command.args = vec![operation.to_string()];
    }
    profile
}

fn fixture_external_batch_worker() -> RemoteWorkerRegistration {
    let mut worker = fixture_worker_registration();
    worker.endpoint_id = "batch-worker-1".to_string();
    worker.worker_generation = 1;
    worker.concurrency = TEST_WORKER_CONCURRENCY;
    worker.resource_inventory = Some(fixture_resource_inventory());
    worker
}

#[test]
fn external_batch_submit_is_durable_idempotent_and_restart_reconciles() {
    let temp = tempfile::tempdir().expect("external batch coordinator state");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let request = fixture_quantified_coordinator_request("external-batch", "external-batch-claim");
    let profile = fixture_batch_dispatcher_profile();
    let dispatcher = FakeExternalBatchDispatcher::valid();
    let first = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("external allocation submits");
    let second = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("duplicate submission is idempotent");
    let mut restarted = load_coordinator_state(temp.path()).expect("external allocation state reloads");
    let decision = reconcile_external_batch_allocation(
        &mut restarted,
        &first.dispatch_id_blake3,
        &dispatcher,
        fixture_retry_time().now_unix_s,
        false,
    )
    .expect("restart reconciliation observes scheduler");

    assert_eq!(first, second);
    assert_eq!(dispatcher.submit_calls.get(), 1);
    assert_eq!(dispatcher.followup_calls.get(), 1);
    assert_eq!(decision, ExternalBatchReconcileDecision::AwaitWorkerRegistration);
    assert_eq!(restarted.external_batch_attempts[&first.dispatch_id_blake3].reconcile_attempts, 1);
}

#[test]
fn external_batch_worker_must_register_before_normal_assignment_and_transfer() {
    let temp = tempfile::tempdir().expect("durable batch resource admission");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let request = fixture_quantified_coordinator_request("external-worker", "external-worker-claim");
    let profile = fixture_batch_dispatcher_profile();
    let dispatcher = FakeExternalBatchDispatcher::valid();
    let response = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("external allocation submits");
    let before_registration = authorize_external_batch_transfer(&state, &response.dispatch_id_blake3, "batch-worker-1")
        .expect_err("transfer blocked before worker registration");
    register_external_batch_worker(&mut state, &response.dispatch_id_blake3, fixture_external_batch_worker())
        .expect("allocated worker registers");
    authorize_external_batch_transfer(&state, &response.dispatch_id_blake3, "batch-worker-1")
        .expect("registered worker authorizes transfer seam");
    let mut changed_resources = request.clone();
    changed_resources.resource_requirements.as_mut().unwrap().quantities.memory_bytes += 1;
    changed_resources.request.resource_requirements = changed_resources.resource_requirements.clone();
    let original_state = state.clone();
    let mismatch = admit_external_batch_coordinator_dispatch(
        &mut state,
        &response.dispatch_id_blake3,
        &changed_resources,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect_err("allocation cannot authorize a different resource declaration");
    assert_eq!(mismatch, "external-batch-request-mismatch");
    assert_eq!(state, original_state);
    let mut conflicting_executable = request.clone();
    conflicting_executable.request.resource_requirements.as_mut().unwrap().quantities.memory_bytes += 1;
    let mismatch = admit_external_batch_coordinator_dispatch(
        &mut state,
        &response.dispatch_id_blake3,
        &conflicting_executable,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect_err("executable cannot weaken or change the reserved resource declaration");
    assert_eq!(mismatch, "remote-coordinator-resource-requirements-mismatch");
    assert_eq!(state, original_state);
    let decision = admit_external_batch_coordinator_dispatch(
        &mut state,
        &response.dispatch_id_blake3,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("registered external worker enters normal coordinator assignment");

    let RemoteCoordinatorDispatchDecision::Dispatch {
        worker_endpoint_id,
        job_id,
        attempt_id,
        fence_generation,
        ..
    } = decision
    else {
        panic!("external worker must receive a normal coordinator dispatch");
    };
    let binding = RemoteProductionAttemptBinding {
        job_id,
        attempt_id,
        fence_generation,
    };
    let durable = load_coordinator_state(temp.path()).expect("resource lease committed before execution");
    let lease_id = durable.jobs[&binding.job_id]
        .resource_lease_id_blake3
        .as_ref()
        .expect("bound job retains a resource lease");
    let lease = &durable.resource_leases[lease_id];
    assert_eq!(lease.scope.worker_endpoint_id, "batch-worker-1");
    assert_eq!(lease.scope.attempt_id, binding.attempt_id);
    assert_eq!(lease.scope.fence_generation, binding.fence_generation);
    assert_eq!(
        durable.external_batch_attempts[&response.dispatch_id_blake3].resource_lease_id_blake3.as_ref(),
        Some(lease_id)
    );
    let cancellation = terminate_external_batch_assigned_attempt(
        &mut state,
        &response.dispatch_id_blake3,
        &binding,
        RemoteCoordinatorTerminationCause::Timeout,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("timeout cancels scheduler allocation and coordinator attempt");

    assert_eq!(before_registration, "external-batch-worker-not-registered");
    assert_eq!(worker_endpoint_id, "batch-worker-1");
    assert_eq!(cancellation.state, ExternalBatchJobState::Cancelled);
    assert_eq!(state.jobs[&binding.job_id].phase, RemoteCoordinatorJobPhase::Lost);
    assert_eq!(state.jobs[&binding.job_id].short_error.as_deref(), Some("remote-attempt-timed-out"));
    assert_eq!(state.workers.len(), 1);
}

#[test]
fn external_batch_stale_or_conflicting_provider_response_stays_durable_unknown() {
    let temp = tempfile::tempdir().expect("external batch stale coordinator state");
    let mut stale_state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let request = fixture_quantified_coordinator_request("external-stale", "external-stale-claim");
    let profile = fixture_batch_dispatcher_profile();
    let mut stale = FakeExternalBatchDispatcher::valid();
    stale.stale_fence = true;
    let stale_error = submit_external_batch_allocation(
        &mut stale_state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &stale,
        fixture_retry_time().now_unix_s,
    )
    .expect_err("stale adapter response rejected");
    let restarted = load_coordinator_state(temp.path()).expect("reserved unknown state survives restart");
    let stale_record = restarted.external_batch_attempts.values().next().expect("submission was reserved first");
    assert_eq!(stale_error, "external-batch-response-attempt-fence-mismatch");
    assert!(stale_record.last_response.is_none());
    assert_eq!(external_batch_attempt_status(stale_record).state, ExternalBatchJobState::Unknown);
    assert!(
        submit_external_batch_allocation(
            &mut stale_state,
            &request,
            &profile,
            "batch-worker-1",
            1,
            &stale,
            fixture_retry_time().now_unix_s,
        )
        .is_err()
    );
    assert_eq!(stale.submit_calls.get(), 1, "stale provider request must never be resubmitted");

    let temp = tempfile::tempdir().expect("external batch conflicting coordinator state");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let dispatcher = FakeExternalBatchDispatcher::valid();
    let accepted = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("first scheduler identity accepted");
    let conflict_request = fixture_quantified_coordinator_request("external-conflict", "external-conflict-claim");
    let conflict = submit_external_batch_allocation(
        &mut state,
        &conflict_request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect_err("same scheduler ID cannot bind another dispatch");
    let restarted = load_coordinator_state(temp.path()).expect("conflict reservation survives restart");
    assert_eq!(conflict, "external-batch-state-external-job-id-conflict");
    assert_eq!(
        restarted.external_batch_attempts[&accepted.dispatch_id_blake3].last_response.as_ref(),
        Some(&accepted)
    );
    assert_eq!(restarted.external_batch_attempts.len(), 2);
    assert!(restarted.external_batch_attempts.values().any(|record| record.in_flight_operation.is_some()));
}

#[test]
fn real_slurm_accept_then_response_save_failure_reconciles_only_exact_dispatch_after_restart() {
    let temp = tempfile::tempdir().expect("durable Slurm reconciliation state");
    let script = temp.path().join("fake-slurm-cli");
    let executable_path = std::env::var_os("PATH").expect("fake Slurm test requires an executable search path");
    let mkdir_program = std::env::split_paths(&executable_path)
        .map(|directory| directory.join("mkdir"))
        .find(|candidate| candidate.is_file())
        .expect("fake Slurm test requires a mkdir executable");
    let source = r#"#!/bin/sh
case "$1" in
 submit)
   printf 'submit\n' >> '@DIR@/calls'
   for arg do
     case "$arg" in
       --comment=*) printf '%s\n' "${arg#--comment=}" > '@DIR@/dispatch' ;;
     esac
   done
   '@MKDIR@' '@DIR@/remote-coordinator-state.tmp' || exit 70
   printf '4242;fixture\n'
   ;;
 reconcile)
   IFS= read -r dispatch < '@DIR@/dispatch' || exit 71
   IFS= read -r mode < '@DIR@/mode' || exit 72
   case "$mode" in
     unrelated) printf '9999|unrelated|RUNNING\n' ;;
     padded) printf '4242| %s |RUNNING\n' "$dispatch" ;;
     duplicate) printf '4242|%s|RUNNING\n4243|%s|RUNNING\n' "$dispatch" "$dispatch" ;;
     malformed) printf 'invalid!|%s|RUNNING\n' "$dispatch" ;;
     none) : ;;
     unavailable) exit 73 ;;
     match) printf '4242|%s|RUNNING\n' "$dispatch" ;;
     *) exit 74 ;;
   esac
   ;;
 *) exit 75 ;;
esac
"#
    .replace("@DIR@", temp.path().to_str().expect("temporary path is UTF-8"))
    .replace("@MKDIR@", mkdir_program.to_str().expect("mkdir path is UTF-8"));
    std::fs::write(&script, source).expect("fake Slurm executable written");
    let mut permissions = std::fs::metadata(&script).expect("fake Slurm metadata").permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).expect("fake Slurm executable mode");
    let digest = blake3::hash(&std::fs::read(&script).expect("fake Slurm executable bytes")).to_hex().to_string();
    let mut profile = fixture_batch_dispatcher_profile();
    profile.adapter = crate::remote_farm_config::RemoteBatchDispatcherAdapter::SlurmCliV1;
    profile.max_reconcile_attempts = 7;
    for (command, operation) in [
        (&mut profile.submit, "submit"),
        (&mut profile.observe, "observe"),
        (&mut profile.cancel, "cancel"),
        (&mut profile.reconcile, "reconcile"),
    ] {
        command.program = script.clone();
        command.expected_digest_blake3 = digest.clone();
        command.args = vec![operation.to_string()];
    }
    let request = fixture_quantified_coordinator_request("accepted-unknown", "accepted-unknown-claim");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let dispatcher = ConfiguredExternalBatchDispatcher::new(&profile);
    let accepted_but_unpersisted = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect_err("provider accepted but response persistence was physically obstructed");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("calls")).unwrap_or_else(|error| {
            panic!("Slurm submit did not execute before its failed response save ({accepted_but_unpersisted}): {error}")
        }),
        "submit\n",
    );
    assert!(
        temp.path().join("remote-coordinator-state.tmp").is_dir(),
        "provider did not install the physical response-save blocker: {accepted_but_unpersisted}",
    );
    let mut restarted = load_coordinator_state(temp.path()).unwrap_or_else(|error| {
        panic!("submit reservation was not durable before the provider call ({accepted_but_unpersisted}): {error}")
    });
    let dispatch = restarted.external_batch_attempts.keys().next().expect("reserved dispatch exists").clone();
    assert_eq!(
        external_batch_attempt_status(&restarted.external_batch_attempts[&dispatch]).state,
        ExternalBatchJobState::Unknown
    );
    let duplicate = submit_external_batch_allocation(
        &mut restarted,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect_err("unknown accepted submit cannot be resubmitted");
    assert_eq!(duplicate, "external-batch-submit-outcome-unknown-reconcile-required");
    assert_eq!(std::fs::read_to_string(temp.path().join("calls")).unwrap(), "submit\n");
    std::fs::remove_dir(temp.path().join("remote-coordinator-state.tmp")).expect("release physical save blocker");
    for mode in ["unrelated", "padded", "duplicate", "malformed", "none", "unavailable"] {
        std::fs::write(temp.path().join("mode"), format!("{mode}\n")).expect("set real provider response mode");
        let result = reconcile_external_batch_allocation(
            &mut restarted,
            &dispatch,
            &dispatcher,
            fixture_retry_time().now_unix_s,
            false,
        );
        if mode == "unavailable" {
            assert!(result.is_err(), "provider failure must not become success");
            restarted = load_coordinator_state(temp.path()).expect("failed provider reconcile survives restart");
        } else {
            assert_eq!(result.unwrap(), ExternalBatchReconcileDecision::PreserveUnknown);
        }
        assert_eq!(
            external_batch_attempt_status(&restarted.external_batch_attempts[&dispatch]).state,
            ExternalBatchJobState::Unknown,
            "{mode} cannot identify the accepted job",
        );
        assert_eq!(std::fs::read_to_string(temp.path().join("calls")).unwrap(), "submit\n");
    }
    std::fs::write(temp.path().join("mode"), b"match\n").expect("expose exact accepted provider comment");
    let decision = reconcile_external_batch_allocation(
        &mut restarted,
        &dispatch,
        &dispatcher,
        fixture_retry_time().now_unix_s,
        false,
    )
    .expect("one exact matching provider job reconciles");
    let recovered = load_coordinator_state(temp.path()).expect("recovered provider job persists");
    let record = &recovered.external_batch_attempts[&dispatch];
    assert_eq!(decision, ExternalBatchReconcileDecision::AwaitWorkerRegistration);
    assert_eq!(record.last_response.as_ref().and_then(|response| response.external_job_id.as_deref()), Some("4242"));
    assert_eq!(external_batch_attempt_status(record).state, ExternalBatchJobState::Running);
    assert_eq!(record.reconcile_attempts, profile.max_reconcile_attempts);
    assert_eq!(std::fs::read_to_string(temp.path().join("calls")).unwrap(), "submit\n");
}

#[tokio::test]
async fn external_batch_multiprocess_allocation_uses_ordinary_cas_and_output_admission() {
    let temp = tempfile::tempdir().expect("multiprocess external allocation dir");
    let mut client = fixture_loopback_client(vec!["input-a".to_string()], vec!["builder-key".to_string()]);
    let requirements = fixture_resource_requirements();
    client.request.resource_requirements = Some(requirements.clone());
    let mut request = fixture_remote_operator_coordinator_request(&client);
    request.resource_requirements = Some(requirements);
    request.request.resource_requirements = request.resource_requirements.clone();
    let profile = fixture_multiprocess_slurm_profile(&temp);
    let dispatcher = ConfiguredExternalBatchDispatcher::new(&profile);
    let mut state = RemoteCoordinatorState::default();
    let allocation = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("fake scheduler subprocess allocates worker");
    let blocked = authorize_external_batch_transfer(&state, &allocation.dispatch_id_blake3, "batch-worker-1")
        .expect_err("CAS transfer stays blocked before registration");
    register_external_batch_worker(&mut state, &allocation.dispatch_id_blake3, fixture_external_batch_worker())
        .expect("ordinary worker registration succeeds");
    let decision = admit_external_batch_coordinator_dispatch(
        &mut state,
        &allocation.dispatch_id_blake3,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("ordinary coordinator assignment succeeds");
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id,
        attempt_id,
        fence_generation,
        ..
    } = decision
    else {
        panic!("registered external worker dispatches");
    };
    let binding = RemoteProductionAttemptBinding {
        job_id,
        attempt_id,
        fence_generation,
    };
    start_remote_production_attempt_if_queued(&mut state, &binding, fixture_retry_time().now_unix_s)
        .expect("ordinary worker starts fenced attempt");
    let builder = fixture_loopback_builder();
    let executor = PathInfoRemoteExecutor {
        path_info: importable_pathinfo(),
        artifact_attestation_digest_blake3: None,
        nar_payload: None,
    };
    let mut ticket_state = RemoteTicketState::default();
    ticket_state.tickets.insert("ticket-1".to_string(), fixture_ticket());
    let response = plan_stdio_remote_once_from_state_with_executor(
        std::io::Cursor::new(encode_frame_stream(&remote_client_request_frames(&client))),
        &builder,
        &mut ticket_state,
        client.transfer_capabilities,
        &executor,
    )
    .expect("worker produces signed PathInfo through framed protocol");
    let report = production_attempt_report(
        &binding,
        "external-batch-result",
        fixture_retry_time().now_unix_s,
        RemoteAttemptReportPayload::ResultReady {
            output_digest_blake3: response.output_digest_blake3.clone(),
        },
    )
    .expect("fenced result report derives");
    let admitted = admit_fenced_remote_builder_response(
        &mut state,
        &report,
        true,
        RemoteLogRetentionPolicy::default(),
        &client.request,
        &client.trusted_output_keys,
        &response,
    )
    .expect("ordinary fenced output admission succeeds");
    let RemoteFencedOutputAdmissionDecision::Admit { admission, .. } = admitted else {
        panic!("fresh fenced output must admit");
    };
    let admission = *admission;
    let mut store = remote_import_store(temp.path()).await;
    let imported = import_admitted_remote_outputs(
        &mut store,
        &client.request,
        &admission,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .expect("ordinary CAS output import succeeds");
    let evidence =
        external_batch_composition_evidence(&mut state, &allocation.dispatch_id_blake3, &binding, &admission)
            .expect("admitted CAS output composes with allocation evidence");

    assert_eq!(blocked, "external-batch-worker-not-registered");
    assert_eq!(allocation.external_job_id.as_deref(), Some("4242"));
    assert_eq!(imported.outputs.len(), 1);
    assert_eq!(evidence.transfer_mode, admission.transfer.mode);
    assert_eq!(evidence.output_trust_key_id, "builder-key");
    assert!(evidence.non_claims.iter().any(|claim| claim.contains("do not authorize workers")));
}

#[test]
fn external_batch_status_and_composition_keep_scheduler_identity_non_authoritative() {
    let temp = tempfile::tempdir().expect("external diagnostic state dir");
    let mut state = RemoteCoordinatorState {
        state_dir: Some(temp.path().to_path_buf()),
        ..RemoteCoordinatorState::default()
    };
    let request = fixture_quantified_coordinator_request("external-evidence", "external-evidence-claim");
    let profile = fixture_batch_dispatcher_profile();
    let dispatcher = FakeExternalBatchDispatcher::valid();
    let response = submit_external_batch_allocation(
        &mut state,
        &request,
        &profile,
        "batch-worker-1",
        1,
        &dispatcher,
        fixture_retry_time().now_unix_s,
    )
    .expect("external allocation submits");
    register_external_batch_worker(&mut state, &response.dispatch_id_blake3, fixture_external_batch_worker())
        .expect("worker registers");
    let decision = admit_external_batch_coordinator_dispatch(
        &mut state,
        &response.dispatch_id_blake3,
        &request,
        RemoteAttemptRetryPolicy::default(),
        fixture_retry_time(),
    )
    .expect("normal assignment succeeds");
    let RemoteCoordinatorDispatchDecision::Dispatch {
        job_id,
        attempt_id,
        fence_generation,
        ..
    } = decision
    else {
        panic!("external worker must receive normal dispatch");
    };
    let binding = RemoteProductionAttemptBinding {
        job_id,
        attempt_id,
        fence_generation,
    };
    start_remote_production_attempt_if_queued(&mut state, &binding, fixture_retry_time().now_unix_s)
        .expect("ordinary worker starts diagnostic attempt");
    let diagnostic = append_external_batch_attempt_diagnostic(&mut state, &response.dispatch_id_blake3, &binding)
        .expect("external allocation diagnostic appends immutably");
    state.jobs.get_mut(&binding.job_id).expect("assigned job exists").output_admission_completed = true;
    let output_digest = blake3::hash(b"admitted-output").to_hex().to_string();
    let admission = RemoteOutputAdmissionReport {
        request_id: request.request.request_id.clone(),
        output_digest_blake3: output_digest.clone(),
        builder_signing_key_id: "builder-key".to_string(),
        trust_basis: RemoteOutputTrustBasis {
            key_id: "builder-key".to_string(),
            key_material_digest_blake3: None,
        },
        store_prefix: request.request.store_prefix.clone(),
        outputs: Vec::new(),
        transfer_artifacts: Vec::new(),
        streamed_manifest: None,
        transfer: full_transfer_report(1, "builder-key", None),
    };
    let evidence = external_batch_composition_evidence(&mut state, &response.dispatch_id_blake3, &binding, &admission)
        .expect("composition evidence links only validated seams");
    let status = coordinator_status_snapshot("coordinator", 1, &state, &[], &[]).expect("external status renders");
    let plan =
        external_batch_plan_report(&state.external_batch_attempts[&response.dispatch_id_blake3].submit_operation);
    let encoded = serde_json::to_string(&status).expect("status serializes");

    assert_eq!(plan.schema, EXTERNAL_BATCH_PLAN_REPORT_SCHEMA);
    assert_eq!(plan.resources.cpu_units, TEST_RESOURCE_CPU_UNITS);
    assert_eq!(evidence.output_admission_digest_blake3, output_digest);
    assert!(diagnostic.head_record_blake3.is_some());
    assert!(diagnostic.next_cursor > 0);
    assert!(evidence.non_claims.iter().any(|claim| claim.contains("do not authorize workers")));
    assert_eq!(status.external_batch_attempts.len(), 1);
    assert!(!encoded.contains("do-not-store"));
    assert!(!encoded.contains("private-key-material"));
}

fn fixture_remote_operator_coordinator_request(client: &RemoteLoopbackClient) -> RemoteCoordinatorBuildRequest {
    RemoteCoordinatorBuildRequest {
        request: client.request.clone(),
        required_system: DEFAULT_REMOTE_ACTION_SYSTEM.to_string(),
        required_features: vec!["kvm".to_string()],
        required_sandbox_mode: "bwrap".to_string(),
        required_network_mode: "off".to_string(),
        resource_requirements: None,
        locality_scope: None,
        trusted_output_keys: vec!["builder-key".to_string()],
        live_output_claims: vec!["claim-out".to_string()],
        wait_for_worker: false,
    }
}
