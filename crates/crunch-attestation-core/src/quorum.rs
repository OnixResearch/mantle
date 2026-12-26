//! Pure `#![no_std]` multi-builder quorum verification for build receipts.
//!
//! Enforces `k`-of-`n` independent builder agreement with fail-closed policy
//! validation, cryptographic signature verification callback, distinct builder
//! identities, optional distinct host identities, and exact agreement on
//! action, output, and ABI digests.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// Domain separation prefix for canonical builder receipt signing payloads.
pub const QUORUM_RECEIPT_SIGNING_DOMAIN: &[u8] = b"mantle.quorum.builder-receipt.v1";

/// Byte width of an Ed25519 verifying key.
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;

/// Byte width of an Ed25519 detached signature.
pub const ED25519_SIGNATURE_LEN: usize = 64;

/// Byte width of a BLAKE3 digest.
pub const BLAKE3_DIGEST_LEN: usize = 32;

/// Upper bound on trusted builders in one quorum policy.
pub const MAX_QUORUM_BUILDERS: u32 = 256;

/// Upper bound on receipts evaluated in a single quorum decision.
pub const MAX_QUORUM_RECEIPTS: u32 = 1_024;

/// Upper bound on identifier field length (bytes) for builder and host IDs.
pub const MAX_QUORUM_ID_BYTES: u32 = 256;

const FIELD_SEPARATOR: u8 = 0;
const ABI_ABSENT_TAG: u8 = 0;
const ABI_PRESENT_TAG: u8 = 1;

const _: () = assert!(MAX_QUORUM_BUILDERS >= 1, "quorum builder limit must be positive");
const _: () =
    assert!(MAX_QUORUM_RECEIPTS >= MAX_QUORUM_BUILDERS, "quorum receipt limit must cover all trusted builders");
const _: () = assert!(MAX_QUORUM_ID_BYTES >= 1, "quorum identifier limit must be positive");
const _: () = assert!(ED25519_PUBLIC_KEY_LEN == 32);
const _: () = assert!(ED25519_SIGNATURE_LEN == 64);
const _: () = assert!(BLAKE3_DIGEST_LEN == 32);

/// Unique identifier for a builder signing identity.
pub type BuilderId = String;

/// Unique identifier for the physical or logical build host.
pub type HostId = String;

/// Raw 32-byte Ed25519 verifying key.
pub type PublicKeyBytes = [u8; ED25519_PUBLIC_KEY_LEN];

/// Raw 64-byte Ed25519 signature.
pub type SignatureBytes = [u8; ED25519_SIGNATURE_LEN];

/// Raw 32-byte BLAKE3 digest.
pub type DigestBytes = [u8; BLAKE3_DIGEST_LEN];

/// Fail-closed multi-builder quorum policy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumPolicy {
    /// Minimum number of distinct trusted builders required for promotion (`k`).
    /// Must satisfy `1 <= min_independent_builders <= trusted_builders.len()`.
    pub min_independent_builders: u32,
    /// Map of trusted builder identities to their raw 32-byte public keys (`n`).
    pub trusted_builders: BTreeMap<BuilderId, PublicKeyBytes>,
    /// When `true`, every agreeing builder must also report a distinct `host_id`
    /// to prevent single-host collusion or multi-identity replay on one host.
    pub require_distinct_hosts: bool,
}

impl QuorumPolicy {
    /// Construct a new quorum policy.
    #[must_use]
    pub fn new(
        min_independent_builders: u32,
        trusted_builders: BTreeMap<BuilderId, PublicKeyBytes>,
        require_distinct_hosts: bool,
    ) -> Self {
        Self {
            min_independent_builders,
            trusted_builders,
            require_distinct_hosts,
        }
    }

    /// Validate policy invariants fail-closed.
    pub fn validate(&self) -> Result<(), QuorumError> {
        if self.trusted_builders.is_empty() {
            return Err(QuorumError::InvalidPolicy {
                reason: "trusted_builders must not be empty",
            });
        }
        let Ok(trusted_count) = u32::try_from(self.trusted_builders.len()) else {
            return Err(QuorumError::InvalidPolicy {
                reason: "trusted_builders exceeds maximum builder limit",
            });
        };
        if trusted_count > MAX_QUORUM_BUILDERS {
            return Err(QuorumError::InvalidPolicy {
                reason: "trusted_builders exceeds maximum builder limit",
            });
        }
        if self.min_independent_builders == 0 {
            return Err(QuorumError::InvalidPolicy {
                reason: "min_independent_builders must be at least 1",
            });
        }
        if self.min_independent_builders > trusted_count {
            return Err(QuorumError::InvalidPolicy {
                reason: "min_independent_builders exceeds trusted_builders count",
            });
        }
        for (builder_id, public_key) in &self.trusted_builders {
            if !is_valid_identifier(builder_id) {
                return Err(QuorumError::InvalidPolicy {
                    reason: "trusted builder_id is empty, too long, or contains control characters",
                });
            }
            if *public_key == [0u8; ED25519_PUBLIC_KEY_LEN] {
                return Err(QuorumError::InvalidPolicy {
                    reason: "trusted builder public key must not be all-zero",
                });
            }
        }
        assert!(self.min_independent_builders >= 1, "validated threshold must be positive");
        assert!(
            self.min_independent_builders <= trusted_count,
            "validated threshold must not exceed trusted builders"
        );
        Ok(())
    }
}

/// Borrowed receipt fields bound into the canonical BLAKE3 signing payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReceiptSigningFields<'a> {
    pub builder_id: &'a str,
    pub host_id: &'a str,
    pub action_digest_blake3: &'a DigestBytes,
    pub output_digest_blake3: &'a DigestBytes,
    pub abi_digest_blake3: Option<&'a DigestBytes>,
}

/// Signed receipt emitted by one builder for one build action.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderBuildReceipt {
    pub builder_id: BuilderId,
    pub host_id: HostId,
    pub action_digest_blake3: DigestBytes,
    pub output_digest_blake3: DigestBytes,
    pub abi_digest_blake3: Option<DigestBytes>,
    #[serde(with = "fixed_hex")]
    pub signature_bytes: SignatureBytes,
}

/// Result of a passing quorum evaluation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumPromotionDecision {
    pub promoted: bool,
    pub agreeing_builders: Vec<BuilderId>,
    pub action_digest_blake3: DigestBytes,
    pub output_digest_blake3: DigestBytes,
    pub abi_digest_blake3: Option<DigestBytes>,
}

/// Fail-closed rejection reasons for multi-builder quorum evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuorumError {
    /// Policy failed fail-closed validation.
    InvalidPolicy { reason: &'static str },
    /// Receipt list exceeded `MAX_QUORUM_RECEIPTS`.
    TooManyReceipts { limit: u32, actual: u32 },
    /// Receipt carried an empty, oversized, or control-character identifier.
    InvalidReceiptField { field: &'static str },
    /// Receipt claimed a `builder_id` not present in `policy.trusted_builders`.
    UntrustedBuilder { builder_id: BuilderId },
    /// Signature failed verification against the builder's trusted public key.
    InvalidSignature { builder_id: BuilderId },
    /// The same `builder_id` appeared more than once in the receipt set.
    DuplicateBuilder { builder_id: BuilderId },
    /// Multiple receipts reported the same `host_id` while `require_distinct_hosts` is enabled.
    DuplicateHost { host_id: HostId, builder_id: BuilderId },
    /// Two verified builders reported different `action_digest_blake3` values.
    ActionDivergence {
        expected: DigestBytes,
        actual: DigestBytes,
        builder_id: BuilderId,
    },
    /// Two verified builders reported different `output_digest_blake3` values
    /// (non-deterministic build or compromised builder).
    OutputDivergence {
        expected: DigestBytes,
        actual: DigestBytes,
        builder_id: BuilderId,
    },
    /// Two verified builders agreed on output digest but disagreed on `abi_digest_blake3`.
    AbiDivergence {
        expected: Option<DigestBytes>,
        actual: Option<DigestBytes>,
        builder_id: BuilderId,
    },
    /// Fewer than `min_independent_builders` agreeing receipts were verified.
    InsufficientQuorum { required: u32, actual: u32 },
}

impl fmt::Display for QuorumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicy { reason } => write!(f, "invalid quorum policy: {reason}"),
            Self::TooManyReceipts { limit, actual } => {
                write!(f, "quorum receipt count exceeds limit {limit}: {actual}")
            }
            Self::InvalidReceiptField { field } => {
                write!(f, "invalid receipt field: {field}")
            }
            Self::UntrustedBuilder { builder_id } => {
                write!(f, "untrusted builder in quorum receipt: {builder_id}")
            }
            Self::InvalidSignature { builder_id } => {
                write!(f, "invalid signature for builder: {builder_id}")
            }
            Self::DuplicateBuilder { builder_id } => {
                write!(f, "duplicate quorum receipt from builder: {builder_id}")
            }
            Self::DuplicateHost { host_id, builder_id } => {
                write!(f, "duplicate host {host_id} in quorum receipts (builder: {builder_id})")
            }
            Self::ActionDivergence { builder_id, .. } => {
                write!(f, "action digest divergence reported by builder: {builder_id}")
            }
            Self::OutputDivergence { builder_id, .. } => {
                write!(f, "output digest divergence reported by builder: {builder_id}")
            }
            Self::AbiDivergence { builder_id, .. } => {
                write!(f, "ABI digest divergence reported by builder: {builder_id}")
            }
            Self::InsufficientQuorum { required, actual } => {
                write!(f, "insufficient builder quorum: required {required}, got {actual}")
            }
        }
    }
}

/// Compute the canonical domain-separated BLAKE3 signing payload for a receipt's
/// fields (excluding `signature_bytes`).
///
/// Every variable-length field is length-prefixed as little-endian `u64` so
/// field boundaries are unambiguous and `host_id` / `abi_digest_blake3` cannot
/// be rewritten after signing.
#[must_use]
pub fn canonical_receipt_signing_bytes_for_fields(fields: &ReceiptSigningFields<'_>) -> DigestBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(QUORUM_RECEIPT_SIGNING_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    update_length_prefixed(&mut hasher, fields.builder_id.as_bytes());
    update_length_prefixed(&mut hasher, fields.host_id.as_bytes());
    hasher.update(fields.action_digest_blake3);
    hasher.update(fields.output_digest_blake3);
    match fields.abi_digest_blake3 {
        None => {
            hasher.update(&[ABI_ABSENT_TAG]);
        }
        Some(abi_digest) => {
            hasher.update(&[ABI_PRESENT_TAG]);
            hasher.update(abi_digest);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Compute the canonical domain-separated BLAKE3 signing payload for a
/// [`BuilderBuildReceipt`].
#[must_use]
pub fn canonical_receipt_signing_bytes(receipt: &BuilderBuildReceipt) -> DigestBytes {
    canonical_receipt_signing_bytes_for_fields(&ReceiptSigningFields {
        builder_id: &receipt.builder_id,
        host_id: &receipt.host_id,
        action_digest_blake3: &receipt.action_digest_blake3,
        output_digest_blake3: &receipt.output_digest_blake3,
        abi_digest_blake3: receipt.abi_digest_blake3.as_ref(),
    })
}

/// Evaluate a slice of builder build receipts against a fail-closed
/// [`QuorumPolicy`].
///
/// `verify_sig_fn` receives `(public_key_bytes, canonical_signing_payload, signature_bytes)`
/// and must return `true` if and only if the signature is cryptographically valid.
pub fn evaluate_quorum<F>(
    policy: &QuorumPolicy,
    receipts: &[BuilderBuildReceipt],
    mut verify_sig_fn: F,
) -> Result<QuorumPromotionDecision, QuorumError>
where
    F: FnMut(&PublicKeyBytes, &[u8], &SignatureBytes) -> bool,
{
    policy.validate()?;
    assert!(policy.min_independent_builders >= 1, "validated quorum policy must require at least one builder");

    let Ok(receipt_count) = u32::try_from(receipts.len()) else {
        return Err(QuorumError::TooManyReceipts {
            limit: MAX_QUORUM_RECEIPTS,
            actual: MAX_QUORUM_RECEIPTS.saturating_add(1),
        });
    };
    if receipt_count > MAX_QUORUM_RECEIPTS {
        return Err(QuorumError::TooManyReceipts {
            limit: MAX_QUORUM_RECEIPTS,
            actual: receipt_count,
        });
    }

    let mut accumulator = QuorumAccumulator::default();
    for receipt in receipts {
        verify_single_receipt(policy, receipt, &mut verify_sig_fn, &mut accumulator)?;
    }

    let agreeing_builders: Vec<BuilderId> = accumulator.seen_builders.into_iter().collect();
    let Ok(agreeing_count) = u32::try_from(agreeing_builders.len()) else {
        return Err(QuorumError::TooManyReceipts {
            limit: MAX_QUORUM_RECEIPTS,
            actual: MAX_QUORUM_RECEIPTS.saturating_add(1),
        });
    };
    if agreeing_count < policy.min_independent_builders {
        return Err(QuorumError::InsufficientQuorum {
            required: policy.min_independent_builders,
            actual: agreeing_count,
        });
    }

    let Some(digests) = accumulator.agreed else {
        return Err(QuorumError::InsufficientQuorum {
            required: policy.min_independent_builders,
            actual: 0,
        });
    };
    assert!(agreeing_count >= policy.min_independent_builders, "promoted quorum must satisfy policy threshold");

    Ok(QuorumPromotionDecision {
        promoted: true,
        agreeing_builders,
        action_digest_blake3: digests.action_digest_blake3,
        output_digest_blake3: digests.output_digest_blake3,
        abi_digest_blake3: digests.abi_digest_blake3,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AgreedDigests {
    action_digest_blake3: DigestBytes,
    output_digest_blake3: DigestBytes,
    abi_digest_blake3: Option<DigestBytes>,
}

#[derive(Default)]
struct QuorumAccumulator {
    seen_builders: BTreeSet<BuilderId>,
    seen_hosts: BTreeSet<HostId>,
    agreed: Option<AgreedDigests>,
}

fn verify_single_receipt<F>(
    policy: &QuorumPolicy,
    receipt: &BuilderBuildReceipt,
    verify_sig_fn: &mut F,
    accumulator: &mut QuorumAccumulator,
) -> Result<(), QuorumError>
where
    F: FnMut(&PublicKeyBytes, &[u8], &SignatureBytes) -> bool,
{
    if !is_valid_identifier(&receipt.builder_id) {
        return Err(QuorumError::InvalidReceiptField { field: "builder_id" });
    }
    if !is_valid_identifier(&receipt.host_id) {
        return Err(QuorumError::InvalidReceiptField { field: "host_id" });
    }
    assert!(!receipt.builder_id.is_empty(), "validated builder_id must not be empty");
    assert!(!receipt.host_id.is_empty(), "validated host_id must not be empty");

    let public_key = policy.trusted_builders.get(&receipt.builder_id).ok_or_else(|| QuorumError::UntrustedBuilder {
        builder_id: receipt.builder_id.clone(),
    })?;

    let signing_payload = canonical_receipt_signing_bytes(receipt);
    if !verify_sig_fn(public_key, &signing_payload, &receipt.signature_bytes) {
        return Err(QuorumError::InvalidSignature {
            builder_id: receipt.builder_id.clone(),
        });
    }

    if !accumulator.seen_builders.insert(receipt.builder_id.clone()) {
        return Err(QuorumError::DuplicateBuilder {
            builder_id: receipt.builder_id.clone(),
        });
    }

    if policy.require_distinct_hosts && !accumulator.seen_hosts.insert(receipt.host_id.clone()) {
        return Err(QuorumError::DuplicateHost {
            host_id: receipt.host_id.clone(),
            builder_id: receipt.builder_id.clone(),
        });
    }

    check_digest_agreement(&mut accumulator.agreed, receipt)
}

fn check_digest_agreement(
    agreed: &mut Option<AgreedDigests>,
    receipt: &BuilderBuildReceipt,
) -> Result<(), QuorumError> {
    assert!(!receipt.builder_id.is_empty(), "verified receipt must carry builder_id");
    let current = AgreedDigests {
        action_digest_blake3: receipt.action_digest_blake3,
        output_digest_blake3: receipt.output_digest_blake3,
        abi_digest_blake3: receipt.abi_digest_blake3,
    };

    match *agreed {
        None => {
            *agreed = Some(current);
        }
        Some(expected) => {
            if expected.action_digest_blake3 != current.action_digest_blake3 {
                return Err(QuorumError::ActionDivergence {
                    expected: expected.action_digest_blake3,
                    actual: current.action_digest_blake3,
                    builder_id: receipt.builder_id.clone(),
                });
            }
            if expected.output_digest_blake3 != current.output_digest_blake3 {
                return Err(QuorumError::OutputDivergence {
                    expected: expected.output_digest_blake3,
                    actual: current.output_digest_blake3,
                    builder_id: receipt.builder_id.clone(),
                });
            }
            if expected.abi_digest_blake3 != current.abi_digest_blake3 {
                return Err(QuorumError::AbiDivergence {
                    expected: expected.abi_digest_blake3,
                    actual: current.abi_digest_blake3,
                    builder_id: receipt.builder_id.clone(),
                });
            }
        }
    }
    assert!(agreed.is_some(), "agreed digests must be recorded after checking receipt");
    Ok(())
}

const _: () = assert!(usize::BITS <= 64, "quorum length prefix assumes <= 64-bit usize");

pub(crate) fn update_length_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len_u64 = bytes.len() as u64;
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn is_valid_identifier(value: &str) -> bool {
    let Ok(len_u32) = u32::try_from(value.len()) else {
        return false;
    };
    !value.is_empty() && len_u32 <= MAX_QUORUM_ID_BYTES && !value.chars().any(char::is_control)
}

pub(crate) mod fixed_hex {
    use super::*;

    pub fn serialize<const N: usize, S>(bytes: &[u8; N], serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.serialize_str(&HEXLOWER.encode(bytes))
    }

    pub fn deserialize<'de, const N: usize, D>(deserializer: D) -> Result<[u8; N], D::Error>
    where D: Deserializer<'de> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = HEXLOWER.decode(encoded.as_bytes()).map_err(serde::de::Error::custom)?;
        decoded
            .try_into()
            .map_err(|_| serde::de::Error::custom(alloc::format!("expected {N}-byte lowercase hex value")))
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn test_key(seed: u8) -> PublicKeyBytes {
        let mut key = [seed; ED25519_PUBLIC_KEY_LEN];
        key[0] = seed.wrapping_add(1);
        key
    }

    fn mock_sign(public_key: &PublicKeyBytes, payload: &[u8]) -> SignatureBytes {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"mock-sig");
        hasher.update(public_key);
        hasher.update(payload);
        let mut sig = [0u8; ED25519_SIGNATURE_LEN];
        hasher.finalize_xof().fill(&mut sig);
        sig
    }

    fn mock_verify(public_key: &PublicKeyBytes, payload: &[u8], sig: &SignatureBytes) -> bool {
        mock_sign(public_key, payload) == *sig
    }

    fn make_receipt(
        builder_id: &str,
        host_id: &str,
        key: &PublicKeyBytes,
        action: DigestBytes,
        output: DigestBytes,
        abi: Option<DigestBytes>,
    ) -> BuilderBuildReceipt {
        let payload = canonical_receipt_signing_bytes_for_fields(&ReceiptSigningFields {
            builder_id,
            host_id,
            action_digest_blake3: &action,
            output_digest_blake3: &output,
            abi_digest_blake3: abi.as_ref(),
        });
        let signature_bytes = mock_sign(key, &payload);
        BuilderBuildReceipt {
            builder_id: builder_id.to_string(),
            host_id: host_id.to_string(),
            action_digest_blake3: action,
            output_digest_blake3: output,
            abi_digest_blake3: abi,
            signature_bytes,
        }
    }

    fn policy_2_of_3(require_distinct_hosts: bool) -> QuorumPolicy {
        let mut trusted = BTreeMap::new();
        trusted.insert("builder-aspen1".to_string(), test_key(1));
        trusted.insert("builder-aspen2".to_string(), test_key(2));
        trusted.insert("builder-aspen3".to_string(), test_key(3));
        QuorumPolicy::new(2, trusted, require_distinct_hosts)
    }

    #[test]
    fn quorum_2_of_3_promotes_distinct_builders_and_hosts() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let abi = Some([0x33; 32]);

        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, abi);
        let r2 = make_receipt("builder-aspen2", "aspen2", &test_key(2), action, output, abi);

        let decision = evaluate_quorum(&policy, &[r2, r1], mock_verify).unwrap();
        assert!(decision.promoted);
        assert_eq!(decision.agreeing_builders, vec!["builder-aspen1".to_string(), "builder-aspen2".to_string()]);
        assert_eq!(decision.action_digest_blake3, action);
        assert_eq!(decision.output_digest_blake3, output);
        assert_eq!(decision.abi_digest_blake3, abi);
    }

    #[test]
    fn policy_rejects_zero_threshold_and_threshold_exceeding_trusted_set() {
        let mut trusted = BTreeMap::new();
        trusted.insert("b1".to_string(), test_key(1));

        let zero_policy = QuorumPolicy::new(0, trusted.clone(), true);
        assert!(matches!(evaluate_quorum(&zero_policy, &[], mock_verify), Err(QuorumError::InvalidPolicy { .. })));

        let impossible_policy = QuorumPolicy::new(2, trusted, true);
        assert!(matches!(
            evaluate_quorum(&impossible_policy, &[], mock_verify),
            Err(QuorumError::InvalidPolicy { .. })
        ));

        let empty_policy = QuorumPolicy::new(1, BTreeMap::new(), true);
        assert!(matches!(evaluate_quorum(&empty_policy, &[], mock_verify), Err(QuorumError::InvalidPolicy { .. })));
    }

    #[test]
    fn duplicate_builder_receipt_rejected() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, None);
        let r1_dup = r1.clone();

        let err = evaluate_quorum(&policy, &[r1, r1_dup], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::DuplicateBuilder {
            builder_id: "builder-aspen1".to_string(),
        });
    }

    #[test]
    fn duplicate_host_rejected_when_require_distinct_hosts_enabled() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, None);
        let r2_same_host = make_receipt("builder-aspen2", "aspen1", &test_key(2), action, output, None);

        let err = evaluate_quorum(&policy, &[r1, r2_same_host], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::DuplicateHost {
            host_id: "aspen1".to_string(),
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn same_host_allowed_only_when_policy_disables_distinct_hosts() {
        let policy = policy_2_of_3(false);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, None);
        let r2 = make_receipt("builder-aspen2", "aspen1", &test_key(2), action, output, None);

        let decision = evaluate_quorum(&policy, &[r1, r2], mock_verify).unwrap();
        assert!(decision.promoted);
        assert_eq!(decision.agreeing_builders.len(), 2);
    }

    #[test]
    fn forged_signature_and_tampered_host_rejected() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, None);
        let mut r2 = make_receipt("builder-aspen2", "aspen1", &test_key(2), action, output, None);
        // Attacker tries rewriting host_id after signing to evade distinct-host check.
        r2.host_id = "aspen2".to_string();

        let err = evaluate_quorum(&policy, &[r1, r2], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::InvalidSignature {
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn untrusted_builder_rejected() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, None);
        let rogue = make_receipt("builder-rogue", "rogue-host", &test_key(99), action, output, None);

        let err = evaluate_quorum(&policy, &[r1, rogue], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::UntrustedBuilder {
            builder_id: "builder-rogue".to_string(),
        });
    }

    #[test]
    fn conflicting_output_digests_return_output_divergence() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output_a = [0x22; 32];
        let output_b = [0x99; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output_a, None);
        let r2 = make_receipt("builder-aspen2", "aspen2", &test_key(2), action, output_b, None);

        let err = evaluate_quorum(&policy, &[r1, r2], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::OutputDivergence {
            expected: output_a,
            actual: output_b,
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn conflicting_abi_digests_return_abi_divergence() {
        let policy = policy_2_of_3(true);
        let action = [0x11; 32];
        let output = [0x22; 32];
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), action, output, Some([0x33; 32]));
        let r2 = make_receipt("builder-aspen2", "aspen2", &test_key(2), action, output, Some([0x44; 32]));

        let err = evaluate_quorum(&policy, &[r1, r2], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::AbiDivergence {
            expected: Some([0x33; 32]),
            actual: Some([0x44; 32]),
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn single_receipt_fails_quorum_of_two() {
        let policy = policy_2_of_3(true);
        let r1 = make_receipt("builder-aspen1", "aspen1", &test_key(1), [0x11; 32], [0x22; 32], None);

        let err = evaluate_quorum(&policy, &[r1], mock_verify).unwrap_err();
        assert_eq!(err, QuorumError::InsufficientQuorum { required: 2, actual: 1 });
    }

    #[test]
    fn canonical_signing_bytes_distinguish_field_boundaries() {
        let a = canonical_receipt_signing_bytes_for_fields(&ReceiptSigningFields {
            builder_id: "ab",
            host_id: "c",
            action_digest_blake3: &[1; 32],
            output_digest_blake3: &[2; 32],
            abi_digest_blake3: None,
        });
        let b = canonical_receipt_signing_bytes_for_fields(&ReceiptSigningFields {
            builder_id: "a",
            host_id: "bc",
            action_digest_blake3: &[1; 32],
            output_digest_blake3: &[2; 32],
            abi_digest_blake3: None,
        });
        assert_ne!(a, b);
    }

    #[test]
    fn receipt_json_roundtrip_preserves_signature() {
        let r = make_receipt("builder-aspen1", "aspen1", &test_key(1), [0x11; 32], [0x22; 32], Some([0x33; 32]));
        let json = serde_json::to_string(&r).unwrap();
        let parsed: BuilderBuildReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, r);
    }
}
