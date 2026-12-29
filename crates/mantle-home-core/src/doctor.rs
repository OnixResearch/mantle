//! Pure deterministic health evaluator for `mantle home doctor`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier emitted by `mantle home doctor --json`.
pub const HOME_DOCTOR_SCHEMA: &str = "mantle.home-doctor.v1";
/// Required private directory permission mode for `<state_dir>` and `<state_dir>/blobs`.
pub const EXPECTED_STATE_DIR_MODE: u32 = 0o700;
/// Required private file permission mode for `<state_dir>/generations.json`.
pub const EXPECTED_LEDGER_MODE: u32 = 0o600;
/// Required read-only permission mode for content-addressed rollback blobs.
pub const EXPECTED_BLOB_MODE: u32 = 0o400;

/// Overall aggregate health status returned by `mantle home doctor`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoctorStatus {
    Healthy,
    Degraded,
    Unhealthy,
}

/// Result status for an individual doctor audit check.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
}

/// Observed validity of `<state_dir>/generations.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum LedgerHealth {
    Absent,
    Valid {
        active_generation: Option<u64>,
        generation_count: u32,
    },
    Corrupt {
        error: String,
    },
}

/// Recorded POSIX permission mismatch on a state directory, ledger, blob, or managed file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PermissionViolation {
    pub path: String,
    pub expected_mode: u32,
    pub actual_mode: u32,
}

/// Pure observation snapshot collected by the CLI shell and fed into `evaluate_doctor`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorObservation {
    pub has_state_dir: bool,
    pub state_dir_mode: Option<u32>,
    pub has_blobs_dir: bool,
    pub blobs_dir_mode: Option<u32>,
    pub has_ledger_file: bool,
    pub ledger_file_mode: Option<u32>,
    pub ledger: LedgerHealth,
    pub blob_permission_violations: Vec<PermissionViolation>,
    pub unexpected_blob_entries: Vec<String>,
    pub missing_blobs: Vec<String>,
    pub corrupted_blobs: Vec<String>,
    pub managed_file_permission_violations: Vec<PermissionViolation>,
    pub broken_managed_symlinks: Vec<String>,
    pub drifted_paths: Vec<String>,
    pub hm_bak_paths: Vec<String>,
    pub has_vault_socket: bool,
    #[serde(default)]
    pub has_vault_client_key: bool,
    pub requires_vault_credentials: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_detail: Option<String>,
}

/// Single deterministic audit check result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub detail: String,
}

/// Deterministic summary counters attached to a `DoctorReport`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorSummary {
    pub total_checks: u32,
    pub pass_count: u32,
    pub warn_count: u32,
    pub fail_count: u32,
    pub drift_count: u32,
    pub broken_symlink_count: u32,
    pub permission_violation_count: u32,
    pub hm_bak_count: u32,
}

/// Full deterministic report produced by `evaluate_doctor`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema: String,
    pub status: DoctorStatus,
    pub active_generation: Option<u64>,
    pub summary: DoctorSummary,
    pub checks: Vec<DoctorCheck>,
}

/// Evaluate a live `$HOME` + `mantle-home` state observation into a deterministic `DoctorReport`.
pub fn evaluate_doctor(obs: &DoctorObservation) -> DoctorReport {
    let mut checks = Vec::with_capacity(8);
    checks.push(check_ledger(&obs.ledger));
    checks.push(check_state_dir_permissions(obs));
    checks.push(check_blob_store(obs));
    checks.push(check_managed_permissions(obs));
    checks.push(check_broken_symlinks(obs));
    checks.push(check_managed_drift(obs));
    checks.push(check_hm_bak_clutter(obs));
    checks.push(check_vault_socket(obs));

    let mut pass_count: u32 = 0;
    let mut warn_count: u32 = 0;
    let mut fail_count: u32 = 0;
    for item in &checks {
        match item.status {
            DoctorCheckStatus::Pass => pass_count = pass_count.saturating_add(1),
            DoctorCheckStatus::Warn => warn_count = warn_count.saturating_add(1),
            DoctorCheckStatus::Fail => fail_count = fail_count.saturating_add(1),
        }
    }

    let status = if fail_count > 0 {
        DoctorStatus::Unhealthy
    } else if warn_count > 0 {
        DoctorStatus::Degraded
    } else {
        DoctorStatus::Healthy
    };

    let active_generation = match &obs.ledger {
        LedgerHealth::Valid { active_generation, .. } => *active_generation,
        LedgerHealth::Absent | LedgerHealth::Corrupt { .. } => None,
    };

    let state_dir_violations = count_state_dir_violations(obs);
    let perm_violations = state_dir_violations
        .saturating_add(saturating_len(&obs.blob_permission_violations))
        .saturating_add(saturating_len(&obs.managed_file_permission_violations));

    let summary = DoctorSummary {
        total_checks: saturating_len(&checks),
        pass_count,
        warn_count,
        fail_count,
        drift_count: saturating_len(&obs.drifted_paths),
        broken_symlink_count: saturating_len(&obs.broken_managed_symlinks),
        permission_violation_count: perm_violations,
        hm_bak_count: saturating_len(&obs.hm_bak_paths),
    };

    DoctorReport {
        schema: String::from(HOME_DOCTOR_SCHEMA),
        status,
        active_generation,
        summary,
        checks,
    }
}

fn check_ledger(ledger: &LedgerHealth) -> DoctorCheck {
    match ledger {
        LedgerHealth::Valid {
            active_generation: Some(gen_id),
            generation_count,
        } => DoctorCheck {
            name: String::from("ledger"),
            status: DoctorCheckStatus::Pass,
            detail: format!("ledger valid; active generation {gen_id} ({generation_count} retained)"),
        },
        LedgerHealth::Valid {
            active_generation: None,
            generation_count,
        } => DoctorCheck {
            name: String::from("ledger"),
            status: DoctorCheckStatus::Warn,
            detail: format!("ledger valid with no active generation ({generation_count} retained)"),
        },
        LedgerHealth::Absent => DoctorCheck {
            name: String::from("ledger"),
            status: DoctorCheckStatus::Warn,
            detail: String::from("no mantle home ledger present yet; run `mantle home apply`"),
        },
        LedgerHealth::Corrupt { error } => DoctorCheck {
            name: String::from("ledger"),
            status: DoctorCheckStatus::Fail,
            detail: format!("ledger validation failed: {error}"),
        },
    }
}

fn check_state_dir_permissions(obs: &DoctorObservation) -> DoctorCheck {
    let mut issues = Vec::new();
    if obs.has_state_dir && obs.state_dir_mode != Some(EXPECTED_STATE_DIR_MODE) {
        let actual = obs.state_dir_mode.unwrap_or(0);
        issues.push(format!("state_dir mode 0o{actual:04o} != 0o{EXPECTED_STATE_DIR_MODE:04o}"));
    }
    if obs.has_blobs_dir && obs.blobs_dir_mode != Some(EXPECTED_STATE_DIR_MODE) {
        let actual = obs.blobs_dir_mode.unwrap_or(0);
        issues.push(format!("blobs dir mode 0o{actual:04o} != 0o{EXPECTED_STATE_DIR_MODE:04o}"));
    }
    if obs.has_ledger_file && obs.ledger_file_mode != Some(EXPECTED_LEDGER_MODE) {
        let actual = obs.ledger_file_mode.unwrap_or(0);
        issues.push(format!("generations.json mode 0o{actual:04o} != 0o{EXPECTED_LEDGER_MODE:04o}"));
    }
    if issues.is_empty() {
        let detail = if obs.has_state_dir {
            String::from("state directory (0700), blobs directory (0700), and ledger (0600) permissions are valid")
        } else {
            String::from("state directory not yet created")
        };
        return DoctorCheck {
            name: String::from("state_permissions"),
            status: DoctorCheckStatus::Pass,
            detail,
        };
    }
    DoctorCheck {
        name: String::from("state_permissions"),
        status: DoctorCheckStatus::Fail,
        detail: issues.join("; "),
    }
}

fn check_blob_store(obs: &DoctorObservation) -> DoctorCheck {
    let is_clean = obs.blob_permission_violations.is_empty()
        && obs.unexpected_blob_entries.is_empty()
        && obs.missing_blobs.is_empty()
        && obs.corrupted_blobs.is_empty();
    if is_clean {
        return DoctorCheck {
            name: String::from("blob_store"),
            status: DoctorCheckStatus::Pass,
            detail: String::from("stored blobs are 0400 and all retained generation/backup blobs verified by BLAKE3"),
        };
    }
    let mut parts = Vec::new();
    if !obs.blob_permission_violations.is_empty() {
        parts.push(format!("{} blob(s) do not have mode 0400", obs.blob_permission_violations.len()));
    }
    if !obs.unexpected_blob_entries.is_empty() {
        parts.push(format!("{} unexpected non-regular entry(s) in blobs/", obs.unexpected_blob_entries.len()));
    }
    if !obs.missing_blobs.is_empty() {
        parts.push(format!("{} generation/backup blob(s) missing", obs.missing_blobs.len()));
    }
    if !obs.corrupted_blobs.is_empty() {
        parts.push(format!("{} generation/backup blob(s) failed BLAKE3 verification", obs.corrupted_blobs.len()));
    }
    DoctorCheck {
        name: String::from("blob_store"),
        status: DoctorCheckStatus::Fail,
        detail: parts.join("; "),
    }
}

fn check_managed_permissions(obs: &DoctorObservation) -> DoctorCheck {
    if obs.managed_file_permission_violations.is_empty() {
        return DoctorCheck {
            name: String::from("managed_permissions"),
            status: DoctorCheckStatus::Pass,
            detail: String::from("all tracked managed files match recorded permissions"),
        };
    }
    let sample: Vec<String> = obs
        .managed_file_permission_violations
        .iter()
        .take(5)
        .map(|v| format!("{} (0o{:04o} != 0o{:04o})", v.path, v.actual_mode, v.expected_mode))
        .collect();
    DoctorCheck {
        name: String::from("managed_permissions"),
        status: DoctorCheckStatus::Fail,
        detail: format!(
            "{} managed file permission violation(s): {}",
            obs.managed_file_permission_violations.len(),
            sample.join(", ")
        ),
    }
}

fn check_broken_symlinks(obs: &DoctorObservation) -> DoctorCheck {
    if obs.broken_managed_symlinks.is_empty() {
        return DoctorCheck {
            name: String::from("broken_symlinks"),
            status: DoctorCheckStatus::Pass,
            detail: String::from("zero broken symlinks among managed paths"),
        };
    }
    let sample: Vec<&str> = obs.broken_managed_symlinks.iter().take(5).map(String::as_str).collect();
    DoctorCheck {
        name: String::from("broken_symlinks"),
        status: DoctorCheckStatus::Fail,
        detail: format!("{} broken managed symlink(s): {}", obs.broken_managed_symlinks.len(), sample.join(", ")),
    }
}

fn check_managed_drift(obs: &DoctorObservation) -> DoctorCheck {
    if obs.drifted_paths.is_empty() {
        return DoctorCheck {
            name: String::from("managed_drift"),
            status: DoctorCheckStatus::Pass,
            detail: String::from("active generation tracked files and user units are drift-free"),
        };
    }
    let sample: Vec<&str> = obs.drifted_paths.iter().take(5).map(String::as_str).collect();
    DoctorCheck {
        name: String::from("managed_drift"),
        status: DoctorCheckStatus::Warn,
        detail: format!("{} drifted managed path(s): {}", obs.drifted_paths.len(), sample.join(", ")),
    }
}

fn check_hm_bak_clutter(obs: &DoctorObservation) -> DoctorCheck {
    if obs.hm_bak_paths.is_empty() {
        return DoctorCheck {
            name: String::from("hm_bak_clutter"),
            status: DoctorCheckStatus::Pass,
            detail: String::from("zero .hm-bak files found under ~/.config"),
        };
    }
    let sample: Vec<&str> = obs.hm_bak_paths.iter().take(5).map(String::as_str).collect();
    DoctorCheck {
        name: String::from("hm_bak_clutter"),
        status: DoctorCheckStatus::Warn,
        detail: format!("{} .hm-bak clutter file(s) found: {}", obs.hm_bak_paths.len(), sample.join(", ")),
    }
}

fn check_vault_socket(obs: &DoctorObservation) -> DoctorCheck {
    if obs.has_vault_socket {
        if obs.requires_vault_credentials && !obs.has_vault_client_key {
            let detail = obs.vault_detail.as_deref().map_or_else(
                || String::from("vault reachable over Iroh but no client Ed25519 key found"),
                |extra| format!("vault reachable over Iroh but no client Ed25519 key found ({extra})"),
            );
            return DoctorCheck {
                name: String::from("vault_socket"),
                status: DoctorCheckStatus::Fail,
                detail,
            };
        }
        let detail = obs.vault_detail.clone().unwrap_or_else(|| String::from("aspen-vault Iroh endpoint is reachable"));
        return DoctorCheck {
            name: String::from("vault_socket"),
            status: DoctorCheckStatus::Pass,
            detail,
        };
    }
    if obs.requires_vault_credentials {
        let detail = obs.vault_detail.clone().unwrap_or_else(|| {
            String::from("aspen-vault Iroh endpoint not reachable (required by active generation credentials)")
        });
        return DoctorCheck {
            name: String::from("vault_socket"),
            status: DoctorCheckStatus::Warn,
            detail,
        };
    }
    let detail = obs.vault_detail.clone().unwrap_or_else(|| {
        String::from("aspen-vault Iroh endpoint not configured (no credentials declared in active generation)")
    });
    DoctorCheck {
        name: String::from("vault_socket"),
        status: DoctorCheckStatus::Pass,
        detail,
    }
}

fn count_state_dir_violations(obs: &DoctorObservation) -> u32 {
    let mut count: u32 = 0;
    if obs.has_state_dir && obs.state_dir_mode != Some(EXPECTED_STATE_DIR_MODE) {
        count = count.saturating_add(1);
    }
    if obs.has_blobs_dir && obs.blobs_dir_mode != Some(EXPECTED_STATE_DIR_MODE) {
        count = count.saturating_add(1);
    }
    if obs.has_ledger_file && obs.ledger_file_mode != Some(EXPECTED_LEDGER_MODE) {
        count = count.saturating_add(1);
    }
    count
}

fn saturating_len<T>(items: &[T]) -> u32 {
    match u32::try_from(items.len()) {
        Ok(val) => val,
        Err(_) => u32::MAX,
    }
}
