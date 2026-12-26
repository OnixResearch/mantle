//! Deterministic local fault-fixture command. This drives the real quota
//! filesystem adapter, not a hosted service, VM, or snapshot replay claim.
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use crunch_build::distributed::QuotaFixtureStep as Step;
use crunch_build::distributed::QuotaStoreFault as Fault;
use crunch_build::distributed::ResourceQuotaStore;
use crunch_build::distributed::run_quota_fault_fixture;
use crunch_remote_core::attempt::RemoteAttemptId;
use crunch_remote_core::attempt::RemoteFenceGeneration;
use crunch_remote_core::attempt::RemoteJobId;
use crunch_remote_core::resource_quota::Limits;
use crunch_remote_core::resource_quota::PendingReason;
use crunch_remote_core::resource_quota::QuotaError;
use crunch_remote_core::resource_quota::Reconciliation;
use crunch_remote_core::resource_quota::Reservation;
use crunch_remote_core::resource_quota::UnitSchedule;
use crunch_remote_core::resource_quota::Usage;
use crunch_remote_core::resource_quota::UsageEvent;
use mantle_application_contract::gateway_operations::GatewayOperationEvidence;

use crate::errors::RunError;

fn campaign_denied() -> RunError {
    RunError::Internal("gateway-fault-fixture-failed".into())
}

fn fixture_reservation(identity: &str) -> Result<Reservation, RunError> {
    Ok(Reservation {
        job: RemoteJobId::new(format!("fixture-job-{identity}")).map_err(|_| campaign_denied())?,
        attempt: RemoteAttemptId::new(format!("fixture-attempt-{identity}")).map_err(|_| campaign_denied())?,
        fence: RemoteFenceGeneration::new(1).map_err(|_| campaign_denied())?,
        project: "fixture-project".into(),
        account: "fixture-account".into(),
        request_digest: identity.into(),
        units: 10,
        schedule: UnitSchedule {
            version: 1,
            unit: "fixture-resource-unit".into(),
            window_id: "fixture-window".into(),
            window_start_s: 1000,
            window_end_s: 2000,
            cpu_ms_per_unit: 10,
            memory_byte_ms_per_unit: 1000,
            executor_output_bytes_per_unit: 10,
        },
    })
}

fn complete_usage_event(identity: &str, cpu_ms: u64) -> UsageEvent {
    UsageEvent::Complete {
        event_digest: identity.into(),
        usage: Usage {
            cpu_ms,
            memory_byte_ms: 0,
            executor_output_bytes: 0,
        },
        trusted_and_complete: true,
    }
}

fn build_quota_campaign_steps(reservation: &Reservation, identity: &str) -> Result<Vec<Step>, RunError> {
    let limits = Limits {
        project_units: 10,
        account_units: 10,
    };
    let completed = complete_usage_event(identity, 10);
    let mut interrupted = reservation.clone();
    interrupted.units = 9;
    let mut over_quota = reservation.clone();
    over_quota.attempt = RemoteAttemptId::new(format!("fixture-denied-{identity}")).map_err(|_| campaign_denied())?;
    let reserve = |res: Reservation, fault: Fault| Step::Reserve {
        reservation: res,
        limits,
        fault,
    };
    let reconcile = |event: UsageEvent, fault: Fault| Step::Reconcile {
        reservation: reservation.clone(),
        event,
        fault,
    };
    Ok(vec![
        reserve(interrupted, Fault::BeforePublish),
        Step::Reopen,
        reserve(reservation.clone(), Fault::None),
        reserve(reservation.clone(), Fault::None),
        reconcile(UsageEvent::WorkerLost, Fault::None),
        reconcile(completed.clone(), Fault::AfterPublish),
        Step::Reopen,
        reconcile(completed.clone(), Fault::None),
        reconcile(completed, Fault::None),
        reserve(over_quota, Fault::None),
        reconcile(complete_usage_event(identity, 20), Fault::None),
    ])
}

fn verify_quota_campaign_report(
    report: &crunch_build::distributed::QuotaFixtureReport,
    reservation: &Reservation,
    identity: &str,
    expected_steps: usize,
) -> Result<GatewayOperationEvidence, RunError> {
    if report.results.len() != expected_steps
        || report.results[0] != Err(QuotaError::StoreUnavailable)
        || report.results[5] != Err(QuotaError::StoreUncertain)
        || report.results[9] != Err(QuotaError::Denied)
        || report.results[10] != Err(QuotaError::Conflict)
    {
        return Err(campaign_denied());
    }
    let held = report.results[4].as_ref().map_err(|_| campaign_denied())?.as_ref().ok_or_else(campaign_denied)?;
    if held.reconciliation != Reconciliation::Pending(PendingReason::WorkerLost) {
        return Err(campaign_denied());
    }
    let settled = report.results[7].as_ref().map_err(|_| campaign_denied())?.as_ref().ok_or_else(campaign_denied)?;
    if settled.reconciliation
        != (Reconciliation::Settled {
            event_digest: identity.into(),
            charged_units: 1,
        })
        || report.results[7] != report.results[8]
        || report.ledger.entries.len() != 1
    {
        return Err(campaign_denied());
    }
    let summary = report.ledger.summary(reservation).map_err(|_| campaign_denied())?;
    if summary.project_charged != 1
        || summary.account_charged != 1
        || summary.project_reserved != 0
        || summary.account_reserved != 0
    {
        return Err(campaign_denied());
    }
    Ok(GatewayOperationEvidence::QuotaFixture {
        expected_steps,
        observed_steps: report.results.len(),
        expected_errors: 4,
        observed_errors: report.results.iter().filter(|result| result.is_err()).count(),
        ledger_entries: report.ledger.entries.len(),
        project_charged: summary.project_charged,
        account_charged: summary.account_charged,
        project_reserved: summary.project_reserved,
        account_reserved: summary.account_reserved,
    })
}

pub(crate) fn run_quota_campaign(
    directory: &Path,
    seed: u64,
) -> Result<(serde_json::Value, GatewayOperationEvidence), RunError> {
    // Existing directories are never reused: this fixture must not mutate an
    // operator's live ledger or silently overwrite previous campaign evidence.
    std::fs::DirBuilder::new().mode(0o700).create(directory).map_err(|_| campaign_denied())?;
    ResourceQuotaStore::provision(directory).map_err(|_| campaign_denied())?;
    let identity = blake3::hash(&seed.to_le_bytes()).to_hex().to_string();
    let reservation = fixture_reservation(&identity)?;
    let steps = build_quota_campaign_steps(&reservation, &identity)?;
    let report = run_quota_fault_fixture(directory, &steps).map_err(|_| campaign_denied())?;
    let evidence = verify_quota_campaign_report(&report, &reservation, &identity, steps.len())?;
    Ok((
        serde_json::json!({"schema":"mantle-resource-fault-fixture-v1","seed":seed,
        "schedule":"reserve-before-publish,reopen,reserve,duplicate-reserve,worker-loss,reconcile-after-publish,reopen,reconcile,duplicate-completion,quota-denial,conflicting-completion",
        "evidence_class":report.evidence_class,"results":report.results,"ledger":report.ledger,
        "non_claims":report.non_claims,"vm_execution":false,"snapshot_backed_replay":false}),
        evidence,
    ))
}
