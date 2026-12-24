#![forbid(unsafe_code)]
//! Layer 3 Unified Fleet CA Hyperstore plane (`mantle hyperstore`).
//!
//! Pure `#![no_std]` + `alloc` domain-separated key derivation, entry envelope
//! validation, and fail-closed Ed25519 multi-host quorum promotion verification
//! unifying `rust-rlib`, `nickel-eval`, `verus-z3`, and `lattice-memo` caches
//! under one Aspen CA Hyperstore with `staging -> N-of-N Ed25519 quorum -> trusted`
//! promotion.
//!
//! Performs zero filesystem, environment, clock, process, or network I/O.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;
use core::str::FromStr;

use data_encoding::HEXLOWER;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;

/// Schema identifier for unified CA Hyperstore entry envelopes.
pub const HYPERSTORE_ENTRY_SCHEMA: &str = "mantle.hyperstore-entry.v1";

/// Schema identifier for Ed25519 multi-host Hyperstore quorum certificates.
pub const HYPERSTORE_QUORUM_CERT_SCHEMA: &str = "mantle.hyperstore-quorum-cert.v1";

/// Domain-separation prefix for unified Hyperstore BLAKE3 key derivation.
pub const HYPERSTORE_KEY_DOMAIN: &str = "mantle.hyperstore.v1";

/// Domain-separation prefix for Ed25519 quorum promotion signatures.
pub const HYPERSTORE_QUORUM_SIGNING_DOMAIN: &str = "mantle.hyperstore-quorum.v1";

/// Minimum distinct-host quorum threshold permitted for trusted promotion.
pub const MIN_HYPERSTORE_QUORUM: usize = 2;

/// Maximum distinct-host quorum threshold or signature count accepted per certificate.
pub const MAX_HYPERSTORE_QUORUM: usize = 32;

/// Maximum byte length of a Hyperstore `input_key`.
pub const MAX_HYPERSTORE_INPUT_KEY_BYTES: usize = 1_024;

/// Maximum byte length of a Hyperstore host identifier.
pub const MAX_HYPERSTORE_HOST_BYTES: usize = 128;

const ED25519_KEY_BYTES: usize = 32;
const ED25519_KEY_HEX_CHARS: usize = 64;
const ED25519_SIG_BYTES: usize = 64;
const ED25519_SIG_HEX_CHARS: usize = 128;
const NUL_SEP: u8 = 0;

/// Unified CA Hyperstore artifact domain collapsing build, eval, proof, and memo caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HyperstoreDomain {
    #[serde(rename = "rust-rlib")]
    RustRlib,
    #[serde(rename = "nickel-eval")]
    NickelEval,
    #[serde(rename = "verus-z3")]
    VerusZ3,
    #[serde(rename = "lattice-memo")]
    LatticeMemo,
}

impl HyperstoreDomain {
    /// All supported unified Hyperstore cache domains in canonical order.
    pub const ALL: [Self; 4] = [Self::RustRlib, Self::NickelEval, Self::VerusZ3, Self::LatticeMemo];

    /// Canonical kebab-case domain identifier used in key derivation and wire envelopes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RustRlib => "rust-rlib",
            Self::NickelEval => "nickel-eval",
            Self::VerusZ3 => "verus-z3",
            Self::LatticeMemo => "lattice-memo",
        }
    }
}

impl fmt::Display for HyperstoreDomain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HyperstoreDomain {
    type Err = HyperstorePlaneError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "rust-rlib" => Ok(Self::RustRlib),
            "nickel-eval" => Ok(Self::NickelEval),
            "verus-z3" => Ok(Self::VerusZ3),
            "lattice-memo" => Ok(Self::LatticeMemo),
            other => Err(HyperstorePlaneError::InvalidDomain {
                value: other.to_string(),
            }),
        }
    }
}

/// Trust tier within the unified CA Hyperstore (`staging` -> Ed25519 quorum -> `trusted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HyperstoreTier {
    #[serde(rename = "staging")]
    Staging,
    #[serde(rename = "trusted")]
    Trusted,
}

impl HyperstoreTier {
    /// Canonical lowercase tier identifier used in key derivation and wire envelopes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::Trusted => "trusted",
        }
    }
}

impl fmt::Display for HyperstoreTier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HyperstoreTier {
    type Err = HyperstorePlaneError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "staging" => Ok(Self::Staging),
            "trusted" => Ok(Self::Trusted),
            other => Err(HyperstorePlaneError::InvalidTier {
                value: other.to_string(),
            }),
        }
    }
}

/// Single host's Ed25519 quorum attestation over a `(domain, input_key, payload_blake3)` tuple.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumHostSignature {
    pub host: String,
    pub verifying_key_hex: String,
    pub signature_hex: String,
}

/// Self-contained N-of-N distinct-host Ed25519 quorum promotion certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HyperstoreQuorumCertificate {
    pub schema: String,
    pub quorum_threshold: usize,
    pub distinct_hosts: Vec<String>,
    pub signatures: Vec<QuorumHostSignature>,
}

/// Universal Aspen CA Hyperstore metadata envelope stored under
/// `/v1/cas/eval-cache/<derived_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HyperstoreEntryEnvelope {
    pub schema: String,
    pub domain: HyperstoreDomain,
    pub tier: HyperstoreTier,
    pub input_key: String,
    pub derived_key: String,
    pub payload_blake3: String,
    pub payload_bytes: u64,
    pub producer_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quorum_attestation: Option<HyperstoreQuorumCertificate>,
}

/// Compile-time sealed witness proving that a `trusted` [`HyperstoreEntryEnvelope`]
/// passed strict schema, domain, `input_key`, `derived_key`, and N-of-N distinct-host
/// Ed25519 quorum verification.
///
/// All fields are strictly private; this type exposes no `pub fn new(...)`, implements
/// neither `Default` nor `serde::Deserialize`, and has no `#[cfg(test)]` bypass. It can
/// only be constructed inside this module by [`verify_trusted_envelope`].
///
/// # Security Invariant
/// External callers cannot construct, default-initialize, or deserialize a forged
/// trusted Hyperstore witness:
///
/// ```compile_fail
/// use crunch_rust_cache_core::hyperstore_plane::{
///     HYPERSTORE_ENTRY_SCHEMA, HyperstoreDomain, HyperstoreEntryEnvelope, HyperstoreTier,
///     VerifiedTrustedHyperstoreEnvelope,
/// };
/// let forged = HyperstoreEntryEnvelope {
///     schema: HYPERSTORE_ENTRY_SCHEMA.to_string(),
///     domain: HyperstoreDomain::RustRlib,
///     tier: HyperstoreTier::Trusted,
///     input_key: "crate-a".to_string(),
///     derived_key: "0".repeat(64),
///     payload_blake3: "1".repeat(64),
///     payload_bytes: 16,
///     producer_host: "aspen2".to_string(),
///     quorum_attestation: None,
/// };
/// let _witness = VerifiedTrustedHyperstoreEnvelope { envelope: forged };
/// ```
///
/// ```compile_fail
/// use crunch_rust_cache_core::hyperstore_plane::VerifiedTrustedHyperstoreEnvelope;
/// let _witness: VerifiedTrustedHyperstoreEnvelope = serde_json::from_str("{}").unwrap();
/// ```
///
/// ```compile_fail
/// use crunch_rust_cache_core::hyperstore_plane::VerifiedTrustedHyperstoreEnvelope;
/// let _witness = VerifiedTrustedHyperstoreEnvelope::default();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTrustedHyperstoreEnvelope {
    envelope: HyperstoreEntryEnvelope,
}

impl VerifiedTrustedHyperstoreEnvelope {
    /// Borrow the cryptographically verified `trusted` envelope.
    #[must_use]
    pub const fn envelope(&self) -> &HyperstoreEntryEnvelope {
        &self.envelope
    }

    /// Consume the witness and return the verified `trusted` [`HyperstoreEntryEnvelope`].
    #[must_use]
    pub fn into_envelope(self) -> HyperstoreEntryEnvelope {
        self.envelope
    }

    /// Borrow the verified 64-hex BLAKE3 digest of the entry payload.
    #[must_use]
    pub fn payload_blake3(&self) -> &str {
        &self.envelope.payload_blake3
    }

    /// Return the verified payload byte length.
    #[must_use]
    pub const fn payload_bytes(&self) -> u64 {
        self.envelope.payload_bytes
    }

    /// Borrow the verified 64-hex domain- and tier-separated derived key.
    #[must_use]
    pub fn derived_key(&self) -> &str {
        &self.envelope.derived_key
    }
}

/// Fail-closed validation and cryptographic verification errors for the Hyperstore plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperstorePlaneError {
    InvalidDomain {
        value: String,
    },
    InvalidTier {
        value: String,
    },
    UnsupportedSchema {
        field: &'static str,
        expected: &'static str,
        actual: String,
    },
    InvalidInputKey {
        detail: &'static str,
    },
    InvalidHost {
        field: &'static str,
        detail: &'static str,
    },
    InvalidBlake3Hex {
        field: &'static str,
        value: String,
    },
    InvalidHex {
        field: &'static str,
        expected_chars: usize,
        actual_len: usize,
    },
    InvalidQuorumThreshold {
        threshold: usize,
        min: usize,
        max: usize,
    },
    TooManySignatures {
        count: usize,
        max: usize,
    },
    DuplicateHost {
        host: String,
    },
    DuplicateVerifyingKey {
        verifying_key_hex: String,
    },
    InvalidVerifyingKey {
        host: String,
    },
    InvalidSignature {
        host: String,
    },
    DistinctHostsMismatch {
        detail: &'static str,
    },
    InsufficientQuorum {
        verified: usize,
        required: usize,
    },
    MissingQuorumCertificate,
    EnvelopeMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
}

impl HyperstorePlaneError {
    /// Stable machine-readable error code for structured diagnostics and JSON reports.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidDomain { .. } => "hyperstore-invalid-domain",
            Self::InvalidTier { .. } => "hyperstore-invalid-tier",
            Self::UnsupportedSchema { .. } => "hyperstore-unsupported-schema",
            Self::InvalidInputKey { .. } => "hyperstore-invalid-input-key",
            Self::InvalidHost { .. } => "hyperstore-invalid-host",
            Self::InvalidBlake3Hex { .. } => "hyperstore-invalid-blake3-hex",
            Self::InvalidHex { .. } => "hyperstore-invalid-hex",
            Self::InvalidQuorumThreshold { .. } => "hyperstore-invalid-quorum-threshold",
            Self::TooManySignatures { .. } => "hyperstore-too-many-signatures",
            Self::DuplicateHost { .. } => "hyperstore-duplicate-host",
            Self::DuplicateVerifyingKey { .. } => "hyperstore-duplicate-verifying-key",
            Self::InvalidVerifyingKey { .. } => "hyperstore-invalid-verifying-key",
            Self::InvalidSignature { .. } => "hyperstore-invalid-signature",
            Self::DistinctHostsMismatch { .. } => "hyperstore-distinct-hosts-mismatch",
            Self::InsufficientQuorum { .. } => "hyperstore-insufficient-quorum",
            Self::MissingQuorumCertificate => "hyperstore-missing-quorum-certificate",
            Self::EnvelopeMismatch { .. } => "hyperstore-envelope-mismatch",
        }
    }
}

impl fmt::Display for HyperstorePlaneError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDomain { value } => write!(formatter, "{}:{value}", self.code()),
            Self::InvalidTier { value } => write!(formatter, "{}:{value}", self.code()),
            Self::UnsupportedSchema {
                field,
                expected,
                actual,
            } => write!(formatter, "{}:{field}:expected={expected}:actual={actual}", self.code()),
            Self::InvalidInputKey { detail } => write!(formatter, "{}:{detail}", self.code()),
            Self::InvalidHost { field, detail } => write!(formatter, "{}:{field}:{detail}", self.code()),
            Self::InvalidBlake3Hex { field, value } => write!(formatter, "{}:{field}:{value}", self.code()),
            Self::InvalidHex {
                field,
                expected_chars,
                actual_len,
            } => write!(formatter, "{}:{field}:expected={expected_chars}:actual={actual_len}", self.code()),
            Self::InvalidQuorumThreshold { threshold, min, max } => {
                write!(formatter, "{}:{threshold} not in {min}..={max}", self.code())
            }
            Self::TooManySignatures { count, max } => write!(formatter, "{}:{count}>{max}", self.code()),
            Self::DuplicateHost { host } => write!(formatter, "{}:{host}", self.code()),
            Self::DuplicateVerifyingKey { verifying_key_hex } => {
                write!(formatter, "{}:{verifying_key_hex}", self.code())
            }
            Self::InvalidVerifyingKey { host } => write!(formatter, "{}:{host}", self.code()),
            Self::InvalidSignature { host } => write!(formatter, "{}:{host}", self.code()),
            Self::DistinctHostsMismatch { detail } => write!(formatter, "{}:{detail}", self.code()),
            Self::InsufficientQuorum { verified, required } => {
                write!(formatter, "{}:{verified}<{required}", self.code())
            }
            Self::MissingQuorumCertificate => formatter.write_str(self.code()),
            Self::EnvelopeMismatch {
                field,
                expected,
                actual,
            } => write!(formatter, "{}:{field}:expected={expected}:actual={actual}", self.code()),
        }
    }
}

impl Error for HyperstorePlaneError {}

/// Derive the canonical 64-hex domain- and tier-separated Hyperstore key:
/// `blake3("mantle.hyperstore.v1\0" || domain || "\0" || tier || "\0" || input_key)`.
#[must_use]
pub fn derive_hyperstore_key(domain: HyperstoreDomain, tier: HyperstoreTier, input_key: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(HYPERSTORE_KEY_DOMAIN.as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(domain.as_str().as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(tier.as_str().as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(input_key.as_bytes());
    let hex = hasher.finalize().to_hex().to_string();
    assert_eq!(hex.len(), BLAKE3_HEX_CHARS);
    assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    hex
}

/// Compute the canonical 32-byte BLAKE3 signing message for Ed25519 quorum attestations:
/// `blake3("mantle.hyperstore-quorum.v1\0" || domain || "\0" || input_key || "\0" ||
/// payload_blake3)`.
#[must_use]
pub fn derive_quorum_signing_digest(domain: HyperstoreDomain, input_key: &str, payload_blake3: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(HYPERSTORE_QUORUM_SIGNING_DOMAIN.as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(domain.as_str().as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(input_key.as_bytes());
    hasher.update(&[NUL_SEP]);
    hasher.update(payload_blake3.as_bytes());
    let digest = *hasher.finalize().as_bytes();
    assert_eq!(digest.len(), ED25519_KEY_BYTES);
    digest
}

/// Create a cryptographically signed [`QuorumHostSignature`] for `host` over
/// `blake3("mantle.hyperstore-quorum.v1\0" || domain || "\0" || input_key || "\0" ||
/// payload_blake3)`.
pub fn sign_quorum_host_attestation(
    domain: HyperstoreDomain,
    input_key: &str,
    payload_blake3: &str,
    host: &str,
    signing_key_seed: &[u8; 32],
) -> Result<QuorumHostSignature, HyperstorePlaneError> {
    validate_input_key(input_key)?;
    validate_blake3_hex(payload_blake3, "payload_blake3")?;
    validate_host(host, "host")?;

    let signing_key = SigningKey::from_bytes(signing_key_seed);
    let verifying_key = signing_key.verifying_key();
    let digest = derive_quorum_signing_digest(domain, input_key, payload_blake3);
    let signature = signing_key.sign(&digest);

    let verifying_key_hex = HEXLOWER.encode(verifying_key.as_bytes());
    let signature_hex = HEXLOWER.encode(&signature.to_bytes());
    assert_eq!(verifying_key_hex.len(), ED25519_KEY_HEX_CHARS);
    assert_eq!(signature_hex.len(), ED25519_SIG_HEX_CHARS);

    Ok(QuorumHostSignature {
        host: host.to_string(),
        verifying_key_hex,
        signature_hex,
    })
}

/// Assemble and fail-closed verify a canonical [`HyperstoreQuorumCertificate`] from host
/// signatures.
pub fn build_quorum_certificate(
    domain: HyperstoreDomain,
    input_key: &str,
    payload_blake3: &str,
    mut signatures: Vec<QuorumHostSignature>,
    min_quorum: usize,
) -> Result<HyperstoreQuorumCertificate, HyperstorePlaneError> {
    validate_quorum_threshold(min_quorum)?;
    signatures.sort();
    let distinct_hosts: Vec<String> = signatures.iter().map(|sig| sig.host.clone()).collect();
    let cert = HyperstoreQuorumCertificate {
        schema: HYPERSTORE_QUORUM_CERT_SCHEMA.to_string(),
        quorum_threshold: min_quorum,
        distinct_hosts,
        signatures,
    };
    verify_quorum_promotion(&cert, domain, input_key, payload_blake3, min_quorum)?;
    assert!(cert.distinct_hosts.len() >= min_quorum);
    Ok(cert)
}

/// Pure fail-closed verifier for `staging -> trusted` Ed25519 quorum promotion certificates.
///
/// Enforces:
/// - `min_quorum >= 2` and `cert.quorum_threshold >= min_quorum`,
/// - valid schema, `input_key`, and 64-hex `payload_blake3`,
/// - zero duplicate hosts and zero duplicate Ed25519 verifying keys,
/// - strict Ed25519 signature verification (`verify_strict`) for EVERY signature over
///   `blake3("mantle.hyperstore-quorum.v1\0" || domain || "\0" || input_key || "\0" ||
///   payload_blake3)`,
/// - exact 1-to-1 equality between `cert.distinct_hosts` and the set of verified signing hosts,
/// - `distinct_hosts.len() >= max(min_quorum, cert.quorum_threshold)`.
pub fn verify_quorum_promotion(
    cert: &HyperstoreQuorumCertificate,
    domain: HyperstoreDomain,
    input_key: &str,
    payload_blake3: &str,
    min_quorum: usize,
) -> Result<(), HyperstorePlaneError> {
    validate_quorum_threshold(min_quorum)?;
    validate_quorum_threshold(cert.quorum_threshold)?;
    if cert.quorum_threshold < min_quorum {
        return Err(HyperstorePlaneError::InvalidQuorumThreshold {
            threshold: cert.quorum_threshold,
            min: min_quorum,
            max: MAX_HYPERSTORE_QUORUM,
        });
    }
    if cert.schema != HYPERSTORE_QUORUM_CERT_SCHEMA {
        return Err(HyperstorePlaneError::UnsupportedSchema {
            field: "cert.schema",
            expected: HYPERSTORE_QUORUM_CERT_SCHEMA,
            actual: cert.schema.clone(),
        });
    }
    validate_input_key(input_key)?;
    validate_blake3_hex(payload_blake3, "payload_blake3")?;
    if cert.signatures.len() > MAX_HYPERSTORE_QUORUM {
        return Err(HyperstorePlaneError::TooManySignatures {
            count: cert.signatures.len(),
            max: MAX_HYPERSTORE_QUORUM,
        });
    }
    if cert.distinct_hosts.len() > MAX_HYPERSTORE_QUORUM {
        return Err(HyperstorePlaneError::TooManySignatures {
            count: cert.distinct_hosts.len(),
            max: MAX_HYPERSTORE_QUORUM,
        });
    }

    let digest = derive_quorum_signing_digest(domain, input_key, payload_blake3);
    let verified_hosts = verify_signature_set(&cert.signatures, &digest)?;
    validate_distinct_hosts_match(&cert.distinct_hosts, &verified_hosts)?;

    let required = min_quorum.max(cert.quorum_threshold);
    if verified_hosts.len() < required {
        return Err(HyperstorePlaneError::InsufficientQuorum {
            verified: verified_hosts.len(),
            required,
        });
    }

    assert!(verified_hosts.len() >= min_quorum);
    assert_eq!(cert.distinct_hosts.len(), verified_hosts.len());
    Ok(())
}

/// Construct a validated `staging` [`HyperstoreEntryEnvelope`] with `quorum_attestation = None`.
pub fn build_staging_envelope(
    domain: HyperstoreDomain,
    input_key: &str,
    payload_blake3: &str,
    payload_bytes: u64,
    producer_host: &str,
) -> Result<HyperstoreEntryEnvelope, HyperstorePlaneError> {
    validate_input_key(input_key)?;
    validate_blake3_hex(payload_blake3, "payload_blake3")?;
    validate_host(producer_host, "producer_host")?;
    let derived_key = derive_hyperstore_key(domain, HyperstoreTier::Staging, input_key);
    let envelope = HyperstoreEntryEnvelope {
        schema: HYPERSTORE_ENTRY_SCHEMA.to_string(),
        domain,
        tier: HyperstoreTier::Staging,
        input_key: input_key.to_string(),
        derived_key,
        payload_blake3: payload_blake3.to_string(),
        payload_bytes,
        producer_host: producer_host.to_string(),
        quorum_attestation: None,
    };
    validate_hyperstore_envelope(&envelope, domain, HyperstoreTier::Staging, input_key, MIN_HYPERSTORE_QUORUM)?;
    assert_eq!(envelope.tier, HyperstoreTier::Staging);
    Ok(envelope)
}

/// Construct a validated `trusted` [`HyperstoreEntryEnvelope`] after cryptographically verifying
/// `cert` fail-closed against `(domain, input_key, payload_blake3)` and `min_quorum`.
pub fn build_trusted_envelope(
    domain: HyperstoreDomain,
    input_key: &str,
    payload_blake3: &str,
    payload_bytes: u64,
    producer_host: &str,
    cert: HyperstoreQuorumCertificate,
    min_quorum: usize,
) -> Result<HyperstoreEntryEnvelope, HyperstorePlaneError> {
    validate_input_key(input_key)?;
    validate_blake3_hex(payload_blake3, "payload_blake3")?;
    validate_host(producer_host, "producer_host")?;
    verify_quorum_promotion(&cert, domain, input_key, payload_blake3, min_quorum)?;
    let derived_key = derive_hyperstore_key(domain, HyperstoreTier::Trusted, input_key);
    let envelope = HyperstoreEntryEnvelope {
        schema: HYPERSTORE_ENTRY_SCHEMA.to_string(),
        domain,
        tier: HyperstoreTier::Trusted,
        input_key: input_key.to_string(),
        derived_key,
        payload_blake3: payload_blake3.to_string(),
        payload_bytes,
        producer_host: producer_host.to_string(),
        quorum_attestation: Some(cert),
    };
    validate_hyperstore_envelope(&envelope, domain, HyperstoreTier::Trusted, input_key, min_quorum)?;
    assert_eq!(envelope.tier, HyperstoreTier::Trusted);
    Ok(envelope)
}

/// Strictly validate a [`HyperstoreEntryEnvelope`] against expected `(domain, tier, input_key)`
/// and enforce cryptographic quorum verification for `HyperstoreTier::Trusted`.
pub fn validate_hyperstore_envelope(
    envelope: &HyperstoreEntryEnvelope,
    expected_domain: HyperstoreDomain,
    expected_tier: HyperstoreTier,
    expected_input_key: &str,
    min_quorum: usize,
) -> Result<(), HyperstorePlaneError> {
    if envelope.schema != HYPERSTORE_ENTRY_SCHEMA {
        return Err(HyperstorePlaneError::UnsupportedSchema {
            field: "envelope.schema",
            expected: HYPERSTORE_ENTRY_SCHEMA,
            actual: envelope.schema.clone(),
        });
    }
    validate_input_key(expected_input_key)?;
    validate_input_key(&envelope.input_key)?;
    validate_blake3_hex(&envelope.payload_blake3, "envelope.payload_blake3")?;
    validate_host(&envelope.producer_host, "envelope.producer_host")?;

    if envelope.domain != expected_domain {
        return Err(HyperstorePlaneError::EnvelopeMismatch {
            field: "domain",
            expected: expected_domain.as_str().to_string(),
            actual: envelope.domain.as_str().to_string(),
        });
    }
    if envelope.tier != expected_tier {
        return Err(HyperstorePlaneError::EnvelopeMismatch {
            field: "tier",
            expected: expected_tier.as_str().to_string(),
            actual: envelope.tier.as_str().to_string(),
        });
    }
    if envelope.input_key != expected_input_key {
        return Err(HyperstorePlaneError::EnvelopeMismatch {
            field: "input_key",
            expected: expected_input_key.to_string(),
            actual: envelope.input_key.clone(),
        });
    }
    let expected_derived = derive_hyperstore_key(expected_domain, expected_tier, expected_input_key);
    if envelope.derived_key != expected_derived {
        return Err(HyperstorePlaneError::EnvelopeMismatch {
            field: "derived_key",
            expected: expected_derived,
            actual: envelope.derived_key.clone(),
        });
    }

    match envelope.tier {
        HyperstoreTier::Trusted => {
            let Some(ref cert) = envelope.quorum_attestation else {
                return Err(HyperstorePlaneError::MissingQuorumCertificate);
            };
            verify_quorum_promotion(cert, envelope.domain, &envelope.input_key, &envelope.payload_blake3, min_quorum)?;
        }
        HyperstoreTier::Staging => {
            if let Some(ref cert) = envelope.quorum_attestation {
                verify_quorum_promotion(
                    cert,
                    envelope.domain,
                    &envelope.input_key,
                    &envelope.payload_blake3,
                    min_quorum,
                )?;
            }
        }
    }

    assert_eq!(envelope.derived_key.len(), BLAKE3_HEX_CHARS);
    assert_eq!(envelope.domain, expected_domain);
    Ok(())
}

/// Strictly verify a `trusted` [`HyperstoreEntryEnvelope`] against `(expected_domain,
/// expected_input_key, min_quorum)` and seal it inside an unforgeable
/// [`VerifiedTrustedHyperstoreEnvelope`] witness.
///
/// Fails closed if the envelope is not `HyperstoreTier::Trusted`, lacks a valid
/// N-of-N distinct-host Ed25519 quorum certificate, or fails any schema/key/signature check.
pub fn verify_trusted_envelope(
    envelope: HyperstoreEntryEnvelope,
    expected_domain: HyperstoreDomain,
    expected_input_key: &str,
    min_quorum: usize,
) -> Result<VerifiedTrustedHyperstoreEnvelope, HyperstorePlaneError> {
    validate_hyperstore_envelope(&envelope, expected_domain, HyperstoreTier::Trusted, expected_input_key, min_quorum)?;
    assert_eq!(envelope.tier, HyperstoreTier::Trusted);
    assert!(envelope.quorum_attestation.is_some());
    Ok(VerifiedTrustedHyperstoreEnvelope { envelope })
}

fn verify_signature_set(
    signatures: &[QuorumHostSignature],
    digest: &[u8; 32],
) -> Result<BTreeSet<String>, HyperstorePlaneError> {
    let mut verified_hosts = BTreeSet::new();
    let mut seen_verifying_keys = BTreeSet::new();

    for entry in signatures {
        validate_host(&entry.host, "signatures.host")?;
        let verifying_key = parse_verifying_key(&entry.verifying_key_hex, &entry.host)?;
        let signature = parse_signature(&entry.signature_hex)?;

        if !verified_hosts.insert(entry.host.clone()) {
            return Err(HyperstorePlaneError::DuplicateHost {
                host: entry.host.clone(),
            });
        }
        if !seen_verifying_keys.insert(entry.verifying_key_hex.clone()) {
            return Err(HyperstorePlaneError::DuplicateVerifyingKey {
                verifying_key_hex: entry.verifying_key_hex.clone(),
            });
        }
        verifying_key
            .verify_strict(digest, &signature)
            .map_err(|_| HyperstorePlaneError::InvalidSignature {
                host: entry.host.clone(),
            })?;
    }

    assert_eq!(verified_hosts.len(), seen_verifying_keys.len());
    assert_eq!(verified_hosts.len(), signatures.len());
    Ok(verified_hosts)
}

fn validate_distinct_hosts_match(
    declared_hosts: &[String],
    verified_hosts: &BTreeSet<String>,
) -> Result<(), HyperstorePlaneError> {
    let mut declared_set = BTreeSet::new();
    for host in declared_hosts {
        validate_host(host, "distinct_hosts")?;
        if !declared_set.insert(host.clone()) {
            return Err(HyperstorePlaneError::DuplicateHost { host: host.clone() });
        }
    }
    if declared_set != *verified_hosts {
        return Err(HyperstorePlaneError::DistinctHostsMismatch {
            detail: "distinct-hosts-must-match-verified-signatures",
        });
    }
    assert_eq!(declared_set.len(), verified_hosts.len());
    Ok(())
}

fn validate_quorum_threshold(threshold: usize) -> Result<(), HyperstorePlaneError> {
    if !(MIN_HYPERSTORE_QUORUM..=MAX_HYPERSTORE_QUORUM).contains(&threshold) {
        return Err(HyperstorePlaneError::InvalidQuorumThreshold {
            threshold,
            min: MIN_HYPERSTORE_QUORUM,
            max: MAX_HYPERSTORE_QUORUM,
        });
    }
    Ok(())
}

fn validate_input_key(value: &str) -> Result<(), HyperstorePlaneError> {
    if value.is_empty() {
        return Err(HyperstorePlaneError::InvalidInputKey { detail: "empty" });
    }
    if value.len() > MAX_HYPERSTORE_INPUT_KEY_BYTES {
        return Err(HyperstorePlaneError::InvalidInputKey {
            detail: "exceeds-max-bytes",
        });
    }
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(HyperstorePlaneError::InvalidInputKey {
            detail: "disallowed-control-character",
        });
    }
    Ok(())
}

fn validate_host(value: &str, field: &'static str) -> Result<(), HyperstorePlaneError> {
    if value.is_empty() {
        return Err(HyperstorePlaneError::InvalidHost { field, detail: "empty" });
    }
    if value.len() > MAX_HYPERSTORE_HOST_BYTES {
        return Err(HyperstorePlaneError::InvalidHost {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if value.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(HyperstorePlaneError::InvalidHost {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

fn validate_blake3_hex(value: &str, field: &'static str) -> Result<(), HyperstorePlaneError> {
    let is_valid = value.len() == BLAKE3_HEX_CHARS
        && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_valid {
        return Err(HyperstorePlaneError::InvalidBlake3Hex {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn parse_verifying_key(raw_hex: &str, host: &str) -> Result<VerifyingKey, HyperstorePlaneError> {
    let bytes = decode_fixed_hex::<ED25519_KEY_BYTES>(raw_hex, "verifying_key_hex", ED25519_KEY_HEX_CHARS)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| HyperstorePlaneError::InvalidVerifyingKey { host: host.to_string() })
}

fn parse_signature(raw_hex: &str) -> Result<Signature, HyperstorePlaneError> {
    let bytes = decode_fixed_hex::<ED25519_SIG_BYTES>(raw_hex, "signature_hex", ED25519_SIG_HEX_CHARS)?;
    Ok(Signature::from_bytes(&bytes))
}

fn decode_fixed_hex<const N: usize>(
    raw_hex: &str,
    field: &'static str,
    expected_chars: usize,
) -> Result<[u8; N], HyperstorePlaneError> {
    let is_lower_hex = raw_hex.len() == expected_chars
        && raw_hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_lower_hex {
        return Err(HyperstorePlaneError::InvalidHex {
            field,
            expected_chars,
            actual_len: raw_hex.len(),
        });
    }
    let decoded = HEXLOWER.decode(raw_hex.as_bytes()).map_err(|_| HyperstorePlaneError::InvalidHex {
        field,
        expected_chars,
        actual_len: raw_hex.len(),
    })?;
    let mut out = [0_u8; N];
    if decoded.len() != N {
        return Err(HyperstorePlaneError::InvalidHex {
            field,
            expected_chars,
            actual_len: raw_hex.len(),
        });
    }
    out.copy_from_slice(&decoded);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeSet;
    use alloc::vec;

    use super::*;

    fn sample_payload_digest() -> String {
        blake3::hash(b"mantle-layer3-hyperstore-sample-payload").to_hex().to_string()
    }

    #[test]
    fn domain_and_tier_roundtrip_and_serde() {
        for (domain, expected) in [
            (HyperstoreDomain::RustRlib, "rust-rlib"),
            (HyperstoreDomain::NickelEval, "nickel-eval"),
            (HyperstoreDomain::VerusZ3, "verus-z3"),
            (HyperstoreDomain::LatticeMemo, "lattice-memo"),
        ] {
            assert_eq!(domain.as_str(), expected);
            assert_eq!(HyperstoreDomain::from_str(expected).unwrap(), domain);
            let encoded = serde_json::to_string(&domain).unwrap();
            assert_eq!(encoded, alloc::format!("\"{expected}\""));
            let decoded: HyperstoreDomain = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, domain);
        }

        for (tier, expected) in [
            (HyperstoreTier::Staging, "staging"),
            (HyperstoreTier::Trusted, "trusted"),
        ] {
            assert_eq!(tier.as_str(), expected);
            assert_eq!(HyperstoreTier::from_str(expected).unwrap(), tier);
            let encoded = serde_json::to_string(&tier).unwrap();
            assert_eq!(encoded, alloc::format!("\"{expected}\""));
            let decoded: HyperstoreTier = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, tier);
        }

        assert!(HyperstoreDomain::from_str("unknown").is_err());
        assert!(HyperstoreTier::from_str("production").is_err());
    }

    #[test]
    fn derive_hyperstore_key_matches_exact_canonical_formula_and_separates_domains_and_tiers() {
        let input_key = "crate:mantle-core:v1";
        let expected_manual =
            blake3::hash(b"mantle.hyperstore.v1\0rust-rlib\0staging\0crate:mantle-core:v1").to_hex().to_string();
        assert_eq!(
            derive_hyperstore_key(HyperstoreDomain::RustRlib, HyperstoreTier::Staging, input_key),
            expected_manual
        );

        let mut keys = BTreeSet::new();
        for domain in HyperstoreDomain::ALL {
            for tier in [HyperstoreTier::Staging, HyperstoreTier::Trusted] {
                let key = derive_hyperstore_key(domain, tier, input_key);
                assert_eq!(key.len(), 64);
                assert!(keys.insert(key), "collision across (domain, tier) pairs");
            }
        }
        assert_eq!(keys.len(), 8);
    }

    #[test]
    fn two_of_two_distinct_host_quorum_promotion_verifies() {
        let digest = sample_payload_digest();
        let sig_a = sign_quorum_host_attestation(
            HyperstoreDomain::VerusZ3,
            "proof:hyperstore_plane:v1",
            &digest,
            "aspen1",
            &[0x11; 32],
        )
        .expect("sign host a");
        let sig_b = sign_quorum_host_attestation(
            HyperstoreDomain::VerusZ3,
            "proof:hyperstore_plane:v1",
            &digest,
            "aspen2",
            &[0x22; 32],
        )
        .expect("sign host b");

        let cert = build_quorum_certificate(
            HyperstoreDomain::VerusZ3,
            "proof:hyperstore_plane:v1",
            &digest,
            vec![sig_b, sig_a],
            2,
        )
        .expect("2-of-2 cert must verify");
        assert_eq!(cert.schema, HYPERSTORE_QUORUM_CERT_SCHEMA);
        assert_eq!(cert.distinct_hosts, vec!["aspen1".to_string(), "aspen2".to_string()]);

        let envelope = build_trusted_envelope(
            HyperstoreDomain::VerusZ3,
            "proof:hyperstore_plane:v1",
            &digest,
            4096,
            "aspen1",
            cert,
            2,
        )
        .expect("trusted envelope must build");
        validate_hyperstore_envelope(
            &envelope,
            HyperstoreDomain::VerusZ3,
            HyperstoreTier::Trusted,
            "proof:hyperstore_plane:v1",
            2,
        )
        .expect("trusted envelope must validate");
    }

    #[test]
    fn rejects_single_host_duplicate_host_duplicate_key_tampered_sig_and_mismatched_digest() {
        let digest = sample_payload_digest();
        let key = "eval:mantle.ncl:main";

        let sig_a =
            sign_quorum_host_attestation(HyperstoreDomain::NickelEval, key, &digest, "aspen1", &[0x31; 32]).unwrap();
        let sig_b =
            sign_quorum_host_attestation(HyperstoreDomain::NickelEval, key, &digest, "aspen2", &[0x32; 32]).unwrap();

        // 1. Single-host rejected.
        let single_err =
            build_quorum_certificate(HyperstoreDomain::NickelEval, key, &digest, vec![sig_a.clone()], 2).unwrap_err();
        assert_eq!(single_err.code(), "hyperstore-insufficient-quorum");

        // 2. Duplicate host name (even with different keys) rejected.
        let sig_a_other_key =
            sign_quorum_host_attestation(HyperstoreDomain::NickelEval, key, &digest, "aspen1", &[0x33; 32]).unwrap();
        let dup_host_err = build_quorum_certificate(
            HyperstoreDomain::NickelEval,
            key,
            &digest,
            vec![sig_a.clone(), sig_a_other_key],
            2,
        )
        .unwrap_err();
        assert_eq!(dup_host_err.code(), "hyperstore-duplicate-host");

        // 3. Duplicate verifying key under two host names rejected.
        let sig_spoof_host =
            sign_quorum_host_attestation(HyperstoreDomain::NickelEval, key, &digest, "aspen2", &[0x31; 32]).unwrap();
        let dup_key_err = build_quorum_certificate(
            HyperstoreDomain::NickelEval,
            key,
            &digest,
            vec![sig_a.clone(), sig_spoof_host],
            2,
        )
        .unwrap_err();
        assert_eq!(dup_key_err.code(), "hyperstore-duplicate-verifying-key");

        // 4. Tampered signature rejected.
        let mut tampered_sig = sig_b.clone();
        let flipped = if tampered_sig.signature_hex.starts_with('0') {
            "1"
        } else {
            "0"
        };
        tampered_sig.signature_hex.replace_range(0..1, flipped);
        let tampered_err =
            build_quorum_certificate(HyperstoreDomain::NickelEval, key, &digest, vec![sig_a.clone(), tampered_sig], 2)
                .unwrap_err();
        assert_eq!(tampered_err.code(), "hyperstore-invalid-signature");

        // 5. Valid cert fails verification against mismatched payload digest or different domain.
        let valid_cert =
            build_quorum_certificate(HyperstoreDomain::NickelEval, key, &digest, vec![sig_a, sig_b], 2).unwrap();
        let wrong_digest = blake3::hash(b"tampered-payload").to_hex().to_string();
        let digest_err =
            verify_quorum_promotion(&valid_cert, HyperstoreDomain::NickelEval, key, &wrong_digest, 2).unwrap_err();
        assert_eq!(digest_err.code(), "hyperstore-invalid-signature");

        let cross_domain_err =
            verify_quorum_promotion(&valid_cert, HyperstoreDomain::LatticeMemo, key, &digest, 2).unwrap_err();
        assert_eq!(cross_domain_err.code(), "hyperstore-invalid-signature");

        // 6. Trusted envelope without quorum certificate rejected fail-closed.
        let forged_trusted = HyperstoreEntryEnvelope {
            schema: HYPERSTORE_ENTRY_SCHEMA.to_string(),
            domain: HyperstoreDomain::NickelEval,
            tier: HyperstoreTier::Trusted,
            input_key: key.to_string(),
            derived_key: derive_hyperstore_key(HyperstoreDomain::NickelEval, HyperstoreTier::Trusted, key),
            payload_blake3: digest,
            payload_bytes: 123,
            producer_host: "aspen1".to_string(),
            quorum_attestation: None,
        };
        let missing_cert_err = validate_hyperstore_envelope(
            &forged_trusted,
            HyperstoreDomain::NickelEval,
            HyperstoreTier::Trusted,
            key,
            2,
        )
        .unwrap_err();
        assert_eq!(missing_cert_err.code(), "hyperstore-missing-quorum-certificate");

        // 7. Threshold < 2 bypass attempt rejected.
        let threshold_err =
            verify_quorum_promotion(&valid_cert, HyperstoreDomain::NickelEval, key, &sample_payload_digest(), 1)
                .unwrap_err();
        assert_eq!(threshold_err.code(), "hyperstore-invalid-quorum-threshold");
    }

    #[test]
    fn verify_trusted_envelope_seals_verified_witness_and_rejects_unverified() {
        let digest = sample_payload_digest();
        let key = "crate:mantle-sealed-witness";
        let sig_a =
            sign_quorum_host_attestation(HyperstoreDomain::RustRlib, key, &digest, "aspen1", &[0x41; 32]).unwrap();
        let sig_b =
            sign_quorum_host_attestation(HyperstoreDomain::RustRlib, key, &digest, "aspen2", &[0x42; 32]).unwrap();
        let cert = build_quorum_certificate(HyperstoreDomain::RustRlib, key, &digest, vec![sig_a, sig_b], 2).unwrap();

        let trusted = build_trusted_envelope(HyperstoreDomain::RustRlib, key, &digest, 512, "aspen1", cert, 2).unwrap();
        let witness = verify_trusted_envelope(trusted.clone(), HyperstoreDomain::RustRlib, key, 2).unwrap();
        assert_eq!(witness.envelope(), &trusted);
        assert_eq!(witness.payload_blake3(), digest);
        assert_eq!(witness.payload_bytes(), 512);
        assert_eq!(witness.derived_key(), trusted.derived_key);
        assert_eq!(witness.into_envelope(), trusted);

        // Staging envelope cannot be sealed as trusted.
        let staging = build_staging_envelope(HyperstoreDomain::RustRlib, key, &digest, 512, "aspen1").unwrap();
        let staging_err = verify_trusted_envelope(staging, HyperstoreDomain::RustRlib, key, 2).unwrap_err();
        assert_eq!(staging_err.code(), "hyperstore-envelope-mismatch");

        // Trusted envelope stripped of quorum certificate fails closed.
        let mut stripped = trusted;
        stripped.quorum_attestation = None;
        let stripped_err = verify_trusted_envelope(stripped, HyperstoreDomain::RustRlib, key, 2).unwrap_err();
        assert_eq!(stripped_err.code(), "hyperstore-missing-quorum-certificate");
    }
}
