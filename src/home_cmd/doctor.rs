//! Live health auditor (`mantle home doctor`): inspects `$HOME`, `mantle-home` state dir
//! permissions, blob store integrity, ledger validity, managed drift, `.hm-bak` clutter, and
//! direct-LAN `aspen-vault` Iroh QUIC (`ALPN /onix/secrets/1`) reachability.

use std::collections::BTreeSet;
use std::fs;
use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;

use mantle_application_contract::OutputFormat;
use mantle_home_core::BackupEntry;
use mantle_home_core::DEFAULT_IMMUTABLE_MODE;
use mantle_home_core::DoctorCheckStatus;
use mantle_home_core::DoctorObservation;
use mantle_home_core::DoctorReport;
use mantle_home_core::DoctorStatus;
use mantle_home_core::EXPECTED_BLOB_MODE;
use mantle_home_core::EXPECTED_LEDGER_MODE;
use mantle_home_core::EXPECTED_STATE_DIR_MODE;
use mantle_home_core::FileOwnershipMode;
use mantle_home_core::FsEntryState;
use mantle_home_core::HOME_PROFILE_REL_PATH;
use mantle_home_core::HomeGeneration;
use mantle_home_core::HomeLedger;
use mantle_home_core::LedgerHealth;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::MAX_SOURCE_ASSET_BYTES;
use mantle_home_core::MaterializationKind;
use mantle_home_core::PermissionViolation;
use mantle_home_core::content_blake3;
use mantle_home_core::evaluate_doctor;
use mantle_home_core::plan_home_status;
use mantle_home_core::unit_wants_relative_path;
use serde::Serialize;

use crate::aspen_vault_iroh::probe_vault_iroh;
use crate::errors::RunError;
use crate::home_cmd::manifest_io::collect_active_snapshot;
use crate::home_cmd::manifest_io::hash_file_blake3_bounded;
use crate::home_cmd::manifest_io::metadata_full_mode;
use crate::home_cmd::manifest_io::read_regular_file_nofollow;
use crate::home_cmd::manifest_io::resolve_home_dir;
use crate::home_cmd::manifest_io::resolve_home_state_dir;
use crate::home_cmd::manifest_io::verify_home_target_no_symlink_escape;
use crate::home_cmd::manifest_io::verify_no_symlink_escape;
use crate::home_cmd::storage::atomic_write_bytes;
use crate::home_cmd::storage::atomic_write_symlink;
use crate::home_cmd::storage::lock_home_state;
#[cfg(unix)]
use crate::home_cmd::storage::open_dir_nofollow;
use crate::home_cmd::storage::read_optional_ledger;
use crate::home_cmd::storage::read_verified_blob;
use crate::home_cmd::storage::set_file_mode;

const LEDGER_FILE_NAME: &str = "generations.json";
const BLOBS_DIR_NAME: &str = "blobs";
const HM_BAK_SCAN_MAX_DEPTH: usize = 16;
const HM_BAK_SCAN_MAX_ENTRIES: usize = 16_384;

/// Single audited self-healing repair performed by `mantle home doctor --fix`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct DoctorRepair {
    pub(super) kind: &'static str,
    pub(super) path: String,
    pub(super) detail: String,
}

#[derive(Serialize)]
struct DoctorCliJsonPayload<'a> {
    schema: &'a str,
    status: DoctorStatus,
    active_generation: Option<u64>,
    home_dir: String,
    state_dir: String,
    summary: mantle_home_core::DoctorSummary,
    checks: &'a [mantle_home_core::DoctorCheck],
    #[serde(skip_serializing_if = "Option::is_none")]
    repairs_applied: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repairs: Option<&'a [DoctorRepair]>,
}

/// Execute `mantle home doctor [--fix]`.
pub(super) fn run_doctor(
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    fix: bool,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let home_dir = resolve_home_dir(cli_home, None)?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;

    let repairs = if fix {
        apply_safe_repairs(&home_dir, &state_dir)?
    } else {
        Vec::new()
    };

    let observation = collect_doctor_observation(&home_dir, &state_dir)?;
    let report = evaluate_doctor(&observation);

    if output_format == OutputFormat::Json {
        let payload = DoctorCliJsonPayload {
            schema: &report.schema,
            status: report.status,
            active_generation: report.active_generation,
            home_dir: home_dir.display().to_string(),
            state_dir: state_dir.display().to_string(),
            summary: report.summary,
            checks: &report.checks,
            repairs_applied: fix.then_some(repairs.len()),
            repairs: fix.then_some(repairs.as_slice()),
        };
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("mantle home doctor: serializing JSON: {err}")))?;
        println!("{rendered}");
    } else {
        print!("{}", render_doctor_human(&home_dir, &state_dir, &report, fix, &repairs));
    }

    if report.status == DoctorStatus::Unhealthy {
        return Err(RunError::Reported(1));
    }
    Ok(())
}

/// Apply ONLY safe, deterministic, audited repairs before computing the post-fix `DoctorReport`:
/// 1. Verify no symlink traversal in `state_dir` and repair drifted state/blobs/ledger/blob
///    permissions via `O_NOFOLLOW` + fd-based `fchmod`.
/// 2. Remove legacy regular `*.hm-bak` clutter files (never symlinks, never other files).
/// 3. Re-materialize drifted/missing `immutable` files from BLAKE3-verified blobs and restore
///    drifted/missing `.wants` and `profile` symlinks.
/// 4. Never touch `seeded` user files or delete non-`.hm-bak` files.
fn apply_safe_repairs(home_dir: &Path, state_dir: &Path) -> Result<Vec<DoctorRepair>, RunError> {
    verify_state_dir_no_symlink_escape(home_dir, state_dir)?;
    let mut repairs = Vec::<DoctorRepair>::new();

    // Acquire exclusive lock only if state_dir already exists as a real non-symlink directory.
    let _lock = if fs::symlink_metadata(state_dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir()) {
        // First repair state_dir permissions via O_DIRECTORY|O_NOFOLLOW + fchmod before locking.
        repair_dir_mode(state_dir, EXPECTED_STATE_DIR_MODE, state_dir.display().to_string(), &mut repairs)?;
        Some(lock_home_state(state_dir)?)
    } else {
        None
    };

    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    if verify_no_symlink_escape(state_dir, Path::new(BLOBS_DIR_NAME), "doctor blobs dir").is_ok() {
        repair_dir_mode(&blobs_dir, EXPECTED_STATE_DIR_MODE, blobs_dir.display().to_string(), &mut repairs)?;
        repair_blob_file_modes(&blobs_dir, &mut repairs)?;
    }

    let ledger_path = state_dir.join(LEDGER_FILE_NAME);
    if verify_no_symlink_escape(state_dir, Path::new(LEDGER_FILE_NAME), "doctor ledger file").is_ok() {
        repair_file_mode_nofollow(&ledger_path, EXPECTED_LEDGER_MODE, ledger_path.display().to_string(), &mut repairs)?;
    }

    let ledger_opt = read_optional_ledger(state_dir).ok().flatten();
    let active_gen = ledger_opt.as_ref().and_then(HomeLedger::active);

    remove_hm_bak_clutter(home_dir, active_gen, &mut repairs);

    if let Some(active) = active_gen {
        restore_drifted_immutable_files(home_dir, state_dir, active, &mut repairs);
        restore_drifted_wants_symlinks(home_dir, active, &mut repairs);
        restore_drifted_profile_symlink(home_dir, state_dir, active, &mut repairs);
    }

    Ok(repairs)
}

fn verify_state_dir_no_symlink_escape(home_dir: &Path, state_dir: &Path) -> Result<(), RunError> {
    if let Ok(rel_state) = state_dir.strip_prefix(home_dir) {
        verify_no_symlink_escape(home_dir, rel_state, "doctor state_dir")?;
    } else if let Ok(rel_from_root) = state_dir.strip_prefix("/") {
        verify_no_symlink_escape(Path::new("/"), rel_from_root, "doctor state_dir")?;
    }
    Ok(())
}

fn repair_dir_mode(
    dir: &Path,
    expected_mode: u32,
    display_path: String,
    repairs: &mut Vec<DoctorRepair>,
) -> Result<(), RunError> {
    let Ok(sym_meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let Ok(file) = open_dir_nofollow(dir) else {
            return Ok(());
        };
        let Ok(meta) = file.metadata() else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Ok(());
        }
        let actual_mode = metadata_full_mode(&meta);
        if actual_mode == expected_mode {
            return Ok(());
        }
        set_file_mode(&file, dir, expected_mode)?;
        repairs.push(DoctorRepair {
            kind: "repair-permission",
            path: display_path,
            detail: format!("repaired directory permissions 0o{actual_mode:04o} -> 0o{expected_mode:04o}"),
        });
    }
    #[cfg(not(unix))]
    {
        let _ = (expected_mode, display_path, repairs);
    }
    Ok(())
}

fn repair_file_mode_nofollow(
    path: &Path,
    expected_mode: u32,
    display_path: String,
    repairs: &mut Vec<DoctorRepair>,
) -> Result<(), RunError> {
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Ok(());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(file) = opts.open(path) else {
        return Ok(());
    };
    let Ok(meta) = file.metadata() else {
        return Ok(());
    };
    if !meta.is_file() {
        return Ok(());
    }
    let actual_mode = metadata_full_mode(&meta);
    if actual_mode == expected_mode {
        return Ok(());
    }
    set_file_mode(&file, path, expected_mode)?;
    repairs.push(DoctorRepair {
        kind: "repair-permission",
        path: display_path,
        detail: format!("repaired file permissions 0o{actual_mode:04o} -> 0o{expected_mode:04o}"),
    });
    Ok(())
}

fn repair_blob_file_modes(blobs_dir: &Path, repairs: &mut Vec<DoctorRepair>) -> Result<(), RunError> {
    let Ok(rd) = fs::read_dir(blobs_dir) else {
        return Ok(());
    };
    let mut entries = Vec::<(String, PathBuf)>::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        entries.push((format!("{BLOBS_DIR_NAME}/{name}"), item.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path) in entries {
        repair_file_mode_nofollow(&path, EXPECTED_BLOB_MODE, rel, repairs)?;
    }
    Ok(())
}

fn remove_hm_bak_clutter(home_dir: &Path, active_gen: Option<&HomeGeneration>, repairs: &mut Vec<DoctorRepair>) {
    let mut candidates = BTreeSet::<String>::new();
    for rel in scan_hm_bak_under_config(home_dir) {
        candidates.insert(rel);
    }
    if let Some(active) = active_gen {
        let mut parent_dirs = BTreeSet::<String>::new();
        for path in active.files.keys() {
            if let Some((parent, _)) = path.rsplit_once('/') {
                parent_dirs.insert(parent.to_string());
            }
        }
        for parent_rel in parent_dirs {
            let parent_path = home_dir.join(&parent_rel);
            let Ok(meta) = fs::symlink_metadata(&parent_path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let Ok(rd) = fs::read_dir(&parent_path) else {
                continue;
            };
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().to_string();
                if name == ".hm-bak" || name.ends_with(".hm-bak") {
                    candidates.insert(format!("{parent_rel}/{name}"));
                }
            }
        }
    }

    for rel in candidates {
        let rel_path = Path::new(&rel);
        if verify_home_target_no_symlink_escape(home_dir, rel_path, "doctor hm-bak cleanup").is_err() {
            continue;
        }
        let full_path = home_dir.join(rel_path);
        let Ok(meta) = fs::symlink_metadata(&full_path) else {
            continue;
        };
        // Strictly remove ONLY regular non-symlink `.hm-bak` files.
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if fs::remove_file(&full_path).is_ok() {
            repairs.push(DoctorRepair {
                kind: "remove-hm-bak",
                path: rel,
                detail: String::from("removed legacy regular .hm-bak clutter file"),
            });
        }
    }
}

fn restore_drifted_immutable_files(
    home_dir: &Path,
    state_dir: &Path,
    active: &HomeGeneration,
    repairs: &mut Vec<DoctorRepair>,
) {
    for rec in active.files.values() {
        if rec.mode != FileOwnershipMode::Immutable {
            continue;
        }
        let rel_path = Path::new(&rec.path);
        if verify_home_target_no_symlink_escape(home_dir, rel_path, "doctor restore immutable").is_err() {
            continue;
        }
        let dest = home_dir.join(rel_path);
        if fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        match rec.materialization {
            MaterializationKind::RegularFile => restore_immutable_regular_file(state_dir, &dest, rec, repairs),
            MaterializationKind::Symlink => restore_immutable_symlink(&dest, rec, repairs),
        }
    }
}

fn restore_immutable_regular_file(
    state_dir: &Path,
    dest: &Path,
    rec: &mantle_home_core::ManagedFileRecord,
    repairs: &mut Vec<DoctorRepair>,
) {
    let expected_mode = rec.permissions.unwrap_or(DEFAULT_IMMUTABLE_MODE);
    let is_clean = read_regular_file_nofollow(dest, u64::from(MAX_CONTENT_BYTES))
        .is_ok_and(|(bytes, meta)| content_blake3(&bytes) == rec.blake3 && metadata_full_mode(&meta) == expected_mode);
    if is_clean {
        return;
    }
    let Some(blob_hex) = rec.blob_blake3.as_deref() else {
        return;
    };
    if blob_hex != rec.blake3 {
        return;
    }
    let Ok(bytes) = read_verified_blob(state_dir, blob_hex) else {
        return;
    };
    if atomic_write_bytes(dest, &bytes, expected_mode).is_ok() {
        repairs.push(DoctorRepair {
            kind: "restore-immutable",
            path: rec.path.clone(),
            detail: format!("re-materialized immutable file from BLAKE3-verified blob (mode 0o{expected_mode:04o})"),
        });
    }
}

fn restore_immutable_symlink(dest: &Path, rec: &mantle_home_core::ManagedFileRecord, repairs: &mut Vec<DoctorRepair>) {
    let Some(expected_target) = rec.symlink_target.as_deref() else {
        return;
    };
    let target_verified = hash_file_blake3_bounded(Path::new(expected_target), MAX_SOURCE_ASSET_BYTES)
        .ok()
        .flatten()
        .is_some_and(|(digest, _)| digest == rec.blake3);
    if !target_verified {
        return;
    }
    let is_clean = fs::symlink_metadata(dest).is_ok_and(|meta| meta.file_type().is_symlink())
        && fs::read_link(dest).is_ok_and(|actual| actual == Path::new(expected_target));
    if is_clean {
        return;
    }
    if atomic_write_symlink(dest, expected_target).is_ok() {
        repairs.push(DoctorRepair {
            kind: "restore-immutable",
            path: rec.path.clone(),
            detail: format!("re-materialized immutable symlink -> '{expected_target}'"),
        });
    }
}

fn restore_drifted_wants_symlinks(home_dir: &Path, active: &HomeGeneration, repairs: &mut Vec<DoctorRepair>) {
    for (unit_name, targets) in &active.enabled_user_units {
        let expected_target = format!("../{unit_name}");
        for target in targets {
            let rel = unit_wants_relative_path(target, unit_name);
            let rel_path = Path::new(&rel);
            if verify_home_target_no_symlink_escape(home_dir, rel_path, "doctor restore wants").is_err() {
                continue;
            }
            let dest = home_dir.join(rel_path);
            let can_replace = match fs::symlink_metadata(&dest) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Ok(meta) if meta.file_type().is_symlink() => {
                    !fs::read_link(&dest).is_ok_and(|actual| actual == Path::new(&expected_target))
                }
                _ => false,
            };
            if can_replace && atomic_write_symlink(&dest, &expected_target).is_ok() {
                repairs.push(DoctorRepair {
                    kind: "restore-wants",
                    path: rel,
                    detail: format!("restored systemd .wants symlink -> '{expected_target}'"),
                });
            }
        }
    }
}

fn restore_drifted_profile_symlink(
    home_dir: &Path,
    state_dir: &Path,
    active: &HomeGeneration,
    repairs: &mut Vec<DoctorRepair>,
) {
    let Some(expected_dir_str) = active.profile_dir.as_deref() else {
        return;
    };
    let expected_dir = Path::new(expected_dir_str);
    let profiles_root = state_dir.join("profiles");
    if !expected_dir.starts_with(&profiles_root) {
        return;
    }
    let is_real_profile_dir =
        fs::symlink_metadata(expected_dir).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
    if !is_real_profile_dir {
        return;
    }
    let rel_path = Path::new(HOME_PROFILE_REL_PATH);
    if verify_home_target_no_symlink_escape(home_dir, rel_path, "doctor restore profile").is_err() {
        return;
    }
    let dest = home_dir.join(rel_path);
    let can_replace = match fs::symlink_metadata(&dest) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Ok(meta) if meta.file_type().is_symlink() => !fs::read_link(&dest).is_ok_and(|actual| actual == expected_dir),
        _ => false,
    };
    if can_replace && atomic_write_symlink(&dest, expected_dir_str).is_ok() {
        repairs.push(DoctorRepair {
            kind: "restore-profile",
            path: String::from(HOME_PROFILE_REL_PATH),
            detail: format!("restored home profile symlink -> '{expected_dir_str}'"),
        });
    }
}

fn collect_doctor_observation(home_dir: &Path, state_dir: &Path) -> Result<DoctorObservation, RunError> {
    let (has_state_dir, state_dir_mode) = inspect_dir_mode(state_dir);
    let blobs_dir = state_dir.join(BLOBS_DIR_NAME);
    let (has_blobs_dir, blobs_dir_mode) = inspect_dir_mode(&blobs_dir);
    let (has_ledger_file, ledger_file_mode) = inspect_regular_file_mode(&state_dir.join(LEDGER_FILE_NAME));

    let (ledger_health, ledger_opt) = inspect_ledger_health(state_dir);
    let (blob_permission_violations, unexpected_blob_entries) = audit_blob_dir_entries(&blobs_dir);
    let (missing_blobs, corrupted_blobs) = audit_retained_blobs(&blobs_dir, ledger_opt.as_ref());
    let active_gen = ledger_opt.as_ref().and_then(HomeLedger::active);

    let mut managed_file_permission_violations = Vec::new();
    let mut broken_managed_symlinks = Vec::new();
    let mut drifted_paths = Vec::new();

    if let Some(active) = active_gen {
        let snapshot = collect_active_snapshot(home_dir, ledger_opt.as_ref())?;
        let status =
            plan_home_status(ledger_opt.as_ref(), &snapshot).map_err(|err| RunError::Internal(err.to_string()))?;
        for entry in &status.drifted {
            drifted_paths.push(entry.path.clone());
        }
        drifted_paths.sort();
        drifted_paths.dedup();

        audit_active_managed_paths(
            home_dir,
            active,
            &snapshot,
            &mut managed_file_permission_violations,
            &mut broken_managed_symlinks,
        );
    }

    let hm_bak_paths = scan_hm_bak_under_config(home_dir);
    let vault_probe = probe_vault_iroh();
    let requires_vault_credentials = active_gen.is_some_and(|gen_rec| !gen_rec.credentials.is_empty());

    Ok(DoctorObservation {
        has_state_dir,
        state_dir_mode,
        has_blobs_dir,
        blobs_dir_mode,
        has_ledger_file,
        ledger_file_mode,
        ledger: ledger_health,
        blob_permission_violations,
        unexpected_blob_entries,
        missing_blobs,
        corrupted_blobs,
        managed_file_permission_violations,
        broken_managed_symlinks,
        drifted_paths,
        hm_bak_paths,
        has_vault_socket: vault_probe.reachable,
        has_vault_client_key: vault_probe.enrolled_key_present,
        requires_vault_credentials,
        vault_detail: Some(vault_probe.detail),
    })
}

fn inspect_dir_mode(dir: &Path) -> (bool, Option<u32>) {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => (true, Some(metadata_full_mode(&meta))),
        Ok(_) => (true, Some(0)),
        Err(_) => (false, None),
    }
}

fn inspect_regular_file_mode(path: &Path) -> (bool, Option<u32>) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => (true, Some(metadata_full_mode(&meta))),
        Ok(_) => (true, Some(0)),
        Err(_) => (false, None),
    }
}

fn inspect_ledger_health(state_dir: &Path) -> (LedgerHealth, Option<HomeLedger>) {
    match read_optional_ledger(state_dir) {
        Ok(None) => (LedgerHealth::Absent, None),
        Ok(Some(ledger)) => {
            let gen_count = u32::try_from(ledger.generations.len()).unwrap_or(u32::MAX);
            let health = LedgerHealth::Valid {
                active_generation: ledger.active_generation,
                generation_count: gen_count,
            };
            (health, Some(ledger))
        }
        Err(err) => (
            LedgerHealth::Corrupt {
                error: err.message().to_string(),
            },
            None,
        ),
    }
}

fn audit_blob_dir_entries(blobs_dir: &Path) -> (Vec<PermissionViolation>, Vec<String>) {
    let Ok(rd) = fs::read_dir(blobs_dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut violations = Vec::new();
    let mut unexpected = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let rel = format!("{BLOBS_DIR_NAME}/{name}");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            unexpected.push(rel);
            continue;
        };
        if !meta.is_file() {
            unexpected.push(rel);
            continue;
        }
        let actual_mode = metadata_full_mode(&meta);
        if actual_mode != EXPECTED_BLOB_MODE {
            violations.push(PermissionViolation {
                path: rel,
                expected_mode: EXPECTED_BLOB_MODE,
                actual_mode,
            });
        }
    }
    violations.sort_by(|a, b| a.path.cmp(&b.path));
    unexpected.sort();
    (violations, unexpected)
}

fn audit_retained_blobs(blobs_dir: &Path, ledger_opt: Option<&HomeLedger>) -> (Vec<String>, Vec<String>) {
    let Some(ledger) = ledger_opt else {
        return (Vec::new(), Vec::new());
    };
    let mut required = BTreeSet::<String>::new();
    for gen_rec in ledger.generations.values() {
        for rec in gen_rec.files.values() {
            if let Some(blob) = &rec.blob_blake3 {
                required.insert(blob.clone());
            }
        }
        for rec in gen_rec.user_units.values() {
            required.insert(rec.blob_blake3.clone());
        }
        for backup in gen_rec.backup_blobs.values() {
            if let BackupEntry::RegularFile { blob_blake3, .. } = backup {
                required.insert(blob_blake3.clone());
            }
        }
    }
    let mut missing = Vec::new();
    let mut corrupted = Vec::new();
    for digest in required {
        let blob_path = blobs_dir.join(&digest);
        let is_present = fs::symlink_metadata(&blob_path).is_ok_and(|meta| meta.is_file());
        if !is_present {
            missing.push(digest);
            continue;
        }
        match read_regular_file_nofollow(&blob_path, u64::from(MAX_CONTENT_BYTES)) {
            Ok((bytes, _)) if content_blake3(&bytes) == digest => {}
            Ok(_) | Err(_) => corrupted.push(digest),
        }
    }
    (missing, corrupted)
}

fn audit_active_managed_paths(
    home_dir: &Path,
    active: &HomeGeneration,
    snapshot: &mantle_home_core::FsSnapshot,
    perm_violations: &mut Vec<PermissionViolation>,
    broken_symlinks: &mut Vec<String>,
) {
    for rec in active.files.values() {
        let state = snapshot.entry_or_absent(&rec.path);
        if matches!(state, FsEntryState::Symlink { .. }) && is_dangling_symlink(&home_dir.join(&rec.path)) {
            broken_symlinks.push(rec.path.clone());
        }
        if rec.mode == FileOwnershipMode::Seeded || rec.materialization != MaterializationKind::RegularFile {
            continue;
        }
        if let FsEntryState::RegularFile { mode, .. } = state
            && let Some(expected_mode) = rec.permissions
            && *mode != expected_mode
        {
            perm_violations.push(PermissionViolation {
                path: rec.path.clone(),
                expected_mode,
                actual_mode: *mode,
            });
        }
    }
    for rec in active.user_units.values() {
        let state = snapshot.entry_or_absent(&rec.path);
        if matches!(state, FsEntryState::Symlink { .. }) && is_dangling_symlink(&home_dir.join(&rec.path)) {
            broken_symlinks.push(rec.path.clone());
        }
        if let FsEntryState::RegularFile { mode, .. } = state
            && *mode != rec.permissions
        {
            perm_violations.push(PermissionViolation {
                path: rec.path.clone(),
                expected_mode: rec.permissions,
                actual_mode: *mode,
            });
        }
    }
    for (unit_name, targets) in &active.enabled_user_units {
        for target in targets {
            let rel = unit_wants_relative_path(target, unit_name);
            let state = snapshot.entry_or_absent(&rel);
            if matches!(state, FsEntryState::Symlink { .. }) && is_dangling_symlink(&home_dir.join(&rel)) {
                broken_symlinks.push(rel);
            }
        }
    }
    if active.profile_dir.is_some() {
        let state = snapshot.entry_or_absent(HOME_PROFILE_REL_PATH);
        if matches!(state, FsEntryState::Symlink { .. }) && is_dangling_symlink(&home_dir.join(HOME_PROFILE_REL_PATH)) {
            broken_symlinks.push(String::from(HOME_PROFILE_REL_PATH));
        }
    }
    perm_violations.sort_by(|a, b| a.path.cmp(&b.path));
    broken_symlinks.sort();
}

fn is_dangling_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) && fs::metadata(path).is_err()
}

fn scan_hm_bak_under_config(home_dir: &Path) -> Vec<String> {
    let config_dir = home_dir.join(".config");
    let Ok(root_meta) = fs::symlink_metadata(&config_dir) else {
        return Vec::new();
    };
    if !root_meta.is_dir() {
        return Vec::new();
    }

    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(config_dir, String::from(".config"), 0)];
    let mut seen: usize = 0;

    'scan: while let Some((dir, rel_prefix, depth)) = stack.pop() {
        if depth > HM_BAK_SCAN_MAX_DEPTH {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            seen = seen.saturating_add(1);
            if seen > HM_BAK_SCAN_MAX_ENTRIES {
                break 'scan;
            }
            let name = item.file_name().to_string_lossy().to_string();
            let rel = format!("{rel_prefix}/{name}");
            let path = item.path();
            if name == ".hm-bak" || name.ends_with(".hm-bak") {
                found.push(rel);
                continue;
            }
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                stack.push((path, rel, depth.saturating_add(1)));
            }
        }
    }
    found.sort();
    found
}

fn render_doctor_human(
    home_dir: &Path,
    state_dir: &Path,
    report: &DoctorReport,
    fix: bool,
    repairs: &[DoctorRepair],
) -> String {
    let gen_label = report.active_generation.map_or_else(|| String::from("none"), |id| id.to_string());
    let mut out = String::new();
    if fix {
        out.push_str(&format!("mantle home doctor --fix: applied {} repair(s)\n", repairs.len()));
        for repair in repairs {
            out.push_str(&format!("  [FIX ] {:<18} {} ({})\n", repair.kind, repair.path, repair.detail));
        }
    }
    out.push_str(&format!(
        "mantle home doctor: status={} active_gen={gen_label} pass={} warn={} fail={} home={} state={}\n",
        status_label(report.status),
        report.summary.pass_count,
        report.summary.warn_count,
        report.summary.fail_count,
        home_dir.display(),
        state_dir.display(),
    ));
    for check in &report.checks {
        out.push_str(&format!("  [{:<4}] {:<20} {}\n", check_status_tag(check.status), check.name, check.detail));
    }
    out
}

const fn status_label(status: DoctorStatus) -> &'static str {
    match status {
        DoctorStatus::Healthy => "healthy",
        DoctorStatus::Degraded => "degraded",
        DoctorStatus::Unhealthy => "unhealthy",
    }
}

const fn check_status_tag(status: DoctorCheckStatus) -> &'static str {
    match status {
        DoctorCheckStatus::Pass => "PASS",
        DoctorCheckStatus::Warn => "WARN",
        DoctorCheckStatus::Fail => "FAIL",
    }
}
