//! Commit-derivation (`mantle.vcs.commit-derivation.v1`) contract admission and canonical `drv_id` hashing.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::digest::BLAKE3_HEX_LENGTH;
use crate::digest::Blake3Digest;
use crate::model::SourceDiagnostic;

/// Schema version identifier for `mantle.vcs.commit-derivation.v1`.
pub const COMMIT_DERIVATION_SCHEMA_V1: &str = "mantle.vcs.commit-derivation.v1";

/// Domain-separation tag for canonical commit-derivation BLAKE3 identities (`drv_id`).
pub const COMMIT_DERIVATION_DOMAIN_V1: &[u8] = b"mantle.vcs.commit-derivation.v1";

/// Maximum parent tree digests admitted in a single commit derivation.
pub const MAX_COMMIT_DERIVATION_PARENTS: usize = 256;

/// Maximum sampler parameter entries admitted in FOD inference provenance.
pub const MAX_FOD_SAMPLER_PARAMS: usize = 64;

/// Maximum byte length of a single FOD sampler parameter key or value.
pub const MAX_FOD_SAMPLER_PARAM_BYTES: usize = 256;

/// Execution mode for a commit derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitDerivationMode {
    HermeticRecipe,
    PijulResidual,
    FodInference,
}

impl CommitDerivationMode {
    /// Canonical snake_case mode name used in wire serialization and hashing.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HermeticRecipe => "hermetic_recipe",
            Self::PijulResidual => "pijul_residual",
            Self::FodInference => "fod_inference",
        }
    }
}

/// Parent-arity topology of a commit derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommitDerivationTopology {
    Root,
    Linear,
    Merge { parent_count: usize },
}

/// Fixed-output derivation provenance for stochastic inference commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FodInferenceProvenance {
    pub expected_tree_id: String,
    pub prompt_digest: String,
    pub model_weights_blake3: String,
    pub sampler_params: BTreeMap<String, String>,
    pub seed: u64,
}

/// Versioned commit-derivation contract (`mantle.vcs.commit-derivation.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitDerivationV1 {
    pub schema_version: String,
    pub parent_tree_ids: Vec<String>,
    pub mode: CommitDerivationMode,
    pub recipe_digest: String,
    pub tool_closure_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fod_provenance: Option<FodInferenceProvenance>,
}

impl CommitDerivationV1 {
    /// Validate all contract invariants fail-closed.
    pub fn validate(&self) -> Result<(), Vec<SourceDiagnostic>> {
        validate_commit_derivation(self)
    }

    /// Validate and compute the deterministic canonical `drv_id`.
    pub fn drv_id(&self) -> Result<Blake3Digest, Vec<SourceDiagnostic>> {
        commit_derivation_id(self)
    }

    /// Classify parent arity (`0` = root, `1` = linear, `>= 2` = merge).
    pub fn topology(&self) -> CommitDerivationTopology {
        match self.parent_tree_ids.len() {
            0 => CommitDerivationTopology::Root,
            1 => CommitDerivationTopology::Linear,
            parent_count => CommitDerivationTopology::Merge { parent_count },
        }
    }
}

/// Admitted commit derivation with its domain-separated canonical `drv_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmittedCommitDerivation {
    pub derivation: CommitDerivationV1,
    pub drv_id: Blake3Digest,
    pub parent_count: usize,
}

impl AdmittedCommitDerivation {
    /// Return the parent-arity topology of the admitted commit derivation.
    pub fn topology(&self) -> CommitDerivationTopology {
        self.derivation.topology()
    }
}

/// Admission outcome: one admitted commit derivation or ordered diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDerivationAdmissionResult {
    pub admitted: Option<AdmittedCommitDerivation>,
    pub diagnostics: Vec<SourceDiagnostic>,
}

/// Returns `true` iff `value` is an exact 64-character lowercase hexadecimal BLAKE3 digest.
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Admit a `CommitDerivationV1`, returning ordered fail-closed diagnostics on any violation.
// r[impl mantle.derive_vcs.contract]
pub fn admit_commit_derivation(derivation: &CommitDerivationV1) -> CommitDerivationAdmissionResult {
    let mut diagnostics = Vec::new();
    check_schema(derivation, &mut diagnostics);
    check_parents(&derivation.parent_tree_ids, &mut diagnostics);
    check_input_digests(derivation, &mut diagnostics);
    check_fod_provenance(derivation.mode, derivation.fod_provenance.as_ref(), &mut diagnostics);

    if !diagnostics.is_empty() {
        return CommitDerivationAdmissionResult {
            admitted: None,
            diagnostics: ordered(diagnostics),
        };
    }

    let drv_id = hash_commit_derivation(derivation);
    debug_assert_eq!(drv_id.as_str().len(), BLAKE3_HEX_LENGTH);

    CommitDerivationAdmissionResult {
        admitted: Some(AdmittedCommitDerivation {
            parent_count: derivation.parent_tree_ids.len(),
            derivation: derivation.clone(),
            drv_id,
        }),
        diagnostics: Vec::new(),
    }
}

/// Validate a `CommitDerivationV1` fail-closed.
// r[impl mantle.derive_vcs.contract]
pub fn validate_commit_derivation(derivation: &CommitDerivationV1) -> Result<(), Vec<SourceDiagnostic>> {
    let result = admit_commit_derivation(derivation);
    if result.admitted.is_some() {
        Ok(())
    } else {
        Err(result.diagnostics)
    }
}

/// Validate `derivation` and compute its canonical domain-separated BLAKE3 `drv_id`.
// r[impl mantle.derive_vcs.contract]
pub fn commit_derivation_id(derivation: &CommitDerivationV1) -> Result<Blake3Digest, Vec<SourceDiagnostic>> {
    let result = admit_commit_derivation(derivation);
    match result.admitted {
        Some(admitted) => Ok(admitted.drv_id),
        None => Err(result.diagnostics),
    }
}

fn check_schema(derivation: &CommitDerivationV1, diagnostics: &mut Vec<SourceDiagnostic>) {
    if derivation.schema_version != COMMIT_DERIVATION_SCHEMA_V1 {
        diagnostics.push(diagnostic(
            "commit-derivation-schema-unsupported",
            "schema_version",
            "schema_version must equal mantle.vcs.commit-derivation.v1",
        ));
    }
}

fn check_parents(parent_tree_ids: &[String], diagnostics: &mut Vec<SourceDiagnostic>) {
    if parent_tree_ids.len() > MAX_COMMIT_DERIVATION_PARENTS {
        diagnostics.push(diagnostic(
            "commit-derivation-parent-bound",
            "parent_tree_ids",
            "parent_tree_ids exceeds the fixed parent bound",
        ));
        return;
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut has_invalid = false;
    let mut has_duplicate = false;
    let mut has_unsorted = false;
    let mut previous: Option<&str> = None;

    for parent in parent_tree_ids {
        if !is_canonical_blake3_hex(parent) {
            has_invalid = true;
        }
        if !seen.insert(parent.as_str()) {
            has_duplicate = true;
        }
        if previous.is_some_and(|prev| prev > parent.as_str()) {
            has_unsorted = true;
        }
        previous = Some(parent.as_str());
    }
    if has_invalid {
        diagnostics.push(diagnostic(
            "commit-derivation-parent-digest-invalid",
            "parent_tree_ids",
            "every parent_tree_id must be canonical lowercase 64-hex BLAKE3",
        ));
    }
    if has_duplicate {
        diagnostics.push(diagnostic(
            "commit-derivation-parent-duplicate",
            "parent_tree_ids",
            "parent_tree_ids must not contain duplicate digests",
        ));
    }
    if has_unsorted {
        diagnostics.push(diagnostic(
            "commit-derivation-parent-unsorted",
            "parent_tree_ids",
            "parent_tree_ids must be sorted ascending",
        ));
    }
}

fn check_input_digests(derivation: &CommitDerivationV1, diagnostics: &mut Vec<SourceDiagnostic>) {
    if !is_canonical_blake3_hex(&derivation.recipe_digest) {
        diagnostics.push(diagnostic(
            "commit-derivation-recipe-digest-invalid",
            "recipe_digest",
            "recipe_digest must be canonical lowercase 64-hex BLAKE3",
        ));
    }
    if !is_canonical_blake3_hex(&derivation.tool_closure_digest) {
        diagnostics.push(diagnostic(
            "commit-derivation-tool-closure-digest-invalid",
            "tool_closure_digest",
            "tool_closure_digest must be canonical lowercase 64-hex BLAKE3",
        ));
    }
}

fn check_fod_provenance(
    mode: CommitDerivationMode,
    fod_provenance: Option<&FodInferenceProvenance>,
    diagnostics: &mut Vec<SourceDiagnostic>,
) {
    match (mode, fod_provenance) {
        (CommitDerivationMode::FodInference, None) => {
            diagnostics.push(diagnostic(
                "commit-derivation-fod-unpinned",
                "fod_provenance",
                "fod_inference derivation requires pinned fod_provenance with expected_tree_id",
            ));
        }
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, Some(_)) => {
            diagnostics.push(diagnostic(
                "commit-derivation-fod-unexpected",
                "fod_provenance",
                "fod_provenance is admitted only for fod_inference derivations",
            ));
        }
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, None) => {}
        (CommitDerivationMode::FodInference, Some(fod)) => {
            if fod.expected_tree_id.is_empty() {
                diagnostics.push(diagnostic(
                    "commit-derivation-fod-unpinned",
                    "fod_provenance.expected_tree_id",
                    "fod_inference expected_tree_id must be non-empty",
                ));
            } else if !is_canonical_blake3_hex(&fod.expected_tree_id) {
                diagnostics.push(diagnostic(
                    "commit-derivation-fod-expected-tree-invalid",
                    "fod_provenance.expected_tree_id",
                    "expected_tree_id must be canonical lowercase 64-hex BLAKE3",
                ));
            }
            if !is_canonical_blake3_hex(&fod.prompt_digest) {
                diagnostics.push(diagnostic(
                    "commit-derivation-fod-prompt-digest-invalid",
                    "fod_provenance.prompt_digest",
                    "prompt_digest must be canonical lowercase 64-hex BLAKE3",
                ));
            }
            if !is_canonical_blake3_hex(&fod.model_weights_blake3) {
                diagnostics.push(diagnostic(
                    "commit-derivation-fod-model-weights-invalid",
                    "fod_provenance.model_weights_blake3",
                    "model_weights_blake3 must be canonical lowercase 64-hex BLAKE3",
                ));
            }
            if fod.sampler_params.len() > MAX_FOD_SAMPLER_PARAMS {
                diagnostics.push(diagnostic(
                    "commit-derivation-fod-sampler-param-bound",
                    "fod_provenance.sampler_params",
                    "sampler_params exceeds the fixed entry bound",
                ));
            } else {
                let all_valid = fod.sampler_params.iter().all(|(key, value)| {
                    !key.is_empty()
                        && key.len() <= MAX_FOD_SAMPLER_PARAM_BYTES
                        && value.len() <= MAX_FOD_SAMPLER_PARAM_BYTES
                        && !key.bytes().any(|byte| byte.is_ascii_control())
                        && !value.bytes().any(|byte| byte.is_ascii_control())
                });
                if !all_valid {
                    diagnostics.push(diagnostic(
                        "commit-derivation-fod-sampler-param-invalid",
                        "fod_provenance.sampler_params",
                        "sampler_params entries must have non-empty bounded keys and no control characters",
                    ));
                }
            }
        }
    }
}

struct CanonicalFrame(blake3::Hasher);

impl CanonicalFrame {
    fn new(domain: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(domain);
        Self(hasher)
    }

    fn bytes(&mut self, label: &str, value: &[u8]) {
        self.part(label.as_bytes());
        self.part(value);
    }

    fn text(&mut self, label: &str, value: &str) {
        self.bytes(label, value.as_bytes());
    }

    fn count(&mut self, label: &str, count: usize) {
        let encoded = u64::try_from(count).unwrap_or(u64::MAX);
        self.bytes(label, &encoded.to_le_bytes());
    }

    fn part(&mut self, value: &[u8]) {
        let length = u64::try_from(value.len()).unwrap_or(u64::MAX);
        self.0.update(&length.to_le_bytes());
        self.0.update(value);
    }

    fn finish(self) -> Blake3Digest {
        let hex = String::from(self.0.finalize().to_hex().as_str());
        match Blake3Digest::parse(hex) {
            Ok(digest) => digest,
            Err(_) => Blake3Digest::from_slice(b""),
        }
    }
}

fn hash_commit_derivation(derivation: &CommitDerivationV1) -> Blake3Digest {
    let mut frame = CanonicalFrame::new(COMMIT_DERIVATION_DOMAIN_V1);
    frame.text("schema_version", &derivation.schema_version);
    frame.count("parent_tree_id_count", derivation.parent_tree_ids.len());
    for parent in &derivation.parent_tree_ids {
        frame.text("parent_tree_id", parent);
    }
    frame.text("mode", derivation.mode.as_str());
    frame.text("recipe_digest", &derivation.recipe_digest);
    frame.text("tool_closure_digest", &derivation.tool_closure_digest);
    match &derivation.fod_provenance {
        None => {
            frame.bytes("has_fod_provenance", &[0]);
        }
        Some(fod) => {
            frame.bytes("has_fod_provenance", &[1]);
            frame.text("expected_tree_id", &fod.expected_tree_id);
            frame.text("prompt_digest", &fod.prompt_digest);
            frame.text("model_weights_blake3", &fod.model_weights_blake3);
            frame.count("sampler_param_count", fod.sampler_params.len());
            for (key, value) in &fod.sampler_params {
                frame.text("sampler_param_key", key);
                frame.text("sampler_param_value", value);
            }
            frame.bytes("seed", &fod.seed.to_le_bytes());
        }
    }
    frame.finish()
}

fn diagnostic(code: &str, subject: &str, message: &str) -> SourceDiagnostic {
    debug_assert!(!code.is_empty() && !subject.is_empty() && !message.is_empty());
    SourceDiagnostic {
        code: String::from(code),
        subject: String::from(subject),
        message: String::from(message),
    }
}

fn ordered(mut diagnostics: Vec<SourceDiagnostic>) -> Vec<SourceDiagnostic> {
    diagnostics.sort_by(|left, right| (&left.code, &left.subject).cmp(&(&right.code, &right.subject)));
    diagnostics.dedup();
    debug_assert!(!diagnostics.is_empty());
    diagnostics
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec;

    use super::*;

    fn hex_of(ch: char) -> String {
        let mut value = String::with_capacity(BLAKE3_HEX_LENGTH);
        for _ in 0..BLAKE3_HEX_LENGTH {
            value.push(ch);
        }
        value
    }

    fn linear_hermetic() -> CommitDerivationV1 {
        CommitDerivationV1 {
            schema_version: String::from(COMMIT_DERIVATION_SCHEMA_V1),
            parent_tree_ids: vec![hex_of('1')],
            mode: CommitDerivationMode::HermeticRecipe,
            recipe_digest: hex_of('2'),
            tool_closure_digest: hex_of('3'),
            fod_provenance: None,
        }
    }

    fn fod_derivation() -> CommitDerivationV1 {
        let mut sampler_params = BTreeMap::new();
        sampler_params.insert(String::from("temperature"), String::from("0.2"));
        sampler_params.insert(String::from("top_p"), String::from("0.95"));
        CommitDerivationV1 {
            schema_version: String::from(COMMIT_DERIVATION_SCHEMA_V1),
            parent_tree_ids: vec![hex_of('a')],
            mode: CommitDerivationMode::FodInference,
            recipe_digest: hex_of('b'),
            tool_closure_digest: hex_of('c'),
            fod_provenance: Some(FodInferenceProvenance {
                expected_tree_id: hex_of('d'),
                prompt_digest: hex_of('e'),
                model_weights_blake3: hex_of('f'),
                sampler_params,
                seed: 42,
            }),
        }
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn admits_root_linear_merge_and_fod_commit_derivations() {
        let mut root = linear_hermetic();
        root.parent_tree_ids.clear();
        let root_res = admit_commit_derivation(&root);
        let root_admitted = root_res.admitted.expect("root commits admit");
        assert_eq!(root_admitted.topology(), CommitDerivationTopology::Root);

        let linear_res = admit_commit_derivation(&linear_hermetic());
        let linear_admitted = linear_res.admitted.expect("linear commits admit");
        assert_eq!(linear_admitted.topology(), CommitDerivationTopology::Linear);

        let mut merge = linear_hermetic();
        merge.parent_tree_ids = vec![hex_of('1'), hex_of('4')];
        let merge_res = admit_commit_derivation(&merge);
        let merge_admitted = merge_res.admitted.expect("merge commits admit");
        assert_eq!(merge_admitted.topology(), CommitDerivationTopology::Merge { parent_count: 2 });

        let fod_res = admit_commit_derivation(&fod_derivation());
        let fod_admitted = fod_res.admitted.expect("pinned fod commits admit");
        assert_eq!(fod_admitted.drv_id.as_str().len(), BLAKE3_HEX_LENGTH);

        assert_ne!(root_admitted.drv_id, linear_admitted.drv_id);
        assert_ne!(linear_admitted.drv_id, merge_admitted.drv_id);
        assert_ne!(merge_admitted.drv_id, fod_admitted.drv_id);
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn rejects_unsorted_duplicate_parents_and_uppercase_hex() {
        let mut unsorted = linear_hermetic();
        unsorted.parent_tree_ids = vec![hex_of('b'), hex_of('a')];
        let unsorted_err = unsorted.validate().expect_err("unsorted parents fail closed");
        assert!(unsorted_err.iter().any(|d| d.code == "commit-derivation-parent-unsorted"));

        let mut duplicate = linear_hermetic();
        duplicate.parent_tree_ids = vec![hex_of('a'), hex_of('a')];
        let dup_err = duplicate.validate().expect_err("duplicate parents fail closed");
        assert!(dup_err.iter().any(|d| d.code == "commit-derivation-parent-duplicate"));

        let mut upper = linear_hermetic();
        upper.recipe_digest = hex_of('A');
        let upper_err = upper.drv_id().expect_err("uppercase recipe_digest fails closed");
        assert!(upper_err.iter().any(|d| d.code == "commit-derivation-recipe-digest-invalid"));
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn rejects_unpinned_fod_and_unexpected_fod_provenance() {
        let mut unpinned = linear_hermetic();
        unpinned.mode = CommitDerivationMode::FodInference;
        let err = unpinned.drv_id().expect_err("unpinned fod fails closed");
        assert!(err.iter().any(|d| d.code == "commit-derivation-fod-unpinned"));

        let mut unexpected = fod_derivation();
        unexpected.mode = CommitDerivationMode::PijulResidual;
        let err = unexpected.validate().expect_err("fod provenance on pijul fails closed");
        assert!(err.iter().any(|d| d.code == "commit-derivation-fod-unexpected"));
    }
}
