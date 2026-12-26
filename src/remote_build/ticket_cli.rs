use std::collections::BTreeSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use serde::Serialize;
use zeroize::Zeroize as _;

use super::MAX_REMOTE_BUILD_TIME_SECS;
use super::MAX_REMOTE_UPLOAD_BYTES;
use super::authority_caveats;
use super::operation;
use super::print_json_or_human;
use super::remote_cli_now_unix_s;
use super::remote_cli_random_bytes;
use super::revoke_ticket;
use crate::errors::RunError;
use crate::remote_credential_state::load_ticket_state;
use crate::remote_credential_state::save_ticket_state;
use crate::remote_credentials::RemoteTicketView;
use crate::remote_credentials::TicketIssueInput;
use crate::remote_credentials::redacted_ticket_view;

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
pub(super) enum TicketDeliveryTarget {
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

struct CreateRemoteTicketInput<'a> {
    operation_plan: &'a operation::RemoteOperationPlan,
    state_dir: &'a Path,
    is_json_output: bool,
    delivery_target: TicketDeliveryTarget,
    issue: TicketIssueInput,
    secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest,
}

pub(super) fn cmd_remote_ticket(
    action: crate::RemoteTicketAction,
    state_dir: &Path,
    is_json_output: bool,
) -> Result<(), RunError> {
    let operation_plan = plan_remote_ticket_operation(&action)?;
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
        } => create_and_deliver_remote_ticket(CreateRemoteTicketInput {
            operation_plan: &operation_plan,
            state_dir,
            is_json_output,
            delivery_target: ticket_delivery_target(ticket_fd, interactive_operator_terminal_reveal)?,
            issue: TicketIssueInput {
                display_name,
                now_unix_s: remote_cli_now_unix_s("remote-ticket-create").map_err(RunError::Internal)?,
                ttl_secs,
                uses,
                max_build_time_secs,
                max_upload_bytes,
                bound_client_endpoint,
            },
            secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest {
                manifest_path: secret_manifest,
                profile: secret_profile,
                provider: secret_provider,
            },
        }),
        crate::RemoteTicketAction::List => list_remote_tickets(&operation_plan, state_dir, is_json_output),
        crate::RemoteTicketAction::Inspect { id } => {
            inspect_remote_ticket(&operation_plan, state_dir, &id, is_json_output)
        }
        crate::RemoteTicketAction::Revoke { id } => {
            revoke_remote_ticket(&operation_plan, state_dir, &id, is_json_output)
        }
        crate::RemoteTicketAction::MigrateLegacy {
            invalidate_legacy_tickets,
            dry_run,
        } => migrate_legacy_remote_tickets(MigrateLegacyTicketsInput {
            operation_plan: &operation_plan,
            state_dir,
            is_invalidate_legacy_tickets: invalidate_legacy_tickets,
            is_dry_run: dry_run,
            is_json_output,
        }),
        crate::RemoteTicketAction::RotateKeys {
            secret_manifest,
            secret_profile,
            secret_provider,
        } => rotate_remote_service_keys(
            &operation_plan,
            state_dir,
            is_json_output,
            crate::remote_service_secrets::RemoteServiceSecretRequest {
                manifest_path: secret_manifest,
                profile: secret_profile,
                provider: secret_provider,
            },
        ),
    }
}

fn plan_remote_ticket_operation(
    action: &crate::RemoteTicketAction,
) -> Result<operation::RemoteOperationPlan, RunError> {
    operation::plan(match action {
        crate::RemoteTicketAction::Create { .. } => operation::RemoteOperation::TicketCreate,
        crate::RemoteTicketAction::List => operation::RemoteOperation::TicketList,
        crate::RemoteTicketAction::Inspect { .. } => operation::RemoteOperation::TicketInspect,
        crate::RemoteTicketAction::Revoke { .. } => operation::RemoteOperation::TicketRevoke,
        crate::RemoteTicketAction::MigrateLegacy { dry_run: true, .. } => {
            operation::RemoteOperation::TicketMigratePreview
        }
        crate::RemoteTicketAction::MigrateLegacy { dry_run: false, .. } => operation::RemoteOperation::TicketMigrate,
        crate::RemoteTicketAction::RotateKeys { .. } => operation::RemoteOperation::RotateKeys,
    })
}

fn list_remote_tickets(
    operation_plan: &operation::RemoteOperationPlan,
    state_dir: &Path,
    is_json_output: bool,
) -> Result<(), RunError> {
    let state = load_ticket_state(state_dir)?;
    let views = state.tickets.values().map(redacted_ticket_view).collect::<Vec<_>>();
    operation::classify(operation_plan, operation::RemoteOperationFacts::Snapshot {
        source_records: state.tickets.len(),
        reported_records: views.len(),
    })?;
    print_json_or_human(&views, is_json_output)
}

fn inspect_remote_ticket(
    operation_plan: &operation::RemoteOperationPlan,
    state_dir: &Path,
    id: &str,
    is_json_output: bool,
) -> Result<(), RunError> {
    let state = load_ticket_state(state_dir)?;
    let ticket = state.tickets.get(id).ok_or_else(|| RunError::Internal(format!("unknown remote ticket {id}")))?;
    operation::classify(operation_plan, operation::RemoteOperationFacts::Identity {
        expected: id,
        observed: &ticket.id,
    })?;
    print_json_or_human(&redacted_ticket_view(ticket), is_json_output)
}

fn revoke_remote_ticket(
    operation_plan: &operation::RemoteOperationPlan,
    state_dir: &Path,
    id: &str,
    is_json_output: bool,
) -> Result<(), RunError> {
    let _ticket_state_guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
    let mut state = load_ticket_state(state_dir)?;
    let view = revoke_ticket(&mut state, id)?;
    save_ticket_state(state_dir, &state)?;
    operation::classify_ticket_state(operation_plan, &state, &load_ticket_state(state_dir)?)?;
    print_json_or_human(&view, is_json_output)
}

struct MigrateLegacyTicketsInput<'a> {
    operation_plan: &'a operation::RemoteOperationPlan,
    state_dir: &'a Path,
    is_invalidate_legacy_tickets: bool,
    is_dry_run: bool,
    is_json_output: bool,
}

fn migrate_legacy_remote_tickets(input: MigrateLegacyTicketsInput<'_>) -> Result<(), RunError> {
    let MigrateLegacyTicketsInput {
        operation_plan,
        state_dir,
        is_invalidate_legacy_tickets,
        is_dry_run,
        is_json_output,
    } = input;
    let report = crate::remote_credential_state::migrate_legacy_ticket_state(
        state_dir,
        is_invalidate_legacy_tickets,
        is_dry_run,
    )?;
    let persisted = if is_dry_run {
        None
    } else {
        Some(load_ticket_state(state_dir)?)
    };
    let missing_invalidations = persisted.as_ref().map_or_else(
        || {
            usize::from(
                usize::try_from(report.invalidated_ticket_count).ok() != Some(report.invalidated_ticket_ids.len()),
            )
        },
        |state| {
            report
                .invalidated_ticket_ids
                .iter()
                .filter(|id| !state.invalidated_legacy_ticket_ids.contains(*id))
                .count()
        },
    );
    operation::classify(operation_plan, operation::RemoteOperationFacts::Migration {
        dry_run: is_dry_run,
        executed: report.executed,
        missing_invalidations,
        schema: persisted.as_ref().map_or(report.next_schema_version, |state| state.schema_version),
        expected_schema: crate::remote_credentials::REMOTE_TICKET_STATE_SCHEMA_VERSION,
    })?;
    print_json_or_human(&report, is_json_output)
}

fn create_and_deliver_remote_ticket(input: CreateRemoteTicketInput<'_>) -> Result<(), RunError> {
    let CreateRemoteTicketInput {
        operation_plan,
        state_dir,
        is_json_output,
        delivery_target,
        issue,
        secret_request,
    } = input;
    validate_remote_ticket_resource_limits(&issue)?;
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
    let planned = crate::remote_credentials::plan_ticket_issue(&state, issue, &entropy, &service_keys.verifier_key);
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
    print_json_or_human(&report, is_json_output)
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
    is_json_output: bool,
    secret_request: crate::remote_service_secrets::RemoteServiceSecretRequest,
) -> Result<(), RunError> {
    let service_keys = crate::remote_service_secrets::resolve_remote_service_keys_bounded(&secret_request)?;
    let _ticket_state_guard = crate::remote_credential_state::acquire_ticket_state_mutation_guard(state_dir)?;
    let mut state = load_ticket_state(state_dir)?;
    let active_key_id = service_keys.verifier_key.id().to_string();
    let retiring_key_ids = state.tickets.values().map(|ticket| ticket.verifier_key_id.clone()).collect::<BTreeSet<_>>();
    let mut invalidated_ticket_ids = Vec::with_capacity(state.tickets.len());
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
    print_json_or_human(&report, is_json_output)
}

pub(super) fn ticket_delivery_target(
    ticket_fd: Option<i32>,
    is_interactive_operator_terminal_reveal: bool,
) -> Result<TicketDeliveryTarget, RunError> {
    match (ticket_fd, is_interactive_operator_terminal_reveal) {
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
