#![forbid(unsafe_code)]

//! Pure `#![no_std]` Cryptographic Multi-OS Reproducibility Quorum & Divergence
//! Forensics Gate (`mantle.cross-os-quorum.v1`).
//!
//! Enforces unanimous cryptographic build agreement across heterogeneous host
//! operating system families (`Linux`, `Darwin`, `Windows`, `FreeBsd`) before
//! minting the linear, non-forgeable [`VerifiedCrossOsQuorum`] witness.
//!
//! Every verification enforces all fail-closed invariants:
//! 1. At least `min_distinct_os_families` distinct OS families (plus every policy-required OS
//!    family and `min_total_builders` builders) attested.
//! 2. Every attestation signature verifies against a pinned entry in the trusted builder keyring
//!    (matching `builder_id`, `key_id`, `os_family`, and `arch` — preventing untrusted keys, forged
//!    signatures, and OS-family spoofing).
//! 3. Zero duplicate `builder_id` or `key_id` replay, and zero single-OS Sybil bypass (e.g., 5
//!    valid Linux builders cannot satisfy a 3-OS quorum).
//! 4. 100% unanimous agreement on `build_recipe_id`, `input_tree_digest`, and
//!    `output_artifact_digest`. If even a single verified builder diverges by 1 bit, evaluation
//!    fails closed with a structured [`CrossOsDivergenceReport`] naming every disagreeing OS
//!    family, builder ID, key ID, digests, and bit-level Hamming distance.
//!
//! # Unforgeability Invariants (`VerifiedCrossOsQuorum`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! let _forged = VerifiedCrossOsQuorum {
//!     schema: String::from("mantle.cross-os-quorum.v1"),
//!     build_recipe_id: String::from("recipe-1"),
//!     input_tree_digest: [0u8; 32],
//!     output_artifact_digest: [0u8; 32],
//!     quorum_transcript_digest: [0u8; 32],
//!     distinct_os_families: Vec::new(),
//!     attesting_builders: Vec::new(),
//! };
//! ```
//!
//! 2. `Default` construction is rejected:
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! let _forged = VerifiedCrossOsQuorum::default();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented:
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedCrossOsQuorum>();
//! ```
//!
//! 4. Linear ownership: `Copy` is not implemented:
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedCrossOsQuorum>();
//! ```
//!
//! 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! let _forged: VerifiedCrossOsQuorum = serde_json::from_str("{}").unwrap();
//! ```
//!
//! 6. No forgeable `pub fn new` constructor exists:
//! ```compile_fail
//! use crunch_attestation_core::cross_os_quorum::VerifiedCrossOsQuorum;
//! let _forged = VerifiedCrossOsQuorum::new();
//! ```

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

/// Canonical schema identifier for multi-OS build reproducibility quorum attestations.
pub const CROSS_OS_QUORUM_SCHEMA_V1: &str = "mantle.cross-os-quorum.v1";

/// Domain-separation tag for canonical per-builder attestation signing transcripts.
pub const CROSS_OS_ATTESTATION_SIGNING_DOMAIN_V1: &[u8] = b"mantle.cross-os-quorum.attestation.v1";

/// Domain-separation tag for the built-in keyed BLAKE3-MAC builder signature scheme.
pub const CROSS_OS_KEYED_MAC_DOMAIN_V1: &[u8] = b"mantle.cross-os-quorum.keyed-mac.v1";

/// Domain-separation tag for deterministic sealed quorum transcript digests.
pub const CROSS_OS_QUORUM_TRANSCRIPT_DOMAIN_V1: &[u8] = b"mantle.cross-os-quorum.transcript.v1";

/// Domain-separation tag for canonical divergence forensic report digests.
pub const CROSS_OS_DIVERGENCE_REPORT_DOMAIN_V1: &[u8] = b"mantle.cross-os-quorum.divergence.v1";

/// Byte width of a BLAKE3 digest.
pub const CROSS_OS_DIGEST_BYTES: usize = 32;

/// Byte width of a trusted builder verifying/MAC key.
pub const CROSS_OS_KEY_BYTES: usize = 32;

/// Byte width of a detached attestation signature/MAC.
pub const CROSS_OS_SIGNATURE_BYTES: usize = 64;

/// Maximum number of trusted builders allowed in one keyring.
pub const MAX_CROSS_OS_BUILDERS: u32 = 256;

/// Maximum number of attestations accepted in a single quorum evaluation.
pub const MAX_CROSS_OS_ATTESTATIONS: u32 = 1_024;

/// Maximum byte length of identifier strings (`builder_id`, `key_id`, `build_recipe_id`).
pub const MAX_CROSS_OS_ID_BYTES: u32 = 256;

/// Minimum distinct OS families required for any valid cross-OS quorum policy.
pub const MIN_CROSS_OS_FAMILIES: u32 = 2;

/// Maximum distinct OS families modeled by [`HostOsFamily`].
pub const MAX_CROSS_OS_FAMILIES: u32 = 4;

const FIELD_SEPARATOR: u8 = 0;

const _: () = assert!(CROSS_OS_DIGEST_BYTES == 32);
const _: () = assert!(CROSS_OS_KEY_BYTES == 32);
const _: () = assert!(CROSS_OS_SIGNATURE_BYTES == 64);
const _: () = assert!(MAX_CROSS_OS_BUILDERS >= MAX_CROSS_OS_FAMILIES);
const _: () = assert!(MAX_CROSS_OS_ATTESTATIONS >= MAX_CROSS_OS_BUILDERS);
const _: () = assert!(usize::BITS <= 64);

/// Raw 32-byte BLAKE3 digest.
pub type CrossOsDigestBytes = [u8; CROSS_OS_DIGEST_BYTES];

/// Raw 32-byte pinned builder verifying/MAC key.
pub type CrossOsKeyBytes = [u8; CROSS_OS_KEY_BYTES];

/// Raw 64-byte detached builder signature/MAC.
pub type CrossOsSignatureBytes = [u8; CROSS_OS_SIGNATURE_BYTES];

/// Host operating system family of an independent build attestor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostOsFamily {
    Linux,
    Darwin,
    Windows,
    FreeBsd,
}

impl HostOsFamily {
    /// Canonical lowercase label for serialization and transcripts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Darwin => "darwin",
            Self::Windows => "windows",
            Self::FreeBsd => "freebsd",
        }
    }

    /// Stable domain-encoding tag byte.
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Linux => 0x01,
            Self::Darwin => 0x02,
            Self::Windows => 0x03,
            Self::FreeBsd => 0x04,
        }
    }
}

impl fmt::Display for HostOsFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// CPU architecture of an independent build attestor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostArch {
    X86_64,
    Aarch64,
    Riscv64,
}

impl HostArch {
    /// Canonical lowercase architecture label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Riscv64 => "riscv64",
        }
    }

    /// Stable domain-encoding tag byte.
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::X86_64 => 0x11,
            Self::Aarch64 => 0x12,
            Self::Riscv64 => 0x13,
        }
    }
}

impl fmt::Display for HostArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pinned trusted builder identity enrolled in a [`TrustedBuilderKeyring`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedBuilderEntry {
    pub builder_id: String,
    pub key_id: String,
    pub os_family: HostOsFamily,
    pub arch: HostArch,
    #[serde(with = "bytes_32_hex")]
    pub verifying_key: CrossOsKeyBytes,
}

/// Pinned keyring of trusted heterogeneous-OS builders.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedBuilderKeyring {
    pub builders: BTreeMap<String, TrustedBuilderEntry>,
}

impl TrustedBuilderKeyring {
    /// Build a keyring from an explicit list of trusted builder entries,
    /// rejecting duplicate `builder_id` or `key_id` registrations fail-closed.
    pub fn from_entries(entries: impl IntoIterator<Item = TrustedBuilderEntry>) -> Result<Self, CrossOsQuorumError> {
        let mut builders = BTreeMap::new();
        let mut seen_keys = BTreeSet::new();
        for entry in entries {
            if !is_valid_identifier(&entry.builder_id) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted builder_id is empty, too long, or contains control characters",
                });
            }
            if !is_valid_identifier(&entry.key_id) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted key_id is empty, too long, or contains control characters",
                });
            }
            if entry.verifying_key == [0u8; CROSS_OS_KEY_BYTES] {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted verifying_key must not be all-zero",
                });
            }
            if !seen_keys.insert(entry.key_id.clone()) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "duplicate key_id in trusted builder keyring",
                });
            }
            if builders.insert(entry.builder_id.clone(), entry).is_some() {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "duplicate builder_id in trusted builder keyring",
                });
            }
        }
        let keyring = Self { builders };
        keyring.validate()?;
        Ok(keyring)
    }

    /// Validate all fail-closed keyring invariants.
    pub fn validate(&self) -> Result<(), CrossOsQuorumError> {
        if self.builders.is_empty() {
            return Err(CrossOsQuorumError::InvalidKeyring {
                reason: "trusted builder keyring must not be empty",
            });
        }
        let Ok(count) = u32::try_from(self.builders.len()) else {
            return Err(CrossOsQuorumError::InvalidKeyring {
                reason: "trusted builder keyring exceeds maximum builder count",
            });
        };
        if count > MAX_CROSS_OS_BUILDERS {
            return Err(CrossOsQuorumError::InvalidKeyring {
                reason: "trusted builder keyring exceeds maximum builder count",
            });
        }

        let mut seen_keys = BTreeSet::new();
        for (map_id, entry) in &self.builders {
            if map_id != &entry.builder_id {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "keyring map key does not match entry builder_id",
                });
            }
            if !is_valid_identifier(&entry.builder_id) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted builder_id is empty, too long, or contains control characters",
                });
            }
            if !is_valid_identifier(&entry.key_id) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted key_id is empty, too long, or contains control characters",
                });
            }
            if entry.verifying_key == [0u8; CROSS_OS_KEY_BYTES] {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "trusted verifying_key must not be all-zero",
                });
            }
            if !seen_keys.insert(entry.key_id.as_str()) {
                return Err(CrossOsQuorumError::InvalidKeyring {
                    reason: "duplicate key_id in trusted builder keyring",
                });
            }
        }
        Ok(())
    }

    /// Return the distinct OS families represented in this keyring.
    #[must_use]
    pub fn distinct_os_families(&self) -> BTreeSet<HostOsFamily> {
        self.builders.values().map(|entry| entry.os_family).collect()
    }
}

/// Fail-closed policy governing multi-OS reproducibility quorum admission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossOsQuorumPolicy {
    /// Minimum number of distinct [`HostOsFamily`] values required (`>= 2`).
    pub min_distinct_os_families: u32,
    /// Minimum total distinct verified builders required (`>= min_distinct_os_families`).
    pub min_total_builders: u32,
    /// Specific OS families that MUST be present in the quorum.
    pub required_os_families: BTreeSet<HostOsFamily>,
}

impl CrossOsQuorumPolicy {
    /// Default 3-OS production policy requiring Linux, Darwin, and Windows.
    #[must_use]
    pub fn three_os_default() -> Self {
        let mut required_os_families = BTreeSet::new();
        required_os_families.insert(HostOsFamily::Linux);
        required_os_families.insert(HostOsFamily::Darwin);
        required_os_families.insert(HostOsFamily::Windows);
        Self {
            min_distinct_os_families: 3,
            min_total_builders: 3,
            required_os_families,
        }
    }

    /// Strict 4-OS policy requiring Linux, Darwin, Windows, and FreeBSD.
    #[must_use]
    pub fn four_os_strict() -> Self {
        let mut required_os_families = BTreeSet::new();
        required_os_families.insert(HostOsFamily::Linux);
        required_os_families.insert(HostOsFamily::Darwin);
        required_os_families.insert(HostOsFamily::Windows);
        required_os_families.insert(HostOsFamily::FreeBsd);
        Self {
            min_distinct_os_families: 4,
            min_total_builders: 4,
            required_os_families,
        }
    }

    /// Construct a custom policy with explicit thresholds and required OS set.
    #[must_use]
    pub fn with_thresholds(
        min_distinct_os_families: u32,
        min_total_builders: u32,
        required_os_families: BTreeSet<HostOsFamily>,
    ) -> Self {
        Self {
            min_distinct_os_families,
            min_total_builders,
            required_os_families,
        }
    }

    /// Validate policy invariants against a validated keyring fail-closed.
    pub fn validate(&self, keyring: &TrustedBuilderKeyring) -> Result<(), CrossOsQuorumError> {
        keyring.validate()?;
        if self.min_distinct_os_families < MIN_CROSS_OS_FAMILIES {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "min_distinct_os_families must be at least 2 for cross-OS quorum",
            });
        }
        if self.min_distinct_os_families > MAX_CROSS_OS_FAMILIES {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "min_distinct_os_families exceeds supported OS family count",
            });
        }
        if self.min_total_builders < self.min_distinct_os_families {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "min_total_builders must be at least min_distinct_os_families",
            });
        }
        let Ok(required_len) = u32::try_from(self.required_os_families.len()) else {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "required_os_families exceeds supported OS family count",
            });
        };
        if required_len > self.min_distinct_os_families {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "required_os_families count exceeds min_distinct_os_families",
            });
        }
        let Ok(keyring_builders) = u32::try_from(keyring.builders.len()) else {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "keyring builder count exceeds u32",
            });
        };
        if self.min_total_builders > keyring_builders {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "min_total_builders exceeds trusted keyring builder count",
            });
        }
        let keyring_os_families = keyring.distinct_os_families();
        let Ok(keyring_os_count) = u32::try_from(keyring_os_families.len()) else {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "keyring OS family count exceeds u32",
            });
        };
        if self.min_distinct_os_families > keyring_os_count {
            return Err(CrossOsQuorumError::InvalidPolicy {
                reason: "keyring does not contain enough distinct OS families to satisfy policy",
            });
        }
        for req_os in &self.required_os_families {
            if !keyring_os_families.contains(req_os) {
                return Err(CrossOsQuorumError::InvalidPolicy {
                    reason: "keyring is missing a policy-required OS family",
                });
            }
        }
        Ok(())
    }
}

/// Borrowed fields hashed into the canonical attestation signing transcript.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CrossOsAttestationSigningFields<'a> {
    pub schema: &'a str,
    pub builder_id: &'a str,
    pub key_id: &'a str,
    pub os_family: HostOsFamily,
    pub arch: HostArch,
    pub build_recipe_id: &'a str,
    pub input_tree_digest: &'a CrossOsDigestBytes,
    pub output_artifact_digest: &'a CrossOsDigestBytes,
}

/// Signed build attestation submitted by one heterogeneous-OS builder.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossOsBuildAttestation {
    pub schema: String,
    pub builder_id: String,
    pub key_id: String,
    pub os_family: HostOsFamily,
    pub arch: HostArch,
    pub build_recipe_id: String,
    #[serde(with = "bytes_32_hex")]
    pub input_tree_digest: CrossOsDigestBytes,
    #[serde(with = "bytes_32_hex")]
    pub output_artifact_digest: CrossOsDigestBytes,
    #[serde(with = "bytes_64_hex")]
    pub signature: CrossOsSignatureBytes,
}

/// Per-builder observation recorded in a [`CrossOsDivergenceReport`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderDigestObservation {
    pub builder_id: String,
    pub key_id: String,
    pub os_family: HostOsFamily,
    pub arch: HostArch,
    pub input_tree_digest_hex: String,
    pub output_artifact_digest_hex: String,
    pub input_hamming_distance_bits: u32,
    pub output_hamming_distance_bits: u32,
}

/// Structured forensic report returned whenever verified multi-OS builders
/// fail to reach 100% unanimous agreement on input or output digests.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossOsDivergenceReport {
    pub schema: String,
    pub build_recipe_id: String,
    pub input_diverged: bool,
    pub output_diverged: bool,
    pub reference_input_digest_hex: String,
    pub reference_output_digest_hex: String,
    pub total_verified_builders: u32,
    pub distinct_os_families_observed: Vec<HostOsFamily>,
    pub agreeing_builders: Vec<BuilderDigestObservation>,
    pub disagreeing_builders: Vec<BuilderDigestObservation>,
    pub disagreeing_os_families: Vec<HostOsFamily>,
    pub all_observations: Vec<BuilderDigestObservation>,
    pub report_digest_hex: String,
}

/// Summary of one cryptographically verified builder inside a sealed quorum.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedBuilderSummary {
    pub builder_id: String,
    pub key_id: String,
    pub os_family: HostOsFamily,
    pub arch: HostArch,
    pub attestation_transcript_hex: String,
}

/// Linear, non-forgeable cryptographic witness proving unanimous multi-OS build
/// reproducibility across trusted heterogeneous builders.
///
/// This type intentionally has strictly private fields, no `pub fn new`, and
/// does NOT implement `Clone`, `Copy`, `Default`, or `Deserialize`. It can ONLY
/// be minted by [`verify_cross_os_quorum`] or
/// [`verify_cross_os_quorum_with_verifier`] after every fail-closed invariant
/// succeeds.
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedCrossOsQuorum {
    schema: String,
    build_recipe_id: String,
    #[serde(with = "bytes_32_hex")]
    input_tree_digest: CrossOsDigestBytes,
    #[serde(with = "bytes_32_hex")]
    output_artifact_digest: CrossOsDigestBytes,
    #[serde(with = "bytes_32_hex")]
    quorum_transcript_digest: CrossOsDigestBytes,
    distinct_os_families: Vec<HostOsFamily>,
    attesting_builders: Vec<VerifiedBuilderSummary>,
}

impl VerifiedCrossOsQuorum {
    /// Canonical schema identifier (`mantle.cross-os-quorum.v1`).
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Build recipe identifier unanimously attested by the quorum.
    #[must_use]
    pub fn build_recipe_id(&self) -> &str {
        &self.build_recipe_id
    }

    /// Unanimously agreed 32-byte canonical input tree digest.
    #[must_use]
    pub const fn input_tree_digest(&self) -> &CrossOsDigestBytes {
        &self.input_tree_digest
    }

    /// Lowercase 64-hex representation of `input_tree_digest`.
    #[must_use]
    pub fn input_tree_digest_hex(&self) -> String {
        HEXLOWER.encode(&self.input_tree_digest)
    }

    /// Unanimously agreed 32-byte canonical output artifact digest.
    #[must_use]
    pub const fn output_artifact_digest(&self) -> &CrossOsDigestBytes {
        &self.output_artifact_digest
    }

    /// Lowercase 64-hex representation of `output_artifact_digest`.
    #[must_use]
    pub fn output_artifact_digest_hex(&self) -> String {
        HEXLOWER.encode(&self.output_artifact_digest)
    }

    /// Deterministic order-independent 32-byte quorum transcript digest.
    #[must_use]
    pub const fn quorum_transcript_digest(&self) -> &CrossOsDigestBytes {
        &self.quorum_transcript_digest
    }

    /// Lowercase 64-hex representation of `quorum_transcript_digest`.
    #[must_use]
    pub fn quorum_transcript_digest_hex(&self) -> String {
        HEXLOWER.encode(&self.quorum_transcript_digest)
    }

    /// Sorted distinct host OS families that attested this build.
    #[must_use]
    pub fn distinct_os_families(&self) -> &[HostOsFamily] {
        &self.distinct_os_families
    }

    /// Number of distinct host OS families represented in this quorum.
    #[must_use]
    pub fn distinct_os_family_count(&self) -> usize {
        self.distinct_os_families.len()
    }

    /// Sorted verified builders participating in this quorum.
    #[must_use]
    pub fn attesting_builders(&self) -> &[VerifiedBuilderSummary] {
        &self.attesting_builders
    }

    /// Total number of distinct verified builders in this quorum.
    #[must_use]
    pub fn attesting_builder_count(&self) -> usize {
        self.attesting_builders.len()
    }
}

/// Fail-closed rejection reasons for multi-OS quorum verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CrossOsQuorumError {
    /// Keyring failed fail-closed validation.
    InvalidKeyring { reason: &'static str },
    /// Policy failed fail-closed validation against the keyring.
    InvalidPolicy { reason: &'static str },
    /// Attestation batch exceeded `MAX_CROSS_OS_ATTESTATIONS`.
    TooManyAttestations { limit: u32, actual: u32 },
    /// Attestation carried an invalid schema string.
    InvalidSchema { expected: &'static str, actual: String },
    /// Attestation carried an invalid identifier field.
    InvalidField { field: &'static str },
    /// Attestation referenced a `builder_id` not enrolled in the trusted keyring.
    UntrustedBuilder { builder_id: String },
    /// Attestation `key_id` did not match the pinned keyring entry for `builder_id`.
    BuilderKeyMismatch {
        builder_id: String,
        expected_key_id: String,
        actual_key_id: String,
    },
    /// Attestation claimed a different `HostOsFamily` than pinned for `builder_id` (Sybil OS
    /// spoofing).
    OsFamilySpoofing {
        builder_id: String,
        pinned_os_family: HostOsFamily,
        claimed_os_family: HostOsFamily,
    },
    /// Attestation claimed a different `HostArch` than pinned for `builder_id`.
    ArchMismatch {
        builder_id: String,
        pinned_arch: HostArch,
        claimed_arch: HostArch,
    },
    /// Attestation cryptographic signature failed verification against pinned key.
    InvalidSignature { builder_id: String, key_id: String },
    /// Duplicate attestation replayed for the same `builder_id`.
    DuplicateBuilderReplay { builder_id: String },
    /// Duplicate attestation replayed for the same `key_id`.
    DuplicateKeyIdReplay { builder_id: String, key_id: String },
    /// Verified builders disagreed on `build_recipe_id`.
    RecipeDivergence {
        expected: String,
        actual: String,
        builder_id: String,
    },
    /// One or more verified builders diverged on `input_tree_digest` or `output_artifact_digest`.
    Divergence(Box<CrossOsDivergenceReport>),
    /// Fewer distinct verified builders than required by `policy.min_total_builders`.
    InsufficientBuilders { required: u32, actual: u32 },
    /// Fewer distinct OS families than required by `policy.min_distinct_os_families` (e.g.,
    /// single-OS Sybil).
    InsufficientDistinctOsFamilies {
        required: u32,
        actual: u32,
        observed_os_families: Vec<HostOsFamily>,
    },
    /// A policy-required OS family did not attest.
    MissingRequiredOsFamily {
        missing: HostOsFamily,
        observed_os_families: Vec<HostOsFamily>,
    },
}

impl fmt::Display for CrossOsQuorumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeyring { reason } => write!(f, "invalid trusted builder keyring: {reason}"),
            Self::InvalidPolicy { reason } => write!(f, "invalid cross-OS quorum policy: {reason}"),
            Self::TooManyAttestations { limit, actual } => {
                write!(f, "attestation count {actual} exceeds limit {limit}")
            }
            Self::InvalidSchema { expected, actual } => {
                write!(f, "invalid attestation schema: expected `{expected}`, got `{actual}`")
            }
            Self::InvalidField { field } => write!(f, "invalid attestation field `{field}`"),
            Self::UntrustedBuilder { builder_id } => {
                write!(f, "untrusted builder `{builder_id}` not in pinned keyring")
            }
            Self::BuilderKeyMismatch {
                builder_id,
                expected_key_id,
                actual_key_id,
            } => write!(
                f,
                "key_id mismatch for builder `{builder_id}`: expected `{expected_key_id}`, got `{actual_key_id}`"
            ),
            Self::OsFamilySpoofing {
                builder_id,
                pinned_os_family,
                claimed_os_family,
            } => write!(
                f,
                "OS-family spoofing detected for builder `{builder_id}`: pinned `{pinned_os_family}`, claimed `{claimed_os_family}`"
            ),
            Self::ArchMismatch {
                builder_id,
                pinned_arch,
                claimed_arch,
            } => write!(
                f,
                "architecture mismatch for builder `{builder_id}`: pinned `{pinned_arch}`, claimed `{claimed_arch}`"
            ),
            Self::InvalidSignature { builder_id, key_id } => {
                write!(f, "invalid cryptographic signature for builder `{builder_id}` (key `{key_id}`)")
            }
            Self::DuplicateBuilderReplay { builder_id } => {
                write!(f, "duplicate replay attestation from builder `{builder_id}`")
            }
            Self::DuplicateKeyIdReplay { builder_id, key_id } => {
                write!(f, "duplicate replay attestation for key `{key_id}` (builder `{builder_id}`)")
            }
            Self::RecipeDivergence {
                expected,
                actual,
                builder_id,
            } => {
                write!(f, "build recipe divergence from builder `{builder_id}`: expected `{expected}`, got `{actual}`")
            }
            Self::Divergence(report) => write!(
                f,
                "cross-OS build divergence detected for recipe `{}` (input_diverged={}, output_diverged={}, disagreeing_builders={}, disagreeing_os_families={})",
                report.build_recipe_id,
                report.input_diverged,
                report.output_diverged,
                report.disagreeing_builders.len(),
                report.disagreeing_os_families.len(),
            ),
            Self::InsufficientBuilders { required, actual } => {
                write!(f, "insufficient distinct verified builders: required {required}, got {actual}")
            }
            Self::InsufficientDistinctOsFamilies { required, actual, .. } => {
                write!(f, "insufficient distinct OS families: required {required}, got {actual}")
            }
            Self::MissingRequiredOsFamily { missing, .. } => {
                write!(f, "missing policy-required OS family `{missing}`")
            }
        }
    }
}

impl Error for CrossOsQuorumError {}

/// Compute the canonical domain-separated BLAKE3 signing transcript for
/// borrowed attestation fields.
#[must_use]
pub fn canonical_attestation_transcript_for_fields(fields: &CrossOsAttestationSigningFields<'_>) -> CrossOsDigestBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CROSS_OS_ATTESTATION_SIGNING_DOMAIN_V1);
    hasher.update(&[FIELD_SEPARATOR]);
    update_length_prefixed(&mut hasher, fields.schema.as_bytes());
    update_length_prefixed(&mut hasher, fields.builder_id.as_bytes());
    update_length_prefixed(&mut hasher, fields.key_id.as_bytes());
    hasher.update(&[fields.os_family.tag_byte(), fields.arch.tag_byte()]);
    update_length_prefixed(&mut hasher, fields.build_recipe_id.as_bytes());
    hasher.update(fields.input_tree_digest);
    hasher.update(fields.output_artifact_digest);
    *hasher.finalize().as_bytes()
}

/// Compute the canonical domain-separated BLAKE3 signing transcript for a
/// [`CrossOsBuildAttestation`] (excluding `signature`).
#[must_use]
pub fn canonical_attestation_transcript(attestation: &CrossOsBuildAttestation) -> CrossOsDigestBytes {
    canonical_attestation_transcript_for_fields(&CrossOsAttestationSigningFields {
        schema: &attestation.schema,
        builder_id: &attestation.builder_id,
        key_id: &attestation.key_id,
        os_family: attestation.os_family,
        arch: attestation.arch,
        build_recipe_id: &attestation.build_recipe_id,
        input_tree_digest: &attestation.input_tree_digest,
        output_artifact_digest: &attestation.output_artifact_digest,
    })
}

/// Sign a canonical 32-byte attestation transcript using keyed BLAKE3-MAC
/// (domain-separated 64-byte XOF tag).
#[must_use]
pub fn sign_attestation_keyed_blake3(key: &CrossOsKeyBytes, transcript: &CrossOsDigestBytes) -> CrossOsSignatureBytes {
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(CROSS_OS_KEYED_MAC_DOMAIN_V1);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(transcript);
    let mut sig = [0u8; CROSS_OS_SIGNATURE_BYTES];
    hasher.finalize_xof().fill(&mut sig);
    sig
}

/// Verify a keyed BLAKE3-MAC signature over a canonical 32-byte attestation
/// transcript in constant time.
#[must_use]
pub fn verify_attestation_keyed_blake3(
    key: &CrossOsKeyBytes,
    transcript: &CrossOsDigestBytes,
    signature: &CrossOsSignatureBytes,
) -> bool {
    let expected = sign_attestation_keyed_blake3(key, transcript);
    ct_eq_64(&expected, signature)
}

/// Helper to construct and sign a [`CrossOsBuildAttestation`] using the
/// built-in keyed BLAKE3-MAC scheme.
#[must_use]
pub fn create_signed_attestation(
    entry: &TrustedBuilderEntry,
    build_recipe_id: &str,
    input_tree_digest: CrossOsDigestBytes,
    output_artifact_digest: CrossOsDigestBytes,
) -> CrossOsBuildAttestation {
    let transcript = canonical_attestation_transcript_for_fields(&CrossOsAttestationSigningFields {
        schema: CROSS_OS_QUORUM_SCHEMA_V1,
        builder_id: &entry.builder_id,
        key_id: &entry.key_id,
        os_family: entry.os_family,
        arch: entry.arch,
        build_recipe_id,
        input_tree_digest: &input_tree_digest,
        output_artifact_digest: &output_artifact_digest,
    });
    let signature = sign_attestation_keyed_blake3(&entry.verifying_key, &transcript);
    CrossOsBuildAttestation {
        schema: CROSS_OS_QUORUM_SCHEMA_V1.to_string(),
        builder_id: entry.builder_id.clone(),
        key_id: entry.key_id.clone(),
        os_family: entry.os_family,
        arch: entry.arch,
        build_recipe_id: build_recipe_id.to_string(),
        input_tree_digest,
        output_artifact_digest,
        signature,
    }
}

/// Evaluate a slice of multi-OS build attestations using the built-in keyed
/// BLAKE3-MAC verifier and mint [`VerifiedCrossOsQuorum`] ONLY when all
/// fail-closed invariants hold.
pub fn verify_cross_os_quorum(
    policy: &CrossOsQuorumPolicy,
    keyring: &TrustedBuilderKeyring,
    attestations: &[CrossOsBuildAttestation],
) -> Result<VerifiedCrossOsQuorum, CrossOsQuorumError> {
    verify_cross_os_quorum_with_verifier(policy, keyring, attestations, verify_attestation_keyed_blake3)
}

/// Evaluate a slice of multi-OS build attestations with a caller-supplied
/// cryptographic signature verifier (e.g., Ed25519 or ML-DSA in std adapters)
/// and mint [`VerifiedCrossOsQuorum`] ONLY when all fail-closed invariants hold.
pub fn verify_cross_os_quorum_with_verifier<F>(
    policy: &CrossOsQuorumPolicy,
    keyring: &TrustedBuilderKeyring,
    attestations: &[CrossOsBuildAttestation],
    mut verify_sig_fn: F,
) -> Result<VerifiedCrossOsQuorum, CrossOsQuorumError>
where
    F: FnMut(&CrossOsKeyBytes, &CrossOsDigestBytes, &CrossOsSignatureBytes) -> bool,
{
    policy.validate(keyring)?;

    let Ok(attestation_count) = u32::try_from(attestations.len()) else {
        return Err(CrossOsQuorumError::TooManyAttestations {
            limit: MAX_CROSS_OS_ATTESTATIONS,
            actual: MAX_CROSS_OS_ATTESTATIONS.saturating_add(1),
        });
    };
    if attestation_count > MAX_CROSS_OS_ATTESTATIONS {
        return Err(CrossOsQuorumError::TooManyAttestations {
            limit: MAX_CROSS_OS_ATTESTATIONS,
            actual: attestation_count,
        });
    }

    let mut seen_builders = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    let mut verified_records: Vec<VerifiedAttestationRecord<'_>> = Vec::with_capacity(attestations.len());

    // Pass 1: Fail-closed authentication, anti-spoofing, and anti-replay for EVERY attestation.
    for att in attestations {
        if att.schema != CROSS_OS_QUORUM_SCHEMA_V1 {
            return Err(CrossOsQuorumError::InvalidSchema {
                expected: CROSS_OS_QUORUM_SCHEMA_V1,
                actual: att.schema.clone(),
            });
        }
        if !is_valid_identifier(&att.builder_id) {
            return Err(CrossOsQuorumError::InvalidField { field: "builder_id" });
        }
        if !is_valid_identifier(&att.key_id) {
            return Err(CrossOsQuorumError::InvalidField { field: "key_id" });
        }
        if !is_valid_identifier(&att.build_recipe_id) {
            return Err(CrossOsQuorumError::InvalidField {
                field: "build_recipe_id",
            });
        }

        let pinned = keyring.builders.get(&att.builder_id).ok_or_else(|| CrossOsQuorumError::UntrustedBuilder {
            builder_id: att.builder_id.clone(),
        })?;

        if att.key_id != pinned.key_id {
            return Err(CrossOsQuorumError::BuilderKeyMismatch {
                builder_id: att.builder_id.clone(),
                expected_key_id: pinned.key_id.clone(),
                actual_key_id: att.key_id.clone(),
            });
        }
        if att.os_family != pinned.os_family {
            return Err(CrossOsQuorumError::OsFamilySpoofing {
                builder_id: att.builder_id.clone(),
                pinned_os_family: pinned.os_family,
                claimed_os_family: att.os_family,
            });
        }
        if att.arch != pinned.arch {
            return Err(CrossOsQuorumError::ArchMismatch {
                builder_id: att.builder_id.clone(),
                pinned_arch: pinned.arch,
                claimed_arch: att.arch,
            });
        }

        let transcript = canonical_attestation_transcript(att);
        if !verify_sig_fn(&pinned.verifying_key, &transcript, &att.signature) {
            return Err(CrossOsQuorumError::InvalidSignature {
                builder_id: att.builder_id.clone(),
                key_id: att.key_id.clone(),
            });
        }

        if !seen_builders.insert(att.builder_id.as_str()) {
            return Err(CrossOsQuorumError::DuplicateBuilderReplay {
                builder_id: att.builder_id.clone(),
            });
        }
        if !seen_keys.insert(att.key_id.as_str()) {
            return Err(CrossOsQuorumError::DuplicateKeyIdReplay {
                builder_id: att.builder_id.clone(),
                key_id: att.key_id.clone(),
            });
        }

        verified_records.push(VerifiedAttestationRecord {
            attestation: att,
            transcript,
        });
    }

    if verified_records.is_empty() {
        return Err(CrossOsQuorumError::InsufficientDistinctOsFamilies {
            required: policy.min_distinct_os_families,
            actual: 0,
            observed_os_families: Vec::new(),
        });
    }

    // Sort deterministically by `builder_id` so all downstream checks,
    // divergence reports, and quorum transcript digests are 100% order-independent.
    verified_records.sort_by(|a, b| a.attestation.builder_id.cmp(&b.attestation.builder_id));

    // Pass 2: Enforce recipe unanimity across all verified builders.
    let expected_recipe = verified_records[0].attestation.build_recipe_id.as_str();
    for rec in &verified_records[1..] {
        if rec.attestation.build_recipe_id != expected_recipe {
            return Err(CrossOsQuorumError::RecipeDivergence {
                expected: expected_recipe.to_string(),
                actual: rec.attestation.build_recipe_id.clone(),
                builder_id: rec.attestation.builder_id.clone(),
            });
        }
    }

    // Pass 3: Enforce 100% unanimous agreement on BOTH input_tree_digest AND
    // output_artifact_digest; otherwise emit complete CrossOsDivergenceReport.
    let mut distinct_inputs = BTreeMap::<CrossOsDigestBytes, u32>::new();
    let mut distinct_outputs = BTreeMap::<CrossOsDigestBytes, u32>::new();
    let mut observed_os_set = BTreeSet::new();
    for rec in &verified_records {
        let entry_in = distinct_inputs.entry(rec.attestation.input_tree_digest).or_insert(0);
        *entry_in = entry_in.saturating_add(1);

        let entry_out = distinct_outputs.entry(rec.attestation.output_artifact_digest).or_insert(0);
        *entry_out = entry_out.saturating_add(1);

        observed_os_set.insert(rec.attestation.os_family);
    }

    let input_diverged = distinct_inputs.len() > 1;
    let output_diverged = distinct_outputs.len() > 1;
    if input_diverged || output_diverged {
        let report = build_divergence_report(
            expected_recipe,
            &verified_records,
            &distinct_inputs,
            &distinct_outputs,
            &observed_os_set,
        );
        return Err(CrossOsQuorumError::Divergence(Box::new(report)));
    }

    // Pass 4: Enforce heterogeneous OS family diversity and builder count thresholds.
    let observed_os_families: Vec<HostOsFamily> = observed_os_set.iter().copied().collect();
    let Ok(distinct_os_count) = u32::try_from(observed_os_families.len()) else {
        return Err(CrossOsQuorumError::TooManyAttestations {
            limit: MAX_CROSS_OS_ATTESTATIONS,
            actual: MAX_CROSS_OS_ATTESTATIONS.saturating_add(1),
        });
    };
    if distinct_os_count < policy.min_distinct_os_families {
        return Err(CrossOsQuorumError::InsufficientDistinctOsFamilies {
            required: policy.min_distinct_os_families,
            actual: distinct_os_count,
            observed_os_families,
        });
    }

    for required_os in &policy.required_os_families {
        if !observed_os_set.contains(required_os) {
            return Err(CrossOsQuorumError::MissingRequiredOsFamily {
                missing: *required_os,
                observed_os_families,
            });
        }
    }

    let Ok(verified_builder_count) = u32::try_from(verified_records.len()) else {
        return Err(CrossOsQuorumError::TooManyAttestations {
            limit: MAX_CROSS_OS_ATTESTATIONS,
            actual: MAX_CROSS_OS_ATTESTATIONS.saturating_add(1),
        });
    };
    if verified_builder_count < policy.min_total_builders {
        return Err(CrossOsQuorumError::InsufficientBuilders {
            required: policy.min_total_builders,
            actual: verified_builder_count,
        });
    }

    // Pass 5: Compute deterministic quorum transcript digest and mint linear witness.
    let agreed_input = verified_records[0].attestation.input_tree_digest;
    let agreed_output = verified_records[0].attestation.output_artifact_digest;
    let quorum_transcript_digest =
        compute_quorum_transcript_digest(policy, expected_recipe, &agreed_input, &agreed_output, &verified_records);

    let attesting_builders = verified_records
        .iter()
        .map(|rec| VerifiedBuilderSummary {
            builder_id: rec.attestation.builder_id.clone(),
            key_id: rec.attestation.key_id.clone(),
            os_family: rec.attestation.os_family,
            arch: rec.attestation.arch,
            attestation_transcript_hex: HEXLOWER.encode(&rec.transcript),
        })
        .collect();

    Ok(VerifiedCrossOsQuorum {
        schema: CROSS_OS_QUORUM_SCHEMA_V1.to_string(),
        build_recipe_id: expected_recipe.to_string(),
        input_tree_digest: agreed_input,
        output_artifact_digest: agreed_output,
        quorum_transcript_digest,
        distinct_os_families: observed_os_families,
        attesting_builders,
    })
}

struct VerifiedAttestationRecord<'a> {
    attestation: &'a CrossOsBuildAttestation,
    transcript: CrossOsDigestBytes,
}

fn select_reference_digest(counts: &BTreeMap<CrossOsDigestBytes, u32>) -> CrossOsDigestBytes {
    let mut best_digest = [0u8; CROSS_OS_DIGEST_BYTES];
    let mut best_count = 0u32;
    for (digest, &count) in counts {
        if count > best_count {
            best_count = count;
            best_digest = *digest;
        }
    }
    best_digest
}

fn hamming_distance_bits_32(a: &CrossOsDigestBytes, b: &CrossOsDigestBytes) -> u32 {
    let mut bits = 0u32;
    for i in 0..CROSS_OS_DIGEST_BYTES {
        bits = bits.saturating_add((a[i] ^ b[i]).count_ones());
    }
    bits
}

fn build_divergence_report(
    build_recipe_id: &str,
    records: &[VerifiedAttestationRecord<'_>],
    distinct_inputs: &BTreeMap<CrossOsDigestBytes, u32>,
    distinct_outputs: &BTreeMap<CrossOsDigestBytes, u32>,
    observed_os_set: &BTreeSet<HostOsFamily>,
) -> CrossOsDivergenceReport {
    let ref_input = select_reference_digest(distinct_inputs);
    let ref_output = select_reference_digest(distinct_outputs);
    let input_diverged = distinct_inputs.len() > 1;
    let output_diverged = distinct_outputs.len() > 1;

    let mut agreeing_builders = Vec::new();
    let mut disagreeing_builders = Vec::new();
    let mut disagreeing_os_set = BTreeSet::new();
    let mut all_observations = Vec::with_capacity(records.len());

    for rec in records {
        let att = rec.attestation;
        let input_bits = hamming_distance_bits_32(&ref_input, &att.input_tree_digest);
        let output_bits = hamming_distance_bits_32(&ref_output, &att.output_artifact_digest);
        let obs = BuilderDigestObservation {
            builder_id: att.builder_id.clone(),
            key_id: att.key_id.clone(),
            os_family: att.os_family,
            arch: att.arch,
            input_tree_digest_hex: HEXLOWER.encode(&att.input_tree_digest),
            output_artifact_digest_hex: HEXLOWER.encode(&att.output_artifact_digest),
            input_hamming_distance_bits: input_bits,
            output_hamming_distance_bits: output_bits,
        };
        let matches_ref = input_bits == 0 && output_bits == 0;
        if matches_ref {
            agreeing_builders.push(obs.clone());
        } else {
            disagreeing_os_set.insert(att.os_family);
            disagreeing_builders.push(obs.clone());
        }
        all_observations.push(obs);
    }

    let report_digest = compute_divergence_report_digest(
        build_recipe_id,
        input_diverged,
        output_diverged,
        &ref_input,
        &ref_output,
        records,
    );

    CrossOsDivergenceReport {
        schema: CROSS_OS_QUORUM_SCHEMA_V1.to_string(),
        build_recipe_id: build_recipe_id.to_string(),
        input_diverged,
        output_diverged,
        reference_input_digest_hex: HEXLOWER.encode(&ref_input),
        reference_output_digest_hex: HEXLOWER.encode(&ref_output),
        total_verified_builders: u32::try_from(records.len()).unwrap_or(u32::MAX),
        distinct_os_families_observed: observed_os_set.iter().copied().collect(),
        agreeing_builders,
        disagreeing_builders,
        disagreeing_os_families: disagreeing_os_set.into_iter().collect(),
        all_observations,
        report_digest_hex: HEXLOWER.encode(&report_digest),
    }
}

fn compute_divergence_report_digest(
    build_recipe_id: &str,
    input_diverged: bool,
    output_diverged: bool,
    ref_input: &CrossOsDigestBytes,
    ref_output: &CrossOsDigestBytes,
    records: &[VerifiedAttestationRecord<'_>],
) -> CrossOsDigestBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CROSS_OS_DIVERGENCE_REPORT_DOMAIN_V1);
    hasher.update(&[FIELD_SEPARATOR]);
    update_length_prefixed(&mut hasher, CROSS_OS_QUORUM_SCHEMA_V1.as_bytes());
    update_length_prefixed(&mut hasher, build_recipe_id.as_bytes());
    hasher.update(&[u8::from(input_diverged), u8::from(output_diverged)]);
    hasher.update(ref_input);
    hasher.update(ref_output);
    let count_u64 = records.len() as u64;
    hasher.update(&count_u64.to_le_bytes());
    for rec in records {
        hasher.update(&rec.transcript);
        hasher.update(&rec.attestation.signature);
    }
    *hasher.finalize().as_bytes()
}

fn compute_quorum_transcript_digest(
    policy: &CrossOsQuorumPolicy,
    build_recipe_id: &str,
    input_tree_digest: &CrossOsDigestBytes,
    output_artifact_digest: &CrossOsDigestBytes,
    records: &[VerifiedAttestationRecord<'_>],
) -> CrossOsDigestBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CROSS_OS_QUORUM_TRANSCRIPT_DOMAIN_V1);
    hasher.update(&[FIELD_SEPARATOR]);
    update_length_prefixed(&mut hasher, CROSS_OS_QUORUM_SCHEMA_V1.as_bytes());
    update_length_prefixed(&mut hasher, build_recipe_id.as_bytes());
    hasher.update(input_tree_digest);
    hasher.update(output_artifact_digest);
    hasher.update(&policy.min_distinct_os_families.to_le_bytes());
    hasher.update(&policy.min_total_builders.to_le_bytes());
    let req_len = policy.required_os_families.len() as u64;
    hasher.update(&req_len.to_le_bytes());
    for req_os in &policy.required_os_families {
        hasher.update(&[req_os.tag_byte()]);
    }
    let rec_len = records.len() as u64;
    hasher.update(&rec_len.to_le_bytes());
    for rec in records {
        hasher.update(&rec.transcript);
        hasher.update(&rec.attestation.signature);
    }
    *hasher.finalize().as_bytes()
}

fn ct_eq_64(a: &CrossOsSignatureBytes, b: &CrossOsSignatureBytes) -> bool {
    let mut diff = 0u8;
    for i in 0..CROSS_OS_SIGNATURE_BYTES {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn update_length_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len_u64 = bytes.len() as u64;
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(bytes);
}

fn is_valid_identifier(value: &str) -> bool {
    let Ok(len_u32) = u32::try_from(value.len()) else {
        return false;
    };
    !value.is_empty() && len_u32 <= MAX_CROSS_OS_ID_BYTES && !value.chars().any(char::is_control)
}

mod bytes_32_hex {
    use super::*;

    pub fn serialize<S>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.serialize_str(&HEXLOWER.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 32], D::Error>
    where D: Deserializer<'de> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = HEXLOWER.decode(encoded.as_bytes()).map_err(serde::de::Error::custom)?;
        decoded
            .try_into()
            .map_err(|_| serde::de::Error::custom("expected 32-byte lowercase hex digest/key"))
    }
}

mod bytes_64_hex {
    use super::*;

    pub fn serialize<S>(bytes: &[u8; 64], serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.serialize_str(&HEXLOWER.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 64], D::Error>
    where D: Deserializer<'de> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = HEXLOWER.decode(encoded.as_bytes()).map_err(serde::de::Error::custom)?;
        decoded.try_into().map_err(|_| serde::de::Error::custom("expected 64-byte lowercase hex signature"))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn test_key(tag: u8) -> CrossOsKeyBytes {
        let mut key = [tag; CROSS_OS_KEY_BYTES];
        key[0] = tag.wrapping_add(0x41);
        key[31] = tag.wrapping_mul(3).wrapping_add(1);
        key
    }

    fn builder_entry(
        builder_id: &str,
        key_id: &str,
        os_family: HostOsFamily,
        arch: HostArch,
        tag: u8,
    ) -> TrustedBuilderEntry {
        TrustedBuilderEntry {
            builder_id: builder_id.to_string(),
            key_id: key_id.to_string(),
            os_family,
            arch,
            verifying_key: test_key(tag),
        }
    }

    #[test]
    fn valid_three_os_quorum_mints_order_independent_witness() {
        let linux = builder_entry("b-linux", "k-linux", HostOsFamily::Linux, HostArch::X86_64, 1);
        let darwin = builder_entry("b-darwin", "k-darwin", HostOsFamily::Darwin, HostArch::Aarch64, 2);
        let windows = builder_entry("b-windows", "k-windows", HostOsFamily::Windows, HostArch::X86_64, 3);

        let keyring = TrustedBuilderKeyring::from_entries([linux.clone(), darwin.clone(), windows.clone()]).unwrap();
        let policy = CrossOsQuorumPolicy::three_os_default();
        let input = *blake3::hash(b"input-tree-v1").as_bytes();
        let output = *blake3::hash(b"output-artifact-v1").as_bytes();

        let a_linux = create_signed_attestation(&linux, "mantle-cli@1.0.0", input, output);
        let a_darwin = create_signed_attestation(&darwin, "mantle-cli@1.0.0", input, output);
        let a_windows = create_signed_attestation(&windows, "mantle-cli@1.0.0", input, output);

        let w1 =
            verify_cross_os_quorum(&policy, &keyring, &[a_linux.clone(), a_darwin.clone(), a_windows.clone()]).unwrap();
        let w2 = verify_cross_os_quorum(&policy, &keyring, &[a_windows, a_linux, a_darwin]).unwrap();

        assert_eq!(w1.schema(), CROSS_OS_QUORUM_SCHEMA_V1);
        assert_eq!(w1.distinct_os_family_count(), 3);
        assert_eq!(w1.attesting_builder_count(), 3);
        assert_eq!(w1.quorum_transcript_digest(), w2.quorum_transcript_digest());
        assert_eq!(w1.input_tree_digest(), &input);
        assert_eq!(w1.output_artifact_digest(), &output);
    }

    #[test]
    fn single_os_sybil_five_linux_builders_rejected() {
        let mut entries = vec![
            builder_entry("b-darwin", "k-darwin", HostOsFamily::Darwin, HostArch::Aarch64, 10),
            builder_entry("b-windows", "k-windows", HostOsFamily::Windows, HostArch::X86_64, 11),
        ];
        let mut linux_builders = Vec::new();
        for i in 1u8..=5u8 {
            let b = builder_entry(
                &alloc::format!("b-linux-{i}"),
                &alloc::format!("k-linux-{i}"),
                HostOsFamily::Linux,
                HostArch::X86_64,
                i,
            );
            linux_builders.push(b.clone());
            entries.push(b);
        }
        let keyring = TrustedBuilderKeyring::from_entries(entries).unwrap();
        let policy = CrossOsQuorumPolicy::three_os_default();
        let input = [0xAA; 32];
        let output = [0xBB; 32];
        let sybil_atts: Vec<_> =
            linux_builders.iter().map(|b| create_signed_attestation(b, "recipe-sybil", input, output)).collect();

        let err = verify_cross_os_quorum(&policy, &keyring, &sybil_atts).unwrap_err();
        assert_eq!(err, CrossOsQuorumError::InsufficientDistinctOsFamilies {
            required: 3,
            actual: 1,
            observed_os_families: vec![HostOsFamily::Linux],
        });
    }

    #[test]
    fn one_bit_output_divergence_emits_forensic_report() {
        let linux = builder_entry("b-linux", "k-linux", HostOsFamily::Linux, HostArch::X86_64, 1);
        let darwin = builder_entry("b-darwin", "k-darwin", HostOsFamily::Darwin, HostArch::Aarch64, 2);
        let windows = builder_entry("b-windows", "k-windows", HostOsFamily::Windows, HostArch::X86_64, 3);

        let keyring = TrustedBuilderKeyring::from_entries([linux.clone(), darwin.clone(), windows.clone()]).unwrap();
        let policy = CrossOsQuorumPolicy::three_os_default();
        let input = [0x10; 32];
        let output = [0x20; 32];
        let mut flipped_output = output;
        flipped_output[31] ^= 0x01;

        let a_linux = create_signed_attestation(&linux, "recipe-bitflip", input, output);
        let a_darwin = create_signed_attestation(&darwin, "recipe-bitflip", input, output);
        let a_windows = create_signed_attestation(&windows, "recipe-bitflip", input, flipped_output);

        let err = verify_cross_os_quorum(&policy, &keyring, &[a_linux, a_darwin, a_windows]).unwrap_err();
        match err {
            CrossOsQuorumError::Divergence(report) => {
                assert!(!report.input_diverged);
                assert!(report.output_diverged);
                assert_eq!(report.agreeing_builders.len(), 2);
                assert_eq!(report.disagreeing_builders.len(), 1);
                assert_eq!(report.disagreeing_os_families, vec![HostOsFamily::Windows]);
                assert_eq!(report.disagreeing_builders[0].builder_id, "b-windows");
                assert_eq!(report.disagreeing_builders[0].output_hamming_distance_bits, 1);
                assert_eq!(report.disagreeing_builders[0].input_hamming_distance_bits, 0);
            }
            other => panic!("expected CrossOsQuorumError::Divergence, got {other:?}"),
        }
    }
}
