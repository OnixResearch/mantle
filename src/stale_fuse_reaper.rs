#![forbid(unsafe_code)]
//! Pure-Rust orphaned FUSE `snix-castore` mount discovery and safe reaper.
//!
//! Interrupted sandbox builds can leave orphaned `snix-castore` FUSE mounts at
//! `<state_dir>/build-work/{sandbox-local,sandbox-remote}/*/host_inputs_dir`.
//! This module provides:
//! - A pure, deterministic `/proc/self/mountinfo` parser (`parse_stale_sandbox_mounts`) scoped
//!   strictly to `<state_dir>/build-work/{sandbox-local,sandbox-remote}/.../host_inputs_dir`.
//! - Fail-closed symlink and path-traversal refusal before any unmount attempt.
//! - Best-effort live-owner detection (PID/lock files and bounded `/proc` scan) so active sandboxes
//!   are never disrupted.
//! - Explicit-argv `fusermount3 -uz` / `umount -l` invocation with structured JSON diagnostics and
//!   honest non-claims (zero `unsafe`, zero shell wrappers).

use std::collections::BTreeSet;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;

/// Schema tag for [`StaleMountRepairReport`].
pub const STALE_FUSE_REPAIR_SCHEMA: &str = "mantle-stale-fuse-repair-v1";

const BUILD_WORK_DIR_NAME: &str = "build-work";
const ALLOWED_SANDBOX_CATEGORIES: [&str; 2] = ["sandbox-local", "sandbox-remote"];
const HOST_INPUTS_DIR_NAME: &str = "host_inputs_dir";
const PROC_MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
const MAX_MOUNTINFO_LINES: u32 = 65_536;
const MAX_STALE_MOUNTS: usize = 4_096;
const MAX_PROC_PIDS_SCAN: u32 = 65_536;
const MAX_PROC_FDS_PER_PID: u32 = 256;
const MAX_SANDBOX_LOCK_ENTRIES: u32 = 128;
const MAX_LOCK_FILE_BYTES: u64 = 1_024;
const MAX_CMDLINE_BYTES: usize = 65_536;

/// One failed stale-mount unmount attempt recorded in [`StaleMountRepairReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FailedMountUnmount {
    pub mount_path: String,
    pub reason: String,
}

/// Structured machine-readable report emitted by stale FUSE mount repair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StaleMountRepairReport {
    pub schema: &'static str,
    pub state_dir: String,
    pub discovered_mounts: Vec<String>,
    pub active_mounts_skipped: Vec<String>,
    pub reaped_mounts: Vec<String>,
    pub failed_unmounts: Vec<FailedMountUnmount>,
    pub non_claims: Vec<String>,
}

/// Pure, deterministic parser for Linux `/proc/self/mountinfo` contents.
///
/// Returns sorted, unique mount paths for `snix-castore` FUSE mounts strictly
/// under `<state_dir>/build-work/{sandbox-local,sandbox-remote}/.../host_inputs_dir`.
///
/// Refuses relative or `..`-containing `state_dir` values, ignores all mounts
/// outside `<state_dir>/build-work/{sandbox-local,sandbox-remote}`, ignores
/// non-`snix-castore` mounts, and rejects any mount path containing `..`, `.`,
/// or NUL bytes.
pub fn parse_stale_sandbox_mounts(mountinfo: &str, state_dir: &Path) -> Vec<PathBuf> {
    let Some(base_components) = normalized_absolute_components(state_dir) else {
        return Vec::new();
    };
    assert!(!base_components.is_empty(), "normalized absolute state_dir must have root");

    let mut matched = BTreeSet::new();
    let mut line_count: u32 = 0;
    for raw_line in mountinfo.lines() {
        line_count = line_count.saturating_add(1);
        if line_count > MAX_MOUNTINFO_LINES {
            break;
        }
        let Some(parsed) = parse_mountinfo_line(raw_line) else {
            continue;
        };
        if !is_snix_castore_fuse(&parsed.fs_type, &parsed.mount_source) {
            continue;
        }
        let Some(mount_path) = match_sandbox_mount_path(&parsed.mount_point, &base_components) else {
            continue;
        };
        if matched.len() >= MAX_STALE_MOUNTS {
            break;
        }
        matched.insert(mount_path);
    }

    let result: Vec<PathBuf> = matched.into_iter().collect();
    assert!(result.len() <= MAX_STALE_MOUNTS, "stale mount list must stay bounded");
    result
}

/// Read `/proc/self/mountinfo` and return candidate `snix-castore` sandbox mounts
/// strictly under `<state_dir>/build-work/{sandbox-local,sandbox-remote}/.../host_inputs_dir`.
///
/// If `state_dir` resolves through a symlink on disk (for example a convenience
/// workspace symlink pointing at a data pool), both the given path (if absolute)
/// and its canonicalized path are matched against `/proc/self/mountinfo`.
pub fn discover_sandbox_mounts(state_dir: &Path) -> Result<Vec<PathBuf>, String> {
    assert!(!state_dir.as_os_str().is_empty(), "state_dir must not be empty");
    if path_has_parent_traversal(state_dir) {
        return Err(format!("refusing state_dir with '..' traversal: {}", state_dir.display()));
    }

    let mountinfo = match fs::read_to_string(PROC_MOUNTINFO_PATH) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {PROC_MOUNTINFO_PATH}: {error}")),
    };

    let roots = candidate_state_roots(state_dir);
    let mut discovered = BTreeSet::new();
    for root in &roots {
        for mount in parse_stale_sandbox_mounts(&mountinfo, root) {
            if discovered.len() >= MAX_STALE_MOUNTS {
                break;
            }
            discovered.insert(mount);
        }
    }
    let result: Vec<PathBuf> = discovered.into_iter().collect();
    assert!(result.len() <= MAX_STALE_MOUNTS, "discovered mounts must stay bounded");
    Ok(result)
}

/// Discover orphaned (non-active) `snix-castore` sandbox mounts under
/// `<state_dir>/build-work` without mutating host state.
pub fn discover_orphaned_sandbox_mounts(state_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let discovered = discover_sandbox_mounts(state_dir)?;
    let allowed_roots = candidate_state_roots(state_dir);
    let mut orphaned = Vec::with_capacity(discovered.len());
    for mount_path in discovered {
        let Some(sandbox_dir) = mount_path.parent() else {
            continue;
        };
        if !sandbox_dir_has_live_owner_under_roots(sandbox_dir, &allowed_roots) {
            orphaned.push(mount_path);
        }
    }
    assert!(orphaned.len() <= MAX_STALE_MOUNTS, "orphaned mounts must stay bounded");
    Ok(orphaned)
}

/// Safely reap orphaned `snix-castore` FUSE mounts strictly under
/// `<state_dir>/build-work/{sandbox-local,sandbox-remote}/.../host_inputs_dir`.
///
/// Refuses symlinks along `<build-work>/...`, skips sandboxes with detected live
/// owners, and unmounts orphaned mounts using explicit-argv `fusermount3 -uz`
/// with fallback to `umount -l` (never `sh -c`).
pub fn reap_stale_sandbox_mounts(state_dir: &Path) -> StaleMountRepairReport {
    assert!(!state_dir.as_os_str().is_empty(), "state_dir must not be empty");
    let mut report = StaleMountRepairReport {
        schema: STALE_FUSE_REPAIR_SCHEMA,
        state_dir: state_dir.display().to_string(),
        discovered_mounts: Vec::new(),
        active_mounts_skipped: Vec::new(),
        reaped_mounts: Vec::new(),
        failed_unmounts: Vec::new(),
        non_claims: repair_non_claims(),
    };

    let discovered = match discover_sandbox_mounts(state_dir) {
        Ok(mounts) => mounts,
        Err(reason) => {
            report.failed_unmounts.push(FailedMountUnmount {
                mount_path: state_dir.display().to_string(),
                reason,
            });
            return report;
        }
    };

    let allowed_roots = candidate_state_roots(state_dir);
    for mount_path in discovered {
        let mount_label = mount_path.display().to_string();
        report.discovered_mounts.push(mount_label.clone());

        if let Err(reason) = validate_mount_safe_to_unmount(&mount_path, &allowed_roots) {
            report.failed_unmounts.push(FailedMountUnmount {
                mount_path: mount_label,
                reason,
            });
            continue;
        }

        let Some(sandbox_dir) = mount_path.parent() else {
            report.failed_unmounts.push(FailedMountUnmount {
                mount_path: mount_label,
                reason: "mount path has no parent sandbox directory".to_string(),
            });
            continue;
        };
        if sandbox_dir_has_live_owner_under_roots(sandbox_dir, &allowed_roots) {
            report.active_mounts_skipped.push(mount_label);
            continue;
        }

        match unmount_fuse_path(&mount_path) {
            Ok(()) => report.reaped_mounts.push(mount_label),
            Err(reason) => report.failed_unmounts.push(FailedMountUnmount {
                mount_path: mount_label,
                reason,
            }),
        }
    }

    assert!(
        report.reaped_mounts.len() + report.active_mounts_skipped.len() + report.failed_unmounts.len()
            >= report.discovered_mounts.len(),
        "every discovered mount must be classified into reaped, skipped, or failed"
    );
    report
}

fn repair_non_claims() -> Vec<String> {
    vec![
        "active-sandbox-detection-is-best-effort-proc-scan".to_string(),
        "no-mounts-outside-state-build-work-inspected-or-unmounted".to_string(),
        "reaping-does-not-delete-store-or-pathinfo-state".to_string(),
    ]
}

fn candidate_state_roots(state_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(2);
    if state_dir.is_absolute() && !path_has_parent_traversal(state_dir) {
        roots.push(state_dir.to_path_buf());
    }
    if let Ok(canonical) = fs::canonicalize(state_dir)
        && !roots.contains(&canonical)
    {
        roots.push(canonical);
    }
    roots
}

struct ParsedMountInfoLine {
    mount_point: String,
    fs_type: String,
    mount_source: String,
}

fn parse_mountinfo_line(line: &str) -> Option<ParsedMountInfoLine> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (pre_sep, post_sep) = trimmed.split_once(" - ")?;
    let pre_fields: Vec<&str> = pre_sep.split(' ').filter(|part| !part.is_empty()).collect();
    if pre_fields.len() < 6 {
        return None;
    }
    let post_fields: Vec<&str> = post_sep.split(' ').filter(|part| !part.is_empty()).collect();
    if post_fields.len() < 2 {
        return None;
    }
    let mount_point = unescape_mountinfo_field(pre_fields[4])?;
    let fs_type = unescape_mountinfo_field(post_fields[0])?;
    let mount_source = unescape_mountinfo_field(post_fields[1])?;
    Some(ParsedMountInfoLine {
        mount_point,
        fs_type,
        mount_source,
    })
}

fn unescape_mountinfo_field(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx: usize = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'\\' {
            if idx.saturating_add(3) >= bytes.len() {
                return None;
            }
            let d0 = octal_digit(bytes[idx + 1])?;
            let d1 = octal_digit(bytes[idx + 2])?;
            let d2 = octal_digit(bytes[idx + 3])?;
            let value = u16::from(d0) * 64 + u16::from(d1) * 8 + u16::from(d2);
            if value == 0 || value > u16::from(u8::MAX) {
                return None;
            }
            out.push(value as u8);
            idx += 4;
        } else {
            if bytes[idx] == 0 {
                return None;
            }
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn octal_digit(byte: u8) -> Option<u8> {
    if (b'0'..=b'7').contains(&byte) {
        Some(byte - b'0')
    } else {
        None
    }
}

fn is_snix_castore_fuse(fs_type: &str, mount_source: &str) -> bool {
    if fs_type == "fuse.snix-castore" {
        return true;
    }
    let is_fuse_fs = fs_type == "fuse" || fs_type.starts_with("fuse.");
    if !is_fuse_fs {
        return false;
    }
    mount_source == "snix-castore" || mount_source.starts_with("snix-castore")
}

fn normalized_absolute_components(path: &Path) -> Option<Vec<String>> {
    if !path.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => parts.push("/".to_string()),
            Component::CurDir => {}
            Component::Normal(segment) => {
                let text = segment.to_str()?;
                if text.is_empty() || text.contains('\0') {
                    return None;
                }
                parts.push(text.to_string());
            }
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() || parts[0] != "/" {
        return None;
    }
    Some(parts)
}

fn match_sandbox_mount_path(mount_point: &str, base_components: &[String]) -> Option<PathBuf> {
    if !mount_point.starts_with('/') || mount_point.contains('\0') {
        return None;
    }
    let raw_segments: Vec<&str> = mount_point.split('/').filter(|segment| !segment.is_empty()).collect();
    if raw_segments.iter().any(|segment| *segment == "." || *segment == "..") {
        return None;
    }

    let path = Path::new(mount_point);
    let mount_components = normalized_absolute_components(path)?;
    let base_len = base_components.len();
    if mount_components.len() < base_len.saturating_add(4) {
        return None;
    }
    if mount_components[..base_len] != *base_components {
        return None;
    }
    let suffix = &mount_components[base_len..];
    if suffix[0] != BUILD_WORK_DIR_NAME {
        return None;
    }
    if !ALLOWED_SANDBOX_CATEGORIES.contains(&suffix[1].as_str()) {
        return None;
    }
    if suffix.last().map(String::as_str) != Some(HOST_INPUTS_DIR_NAME) {
        return None;
    }
    Some(PathBuf::from(mount_point))
}

fn path_has_parent_traversal(path: &Path) -> bool {
    path.components().any(|component| matches!(component, Component::ParentDir))
}

fn validate_mount_safe_to_unmount(mount_path: &Path, allowed_roots: &[PathBuf]) -> Result<(), String> {
    if path_has_parent_traversal(mount_path) || !mount_path.is_absolute() {
        return Err(format!("refusing unsafe mount path: {}", mount_path.display()));
    }
    let Some(mount_str) = mount_path.to_str() else {
        return Err(format!("refusing non-UTF-8 mount path: {}", mount_path.display()));
    };
    let matched_root = allowed_roots.iter().find(|root| {
        normalized_absolute_components(root)
            .and_then(|base| match_sandbox_mount_path(mount_str, &base))
            .is_some()
    });
    let Some(state_root) = matched_root else {
        return Err(format!("mount path is outside <state_dir>/build-work: {}", mount_path.display()));
    };

    let build_work = state_root.join(BUILD_WORK_DIR_NAME);
    let relative = mount_path
        .strip_prefix(&build_work)
        .map_err(|_| format!("mount path does not sit under {}", build_work.display()))?;

    check_no_symlink_at(&build_work)?;
    let mut current = build_work;
    for component in relative.components() {
        let Component::Normal(segment) = component else {
            return Err(format!("refusing non-normal path component inside {}", mount_path.display()));
        };
        current.push(segment);
        check_no_symlink_at(&current)?;
    }
    Ok(())
}

fn check_no_symlink_at(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink in sandbox mount hierarchy: {}", path.display()));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // An orphaned FUSE mountpoint itself can return ENOTCONN on lstat when
        // the daemon died; allow reaping that broken mountpoint while still
        // rejecting symlinks on all readable ancestors.
        Err(error) if error.raw_os_error() == Some(libc_enotconn_code()) => Ok(()),
        Err(error) => Err(format!("inspecting {}: {error}", path.display())),
    }
}

const fn libc_enotconn_code() -> i32 {
    107
}

/// Build all logical and canonical path aliases for `sandbox_dir` across `allowed_roots`
/// so live processes launched via a symlinked `--state-dir` match `/proc/<pid>` entries
/// even when `/proc/self/mountinfo` reports the canonicalized mount path.
pub(crate) fn sandbox_dir_aliases(sandbox_dir: &Path, allowed_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut aliases = Vec::with_capacity(allowed_roots.len().saturating_add(2));
    aliases.push(sandbox_dir.to_path_buf());

    let mut matched_rel: Option<PathBuf> = None;
    for root in allowed_roots {
        if let Ok(rel) = sandbox_dir.strip_prefix(root) {
            matched_rel = Some(rel.to_path_buf());
            break;
        }
    }
    if let Some(rel) = matched_rel {
        for root in allowed_roots {
            let alias = root.join(&rel);
            if !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
    }
    if let Ok(canonical) = fs::canonicalize(sandbox_dir)
        && !aliases.contains(&canonical)
    {
        aliases.push(canonical);
    }
    assert!(!aliases.is_empty(), "sandbox_dir_aliases must include at least sandbox_dir");
    aliases
}

/// Detect whether `sandbox_dir` currently has a live owner process across all logical and
/// canonical `allowed_roots` aliases.
///
/// Pure-Rust, `#![forbid(unsafe_code)]` best-effort check:
/// 1. Checks `*.pid` / `*.lock` files inside `sandbox_dir` for a live numeric PID.
/// 2. Scans `/proc/<pid>` (bounded) for any other live process whose `cwd`, `cmdline`, or open file
///    descriptors reference any alias of `sandbox_dir`.
pub(crate) fn sandbox_dir_has_live_owner_under_roots(sandbox_dir: &Path, allowed_roots: &[PathBuf]) -> bool {
    if !sandbox_dir.is_absolute() {
        return true;
    }
    if sandbox_dir_has_live_pid_lock(sandbox_dir) {
        return true;
    }
    let aliases = sandbox_dir_aliases(sandbox_dir, allowed_roots);
    proc_table_references_any_path(&aliases)
}

fn sandbox_dir_has_live_pid_lock(sandbox_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(sandbox_dir) else {
        return false;
    };
    let mut inspected: u32 = 0;
    for entry in entries.flatten() {
        inspected = inspected.saturating_add(1);
        if inspected > MAX_SANDBOX_LOCK_ENTRIES {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.ends_with(".pid") || name.ends_with(".lock") || name == "lock" || name == ".lock") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_LOCK_FILE_BYTES {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(pid) = parse_pid_from_lock_contents(&contents)
            && pid_is_alive(pid)
        {
            return true;
        }
    }
    false
}

fn parse_pid_from_lock_contents(contents: &str) -> Option<u32> {
    let token = contents.split_whitespace().next()?;
    let pid: u32 = token.parse().ok()?;
    if pid == 0 {
        return None;
    }
    Some(pid)
}

fn pid_is_alive(pid: u32) -> bool {
    PathBuf::from(format!("/proc/{pid}")).is_dir()
}

fn proc_table_references_any_path(aliases: &[PathBuf]) -> bool {
    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return false;
    };
    let alias_strs: Vec<String> = aliases.iter().map(|path| path.to_string_lossy().into_owned()).collect();
    let self_pid = std::process::id();
    let mut scanned_pids: u32 = 0;

    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        scanned_pids = scanned_pids.saturating_add(1);
        if scanned_pids > MAX_PROC_PIDS_SCAN {
            break;
        }
        let proc_dir = entry.path();
        if pid_references_any_sandbox_alias(&proc_dir, aliases, &alias_strs) {
            return true;
        }
    }
    false
}

fn pid_references_any_sandbox_alias(proc_dir: &Path, aliases: &[PathBuf], alias_strs: &[String]) -> bool {
    if let Ok(cwd) = fs::read_link(proc_dir.join("cwd"))
        && aliases.iter().any(|alias| cwd.starts_with(alias))
    {
        return true;
    }
    if let Ok(cmdline) = fs::read(proc_dir.join("cmdline"))
        && cmdline.len() <= MAX_CMDLINE_BYTES
        && cmdline_matches_any_alias(&cmdline, alias_strs)
    {
        return true;
    }
    let Ok(fd_entries) = fs::read_dir(proc_dir.join("fd")) else {
        return false;
    };
    let mut scanned_fds: u32 = 0;
    for fd_entry in fd_entries.flatten() {
        scanned_fds = scanned_fds.saturating_add(1);
        if scanned_fds > MAX_PROC_FDS_PER_PID {
            break;
        }
        if let Ok(fd_target) = fs::read_link(fd_entry.path())
            && aliases.iter().any(|alias| fd_target.starts_with(alias))
        {
            return true;
        }
    }
    false
}

fn cmdline_matches_any_alias(cmdline: &[u8], alias_strs: &[String]) -> bool {
    alias_strs.iter().any(|alias| cmdline_contains_path(cmdline, alias.as_bytes()))
}

fn cmdline_contains_path(cmdline: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || cmdline.len() < needle.len() {
        return false;
    }
    cmdline.windows(needle.len()).any(|window| window == needle)
}

fn unmount_fuse_path(mount_path: &Path) -> Result<(), String> {
    assert!(mount_path.is_absolute(), "unmount target must be absolute");
    assert!(!path_has_parent_traversal(mount_path), "unmount target must not contain '..'");

    let fusermount3 = resolve_unmount_helper("/run/wrappers/bin/fusermount3", "fusermount3");
    let first_attempt = run_unmount_command(&fusermount3, &["-uz"], mount_path);
    if first_attempt.is_ok() {
        return Ok(());
    }

    let umount = resolve_unmount_helper("/run/wrappers/bin/umount", "umount");
    let second_attempt = run_unmount_command(&umount, &["-l"], mount_path);
    if second_attempt.is_ok() {
        return Ok(());
    }

    let first_err = first_attempt.err().unwrap_or_default();
    let second_err = second_attempt.err().unwrap_or_default();
    Err(format!("fusermount3 -uz failed ({first_err}); umount -l failed ({second_err})"))
}

fn resolve_unmount_helper(wrapper_path: &str, fallback_name: &str) -> PathBuf {
    let wrapper = Path::new(wrapper_path);
    if wrapper.is_file() {
        wrapper.to_path_buf()
    } else {
        PathBuf::from(fallback_name)
    }
}

fn run_unmount_command(program: &Path, flags: &[&str], mount_path: &Path) -> Result<(), String> {
    let mut cmd = Command::new(program);
    for flag in flags {
        cmd.arg(flag);
    }
    cmd.arg(mount_path);
    let output = cmd.output().map_err(|error| format!("spawning {}: {error}", program.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = if stderr.is_empty() {
        format!("exit status {}", output.status)
    } else {
        stderr
    };
    Err(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_sandbox_local_and_sandbox_remote_mounts() {
        let state_dir = Path::new("/var/lib/mantle/state");
        let mountinfo = "\
101 29 0:45 / /var/lib/mantle/state/build-work/sandbox-local/.tmpAAA/host_inputs_dir ro,nosuid,nodev shared:1 - fuse snix-castore rw,user_id=1000,group_id=100
102 29 0:46 / /var/lib/mantle/state/build-work/sandbox-remote/attempt-42/host_inputs_dir ro,nosuid,nodev - fuse.snix-castore rw,user_id=1000
103 29 0:47 / /var/lib/mantle/state/build-work/sandbox-local/nested/job-7/host_inputs_dir ro - fuse snix-castore-v1 rw
";
        let mounts = parse_stale_sandbox_mounts(mountinfo, state_dir);
        assert_eq!(mounts, vec![
            PathBuf::from("/var/lib/mantle/state/build-work/sandbox-local/.tmpAAA/host_inputs_dir"),
            PathBuf::from("/var/lib/mantle/state/build-work/sandbox-local/nested/job-7/host_inputs_dir"),
            PathBuf::from("/var/lib/mantle/state/build-work/sandbox-remote/attempt-42/host_inputs_dir"),
        ]);
    }

    #[test]
    fn unescapes_octal_spaces_and_backslashes_in_mount_paths() {
        let state_dir = Path::new("/tmp/mantle state");
        let mountinfo = "\
201 29 0:51 / /tmp/mantle\\040state/build-work/sandbox-local/job\\040one/host_inputs_dir ro - fuse snix-castore rw
202 29 0:52 / /tmp/mantle\\040state/build-work/sandbox-remote/tab\\011job/host_inputs_dir ro - fuse.snix-castore rw
";
        let mounts = parse_stale_sandbox_mounts(mountinfo, state_dir);
        assert_eq!(mounts, vec![
            PathBuf::from("/tmp/mantle state/build-work/sandbox-local/job one/host_inputs_dir"),
            PathBuf::from("/tmp/mantle state/build-work/sandbox-remote/tab\tjob/host_inputs_dir"),
        ]);
    }

    #[test]
    fn ignores_non_build_work_and_non_snix_castore_mounts() {
        let state_dir = Path::new("/var/lib/mantle/state");
        let mountinfo = "\
301 29 0:60 / /var/lib/mantle/state/other/sandbox-local/job1/host_inputs_dir ro - fuse snix-castore rw
302 29 0:61 / /var/lib/mantle/state/build-work/sandbox-watch/job1/host_inputs_dir ro - fuse snix-castore rw
303 29 0:62 / /var/lib/mantle/state/build-work/sandbox-local/host_inputs_dir ro - fuse snix-castore rw
304 29 0:63 / /var/lib/mantle/state/build-work/sandbox-local/job1/other_dir ro - fuse snix-castore rw
305 29 0:64 / /var/lib/mantle/state/build-work/sandbox-local/job1/host_inputs_dir ro - tmpfs tmpfs rw
306 29 0:65 / /var/lib/mantle/state/build-work/sandbox-local/job1/host_inputs_dir ro - fuse.sshfs user@host:/path rw
307 29 0:66 / /mnt/external/build-work/sandbox-local/job1/host_inputs_dir ro - fuse snix-castore rw
308 29 0:67 / /var/lib/mantle/state2/build-work/sandbox-local/job1/host_inputs_dir ro - fuse snix-castore rw
";
        let mounts = parse_stale_sandbox_mounts(mountinfo, state_dir);
        assert!(mounts.is_empty(), "expected zero matches, got {mounts:?}");
    }

    #[test]
    fn rejects_parent_traversal_and_relative_state_dir() {
        let mountinfo = "\
401 29 0:70 / /var/lib/mantle/state/build-work/sandbox-local/../escape/host_inputs_dir ro - fuse snix-castore rw
402 29 0:71 / /var/lib/mantle/state/build-work/sandbox-local/job1/./host_inputs_dir ro - fuse snix-castore rw
403 29 0:72 / /var/lib/mantle/state/build-work/sandbox-local/job\\000null/host_inputs_dir ro - fuse snix-castore rw
404 29 0:73 / /var/lib/mantle/state/build-work/sandbox-local/valid/host_inputs_dir ro - fuse snix-castore rw
";
        let valid_state = Path::new("/var/lib/mantle/state");
        let mounts = parse_stale_sandbox_mounts(mountinfo, valid_state);
        assert_eq!(mounts, vec![PathBuf::from(
            "/var/lib/mantle/state/build-work/sandbox-local/valid/host_inputs_dir"
        )]);

        let traversal_state = Path::new("/var/lib/mantle/../mantle/state");
        assert!(parse_stale_sandbox_mounts(mountinfo, traversal_state).is_empty());

        let relative_state = Path::new("var/lib/mantle/state");
        assert!(parse_stale_sandbox_mounts(mountinfo, relative_state).is_empty());
    }

    #[test]
    fn validate_mount_refuses_symlinks_and_out_of_scope_paths() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let state_dir = temp.path().join("state");
        let build_work = state_dir.join("build-work");
        let sandbox_local = build_work.join("sandbox-local");
        let real_outside = temp.path().join("outside");
        fs::create_dir_all(&sandbox_local).expect("create sandbox-local");
        fs::create_dir_all(&real_outside).expect("create outside");

        let linked_job = sandbox_local.join("job-symlink");
        std::os::unix::fs::symlink(&real_outside, &linked_job).expect("create symlink");
        let mount_under_symlink = linked_job.join("host_inputs_dir");

        let roots = vec![state_dir.clone()];
        let err = validate_mount_safe_to_unmount(&mount_under_symlink, &roots)
            .expect_err("symlink inside build-work must be refused");
        assert!(err.contains("symlink"), "unexpected error: {err}");

        let outside_mount = temp.path().join("other/host_inputs_dir");
        let outside_err = validate_mount_safe_to_unmount(&outside_mount, &roots)
            .expect_err("mount outside state_dir/build-work must be refused");
        assert!(outside_err.contains("outside"), "unexpected error: {outside_err}");
    }

    #[test]
    fn pid_lock_detects_live_and_dead_sandbox_owners() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let live_dir = temp.path().join("live");
        let dead_dir = temp.path().join("dead");
        fs::create_dir_all(&live_dir).expect("create live dir");
        fs::create_dir_all(&dead_dir).expect("create dead dir");

        fs::write(live_dir.join("sandbox.pid"), format!("{}\n", std::process::id())).expect("write live pid");
        assert!(sandbox_dir_has_live_pid_lock(&live_dir));

        fs::write(dead_dir.join("sandbox.pid"), "4194300\n").expect("write unlikely dead pid");
        assert!(!sandbox_dir_has_live_pid_lock(&dead_dir));
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_dir_aliases_include_symlinked_state_dir_and_match_bwrap_cmdline() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let real_state = temp.path().join("real-state");
        let symlink_state = temp.path().join("link-state");
        let real_sandbox = real_state.join("build-work/sandbox-local/job-99");
        fs::create_dir_all(&real_sandbox).expect("create real sandbox");
        std::os::unix::fs::symlink(&real_state, &symlink_state).expect("symlink state dir");

        let allowed_roots = candidate_state_roots(&symlink_state);
        assert!(allowed_roots.contains(&symlink_state));
        let canonical_state = fs::canonicalize(&real_state).expect("canonical state");
        assert!(allowed_roots.contains(&canonical_state));

        // Mountinfo reports the canonical path, while bwrap cmdline carries the logical symlink path.
        let canonical_sandbox = canonical_state.join("build-work/sandbox-local/job-99");
        let aliases = sandbox_dir_aliases(&canonical_sandbox, &allowed_roots);
        let logical_sandbox = symlink_state.join("build-work/sandbox-local/job-99");
        assert!(aliases.contains(&canonical_sandbox));
        assert!(aliases.contains(&logical_sandbox));

        let alias_strs: Vec<String> = aliases.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let fake_bwrap_cmdline =
            format!("bwrap\0--ro-bind\0{}/host_inputs_dir\0/nix/store\0", logical_sandbox.display());
        assert!(cmdline_matches_any_alias(fake_bwrap_cmdline.as_bytes(), &alias_strs));
        assert!(!cmdline_matches_any_alias(b"bwrap\0--ro-bind\0/other/dir\0/nix/store\0", &alias_strs));
    }
}
