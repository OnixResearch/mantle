//! Pure deterministic reconciliation, diff, status, and rollback planners.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::HomeError;
use crate::ledger::BackupEntry;
use crate::ledger::HomeGeneration;
use crate::ledger::HomeLedger;
use crate::ledger::ManagedFileRecord;
use crate::ledger::ManagedUnitRecord;
use crate::ledger::MaterializationKind;
use crate::schema::DEFAULT_UNIT_MODE;
use crate::schema::FileOwnershipMode;
use crate::schema::HOME_PROFILE_REL_PATH;
use crate::schema::HomeFileSpec;
use crate::schema::HomeManifest;
use crate::schema::content_blake3;
use crate::schema::unit_relative_path;
use crate::schema::unit_wants_relative_path;
use crate::snapshot::FsEntryState;
use crate::snapshot::FsSnapshot;

/// Whether unmanaged or locally modified files fail closed or are adopted (backed up).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    FailClosed,
    Adopt,
}

/// Planned reconciliation action for a single target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanAction {
    Create,
    Update,
    Keep,
    Remove,
    SeedSkip,
    Conflict,
}

/// Distinguishes regular manifest files, systemd user units, `.wants` links, and profiles.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApplyTargetKind {
    File,
    UserUnit,
    UserUnitWants,
    Profile,
}

/// Exact fail-closed reason why a target cannot be overwritten safely.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ConflictReason {
    UnmanagedRegularFile,
    UnmanagedSymlink {
        target: String,
    },
    LocallyModifiedManagedFile {
        expected_blake3: String,
        actual_blake3: String,
    },
    LocallyModifiedManagedSymlink {
        expected_target: String,
        actual_target: String,
    },
    TargetIsDirectory,
    ParentPathIsNotDirectory {
        blocking_ancestor: String,
    },
    NonRegularOrSpecialFile,
}

/// One conflict blocking an apply until resolved or explicitly adopted.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeConflict {
    pub path: String,
    pub target_kind: ApplyTargetKind,
    pub reason: ConflictReason,
}

/// Planned reconciliation entry for a manifest `files` target (or removed managed file).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlannedFileAction {
    pub path: String,
    pub mode: FileOwnershipMode,
    pub action: PlanAction,
    pub materialization: MaterializationKind,
    pub desired_blake3: Option<String>,
    pub previous_blake3: Option<String>,
    pub desired_permissions: Option<u32>,
    pub desired_symlink_target: Option<String>,
    pub source_path: Option<String>,
    pub reload_hook: Option<String>,
    pub digest_changed: bool,
    pub adopted: bool,
    pub conflict: Option<ConflictReason>,
}

/// Planned reconciliation entry for a systemd user unit under `.config/systemd/user/`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlannedUnitAction {
    pub unit_name: String,
    pub path: String,
    pub action: PlanAction,
    pub desired_blake3: Option<String>,
    pub previous_blake3: Option<String>,
    pub desired_permissions: u32,
    pub digest_changed: bool,
    pub adopted: bool,
    pub conflict: Option<ConflictReason>,
}

/// One early-cutoff reactive hook scheduled because at least one referencing reactive file changed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduledReloadHook {
    pub name: String,
    pub argv: Vec<String>,
    pub trigger_paths: Vec<String>,
}

/// Complete pure deterministic apply plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeApplyPlan {
    pub manifest_blake3: String,
    pub user: String,
    pub from_generation: Option<u64>,
    pub next_generation: u64,
    pub conflict_policy: ConflictPolicy,
    pub files: Vec<PlannedFileAction>,
    pub user_units: Vec<PlannedUnitAction>,
    pub conflicts: Vec<HomeConflict>,
    pub reload_hooks_to_run: Vec<ScheduledReloadHook>,
    #[serde(default)]
    pub changed_units: Vec<String>,
    #[serde(default)]
    pub removed_units: Vec<String>,
    pub has_changes: bool,
}

/// Planned rollback step for one file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RollbackFileAction {
    pub path: String,
    pub mode: FileOwnershipMode,
    pub action: PlanAction,
    pub restore_record: Option<ManagedFileRecord>,
    pub restore_backup: Option<BackupEntry>,
    pub digest_changed: bool,
    pub conflict: Option<ConflictReason>,
}

/// Planned rollback step for one systemd user unit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RollbackUnitAction {
    pub unit_name: String,
    pub path: String,
    pub action: PlanAction,
    pub restore_record: Option<ManagedUnitRecord>,
    pub restore_backup: Option<BackupEntry>,
    pub conflict: Option<ConflictReason>,
}

/// Complete deterministic rollback plan from active generation to a target generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeRollbackPlan {
    pub from_generation: u64,
    pub target_generation: u64,
    pub conflict_policy: ConflictPolicy,
    pub is_noop: bool,
    pub files: Vec<RollbackFileAction>,
    pub user_units: Vec<RollbackUnitAction>,
    pub conflicts: Vec<HomeConflict>,
    pub reload_hooks_to_run: Vec<ScheduledReloadHook>,
    #[serde(default)]
    pub changed_units: Vec<String>,
    #[serde(default)]
    pub removed_units: Vec<String>,
}

/// Exact drift classification for `mantle home diff` and `mantle home status`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriftKind {
    InSync,
    Missing,
    ContentChanged,
    PermissionsChanged,
    SymlinkTargetChanged,
    TypeMismatch,
    ExtraManaged,
    SeededPresent,
    UnmanagedConflict,
}

/// One entry in a diff or live-drift report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub target_kind: ApplyTargetKind,
    pub mode: Option<FileOwnershipMode>,
    pub drift: DriftKind,
    pub desired_blake3: Option<String>,
    pub actual_blake3: Option<String>,
    pub detail: String,
}

/// Pure diff report comparing a manifest against live disk and active generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeDiffReport {
    pub manifest_blake3: String,
    pub active_generation: Option<u64>,
    pub entries: Vec<DiffEntry>,
    pub drifted_count: u32,
    pub conflict_count: u32,
    pub in_sync: bool,
}

/// Tier and resource counts for `mantle home status`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TierCounts {
    pub immutable: u32,
    pub reactive: u32,
    pub seeded: u32,
    pub user_units: u32,
    pub packages: u32,
    pub credentials: u32,
    pub reload_hooks: u32,
}

/// Live status report for the currently active generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeStatusReport {
    pub active_generation: Option<u64>,
    pub generation_count: u32,
    pub user: Option<String>,
    pub manifest_blake3: Option<String>,
    pub tiers: TierCounts,
    pub drifted: Vec<DiffEntry>,
    pub clean: bool,
}

struct DesiredFile {
    materialization: MaterializationKind,
    blake3: String,
    permissions: Option<u32>,
    symlink_target: Option<String>,
}

struct PlanContext<'a> {
    manifest: &'a HomeManifest,
    active_gen: Option<&'a HomeGeneration>,
    fs_snapshot: &'a FsSnapshot,
    conflict_policy: ConflictPolicy,
}

struct PlanAccum {
    files: Vec<PlannedFileAction>,
    user_units: Vec<PlannedUnitAction>,
    conflicts: Vec<HomeConflict>,
}

struct FileTargetCtx<'a> {
    path: &'a str,
    spec: &'a HomeFileSpec,
    desired: &'a DesiredFile,
    prev: Option<&'a ManagedFileRecord>,
    policy: ConflictPolicy,
}

struct UnitTargetCtx<'a> {
    unit_name: &'a str,
    path: &'a str,
    desired_blake3: &'a str,
    prev: Option<&'a ManagedUnitRecord>,
    policy: ConflictPolicy,
}

struct RollbackContext<'a> {
    ledger: &'a HomeLedger,
    active: &'a HomeGeneration,
    target: &'a HomeGeneration,
    fs_snapshot: &'a FsSnapshot,
    conflict_policy: ConflictPolicy,
}

struct RollbackAccum {
    files: Vec<RollbackFileAction>,
    user_units: Vec<RollbackUnitAction>,
    conflicts: Vec<HomeConflict>,
}

/// Compute a pure deterministic reconciliation plan for `manifest` against `ledger_opt` and
/// `fs_snapshot` with fail-closed conflict detection and early-cutoff reactive hook selection.
pub fn plan_home_apply(
    manifest: &HomeManifest,
    ledger_opt: Option<&HomeLedger>,
    fs_snapshot: &FsSnapshot,
    conflict_policy: ConflictPolicy,
) -> Result<HomeApplyPlan, HomeError> {
    manifest.validate()?;
    if let Some(ledger) = ledger_opt {
        ledger.validate()?;
    }
    let active_gen = ledger_opt.and_then(HomeLedger::active);
    let from_generation = active_gen.map(|record| record.generation);
    let next_generation = match ledger_opt {
        Some(ledger) => ledger.next_generation,
        None => 1,
    };

    let ctx = PlanContext {
        manifest,
        active_gen,
        fs_snapshot,
        conflict_policy,
    };
    let active_files_len = active_gen.map_or(0, |record| record.files.len());
    let active_units_len = active_gen.map_or(0, |record| record.user_units.len());
    let file_cap = manifest.files.len().saturating_add(active_files_len);
    let unit_cap = manifest.user_units.len().saturating_add(active_units_len);
    let mut accum = PlanAccum {
        files: Vec::with_capacity(file_cap),
        user_units: Vec::with_capacity(unit_cap),
        conflicts: Vec::with_capacity(file_cap.saturating_add(unit_cap)),
    };

    plan_manifest_files(&ctx, &mut accum)?;
    plan_removed_files(&ctx, &mut accum);
    plan_manifest_units(&ctx, &mut accum);
    plan_removed_units(&ctx, &mut accum);
    check_apply_wants_conflicts(&ctx, &mut accum);
    check_apply_profile_conflicts(&ctx, &mut accum);

    let reload_hooks_to_run = select_early_cutoff_hooks(manifest, active_gen, &accum.files);
    let (changed_units, removed_units) = compute_apply_unit_lifecycle(manifest, active_gen, &accum.user_units);
    let manifest_blake3 = manifest.canonical_blake3();
    let has_changes =
        compute_has_changes(&ctx, &manifest_blake3, &accum, &reload_hooks_to_run, &changed_units, &removed_units);

    Ok(HomeApplyPlan {
        manifest_blake3,
        user: manifest.user.clone(),
        from_generation,
        next_generation,
        conflict_policy,
        files: accum.files,
        user_units: accum.user_units,
        conflicts: accum.conflicts,
        reload_hooks_to_run,
        changed_units,
        removed_units,
        has_changes,
    })
}

/// Resolve the rollback target generation ID (`target_gen` or active predecessor).
pub fn resolve_rollback_target_id(ledger: &HomeLedger, target_gen: Option<u64>) -> Result<u64, HomeError> {
    ledger.validate()?;
    let active_id = ledger.active_generation.ok_or(HomeError::NoActiveGeneration)?;
    let active = ledger.generations.get(&active_id).ok_or_else(|| HomeError::InvalidLedger {
        reason: format!("active generation {active_id} missing"),
    })?;
    resolve_rollback_target(ledger, active, target_gen)
}

/// Compute a pure deterministic rollback plan to `target_gen` (or active predecessor `gen - 1`),
/// preserving earliest `--adopt` backups across intermediate generations and failing closed on
/// live disk drift or unmanaged target collisions unless `conflict_policy ==
/// ConflictPolicy::Adopt`.
pub fn plan_home_rollback(
    ledger: &HomeLedger,
    target_gen: Option<u64>,
    fs_snapshot: &FsSnapshot,
    conflict_policy: ConflictPolicy,
) -> Result<HomeRollbackPlan, HomeError> {
    ledger.validate()?;
    let active_id = ledger.active_generation.ok_or(HomeError::NoActiveGeneration)?;
    let active = ledger.generations.get(&active_id).ok_or_else(|| HomeError::InvalidLedger {
        reason: format!("active generation {active_id} missing"),
    })?;
    let target_id = resolve_rollback_target(ledger, active, target_gen)?;
    let target = ledger.generations.get(&target_id).ok_or(HomeError::GenerationNotFound { requested: target_id })?;

    if target_id == active_id {
        return Ok(HomeRollbackPlan {
            from_generation: active_id,
            target_generation: target_id,
            conflict_policy,
            is_noop: true,
            files: Vec::new(),
            user_units: Vec::new(),
            conflicts: Vec::new(),
            reload_hooks_to_run: Vec::new(),
            changed_units: Vec::new(),
            removed_units: Vec::new(),
        });
    }

    let ctx = RollbackContext {
        ledger,
        active,
        target,
        fs_snapshot,
        conflict_policy,
    };
    let file_cap = target.files.len().saturating_add(active.files.len());
    let unit_cap = target.user_units.len().saturating_add(active.user_units.len());
    let mut accum = RollbackAccum {
        files: Vec::with_capacity(file_cap),
        user_units: Vec::with_capacity(unit_cap),
        conflicts: Vec::with_capacity(file_cap.saturating_add(unit_cap)),
    };

    plan_rollback_files(&ctx, &mut accum);
    plan_rollback_units(&ctx, &mut accum);
    check_rollback_wants_conflicts(&ctx, &mut accum);
    check_rollback_profile_conflicts(&ctx, &mut accum);
    let reload_hooks_to_run = select_rollback_hooks(target, &accum.files);
    let (changed_units, removed_units) = compute_rollback_unit_lifecycle(active, target, &accum.user_units);

    Ok(HomeRollbackPlan {
        from_generation: active_id,
        target_generation: target_id,
        conflict_policy,
        is_noop: false,
        files: accum.files,
        user_units: accum.user_units,
        conflicts: accum.conflicts,
        reload_hooks_to_run,
        changed_units,
        removed_units,
    })
}

/// Compute exact drift across `immutable`, `reactive`, `seeded` files and `user_units`.
pub fn plan_home_diff(
    manifest: &HomeManifest,
    ledger_opt: Option<&HomeLedger>,
    fs_snapshot: &FsSnapshot,
) -> Result<HomeDiffReport, HomeError> {
    let apply_plan = plan_home_apply(manifest, ledger_opt, fs_snapshot, ConflictPolicy::FailClosed)?;
    let total_cap = apply_plan.files.len().saturating_add(apply_plan.user_units.len());
    let mut entries = Vec::with_capacity(total_cap);
    let mut drifted_count: u32 = 0;
    let mut conflict_count: u32 = 0;

    for file in &apply_plan.files {
        let entry = diff_from_file_plan(file, fs_snapshot.entry_or_absent(&file.path));
        tally_diff_entry(&entry, &mut drifted_count, &mut conflict_count);
        entries.push(entry);
    }
    for unit in &apply_plan.user_units {
        let entry = diff_from_unit_plan(unit, fs_snapshot.entry_or_absent(&unit.path));
        tally_diff_entry(&entry, &mut drifted_count, &mut conflict_count);
        entries.push(entry);
    }
    let active_gen = ledger_opt.and_then(HomeLedger::active);
    for entry in collect_wants_diff_entries(manifest, active_gen, fs_snapshot) {
        tally_diff_entry(&entry, &mut drifted_count, &mut conflict_count);
        entries.push(entry);
    }
    if let Some(entry) = collect_profile_diff_entry(manifest, active_gen, fs_snapshot) {
        tally_diff_entry(&entry, &mut drifted_count, &mut conflict_count);
        entries.push(entry);
    }

    Ok(HomeDiffReport {
        manifest_blake3: apply_plan.manifest_blake3,
        active_generation: apply_plan.from_generation,
        entries,
        drifted_count,
        conflict_count,
        in_sync: drifted_count == 0,
    })
}

/// Report active generation summary, tier counts, and live drift against `fs_snapshot`.
pub fn plan_home_status(
    ledger_opt: Option<&HomeLedger>,
    fs_snapshot: &FsSnapshot,
) -> Result<HomeStatusReport, HomeError> {
    if let Some(ledger) = ledger_opt {
        ledger.validate()?;
    }
    let generation_count = match ledger_opt {
        Some(ledger) => to_u32_len(ledger.generations.len(), "generations")?,
        None => 0,
    };
    let Some(active) = ledger_opt.and_then(HomeLedger::active) else {
        return Ok(HomeStatusReport {
            active_generation: None,
            generation_count,
            user: None,
            manifest_blake3: None,
            tiers: empty_tier_counts(),
            drifted: Vec::new(),
            clean: true,
        });
    };

    let tiers = count_generation_tiers(active)?;
    let drifted = collect_live_drift(active, fs_snapshot);
    let is_clean = drifted.is_empty();

    Ok(HomeStatusReport {
        active_generation: Some(active.generation),
        generation_count,
        user: Some(active.user.clone()),
        manifest_blake3: Some(active.manifest_blake3.clone()),
        tiers,
        drifted,
        clean: is_clean,
    })
}

fn tally_diff_entry(entry: &DiffEntry, drifted_count: &mut u32, conflict_count: &mut u32) {
    if matches!(entry.drift, DriftKind::UnmanagedConflict) {
        *conflict_count = conflict_count.saturating_add(1);
        *drifted_count = drifted_count.saturating_add(1);
    } else if !matches!(entry.drift, DriftKind::InSync | DriftKind::SeededPresent) {
        *drifted_count = drifted_count.saturating_add(1);
    }
}

fn plan_manifest_files(ctx: &PlanContext<'_>, accum: &mut PlanAccum) -> Result<(), HomeError> {
    for (path, spec) in &ctx.manifest.files {
        let desired = resolve_desired_file(path, spec, ctx.fs_snapshot)?;
        let current = ctx.fs_snapshot.entry_or_absent(path);
        let target = FileTargetCtx {
            path,
            spec,
            desired: &desired,
            prev: ctx.active_gen.and_then(|record| record.files.get(path)),
            policy: ctx.conflict_policy,
        };
        let planned = classify_manifest_file(&target, current);
        if let Some(reason) = &planned.conflict {
            accum.conflicts.push(HomeConflict {
                path: path.clone(),
                target_kind: ApplyTargetKind::File,
                reason: reason.clone(),
            });
        }
        accum.files.push(planned);
    }
    Ok(())
}

fn resolve_desired_file(path: &str, spec: &HomeFileSpec, fs_snapshot: &FsSnapshot) -> Result<DesiredFile, HomeError> {
    if let Some(content) = &spec.content {
        return Ok(DesiredFile {
            materialization: MaterializationKind::RegularFile,
            blake3: content_blake3(content.as_bytes()),
            permissions: Some(spec.effective_permissions()),
            symlink_target: None,
        });
    }
    let Some(src) = &spec.source_path else {
        return Err(HomeError::MissingFileSource { path: path.to_string() });
    };
    let Some(info) = fs_snapshot.source_digests.get(src) else {
        return Err(HomeError::MissingSourceContent {
            path: path.to_string(),
            source_path: src.clone(),
        });
    };
    if let Some(expected) = &spec.blake3
        && expected != &info.blake3
    {
        return Err(HomeError::ContentDigestMismatch {
            path: path.to_string(),
            expected: expected.clone(),
            actual: info.blake3.clone(),
        });
    }
    if spec.mode == FileOwnershipMode::Immutable && spec.permissions.is_none() {
        return Ok(DesiredFile {
            materialization: MaterializationKind::Symlink,
            blake3: info.blake3.clone(),
            permissions: None,
            symlink_target: Some(src.clone()),
        });
    }
    if info.size_bytes > u64::from(crate::schema::MAX_CONTENT_BYTES) {
        return Err(HomeError::BoundExceeded {
            field: String::from("files.source_path"),
            limit: crate::schema::MAX_CONTENT_BYTES,
        });
    }
    Ok(DesiredFile {
        materialization: MaterializationKind::RegularFile,
        blake3: info.blake3.clone(),
        permissions: Some(spec.effective_permissions()),
        symlink_target: None,
    })
}

fn classify_manifest_file(target: &FileTargetCtx<'_>, current: &FsEntryState) -> PlannedFileAction {
    if let Some(blocker) = structural_conflict(current) {
        return build_file_conflict(target, None, blocker);
    }
    if target.spec.mode == FileOwnershipMode::Seeded {
        return classify_seeded_file(target, current);
    }
    match current {
        FsEntryState::Absent => PlannedFileAction {
            path: target.path.to_string(),
            mode: target.spec.mode,
            action: PlanAction::Create,
            materialization: target.desired.materialization,
            desired_blake3: Some(target.desired.blake3.clone()),
            previous_blake3: None,
            desired_permissions: target.desired.permissions,
            desired_symlink_target: target.desired.symlink_target.clone(),
            source_path: target.spec.source_path.clone(),
            reload_hook: target.spec.reload_hook.clone(),
            digest_changed: true,
            adopted: false,
            conflict: None,
        },
        FsEntryState::RegularFile { blake3, mode } => classify_existing_regular(target, blake3, *mode),
        FsEntryState::Symlink {
            target: disk_target,
            target_blake3,
        } => classify_existing_symlink(target, disk_target, target_blake3.as_deref()),
        FsEntryState::Directory | FsEntryState::SpecialFile | FsEntryState::ParentNotDirectory { .. } => {
            build_file_conflict(target, None, ConflictReason::NonRegularOrSpecialFile)
        }
    }
}

fn classify_seeded_file(target: &FileTargetCtx<'_>, current: &FsEntryState) -> PlannedFileAction {
    let (action, previous_blake3, is_digest_changed) = match current {
        FsEntryState::Absent => (PlanAction::Create, None, true),
        FsEntryState::RegularFile { blake3, .. } => (PlanAction::SeedSkip, Some(blake3.clone()), false),
        FsEntryState::Symlink { target_blake3, .. } => (PlanAction::SeedSkip, target_blake3.clone(), false),
        FsEntryState::Directory | FsEntryState::SpecialFile | FsEntryState::ParentNotDirectory { .. } => {
            return build_file_conflict(target, None, ConflictReason::NonRegularOrSpecialFile);
        }
    };
    PlannedFileAction {
        path: target.path.to_string(),
        mode: FileOwnershipMode::Seeded,
        action,
        materialization: target.desired.materialization,
        desired_blake3: Some(target.desired.blake3.clone()),
        previous_blake3,
        desired_permissions: target.desired.permissions,
        desired_symlink_target: target.desired.symlink_target.clone(),
        source_path: target.spec.source_path.clone(),
        reload_hook: target.spec.reload_hook.clone(),
        digest_changed: is_digest_changed,
        adopted: false,
        conflict: None,
    }
}

fn classify_existing_regular(target: &FileTargetCtx<'_>, disk_blake3: &str, disk_mode: u32) -> PlannedFileAction {
    let is_cleanly_managed = target.prev.is_some_and(|rec| {
        rec.mode != FileOwnershipMode::Seeded
            && rec.materialization == MaterializationKind::RegularFile
            && rec.blake3 == disk_blake3
    });
    if !is_cleanly_managed && target.policy == ConflictPolicy::FailClosed {
        let reason = match target.prev.filter(|rec| rec.mode != FileOwnershipMode::Seeded) {
            Some(rec) => ConflictReason::LocallyModifiedManagedFile {
                expected_blake3: rec.blake3.clone(),
                actual_blake3: disk_blake3.to_string(),
            },
            None => ConflictReason::UnmanagedRegularFile,
        };
        return build_file_conflict(target, Some(disk_blake3.to_string()), reason);
    }
    let is_exact_match = target.desired.materialization == MaterializationKind::RegularFile
        && disk_blake3 == target.desired.blake3
        && target.desired.permissions == Some(disk_mode);
    let action = if is_exact_match {
        PlanAction::Keep
    } else {
        PlanAction::Update
    };
    let is_digest_changed = disk_blake3 != target.desired.blake3;
    PlannedFileAction {
        path: target.path.to_string(),
        mode: target.spec.mode,
        action,
        materialization: target.desired.materialization,
        desired_blake3: Some(target.desired.blake3.clone()),
        previous_blake3: Some(disk_blake3.to_string()),
        desired_permissions: target.desired.permissions,
        desired_symlink_target: target.desired.symlink_target.clone(),
        source_path: target.spec.source_path.clone(),
        reload_hook: target.spec.reload_hook.clone(),
        digest_changed: is_digest_changed,
        adopted: !is_cleanly_managed,
        conflict: None,
    }
}

fn classify_existing_symlink(
    target: &FileTargetCtx<'_>,
    disk_target: &str,
    disk_target_blake3: Option<&str>,
) -> PlannedFileAction {
    let is_cleanly_managed = target.prev.is_some_and(|rec| {
        rec.mode != FileOwnershipMode::Seeded
            && rec.materialization == MaterializationKind::Symlink
            && rec.symlink_target.as_deref() == Some(disk_target)
    });
    if !is_cleanly_managed && target.policy == ConflictPolicy::FailClosed {
        let reason = match target.prev.filter(|rec| rec.mode != FileOwnershipMode::Seeded) {
            Some(rec) => ConflictReason::LocallyModifiedManagedSymlink {
                expected_target: rec.symlink_target.clone().unwrap_or_default(),
                actual_target: disk_target.to_string(),
            },
            None => ConflictReason::UnmanagedSymlink {
                target: disk_target.to_string(),
            },
        };
        return build_file_conflict(target, disk_target_blake3.map(str::to_string), reason);
    }
    let is_exact_match = target.desired.materialization == MaterializationKind::Symlink
        && target.desired.symlink_target.as_deref() == Some(disk_target)
        && disk_target_blake3 == Some(target.desired.blake3.as_str());
    let action = if is_exact_match {
        PlanAction::Keep
    } else {
        PlanAction::Update
    };
    let is_digest_changed = disk_target_blake3 != Some(target.desired.blake3.as_str());
    PlannedFileAction {
        path: target.path.to_string(),
        mode: target.spec.mode,
        action,
        materialization: target.desired.materialization,
        desired_blake3: Some(target.desired.blake3.clone()),
        previous_blake3: disk_target_blake3.map(str::to_string),
        desired_permissions: target.desired.permissions,
        desired_symlink_target: target.desired.symlink_target.clone(),
        source_path: target.spec.source_path.clone(),
        reload_hook: target.spec.reload_hook.clone(),
        digest_changed: is_digest_changed,
        adopted: !is_cleanly_managed,
        conflict: None,
    }
}

fn plan_removed_files(ctx: &PlanContext<'_>, accum: &mut PlanAccum) {
    let Some(active) = ctx.active_gen else {
        return;
    };
    for (path, prev) in &active.files {
        if ctx.manifest.files.contains_key(path) || prev.mode == FileOwnershipMode::Seeded {
            continue;
        }
        let current = ctx.fs_snapshot.entry_or_absent(path);
        if matches!(current, FsEntryState::Absent) {
            continue;
        }
        let planned = classify_removal_file(path, prev, current, ctx.conflict_policy);
        if let Some(reason) = &planned.conflict {
            accum.conflicts.push(HomeConflict {
                path: path.clone(),
                target_kind: ApplyTargetKind::File,
                reason: reason.clone(),
            });
        }
        accum.files.push(planned);
    }
}

fn classify_removal_file(
    path: &str,
    prev: &ManagedFileRecord,
    current: &FsEntryState,
    conflict_policy: ConflictPolicy,
) -> PlannedFileAction {
    if let Some(blocker) = structural_conflict(current) {
        return build_removed_file_conflict(path, prev, blocker);
    }
    let mismatch = managed_record_mismatch(prev, current);
    let was_modified = mismatch.is_some();
    if let Some(reason) = mismatch
        && conflict_policy == ConflictPolicy::FailClosed
    {
        return build_removed_file_conflict(path, prev, reason);
    }
    PlannedFileAction {
        path: path.to_string(),
        mode: prev.mode,
        action: PlanAction::Remove,
        materialization: prev.materialization,
        desired_blake3: None,
        previous_blake3: Some(prev.blake3.clone()),
        desired_permissions: None,
        desired_symlink_target: None,
        source_path: None,
        reload_hook: None,
        digest_changed: true,
        adopted: was_modified,
        conflict: None,
    }
}

fn build_removed_file_conflict(path: &str, prev: &ManagedFileRecord, reason: ConflictReason) -> PlannedFileAction {
    PlannedFileAction {
        path: path.to_string(),
        mode: prev.mode,
        action: PlanAction::Conflict,
        materialization: prev.materialization,
        desired_blake3: None,
        previous_blake3: Some(prev.blake3.clone()),
        desired_permissions: None,
        desired_symlink_target: None,
        source_path: None,
        reload_hook: None,
        digest_changed: false,
        adopted: false,
        conflict: Some(reason),
    }
}

fn plan_manifest_units(ctx: &PlanContext<'_>, accum: &mut PlanAccum) {
    for (unit_name, unit_text) in &ctx.manifest.user_units {
        let path = unit_relative_path(unit_name);
        let desired_blake3 = content_blake3(unit_text.as_bytes());
        let current = ctx.fs_snapshot.entry_or_absent(&path);
        let unit_ctx = UnitTargetCtx {
            unit_name,
            path: &path,
            desired_blake3: &desired_blake3,
            prev: ctx.active_gen.and_then(|record| record.user_units.get(unit_name)),
            policy: ctx.conflict_policy,
        };
        let planned = classify_unit(&unit_ctx, current);
        if let Some(reason) = &planned.conflict {
            accum.conflicts.push(HomeConflict {
                path,
                target_kind: ApplyTargetKind::UserUnit,
                reason: reason.clone(),
            });
        }
        accum.user_units.push(planned);
    }
}

fn classify_unit(ctx: &UnitTargetCtx<'_>, current: &FsEntryState) -> PlannedUnitAction {
    if let Some(blocker) = structural_conflict(current) {
        return build_unit_conflict(ctx, None, blocker);
    }
    match current {
        FsEntryState::Absent => PlannedUnitAction {
            unit_name: ctx.unit_name.to_string(),
            path: ctx.path.to_string(),
            action: PlanAction::Create,
            desired_blake3: Some(ctx.desired_blake3.to_string()),
            previous_blake3: None,
            desired_permissions: DEFAULT_UNIT_MODE,
            digest_changed: true,
            adopted: false,
            conflict: None,
        },
        FsEntryState::RegularFile { blake3, mode } => classify_existing_regular_unit(ctx, blake3, *mode),
        FsEntryState::Symlink { target, target_blake3 } => {
            classify_existing_symlink_unit(ctx, target, target_blake3.as_deref())
        }
        FsEntryState::Directory | FsEntryState::SpecialFile | FsEntryState::ParentNotDirectory { .. } => {
            build_unit_conflict(ctx, None, ConflictReason::NonRegularOrSpecialFile)
        }
    }
}

fn classify_existing_regular_unit(ctx: &UnitTargetCtx<'_>, disk_blake3: &str, disk_mode: u32) -> PlannedUnitAction {
    let is_cleanly_managed = ctx.prev.is_some_and(|rec| rec.blake3 == disk_blake3);
    if !is_cleanly_managed && ctx.policy == ConflictPolicy::FailClosed {
        let reason = match ctx.prev {
            Some(rec) => ConflictReason::LocallyModifiedManagedFile {
                expected_blake3: rec.blake3.clone(),
                actual_blake3: disk_blake3.to_string(),
            },
            None => ConflictReason::UnmanagedRegularFile,
        };
        return build_unit_conflict(ctx, Some(disk_blake3.to_string()), reason);
    }
    let is_exact_match = disk_blake3 == ctx.desired_blake3 && disk_mode == DEFAULT_UNIT_MODE;
    PlannedUnitAction {
        unit_name: ctx.unit_name.to_string(),
        path: ctx.path.to_string(),
        action: if is_exact_match {
            PlanAction::Keep
        } else {
            PlanAction::Update
        },
        desired_blake3: Some(ctx.desired_blake3.to_string()),
        previous_blake3: Some(disk_blake3.to_string()),
        desired_permissions: DEFAULT_UNIT_MODE,
        digest_changed: disk_blake3 != ctx.desired_blake3,
        adopted: !is_cleanly_managed,
        conflict: None,
    }
}

fn classify_existing_symlink_unit(
    ctx: &UnitTargetCtx<'_>,
    disk_target: &str,
    disk_target_blake3: Option<&str>,
) -> PlannedUnitAction {
    if ctx.policy == ConflictPolicy::FailClosed {
        return build_unit_conflict(ctx, disk_target_blake3.map(str::to_string), ConflictReason::UnmanagedSymlink {
            target: disk_target.to_string(),
        });
    }
    PlannedUnitAction {
        unit_name: ctx.unit_name.to_string(),
        path: ctx.path.to_string(),
        action: PlanAction::Update,
        desired_blake3: Some(ctx.desired_blake3.to_string()),
        previous_blake3: disk_target_blake3.map(str::to_string),
        desired_permissions: DEFAULT_UNIT_MODE,
        digest_changed: disk_target_blake3 != Some(ctx.desired_blake3),
        adopted: true,
        conflict: None,
    }
}

fn plan_removed_units(ctx: &PlanContext<'_>, accum: &mut PlanAccum) {
    let Some(active) = ctx.active_gen else {
        return;
    };
    for (unit_name, prev) in &active.user_units {
        if ctx.manifest.user_units.contains_key(unit_name) {
            continue;
        }
        let current = ctx.fs_snapshot.entry_or_absent(&prev.path);
        if matches!(current, FsEntryState::Absent) {
            continue;
        }
        let planned = classify_removed_unit(unit_name, prev, current, ctx.conflict_policy);
        if let Some(reason) = &planned.conflict {
            accum.conflicts.push(HomeConflict {
                path: prev.path.clone(),
                target_kind: ApplyTargetKind::UserUnit,
                reason: reason.clone(),
            });
        }
        accum.user_units.push(planned);
    }
}

fn classify_removed_unit(
    unit_name: &str,
    prev: &ManagedUnitRecord,
    current: &FsEntryState,
    policy: ConflictPolicy,
) -> PlannedUnitAction {
    if let Some(blocker) = structural_conflict(current) {
        return build_removed_unit_conflict(unit_name, prev, blocker);
    }
    let modified_reason = match current {
        FsEntryState::RegularFile { blake3, .. } if blake3 == &prev.blake3 => None,
        FsEntryState::RegularFile { blake3, .. } => Some(ConflictReason::LocallyModifiedManagedFile {
            expected_blake3: prev.blake3.clone(),
            actual_blake3: blake3.clone(),
        }),
        FsEntryState::Symlink { target, .. } => Some(ConflictReason::UnmanagedSymlink { target: target.clone() }),
        _ => Some(ConflictReason::NonRegularOrSpecialFile),
    };
    let was_modified = modified_reason.is_some();
    if let Some(reason) = modified_reason
        && policy == ConflictPolicy::FailClosed
    {
        return build_removed_unit_conflict(unit_name, prev, reason);
    }
    PlannedUnitAction {
        unit_name: unit_name.to_string(),
        path: prev.path.clone(),
        action: PlanAction::Remove,
        desired_blake3: None,
        previous_blake3: Some(prev.blake3.clone()),
        desired_permissions: DEFAULT_UNIT_MODE,
        digest_changed: true,
        adopted: was_modified,
        conflict: None,
    }
}

fn build_removed_unit_conflict(unit_name: &str, prev: &ManagedUnitRecord, reason: ConflictReason) -> PlannedUnitAction {
    PlannedUnitAction {
        unit_name: unit_name.to_string(),
        path: prev.path.clone(),
        action: PlanAction::Conflict,
        desired_blake3: None,
        previous_blake3: Some(prev.blake3.clone()),
        desired_permissions: DEFAULT_UNIT_MODE,
        digest_changed: false,
        adopted: false,
        conflict: Some(reason),
    }
}

fn select_early_cutoff_hooks(
    manifest: &HomeManifest,
    active_gen: Option<&HomeGeneration>,
    files: &[PlannedFileAction],
) -> Vec<ScheduledReloadHook> {
    let mut triggers = BTreeMap::<String, Vec<String>>::new();
    for file in files {
        if file.mode != FileOwnershipMode::Reactive {
            continue;
        }
        if !file.digest_changed || !matches!(file.action, PlanAction::Create | PlanAction::Update) {
            continue;
        }
        if let Some(hook_name) = &file.reload_hook {
            let paths = triggers.entry(hook_name.clone()).or_insert_with(|| Vec::with_capacity(files.len()));
            paths.push(file.path.clone());
        }
    }
    if let Some(active) = active_gen {
        for pending_hook in &active.pending_hooks {
            if manifest.reload_hooks.contains_key(pending_hook) {
                triggers.entry(pending_hook.clone()).or_insert_with(|| alloc::vec![String::from("(pending)")]);
            }
        }
    }
    let mut scheduled = Vec::with_capacity(triggers.len());
    for (hook_name, trigger_paths) in triggers {
        if let Some(argv) = manifest.reload_hooks.get(&hook_name) {
            scheduled.push(ScheduledReloadHook {
                name: hook_name,
                argv: argv.clone(),
                trigger_paths,
            });
        }
    }
    scheduled
}

fn resolve_rollback_target(
    ledger: &HomeLedger,
    active: &HomeGeneration,
    requested: Option<u64>,
) -> Result<u64, HomeError> {
    if let Some(gen_id) = requested {
        if ledger.generations.contains_key(&gen_id) {
            return Ok(gen_id);
        }
        return Err(HomeError::GenerationNotFound { requested: gen_id });
    }
    if let Some(parent_id) = active.parent_generation
        && parent_id < active.generation
        && ledger.generations.contains_key(&parent_id)
    {
        return Ok(parent_id);
    }
    let predecessor = ledger.generations.keys().rev().find(|&&gen_id| gen_id < active.generation).copied();
    predecessor.ok_or(HomeError::NoPreviousGeneration {
        active: active.generation,
    })
}

fn record_actively_manages_path(record: &HomeGeneration, path: &str) -> bool {
    record.files.get(path).is_some_and(|rec| rec.mode != FileOwnershipMode::Seeded)
        || record.user_units.values().any(|unit| unit.path == path)
}

fn find_earliest_backup_since(ledger: &HomeLedger, target_id: u64, active_id: u64, path: &str) -> Option<BackupEntry> {
    if target_id >= active_id {
        return None;
    }
    let mut cur = ledger.generations.get(&active_id)?;
    let mut chosen = cur.backup_blobs.get(path);

    while let Some(parent_id) = cur.parent_generation {
        if parent_id <= target_id || parent_id >= cur.generation {
            break;
        }
        let Some(parent) = ledger.generations.get(&parent_id) else {
            break;
        };
        if !record_actively_manages_path(parent, path) {
            break;
        }
        if let Some(backup) = parent.backup_blobs.get(path) {
            chosen = Some(backup);
        }
        cur = parent;
    }

    chosen.cloned()
}

fn plan_rollback_files(ctx: &RollbackContext<'_>, accum: &mut RollbackAccum) {
    for (path, target_rec) in &ctx.target.files {
        plan_rollback_target_file(ctx, path, target_rec, accum);
    }
    for (path, active_rec) in &ctx.active.files {
        if ctx.target.files.contains_key(path) || active_rec.mode == FileOwnershipMode::Seeded {
            continue;
        }
        plan_rollback_removed_file(ctx, path, active_rec, accum);
    }
}

struct RollbackBackupFile<'a> {
    path: &'a str,
    mode: FileOwnershipMode,
    active_rec: &'a ManagedFileRecord,
    backup: Option<BackupEntry>,
}

fn plan_rollback_target_file(
    ctx: &RollbackContext<'_>,
    path: &str,
    target_rec: &ManagedFileRecord,
    accum: &mut RollbackAccum,
) {
    let current = ctx.fs_snapshot.entry_or_absent(path);
    let active_rec = ctx.active.files.get(path);
    if target_rec.mode == FileOwnershipMode::Seeded {
        plan_rollback_seeded_target(ctx, path, active_rec, accum);
        return;
    }
    if let Some(reason) = structural_conflict(current) {
        push_rollback_file_conflict(accum, path, target_rec.mode, reason);
        return;
    }
    if let Some(reason) = check_rollback_target_file_conflict(active_rec, current, ctx.conflict_policy) {
        push_rollback_file_conflict(accum, path, target_rec.mode, reason);
        return;
    }
    let is_exact = live_matches_file_record(target_rec, current);
    let action = if is_exact {
        PlanAction::Keep
    } else if matches!(current, FsEntryState::Absent) {
        PlanAction::Create
    } else {
        PlanAction::Update
    };
    let is_digest_changed = !live_digest_matches_file_record(target_rec, current);
    accum.files.push(RollbackFileAction {
        path: path.to_string(),
        mode: target_rec.mode,
        action,
        restore_record: Some(target_rec.clone()),
        restore_backup: None,
        digest_changed: is_digest_changed,
        conflict: None,
    });
}

fn plan_rollback_seeded_target(
    ctx: &RollbackContext<'_>,
    path: &str,
    active_rec: Option<&ManagedFileRecord>,
    accum: &mut RollbackAccum,
) {
    let Some(act) = active_rec.filter(|rec| rec.mode != FileOwnershipMode::Seeded) else {
        accum.files.push(RollbackFileAction {
            path: path.to_string(),
            mode: FileOwnershipMode::Seeded,
            action: PlanAction::SeedSkip,
            restore_record: None,
            restore_backup: None,
            digest_changed: false,
            conflict: None,
        });
        return;
    };
    let Some(backup) = find_earliest_backup_since(ctx.ledger, ctx.target.generation, ctx.active.generation, path)
    else {
        accum.files.push(RollbackFileAction {
            path: path.to_string(),
            mode: FileOwnershipMode::Seeded,
            action: PlanAction::SeedSkip,
            restore_record: None,
            restore_backup: None,
            digest_changed: false,
            conflict: None,
        });
        return;
    };
    let item = RollbackBackupFile {
        path,
        mode: FileOwnershipMode::Seeded,
        active_rec: act,
        backup: Some(backup),
    };
    plan_rollback_backup_file_action(ctx, item, accum);
}

fn plan_rollback_removed_file(
    ctx: &RollbackContext<'_>,
    path: &str,
    active_rec: &ManagedFileRecord,
    accum: &mut RollbackAccum,
) {
    let backup = find_earliest_backup_since(ctx.ledger, ctx.target.generation, ctx.active.generation, path);
    let item = RollbackBackupFile {
        path,
        mode: active_rec.mode,
        active_rec,
        backup,
    };
    plan_rollback_backup_file_action(ctx, item, accum);
}

fn plan_rollback_backup_file_action(
    ctx: &RollbackContext<'_>,
    item: RollbackBackupFile<'_>,
    accum: &mut RollbackAccum,
) {
    let current = ctx.fs_snapshot.entry_or_absent(item.path);
    if let Some(reason) = structural_conflict(current) {
        push_rollback_file_conflict(accum, item.path, item.mode, reason);
        return;
    }
    if !matches!(current, FsEntryState::Absent)
        && ctx.conflict_policy == ConflictPolicy::FailClosed
        && let Some(reason) = managed_record_mismatch(item.active_rec, current)
    {
        push_rollback_file_conflict(accum, item.path, item.mode, reason);
        return;
    }
    let is_restore_entry = matches!(item.backup, Some(BackupEntry::RegularFile { .. } | BackupEntry::Symlink { .. }));
    let (action, is_digest_changed) = if is_restore_entry {
        let act = if matches!(current, FsEntryState::Absent) {
            PlanAction::Create
        } else {
            PlanAction::Update
        };
        (act, true)
    } else if matches!(current, FsEntryState::Absent) {
        (PlanAction::Keep, false)
    } else {
        (PlanAction::Remove, true)
    };
    accum.files.push(RollbackFileAction {
        path: item.path.to_string(),
        mode: item.mode,
        action,
        restore_record: None,
        restore_backup: item.backup,
        digest_changed: is_digest_changed,
        conflict: None,
    });
}

fn check_rollback_target_file_conflict(
    active_rec: Option<&ManagedFileRecord>,
    current: &FsEntryState,
    policy: ConflictPolicy,
) -> Option<ConflictReason> {
    if policy == ConflictPolicy::Adopt || matches!(current, FsEntryState::Absent) {
        return None;
    }
    if let Some(act) = active_rec.filter(|rec| rec.mode != FileOwnershipMode::Seeded) {
        return managed_record_mismatch(act, current);
    }
    match current {
        FsEntryState::RegularFile { .. } => Some(ConflictReason::UnmanagedRegularFile),
        FsEntryState::Symlink { target, .. } => Some(ConflictReason::UnmanagedSymlink { target: target.clone() }),
        FsEntryState::Absent
        | FsEntryState::Directory
        | FsEntryState::SpecialFile
        | FsEntryState::ParentNotDirectory { .. } => None,
    }
}

fn live_matches_file_record(target_rec: &ManagedFileRecord, current: &FsEntryState) -> bool {
    match (target_rec.materialization, current) {
        (MaterializationKind::RegularFile, FsEntryState::RegularFile { blake3, mode }) => {
            *blake3 == target_rec.blake3 && target_rec.permissions.is_none_or(|expected| expected == *mode)
        }
        (MaterializationKind::Symlink, FsEntryState::Symlink { target, target_blake3 }) => {
            target_rec.symlink_target.as_deref() == Some(target.as_str())
                && target_blake3.as_deref() == Some(target_rec.blake3.as_str())
        }
        _ => false,
    }
}

fn live_digest_matches_file_record(target_rec: &ManagedFileRecord, current: &FsEntryState) -> bool {
    match (target_rec.materialization, current) {
        (MaterializationKind::RegularFile, FsEntryState::RegularFile { blake3, .. }) => *blake3 == target_rec.blake3,
        (MaterializationKind::Symlink, FsEntryState::Symlink { target, target_blake3 }) => {
            target_rec.symlink_target.as_deref() == Some(target.as_str())
                && target_blake3.as_deref() == Some(target_rec.blake3.as_str())
        }
        _ => false,
    }
}

fn push_rollback_file_conflict(accum: &mut RollbackAccum, path: &str, mode: FileOwnershipMode, reason: ConflictReason) {
    accum.conflicts.push(HomeConflict {
        path: path.to_string(),
        target_kind: ApplyTargetKind::File,
        reason: reason.clone(),
    });
    accum.files.push(RollbackFileAction {
        path: path.to_string(),
        mode,
        action: PlanAction::Conflict,
        restore_record: None,
        restore_backup: None,
        digest_changed: false,
        conflict: Some(reason),
    });
}

fn plan_rollback_units(ctx: &RollbackContext<'_>, accum: &mut RollbackAccum) {
    for (unit_name, target_rec) in &ctx.target.user_units {
        plan_rollback_target_unit(ctx, unit_name, target_rec, accum);
    }
    for (unit_name, active_rec) in &ctx.active.user_units {
        if ctx.target.user_units.contains_key(unit_name) {
            continue;
        }
        plan_rollback_removed_unit(ctx, unit_name, active_rec, accum);
    }
}

fn plan_rollback_target_unit(
    ctx: &RollbackContext<'_>,
    unit_name: &str,
    target_rec: &ManagedUnitRecord,
    accum: &mut RollbackAccum,
) {
    let current = ctx.fs_snapshot.entry_or_absent(&target_rec.path);
    if let Some(reason) = structural_conflict(current) {
        push_rollback_unit_conflict(accum, unit_name, &target_rec.path, reason);
        return;
    }
    let active_rec = ctx.active.user_units.get(unit_name);
    if let Some(reason) = check_rollback_target_unit_conflict(active_rec, current, ctx.conflict_policy) {
        push_rollback_unit_conflict(accum, unit_name, &target_rec.path, reason);
        return;
    }
    let is_exact = matches!(
        current,
        FsEntryState::RegularFile { blake3, mode } if *blake3 == target_rec.blake3 && *mode == target_rec.permissions
    );
    let action = if is_exact {
        PlanAction::Keep
    } else if matches!(current, FsEntryState::Absent) {
        PlanAction::Create
    } else {
        PlanAction::Update
    };
    accum.user_units.push(RollbackUnitAction {
        unit_name: unit_name.to_string(),
        path: target_rec.path.clone(),
        action,
        restore_record: Some(target_rec.clone()),
        restore_backup: None,
        conflict: None,
    });
}

fn plan_rollback_removed_unit(
    ctx: &RollbackContext<'_>,
    unit_name: &str,
    active_rec: &ManagedUnitRecord,
    accum: &mut RollbackAccum,
) {
    let current = ctx.fs_snapshot.entry_or_absent(&active_rec.path);
    if let Some(reason) = structural_conflict(current) {
        push_rollback_unit_conflict(accum, unit_name, &active_rec.path, reason);
        return;
    }
    if let Some(reason) = check_rollback_target_unit_conflict(Some(active_rec), current, ctx.conflict_policy) {
        push_rollback_unit_conflict(accum, unit_name, &active_rec.path, reason);
        return;
    }
    let backup = find_earliest_backup_since(ctx.ledger, ctx.target.generation, ctx.active.generation, &active_rec.path);
    let is_restore_entry = matches!(backup, Some(BackupEntry::RegularFile { .. } | BackupEntry::Symlink { .. }));
    let action = if is_restore_entry {
        if matches!(current, FsEntryState::Absent) {
            PlanAction::Create
        } else {
            PlanAction::Update
        }
    } else if matches!(current, FsEntryState::Absent) {
        PlanAction::Keep
    } else {
        PlanAction::Remove
    };
    accum.user_units.push(RollbackUnitAction {
        unit_name: unit_name.to_string(),
        path: active_rec.path.clone(),
        action,
        restore_record: None,
        restore_backup: backup,
        conflict: None,
    });
}

fn check_rollback_target_unit_conflict(
    active_rec: Option<&ManagedUnitRecord>,
    current: &FsEntryState,
    policy: ConflictPolicy,
) -> Option<ConflictReason> {
    if policy == ConflictPolicy::Adopt || matches!(current, FsEntryState::Absent) {
        return None;
    }
    match current {
        FsEntryState::RegularFile { blake3, .. } => match active_rec {
            Some(act) if act.blake3 == *blake3 => None,
            Some(act) => Some(ConflictReason::LocallyModifiedManagedFile {
                expected_blake3: act.blake3.clone(),
                actual_blake3: blake3.clone(),
            }),
            None => Some(ConflictReason::UnmanagedRegularFile),
        },
        FsEntryState::Symlink { target, .. } => Some(ConflictReason::UnmanagedSymlink { target: target.clone() }),
        FsEntryState::Absent
        | FsEntryState::Directory
        | FsEntryState::SpecialFile
        | FsEntryState::ParentNotDirectory { .. } => None,
    }
}

fn push_rollback_unit_conflict(accum: &mut RollbackAccum, unit_name: &str, path: &str, reason: ConflictReason) {
    accum.conflicts.push(HomeConflict {
        path: path.to_string(),
        target_kind: ApplyTargetKind::UserUnit,
        reason: reason.clone(),
    });
    accum.user_units.push(RollbackUnitAction {
        unit_name: unit_name.to_string(),
        path: path.to_string(),
        action: PlanAction::Conflict,
        restore_record: None,
        restore_backup: None,
        conflict: Some(reason),
    });
}

fn select_rollback_hooks(target: &HomeGeneration, files: &[RollbackFileAction]) -> Vec<ScheduledReloadHook> {
    let mut triggers = BTreeMap::<String, Vec<String>>::new();
    for step in files {
        if step.mode != FileOwnershipMode::Reactive
            || !step.digest_changed
            || !matches!(step.action, PlanAction::Create | PlanAction::Update)
        {
            continue;
        }
        if let Some(rec) = &step.restore_record
            && let Some(hook_name) = &rec.reload_hook
        {
            let paths = triggers.entry(hook_name.clone()).or_insert_with(|| Vec::with_capacity(files.len()));
            paths.push(step.path.clone());
        }
    }
    let mut scheduled = Vec::with_capacity(triggers.len());
    for (hook_name, trigger_paths) in triggers {
        if let Some(argv) = target.reload_hooks.get(&hook_name) {
            scheduled.push(ScheduledReloadHook {
                name: hook_name,
                argv: argv.clone(),
                trigger_paths,
            });
        }
    }
    scheduled
}

fn diff_from_file_plan(plan: &PlannedFileAction, current: &FsEntryState) -> DiffEntry {
    let (drift, detail) = match plan.action {
        PlanAction::Keep => (DriftKind::InSync, String::from("in sync")),
        PlanAction::SeedSkip => (DriftKind::SeededPresent, String::from("seeded file present (user-owned)")),
        PlanAction::Create => (DriftKind::Missing, String::from("target missing on disk")),
        PlanAction::Remove => (DriftKind::ExtraManaged, String::from("managed file removed from manifest")),
        PlanAction::Conflict => (DriftKind::UnmanagedConflict, format_conflict(plan.conflict.as_ref())),
        PlanAction::Update => classify_update_drift(plan, current),
    };
    DiffEntry {
        path: plan.path.clone(),
        target_kind: ApplyTargetKind::File,
        mode: Some(plan.mode),
        drift,
        desired_blake3: plan.desired_blake3.clone(),
        actual_blake3: plan.previous_blake3.clone(),
        detail,
    }
}

fn classify_update_drift(plan: &PlannedFileAction, current: &FsEntryState) -> (DriftKind, String) {
    match (plan.materialization, current) {
        (MaterializationKind::RegularFile, FsEntryState::Symlink { .. })
        | (MaterializationKind::Symlink, FsEntryState::RegularFile { .. }) => {
            (DriftKind::TypeMismatch, String::from("filesystem entry type changed (file vs symlink)"))
        }
        (MaterializationKind::Symlink, FsEntryState::Symlink { target, .. })
            if plan.desired_symlink_target.as_deref() != Some(target.as_str()) =>
        {
            (DriftKind::SymlinkTargetChanged, format!("symlink target changed from '{target}'"))
        }
        _ if plan.digest_changed => (DriftKind::ContentChanged, String::from("BLAKE3 content digest differs")),
        _ => (DriftKind::PermissionsChanged, String::from("file permissions differ")),
    }
}

fn diff_from_unit_plan(plan: &PlannedUnitAction, current: &FsEntryState) -> DiffEntry {
    let (drift, detail) = match plan.action {
        PlanAction::Keep | PlanAction::SeedSkip => (DriftKind::InSync, String::from("in sync")),
        PlanAction::Create => (DriftKind::Missing, String::from("unit missing on disk")),
        PlanAction::Remove => (DriftKind::ExtraManaged, String::from("managed unit removed from manifest")),
        PlanAction::Conflict => (DriftKind::UnmanagedConflict, format_conflict(plan.conflict.as_ref())),
        PlanAction::Update => match current {
            FsEntryState::Symlink { .. } => (DriftKind::TypeMismatch, String::from("expected regular unit file")),
            _ if plan.digest_changed => (DriftKind::ContentChanged, String::from("unit content differs")),
            _ => (DriftKind::PermissionsChanged, String::from("unit permissions differ")),
        },
    };
    DiffEntry {
        path: plan.path.clone(),
        target_kind: ApplyTargetKind::UserUnit,
        mode: None,
        drift,
        desired_blake3: plan.desired_blake3.clone(),
        actual_blake3: plan.previous_blake3.clone(),
        detail,
    }
}

fn collect_live_drift(active: &HomeGeneration, fs_snapshot: &FsSnapshot) -> Vec<DiffEntry> {
    let cap = active.files.len().saturating_add(active.user_units.len());
    let mut drifted = Vec::with_capacity(cap);
    for rec in active.files.values() {
        if rec.mode == FileOwnershipMode::Seeded {
            continue;
        }
        let current = fs_snapshot.entry_or_absent(&rec.path);
        if let Some(entry) = check_managed_file_drift(rec, current) {
            drifted.push(entry);
        }
    }
    for rec in active.user_units.values() {
        let current = fs_snapshot.entry_or_absent(&rec.path);
        if let Some(entry) = check_managed_unit_drift(rec, current) {
            drifted.push(entry);
        }
    }
    collect_live_wants_drift(active, fs_snapshot, &mut drifted);
    if let Some(entry) = check_live_profile_drift(active, fs_snapshot) {
        drifted.push(entry);
    }
    drifted
}

fn check_managed_file_drift(rec: &ManagedFileRecord, current: &FsEntryState) -> Option<DiffEntry> {
    match (rec.materialization, current) {
        (_, FsEntryState::Absent) => {
            Some(file_drift_entry(rec, DriftKind::Missing, None, "managed file is missing on disk"))
        }
        (MaterializationKind::RegularFile, FsEntryState::RegularFile { blake3, mode }) => {
            if *blake3 != rec.blake3 {
                return Some(file_drift_entry(
                    rec,
                    DriftKind::ContentChanged,
                    Some(blake3.clone()),
                    "managed file content drifted on disk",
                ));
            }
            if rec.permissions.is_some_and(|expected| expected != *mode) {
                return Some(file_drift_entry(
                    rec,
                    DriftKind::PermissionsChanged,
                    Some(blake3.clone()),
                    "managed file permissions drifted on disk",
                ));
            }
            None
        }
        (MaterializationKind::Symlink, FsEntryState::Symlink { target, target_blake3 }) => {
            if rec.symlink_target.as_deref() != Some(target.as_str()) {
                return Some(DiffEntry {
                    path: rec.path.clone(),
                    target_kind: ApplyTargetKind::File,
                    mode: Some(rec.mode),
                    drift: DriftKind::SymlinkTargetChanged,
                    desired_blake3: Some(rec.blake3.clone()),
                    actual_blake3: target_blake3.clone(),
                    detail: format!("symlink target drifted to '{target}'"),
                });
            }
            if target_blake3.as_deref() != Some(rec.blake3.as_str()) {
                return Some(file_drift_entry(
                    rec,
                    DriftKind::ContentChanged,
                    target_blake3.clone(),
                    "symlink target content drifted or is broken",
                ));
            }
            None
        }
        _ => Some(file_drift_entry(rec, DriftKind::TypeMismatch, None, "managed file entry type changed on disk")),
    }
}

fn file_drift_entry(
    rec: &ManagedFileRecord,
    drift: DriftKind,
    actual_blake3: Option<String>,
    detail: &str,
) -> DiffEntry {
    DiffEntry {
        path: rec.path.clone(),
        target_kind: ApplyTargetKind::File,
        mode: Some(rec.mode),
        drift,
        desired_blake3: Some(rec.blake3.clone()),
        actual_blake3,
        detail: detail.to_string(),
    }
}

fn check_managed_unit_drift(rec: &ManagedUnitRecord, current: &FsEntryState) -> Option<DiffEntry> {
    match current {
        FsEntryState::Absent => {
            Some(unit_drift_entry(rec, DriftKind::Missing, None, "managed user unit is missing on disk"))
        }
        FsEntryState::RegularFile { blake3, mode } => {
            if *blake3 != rec.blake3 {
                return Some(unit_drift_entry(
                    rec,
                    DriftKind::ContentChanged,
                    Some(blake3.clone()),
                    "managed user unit content drifted on disk",
                ));
            }
            if *mode != rec.permissions {
                return Some(unit_drift_entry(
                    rec,
                    DriftKind::PermissionsChanged,
                    Some(blake3.clone()),
                    "managed user unit permissions drifted on disk",
                ));
            }
            None
        }
        _ => Some(unit_drift_entry(rec, DriftKind::TypeMismatch, None, "managed user unit entry type changed on disk")),
    }
}

fn unit_drift_entry(
    rec: &ManagedUnitRecord,
    drift: DriftKind,
    actual_blake3: Option<String>,
    detail: &str,
) -> DiffEntry {
    DiffEntry {
        path: rec.path.clone(),
        target_kind: ApplyTargetKind::UserUnit,
        mode: None,
        drift,
        desired_blake3: Some(rec.blake3.clone()),
        actual_blake3,
        detail: detail.to_string(),
    }
}

fn count_generation_tiers(record: &HomeGeneration) -> Result<TierCounts, HomeError> {
    let mut immutable: u32 = 0;
    let mut reactive: u32 = 0;
    let mut seeded: u32 = 0;
    for rec in record.files.values() {
        match rec.mode {
            FileOwnershipMode::Immutable => immutable = immutable.saturating_add(1),
            FileOwnershipMode::Reactive => reactive = reactive.saturating_add(1),
            FileOwnershipMode::Seeded => seeded = seeded.saturating_add(1),
        }
    }
    Ok(TierCounts {
        immutable,
        reactive,
        seeded,
        user_units: to_u32_len(record.user_units.len(), "user_units")?,
        packages: to_u32_len(record.packages.len(), "packages")?,
        credentials: to_u32_len(record.credentials.len(), "credentials")?,
        reload_hooks: to_u32_len(record.reload_hooks.len(), "reload_hooks")?,
    })
}

fn empty_tier_counts() -> TierCounts {
    TierCounts {
        immutable: 0,
        reactive: 0,
        seeded: 0,
        user_units: 0,
        packages: 0,
        credentials: 0,
        reload_hooks: 0,
    }
}

fn structural_conflict(entry: &FsEntryState) -> Option<ConflictReason> {
    match entry {
        FsEntryState::Directory => Some(ConflictReason::TargetIsDirectory),
        FsEntryState::SpecialFile => Some(ConflictReason::NonRegularOrSpecialFile),
        FsEntryState::ParentNotDirectory { blocking_ancestor } => Some(ConflictReason::ParentPathIsNotDirectory {
            blocking_ancestor: blocking_ancestor.clone(),
        }),
        FsEntryState::Absent | FsEntryState::RegularFile { .. } | FsEntryState::Symlink { .. } => None,
    }
}

fn managed_record_mismatch(prev: &ManagedFileRecord, current: &FsEntryState) -> Option<ConflictReason> {
    match (prev.materialization, current) {
        (MaterializationKind::RegularFile, FsEntryState::RegularFile { blake3, .. }) => {
            if *blake3 == prev.blake3 {
                None
            } else {
                Some(ConflictReason::LocallyModifiedManagedFile {
                    expected_blake3: prev.blake3.clone(),
                    actual_blake3: blake3.clone(),
                })
            }
        }
        (MaterializationKind::Symlink, FsEntryState::Symlink { target, .. }) => {
            if prev.symlink_target.as_deref() == Some(target.as_str()) {
                None
            } else {
                Some(ConflictReason::LocallyModifiedManagedSymlink {
                    expected_target: prev.symlink_target.clone().unwrap_or_default(),
                    actual_target: target.clone(),
                })
            }
        }
        (_, FsEntryState::RegularFile { blake3, .. }) => Some(ConflictReason::LocallyModifiedManagedFile {
            expected_blake3: prev.blake3.clone(),
            actual_blake3: blake3.clone(),
        }),
        (_, FsEntryState::Symlink { target, .. }) => Some(ConflictReason::UnmanagedSymlink { target: target.clone() }),
        _ => Some(ConflictReason::NonRegularOrSpecialFile),
    }
}

fn compute_apply_unit_lifecycle(
    manifest: &HomeManifest,
    active_gen: Option<&HomeGeneration>,
    user_units: &[PlannedUnitAction],
) -> (Vec<String>, Vec<String>) {
    let mut changed = BTreeSet::<String>::new();
    let mut removed = BTreeSet::<String>::new();
    for unit in user_units {
        match unit.action {
            PlanAction::Create | PlanAction::Update => {
                changed.insert(unit.unit_name.clone());
            }
            PlanAction::Remove => {
                removed.insert(unit.unit_name.clone());
            }
            PlanAction::Keep | PlanAction::SeedSkip | PlanAction::Conflict => {}
        }
    }
    if let Some(active) = active_gen {
        for pending in &active.pending_units {
            if manifest.user_units.contains_key(pending) {
                changed.insert(pending.clone());
            }
        }
        for unit_name in active.user_units.keys() {
            if !manifest.user_units.contains_key(unit_name) {
                removed.insert(unit_name.clone());
            }
        }
    }
    (changed.into_iter().collect(), removed.into_iter().collect())
}

fn compute_rollback_unit_lifecycle(
    active: &HomeGeneration,
    target: &HomeGeneration,
    user_units: &[RollbackUnitAction],
) -> (Vec<String>, Vec<String>) {
    let mut changed = BTreeSet::<String>::new();
    let mut removed = BTreeSet::<String>::new();
    for unit in user_units {
        match unit.action {
            PlanAction::Create | PlanAction::Update => {
                if target.user_units.contains_key(&unit.unit_name) {
                    changed.insert(unit.unit_name.clone());
                }
            }
            PlanAction::Remove => {
                removed.insert(unit.unit_name.clone());
            }
            PlanAction::Keep | PlanAction::SeedSkip | PlanAction::Conflict => {}
        }
    }
    for unit_name in active.user_units.keys() {
        if !target.user_units.contains_key(unit_name) {
            removed.insert(unit_name.clone());
        }
    }
    (changed.into_iter().collect(), removed.into_iter().collect())
}

fn compute_has_changes(
    ctx: &PlanContext<'_>,
    manifest_blake3: &str,
    accum: &PlanAccum,
    reload_hooks_to_run: &[ScheduledReloadHook],
    changed_units: &[String],
    removed_units: &[String],
) -> bool {
    let has_file_mutation = accum
        .files
        .iter()
        .any(|f| matches!(f.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove));
    let has_unit_mutation = accum
        .user_units
        .iter()
        .any(|u| matches!(u.action, PlanAction::Create | PlanAction::Update | PlanAction::Remove))
        || !changed_units.is_empty()
        || !removed_units.is_empty();
    let has_manifest_change = ctx.active_gen.is_none_or(|record| {
        record.manifest_blake3 != manifest_blake3 || record.enabled_user_units != ctx.manifest.enabled_user_units
    });
    let has_pending_work = !reload_hooks_to_run.is_empty()
        || ctx.active_gen.is_some_and(|record| {
            !record.pending_hooks.is_empty()
                || !record.pending_credentials.is_empty()
                || !record.pending_units.is_empty()
        });
    let has_aux_symlink_drift = has_wants_or_profile_drift(ctx);
    has_file_mutation || has_unit_mutation || has_manifest_change || has_pending_work || has_aux_symlink_drift
}

fn check_apply_wants_conflicts(ctx: &PlanContext<'_>, accum: &mut PlanAccum) {
    let mut desired = BTreeMap::<String, String>::new();
    for (unit_name, targets) in &ctx.manifest.enabled_user_units {
        let expected_target = format!("../{unit_name}");
        for target in targets {
            desired.insert(unit_wants_relative_path(target, unit_name), expected_target.clone());
        }
    }
    let mut prev_managed = BTreeMap::<String, String>::new();
    if let Some(active) = ctx.active_gen {
        for (unit_name, targets) in &active.enabled_user_units {
            let expected_target = format!("../{unit_name}");
            for target in targets {
                prev_managed.insert(unit_wants_relative_path(target, unit_name), expected_target.clone());
            }
        }
    }
    for (rel_path, expected_target) in &desired {
        let current = ctx.fs_snapshot.entry_or_absent(rel_path);
        let prev_target = prev_managed.get(rel_path).map(String::as_str);
        if let Some(reason) =
            check_managed_symlink_conflict(current, Some(expected_target.as_str()), prev_target, ctx.conflict_policy)
        {
            accum.conflicts.push(HomeConflict {
                path: rel_path.clone(),
                target_kind: ApplyTargetKind::UserUnitWants,
                reason,
            });
        }
    }
    for (rel_path, prev_target) in &prev_managed {
        if desired.contains_key(rel_path) {
            continue;
        }
        let current = ctx.fs_snapshot.entry_or_absent(rel_path);
        if let Some(reason) =
            check_managed_symlink_conflict(current, None, Some(prev_target.as_str()), ctx.conflict_policy)
        {
            accum.conflicts.push(HomeConflict {
                path: rel_path.clone(),
                target_kind: ApplyTargetKind::UserUnitWants,
                reason,
            });
        }
    }
}

fn check_apply_profile_conflicts(ctx: &PlanContext<'_>, accum: &mut PlanAccum) {
    let prev_dir = ctx.active_gen.and_then(|g| g.profile_dir.as_deref());
    if ctx.manifest.packages.is_empty() && prev_dir.is_none() {
        return;
    }
    let current = ctx.fs_snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
    if let Some(reason) = check_managed_symlink_conflict(current, None, prev_dir, ctx.conflict_policy) {
        accum.conflicts.push(HomeConflict {
            path: String::from(HOME_PROFILE_REL_PATH),
            target_kind: ApplyTargetKind::Profile,
            reason,
        });
    }
}

fn check_rollback_wants_conflicts(ctx: &RollbackContext<'_>, accum: &mut RollbackAccum) {
    let mut active_wants = BTreeMap::<String, String>::new();
    for (unit_name, targets) in &ctx.active.enabled_user_units {
        let link_target = format!("../{unit_name}");
        for target in targets {
            active_wants.insert(unit_wants_relative_path(target, unit_name), link_target.clone());
        }
    }
    let mut target_wants = BTreeMap::<String, String>::new();
    for (unit_name, targets) in &ctx.target.enabled_user_units {
        let link_target = format!("../{unit_name}");
        for target in targets {
            target_wants.insert(unit_wants_relative_path(target, unit_name), link_target.clone());
        }
    }
    for (rel_path, desired_target) in &target_wants {
        let current = ctx.fs_snapshot.entry_or_absent(rel_path);
        let prev_target = active_wants.get(rel_path).map(String::as_str);
        if let Some(reason) =
            check_managed_symlink_conflict(current, Some(desired_target.as_str()), prev_target, ctx.conflict_policy)
        {
            accum.conflicts.push(HomeConflict {
                path: rel_path.clone(),
                target_kind: ApplyTargetKind::UserUnitWants,
                reason,
            });
        }
    }
    for (rel_path, prev_target) in &active_wants {
        if target_wants.contains_key(rel_path) {
            continue;
        }
        let current = ctx.fs_snapshot.entry_or_absent(rel_path);
        if let Some(reason) =
            check_managed_symlink_conflict(current, None, Some(prev_target.as_str()), ctx.conflict_policy)
        {
            accum.conflicts.push(HomeConflict {
                path: rel_path.clone(),
                target_kind: ApplyTargetKind::UserUnitWants,
                reason,
            });
        }
    }
}

fn check_rollback_profile_conflicts(ctx: &RollbackContext<'_>, accum: &mut RollbackAccum) {
    let active_dir = ctx.active.profile_dir.as_deref();
    let target_dir = ctx.target.profile_dir.as_deref();
    if active_dir.is_none() && target_dir.is_none() {
        return;
    }
    let current = ctx.fs_snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
    if let Some(reason) = check_managed_symlink_conflict(current, target_dir, active_dir, ctx.conflict_policy) {
        accum.conflicts.push(HomeConflict {
            path: String::from(HOME_PROFILE_REL_PATH),
            target_kind: ApplyTargetKind::Profile,
            reason,
        });
    }
}

fn check_managed_symlink_conflict(
    current: &FsEntryState,
    desired_target: Option<&str>,
    prev_target: Option<&str>,
    policy: ConflictPolicy,
) -> Option<ConflictReason> {
    if let Some(blocker) = structural_conflict(current) {
        return Some(blocker);
    }
    if policy == ConflictPolicy::Adopt || matches!(current, FsEntryState::Absent) {
        return None;
    }
    match current {
        FsEntryState::Symlink { target, .. } => {
            if prev_target == Some(target.as_str()) || desired_target == Some(target.as_str()) {
                return None;
            }
            match prev_target {
                Some(expected) => Some(ConflictReason::LocallyModifiedManagedSymlink {
                    expected_target: expected.to_string(),
                    actual_target: target.clone(),
                }),
                None => Some(ConflictReason::UnmanagedSymlink { target: target.clone() }),
            }
        }
        FsEntryState::RegularFile { .. } => Some(ConflictReason::UnmanagedRegularFile),
        FsEntryState::Absent
        | FsEntryState::Directory
        | FsEntryState::SpecialFile
        | FsEntryState::ParentNotDirectory { .. } => None,
    }
}

fn has_wants_or_profile_drift(ctx: &PlanContext<'_>) -> bool {
    for (unit_name, targets) in &ctx.manifest.enabled_user_units {
        let expected = format!("../{unit_name}");
        for target in targets {
            let rel = unit_wants_relative_path(target, unit_name);
            let is_ok = matches!(
                ctx.fs_snapshot.entry_or_absent(&rel),
                FsEntryState::Symlink { target: actual, .. } if *actual == expected
            );
            if !is_ok {
                return true;
            }
        }
    }
    if let Some(active) = ctx.active_gen {
        for (unit_name, targets) in &active.enabled_user_units {
            for target in targets {
                let is_still_enabled =
                    ctx.manifest.enabled_user_units.get(unit_name).is_some_and(|list| list.contains(target));
                if !is_still_enabled {
                    let rel = unit_wants_relative_path(target, unit_name);
                    if !matches!(ctx.fs_snapshot.entry_or_absent(&rel), FsEntryState::Absent) {
                        return true;
                    }
                }
            }
        }
    }
    let profile_entry = ctx.fs_snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
    if !ctx.manifest.packages.is_empty() {
        let expected_dir = ctx.active_gen.and_then(|g| g.profile_dir.as_deref());
        let is_ok = matches!(
            profile_entry,
            FsEntryState::Symlink { target, .. } if expected_dir == Some(target.as_str())
        );
        if !is_ok {
            return true;
        }
    } else if ctx.active_gen.and_then(|g| g.profile_dir.as_deref()).is_some()
        && !matches!(profile_entry, FsEntryState::Absent)
    {
        return true;
    }
    false
}

fn collect_wants_diff_entries(
    manifest: &HomeManifest,
    active_gen: Option<&HomeGeneration>,
    fs_snapshot: &FsSnapshot,
) -> Vec<DiffEntry> {
    let mut entries = Vec::new();
    let mut desired = BTreeMap::<String, String>::new();
    for (unit_name, targets) in &manifest.enabled_user_units {
        let expected_target = format!("../{unit_name}");
        for target in targets {
            desired.insert(unit_wants_relative_path(target, unit_name), expected_target.clone());
        }
    }
    let mut prev_managed = BTreeMap::<String, String>::new();
    if let Some(active) = active_gen {
        for (unit_name, targets) in &active.enabled_user_units {
            let expected_target = format!("../{unit_name}");
            for target in targets {
                prev_managed.insert(unit_wants_relative_path(target, unit_name), expected_target.clone());
            }
        }
    }
    for (rel_path, expected) in &desired {
        let current = fs_snapshot.entry_or_absent(rel_path);
        let prev = prev_managed.get(rel_path).map(String::as_str);
        entries.push(diff_managed_symlink(
            rel_path,
            ApplyTargetKind::UserUnitWants,
            Some(expected.as_str()),
            prev,
            current,
        ));
    }
    for (rel_path, prev) in &prev_managed {
        if desired.contains_key(rel_path) {
            continue;
        }
        let current = fs_snapshot.entry_or_absent(rel_path);
        if matches!(current, FsEntryState::Absent) {
            continue;
        }
        entries.push(diff_managed_symlink(
            rel_path,
            ApplyTargetKind::UserUnitWants,
            None,
            Some(prev.as_str()),
            current,
        ));
    }
    entries
}

fn collect_profile_diff_entry(
    manifest: &HomeManifest,
    active_gen: Option<&HomeGeneration>,
    fs_snapshot: &FsSnapshot,
) -> Option<DiffEntry> {
    let prev_dir = active_gen.and_then(|g| g.profile_dir.as_deref());
    let current = fs_snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
    if manifest.packages.is_empty() {
        if prev_dir.is_some() && !matches!(current, FsEntryState::Absent) {
            return Some(diff_managed_symlink(
                HOME_PROFILE_REL_PATH,
                ApplyTargetKind::Profile,
                None,
                prev_dir,
                current,
            ));
        }
        return None;
    }
    let packages_same = active_gen.is_some_and(|g| g.packages == manifest.packages && g.profile_dir.is_some());
    let desired = if packages_same {
        prev_dir
    } else {
        Some("<next-profile>")
    };
    Some(diff_managed_symlink(HOME_PROFILE_REL_PATH, ApplyTargetKind::Profile, desired, prev_dir, current))
}

fn diff_managed_symlink(
    rel_path: &str,
    target_kind: ApplyTargetKind,
    desired_target: Option<&str>,
    prev_target: Option<&str>,
    current: &FsEntryState,
) -> DiffEntry {
    if let Some(conflict) =
        check_managed_symlink_conflict(current, desired_target, prev_target, ConflictPolicy::FailClosed)
    {
        return DiffEntry {
            path: rel_path.to_string(),
            target_kind,
            mode: None,
            drift: DriftKind::UnmanagedConflict,
            desired_blake3: None,
            actual_blake3: None,
            detail: format_conflict(Some(&conflict)),
        };
    }
    let (drift, detail) = match (desired_target, current) {
        (Some(expected), FsEntryState::Symlink { target, .. }) if target == expected => {
            (DriftKind::InSync, String::from("in sync"))
        }
        (Some(_), FsEntryState::Absent) => (DriftKind::Missing, String::from("managed symlink missing on disk")),
        (Some(_), FsEntryState::Symlink { target, .. }) => {
            (DriftKind::SymlinkTargetChanged, format!("symlink target differs ('{target}')"))
        }
        (Some(_), _) => (DriftKind::TypeMismatch, String::from("expected managed symlink")),
        (None, FsEntryState::Absent) => (DriftKind::InSync, String::from("in sync")),
        (None, _) => (DriftKind::ExtraManaged, String::from("managed symlink removed from manifest")),
    };
    DiffEntry {
        path: rel_path.to_string(),
        target_kind,
        mode: None,
        drift,
        desired_blake3: None,
        actual_blake3: None,
        detail,
    }
}

fn collect_live_wants_drift(active: &HomeGeneration, fs_snapshot: &FsSnapshot, drifted: &mut Vec<DiffEntry>) {
    for (unit_name, targets) in &active.enabled_user_units {
        let expected = format!("../{unit_name}");
        for target in targets {
            let rel = unit_wants_relative_path(target, unit_name);
            let current = fs_snapshot.entry_or_absent(&rel);
            if let Some(entry) = check_live_symlink_drift(&rel, ApplyTargetKind::UserUnitWants, &expected, current) {
                drifted.push(entry);
            }
        }
    }
}

fn check_live_profile_drift(active: &HomeGeneration, fs_snapshot: &FsSnapshot) -> Option<DiffEntry> {
    let expected = active.profile_dir.as_deref()?;
    let current = fs_snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
    check_live_symlink_drift(HOME_PROFILE_REL_PATH, ApplyTargetKind::Profile, expected, current)
}

fn check_live_symlink_drift(
    rel_path: &str,
    target_kind: ApplyTargetKind,
    expected_target: &str,
    current: &FsEntryState,
) -> Option<DiffEntry> {
    match current {
        FsEntryState::Symlink { target, .. } if target == expected_target => None,
        FsEntryState::Absent => Some(DiffEntry {
            path: rel_path.to_string(),
            target_kind,
            mode: None,
            drift: DriftKind::Missing,
            desired_blake3: None,
            actual_blake3: None,
            detail: format!("managed symlink missing (expected -> '{expected_target}')"),
        }),
        FsEntryState::Symlink { target, .. } => Some(DiffEntry {
            path: rel_path.to_string(),
            target_kind,
            mode: None,
            drift: DriftKind::SymlinkTargetChanged,
            desired_blake3: None,
            actual_blake3: None,
            detail: format!("managed symlink drifted to '{target}' (expected '{expected_target}')"),
        }),
        _ => Some(DiffEntry {
            path: rel_path.to_string(),
            target_kind,
            mode: None,
            drift: DriftKind::TypeMismatch,
            desired_blake3: None,
            actual_blake3: None,
            detail: format!("managed symlink replaced by non-symlink (expected -> '{expected_target}')"),
        }),
    }
}

fn build_file_conflict(
    target: &FileTargetCtx<'_>,
    previous_blake3: Option<String>,
    reason: ConflictReason,
) -> PlannedFileAction {
    PlannedFileAction {
        path: target.path.to_string(),
        mode: target.spec.mode,
        action: PlanAction::Conflict,
        materialization: target.desired.materialization,
        desired_blake3: Some(target.desired.blake3.clone()),
        previous_blake3,
        desired_permissions: target.desired.permissions,
        desired_symlink_target: target.desired.symlink_target.clone(),
        source_path: target.spec.source_path.clone(),
        reload_hook: target.spec.reload_hook.clone(),
        digest_changed: false,
        adopted: false,
        conflict: Some(reason),
    }
}

fn build_unit_conflict(
    ctx: &UnitTargetCtx<'_>,
    previous_blake3: Option<String>,
    reason: ConflictReason,
) -> PlannedUnitAction {
    PlannedUnitAction {
        unit_name: ctx.unit_name.to_string(),
        path: ctx.path.to_string(),
        action: PlanAction::Conflict,
        desired_blake3: Some(ctx.desired_blake3.to_string()),
        previous_blake3,
        desired_permissions: DEFAULT_UNIT_MODE,
        digest_changed: false,
        adopted: false,
        conflict: Some(reason),
    }
}

fn format_conflict(reason: Option<&ConflictReason>) -> String {
    match reason {
        Some(ConflictReason::UnmanagedRegularFile) => String::from("unmanaged regular file exists"),
        Some(ConflictReason::UnmanagedSymlink { target }) => format!("unmanaged symlink exists -> {target}"),
        Some(ConflictReason::LocallyModifiedManagedFile { .. }) => {
            String::from("managed file was modified outside mantle home")
        }
        Some(ConflictReason::LocallyModifiedManagedSymlink { actual_target, .. }) => {
            format!("managed symlink was retargeted to {actual_target}")
        }
        Some(ConflictReason::TargetIsDirectory) => String::from("target path is an existing directory"),
        Some(ConflictReason::ParentPathIsNotDirectory { blocking_ancestor }) => {
            format!("parent path '{blocking_ancestor}' is not a directory")
        }
        Some(ConflictReason::NonRegularOrSpecialFile) => String::from("target is a special filesystem object"),
        None => String::from("conflict"),
    }
}

fn to_u32_len(len: usize, field: &str) -> Result<u32, HomeError> {
    u32::try_from(len).map_err(|_| HomeError::InvalidLedger {
        reason: format!("{field} count exceeds u32"),
    })
}
