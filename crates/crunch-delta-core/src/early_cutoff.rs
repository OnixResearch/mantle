//! Content-addressed early-cutoff lookup and rebase chain planning.
//!
//! Pure `#![no_std]` + `alloc` decision core: given a verified `drv_id -> tree_id`
//! index, determines whether a rebased commit derivation converges to an
//! already-verified canonical BLAKE3 `tree_id` (`ShortCircuit`) or requires
//! execution (`ReplayRequired`), and marks downstream dependent derivations as
//! eligible for early-cutoff reuse.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use crate::model::DeltaDigest;

/// Required byte length of a canonical lowercase hexadecimal BLAKE3 digest.
pub const EARLY_CUTOFF_DIGEST_HEX_BYTES: u32 = 64;
/// Maximum verified `drv_id -> tree_id` mappings admitted into an [`EarlyCutoffIndex`].
pub const MAX_EARLY_CUTOFF_MAPPINGS: u32 = 65_536;
/// Maximum steps admitted in a single [`plan_rebase_early_cutoff`] invocation.
pub const MAX_REBASE_CHAIN_STEPS: u32 = 4_096;
/// Maximum upstream dependencies declared on one [`RebaseStepInput`].
pub const MAX_STEP_DEPENDENCIES: u32 = 256;

const DIGEST_BYTE_LEN: usize = 32;
const HEX_DIGITS_LOWER: [u8; 16] = *b"0123456789abcdef";

const _: () = assert!(EARLY_CUTOFF_DIGEST_HEX_BYTES == 64);
const _: () = assert!(MAX_EARLY_CUTOFF_MAPPINGS > 0);
const _: () = assert!(MAX_REBASE_CHAIN_STEPS > 0);

/// Fail-closed error type for early-cutoff indexing and rebase planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyCutoffError {
    InvalidDigest {
        field: &'static str,
        value: String,
    },
    Equivocation {
        drv_id: String,
        existing_tree_id: String,
        conflicting_tree_id: String,
    },
    TooManyMappings {
        mapping_count: u64,
        max_mappings: u32,
    },
    ChainTooLong {
        step_count: u64,
        max_steps: u32,
    },
    TooManyDependencies {
        drv_id: String,
        dependency_count: u64,
        max_dependencies: u32,
    },
    DuplicateStepDrv {
        drv_id: String,
    },
}

impl fmt::Display for EarlyCutoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDigest { field, value } => {
                write!(f, "invalid canonical lowercase 64-hex BLAKE3 digest for {field}: '{value}'")
            }
            Self::Equivocation {
                drv_id,
                existing_tree_id,
                conflicting_tree_id,
            } => write!(
                f,
                "equivocation rejected for drv_id '{drv_id}': already mapped to '{existing_tree_id}', \
                 cannot remap to '{conflicting_tree_id}'"
            ),
            Self::TooManyMappings {
                mapping_count,
                max_mappings,
            } => write!(f, "early-cutoff index mapping count {mapping_count} exceeds limit {max_mappings}"),
            Self::ChainTooLong { step_count, max_steps } => {
                write!(f, "rebase chain length {step_count} exceeds limit {max_steps}")
            }
            Self::TooManyDependencies {
                drv_id,
                dependency_count,
                max_dependencies,
            } => write!(
                f,
                "rebase step '{drv_id}' dependency count {dependency_count} exceeds limit {max_dependencies}"
            ),
            Self::DuplicateStepDrv { drv_id } => {
                write!(f, "rebase chain contains duplicate step drv_id '{drv_id}'")
            }
        }
    }
}

/// Content-addressed early-cutoff decision for a candidate derivation step.
// r[impl mantle.derive_vcs.early_cutoff]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyCutoffDecision {
    ShortCircuit {
        reused_tree_id: String,
        prior_drv_id: String,
    },
    ReplayRequired,
}

impl EarlyCutoffDecision {
    /// Whether this decision short-circuits execution by reusing a verified tree.
    pub fn is_short_circuit(&self) -> bool {
        matches!(self, Self::ShortCircuit { .. })
    }
}

/// Returns `true` iff `value` is a canonical lowercase 64-hex BLAKE3 digest.
pub fn is_canonical_digest_hex(value: &str) -> bool {
    if value.len() != EARLY_CUTOFF_DIGEST_HEX_BYTES as usize {
        return false;
    }
    let is_valid = value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    debug_assert!(!is_valid || value.len() == 64);
    debug_assert!(!is_valid || !value.bytes().any(|byte| byte.is_ascii_uppercase()));
    is_valid
}

fn require_digest_hex(field: &'static str, value: &str) -> Result<(), EarlyCutoffError> {
    if !is_canonical_digest_hex(value) {
        return Err(EarlyCutoffError::InvalidDigest {
            field,
            value: value.to_string(),
        });
    }
    debug_assert_eq!(value.len(), EARLY_CUTOFF_DIGEST_HEX_BYTES as usize);
    debug_assert!(is_canonical_digest_hex(value));
    Ok(())
}

/// Parse a canonical lowercase 64-hex BLAKE3 digest string into a [`DeltaDigest`].
pub fn parse_delta_digest_hex(hex_digest: &str) -> Result<DeltaDigest, EarlyCutoffError> {
    require_digest_hex("digest", hex_digest)?;
    let bytes = hex_digest.as_bytes();
    let mut out = [0_u8; DIGEST_BYTE_LEN];
    for index in 0..DIGEST_BYTE_LEN {
        let hi = decode_lower_hex_nibble(bytes[index.saturating_mul(2)])?;
        let lo = decode_lower_hex_nibble(bytes[index.saturating_mul(2).saturating_add(1)])?;
        out[index] = (hi << 4) | lo;
    }
    debug_assert_eq!(out.len(), DIGEST_BYTE_LEN);
    debug_assert_eq!(bytes.len(), EARLY_CUTOFF_DIGEST_HEX_BYTES as usize);
    Ok(DeltaDigest(out))
}

fn decode_lower_hex_nibble(byte: u8) -> Result<u8, EarlyCutoffError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(EarlyCutoffError::InvalidDigest {
            field: "digest",
            value: String::new(),
        }),
    }
}

/// Format a 32-byte [`DeltaDigest`] as a canonical lowercase 64-hex string.
pub fn format_delta_digest_hex(digest: &DeltaDigest) -> String {
    let mut out = String::with_capacity(EARLY_CUTOFF_DIGEST_HEX_BYTES as usize);
    for byte in digest.0 {
        out.push(HEX_DIGITS_LOWER[usize::from(byte >> 4)] as char);
        out.push(HEX_DIGITS_LOWER[usize::from(byte & 0x0f)] as char);
    }
    debug_assert_eq!(out.len(), EARLY_CUTOFF_DIGEST_HEX_BYTES as usize);
    debug_assert!(is_canonical_digest_hex(&out));
    out
}

/// Verified `drv_id <-> tree_id` index supporting content-addressed early-cutoff lookup.
// r[impl mantle.derive_vcs.early_cutoff]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EarlyCutoffIndex {
    drv_to_tree: BTreeMap<String, String>,
    tree_to_drvs: BTreeMap<String, BTreeSet<String>>,
}

impl EarlyCutoffIndex {
    /// Create an empty early-cutoff index.
    pub fn new() -> Self {
        Self {
            drv_to_tree: BTreeMap::new(),
            tree_to_drvs: BTreeMap::new(),
        }
    }

    /// Record a verified `drv_id -> tree_id` output mapping.
    ///
    /// Returns `Ok(true)` if inserted, `Ok(false)` if the exact mapping was
    /// already present, and `Err(EarlyCutoffError::Equivocation)` if `drv_id`
    /// already maps to a different `tree_id`.
    pub fn record_verified(&mut self, drv_id: &str, tree_id: &str) -> Result<bool, EarlyCutoffError> {
        require_digest_hex("drv_id", drv_id)?;
        require_digest_hex("tree_id", tree_id)?;

        if let Some(existing) = self.drv_to_tree.get(drv_id) {
            if existing == tree_id {
                return Ok(false);
            }
            return Err(EarlyCutoffError::Equivocation {
                drv_id: drv_id.to_string(),
                existing_tree_id: existing.clone(),
                conflicting_tree_id: tree_id.to_string(),
            });
        }

        let next_count = u64::try_from(self.drv_to_tree.len()).unwrap_or(u64::MAX).saturating_add(1);
        if next_count > u64::from(MAX_EARLY_CUTOFF_MAPPINGS) {
            return Err(EarlyCutoffError::TooManyMappings {
                mapping_count: next_count,
                max_mappings: MAX_EARLY_CUTOFF_MAPPINGS,
            });
        }

        self.drv_to_tree.insert(drv_id.to_string(), tree_id.to_string());
        self.tree_to_drvs
            .entry(tree_id.to_string())
            .or_default()
            .insert(drv_id.to_string());
        debug_assert_eq!(self.drv_to_tree.get(drv_id).map(String::as_str), Some(tree_id));
        debug_assert!(self.tree_to_drvs.get(tree_id).is_some_and(|set| set.contains(drv_id)));
        Ok(true)
    }

    /// Forward lookup: return the verified `tree_id` for `drv_id`, if present.
    pub fn tree_id_for_drv(&self, drv_id: &str) -> Result<Option<&str>, EarlyCutoffError> {
        require_digest_hex("drv_id", drv_id)?;
        let found = self.drv_to_tree.get(drv_id).map(String::as_str);
        debug_assert!(found.is_none_or(is_canonical_digest_hex));
        debug_assert!(self.drv_to_tree.len() <= MAX_EARLY_CUTOFF_MAPPINGS as usize);
        Ok(found)
    }

    /// Reverse lookup: return all verified `drv_id`s that produced `tree_id`.
    pub fn prior_drvs_for_tree(&self, tree_id: &str) -> Result<Vec<String>, EarlyCutoffError> {
        require_digest_hex("tree_id", tree_id)?;
        let Some(drvs) = self.tree_to_drvs.get(tree_id) else {
            return Ok(Vec::new());
        };
        let mut result = Vec::with_capacity(drvs.len());
        for drv in drvs {
            result.push(drv.clone());
        }
        debug_assert_eq!(result.len(), drvs.len());
        debug_assert!(result.iter().all(|drv| is_canonical_digest_hex(drv)));
        Ok(result)
    }

    /// Evaluate early-cutoff eligibility when `candidate_drv_id` realizes or
    /// proposes `realized_tree_id`.
    ///
    /// Fails closed on equivocation if `candidate_drv_id` is already bound to a
    /// different `tree_id`. Prefers a distinct previously-verified `prior_drv_id`
    /// when one exists for `realized_tree_id`.
    // r[impl mantle.derive_vcs.early_cutoff]
    pub fn decide(
        &self,
        candidate_drv_id: &str,
        realized_tree_id: &str,
    ) -> Result<EarlyCutoffDecision, EarlyCutoffError> {
        require_digest_hex("candidate_drv_id", candidate_drv_id)?;
        require_digest_hex("realized_tree_id", realized_tree_id)?;

        if let Some(existing_tree_id) = self.drv_to_tree.get(candidate_drv_id)
            && existing_tree_id != realized_tree_id
        {
            return Err(EarlyCutoffError::Equivocation {
                drv_id: candidate_drv_id.to_string(),
                existing_tree_id: existing_tree_id.clone(),
                conflicting_tree_id: realized_tree_id.to_string(),
            });
        }

        let Some(verified_drvs) = self.tree_to_drvs.get(realized_tree_id) else {
            return Ok(EarlyCutoffDecision::ReplayRequired);
        };
        let selected_prior = verified_drvs
            .iter()
            .find(|drv| drv.as_str() != candidate_drv_id)
            .or_else(|| verified_drvs.iter().next());

        let decision = match selected_prior {
            Some(prior_drv_id) => EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: realized_tree_id.to_string(),
                prior_drv_id: prior_drv_id.clone(),
            },
            None => EarlyCutoffDecision::ReplayRequired,
        };
        debug_assert!(!verified_drvs.is_empty() || !decision.is_short_circuit());
        debug_assert!(self.tree_to_drvs.len() <= self.drv_to_tree.len());
        Ok(decision)
    }

    /// Direct cache lookup by `drv_id` alone.
    pub fn decide_by_drv(&self, drv_id: &str) -> Result<EarlyCutoffDecision, EarlyCutoffError> {
        require_digest_hex("drv_id", drv_id)?;
        let decision = match self.drv_to_tree.get(drv_id) {
            Some(reused_tree_id) => EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: reused_tree_id.clone(),
                prior_drv_id: drv_id.to_string(),
            },
            None => EarlyCutoffDecision::ReplayRequired,
        };
        debug_assert_eq!(decision.is_short_circuit(), self.drv_to_tree.contains_key(drv_id));
        debug_assert!(self.drv_to_tree.len() <= MAX_EARLY_CUTOFF_MAPPINGS as usize);
        Ok(decision)
    }

    /// Number of verified `drv_id -> tree_id` mappings stored.
    pub fn mapping_count(&self) -> u32 {
        u32::try_from(self.drv_to_tree.len()).unwrap_or(u32::MAX)
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.drv_to_tree.is_empty()
    }
}

/// One step in a topologically ordered rebased derivation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseStepInput {
    pub new_drv_id: String,
    pub prior_drv_id: Option<String>,
    pub realized_tree_id: Option<String>,
    pub depends_on_drv_ids: Vec<String>,
}

/// Planned early-cutoff outcome for one step in a rebased derivation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseStepOutcome {
    pub new_drv_id: String,
    pub decision: EarlyCutoffDecision,
    pub is_downstream_reusable: bool,
    pub propagated_from_drv_id: Option<String>,
}

/// Aggregated early-cutoff plan for a rebased derivation chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseCutoffPlan {
    pub steps: Vec<RebaseStepOutcome>,
    pub short_circuited_count: u32,
    pub replay_required_count: u32,
    pub downstream_reusable_drvs: Vec<String>,
}

/// Plan early-cutoff short-circuiting across a topologically ordered rebase chain.
///
/// A step short-circuits either directly (its `realized_tree_id` matches an
/// already-verified canonical `tree_id` in `index`, or `new_drv_id` itself is
/// already verified) or via downstream propagation (all of its declared
/// `depends_on_drv_ids` converged/short-circuited and its `prior_drv_id` has a
/// verified `tree_id` in `index`).
// r[impl mantle.derive_vcs.early_cutoff]
pub fn plan_rebase_early_cutoff(
    index: &EarlyCutoffIndex,
    steps: &[RebaseStepInput],
) -> Result<RebaseCutoffPlan, EarlyCutoffError> {
    let step_count = u64::try_from(steps.len()).unwrap_or(u64::MAX);
    if step_count > u64::from(MAX_REBASE_CHAIN_STEPS) {
        return Err(EarlyCutoffError::ChainTooLong {
            step_count,
            max_steps: MAX_REBASE_CHAIN_STEPS,
        });
    }

    let mut seen_drvs: BTreeSet<&str> = BTreeSet::new();
    let mut converged_drvs: BTreeSet<&str> = BTreeSet::new();
    let mut outcomes: Vec<RebaseStepOutcome> = Vec::with_capacity(steps.len());
    let mut downstream_reusable_drvs: Vec<String> = Vec::with_capacity(steps.len());
    let mut short_circuited_count = 0_u32;
    let mut replay_required_count = 0_u32;

    for step in steps {
        validate_rebase_step(step, &mut seen_drvs)?;
        let outcome = evaluate_rebase_step(index, step, &converged_drvs)?;
        if outcome.decision.is_short_circuit() {
            converged_drvs.insert(step.new_drv_id.as_str());
            short_circuited_count = short_circuited_count.saturating_add(1);
        } else {
            replay_required_count = replay_required_count.saturating_add(1);
        }
        if outcome.is_downstream_reusable {
            downstream_reusable_drvs.push(step.new_drv_id.clone());
        }
        outcomes.push(outcome);
    }

    debug_assert_eq!(outcomes.len(), steps.len());
    debug_assert_eq!(
        u64::from(short_circuited_count).saturating_add(u64::from(replay_required_count)),
        step_count
    );
    Ok(RebaseCutoffPlan {
        steps: outcomes,
        short_circuited_count,
        replay_required_count,
        downstream_reusable_drvs,
    })
}

fn validate_rebase_step<'a>(
    step: &'a RebaseStepInput,
    seen_drvs: &mut BTreeSet<&'a str>,
) -> Result<(), EarlyCutoffError> {
    require_digest_hex("new_drv_id", &step.new_drv_id)?;
    if !seen_drvs.insert(step.new_drv_id.as_str()) {
        return Err(EarlyCutoffError::DuplicateStepDrv {
            drv_id: step.new_drv_id.clone(),
        });
    }
    if let Some(prior) = step.prior_drv_id.as_deref() {
        require_digest_hex("prior_drv_id", prior)?;
    }
    if let Some(tree_id) = step.realized_tree_id.as_deref() {
        require_digest_hex("realized_tree_id", tree_id)?;
    }
    let dependency_count = u64::try_from(step.depends_on_drv_ids.len()).unwrap_or(u64::MAX);
    if dependency_count > u64::from(MAX_STEP_DEPENDENCIES) {
        return Err(EarlyCutoffError::TooManyDependencies {
            drv_id: step.new_drv_id.clone(),
            dependency_count,
            max_dependencies: MAX_STEP_DEPENDENCIES,
        });
    }
    for dep_drv_id in &step.depends_on_drv_ids {
        require_digest_hex("depends_on_drv_id", dep_drv_id)?;
    }
    debug_assert!(seen_drvs.contains(step.new_drv_id.as_str()));
    debug_assert!(step.depends_on_drv_ids.len() <= MAX_STEP_DEPENDENCIES as usize);
    Ok(())
}

fn evaluate_rebase_step(
    index: &EarlyCutoffIndex,
    step: &RebaseStepInput,
    converged_drvs: &BTreeSet<&str>,
) -> Result<RebaseStepOutcome, EarlyCutoffError> {
    if let Some(realized_tree_id) = step.realized_tree_id.as_deref() {
        let decision = index.decide(&step.new_drv_id, realized_tree_id)?;
        let is_short = decision.is_short_circuit();
        debug_assert!(is_canonical_digest_hex(realized_tree_id));
        debug_assert!(is_canonical_digest_hex(&step.new_drv_id));
        return Ok(RebaseStepOutcome {
            new_drv_id: step.new_drv_id.clone(),
            decision,
            is_downstream_reusable: is_short,
            propagated_from_drv_id: None,
        });
    }

    let direct_decision = index.decide_by_drv(&step.new_drv_id)?;
    if direct_decision.is_short_circuit() {
        debug_assert!(is_canonical_digest_hex(&step.new_drv_id));
        return Ok(RebaseStepOutcome {
            new_drv_id: step.new_drv_id.clone(),
            decision: direct_decision,
            is_downstream_reusable: true,
            propagated_from_drv_id: None,
        });
    }

    let has_dependencies = !step.depends_on_drv_ids.is_empty();
    let all_deps_converged = has_dependencies
        && step
            .depends_on_drv_ids
            .iter()
            .all(|dep| converged_drvs.contains(dep.as_str()) || index.drv_to_tree.contains_key(dep.as_str()));

    if all_deps_converged
        && let Some(prior_drv_id) = step.prior_drv_id.as_deref()
        && let Some(reused_tree_id) = index.tree_id_for_drv(prior_drv_id)?
    {
        let propagated_from = step
            .depends_on_drv_ids
            .iter()
            .find(|dep| converged_drvs.contains(dep.as_str()))
            .cloned();
        debug_assert!(is_canonical_digest_hex(reused_tree_id));
        debug_assert!(is_canonical_digest_hex(prior_drv_id));
        return Ok(RebaseStepOutcome {
            new_drv_id: step.new_drv_id.clone(),
            decision: EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: reused_tree_id.to_string(),
                prior_drv_id: prior_drv_id.to_string(),
            },
            is_downstream_reusable: true,
            propagated_from_drv_id: propagated_from,
        });
    }

    debug_assert!(is_canonical_digest_hex(&step.new_drv_id));
    Ok(RebaseStepOutcome {
        new_drv_id: step.new_drv_id.clone(),
        decision: EarlyCutoffDecision::ReplayRequired,
        is_downstream_reusable: false,
        propagated_from_drv_id: None,
    })
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn hex(ch: char) -> String {
        ch.to_string().repeat(EARLY_CUTOFF_DIGEST_HEX_BYTES as usize)
    }

    #[test]
    fn early_cutoff_lookup_hits_on_converged_tree_and_misses_on_novel_tree() {
        // r[verify mantle.derive_vcs.early_cutoff]
        let mut index = EarlyCutoffIndex::new();
        let old_drv = hex('a');
        let rebased_drv = hex('b');
        let converged_tree = hex('1');
        let novel_tree = hex('2');

        assert!(index.record_verified(&old_drv, &converged_tree).expect("record old"));
        assert!(!index.record_verified(&old_drv, &converged_tree).expect("idempotent re-record"));

        let hit = index.decide(&rebased_drv, &converged_tree).expect("converged lookup");
        assert_eq!(
            hit,
            EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: converged_tree.clone(),
                prior_drv_id: old_drv.clone(),
            }
        );

        let miss = index.decide(&rebased_drv, &novel_tree).expect("novel lookup");
        assert_eq!(miss, EarlyCutoffDecision::ReplayRequired);
    }

    #[test]
    fn early_cutoff_index_rejects_equivocation_and_malformed_digests() {
        let mut index = EarlyCutoffIndex::new();
        let drv = hex('a');
        let tree_1 = hex('1');
        let tree_2 = hex('2');

        index.record_verified(&drv, &tree_1).expect("record initial");
        assert_eq!(
            index.record_verified(&drv, &tree_2).unwrap_err(),
            EarlyCutoffError::Equivocation {
                drv_id: drv.clone(),
                existing_tree_id: tree_1.clone(),
                conflicting_tree_id: tree_2.clone(),
            }
        );
        assert_eq!(
            index.decide(&drv, &tree_2).unwrap_err(),
            EarlyCutoffError::Equivocation {
                drv_id: drv.clone(),
                existing_tree_id: tree_1,
                conflicting_tree_id: tree_2,
            }
        );
        assert!(matches!(
            index.record_verified(&"A".repeat(64), &hex('3')).unwrap_err(),
            EarlyCutoffError::InvalidDigest { field: "drv_id", .. }
        ));
    }

    #[test]
    fn rebase_chain_short_circuits_downstream_dependents_after_intermediate_convergence() {
        // r[verify mantle.derive_vcs.early_cutoff]
        let mut index = EarlyCutoffIndex::new();
        let old_a = hex('1');
        let old_b = hex('2');
        let old_c = hex('3');
        let tree_a = hex('a');
        let tree_b = hex('b');
        let tree_c = hex('c');
        let new_tree_a = hex('d');

        index.record_verified(&old_a, &tree_a).expect("old_a");
        index.record_verified(&old_b, &tree_b).expect("old_b");
        index.record_verified(&old_c, &tree_c).expect("old_c");

        let new_a = hex('4');
        let new_b = hex('5');
        let new_c = hex('6');

        // Scenario: new_a changes output (miss -> ReplayRequired), new_b runs and
        // converges back to tree_b (hit -> ShortCircuit), so downstream new_c is
        // marked eligible for early-cutoff reuse without replaying!
        let plan = plan_rebase_early_cutoff(
            &index,
            &[
                RebaseStepInput {
                    new_drv_id: new_a.clone(),
                    prior_drv_id: Some(old_a),
                    realized_tree_id: Some(new_tree_a),
                    depends_on_drv_ids: vec![],
                },
                RebaseStepInput {
                    new_drv_id: new_b.clone(),
                    prior_drv_id: Some(old_b.clone()),
                    realized_tree_id: Some(tree_b.clone()),
                    depends_on_drv_ids: vec![new_a.clone()],
                },
                RebaseStepInput {
                    new_drv_id: new_c.clone(),
                    prior_drv_id: Some(old_c.clone()),
                    realized_tree_id: None,
                    depends_on_drv_ids: vec![new_b.clone()],
                },
            ],
        )
        .expect("rebase plan must succeed");

        assert_eq!(plan.replay_required_count, 1);
        assert_eq!(plan.short_circuited_count, 2);
        assert_eq!(plan.steps[0].decision, EarlyCutoffDecision::ReplayRequired);
        assert!(!plan.steps[0].is_downstream_reusable);
        assert_eq!(
            plan.steps[1].decision,
            EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: tree_b,
                prior_drv_id: old_b,
            }
        );
        assert!(plan.steps[1].is_downstream_reusable);
        assert_eq!(
            plan.steps[2].decision,
            EarlyCutoffDecision::ShortCircuit {
                reused_tree_id: tree_c,
                prior_drv_id: old_c,
            }
        );
        assert!(plan.steps[2].is_downstream_reusable);
        assert_eq!(plan.steps[2].propagated_from_drv_id, Some(new_b.clone()));
        assert_eq!(plan.downstream_reusable_drvs, vec![new_b, new_c]);
    }

    #[test]
    fn rebase_chain_forces_downstream_replay_when_upstream_does_not_converge() {
        let mut index = EarlyCutoffIndex::new();
        let old_a = hex('1');
        let old_b = hex('2');
        index.record_verified(&old_a, &hex('a')).expect("old_a");
        index.record_verified(&old_b, &hex('b')).expect("old_b");

        let new_a = hex('4');
        let new_b = hex('5');
        let plan = plan_rebase_early_cutoff(
            &index,
            &[
                RebaseStepInput {
                    new_drv_id: new_a.clone(),
                    prior_drv_id: Some(old_a),
                    realized_tree_id: Some(hex('f')),
                    depends_on_drv_ids: vec![],
                },
                RebaseStepInput {
                    new_drv_id: new_b,
                    prior_drv_id: Some(old_b),
                    realized_tree_id: None,
                    depends_on_drv_ids: vec![new_a],
                },
            ],
        )
        .expect("plan must succeed");

        assert_eq!(plan.short_circuited_count, 0);
        assert_eq!(plan.replay_required_count, 2);
        assert!(plan.downstream_reusable_drvs.is_empty());
        assert_eq!(plan.steps[1].decision, EarlyCutoffDecision::ReplayRequired);
    }

    #[test]
    fn delta_digest_hex_roundtrip_and_rejection() {
        let digest_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let parsed = parse_delta_digest_hex(digest_hex).expect("valid hex");
        assert_eq!(format_delta_digest_hex(&parsed), digest_hex);
        assert!(parse_delta_digest_hex(&digest_hex.to_uppercase()).is_err());
    }
}
