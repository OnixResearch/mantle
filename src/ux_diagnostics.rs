//! Mantle UX Pillars #5, #6, and #7:
//!
//! - **Pillar #5 — Quiet-on-Success & Live ANSI Progress Renderer**:
//!   [`ProgressStage`], [`ProgressMode`], and [`ProgressRenderer`] render live
//!   single-line ANSI progress bars on TTYs, clean milestone lines on non-TTY
//!   pipes, nothing in JSON mode, and integrate directly with
//!   [`crate::sandbox_profile_hash::process_build_action_logs`] so successful
//!   builds collapse to one crisp line while failures print a bounded tail,
//!   log path, and `mantle log` hint.
//! - **Pillar #6 — Actionable Human Diagnostics**:
//!   [`DiagnosticHint`], [`diagnose_run_error`], and [`render_diagnostic`]
//!   classify common Mantle/Nix failure modes into structured hints with
//!   copy-pasteable 1-line auto-fixes (including live `nix-index` binary
//!   resolution).
//! - **Pillar #7 — Dynamic Shell Completions**:
//!   [`SupportedCompletionShell`], [`parse_completion_shell`],
//!   [`render_shell_completions`], and [`complete_dynamic`] generate idiomatic
//!   completion scripts for `fish`, `zsh`, `bash`, and `nu` wired to fast
//!   prefix completion over `nix-index` and local `mantle.ncl`/`crunch.ncl`
//!   manifests.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;
use crate::nix_index_db::{default_nix_index_path, lookup_binary_in_nix_index};
use crate::sandbox_profile_hash::{
    BuildActionOutcome, QuietBuildLogPolicy, process_build_action_logs,
};

const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const PROGRESS_BAR_WIDTH: usize = 16;
const MAX_ACTIVE_ITEM_CHARS: usize = 36;
const MAX_INDEX_SCAN_LINES: usize = 4_000_000;
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DIAGNOSTIC_SUGGESTIONS: usize = 3;

/// Curated everyday Mantle subcommands with concise descriptions used for
/// shell completion generation and dynamic subcommand completion.
pub const EVERYDAY_SUBCOMMANDS: &[(&str, &str)] = &[
    ("build", "Build packages or derivations from the project manifest"),
    ("run", "Build and run an executable target"),
    ("test", "Run project test targets"),
    ("shell", "Enter a reproducible development shell"),
    ("try", "Try a package or binary ephemerally without installing"),
    ("x", "Execute a binary from nixpkgs ephemerally"),
    ("search", "Search nixpkgs and local indexes for packages or binaries"),
    ("add", "Add a package to the user profile or project manifest"),
    ("rm", "Remove a package from the user profile or project manifest"),
    ("profile", "Manage the declarative user profile"),
    ("setup", "Configure Mantle store, indexes, and shell integration"),
    ("status", "Show Mantle store, daemon, and environment status"),
    ("doctor", "Diagnose local host and sandbox readiness"),
    ("init", "Initialize a new Mantle project manifest"),
    ("why", "Explain why a store path or dependency is in the closure"),
    ("graph", "Render or inspect the build dependency graph"),
    ("tree", "Display the dependency tree for a target"),
    ("diff", "Compare closures between two builds or profiles"),
    ("log", "Inspect persisted build action logs"),
    ("store", "Inspect and manage the Mantle content-addressed store"),
    ("mount", "Mount lazy FUSE 3 store or omnibin views"),
    ("serve", "Serve store paths over HTTP or LAN binary cache"),
    ("elf", "Inspect and shrinkwrap ELF binaries and dynamic libraries"),
    ("remote", "Manage remote build pools and distributed workers"),
    ("completions", "Generate shell completion scripts (fish, zsh, bash, nu)"),
    ("plumbing", "Low-level internal and automation subcommands"),
];

// ---------------------------------------------------------------------------
// Pillar #5: Quiet-on-Success + Live ANSI Progress Renderer
// ---------------------------------------------------------------------------

/// High-level execution stage rendered by [`ProgressRenderer`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProgressStage {
    Hydrating {
        paths_done: usize,
        paths_total: usize,
    },
    Downloading {
        bytes_done: u64,
        bytes_total: u64,
        active_item: String,
    },
    Building {
        done: usize,
        total: usize,
        current_name: String,
    },
    Quorum {
        agreed: usize,
        required: usize,
        peers: usize,
    },
    Done {
        elapsed_ms: u64,
        cache_hits: usize,
        total: usize,
        summary: String,
    },
    Failed {
        elapsed_ms: u64,
        summary: String,
        log_path: Option<PathBuf>,
    },
}

/// Output rendering mode for [`ProgressRenderer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProgressMode {
    /// Interactive terminal with ANSI carriage-return line replacement and colors.
    TtyAnsi,
    /// Non-interactive stream (pipes, CI logs): clean plain-text milestone lines.
    PlainLines,
    /// Machine-readable `--json` mode: suppress human progress lines completely.
    QuietJson,
}

/// Pure, testable renderer for Mantle's live progress lines and quiet-on-success
/// build completion summaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgressRenderer {
    mode: ProgressMode,
}

impl ProgressRenderer {
    /// Create a renderer with an explicit [`ProgressMode`].
    pub const fn new(mode: ProgressMode) -> Self {
        Self { mode }
    }

    /// Detect the appropriate [`ProgressMode`] for `stderr`.
    ///
    /// Returns [`ProgressMode::QuietJson`] when `is_json` is `true`,
    /// [`ProgressMode::TtyAnsi`] when `stderr` is an interactive terminal and
    /// `TERM` is not `"dumb"`, and [`ProgressMode::PlainLines`] otherwise.
    pub fn detect_for_stderr(is_json: bool) -> Self {
        if is_json {
            return Self::new(ProgressMode::QuietJson);
        }
        let is_dumb_term = std::env::var_os("TERM").as_deref() == Some(OsStr::new("dumb"));
        if std::io::stderr().is_terminal() && !is_dumb_term {
            Self::new(ProgressMode::TtyAnsi)
        } else {
            Self::new(ProgressMode::PlainLines)
        }
    }

    /// Return the configured [`ProgressMode`].
    pub const fn mode(&self) -> ProgressMode {
        self.mode
    }

    /// Pure rendering function mapping a [`ProgressStage`] to an optional display line.
    ///
    /// - `TtyAnsi`: emits `\r\x1b[2K` + spinner + Unicode progress bar for active stages,
    ///   collapsing `Done` into a single green summary line (e.g. `✓ Built 12/12 (9 cached, 0.42s)`).
    /// - `PlainLines`: emits clean, ANSI-free milestone lines.
    /// - `QuietJson`: always returns `None`.
    pub fn render_line(&self, stage: &ProgressStage) -> Option<String> {
        match self.mode {
            ProgressMode::QuietJson => None,
            ProgressMode::TtyAnsi => Some(render_tty_ansi_line(stage)),
            ProgressMode::PlainLines => Some(render_plain_line(stage)),
        }
    }

    /// Finalize a build action using [`process_build_action_logs`].
    ///
    /// On success, suppresses noisy stdout/stderr (when `policy.quiet_on_success` is
    /// enabled) and returns a single crisp summary line (or empty string in
    /// [`ProgressMode::QuietJson`]). On failure, renders a bounded tail, the
    /// persisted log path (when configured), and a `mantle log` hint.
    pub fn finish_with_build_logs(
        &self,
        outcome: &BuildActionOutcome,
        policy: &QuietBuildLogPolicy,
        color: bool,
    ) -> Result<String, RunError> {
        let processed = process_build_action_logs(outcome, policy)?;
        let elapsed = format_duration_ms(processed.duration_ms);

        if processed.succeeded {
            if self.mode == ProgressMode::QuietJson {
                return Ok(String::new());
            }
            let check = if color { "\x1b[32m✓\x1b[0m" } else { "✓" };
            let mut out = format!("{check} {} ({elapsed})", processed.action_name);
            if !processed.suppressed && !processed.rendered_diagnostic.is_empty() {
                out.push('\n');
                out.push_str(processed.rendered_diagnostic.trim_end());
            }
            return Ok(out);
        }

        let cross = if color { "\x1b[31m✗\x1b[0m" } else { "✗" };
        let hint_label = if color { "\x1b[33mhint:\x1b[0m" } else { "hint:" };
        let mut out = String::new();
        out.push_str(&format!(
            "{cross} Build failed: {} (exit {}, {elapsed})\n",
            processed.action_name, processed.exit_code
        ));
        if !processed.rendered_diagnostic.is_empty() {
            out.push_str(processed.rendered_diagnostic.trim_end());
            out.push('\n');
        }
        if let Some(ref path) = processed.log_path
            && !processed.rendered_diagnostic.contains(&path.display().to_string())
        {
            out.push_str(&format!("full log: {}\n", path.display()));
        }
        out.push_str(&format!(
            "{hint_label} run `mantle log {}` to inspect the complete build log",
            processed.action_name
        ));
        Ok(out)
    }
}

fn render_tty_ansi_line(stage: &ProgressStage) -> String {
    const CLEAR: &str = "\r\x1b[2K";
    match stage {
        ProgressStage::Hydrating {
            paths_done,
            paths_total,
        } => {
            let spin = spinner_for(*paths_done);
            let bar = render_bar(*paths_done as u64, *paths_total as u64);
            format!(
                "{CLEAR}\x1b[36m{spin}\x1b[0m {bar} Hydrating {paths_done}/{paths_total} paths"
            )
        }
        ProgressStage::Downloading {
            bytes_done,
            bytes_total,
            active_item,
        } => {
            let spin = spinner_for((*bytes_done / 4096) as usize);
            let bar = render_bar(*bytes_done, *bytes_total);
            let done_s = format_bytes(*bytes_done);
            let total_s = format_bytes(*bytes_total);
            let item = truncate_label(active_item, MAX_ACTIVE_ITEM_CHARS);
            if item.is_empty() {
                format!("{CLEAR}\x1b[36m{spin}\x1b[0m {bar} Downloading {done_s}/{total_s}")
            } else {
                format!(
                    "{CLEAR}\x1b[36m{spin}\x1b[0m {bar} Downloading {done_s}/{total_s} · {item}"
                )
            }
        }
        ProgressStage::Building {
            done,
            total,
            current_name,
        } => {
            let spin = spinner_for(*done);
            let bar = render_bar(*done as u64, *total as u64);
            let name = truncate_label(current_name, MAX_ACTIVE_ITEM_CHARS);
            if name.is_empty() {
                format!("{CLEAR}\x1b[36m{spin}\x1b[0m {bar} Building {done}/{total}")
            } else {
                format!("{CLEAR}\x1b[36m{spin}\x1b[0m {bar} Building {done}/{total} · {name}")
            }
        }
        ProgressStage::Quorum {
            agreed,
            required,
            peers,
        } => {
            let spin = spinner_for(*agreed);
            let bar = render_bar(*agreed as u64, *required as u64);
            format!(
                "{CLEAR}\x1b[35m{spin}\x1b[0m {bar} Quorum {agreed}/{required} agreed ({peers} peers)"
            )
        }
        ProgressStage::Done {
            elapsed_ms,
            cache_hits,
            total,
            summary,
        } => {
            let body = format_done_summary(*elapsed_ms, *cache_hits, *total, summary);
            format!("{CLEAR}\x1b[32m✓\x1b[0m {body}")
        }
        ProgressStage::Failed {
            elapsed_ms,
            summary,
            log_path,
        } => {
            let elapsed = format_duration_ms(*elapsed_ms);
            let label = if summary.trim().is_empty() {
                "Build failed"
            } else {
                summary.trim()
            };
            match log_path {
                Some(path) => format!(
                    "{CLEAR}\x1b[31m✗\x1b[0m {label} ({elapsed}) · log: {}",
                    path.display()
                ),
                None => format!("{CLEAR}\x1b[31m✗\x1b[0m {label} ({elapsed})"),
            }
        }
    }
}

fn render_plain_line(stage: &ProgressStage) -> String {
    match stage {
        ProgressStage::Hydrating {
            paths_done,
            paths_total,
        } => format!("[hydrating] {paths_done}/{paths_total} paths"),
        ProgressStage::Downloading {
            bytes_done,
            bytes_total,
            active_item,
        } => {
            let done_s = format_bytes(*bytes_done);
            let total_s = format_bytes(*bytes_total);
            let item = truncate_label(active_item, MAX_ACTIVE_ITEM_CHARS);
            if item.is_empty() {
                format!("[downloading] {done_s}/{total_s}")
            } else {
                format!("[downloading] {done_s}/{total_s} {item}")
            }
        }
        ProgressStage::Building {
            done,
            total,
            current_name,
        } => {
            let name = truncate_label(current_name, MAX_ACTIVE_ITEM_CHARS);
            if name.is_empty() {
                format!("[building] {done}/{total}")
            } else {
                format!("[building] {done}/{total} {name}")
            }
        }
        ProgressStage::Quorum {
            agreed,
            required,
            peers,
        } => format!("[quorum] {agreed}/{required} agreed ({peers} peers)"),
        ProgressStage::Done {
            elapsed_ms,
            cache_hits,
            total,
            summary,
        } => {
            let body = format_done_summary(*elapsed_ms, *cache_hits, *total, summary);
            format!("✓ {body}")
        }
        ProgressStage::Failed {
            elapsed_ms,
            summary,
            log_path,
        } => {
            let elapsed = format_duration_ms(*elapsed_ms);
            let label = if summary.trim().is_empty() {
                "Build failed"
            } else {
                summary.trim()
            };
            match log_path {
                Some(path) => format!("✗ {label} ({elapsed}) [log: {}]", path.display()),
                None => format!("✗ {label} ({elapsed})"),
            }
        }
    }
}

fn format_done_summary(elapsed_ms: u64, cache_hits: usize, total: usize, summary: &str) -> String {
    let elapsed = format_duration_ms(elapsed_ms);
    let label = summary.trim();
    let verb = if label.is_empty() { "Built" } else { label };
    if total == 0 {
        return format!("{verb} ({elapsed})");
    }
    if cache_hits > 0 {
        format!("{verb} {total}/{total} ({cache_hits} cached, {elapsed})")
    } else {
        format!("{verb} {total}/{total} ({elapsed})")
    }
}

fn spinner_for(step: usize) -> char {
    SPINNER_FRAMES[step % SPINNER_FRAMES.len()]
}

fn render_bar(done: u64, total: u64) -> String {
    let pct: u64 = done
        .min(total)
        .saturating_mul(100)
        .checked_div(total)
        .unwrap_or(0);
    let filled = ((pct as usize).saturating_mul(PROGRESS_BAR_WIDTH)) / 100;
    let empty = PROGRESS_BAR_WIDTH.saturating_sub(filled);
    let mut bar = String::with_capacity(PROGRESS_BAR_WIDTH * 3 + 8);
    bar.push('[');
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in 0..empty {
        bar.push('░');
    }
    bar.push_str(&format!("] {pct:>3}%"));
    bar
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        let hundredths = ms / 10;
        format!("0.{hundredths:02}s")
    } else if ms < 60_000 {
        let secs = ms / 1000;
        let hundredths = (ms % 1000) / 10;
        format!("{secs}.{hundredths:02}s")
    } else {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1000;
        format!("{mins}m{secs:02}s")
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        let whole = bytes / GIB;
        let tenths = ((bytes % GIB) * 10) / GIB;
        format!("{whole}.{tenths} GiB")
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let tenths = ((bytes % MIB) * 10) / MIB;
        format!("{whole}.{tenths} MiB")
    } else if bytes >= KIB {
        let whole = bytes / KIB;
        let tenths = ((bytes % KIB) * 10) / KIB;
        format!("{whole}.{tenths} KiB")
    } else {
        format!("{bytes} B")
    }
}

fn truncate_label(label: &str, max_chars: usize) -> String {
    let trimmed = label.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Pillar #6: Actionable Human Diagnostics
// ---------------------------------------------------------------------------

/// Structured, actionable human diagnostic produced by [`diagnose_run_error`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiagnosticHint {
    pub code: &'static str,
    pub title: String,
    pub detail: String,
    pub suggestions: Vec<String>,
}

/// Classify a [`RunError`] into a concrete [`DiagnosticHint`] with copy-pasteable
/// 1-line auto-fixes.
///
/// When a command/binary-not-found error is recognized, queries the local
/// `nix-index` database (`index_path` or default cache path) and suggests
/// `mantle try <attr>` for matching providers.
pub fn diagnose_run_error(err: &RunError, index_path: Option<&Path>) -> DiagnosticHint {
    let raw = err.message();
    let detail = clean_error_detail(raw);
    let lower = detail.to_ascii_lowercase();

    // 1. Fixed-output derivation / hash mismatch
    if is_hash_mismatch(&lower) {
        return DiagnosticHint {
            code: "MANTLE_HASH_MISMATCH",
            title: "Hash mismatch in fixed-output derivation".to_string(),
            detail,
            suggestions: vec![
                "mantle build --fix-hashes".to_string(),
                "mantle build --fix-hashes --dry-run".to_string(),
            ],
        };
    }

    // 2. Distributed build quorum mismatch
    if is_quorum_mismatch(raw, &lower) {
        return DiagnosticHint {
            code: "MANTLE_QUORUM_MISMATCH",
            title: "Distributed build quorum rejected output".to_string(),
            detail,
            suggestions: vec![
                "mantle store sandbox-hash --json".to_string(),
                "mantle remote pool status --json".to_string(),
            ],
        };
    }

    // 3. FUSE 3 mount errors
    if is_fuse_mount_error(&lower) {
        let mount_dir = extract_mount_path(&detail).unwrap_or_else(|| "<dir>".to_string());
        return DiagnosticHint {
            code: "MANTLE_FUSE_MOUNT",
            title: "FUSE 3 mount failed or disconnected".to_string(),
            detail,
            suggestions: vec![
                format!("fusermount3 -uz {mount_dir}"),
                "ls -l /dev/fuse".to_string(),
            ],
        };
    }

    // 4. Missing nix-index / omnibin index database
    if is_missing_nix_index(&lower) {
        return DiagnosticHint {
            code: "MANTLE_NIX_INDEX_MISSING",
            title: "Local nix-index database is missing".to_string(),
            detail,
            suggestions: vec![
                "mantle nix-index build".to_string(),
                "mantle setup --apply".to_string(),
            ],
        };
    }

    // 5. Command / binary not found (with live nix-index lookup)
    if is_command_not_found(&lower) {
        let suggestions = suggest_packages_for_missing_command(&detail, index_path);
        return DiagnosticHint {
            code: "MANTLE_COMMAND_NOT_FOUND",
            title: "Command or binary not found".to_string(),
            detail,
            suggestions,
        };
    }

    // 6. Nix daemon socket / flake eval friction
    if is_nix_daemon_or_flake_error(&lower) {
        return DiagnosticHint {
            code: "MANTLE_NIX_DAEMON_FLAKE",
            title: "Nix daemon or flake evaluation friction".to_string(),
            detail,
            suggestions: vec![
                "mantle migrate-flake".to_string(),
                "mantle setup --apply --nix-daemon".to_string(),
            ],
        };
    }

    // 7. Read-only /nix/store or permission denied
    if is_readonly_store_error(&lower) {
        let explained = format!(
            "{detail}. Mantle uses a zero-sudo user-store overlay (~/.local/share/mantle/user-store) when /nix/store is read-only"
        );
        return DiagnosticHint {
            code: "MANTLE_STORE_READONLY",
            title: "/nix/store is read-only or not writable".to_string(),
            detail: explained,
            suggestions: vec!["mantle status".to_string(), "mantle doctor".to_string()],
        };
    }

    // 8. Clean human fallback (never raw Debug dumps)
    match err {
        RunError::Eval(_) => DiagnosticHint {
            code: "MANTLE_EVAL_ERROR",
            title: "Manifest evaluation failed".to_string(),
            detail,
            suggestions: vec!["mantle doctor".to_string()],
        },
        RunError::Build(_) => DiagnosticHint {
            code: "MANTLE_BUILD_ERROR",
            title: "Build action failed".to_string(),
            detail,
            suggestions: vec!["mantle log".to_string()],
        },
        RunError::UnmetWorkerDemand { .. } => DiagnosticHint {
            code: "MANTLE_WORKER_DEMAND",
            title: "No remote worker satisfied build requirements".to_string(),
            detail,
            suggestions: vec!["mantle remote pool status --json".to_string()],
        },
        RunError::Internal(_) => DiagnosticHint {
            code: "MANTLE_INTERNAL_ERROR",
            title: "Mantle command failed".to_string(),
            detail,
            suggestions: vec!["mantle doctor".to_string()],
        },
        RunError::Reported(code) => DiagnosticHint {
            code: "MANTLE_REPORTED_ERROR",
            title: format!("Command exited with status {code}"),
            detail: if detail.is_empty() {
                "See structured output above for details.".to_string()
            } else {
                detail
            },
            suggestions: Vec::new(),
        },
    }
}

/// Render a [`DiagnosticHint`] for human terminal output.
///
/// Format:
/// ```text
/// error[CODE]: title
///   detail
///   fix: -> <command>
/// ```
pub fn render_diagnostic(diag: &DiagnosticHint, color: bool) -> String {
    let mut out = String::new();
    if color {
        out.push_str(&format!(
            "\x1b[1;31merror[{}]\x1b[0m: \x1b[1m{}\x1b[0m",
            diag.code, diag.title
        ));
    } else {
        out.push_str(&format!("error[{}]: {}", diag.code, diag.title));
    }
    if !diag.detail.is_empty() {
        out.push_str(&format!("\n  {}", diag.detail));
    }
    for suggestion in &diag.suggestions {
        if color {
            out.push_str(&format!("\n  \x1b[32mfix:\x1b[0m -> {suggestion}"));
        } else {
            out.push_str(&format!("\n  fix: -> {suggestion}"));
        }
    }
    out
}

fn is_hash_mismatch(lower: &str) -> bool {
    let has_got_expected = lower.contains("got:")
        && (lower.contains("expected:")
            || lower.contains("specified:")
            || lower.contains("wanted:"));
    let has_algo_mismatch = (lower.contains("sha256")
        || lower.contains("sha512")
        || lower.contains("blake3"))
        && lower.contains("mismatch");
    has_got_expected || has_algo_mismatch || lower.contains("hash mismatch")
}

fn is_quorum_mismatch(raw: &str, lower: &str) -> bool {
    raw.contains("OUTPUT_REJECTED")
        || lower.contains("output_rejected")
        || (lower.contains("quorum")
            && (lower.contains("mismatch")
                || lower.contains("reject")
                || lower.contains("disagree")
                || lower.contains("diverg")
                || lower.contains("failed")
                || lower.contains("not met")))
}

fn is_fuse_mount_error(lower: &str) -> bool {
    lower.contains("/dev/fuse")
        || lower.contains("fusermount3")
        || lower.contains("fusermount")
        || lower.contains("transport endpoint")
        || (lower.contains("fuse") && lower.contains("mount"))
}

fn is_missing_nix_index(lower: &str) -> bool {
    let mentions_index = lower.contains("omnibin index")
        || lower.contains("nix-index")
        || lower.contains("nix_index");
    let mentions_missing = lower.contains("no such file")
        || lower.contains("not found")
        || lower.contains("missing")
        || lower.contains("does not exist")
        || lower.contains("unavailable")
        || lower.contains("failed to open")
        || lower.contains("failed to read");
    mentions_index && mentions_missing
}

fn is_command_not_found(lower: &str) -> bool {
    lower.contains("command not found")
        || lower.contains("binary not found")
        || lower.contains("executable not found")
        || lower.contains("program not found")
        || lower.contains("no such binary")
        || lower.contains("not found in path")
}

fn is_nix_daemon_or_flake_error(lower: &str) -> bool {
    lower.contains("daemon-socket")
        || lower.contains("nix-daemon")
        || lower.contains("flake.nix")
        || (lower.contains("experimental-features") && lower.contains("flake"))
        || (lower.contains("cannot connect to socket") && lower.contains("nix"))
}

fn is_readonly_store_error(lower: &str) -> bool {
    let mentions_store = lower.contains("/nix/store");
    let mentions_ro = lower.contains("read-only")
        || lower.contains("readonly")
        || lower.contains("permission denied")
        || lower.contains("erofs")
        || lower.contains("eacces")
        || lower.contains("not writable");
    mentions_store && mentions_ro
}

fn clean_error_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for line in trimmed.lines() {
        let cleaned = line.trim();
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join(" | ")
}

fn extract_mount_path(detail: &str) -> Option<String> {
    for token in detail.split_whitespace() {
        let candidate = token.trim_matches(|c: char| {
            matches!(c, '\'' | '"' | '`' | ',' | ';' | ':' | '(' | ')' | '.')
        });
        if candidate.starts_with('/') && candidate != "/dev/fuse" {
            return Some(candidate.to_string());
        }
    }
    None
}

fn extract_missing_binary_name(detail: &str) -> Option<String> {
    let lower = detail.to_ascii_lowercase();
    for marker in [
        "command not found:",
        "binary not found:",
        "executable not found:",
        "program not found:",
        "no such binary:",
    ] {
        if let Some(idx) = lower.find(marker) {
            let after = &detail[idx + marker.len()..];
            if let Some(name) = first_command_token(after) {
                return Some(name);
            }
        }
    }

    for marker in [
        "command not found",
        "binary not found",
        "executable not found",
        "program not found",
        "not found in path",
    ] {
        if let Some(idx) = lower.find(marker) {
            let before = detail[..idx].trim_end_matches(|c: char| {
                c.is_whitespace() || matches!(c, ':' | '-' | '—')
            });
            if let Some(token) = before.split_whitespace().last() {
                let candidate = clean_binary_token(token);
                if is_plausible_binary_name(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    for quote in ['\'', '"', '`'] {
        let mut parts = detail.split(quote);
        let _prefix = parts.next();
        if let Some(quoted) = parts.next() {
            let candidate = clean_binary_token(quoted);
            if is_plausible_binary_name(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn first_command_token(text: &str) -> Option<String> {
    for raw_token in text.split_whitespace() {
        let candidate = clean_binary_token(raw_token);
        if is_plausible_binary_name(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn clean_binary_token(raw: &str) -> String {
    raw.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '.'
        )
    })
    .to_string()
}

fn is_plausible_binary_name(candidate: &str) -> bool {
    if candidate.is_empty() || candidate.len() > 64 {
        return false;
    }
    let lowered = candidate.to_ascii_lowercase();
    if matches!(
        lowered.as_str(),
        "command" | "binary" | "executable" | "program" | "error" | "failed" | "missing" | "the"
    ) {
        return false;
    }
    candidate
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

fn suggest_packages_for_missing_command(detail: &str, index_path: Option<&Path>) -> Vec<String> {
    let Some(binary) = extract_missing_binary_name(detail) else {
        return vec![
            "mantle search <binary>".to_string(),
            "mantle nix-index build".to_string(),
        ];
    };

    let system = current_nix_system();
    let mut suggestions = Vec::new();
    let mut seen = BTreeSet::new();

    if let Ok(matches) = lookup_binary_in_nix_index(&binary, system, index_path) {
        for item in matches {
            if seen.insert(item.attr.clone()) {
                suggestions.push(format!("mantle try {}", item.attr));
                if suggestions.len() >= MAX_DIAGNOSTIC_SUGGESTIONS {
                    break;
                }
            }
        }
    }

    if suggestions.is_empty() {
        suggestions.push(format!("mantle search {binary}"));
        suggestions.push("mantle nix-index build".to_string());
    }
    suggestions
}

fn current_nix_system() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-linux",
        ("aarch64", "linux") => "aarch64-linux",
        ("aarch64", "macos") => "aarch64-darwin",
        ("x86_64", "macos") => "x86_64-darwin",
        _ => "x86_64-linux",
    }
}

// ---------------------------------------------------------------------------
// Pillar #7: Dynamic Shell Completions
// ---------------------------------------------------------------------------

/// Shells supported by `mantle completions <shell>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SupportedCompletionShell {
    Fish,
    Zsh,
    Bash,
    Nushell,
}

/// Parse a shell identifier (`fish`, `zsh`, `bash`, `nu`, `nushell`) into
/// [`SupportedCompletionShell`].
pub fn parse_completion_shell(s: &str) -> Result<SupportedCompletionShell, RunError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "fish" => Ok(SupportedCompletionShell::Fish),
        "zsh" => Ok(SupportedCompletionShell::Zsh),
        "bash" => Ok(SupportedCompletionShell::Bash),
        "nu" | "nushell" => Ok(SupportedCompletionShell::Nushell),
        other => Err(RunError::Eval(format!(
            "unsupported completion shell '{other}' (expected one of: fish, zsh, bash, nu)"
        ))),
    }
}

/// Render an idiomatic, syntactically valid completion script for `shell`
/// covering all grouped everyday commands and dynamic `mantle _complete` hooks.
pub fn render_shell_completions(shell: SupportedCompletionShell) -> String {
    match shell {
        SupportedCompletionShell::Fish => render_fish_completions(),
        SupportedCompletionShell::Zsh => render_zsh_completions(),
        SupportedCompletionShell::Bash => render_bash_completions(),
        SupportedCompletionShell::Nushell => render_nushell_completions(),
    }
}

/// Fast dynamic completion backend for `mantle _complete <kind> [prefix]`.
///
/// Supported kinds:
/// - `"packages"` / `"binaries"`: sorted, bounded prefix completion from the
///   canonical `nix-index` JSON file (`index_path` or default cache path).
/// - `"devshells"`: scans `mantle.ncl` / `crunch.ncl` in `cwd` for `devShells`
///   attribute keys matching `prefix`.
/// - `"subcommands"`: returns curated everyday subcommands matching `prefix`.
pub fn complete_dynamic(
    kind: &str,
    prefix: &str,
    cwd: &Path,
    index_path: Option<&Path>,
    limit: usize,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    match kind.trim().to_ascii_lowercase().as_str() {
        "packages" => complete_from_nix_index(prefix, index_path, limit, false),
        "binaries" => complete_from_nix_index(prefix, index_path, limit, true),
        "devshells" => complete_devshells_from_cwd(cwd, prefix, limit),
        "subcommands" => complete_subcommands(prefix, limit),
        _ => Vec::new(),
    }
}

fn complete_subcommands(prefix: &str, limit: usize) -> Vec<String> {
    let mut matches: Vec<String> = EVERYDAY_SUBCOMMANDS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| name.starts_with(prefix))
        .map(str::to_string)
        .collect();
    matches.sort();
    matches.truncate(limit);
    matches
}

fn complete_from_nix_index(
    prefix: &str,
    index_path: Option<&Path>,
    limit: usize,
    binaries_only: bool,
) -> Vec<String> {
    let resolved = match index_path {
        Some(path) => Some(path.to_path_buf()),
        None => default_nix_index_path(current_nix_system()),
    };
    let Some(path) = resolved.filter(|p| p.is_file()) else {
        return Vec::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut results = BTreeSet::new();

    for line_res in reader.lines().take(MAX_INDEX_SCAN_LINES) {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim().trim_end_matches(',');
        if !trimmed.starts_with('[') {
            continue;
        }
        let Ok((binary, attr)) = parse_index_tuple_line(trimmed) else {
            continue;
        };
        let candidate = if binaries_only { binary } else { attr };
        if candidate.starts_with(prefix) {
            results.insert(candidate);
        }
    }

    results.into_iter().take(limit).collect()
}

fn parse_index_tuple_line(trimmed: &str) -> Result<(String, String), ()> {
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| ())?;
    let arr = value.as_array().ok_or(())?;
    let binary = arr.first().and_then(|v| v.as_str()).ok_or(())?;
    let attr = arr.get(1).and_then(|v| v.as_str()).ok_or(())?;
    Ok((binary.to_string(), attr.to_string()))
}

fn complete_devshells_from_cwd(cwd: &Path, prefix: &str, limit: usize) -> Vec<String> {
    let mut keys = BTreeSet::new();
    for filename in ["mantle.ncl", "crunch.ncl"] {
        let candidate = cwd.join(filename);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&candidate) else {
            continue;
        };
        for key in extract_devshell_keys_from_nickel(&contents) {
            if key.starts_with(prefix) {
                keys.insert(key);
            }
        }
    }
    keys.into_iter().take(limit).collect()
}

/// Extract top-level attribute keys inside `devShells = { ... }` (or `dev_shells = { ... }`)
/// blocks from a Nickel manifest without requiring full Nickel evaluation.
fn extract_devshell_keys_from_nickel(source: &str) -> Vec<String> {
    let cleaned = strip_nickel_line_comments(source);
    let mut keys = BTreeSet::new();

    for anchor in ["devShells", "dev_shells"] {
        let mut search_offset = 0usize;
        while let Some(rel_idx) = cleaned[search_offset..].find(anchor) {
            let idx = search_offset + rel_idx;
            search_offset = idx + anchor.len();

            // Ensure anchor is a standalone identifier.
            let prev_ok = idx == 0
                || !is_nickel_ident_char(cleaned[..idx].chars().next_back().unwrap_or(' '));
            let after = &cleaned[idx + anchor.len()..];
            let next_ok = after
                .chars()
                .next()
                .map(|c| !is_nickel_ident_char(c))
                .unwrap_or(true);
            if !prev_ok || !next_ok {
                continue;
            }

            let trimmed_after = after.trim_start();
            let Some(after_eq) = trimmed_after.strip_prefix('=') else {
                continue;
            };
            let trimmed_block = after_eq.trim_start();
            let Some(block_inner) = trimmed_block.strip_prefix('{') else {
                continue;
            };
            extract_top_level_record_keys(block_inner, &mut keys);
        }
    }

    keys.into_iter().collect()
}

fn strip_nickel_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        let mut in_string = false;
        let mut escaped = false;
        for ch in line.chars() {
            if in_string {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
            } else if ch == '"' {
                in_string = true;
                out.push(ch);
            } else if ch == '#' {
                break;
            } else {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

fn extract_top_level_record_keys(block_after_open_brace: &str, out: &mut BTreeSet<String>) {
    let mut depth: usize = 1;
    let mut in_string = false;
    let mut escaped = false;
    let mut current_stmt = String::new();

    for ch in block_after_open_brace.chars() {
        if in_string {
            if depth == 1 {
                current_stmt.push(ch);
            }
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => {
                in_string = true;
                if depth == 1 {
                    current_stmt.push(ch);
                }
            }
            '{' => {
                if depth == 1 {
                    maybe_record_lhs_key(&current_stmt, out);
                    current_stmt.clear();
                }
                depth += 1;
            }
            '}' => {
                if depth == 1 {
                    maybe_record_lhs_key(&current_stmt, out);
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            ',' | '\n' if depth == 1 => {
                maybe_record_lhs_key(&current_stmt, out);
                current_stmt.clear();
            }
            _ => {
                if depth == 1 {
                    current_stmt.push(ch);
                }
            }
        }
    }
}

fn maybe_record_lhs_key(stmt: &str, out: &mut BTreeSet<String>) {
    let Some((lhs, _rhs)) = stmt.split_once('=') else {
        return;
    };
    let lhs = lhs.trim();
    if lhs.is_empty() {
        return;
    }
    // Strip optional Nickel metadata annotations like `foo | doc "..."`
    let lhs = lhs.split('|').next().unwrap_or(lhs).trim();
    // Handle nested path syntax like `x86_64-linux.default` -> take final key segment,
    // or top-level `default = ...` -> `"default"`.
    let segment = lhs.rsplit('.').next().unwrap_or(lhs).trim();
    let key = segment.trim_matches('"').trim_matches('\'');
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        out.insert(key.to_string());
    }
}

fn is_nickel_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn render_fish_completions() -> String {
    let mut out = String::new();
    out.push_str("# Mantle dynamic completions for Fish shell\n");
    out.push_str("# Install: mantle completions fish > ~/.config/fish/completions/mantle.fish\n\n");
    out.push_str("function __mantle_complete_packages\n");
    out.push_str("    mantle _complete packages (commandline -ct) 2>/dev/null\n");
    out.push_str("end\n\n");
    out.push_str("function __mantle_complete_devshells\n");
    out.push_str("    mantle _complete devshells (commandline -ct) 2>/dev/null\n");
    out.push_str("end\n\n");

    for (cmd, desc) in EVERYDAY_SUBCOMMANDS {
        let escaped_desc = desc.replace('\'', "\\'");
        out.push_str(&format!(
            "complete -c mantle -n '__fish_use_subcommand' -f -a '{cmd}' -d '{escaped_desc}'\n"
        ));
    }
    out.push('\n');
    out.push_str("complete -c mantle -n '__fish_seen_subcommand_from try x search add' -f -a '(__mantle_complete_packages)'\n");
    out.push_str("complete -c mantle -n '__fish_seen_subcommand_from shell build' -f -a '(__mantle_complete_devshells)'\n");
    out.push_str("complete -c mantle -n '__fish_seen_subcommand_from completions' -f -a 'fish zsh bash nu'\n");
    out
}

fn render_zsh_completions() -> String {
    let mut out = String::new();
    out.push_str("#compdef mantle\n");
    out.push_str("# Mantle dynamic completions for Zsh\n");
    out.push_str("# Install: mantle completions zsh > \"${fpath[1]}/_mantle\"\n\n");
    out.push_str("_mantle_dynamic() {\n");
    out.push_str("  local kind=\"$1\"\n");
    out.push_str("  local -a matches\n");
    out.push_str("  matches=(${(f)\"$(mantle _complete \"$kind\" \"${PREFIX}\" 2>/dev/null)\"})\n");
    out.push_str("  compadd -a matches\n");
    out.push_str("}\n\n");
    out.push_str("_mantle() {\n");
    out.push_str("  local -a commands\n");
    out.push_str("  commands=(\n");
    for (cmd, desc) in EVERYDAY_SUBCOMMANDS {
        let escaped_desc = desc.replace('\'', "'\\''");
        out.push_str(&format!("    '{cmd}:{escaped_desc}'\n"));
    }
    out.push_str("  )\n\n");
    out.push_str("  if (( CURRENT == 2 )); then\n");
    out.push_str("    _describe -t commands 'mantle command' commands\n");
    out.push_str("    return\n");
    out.push_str("  fi\n\n");
    out.push_str("  case \"${words[2]}\" in\n");
    out.push_str("    try|x|search|add)\n");
    out.push_str("      _mantle_dynamic packages\n");
    out.push_str("      ;;\n");
    out.push_str("    shell|build)\n");
    out.push_str("      _mantle_dynamic devshells\n");
    out.push_str("      ;;\n");
    out.push_str("    completions)\n");
    out.push_str("      compadd -- fish zsh bash nu\n");
    out.push_str("      ;;\n");
    out.push_str("  esac\n");
    out.push_str("}\n\n");
    out.push_str("compdef _mantle mantle\n");
    out
}

fn render_bash_completions() -> String {
    let subcommands: Vec<&str> = EVERYDAY_SUBCOMMANDS.iter().map(|(c, _)| *c).collect();
    let joined = subcommands.join(" ");
    let mut out = String::new();
    out.push_str("# Mantle dynamic completions for Bash\n");
    out.push_str("# Install: eval \"$(mantle completions bash)\"\n\n");
    out.push_str("_mantle_completions() {\n");
    out.push_str("  local cur prev cmd\n");
    out.push_str("  cur=\"${COMP_WORDS[COMP_CWORD]}\"\n");
    out.push_str("  prev=\"${COMP_WORDS[COMP_CWORD-1]}\"\n");
    out.push_str("  cmd=\"${COMP_WORDS[1]}\"\n\n");
    out.push_str("  if [[ ${COMP_CWORD} -eq 1 ]]; then\n");
    out.push_str(&format!(
        "    COMPREPLY=( $(compgen -W \"{joined}\" -- \"${{cur}}\") )\n"
    ));
    out.push_str("    return 0\n");
    out.push_str("  fi\n\n");
    out.push_str("  case \"${cmd}\" in\n");
    out.push_str("    try|x|search|add)\n");
    out.push_str(
        "      COMPREPLY=( $(compgen -W \"$(mantle _complete packages \"${cur}\" 2>/dev/null)\" -- \"${cur}\") )\n",
    );
    out.push_str("      ;;\n");
    out.push_str("    shell|build)\n");
    out.push_str(
        "      COMPREPLY=( $(compgen -W \"$(mantle _complete devshells \"${cur}\" 2>/dev/null)\" -- \"${cur}\") )\n",
    );
    out.push_str("      ;;\n");
    out.push_str("    completions)\n");
    out.push_str("      COMPREPLY=( $(compgen -W \"fish zsh bash nu\" -- \"${cur}\") )\n");
    out.push_str("      ;;\n");
    out.push_str("  esac\n");
    out.push_str("  return 0\n");
    out.push_str("}\n\n");
    out.push_str("complete -F _mantle_completions mantle\n");
    out
}

fn render_nushell_completions() -> String {
    let mut out = String::new();
    out.push_str("# Mantle dynamic completions for Nushell\n");
    out.push_str("# Install: mantle completions nu | save -f ~/.config/nushell/completions/mantle.nu\n\n");
    out.push_str("def \"nu-complete mantle subcommands\" [context: string] {\n");
    out.push_str("  [\n");
    for (cmd, desc) in EVERYDAY_SUBCOMMANDS {
        let escaped_desc = desc.replace('"', "\\\"");
        out.push_str(&format!(
            "    {{ value: \"{cmd}\", description: \"{escaped_desc}\" }}\n"
        ));
    }
    out.push_str("  ]\n");
    out.push_str("}\n\n");
    out.push_str("def \"nu-complete mantle packages\" [context: string] {\n");
    out.push_str("  let prefix = ($context | split row \" \" | last)\n");
    out.push_str("  ^mantle _complete packages $prefix | lines\n");
    out.push_str("}\n\n");
    out.push_str("def \"nu-complete mantle devshells\" [context: string] {\n");
    out.push_str("  let prefix = ($context | split row \" \" | last)\n");
    out.push_str("  ^mantle _complete devshells $prefix | lines\n");
    out.push_str("}\n\n");
    out.push_str("def \"nu-complete mantle shells\" [] {\n");
    out.push_str("  [\"fish\" \"zsh\" \"bash\" \"nu\"]\n");
    out.push_str("}\n\n");
    out.push_str("export extern \"mantle\" [\n");
    out.push_str("  command?: string@\"nu-complete mantle subcommands\"\n");
    out.push_str("]\n\n");
    for cmd in ["try", "x", "search", "add"] {
        out.push_str(&format!("export extern \"mantle {cmd}\" [\n"));
        out.push_str("  package?: string@\"nu-complete mantle packages\"\n");
        out.push_str("]\n\n");
    }
    for cmd in ["shell", "build"] {
        out.push_str(&format!("export extern \"mantle {cmd}\" [\n"));
        out.push_str("  target?: string@\"nu-complete mantle devshells\"\n");
        out.push_str("]\n\n");
    }
    out.push_str("export extern \"mantle completions\" [\n");
    out.push_str("  shell: string@\"nu-complete mantle shells\"\n");
    out.push_str("]\n");
    out
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    // -- Pillar #5: Progress Renderer tests --

    #[test]
    fn progress_tty_ansi_renders_bars_and_done_summary() {
        let renderer = ProgressRenderer::new(ProgressMode::TtyAnsi);

        let hyd = renderer
            .render_line(&ProgressStage::Hydrating {
                paths_done: 5,
                paths_total: 10,
            })
            .expect("tty renders hydrating");
        assert!(hyd.starts_with("\r\x1b[2K"));
        assert!(hyd.contains("50%"));
        assert!(hyd.contains("Hydrating 5/10"));

        let dl = renderer
            .render_line(&ProgressStage::Downloading {
                bytes_done: 2 * 1024 * 1024,
                bytes_total: 4 * 1024 * 1024,
                active_item: "ripgrep-14.1.1.nar.zst".to_string(),
            })
            .expect("tty renders downloading");
        assert!(dl.starts_with("\r\x1b[2K"));
        assert!(dl.contains("2.0 MiB/4.0 MiB"));
        assert!(dl.contains("ripgrep-14.1.1.nar.zst"));

        let bld = renderer
            .render_line(&ProgressStage::Building {
                done: 3,
                total: 12,
                current_name: "hello-2.12".to_string(),
            })
            .expect("tty renders building");
        assert!(bld.contains("Building 3/12"));
        assert!(bld.contains("hello-2.12"));

        let quorum = renderer
            .render_line(&ProgressStage::Quorum {
                agreed: 2,
                required: 3,
                peers: 4,
            })
            .expect("tty renders quorum");
        assert!(quorum.contains("Quorum 2/3 agreed (4 peers)"));

        let done = renderer
            .render_line(&ProgressStage::Done {
                elapsed_ms: 420,
                cache_hits: 9,
                total: 12,
                summary: "Built".to_string(),
            })
            .expect("tty renders done");
        assert!(done.contains("\x1b[32m✓\x1b[0m"));
        assert!(done.contains("Built 12/12 (9 cached, 0.42s)"));

        let failed = renderer
            .render_line(&ProgressStage::Failed {
                elapsed_ms: 1500,
                summary: "cargo build failed".to_string(),
                log_path: Some(PathBuf::from("/tmp/build.log")),
            })
            .expect("tty renders failed");
        assert!(failed.contains("\x1b[31m✗\x1b[0m"));
        assert!(failed.contains("cargo build failed (1.50s)"));
        assert!(failed.contains("/tmp/build.log"));
    }

    #[test]
    fn progress_plain_lines_has_no_ansi_escapes() {
        let renderer = ProgressRenderer::new(ProgressMode::PlainLines);
        let stages = [
            ProgressStage::Hydrating {
                paths_done: 2,
                paths_total: 8,
            },
            ProgressStage::Downloading {
                bytes_done: 512,
                bytes_total: 1024,
                active_item: "foo.nar".to_string(),
            },
            ProgressStage::Building {
                done: 1,
                total: 4,
                current_name: "pkg".to_string(),
            },
            ProgressStage::Quorum {
                agreed: 2,
                required: 2,
                peers: 3,
            },
            ProgressStage::Done {
                elapsed_ms: 420,
                cache_hits: 9,
                total: 12,
                summary: String::new(),
            },
            ProgressStage::Failed {
                elapsed_ms: 90,
                summary: "oops".to_string(),
                log_path: None,
            },
        ];

        for stage in &stages {
            let line = renderer
                .render_line(stage)
                .expect("plain mode renders every stage");
            assert!(!line.contains('\x1b'), "unexpected ANSI escape in: {line}");
            assert!(!line.contains('\r'), "unexpected CR in: {line}");
        }

        let done = renderer
            .render_line(&stages[4])
            .expect("plain done line");
        assert_eq!(done, "✓ Built 12/12 (9 cached, 0.42s)");
    }

    #[test]
    fn progress_quiet_json_returns_none_and_detect_honors_json() {
        let renderer = ProgressRenderer::detect_for_stderr(true);
        assert_eq!(renderer.mode(), ProgressMode::QuietJson);
        assert_eq!(
            renderer.render_line(&ProgressStage::Done {
                elapsed_ms: 100,
                cache_hits: 1,
                total: 1,
                summary: "Built".to_string(),
            }),
            None
        );
    }

    #[test]
    fn finish_with_build_logs_is_quiet_on_success_and_bounded_on_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let policy = QuietBuildLogPolicy {
            quiet_on_success: true,
            max_tail_lines_on_failure: 3,
            log_dir: Some(tmp.path().to_path_buf()),
        };

        let ok_outcome = BuildActionOutcome {
            action_name: "ripgrep-14.1.1".to_string(),
            exit_code: 0,
            stdout: b"noisy line 1\nnoisy line 2\n".to_vec(),
            stderr: b"compiler warning\n".to_vec(),
            duration_ms: 420,
        };
        let renderer = ProgressRenderer::new(ProgressMode::PlainLines);
        let ok_rendered = renderer
            .finish_with_build_logs(&ok_outcome, &policy, false)
            .expect("success finish");
        assert_eq!(ok_rendered, "✓ ripgrep-14.1.1 (0.42s)");
        assert!(!ok_rendered.contains("noisy line"));

        let mut noisy_stderr = String::new();
        for idx in 1..=10 {
            noisy_stderr.push_str(&format!("stderr line {idx}\n"));
        }
        let fail_outcome = BuildActionOutcome {
            action_name: "broken-pkg".to_string(),
            exit_code: 2,
            stdout: Vec::new(),
            stderr: noisy_stderr.into_bytes(),
            duration_ms: 1230,
        };
        let fail_rendered = renderer
            .finish_with_build_logs(&fail_outcome, &policy, false)
            .expect("failure finish");
        assert!(fail_rendered.contains("✗ Build failed: broken-pkg (exit 2, 1.23s)"));
        assert!(fail_rendered.contains("stderr line 10"));
        assert!(!fail_rendered.contains("stderr line 1\n"));
        assert!(fail_rendered.contains("broken-pkg.log"));
        assert!(fail_rendered.contains("mantle log broken-pkg"));
    }

    // -- Pillar #6: Actionable Human Diagnostics tests --

    #[test]
    fn diagnose_all_seven_categories_and_fallback() {
        // 1. Hash mismatch
        let d1 = diagnose_run_error(
            &RunError::Build(
                "hash mismatch in fixed-output derivation: expected: sha256-AAA=, got: sha256-BBB="
                    .to_string(),
            ),
            None,
        );
        assert_eq!(d1.code, "MANTLE_HASH_MISMATCH");
        assert!(d1.suggestions.iter().any(|s| s == "mantle build --fix-hashes"));

        // 2. Missing nix-index
        let d2 = diagnose_run_error(
            &RunError::Internal(
                "failed to open omnibin index /home/u/.cache/mantle/nix-index/x86_64-linux.json: No such file or directory".to_string(),
            ),
            None,
        );
        assert_eq!(d2.code, "MANTLE_NIX_INDEX_MISSING");
        assert!(d2.suggestions.iter().any(|s| s == "mantle nix-index build"));
        assert!(d2.suggestions.iter().any(|s| s == "mantle setup --apply"));

        // 3. Command not found with live nix-index query
        let tmp = tempfile::tempdir().expect("tempdir");
        let idx_path = tmp.path().join("x86_64-linux.json");
        fs::write(
            &idx_path,
            "{\"schema\":\"mantle-nix-index-v1\",\"system\":\"x86_64-linux\",\"entries\":[\n[\"rg\",\"ripgrep\",null],\n[\"dig\",\"dnsutils\",null]\n]}\n",
        )
        .expect("write index");
        let d3 = diagnose_run_error(
            &RunError::Internal("command not found: rg".to_string()),
            Some(&idx_path),
        );
        assert_eq!(d3.code, "MANTLE_COMMAND_NOT_FOUND");
        assert!(d3.suggestions.iter().any(|s| s == "mantle try ripgrep"));

        // 4. Nix daemon socket / flake eval friction
        let d4 = diagnose_run_error(
            &RunError::Eval(
                "cannot connect to daemon-socket while evaluating flake.nix".to_string(),
            ),
            None,
        );
        assert_eq!(d4.code, "MANTLE_NIX_DAEMON_FLAKE");
        assert!(d4.suggestions.iter().any(|s| s == "mantle migrate-flake"));
        assert!(
            d4.suggestions
                .iter()
                .any(|s| s == "mantle setup --apply --nix-daemon")
        );

        // 5. Read-only /nix/store
        let d5 = diagnose_run_error(
            &RunError::Internal(
                "cannot create /nix/store/abc-foo: Read-only file system (permission denied)"
                    .to_string(),
            ),
            None,
        );
        assert_eq!(d5.code, "MANTLE_STORE_READONLY");
        assert!(d5.detail.contains("user-store overlay"));
        assert!(d5.suggestions.iter().any(|s| s == "mantle status"));
        assert!(d5.suggestions.iter().any(|s| s == "mantle doctor"));

        // 6. FUSE 3 mount error
        let d6 = diagnose_run_error(
            &RunError::Internal(
                "fusermount3 failed on /mnt/mantle-store: Transport endpoint is not connected"
                    .to_string(),
            ),
            None,
        );
        assert_eq!(d6.code, "MANTLE_FUSE_MOUNT");
        assert!(
            d6.suggestions
                .iter()
                .any(|s| s == "fusermount3 -uz /mnt/mantle-store")
        );
        assert!(d6.suggestions.iter().any(|s| s.contains("/dev/fuse")));

        // 7. Quorum mismatch
        let d7 = diagnose_run_error(
            &RunError::Build(
                "OUTPUT_REJECTED: peer quorum disagreed on blake3 digest".to_string(),
            ),
            None,
        );
        assert_eq!(d7.code, "MANTLE_QUORUM_MISMATCH");
        assert!(
            d7.suggestions
                .iter()
                .any(|s| s == "mantle store sandbox-hash --json")
        );

        // 8. Clean fallback
        let d8 = diagnose_run_error(&RunError::Eval("unexpected token at line 4".to_string()), None);
        assert_eq!(d8.code, "MANTLE_EVAL_ERROR");
        let rendered_plain = render_diagnostic(&d8, false);
        assert!(rendered_plain.starts_with("error[MANTLE_EVAL_ERROR]: "));
        assert!(rendered_plain.contains("unexpected token at line 4"));
        assert!(rendered_plain.contains("fix: -> mantle doctor"));

        let rendered_color = render_diagnostic(&d1, true);
        assert!(rendered_color.contains("\x1b[1;31merror[MANTLE_HASH_MISMATCH]\x1b[0m"));
        assert!(rendered_color.contains("\x1b[32mfix:\x1b[0m -> mantle build --fix-hashes"));
    }

    // -- Pillar #7: Dynamic Shell Completions tests --

    #[test]
    fn parse_completion_shell_accepts_all_four_and_rejects_unknown() {
        assert_eq!(
            parse_completion_shell("fish").expect("fish"),
            SupportedCompletionShell::Fish
        );
        assert_eq!(
            parse_completion_shell("ZSH").expect("zsh"),
            SupportedCompletionShell::Zsh
        );
        assert_eq!(
            parse_completion_shell("bash").expect("bash"),
            SupportedCompletionShell::Bash
        );
        assert_eq!(
            parse_completion_shell("nu").expect("nu"),
            SupportedCompletionShell::Nushell
        );
        assert_eq!(
            parse_completion_shell("nushell").expect("nushell"),
            SupportedCompletionShell::Nushell
        );
        assert!(parse_completion_shell("powershell").is_err());
    }

    #[test]
    fn render_shell_completions_covers_commands_and_passes_shell_syntax_checks() {
        let tmp = tempfile::tempdir().expect("tempdir");

        for shell in [
            SupportedCompletionShell::Fish,
            SupportedCompletionShell::Zsh,
            SupportedCompletionShell::Bash,
            SupportedCompletionShell::Nushell,
        ] {
            let script = render_shell_completions(shell);
            for (cmd, _) in EVERYDAY_SUBCOMMANDS {
                assert!(
                    script.contains(cmd),
                    "completion for {shell:?} missing subcommand {cmd}"
                );
            }
            assert!(
                script.contains("mantle _complete"),
                "completion for {shell:?} missing dynamic _complete hook"
            );
            assert!(
                script.contains("packages"),
                "completion for {shell:?} missing dynamic packages hook"
            );
            assert!(
                script.contains("devshells"),
                "completion for {shell:?} missing dynamic devshells hook"
            );
        }

        // Validate Bash syntax with `bash -n` when available.
        let bash_script = render_shell_completions(SupportedCompletionShell::Bash);
        let bash_file = tmp.path().join("mantle.bash");
        fs::write(&bash_file, &bash_script).expect("write bash completion");
        if let Ok(status) = Command::new("bash").arg("-n").arg(&bash_file).status() {
            assert!(status.success(), "bash -n failed on generated completion");
        }

        // Validate Fish syntax with `fish -n` when available.
        let fish_script = render_shell_completions(SupportedCompletionShell::Fish);
        let fish_file = tmp.path().join("mantle.fish");
        fs::write(&fish_file, &fish_script).expect("write fish completion");
        if let Ok(status) = Command::new("fish").arg("-n").arg(&fish_file).status() {
            assert!(status.success(), "fish -n failed on generated completion");
        }
    }

    #[test]
    fn complete_dynamic_packages_binaries_devshells_and_subcommands() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let idx_path = tmp.path().join("index.json");
        fs::write(
            &idx_path,
            concat!(
                "{\"schema\":\"mantle-nix-index-v1\",\"system\":\"x86_64-linux\",\"entries\":[\n",
                "[\"rg\",\"ripgrep\",null],\n",
                "[\"rga\",\"ripgrep-all\",null],\n",
                "[\"rustc\",\"rustc\",null],\n",
                "[\"rustfmt\",\"rustfmt\",null],\n",
                "[\"dig\",\"dnsutils\",null]\n",
                "]}\n"
            ),
        )
        .expect("write index");

        let pkgs = complete_dynamic("packages", "rip", tmp.path(), Some(&idx_path), 10);
        assert_eq!(pkgs, vec!["ripgrep", "ripgrep-all"]);

        let pkgs_bounded = complete_dynamic("packages", "r", tmp.path(), Some(&idx_path), 2);
        assert_eq!(pkgs_bounded, vec!["ripgrep", "ripgrep-all"]);

        let bins = complete_dynamic("binaries", "rg", tmp.path(), Some(&idx_path), 10);
        assert_eq!(bins, vec!["rg", "rga"]);

        fs::write(
            tmp.path().join("mantle.ncl"),
            r#"
            # Project manifest
            {
              devShells = {
                default = { packages = ["ripgrep"] },
                rust-ci = { packages = ["rustc", "cargo"] },
                "gpu-dev" = { packages = ["cuda"] },
              },
            }
            "#,
        )
        .expect("write mantle.ncl");

        let shells = complete_dynamic("devshells", "", tmp.path(), None, 10);
        assert_eq!(shells, vec!["default", "gpu-dev", "rust-ci"]);

        let rust_shells = complete_dynamic("devshells", "ru", tmp.path(), None, 10);
        assert_eq!(rust_shells, vec!["rust-ci"]);

        let subs = complete_dynamic("subcommands", "s", tmp.path(), None, 10);
        assert_eq!(subs, vec!["search", "serve", "setup", "shell", "status", "store"]);
    }
}
