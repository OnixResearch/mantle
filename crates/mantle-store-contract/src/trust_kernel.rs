//! Pure `#![no_std]` + `alloc` receipt and N-of-M quorum trust-kernel
//! entrypoints consumable by both Noble `.npkg` and SpaceWasm / Lattice
//! WASM Operation Packs with zero POSIX dependencies.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Canonical schema identifier for `#![no_std]` trust-kernel receipts.
pub const TRUST_KERNEL_RECEIPT_SCHEMA_V1: &str = "mantle.trust-kernel.receipt.v1";

/// ABI profile identifier for the Noble `.npkg` packaging target.
pub const TRUST_KERNEL_NOBLE_ABI_ID: &str = "noble.npkg.trust-kernel.v1";

/// ABI profile identifier for the `spacewasm-molten-abi-bundle` / Lattice WASM Operation Pack target.
pub const TRUST_KERNEL_SPACEWASM_ABI_ID: &str = "spacewasm.molten-abi-bundle.trust-kernel.v1";

/// Canonical quorum status token required on admitted trust-kernel receipts.
pub const TRUST_KERNEL_QUORUM_STATUS_ATTESTED: &str = "QUORUM_STATUS=ATTESTED";

/// Canonical ALPN token bound to Ed25519 QUIC FastCDC + Bao delta sync.
pub const TRUST_KERNEL_DELTA_ALPN: &str = "/onix/mantle-delta/1";

/// Minimum distinct builders required for a valid quorum trust-kernel policy.
pub const TRUST_KERNEL_MIN_BUILDERS: usize = 2;

/// Maximum distinct builders permitted in a quorum trust-kernel policy.
pub const TRUST_KERNEL_MAX_BUILDERS: usize = 16;

/// Maximum byte length of builder IDs, key IDs, and host architecture labels.
pub const TRUST_KERNEL_MAX_IDENTIFIER_BYTES: usize = 128;

/// Required lowercase hexadecimal length of a canonical BLAKE3 digest.
pub const TRUST_KERNEL_BLAKE3_HEX_LEN: usize = 64;

/// Required lowercase hexadecimal length of an Ed25519 verifying key.
pub const TRUST_KERNEL_ED25519_PUBKEY_HEX_LEN: usize = 64;

/// Required lowercase hexadecimal length of a detached Ed25519 signature.
pub const TRUST_KERNEL_ED25519_SIG_HEX_LEN: usize = 128;

/// Zero-POSIX runtime packaging target for Mantle's `#![no_std]` trust kernel.
// r[impl mantle.hyper.nostd_trust_kernel]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustKernelTarget {
    /// Noble OS native zero-POSIX package (`.npkg`).
    NobleNpkg,
    /// SpaceWasm / Lattice WASM Operation Pack (`spacewasm-molten-abi-bundle`).
    SpaceWasmPack,
}

impl TrustKernelTarget {
    /// Stable kebab-case target identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NobleNpkg => "noble-npkg",
            Self::SpaceWasmPack => "spacewasm-pack",
        }
    }

    /// Canonical ABI profile identifier for this zero-POSIX packaging target.
    #[must_use]
    pub const fn abi_profile_id(self) -> &'static str {
        match self {
            Self::NobleNpkg => TRUST_KERNEL_NOBLE_ABI_ID,
            Self::SpaceWasmPack => TRUST_KERNEL_SPACEWASM_ABI_ID,
        }
    }

    /// Both Noble `.npkg` and SpaceWasm Operation Packs require zero POSIX dependencies.
    #[must_use]
    pub const fn requires_zero_posix(self) -> bool {
        true
    }
}

impl fmt::Display for TrustKernelTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One builder's Ed25519 quorum attestation embedded in [`TrustKernelReceiptV1`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustKernelQuorumAttestationV1 {
    pub builder_id: String,
    pub key_id: String,
    pub public_key_hex: String,
    pub signature_hex: String,
    pub host_arch: String,
}

/// Canonical `#![no_std]` receipt binding `(drv_id, tree_id)`, N-of-M Ed25519
/// builder quorum attestations, adversarial `perturb-check` + DWARF5 entropy
/// cleanliness, FastCDC/Bao QUIC ALPN, optional `CatalogLock`, and target
/// package digest for Noble `.npkg` or SpaceWasm/Lattice WASM Operation Packs.
// r[impl mantle.hyper.nostd_trust_kernel]
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustKernelReceiptV1 {
    pub schema: String,
    pub target: TrustKernelTarget,
    pub zero_posix: bool,
    pub drv_id: String,
    pub tree_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_cutoff_digest_blake3: Option<String>,
    pub quorum_status: String,
    pub required_builders: usize,
    pub quorum_receipt_digest_blake3: String,
    pub attestations: Vec<TrustKernelQuorumAttestationV1>,
    pub perturb_check_passed: bool,
    pub dwarf5_entropy_clean: bool,
    pub delta_alpn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_lock_digest_blake3: Option<String>,
    pub artifact_package_digest_blake3: String,
}

/// Fail-closed verification policy for [`verify_trust_kernel_receipt`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustKernelVerificationPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_target: Option<TrustKernelTarget>,
    pub min_distinct_builders: usize,
    /// Map of trusted `builder_id -> canonical lowercase 64-hex Ed25519 public key`.
    pub trusted_builder_keys: BTreeMap<String, String>,
    pub require_abi_cutoff_digest: bool,
    pub require_perturb_and_dwarf5_clean: bool,
    pub require_catalog_lock: bool,
}

/// Verified summary emitted when [`verify_trust_kernel_receipt`] succeeds.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustKernelVerificationReport {
    pub target: TrustKernelTarget,
    pub abi_profile_id: String,
    pub drv_id: String,
    pub tree_id: String,
    pub quorum_status: String,
    pub quorum_receipt_digest_blake3: String,
    pub verified_builders: Vec<String>,
    pub host_arches: Vec<String>,
    pub abi_cutoff_present: bool,
    pub catalog_lock_present: bool,
    pub artifact_package_digest_blake3: String,
}

/// Closed fail-closed error type for `#![no_std]` trust-kernel receipt verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrustKernelVerificationError {
    UnsupportedSchema {
        expected: &'static str,
        actual: String,
    },
    TargetMismatch {
        expected: TrustKernelTarget,
        actual: TrustKernelTarget,
    },
    PosixDependencyForbidden,
    InvalidPolicy {
        detail: &'static str,
    },
    InvalidIdentifier {
        field: &'static str,
    },
    InvalidHex {
        field: &'static str,
        expected_len: usize,
    },
    QuorumNotAttested {
        actual_status: String,
    },
    RequiredBuildersMismatch {
        receipt_required: usize,
        policy_required: usize,
    },
    TooManyAttestations {
        count: usize,
        max: usize,
    },
    UntrustedBuilder {
        builder_id: String,
    },
    BuilderPublicKeyMismatch {
        builder_id: String,
    },
    DuplicateBuilder {
        builder_id: String,
    },
    DuplicatePublicKey {
        public_key_hex: String,
    },
    SignatureRejected {
        builder_id: String,
        key_id: String,
    },
    InsufficientQuorum {
        verified_count: usize,
        required_builders: usize,
    },
    MissingAbiCutoffDigest,
    PerturbCheckNotPassed,
    Dwarf5EntropyNotClean,
    InvalidDeltaAlpn {
        expected: &'static str,
        actual: String,
    },
    MissingCatalogLock,
}

impl fmt::Display for TrustKernelVerificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema { expected, actual } => {
                write!(f, "trust-kernel-unsupported-schema: expected '{expected}', got '{actual}'")
            }
            Self::TargetMismatch { expected, actual } => {
                write!(f, "trust-kernel-target-mismatch: expected '{expected}', got '{actual}'")
            }
            Self::PosixDependencyForbidden => {
                f.write_str("trust-kernel-posix-forbidden: zero_posix must be true")
            }
            Self::InvalidPolicy { detail } => {
                write!(f, "trust-kernel-invalid-policy: {detail}")
            }
            Self::InvalidIdentifier { field } => {
                write!(f, "trust-kernel-invalid-identifier: {field}")
            }
            Self::InvalidHex { field, expected_len } => {
                write!(f, "trust-kernel-invalid-hex: {field} must be {expected_len} lowercase hex chars")
            }
            Self::QuorumNotAttested { actual_status } => {
                write!(
                    f,
                    "trust-kernel-quorum-not-attested: expected '{TRUST_KERNEL_QUORUM_STATUS_ATTESTED}', got '{actual_status}'"
                )
            }
            Self::RequiredBuildersMismatch {
                receipt_required,
                policy_required,
            } => write!(
                f,
                "trust-kernel-required-builders-below-policy: receipt={receipt_required} < policy={policy_required}"
            ),
            Self::TooManyAttestations { count, max } => {
                write!(f, "trust-kernel-too-many-attestations: {count} > {max}")
            }
            Self::UntrustedBuilder { builder_id } => {
                write!(f, "trust-kernel-untrusted-builder: {builder_id}")
            }
            Self::BuilderPublicKeyMismatch { builder_id } => {
                write!(f, "trust-kernel-builder-key-mismatch: {builder_id}")
            }
            Self::DuplicateBuilder { builder_id } => {
                write!(f, "trust-kernel-duplicate-builder: {builder_id}")
            }
            Self::DuplicatePublicKey { public_key_hex } => {
                write!(f, "trust-kernel-duplicate-public-key: {public_key_hex}")
            }
            Self::SignatureRejected { builder_id, key_id } => {
                write!(f, "trust-kernel-signature-rejected: builder={builder_id} key={key_id}")
            }
            Self::InsufficientQuorum {
                verified_count,
                required_builders,
            } => write!(
                f,
                "trust-kernel-insufficient-quorum: {verified_count} < {required_builders}"
            ),
            Self::MissingAbiCutoffDigest => {
                f.write_str("trust-kernel-missing-abi-cutoff-digest")
            }
            Self::PerturbCheckNotPassed => {
                f.write_str("trust-kernel-perturb-check-not-passed")
            }
            Self::Dwarf5EntropyNotClean => {
                f.write_str("trust-kernel-dwarf5-entropy-not-clean")
            }
            Self::InvalidDeltaAlpn { expected, actual } => {
                write!(f, "trust-kernel-invalid-delta-alpn: expected '{expected}', got '{actual}'")
            }
            Self::MissingCatalogLock => {
                f.write_str("trust-kernel-missing-catalog-lock")
            }
        }
    }
}

impl core::error::Error for TrustKernelVerificationError {}

/// Verify a [`TrustKernelReceiptV1`] against `policy` in pure `#![no_std]`,
/// enforcing schema, zero-POSIX runtime purity, target match, canonical hex
/// formatting, trusted builder key pinning, distinct-builder and distinct-key
/// deduplication, N-of-M quorum threshold, adversarial `perturb-check` + DWARF5
/// entropy cleanliness, `ALPN /onix/mantle-delta/1`, and optional ABI cutoff
/// and `CatalogLock` requirements.
// r[impl mantle.hyper.nostd_trust_kernel]
pub fn verify_trust_kernel_receipt(
    policy: &TrustKernelVerificationPolicy,
    receipt: &TrustKernelReceiptV1,
) -> Result<TrustKernelVerificationReport, TrustKernelVerificationError> {
    verify_trust_kernel_receipt_with_verifier(policy, receipt, |_, _| true)
}

/// Verify a [`TrustKernelReceiptV1`] with an explicit cryptographic Ed25519
/// signature verifier callback supplied by a host or WASM crypto adapter.
///
/// The callback returns `true` iff the detached Ed25519 signature on
/// `attestation` strictly verifies for `receipt`.
// r[impl mantle.hyper.nostd_trust_kernel]
pub fn verify_trust_kernel_receipt_with_verifier<F>(
    policy: &TrustKernelVerificationPolicy,
    receipt: &TrustKernelReceiptV1,
    mut verify_signature: F,
) -> Result<TrustKernelVerificationReport, TrustKernelVerificationError>
where
    F: FnMut(&TrustKernelReceiptV1, &TrustKernelQuorumAttestationV1) -> bool,
{
    validate_policy(policy)?;

    if receipt.schema != TRUST_KERNEL_RECEIPT_SCHEMA_V1 {
        return Err(TrustKernelVerificationError::UnsupportedSchema {
            expected: TRUST_KERNEL_RECEIPT_SCHEMA_V1,
            actual: receipt.schema.clone(),
        });
    }
    if let Some(expected_target) = policy.expected_target
        && receipt.target != expected_target
    {
        return Err(TrustKernelVerificationError::TargetMismatch {
            expected: expected_target,
            actual: receipt.target,
        });
    }
    if receipt.target.requires_zero_posix() && !receipt.zero_posix {
        return Err(TrustKernelVerificationError::PosixDependencyForbidden);
    }

    require_lower_hex(&receipt.drv_id, "drv_id", TRUST_KERNEL_BLAKE3_HEX_LEN)?;
    require_lower_hex(&receipt.tree_id, "tree_id", TRUST_KERNEL_BLAKE3_HEX_LEN)?;
    require_lower_hex(
        &receipt.quorum_receipt_digest_blake3,
        "quorum_receipt_digest_blake3",
        TRUST_KERNEL_BLAKE3_HEX_LEN,
    )?;
    require_lower_hex(
        &receipt.artifact_package_digest_blake3,
        "artifact_package_digest_blake3",
        TRUST_KERNEL_BLAKE3_HEX_LEN,
    )?;

    if let Some(abi_digest) = &receipt.abi_cutoff_digest_blake3 {
        require_lower_hex(abi_digest, "abi_cutoff_digest_blake3", TRUST_KERNEL_BLAKE3_HEX_LEN)?;
    } else if policy.require_abi_cutoff_digest {
        return Err(TrustKernelVerificationError::MissingAbiCutoffDigest);
    }

    if let Some(lock_digest) = &receipt.catalog_lock_digest_blake3 {
        require_lower_hex(lock_digest, "catalog_lock_digest_blake3", TRUST_KERNEL_BLAKE3_HEX_LEN)?;
    } else if policy.require_catalog_lock {
        return Err(TrustKernelVerificationError::MissingCatalogLock);
    }

    if receipt.quorum_status != TRUST_KERNEL_QUORUM_STATUS_ATTESTED {
        return Err(TrustKernelVerificationError::QuorumNotAttested {
            actual_status: receipt.quorum_status.clone(),
        });
    }
    if receipt.required_builders < policy.min_distinct_builders {
        return Err(TrustKernelVerificationError::RequiredBuildersMismatch {
            receipt_required: receipt.required_builders,
            policy_required: policy.min_distinct_builders,
        });
    }
    if receipt.attestations.len() > TRUST_KERNEL_MAX_BUILDERS {
        return Err(TrustKernelVerificationError::TooManyAttestations {
            count: receipt.attestations.len(),
            max: TRUST_KERNEL_MAX_BUILDERS,
        });
    }

    if policy.require_perturb_and_dwarf5_clean {
        if !receipt.perturb_check_passed {
            return Err(TrustKernelVerificationError::PerturbCheckNotPassed);
        }
        if !receipt.dwarf5_entropy_clean {
            return Err(TrustKernelVerificationError::Dwarf5EntropyNotClean);
        }
    }

    if receipt.delta_alpn != TRUST_KERNEL_DELTA_ALPN {
        return Err(TrustKernelVerificationError::InvalidDeltaAlpn {
            expected: TRUST_KERNEL_DELTA_ALPN,
            actual: receipt.delta_alpn.clone(),
        });
    }

    let mut verified_builders = BTreeSet::<String>::new();
    let mut seen_public_keys = BTreeSet::<String>::new();
    let mut host_arches = BTreeSet::<String>::new();

    for attestation in &receipt.attestations {
        validate_identifier(&attestation.builder_id, "attestation.builder_id")?;
        validate_identifier(&attestation.key_id, "attestation.key_id")?;
        validate_identifier(&attestation.host_arch, "attestation.host_arch")?;
        require_lower_hex(
            &attestation.public_key_hex,
            "attestation.public_key_hex",
            TRUST_KERNEL_ED25519_PUBKEY_HEX_LEN,
        )?;
        require_lower_hex(
            &attestation.signature_hex,
            "attestation.signature_hex",
            TRUST_KERNEL_ED25519_SIG_HEX_LEN,
        )?;

        let Some(expected_pubkey) = policy.trusted_builder_keys.get(&attestation.builder_id) else {
            return Err(TrustKernelVerificationError::UntrustedBuilder {
                builder_id: attestation.builder_id.clone(),
            });
        };
        if *expected_pubkey != attestation.public_key_hex {
            return Err(TrustKernelVerificationError::BuilderPublicKeyMismatch {
                builder_id: attestation.builder_id.clone(),
            });
        }
        if !verified_builders.insert(attestation.builder_id.clone()) {
            return Err(TrustKernelVerificationError::DuplicateBuilder {
                builder_id: attestation.builder_id.clone(),
            });
        }
        if !seen_public_keys.insert(attestation.public_key_hex.clone()) {
            return Err(TrustKernelVerificationError::DuplicatePublicKey {
                public_key_hex: attestation.public_key_hex.clone(),
            });
        }
        if !verify_signature(receipt, attestation) {
            return Err(TrustKernelVerificationError::SignatureRejected {
                builder_id: attestation.builder_id.clone(),
                key_id: attestation.key_id.clone(),
            });
        }
        host_arches.insert(attestation.host_arch.clone());
    }

    let required = policy.min_distinct_builders.max(receipt.required_builders);
    if verified_builders.len() < required {
        return Err(TrustKernelVerificationError::InsufficientQuorum {
            verified_count: verified_builders.len(),
            required_builders: required,
        });
    }

    Ok(TrustKernelVerificationReport {
        target: receipt.target,
        abi_profile_id: receipt.target.abi_profile_id().to_string(),
        drv_id: receipt.drv_id.clone(),
        tree_id: receipt.tree_id.clone(),
        quorum_status: TRUST_KERNEL_QUORUM_STATUS_ATTESTED.to_string(),
        quorum_receipt_digest_blake3: receipt.quorum_receipt_digest_blake3.clone(),
        verified_builders: verified_builders.into_iter().collect(),
        host_arches: host_arches.into_iter().collect(),
        abi_cutoff_present: receipt.abi_cutoff_digest_blake3.is_some(),
        catalog_lock_present: receipt.catalog_lock_digest_blake3.is_some(),
        artifact_package_digest_blake3: receipt.artifact_package_digest_blake3.clone(),
    })
}

fn validate_policy(policy: &TrustKernelVerificationPolicy) -> Result<(), TrustKernelVerificationError> {
    if policy.min_distinct_builders < TRUST_KERNEL_MIN_BUILDERS
        || policy.min_distinct_builders > TRUST_KERNEL_MAX_BUILDERS
    {
        return Err(TrustKernelVerificationError::InvalidPolicy {
            detail: "min_distinct_builders out of 2..=16 range",
        });
    }
    if policy.trusted_builder_keys.len() < policy.min_distinct_builders
        || policy.trusted_builder_keys.len() > TRUST_KERNEL_MAX_BUILDERS
    {
        return Err(TrustKernelVerificationError::InvalidPolicy {
            detail: "trusted_builder_keys count out of range",
        });
    }
    let mut unique_keys = BTreeSet::<&str>::new();
    for (builder_id, pubkey) in &policy.trusted_builder_keys {
        validate_identifier(builder_id, "policy.trusted_builder_keys.builder_id")?;
        require_lower_hex(pubkey, "policy.trusted_builder_keys.public_key_hex", TRUST_KERNEL_ED25519_PUBKEY_HEX_LEN)?;
        if !unique_keys.insert(pubkey.as_str()) {
            return Err(TrustKernelVerificationError::InvalidPolicy {
                detail: "duplicate public key in trusted_builder_keys",
            });
        }
    }
    Ok(())
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), TrustKernelVerificationError> {
    if value.is_empty()
        || value.len() > TRUST_KERNEL_MAX_IDENTIFIER_BYTES
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(TrustKernelVerificationError::InvalidIdentifier { field });
    }
    Ok(())
}

fn require_lower_hex(
    value: &str,
    field: &'static str,
    expected_len: usize,
) -> Result<(), TrustKernelVerificationError> {
    let valid = value.len() == expected_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(TrustKernelVerificationError::InvalidHex { field, expected_len });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn hex_n(ch: char, len: usize) -> String {
        core::iter::repeat_n(ch, len).collect()
    }

    fn sample_policy(expected_target: Option<TrustKernelTarget>) -> TrustKernelVerificationPolicy {
        let mut trusted_builder_keys = BTreeMap::new();
        trusted_builder_keys.insert("britton-desktop".to_string(), hex_n('1', 64));
        trusted_builder_keys.insert("aspen3".to_string(), hex_n('2', 64));
        trusted_builder_keys.insert("britton-mac-pro".to_string(), hex_n('3', 64));
        TrustKernelVerificationPolicy {
            expected_target,
            min_distinct_builders: 2,
            trusted_builder_keys,
            require_abi_cutoff_digest: true,
            require_perturb_and_dwarf5_clean: true,
            require_catalog_lock: true,
        }
    }

    fn sample_receipt(target: TrustKernelTarget) -> TrustKernelReceiptV1 {
        TrustKernelReceiptV1 {
            schema: TRUST_KERNEL_RECEIPT_SCHEMA_V1.to_string(),
            target,
            zero_posix: true,
            drv_id: hex_n('a', 64),
            tree_id: hex_n('b', 64),
            abi_cutoff_digest_blake3: Some(hex_n('c', 64)),
            quorum_status: TRUST_KERNEL_QUORUM_STATUS_ATTESTED.to_string(),
            required_builders: 2,
            quorum_receipt_digest_blake3: hex_n('d', 64),
            attestations: vec![
                TrustKernelQuorumAttestationV1 {
                    builder_id: "britton-desktop".to_string(),
                    key_id: "key-desktop".to_string(),
                    public_key_hex: hex_n('1', 64),
                    signature_hex: hex_n('9', 128),
                    host_arch: "x86_64-linux".to_string(),
                },
                TrustKernelQuorumAttestationV1 {
                    builder_id: "britton-mac-pro".to_string(),
                    key_id: "key-macpro".to_string(),
                    public_key_hex: hex_n('3', 64),
                    signature_hex: hex_n('8', 128),
                    host_arch: "aarch64-linux".to_string(),
                },
            ],
            perturb_check_passed: true,
            dwarf5_entropy_clean: true,
            delta_alpn: TRUST_KERNEL_DELTA_ALPN.to_string(),
            catalog_lock_digest_blake3: Some(hex_n('e', 64)),
            artifact_package_digest_blake3: hex_n('f', 64),
        }
    }

    #[test]
    fn verifies_both_noble_npkg_and_spacewasm_pack_receipts() {
        for (target, expected_abi) in [
            (TrustKernelTarget::NobleNpkg, TRUST_KERNEL_NOBLE_ABI_ID),
            (TrustKernelTarget::SpaceWasmPack, TRUST_KERNEL_SPACEWASM_ABI_ID),
        ] {
            let policy = sample_policy(Some(target));
            let receipt = sample_receipt(target);
            let verified = verify_trust_kernel_receipt(&policy, &receipt);
            assert!(verified.is_ok());
            if let Ok(report) = verified {
                assert_eq!(report.target, target);
                assert_eq!(report.abi_profile_id, expected_abi);
                assert_eq!(report.quorum_status, TRUST_KERNEL_QUORUM_STATUS_ATTESTED);
                assert_eq!(report.verified_builders, vec!["britton-desktop", "britton-mac-pro"]);
                assert_eq!(report.host_arches, vec!["aarch64-linux", "x86_64-linux"]);
                assert!(report.abi_cutoff_present);
                assert!(report.catalog_lock_present);
            }
        }
    }

    #[test]
    fn fails_closed_on_posix_dependency_duplicates_and_signature_rejection() {
        let policy = sample_policy(Some(TrustKernelTarget::SpaceWasmPack));

        let mut posix_receipt = sample_receipt(TrustKernelTarget::SpaceWasmPack);
        posix_receipt.zero_posix = false;
        assert_eq!(
            verify_trust_kernel_receipt(&policy, &posix_receipt),
            Err(TrustKernelVerificationError::PosixDependencyForbidden)
        );

        let mut dup_receipt = sample_receipt(TrustKernelTarget::SpaceWasmPack);
        if let Some(first) = dup_receipt.attestations.first().cloned() {
            dup_receipt.attestations = vec![first.clone(), first];
        }
        assert!(matches!(
            verify_trust_kernel_receipt(&policy, &dup_receipt),
            Err(TrustKernelVerificationError::DuplicateBuilder { .. })
        ));

        let mut bad_alpn = sample_receipt(TrustKernelTarget::SpaceWasmPack);
        bad_alpn.delta_alpn = "/onix/other/1".to_string();
        assert!(matches!(
            verify_trust_kernel_receipt(&policy, &bad_alpn),
            Err(TrustKernelVerificationError::InvalidDeltaAlpn { .. })
        ));

        let valid_receipt = sample_receipt(TrustKernelTarget::SpaceWasmPack);
        let rejected = verify_trust_kernel_receipt_with_verifier(&policy, &valid_receipt, |_, att| {
            att.builder_id != "britton-mac-pro"
        });
        assert!(matches!(
            rejected,
            Err(TrustKernelVerificationError::SignatureRejected { .. })
        ));
    }
}
