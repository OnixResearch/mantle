//! Concrete Ed25519 signing and strict verification wiring for multi-builder
//! quorum receipts.

pub use crunch_attestation_core::BLAKE3_DIGEST_LEN;
pub use crunch_attestation_core::BuilderBuildReceipt;
pub use crunch_attestation_core::BuilderId;
pub use crunch_attestation_core::DigestBytes;
pub use crunch_attestation_core::ED25519_PUBLIC_KEY_LEN;
pub use crunch_attestation_core::ED25519_SIGNATURE_LEN;
pub use crunch_attestation_core::HostId;
pub use crunch_attestation_core::MAX_QUORUM_BUILDERS;
pub use crunch_attestation_core::MAX_QUORUM_ID_BYTES;
pub use crunch_attestation_core::MAX_QUORUM_RECEIPTS;
pub use crunch_attestation_core::PublicKeyBytes;
pub use crunch_attestation_core::QUORUM_RECEIPT_SIGNING_DOMAIN;
pub use crunch_attestation_core::QuorumError;
pub use crunch_attestation_core::QuorumPolicy;
pub use crunch_attestation_core::QuorumPromotionDecision;
pub use crunch_attestation_core::ReceiptSigningFields;
pub use crunch_attestation_core::SignatureBytes;
pub use crunch_attestation_core::canonical_receipt_signing_bytes;
pub use crunch_attestation_core::canonical_receipt_signing_bytes_for_fields;
pub use crunch_attestation_core::evaluate_quorum;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;

/// Unsigned builder receipt fields ready to be signed with an Ed25519 key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsignedBuilderReceipt {
    pub builder_id: BuilderId,
    pub host_id: HostId,
    pub action_digest_blake3: DigestBytes,
    pub output_digest_blake3: DigestBytes,
    pub abi_digest_blake3: Option<DigestBytes>,
}

/// Extract raw 32-byte Ed25519 verifying key bytes from a [`SigningKey`].
#[must_use]
pub fn ed25519_public_key_bytes(signing_key: &SigningKey) -> PublicKeyBytes {
    signing_key.verifying_key().to_bytes()
}

/// Sign an [`UnsignedBuilderReceipt`] using a builder's Ed25519 [`SigningKey`]
/// over the canonical BLAKE3 receipt signing payload.
#[must_use]
pub fn sign_builder_receipt(signing_key: &SigningKey, unsigned: UnsignedBuilderReceipt) -> BuilderBuildReceipt {
    let payload = canonical_receipt_signing_bytes_for_fields(&ReceiptSigningFields {
        builder_id: &unsigned.builder_id,
        host_id: &unsigned.host_id,
        action_digest_blake3: &unsigned.action_digest_blake3,
        output_digest_blake3: &unsigned.output_digest_blake3,
        abi_digest_blake3: unsigned.abi_digest_blake3.as_ref(),
    });
    let signature = signing_key.sign(&payload);
    BuilderBuildReceipt {
        builder_id: unsigned.builder_id,
        host_id: unsigned.host_id,
        action_digest_blake3: unsigned.action_digest_blake3,
        output_digest_blake3: unsigned.output_digest_blake3,
        abi_digest_blake3: unsigned.abi_digest_blake3,
        signature_bytes: signature.to_bytes(),
    }
}

/// Strictly verify an Ed25519 signature over `payload` using raw key and
/// signature byte arrays.
///
/// Uses `VerifyingKey::verify_strict` to reject malleable signatures and
/// small-order keys fail-closed.
#[must_use]
pub fn verify_ed25519_signature(public_key: &PublicKeyBytes, payload: &[u8], signature_bytes: &SignatureBytes) -> bool {
    let Ok(verifying_key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let signature = Signature::from_bytes(signature_bytes);
    verifying_key.verify_strict(payload, &signature).is_ok()
}

/// Evaluate a multi-builder quorum policy against Ed25519-signed
/// [`BuilderBuildReceipt`]s.
pub fn evaluate_quorum_ed25519(
    policy: &QuorumPolicy,
    receipts: &[BuilderBuildReceipt],
) -> Result<QuorumPromotionDecision, QuorumError> {
    evaluate_quorum(policy, receipts, verify_ed25519_signature)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn signing_key_from_seed(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn policy_2_of_3_aspen(require_distinct_hosts: bool) -> (QuorumPolicy, SigningKey, SigningKey, SigningKey) {
        let k1 = signing_key_from_seed(0x11);
        let k2 = signing_key_from_seed(0x22);
        let k3 = signing_key_from_seed(0x33);

        let mut trusted = BTreeMap::new();
        trusted.insert("builder-aspen1".to_string(), ed25519_public_key_bytes(&k1));
        trusted.insert("builder-aspen2".to_string(), ed25519_public_key_bytes(&k2));
        trusted.insert("builder-aspen3".to_string(), ed25519_public_key_bytes(&k3));

        (QuorumPolicy::new(2, trusted, require_distinct_hosts), k1, k2, k3)
    }

    fn sign_fixture(
        key: &SigningKey,
        builder_id: &str,
        host_id: &str,
        action: DigestBytes,
        output: DigestBytes,
        abi: Option<DigestBytes>,
    ) -> BuilderBuildReceipt {
        sign_builder_receipt(key, UnsignedBuilderReceipt {
            builder_id: builder_id.to_string(),
            host_id: host_id.to_string(),
            action_digest_blake3: action,
            output_digest_blake3: output,
            abi_digest_blake3: abi,
        })
    }

    #[test]
    fn real_ed25519_2_of_3_quorum_passes_across_aspen1_and_aspen2() {
        let (policy, k1, k2, _k3) = policy_2_of_3_aspen(true);
        let action = *blake3::hash(b"mantle-action:cargo-build:unit-a").as_bytes();
        let output = *blake3::hash(b"mantle-output:libunit_a.rlib").as_bytes();
        let abi = Some(*blake3::hash(b"mantle-abi:libunit_a.rmeta").as_bytes());

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, abi);
        let r2 = sign_fixture(&k2, "builder-aspen2", "aspen2", action, output, abi);

        let decision = evaluate_quorum_ed25519(&policy, &[r1, r2]).unwrap();
        assert!(decision.promoted);
        assert_eq!(decision.agreeing_builders, vec!["builder-aspen1".to_string(), "builder-aspen2".to_string()]);
        assert_eq!(decision.action_digest_blake3, action);
        assert_eq!(decision.output_digest_blake3, output);
        assert_eq!(decision.abi_digest_blake3, abi);
    }

    #[test]
    fn real_ed25519_duplicate_receipt_from_same_builder_fails_closed() {
        let (policy, k1, _k2, _k3) = policy_2_of_3_aspen(true);
        let action = [0xAA; 32];
        let output = [0xBB; 32];

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, None);
        let r1_replay = r1.clone();

        let err = evaluate_quorum_ed25519(&policy, &[r1, r1_replay]).unwrap_err();
        assert_eq!(err, QuorumError::DuplicateBuilder {
            builder_id: "builder-aspen1".to_string(),
        });
    }

    #[test]
    fn real_ed25519_two_builders_on_same_host_fail_closed() {
        let (policy, k1, k2, _k3) = policy_2_of_3_aspen(true);
        let action = [0xAA; 32];
        let output = [0xBB; 32];

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, None);
        let r2_same_host = sign_fixture(&k2, "builder-aspen2", "aspen1", action, output, None);

        let err = evaluate_quorum_ed25519(&policy, &[r1, r2_same_host]).unwrap_err();
        assert_eq!(err, QuorumError::DuplicateHost {
            host_id: "aspen1".to_string(),
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn real_ed25519_forged_signature_rejected() {
        let (policy, k1, k2, _k3) = policy_2_of_3_aspen(true);
        let action = [0x10; 32];
        let output = [0x20; 32];

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, None);
        let mut r2 = sign_fixture(&k2, "builder-aspen2", "aspen2", action, output, None);
        r2.signature_bytes[0] ^= 0x01;

        let err = evaluate_quorum_ed25519(&policy, &[r1, r2]).unwrap_err();
        assert_eq!(err, QuorumError::InvalidSignature {
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn real_ed25519_wrong_signing_key_for_trusted_builder_id_rejected() {
        let (policy, k1, _k2, k3) = policy_2_of_3_aspen(true);
        let action = [0x10; 32];
        let output = [0x20; 32];

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, None);
        // Signed with k3's secret key, but claims to be builder-aspen2.
        let spoofed = sign_fixture(&k3, "builder-aspen2", "aspen2", action, output, None);

        let err = evaluate_quorum_ed25519(&policy, &[r1, spoofed]).unwrap_err();
        assert_eq!(err, QuorumError::InvalidSignature {
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn real_ed25519_untrusted_builder_rejected() {
        let (policy, k1, _k2, _k3) = policy_2_of_3_aspen(true);
        let rogue_key = signing_key_from_seed(0x99);
        let action = [0x10; 32];
        let output = [0x20; 32];

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, None);
        let rogue = sign_fixture(&rogue_key, "builder-rogue", "rogue1", action, output, None);

        let err = evaluate_quorum_ed25519(&policy, &[r1, rogue]).unwrap_err();
        assert_eq!(err, QuorumError::UntrustedBuilder {
            builder_id: "builder-rogue".to_string(),
        });
    }

    #[test]
    fn real_ed25519_conflicting_output_between_aspen1_and_aspen2_returns_output_divergence() {
        let (policy, k1, k2, _k3) = policy_2_of_3_aspen(true);
        let action = *blake3::hash(b"mantle-action:nondet").as_bytes();
        let output_aspen1 = *blake3::hash(b"output-build-aspen1").as_bytes();
        let output_aspen2 = *blake3::hash(b"output-build-aspen2").as_bytes();

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output_aspen1, None);
        let r2 = sign_fixture(&k2, "builder-aspen2", "aspen2", action, output_aspen2, None);

        let err = evaluate_quorum_ed25519(&policy, &[r1, r2]).unwrap_err();
        assert_eq!(err, QuorumError::OutputDivergence {
            expected: output_aspen1,
            actual: output_aspen2,
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn real_ed25519_tampered_abi_digest_fails_signature_verification() {
        let (policy, k1, k2, _k3) = policy_2_of_3_aspen(true);
        let action = [0x41; 32];
        let output = [0x42; 32];
        let abi = Some([0x43; 32]);

        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", action, output, abi);
        let mut r2 = sign_fixture(&k2, "builder-aspen2", "aspen2", action, output, None);
        // Tamper abi_digest_blake3 post-signing.
        r2.abi_digest_blake3 = abi;

        let err = evaluate_quorum_ed25519(&policy, &[r1, r2]).unwrap_err();
        assert_eq!(err, QuorumError::InvalidSignature {
            builder_id: "builder-aspen2".to_string(),
        });
    }

    #[test]
    fn real_ed25519_single_valid_receipt_fails_quorum_of_two() {
        let (policy, k1, _k2, _k3) = policy_2_of_3_aspen(true);
        let r1 = sign_fixture(&k1, "builder-aspen1", "aspen1", [1; 32], [2; 32], None);

        let err = evaluate_quorum_ed25519(&policy, &[r1]).unwrap_err();
        assert_eq!(err, QuorumError::InsufficientQuorum { required: 2, actual: 1 });
    }
}
