//! Transactional `mantle home apply` and `mantle home rollback` execution shell.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;

use mantle_home_core::BackupEntry;
use mantle_home_core::ConflictPolicy;
use mantle_home_core::FileOwnershipMode;
use mantle_home_core::GenerationExpectation;
use mantle_home_core::HomeApplyPlan;
use mantle_home_core::HomeGeneration;
use mantle_home_core::HomeLedger;
use mantle_home_core::HomeManifest;
use mantle_home_core::HomeRollbackPlan;
use mantle_home_core::MAX_CONTENT_BYTES;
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
use mantle_home_core::plan_home_apply;
use mantle_home_core::plan_home_rollback;
use serde::Serialize;

use crate::errors::RunError;
use crate::home_cmd::manifest_io::collect_manifest_snapshot;
use crate::home_cmd::manifest_io::metadata_mode;
use crate::home_cmd::manifest_io::read_bounded_bytes;
use crate::home_cmd::manifest_io::read_bounded_utf8;
use crate::home_cmd::manifest_io::verify_no_symlink_escape;
use crate::home_cmd::storage::atomic_write_bytes;
use crate::home_cmd::storage::atomic_write_symlink;
use crate::home_cmd::storage::lock_home_state;
use crate::home_cmd::storage::read_optional_ledger;
use crate::home_cmd::storage::read_verified_blob;
use crate::home_cmd::storage::store_blob;
use crate::home_cmd::storage::write_ledger_atomically;

const LATTICE_BIN: &str = "lattice";
const MAX_PREFLIGHT_SOURCE_BYTES: u64 = 4 * 1024 * 1024;

/// Whether to execute `manifest.preflight_workflow` before applying changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PreflightPolicy {
    Run,
    Skip,
}

/// Inputs for transactional `mantle home apply`.
pub(super) struct ApplyRequest<'a> {
    pub(super) manifest: &'a HomeManifest,
    pub(super) manifest_dir: &'a Path,
    pub(super) home_dir: &'a Path,
    pub(super) state_dir: &'a Path,
    pub(super) expectation: GenerationExpectation,
    pub(super) conflict_policy: ConflictPolicy,
    pub(super) preflight_policy: PreflightPolicy,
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
    pub(super) error: Option<String>,
}

struct JournalEntry {
    rel_path: String,
    previous: BackupEntry,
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

    if !plan.has_changes && ledger.active_generation.is_some() {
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
) -> Result<RollbackOutcome, RunError> {
    let _lock = lock_home_state(state_dir)?;
    let mut ledger = read_optional_ledger(state_dir)?
        .ok_or_else(|| RunError::Build("no mantle home generations recorded in state directory".to_string()))?;
    let plan = plan_home_rollback(&ledger, target_gen).map_err(|err| RunError::Build(err.to_string()))?;
    if plan.is_noop {
        return Ok(RollbackOutcome {
            ok: true,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.target_generation,
            is_noop: true,
            plan,
            hooks_executed: Vec::new(),
            error: None,
        });
    }

    preflight_verify_rollback_blobs(state_dir, &plan)?;
    fs::create_dir_all(home_dir)
        .map_err(|err| RunError::Internal(format!("creating home directory '{}': {err}", home_dir.display())))?;

    let journal_cap = plan.files.len().saturating_add(plan.user_units.len());
    let mut journal = Vec::<JournalEntry>::with_capacity(journal_cap);

    if let Err(err) = apply_rollback_mutations(home_dir, state_dir, &plan, &mut journal) {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(RollbackOutcome {
            ok: false,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.from_generation,
            is_noop: false,
            plan,
            hooks_executed: Vec::new(),
            error: Some(detail),
        });
    }

    let (hooks_executed, hook_failure) = run_scheduled_hooks(home_dir, &plan.reload_hooks_to_run);
    if let Some(fail_msg) = hook_failure {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
        let detail = combine_rollback_message(&fail_msg, rb_err);
        return Ok(RollbackOutcome {
            ok: false,
            rolled_back: false,
            from_generation: plan.from_generation,
            active_generation: plan.from_generation,
            is_noop: false,
            plan,
            hooks_executed,
            error: Some(detail),
        });
    }

    ledger.active_generation = Some(plan.target_generation);
    if let Err(err) = write_ledger_atomically(state_dir, &ledger) {
        let rb_err = rollback_journal(home_dir, state_dir, &journal);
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
        error: None,
    })
}

fn commit_apply_transaction(
    req: &ApplyRequest<'_>,
    ledger: &mut HomeLedger,
    plan: HomeApplyPlan,
    is_preflight_ran: bool,
) -> Result<ApplyOutcome, RunError> {
    fs::create_dir_all(req.home_dir)
        .map_err(|err| RunError::Internal(format!("creating home directory '{}': {err}", req.home_dir.display())))?;

    let mut staged = stage_generation_blobs(req.manifest, req.state_dir, &plan)?;
    let journal_cap = plan.files.len().saturating_add(plan.user_units.len());
    let mut journal = Vec::<JournalEntry>::with_capacity(journal_cap);

    if let Err(err) = apply_planned_mutations(req, &plan, &mut staged, &mut journal) {
        let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(rollback_apply_outcome(plan, is_preflight_ran, Vec::new(), detail));
    }

    let (hooks_executed, hook_failure) = run_scheduled_hooks(req.home_dir, &plan.reload_hooks_to_run);
    if let Some(fail_msg) = hook_failure {
        let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
        let detail = combine_rollback_message(&fail_msg, rb_err);
        return Ok(rollback_apply_outcome(plan, is_preflight_ran, hooks_executed, detail));
    }

    let new_gen_id = plan.next_generation;
    let generation = build_generation_record(req.manifest, &plan, staged);
    ledger.generations.insert(new_gen_id, generation);
    ledger.active_generation = Some(new_gen_id);
    ledger.next_generation = new_gen_id.saturating_add(1);
    if let Err(err) = write_ledger_atomically(req.state_dir, ledger) {
        let rb_err = rollback_journal(req.home_dir, req.state_dir, &journal);
        let detail = combine_rollback_message(err.message(), rb_err);
        return Ok(rollback_apply_outcome(plan, is_preflight_ran, hooks_executed, detail));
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
            Some(store_blob(state_dir, &bytes)?)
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
    let full_path = req.home_dir.join(&planned.path);
    let previous = capture_live_backup(&full_path, req.state_dir)?;
    if planned.adopted || (planned.action == PlanAction::Create && matches!(previous, BackupEntry::Absent)) {
        staged.backup_blobs.insert(planned.path.clone(), previous.clone());
    }
    journal.push(JournalEntry {
        rel_path: planned.path.clone(),
        previous,
    });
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
    let full_path = req.home_dir.join(&planned.path);
    let previous = capture_live_backup(&full_path, req.state_dir)?;
    if planned.adopted || (planned.action == PlanAction::Create && matches!(previous, BackupEntry::Absent)) {
        staged.backup_blobs.insert(planned.path.clone(), previous.clone());
    }
    journal.push(JournalEntry {
        rel_path: planned.path.clone(),
        previous,
    });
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
    let full_path = home_dir.join(&step.path);
    let previous = capture_live_backup(&full_path, state_dir)?;
    journal.push(JournalEntry {
        rel_path: step.path.clone(),
        previous,
    });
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
    let full_path = home_dir.join(&step.path);
    let previous = capture_live_backup(&full_path, state_dir)?;
    journal.push(JournalEntry {
        rel_path: step.path.clone(),
        previous,
    });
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
        if step.mode == FileOwnershipMode::Seeded || !matches!(step.action, PlanAction::Create | PlanAction::Update) {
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
            let _ = read_verified_blob(state_dir, blob_blake3)?;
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
            let _ = read_verified_blob(state_dir, blob_blake3)?;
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

fn capture_live_backup(full_path: &Path, state_dir: &Path) -> Result<BackupEntry, RunError> {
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
        return Ok(BackupEntry::Symlink {
            target: target.to_string_lossy().into_owned(),
        });
    }
    if meta.is_file() {
        let bytes = read_bounded_bytes(full_path, u64::from(MAX_CONTENT_BYTES))?;
        let blob_blake3 = store_blob(state_dir, &bytes)?;
        return Ok(BackupEntry::RegularFile {
            blob_blake3,
            permissions: metadata_mode(&meta),
        });
    }
    Err(RunError::Build(format!("refusing to overwrite non-file entry at '{}'", full_path.display())))
}

fn rollback_journal(home_dir: &Path, state_dir: &Path, journal: &[JournalEntry]) -> Result<(), String> {
    let mut failures = Vec::new();
    for entry in journal.iter().rev() {
        let dest = home_dir.join(&entry.rel_path);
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
        } => {
            let bytes = read_verified_blob(state_dir, blob_blake3)?;
            atomic_write_bytes(dest, &bytes, *permissions)
        }
    }
}

fn remove_file_if_exists(path: &Path) -> Result<(), RunError> {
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
    verify_no_symlink_escape(manifest_dir, rel_path, "preflight_workflow")?;
    let wf_path = manifest_dir.join(rel_path);
    let meta = fs::symlink_metadata(&wf_path)
        .map_err(|err| RunError::Build(format!("preflight_workflow '{}' not found: {err}", wf_path.display())))?;
    if !meta.is_file() {
        return Err(RunError::Build(format!("preflight_workflow '{}' must be a regular file", wf_path.display())));
    }
    let wf_name = extract_preflight_workflow_name(&wf_path)?;
    let temp_store = tempfile::tempdir()
        .map_err(|err| RunError::Internal(format!("creating ephemeral Lattice preflight data dir: {err}")))?;
    let import_out = Command::new(LATTICE_BIN)
        .arg("import")
        .arg("--data-dir")
        .arg(temp_store.path())
        .arg(&wf_path)
        .output()
        .map_err(|err| {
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
    let run_out = Command::new(LATTICE_BIN)
        .arg("run")
        .arg("--data-dir")
        .arg(temp_store.path())
        .arg("--allow-local-effects")
        .arg(&wf_name)
        .output()
        .map_err(|err| RunError::Build(format!("preflight_workflow: failed to invoke `{LATTICE_BIN} run`: {err}")))?;
    if !run_out.status.success() {
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        return Err(RunError::Build(format!("preflight_workflow '{wf_name}' failed: {}", stderr.trim())));
    }
    Ok(())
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

fn build_generation_record(manifest: &HomeManifest, plan: &HomeApplyPlan, staged: StagedGeneration) -> HomeGeneration {
    HomeGeneration {
        generation: plan.next_generation,
        parent_generation: plan.from_generation,
        user: manifest.user.clone(),
        manifest_blake3: plan.manifest_blake3.clone(),
        packages: manifest.packages.clone(),
        files: staged.file_records,
        user_units: staged.unit_records,
        credentials: manifest.credentials.clone(),
        reload_hooks: manifest.reload_hooks.clone(),
        backup_blobs: staged.backup_blobs,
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
        error: Some(format!(
            "refused to apply: {count} fail-closed conflict(s) detected (pass --adopt to back up and replace unmanaged targets)"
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
        error: Some(error),
    }
}

fn combine_rollback_message(primary: &str, rb_result: Result<(), String>) -> String {
    match rb_result {
        Ok(()) => format!("{primary}; automatically rolled back to prior state"),
        Err(rb_err) => format!("{primary}; rollback encountered errors: {rb_err}"),
    }
}
