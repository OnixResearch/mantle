//! Deterministic commutativity proofs between pairs of typed repository derivations.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::DrvcsError;
use crate::ops::TransformDerivation;
use crate::replay::replay_derivation;
use crate::tree::TreeSnapshot;
use crate::tree::domain_json_digest;
use crate::tree::validate_blake3_digest;

/// Domain separation prefix for canonical commutativity proof digests.
pub const COMMUTATIVITY_PROOF_DOMAIN: &[u8] = b"mantle-drvcs-commutativity-proof-v1\0";

/// Outcome of evaluating both application orders `B(A(base))` and `A(B(base))`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum CommutativityVerdict {
    /// Both orders succeeded and produced identical tree digests.
    Commutative {
        merged_tree_blake3: String,
        disjoint_paths: bool,
    },
    /// Both orders succeeded but converged to different tree states.
    NonCommutative {
        ab_tree_blake3: String,
        ba_tree_blake3: String,
        diverging_paths: Vec<String>,
    },
    /// At least one application order failed closed.
    Conflict {
        order_ab_error: Option<String>,
        order_ba_error: Option<String>,
    },
}

/// Content-addressed witness recording whether two derivations commute on `base`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommutativityProof {
    pub base_tree_blake3: String,
    pub derivation_a_blake3: String,
    pub derivation_b_blake3: String,
    pub ab_tree_blake3: Option<String>,
    pub ba_tree_blake3: Option<String>,
    pub verdict: CommutativityVerdict,
    pub proof_blake3: String,
}

#[derive(Serialize)]
struct ProofDigestPayload<'a> {
    base_tree_blake3: &'a str,
    derivation_a_blake3: &'a str,
    derivation_b_blake3: &'a str,
    ab_tree_blake3: &'a Option<String>,
    ba_tree_blake3: &'a Option<String>,
    verdict: &'a CommutativityVerdict,
}

impl CommutativityProof {
    /// Recompute the domain-separated `proof_blake3` and verify it matches this proof.
    pub fn verify_proof_digest(&self) -> bool {
        if !validate_blake3_digest(&self.proof_blake3) {
            return false;
        }
        let payload = ProofDigestPayload {
            base_tree_blake3: &self.base_tree_blake3,
            derivation_a_blake3: &self.derivation_a_blake3,
            derivation_b_blake3: &self.derivation_b_blake3,
            ab_tree_blake3: &self.ab_tree_blake3,
            ba_tree_blake3: &self.ba_tree_blake3,
            verdict: &self.verdict,
        };
        match domain_json_digest(COMMUTATIVITY_PROOF_DOMAIN, &payload) {
            Ok(expected) => expected == self.proof_blake3,
            Err(_) => false,
        }
    }
}

/// Prove whether `a` and `b` commute on `base` by evaluating both `B'(A(base))`
/// and `A'(B(base))` purely in memory.
pub fn prove_commutativity(
    base: &TreeSnapshot,
    a: &TransformDerivation,
    b: &TransformDerivation,
) -> Result<CommutativityProof, DrvcsError> {
    base.validate()?;
    a.validate()?;
    b.validate()?;

    let base_tree_blake3 = base.tree_blake3();
    if a.parent_tree_blake3 != base_tree_blake3 {
        return Err(DrvcsError::ParentTreeMismatch {
            expected: a.parent_tree_blake3.clone(),
            actual: base_tree_blake3,
        });
    }
    if b.parent_tree_blake3 != base_tree_blake3 {
        return Err(DrvcsError::ParentTreeMismatch {
            expected: b.parent_tree_blake3.clone(),
            actual: base_tree_blake3,
        });
    }

    let derivation_a_blake3 = a.derivation_blake3()?;
    let derivation_b_blake3 = b.derivation_blake3()?;

    let eval_ab = evaluate_pair_order(base, a, b);
    let eval_ba = evaluate_pair_order(base, b, a);

    let (ab_tree_blake3, ba_tree_blake3, verdict) = match (eval_ab, eval_ba) {
        (Ok(ab), Ok(ba)) => {
            if ab.final_digest == ba.final_digest {
                let disjoint_paths = union_paths_are_disjoint(
                    &ab.first_changed_paths,
                    &ba.second_changed_paths,
                    &ba.first_changed_paths,
                    &ab.second_changed_paths,
                );
                let merged_tree_blake3 = ab.final_digest.clone();
                (Some(ab.final_digest), Some(ba.final_digest), CommutativityVerdict::Commutative {
                    merged_tree_blake3,
                    disjoint_paths,
                })
            } else {
                let diverging_paths = ab.final_tree.diff_paths(&ba.final_tree);
                (Some(ab.final_digest.clone()), Some(ba.final_digest.clone()), CommutativityVerdict::NonCommutative {
                    ab_tree_blake3: ab.final_digest,
                    ba_tree_blake3: ba.final_digest,
                    diverging_paths,
                })
            }
        }
        (ab_res, ba_res) => {
            let (ab_digest, order_ab_error) = split_order_outcome(ab_res);
            let (ba_digest, order_ba_error) = split_order_outcome(ba_res);
            (ab_digest, ba_digest, CommutativityVerdict::Conflict {
                order_ab_error,
                order_ba_error,
            })
        }
    };

    let payload = ProofDigestPayload {
        base_tree_blake3: &base_tree_blake3,
        derivation_a_blake3: &derivation_a_blake3,
        derivation_b_blake3: &derivation_b_blake3,
        ab_tree_blake3: &ab_tree_blake3,
        ba_tree_blake3: &ba_tree_blake3,
        verdict: &verdict,
    };
    let proof_blake3 = domain_json_digest(COMMUTATIVITY_PROOF_DOMAIN, &payload)?;

    let proof = CommutativityProof {
        base_tree_blake3,
        derivation_a_blake3,
        derivation_b_blake3,
        ab_tree_blake3,
        ba_tree_blake3,
        verdict,
        proof_blake3,
    };
    debug_assert!(proof.verify_proof_digest());
    Ok(proof)
}

struct OrderOutcome {
    final_tree: TreeSnapshot,
    final_digest: String,
    first_changed_paths: Vec<String>,
    second_changed_paths: Vec<String>,
}

fn evaluate_pair_order(
    base: &TreeSnapshot,
    first: &TransformDerivation,
    second: &TransformDerivation,
) -> Result<OrderOutcome, DrvcsError> {
    let (mid_tree, first_receipt) = replay_derivation(base, first)?;
    let retargeted_second = second.retarget_parent(first_receipt.output_tree_blake3);
    let (final_tree, second_receipt) = replay_derivation(&mid_tree, &retargeted_second)?;
    Ok(OrderOutcome {
        final_tree,
        final_digest: second_receipt.output_tree_blake3,
        first_changed_paths: first_receipt.changed_paths,
        second_changed_paths: second_receipt.changed_paths,
    })
}

fn split_order_outcome(result: Result<OrderOutcome, DrvcsError>) -> (Option<String>, Option<String>) {
    match result {
        Ok(outcome) => (Some(outcome.final_digest), None),
        Err(err) => (None, Some(err.to_string())),
    }
}

pub(crate) fn union_paths_are_disjoint(
    a_first: &[String],
    a_second: &[String],
    b_first: &[String],
    b_second: &[String],
) -> bool {
    let a_set: BTreeSet<&str> = a_first.iter().chain(a_second.iter()).map(String::as_str).collect();
    b_first.iter().chain(b_second.iter()).all(|path| !a_set.contains(path.as_str()))
}
