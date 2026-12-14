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
use crate::repro_diff::EntropyLeakFinding;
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

const CANONICAL_TARGET_ROOT_PREFIX: &str = "/build/";
const REMAP_FLAG: &str = "--remap-path-prefix";
const REMAP_FLAG_PREFIX: &str = "--remap-path-prefix=";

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
    pub truncated: bool,
    pub artifact_reports: Vec<ArtifactEntropyLeakReport>,
}

impl ArtifactEntropyGateOutcome {
    /// Returns `true` when zero entropy leaks were detected and scanning was
    /// not truncated.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.total_finding_count == 0 && !self.truncated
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
///   and records all findings while allowing cache publication.
/// - [`ArtifactEntropyGatePolicy::FailClosed`]: scans artifacts via [`scan_artifact_entropy_leaks`]
///   and blocks cache publication with [`ARTIFACT_ENTROPY_LEAK_REASON_CODE`] whenever any ambient
///   path or forbidden prefix leak is detected.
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
    let mut artifact_reports = Vec::new();

    for artifact in ordered.into_iter().take(scan_count) {
        let findings = scan_artifact_entropy_leaks(artifact.bytes, forbidden_prefixes);
        if !findings.is_empty() {
            total_finding_count = total_finding_count.saturating_add(findings.len());
            let artifact_blake3 = blake3::hash(artifact.bytes).to_hex().to_string();
            artifact_reports.push(ArtifactEntropyLeakReport {
                relative_path: artifact.relative_path.to_string(),
                artifact_blake3,
                findings,
            });
        }
    }

    let (allow_cache_publication, reason_code) = match policy {
        ArtifactEntropyGatePolicy::Disabled => unreachable!("handled above"),
        ArtifactEntropyGatePolicy::Advisory => (true, None),
        ArtifactEntropyGatePolicy::FailClosed => {
            if total_finding_count > 0 {
                (false, Some(ARTIFACT_ENTROPY_LEAK_REASON_CODE.to_string()))
            } else if truncated {
                (false, Some(ARTIFACT_ENTROPY_GATE_LIMIT_REASON_CODE.to_string()))
            } else {
                (true, None)
            }
        }
    };

    assert_eq!(reason_code.is_some(), !allow_cache_publication);

    ArtifactEntropyGateOutcome {
        policy,
        allow_cache_publication,
        reason_code,
        scanned_artifact_count: scan_count,
        total_finding_count,
        truncated,
        artifact_reports,
    }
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
}
