//! Transactional `mantle home apply` and `mantle home rollback` execution shell.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use mantle_home_core::BackupEntry;
use mantle_home_core::ConflictPolicy;
use mantle_home_core::CredentialProvider;
use mantle_home_core::CredentialSpec;
use mantle_home_core::GenerationExpectation;
use mantle_home_core::HomeApplyPlan;
use mantle_home_core::HomeGeneration;
use mantle_home_core::HomeLedger;
use mantle_home_core::HomeManifest;
use mantle_home_core::HomeRollbackPlan;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::MAX_GENERATIONS;
use mantle_home_core::MAX_SOURCE_ASSET_BYTES;
use mantle_home_core::ManagedFileRecord;
use mantle_home_core::ManagedUnitRecord;
use mantle_home_core::MaterializationKind;
use mantle_home_core::PlanAction;
use mantle_home_core::PlannedFileAction;
use mantle_home_core::PlannedUnitAction;
use mantle_home_core::RollbackFileAction;
use mantle_home_core::RollbackUnitAction;
use mantle_home_core::ScheduledReloadHook;
use mantle_home_core::check_expected_generation;
use mantle_home_core::content_blake3;
use mantle_home_core::is_valid_systemd_user_drop_in_path;
use mantle_home_core::plan_home_apply;
use mantle_home_core::plan_home_rollback;
use serde::Serialize;
use zeroize::Zeroize;
use zeroize::Zeroizing;

use crate::aspen_vault_iroh::SecretFetchSpec;
use crate::aspen_vault_iroh::fetch_secrets_batch;
use crate::cli::current_dir_or_error;
use crate::errors::RunError;
use crate::home_cmd::manifest_io::collect_manifest_snapshot;
use crate::home_cmd::manifest_io::collect_rollback_snapshot;
use crate::home_cmd::manifest_io::metadata_mode;
use crate::home_cmd::manifest_io::read_bounded_bytes;
use crate::home_cmd::manifest_io::read_bounded_utf8;
use crate::home_cmd::manifest_io::validate_cli_path;
use crate::home_cmd::manifest_io::verify_home_target_no_symlink_escape;
use crate::home_cmd::manifest_io::verify_no_symlink_escape;
use crate::home_cmd::profile::cleanup_profile_dir;
use crate::home_cmd::profile::materialize_generation_profile;
use crate::home_cmd::profile::profile_symlink_matches;
use crate::home_cmd::profile::prune_orphaned_profiles;
use crate::home_cmd::profile::scan_package_bins;
use crate::home_cmd::profile::update_home_profile_symlink;
use crate::home_cmd::storage::atomic_write_bytes;
use crate::home_cmd::storage::atomic_write_symlink;
use crate::home_cmd::storage::ensure_private_dir;
use crate::home_cmd::storage::gc_unreferenced_blobs;
use crate::home_cmd::storage::lock_home_state;
use crate::home_cmd::storage::read_optional_ledger;
use crate::home_cmd::storage::read_verified_blob;
use crate::home_cmd::storage::restore_blob_to_file_atomically;
use crate::home_cmd::storage::store_blob;
use crate::home_cmd::storage::store_blob_from_file_nofollow;
use crate::home_cmd::storage::verify_blob_bounded;
use crate::home_cmd::storage::write_ledger_atomically;
use crate::home_cmd::systemd::can_sync_live_user_systemd;
use crate::home_cmd::systemd::reconcile_wants_symlinks;
use crate::home_cmd::systemd::sync_user_systemd_units;
use crate::home_cmd::systemd::wants_symlinks_in_sync;

const LATTICE_BIN: &str = "lattice";
const MANTLE_BIN_ENV: &str = "MANTLE_BIN";
const SYSTEMCTL_BIN: &str = "systemctl";
const MAX_PREFLIGHT_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_REPO_ROOT_SEARCH_DEPTH: usize = 64;
const CREDENTIAL_FILE_MODE: u32 = 0o600;
const RUNTIME_CREDS_SUBDIR: &str = "mantle-home/credentials";
#[cfg(target_os = "linux")]
const TMPFS_MAGIC: u64 = 0x0102_1994;
#[cfg(target_os = "linux")]
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Whether to execute `manifest.preflight_workflow` before applying changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PreflightPolicy {
    Run,
    Skip,
}

/// Whether to execute scheduled reactive `reload_hooks` after materializing files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HooksPolicy {
    Run,
    Skip,
}

/// Whether to materialize `aspen-vault-iroh` credentials into tmpfs or record them as pending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CredentialsPolicy {
    Materialize,
    Skip,
}

/// Inputs for transactional `mantle home apply`.
pub(super) struct ApplyRequest<'a> {
    pub(super) manifest: &'a HomeManifest,
    pub(super) manifest_dir: &'a Path,
    pub(super) home_dir: &'a Path,
    pub(super) state_dir: &'a Path,
    pub(super) runtime_dir: Option<&'a Path>,
    pub(super) store_prefix: Option<&'a Path>,
    pub(super) expectation: GenerationExpectation,
    pub(super) conflict_policy: ConflictPolicy,
    pub(super) preflight_policy: PreflightPolicy,
    pub(super) hooks_policy: HooksPolicy,
    pub(super) credentials_policy: CredentialsPolicy,
}

/// Result of executing one early-cutoff reactive reload hook.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct HookRunRecord {
    pub(super) name: String,
    pub(super) argv: Vec<String>,
    pub(super) trigger_paths: Vec<String>,
    pub(super) succeeded: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) stderr: String,
}

/// Structured result of `mantle home apply` (including fail-closed conflicts and auto-rollback).
#[derive(Clone, Debug, Serialize)]
pub(super) struct ApplyOutcome {
    pub(super) ok: bool,
    pub(super) applied: bool,
    pub(super) rolled_back: bool,
    pub(super) from_generation: Option<u64>,
    pub(super) active_generation: Option<u64>,
    pub(super) manifest_blake3: String,
    pub(super) preflight_ran: bool,
    pub(super) plan: HomeApplyPlan,
    pub(super) hooks_executed: Vec<HookRunRecord>,
    pub(super) hooks_skipped: Vec<ScheduledReloadHook>,
    pub(super) units_reloaded: Vec<String>,
    pub(super) units_skipped: Vec<String>,
    pub(super) profile_dir: Option<String>,
    pub(super) profile_bins_count: usize,
    pub(super) credentials_materialized: Vec<String>,
    pub(super) credentials_skipped: Vec<String>,
    pub(super) error: Option<String>,
}

/// Structured result of `mantle home rollback`.
#[derive(Clone, Debug, Serialize)]
pub(super) struct RollbackOutcome {
    pub(super) ok: bool,
    pub(super) rolled_back: bool,
    pub(super) from_generation: u64,
    pub(super) active_generation: u64,
    pub(super) is_noop: bool,
    pub(super) plan: HomeRollbackPlan,
    pub(super) hooks_executed: Vec<HookRunRecord>,
    pub(super) units_reloaded: Vec<String>,
    pub(super) units_skipped: Vec<String>,
    pub(super) profile_dir: Option<String>,
    pub(super) error: Option<String>,
}

pub(super) struct JournalEntry {
    pub(super) rel_path: String,
    pub(super) previous: BackupEntry,
}

/// Execute transactional `mantle home apply` with fail-closed conflicts, CAS fence, optional
/// Lattice preflight, early-cutoff reactive hooks, and automatic rollback on any failure.
pub(super) fn execute_apply(req: &ApplyRequest<'_>) -> Result<ApplyOutcome, RunError> {
    let initial_ledger = read_optional_ledger(req.state_dir)?;
    let initial_active = initial_ledger.as_ref().and_then(|ledger| ledger.active_generation);
    check_expected_generation(req.expectation, initial_active).map_err(|err| RunError::Build(err.to_string()))?;

    let initial_snap = collect_manifest_snapshot(req.home_dir, req.manifest, initial_ledger.as_ref())?;
    let initial_plan = plan_home_apply(req.manifest, initial_ledger.as_ref(), &initial_snap, req.conflict_policy)
        .map_err(|err| RunError::Eval(err.to_string()))?;
    if !initial_plan.conflicts.is_empty() {
        return Ok(conflict_outcome(initial_plan));
    }

    let mut is_preflight_ran = false;
    if req.preflight_policy == PreflightPolicy::Run
        && let Some(rel_wf) = &req.manifest.preflight_workflow
    {
        execute_preflight_workflow(req.manifest_dir, rel_wf)?;
        is_preflight_ran = true;
    }

    if let Ok(rel_state) = req.state_dir.strip_prefix(req.home_dir) {
        verify_no_symlink_escape(req.home_dir, rel_state, "home state_dir")?;
    }
    let _lock = lock_home_state(req.state_dir)?;
    let mut ledger = read_optional_ledger(req.state_dir)?.unwrap_or_else(HomeLedger::empty);
    check_expected_generation(req.expectation, ledger.active_generation)
        .map_err(|err| RunError::Build(err.to_string()))?;

    let snap = collect_manifest_snapshot(req.home_dir, req.manifest, Some(&ledger))?;
    let plan = plan_home_apply(req.manifest, Some(&ledger), &snap, req.conflict_policy)
        .map_err(|err| RunError::Eval(err.to_string()))?;
    if !plan.conflicts.is_empty() {
        return Ok(conflict_outcome(plan));
    }

    let has_file_or_unit_mutation = plan
        .files
        .iter()
        .any(|f| matches!(f.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove))
        || plan
            .user_units
            .iter()
            .any(|u| matches!(u.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove));
    let has_manifest_change = ledger.active().is_none_or(|g| g.manifest_blake3 != plan.manifest_blake3);
    let has_hooks_to_flush = req.hooks_policy == HooksPolicy::Run && !plan.reload_hooks_to_run.is_empty();
    let can_flush_units = req.hooks_policy == HooksPolicy::Run && can_sync_live_user_systemd(req.home_dir);
    let has_units_to_flush = can_flush_units && (!plan.changed_units.is_empty() || !plan.removed_units.is_empty());
    let has_wants_drift = !wants_symlinks_in_sync(req.home_dir, &req.manifest.enabled_user_units);
    let has_profile_drift =
        !profile_symlink_matches(req.home_dir, ledger.active().and_then(|g| g.profile_dir.as_deref()));
    let has_creds_to_materialize = !req.manifest.credentials.is_empty()
        && req.credentials_policy == CredentialsPolicy::Materialize
        && (ledger.active().is_some_and(|g| !g.pending_credentials.is_empty())
            || !all_credentials_present_on_runtime_dir(req));

    let needs_apply = ledger.active_generation.is_none()
        || has_file_or_unit_mutation
        || has_manifest_change
        || has_hooks_to_flush
        || has_units_to_flush
        || has_wants_drift
        || has_profile_drift
        || has_creds_to_materialize;

    if !needs_apply {
        let skipped_hooks = if req.hooks_policy == HooksPolicy::Skip {
            plan.reload_hooks_to_run.clone()
        } else {
            Vec::new()
        };
        let skipped_units = if req.hooks_policy == HooksPolicy::Skip || !can_flush_units {
            plan.changed_units.clone()
        } else {
            Vec::new()
        };
        let skipped_creds = if req.credentials_policy == CredentialsPolicy::Skip {
            req.manifest.credentials.keys().cloned().collect()
        } else {
            Vec::new()
        };
        let active_profile_dir = ledger.active().and_then(|g| g.profile_dir.clone());
        let active_profile_bins = ledger.active().map_or(0, |g| g.profile_bins.len());
        return Ok(ApplyOutcome {
            ok: true,
            applied: false,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: ledger.active_generation,
            manifest_blake3: plan.manifest_blake3.clone(),
            preflight_ran: is_preflight_ran,
            plan,
            hooks_executed: Vec::new(),
            hooks_skipped: skipped_hooks,
            units_reloaded: Vec::new(),
            units_skipped: skipped_units,
            profile_dir: active_profile_dir,
            profile_bins_count: active_profile_bins,
            credentials_materialized: Vec::new(),
            credentials_skipped: skipped_creds,
            error: None,
        });
    }

    commit_apply_transaction(req, &mut ledger, plan, is_preflight_ran)
}

/// Execute atomic `mantle home rollback` to `target_gen` (or `active - 1`).
pub(super) fn execute_rollback(
    home_dir: &Path,
    state_dir: &Path,
    target_gen: Option<u64>,
    conflict_policy: ConflictPolicy,
) -> Result<RollbackOutcome, RunError> {
    if let Ok(rel_state) = state_dir.strip_prefix(home_dir) {
        verify_no_symlink_escape(home_dir, rel_state, "home state_dir")?;
    }
    let _lock = lock_home_state(state_dir)?;
    let mut ledger = read_optional_ledger(state_dir)?
        .ok_or_else(|| RunError::Build("no mantle home generations recorded in state directory".to_string()))?;
    let snapshot = collect_rollback_snapshot(home_dir, &ledger, target_gen)?;
    let plan = plan_home_rollback(&ledger, target_gen, &snapshot, conflict_policy)
        .map_err(|err| RunError::Build(err.to_string()))?;
    if !plan.conflicts.is_empty() {
        return Ok(rollback_conflict_outcome(plan));
    }
    let target_profile_dir = ledger.generations.get(&plan.target_generation).and_then(|g| g.profile_dir.clone());
    if plan.is_noop {
        return Ok(RollbackOutcome {
            ok: true,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.target_generation,
            is_noop: true,
            plan,
            hooks_executed: Vec::new(),
            units_reloaded: Vec::new(),
            units_skipped: Vec::new(),
            profile_dir: target_profile_dir,
            error: None,
        });
    }

    let active_enabled = ledger
        .generations
        .get(&plan.from_generation)
        .map(|g| g.enabled_user_units.clone())
        .unwrap_or_default();
    let target_enabled = ledger
        .generations
        .get(&plan.target_generation)
        .map(|g| g.enabled_user_units.clone())
        .unwrap_or_default();

    preflight_verify_rollback_blobs(state_dir, &plan)?;
    fs::create_dir_all(home_dir)
        .map_err(|err| RunError::Internal(format!("creating home directory '{}': {err}", home_dir.display())))?;

    let journal_cap = plan.files.len().saturating_add(plan.user_units.len()).saturating_add(8);
    let mut journal = Vec::<JournalEntry>::with_capacity(journal_cap);
    let units_changed = plan
        .user_units
        .iter()
        .any(|u| matches!(u.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove))
        || plan.files.iter().any(|f| {
            matches!(f.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove)
                && is_valid_systemd_user_drop_in_path(&f.path)
        });

    let target_profile_path = target_profile_dir
        .as_deref()
        .map(Path::new)
        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_dir()));

    let mut wants_changed = false;
    let mutate_res = apply_rollback_mutations(home_dir, state_dir, &plan, &mut journal)
        .and_then(|()| {
            wants_changed = reconcile_wants_symlinks(
                home_dir,
                state_dir,
                Some(&active_enabled),
                &target_enabled,
                &mut journal,
                None,
            )?;
            Ok(())
        })
        .and_then(|()| update_home_profile_symlink(home_dir, state_dir, target_profile_path, &mut journal, None, None));

    if let Err(err) = mutate_res {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
        maybe_daemon_reload_user_systemd(home_dir, units_changed || wants_changed);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(RollbackOutcome {
            ok: false,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.from_generation,
            is_noop: false,
            plan,
            hooks_executed: Vec::new(),
            units_reloaded: Vec::new(),
            units_skipped: Vec::new(),
            profile_dir: None,
            error: Some(detail),
        });
    }

    let systemd_sync = sync_user_systemd_units(
        home_dir,
        &plan.changed_units,
        &plan.removed_units,
        units_changed || wants_changed,
        false,
    );

    let (hooks_executed, hook_failure) = run_scheduled_hooks(home_dir, &plan.reload_hooks_to_run);
    if let Some(fail_msg) = hook_failure {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
        maybe_daemon_reload_user_systemd(home_dir, units_changed || wants_changed);
        let detail = combine_rollback_message(&fail_msg, rb_err);
        return Ok(RollbackOutcome {
            ok: false,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.from_generation,
            is_noop: false,
            plan,
            hooks_executed,
            units_reloaded: systemd_sync.units_reloaded,
            units_skipped: systemd_sync.units_skipped,
            profile_dir: None,
            error: Some(detail),
        });
    }

    ledger.active_generation = Some(plan.target_generation);
    if let Err(err) = write_ledger_atomically(state_dir, &ledger) {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
        maybe_daemon_reload_user_systemd(home_dir, units_changed || wants_changed);
        return Err(RunError::Internal(combine_rollback_message(err.message(), rb_err)));
    }

    Ok(RollbackOutcome {
        ok: true,
        rolled_back: true,
        from_generation: plan.from_generation,
        active_generation: plan.target_generation,
        is_noop: false,
        plan,
        hooks_executed,
        units_reloaded: systemd_sync.units_reloaded,
        units_skipped: systemd_sync.units_skipped,
        profile_dir: target_profile_path.map(|p| p.display().to_string()),
        error: None,
    })
}

fn commit_apply_transaction(
    req: &ApplyRequest<'_>,
    ledger: &mut HomeLedger,
    plan: HomeApplyPlan,
    is_preflight_ran: bool,
) -> Result<ApplyOutcome, RunError> {
    // Validate packages & detect binary collisions BEFORE mutating any `$HOME` files.
    let profile_bins = match scan_package_bins(&req.manifest.packages, req.store_prefix) {
        Ok(bins) => bins,
        Err(err) => {
            return Ok(preflight_apply_failure(plan, is_preflight_ran, err.message().to_string()));
        }
    };

    // Validate tmpfs runtime dir & fetch Iroh credentials BEFORE mutating any `$HOME` files so
    // non-tmpfs runtime dirs or unreachable vaults fail closed without side effects.
    let prepared_creds =
        if !req.manifest.credentials.is_empty() && req.credentials_policy == CredentialsPolicy::Materialize {
            match prepare_credentials_for_tmpfs(req.runtime_dir, &req.manifest.credentials) {
                Ok(prepared) => Some(prepared),
                Err(err) => {
                    return Ok(preflight_apply_failure(plan, is_preflight_ran, err.message().to_string()));
                }
            }
        } else {
            None
        };

    fs::create_dir_all(req.home_dir)
        .map_err(|err| RunError::Internal(format!("creating home directory '{}': {err}", req.home_dir.display())))?;

    let mut staged = stage_generation_blobs(req.manifest, req.state_dir, &plan)?;
    let new_gen_id = plan.next_generation;
    let staged_profile_dir = if !req.manifest.packages.is_empty() {
        Some(materialize_generation_profile(req.state_dir, new_gen_id, &profile_bins)?)
    } else {
        None
    };

    let journal_cap = plan.files.len().saturating_add(plan.user_units.len()).saturating_add(8);
    let mut journal = Vec::<JournalEntry>::with_capacity(journal_cap);
    let units_changed = plan
        .user_units
        .iter()
        .any(|u| matches!(u.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove))
        || plan.files.iter().any(|f| {
            matches!(f.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove)
                && is_valid_systemd_user_drop_in_path(&f.path)
        });
    let prev_enabled = ledger.active().map(|g| g.enabled_user_units.clone());
    let prev_profile_dir = ledger.active().and_then(|g| g.profile_dir.clone());

    let mut wants_changed = false;
    let mutate_res = apply_planned_mutations(req, &plan, &mut staged, &mut journal)
        .and_then(|()| {
            wants_changed = reconcile_wants_symlinks(
                req.home_dir,
                req.state_dir,
                prev_enabled.as_ref(),
                &req.manifest.enabled_user_units,
                &mut journal,
                Some(&mut staged.backup_blobs),
            )?;
            Ok(())
        })
        .and_then(|()| {
            update_home_profile_symlink(
                req.home_dir,
                req.state_dir,
                staged_profile_dir.as_deref(),
                &mut journal,
                Some(&mut staged.backup_blobs),
                prev_profile_dir.as_deref(),
            )
        });

    if let Err(err) = mutate_res {
        let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
        if let Some(ref dir) = staged_profile_dir {
            cleanup_profile_dir(dir);
        }
        maybe_daemon_reload_user_systemd(req.home_dir, units_changed || wants_changed);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(rollback_apply_outcome(plan, is_preflight_ran, Vec::new(), detail));
    }

    let (credentials_materialized, credentials_skipped, pending_credentials) = if let Some(prepared) = prepared_creds {
        match write_prepared_credentials(prepared) {
            Ok(names) => (names, Vec::new(), Vec::new()),
            Err(err) => {
                let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
                if let Some(ref dir) = staged_profile_dir {
                    cleanup_profile_dir(dir);
                }
                maybe_daemon_reload_user_systemd(req.home_dir, units_changed || wants_changed);
                let detail = combine_rollback_message(err.message(), rb_err);
                return Ok(rollback_apply_outcome(plan, is_preflight_ran, Vec::new(), detail));
            }
        }
    } else if !req.manifest.credentials.is_empty() && req.credentials_policy == CredentialsPolicy::Skip {
        let names: Vec<String> = req.manifest.credentials.keys().cloned().collect();
        (Vec::new(), names.clone(), names)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    let skip_hooks = req.hooks_policy == HooksPolicy::Skip;
    let systemd_sync = sync_user_systemd_units(
        req.home_dir,
        &plan.changed_units,
        &plan.removed_units,
        units_changed || wants_changed,
        skip_hooks,
    );
    let mut pending_units = if skip_hooks {
        plan.changed_units.clone()
    } else if !systemd_sync.bus_synced {
        systemd_sync.units_skipped.clone()
    } else {
        Vec::new()
    };
    pending_units.sort();
    pending_units.dedup();

    let (hooks_executed, hooks_skipped, pending_hooks) = if skip_hooks {
        let mut pending: Vec<String> = plan.reload_hooks_to_run.iter().map(|h| h.name.clone()).collect();
        pending.sort();
        pending.dedup();
        (Vec::new(), plan.reload_hooks_to_run.clone(), pending)
    } else {
        let (executed, hook_failure) = run_scheduled_hooks(req.home_dir, &plan.reload_hooks_to_run);
        if let Some(fail_msg) = hook_failure {
            let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
            if let Some(ref dir) = staged_profile_dir {
                cleanup_profile_dir(dir);
            }
            maybe_daemon_reload_user_systemd(req.home_dir, units_changed || wants_changed);
            let detail = combine_rollback_message(&fail_msg, rb_err);
            return Ok(rollback_apply_outcome(plan, is_preflight_ran, executed, detail));
        }
        (executed, Vec::new(), Vec::new())
    };

    let profile_bins_count = profile_bins.len();
    let profile_dir_str = staged_profile_dir.as_ref().map(|p| p.display().to_string());
    let generation = build_generation_record(BuildGenerationInputs {
        manifest: req.manifest,
        plan: &plan,
        staged,
        profile_bins,
        profile_dir: profile_dir_str.clone(),
        pending_hooks,
        pending_credentials,
        pending_units,
    });
    let pruned = ledger.prune_oldest_non_active(MAX_GENERATIONS.saturating_sub(1));
    ledger.generations.insert(new_gen_id, generation);
    ledger.active_generation = Some(new_gen_id);
    ledger.next_generation = new_gen_id.saturating_add(1);
    if let Err(err) = write_ledger_atomically(req.state_dir, ledger) {
        let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
        if let Some(ref dir) = staged_profile_dir {
            cleanup_profile_dir(dir);
        }
        maybe_daemon_reload_user_systemd(req.home_dir, units_changed || wants_changed);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(rollback_apply_outcome(plan, is_preflight_ran, hooks_executed, detail));
    }

    if !pruned.is_empty() {
        if let Err(err) = gc_unreferenced_blobs(req.state_dir, ledger) {
            tracing::debug!("post-prune blob GC warning: {}", err.message());
        }
        if let Err(err) = prune_orphaned_profiles(req.state_dir, ledger) {
            tracing::debug!("post-prune profile GC warning: {}", err.message());
        }
    }

    Ok(ApplyOutcome {
        ok: true,
        applied: true,
        rolled_back: false,
        from_generation: plan.from_generation,
        active_generation: Some(new_gen_id),
        manifest_blake3: plan.manifest_blake3.clone(),
        preflight_ran: is_preflight_ran,
        plan,
        hooks_executed,
        hooks_skipped,
        units_reloaded: systemd_sync.units_reloaded,
        units_skipped: systemd_sync.units_skipped,
        profile_dir: profile_dir_str,
        profile_bins_count,
        credentials_materialized,
        credentials_skipped,
        error: None,
    })
}

struct StagedGeneration {
    file_records: BTreeMap<String, ManagedFileRecord>,
    unit_records: BTreeMap<String, ManagedUnitRecord>,
    backup_blobs: BTreeMap<String, BackupEntry>,
}

fn stage_generation_blobs(
    manifest: &HomeManifest,
    state_dir: &Path,
    plan: &HomeApplyPlan,
) -> Result<StagedGeneration, RunError> {
    let mut file_records = BTreeMap::new();
    for planned in &plan.files {
        if planned.action == PlanAction::Remove {
            continue;
        }
        let Some(spec) = manifest.files.get(&planned.path) else {
            continue;
        };
        let Some(desired_digest) = &planned.desired_blake3 else {
            continue;
        };
        let blob_blake3 = if planned.materialization == MaterializationKind::RegularFile {
            let bytes = resolve_file_payload_bytes(spec)?;
            let actual_digest = content_blake3(&bytes);
            if actual_digest != *desired_digest {
                return Err(RunError::Build(format!(
                    "source content changed between snapshot and staging for '{}': planned {desired_digest}, got {actual_digest}",
                    planned.path
                )));
            }
            let stored_digest = store_blob(state_dir, &bytes)?;
            if stored_digest != *desired_digest {
                return Err(RunError::Build(format!(
                    "staged blob digest mismatch for '{}': planned {desired_digest}, stored {stored_digest}",
                    planned.path
                )));
            }
            Some(stored_digest)
        } else {
            None
        };
        file_records.insert(planned.path.clone(), ManagedFileRecord {
            path: planned.path.clone(),
            mode: planned.mode,
            materialization: planned.materialization,
            blake3: desired_digest.clone(),
            permissions: planned.desired_permissions,
            symlink_target: planned.desired_symlink_target.clone(),
            blob_blake3,
            reload_hook: planned.reload_hook.clone(),
        });
    }

    let mut unit_records = BTreeMap::new();
    for planned in &plan.user_units {
        if planned.action == PlanAction::Remove {
            continue;
        }
        let Some(unit_text) = manifest.user_units.get(&planned.unit_name) else {
            continue;
        };
        let Some(desired_digest) = &planned.desired_blake3 else {
            continue;
        };
        let blob = store_blob(state_dir, unit_text.as_bytes())?;
        if blob != *desired_digest {
            return Err(RunError::Build(format!(
                "staged unit blob digest mismatch for '{}': planned {desired_digest}, stored {blob}",
                planned.unit_name
            )));
        }
        unit_records.insert(planned.unit_name.clone(), ManagedUnitRecord {
            unit_name: planned.unit_name.clone(),
            path: planned.path.clone(),
            blake3: desired_digest.clone(),
            blob_blake3: blob,
            permissions: planned.desired_permissions,
        });
    }

    Ok(StagedGeneration {
        file_records,
        unit_records,
        backup_blobs: BTreeMap::new(),
    })
}

fn apply_planned_mutations(
    req: &ApplyRequest<'_>,
    plan: &HomeApplyPlan,
    staged: &mut StagedGeneration,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    for planned in &plan.files {
        apply_one_planned_file(req, planned, staged, journal)?;
    }
    for planned in &plan.user_units {
        apply_one_planned_unit(req, planned, staged, journal)?;
    }
    Ok(())
}

fn apply_one_planned_file(
    req: &ApplyRequest<'_>,
    planned: &PlannedFileAction,
    staged: &mut StagedGeneration,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    if !matches!(planned.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove) {
        return Ok(());
    }
    let rel_path = Path::new(&planned.path);
    verify_home_target_no_symlink_escape(req.home_dir, rel_path, "home target")?;
    let full_path = req.home_dir.join(rel_path);
    let previous = capture_live_backup(&full_path, req.state_dir)?;
    if planned.adopted || (planned.action == PlanAction::Create && matches!(previous, BackupEntry::Absent)) {
        staged.backup_blobs.insert(planned.path.clone(), previous.clone());
    }
    journal.push(JournalEntry {
        rel_path: planned.path.clone(),
        previous,
    });
    verify_home_target_no_symlink_escape(req.home_dir, rel_path, "home target")?;
    if planned.action == PlanAction::Remove {
        return remove_file_if_exists(&full_path);
    }
    let Some(record) = staged.file_records.get(&planned.path) else {
        return Err(RunError::Internal(format!("missing staged file record for '{}'", planned.path)));
    };
    materialize_file_record(req.state_dir, &full_path, record)
}

fn apply_one_planned_unit(
    req: &ApplyRequest<'_>,
    planned: &PlannedUnitAction,
    staged: &mut StagedGeneration,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    if !matches!(planned.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove) {
        return Ok(());
    }
    let rel_path = Path::new(&planned.path);
    verify_home_target_no_symlink_escape(req.home_dir, rel_path, "home target")?;
    let full_path = req.home_dir.join(rel_path);
    let previous = capture_live_backup(&full_path, req.state_dir)?;
    if planned.adopted || (planned.action == PlanAction::Create && matches!(previous, BackupEntry::Absent)) {
        staged.backup_blobs.insert(planned.path.clone(), previous.clone());
    }
    journal.push(JournalEntry {
        rel_path: planned.path.clone(),
        previous,
    });
    verify_home_target_no_symlink_escape(req.home_dir, rel_path, "home target")?;
    if planned.action == PlanAction::Remove {
        return remove_file_if_exists(&full_path);
    }
    let Some(record) = staged.unit_records.get(&planned.unit_name) else {
        return Err(RunError::Internal(format!("missing staged unit record for '{}'", planned.unit_name)));
    };
    let bytes = read_verified_blob(req.state_dir, &record.blob_blake3)?;
    atomic_write_bytes(&full_path, &bytes, record.permissions)
}

fn apply_rollback_mutations(
    home_dir: &Path,
    state_dir: &Path,
    plan: &HomeRollbackPlan,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    for step in &plan.files {
        apply_one_rollback_file(home_dir, state_dir, step, journal)?;
    }
    for step in &plan.user_units {
        apply_one_rollback_unit(home_dir, state_dir, step, journal)?;
    }
    Ok(())
}

fn apply_one_rollback_file(
    home_dir: &Path,
    state_dir: &Path,
    step: &RollbackFileAction,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    if !matches!(step.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove) {
        return Ok(());
    }
    let rel_path = Path::new(&step.path);
    verify_home_target_no_symlink_escape(home_dir, rel_path, "home target")?;
    let full_path = home_dir.join(rel_path);
    let previous = capture_live_backup(&full_path, state_dir)?;
    journal.push(JournalEntry {
        rel_path: step.path.clone(),
        previous,
    });
    verify_home_target_no_symlink_escape(home_dir, rel_path, "home target")?;
    if let Some(record) = &step.restore_record {
        return materialize_file_record(state_dir, &full_path, record);
    }
    if let Some(backup) = &step.restore_backup {
        return restore_backup_entry(state_dir, &full_path, backup);
    }
    remove_file_if_exists(&full_path)
}

fn apply_one_rollback_unit(
    home_dir: &Path,
    state_dir: &Path,
    step: &RollbackUnitAction,
    journal: &mut Vec<JournalEntry>,
) -> Result<(), RunError> {
    if !matches!(step.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove) {
        return Ok(());
    }
    let rel_path = Path::new(&step.path);
    verify_home_target_no_symlink_escape(home_dir, rel_path, "home target")?;
    let full_path = home_dir.join(rel_path);
    let previous = capture_live_backup(&full_path, state_dir)?;
    journal.push(JournalEntry {
        rel_path: step.path.clone(),
        previous,
    });
    verify_home_target_no_symlink_escape(home_dir, rel_path, "home target")?;
    if let Some(record) = &step.restore_record {
        let bytes = read_verified_blob(state_dir, &record.blob_blake3)?;
        return atomic_write_bytes(&full_path, &bytes, record.permissions);
    }
    if let Some(backup) = &step.restore_backup {
        return restore_backup_entry(state_dir, &full_path, backup);
    }
    remove_file_if_exists(&full_path)
}

fn preflight_verify_rollback_blobs(state_dir: &Path, plan: &HomeRollbackPlan) -> Result<(), RunError> {
    for step in &plan.files {
        if !matches!(step.action, PlanAction::Create | PlanAction::Update) {
            continue;
        }
        if let Some(record) = &step.restore_record
            && record.materialization == MaterializationKind::RegularFile
        {
            let blob = record
                .blob_blake3
                .as_deref()
                .ok_or_else(|| RunError::Internal(format!("rollback record for '{}' has no backup blob", step.path)))?;
            let _ = read_verified_blob(state_dir, blob)?;
        }
        if let Some(BackupEntry::RegularFile { blob_blake3, .. }) = &step.restore_backup {
            verify_blob_bounded(state_dir, blob_blake3, MAX_SOURCE_ASSET_BYTES)?;
        }
    }
    for step in &plan.user_units {
        if !matches!(step.action, PlanAction::Create | PlanAction::Update) {
            continue;
        }
        if let Some(record) = &step.restore_record {
            let _ = read_verified_blob(state_dir, &record.blob_blake3)?;
        }
        if let Some(BackupEntry::RegularFile { blob_blake3, .. }) = &step.restore_backup {
            verify_blob_bounded(state_dir, blob_blake3, MAX_SOURCE_ASSET_BYTES)?;
        }
    }
    Ok(())
}

fn materialize_file_record(state_dir: &Path, dest: &Path, record: &ManagedFileRecord) -> Result<(), RunError> {
    match record.materialization {
        MaterializationKind::Symlink => {
            let target = record.symlink_target.as_deref().ok_or_else(|| {
                RunError::Internal(format!("symlink record for '{}' missing symlink_target", record.path))
            })?;
            atomic_write_symlink(dest, target)
        }
        MaterializationKind::RegularFile => {
            let blob = record.blob_blake3.as_deref().ok_or_else(|| {
                RunError::Internal(format!("regular file record for '{}' missing blob_blake3", record.path))
            })?;
            let bytes = read_verified_blob(state_dir, blob)?;
            let mode = match record.permissions {
                Some(mode) => mode,
                None => mantle_home_core::DEFAULT_REACTIVE_MODE,
            };
            atomic_write_bytes(dest, &bytes, mode)
        }
    }
}

pub(super) fn capture_live_backup(full_path: &Path, state_dir: &Path) -> Result<BackupEntry, RunError> {
    let meta = match fs::symlink_metadata(full_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BackupEntry::Absent),
        Err(err) => {
            return Err(RunError::Internal(format!("capturing backup for '{}': {err}", full_path.display())));
        }
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(full_path)
            .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", full_path.display())))?;
        let target_utf8 = target
            .to_str()
            .ok_or_else(|| {
                RunError::Eval(format!(
                    "symlink '{}' has non-UTF-8 target path; refusing lossy backup",
                    full_path.display()
                ))
            })?
            .to_string();
        return Ok(BackupEntry::Symlink { target: target_utf8 });
    }
    if meta.is_file() {
        let (blob_blake3, fd_meta) = store_blob_from_file_nofollow(state_dir, full_path, MAX_SOURCE_ASSET_BYTES)?;
        return Ok(BackupEntry::RegularFile {
            blob_blake3,
            permissions: metadata_mode(&fd_meta),
        });
    }
    Err(RunError::Build(format!("refusing to overwrite non-file entry at '{}'", full_path.display())))
}

fn rollback_journal(home_dir: &Path, state_dir: &Path, journal: &[JournalEntry]) -> Result<(), String> {
    let mut failures = Vec::new();
    for entry in journal.iter().rev() {
        let rel_path = Path::new(&entry.rel_path);
        if let Err(err) = verify_home_target_no_symlink_escape(home_dir, rel_path, "home rollback target") {
            failures.push(format!("{}: {}", entry.rel_path, err.message()));
            continue;
        }
        let dest = home_dir.join(rel_path);
        if let Err(err) = restore_backup_entry(state_dir, &dest, &entry.previous) {
            failures.push(format!("{}: {}", entry.rel_path, err.message()));
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    Err(failures.join("; "))
}

fn restore_backup_entry(state_dir: &Path, dest: &Path, entry: &BackupEntry) -> Result<(), RunError> {
    match entry {
        BackupEntry::Absent => remove_file_if_exists(dest),
        BackupEntry::Symlink { target } => atomic_write_symlink(dest, target),
        BackupEntry::RegularFile {
            blob_blake3,
            permissions,
        } => restore_blob_to_file_atomically(state_dir, blob_blake3, dest, *permissions, MAX_SOURCE_ASSET_BYTES),
    }
}

pub(super) fn remove_file_if_exists(path: &Path) -> Result<(), RunError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RunError::Internal(format!("removing '{}': {err}", path.display()))),
    }
}

fn run_scheduled_hooks(home_dir: &Path, hooks: &[ScheduledReloadHook]) -> (Vec<HookRunRecord>, Option<String>) {
    let mut records = Vec::with_capacity(hooks.len());
    for hook in hooks {
        let Some((program, args)) = hook.argv.split_first() else {
            let msg = format!("reload_hook '{}' has empty argv", hook.name);
            return (records, Some(msg));
        };
        let output = Command::new(program).args(args).env("HOME", home_dir).output();
        match output {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let is_ok = out.status.success();
                let exit_code = out.status.code();
                records.push(HookRunRecord {
                    name: hook.name.clone(),
                    argv: hook.argv.clone(),
                    trigger_paths: hook.trigger_paths.clone(),
                    succeeded: is_ok,
                    exit_code,
                    stderr: stderr.clone(),
                });
                if !is_ok {
                    let msg = format!(
                        "reload_hook '{}' failed (exit {:?}): {}",
                        hook.name,
                        exit_code,
                        if stderr.is_empty() {
                            "non-zero exit status"
                        } else {
                            &stderr
                        }
                    );
                    return (records, Some(msg));
                }
            }
            Err(err) => {
                let err_text = err.to_string();
                records.push(HookRunRecord {
                    name: hook.name.clone(),
                    argv: hook.argv.clone(),
                    trigger_paths: hook.trigger_paths.clone(),
                    succeeded: false,
                    exit_code: None,
                    stderr: err_text.clone(),
                });
                let msg = format!("reload_hook '{}' failed to spawn '{program}': {err_text}", hook.name);
                return (records, Some(msg));
            }
        }
    }
    (records, None)
}

fn execute_preflight_workflow(manifest_dir: &Path, rel_wf: &str) -> Result<(), RunError> {
    let rel_path = Path::new(rel_wf);
    let (root_dir, wf_path) = resolve_preflight_workflow_root(manifest_dir, rel_path)?;
    let meta = fs::symlink_metadata(&wf_path)
        .map_err(|err| RunError::Build(format!("preflight_workflow '{}' not found: {err}", wf_path.display())))?;
    if !meta.is_file() {
        return Err(RunError::Build(format!("preflight_workflow '{}' must be a regular file", wf_path.display())));
    }
    let wf_name = extract_preflight_workflow_name(&wf_path)?;
    let mantle_bin = std::env::current_exe()
        .map_err(|err| RunError::Internal(format!("preflight_workflow: resolving current executable: {err}")))?;
    let path_env = build_preflight_path_env(&mantle_bin);
    let temp_store = tempfile::tempdir()
        .map_err(|err| RunError::Internal(format!("creating ephemeral Lattice preflight data dir: {err}")))?;

    let mut import_cmd = Command::new(LATTICE_BIN);
    import_cmd
        .current_dir(&root_dir)
        .arg("import")
        .arg("--data-dir")
        .arg(temp_store.path())
        .arg("--")
        .arg(&wf_path)
        .env(MANTLE_BIN_ENV, &mantle_bin);
    if let Some(ref path_val) = path_env {
        import_cmd.env("PATH", path_val);
    }
    let import_out = import_cmd.output().map_err(|err| {
        RunError::Build(format!(
            "preflight_workflow: failed to invoke `{LATTICE_BIN} import` (use --skip-preflight to bypass): {err}"
        ))
    })?;
    if !import_out.status.success() {
        let stderr = String::from_utf8_lossy(&import_out.stderr);
        return Err(RunError::Build(format!(
            "preflight_workflow `{LATTICE_BIN} import` failed for '{}': {}",
            wf_path.display(),
            stderr.trim()
        )));
    }

    let mut mantle_binding = OsString::from(format!("{MANTLE_BIN_ENV}="));
    mantle_binding.push(mantle_bin.as_os_str());
    let mut run_cmd = Command::new(LATTICE_BIN);
    run_cmd
        .current_dir(&root_dir)
        .arg("run")
        .arg("--data-dir")
        .arg(temp_store.path())
        .arg("--allow-local-effects")
        .arg("--env")
        .arg(&mantle_binding)
        .env(MANTLE_BIN_ENV, &mantle_bin);
    if let Some(ref path_val) = path_env {
        let mut path_binding = OsString::from("PATH=");
        path_binding.push(path_val);
        run_cmd.arg("--env").arg(&path_binding).env("PATH", path_val);
    }
    let run_out =
        run_cmd.arg("--").arg(&wf_name).output().map_err(|err| {
            RunError::Build(format!("preflight_workflow: failed to invoke `{LATTICE_BIN} run`: {err}"))
        })?;
    if !run_out.status.success() {
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        return Err(RunError::Build(format!("preflight_workflow '{wf_name}' failed: {}", stderr.trim())));
    }
    Ok(())
}

fn resolve_preflight_workflow_root(manifest_dir: &Path, rel_path: &Path) -> Result<(PathBuf, PathBuf), RunError> {
    if let Some(found) = try_preflight_candidate(manifest_dir, rel_path)? {
        return Ok(found);
    }
    let repo_root = find_enclosing_repo_root(manifest_dir);
    if let Some(ref root) = repo_root
        && let Some(found) = try_preflight_candidate(root, rel_path)?
    {
        return Ok(found);
    }
    if let Ok(cwd) = current_dir_or_error()
        && manifest_dir.starts_with(&cwd)
        && cwd != manifest_dir
        && repo_root.as_ref().is_none_or(|root| cwd.starts_with(root))
        && let Some(found) = try_preflight_candidate(&cwd, rel_path)?
    {
        return Ok(found);
    }
    Err(RunError::Build(format!(
        "preflight_workflow '{}' not found relative to '{}' or its enclosing repo root",
        rel_path.display(),
        manifest_dir.display()
    )))
}

fn try_preflight_candidate(root: &Path, rel_path: &Path) -> Result<Option<(PathBuf, PathBuf)>, RunError> {
    verify_no_symlink_escape(root, rel_path, "preflight_workflow")?;
    let candidate = root.join(rel_path);
    match fs::symlink_metadata(&candidate) {
        Ok(_) => Ok(Some((root.to_path_buf(), candidate))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(RunError::Build(format!("preflight_workflow '{}' cannot be inspected: {err}", candidate.display())))
        }
    }
}

fn find_enclosing_repo_root(start_dir: &Path) -> Option<PathBuf> {
    for ancestor in start_dir.ancestors().skip(1).take(MAX_REPO_ROOT_SEARCH_DEPTH) {
        if fs::symlink_metadata(ancestor.join(".jj")).is_ok() || fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

fn build_preflight_path_env(mantle_bin: &Path) -> Option<OsString> {
    let bin_dir = mantle_bin.parent()?;
    if bin_dir.as_os_str().is_empty() {
        return None;
    }
    let mut entries = Vec::new();
    entries.push(bin_dir.to_path_buf());
    if let Some(existing) = std::env::var_os("PATH") {
        for item in std::env::split_paths(&existing) {
            if item != bin_dir {
                entries.push(item);
            }
        }
    }
    std::env::join_paths(entries).ok()
}

fn maybe_daemon_reload_user_systemd(home_dir: &Path, units_changed: bool) {
    if !units_changed {
        return;
    }
    let has_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|val| !val.is_empty());
    let has_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|val| !val.is_empty());
    if !has_dbus && !has_runtime_dir {
        return;
    }
    match Command::new(SYSTEMCTL_BIN).args(["--user", "daemon-reload"]).env("HOME", home_dir).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::debug!(
                "best-effort `systemctl --user daemon-reload` exited {:?}: {}",
                out.status.code(),
                stderr.trim()
            );
        }
        Err(err) => {
            tracing::debug!("best-effort `systemctl --user daemon-reload` unavailable: {err}");
        }
    }
}

fn extract_preflight_workflow_name(wf_path: &Path) -> Result<String, RunError> {
    let source = read_bounded_utf8(wf_path, MAX_PREFLIGHT_SOURCE_BYTES)?;
    if source.trim().is_empty() {
        return Err(RunError::Build(format!("preflight_workflow '{}' is empty", wf_path.display())));
    }
    let mut import_paths = Vec::<OsString>::with_capacity(2);
    if let Some(parent) = wf_path.parent()
        && !parent.as_os_str().is_empty()
    {
        import_paths.push(parent.as_os_str().to_os_string());
    }
    if let Ok(stdlib_dir) = crunch_eval::stdlib::stdlib_import_path() {
        import_paths.push(stdlib_dir.into_os_string());
    }
    let source_name = wf_path.display().to_string();
    if let Ok(json_text) = crunch_eval::evaluate_source_to_json(&source, &import_paths, &source_name)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_text)
        && let Some(name) = val
            .get("meta")
            .and_then(|meta| meta.get("name"))
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.trim().is_empty())
    {
        return Ok(name.to_string());
    }
    wf_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)
        .ok_or_else(|| RunError::Build(format!("cannot infer workflow name for '{}'", wf_path.display())))
}

fn resolve_file_payload_bytes(spec: &mantle_home_core::HomeFileSpec) -> Result<Vec<u8>, RunError> {
    if let Some(content) = &spec.content {
        return Ok(content.as_bytes().to_vec());
    }
    if let Some(src) = &spec.source_path {
        return read_bounded_bytes(Path::new(src), u64::from(MAX_CONTENT_BYTES));
    }
    Err(RunError::Internal("file spec has neither content nor source_path".to_string()))
}

struct PreparedCredentials {
    runtime_dir: PathBuf,
    items: Vec<(String, String, Zeroizing<Vec<u8>>)>,
}

fn prepare_credentials_for_tmpfs(
    explicit_runtime_dir: Option<&Path>,
    credentials: &BTreeMap<String, CredentialSpec>,
) -> Result<PreparedCredentials, RunError> {
    let runtime_dir = resolve_and_verify_tmpfs_runtime_dir(explicit_runtime_dir)?;
    let mut ordered = Vec::<(&str, &CredentialSpec, String)>::with_capacity(credentials.len());
    for (name, cred) in credentials {
        match cred.provider {
            CredentialProvider::AspenVaultIroh => {
                ordered.push((name.as_str(), cred, cred.secret_id()));
            }
        }
    }
    let specs: Vec<SecretFetchSpec<'_>> = ordered
        .iter()
        .map(|(_, cred, secret_id)| SecretFetchSpec {
            id: secret_id.as_str(),
            unit: cred.unit.as_str(),
            machine: None,
            capability_token: None,
        })
        .collect();
    let fetched = fetch_secrets_batch(&specs)
        .map_err(|err| RunError::Build(format!("fetching credentials over aspen-vault Iroh: {err}")))?;
    if fetched.len() != ordered.len() {
        return Err(RunError::Build(String::from("aspen-vault-iroh batch response count mismatch")));
    }
    let items = ordered
        .into_iter()
        .zip(fetched)
        .map(|((name, cred, _), secret)| (name.to_string(), cred.effective_runtime_rel_path(), secret))
        .collect();
    Ok(PreparedCredentials { runtime_dir, items })
}

fn write_prepared_credentials(mut prepared: PreparedCredentials) -> Result<Vec<String>, RunError> {
    let mantle_home_dir = prepared.runtime_dir.join("mantle-home");
    verify_no_symlink_escape(&prepared.runtime_dir, Path::new("mantle-home"), "runtime credential root")?;
    ensure_private_dir(&mantle_home_dir, "runtime mantle-home directory")?;

    let creds_root = prepared.runtime_dir.join(RUNTIME_CREDS_SUBDIR);
    verify_no_symlink_escape(&prepared.runtime_dir, Path::new(RUNTIME_CREDS_SUBDIR), "runtime credentials directory")?;
    ensure_private_dir(&creds_root, "runtime credentials directory")?;

    let mut written = Vec::with_capacity(prepared.items.len());
    for (cred_name, rel_str, mut secret_bytes) in prepared.items.drain(..) {
        let rel_path = Path::new(&rel_str);
        verify_no_symlink_escape(&creds_root, rel_path, "runtime credential path")?;
        let dest = creds_root.join(rel_path);
        ensure_private_ancestor_dirs(&creds_root, rel_path)?;
        let leaf_parent = dest.parent().unwrap_or(&creds_root);
        if let Err(err) = verify_path_is_tmpfs_or_ramfs(leaf_parent) {
            secret_bytes.zeroize();
            return Err(err);
        }
        if let Ok(meta) = fs::symlink_metadata(&dest)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            secret_bytes.zeroize();
            return Err(RunError::Build(format!(
                "refusing symlink or non-regular credential target '{}'",
                dest.display()
            )));
        }
        let write_res = atomic_write_bytes(&dest, &secret_bytes, CREDENTIAL_FILE_MODE);
        secret_bytes.zeroize();
        write_res?;
        written.push(cred_name);
    }
    Ok(written)
}

fn ensure_private_ancestor_dirs(root: &Path, rel_path: &Path) -> Result<(), RunError> {
    let Some(parent_rel) = rel_path.parent() else {
        return Ok(());
    };
    let mut cur = root.to_path_buf();
    for comp in parent_rel.components() {
        if let std::path::Component::Normal(part) = comp {
            cur.push(part);
            ensure_private_dir(&cur, "runtime credential subdirectory")?;
        }
    }
    Ok(())
}

fn all_credentials_present_on_runtime_dir(req: &ApplyRequest<'_>) -> bool {
    if req.manifest.credentials.is_empty() {
        return true;
    }
    let Ok(runtime_dir) = resolve_and_verify_tmpfs_runtime_dir(req.runtime_dir) else {
        return false;
    };
    let creds_root = runtime_dir.join(RUNTIME_CREDS_SUBDIR);
    for cred in req.manifest.credentials.values() {
        let dest = creds_root.join(cred.effective_runtime_rel_path());
        let ok = fs::symlink_metadata(&dest).is_ok_and(|meta| {
            !meta.file_type().is_symlink() && meta.is_file() && metadata_mode(&meta) == CREDENTIAL_FILE_MODE
        });
        if !ok {
            return false;
        }
    }
    true
}

fn resolve_and_verify_tmpfs_runtime_dir(explicit: Option<&Path>) -> Result<PathBuf, RunError> {
    let raw_dir = if let Some(dir) = explicit {
        validate_cli_path(dir, "--runtime-dir")?;
        if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            current_dir_or_error()?.join(dir)
        }
    } else {
        let env_dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).ok_or_else(|| {
            RunError::Build(String::from(
                "cannot materialize credentials: $XDG_RUNTIME_DIR is unset (pass --runtime-dir or --skip-credentials)",
            ))
        })?;
        let path = PathBuf::from(env_dir);
        if !path.is_absolute() {
            return Err(RunError::Build(format!(
                "$XDG_RUNTIME_DIR must be an absolute path, got '{}'",
                path.display()
            )));
        }
        path
    };

    let canonical = fs::canonicalize(&raw_dir).map_err(|err| {
        RunError::Build(format!(
            "runtime directory '{}' does not exist or cannot be resolved: {err}",
            raw_dir.display()
        ))
    })?;
    let meta = fs::metadata(&canonical)
        .map_err(|err| RunError::Build(format!("stat runtime directory '{}': {err}", canonical.display())))?;
    if !meta.is_dir() {
        return Err(RunError::Build(format!("runtime directory '{}' is not a directory", canonical.display())));
    }
    verify_path_is_tmpfs_or_ramfs(&canonical)?;
    Ok(canonical)
}

#[cfg(target_os = "linux")]
fn verify_path_is_tmpfs_or_ramfs(dir: &Path) -> Result<(), RunError> {
    let stat = rustix::fs::statfs(dir)
        .map_err(|err| RunError::Build(format!("statfs on runtime directory '{}': {err}", dir.display())))?;
    let magic = u64::try_from(stat.f_type).unwrap_or(0);
    if magic != TMPFS_MAGIC && magic != RAMFS_MAGIC {
        return Err(RunError::Build(format!(
            "refusing to materialize plaintext credentials outside tmpfs/ramfs: '{}' is on filesystem magic 0x{magic:x} (never write plaintext secrets to persistent disk)",
            dir.display()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_path_is_tmpfs_or_ramfs(_dir: &Path) -> Result<(), RunError> {
    Ok(())
}

struct BuildGenerationInputs<'a> {
    manifest: &'a HomeManifest,
    plan: &'a HomeApplyPlan,
    staged: StagedGeneration,
    profile_bins: BTreeMap<String, String>,
    profile_dir: Option<String>,
    pending_hooks: Vec<String>,
    pending_credentials: Vec<String>,
    pending_units: Vec<String>,
}

fn build_generation_record(inputs: BuildGenerationInputs<'_>) -> HomeGeneration {
    HomeGeneration {
        generation: inputs.plan.next_generation,
        parent_generation: inputs.plan.from_generation,
        user: inputs.manifest.user.clone(),
        manifest_blake3: inputs.plan.manifest_blake3.clone(),
        packages: inputs.manifest.packages.clone(),
        profile_bins: inputs.profile_bins,
        profile_dir: inputs.profile_dir,
        files: inputs.staged.file_records,
        user_units: inputs.staged.unit_records,
        enabled_user_units: inputs.manifest.enabled_user_units.clone(),
        credentials: inputs.manifest.credentials.clone(),
        reload_hooks: inputs.manifest.reload_hooks.clone(),
        backup_blobs: inputs.staged.backup_blobs,
        pending_hooks: inputs.pending_hooks,
        pending_credentials: inputs.pending_credentials,
        pending_units: inputs.pending_units,
    }
}

fn preflight_apply_failure(plan: HomeApplyPlan, is_preflight_ran: bool, error: String) -> ApplyOutcome {
    let from_generation = plan.from_generation;
    let manifest_blake3 = plan.manifest_blake3.clone();
    ApplyOutcome {
        ok: false,
        applied: false,
        rolled_back: false,
        from_generation,
        active_generation: from_generation,
        manifest_blake3,
        preflight_ran: is_preflight_ran,
        plan,
        hooks_executed: Vec::new(),
        hooks_skipped: Vec::new(),
        units_reloaded: Vec::new(),
        units_skipped: Vec::new(),
        profile_dir: None,
        profile_bins_count: 0,
        credentials_materialized: Vec::new(),
        credentials_skipped: Vec::new(),
        error: Some(error),
    }
}

fn conflict_outcome(plan: HomeApplyPlan) -> ApplyOutcome {
    let count = plan.conflicts.len();
    let from_generation = plan.from_generation;
    let manifest_blake3 = plan.manifest_blake3.clone();
    ApplyOutcome {
        ok: false,
        applied: false,
        rolled_back: false,
        from_generation,
        active_generation: from_generation,
        manifest_blake3,
        preflight_ran: false,
        plan,
        hooks_executed: Vec::new(),
        hooks_skipped: Vec::new(),
        units_reloaded: Vec::new(),
        units_skipped: Vec::new(),
        profile_dir: None,
        profile_bins_count: 0,
        credentials_materialized: Vec::new(),
        credentials_skipped: Vec::new(),
        error: Some(format!(
            "refused to apply: {count} fail-closed conflict(s) detected (pass --adopt to back up and replace unmanaged targets)"
        )),
    }
}

fn rollback_conflict_outcome(plan: HomeRollbackPlan) -> RollbackOutcome {
    let count = plan.conflicts.len();
    let from_generation = plan.from_generation;
    RollbackOutcome {
        ok: false,
        rolled_back: false,
        from_generation,
        active_generation: from_generation,
        is_noop: false,
        plan,
        hooks_executed: Vec::new(),
        units_reloaded: Vec::new(),
        units_skipped: Vec::new(),
        profile_dir: None,
        error: Some(format!(
            "refused to roll back: {count} fail-closed conflict(s) detected (pass --adopt to overwrite drifted or unmanaged targets)"
        )),
    }
}

fn rollback_apply_outcome(
    plan: HomeApplyPlan,
    is_preflight_ran: bool,
    hooks_executed: Vec<HookRunRecord>,
    error: String,
) -> ApplyOutcome {
    let from_generation = plan.from_generation;
    let manifest_blake3 = plan.manifest_blake3.clone();
    ApplyOutcome {
        ok: false,
        applied: false,
        rolled_back: true,
        from_generation,
        active_generation: from_generation,
        manifest_blake3,
        preflight_ran: is_preflight_ran,
        plan,
        hooks_executed,
        hooks_skipped: Vec::new(),
        units_reloaded: Vec::new(),
        units_skipped: Vec::new(),
        profile_dir: None,
        profile_bins_count: 0,
        credentials_materialized: Vec::new(),
        credentials_skipped: Vec::new(),
        error: Some(error),
    }
}

fn combine_rollback_message(primary: &str, rb_result: Result<(), String>) -> String {
    match rb_result {
        Ok(()) => format!("{primary}; automatically rolled back to prior state"),
        Err(rb_err) => format!("{primary}; rollback encountered errors: {rb_err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use mantle_home_core::FileOwnershipMode;
    use mantle_home_core::FilePermissions;
    use mantle_home_core::FsSnapshot;
    use mantle_home_core::HOME_MANIFEST_SCHEMA;
    use mantle_home_core::HOME_MANIFEST_VERSION;
    use mantle_home_core::HomeFileSpec;
    use mantle_home_core::SourceFileInfo;

    use super::*;

    #[test]
    fn stage_generation_blobs_fails_closed_on_source_path_toctou_modification() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("source.conf");
        let state_dir = tmp.path().join("state");
        fs::write(&src_path, b"original-v1\n").expect("write original");

        let mut files = BTreeMap::new();
        files.insert(String::from(".config/app.conf"), HomeFileSpec {
            mode: FileOwnershipMode::Reactive,
            source_path: Some(src_path.display().to_string()),
            content: None,
            permissions: Some(FilePermissions::from_mode(0o600).expect("mode")),
            reload_hook: None,
            blake3: None,
        });
        let manifest = HomeManifest {
            schema: HOME_MANIFEST_SCHEMA.to_string(),
            version: HOME_MANIFEST_VERSION,
            user: String::from("brittonr"),
            home_dir: None,
            packages: Vec::new(),
            files,
            user_units: BTreeMap::new(),
            enabled_user_units: BTreeMap::new(),
            credentials: BTreeMap::new(),
            preflight_workflow: None,
            reload_hooks: BTreeMap::new(),
        };

        let mut snap = FsSnapshot::empty();
        snap.source_digests.insert(src_path.display().to_string(), SourceFileInfo {
            blake3: content_blake3(b"original-v1\n"),
            size_bytes: 12,
        });
        let plan = plan_home_apply(&manifest, None, &snap, ConflictPolicy::FailClosed).expect("plan");

        // Mutate source_path AFTER snapshot/planning and BEFORE staging!
        fs::write(&src_path, b"tampered-after-snapshot\n").expect("tamper source");

        let err = stage_generation_blobs(&manifest, &state_dir, &plan)
            .err()
            .expect("TOCTOU modification must fail closed");
        assert!(
            err.message().contains("source content changed between snapshot and staging"),
            "unexpected error: {}",
            err.message()
        );
    }
}
