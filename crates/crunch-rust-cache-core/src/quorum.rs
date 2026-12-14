//! Pure `#![no_std]` + `alloc` Multi-Builder Ed25519 Quorum Attestation and
//! Promotion Receipt engine for Rust cache artifacts.
//!
//! Each independent builder signs a canonical domain-separated attestation
//! binding an `action_digest_blake3`, an `output_tree_blake3`, and optionally
//! a Wave 55-58 [`crate::early_cutoff::RustAbiCutoffDigest`]
//! (`abi_cutoff_digest_blake3`) with its Ed25519 key. Promotion requires at
//! least `min_distinct_builders` distinct trusted builders (deduplicated by
//! BOTH `builder_id` AND `public_key_hex`) to agree bit-for-bit; ANY
//! reproducibility divergence across trusted builders fails closed immediately.
//!
//! This module performs no filesystem, environment, clock, or network I/O.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use data_encoding::HEXLOWER;
use ed25519_dalek::Signer as _;
use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::early_cutoff::RustAbiCutoffDigest;

/// Schema identifier for signed per-builder Rust build attestations.
pub const RUST_BUILDER_ATTESTATION_SCHEMA: &str = "mantle.rust-builder-attestation.v1";

/// Schema identifier for canonical multi-builder quorum promotion receipts.
pub const RUST_QUORUM_RECEIPT_SCHEMA: &str = "mantle.rust-quorum-promotion-receipt.v1";

/// Minimum number of distinct builders required for a valid quorum policy.
pub const MIN_QUORUM_BUILDERS: usize = 2;

/// Maximum number of distinct builders permitted in a quorum policy.
pub const MAX_QUORUM_BUILDERS: usize = 16;

/// Maximum number of builder attestations accepted in a single quorum evaluation.
pub const MAX_ATTESTATIONS_PER_EVALUATION: usize = 32;

/// Maximum byte length of builder IDs, key IDs, and host architecture labels.
pub const MAX_QUORUM_IDENTIFIER_BYTES: usize = 128;

/// Raw Ed25519 public key byte length.
pub const ED25519_PUBLIC_KEY_BYTES: usize = 32;

/// Raw Ed25519 signature byte length.
pub const ED25519_SIGNATURE_BYTES: usize = 64;

/// Lowercase hexadecimal length of an Ed25519 public key.
pub const ED25519_PUBLIC_KEY_HEX_CHARS: usize = 64;

/// Lowercase hexadecimal length of an Ed25519 signature.
pub const ED25519_SIGNATURE_HEX_CHARS: usize = 128;

const ATTESTATION_SIGNATURE_DOMAIN: &[u8] = b"mantle.rust-builder-attestation.sig.v1";
const QUORUM_RECEIPT_DOMAIN: &[u8] = b"mantle.rust-quorum-promotion-receipt.v1";
const FIELD_SEPARATOR: u8 = 0;

/// Fail-closed validation, verification, and quorum evaluation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuorumError {
    InvalidPolicyMinBuilders {
        min_distinct_builders: usize,
        min: usize,
        max: usize,
    },
    InvalidPolicyTrustedBuilderCount {
        trusted_count: usize,
        min_distinct_builders: usize,
        max: usize,
    },
    DuplicateTrustedBuilderId {
        builder_id: String,
    },
    DuplicateTrustedKeyId {
        key_id: String,
    },
    DuplicateTrustedPublicKey {
        public_key_hex: String,
    },
    UnsupportedSchema {
        field: &'static str,
        expected: &'static str,
        actual: String,
    },
    InvalidIdentifier {
        field: &'static str,
        detail: &'static str,
    },
    InvalidHex {
        field: &'static str,
        expected_chars: usize,
        actual_len: usize,
    },
    InvalidEd25519PublicKey {
        field: &'static str,
    },
    InvalidEd25519Signature {
        builder_id: String,
        signer_key_id: String,
    },
    UnknownBuilder {
        builder_id: String,
    },
    MismatchedBuilderKey {
        builder_id: String,
        expected_key_id: String,
        actual_key_id: String,
    },
    MissingRequiredAbiCutoffDigest {
        builder_id: String,
    },
    ActionDigestMismatch {
        expected: String,
        actual: String,
        builder_id: String,
    },
    NoAttestations,
    TooManyAttestations {
        count: usize,
        max: usize,
    },
    ReproducibilityDivergence {
        action_digest_blake3: String,
        expected_output_tree_blake3: String,
        conflicting_builder_id: String,
        conflicting_output_tree_blake3: String,
        abi_cutoff_diverged: bool,
    },
    QuorumNotMet {
        verified_count: usize,
        required_builders: usize,
    },
    InvalidReceiptField {
        field: &'static str,
        detail: &'static str,
    },
    ReceiptDigestMismatch {
        expected: String,
        actual: String,
    },
    ReceiptMismatch {
        detail: &'static str,
    },
}

impl QuorumError {
    /// Machine-readable error code for structured diagnostics and receipts.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidPolicyMinBuilders { .. } => "rust-quorum-invalid-policy-min-builders",
            Self::InvalidPolicyTrustedBuilderCount { .. } => "rust-quorum-invalid-policy-trusted-count",
            Self::DuplicateTrustedBuilderId { .. } => "rust-quorum-duplicate-trusted-builder-id",
            Self::DuplicateTrustedKeyId { .. } => "rust-quorum-duplicate-trusted-key-id",
            Self::DuplicateTrustedPublicKey { .. } => "rust-quorum-duplicate-trusted-public-key",
            Self::UnsupportedSchema { .. } => "rust-quorum-unsupported-schema",
            Self::InvalidIdentifier { .. } => "rust-quorum-invalid-identifier",
            Self::InvalidHex { .. } => "rust-quorum-invalid-hex",
            Self::InvalidEd25519PublicKey { .. } => "rust-quorum-invalid-ed25519-public-key",
            Self::InvalidEd25519Signature { .. } => "rust-quorum-invalid-ed25519-signature",
            Self::UnknownBuilder { .. } => "rust-quorum-unknown-builder",
            Self::MismatchedBuilderKey { .. } => "rust-quorum-mismatched-builder-key",
            Self::MissingRequiredAbiCutoffDigest { .. } => "rust-quorum-missing-required-abi-cutoff-digest",
            Self::ActionDigestMismatch { .. } => "rust-quorum-action-digest-mismatch",
            Self::NoAttestations => "rust-quorum-no-attestations",
            Self::TooManyAttestations { .. } => "rust-quorum-too-many-attestations",
            Self::ReproducibilityDivergence { .. } => "rust-quorum-reproducibility-divergence",
            Self::QuorumNotMet { .. } => "rust-quorum-not-met",
            Self::InvalidReceiptField { .. } => "rust-quorum-invalid-receipt-field",
            Self::ReceiptDigestMismatch { .. } => "rust-quorum-receipt-digest-mismatch",
            Self::ReceiptMismatch { .. } => "rust-quorum-receipt-mismatch",
        }
    }
}

impl fmt::Display for QuorumError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicyMinBuilders {
                min_distinct_builders,
                min,
                max,
            } => write!(formatter, "{}:{min_distinct_builders} not in {min}..={max}", self.code()),
            Self::InvalidPolicyTrustedBuilderCount {
                trusted_count,
                min_distinct_builders,
                max,
            } => write!(formatter, "{}:{trusted_count} not in {min_distinct_builders}..={max}", self.code()),
            Self::DuplicateTrustedBuilderId { builder_id } => {
                write!(formatter, "{}:{builder_id}", self.code())
            }
            Self::DuplicateTrustedKeyId { key_id } => {
                write!(formatter, "{}:{key_id}", self.code())
            }
            Self::DuplicateTrustedPublicKey { public_key_hex } => {
                write!(formatter, "{}:{public_key_hex}", self.code())
            }
            Self::UnsupportedSchema {
                field,
                expected,
                actual,
            } => write!(formatter, "{}:{field}:expected={expected}:actual={actual}", self.code()),
            Self::InvalidIdentifier { field, detail } => {
                write!(formatter, "{}:{field}:{detail}", self.code())
            }
            Self::InvalidHex {
                field,
                expected_chars,
                actual_len,
            } => write!(formatter, "{}:{field}:expected={expected_chars}:actual={actual_len}", self.code()),
            Self::InvalidEd25519PublicKey { field } => write!(formatter, "{}:{field}", self.code()),
            Self::InvalidEd25519Signature {
                builder_id,
                signer_key_id,
            } => write!(formatter, "{}:{builder_id}:{signer_key_id}", self.code()),
            Self::UnknownBuilder { builder_id } => write!(formatter, "{}:{builder_id}", self.code()),
            Self::MismatchedBuilderKey {
                builder_id,
                expected_key_id,
                actual_key_id,
            } => write!(formatter, "{}:{builder_id}:expected={expected_key_id}:actual={actual_key_id}", self.code()),
            Self::MissingRequiredAbiCutoffDigest { builder_id } => {
                write!(formatter, "{}:{builder_id}", self.code())
            }
            Self::ActionDigestMismatch {
                expected,
                actual,
                builder_id,
            } => write!(formatter, "{}:{builder_id}:expected={expected}:actual={actual}", self.code()),
            Self::NoAttestations => formatter.write_str(self.code()),
            Self::TooManyAttestations { count, max } => write!(formatter, "{}:{count}>{max}", self.code()),
            Self::ReproducibilityDivergence {
                action_digest_blake3,
                expected_output_tree_blake3,
                conflicting_builder_id,
                conflicting_output_tree_blake3,
                abi_cutoff_diverged,
            } => write!(
                formatter,
                "{}:action={action_digest_blake3}:expected_output={expected_output_tree_blake3}:\
                 conflicting_builder={conflicting_builder_id}:conflicting_output={conflicting_output_tree_blake3}:\
                 abi_cutoff_diverged={abi_cutoff_diverged}",
                self.code()
            ),
            Self::QuorumNotMet {
                verified_count,
                required_builders,
            } => write!(formatter, "{}:{verified_count}<{required_builders}", self.code()),
            Self::InvalidReceiptField { field, detail } => {
                write!(formatter, "{}:{field}:{detail}", self.code())
            }
            Self::ReceiptDigestMismatch { expected, actual } => {
                write!(formatter, "{}:expected={expected}:actual={actual}", self.code())
            }
            Self::ReceiptMismatch { detail } => write!(formatter, "{}:{detail}", self.code()),
        }
    }
}

impl Error for QuorumError {}

/// Canonical builder attestation payload bound to both `output_tree_blake3` and
/// an optional [`RustAbiCutoffDigest`] hex digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderAttestationPayload {
    pub schema: String,
    pub action_digest_blake3: String,
    pub output_tree_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_cutoff_digest_blake3: Option<String>,
    pub builder_id: String,
    pub host_arch: String,
    pub rustc_version_digest: String,
}

impl BuilderAttestationPayload {
    /// Attach a canonical Wave 55-58 [`RustAbiCutoffDigest`] to this attestation payload.
    #[must_use]
    pub fn with_abi_cutoff_digest(mut self, digest: &RustAbiCutoffDigest) -> Self {
        self.abi_cutoff_digest_blake3 = Some(digest.as_hex().to_string());
        self
    }
}

/// Ed25519-signed builder attestation over canonical domain-separated payload bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedBuilderAttestation {
    pub payload: BuilderAttestationPayload,
    pub signer_key_id: String,
    pub signature_hex: String,
}

/// One trusted builder identity and its pinned Ed25519 verifying key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedBuilderKey {
    pub builder_id: String,
    pub key_id: String,
    pub public_key_hex: String,
}

/// Fail-closed multi-builder quorum promotion policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumPromotionPolicy {
    pub min_distinct_builders: usize,
    pub trusted_builders: Vec<TrustedBuilderKey>,
    pub require_abi_cutoff_digest: bool,
}

/// A builder attestation whose policy trust and Ed25519 signature have been
/// strictly verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBuilderAttestation {
    pub payload: BuilderAttestationPayload,
    pub signer_key_id: String,
    pub public_key_hex: String,
}

/// Self-verifying canonical promotion receipt emitted when `>= required_builders`
/// distinct trusted builders agree bit-for-bit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumPromotionReceipt {
    pub schema: String,
    pub receipt_digest_blake3: String,
    pub action_digest_blake3: String,
    pub output_tree_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_cutoff_digest_blake3: Option<String>,
    pub attesting_builders: Vec<String>,
    pub attesting_key_ids: Vec<String>,
    pub required_builders: usize,
    pub host_arches: Vec<String>,
}

/// Deterministic outcome of evaluating a set of builder attestations against a
/// [`QuorumPromotionPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum QuorumEvaluationOutcome {
    PendingQuorum {
        action_digest_blake3: String,
        output_tree_blake3: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        abi_cutoff_digest_blake3: Option<String>,
        verified_builders: Vec<String>,
        required_builders: usize,
    },
    Promoted(QuorumPromotionReceipt),
}

/// Validate a [`QuorumPromotionPolicy`], rejecting out-of-range thresholds,
/// malformed identifiers/keys, or duplicate `builder_id`, `key_id`, or
/// `public_key_hex` entries.
pub fn validate_quorum_policy(policy: &QuorumPromotionPolicy) -> Result<(), QuorumError> {
    if policy.min_distinct_builders < MIN_QUORUM_BUILDERS || policy.min_distinct_builders > MAX_QUORUM_BUILDERS {
        return Err(QuorumError::InvalidPolicyMinBuilders {
            min_distinct_builders: policy.min_distinct_builders,
            min: MIN_QUORUM_BUILDERS,
            max: MAX_QUORUM_BUILDERS,
        });
    }
    if policy.trusted_builders.len() < policy.min_distinct_builders
        || policy.trusted_builders.len() > MAX_QUORUM_BUILDERS
    {
        return Err(QuorumError::InvalidPolicyTrustedBuilderCount {
            trusted_count: policy.trusted_builders.len(),
            min_distinct_builders: policy.min_distinct_builders,
            max: MAX_QUORUM_BUILDERS,
        });
    }

    let mut seen_builders = BTreeSet::new();
    let mut seen_key_ids = BTreeSet::new();
    let mut seen_public_keys = BTreeSet::new();

    for entry in &policy.trusted_builders {
        validate_builder_id(&entry.builder_id, "trusted_builders.builder_id")?;
        validate_key_id(&entry.key_id, "trusted_builders.key_id")?;
        let _verifying_key = parse_verifying_key(&entry.public_key_hex, "trusted_builders.public_key_hex")?;

        if !seen_builders.insert(entry.builder_id.as_str()) {
            return Err(QuorumError::DuplicateTrustedBuilderId {
                builder_id: entry.builder_id.clone(),
            });
        }
        if !seen_key_ids.insert(entry.key_id.as_str()) {
            return Err(QuorumError::DuplicateTrustedKeyId {
                key_id: entry.key_id.clone(),
            });
        }
        if !seen_public_keys.insert(entry.public_key_hex.as_str()) {
            return Err(QuorumError::DuplicateTrustedPublicKey {
                public_key_hex: entry.public_key_hex.clone(),
            });
        }
    }

    assert_eq!(seen_builders.len(), policy.trusted_builders.len());
    assert_eq!(seen_key_ids.len(), policy.trusted_builders.len());
    assert_eq!(seen_public_keys.len(), policy.trusted_builders.len());
    Ok(())
}

/// Strictly validate all fields of a [`BuilderAttestationPayload`].
pub fn validate_attestation_payload(payload: &BuilderAttestationPayload) -> Result<(), QuorumError> {
    if payload.schema != RUST_BUILDER_ATTESTATION_SCHEMA {
        return Err(QuorumError::UnsupportedSchema {
            field: "payload.schema",
            expected: RUST_BUILDER_ATTESTATION_SCHEMA,
            actual: payload.schema.clone(),
        });
    }
    validate_blake3_hex(&payload.action_digest_blake3, "payload.action_digest_blake3")?;
    validate_blake3_hex(&payload.output_tree_blake3, "payload.output_tree_blake3")?;
    if let Some(abi_digest) = &payload.abi_cutoff_digest_blake3 {
        validate_blake3_hex(abi_digest, "payload.abi_cutoff_digest_blake3")?;
    }
    validate_builder_id(&payload.builder_id, "payload.builder_id")?;
    validate_host_arch(&payload.host_arch, "payload.host_arch")?;
    validate_blake3_hex(&payload.rustc_version_digest, "payload.rustc_version_digest")?;
    assert_eq!(payload.action_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert_eq!(payload.output_tree_blake3.len(), BLAKE3_HEX_CHARS);
    Ok(())
}

/// Strictly validate the structural format of a [`SignedBuilderAttestation`]
/// (without checking against a trust policy).
pub fn validate_signed_builder_attestation_format(attestation: &SignedBuilderAttestation) -> Result<(), QuorumError> {
    validate_attestation_payload(&attestation.payload)?;
    validate_key_id(&attestation.signer_key_id, "signer_key_id")?;
    let _sig = parse_signature(&attestation.signature_hex, "signature_hex")?;
    assert_eq!(attestation.signature_hex.len(), ED25519_SIGNATURE_HEX_CHARS);
    Ok(())
}

/// Sign a [`BuilderAttestationPayload`] using an Ed25519 signing key over
/// canonical length-prefixed, domain-separated bytes.
pub fn sign_builder_attestation(
    payload: BuilderAttestationPayload,
    signer_key_id: String,
    signing_key: &ed25519_dalek::SigningKey,
) -> Result<SignedBuilderAttestation, QuorumError> {
    validate_attestation_payload(&payload)?;
    validate_key_id(&signer_key_id, "signer_key_id")?;

    let message = canonical_attestation_signing_bytes(&payload, &signer_key_id);
    let signature = signing_key.sign(&message);
    let signature_hex = HEXLOWER.encode(&signature.to_bytes());

    let signed = SignedBuilderAttestation {
        payload,
        signer_key_id,
        signature_hex,
    };
    validate_signed_builder_attestation_format(&signed)?;
    assert_eq!(signed.signature_hex.len(), ED25519_SIGNATURE_HEX_CHARS);
    Ok(signed)
}

/// Verify a single [`SignedBuilderAttestation`] against `policy`, enforcing
/// schema/field validity, optional ABI cutoff requirement, exact `(builder_id,
/// key_id)` policy binding, and strict Ed25519 signature verification.
pub fn verify_builder_attestation(
    policy: &QuorumPromotionPolicy,
    attestation: &SignedBuilderAttestation,
) -> Result<VerifiedBuilderAttestation, QuorumError> {
    validate_quorum_policy(policy)?;
    validate_signed_builder_attestation_format(attestation)?;

    if policy.require_abi_cutoff_digest && attestation.payload.abi_cutoff_digest_blake3.is_none() {
        return Err(QuorumError::MissingRequiredAbiCutoffDigest {
            builder_id: attestation.payload.builder_id.clone(),
        });
    }

    let Some(trusted) = policy.trusted_builders.iter().find(|entry| entry.builder_id == attestation.payload.builder_id)
    else {
        return Err(QuorumError::UnknownBuilder {
            builder_id: attestation.payload.builder_id.clone(),
        });
    };
    if trusted.key_id != attestation.signer_key_id {
        return Err(QuorumError::MismatchedBuilderKey {
            builder_id: attestation.payload.builder_id.clone(),
            expected_key_id: trusted.key_id.clone(),
            actual_key_id: attestation.signer_key_id.clone(),
        });
    }

    let verifying_key = parse_verifying_key(&trusted.public_key_hex, "trusted_builders.public_key_hex")?;
    let signature = parse_signature(&attestation.signature_hex, "signature_hex")?;
    let message = canonical_attestation_signing_bytes(&attestation.payload, &attestation.signer_key_id);

    verifying_key
        .verify_strict(&message, &signature)
        .map_err(|_| QuorumError::InvalidEd25519Signature {
            builder_id: attestation.payload.builder_id.clone(),
            signer_key_id: attestation.signer_key_id.clone(),
        })?;

    Ok(VerifiedBuilderAttestation {
        payload: attestation.payload.clone(),
        signer_key_id: attestation.signer_key_id.clone(),
        public_key_hex: trusted.public_key_hex.clone(),
    })
}

/// Evaluate a slice of signed builder attestations for `expected_action_digest`
/// under `policy`.
///
/// Enforces:
/// 1. Strict policy validation and 100% Ed25519 verification of EVERY attestation.
/// 2. Action digest binding to `expected_action_digest`.
/// 3. Immediate fail-closed [`QuorumError::ReproducibilityDivergence`] if ANY two verified
///    attestations disagree on `output_tree_blake3` OR `abi_cutoff_digest_blake3`.
/// 4. Deduplication by BOTH `builder_id` AND `public_key_hex` so a single builder submitting twice
///    can NEVER reach quorum.
/// 5. Auto-promotion to [`QuorumEvaluationOutcome::Promoted`] with a canonical, order-independent
///    `receipt_digest_blake3` once `>= policy.min_distinct_builders` distinct builders agree
///    bit-for-bit.
pub fn evaluate_quorum_promotion(
    policy: &QuorumPromotionPolicy,
    expected_action_digest: &str,
    attestations: &[SignedBuilderAttestation],
) -> Result<QuorumEvaluationOutcome, QuorumError> {
    validate_quorum_policy(policy)?;
    validate_blake3_hex(expected_action_digest, "expected_action_digest")?;

    if attestations.is_empty() {
        return Err(QuorumError::NoAttestations);
    }
    if attestations.len() > MAX_ATTESTATIONS_PER_EVALUATION {
        return Err(QuorumError::TooManyAttestations {
            count: attestations.len(),
            max: MAX_ATTESTATIONS_PER_EVALUATION,
        });
    }

    let mut consensus_output: Option<String> = None;
    let mut consensus_abi_cutoff: Option<Option<String>> = None;
    let mut distinct_builders: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_public_keys: BTreeSet<String> = BTreeSet::new();
    let mut host_arches: BTreeSet<String> = BTreeSet::new();

    for attestation in attestations {
        let verified = verify_builder_attestation(policy, attestation)?;
        if verified.payload.action_digest_blake3 != expected_action_digest {
            return Err(QuorumError::ActionDigestMismatch {
                expected: expected_action_digest.to_string(),
                actual: verified.payload.action_digest_blake3,
                builder_id: verified.payload.builder_id,
            });
        }

        match (&consensus_output, &consensus_abi_cutoff) {
            (None, None) => {
                consensus_output = Some(verified.payload.output_tree_blake3.clone());
                consensus_abi_cutoff = Some(verified.payload.abi_cutoff_digest_blake3.clone());
            }
            (Some(expected_output), Some(expected_abi)) => {
                let output_diverged = verified.payload.output_tree_blake3 != *expected_output;
                let abi_diverged = verified.payload.abi_cutoff_digest_blake3 != *expected_abi;
                if output_diverged || abi_diverged {
                    return Err(QuorumError::ReproducibilityDivergence {
                        action_digest_blake3: expected_action_digest.to_string(),
                        expected_output_tree_blake3: expected_output.clone(),
                        conflicting_builder_id: verified.payload.builder_id,
                        conflicting_output_tree_blake3: verified.payload.output_tree_blake3,
                        abi_cutoff_diverged: abi_diverged,
                    });
                }
            }
            _ => unreachable!("consensus output and abi cutoff are initialized together"),
        }

        // Deduplicate by BOTH builder_id and public_key_hex.
        if distinct_builders.contains_key(&verified.payload.builder_id)
            || seen_public_keys.contains(&verified.public_key_hex)
        {
            continue;
        }
        distinct_builders.insert(verified.payload.builder_id, verified.signer_key_id);
        seen_public_keys.insert(verified.public_key_hex);
        host_arches.insert(verified.payload.host_arch);
    }

    assert_eq!(distinct_builders.len(), seen_public_keys.len());

    let output_tree_blake3 = consensus_output.ok_or(QuorumError::NoAttestations)?;
    let abi_cutoff_digest_blake3 = consensus_abi_cutoff.ok_or(QuorumError::NoAttestations)?;

    if distinct_builders.len() < policy.min_distinct_builders {
        let verified_builders: Vec<String> = distinct_builders.into_keys().collect();
        assert!(verified_builders.len() < policy.min_distinct_builders);
        return Ok(QuorumEvaluationOutcome::PendingQuorum {
            action_digest_blake3: expected_action_digest.to_string(),
            output_tree_blake3,
            abi_cutoff_digest_blake3,
            verified_builders,
            required_builders: policy.min_distinct_builders,
        });
    }

    let attesting_builders: Vec<String> = distinct_builders.keys().cloned().collect();
    let mut attesting_key_ids: Vec<String> = distinct_builders.into_values().collect();
    attesting_key_ids.sort();
    attesting_key_ids.dedup();
    let host_arches: Vec<String> = host_arches.into_iter().collect();

    let mut receipt = QuorumPromotionReceipt {
        schema: RUST_QUORUM_RECEIPT_SCHEMA.to_string(),
        receipt_digest_blake3: String::new(),
        action_digest_blake3: expected_action_digest.to_string(),
        output_tree_blake3,
        abi_cutoff_digest_blake3,
        attesting_builders,
        attesting_key_ids,
        required_builders: policy.min_distinct_builders,
        host_arches,
    };
    receipt.receipt_digest_blake3 = compute_quorum_receipt_digest(&receipt)?;
    validate_quorum_receipt(&receipt)?;
    assert!(receipt.attesting_builders.len() >= policy.min_distinct_builders);
    assert_eq!(receipt.attesting_builders.len(), receipt.attesting_key_ids.len());
    Ok(QuorumEvaluationOutcome::Promoted(receipt))
}

/// Validate a [`QuorumPromotionReceipt`]'s internal invariants, canonical
/// ordering, and self-verifying `receipt_digest_blake3` seal.
pub fn validate_quorum_receipt(receipt: &QuorumPromotionReceipt) -> Result<(), QuorumError> {
    validate_quorum_receipt_fields(receipt)?;
    validate_blake3_hex(&receipt.receipt_digest_blake3, "receipt.receipt_digest_blake3")?;
    let expected_digest = compute_quorum_receipt_digest(receipt)?;
    if receipt.receipt_digest_blake3 != expected_digest {
        return Err(QuorumError::ReceiptDigestMismatch {
            expected: expected_digest,
            actual: receipt.receipt_digest_blake3.clone(),
        });
    }
    assert_eq!(receipt.receipt_digest_blake3.len(), BLAKE3_HEX_CHARS);
    Ok(())
}

/// Recompute the canonical domain-separated BLAKE3 hex digest for a
/// [`QuorumPromotionReceipt`].
pub fn compute_quorum_receipt_digest(receipt: &QuorumPromotionReceipt) -> Result<String, QuorumError> {
    validate_quorum_receipt_fields(receipt)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(QUORUM_RECEIPT_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_str_field(&mut hasher, b"schema", &receipt.schema);
    hash_str_field(&mut hasher, b"action_digest_blake3", &receipt.action_digest_blake3);
    hash_str_field(&mut hasher, b"output_tree_blake3", &receipt.output_tree_blake3);
    hash_opt_str_field(&mut hasher, b"abi_cutoff_digest_blake3", receipt.abi_cutoff_digest_blake3.as_deref());
    hash_u64_field(&mut hasher, b"required_builders", u64::try_from(receipt.required_builders).unwrap_or(u64::MAX));
    hash_str_slice_field(&mut hasher, b"attesting_builders", &receipt.attesting_builders);
    hash_str_slice_field(&mut hasher, b"attesting_key_ids", &receipt.attesting_key_ids);
    hash_str_slice_field(&mut hasher, b"host_arches", &receipt.host_arches);

    let digest_hex = hasher.finalize().to_hex().to_string();
    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);
    assert!(digest_hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    Ok(digest_hex)
}

/// Strictly verify a [`QuorumPromotionReceipt`] against `policy` and its backing
/// signed builder `attestations`, failing closed on tampered receipt digests,
/// forged signatures, policy mismatch, insufficient quorum, or reproducibility
/// divergence.
pub fn verify_quorum_promotion_receipt(
    policy: &QuorumPromotionPolicy,
    receipt: &QuorumPromotionReceipt,
    attestations: &[SignedBuilderAttestation],
) -> Result<(), QuorumError> {
    validate_quorum_policy(policy)?;
    validate_quorum_receipt(receipt)?;

    if policy.require_abi_cutoff_digest && receipt.abi_cutoff_digest_blake3.is_none() {
        return Err(QuorumError::MissingRequiredAbiCutoffDigest {
            builder_id: "receipt".to_string(),
        });
    }

    match evaluate_quorum_promotion(policy, &receipt.action_digest_blake3, attestations)? {
        QuorumEvaluationOutcome::PendingQuorum {
            verified_builders,
            required_builders,
            ..
        } => Err(QuorumError::QuorumNotMet {
            verified_count: verified_builders.len(),
            required_builders,
        }),
        QuorumEvaluationOutcome::Promoted(recomputed) => {
            if recomputed != *receipt {
                return Err(QuorumError::ReceiptMismatch {
                    detail: "receipt-does-not-match-verified-attestations",
                });
            }
            Ok(())
        }
    }
}

fn validate_quorum_receipt_fields(receipt: &QuorumPromotionReceipt) -> Result<(), QuorumError> {
    if receipt.schema != RUST_QUORUM_RECEIPT_SCHEMA {
        return Err(QuorumError::UnsupportedSchema {
            field: "receipt.schema",
            expected: RUST_QUORUM_RECEIPT_SCHEMA,
            actual: receipt.schema.clone(),
        });
    }
    validate_blake3_hex(&receipt.action_digest_blake3, "receipt.action_digest_blake3")?;
    validate_blake3_hex(&receipt.output_tree_blake3, "receipt.output_tree_blake3")?;
    if let Some(abi_digest) = &receipt.abi_cutoff_digest_blake3 {
        validate_blake3_hex(abi_digest, "receipt.abi_cutoff_digest_blake3")?;
    }
    if receipt.required_builders < MIN_QUORUM_BUILDERS || receipt.required_builders > MAX_QUORUM_BUILDERS {
        return Err(QuorumError::InvalidReceiptField {
            field: "required_builders",
            detail: "out-of-range",
        });
    }
    if receipt.attesting_builders.len() < receipt.required_builders
        || receipt.attesting_builders.len() > MAX_QUORUM_BUILDERS
    {
        return Err(QuorumError::InvalidReceiptField {
            field: "attesting_builders",
            detail: "count-out-of-range",
        });
    }
    if receipt.attesting_key_ids.len() != receipt.attesting_builders.len() {
        return Err(QuorumError::InvalidReceiptField {
            field: "attesting_key_ids",
            detail: "count-mismatch",
        });
    }
    if receipt.host_arches.is_empty() || receipt.host_arches.len() > MAX_QUORUM_BUILDERS {
        return Err(QuorumError::InvalidReceiptField {
            field: "host_arches",
            detail: "count-out-of-range",
        });
    }

    for builder_id in &receipt.attesting_builders {
        validate_builder_id(builder_id, "receipt.attesting_builders")?;
    }
    for key_id in &receipt.attesting_key_ids {
        validate_key_id(key_id, "receipt.attesting_key_ids")?;
    }
    for arch in &receipt.host_arches {
        validate_host_arch(arch, "receipt.host_arches")?;
    }

    if !is_strictly_sorted(&receipt.attesting_builders) {
        return Err(QuorumError::InvalidReceiptField {
            field: "attesting_builders",
            detail: "not-sorted-unique",
        });
    }
    if !is_strictly_sorted(&receipt.attesting_key_ids) {
        return Err(QuorumError::InvalidReceiptField {
            field: "attesting_key_ids",
            detail: "not-sorted-unique",
        });
    }
    if !is_strictly_sorted(&receipt.host_arches) {
        return Err(QuorumError::InvalidReceiptField {
            field: "host_arches",
            detail: "not-sorted-unique",
        });
    }

    Ok(())
}

fn canonical_attestation_signing_bytes(payload: &BuilderAttestationPayload, signer_key_id: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(512);
    message.extend_from_slice(ATTESTATION_SIGNATURE_DOMAIN);
    message.push(FIELD_SEPARATOR);
    push_str_field(&mut message, b"schema", &payload.schema);
    push_str_field(&mut message, b"action_digest_blake3", &payload.action_digest_blake3);
    push_str_field(&mut message, b"output_tree_blake3", &payload.output_tree_blake3);
    push_opt_str_field(&mut message, b"abi_cutoff_digest_blake3", payload.abi_cutoff_digest_blake3.as_deref());
    push_str_field(&mut message, b"builder_id", &payload.builder_id);
    push_str_field(&mut message, b"host_arch", &payload.host_arch);
    push_str_field(&mut message, b"rustc_version_digest", &payload.rustc_version_digest);
    push_str_field(&mut message, b"signer_key_id", signer_key_id);
    assert!(message.starts_with(ATTESTATION_SIGNATURE_DOMAIN));
    message
}

fn push_len(buf: &mut Vec<u8>, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    buf.extend_from_slice(&len_u64.to_le_bytes());
}

fn push_str_field(buf: &mut Vec<u8>, tag: &[u8], value: &str) {
    buf.extend_from_slice(tag);
    buf.push(FIELD_SEPARATOR);
    push_len(buf, value.len());
    buf.extend_from_slice(value.as_bytes());
}

fn push_opt_str_field(buf: &mut Vec<u8>, tag: &[u8], value: Option<&str>) {
    buf.extend_from_slice(tag);
    buf.push(FIELD_SEPARATOR);
    match value {
        Some(text) => {
            buf.push(1);
            push_len(buf, text.len());
            buf.extend_from_slice(text.as_bytes());
        }
        None => {
            buf.push(0);
        }
    }
}

fn hash_len(hasher: &mut blake3::Hasher, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());
}

fn hash_str_field(hasher: &mut blake3::Hasher, tag: &[u8], value: &str) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn hash_opt_str_field(hasher: &mut blake3::Hasher, tag: &[u8], value: Option<&str>) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_len(hasher, text.len());
            hasher.update(text.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_u64_field(hasher: &mut blake3::Hasher, tag: &[u8], value: u64) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(&value.to_le_bytes());
}

fn hash_str_slice_field(hasher: &mut blake3::Hasher, tag: &[u8], values: &[String]) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(hasher, values.len());
    for value in values {
        hash_len(hasher, value.len());
        hasher.update(value.as_bytes());
    }
}

fn is_strictly_sorted(values: &[String]) -> bool {
    values.windows(2).all(|pair| pair[0] < pair[1])
}

/// Validate a portable, path-safe ASCII builder identifier (`[A-Za-z0-9._-]`,
/// excluding `.` and `..`).
pub fn validate_builder_id(value: &str, field: &'static str) -> Result<(), QuorumError> {
    if value.is_empty() {
        return Err(QuorumError::InvalidIdentifier { field, detail: "empty" });
    }
    if value.len() > MAX_QUORUM_IDENTIFIER_BYTES {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if matches!(value, "." | "..") {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "reserved-path-component",
        });
    }
    if !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

fn validate_key_id(value: &str, field: &'static str) -> Result<(), QuorumError> {
    if value.is_empty() {
        return Err(QuorumError::InvalidIdentifier { field, detail: "empty" });
    }
    if value.len() > MAX_QUORUM_IDENTIFIER_BYTES {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')) {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

fn validate_host_arch(value: &str, field: &'static str) -> Result<(), QuorumError> {
    if value.is_empty() {
        return Err(QuorumError::InvalidIdentifier { field, detail: "empty" });
    }
    if value.len() > MAX_QUORUM_IDENTIFIER_BYTES {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Err(QuorumError::InvalidIdentifier {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

/// Validate a canonical 64-character lowercase hexadecimal BLAKE3 digest.
pub fn validate_blake3_hex(value: &str, field: &'static str) -> Result<(), QuorumError> {
    let is_valid = value.len() == BLAKE3_HEX_CHARS
        && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !is_valid {
        return Err(QuorumError::InvalidHex {
            field,
            expected_chars: BLAKE3_HEX_CHARS,
            actual_len: value.len(),
        });
    }
    Ok(())
}

fn decode_exact_lower_hex<const N: usize>(value: &str, field: &'static str) -> Result<[u8; N], QuorumError> {
    let expected_chars = N.saturating_mul(2);
    if value.len() != expected_chars
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(QuorumError::InvalidHex {
            field,
            expected_chars,
            actual_len: value.len(),
        });
    }
    let decoded = HEXLOWER.decode(value.as_bytes()).map_err(|_| QuorumError::InvalidHex {
        field,
        expected_chars,
        actual_len: value.len(),
    })?;
    let bytes: [u8; N] = decoded.try_into().map_err(|_| QuorumError::InvalidHex {
        field,
        expected_chars,
        actual_len: value.len(),
    })?;
    Ok(bytes)
}

fn parse_verifying_key(hex: &str, field: &'static str) -> Result<ed25519_dalek::VerifyingKey, QuorumError> {
    let bytes = decode_exact_lower_hex::<ED25519_PUBLIC_KEY_BYTES>(hex, field)?;
    ed25519_dalek::VerifyingKey::from_bytes(&bytes).map_err(|_| QuorumError::InvalidEd25519PublicKey { field })
}

fn parse_signature(hex: &str, field: &'static str) -> Result<ed25519_dalek::Signature, QuorumError> {
    let bytes = decode_exact_lower_hex::<ED25519_SIGNATURE_BYTES>(hex, field)?;
    Ok(ed25519_dalek::Signature::from_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::vec;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::early_cutoff::RustAbiCutoffInput;
    use crate::early_cutoff::compute_abi_cutoff_digest;

    fn hash_hex(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn signing_key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; ED25519_PUBLIC_KEY_BYTES])
    }

    fn pubkey_hex(key: &ed25519_dalek::SigningKey) -> String {
        HEXLOWER.encode(key.verifying_key().as_bytes())
    }

    fn sample_abi_cutoff_digest() -> RustAbiCutoffDigest {
        compute_abi_cutoff_digest(&RustAbiCutoffInput {
            crate_name: "mantle_core".to_string(),
            crate_type: "rlib".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_version_digest: *blake3::hash(b"rustc-1.96.0").as_bytes(),
            rmeta_blake3: *blake3::hash(b"rmeta-v1").as_bytes(),
            proc_macro_dylib_blake3: None,
            exported_cfg_flags: BTreeMap::new(),
        })
        .expect("compute abi cutoff digest")
    }

    fn two_builder_policy(
        k1: &ed25519_dalek::SigningKey,
        k2: &ed25519_dalek::SigningKey,
        require_abi_cutoff_digest: bool,
    ) -> QuorumPromotionPolicy {
        QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "aspen1-ed25519-v1".to_string(),
                    public_key_hex: pubkey_hex(k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen2".to_string(),
                    key_id: "aspen2-ed25519-v1".to_string(),
                    public_key_hex: pubkey_hex(k2),
                },
            ],
            require_abi_cutoff_digest,
        }
    }

    fn make_payload(
        action: &str,
        output: &str,
        abi: Option<&str>,
        builder_id: &str,
        host_arch: &str,
    ) -> BuilderAttestationPayload {
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_string(),
            action_digest_blake3: action.to_string(),
            output_tree_blake3: output.to_string(),
            abi_cutoff_digest_blake3: abi.map(ToString::to_string),
            builder_id: builder_id.to_string(),
            host_arch: host_arch.to_string(),
            rustc_version_digest: hash_hex(b"rustc-1.96.0"),
        }
    }

    #[test]
    fn single_builder_stays_pending_and_duplicate_builder_never_reaches_quorum() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let policy = two_builder_policy(&k1, &k2, true);
        let action = hash_hex(b"action-1");
        let output = hash_hex(b"output-tree-1");
        let abi = sample_abi_cutoff_digest();

        let payload = make_payload(&action, &output, None, "aspen1", "x86_64-linux").with_abi_cutoff_digest(&abi);
        let att1 = sign_builder_attestation(payload.clone(), "aspen1-ed25519-v1".to_string(), &k1).expect("sign att1");

        // 1 builder -> PendingQuorum.
        let outcome1 = evaluate_quorum_promotion(&policy, &action, core::slice::from_ref(&att1)).expect("eval 1");
        assert_eq!(outcome1, QuorumEvaluationOutcome::PendingQuorum {
            action_digest_blake3: action.clone(),
            output_tree_blake3: output.clone(),
            abi_cutoff_digest_blake3: Some(abi.as_hex().to_string()),
            verified_builders: vec!["aspen1".to_string()],
            required_builders: 2,
        });

        // Same builder submitting twice NEVER reaches quorum of 2!
        let att1_repeat = sign_builder_attestation(payload, "aspen1-ed25519-v1".to_string(), &k1).expect("sign repeat");
        let outcome_dup = evaluate_quorum_promotion(&policy, &action, &[att1, att1_repeat]).expect("eval dup");
        assert_eq!(outcome_dup, QuorumEvaluationOutcome::PendingQuorum {
            action_digest_blake3: action,
            output_tree_blake3: output,
            abi_cutoff_digest_blake3: Some(abi.as_hex().to_string()),
            verified_builders: vec!["aspen1".to_string()],
            required_builders: 2,
        });
    }

    #[test]
    fn policy_rejects_duplicate_builder_id_key_id_or_shared_public_key() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);

        // Two builder IDs sharing one Ed25519 public key MUST be rejected!
        let shared_key_policy = QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "key-1".to_string(),
                    public_key_hex: pubkey_hex(&k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen2".to_string(),
                    key_id: "key-2".to_string(),
                    public_key_hex: pubkey_hex(&k1),
                },
            ],
            require_abi_cutoff_digest: false,
        };
        assert_eq!(
            validate_quorum_policy(&shared_key_policy),
            Err(QuorumError::DuplicateTrustedPublicKey {
                public_key_hex: pubkey_hex(&k1),
            })
        );

        // Duplicate builder_id rejected.
        let dup_builder_policy = QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "key-1".to_string(),
                    public_key_hex: pubkey_hex(&k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "key-2".to_string(),
                    public_key_hex: pubkey_hex(&k2),
                },
            ],
            require_abi_cutoff_digest: false,
        };
        assert_eq!(
            validate_quorum_policy(&dup_builder_policy),
            Err(QuorumError::DuplicateTrustedBuilderId {
                builder_id: "aspen1".to_string(),
            })
        );

        // Duplicate key_id rejected.
        let dup_key_id_policy = QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "shared-key-id".to_string(),
                    public_key_hex: pubkey_hex(&k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen2".to_string(),
                    key_id: "shared-key-id".to_string(),
                    public_key_hex: pubkey_hex(&k2),
                },
            ],
            require_abi_cutoff_digest: false,
        };
        assert_eq!(
            validate_quorum_policy(&dup_key_id_policy),
            Err(QuorumError::DuplicateTrustedKeyId {
                key_id: "shared-key-id".to_string(),
            })
        );

        // min_distinct_builders < 2 rejected.
        let min_too_low = QuorumPromotionPolicy {
            min_distinct_builders: 1,
            trusted_builders: vec![TrustedBuilderKey {
                builder_id: "aspen1".to_string(),
                key_id: "key-1".to_string(),
                public_key_hex: pubkey_hex(&k1),
            }],
            require_abi_cutoff_digest: false,
        };
        assert!(matches!(validate_quorum_policy(&min_too_low), Err(QuorumError::InvalidPolicyMinBuilders { .. })));
    }

    #[test]
    fn two_distinct_builders_promote_with_order_independent_verifiable_receipt() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let policy = two_builder_policy(&k1, &k2, true);
        let action = hash_hex(b"action-quorum");
        let output = hash_hex(b"output-quorum");
        let abi = sample_abi_cutoff_digest();

        let att1 = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign aspen1");
        let att2 = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "aspen2", "aarch64-linux"),
            "aspen2-ed25519-v1".to_string(),
            &k2,
        )
        .expect("sign aspen2");

        let outcome_12 =
            evaluate_quorum_promotion(&policy, &action, &[att1.clone(), att2.clone()]).expect("promote 12");
        let outcome_21 =
            evaluate_quorum_promotion(&policy, &action, &[att2.clone(), att1.clone()]).expect("promote 21");

        assert_eq!(outcome_12, outcome_21);
        let QuorumEvaluationOutcome::Promoted(receipt) = outcome_12 else {
            panic!("expected Promoted");
        };

        assert_eq!(receipt.schema, RUST_QUORUM_RECEIPT_SCHEMA);
        assert_eq!(receipt.action_digest_blake3, action);
        assert_eq!(receipt.output_tree_blake3, output);
        assert_eq!(receipt.abi_cutoff_digest_blake3.as_deref(), Some(abi.as_hex()));
        assert_eq!(receipt.attesting_builders, vec!["aspen1".to_string(), "aspen2".to_string()]);
        assert_eq!(receipt.attesting_key_ids, vec!["aspen1-ed25519-v1".to_string(), "aspen2-ed25519-v1".to_string()]);
        assert_eq!(receipt.host_arches, vec!["aarch64-linux".to_string(), "x86_64-linux".to_string()]);
        assert_eq!(receipt.required_builders, 2);

        verify_quorum_promotion_receipt(&policy, &receipt, &[att1.clone(), att2.clone()]).expect("verify receipt");

        // Tampered receipt digest fails closed!
        let mut tampered_receipt = receipt.clone();
        tampered_receipt.receipt_digest_blake3 = hash_hex(b"forged-receipt-digest");
        assert!(matches!(
            verify_quorum_promotion_receipt(&policy, &tampered_receipt, &[att1.clone(), att2.clone()]),
            Err(QuorumError::ReceiptDigestMismatch { .. })
        ));

        // Missing backing attestation fails closed!
        assert!(matches!(
            verify_quorum_promotion_receipt(&policy, &receipt, &[att1]),
            Err(QuorumError::QuorumNotMet {
                verified_count: 1,
                required_builders: 2
            })
        ));
    }

    #[test]
    fn forged_signature_untrusted_builder_and_one_bit_tamper_fail_closed() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let rogue = signing_key(99);
        let policy = two_builder_policy(&k1, &k2, true);
        let action = hash_hex(b"action-sec");
        let output = hash_hex(b"output-sec");
        let abi = sample_abi_cutoff_digest();

        // 1. Forged signature (signed with wrong key for aspen1).
        let forged = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &rogue,
        )
        .expect("sign rogue");
        assert!(matches!(
            verify_builder_attestation(&policy, &forged),
            Err(QuorumError::InvalidEd25519Signature { .. })
        ));

        // 2. Untrusted builder.
        let untrusted = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "rogue-node", "x86_64-linux"),
            "rogue-key-v1".to_string(),
            &rogue,
        )
        .expect("sign untrusted");
        assert!(matches!(verify_builder_attestation(&policy, &untrusted), Err(QuorumError::UnknownBuilder { .. })));

        // 3. Mismatched builder_id / key_id.
        let mismatched = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "aspen1", "x86_64-linux"),
            "aspen2-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign mismatched");
        assert!(matches!(
            verify_builder_attestation(&policy, &mismatched),
            Err(QuorumError::MismatchedBuilderKey { .. })
        ));

        // 4. 1-bit payload tamper after signing.
        let mut tampered = sign_builder_attestation(
            make_payload(&action, &output, Some(abi.as_hex()), "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign valid");
        let last_char = tampered.payload.output_tree_blake3.pop().expect("non-empty");
        tampered.payload.output_tree_blake3.push(if last_char == '0' { '1' } else { '0' });
        assert!(matches!(
            verify_builder_attestation(&policy, &tampered),
            Err(QuorumError::InvalidEd25519Signature { .. })
        ));

        // 5. Missing required abi_cutoff_digest_blake3 fails closed.
        let missing_abi = sign_builder_attestation(
            make_payload(&action, &output, None, "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign missing abi");
        assert!(matches!(
            verify_builder_attestation(&policy, &missing_abi),
            Err(QuorumError::MissingRequiredAbiCutoffDigest { .. })
        ));

        // 6. Action digest mismatch fails closed.
        let wrong_action = sign_builder_attestation(
            make_payload(&hash_hex(b"other-action"), &output, Some(abi.as_hex()), "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign wrong action");
        assert!(matches!(
            evaluate_quorum_promotion(&policy, &action, &[wrong_action]),
            Err(QuorumError::ActionDigestMismatch { .. })
        ));
    }

    #[test]
    fn reproducibility_divergence_on_output_tree_or_abi_cutoff_fails_closed() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let policy = two_builder_policy(&k1, &k2, true);
        let action = hash_hex(b"action-div");
        let output_a = hash_hex(b"output-a");
        let output_b = hash_hex(b"output-b");
        let abi_a = hash_hex(b"abi-a");
        let abi_b = hash_hex(b"abi-b");

        let att1 = sign_builder_attestation(
            make_payload(&action, &output_a, Some(&abi_a), "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign att1");

        // 1. 2nd trusted builder disagrees on output_tree_blake3.
        let att2_diff_output = sign_builder_attestation(
            make_payload(&action, &output_b, Some(&abi_a), "aspen2", "x86_64-linux"),
            "aspen2-ed25519-v1".to_string(),
            &k2,
        )
        .expect("sign att2 diff output");
        assert_eq!(
            evaluate_quorum_promotion(&policy, &action, &[att1.clone(), att2_diff_output]),
            Err(QuorumError::ReproducibilityDivergence {
                action_digest_blake3: action.clone(),
                expected_output_tree_blake3: output_a.clone(),
                conflicting_builder_id: "aspen2".to_string(),
                conflicting_output_tree_blake3: output_b,
                abi_cutoff_diverged: false,
            })
        );

        // 2. 2nd trusted builder matches output_tree_blake3 but disagrees on abi_cutoff_digest_blake3!
        let att2_diff_abi = sign_builder_attestation(
            make_payload(&action, &output_a, Some(&abi_b), "aspen2", "x86_64-linux"),
            "aspen2-ed25519-v1".to_string(),
            &k2,
        )
        .expect("sign att2 diff abi");
        assert_eq!(
            evaluate_quorum_promotion(&policy, &action, &[att1, att2_diff_abi]),
            Err(QuorumError::ReproducibilityDivergence {
                action_digest_blake3: action,
                expected_output_tree_blake3: output_a.clone(),
                conflicting_builder_id: "aspen2".to_string(),
                conflicting_output_tree_blake3: output_a,
                abi_cutoff_diverged: true,
            })
        );
    }

    #[test]
    fn third_trusted_builder_diverging_fails_closed_even_when_first_two_agree() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let k3 = signing_key(33);
        let policy = QuorumPromotionPolicy {
            min_distinct_builders: 2,
            trusted_builders: vec![
                TrustedBuilderKey {
                    builder_id: "aspen1".to_string(),
                    key_id: "aspen1-k1".to_string(),
                    public_key_hex: pubkey_hex(&k1),
                },
                TrustedBuilderKey {
                    builder_id: "aspen2".to_string(),
                    key_id: "aspen2-k1".to_string(),
                    public_key_hex: pubkey_hex(&k2),
                },
                TrustedBuilderKey {
                    builder_id: "aspen3".to_string(),
                    key_id: "aspen3-k1".to_string(),
                    public_key_hex: pubkey_hex(&k3),
                },
            ],
            require_abi_cutoff_digest: false,
        };

        let action = hash_hex(b"action-3");
        let output_good = hash_hex(b"output-good");
        let output_bad = hash_hex(b"output-bad");

        let att1 = sign_builder_attestation(
            make_payload(&action, &output_good, None, "aspen1", "x86_64-linux"),
            "aspen1-k1".to_string(),
            &k1,
        )
        .expect("att1");
        let att2 = sign_builder_attestation(
            make_payload(&action, &output_good, None, "aspen2", "x86_64-linux"),
            "aspen2-k1".to_string(),
            &k2,
        )
        .expect("att2");
        let att3 = sign_builder_attestation(
            make_payload(&action, &output_bad, None, "aspen3", "aarch64-linux"),
            "aspen3-k1".to_string(),
            &k3,
        )
        .expect("att3");

        assert!(matches!(
            evaluate_quorum_promotion(&policy, &action, &[att1, att2, att3]),
            Err(QuorumError::ReproducibilityDivergence {
                conflicting_builder_id,
                abi_cutoff_diverged: false,
                ..
            }) if conflicting_builder_id == "aspen3"
        ));
    }

    #[test]
    fn serde_rejects_unknown_fields_on_attestation_policy_and_receipt() {
        let k1 = signing_key(11);
        let k2 = signing_key(22);
        let policy = two_builder_policy(&k1, &k2, false);
        let mut val = serde_json::to_value(&policy).expect("to_value");
        val.as_object_mut().expect("object").insert("extra".to_string(), serde_json::json!(1));
        assert!(serde_json::from_value::<QuorumPromotionPolicy>(val).is_err());

        let action = hash_hex(b"action-serde");
        let output = hash_hex(b"output-serde");
        let att = sign_builder_attestation(
            make_payload(&action, &output, None, "aspen1", "x86_64-linux"),
            "aspen1-ed25519-v1".to_string(),
            &k1,
        )
        .expect("sign");
        let mut att_val = serde_json::to_value(&att).expect("to_value");
        att_val.as_object_mut().expect("object").insert("injected".to_string(), serde_json::json!(true));
        assert!(serde_json::from_value::<SignedBuilderAttestation>(att_val).is_err());
    }
}
