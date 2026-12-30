//! Declarative systemd user unit `.wants` enablement and early-cutoff `systemctl --user`
//! lifecycle management (`daemon-reload`, stop removed units, restart only changed units).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use mantle_home_core::BackupEntry;
use mantle_home_core::unit_wants_relative_path;

use crate::errors::RunError;
use crate::home_cmd::apply::JournalEntry;
use crate::home_cmd::apply::capture_live_backup;
use crate::home_cmd::apply::remove_file_if_exists;
use crate::home_cmd::manifest_io::verify_home_target_no_symlink_escape;
use crate::home_cmd::storage::atomic_write_symlink;

const SYSTEMCTL_BIN: &str = "systemctl";
const SYSTEMCTL_BIN_OVERRIDE_ENV: &str = "MANTLE_HOME_SYSTEMCTL_BIN";

/// Structured outcome of early-cutoff `systemctl --user` synchronization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SystemdSyncOutcome {
    pub(super) units_reloaded: Vec<String>,
    pub(super) units_skipped: Vec<String>,
    pub(super) bus_synced: bool,
}

/// Materialize `.wants` symlinks (`<home>/.config/systemd/user/<target>.wants/<unit>` ->
/// `../<unit>`) and remove stale `.wants` symlinks from the previous generation, journaling every
/// mutation.
///
/// Returns `Ok(true)` if any `.wants` symlink was created, updated, or removed.
pub(super) fn reconcile_wants_symlinks(
    home_dir: &Path,
    state_dir: &Path,
    prev_enabled: Option<&BTreeMap<String, Vec<String>>>,
    next_enabled: &BTreeMap<String, Vec<String>>,
    journal: &mut Vec<JournalEntry>,
    mut backup_blobs: Option<&mut BTreeMap<String, BackupEntry>>,
) -> Result<bool, RunError> {
    let mut desired = BTreeMap::<String, String>::new();
    for (unit_name, targets) in next_enabled {
        let link_target = format!("../{unit_name}");
        for target in targets {
            desired.insert(unit_wants_relative_path(target, unit_name), link_target.clone());
        }
    }

    let mut previous = BTreeSet::<String>::new();
    if let Some(prev) = prev_enabled {
        for (unit_name, targets) in prev {
            for target in targets {
                previous.insert(unit_wants_relative_path(target, unit_name));
            }
        }
    }

    let mut changed = false;

    for (rel_path_str, link_target) in &desired {
        let rel_path = Path::new(rel_path_str);
        verify_home_target_no_symlink_escape(home_dir, rel_path, "systemd wants symlink")?;
        let full_path = home_dir.join(rel_path);
        if is_matching_symlink(&full_path, link_target) {
            continue;
        }
        let backup = capture_live_backup(&full_path, state_dir)?;
        if let Some(blobs) = backup_blobs.as_deref_mut()
            && !previous.contains(rel_path_str)
        {
            blobs.insert(rel_path_str.clone(), backup.clone());
        }
        journal.push(JournalEntry {
            rel_path: rel_path_str.clone(),
            previous: backup,
        });
        atomic_write_symlink(&full_path, link_target)?;
        changed = true;
    }

    for old_rel_str in &previous {
        if desired.contains_key(old_rel_str) {
            continue;
        }
        let rel_path = Path::new(old_rel_str);
        verify_home_target_no_symlink_escape(home_dir, rel_path, "stale systemd wants symlink")?;
        let full_path = home_dir.join(rel_path);
        if fs::symlink_metadata(&full_path).is_err() {
            continue;
        }
        let backup = capture_live_backup(&full_path, state_dir)?;
        journal.push(JournalEntry {
            rel_path: old_rel_str.clone(),
            previous: backup,
        });
        remove_file_if_exists(&full_path)?;
        changed = true;
    }

    Ok(changed)
}

/// Return true when a live user systemd D-Bus session (`$XDG_RUNTIME_DIR/bus`) is reachable for
/// `home_dir` (or an explicit test override `MANTLE_HOME_SYSTEMCTL_BIN` is configured with a live
/// bus).
pub(super) fn can_sync_live_user_systemd(home_dir: &Path) -> bool {
    let explicit_bin = std::env::var_os(SYSTEMCTL_BIN_OVERRIDE_ENV).filter(|val| !val.is_empty());
    has_live_user_dbus() && (explicit_bin.is_some() || is_live_user_home(home_dir))
}

/// Return true when every declared `.wants` symlink in `enabled` exists with target `../<unit>`.
pub(super) fn wants_symlinks_in_sync(home_dir: &Path, enabled: &BTreeMap<String, Vec<String>>) -> bool {
    for (unit_name, targets) in enabled {
        let expected_target = format!("../{unit_name}");
        for target in targets {
            let full_path = home_dir.join(unit_wants_relative_path(target, unit_name));
            if !is_matching_symlink(&full_path, &expected_target) {
                return false;
            }
        }
    }
    true
}

/// Synchronize live `systemd --user` with early-cutoff semantics:
/// - Skips cleanly when `skip_hooks` is true or when no live user D-Bus session
///   (`$XDG_RUNTIME_DIR/bus`) is active for `home_dir`.
/// - Runs `systemctl --user daemon-reload`, stops removed concrete units, and reloads ONLY changed
///   concrete units (never `stop`/`restart` on `.target` or uninstantiated `*@.<ext>` templates;
///   uses `try-restart` for `.socket` units so inactive graphical sockets are not started during
///   headless applies).
pub(super) fn sync_user_systemd_units(
    home_dir: &Path,
    changed_units: &[String],
    removed_units: &[String],
    unit_files_mutated: bool,
    skip_hooks: bool,
) -> SystemdSyncOutcome {
    if skip_hooks {
        return SystemdSyncOutcome {
            units_reloaded: Vec::new(),
            units_skipped: changed_units.to_vec(),
            bus_synced: false,
        };
    }
    if changed_units.is_empty() && removed_units.is_empty() && !unit_files_mutated {
        return SystemdSyncOutcome {
            units_reloaded: Vec::new(),
            units_skipped: Vec::new(),
            bus_synced: true,
        };
    }

    let explicit_bin = std::env::var_os(SYSTEMCTL_BIN_OVERRIDE_ENV).filter(|val| !val.is_empty());
    let systemctl = explicit_bin.as_deref().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(SYSTEMCTL_BIN));

    let has_bus = has_live_user_dbus();
    if !has_bus {
        if unit_files_mutated && has_systemd_user_env() {
            let _ = run_systemctl_cmd(&systemctl, home_dir, &["--user", "daemon-reload"]);
        }
        return SystemdSyncOutcome {
            units_reloaded: Vec::new(),
            units_skipped: changed_units.to_vec(),
            bus_synced: false,
        };
    }

    if explicit_bin.is_none() && !is_live_user_home(home_dir) {
        return SystemdSyncOutcome {
            units_reloaded: Vec::new(),
            units_skipped: changed_units.to_vec(),
            bus_synced: false,
        };
    }

    if !run_systemctl_cmd(&systemctl, home_dir, &["--user", "daemon-reload"]) {
        return SystemdSyncOutcome {
            units_reloaded: Vec::new(),
            units_skipped: changed_units.to_vec(),
            bus_synced: false,
        };
    }

    reload_concrete_units(&systemctl, home_dir, changed_units, removed_units)
}

fn reload_concrete_units(
    systemctl: &Path,
    home_dir: &Path,
    changed_units: &[String],
    removed_units: &[String],
) -> SystemdSyncOutcome {
    for unit in removed_units {
        if !is_template_or_target_unit(unit) {
            let _ = run_systemctl_cmd(systemctl, home_dir, &["--user", "stop", unit.as_str()]);
        }
    }
    let mut units_reloaded = Vec::with_capacity(changed_units.len());
    let mut units_skipped = Vec::new();
    for unit in changed_units {
        if is_template_or_target_unit(unit) {
            units_skipped.push(unit.clone());
            continue;
        }
        let verb = restart_verb_for_unit(unit);
        if run_systemctl_cmd(systemctl, home_dir, &["--user", verb, unit.as_str()]) {
            units_reloaded.push(unit.clone());
        } else {
            units_skipped.push(unit.clone());
        }
    }
    SystemdSyncOutcome {
        units_reloaded,
        units_skipped,
        bus_synced: true,
    }
}

fn is_template_or_target_unit(unit: &str) -> bool {
    if unit.ends_with(".target") {
        return true;
    }
    unit.rsplit_once('.').is_some_and(|(stem, _)| stem.ends_with('@'))
}

fn restart_verb_for_unit(unit: &str) -> &'static str {
    if unit.ends_with(".socket") {
        "try-restart"
    } else {
        "restart"
    }
}

fn is_matching_symlink(path: &Path, expected_target: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    fs::read_link(path).is_ok_and(|target| target == Path::new(expected_target))
}

fn has_live_user_dbus() -> bool {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|val| !val.is_empty()) else {
        return false;
    };
    let bus_path = PathBuf::from(runtime_dir).join("bus");
    fs::symlink_metadata(&bus_path).is_ok()
}

fn has_systemd_user_env() -> bool {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|val| !val.is_empty())
        || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|val| !val.is_empty())
}

fn is_live_user_home(home_dir: &Path) -> bool {
    let Some(env_home) = std::env::var_os("HOME").filter(|val| !val.is_empty()) else {
        return false;
    };
    let env_home_path = PathBuf::from(env_home);
    let canon_target = fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
    let canon_env = fs::canonicalize(&env_home_path).unwrap_or(env_home_path);
    canon_target == canon_env
}

fn run_systemctl_cmd(systemctl: &Path, home_dir: &Path, args: &[&str]) -> bool {
    match Command::new(systemctl).args(args).env("HOME", home_dir).output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::debug!(
                "best-effort `systemctl {}` exited {:?}: {}",
                args.join(" "),
                out.status.code(),
                stderr.trim()
            );
            false
        }
        Err(err) => {
            tracing::debug!("best-effort `systemctl {}` unavailable: {err}", args.join(" "));
            false
        }
    }
}
