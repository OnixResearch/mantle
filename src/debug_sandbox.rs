//! Instant time-travel sandbox debugging (`mantle debug <action_or_replay>`).
//!
//! Loads either a [`FlakeReplayBundle`] (`mantle.flake-replay.v1`) produced by
//! [`crate::cas_test_runner`] or a [`DebugSnapshot`] (`mantle.debug-snapshot.v1`),
//! detects live sandbox profile drift against the current host, stages an isolated
//! debug workspace with an executable `repro.sh` (`0755`), and executes probe
//! commands inside the reconstructed environment.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::cas_test_runner::{FLAKE_REPLAY_SCHEMA, FlakeReplayBundle};
use crate::errors::RunError;
use crate::sandbox_profile_hash::{compute_sandbox_profile_hash, detect_current_sandbox_profile};

#[cfg(target_os = "linux")]
pub use crate::zero_mat_fuse::VirtualOutputManifest;

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualOutputManifest {
    pub schema: String,
    pub action_digest: String,
    pub entries: Vec<serde_json::Value>,
}

/// Schema identifier for [`DebugSnapshot`] JSON bundles.
pub const DEBUG_SNAPSHOT_SCHEMA_V1: &str = "mantle.debug-snapshot.v1";

/// Sandbox mode label used when computing the live host debug sandbox hash.
const DEBUG_SANDBOX_MODE: &str = "debug-sandbox";
const DEBUG_SANDBOX_NETWORK: &str = "none";

/// Captured action snapshot for time-travel debugging (`mantle.debug-snapshot.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DebugSnapshot {
    pub schema: String,
    pub action_digest: String,
    pub sandbox_profile_hash: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub virtual_manifest: Option<VirtualOutputManifest>,
    #[serde(default)]
    pub failure_tail: String,
}

/// Unified debug sandbox input supporting both `mantle.flake-replay.v1` and
/// `mantle.debug-snapshot.v1` JSON bundles.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DebugSandboxInput {
    FlakeReplay(FlakeReplayBundle),
    DebugSnapshot(DebugSnapshot),
}

impl DebugSandboxInput {
    /// Returns `"flake-replay"` or `"debug-snapshot"`.
    pub fn source_kind(&self) -> &'static str {
        match self {
            Self::FlakeReplay(_) => "flake-replay",
            Self::DebugSnapshot(_) => "debug-snapshot",
        }
    }

    /// Returns the test name (for flake replays) or action digest (for snapshots).
    pub fn action_or_test_id(&self) -> &str {
        match self {
            Self::FlakeReplay(bundle) => &bundle.test_name,
            Self::DebugSnapshot(snapshot) => &snapshot.action_digest,
        }
    }

    /// Returns the recorded `sandbox_profile_hash` from the input bundle.
    pub fn recorded_sandbox_hash(&self) -> &str {
        match self {
            Self::FlakeReplay(bundle) => &bundle.sandbox_profile_hash,
            Self::DebugSnapshot(snapshot) => &snapshot.sandbox_profile_hash,
        }
    }

    /// Returns the recorded command `argv`.
    pub fn argv(&self) -> &[String] {
        match self {
            Self::FlakeReplay(bundle) => &bundle.argv,
            Self::DebugSnapshot(snapshot) => &snapshot.argv,
        }
    }

    /// Returns the recorded working directory.
    pub fn cwd(&self) -> &Path {
        match self {
            Self::FlakeReplay(bundle) => &bundle.cwd,
            Self::DebugSnapshot(snapshot) => &snapshot.cwd,
        }
    }

    /// Returns the recorded environment map for replay.
    pub fn recorded_env(&self) -> BTreeMap<String, String> {
        match self {
            Self::FlakeReplay(bundle) => {
                let mut env = BTreeMap::new();
                env.insert("MANTLE_FLAKE_SEED".to_string(), bundle.seed.to_string());
                env.insert(
                    "MANTLE_FLAKE_KEY_DIGEST".to_string(),
                    bundle.key_digest.clone(),
                );
                env
            }
            Self::DebugSnapshot(snapshot) => snapshot.env.clone(),
        }
    }

    /// Returns the optional virtual output manifest (if any).
    pub fn virtual_manifest(&self) -> Option<&VirtualOutputManifest> {
        match self {
            Self::FlakeReplay(_) => None,
            Self::DebugSnapshot(snapshot) => snapshot.virtual_manifest.as_ref(),
        }
    }

    /// Returns captured failure output tail text, if non-empty.
    pub fn failure_tail(&self) -> String {
        match self {
            Self::FlakeReplay(bundle) => {
                let mut combined = String::new();
                if !bundle.failure_stdout.is_empty() {
                    let _ = writeln!(combined, "--- stdout ---\n{}", bundle.failure_stdout);
                }
                if !bundle.failure_stderr.is_empty() {
                    let _ = writeln!(combined, "--- stderr ---\n{}", bundle.failure_stderr);
                }
                combined
            }
            Self::DebugSnapshot(snapshot) => snapshot.failure_tail.clone(),
        }
    }
}

/// Live comparison between the recorded sandbox profile hash and the current host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxDriftReport {
    pub recorded_sandbox_hash: String,
    pub current_sandbox_hash: String,
    pub exact_match: bool,
    pub host_store_prefix: String,
}

/// Prepared isolated debug session plan.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DebugSessionPlan {
    pub source_kind: String,
    pub action_or_test_id: String,
    pub work_dir: PathBuf,
    pub staged_inputs: usize,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub drift: SandboxDriftReport,
    pub unshare_available: bool,
}

/// Output of executing a probe command inside the reconstructed debug sandbox.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DebugProbeOutcome {
    pub plan: DebugSessionPlan,
    pub command_executed: Vec<String>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Computes the live host sandbox profile hash for debug-sandbox drift comparison.
pub fn compute_current_debug_sandbox_hash(store_prefix: &str) -> String {
    let profile = detect_current_sandbox_profile(
        store_prefix,
        DEBUG_SANDBOX_MODE,
        DEBUG_SANDBOX_NETWORK,
        &[],
    );
    compute_sandbox_profile_hash(&profile)
}

/// Loads a debug sandbox spec from disk, auto-detecting `mantle.flake-replay.v1`
/// vs `mantle.debug-snapshot.v1` by inspecting the JSON `schema` field.
pub fn load_debug_sandbox_spec(path: &Path) -> Result<DebugSandboxInput, RunError> {
    let raw = fs::read(path).map_err(|err| {
        RunError::Internal(format!(
            "failed to read debug sandbox spec {}: {err}",
            path.display()
        ))
    })?;
    let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|err| {
        RunError::Internal(format!(
            "failed to parse debug sandbox JSON {}: {err}",
            path.display()
        ))
    })?;
    let schema = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            RunError::Internal(format!(
                "debug sandbox JSON {} missing string `schema` field",
                path.display()
            ))
        })?;

    match schema {
        FLAKE_REPLAY_SCHEMA => {
            let bundle: FlakeReplayBundle = serde_json::from_value(value).map_err(|err| {
                RunError::Internal(format!(
                    "invalid `{FLAKE_REPLAY_SCHEMA}` bundle {}: {err}",
                    path.display()
                ))
            })?;
            Ok(DebugSandboxInput::FlakeReplay(bundle))
        }
        DEBUG_SNAPSHOT_SCHEMA_V1 => {
            let snapshot: DebugSnapshot = serde_json::from_value(value).map_err(|err| {
                RunError::Internal(format!(
                    "invalid `{DEBUG_SNAPSHOT_SCHEMA_V1}` snapshot {}: {err}",
                    path.display()
                ))
            })?;
            Ok(DebugSandboxInput::DebugSnapshot(snapshot))
        }
        other => Err(RunError::Internal(format!(
            "unsupported debug sandbox schema `{other}` in {} (expected `{FLAKE_REPLAY_SCHEMA}` or `{DEBUG_SNAPSHOT_SCHEMA_V1}`)",
            path.display()
        ))),
    }
}

/// Prepares an isolated debug workspace, stages metadata and an executable
/// `repro.sh` (`0755`), computes live sandbox drift against the current host,
/// and checks `/proc/self/ns/user` availability.
pub fn prepare_debug_sandbox_session(
    spec: &DebugSandboxInput,
    work_dir: &Path,
    store_prefix: &str,
) -> Result<DebugSessionPlan, RunError> {
    fs::create_dir_all(work_dir).map_err(|err| {
        RunError::Internal(format!(
            "failed to create debug work dir {}: {err}",
            work_dir.display()
        ))
    })?;

    let env = spec.recorded_env();
    let argv = spec.argv().to_vec();
    let action_or_test_id = spec.action_or_test_id().to_string();

    let mut staged_inputs: usize = 0;

    if let Some(manifest) = spec.virtual_manifest() {
        let manifest_path = work_dir.join("virtual-manifest.json");
        let manifest_json = serde_json::to_vec_pretty(manifest).map_err(|err| {
            RunError::Internal(format!("failed to serialize virtual manifest: {err}"))
        })?;
        fs::write(&manifest_path, manifest_json).map_err(|err| {
            RunError::Internal(format!(
                "failed to stage {}: {err}",
                manifest_path.display()
            ))
        })?;
        staged_inputs = staged_inputs.saturating_add(manifest.entries.len());
    }

    let failure_tail = spec.failure_tail();
    if !failure_tail.is_empty() {
        let log_path = work_dir.join("failure-tail.log");
        fs::write(&log_path, failure_tail).map_err(|err| {
            RunError::Internal(format!("failed to write {}: {err}", log_path.display()))
        })?;
        staged_inputs = staged_inputs.saturating_add(1);
    }

    let repro_script = build_repro_script(&action_or_test_id, spec.cwd(), work_dir, &env, &argv);
    let repro_path = work_dir.join("repro.sh");
    fs::write(&repro_path, repro_script).map_err(|err| {
        RunError::Internal(format!("failed to write {}: {err}", repro_path.display()))
    })?;
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&repro_path)
            .map_err(|err| {
                RunError::Internal(format!("failed to stat {}: {err}", repro_path.display()))
            })?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&repro_path, perms).map_err(|err| {
            RunError::Internal(format!(
                "failed to chmod 0755 {}: {err}",
                repro_path.display()
            ))
        })?;
    }

    let current_sandbox_hash = compute_current_debug_sandbox_hash(store_prefix);
    let recorded_sandbox_hash = spec.recorded_sandbox_hash().to_string();
    let exact_match = recorded_sandbox_hash == current_sandbox_hash;
    let unshare_available = Path::new("/proc/self/ns/user").exists();

    let drift = SandboxDriftReport {
        recorded_sandbox_hash,
        current_sandbox_hash,
        exact_match,
        host_store_prefix: store_prefix.to_string(),
    };

    Ok(DebugSessionPlan {
        source_kind: spec.source_kind().to_string(),
        action_or_test_id,
        work_dir: work_dir.to_path_buf(),
        staged_inputs,
        argv,
        env,
        drift,
        unshare_available,
    })
}

/// Prepares the debug session and runs either `override_cmd` or the recorded `argv`
/// inside the reconstructed environment (`env_clear` + recorded `env` +
/// `MANTLE_DEBUG_SESSION=1` + `MANTLE_DEBUG_ACTION=...`).
pub fn run_debug_sandbox_probe(
    spec: &DebugSandboxInput,
    work_dir: &Path,
    store_prefix: &str,
    override_cmd: Option<&[String]>,
) -> Result<DebugProbeOutcome, RunError> {
    let plan = prepare_debug_sandbox_session(spec, work_dir, store_prefix)?;
    let command_executed: Vec<String> = match override_cmd {
        Some(cmd) => cmd.to_vec(),
        None => plan.argv.clone(),
    };
    let Some((program, args)) = command_executed.split_first() else {
        return Err(RunError::Internal(
            "debug sandbox probe command argv is empty".to_string(),
        ));
    };

    let exec_cwd = if spec.cwd().is_dir() {
        spec.cwd()
    } else {
        work_dir
    };

    let output = Command::new(program)
        .args(args)
        .current_dir(exec_cwd)
        .env_clear()
        .envs(&plan.env)
        .env("MANTLE_DEBUG_SESSION", "1")
        .env("MANTLE_DEBUG_ACTION", &plan.action_or_test_id)
        .output()
        .map_err(|err| {
            RunError::Internal(format!(
                "failed to execute debug probe command `{program}`: {err}"
            ))
        })?;

    Ok(DebugProbeOutcome {
        plan,
        command_executed,
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Renders a human-readable summary of a [`DebugSessionPlan`].
pub fn render_debug_session_plan(plan: &DebugSessionPlan, color: bool) -> String {
    let (green, yellow, cyan, dim, reset) = if color {
        ("\x1b[32;1m", "\x1b[33;1m", "\x1b[36;1m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    let drift_badge = if plan.drift.exact_match {
        format!("{green}EXACT MATCH{reset}")
    } else {
        format!("{yellow}DRIFT DETECTED{reset}")
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{cyan}mantle debug{reset} [{}] {}",
        plan.source_kind, plan.action_or_test_id
    );
    let _ = writeln!(out, "  {dim}work_dir:{reset}      {}", plan.work_dir.display());
    let _ = writeln!(
        out,
        "  {dim}repro_script:{reset}  {}",
        plan.work_dir.join("repro.sh").display()
    );
    let _ = writeln!(out, "  {dim}staged_inputs:{reset} {}", plan.staged_inputs);
    let _ = writeln!(
        out,
        "  {dim}user_ns:{reset}       {}",
        if plan.unshare_available {
            "available (/proc/self/ns/user)"
        } else {
            "unavailable"
        }
    );
    let _ = writeln!(out, "  {dim}sandbox_drift:{reset} [{drift_badge}]");
    let _ = writeln!(
        out,
        "    {dim}recorded:{reset} {}",
        plan.drift.recorded_sandbox_hash
    );
    let _ = writeln!(
        out,
        "    {dim}current:{reset}  {}",
        plan.drift.current_sandbox_hash
    );
    let _ = writeln!(
        out,
        "    {dim}store:{reset}    {}",
        plan.drift.host_store_prefix
    );
    let _ = writeln!(out, "  {dim}env_vars:{reset}      {}", plan.env.len());
    let _ = writeln!(out, "  {dim}argv:{reset}          {}", plan.argv.join(" "));
    out
}

fn shell_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn build_repro_script(
    action_or_test_id: &str,
    recorded_cwd: &Path,
    work_dir: &Path,
    env: &BTreeMap<String, String>,
    argv: &[String],
) -> String {
    let mut script = String::new();
    let _ = writeln!(script, "#!/bin/sh");
    let _ = writeln!(script, "set -eu");
    let _ = writeln!(
        script,
        "# Mantle time-travel debug reproducer for {action_or_test_id}"
    );
    let target_dir = if recorded_cwd.is_dir() {
        recorded_cwd
    } else {
        work_dir
    };
    let _ = writeln!(
        script,
        "cd {}",
        shell_quote(&target_dir.to_string_lossy())
    );
    let _ = writeln!(script, "export MANTLE_DEBUG_SESSION='1'");
    let _ = writeln!(
        script,
        "export MANTLE_DEBUG_ACTION={}",
        shell_quote(action_or_test_id)
    );
    for (k, v) in env {
        let _ = writeln!(script, "export {k}={}", shell_quote(v));
    }
    if argv.is_empty() {
        let _ = writeln!(script, "echo 'no recorded argv to execute' >&2");
        let _ = writeln!(script, "exit 1");
    } else {
        let quoted_argv: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
        let _ = writeln!(script, "exec {}", quoted_argv.join(" "));
    }
    script
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas_test_runner::{
        CasTestCommand, CasTestRunConfig, run_cas_sharded_test_commands,
    };

    #[test]
    fn loads_real_flake_replay_bundle_prepares_repro_and_runs_probe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        let live_sandbox_hash = compute_current_debug_sandbox_hash("/nix/store");

        // Produce a real `mantle.flake-replay.v1` bundle via `cas_test_runner`.
        let cmd = CasTestCommand {
            test_name: "auth::session_timeout".to_string(),
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo replay-out:$MANTLE_DEBUG_SESSION:$MANTLE_DEBUG_ACTION; echo replay-err >&2; exit 3"
                    .to_string(),
            ],
            cwd: root.to_path_buf(),
            test_binary_blake3: format!("blake3:{}", blake3::hash(b"test-bin").to_hex()),
            env: BTreeMap::new(),
        };
        let cfg = CasTestRunConfig {
            cache_dir: root.join("cache"),
            shards: 1,
            max_flake_retries: 0,
            sandbox_profile_hash: live_sandbox_hash.clone(),
            replay_bundle_dir: root.join("replays"),
        };
        let test_report =
            run_cas_sharded_test_commands(&[cmd], &cfg).expect("run failing test for replay");
        assert_eq!(test_report.replay_bundles.len(), 1);
        let bundle_path = &test_report.replay_bundles[0];

        // Auto-detect and load the `mantle.flake-replay.v1` JSON.
        let spec = load_debug_sandbox_spec(bundle_path).expect("load flake replay bundle");
        assert_eq!(spec.source_kind(), "flake-replay");
        assert_eq!(spec.action_or_test_id(), "auth::session_timeout");

        // Run probe with recorded argv inside reconstructed env.
        let work_dir = root.join("debug-work");
        let outcome = run_debug_sandbox_probe(&spec, &work_dir, "/nix/store", None)
            .expect("run debug probe on flake replay");

        assert_eq!(outcome.exit_code, 3);
        assert!(
            outcome
                .stdout
                .contains("replay-out:1:auth::session_timeout"),
            "unexpected stdout: {}",
            outcome.stdout
        );
        assert!(outcome.stderr.contains("replay-err"));

        // Exact sandbox match when recorded hash matches live host hash.
        assert!(outcome.plan.drift.exact_match);
        assert_eq!(outcome.plan.drift.recorded_sandbox_hash, live_sandbox_hash);
        assert_eq!(outcome.plan.drift.current_sandbox_hash, live_sandbox_hash);
        assert_eq!(outcome.plan.drift.host_store_prefix, "/nix/store");

        // `repro.sh` must exist and be executable (0755).
        let repro_path = work_dir.join("repro.sh");
        assert!(repro_path.is_file());
        #[cfg(unix)]
        {
            let mode = fs::metadata(&repro_path).expect("stat repro.sh").permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        let rendered = render_debug_session_plan(&outcome.plan, false);
        assert!(rendered.contains("mantle debug [flake-replay] auth::session_timeout"));
        assert!(rendered.contains("[EXACT MATCH]"));
    }

    #[test]
    fn loads_debug_snapshot_detects_sandbox_drift_and_runs_override_probe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        let mut env = BTreeMap::new();
        env.insert("CARGO_PROFILE".to_string(), "release".to_string());
        env.insert("CUSTOM_FLAG".to_string(), "mantle-frontier".to_string());

        let snapshot = DebugSnapshot {
            schema: DEBUG_SNAPSHOT_SCHEMA_V1.to_string(),
            action_digest:
                "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
            sandbox_profile_hash:
                "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                    .to_string(),
            argv: vec!["/bin/sh".to_string(), "-c".to_string(), "exit 42".to_string()],
            cwd: root.to_path_buf(),
            env,
            virtual_manifest: None,
            failure_tail: "error[E0308]: mismatched types".to_string(),
        };

        let snap_path = root.join("snapshot.json");
        fs::write(
            &snap_path,
            serde_json::to_vec_pretty(&snapshot).expect("encode snapshot"),
        )
        .expect("write snapshot");

        let spec = load_debug_sandbox_spec(&snap_path).expect("load debug snapshot");
        assert_eq!(spec.source_kind(), "debug-snapshot");
        assert_eq!(spec.action_or_test_id(), snapshot.action_digest);

        let work_dir = root.join("snapshot-work");
        let override_cmd = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf '%s|%s|%s|%s' \"$CARGO_PROFILE\" \"$CUSTOM_FLAG\" \"$MANTLE_DEBUG_SESSION\" \"$MANTLE_DEBUG_ACTION\""
                .to_string(),
        ];

        let outcome = run_debug_sandbox_probe(&spec, &work_dir, "/nix/store", Some(&override_cmd))
            .expect("run override probe");
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(
            outcome.stdout,
            format!("release|mantle-frontier|1|{}", snapshot.action_digest)
        );
        assert_eq!(outcome.command_executed, override_cmd);

        // Drift must be detected because recorded hash != live host hash.
        assert!(!outcome.plan.drift.exact_match);
        assert_eq!(
            outcome.plan.drift.recorded_sandbox_hash,
            snapshot.sandbox_profile_hash
        );
        assert!(outcome.plan.staged_inputs >= 1);
        assert!(work_dir.join("failure-tail.log").is_file());

        let repro_path = work_dir.join("repro.sh");
        assert!(repro_path.is_file());
        #[cfg(unix)]
        {
            let mode = fs::metadata(&repro_path).expect("stat repro.sh").permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        let rendered = render_debug_session_plan(&outcome.plan, false);
        assert!(rendered.contains("[DRIFT DETECTED]"));
        assert!(rendered.contains("mantle debug [debug-snapshot]"));
    }

    #[test]
    fn rejects_unknown_debug_sandbox_schema() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bad_path = tmp.path().join("bad.json");
        fs::write(&bad_path, br#"{"schema":"unknown.v99"}"#).expect("write bad json");
        let err = load_debug_sandbox_spec(&bad_path).expect_err("must reject unknown schema");
        assert!(err.to_string().contains("unsupported debug sandbox schema"));
    }
}
