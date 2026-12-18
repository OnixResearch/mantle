//! Explicit sandbox-as-input hashing and quiet-on-success build action diagnostics.
//!
//! - **Sandbox-as-input**: Captures the exact sandbox configuration (mode, host mounts,
//!   seccomp profile, UID/GID mappings, network policy, exposed env keys, store prefix)
//!   into a canonical, domain-separated, length-prefixed BLAKE3 digest so any sandbox
//!   change invalidates derivation/receipt caches and cannot silently poison quorum.
//! - **Quiet-on-success build logs**: Persists full build action output to disk when a
//!   log directory is configured, suppresses noisy output on success, and renders bounded,
//!   actionable tail diagnostics on failure.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Domain separation tag for canonical sandbox profile hashing.
pub const SANDBOX_PROFILE_DOMAIN: &str = "mantle.sandbox-profile.v1";

/// Explicit sandbox configuration inputs that participate in build/receipt identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxProfileInput {
    pub sandbox_mode: String,
    pub mounted_host_paths: Vec<String>,
    pub seccomp_profile: Option<String>,
    pub uid_map: Option<String>,
    pub gid_map: Option<String>,
    pub network_mode: String,
    pub exposed_env_keys: Vec<String>,
    pub store_prefix: String,
}

/// Computes a canonical, sorted, deduplicated, length-prefixed BLAKE3 digest
/// (`blake3:<64-hex>`) over all sandbox profile inputs.
///
/// Any change to sandbox mode, mounted host paths, seccomp profile, UID/GID map,
/// network policy, exposed environment keys, or store prefix alters the resulting digest.
pub fn compute_sandbox_profile_hash(input: &SandboxProfileInput) -> String {
    let mut hasher = blake3::Hasher::new();

    feed_str(&mut hasher, SANDBOX_PROFILE_DOMAIN);

    feed_str(&mut hasher, "sandbox_mode");
    feed_str(&mut hasher, &input.sandbox_mode);

    feed_str(&mut hasher, "mounted_host_paths");
    feed_sorted_dedup_list(&mut hasher, &input.mounted_host_paths);

    feed_str(&mut hasher, "seccomp_profile");
    feed_opt_str(&mut hasher, input.seccomp_profile.as_deref());

    feed_str(&mut hasher, "uid_map");
    feed_opt_str(&mut hasher, input.uid_map.as_deref());

    feed_str(&mut hasher, "gid_map");
    feed_opt_str(&mut hasher, input.gid_map.as_deref());

    feed_str(&mut hasher, "network_mode");
    feed_str(&mut hasher, &input.network_mode);

    feed_str(&mut hasher, "exposed_env_keys");
    feed_sorted_dedup_list(&mut hasher, &input.exposed_env_keys);

    feed_str(&mut hasher, "store_prefix");
    feed_str(&mut hasher, &input.store_prefix);

    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Detects the current process/host sandbox profile inputs for hashing and attestation.
///
/// Reads `/proc/self/uid_map`, `/proc/self/gid_map`, and `/proc/self/status` seccomp
/// metadata when present on Linux, and records sorted, deduplicated mount paths and
/// exposed environment variable keys (never secret values).
pub fn detect_current_sandbox_profile(
    store_prefix: &str,
    sandbox_mode: &str,
    network_mode: &str,
    mounted_host_paths: &[PathBuf],
) -> SandboxProfileInput {
    let mounts: BTreeSet<String> = mounted_host_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    let env_keys: BTreeSet<String> = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();

    SandboxProfileInput {
        sandbox_mode: sandbox_mode.to_string(),
        mounted_host_paths: mounts.into_iter().collect(),
        seccomp_profile: read_proc_seccomp_profile(Path::new("/proc/self/status")),
        uid_map: read_proc_id_map(Path::new("/proc/self/uid_map")),
        gid_map: read_proc_id_map(Path::new("/proc/self/gid_map")),
        network_mode: network_mode.to_string(),
        exposed_env_keys: env_keys.into_iter().collect(),
        store_prefix: store_prefix.to_string(),
    }
}

fn feed_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn feed_str(hasher: &mut blake3::Hasher, s: &str) {
    feed_bytes(hasher, s.as_bytes());
}

fn feed_opt_str(hasher: &mut blake3::Hasher, opt: Option<&str>) {
    match opt {
        None => {
            hasher.update(&[0u8]);
        }
        Some(value) => {
            hasher.update(&[1u8]);
            feed_str(hasher, value);
        }
    }
}

fn feed_sorted_dedup_list(hasher: &mut blake3::Hasher, items: &[String]) {
    let unique: BTreeSet<&str> = items.iter().map(String::as_str).collect();
    let count = u64::try_from(unique.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());
    for item in unique {
        feed_str(hasher, item);
    }
}

fn read_proc_id_map(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let normalized = raw
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if normalized.is_empty() { None } else { Some(normalized) }
}

fn read_proc_seccomp_profile(status_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(status_path).ok()?;
    let mut mode: Option<&str> = None;
    let mut filters: Option<&str> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("Seccomp:") {
            mode = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("Seccomp_filters:") {
            filters = Some(rest.trim());
        }
    }
    match (mode, filters) {
        (Some(m), Some(f)) => Some(format!("mode={m};filters={f}")),
        (Some(m), None) => Some(format!("mode={m}")),
        _ => None,
    }
}

/// Policy controlling quiet-on-success build action log handling and failure tail bounds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuietBuildLogPolicy {
    pub quiet_on_success: bool,
    pub max_tail_lines_on_failure: usize,
    pub log_dir: Option<PathBuf>,
}

impl Default for QuietBuildLogPolicy {
    fn default() -> Self {
        Self {
            quiet_on_success: true,
            max_tail_lines_on_failure: 80,
            log_dir: None,
        }
    }
}

/// Raw outcome of executing a build action.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildActionOutcome {
    pub action_name: String,
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration_ms: u64,
}

/// Processed build action diagnostic record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessedBuildLog {
    pub action_name: String,
    pub succeeded: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub suppressed: bool,
    pub log_path: Option<PathBuf>,
    pub total_output_lines: usize,
    pub truncated_lines: usize,
    pub rendered_diagnostic: String,
}

/// Persists full build action logs to `log_dir/<sanitized>.log` when configured,
/// suppresses noisy stdout/stderr on success when `quiet_on_success` is enabled,
/// and renders clean bounded failure diagnostics with the log path on failure.
pub fn process_build_action_logs(
    outcome: &BuildActionOutcome,
    policy: &QuietBuildLogPolicy,
) -> Result<ProcessedBuildLog, RunError> {
    let full_log = format_combined_log(&outcome.stdout, &outcome.stderr);

    let log_path = if let Some(log_dir) = &policy.log_dir {
        fs::create_dir_all(log_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to create build log directory {}: {err}",
                log_dir.display()
            ))
        })?;
        let filename = format!("{}.log", sanitize_action_name(&outcome.action_name));
        let dest = log_dir.join(filename);
        fs::write(&dest, full_log.as_bytes()).map_err(|err| {
            RunError::Internal(format!(
                "failed to write build log {}: {err}",
                dest.display()
            ))
        })?;
        Some(dest)
    } else {
        None
    };

    let all_lines: Vec<&str> = full_log.lines().collect();
    let total_output_lines = all_lines.len();
    let succeeded = outcome.exit_code == 0;

    if succeeded {
        if policy.quiet_on_success {
            return Ok(ProcessedBuildLog {
                action_name: outcome.action_name.clone(),
                succeeded: true,
                exit_code: 0,
                duration_ms: outcome.duration_ms,
                suppressed: true,
                log_path,
                total_output_lines,
                truncated_lines: 0,
                rendered_diagnostic: String::new(),
            });
        }
        return Ok(ProcessedBuildLog {
            action_name: outcome.action_name.clone(),
            succeeded: true,
            exit_code: 0,
            duration_ms: outcome.duration_ms,
            suppressed: false,
            log_path,
            total_output_lines,
            truncated_lines: 0,
            rendered_diagnostic: full_log,
        });
    }

    let max_lines = policy.max_tail_lines_on_failure;
    let truncated_lines = total_output_lines.saturating_sub(max_lines);
    let tail_slice = if max_lines == 0 {
        &[][..]
    } else {
        let start = total_output_lines.saturating_sub(max_lines);
        &all_lines[start..]
    };

    let mut rendered = String::new();
    rendered.push_str(&format!(
        "build action '{}' failed (exit code {}, {} ms)\n",
        outcome.action_name, outcome.exit_code, outcome.duration_ms
    ));
    if truncated_lines > 0 {
        rendered.push_str(&format!(
            "... ({truncated_lines} earlier line(s) omitted; showing last {} of {total_output_lines} lines)\n",
            tail_slice.len()
        ));
    }
    for line in tail_slice {
        rendered.push_str(line);
        rendered.push('\n');
    }
    if let Some(path) = &log_path {
        rendered.push_str(&format!("full log: {}\n", path.display()));
    }

    Ok(ProcessedBuildLog {
        action_name: outcome.action_name.clone(),
        succeeded: false,
        exit_code: outcome.exit_code,
        duration_ms: outcome.duration_ms,
        suppressed: false,
        log_path,
        total_output_lines,
        truncated_lines,
        rendered_diagnostic: rendered,
    })
}

fn format_combined_log(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout_text = String::from_utf8_lossy(stdout);
    let stderr_text = String::from_utf8_lossy(stderr);
    match (stdout_text.is_empty(), stderr_text.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout_text.into_owned(),
        (true, false) => stderr_text.into_owned(),
        (false, false) => {
            let mut combined = String::with_capacity(stdout_text.len() + stderr_text.len() + 32);
            combined.push_str("--- stdout ---\n");
            combined.push_str(&stdout_text);
            if !stdout_text.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("--- stderr ---\n");
            combined.push_str(&stderr_text);
            if !stderr_text.ends_with('\n') {
                combined.push('\n');
            }
            combined
        }
    }
}

fn sanitize_action_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches('.');
    if trimmed.is_empty() {
        "build-action".to_string()
    } else {
        trimmed.replace("..", "_")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baseline_profile() -> SandboxProfileInput {
        SandboxProfileInput {
            sandbox_mode: "bwrap-strict".to_string(),
            mounted_host_paths: vec!["/nix/store".to_string(), "/dev/null".to_string()],
            seccomp_profile: Some("mantle-default-v1".to_string()),
            uid_map: Some("0 1000 1".to_string()),
            gid_map: Some("0 1000 1".to_string()),
            network_mode: "none".to_string(),
            exposed_env_keys: vec!["PATH".to_string(), "SOURCE_DATE_EPOCH".to_string()],
            store_prefix: "/nix/store".to_string(),
        }
    }

    #[test]
    fn sandbox_profile_hash_is_deterministic_and_order_dedup_invariant() {
        let a = baseline_profile();
        let mut b = baseline_profile();
        b.mounted_host_paths = vec![
            "/dev/null".to_string(),
            "/nix/store".to_string(),
            "/nix/store".to_string(),
        ];
        b.exposed_env_keys = vec![
            "SOURCE_DATE_EPOCH".to_string(),
            "PATH".to_string(),
            "PATH".to_string(),
        ];

        let hash_a = compute_sandbox_profile_hash(&a);
        let hash_b = compute_sandbox_profile_hash(&b);

        assert!(hash_a.starts_with("blake3:"));
        assert_eq!(hash_a.len(), "blake3:".len() + 64);
        assert_eq!(hash_a, hash_b);
    }

    #[test]
    fn sandbox_profile_hash_changes_on_every_security_relevant_field() {
        let base = baseline_profile();
        let base_hash = compute_sandbox_profile_hash(&base);

        let mut mount_changed = base.clone();
        mount_changed.mounted_host_paths.push("/etc/ssl/certs".to_string());
        assert_ne!(base_hash, compute_sandbox_profile_hash(&mount_changed));

        let mut seccomp_changed = base.clone();
        seccomp_changed.seccomp_profile = None;
        assert_ne!(base_hash, compute_sandbox_profile_hash(&seccomp_changed));

        let mut network_changed = base.clone();
        network_changed.network_mode = "host".to_string();
        assert_ne!(base_hash, compute_sandbox_profile_hash(&network_changed));

        let mut uid_changed = base.clone();
        uid_changed.uid_map = Some("0 0 65536".to_string());
        assert_ne!(base_hash, compute_sandbox_profile_hash(&uid_changed));

        let mut gid_changed = base.clone();
        gid_changed.gid_map = Some("0 100 1".to_string());
        assert_ne!(base_hash, compute_sandbox_profile_hash(&gid_changed));

        let mut mode_changed = base.clone();
        mode_changed.sandbox_mode = "relaxed".to_string();
        assert_ne!(base_hash, compute_sandbox_profile_hash(&mode_changed));

        let mut env_changed = base.clone();
        env_changed.exposed_env_keys.push("CCACHE_DIR".to_string());
        assert_ne!(base_hash, compute_sandbox_profile_hash(&env_changed));

        let mut store_changed = base;
        store_changed.store_prefix = "/onix/store".to_string();
        assert_ne!(base_hash, compute_sandbox_profile_hash(&store_changed));
    }

    #[test]
    fn detect_current_sandbox_profile_populates_sorted_mounts_and_valid_hash() {
        let profile = detect_current_sandbox_profile(
            "/nix/store",
            "bwrap-strict",
            "none",
            &[PathBuf::from("/tmp"), PathBuf::from("/dev/null"), PathBuf::from("/tmp")],
        );
        assert_eq!(profile.mounted_host_paths, vec!["/dev/null", "/tmp"]);
        assert_eq!(profile.store_prefix, "/nix/store");
        assert_eq!(profile.sandbox_mode, "bwrap-strict");
        assert_eq!(profile.network_mode, "none");

        let digest = compute_sandbox_profile_hash(&profile);
        assert!(digest.starts_with("blake3:"));
        assert_eq!(digest.len(), "blake3:".len() + 64);
    }

    #[test]
    fn quiet_on_success_suppresses_output_and_persists_full_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outcome = BuildActionOutcome {
            action_name: "compile/foo:bar".to_string(),
            exit_code: 0,
            stdout: b"compiling 1/100\ncompiling 2/100\nok\n".to_vec(),
            stderr: b"warning: unused variable\n".to_vec(),
            duration_ms: 420,
        };
        let policy = QuietBuildLogPolicy {
            quiet_on_success: true,
            max_tail_lines_on_failure: 10,
            log_dir: Some(dir.path().to_path_buf()),
        };

        let processed = process_build_action_logs(&outcome, &policy).expect("process logs");
        assert!(processed.succeeded);
        assert!(processed.suppressed);
        assert!(processed.rendered_diagnostic.is_empty());
        assert_eq!(processed.truncated_lines, 0);

        let log_path = processed.log_path.expect("log path persisted");
        assert!(log_path.exists());
        let persisted = fs::read_to_string(&log_path).expect("read persisted log");
        assert!(persisted.contains("compiling 1/100"));
        assert!(persisted.contains("warning: unused variable"));
    }

    #[test]
    fn failure_renders_bounded_tail_and_points_to_full_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut stderr = Vec::new();
        for idx in 1..=25 {
            stderr.extend_from_slice(format!("error line {idx}\n").as_bytes());
        }
        let outcome = BuildActionOutcome {
            action_name: "link..target".to_string(),
            exit_code: 2,
            stdout: Vec::new(),
            stderr,
            duration_ms: 912,
        };
        let policy = QuietBuildLogPolicy {
            quiet_on_success: true,
            max_tail_lines_on_failure: 5,
            log_dir: Some(dir.path().to_path_buf()),
        };

        let processed = process_build_action_logs(&outcome, &policy).expect("process logs");
        assert!(!processed.succeeded);
        assert!(!processed.suppressed);
        assert_eq!(processed.exit_code, 2);
        assert_eq!(processed.total_output_lines, 25);
        assert_eq!(processed.truncated_lines, 20);
        assert!(processed.rendered_diagnostic.contains("exit code 2, 912 ms"));
        assert!(processed.rendered_diagnostic.contains("20 earlier line(s) omitted"));
        assert!(!processed.rendered_diagnostic.contains("error line 20\n"));
        assert!(processed.rendered_diagnostic.contains("error line 21\n"));
        assert!(processed.rendered_diagnostic.contains("error line 25\n"));

        let log_path = processed.log_path.expect("log path");
        assert!(processed.rendered_diagnostic.contains(&format!("full log: {}", log_path.display())));
        let full = fs::read_to_string(&log_path).expect("full log");
        assert!(full.contains("error line 1\n"));
        assert!(full.contains("error line 25\n"));
    }
}
