#![forbid(unsafe_code)]
//! Wave 7 Mantle Hyper-Store commit promotion core (`mantle-vcs`).
//!
//! Pure `#![no_std]` + `alloc` orchestrator that wires Mantle's existing
//! cryptographic quorum engine (`quorum.rs`), structural reproducibility diff
//! and adversarial perturbation oracle (`repro_diff.rs`), canonical path remap
//! and DWARF5 entropy gate (`canonical_remap.rs`), `.rmeta` ABI early-cutoff
//! engine (`early_cutoff.rs`), and 5/6-format artifact auto-canonicalizer
//! (`canonical_archive.rs`) into fail-closed `mantle-vcs` commit promotion.
//!
//! Performs zero filesystem, environment, clock, process, or network I/O.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::MAX_RELATIVE_PATH_BYTES;
use crate::canonical_ar::ArCanonicalizeOptions;
use crate::canonical_archive::ArtifactCanonicalizeError;
use crate::canonical_archive::ArtifactFormat;
use crate::canonical_archive::canonicalize_if_known_artifact;
use crate::canonical_remap::ArtifactEntropyCandidate;
use crate::canonical_remap::ArtifactEntropyGateOutcome;
use crate::canonical_remap::ArtifactEntropyGatePolicy;
use crate::canonical_remap::CanonicalRemapInput;
use crate::canonical_remap::CanonicalRemapPlan;
use crate::canonical_remap::evaluate_artifact_entropy_gate;
use crate::canonical_remap::plan_canonical_rustc_remap_args;
use crate::early_cutoff::ChangedAbiDependency;
use crate::early_cutoff::EarlyCutoffDecision;
use crate::early_cutoff::EarlyCutoffError;
use crate::early_cutoff::EarlyCutoffEvaluationInput;
use crate::early_cutoff::canonical_downstream_abi_frontier_digest;
use crate::early_cutoff::evaluate_early_cutoff;
use crate::error::RustCacheError;
use crate::quorum::MAX_ATTESTATIONS_PER_EVALUATION;
use crate::quorum::QuorumError;
use crate::quorum::QuorumEvaluationOutcome;
use crate::quorum::QuorumPromotionPolicy;
use crate::quorum::QuorumPromotionReceipt;
use crate::quorum::SignedBuilderAttestation;
use crate::quorum::evaluate_quorum_promotion;
use crate::quorum::validate_quorum_policy;
use crate::quorum::verify_builder_attestation;
use crate::repro_diff::PerturbCheckEvalInput;
use crate::repro_diff::PerturbCheckReport;
use crate::repro_diff::PerturbCheckVerdict;
use crate::repro_diff::PerturbationAxis;
use crate::repro_diff::ReproDiffOptions;
use crate::repro_diff::ReproDiffReport;
use crate::repro_diff::classify_artifact_divergence;
use crate::repro_diff::evaluate_perturb_check_results;

/// Schema identifier for Wave 7 Hyper-Store commit promotion bundles.
pub const HYPERSTORE_COMMIT_SCHEMA: &str = "mantle.hyperstore.commit-promotion.v1";

/// Schema identifier for canonicalized commit tree summaries.
pub const HYPERSTORE_TREE_CANON_SCHEMA: &str = "mantle.hyperstore.tree-canonicalization.v1";

/// Canonical status token emitted when N-of-M distinct builders attest identical `(drv_id, tree_id)`.
pub const QUORUM_STATUS_ATTESTED: &str = "QUORUM_STATUS=ATTESTED";

/// Canonical status token emitted when any verified builder diverges on `(drv_id, tree_id)`.
pub const QUORUM_STATUS_DIVERGED: &str = "QUORUM_STATUS=DIVERGED";

/// Canonical status token emitted when fewer than N distinct builders attest or duplicates occur.
pub const QUORUM_STATUS_INSUFFICIENT: &str = "QUORUM_STATUS=INSUFFICIENT";

/// Default fleet builder roster spanning x86_64-linux, aspen nodes, and aarch64-darwin/linux.
pub const DEFAULT_FLEET_BUILDERS: &[&str] = &[
    "britton-desktop",
    "aspen1",
    "aspen2",
    "aspen3",
    "britton-mac-pro",
];

/// Maximum number of tree entries canonicalized in a single commit tree pass.
pub const MAX_HYPERSTORE_TREE_ENTRIES: usize = 4_096;

/// Maximum byte length of recipe and crate identifiers.
pub const MAX_HYPERSTORE_IDENTIFIER_BYTES: usize = 256;

const HYPERSTORE_TREE_DOMAIN: &[u8] = b"mantle.hyperstore.canonical-tree.v1";
const FIELD_SEPARATOR: u8 = 0;

/// Fail-closed error type for Wave 7 Hyper-Store commit promotion operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperstoreCommitError {
    Quorum(QuorumError),
    EarlyCutoff(EarlyCutoffError),
    Canonicalize {
        relative_path: String,
        source: ArtifactCanonicalizeError,
    },
    Remap(RustCacheError),
    InvalidIdentifier {
        field: &'static str,
        detail: &'static str,
    },
    InvalidBlake3Hex {
        field: &'static str,
        value: String,
    },
    InvalidRelativePath {
        path: String,
    },
    DuplicateTreePath {
        path: String,
    },
    EmptyTree,
    TooManyTreeEntries {
        count: usize,
        max: usize,
    },
}

impl HyperstoreCommitError {
    /// Machine-readable error code for structured diagnostics and receipts.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Quorum(error) => error.code(),
            Self::EarlyCutoff(error) => error.code(),
            Self::Canonicalize { source, .. } => source.code(),
            Self::Remap(_) => "hyperstore-remap-error",
            Self::InvalidIdentifier { .. } => "hyperstore-invalid-identifier",
            Self::InvalidBlake3Hex { .. } => "hyperstore-invalid-blake3-hex",
            Self::InvalidRelativePath { .. } => "hyperstore-invalid-relative-path",
            Self::DuplicateTreePath { .. } => "hyperstore-duplicate-tree-path",
            Self::EmptyTree => "hyperstore-empty-tree",
            Self::TooManyTreeEntries { .. } => "hyperstore-too-many-tree-entries",
        }
    }
}

impl fmt::Display for HyperstoreCommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quorum(error) => write!(formatter, "{error}"),
            Self::EarlyCutoff(error) => write!(formatter, "{error}"),
            Self::Canonicalize { relative_path, source } => {
                write!(formatter, "hyperstore-canonicalize:{relative_path}:{source}")
            }
            Self::Remap(error) => write!(formatter, "hyperstore-remap:{error}"),
            Self::InvalidIdentifier { field, detail } => {
                write!(formatter, "{}:{field}:{detail}", self.code())
            }
            Self::InvalidBlake3Hex { field, value } => {
                write!(formatter, "{}:{field}:{value}", self.code())
            }
            Self::InvalidRelativePath { path } => write!(formatter, "{}:{path}", self.code()),
            Self::DuplicateTreePath { path } => write!(formatter, "{}:{path}", self.code()),
            Self::EmptyTree => formatter.write_str(self.code()),
            Self::TooManyTreeEntries { count, max } => {
                write!(formatter, "{}:{count}>{max}", self.code())
            }
        }
    }
}

impl Error for HyperstoreCommitError {}

impl From<QuorumError> for HyperstoreCommitError {
    fn from(error: QuorumError) -> Self {
        Self::Quorum(error)
    }
}

impl From<EarlyCutoffError> for HyperstoreCommitError {
    fn from(error: EarlyCutoffError) -> Self {
        Self::EarlyCutoff(error)
    }
}

impl From<RustCacheError> for HyperstoreCommitError {
    fn from(error: RustCacheError) -> Self {
        Self::Remap(error)
    }
}

/// Optional per-builder raw artifact payloads used to compute a structural
/// `repro_diff` report when two verified builders disagree on `(drv_id, tree_id)`.
#[derive(Debug, Clone, Default)]
pub struct BuilderArtifactSamples<'a> {
    pub samples_by_builder: BTreeMap<&'a str, &'a [u8]>,
    pub diff_options: ReproDiffOptions<'a>,
}

/// Fail-closed N-of-M Ed25519 builder quorum decision for `mantle-vcs` commit promotion.
// r[impl mantle.hyper.quorum]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HyperstoreQuorumDecision {
    /// At least `N` distinct trusted builders co-signed identical `(drv_id, tree_id)`
    /// with zero duplicates and zero divergences (`QUORUM_STATUS=ATTESTED`).
    Attested {
        status_line: String,
        drv_id: String,
        tree_id: String,
        receipt: QuorumPromotionReceipt,
    },
    /// Verified builders disagreed on `tree_id` or `abi_cutoff_digest_blake3`.
    /// Fails closed and attaches structural `repro_diff` diagnostics whenever
    /// divergent artifact samples are provided.
    DisagreementWithReproDiff {
        status_line: String,
        drv_id: String,
        reference_builder_id: String,
        expected_tree_id: String,
        conflicting_builder_id: String,
        conflicting_tree_id: String,
        abi_cutoff_diverged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repro_diff: Option<Box<ReproDiffReport>>,
    },
    /// Fewer than `N` distinct trusted builders attested, or a duplicate
    /// builder/public-key attestation was rejected fail-closed.
    InsufficientQuorum {
        status_line: String,
        drv_id: String,
        verified_builders: Vec<String>,
        required_builders: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        duplicate_builder_ids: Vec<String>,
    },
}

impl HyperstoreQuorumDecision {
    /// Returns `true` iff the commit achieved `QUORUM_STATUS=ATTESTED`.
    #[must_use]
    pub const fn is_attested(&self) -> bool {
        matches!(self, Self::Attested { .. })
    }

    /// Returns the canonical status line (`QUORUM_STATUS=ATTESTED`,
    /// `QUORUM_STATUS=DIVERGED`, or `QUORUM_STATUS=INSUFFICIENT`).
    #[must_use]
    pub fn status_line(&self) -> &str {
        match self {
            Self::Attested { status_line, .. }
            | Self::DisagreementWithReproDiff { status_line, .. }
            | Self::InsufficientQuorum { status_line, .. } => status_line,
        }
    }
}

/// Evaluate N-of-M Ed25519 builder quorum attestations co-signing `(drv_id, tree_id)`
/// across distinct fleet builders (`britton-desktop`, `aspen1..3`, `britton-mac-pro`).
///
/// Fails closed on:
/// - invalid policy or malformed/untrusted/forged Ed25519 signatures (`Err(HyperstoreCommitError::Quorum(_))`),
/// - any disagreement on `tree_id` or `abi_cutoff_digest_blake3` (`Ok(HyperstoreQuorumDecision::DisagreementWithReproDiff)` with `repro_diff` classification when artifact samples are supplied),
/// - any duplicate `builder_id` or duplicate `public_key_hex` (`Ok(HyperstoreQuorumDecision::InsufficientQuorum)` with `duplicate_builder_ids` populated),
/// - fewer than `policy.min_distinct_builders` distinct attesting builders (`Ok(HyperstoreQuorumDecision::InsufficientQuorum)`).
// r[impl mantle.hyper.quorum]
pub fn evaluate_hyperstore_quorum(
    policy: &QuorumPromotionPolicy,
    expected_drv_id: &str,
    attestations: &[SignedBuilderAttestation],
    artifact_samples: Option<&BuilderArtifactSamples<'_>>,
) -> Result<HyperstoreQuorumDecision, HyperstoreCommitError> {
    validate_quorum_policy(policy)?;
    validate_blake3_hex(expected_drv_id, "expected_drv_id")?;

    if attestations.is_empty() {
        return Ok(HyperstoreQuorumDecision::InsufficientQuorum {
            status_line: QUORUM_STATUS_INSUFFICIENT.to_string(),
            drv_id: expected_drv_id.to_string(),
            verified_builders: Vec::new(),
            required_builders: policy.min_distinct_builders,
            duplicate_builder_ids: Vec::new(),
        });
    }
    if attestations.len() > MAX_ATTESTATIONS_PER_EVALUATION {
        return Err(HyperstoreCommitError::Quorum(QuorumError::TooManyAttestations {
            count: attestations.len(),
            max: MAX_ATTESTATIONS_PER_EVALUATION,
        }));
    }

    // First verify every signature and detect divergences or duplicate builders explicitly.
    let mut reference_builder_id: Option<String> = None;
    let mut reference_tree_id: Option<String> = None;
    let mut reference_abi_cutoff: Option<Option<String>> = None;
    let mut seen_builders = BTreeSet::<String>::new();
    let mut seen_public_keys = BTreeSet::<String>::new();
    let mut duplicate_builders = BTreeSet::<String>::new();

    for attestation in attestations {
        let verified = verify_builder_attestation(policy, attestation)?;
        if verified.payload.action_digest_blake3 != expected_drv_id {
            return Err(HyperstoreCommitError::Quorum(QuorumError::ActionDigestMismatch {
                expected: expected_drv_id.to_string(),
                actual: verified.payload.action_digest_blake3,
                builder_id: verified.payload.builder_id,
            }));
        }

        if let (Some(ref_builder), Some(ref_tree), Some(ref_abi)) =
            (&reference_builder_id, &reference_tree_id, &reference_abi_cutoff)
        {
            let tree_diverged = verified.payload.output_tree_blake3 != *ref_tree;
            let abi_diverged = verified.payload.abi_cutoff_digest_blake3 != *ref_abi;
            if tree_diverged || abi_diverged {
                let repro_diff = artifact_samples.and_then(|samples| {
                    let left = samples.samples_by_builder.get(ref_builder.as_str()).copied()?;
                    let right = samples
                        .samples_by_builder
                        .get(verified.payload.builder_id.as_str())
                        .copied()?;
                    Some(Box::new(classify_artifact_divergence(left, right, &samples.diff_options)))
                });
                return Ok(HyperstoreQuorumDecision::DisagreementWithReproDiff {
                    status_line: QUORUM_STATUS_DIVERGED.to_string(),
                    drv_id: expected_drv_id.to_string(),
                    reference_builder_id: ref_builder.clone(),
                    expected_tree_id: ref_tree.clone(),
                    conflicting_builder_id: verified.payload.builder_id,
                    conflicting_tree_id: verified.payload.output_tree_blake3,
                    abi_cutoff_diverged: abi_diverged,
                    repro_diff,
                });
            }
        } else {
            reference_builder_id = Some(verified.payload.builder_id.clone());
            reference_tree_id = Some(verified.payload.output_tree_blake3.clone());
            reference_abi_cutoff = Some(verified.payload.abi_cutoff_digest_blake3.clone());
        }

        let new_builder = seen_builders.insert(verified.payload.builder_id.clone());
        let new_key = seen_public_keys.insert(verified.public_key_hex);
        if !new_builder || !new_key {
            duplicate_builders.insert(verified.payload.builder_id);
        }
    }

    if !duplicate_builders.is_empty() {
        return Ok(HyperstoreQuorumDecision::InsufficientQuorum {
            status_line: QUORUM_STATUS_INSUFFICIENT.to_string(),
            drv_id: expected_drv_id.to_string(),
            verified_builders: seen_builders.into_iter().collect(),
            required_builders: policy.min_distinct_builders,
            duplicate_builder_ids: duplicate_builders.into_iter().collect(),
        });
    }

    match evaluate_quorum_promotion(policy, expected_drv_id, attestations)? {
        QuorumEvaluationOutcome::Promoted(receipt) => {
            assert_eq!(receipt.action_digest_blake3, expected_drv_id);
            assert!(receipt.attesting_builders.len() >= policy.min_distinct_builders);
            let tree_id = receipt.output_tree_blake3.clone();
            Ok(HyperstoreQuorumDecision::Attested {
                status_line: QUORUM_STATUS_ATTESTED.to_string(),
                drv_id: expected_drv_id.to_string(),
                tree_id,
                receipt,
            })
        }
        QuorumEvaluationOutcome::PendingQuorum {
            verified_builders,
            required_builders,
            ..
        } => Ok(HyperstoreQuorumDecision::InsufficientQuorum {
            status_line: QUORUM_STATUS_INSUFFICIENT.to_string(),
            drv_id: expected_drv_id.to_string(),
            verified_builders,
            required_builders,
            duplicate_builder_ids: Vec::new(),
        }),
    }
}

/// Input bundle for adversarial floating-tip `hermetic_recipe` admission.
// r[impl mantle.hyper.perturb_entropy]
#[derive(Debug, Clone)]
pub struct FloatingTipAdmissionInput<'a> {
    pub recipe_id: &'a str,
    pub drv_id: &'a str,
    pub perturb: PerturbCheckEvalInput<'a>,
    pub remap_input: Option<CanonicalRemapInput<'a>>,
    pub extra_artifacts_to_scan: &'a [ArtifactEntropyCandidate<'a>],
}

/// Fail-closed admission report for a newly proposed floating-tip `hermetic_recipe`.
// r[impl mantle.hyper.perturb_entropy]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloatingTipAdmissionOutcome {
    pub admitted: bool,
    pub recipe_id: String,
    pub drv_id: String,
    pub perturbed_axes: Vec<PerturbationAxis>,
    pub perturb_report: PerturbCheckReport,
    pub entropy_gate: ArtifactEntropyGateOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remap_plan: Option<CanonicalRemapPlan>,
    pub compressed_dwarf_sections: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejection_reasons: Vec<String>,
}

/// Gate a newly admitted floating-tip `hermetic_recipe` on Mantle's adversarial
/// `perturb-check` reproducibility oracle, canonical `--remap-path-prefix`
/// planning, and fail-closed ELF64 DWARF5 `.debug_str`/`.debug_line_str`
/// entropy scanning.
///
/// Always forces `allow_entropy_leaks = false` and `ArtifactEntropyGatePolicy::FailClosed`,
/// requires all 5 perturbation axes (`build-path-length`, `timezone`, `locale`,
/// `source-date-epoch`, `hostname`) to be perturbed, and rejects compressed DWARF
/// string sections fail-closed.
// r[impl mantle.hyper.perturb_entropy]
pub fn evaluate_floating_tip_admission(
    input: FloatingTipAdmissionInput<'_>,
) -> Result<FloatingTipAdmissionOutcome, HyperstoreCommitError> {
    validate_identifier(input.recipe_id, "recipe_id")?;
    validate_blake3_hex(input.drv_id, "drv_id")?;

    let perturbed_axes = input.perturb.profile_a.perturbed_axes_against(&input.perturb.profile_b);

    let mut strict_perturb = input.perturb;
    strict_perturb.allow_entropy_leaks = false;

    let mut scan_candidates = Vec::with_capacity(input.extra_artifacts_to_scan.len().saturating_add(2));
    scan_candidates.push(ArtifactEntropyCandidate {
        relative_path: "perturb/profile-a",
        bytes: strict_perturb.artifact_a,
    });
    scan_candidates.push(ArtifactEntropyCandidate {
        relative_path: "perturb/profile-b",
        bytes: strict_perturb.artifact_b,
    });
    scan_candidates.extend_from_slice(input.extra_artifacts_to_scan);

    let mut forbidden_owned = Vec::<String>::new();
    if let Some(root_a) = strict_perturb.root_a
        && !root_a.is_empty()
    {
        forbidden_owned.push(root_a.to_string());
    }
    if let Some(root_b) = strict_perturb.root_b
        && !root_b.is_empty()
    {
        forbidden_owned.push(root_b.to_string());
    }
    for &lit in strict_perturb.extra_forbidden_literals {
        if !lit.is_empty() {
            forbidden_owned.push(lit.to_string());
        }
    }
    forbidden_owned.sort();
    forbidden_owned.dedup();
    let forbidden_refs: Vec<&str> = forbidden_owned.iter().map(String::as_str).collect();

    let entropy_gate =
        evaluate_artifact_entropy_gate(ArtifactEntropyGatePolicy::FailClosed, &scan_candidates, &forbidden_refs);
    let perturb_report = evaluate_perturb_check_results(strict_perturb);

    let remap_plan = match &input.remap_input {
        Some(remap) => Some(plan_canonical_rustc_remap_args(remap)?),
        None => None,
    };

    let mut compressed_sections = BTreeSet::<String>::new();
    for section in &perturb_report.diff_report.compressed_dwarf_sections {
        compressed_sections.insert(section.clone());
    }
    for report in &entropy_gate.artifact_reports {
        for section in &report.compressed_dwarf_sections {
            compressed_sections.insert(section.clone());
        }
    }
    let compressed_dwarf_sections: Vec<String> = compressed_sections.into_iter().collect();

    let mut rejection_reasons = Vec::new();
    if perturbed_axes.len() < PerturbationAxis::ALL.len() {
        rejection_reasons.push(format!(
            "perturb-check-insufficient-axes:{}/{}",
            perturbed_axes.len(),
            PerturbationAxis::ALL.len()
        ));
    }
    if !perturb_report.canonical_sandbox_enforced {
        rejection_reasons.push("perturb-check-canonical-sandbox-not-enforced".to_string());
    }
    if !perturb_report.canonical_remap_enabled {
        rejection_reasons.push("perturb-check-canonical-remap-not-enabled".to_string());
    }
    if perturb_report.verdict != PerturbCheckVerdict::ReproducibleBitForBit {
        rejection_reasons.push(format!("perturb-check-failed:{}", perturb_report.verdict));
    }
    if entropy_gate.is_blocked() || !entropy_gate.is_clean() {
        let code = entropy_gate
            .reason_code
            .as_deref()
            .unwrap_or("artifact-entropy-gate-blocked");
        rejection_reasons.push(format!(
            "dwarf5-entropy-gate-blocked:{code}:findings={}:dwarf_leaks={}",
            entropy_gate.total_finding_count, entropy_gate.total_dwarf_leak_count
        ));
    }
    if !compressed_dwarf_sections.is_empty() {
        rejection_reasons.push(format!(
            "dwarf5-compressed-sections-unverifiable:{}",
            compressed_dwarf_sections.len()
        ));
    }

    let admitted = rejection_reasons.is_empty();
    assert_eq!(admitted, rejection_reasons.is_empty());

    Ok(FloatingTipAdmissionOutcome {
        admitted,
        recipe_id: input.recipe_id.to_string(),
        drv_id: input.drv_id.to_string(),
        perturbed_axes,
        perturb_report,
        entropy_gate,
        remap_plan,
        compressed_dwarf_sections,
        rejection_reasons,
    })
}

/// Verified `.rmeta` ABI early-cutoff rebase outcome for a downstream Rust crate.
// r[impl mantle.hyper.rmeta_abi_cutoff]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
pub enum HyperstoreRebaseReuseOutcome {
    /// Upstream `.rmeta` ABI frontier is unchanged across private-body edits:
    /// downstream crate reuses its verified artifact tree with zero recompilation.
    LocalHit {
        crate_name: String,
        reused_tree_id: String,
        abi_frontier_digest_blake3: String,
        unchanged_abi_dependencies: usize,
        rlib_body_changed_count: usize,
    },
    /// Upstream public ABI frontier changed: downstream crate must rebuild fail-closed.
    RebuildRequired {
        crate_name: String,
        previous_frontier_digest_blake3: String,
        current_frontier_digest_blake3: String,
        changed_dependencies: Vec<ChangedAbiDependency>,
    },
}

impl HyperstoreRebaseReuseOutcome {
    /// Returns `true` when the rebase achieved a zero-compile `LocalHit`.
    #[must_use]
    pub const fn is_local_hit(&self) -> bool {
        matches!(self, Self::LocalHit { .. })
    }
}

/// Evaluate whether a downstream Rust crate in a `mantle-vcs` rebase achieves
/// zero-compile `LocalHit` reuse via verified `.rmeta` ABI early cutoff.
// r[impl mantle.hyper.rmeta_abi_cutoff]
pub fn evaluate_rmeta_rebase_cutoff(
    crate_name: &str,
    previous_tree_id: &str,
    input: &EarlyCutoffEvaluationInput,
) -> Result<HyperstoreRebaseReuseOutcome, HyperstoreCommitError> {
    validate_identifier(crate_name, "crate_name")?;
    validate_blake3_hex(previous_tree_id, "previous_tree_id")?;

    let previous_frontier = canonical_downstream_abi_frontier_digest(&input.previous_dependencies)?;
    let current_frontier = canonical_downstream_abi_frontier_digest(&input.current_dependencies)?;

    match evaluate_early_cutoff(input)? {
        EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies,
            rlib_body_changed_count,
        } => {
            assert_eq!(previous_frontier, current_frontier);
            Ok(HyperstoreRebaseReuseOutcome::LocalHit {
                crate_name: crate_name.to_string(),
                reused_tree_id: previous_tree_id.to_string(),
                abi_frontier_digest_blake3: current_frontier,
                unchanged_abi_dependencies,
                rlib_body_changed_count,
            })
        }
        EarlyCutoffDecision::RebuildDownstream { changed_dependencies } => {
            Ok(HyperstoreRebaseReuseOutcome::RebuildRequired {
                crate_name: crate_name.to_string(),
                previous_frontier_digest_blake3: previous_frontier,
                current_frontier_digest_blake3: current_frontier,
                changed_dependencies,
            })
        }
    }
}

/// Single file entry in a `mantle-vcs` commit tree submitted to the 5/6-format
/// `#![no_std]` auto-canonicalizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeArtifactInput<'a> {
    pub relative_path: &'a str,
    pub bytes: &'a [u8],
}

/// Per-entry canonicalization summary emitted by [`canonicalize_hyperstore_tree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalizedTreeEntry {
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_format: Option<ArtifactFormat>,
    pub changed: bool,
    pub input_blake3: String,
    pub output_blake3: String,
    pub size_bytes: usize,
}

/// Deterministic summary of running Mantle's `#![no_std]` auto-canonicalizer
/// (`ELF64`, `Mach-O 64`, `GNU ar`, `USTAR tar`, `ZIP`, `RFC-1952 Gzip`) across
/// every entry in a commit tree.
// r[impl mantle.hyper.five_format_canon]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HyperstoreTreeCanonicalizationSummary {
    pub schema: String,
    pub canonical_tree_id: String,
    pub total_entries: usize,
    pub canonicalized_count: usize,
    pub modified_count: usize,
    pub passthrough_count: usize,
    pub formats_canonicalized: BTreeMap<String, usize>,
    pub entries: Vec<CanonicalizedTreeEntry>,
}

/// Combined canonicalized tree blobs and deterministic summary emitted by
/// [`canonicalize_hyperstore_tree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizedTreeOutput {
    pub blobs: Vec<(String, Vec<u8>)>,
    pub summary: HyperstoreTreeCanonicalizationSummary,
}

/// Normalize every recognized binary or archive entry in `entries` using the
/// pure `#![no_std]` auto-canonicalizer (`ar`, `ustar-tar`, `zip`, `gzip`,
/// `elf64-le`, `macho64-le`), pass unrecognized files through verbatim, fail
/// closed on corrupt/hostile artifacts or invalid/duplicate paths, and seal the
/// normalized tree into a canonical order-independent BLAKE3 `canonical_tree_id`.
// r[impl mantle.hyper.five_format_canon]
pub fn canonicalize_hyperstore_tree(
    entries: &[TreeArtifactInput<'_>],
    ar_options: ArCanonicalizeOptions,
) -> Result<CanonicalizedTreeOutput, HyperstoreCommitError> {
    if entries.is_empty() {
        return Err(HyperstoreCommitError::EmptyTree);
    }
    if entries.len() > MAX_HYPERSTORE_TREE_ENTRIES {
        return Err(HyperstoreCommitError::TooManyTreeEntries {
            count: entries.len(),
            max: MAX_HYPERSTORE_TREE_ENTRIES,
        });
    }

    let mut by_path = BTreeMap::<&str, &[u8]>::new();
    for entry in entries {
        validate_tree_relative_path(entry.relative_path)?;
        if by_path.insert(entry.relative_path, entry.bytes).is_some() {
            return Err(HyperstoreCommitError::DuplicateTreePath {
                path: entry.relative_path.to_string(),
            });
        }
    }

    let mut normalized_blobs = Vec::with_capacity(by_path.len());
    let mut summary_entries = Vec::with_capacity(by_path.len());
    let mut formats_canonicalized = BTreeMap::<String, usize>::new();
    let mut canonicalized_count = 0_usize;
    let mut modified_count = 0_usize;
    let mut passthrough_count = 0_usize;

    let mut tree_hasher = blake3::Hasher::new();
    tree_hasher.update(HYPERSTORE_TREE_DOMAIN);
    tree_hasher.update(&[FIELD_SEPARATOR]);
    let entry_count_u64 = u64::try_from(by_path.len()).unwrap_or(u64::MAX);
    tree_hasher.update(&entry_count_u64.to_le_bytes());

    for (relative_path, raw_bytes) in by_path {
        let (final_bytes, entry_summary) =
            match canonicalize_if_known_artifact(raw_bytes, ar_options).map_err(|source| {
                HyperstoreCommitError::Canonicalize {
                    relative_path: relative_path.to_string(),
                    source,
                }
            })? {
                Some((canonical_bytes, report)) => {
                    canonicalized_count = canonicalized_count.saturating_add(1);
                    if report.changed {
                        modified_count = modified_count.saturating_add(1);
                    }
                    let count = formats_canonicalized
                        .entry(report.format.as_str().to_string())
                        .or_insert(0);
                    *count = count.saturating_add(1);
                    let entry = CanonicalizedTreeEntry {
                        relative_path: relative_path.to_string(),
                        detected_format: Some(report.format),
                        changed: report.changed,
                        input_blake3: report.input_blake3,
                        output_blake3: report.output_blake3,
                        size_bytes: canonical_bytes.len(),
                    };
                    (canonical_bytes, entry)
                }
                None => {
                    passthrough_count = passthrough_count.saturating_add(1);
                    let digest = blake3::hash(raw_bytes).to_hex().to_string();
                    let entry = CanonicalizedTreeEntry {
                        relative_path: relative_path.to_string(),
                        detected_format: None,
                        changed: false,
                        input_blake3: digest.clone(),
                        output_blake3: digest,
                        size_bytes: raw_bytes.len(),
                    };
                    (raw_bytes.to_vec(), entry)
                }
            };

        hash_str_field(&mut tree_hasher, b"path", &entry_summary.relative_path);
        hash_str_field(&mut tree_hasher, b"output_blake3", &entry_summary.output_blake3);
        let size_u64 = u64::try_from(entry_summary.size_bytes).unwrap_or(u64::MAX);
        tree_hasher.update(&size_u64.to_le_bytes());

        normalized_blobs.push((relative_path.to_string(), final_bytes));
        summary_entries.push(entry_summary);
    }

    let canonical_tree_id = tree_hasher.finalize().to_hex().to_string();
    assert_eq!(canonical_tree_id.len(), BLAKE3_HEX_CHARS);
    assert_eq!(canonicalized_count.saturating_add(passthrough_count), summary_entries.len());

    let summary = HyperstoreTreeCanonicalizationSummary {
        schema: HYPERSTORE_TREE_CANON_SCHEMA.to_string(),
        canonical_tree_id,
        total_entries: summary_entries.len(),
        canonicalized_count,
        modified_count,
        passthrough_count,
        formats_canonicalized,
        entries: summary_entries,
    };
    Ok(CanonicalizedTreeOutput {
        blobs: normalized_blobs,
        summary,
    })
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), HyperstoreCommitError> {
    if value.is_empty() {
        return Err(HyperstoreCommitError::InvalidIdentifier { field, detail: "empty" });
    }
    if value.len() > MAX_HYPERSTORE_IDENTIFIER_BYTES {
        return Err(HyperstoreCommitError::InvalidIdentifier {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(HyperstoreCommitError::InvalidIdentifier {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

fn validate_blake3_hex(value: &str, field: &'static str) -> Result<(), HyperstoreCommitError> {
    let is_valid = value.len() == BLAKE3_HEX_CHARS
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_valid {
        return Err(HyperstoreCommitError::InvalidBlake3Hex {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn validate_tree_relative_path(path: &str) -> Result<(), HyperstoreCommitError> {
    if path.is_empty()
        || path.len() > MAX_RELATIVE_PATH_BYTES
        || path.starts_with('/')
        || path.contains('\\')
        || path.bytes().any(|byte| byte.is_ascii_control())
        || path
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
    {
        return Err(HyperstoreCommitError::InvalidRelativePath { path: path.to_string() });
    }
    Ok(())
}

fn hash_str_field(hasher: &mut blake3::Hasher, tag: &[u8], value: &str) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    let len_u64 = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use data_encoding::HEXLOWER;
    use ed25519_dalek::SigningKey;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::canonical_tar::CanonicalTarEntry;
    use crate::canonical_tar::CanonicalTarEntryKind;
    use crate::canonical_tar::build_canonical_ustar_tar;
    use crate::canonical_zip::CanonicalZipEntry;
    use crate::canonical_zip::CanonicalZipEntryKind;
    use crate::canonical_zip::build_canonical_zip_archive;
    use crate::early_cutoff::DownstreamAbiDependency;
    use crate::early_cutoff::RustAbiCutoffInput;
    use crate::early_cutoff::compute_abi_cutoff_digest;
    use crate::quorum::BuilderAttestationPayload;
    use crate::quorum::RUST_BUILDER_ATTESTATION_SCHEMA;
    use crate::quorum::TrustedBuilderKey;
    use crate::quorum::sign_builder_attestation;
    use crate::repro_diff::DivergenceCategory;
    use crate::repro_diff::default_adversarial_perturbation_pair;

    fn hash_hex(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn hash_bytes(label: &[u8]) -> [u8; 32] {
        *blake3::hash(label).as_bytes()
    }

    fn fleet_policy_and_keys() -> (QuorumPromotionPolicy, Vec<(&'static str, &'static str, SigningKey)>) {
        let roster = [
            ("britton-desktop", "key-desktop-v1", [0x11_u8; 32]),
            ("aspen1", "key-aspen1-v1", [0x22_u8; 32]),
            ("aspen2", "key-aspen2-v1", [0x33_u8; 32]),
            ("aspen3", "key-aspen3-v1", [0x44_u8; 32]),
            ("britton-mac-pro", "key-macpro-v1", [0x55_u8; 32]),
        ];
        let mut trusted_builders = Vec::new();
        let mut keys = Vec::new();
        for (builder_id, key_id, seed) in roster {
            let signing_key = SigningKey::from_bytes(&seed);
            let public_key_hex = HEXLOWER.encode(&signing_key.verifying_key().to_bytes());
            trusted_builders.push(TrustedBuilderKey {
                builder_id: builder_id.to_string(),
                key_id: key_id.to_string(),
                public_key_hex,
            });
            keys.push((builder_id, key_id, signing_key));
        }
        let policy = QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders,
            require_abi_cutoff_digest: true,
        };
        (policy, keys)
    }

    fn make_attestation(
        builder_id: &str,
        key_id: &str,
        signing_key: &SigningKey,
        drv_id: &str,
        tree_id: &str,
        abi_digest: &str,
        host_arch: &str,
    ) -> SignedBuilderAttestation {
        let payload = BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_string(),
            action_digest_blake3: drv_id.to_string(),
            output_tree_blake3: tree_id.to_string(),
            abi_cutoff_digest_blake3: Some(abi_digest.to_string()),
            builder_id: builder_id.to_string(),
            host_arch: host_arch.to_string(),
            rustc_version_digest: hash_hex(b"rustc-1.96.0-nightly"),
        };
        sign_builder_attestation(payload, key_id.to_string(), signing_key).expect("sign attestation")
    }

    fn make_minimal_elf64_with_debug_str(debug_str: &[u8]) -> Vec<u8> {
        let shstrtab = b"\0.shstrtab\0.debug_str\0";
        let ehdr_len = 64usize;
        let shstrtab_off = ehdr_len;
        let debug_str_off = shstrtab_off + shstrtab.len();
        let shoff = (debug_str_off + debug_str.len() + 7) & !7;
        let total_len = shoff + 3 * 64;
        let mut buf = vec![0u8; total_len];

        // ELF64 LE header
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        buf[60..62].copy_from_slice(&3u16.to_le_bytes()); // e_shnum
        buf[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx

        buf[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(shstrtab);
        buf[debug_str_off..debug_str_off + debug_str.len()].copy_from_slice(debug_str);

        // Section 1: .shstrtab (SHT_STRTAB = 3)
        let sh1 = shoff + 64;
        buf[sh1..sh1 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[sh1 + 4..sh1 + 8].copy_from_slice(&3u32.to_le_bytes());
        buf[sh1 + 24..sh1 + 32].copy_from_slice(&(shstrtab_off as u64).to_le_bytes());
        buf[sh1 + 32..sh1 + 40].copy_from_slice(&(shstrtab.len() as u64).to_le_bytes());

        // Section 2: .debug_str (SHT_PROGBITS = 1)
        let sh2 = shoff + 128;
        buf[sh2..sh2 + 4].copy_from_slice(&11u32.to_le_bytes());
        buf[sh2 + 4..sh2 + 8].copy_from_slice(&1u32.to_le_bytes());
        buf[sh2 + 24..sh2 + 32].copy_from_slice(&(debug_str_off as u64).to_le_bytes());
        buf[sh2 + 32..sh2 + 40].copy_from_slice(&(debug_str.len() as u64).to_le_bytes());

        buf
    }

    #[test]
    fn quorum_attests_distinct_fleet_builders_and_fails_closed_on_divergence_or_duplicates() {
        let (policy, keys) = fleet_policy_and_keys();
        let drv_id = hash_hex(b"drv-wave7-hyperstore");
        let tree_id = hash_hex(b"tree-canonical-v1");
        let abi_digest = hash_hex(b"abi-rmeta-v1");

        let att_desktop = make_attestation(keys[0].0, keys[0].1, &keys[0].2, &drv_id, &tree_id, &abi_digest, "x86_64-linux");
        let att_macpro = make_attestation(keys[4].0, keys[4].1, &keys[4].2, &drv_id, &tree_id, &abi_digest, "aarch64-linux");

        let decision = evaluate_hyperstore_quorum(&policy, &drv_id, &[att_desktop.clone(), att_macpro], None)
            .expect("quorum evaluation");
        assert!(decision.is_attested());
        assert_eq!(decision.status_line(), QUORUM_STATUS_ATTESTED);
        match decision {
            HyperstoreQuorumDecision::Attested { receipt, .. } => {
                assert_eq!(receipt.attesting_builders, vec!["britton-desktop", "britton-mac-pro"]);
                assert_eq!(receipt.host_arches, vec!["aarch64-linux", "x86_64-linux"]);
            }
            other => panic!("expected Attested, got {other:?}"),
        }

        // Duplicate builder must fail closed even if submitted twice.
        let dup_decision =
            evaluate_hyperstore_quorum(&policy, &drv_id, &[att_desktop.clone(), att_desktop.clone()], None)
                .expect("duplicate evaluation");
        assert!(!dup_decision.is_attested());
        assert_eq!(dup_decision.status_line(), QUORUM_STATUS_INSUFFICIENT);
        match dup_decision {
            HyperstoreQuorumDecision::InsufficientQuorum { duplicate_builder_ids, .. } => {
                assert_eq!(duplicate_builder_ids, vec!["britton-desktop"]);
            }
            other => panic!("expected InsufficientQuorum, got {other:?}"),
        }

        // Disagreement between builders attaches structural repro_diff diagnostics.
        let divergent_tree_id = hash_hex(b"tree-divergent-path-leak");
        let att_aspen1 = make_attestation(keys[1].0, keys[1].1, &keys[1].2, &drv_id, &divergent_tree_id, &abi_digest, "x86_64-linux");
        let clean_bytes = b"clean-artifact-payload";
        let leaked_bytes = b"leaked-/home/brittonr/src-payload";
        let mut samples_by_builder = BTreeMap::new();
        samples_by_builder.insert("britton-desktop", clean_bytes.as_slice());
        samples_by_builder.insert("aspen1", leaked_bytes.as_slice());
        let samples = BuilderArtifactSamples {
            samples_by_builder,
            diff_options: ReproDiffOptions::default(),
        };

        let diverge = evaluate_hyperstore_quorum(&policy, &drv_id, &[att_desktop, att_aspen1], Some(&samples))
            .expect("divergence evaluation");
        assert!(!diverge.is_attested());
        assert_eq!(diverge.status_line(), QUORUM_STATUS_DIVERGED);
        match diverge {
            HyperstoreQuorumDecision::DisagreementWithReproDiff {
                reference_builder_id,
                conflicting_builder_id,
                repro_diff,
                ..
            } => {
                assert_eq!(reference_builder_id, "britton-desktop");
                assert_eq!(conflicting_builder_id, "aspen1");
                let report = repro_diff.expect("repro_diff attached");
                assert!(!report.identical);
                assert_eq!(report.primary_category, DivergenceCategory::PathLeak);
            }
            other => panic!("expected DisagreementWithReproDiff, got {other:?}"),
        }
    }

    #[test]
    fn floating_tip_admission_enforces_perturb_check_and_dwarf5_entropy_gate() {
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();
        let drv_id = hash_hex(b"drv-floating-tip-1");
        let clean_elf = make_minimal_elf64_with_debug_str(b"/build/work/src/lib.rs\0");

        let clean_outcome = evaluate_floating_tip_admission(FloatingTipAdmissionInput {
            recipe_id: "floating-tip-rustc-clean",
            drv_id: &drv_id,
            perturb: PerturbCheckEvalInput {
                profile_a: profile_a.clone(),
                profile_b: profile_b.clone(),
                artifact_a: &clean_elf,
                artifact_b: &clean_elf,
                root_a: Some("/tmp/build-a"),
                root_b: Some("/tmp/build-b-long"),
                extra_forbidden_literals: &[],
                canonical_sandbox_enforced: true,
                canonical_remap_enabled: true,
                canonicalize_ar_enabled: true,
                canonicalize_archives_enabled: true,
                canonicalize_elf_enabled: true,
                allow_entropy_leaks: true, // forced false fail-closed!
                elapsed_a_ms: 12,
                elapsed_b_ms: 14,
            },
            remap_input: Some(CanonicalRemapInput {
                compiler_path: Some("/nix/store/bin/rustc"),
                working_directory: "/home/brittonr/work",
                stage_root: "/tmp/stage-out",
                declared_host_roots: &["/home/brittonr/inputs"],
                existing_arguments: &[],
                custom_rules: &[],
            }),
            extra_artifacts_to_scan: &[],
        })
        .expect("clean floating tip");
        assert!(clean_outcome.admitted);
        assert_eq!(clean_outcome.perturbed_axes.len(), 5);
        assert!(clean_outcome.remap_plan.as_ref().is_some_and(|p| p.applicable));

        // ELF64 DWARF5 .debug_str path leak fails closed even when both builds match bit-for-bit!
        let leaked_elf = make_minimal_elf64_with_debug_str(b"/home/brittonr/secret/lib.rs\0");
        let leaked_outcome = evaluate_floating_tip_admission(FloatingTipAdmissionInput {
            recipe_id: "floating-tip-dwarf-leak",
            drv_id: &drv_id,
            perturb: PerturbCheckEvalInput {
                profile_a,
                profile_b,
                artifact_a: &leaked_elf,
                artifact_b: &leaked_elf,
                root_a: Some("/tmp/build-a"),
                root_b: Some("/tmp/build-b-long"),
                extra_forbidden_literals: &[],
                canonical_sandbox_enforced: true,
                canonical_remap_enabled: true,
                canonicalize_ar_enabled: true,
                canonicalize_archives_enabled: true,
                canonicalize_elf_enabled: true,
                allow_entropy_leaks: true,
                elapsed_a_ms: 12,
                elapsed_b_ms: 14,
            },
            remap_input: None,
            extra_artifacts_to_scan: &[],
        })
        .expect("leaked floating tip");
        assert!(!leaked_outcome.admitted);
        assert_eq!(leaked_outcome.perturb_report.verdict, PerturbCheckVerdict::EntropyLeakDetected);
        assert!(leaked_outcome.entropy_gate.total_dwarf_leak_count >= 1);
    }

    #[test]
    fn rmeta_rebase_cutoff_hits_local_hit_and_tree_canonicalizer_normalizes_formats() {
        let abi_v1 = compute_abi_cutoff_digest(&RustAbiCutoffInput {
            crate_name: "mantle_core".to_string(),
            crate_type: "rlib".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_version_digest: hash_bytes(b"rustc-1.96"),
            rmeta_blake3: hash_bytes(b"rmeta-pub-v1"),
            proc_macro_dylib_blake3: None,
            exported_cfg_flags: BTreeMap::new(),
        })
        .expect("abi v1");

        let reused_tree_id = hash_hex(b"downstream-tree-v1");
        let outcome = evaluate_rmeta_rebase_cutoff("mantle_cli", &reused_tree_id, &EarlyCutoffEvaluationInput {
            previous_dependencies: vec![
                DownstreamAbiDependency::new("mantle_core", "mantle_core", abi_v1.as_hex())
                    .with_rlib_artifact_digest(hash_hex(b"rlib-private-body-v1")),
            ],
            current_dependencies: vec![
                DownstreamAbiDependency::new("mantle_core", "mantle_core", abi_v1.as_hex())
                    .with_rlib_artifact_digest(hash_hex(b"rlib-private-body-v2")),
            ],
        })
        .expect("rebase cutoff");
        assert!(outcome.is_local_hit());
        match outcome {
            HyperstoreRebaseReuseOutcome::LocalHit {
                rlib_body_changed_count,
                unchanged_abi_dependencies,
                ..
            } => {
                assert_eq!(unchanged_abi_dependencies, 1);
                assert_eq!(rlib_body_changed_count, 1);
            }
            other => panic!("expected LocalHit, got {other:?}"),
        }

        // Canonicalize a multi-format tree (ustar tar + zip + gzip + plain source file).
        let tar_bytes = build_canonical_ustar_tar(&[CanonicalTarEntry {
            path: "hello.txt".to_string(),
            kind: CanonicalTarEntryKind::File {
                data: b"hello-world".to_vec(),
                executable: false,
            },
        }])
        .expect("tar");
        let zip_bytes = build_canonical_zip_archive(&[CanonicalZipEntry {
            path: "hello.txt".to_string(),
            kind: CanonicalZipEntryKind::File {
                data: b"hello-world".to_vec(),
                executable: false,
            },
        }])
        .expect("zip");
        // RFC-1952 gzip with non-zero mtime & OS byte that the canonicalizer normalizes.
        let gzip_non_canonical = [
            0x1f, 0x8b, 0x08, 0x00, 0x78, 0x56, 0x34, 0x12, 0x02, 0x03, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];

        let out_a = canonicalize_hyperstore_tree(
            &[
                TreeArtifactInput { relative_path: "dist/pkg.tar", bytes: &tar_bytes },
                TreeArtifactInput { relative_path: "dist/pkg.zip", bytes: &zip_bytes },
                TreeArtifactInput { relative_path: "dist/empty.gz", bytes: &gzip_non_canonical },
                TreeArtifactInput { relative_path: "src/lib.rs", bytes: b"pub fn hi() {}\n" },
            ],
            ArCanonicalizeOptions::default(),
        )
        .expect("canonicalize tree A");

        // Permuted input order + already-canonical gzip produces identical tree_id!
        let out_b = canonicalize_hyperstore_tree(
            &[
                TreeArtifactInput { relative_path: "src/lib.rs", bytes: b"pub fn hi() {}\n" },
                TreeArtifactInput { relative_path: "dist/empty.gz", bytes: &out_a.blobs[0].1 },
                TreeArtifactInput { relative_path: "dist/pkg.zip", bytes: &zip_bytes },
                TreeArtifactInput { relative_path: "dist/pkg.tar", bytes: &tar_bytes },
            ],
            ArCanonicalizeOptions::default(),
        )
        .expect("canonicalize tree B");

        assert_eq!(out_a.blobs.len(), 4);
        assert_eq!(out_b.blobs.len(), 4);
        assert_eq!(out_a.summary.canonical_tree_id, out_b.summary.canonical_tree_id);
        assert_eq!(out_a.summary.canonicalized_count, 3);
        assert_eq!(out_a.summary.modified_count, 1);
        assert_eq!(out_a.summary.passthrough_count, 1);
        assert_eq!(out_a.summary.formats_canonicalized.get("gzip"), Some(&1));
        assert_eq!(out_a.summary.formats_canonicalized.get("ustar-tar"), Some(&1));
        assert_eq!(out_a.summary.formats_canonicalized.get("zip"), Some(&1));
    }
}
