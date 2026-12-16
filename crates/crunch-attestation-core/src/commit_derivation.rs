//! Pure `#![no_std]` emission and fail-closed verification for
//! `mantle.vcs.commit-derivation-receipt.v1` attestation receipts.
//!
//! Receipts bind `(drv_id, tree_id, mode, recipe_digest, tool_closure_digest)`
//! (and pinned `expected_tree_id` for `fod_inference`) under a domain-separated
//! canonical BLAKE3 digest so downstream callers (`cairn verify-recipe`,
//! `kiln-adapter-mantle`) can reject tampered or unpinned receipts fail-closed.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::AttestationDigest;

/// Schema version tag for commit-derivation attestation receipts.
pub const COMMIT_DERIVATION_RECEIPT_SCHEMA_V1: &str = "mantle.vcs.commit-derivation-receipt.v1";

/// Domain-separation prefix for canonical commit-derivation receipt digests.
pub const COMMIT_DERIVATION_RECEIPT_DOMAIN_V1: &[u8] = b"mantle.vcs.commit-derivation-receipt.v1";

/// Exact lowercase hexadecimal length of a BLAKE3 digest.
pub const COMMIT_DERIVATION_BLAKE3_HEX_LEN: usize = 64;

/// Execution mode recorded on a commit-derivation receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitDerivationMode {
    HermeticRecipe,
    PijulResidual,
    FodInference,
}

impl CommitDerivationMode {
    /// Canonical snake_case mode name used in wire serialization and digest framing.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HermeticRecipe => "hermetic_recipe",
            Self::PijulResidual => "pijul_residual",
            Self::FodInference => "fod_inference",
        }
    }
}

/// Unsealed inputs used to emit a `CommitDerivationReceiptV1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitDerivationReceiptInput {
    pub drv_id: String,
    pub tree_id: String,
    pub mode: CommitDerivationMode,
    pub recipe_digest: String,
    pub tool_closure_digest: String,
    /// Required when `mode == CommitDerivationMode::FodInference` and must equal `tree_id`.
    /// Must be `None` for non-FOD modes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_tree_id: Option<String>,
}

/// Verifiable commit-derivation attestation receipt (`mantle.vcs.commit-derivation-receipt.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitDerivationReceiptV1 {
    pub schema_version: String,
    pub drv_id: String,
    pub tree_id: String,
    pub mode: CommitDerivationMode,
    pub recipe_digest: String,
    pub tool_closure_digest: String,
    /// Required for `fod_inference` receipts and bound to `tree_id`; absent for other modes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_tree_id: Option<String>,
    /// Domain-separated canonical BLAKE3 digest binding all receipt fields.
    pub receipt_digest: String,
}

impl CommitDerivationReceiptV1 {
    /// Emit a validated, self-bound receipt from raw inputs.
    pub fn emit(input: &CommitDerivationReceiptInput) -> Result<Self, CommitDerivationReceiptError> {
        emit_commit_derivation_receipt(input)
    }

    /// Verify all digest formats, FOD pinning, and canonical receipt binding fail-closed.
    pub fn verify(&self) -> Result<AttestationDigest, CommitDerivationReceiptError> {
        verify_commit_derivation_receipt(self)
    }

    /// Verify this receipt and assert that replay produced the exact expected `(drv_id, tree_id)`.
    pub fn verify_replay(
        &self,
        expected_drv_id: &str,
        observed_tree_id: &str,
    ) -> Result<AttestationDigest, CommitDerivationReceiptError> {
        verify_commit_derivation_replay(self, expected_drv_id, observed_tree_id)
    }
}

/// Fail-closed emission and verification errors for `CommitDerivationReceiptV1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommitDerivationReceiptError {
    SchemaVersionMismatch { expected: String, actual: String },
    InvalidDigestHex { field: &'static str, value: String },
    UnpinnedFodReceipt,
    UnexpectedFodExpectedTreeId,
    FodExpectedTreeMismatch { expected: String, actual: String },
    ReceiptDigestMismatch { expected: String, actual: String },
    DrvIdMismatch { expected: String, actual: String },
    TreeIdMismatch { expected: String, actual: String },
    Serialize { message: String },
}

impl fmt::Display for CommitDerivationReceiptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SchemaVersionMismatch { expected, actual } => {
                write!(formatter, "commit derivation receipt schema mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidDigestHex { field, value } => {
                write!(formatter, "field {field} must be 64 lowercase BLAKE3 hex characters: {value}")
            }
            Self::UnpinnedFodReceipt => {
                formatter.write_str("fod_inference receipt requires a pinned expected_tree_id")
            }
            Self::UnexpectedFodExpectedTreeId => {
                formatter.write_str("expected_tree_id is only admitted on fod_inference receipts")
            }
            Self::FodExpectedTreeMismatch { expected, actual } => {
                write!(formatter, "fod_inference tree_id mismatch: expected {expected}, got {actual}")
            }
            Self::ReceiptDigestMismatch { expected, actual } => {
                write!(formatter, "commit derivation receipt_digest mismatch: expected {expected}, got {actual}")
            }
            Self::DrvIdMismatch { expected, actual } => {
                write!(formatter, "commit derivation replay drv_id mismatch: expected {expected}, got {actual}")
            }
            Self::TreeIdMismatch { expected, actual } => {
                write!(formatter, "commit derivation replay tree_id mismatch: expected {expected}, got {actual}")
            }
            Self::Serialize { message } => {
                write!(formatter, "commit derivation receipt canonical serialization failed: {message}")
            }
        }
    }
}

impl core::error::Error for CommitDerivationReceiptError {}

/// Returns `true` iff `value` is an exact 64-character lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    value.len() == COMMIT_DERIVATION_BLAKE3_HEX_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validate inputs and emit a canonical `CommitDerivationReceiptV1`.
// r[impl mantle.derive_vcs.attestation]
pub fn emit_commit_derivation_receipt(
    input: &CommitDerivationReceiptInput,
) -> Result<CommitDerivationReceiptV1, CommitDerivationReceiptError> {
    validate_receipt_fields(
        &input.drv_id,
        &input.tree_id,
        input.mode,
        &input.recipe_digest,
        &input.tool_closure_digest,
        input.expected_tree_id.as_deref(),
    )?;

    let receipt_digest = compute_receipt_digest(
        COMMIT_DERIVATION_RECEIPT_SCHEMA_V1,
        &input.drv_id,
        &input.tree_id,
        input.mode,
        &input.recipe_digest,
        &input.tool_closure_digest,
        input.expected_tree_id.as_deref(),
    );

    Ok(CommitDerivationReceiptV1 {
        schema_version: COMMIT_DERIVATION_RECEIPT_SCHEMA_V1.to_string(),
        drv_id: input.drv_id.clone(),
        tree_id: input.tree_id.clone(),
        mode: input.mode,
        recipe_digest: input.recipe_digest.clone(),
        tool_closure_digest: input.tool_closure_digest.clone(),
        expected_tree_id: input.expected_tree_id.clone(),
        receipt_digest,
    })
}

/// Verify a `CommitDerivationReceiptV1` fail-closed.
///
/// Rejects schema drift, uppercase/malformed BLAKE3 hex, unpinned or mismatched
/// FOD receipts, and any tamper of `(drv_id, tree_id, mode, recipe_digest,
/// tool_closure_digest, expected_tree_id, receipt_digest)`.
// r[impl mantle.derive_vcs.attestation]
pub fn verify_commit_derivation_receipt(
    receipt: &CommitDerivationReceiptV1,
) -> Result<AttestationDigest, CommitDerivationReceiptError> {
    if receipt.schema_version != COMMIT_DERIVATION_RECEIPT_SCHEMA_V1 {
        return Err(CommitDerivationReceiptError::SchemaVersionMismatch {
            expected: COMMIT_DERIVATION_RECEIPT_SCHEMA_V1.to_string(),
            actual: receipt.schema_version.clone(),
        });
    }

    validate_receipt_fields(
        &receipt.drv_id,
        &receipt.tree_id,
        receipt.mode,
        &receipt.recipe_digest,
        &receipt.tool_closure_digest,
        receipt.expected_tree_id.as_deref(),
    )?;

    require_canonical_hex("receipt_digest", &receipt.receipt_digest)?;

    let expected = compute_receipt_digest(
        &receipt.schema_version,
        &receipt.drv_id,
        &receipt.tree_id,
        receipt.mode,
        &receipt.recipe_digest,
        &receipt.tool_closure_digest,
        receipt.expected_tree_id.as_deref(),
    );
    if receipt.receipt_digest != expected {
        return Err(CommitDerivationReceiptError::ReceiptDigestMismatch {
            expected,
            actual: receipt.receipt_digest.clone(),
        });
    }

    AttestationDigest::parse_hex(receipt.receipt_digest.clone()).map_err(|_| {
        CommitDerivationReceiptError::InvalidDigestHex {
            field: "receipt_digest",
            value: receipt.receipt_digest.clone(),
        }
    })
}

/// Verify a receipt and check that fresh-store replay matched `(expected_drv_id, observed_tree_id)`.
// r[impl mantle.derive_vcs.attestation]
pub fn verify_commit_derivation_replay(
    receipt: &CommitDerivationReceiptV1,
    expected_drv_id: &str,
    observed_tree_id: &str,
) -> Result<AttestationDigest, CommitDerivationReceiptError> {
    let digest = verify_commit_derivation_receipt(receipt)?;
    require_canonical_hex("expected_drv_id", expected_drv_id)?;
    require_canonical_hex("observed_tree_id", observed_tree_id)?;

    if receipt.drv_id != expected_drv_id {
        return Err(CommitDerivationReceiptError::DrvIdMismatch {
            expected: expected_drv_id.to_string(),
            actual: receipt.drv_id.clone(),
        });
    }
    if receipt.tree_id != observed_tree_id {
        return Err(CommitDerivationReceiptError::TreeIdMismatch {
            expected: receipt.tree_id.clone(),
            actual: observed_tree_id.to_string(),
        });
    }
    Ok(digest)
}

/// Verify `receipt` and encode it into deterministic canonical JSON bytes.
pub fn commit_derivation_receipt_canonical_bytes(
    receipt: &CommitDerivationReceiptV1,
) -> Result<Vec<u8>, CommitDerivationReceiptError> {
    verify_commit_derivation_receipt(receipt)?;
    serde_json::to_vec(receipt).map_err(|err| CommitDerivationReceiptError::Serialize {
        message: err.to_string(),
    })
}

/// Verify `receipt` and return its canonical BLAKE3 `AttestationDigest`.
pub fn commit_derivation_receipt_canonical_digest(
    receipt: &CommitDerivationReceiptV1,
) -> Result<AttestationDigest, CommitDerivationReceiptError> {
    verify_commit_derivation_receipt(receipt)
}

fn validate_receipt_fields(
    drv_id: &str,
    tree_id: &str,
    mode: CommitDerivationMode,
    recipe_digest: &str,
    tool_closure_digest: &str,
    expected_tree_id: Option<&str>,
) -> Result<(), CommitDerivationReceiptError> {
    require_canonical_hex("drv_id", drv_id)?;
    require_canonical_hex("tree_id", tree_id)?;
    require_canonical_hex("recipe_digest", recipe_digest)?;
    require_canonical_hex("tool_closure_digest", tool_closure_digest)?;

    match (mode, expected_tree_id) {
        (CommitDerivationMode::FodInference, None) => Err(CommitDerivationReceiptError::UnpinnedFodReceipt),
        (CommitDerivationMode::FodInference, Some("")) => Err(CommitDerivationReceiptError::UnpinnedFodReceipt),
        (CommitDerivationMode::FodInference, Some(expected)) => {
            require_canonical_hex("expected_tree_id", expected)?;
            if expected != tree_id {
                return Err(CommitDerivationReceiptError::FodExpectedTreeMismatch {
                    expected: expected.to_string(),
                    actual: tree_id.to_string(),
                });
            }
            Ok(())
        }
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, Some(_)) => {
            Err(CommitDerivationReceiptError::UnexpectedFodExpectedTreeId)
        }
        (CommitDerivationMode::HermeticRecipe | CommitDerivationMode::PijulResidual, None) => Ok(()),
    }
}

fn require_canonical_hex(field: &'static str, value: &str) -> Result<(), CommitDerivationReceiptError> {
    if is_canonical_blake3_hex(value) {
        Ok(())
    } else {
        Err(CommitDerivationReceiptError::InvalidDigestHex {
            field,
            value: value.to_string(),
        })
    }
}

struct ReceiptFrame(blake3::Hasher);

impl ReceiptFrame {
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

    fn part(&mut self, value: &[u8]) {
        let length = u64::try_from(value.len()).unwrap_or(u64::MAX);
        self.0.update(&length.to_le_bytes());
        self.0.update(value);
    }

    fn finish_hex(self) -> String {
        self.0.finalize().to_hex().as_str().to_string()
    }
}

fn compute_receipt_digest(
    schema_version: &str,
    drv_id: &str,
    tree_id: &str,
    mode: CommitDerivationMode,
    recipe_digest: &str,
    tool_closure_digest: &str,
    expected_tree_id: Option<&str>,
) -> String {
    let mut frame = ReceiptFrame::new(COMMIT_DERIVATION_RECEIPT_DOMAIN_V1);
    frame.text("schema_version", schema_version);
    frame.text("drv_id", drv_id);
    frame.text("tree_id", tree_id);
    frame.text("mode", mode.as_str());
    frame.text("recipe_digest", recipe_digest);
    frame.text("tool_closure_digest", tool_closure_digest);
    match expected_tree_id {
        None => frame.bytes("has_expected_tree_id", &[0]),
        Some(expected) => {
            frame.bytes("has_expected_tree_id", &[1]);
            frame.text("expected_tree_id", expected);
        }
    }
    frame.finish_hex()
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::string::ToString;

    use super::*;

    fn hex_of(ch: char) -> String {
        ch.to_string().repeat(COMMIT_DERIVATION_BLAKE3_HEX_LEN)
    }

    fn hermetic_input() -> CommitDerivationReceiptInput {
        CommitDerivationReceiptInput {
            drv_id: hex_of('1'),
            tree_id: hex_of('2'),
            mode: CommitDerivationMode::HermeticRecipe,
            recipe_digest: hex_of('3'),
            tool_closure_digest: hex_of('4'),
            expected_tree_id: None,
        }
    }

    fn fod_input() -> CommitDerivationReceiptInput {
        CommitDerivationReceiptInput {
            drv_id: hex_of('a'),
            tree_id: hex_of('b'),
            mode: CommitDerivationMode::FodInference,
            recipe_digest: hex_of('c'),
            tool_closure_digest: hex_of('d'),
            expected_tree_id: Some(hex_of('b')),
        }
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn emits_verifies_and_replays_hermetic_pijul_and_fod_receipts() {
        let hermetic = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        assert_eq!(hermetic.schema_version, COMMIT_DERIVATION_RECEIPT_SCHEMA_V1);
        let digest = verify_commit_derivation_receipt(&hermetic).unwrap();
        assert_eq!(digest.to_hex(), hermetic.receipt_digest);
        assert_eq!(
            verify_commit_derivation_replay(&hermetic, &hex_of('1'), &hex_of('2')).unwrap(),
            digest
        );

        let mut pijul_in = hermetic_input();
        pijul_in.mode = CommitDerivationMode::PijulResidual;
        let pijul = CommitDerivationReceiptV1::emit(&pijul_in).unwrap();
        assert_ne!(pijul.receipt_digest, hermetic.receipt_digest);
        assert!(pijul.verify().is_ok());

        let fod = CommitDerivationReceiptV1::emit(&fod_input()).unwrap();
        assert!(fod.verify().is_ok());
        assert!(fod.verify_replay(&hex_of('a'), &hex_of('b')).is_ok());

        let bytes = commit_derivation_receipt_canonical_bytes(&hermetic).unwrap();
        let decoded: CommitDerivationReceiptV1 = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, hermetic);
        assert_eq!(commit_derivation_receipt_canonical_digest(&decoded).unwrap(), digest);
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn tampered_tree_id_fails_verification_and_replay_closed() {
        let mut receipt = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        receipt.tree_id = hex_of('9');
        let err = verify_commit_derivation_receipt(&receipt).unwrap_err();
        assert!(matches!(err, CommitDerivationReceiptError::ReceiptDigestMismatch { .. }));

        let clean = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        let replay_err = verify_commit_derivation_replay(&clean, &hex_of('1'), &hex_of('9')).unwrap_err();
        assert_eq!(
            replay_err,
            CommitDerivationReceiptError::TreeIdMismatch {
                expected: hex_of('2'),
                actual: hex_of('9'),
            }
        );
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn tampered_drv_id_recipe_tool_or_mode_fails_closed() {
        let base = emit_commit_derivation_receipt(&hermetic_input()).unwrap();

        let mut tampered_drv = base.clone();
        tampered_drv.drv_id = hex_of('9');
        assert!(matches!(
            verify_commit_derivation_receipt(&tampered_drv),
            Err(CommitDerivationReceiptError::ReceiptDigestMismatch { .. })
        ));

        let mut tampered_recipe = base.clone();
        tampered_recipe.recipe_digest = hex_of('9');
        assert!(matches!(
            verify_commit_derivation_receipt(&tampered_recipe),
            Err(CommitDerivationReceiptError::ReceiptDigestMismatch { .. })
        ));

        let mut tampered_tool = base.clone();
        tampered_tool.tool_closure_digest = hex_of('9');
        assert!(matches!(
            verify_commit_derivation_receipt(&tampered_tool),
            Err(CommitDerivationReceiptError::ReceiptDigestMismatch { .. })
        ));

        let mut tampered_mode = base.clone();
        tampered_mode.mode = CommitDerivationMode::PijulResidual;
        assert!(matches!(
            verify_commit_derivation_receipt(&tampered_mode),
            Err(CommitDerivationReceiptError::ReceiptDigestMismatch { .. })
        ));

        let replay_drv_err = verify_commit_derivation_replay(&base, &hex_of('8'), &hex_of('2')).unwrap_err();
        assert_eq!(
            replay_drv_err,
            CommitDerivationReceiptError::DrvIdMismatch {
                expected: hex_of('8'),
                actual: hex_of('1'),
            }
        );
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn unpinned_or_mismatched_fod_receipt_fails_closed() {
        let mut unpinned = fod_input();
        unpinned.expected_tree_id = None;
        assert_eq!(
            emit_commit_derivation_receipt(&unpinned),
            Err(CommitDerivationReceiptError::UnpinnedFodReceipt)
        );

        let mut empty_pin = fod_input();
        empty_pin.expected_tree_id = Some(String::new());
        assert_eq!(
            emit_commit_derivation_receipt(&empty_pin),
            Err(CommitDerivationReceiptError::UnpinnedFodReceipt)
        );

        let mut mismatched_pin = fod_input();
        mismatched_pin.expected_tree_id = Some(hex_of('e'));
        assert_eq!(
            emit_commit_derivation_receipt(&mismatched_pin),
            Err(CommitDerivationReceiptError::FodExpectedTreeMismatch {
                expected: hex_of('e'),
                actual: hex_of('b'),
            })
        );

        let mut forged_unpinned = emit_commit_derivation_receipt(&fod_input()).unwrap();
        forged_unpinned.expected_tree_id = None;
        assert_eq!(
            verify_commit_derivation_receipt(&forged_unpinned),
            Err(CommitDerivationReceiptError::UnpinnedFodReceipt)
        );

        let mut unexpected_pin = hermetic_input();
        unexpected_pin.expected_tree_id = Some(hex_of('2'));
        assert_eq!(
            emit_commit_derivation_receipt(&unexpected_pin),
            Err(CommitDerivationReceiptError::UnexpectedFodExpectedTreeId)
        );
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn uppercase_and_malformed_blake3_hex_fail_closed() {
        let mut upper_drv = hermetic_input();
        upper_drv.drv_id = hex_of('A');
        assert_eq!(
            emit_commit_derivation_receipt(&upper_drv),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "drv_id",
                value: hex_of('A'),
            })
        );

        let mut upper_tree = hermetic_input();
        upper_tree.tree_id = hex_of('B');
        assert_eq!(
            emit_commit_derivation_receipt(&upper_tree),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "tree_id",
                value: hex_of('B'),
            })
        );

        let mut prefixed_recipe = hermetic_input();
        prefixed_recipe.recipe_digest = format!("b3:{}", hex_of('3'));
        assert!(matches!(
            emit_commit_derivation_receipt(&prefixed_recipe),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "recipe_digest",
                ..
            })
        ));

        let mut short_tool = hermetic_input();
        short_tool.tool_closure_digest = "deadbeef".to_string();
        assert!(matches!(
            emit_commit_derivation_receipt(&short_tool),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "tool_closure_digest",
                ..
            })
        ));

        let mut upper_receipt_digest = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        upper_receipt_digest.receipt_digest = upper_receipt_digest.receipt_digest.to_ascii_uppercase();
        assert!(matches!(
            verify_commit_derivation_receipt(&upper_receipt_digest),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "receipt_digest",
                ..
            })
        ));

        let mut wrong_schema = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        wrong_schema.schema_version = "mantle.vcs.commit-derivation-receipt.v2".to_string();
        assert!(matches!(
            verify_commit_derivation_receipt(&wrong_schema),
            Err(CommitDerivationReceiptError::SchemaVersionMismatch { .. })
        ));
    }

    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn tampered_fod_joint_tree_and_expected_pin_and_malformed_replay_args_fail_closed() {
        let mut fod = emit_commit_derivation_receipt(&fod_input()).unwrap();
        fod.tree_id = hex_of('e');
        fod.expected_tree_id = Some(hex_of('e'));
        assert!(matches!(
            verify_commit_derivation_receipt(&fod),
            Err(CommitDerivationReceiptError::ReceiptDigestMismatch { .. })
        ));

        let mut fod_upper_pin = emit_commit_derivation_receipt(&fod_input()).unwrap();
        fod_upper_pin.expected_tree_id = Some(hex_of('B'));
        assert!(matches!(
            verify_commit_derivation_receipt(&fod_upper_pin),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "expected_tree_id",
                ..
            })
        ));

        let clean = emit_commit_derivation_receipt(&hermetic_input()).unwrap();
        assert!(matches!(
            verify_commit_derivation_replay(&clean, &hex_of('A'), &hex_of('2')),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "expected_drv_id",
                ..
            })
        ));
        assert!(matches!(
            verify_commit_derivation_replay(&clean, &hex_of('1'), "not-blake3"),
            Err(CommitDerivationReceiptError::InvalidDigestHex {
                field: "observed_tree_id",
                ..
            })
        ));

        let mut bytes = commit_derivation_receipt_canonical_bytes(&clean).unwrap();
        assert_eq!(bytes.pop(), Some(b'}'));
        bytes.extend_from_slice(b",\"extra\":true}");
        assert!(serde_json::from_slice::<CommitDerivationReceiptV1>(&bytes).is_err());
    }
}
