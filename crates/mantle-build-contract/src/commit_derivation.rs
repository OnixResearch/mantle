use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

use crate::BLAKE3_HEX_LENGTH;

/// Schema version identifier for `mantle.vcs.commit-derivation.v1`.
pub const COMMIT_DERIVATION_SCHEMA_V1: &str = "mantle.vcs.commit-derivation.v1";

/// Domain-separation tag for canonical commit-derivation BLAKE3 identities (`drv_id`).
pub const COMMIT_DERIVATION_DOMAIN_V1: &str = "mantle.vcs.commit-derivation.v1";

/// Maximum parent tree digests admitted in a single commit derivation.
pub const MAXIMUM_COMMIT_DERIVATION_PARENTS: usize = 256;

/// Maximum sampler parameter entries admitted in FOD inference provenance.
pub const MAXIMUM_FOD_SAMPLER_PARAMS: usize = 64;

/// Maximum byte length of a single FOD sampler parameter key or value.
pub const MAXIMUM_FOD_SAMPLER_PARAM_BYTES: usize = 256;

/// Execution mode for a commit derivation.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize
)]
#[serde(rename_all = "snake_case")]
pub enum CommitDerivationMode {
    HermeticRecipe,
    PijulResidual,
    FodInference,
}

impl CommitDerivationMode {
    #[must_use]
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
///
/// Pins `expected_tree_id` rather than claiming bit-reproducible stochastic inference.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FodInferenceProvenance {
    pub expected_tree_id: String,
    pub prompt_digest: String,
    pub model_weights_blake3: String,
    pub sampler_params: BTreeMap<String, String>,
    pub seed: u64,
}

/// Versioned commit-derivation contract (`mantle.vcs.commit-derivation.v1`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    /// Validate all structural, digest, parent-ordering, and FOD-pinning invariants fail-closed.
    pub fn validate(&self) -> Result<(), CommitDerivationError> {
        validate_commit_derivation(self)
    }

    /// Compute the deterministic canonical `drv_id` (64-char lowercase BLAKE3 hex) after
    /// validation.
    pub fn drv_id(&self) -> Result<String, CommitDerivationError> {
        commit_derivation_id(self)
    }

    /// Classify parent arity (`0` = root, `1` = linear, `>= 2` = merge).
    #[must_use]
    pub fn topology(&self) -> CommitDerivationTopology {
        match self.parent_tree_ids.len() {
            0 => CommitDerivationTopology::Root,
            1 => CommitDerivationTopology::Linear,
            parent_count => CommitDerivationTopology::Merge { parent_count },
        }
    }
}

/// Fail-closed validation failures for `CommitDerivationV1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitDerivationError {
    UnsupportedSchemaVersion,
    ParentLimitExceeded,
    InvalidParentTreeId,
    DuplicateParentTreeId,
    UnsortedParentTreeIds,
    InvalidRecipeDigest,
    InvalidToolClosureDigest,
    UnpinnedFodInference,
    UnexpectedFodProvenance,
    InvalidExpectedTreeId,
    InvalidPromptDigest,
    InvalidModelWeightsBlake3,
    SamplerParamLimitExceeded,
    InvalidSamplerParam,
}

impl core::fmt::Display for CommitDerivationError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedSchemaVersion => "unsupported commit derivation schema version",
            Self::ParentLimitExceeded => "commit derivation parent_tree_ids exceeds maximum bound",
            Self::InvalidParentTreeId => "parent_tree_id is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::DuplicateParentTreeId => "commit derivation parent_tree_ids contains a duplicate digest",
            Self::UnsortedParentTreeIds => "commit derivation parent_tree_ids must be sorted ascending",
            Self::InvalidRecipeDigest => "recipe_digest is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::InvalidToolClosureDigest => "tool_closure_digest is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::UnpinnedFodInference => {
                "fod_inference derivation requires pinned fod_provenance with expected_tree_id"
            }
            Self::UnexpectedFodProvenance => "fod_provenance is only valid for fod_inference derivations",
            Self::InvalidExpectedTreeId => "expected_tree_id is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::InvalidPromptDigest => "prompt_digest is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::InvalidModelWeightsBlake3 => "model_weights_blake3 is not a canonical lowercase 64-hex BLAKE3 digest",
            Self::SamplerParamLimitExceeded => "fod_provenance sampler_params exceeds maximum entry bound",
            Self::InvalidSamplerParam => {
                "fod_provenance sampler_params contains an empty, oversized, or control-char entry"
            }
        })
    }
}

impl core::error::Error for CommitDerivationError {}

/// Returns `true` iff `value` is an exact 64-character lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_LENGTH && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validate a `CommitDerivationV1` fail-closed.
// r[impl mantle.derive_vcs.contract]
pub fn validate_commit_derivation(derivation: &CommitDerivationV1) -> Result<(), CommitDerivationError> {
    if derivation.schema_version != COMMIT_DERIVATION_SCHEMA_V1 {
        return Err(CommitDerivationError::UnsupportedSchemaVersion);
    }
    validate_parent_tree_ids(&derivation.parent_tree_ids)?;
    if !is_canonical_blake3_hex(&derivation.recipe_digest) {
        return Err(CommitDerivationError::InvalidRecipeDigest);
    }
    if !is_canonical_blake3_hex(&derivation.tool_closure_digest) {
        return Err(CommitDerivationError::InvalidToolClosureDigest);
    }
    validate_fod_provenance(derivation.mode, derivation.fod_provenance.as_ref())?;
    Ok(())
}

fn validate_parent_tree_ids(parent_tree_ids: &[String]) -> Result<(), CommitDerivationError> {
    if parent_tree_ids.len() > MAXIMUM_COMMIT_DERIVATION_PARENTS {
        return Err(CommitDerivationError::ParentLimitExceeded);
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for parent in parent_tree_ids {
        if !is_canonical_blake3_hex(parent) {
            return Err(CommitDerivationError::InvalidParentTreeId);
        }
        if !seen.insert(parent.as_str()) {
            return Err(CommitDerivationError::DuplicateParentTreeId);
        }
    }
    let mut previous: Option<&str> = None;
    for parent in parent_tree_ids {
        if previous.is_some_and(|prev| prev >= parent.as_str()) {
            return Err(CommitDerivationError::UnsortedParentTreeIds);
        }
        previous = Some(parent.as_str());
    }
    Ok(())
}

fn validate_fod_provenance(
    mode: CommitDerivationMode,
    fod_provenance: Option<&FodInferenceProvenance>,
) -> Result<(), CommitDerivationError> {
    match (mode, fod_provenance) {
        (CommitDerivationMode::FodInference, None) => Err(CommitDerivationError::UnpinnedFodInference),
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, Some(_)) => {
            Err(CommitDerivationError::UnexpectedFodProvenance)
        }
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, None) => Ok(()),
        (CommitDerivationMode::FodInference, Some(fod)) => {
            if fod.expected_tree_id.is_empty() {
                return Err(CommitDerivationError::UnpinnedFodInference);
            }
            if !is_canonical_blake3_hex(&fod.expected_tree_id) {
                return Err(CommitDerivationError::InvalidExpectedTreeId);
            }
            if !is_canonical_blake3_hex(&fod.prompt_digest) {
                return Err(CommitDerivationError::InvalidPromptDigest);
            }
            if !is_canonical_blake3_hex(&fod.model_weights_blake3) {
                return Err(CommitDerivationError::InvalidModelWeightsBlake3);
            }
            if fod.sampler_params.len() > MAXIMUM_FOD_SAMPLER_PARAMS {
                return Err(CommitDerivationError::SamplerParamLimitExceeded);
            }
            for (key, value) in &fod.sampler_params {
                let is_key_valid = !key.is_empty()
                    && key.len() <= MAXIMUM_FOD_SAMPLER_PARAM_BYTES
                    && !key.bytes().any(|byte| byte.is_ascii_control());
                let is_value_valid = value.len() <= MAXIMUM_FOD_SAMPLER_PARAM_BYTES
                    && !value.bytes().any(|byte| byte.is_ascii_control());
                if !is_key_valid || !is_value_valid {
                    return Err(CommitDerivationError::InvalidSamplerParam);
                }
            }
            Ok(())
        }
    }
}

struct CanonicalFrame(blake3::Hasher);

impl CanonicalFrame {
    fn new(domain: &str) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(domain.as_bytes());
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
        match u64::try_from(count) {
            Ok(encoded) => self.bytes(label, &encoded.to_le_bytes()),
            Err(_) => self.bytes(label, &u64::MAX.to_le_bytes()),
        }
    }

    fn part(&mut self, value: &[u8]) {
        match u64::try_from(value.len()) {
            Ok(length) => {
                self.0.update(&length.to_le_bytes());
                self.0.update(value);
            }
            Err(_) => {
                self.0.update(&u64::MAX.to_le_bytes());
                self.0.update(value);
            }
        }
    }

    fn finish_hex(self) -> String {
        String::from(self.0.finalize().to_hex().as_str())
    }
}

/// Validate `derivation` and compute its canonical domain-separated BLAKE3 `drv_id`.
///
/// Returns a canonical lowercase 64-character hexadecimal BLAKE3 digest.
// r[impl mantle.derive_vcs.contract]
pub fn commit_derivation_id(derivation: &CommitDerivationV1) -> Result<String, CommitDerivationError> {
    validate_commit_derivation(derivation)?;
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
    Ok(frame.finish_hex())
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::String;
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn hex_of(ch: char) -> String {
        ch.to_string().repeat(BLAKE3_HEX_LENGTH)
    }

    fn linear_hermetic() -> CommitDerivationV1 {
        CommitDerivationV1 {
            schema_version: COMMIT_DERIVATION_SCHEMA_V1.to_string(),
            parent_tree_ids: vec![hex_of('1')],
            mode: CommitDerivationMode::HermeticRecipe,
            recipe_digest: hex_of('2'),
            tool_closure_digest: hex_of('3'),
            fod_provenance: None,
        }
    }

    fn fod_derivation() -> CommitDerivationV1 {
        let mut sampler_params = BTreeMap::new();
        sampler_params.insert("temperature".to_string(), "0.2".to_string());
        sampler_params.insert("top_p".to_string(), "0.95".to_string());
        CommitDerivationV1 {
            schema_version: COMMIT_DERIVATION_SCHEMA_V1.to_string(),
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
    fn root_linear_and_merge_topologies_validate_and_hash_deterministically() {
        let mut root = linear_hermetic();
        root.parent_tree_ids.clear();
        assert_eq!(root.topology(), CommitDerivationTopology::Root);
        let root_id = root.drv_id();
        assert!(root_id.is_ok());

        let linear = linear_hermetic();
        assert_eq!(linear.topology(), CommitDerivationTopology::Linear);
        let linear_id_1 = linear.drv_id();
        let linear_id_2 = commit_derivation_id(&linear);
        assert_eq!(linear_id_1, linear_id_2);
        assert!(linear_id_1.as_ref().is_ok_and(|id| is_canonical_blake3_hex(id)));

        let mut merge = linear_hermetic();
        merge.parent_tree_ids = vec![hex_of('1'), hex_of('4'), hex_of('a')];
        assert_eq!(merge.topology(), CommitDerivationTopology::Merge { parent_count: 3 });
        let merge_id = merge.drv_id();
        assert!(merge_id.is_ok());

        assert_ne!(root_id, linear_id_1);
        assert_ne!(linear_id_1, merge_id);
        assert_ne!(root_id, merge_id);
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn all_three_modes_produce_distinct_drv_ids_and_round_trip_json() {
        let hermetic = linear_hermetic();
        let mut pijul = linear_hermetic();
        pijul.mode = CommitDerivationMode::PijulResidual;
        let fod = fod_derivation();

        let id_h = hermetic.drv_id();
        let id_p = pijul.drv_id();
        let id_f = fod.drv_id();
        assert!(id_h.is_ok() && id_p.is_ok() && id_f.is_ok());
        assert_ne!(id_h, id_p);
        assert_ne!(id_p, id_f);

        let encoded = serde_json::to_string(&fod);
        assert!(encoded.is_ok());
        if let Ok(json) = encoded {
            assert!(json.contains("\"mode\":\"fod_inference\""));
            let decoded: Result<CommitDerivationV1, _> = serde_json::from_str(&json);
            assert_eq!(decoded.ok(), Some(fod));
        }
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn rejects_unsorted_and_duplicate_parent_tree_ids() {
        let mut unsorted = linear_hermetic();
        unsorted.parent_tree_ids = vec![hex_of('b'), hex_of('a')];
        assert_eq!(unsorted.validate(), Err(CommitDerivationError::UnsortedParentTreeIds));
        assert_eq!(unsorted.drv_id(), Err(CommitDerivationError::UnsortedParentTreeIds));

        let mut duplicate = linear_hermetic();
        duplicate.parent_tree_ids = vec![hex_of('a'), hex_of('a')];
        assert_eq!(duplicate.validate(), Err(CommitDerivationError::DuplicateParentTreeId));

        let mut non_adjacent_duplicate = linear_hermetic();
        non_adjacent_duplicate.parent_tree_ids = vec![hex_of('b'), hex_of('a'), hex_of('b')];
        assert_eq!(non_adjacent_duplicate.validate(), Err(CommitDerivationError::DuplicateParentTreeId));
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn rejects_unpinned_or_malformed_fod_inference_and_unexpected_fod_provenance() {
        let mut missing_fod = linear_hermetic();
        missing_fod.mode = CommitDerivationMode::FodInference;
        assert_eq!(missing_fod.validate(), Err(CommitDerivationError::UnpinnedFodInference));
        assert_eq!(missing_fod.drv_id(), Err(CommitDerivationError::UnpinnedFodInference));

        let mut empty_expected = fod_derivation();
        if let Some(fod) = &mut empty_expected.fod_provenance {
            fod.expected_tree_id.clear();
        }
        assert_eq!(empty_expected.validate(), Err(CommitDerivationError::UnpinnedFodInference));

        let mut bad_expected = fod_derivation();
        if let Some(fod) = &mut bad_expected.fod_provenance {
            fod.expected_tree_id = hex_of('D');
        }
        assert_eq!(bad_expected.validate(), Err(CommitDerivationError::InvalidExpectedTreeId));

        let mut bad_prompt = fod_derivation();
        if let Some(fod) = &mut bad_prompt.fod_provenance {
            fod.prompt_digest = "not-hex".to_string();
        }
        assert_eq!(bad_prompt.validate(), Err(CommitDerivationError::InvalidPromptDigest));

        let mut bad_weights = fod_derivation();
        if let Some(fod) = &mut bad_weights.fod_provenance {
            fod.model_weights_blake3 = format!("b3:{}", hex_of('f'));
        }
        assert_eq!(bad_weights.validate(), Err(CommitDerivationError::InvalidModelWeightsBlake3));

        let mut unexpected_fod = fod_derivation();
        unexpected_fod.mode = CommitDerivationMode::HermeticRecipe;
        assert_eq!(unexpected_fod.validate(), Err(CommitDerivationError::UnexpectedFodProvenance));
    }

    // r[verify mantle.derive_vcs.contract]
    #[test]
    fn rejects_uppercase_malformed_digests_and_schema_drift() {
        let mut wrong_schema = linear_hermetic();
        wrong_schema.schema_version = "mantle.vcs.commit-derivation.v2".to_string();
        assert_eq!(wrong_schema.validate(), Err(CommitDerivationError::UnsupportedSchemaVersion));

        let mut upper_parent = linear_hermetic();
        upper_parent.parent_tree_ids = vec![hex_of('A')];
        assert_eq!(upper_parent.validate(), Err(CommitDerivationError::InvalidParentTreeId));

        let mut short_recipe = linear_hermetic();
        short_recipe.recipe_digest = "abcdef".to_string();
        assert_eq!(short_recipe.validate(), Err(CommitDerivationError::InvalidRecipeDigest));

        let mut prefixed_tool = linear_hermetic();
        prefixed_tool.tool_closure_digest = format!("b3:{}", hex_of('3'));
        assert_eq!(prefixed_tool.validate(), Err(CommitDerivationError::InvalidToolClosureDigest));
    }

    #[test]
    fn rejects_invalid_sampler_params_and_parent_bound() {
        let mut bad_param = fod_derivation();
        if let Some(fod) = &mut bad_param.fod_provenance {
            fod.sampler_params.insert(String::new(), "0.1".to_string());
        }
        assert_eq!(bad_param.validate(), Err(CommitDerivationError::InvalidSamplerParam));

        let mut ctrl_param = fod_derivation();
        if let Some(fod) = &mut ctrl_param.fod_provenance {
            fod.sampler_params.insert("temp".to_string(), "0.1\n".to_string());
        }
        assert_eq!(ctrl_param.validate(), Err(CommitDerivationError::InvalidSamplerParam));

        let mut too_many_parents = linear_hermetic();
        too_many_parents.parent_tree_ids =
            (0..=MAXIMUM_COMMIT_DERIVATION_PARENTS).map(|idx| format!("{idx:064x}")).collect();
        assert_eq!(too_many_parents.validate(), Err(CommitDerivationError::ParentLimitExceeded));
    }

    #[test]
    fn fod_seed_and_sampler_params_enter_drv_id() {
        let base = fod_derivation();
        let mut diff_seed = fod_derivation();
        if let Some(fod) = &mut diff_seed.fod_provenance {
            fod.seed = 43;
        }
        let mut diff_param = fod_derivation();
        if let Some(fod) = &mut diff_param.fod_provenance {
            fod.sampler_params.insert("temperature".to_string(), "0.3".to_string());
        }
        assert_ne!(base.drv_id(), diff_seed.drv_id());
        assert_ne!(base.drv_id(), diff_param.drv_id());
    }

    #[test]
    fn golden_drv_id_matches_independent_domain_separated_framing() {
        fn ref_part(hasher: &mut blake3::Hasher, value: &[u8]) {
            let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
            hasher.update(&len.to_le_bytes());
            hasher.update(value);
        }
        fn ref_field(hasher: &mut blake3::Hasher, label: &str, value: &[u8]) {
            ref_part(hasher, label.as_bytes());
            ref_part(hasher, value);
        }

        let linear = linear_hermetic();
        let mut h = blake3::Hasher::new();
        h.update(b"mantle.vcs.commit-derivation.v1");
        ref_field(&mut h, "schema_version", b"mantle.vcs.commit-derivation.v1");
        ref_field(&mut h, "parent_tree_id_count", &1u64.to_le_bytes());
        ref_field(&mut h, "parent_tree_id", hex_of('1').as_bytes());
        ref_field(&mut h, "mode", b"hermetic_recipe");
        ref_field(&mut h, "recipe_digest", hex_of('2').as_bytes());
        ref_field(&mut h, "tool_closure_digest", hex_of('3').as_bytes());
        ref_field(&mut h, "has_fod_provenance", &[0]);
        let expected_linear = h.finalize().to_hex().as_str().to_string();
        assert_eq!(linear.drv_id(), Ok(expected_linear));

        let fod = fod_derivation();
        let mut h_fod = blake3::Hasher::new();
        h_fod.update(b"mantle.vcs.commit-derivation.v1");
        ref_field(&mut h_fod, "schema_version", b"mantle.vcs.commit-derivation.v1");
        ref_field(&mut h_fod, "parent_tree_id_count", &1u64.to_le_bytes());
        ref_field(&mut h_fod, "parent_tree_id", hex_of('a').as_bytes());
        ref_field(&mut h_fod, "mode", b"fod_inference");
        ref_field(&mut h_fod, "recipe_digest", hex_of('b').as_bytes());
        ref_field(&mut h_fod, "tool_closure_digest", hex_of('c').as_bytes());
        ref_field(&mut h_fod, "has_fod_provenance", &[1]);
        ref_field(&mut h_fod, "expected_tree_id", hex_of('d').as_bytes());
        ref_field(&mut h_fod, "prompt_digest", hex_of('e').as_bytes());
        ref_field(&mut h_fod, "model_weights_blake3", hex_of('f').as_bytes());
        ref_field(&mut h_fod, "sampler_param_count", &2u64.to_le_bytes());
        ref_field(&mut h_fod, "sampler_param_key", b"temperature");
        ref_field(&mut h_fod, "sampler_param_value", b"0.2");
        ref_field(&mut h_fod, "sampler_param_key", b"top_p");
        ref_field(&mut h_fod, "sampler_param_value", b"0.95");
        ref_field(&mut h_fod, "seed", &42u64.to_le_bytes());
        let expected_fod = h_fod.finalize().to_hex().as_str().to_string();
        assert_eq!(fod.drv_id(), Ok(expected_fod));

        let unknown_field_json = format!(
            "{{\"schema_version\":\"mantle.vcs.commit-derivation.v1\",\"parent_tree_ids\":[],\"mode\":\"hermetic_recipe\",\"recipe_digest\":\"{}\",\"tool_closure_digest\":\"{}\",\"extra\":true}}",
            hex_of('2'),
            hex_of('3')
        );
        assert!(serde_json::from_str::<CommitDerivationV1>(&unknown_field_json).is_err());
    }
}
