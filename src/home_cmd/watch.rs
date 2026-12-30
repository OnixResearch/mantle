//! Live BLAKE3 content-digest watcher for `mantle home watch`.
//!
//! Deterministic across overlayfs, ZFS, tmpfs, and NFS with zero extra crates:
//! polls `<manifest>` (and optional `--watch-dir` `.ncl`/`.json` trees), debounces
//! rapid editor saves, executes transactional early-cutoff `apply`, and emits one
//! structured NDJSON line per event when `--json` is enabled.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use mantle_application_contract::OutputFormat;
use mantle_home_core::ConflictPolicy;
use mantle_home_core::GenerationExpectation;
use serde::Serialize;

use crate::errors::RunError;
use crate::home_cmd::apply::ApplyRequest;
use crate::home_cmd::apply::CredentialsPolicy;
use crate::home_cmd::apply::HookRunRecord;
use crate::home_cmd::apply::HooksPolicy;
use crate::home_cmd::apply::PreflightPolicy;
use crate::home_cmd::apply::execute_apply;
use crate::home_cmd::manifest_io::load_and_validate_manifest;
use crate::home_cmd::manifest_io::read_bounded_bytes;
use crate::home_cmd::manifest_io::resolve_home_dir;
use crate::home_cmd::manifest_io::resolve_home_state_dir;
use crate::home_cmd::manifest_io::validate_cli_path;

pub(super) const HOME_WATCH_EVENT_SCHEMA: &str = "mantle.home-watch-event.v1";
const WATCH_DIGEST_DOMAIN: &[u8] = b"mantle.home-watch.v1\0";
const MAX_WATCH_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_WATCH_DIR_DEPTH: usize = 16;
const MAX_WATCH_DIR_ENTRIES: usize = 8_192;
const MIN_POLL_MS: u64 = 5;

/// CLI options for `mantle home watch`.
pub(super) struct WatchCliOpts<'a> {
    pub(super) manifest_path: &'a Path,
    pub(super) watch_dir: Option<&'a Path>,
    pub(super) cli_home: Option<&'a Path>,
    pub(super) explicit_state_dir: Option<&'a Path>,
    pub(super) runtime_dir: Option<&'a Path>,
    pub(super) store_prefix: Option<&'a Path>,
    pub(super) debounce_ms: u64,
    pub(super) poll_ms: u64,
    pub(super) max_events: Option<usize>,
    pub(super) once: bool,
    pub(super) conflict_policy: ConflictPolicy,
    pub(super) preflight_policy: PreflightPolicy,
    pub(super) hooks_policy: HooksPolicy,
    pub(super) credentials_policy: CredentialsPolicy,
    pub(super) output_format: OutputFormat,
}

#[derive(Serialize)]
struct WatchEventRecord {
    schema: &'static str,
    event: usize,
    ok: bool,
    applied: bool,
    rolled_back: bool,
    active_generation: Option<u64>,
    manifest_blake3: Option<String>,
    input_digest: String,
    elapsed_ms: u64,
    hooks_executed: Vec<HookRunRecord>,
    units_reloaded: Vec<String>,
    units_skipped: Vec<String>,
    error: Option<String>,
}

/// Execute `mantle home watch`.
pub(super) fn run_watch(opts: &WatchCliOpts<'_>) -> Result<(), RunError> {
    validate_cli_path(opts.manifest_path, "manifest path")?;
    if let Some(dir) = opts.watch_dir {
        validate_cli_path(dir, "--watch-dir")?;
    }

    let effective_max_events = match (opts.once, opts.max_events) {
        (true, Some(limit)) => Some(limit.min(1)),
        (true, None) => Some(1),
        (false, limit) => limit,
    };
    if effective_max_events == Some(0) {
        return Ok(());
    }

    let poll_interval = Duration::from_millis(opts.poll_ms.max(MIN_POLL_MS));
    let debounce_duration = Duration::from_millis(opts.debounce_ms);

    let mut applied_digest = compute_watch_digest(opts.manifest_path, opts.watch_dir);
    let mut pending_digest: Option<String> = None;
    let mut pending_since: Option<Instant> = None;
    let mut events_handled: usize = 0;

    eprintln!(
        "mantle home watch: watching '{}' (poll={}ms, debounce={}ms)",
        opts.manifest_path.display(),
        poll_interval.as_millis(),
        debounce_duration.as_millis()
    );

    loop {
        thread::sleep(poll_interval);

        let current_digest = compute_watch_digest(opts.manifest_path, opts.watch_dir);
        if current_digest == applied_digest {
            pending_digest = None;
            pending_since = None;
            continue;
        }

        match &pending_digest {
            Some(prev_pending) if prev_pending == &current_digest => {
                let elapsed = pending_since.as_ref().map_or(Duration::ZERO, Instant::elapsed);
                if elapsed < debounce_duration {
                    continue;
                }
            }
            _ => {
                pending_digest = Some(current_digest);
                pending_since = Some(Instant::now());
                if !debounce_duration.is_zero() {
                    continue;
                }
            }
        }

        let Some(trigger_digest) = pending_digest.take() else {
            continue;
        };
        pending_since = None;
        applied_digest = trigger_digest.clone();
        events_handled = events_handled.saturating_add(1);

        let record = apply_watch_event(opts, events_handled, trigger_digest);
        emit_watch_event(&record, opts.output_format)?;

        if effective_max_events.is_some_and(|max| events_handled >= max) {
            return Ok(());
        }
    }
}

fn apply_watch_event(opts: &WatchCliOpts<'_>, event_idx: usize, input_digest: String) -> WatchEventRecord {
    let started = Instant::now();
    let loaded = match load_and_validate_manifest(opts.manifest_path) {
        Ok(loaded) => loaded,
        Err(err) => {
            return WatchEventRecord {
                schema: HOME_WATCH_EVENT_SCHEMA,
                event: event_idx,
                ok: false,
                applied: false,
                rolled_back: false,
                active_generation: None,
                manifest_blake3: None,
                input_digest,
                elapsed_ms: elapsed_millis_u64(started),
                hooks_executed: Vec::new(),
                units_reloaded: Vec::new(),
                units_skipped: Vec::new(),
                error: Some(err.message().to_string()),
            };
        }
    };

    let home_dir = match resolve_home_dir(opts.cli_home, loaded.manifest.home_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) => {
            return watch_error_record(event_idx, input_digest, started, err.message().to_string());
        }
    };
    let state_dir = match resolve_home_state_dir(opts.explicit_state_dir, &home_dir) {
        Ok(dir) => dir,
        Err(err) => {
            return watch_error_record(event_idx, input_digest, started, err.message().to_string());
        }
    };

    let req = ApplyRequest {
        manifest: &loaded.manifest,
        manifest_dir: &loaded.manifest_dir,
        home_dir: &home_dir,
        state_dir: &state_dir,
        runtime_dir: opts.runtime_dir,
        store_prefix: opts.store_prefix,
        expectation: GenerationExpectation::Any,
        conflict_policy: opts.conflict_policy,
        preflight_policy: opts.preflight_policy,
        hooks_policy: opts.hooks_policy,
        credentials_policy: opts.credentials_policy,
    };

    match execute_apply(&req) {
        Ok(outcome) => WatchEventRecord {
            schema: HOME_WATCH_EVENT_SCHEMA,
            event: event_idx,
            ok: outcome.ok,
            applied: outcome.applied,
            rolled_back: outcome.rolled_back,
            active_generation: outcome.active_generation,
            manifest_blake3: Some(outcome.manifest_blake3),
            input_digest,
            elapsed_ms: elapsed_millis_u64(started),
            hooks_executed: outcome.hooks_executed,
            units_reloaded: outcome.units_reloaded,
            units_skipped: outcome.units_skipped,
            error: outcome.error,
        },
        Err(err) => watch_error_record(event_idx, input_digest, started, err.message().to_string()),
    }
}

fn watch_error_record(event_idx: usize, input_digest: String, started: Instant, error: String) -> WatchEventRecord {
    WatchEventRecord {
        schema: HOME_WATCH_EVENT_SCHEMA,
        event: event_idx,
        ok: false,
        applied: false,
        rolled_back: false,
        active_generation: None,
        manifest_blake3: None,
        input_digest,
        elapsed_ms: elapsed_millis_u64(started),
        hooks_executed: Vec::new(),
        units_reloaded: Vec::new(),
        units_skipped: Vec::new(),
        error: Some(error),
    }
}

fn emit_watch_event(record: &WatchEventRecord, output_format: OutputFormat) -> Result<(), RunError> {
    let mut stdout = std::io::stdout().lock();
    if output_format == OutputFormat::Json {
        let line = serde_json::to_string(record)
            .map_err(|err| RunError::Internal(format!("mantle home watch: serializing NDJSON event: {err}")))?;
        writeln!(stdout, "{line}")
            .map_err(|err| RunError::Internal(format!("mantle home watch: writing stdout: {err}")))?;
    } else if record.ok {
        let gen_label = record.active_generation.map_or_else(|| String::from("none"), |id| id.to_string());
        writeln!(
            stdout,
            "mantle home watch [#{}]: applied={} gen={} elapsed={}ms hooks={} units_reloaded={}",
            record.event,
            record.applied,
            gen_label,
            record.elapsed_ms,
            record.hooks_executed.len(),
            record.units_reloaded.len()
        )
        .map_err(|err| RunError::Internal(format!("mantle home watch: writing stdout: {err}")))?;
    } else {
        writeln!(
            stdout,
            "mantle home watch [#{}]: error ({}ms): {}",
            record.event,
            record.elapsed_ms,
            record.error.as_deref().unwrap_or("unknown error")
        )
        .map_err(|err| RunError::Internal(format!("mantle home watch: writing stdout: {err}")))?;
    }
    stdout
        .flush()
        .map_err(|err| RunError::Internal(format!("mantle home watch: flushing stdout: {err}")))
}

/// Compute a deterministic BLAKE3 content digest over `manifest_path` and (optionally) all
/// `.ncl` / `.json` regular files under `watch_dir`.
pub(super) fn compute_watch_digest(manifest_path: &Path, watch_dir: Option<&Path>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(WATCH_DIGEST_DOMAIN);
    hash_watched_input_file(&mut hasher, b"manifest", manifest_path);

    if let Some(dir) = watch_dir {
        let files = collect_watch_dir_files(dir);
        let count_u64 = u64::try_from(files.len()).unwrap_or(u64::MAX);
        hasher.update(b"watch_dir_count\0");
        hasher.update(&count_u64.to_le_bytes());
        for (rel, path) in files {
            hasher.update(b"watch_dir_entry\0");
            let rel_bytes = rel.as_bytes();
            let rel_len = u64::try_from(rel_bytes.len()).unwrap_or(u64::MAX);
            hasher.update(&rel_len.to_le_bytes());
            hasher.update(rel_bytes);
            hash_watched_input_file(&mut hasher, b"content", &path);
        }
    }

    hasher.finalize().to_hex().to_string()
}

fn hash_watched_input_file(hasher: &mut blake3::Hasher, label: &[u8], path: &Path) {
    hasher.update(label);
    hasher.update(&[0]);
    match read_bounded_bytes(path, MAX_WATCH_FILE_BYTES) {
        Ok(bytes) => {
            hasher.update(&[1]);
            let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            hasher.update(&len_u64.to_le_bytes());
            hasher.update(&bytes);
        }
        Err(_) => {
            hasher.update(&[0]);
        }
    }
}

fn collect_watch_dir_files(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return found;
    };
    if !root_meta.is_dir() {
        return found;
    }

    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    let mut seen: usize = 0;

    'scan: while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > MAX_WATCH_DIR_DEPTH {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            seen = seen.saturating_add(1);
            if seen > MAX_WATCH_DIR_ENTRIES {
                break 'scan;
            }
            let name = item.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let path = item.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push((path, rel, depth.saturating_add(1)));
                continue;
            }
            if meta.is_file() && is_watched_manifest_extension(&path) {
                found.insert(rel, path);
            }
        }
    }

    found
}

fn is_watched_manifest_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ncl") || ext.eq_ignore_ascii_case("json"))
}

fn elapsed_millis_u64(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
