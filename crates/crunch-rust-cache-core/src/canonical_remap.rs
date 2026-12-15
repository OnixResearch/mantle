#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` canonical `--remap-path-prefix` planner and
//! post-compile artifact entropy gate for Mantle Rust build reproducibility.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It computes deterministic, deduplicated, longest-prefix-first
//! `--remap-path-prefix` plans that isolate compiler outputs from host paths,
//! and evaluates compiled artifact bytes against [`ArtifactEntropyGatePolicy`]
//! by delegating byte scanning to [`crate::repro_diff::scan_artifact_entropy_leaks`].

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::error::RustCacheError;
use crate::repro_diff::DwarfStringPathLeak;
use crate::repro_diff::EntropyLeakFinding;
use crate::repro_diff::analyze_artifact_dwarf_string_leaks;
use crate::repro_diff::detect_artifact_compressed_dwarf_sections;
use crate::repro_diff::scan_artifact_entropy_leaks;

/// Schema identifier for canonical JSON remap-path-prefix plans.
pub const CANONICAL_REMAP_PLAN_SCHEMA: &str = "mantle.rust-canonical-remap-plan.v1";

/// Canonical virtual prefix mapped from the build working directory.
pub const CANONICAL_WORK_DIR_PREFIX: &str = "/build/work";

/// Canonical virtual prefix mapped from the isolated compiler output stage root.
pub const CANONICAL_STAGE_DIR_PREFIX: &str = "/build/out";

/// Canonical virtual prefix root for declared host input directories (`/build/in/<idx>`).
pub const CANONICAL_INPUT_ROOT_BASE: &str = "/build/in";

/// Fail-closed reason code emitted when post-compile entropy scanning detects a
/// host path or forbidden prefix leak under [`ArtifactEntropyGatePolicy::FailClosed`].
pub const ARTIFACT_ENTROPY_LEAK_REASON_CODE: &str = "artifact-entropy-leak-detected";

/// Fail-closed reason code emitted when more artifacts are supplied to the
/// entropy gate than [`MAX_ENTROPY_GATE_ARTIFACTS`].
pub const ARTIFACT_ENTROPY_GATE_LIMIT_REASON_CODE: &str = "artifact-entropy-gate-limit-exceeded";

/// Maximum number of canonical remap rules permitted in a single plan.
pub const MAX_CANONICAL_REMAP_RULES: usize = 256;

/// Maximum byte length of any single remap source or target path prefix.
pub const MAX_REMAP_PATH_BYTES: usize = 4_096;

/// Maximum number of artifacts evaluated in a single entropy gate call.
pub const MAX_ENTROPY_GATE_ARTIFACTS: usize = 256;

/// Maximum number of DWARF leak diagnostic lines formatted into wrapper stderr
/// telemetry by [`format_entropy_gate_dwarf_diagnostics`].
pub const MAX_DWARF_DIAGNOSTIC_LINES: usize = 8;

/// Maximum total byte length of formatted DWARF leak diagnostic telemetry.
pub const MAX_DWARF_DIAGNOSTIC_BYTES: usize = 4_096;

const CANONICAL_TARGET_ROOT_PREFIX: &str = "/build/";
const REMAP_FLAG: &str = "--remap-path-prefix";
const REMAP_FLAG_PREFIX: &str = "--remap-path-prefix=";

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// Single canonical `--remap-path-prefix` mapping rule (`from_prefix -> to_prefix`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalRemapRule {
    pub from_prefix: String,
    pub to_prefix: String,
}

impl CanonicalRemapRule {
    /// Render this rule as a single `rustc` CLI argument (`--remap-path-prefix=FROM=TO`).
    #[must_use]
    pub fn to_rustc_arg(&self) -> String {
        format!("{REMAP_FLAG_PREFIX}{}={}", self.from_prefix, self.to_prefix)
    }
}

/// Pure input facts for planning canonical `rustc` `--remap-path-prefix` flags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CanonicalRemapInput<'a> {
    /// Optional compiler executable path. When `Some`, remap flags are planned
    /// only when the basename identifies `rustc` (`rustc` or `rustc.exe`),
    /// preserving non-`rustc` compilers and mock scripts safely.
    pub compiler_path: Option<&'a str>,
    /// Host working directory mapped to `/build/work`.
    pub working_directory: &'a str,
    /// Host compiler staging root mapped to `/build/out`.
    pub stage_root: &'a str,
    /// Explicit declared host roots (e.g. `/home/...`, `/tmp/...`) mapped to
    /// deterministic canonical `/build/in/<idx>` virtual prefixes.
    pub declared_host_roots: &'a [&'a str],
    /// Existing compiler CLI arguments inspected to avoid emitting duplicate
    /// `--remap-path-prefix` rules for already-remapped source prefixes.
    pub existing_arguments: &'a [String],
    /// Optional explicit custom rules validated to target canonical `/build/...`
    /// paths with no `=`, NUL, newlines, or `..` traversal components.
    pub custom_rules: &'a [CanonicalRemapRule],
}

/// Deterministic, deduplicated, longest-prefix-first `--remap-path-prefix` plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalRemapPlan {
    pub schema: String,
    pub applicable: bool,
    pub rules: Vec<CanonicalRemapRule>,
    pub rustc_args: Vec<String>,
    pub skipped_existing_prefixes: Vec<String>,
}

/// Policy governing post-compile ambient entropy leak scanning prior to cache
/// publication.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactEntropyGatePolicy {
    /// Default for backward compatibility: skips post-compile entropy scanning
    /// with zero behavioral change for existing callers.
    #[default]
    Disabled,
    /// Scans artifacts and records structured leak findings without blocking
    /// cache publication for legacy builds.
    Advisory,
    /// Scans artifacts and rejects cache publication with
    /// [`ARTIFACT_ENTROPY_LEAK_REASON_CODE`] if any ambient host path or
    /// forbidden prefix leak is detected.
    FailClosed,
}

impl ArtifactEntropyGatePolicy {
    /// Returns `true` when the policy is [`Self::Disabled`].
    #[must_use]
    pub const fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Stable kebab-case identifier for diagnostics and serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Advisory => "advisory",
            Self::FailClosed => "fail-closed",
        }
    }
}

impl fmt::Display for ArtifactEntropyGatePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single compiled artifact payload submitted to [`evaluate_artifact_entropy_gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactEntropyCandidate<'a> {
    pub relative_path: &'a str,
    pub bytes: &'a [u8],
}

/// Per-artifact entropy leak report emitted by [`evaluate_artifact_entropy_gate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactEntropyLeakReport {
    pub relative_path: String,
    pub artifact_blake3: String,
    pub findings: Vec<EntropyLeakFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dwarf_string_path_leaks: Vec<DwarfStringPathLeak>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compressed_dwarf_sections: Vec<String>,
}

/// Structured result of evaluating compiled artifacts against
/// [`ArtifactEntropyGatePolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactEntropyGateOutcome {
    pub policy: ArtifactEntropyGatePolicy,
    pub allow_cache_publication: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub scanned_artifact_count: usize,
    pub total_finding_count: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub total_dwarf_leak_count: usize,
    pub truncated: bool,
    pub artifact_reports: Vec<ArtifactEntropyLeakReport>,
}

impl ArtifactEntropyGateOutcome {
    /// Returns `true` when zero entropy leaks (including ELF DWARF string
    /// section leaks) were detected and scanning was not truncated.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.total_finding_count == 0 && self.total_dwarf_leak_count == 0 && !self.truncated
    }

    /// Returns `true` when the gate blocks cache publication.
    #[must_use]
    pub const fn is_blocked(&self) -> bool {
        !self.allow_cache_publication
    }
}

/// Returns `true` when `compiler_path` refers to a `rustc` binary (`rustc` or
/// `rustc.exe` basename), and `false` for non-`rustc` compilers or mock scripts.
#[must_use]
pub fn is_rustc_compiler_path(compiler_path: &str) -> bool {
    let trimmed = compiler_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
    matches!(basename, "rustc" | "rustc.exe")
}

/// Validate that a remap target prefix is a canonical `/build/...` virtual path
/// containing no `=`, NUL, newlines, backslashes, ASCII control bytes, or
/// `.`/`..` traversal segments.
pub fn validate_canonical_remap_target(target: &str) -> Result<(), RustCacheError> {
    if target.is_empty() || target.len() > MAX_REMAP_PATH_BYTES {
        return Err(RustCacheError::new("canonical-remap-target-length-invalid"));
    }
    if target.contains('=') || target.contains('\\') || target.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(RustCacheError::new("canonical-remap-target-character-invalid"));
    }
    let Some(suffix) = target.strip_prefix(CANONICAL_TARGET_ROOT_PREFIX) else {
        return Err(RustCacheError::new("canonical-remap-target-prefix-invalid"));
    };
    if suffix.is_empty() || suffix.ends_with('/') {
        return Err(RustCacheError::new("canonical-remap-target-path-invalid"));
    }
    if suffix.split('/').any(|component| component.is_empty() || matches!(component, "." | "..")) {
        return Err(RustCacheError::new("canonical-remap-target-traversal-rejected"));
    }
    assert!(target.starts_with(CANONICAL_TARGET_ROOT_PREFIX));
    assert!(!target.contains('='));
    Ok(())
}

/// Validate and normalize a host source prefix for `--remap-path-prefix`.
/// Rejects empty, relative, root `/`, oversized, control-byte, `=`, backslash,
/// or `.`/`..` traversal paths, and strips redundant trailing slashes.
pub fn normalize_and_validate_remap_source(source: &str) -> Result<String, RustCacheError> {
    if source.is_empty() || source.len() > MAX_REMAP_PATH_BYTES {
        return Err(RustCacheError::new("canonical-remap-source-length-invalid"));
    }
    if source.contains('=') || source.contains('\\') || source.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(RustCacheError::new("canonical-remap-source-character-invalid"));
    }
    if !source.starts_with('/') {
        return Err(RustCacheError::new("canonical-remap-source-not-absolute"));
    }
    let normalized = source.trim_end_matches('/');
    if normalized.is_empty() {
        return Err(RustCacheError::new("canonical-remap-source-root-forbidden"));
    }
    let body = normalized.strip_prefix('/').unwrap_or(normalized);
    if body.split('/').any(|component| component.is_empty() || matches!(component, "." | "..")) {
        return Err(RustCacheError::new("canonical-remap-source-traversal-rejected"));
    }
    assert!(normalized.starts_with('/'));
    assert!(!normalized.ends_with('/'));
    Ok(normalized.to_string())
}

/// Validate a single [`CanonicalRemapRule`].
pub fn validate_canonical_remap_rule(rule: &CanonicalRemapRule) -> Result<(), RustCacheError> {
    let normalized_source = normalize_and_validate_remap_source(&rule.from_prefix)?;
    if normalized_source != rule.from_prefix {
        return Err(RustCacheError::new("canonical-remap-source-not-normalized"));
    }
    validate_canonical_remap_target(&rule.to_prefix)?;
    Ok(())
}

/// Plan deterministic, deduplicated, longest-prefix-first `rustc`
/// `--remap-path-prefix` flags for a build invocation.
///
/// - When `input.compiler_path` is `Some(path)` and `!is_rustc_compiler_path(path)`, returns an
///   empty non-applicable plan so non-`rustc` compilers and mock scripts are preserved safely.
/// - Maps `working_directory` -> `/build/work`, `stage_root` -> `/build/out`, and each distinct
///   declared host root -> deterministic `/build/in/<idx>` (ordered lexicographically by normalized
///   host path).
/// - Skips any source prefix already mapped by an existing user `--remap-path-prefix` flag in
///   `input.existing_arguments`.
/// - Sorts emitted rules longest-prefix-first (breaking ties lexicographically by source prefix,
///   then target prefix).
pub fn plan_canonical_rustc_remap_args(input: &CanonicalRemapInput<'_>) -> Result<CanonicalRemapPlan, RustCacheError> {
    if let Some(compiler_path) = input.compiler_path
        && !is_rustc_compiler_path(compiler_path)
    {
        return Ok(CanonicalRemapPlan {
            schema: CANONICAL_REMAP_PLAN_SCHEMA.to_string(),
            applicable: false,
            rules: Vec::new(),
            rustc_args: Vec::new(),
            skipped_existing_prefixes: Vec::new(),
        });
    }

    let work_dir = normalize_and_validate_remap_source(input.working_directory)?;
    let stage_dir = normalize_and_validate_remap_source(input.stage_root)?;
    let existing_prefixes = extract_existing_remap_source_prefixes(input.existing_arguments);

    let mut mapped_by_source = BTreeMap::<String, String>::new();
    mapped_by_source.insert(work_dir, CANONICAL_WORK_DIR_PREFIX.to_string());
    mapped_by_source.entry(stage_dir).or_insert_with(|| CANONICAL_STAGE_DIR_PREFIX.to_string());

    let mut normalized_host_roots = BTreeSet::new();
    for &root in input.declared_host_roots {
        let normalized = normalize_and_validate_remap_source(root)?;
        if !mapped_by_source.contains_key(&normalized) {
            normalized_host_roots.insert(normalized);
        }
    }
    for (index, root) in normalized_host_roots.into_iter().enumerate() {
        let target = format!("{CANONICAL_INPUT_ROOT_BASE}/{index}");
        validate_canonical_remap_target(&target)?;
        mapped_by_source.insert(root, target);
    }

    for custom in input.custom_rules {
        let normalized_source = normalize_and_validate_remap_source(&custom.from_prefix)?;
        validate_canonical_remap_target(&custom.to_prefix)?;
        mapped_by_source.entry(normalized_source).or_insert_with(|| custom.to_prefix.clone());
    }

    let mut rules = Vec::new();
    let mut skipped_existing = BTreeSet::new();
    for (from_prefix, to_prefix) in mapped_by_source {
        if existing_prefixes.contains(&from_prefix) {
            skipped_existing.insert(from_prefix);
            continue;
        }
        let rule = CanonicalRemapRule { from_prefix, to_prefix };
        validate_canonical_remap_rule(&rule)?;
        rules.push(rule);
    }

    if rules.len() > MAX_CANONICAL_REMAP_RULES {
        return Err(RustCacheError::new("canonical-remap-rule-limit-exceeded"));
    }

    rules.sort_by(compare_rules_longest_prefix_first);
    let rustc_args = rules.iter().map(CanonicalRemapRule::to_rustc_arg).collect::<Vec<_>>();
    let skipped_existing_prefixes = skipped_existing.into_iter().collect::<Vec<_>>();

    assert_eq!(rules.len(), rustc_args.len());
    assert!(
        rules
            .windows(2)
            .all(|pair| compare_rules_longest_prefix_first(&pair[0], &pair[1]) != Ordering::Greater)
    );

    Ok(CanonicalRemapPlan {
        schema: CANONICAL_REMAP_PLAN_SCHEMA.to_string(),
        applicable: true,
        rules,
        rustc_args,
        skipped_existing_prefixes,
    })
}

/// Evaluate compiled artifact bytes against [`ArtifactEntropyGatePolicy`].
///
/// - [`ArtifactEntropyGatePolicy::Disabled`]: skips scanning and allows cache publication
///   unconditionally (backward-compatible default).
/// - [`ArtifactEntropyGatePolicy::Advisory`]: scans artifacts via [`scan_artifact_entropy_leaks`]
///   and [`analyze_artifact_dwarf_string_leaks`] (ELF64 `.debug_str`/`.debug_line_str`, including
///   ELF64 `.o` members inside GNU `ar` / `.rlib` archives) and records all findings while allowing
///   cache publication.
/// - [`ArtifactEntropyGatePolicy::FailClosed`]: scans artifacts via [`scan_artifact_entropy_leaks`]
///   and [`analyze_artifact_dwarf_string_leaks`] and blocks cache publication with
///   [`ARTIFACT_ENTROPY_LEAK_REASON_CODE`] whenever any ambient path, forbidden prefix, or
///   unremapped DWARF string section path leak is detected.
#[must_use]
pub fn evaluate_artifact_entropy_gate(
    policy: ArtifactEntropyGatePolicy,
    artifacts: &[ArtifactEntropyCandidate<'_>],
    forbidden_prefixes: &[&str],
) -> ArtifactEntropyGateOutcome {
    if policy == ArtifactEntropyGatePolicy::Disabled {
        return ArtifactEntropyGateOutcome {
            policy,
            allow_cache_publication: true,
            reason_code: None,
            scanned_artifact_count: 0,
            total_finding_count: 0,
            total_dwarf_leak_count: 0,
            truncated: false,
            artifact_reports: Vec::new(),
        };
    }

    let mut ordered = artifacts.to_vec();
    ordered.sort_by(|left, right| {
        left.relative_path.cmp(right.relative_path).then_with(|| left.bytes.len().cmp(&right.bytes.len()))
    });

    let truncated = ordered.len() > MAX_ENTROPY_GATE_ARTIFACTS;
    let scan_count = ordered.len().min(MAX_ENTROPY_GATE_ARTIFACTS);
    let mut total_finding_count = 0usize;
    let mut total_dwarf_leak_count = 0usize;
    let mut artifact_reports = Vec::new();

    for artifact in ordered.into_iter().take(scan_count) {
        let findings = scan_artifact_entropy_leaks(artifact.bytes, forbidden_prefixes);
        let dwarf_string_path_leaks = analyze_artifact_dwarf_string_leaks(artifact.bytes, forbidden_prefixes);
        let compressed_dwarf_sections = detect_artifact_compressed_dwarf_sections(artifact.bytes);
        if !findings.is_empty() || !dwarf_string_path_leaks.is_empty() || !compressed_dwarf_sections.is_empty() {
            total_dwarf_leak_count = total_dwarf_leak_count.saturating_add(dwarf_string_path_leaks.len());
            total_finding_count =
                total_finding_count.saturating_add(findings.len()).saturating_add(dwarf_string_path_leaks.len());
            let artifact_blake3 = blake3::hash(artifact.bytes).to_hex().to_string();
            artifact_reports.push(ArtifactEntropyLeakReport {
                relative_path: artifact.relative_path.to_string(),
                artifact_blake3,
                findings,
                dwarf_string_path_leaks,
                compressed_dwarf_sections,
            });
        }
    }

    let (allow_cache_publication, reason_code) = match policy {
        ArtifactEntropyGatePolicy::Disabled => unreachable!("handled above"),
        ArtifactEntropyGatePolicy::Advisory => (true, None),
        ArtifactEntropyGatePolicy::FailClosed => {
            if total_finding_count > 0 || total_dwarf_leak_count > 0 {
                (false, Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()))
            } else if truncated {
                (false, Some(ARTIFACT_ENTROPY_GATE_LIMIT_REASON_CODE.to_string()))
            } else {
                (true, None)
            }
        }
    };

    assert_eq!(reason_code.is_some(), !allow_cache_publication);
    assert!(total_finding_count >= total_dwarf_leak_count);

    ArtifactEntropyGateOutcome {
        policy,
        allow_cache_publication,
        reason_code,
        scanned_artifact_count: scan_count,
        total_finding_count,
        total_dwarf_leak_count,
        truncated,
        artifact_reports,
    }
}

/// Format bounded, deterministic section-attributed DWARF leak diagnostic lines
/// from an [`ArtifactEntropyGateOutcome`] for wrapper stderr telemetry.
///
/// Escapes C0/C1 control characters, Unicode line/paragraph separators, and
/// Unicode BiDi override controls across every interpolated field to prevent
/// terminal or log injection. Returns an empty string when
/// `outcome.total_dwarf_leak_count == 0`. Output is strictly bounded by
/// [`MAX_DWARF_DIAGNOSTIC_LINES`] and [`MAX_DWARF_DIAGNOSTIC_BYTES`].
#[must_use]
pub fn format_entropy_gate_dwarf_diagnostics(outcome: &ArtifactEntropyGateOutcome) -> String {
    if outcome.total_dwarf_leak_count == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut emitted = 0usize;
    'outer: for report in &outcome.artifact_reports {
        let artifact = sanitize_diagnostic_field(&report.relative_path);
        for leak in &report.dwarf_string_path_leaks {
            if emitted >= MAX_DWARF_DIAGNOSTIC_LINES {
                break 'outer;
            }
            let section = sanitize_diagnostic_field(&leak.section_name);
            let prefix = sanitize_diagnostic_field(&leak.matched_prefix);
            let path = sanitize_diagnostic_field(&leak.leaked_path);
            let line = format!(
                "mantle-rustc-wrapper:dwarf-leak:artifact={artifact}:section={section}:offset={}:prefix={prefix}:path={path}\n",
                leak.byte_offset
            );
            if out.len().saturating_add(line.len()) > MAX_DWARF_DIAGNOSTIC_BYTES {
                if out.is_empty() {
                    out.push_str(&truncate_diagnostic_line_utf8(&line, MAX_DWARF_DIAGNOSTIC_BYTES));
                }
                break 'outer;
            }
            out.push_str(&line);
            emitted = emitted.saturating_add(1);
        }
    }
    assert!(out.len() <= MAX_DWARF_DIAGNOSTIC_BYTES);
    out
}

fn is_unsafe_diagnostic_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{2028}'
                | '\u{2029}'
                | '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn sanitize_diagnostic_field(input: &str) -> String {
    let mut sanitized = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_unsafe_diagnostic_char(ch) {
            let _ = fmt::write(&mut sanitized, format_args!("\\u{{{:x}}}", u32::from(ch)));
        } else {
            sanitized.push(ch);
        }
    }
    sanitized
}

fn truncate_diagnostic_line_utf8(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let body = line.strip_suffix('\n').unwrap_or(line);
    let body_budget = max_bytes.saturating_sub(1);
    let mut end = body.len().min(body_budget);
    while end > 0 && !body.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut truncated = String::with_capacity(end.saturating_add(1));
    truncated.push_str(&body[..end]);
    if max_bytes > 0 {
        truncated.push('\n');
    }
    assert!(truncated.len() <= max_bytes);
    truncated
}

fn compare_rules_longest_prefix_first(left: &CanonicalRemapRule, right: &CanonicalRemapRule) -> Ordering {
    right
        .from_prefix
        .len()
        .cmp(&left.from_prefix.len())
        .then_with(|| left.from_prefix.cmp(&right.from_prefix))
        .then_with(|| left.to_prefix.cmp(&right.to_prefix))
}

fn extract_existing_remap_source_prefixes(arguments: &[String]) -> BTreeSet<String> {
    let mut prefixes = BTreeSet::new();
    let mut index = 0usize;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if let Some(spec) = arg.strip_prefix(REMAP_FLAG_PREFIX) {
            if let Some(from) = parse_remap_spec_source(spec) {
                prefixes.insert(from);
            }
            index = index.saturating_add(1);
        } else if arg == REMAP_FLAG {
            if let Some(spec) = arguments.get(index.saturating_add(1))
                && let Some(from) = parse_remap_spec_source(spec)
            {
                prefixes.insert(from);
            }
            index = index.saturating_add(2);
        } else {
            index = index.saturating_add(1);
        }
    }
    prefixes
}

fn parse_remap_spec_source(spec: &str) -> Option<String> {
    let (from, _to) = spec.rsplit_once('=')?;
    let normalized = from.trim_end_matches('/');
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.to_string())
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::repro_diff::EntropyLeakCategory;

    #[test]
    fn planner_orders_longest_prefix_first_and_maps_declared_roots_deterministically() {
        let host_roots = ["/tmp/deps/zeta/", "/home/alice/crates/alpha", "/tmp/short"];
        let plan = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
            compiler_path: Some("/nix/store/abc-rustc/bin/rustc"),
            working_directory: "/tmp/work/project/",
            stage_root: "/tmp/work/project/.mantle-rustc-123.stage",
            declared_host_roots: &host_roots,
            existing_arguments: &[],
            custom_rules: &[],
        })
        .expect("plan must succeed");

        assert_eq!(plan.schema, CANONICAL_REMAP_PLAN_SCHEMA);
        assert!(plan.applicable);
        assert!(plan.skipped_existing_prefixes.is_empty());

        // Host roots are assigned /build/in/<idx> in deterministic sorted order:
        //   0 -> /home/alice/crates/alpha
        //   1 -> /tmp/deps/zeta
        //   2 -> /tmp/short
        // Final rules are ordered longest-prefix-first.
        let expected_rules = vec![
            CanonicalRemapRule {
                from_prefix: "/tmp/work/project/.mantle-rustc-123.stage".to_string(),
                to_prefix: "/build/out".to_string(),
            },
            CanonicalRemapRule {
                from_prefix: "/home/alice/crates/alpha".to_string(),
                to_prefix: "/build/in/0".to_string(),
            },
            CanonicalRemapRule {
                from_prefix: "/tmp/work/project".to_string(),
                to_prefix: "/build/work".to_string(),
            },
            CanonicalRemapRule {
                from_prefix: "/tmp/deps/zeta".to_string(),
                to_prefix: "/build/in/1".to_string(),
            },
            CanonicalRemapRule {
                from_prefix: "/tmp/short".to_string(),
                to_prefix: "/build/in/2".to_string(),
            },
        ];
        assert_eq!(plan.rules, expected_rules);
        assert_eq!(plan.rustc_args, vec![
            "--remap-path-prefix=/tmp/work/project/.mantle-rustc-123.stage=/build/out".to_string(),
            "--remap-path-prefix=/home/alice/crates/alpha=/build/in/0".to_string(),
            "--remap-path-prefix=/tmp/work/project=/build/work".to_string(),
            "--remap-path-prefix=/tmp/deps/zeta=/build/in/1".to_string(),
            "--remap-path-prefix=/tmp/short=/build/in/2".to_string(),
        ]);

        // Reversing declared host root input order yields the exact same plan.
        let reversed_roots = ["/tmp/short", "/tmp/deps/zeta", "/home/alice/crates/alpha/"];
        let plan_reversed = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
            compiler_path: Some("/nix/store/abc-rustc/bin/rustc"),
            working_directory: "/tmp/work/project",
            stage_root: "/tmp/work/project/.mantle-rustc-123.stage/",
            declared_host_roots: &reversed_roots,
            existing_arguments: &[],
            custom_rules: &[],
        })
        .expect("reversed plan must succeed");
        assert_eq!(plan, plan_reversed);
    }

    #[test]
    fn planner_deduplicates_against_existing_user_remap_flags() {
        let existing_arguments = vec![
            "--crate-name".to_string(),
            "demo".to_string(),
            "--remap-path-prefix=/tmp/work/project/=/custom/work".to_string(),
            "--remap-path-prefix".to_string(),
            "/home/alice/extra=/custom/extra".to_string(),
        ];
        let host_roots = ["/home/alice/extra", "/home/alice/other"];
        let plan = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
            compiler_path: Some("rustc"),
            working_directory: "/tmp/work/project",
            stage_root: "/tmp/stage/out",
            declared_host_roots: &host_roots,
            existing_arguments: &existing_arguments,
            custom_rules: &[],
        })
        .expect("dedup plan must succeed");

        assert!(plan.applicable);
        assert_eq!(plan.skipped_existing_prefixes, vec![
            "/home/alice/extra".to_string(),
            "/tmp/work/project".to_string(),
        ]);
        assert_eq!(plan.rules, vec![
            CanonicalRemapRule {
                from_prefix: "/home/alice/other".to_string(),
                to_prefix: "/build/in/1".to_string(),
            },
            CanonicalRemapRule {
                from_prefix: "/tmp/stage/out".to_string(),
                to_prefix: "/build/out".to_string(),
            },
        ]);
    }

    #[test]
    fn planner_preserves_non_rustc_compilers_and_mock_scripts() {
        for compiler in [
            "/bin/sh",
            "/tmp/mock-compiler",
            "/usr/bin/clang",
            "/tmp/fake-rustc-wrapper",
            "",
        ] {
            assert!(!is_rustc_compiler_path(compiler), "expected non-rustc for {compiler}");
            let plan = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
                compiler_path: Some(compiler),
                working_directory: "/tmp/work",
                stage_root: "/tmp/stage",
                declared_host_roots: &["/home/alice"],
                existing_arguments: &[],
                custom_rules: &[],
            })
            .expect("non-rustc must succeed with empty non-applicable plan");
            assert!(!plan.applicable);
            assert!(plan.rules.is_empty());
            assert!(plan.rustc_args.is_empty());
        }
        assert!(is_rustc_compiler_path("rustc"));
        assert!(is_rustc_compiler_path("/nix/store/123-rust/bin/rustc"));
        assert!(is_rustc_compiler_path("/opt/rust/bin/rustc.exe"));
    }

    #[test]
    fn planner_rejects_malformed_and_traversal_targets_and_sources() {
        let invalid_targets = [
            "",
            "/build",
            "/build/",
            "/tmp/out",
            "build/work",
            "/build/work/",
            "/build/work/../escape",
            "/build/./work",
            "/build//work",
            "/build/work=bad",
            "/build/work\0bad",
            "/build/work\nbad",
            "/build/work\rbad",
            "/build/work\\bad",
        ];
        for bad_target in invalid_targets {
            assert!(
                validate_canonical_remap_target(bad_target).is_err(),
                "expected target rejection for {bad_target:?}"
            );
            let custom = [CanonicalRemapRule {
                from_prefix: "/tmp/custom".to_string(),
                to_prefix: bad_target.to_string(),
            }];
            let err = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
                compiler_path: Some("/usr/bin/rustc"),
                working_directory: "/tmp/work",
                stage_root: "/tmp/stage",
                declared_host_roots: &[],
                existing_arguments: &[],
                custom_rules: &custom,
            })
            .expect_err("plan must reject invalid custom target");
            assert!(err.code().starts_with("canonical-remap-target-"), "unexpected code: {}", err.code());
        }

        let invalid_sources = [
            "",
            "/",
            "///",
            "relative/path",
            "/tmp/work/../escape",
            "/tmp/work/./dot",
            "/tmp//double",
            "/tmp/with=equals",
            "/tmp/with\0nul",
            "/tmp/with\nnewline",
        ];
        for bad_source in invalid_sources {
            assert!(
                normalize_and_validate_remap_source(bad_source).is_err(),
                "expected source rejection for {bad_source:?}"
            );
        }
    }

    #[test]
    fn entropy_gate_enforces_disabled_advisory_and_fail_closed_policies() {
        let clean_bytes = b"ELF-mock /build/work/src/lib.rs /build/out/libdemo.rlib";
        let leaky_bytes = b"ELF-mock /home/brittonr/repo/src/lib.rs and /tmp/custom-work/src/main.rs";
        let clean_artifacts = [ArtifactEntropyCandidate {
            relative_path: "libdemo.rlib",
            bytes: clean_bytes,
        }];
        let leaky_artifacts = [ArtifactEntropyCandidate {
            relative_path: "libdemo.rlib",
            bytes: leaky_bytes,
        }];
        let forbidden = ["/tmp/custom-work"];

        // 1. Disabled: zero behavioral change even on leaky artifacts.
        let disabled =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::Disabled, &leaky_artifacts, &forbidden);
        assert!(disabled.allow_cache_publication);
        assert!(!disabled.is_blocked());
        assert_eq!(disabled.reason_code, None);
        assert_eq!(disabled.scanned_artifact_count, 0);
        assert_eq!(disabled.total_finding_count, 0);
        assert!(disabled.artifact_reports.is_empty());

        // 2. Advisory: records findings without rejecting cache admission.
        let advisory =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::Advisory, &leaky_artifacts, &forbidden);
        assert!(advisory.allow_cache_publication);
        assert!(!advisory.is_blocked());
        assert_eq!(advisory.reason_code, None);
        assert_eq!(advisory.scanned_artifact_count, 1);
        assert_eq!(advisory.total_finding_count, 2);
        assert_eq!(advisory.artifact_reports.len(), 1);
        assert_eq!(advisory.artifact_reports[0].relative_path, "libdemo.rlib");
        let categories: Vec<EntropyLeakCategory> =
            advisory.artifact_reports[0].findings.iter().map(|f| f.category).collect();
        assert!(categories.contains(&EntropyLeakCategory::HomeDirectoryPath));
        assert!(categories.contains(&EntropyLeakCategory::ForbiddenCustomPrefix));

        // 3. FailClosed on clean artifacts: allows cache publication.
        let fail_closed_clean =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &clean_artifacts, &forbidden);
        assert!(fail_closed_clean.allow_cache_publication);
        assert!(fail_closed_clean.is_clean());
        assert!(!fail_closed_clean.is_blocked());
        assert_eq!(fail_closed_clean.reason_code, None);
        assert_eq!(fail_closed_clean.scanned_artifact_count, 1);
        assert!(fail_closed_clean.artifact_reports.is_empty());

        // 4. FailClosed on leaky artifacts: rejects cache publication with explicit reason code.
        let fail_closed_leaky =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &leaky_artifacts, &forbidden);
        assert!(!fail_closed_leaky.allow_cache_publication);
        assert!(fail_closed_leaky.is_blocked());
        assert!(!fail_closed_leaky.is_clean());
        assert_eq!(fail_closed_leaky.reason_code.as_deref(), Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE));
        assert_eq!(fail_closed_leaky.total_finding_count, 2);
        assert_eq!(fail_closed_leaky.artifact_reports.len(), 1);
        assert_eq!(fail_closed_leaky.artifact_reports[0].findings.len(), 2);
    }

    #[test]
    fn entropy_gate_policy_default_and_serde_roundtrip() {
        assert_eq!(ArtifactEntropyGatePolicy::default(), ArtifactEntropyGatePolicy::Disabled);
        assert!(ArtifactEntropyGatePolicy::Disabled.is_disabled());
        assert!(!ArtifactEntropyGatePolicy::Advisory.is_disabled());
        assert!(!ArtifactEntropyGatePolicy::FailClosed.is_disabled());

        for (policy, expected_json) in [
            (ArtifactEntropyGatePolicy::Disabled, "\"disabled\""),
            (ArtifactEntropyGatePolicy::Advisory, "\"advisory\""),
            (ArtifactEntropyGatePolicy::FailClosed, "\"fail-closed\""),
        ] {
            let encoded = serde_json::to_string(&policy).expect("serialize policy");
            assert_eq!(encoded, expected_json);
            let decoded: ArtifactEntropyGatePolicy = serde_json::from_str(&encoded).expect("deserialize policy");
            assert_eq!(decoded, policy);
        }
    }

    fn build_test_elf64_le(sections: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for &(name, _, _) in sections {
            let offset = u32::try_from(shstrtab.len()).expect("shstrtab offset fits u32");
            name_offsets.push(offset);
            shstrtab.extend_from_slice(name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_offset = u32::try_from(shstrtab.len()).expect("shstrtab name offset fits u32");
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; 64];
        image[0..4].copy_from_slice(b"\x7fELF");
        image[4] = 2; // ELFCLASS64
        image[5] = 1; // ELFDATA2LSB
        image[6] = 1; // EV_CURRENT

        let mut data_offsets = Vec::with_capacity(sections.len());
        for &(_, sh_type, data) in sections {
            let off = u64::try_from(image.len()).expect("offset fits u64");
            data_offsets.push(off);
            if sh_type != 8 {
                image.extend_from_slice(data);
            }
        }
        let shstrtab_data_off = u64::try_from(image.len()).expect("shstrtab off fits u64");
        image.extend_from_slice(&shstrtab);

        let shoff = u64::try_from(image.len()).expect("shoff fits u64");
        let shnum = u16::try_from(sections.len().saturating_add(2)).expect("shnum fits u16");
        let shstrndx = u16::try_from(sections.len().saturating_add(1)).expect("shstrndx fits u16");

        image[40..48].copy_from_slice(&shoff.to_le_bytes());
        image[58..60].copy_from_slice(&64u16.to_le_bytes());
        image[60..62].copy_from_slice(&shnum.to_le_bytes());
        image[62..64].copy_from_slice(&shstrndx.to_le_bytes());

        // SHT_NULL
        image.extend_from_slice(&[0u8; 64]);
        for (idx, &(_, sh_type, data)) in sections.iter().enumerate() {
            let mut shdr = [0u8; 64];
            shdr[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
            shdr[4..8].copy_from_slice(&sh_type.to_le_bytes());
            shdr[24..32].copy_from_slice(&data_offsets[idx].to_le_bytes());
            let sz = u64::try_from(data.len()).expect("size fits u64");
            shdr[32..40].copy_from_slice(&sz.to_le_bytes());
            image.extend_from_slice(&shdr);
        }
        let mut shstr_shdr = [0u8; 64];
        shstr_shdr[0..4].copy_from_slice(&shstrtab_name_offset.to_le_bytes());
        shstr_shdr[4..8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        shstr_shdr[24..32].copy_from_slice(&shstrtab_data_off.to_le_bytes());
        let shstr_sz = u64::try_from(shstrtab.len()).expect("shstrtab size fits u64");
        shstr_shdr[32..40].copy_from_slice(&shstr_sz.to_le_bytes());
        image.extend_from_slice(&shstr_shdr);
        image
    }

    fn build_test_gnu_ar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"!<arch>\n");
        for &(name, payload) in entries {
            let header =
                format!("{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n", format!("{name}/"), 0, 0, 0, 0o644, payload.len());
            assert_eq!(header.len(), 60);
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    #[test]
    fn entropy_gate_detects_elf64_dwarf_debug_str_and_debug_line_str_leaks_and_preserves_canonical_paths() {
        // 1. ELF64 binary with leaks ONLY inside `.debug_str` (`/tmp/...`) and DWARF5 `.debug_line_str`
        //    (non-canonical `/build/...` and custom root `/opt/secret-ci/...`) — notice NO `/home/` or
        //    `/tmp/.tmp` raw literals, proving the DWARF analyzer catches leaks raw scanning misses!
        let leaky_elf = build_test_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_str", 1, b"/build/work/ok.rs\0/tmp/worker-scratch/src/main.rs\0"),
            (
                ".debug_line_str",
                1,
                b"/build/out/bin\0/build/in/0/dep.rs\0/build/ci-worker-7/src/lib.rs\0/opt/secret-ci/mod.rs\0",
            ),
        ]);
        let leaky_candidates = [ArtifactEntropyCandidate {
            relative_path: "bin/app",
            bytes: &leaky_elf,
        }];
        let custom_roots = ["/opt/secret-ci"];

        // Disabled skips scanning completely.
        let disabled =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::Disabled, &leaky_candidates, &custom_roots);
        assert!(disabled.allow_cache_publication);
        assert!(disabled.is_clean());
        assert_eq!(disabled.total_dwarf_leak_count, 0);
        assert!(disabled.artifact_reports.is_empty());

        // Advisory reports structured section-attributed DWARF leaks while allowing publication.
        let advisory =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::Advisory, &leaky_candidates, &custom_roots);
        assert!(advisory.allow_cache_publication);
        assert!(!advisory.is_blocked());
        assert!(!advisory.is_clean());
        assert_eq!(advisory.reason_code, None);
        assert_eq!(advisory.total_dwarf_leak_count, 3);
        assert_eq!(advisory.artifact_reports.len(), 1);
        let dwarf_leaks = &advisory.artifact_reports[0].dwarf_string_path_leaks;
        assert_eq!(dwarf_leaks.len(), 3);
        assert_eq!(dwarf_leaks[0].section_name, ".debug_line_str");
        assert_eq!(dwarf_leaks[0].matched_prefix, "/build/");
        assert_eq!(dwarf_leaks[0].leaked_path, "/build/ci-worker-7/src/lib.rs");
        assert_eq!(dwarf_leaks[1].section_name, ".debug_line_str");
        assert_eq!(dwarf_leaks[1].matched_prefix, "/opt/secret-ci");
        assert_eq!(dwarf_leaks[1].leaked_path, "/opt/secret-ci/mod.rs");
        assert_eq!(dwarf_leaks[2].section_name, ".debug_str");
        assert_eq!(dwarf_leaks[2].matched_prefix, "/tmp/");
        assert_eq!(dwarf_leaks[2].leaked_path, "/tmp/worker-scratch/src/main.rs");

        // FailClosed blocks cache publication with ARTIFACT_ENTROPY_LEAK_REASON_CODE and formats
        // structured telemetry.
        let blocked =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &leaky_candidates, &custom_roots);
        assert!(!blocked.allow_cache_publication);
        assert!(blocked.is_blocked());
        assert!(!blocked.is_clean());
        assert_eq!(blocked.reason_code.as_deref(), Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE));
        assert_eq!(blocked.total_dwarf_leak_count, 3);
        assert!(blocked.total_finding_count >= 3);

        let diag = format_entropy_gate_dwarf_diagnostics(&blocked);
        assert!(diag.contains("artifact=bin/app:section=.debug_line_str:"));
        assert!(diag.contains("path=/build/ci-worker-7/src/lib.rs"));
        assert!(diag.contains("artifact=bin/app:section=.debug_str:"));
        assert!(diag.contains("path=/tmp/worker-scratch/src/main.rs"));

        // 2. Canonical Mantle build paths (`/build/work`, `/build/out`, `/build/in`) in BOTH `.debug_str`
        //    and `.debug_line_str` MUST pass FailClosed with 0 findings and omit DWARF fields in JSON.
        let clean_elf = build_test_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".debug_str", 1, b"/build/work\0/build/work/src/main.rs\0/build/out/app\0"),
            (".debug_line_str", 1, b"/build/work/src/lib.rs\0/build/in/0/dep.rs\0"),
        ]);
        let clean_candidates = [ArtifactEntropyCandidate {
            relative_path: "bin/app",
            bytes: &clean_elf,
        }];
        let clean =
            evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &clean_candidates, &custom_roots);
        assert!(clean.allow_cache_publication);
        assert!(clean.is_clean());
        assert_eq!(clean.total_finding_count, 0);
        assert_eq!(clean.total_dwarf_leak_count, 0);
        assert!(clean.artifact_reports.is_empty());
        assert!(format_entropy_gate_dwarf_diagnostics(&clean).is_empty());

        let clean_json = serde_json::to_string(&clean).expect("serialize clean outcome");
        assert!(!clean_json.contains("total_dwarf_leak_count"));
        assert!(!clean_json.contains("dwarf_string_path_leaks"));
        let roundtrip: ArtifactEntropyGateOutcome =
            serde_json::from_str(&clean_json).expect("deserialize clean outcome");
        assert_eq!(roundtrip, clean);

        // 3. GNU `ar` `.rlib` containing an ELF64 `.o` object with a DWARF `.debug_str` leak fails closed
        //    with `<member>:.debug_str` attribution.
        let rlib = build_test_gnu_ar(&[("lib.rmeta", b"clean-rmeta"), ("unit.rcgu.o", &leaky_elf)]);
        let rlib_outcome = evaluate_artifact_entropy_gate(
            ArtifactEntropyGatePolicy::FailClosed,
            &[ArtifactEntropyCandidate {
                relative_path: "libunit.rlib",
                bytes: &rlib,
            }],
            &[],
        );
        assert!(rlib_outcome.is_blocked());
        assert_eq!(rlib_outcome.reason_code.as_deref(), Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE));
        assert_eq!(rlib_outcome.total_dwarf_leak_count, 2);
        let rlib_sections: Vec<&str> = rlib_outcome.artifact_reports[0]
            .dwarf_string_path_leaks
            .iter()
            .map(|l| l.section_name.as_str())
            .collect();
        assert_eq!(rlib_sections, vec!["unit.rcgu.o:.debug_line_str", "unit.rcgu.o:.debug_str"]);

        // 4. Corrupt ELF64 (invalid `.shstrtab` index, truncated section headers) and non-ELF files never
        //    panic and never corrupt clean non-ELF evaluation.
        let mut corrupt_shstr = clean_elf.clone();
        corrupt_shstr[62..64].copy_from_slice(&999u16.to_le_bytes());
        let truncated_elf = &clean_elf[..72];
        let edge_candidates = [
            ArtifactEntropyCandidate {
                relative_path: "corrupt_shstr.elf",
                bytes: &corrupt_shstr,
            },
            ArtifactEntropyCandidate {
                relative_path: "truncated.elf",
                bytes: truncated_elf,
            },
            ArtifactEntropyCandidate {
                relative_path: "plain.txt",
                bytes: b"ordinary non-elf artifact /build/work/ok.rs",
            },
        ];
        let edge_outcome = evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &edge_candidates, &[]);
        assert!(edge_outcome.allow_cache_publication);
        assert!(edge_outcome.is_clean());
        assert_eq!(edge_outcome.total_dwarf_leak_count, 0);
        assert_eq!(edge_outcome.scanned_artifact_count, 3);
    }

    #[test]
    fn format_dwarf_diagnostics_sanitizes_control_c1_bidi_and_truncates_oversized_utf8_cleanly() {
        // 1. All 4 interpolated fields escape C0 (`\n`, `\r`, `\x1b`, `\0`), C1 (`\u{009b}`), line
        //    separators (`\u{2028}`), and BiDi overrides (`\u{202e}`, `\u{2066}`).
        let hostile_outcome = ArtifactEntropyGateOutcome {
            policy: ArtifactEntropyGatePolicy::FailClosed,
            allow_cache_publication: false,
            reason_code: Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()),
            scanned_artifact_count: 1,
            total_finding_count: 1,
            total_dwarf_leak_count: 1,
            truncated: false,
            artifact_reports: vec![ArtifactEntropyLeakReport {
                relative_path: "bin/a\nb\rc\x1b[31m.elf".to_string(),
                artifact_blake3: "0".repeat(64),
                findings: Vec::new(),
                dwarf_string_path_leaks: vec![DwarfStringPathLeak {
                    section_name: "evil\u{009b}member\n.o:.debug_str".to_string(),
                    byte_offset: 17,
                    matched_prefix: "/home/\u{202e}spoof".to_string(),
                    leaked_path: "/home/alice/\u{2028}\u{2066}\u{202e}src/lib.rs".to_string(),
                }],
                compressed_dwarf_sections: Vec::new(),
            }],
        };

        let formatted = format_entropy_gate_dwarf_diagnostics(&hostile_outcome);
        let lines: Vec<&str> = formatted.lines().collect();
        assert_eq!(lines.len(), 1, "embedded newlines MUST NOT forge extra diagnostic lines: {formatted:?}");
        assert!(formatted.ends_with('\n'));
        let body = lines[0];
        assert!(
            body.chars().all(|ch| !is_unsafe_diagnostic_char(ch)),
            "formatted line MUST contain zero raw control/C1/BiDi chars: {body:?}"
        );
        assert!(body.contains("\\u{a}"));
        assert!(body.contains("\\u{d}"));
        assert!(body.contains("\\u{1b}"));
        assert!(body.contains("\\u{9b}"));
        assert!(body.contains("\\u{2028}"));
        assert!(body.contains("\\u{202e}"));
        assert!(body.contains("\\u{2066}"));

        // 2. Oversized first line with multi-byte UTF-8 truncates cleanly at a UTF-8 boundary and never
        //    skips ahead to emit a later report out of order.
        let huge_path = format!("/home/{}", "é".repeat(MAX_DWARF_DIAGNOSTIC_BYTES));
        let oversized_outcome = ArtifactEntropyGateOutcome {
            policy: ArtifactEntropyGatePolicy::FailClosed,
            allow_cache_publication: false,
            reason_code: Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()),
            scanned_artifact_count: 2,
            total_finding_count: 2,
            total_dwarf_leak_count: 2,
            truncated: false,
            artifact_reports: vec![
                ArtifactEntropyLeakReport {
                    relative_path: "a-first.elf".to_string(),
                    artifact_blake3: "1".repeat(64),
                    findings: Vec::new(),
                    dwarf_string_path_leaks: vec![DwarfStringPathLeak {
                        section_name: ".debug_str".to_string(),
                        byte_offset: 0,
                        matched_prefix: "/home/".to_string(),
                        leaked_path: huge_path,
                    }],
                    compressed_dwarf_sections: Vec::new(),
                },
                ArtifactEntropyLeakReport {
                    relative_path: "z-second.elf".to_string(),
                    artifact_blake3: "2".repeat(64),
                    findings: Vec::new(),
                    dwarf_string_path_leaks: vec![DwarfStringPathLeak {
                        section_name: ".debug_str".to_string(),
                        byte_offset: 0,
                        matched_prefix: "/home/".to_string(),
                        leaked_path: "/home/later/short.rs".to_string(),
                    }],
                    compressed_dwarf_sections: Vec::new(),
                },
            ],
        };
        let truncated_out = format_entropy_gate_dwarf_diagnostics(&oversized_outcome);
        assert!(!truncated_out.is_empty());
        assert!(truncated_out.len() <= MAX_DWARF_DIAGNOSTIC_BYTES);
        assert!(truncated_out.ends_with('\n'));
        assert!(truncated_out.contains("artifact=a-first.elf"));
        assert!(!truncated_out.contains("artifact=z-second.elf"), "outer break MUST preserve order");
    }

    #[test]
    fn entropy_gate_surfaces_compressed_dwarf_sections_without_blocking_clean_artifacts() {
        let zdebug_elf = build_test_elf64_le(&[
            (".text", 1, &[0x90, 0xc3]),
            (".zdebug_str", 1, b"ZLIB\x00\x00\x00\x00\x00\x00\x00\x10\x78\x9c"),
        ]);
        let outcome = evaluate_artifact_entropy_gate(
            ArtifactEntropyGatePolicy::FailClosed,
            &[ArtifactEntropyCandidate {
                relative_path: "bin/compressed",
                bytes: &zdebug_elf,
            }],
            &[],
        );
        assert!(outcome.allow_cache_publication);
        assert!(outcome.is_clean());
        assert_eq!(outcome.total_finding_count, 0);
        assert_eq!(outcome.total_dwarf_leak_count, 0);
        assert_eq!(outcome.artifact_reports.len(), 1);
        assert_eq!(outcome.artifact_reports[0].compressed_dwarf_sections, vec![".zdebug_str".to_string()]);

        let json = serde_json::to_string(&outcome).expect("serialize compressed outcome");
        assert!(json.contains("compressed_dwarf_sections"));
        let decoded: ArtifactEntropyGateOutcome = serde_json::from_str(&json).expect("deserialize compressed outcome");
        assert_eq!(decoded, outcome);
    }
}
