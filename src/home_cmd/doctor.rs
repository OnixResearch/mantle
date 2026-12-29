//! Live health auditor (`mantle home doctor`): inspects `$HOME`, `mantle-home` state dir
//! permissions, blob store integrity, ledger validity, managed drift, `.hm-bak` clutter, and
//! `aspen-vault` socket/loopback availability.

use std::collections::BTreeSet;
use std::fs;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use mantle_application_contract::OutputFormat;
use mantle_home_core::BackupEntry;
use mantle_home_core::DoctorCheckStatus;
use mantle_home_core::DoctorObservation;
use mantle_home_core::DoctorReport;
use mantle_home_core::DoctorStatus;
use mantle_home_core::EXPECTED_BLOB_MODE;
use mantle_home_core::FileOwnershipMode;
use mantle_home_core::FsEntryState;
use mantle_home_core::HomeGeneration;
use mantle_home_core::HomeLedger;
use mantle_home_core::LedgerHealth;
use mantle_home_core::MAX_CONTENT_BYTES;
use mantle_home_core::MaterializationKind;
use mantle_home_core::PermissionViolation;
use mantle_home_core::content_blake3;
use mantle_home_core::evaluate_doctor;
use mantle_home_core::plan_home_status;
use serde::Serialize;

use crate::errors::RunError;
use crate::home_cmd::manifest_io::collect_active_snapshot;
use crate::home_cmd::manifest_io::metadata_full_mode;
use crate::home_cmd::manifest_io::read_bounded_bytes;
use crate::home_cmd::manifest_io::resolve_home_dir;
use crate::home_cmd::manifest_io::resolve_home_state_dir;
use crate::home_cmd::storage::read_optional_ledger;

const LEDGER_FILE_NAME: &str = "generations.json";
const BLOBS_DIR_NAME: &str = "blobs";
const HM_BAK_SCAN_MAX_DEPTH: usize = 16;
const HM_BAK_SCAN_MAX_ENTRIES: usize = 16_384;
const ASPEN_VAULT_SOCKET_ENV: &str = "ASPEN_VAULT_SOCKET";
const ASPEN_VAULT_URL_ENV: &str = "ASPEN_VAULT_URL";
const VAULT_TCP_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Serialize)]
struct DoctorCliJsonPayload<'a> {
    schema: &'a str,
    status: DoctorStatus,
    active_generation: Option<u64>,
    home_dir: String,
    state_dir: String,
    summary: mantle_home_core::DoctorSummary,
    checks: &'a [mantle_home_core::DoctorCheck],
}

/// Execute `mantle home doctor`.
pub(super) fn run_doctor(
    cli_home: Option<&Path>,
    explicit_state_dir: Option<&Path>,
    output_format: OutputFormat,
) -> Result<(), RunError> {
    let home_dir = resolve_home_dir(cli_home, None)?;
    let state_dir = resolve_home_state_dir(explicit_state_dir, &home_dir)?;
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
        };
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("mantle home doctor: serializing JSON: {err}")))?;
        println!("{rendered}");
    } else {
        print!("{}", render_doctor_human(&home_dir, &state_dir, &report));
    }

    if report.status == DoctorStatus::Unhealthy {
        return Err(RunError::Reported(1));
    }
    Ok(())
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
    let has_vault_socket = detect_aspen_vault_socket();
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
        has_vault_socket,
        requires_vault_credentials,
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
        match read_bounded_bytes(&blob_path, u64::from(MAX_CONTENT_BYTES)) {
            Ok(bytes) if content_blake3(&bytes) == digest => {}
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

fn detect_aspen_vault_socket() -> bool {
    let explicit_socket = std::env::var_os(ASPEN_VAULT_SOCKET_ENV).filter(|val| !val.is_empty());
    let explicit_url = std::env::var(ASPEN_VAULT_URL_ENV).ok().filter(|val| !val.trim().is_empty());

    if explicit_socket.is_some() || explicit_url.is_some() {
        if let Some(sock) = explicit_socket
            && is_unix_socket(Path::new(&sock))
        {
            return true;
        }
        if let Some(url) = explicit_url
            && probe_loopback_vault_url(&url)
        {
            return true;
        }
        return false;
    }

    let mut candidates = Vec::<PathBuf>::new();
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|val| !val.is_empty()) {
        let base = PathBuf::from(runtime_dir);
        candidates.push(base.join("aspen-vault").join("vault.sock"));
        candidates.push(base.join("aspen-vault.sock"));
    }
    candidates.push(PathBuf::from("/run/aspen-vault/vault.sock"));
    candidates.push(PathBuf::from("/run/aspen-vault.sock"));
    candidates.iter().any(|path| is_unix_socket(path))
}

fn probe_loopback_vault_url(raw_url: &str) -> bool {
    let Some(addr) = parse_loopback_vault_addr(raw_url) else {
        return false;
    };
    TcpStream::connect_timeout(&addr, VAULT_TCP_TIMEOUT).is_ok()
}

fn parse_loopback_vault_addr(raw_url: &str) -> Option<SocketAddr> {
    let trimmed = raw_url.trim().trim_end_matches('/');
    let authority = trimmed.strip_prefix("https://").or_else(|| trimmed.strip_prefix("http://"))?;
    if authority.contains('/') || authority.contains('@') || authority.contains('?') || authority.contains('#') {
        return None;
    }
    if let Some(port_str) = authority.strip_prefix("127.0.0.1:") {
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    if let Some(port_str) = authority.strip_prefix("[::1]:") {
        let port = port_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return Some(SocketAddr::from((Ipv6Addr::LOCALHOST, port)));
    }
    None
}

fn is_unix_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).is_ok()
    }
}

fn render_doctor_human(home_dir: &Path, state_dir: &Path, report: &DoctorReport) -> String {
    let gen_label = report.active_generation.map_or_else(|| String::from("none"), |id| id.to_string());
    let mut out = format!(
        "mantle home doctor: status={} active_gen={gen_label} pass={} warn={} fail={} home={} state={}\n",
        status_label(report.status),
        report.summary.pass_count,
        report.summary.warn_count,
        report.summary.fail_count,
        home_dir.display(),
        state_dir.display(),
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_loopback_vault_addr_accepts_only_strict_loopback_urls() {
        assert_eq!(
            parse_loopback_vault_addr("https://127.0.0.1:8443"),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 8443)))
        );
        assert_eq!(
            parse_loopback_vault_addr("http://127.0.0.1:9000/"),
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 9000)))
        );
        assert_eq!(
            parse_loopback_vault_addr("https://[::1]:8443"),
            Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 8443)))
        );
        // Fail closed on non-loopback, port 0, paths, userinfo, or bad schemes.
        assert_eq!(parse_loopback_vault_addr("https://10.0.0.1:8443"), None);
        assert_eq!(parse_loopback_vault_addr("https://localhost:8443"), None);
        assert_eq!(parse_loopback_vault_addr("https://127.0.0.1:0"), None);
        assert_eq!(parse_loopback_vault_addr("ftp://127.0.0.1:8443"), None);
        assert_eq!(parse_loopback_vault_addr("https://127.0.0.1:8443/v1"), None);
        assert_eq!(parse_loopback_vault_addr("https://user@127.0.0.1:8443"), None);
    }
}
