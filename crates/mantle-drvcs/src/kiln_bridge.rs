//! Wire-exact JSON payloads and high-level workspace helpers bridging `mantle-drvcs-core`
//! to Kiln's commutative merge train (`POST /v1/merge-train/derivation` and
//! `POST /v1/merge-train/proof`).

use cap_std::fs::Dir;
use mantle_drvcs_core::CommutativityProof;
use mantle_drvcs_core::CommutativityVerdict;
use mantle_drvcs_core::DerivationCache;
use mantle_drvcs_core::DerivationReceipt;
use mantle_drvcs_core::MAX_METADATA_BYTES;
use mantle_drvcs_core::TransformDerivation;
use mantle_drvcs_core::TransformOp;
use mantle_drvcs_core::TreeSnapshot;
use mantle_drvcs_core::prove_commutativity;
use mantle_drvcs_core::replay_chain;
use mantle_drvcs_core::validate_blake3_digest;
use serde::Deserialize;
use serde::Serialize;

use crate::error::DrvcsShellError;
use crate::workspace::LoadOptions;
use crate::workspace::load_tree_from_dir;

/// Wire-exact derivation reference matching Kiln's `TransformDerivationRef`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KilnDerivationRefPayload {
    pub derivation_blake3: String,
    pub parent_tree_blake3: String,
    pub output_tree_blake3: String,
    pub op_kind: String,
    pub early_cutoff_hit: bool,
}

/// Wire-exact JSON request body for Kiln's `POST /v1/merge-train/derivation`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KilnAttachDerivationRequest {
    pub actor: String,
    pub pr_number: u64,
    pub derivation: KilnDerivationRefPayload,
}

/// Wire-exact JSON request body for Kiln's `POST /v1/merge-train/proof`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KilnRecordProofRequest {
    pub actor: String,
    pub pr_a: u64,
    pub pr_b: u64,
    pub base_sha: String,
    pub base_tree_blake3: String,
    pub ab_tree_blake3: String,
    pub ba_tree_blake3: String,
    pub proof_blake3: String,
    pub disjoint_paths: bool,
}

/// Deterministically map a [`TransformOp`] to Kiln's wire `op_kind` string.
pub fn transform_op_kind(op: &TransformOp) -> &'static str {
    match op {
        TransformOp::RenameSymbol { .. } => "rename_symbol",
        TransformOp::OctetAutoFix { .. } => "octet_auto_fix",
        TransformOp::VeinExtract { .. } => "vein_extract",
        TransformOp::NickelSchemaMigrate { .. } => "nickel_schema_migrate",
        TransformOp::RawPatch { .. } => "raw_patch",
    }
}

/// Purely convert a validated `(TransformDerivation, DerivationReceipt)` pair into
/// a wire-exact [`KilnAttachDerivationRequest`].
pub fn to_kiln_attach_derivation(
    actor: &str,
    pr_number: u64,
    drv: &TransformDerivation,
    receipt: &DerivationReceipt,
) -> Result<KilnAttachDerivationRequest, DrvcsShellError> {
    validate_bounded_ident("actor", actor, false)?;
    if pr_number == 0 {
        return Err(DrvcsShellError::invalid_argument("pr_number", "pr_number must be greater than zero"));
    }
    drv.validate()?;

    let expected_derivation_blake3 = drv.derivation_blake3()?;
    if !validate_blake3_digest(&receipt.derivation_blake3) {
        return Err(DrvcsShellError::invalid_argument("receipt.derivation_blake3", "must be a valid blake3 digest"));
    }
    if receipt.derivation_blake3 != expected_derivation_blake3 {
        return Err(DrvcsShellError::invalid_argument(
            "receipt.derivation_blake3",
            "receipt derivation digest does not match derivation",
        ));
    }
    if !validate_blake3_digest(&receipt.parent_tree_blake3) {
        return Err(DrvcsShellError::invalid_argument("receipt.parent_tree_blake3", "must be a valid blake3 digest"));
    }
    if receipt.parent_tree_blake3 != drv.parent_tree_blake3 {
        return Err(DrvcsShellError::invalid_argument(
            "receipt.parent_tree_blake3",
            "receipt parent tree digest does not match derivation parent",
        ));
    }
    if !validate_blake3_digest(&receipt.output_tree_blake3) {
        return Err(DrvcsShellError::invalid_argument("receipt.output_tree_blake3", "must be a valid blake3 digest"));
    }

    Ok(KilnAttachDerivationRequest {
        actor: actor.to_string(),
        pr_number,
        derivation: KilnDerivationRefPayload {
            derivation_blake3: receipt.derivation_blake3.clone(),
            parent_tree_blake3: receipt.parent_tree_blake3.clone(),
            output_tree_blake3: receipt.output_tree_blake3.clone(),
            op_kind: transform_op_kind(&drv.op).to_string(),
            early_cutoff_hit: receipt.early_cutoff_hit,
        },
    })
}

/// Purely convert a verified [`CommutativityProof`] into a wire-exact
/// [`KilnRecordProofRequest`].
///
/// Validates PR numbers (`pr_a != 0 && pr_b != 0 && pr_a != pr_b`), non-empty `actor`
/// and `base_sha`, verifies `proof.verify_proof_digest()` fail-closed, extracts both
/// `ab_tree_blake3` and `ba_tree_blake3` (rejecting conflicts that lack either digest),
/// and preserves `disjoint_paths` for commutative verdicts while emitting `false` for
/// non-commutative proofs so Kiln can record diverging proofs and enforce conflict
/// detection.
pub fn to_kiln_record_proof(
    actor: &str,
    pr_a: u64,
    pr_b: u64,
    base_sha: &str,
    proof: &CommutativityProof,
) -> Result<KilnRecordProofRequest, DrvcsShellError> {
    validate_bounded_ident("actor", actor, false)?;
    validate_bounded_ident("base_sha", base_sha, true)?;
    if pr_a == 0 || pr_b == 0 {
        return Err(DrvcsShellError::invalid_argument("pr_pair", "pr_a and pr_b must both be greater than zero"));
    }
    if pr_a == pr_b {
        return Err(DrvcsShellError::invalid_argument("pr_pair", "pr_a and pr_b must be distinct pull requests"));
    }
    if !proof.verify_proof_digest() {
        return Err(DrvcsShellError::invalid_argument(
            "proof.proof_blake3",
            "commutativity proof digest verification failed",
        ));
    }
    if !validate_blake3_digest(&proof.base_tree_blake3) {
        return Err(DrvcsShellError::invalid_argument("proof.base_tree_blake3", "must be a valid blake3 digest"));
    }

    if let CommutativityVerdict::Conflict {
        order_ab_error,
        order_ba_error,
    } = &proof.verdict
    {
        return Err(DrvcsShellError::ConflictCannotProduceTreeDigests {
            order_ab_error: order_ab_error.clone(),
            order_ba_error: order_ba_error.clone(),
        });
    }

    let (Some(ab_tree_blake3), Some(ba_tree_blake3)) = (&proof.ab_tree_blake3, &proof.ba_tree_blake3) else {
        return Err(DrvcsShellError::ConflictCannotProduceTreeDigests {
            order_ab_error: None,
            order_ba_error: None,
        });
    };

    if !validate_blake3_digest(ab_tree_blake3) {
        return Err(DrvcsShellError::invalid_argument("proof.ab_tree_blake3", "must be a valid blake3 digest"));
    }
    if !validate_blake3_digest(ba_tree_blake3) {
        return Err(DrvcsShellError::invalid_argument("proof.ba_tree_blake3", "must be a valid blake3 digest"));
    }

    let disjoint_paths = match &proof.verdict {
        CommutativityVerdict::Commutative {
            merged_tree_blake3,
            disjoint_paths,
        } => {
            if ab_tree_blake3 != ba_tree_blake3 || ab_tree_blake3 != merged_tree_blake3 {
                return Err(DrvcsShellError::invalid_argument(
                    "proof.verdict",
                    "commutative verdict disagrees with ab_tree_blake3 / ba_tree_blake3",
                ));
            }
            *disjoint_paths
        }
        CommutativityVerdict::NonCommutative {
            ab_tree_blake3: verdict_ab,
            ba_tree_blake3: verdict_ba,
            ..
        } => {
            if ab_tree_blake3 != verdict_ab || ba_tree_blake3 != verdict_ba || ab_tree_blake3 == ba_tree_blake3 {
                return Err(DrvcsShellError::invalid_argument(
                    "proof.verdict",
                    "non-commutative verdict disagrees with ab_tree_blake3 / ba_tree_blake3",
                ));
            }
            false
        }
        CommutativityVerdict::Conflict {
            order_ab_error,
            order_ba_error,
        } => {
            return Err(DrvcsShellError::ConflictCannotProduceTreeDigests {
                order_ab_error: order_ab_error.clone(),
                order_ba_error: order_ba_error.clone(),
            });
        }
    };

    Ok(KilnRecordProofRequest {
        actor: actor.to_string(),
        pr_a,
        pr_b,
        base_sha: base_sha.to_string(),
        base_tree_blake3: proof.base_tree_blake3.clone(),
        ab_tree_blake3: ab_tree_blake3.clone(),
        ba_tree_blake3: ba_tree_blake3.clone(),
        proof_blake3: proof.proof_blake3.clone(),
        disjoint_paths,
    })
}

/// Load a capability-rooted workspace and deterministically replay a derivation chain.
pub fn replay_workspace(
    root: &Dir,
    opts: &LoadOptions,
    chain: &[TransformDerivation],
) -> Result<(TreeSnapshot, Vec<DerivationReceipt>), DrvcsShellError> {
    let base_tree = load_tree_from_dir(root, opts)?;
    let mut cache = DerivationCache::new();
    let result = replay_chain(&base_tree, chain, &mut cache)?;
    Ok(result)
}

/// Load a capability-rooted workspace and prove pairwise commutativity between `drv_a` and `drv_b`.
pub fn prove_workspace_commutativity(
    root: &Dir,
    opts: &LoadOptions,
    drv_a: &TransformDerivation,
    drv_b: &TransformDerivation,
) -> Result<CommutativityProof, DrvcsShellError> {
    let base_tree = load_tree_from_dir(root, opts)?;
    let proof = prove_commutativity(&base_tree, drv_a, drv_b)?;
    Ok(proof)
}

fn validate_bounded_ident(field: &str, value: &str, reject_whitespace: bool) -> Result<(), DrvcsShellError> {
    if value.trim().is_empty() {
        return Err(DrvcsShellError::invalid_argument(field, "must not be empty"));
    }
    if value.len() > MAX_METADATA_BYTES {
        return Err(DrvcsShellError::invalid_argument(
            field,
            format!("exceeds maximum length of {MAX_METADATA_BYTES} bytes"),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(DrvcsShellError::invalid_argument(field, "must not contain control characters"));
    }
    if reject_whitespace && value.chars().any(char::is_whitespace) {
        return Err(DrvcsShellError::invalid_argument(field, "must not contain whitespace"));
    }
    Ok(())
}
