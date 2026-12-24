//! Pure monotonic, fence-checked 32-byte BLAKE3 CA control-plane root pointers.
//!
//! Replaces host-local mutable SQLite/`redb` control-plane silos with immutable
//! content-addressed root-pointer envelopes stored in Aspen CAS
//! (`/v1/cas/objects/<envelope_digest>`) and indexed by deterministic slot keys
//! (`/v1/cas/abi-meta/<slot_key>.json`).
//!
//! This module performs no filesystem, environment, clock, or network I/O.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::cas_http::CasKeyedNamespace;
use crate::rising_tide::validate_hex_digest_64;

/// Canonical schema identifier for a CA root pointer envelope.
pub const CA_ROOT_POINTER_SCHEMA: &str = "mantle.ca-root-pointer.v1";

/// Domain-separation prefix used when deriving deterministic CAS slot keys.
pub const CA_ROOT_SLOT_DOMAIN: &[u8] = b"mantle.ca-root-slot.v1\0";

/// Maximum length in bytes of a validated [`RootName`].
pub const MAX_ROOT_NAME_BYTES: u64 = 64;

/// Maximum length in bytes of a validated host identifier in [`CaRootPointer`].
pub const MAX_ROOT_HOST_BYTES: u64 = 253;

/// Maximum number of candidate pointers accepted by [`select_converged_root`].
pub const MAX_CONVERGENCE_CANDIDATES: u64 = 256;

/// Maximum JSON size in bytes for a single serialized [`CaRootPointer`].
pub const MAX_ROOT_POINTER_JSON_BYTES: u64 = 16_384;

/// Strict fail-closed error type for CA root validation, advancement, and convergence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaRootError {
    InvalidRootName(String),
    InvalidSchema(String),
    InvalidGeneration(u64),
    InvalidBlake3Hex {
        field: &'static str,
        value: String,
    },
    InvalidHost(String),
    DigestMismatch {
        expected: String,
        actual: String,
    },
    GenerationNotMonotonic {
        current: u64,
        candidate: u64,
    },
    GenerationOverflow {
        current: u64,
    },
    PrevDigestMismatch {
        expected: Option<String>,
        actual: Option<String>,
    },
    FenceRegression {
        current: u64,
        candidate: u64,
    },
    RootNameMismatch {
        current: String,
        candidate: String,
    },
    SplitBrainConflict {
        name: String,
        generation: u64,
        kiln_fence: u64,
        root_a: String,
        root_b: String,
    },
    CandidateBoundExceeded {
        count: u64,
        max: u64,
    },
    MixedRootNames {
        expected: String,
        found: String,
    },
    PayloadTooLarge {
        size_bytes: u64,
        max_bytes: u64,
    },
    InvalidJson(String),
}

impl fmt::Display for CaRootError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRootName(raw) => write!(formatter, "ca-root-invalid-name:{raw}"),
            Self::InvalidSchema(schema) => write!(formatter, "ca-root-invalid-schema:{schema}"),
            Self::InvalidGeneration(gen_num) => write!(formatter, "ca-root-invalid-generation:{gen_num}"),
            Self::InvalidBlake3Hex { field, value } => {
                write!(formatter, "ca-root-invalid-blake3-hex:{field}:{value}")
            }
            Self::InvalidHost(host) => write!(formatter, "ca-root-invalid-host:{host}"),
            Self::DigestMismatch { expected, actual } => {
                write!(formatter, "ca-root-digest-mismatch:expected={expected}:actual={actual}")
            }
            Self::GenerationNotMonotonic { current, candidate } => {
                write!(formatter, "ca-root-generation-not-monotonic:current={current}:candidate={candidate}")
            }
            Self::GenerationOverflow { current } => {
                write!(formatter, "ca-root-generation-overflow:current={current}")
            }
            Self::PrevDigestMismatch { expected, actual } => {
                write!(formatter, "ca-root-prev-digest-mismatch:expected={expected:?}:actual={actual:?}")
            }
            Self::FenceRegression { current, candidate } => {
                write!(formatter, "ca-root-fence-regression:current={current}:candidate={candidate}")
            }
            Self::RootNameMismatch { current, candidate } => {
                write!(formatter, "ca-root-name-mismatch:current={current}:candidate={candidate}")
            }
            Self::SplitBrainConflict {
                name,
                generation,
                kiln_fence,
                root_a,
                root_b,
            } => {
                write!(
                    formatter,
                    "ca-root-split-brain-conflict:name={name}:generation={generation}:kiln_fence={kiln_fence}:root_a={root_a}:root_b={root_b}"
                )
            }
            Self::CandidateBoundExceeded { count, max } => {
                write!(formatter, "ca-root-candidate-bound-exceeded:{count}>{max}")
            }
            Self::MixedRootNames { expected, found } => {
                write!(formatter, "ca-root-mixed-names:expected={expected}:found={found}")
            }
            Self::PayloadTooLarge { size_bytes, max_bytes } => {
                write!(formatter, "ca-root-payload-too-large:{size_bytes}>{max_bytes}")
            }
            Self::InvalidJson(detail) => write!(formatter, "ca-root-invalid-json:{detail}"),
        }
    }
}

impl std::error::Error for CaRootError {}

/// Validated CA control-plane root name matching `[a-z0-9][a-z0-9._-]{0,63}`
/// with explicit rejection of traversal (`..`), whitespace, NUL, and separators.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RootName(String);

impl RootName {
    /// Parse and strictly validate a CA root name.
    pub fn parse(raw: &str) -> Result<Self, CaRootError> {
        let bytes = raw.as_bytes();
        let max_len = usize::try_from(MAX_ROOT_NAME_BYTES).unwrap_or(64);
        if bytes.is_empty() || bytes.len() > max_len {
            return Err(CaRootError::InvalidRootName(raw.to_string()));
        }
        let first_byte = bytes[0];
        let is_valid_first = first_byte.is_ascii_lowercase() || first_byte.is_ascii_digit();
        if !is_valid_first {
            return Err(CaRootError::InvalidRootName(raw.to_string()));
        }
        if !bytes.iter().all(|byte| is_allowed_root_name_byte(*byte)) {
            return Err(CaRootError::InvalidRootName(raw.to_string()));
        }
        if raw.contains("..") {
            return Err(CaRootError::InvalidRootName(raw.to_string()));
        }
        assert!(!raw.is_empty());
        assert!(raw.len() <= max_len);
        Ok(Self(raw.to_string()))
    }

    /// Return the validated root name string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        assert!(!self.0.is_empty());
        assert!(self.0.len() <= usize::try_from(MAX_ROOT_NAME_BYTES).unwrap_or(64));
        &self.0
    }
}

impl AsRef<str> for RootName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for RootName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for RootName {
    type Err = CaRootError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for RootName {
    type Error = CaRootError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<RootName> for String {
    fn from(name: RootName) -> Self {
        name.0
    }
}

/// Derive the deterministic 64-character lowercase BLAKE3 slot key for a [`RootName`]:
/// `blake3("mantle.ca-root-slot.v1\0" || name)`.
#[must_use]
pub fn derive_root_slot_key(name: &RootName) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CA_ROOT_SLOT_DOMAIN);
    hasher.update(name.as_str().as_bytes());
    let hex = hasher.finalize().to_hex().to_string();
    assert_eq!(hex.len(), BLAKE3_HEX_CHARS);
    assert!(validate_hex_digest_64(hex.as_bytes()));
    hex
}

/// Return the canonical Aspen CAS HTTP path `/v1/cas/abi-meta/<slot_key>.json`
/// for storing a [`RootName`]'s mutable pointer slot.
#[must_use]
pub fn root_slot_http_path(name: &RootName) -> String {
    let slot_key = derive_root_slot_key(name);
    let path = CasKeyedNamespace::AbiMeta.canonical_path(&slot_key);
    assert!(path.starts_with("/v1/cas/abi-meta/"));
    assert!(path.ends_with(".json"));
    path
}

/// Canonical payload hashed to produce [`CaRootPointer::envelope_digest`] and stored
/// immutably at `/v1/cas/objects/<envelope_digest>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaRootEnvelopePayload {
    pub schema: String,
    pub name: String,
    pub generation: u64,
    pub root_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_envelope_digest: Option<String>,
    pub kiln_fence: u64,
    pub host: String,
    pub timestamp_ms: u64,
}

/// Replicated, monotonic, fence-checked 32-byte BLAKE3 CA control-plane root pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaRootPointer {
    pub schema: String,
    pub name: String,
    pub generation: u64,
    pub root_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_envelope_digest: Option<String>,
    pub kiln_fence: u64,
    pub host: String,
    pub timestamp_ms: u64,
    pub envelope_digest: String,
}

impl CaRootPointer {
    /// Extract the canonical immutable envelope payload (all fields except `envelope_digest`).
    #[must_use]
    pub fn canonical_payload(&self) -> CaRootEnvelopePayload {
        CaRootEnvelopePayload {
            schema: self.schema.clone(),
            name: self.name.clone(),
            generation: self.generation,
            root_blake3: self.root_blake3.clone(),
            prev_envelope_digest: self.prev_envelope_digest.clone(),
            kiln_fence: self.kiln_fence,
            host: self.host.clone(),
            timestamp_ms: self.timestamp_ms,
        }
    }

    /// Encode the canonical immutable payload JSON whose BLAKE3 digest equals
    /// `self.envelope_digest`.
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, CaRootError> {
        let payload = self.canonical_payload();
        let bytes = serde_json::to_vec(&payload).map_err(|err| CaRootError::InvalidJson(err.to_string()))?;
        let digest = blake3::hash(&bytes).to_hex().to_string();
        assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
        assert!(!bytes.is_empty());
        Ok(bytes)
    }
}

/// Pure input parameters for constructing the next monotonic [`CaRootPointer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaRootAdvanceInput {
    pub name: RootName,
    pub root_blake3: String,
    pub kiln_fence: u64,
    pub host: String,
    pub timestamp_ms: u64,
}

/// Compute the deterministic BLAKE3 hex digest of a [`CaRootEnvelopePayload`].
pub fn compute_envelope_digest(payload: &CaRootEnvelopePayload) -> Result<String, CaRootError> {
    let bytes = serde_json::to_vec(payload).map_err(|err| CaRootError::InvalidJson(err.to_string()))?;
    let digest = blake3::hash(&bytes).to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(validate_hex_digest_64(digest.as_bytes()));
    Ok(digest)
}

/// Parse and strictly validate a [`CaRootPointer`] from bounded JSON bytes.
pub fn parse_root_pointer_json(bytes: &[u8]) -> Result<CaRootPointer, CaRootError> {
    let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size_bytes > MAX_ROOT_POINTER_JSON_BYTES {
        return Err(CaRootError::PayloadTooLarge {
            size_bytes,
            max_bytes: MAX_ROOT_POINTER_JSON_BYTES,
        });
    }
    let pointer =
        serde_json::from_slice::<CaRootPointer>(bytes).map_err(|err| CaRootError::InvalidJson(err.to_string()))?;
    validate_root_pointer(&pointer)?;
    assert_eq!(pointer.schema, CA_ROOT_POINTER_SCHEMA);
    assert!(pointer.generation >= 1);
    Ok(pointer)
}

/// Construct and fail-closed validate the next monotonic [`CaRootPointer`] advancing from
/// `current`.
pub fn build_next_root_pointer(
    current: Option<&CaRootPointer>,
    input: &CaRootAdvanceInput,
) -> Result<CaRootPointer, CaRootError> {
    let (generation, prev_envelope_digest) = match current {
        Some(cur) => {
            let next_gen = cur.generation.checked_add(1).ok_or(CaRootError::GenerationOverflow {
                current: cur.generation,
            })?;
            (next_gen, Some(cur.envelope_digest.clone()))
        }
        None => (1, None),
    };
    let payload = CaRootEnvelopePayload {
        schema: CA_ROOT_POINTER_SCHEMA.to_string(),
        name: input.name.as_str().to_string(),
        generation,
        root_blake3: input.root_blake3.clone(),
        prev_envelope_digest,
        kiln_fence: input.kiln_fence,
        host: input.host.clone(),
        timestamp_ms: input.timestamp_ms,
    };
    let envelope_digest = compute_envelope_digest(&payload)?;
    let candidate = CaRootPointer {
        schema: payload.schema,
        name: payload.name,
        generation: payload.generation,
        root_blake3: payload.root_blake3,
        prev_envelope_digest: payload.prev_envelope_digest,
        kiln_fence: payload.kiln_fence,
        host: payload.host,
        timestamp_ms: payload.timestamp_ms,
        envelope_digest,
    };
    validate_root_advance(current, &candidate)?;
    assert_eq!(candidate.generation, generation);
    assert_eq!(candidate.name, input.name.as_str());
    Ok(candidate)
}

/// Fail-closed validation of a single [`CaRootPointer`] including full BLAKE3 envelope
/// recomputation.
pub fn validate_root_pointer(pointer: &CaRootPointer) -> Result<(), CaRootError> {
    if pointer.schema != CA_ROOT_POINTER_SCHEMA {
        return Err(CaRootError::InvalidSchema(pointer.schema.clone()));
    }
    let _ = RootName::parse(&pointer.name)?;
    if pointer.generation == 0 {
        return Err(CaRootError::InvalidGeneration(pointer.generation));
    }
    validate_blake3_field("root_blake3", &pointer.root_blake3)?;
    validate_prev_digest_link(pointer.generation, pointer.prev_envelope_digest.as_deref())?;
    validate_host_name(&pointer.host)?;
    validate_blake3_field("envelope_digest", &pointer.envelope_digest)?;

    let expected_digest = compute_envelope_digest(&pointer.canonical_payload())?;
    if expected_digest != pointer.envelope_digest {
        return Err(CaRootError::DigestMismatch {
            expected: expected_digest,
            actual: pointer.envelope_digest.clone(),
        });
    }
    assert_eq!(expected_digest, pointer.envelope_digest);
    assert!(pointer.generation >= 1);
    Ok(())
}

/// Pure transition validator enforcing monotonic generation, predecessor chain linkage,
/// non-regressing Kiln fence, and verified BLAKE3 envelope digest.
pub fn validate_root_advance(current: Option<&CaRootPointer>, candidate: &CaRootPointer) -> Result<(), CaRootError> {
    validate_root_pointer(candidate)?;
    let Some(cur) = current else {
        if candidate.generation != 1 {
            return Err(CaRootError::GenerationNotMonotonic {
                current: 0,
                candidate: candidate.generation,
            });
        }
        assert_eq!(candidate.generation, 1);
        assert!(candidate.prev_envelope_digest.is_none());
        return Ok(());
    };

    validate_root_pointer(cur)?;
    if candidate.name != cur.name {
        return Err(CaRootError::RootNameMismatch {
            current: cur.name.clone(),
            candidate: candidate.name.clone(),
        });
    }
    let expected_generation = cur.generation.checked_add(1).ok_or(CaRootError::GenerationOverflow {
        current: cur.generation,
    })?;
    if candidate.generation != expected_generation {
        return Err(CaRootError::GenerationNotMonotonic {
            current: cur.generation,
            candidate: candidate.generation,
        });
    }
    if candidate.prev_envelope_digest.as_deref() != Some(cur.envelope_digest.as_str()) {
        return Err(CaRootError::PrevDigestMismatch {
            expected: Some(cur.envelope_digest.clone()),
            actual: candidate.prev_envelope_digest.clone(),
        });
    }
    if candidate.kiln_fence < cur.kiln_fence {
        return Err(CaRootError::FenceRegression {
            current: cur.kiln_fence,
            candidate: candidate.kiln_fence,
        });
    }
    assert_eq!(candidate.generation, expected_generation);
    assert!(candidate.kiln_fence >= cur.kiln_fence);
    Ok(())
}

/// Pure deterministic fleet convergence resolver.
///
/// Verifies every candidate's digest fail-closed, rejects mixed root names and split-brain
/// conflicts (same `(generation, kiln_fence)` with differing `root_blake3`), and selects
/// the highest `(generation, kiln_fence, envelope_digest)` deterministically.
pub fn select_converged_root(candidates: &[CaRootPointer]) -> Result<Option<CaRootPointer>, CaRootError> {
    let count = u64::try_from(candidates.len()).unwrap_or(u64::MAX);
    if count > MAX_CONVERGENCE_CANDIDATES {
        return Err(CaRootError::CandidateBoundExceeded {
            count,
            max: MAX_CONVERGENCE_CANDIDATES,
        });
    }
    let Some(first) = candidates.first() else {
        return Ok(None);
    };

    let expected_name = first.name.as_str();
    let mut seen_by_gen_fence: BTreeMap<(u64, u64), &str> = BTreeMap::new();
    let mut best: Option<&CaRootPointer> = None;

    for candidate in candidates {
        validate_root_pointer(candidate)?;
        if candidate.name != expected_name {
            return Err(CaRootError::MixedRootNames {
                expected: expected_name.to_string(),
                found: candidate.name.clone(),
            });
        }
        check_split_brain(&mut seen_by_gen_fence, candidate)?;
        best = match best {
            None => Some(candidate),
            Some(current_best) => Some(pick_higher_candidate(current_best, candidate)),
        };
    }

    let winner = best.cloned();
    assert!(winner.is_some());
    assert!(seen_by_gen_fence.len() <= candidates.len());
    Ok(winner)
}

fn check_split_brain<'a>(
    seen_by_gen_fence: &mut BTreeMap<(u64, u64), &'a str>,
    candidate: &'a CaRootPointer,
) -> Result<(), CaRootError> {
    let key = (candidate.generation, candidate.kiln_fence);
    if let Some(existing_root) = seen_by_gen_fence.get(&key) {
        if *existing_root != candidate.root_blake3.as_str() {
            return Err(CaRootError::SplitBrainConflict {
                name: candidate.name.clone(),
                generation: candidate.generation,
                kiln_fence: candidate.kiln_fence,
                root_a: (*existing_root).to_string(),
                root_b: candidate.root_blake3.clone(),
            });
        }
    } else {
        seen_by_gen_fence.insert(key, candidate.root_blake3.as_str());
    }
    Ok(())
}

fn pick_higher_candidate<'a>(left: &'a CaRootPointer, right: &'a CaRootPointer) -> &'a CaRootPointer {
    let left_key = (left.generation, left.kiln_fence, left.envelope_digest.as_str());
    let right_key = (right.generation, right.kiln_fence, right.envelope_digest.as_str());
    if right_key > left_key { right } else { left }
}

fn validate_prev_digest_link(generation: u64, prev: Option<&str>) -> Result<(), CaRootError> {
    if generation == 1 {
        if prev.is_some() {
            return Err(CaRootError::PrevDigestMismatch {
                expected: None,
                actual: prev.map(str::to_string),
            });
        }
        return Ok(());
    }
    match prev {
        Some(digest) => validate_blake3_field("prev_envelope_digest", digest),
        None => Err(CaRootError::PrevDigestMismatch {
            expected: Some("64-hex-blake3".to_string()),
            actual: None,
        }),
    }
}

fn validate_blake3_field(field: &'static str, raw: &str) -> Result<(), CaRootError> {
    if !validate_hex_digest_64(raw.as_bytes()) {
        return Err(CaRootError::InvalidBlake3Hex {
            field,
            value: raw.to_string(),
        });
    }
    Ok(())
}

fn validate_host_name(host: &str) -> Result<(), CaRootError> {
    let max_len = usize::try_from(MAX_ROOT_HOST_BYTES).unwrap_or(253);
    let is_valid_len = !host.is_empty() && host.len() <= max_len;
    let is_valid_chars = host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !is_valid_len || !is_valid_chars || host.contains("..") {
        return Err(CaRootError::InvalidHost(host.to_string()));
    }
    Ok(())
}

const fn is_allowed_root_name_byte(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_digest(seed: u8) -> String {
        blake3::hash(&[seed]).to_hex().to_string()
    }

    fn make_input(name: &str, root_seed: u8, kiln_fence: u64, host: &str, timestamp_ms: u64) -> CaRootAdvanceInput {
        CaRootAdvanceInput {
            name: RootName::parse(name).expect("valid root name"),
            root_blake3: hex_digest(root_seed),
            kiln_fence,
            host: host.to_string(),
            timestamp_ms,
        }
    }

    #[test]
    fn root_name_accepts_fleet_control_plane_names_and_rejects_unsafe_inputs() {
        for valid in [
            "pathinfo-root",
            "lattice-store-root",
            "receipt-chain-head",
            "tree-main-kiln",
            "tree-main-onix-core",
            "tree-main-mantle",
            "a",
            "v1.0_alpha-2",
        ] {
            let parsed = RootName::parse(valid).expect("valid name must pass");
            assert_eq!(parsed.as_str(), valid);
        }

        let too_long = "a".repeat(65);
        for invalid in [
            "",
            ".hidden",
            "-leading-dash",
            "_leading-underscore",
            "UpperCase",
            "has space",
            "has\tnul",
            "has\0nul",
            "../etc/passwd",
            "a..b",
            "a/b",
            "a\\b",
            too_long.as_str(),
        ] {
            assert!(RootName::parse(invalid).is_err(), "invalid root name must be rejected: {invalid:?}");
        }
    }

    #[test]
    fn derive_root_slot_key_matches_domain_separated_blake3() {
        let name = RootName::parse("pathinfo-root").expect("valid name");
        let slot_key = derive_root_slot_key(&name);
        let expected = blake3::hash(b"mantle.ca-root-slot.v1\0pathinfo-root").to_hex().to_string();
        assert_eq!(slot_key, expected);
        assert_eq!(root_slot_http_path(&name), format!("/v1/cas/abi-meta/{expected}.json"));
    }

    #[test]
    fn monotonic_advance_gen1_gen2_gen3_and_immutable_payload_digest_match() {
        let gen1 = build_next_root_pointer(None, &make_input("pathinfo-root", 1, 10, "aspen2", 1_000))
            .expect("gen1 must build");
        assert_eq!(gen1.generation, 1);
        assert_eq!(gen1.prev_envelope_digest, None);

        let payload_bytes = gen1.canonical_payload_bytes().expect("payload bytes");
        assert_eq!(blake3::hash(&payload_bytes).to_hex().to_string(), gen1.envelope_digest);

        let gen2 = build_next_root_pointer(Some(&gen1), &make_input("pathinfo-root", 2, 10, "aspen2", 2_000))
            .expect("gen2 must build");
        assert_eq!(gen2.generation, 2);
        assert_eq!(gen2.prev_envelope_digest.as_deref(), Some(gen1.envelope_digest.as_str()));

        let gen3 = build_next_root_pointer(Some(&gen2), &make_input("pathinfo-root", 3, 12, "aspen3", 3_000))
            .expect("gen3 must build");
        assert_eq!(gen3.generation, 3);
        assert_eq!(gen3.prev_envelope_digest.as_deref(), Some(gen2.envelope_digest.as_str()));
        assert_eq!(gen3.kiln_fence, 12);
    }

    #[test]
    fn validate_root_advance_rejects_rollback_fence_regression_forged_digest_and_broken_prev_link() {
        let gen1 =
            build_next_root_pointer(None, &make_input("receipt-chain-head", 1, 5, "aspen2", 1_000)).expect("gen1");
        let gen2 = build_next_root_pointer(Some(&gen1), &make_input("receipt-chain-head", 2, 8, "aspen2", 2_000))
            .expect("gen2");

        // Rollback to gen1 rejected.
        assert!(matches!(
            validate_root_advance(Some(&gen2), &gen1),
            Err(CaRootError::GenerationNotMonotonic {
                current: 2,
                candidate: 1
            })
        ));

        // Stale same-generation overwrite rejected.
        let gen2_alt = build_next_root_pointer(Some(&gen1), &make_input("receipt-chain-head", 9, 8, "aspen3", 2_500))
            .expect("gen2_alt");
        assert!(matches!(
            validate_root_advance(Some(&gen2), &gen2_alt),
            Err(CaRootError::GenerationNotMonotonic {
                current: 2,
                candidate: 2
            })
        ));

        // Fence regression rejected.
        assert!(matches!(
            build_next_root_pointer(Some(&gen2), &make_input("receipt-chain-head", 3, 7, "aspen3", 3_000)),
            Err(CaRootError::FenceRegression {
                current: 8,
                candidate: 7
            })
        ));

        // Broken predecessor link (unlinked fork) rejected.
        let mut unlinked_payload = gen2.canonical_payload();
        unlinked_payload.generation = 3;
        unlinked_payload.prev_envelope_digest = Some(hex_digest(99));
        let unlinked_digest = compute_envelope_digest(&unlinked_payload).expect("digest");
        let unlinked_gen3 = CaRootPointer {
            schema: unlinked_payload.schema,
            name: unlinked_payload.name,
            generation: unlinked_payload.generation,
            root_blake3: unlinked_payload.root_blake3,
            prev_envelope_digest: unlinked_payload.prev_envelope_digest,
            kiln_fence: unlinked_payload.kiln_fence,
            host: unlinked_payload.host,
            timestamp_ms: unlinked_payload.timestamp_ms,
            envelope_digest: unlinked_digest,
        };
        assert!(matches!(
            validate_root_advance(Some(&gen2), &unlinked_gen3),
            Err(CaRootError::PrevDigestMismatch { .. })
        ));

        // Tampered envelope_digest rejected fail-closed.
        let mut tampered = gen2.clone();
        tampered.root_blake3 = hex_digest(77);
        assert!(matches!(validate_root_advance(Some(&gen1), &tampered), Err(CaRootError::DigestMismatch { .. })));
    }

    #[test]
    fn select_converged_root_picks_highest_and_detects_split_brain() {
        assert_eq!(select_converged_root(&[]).expect("empty"), None);

        let gen1 = build_next_root_pointer(None, &make_input("tree-main-kiln", 1, 4, "aspen3", 1_000)).expect("gen1");
        let gen2 =
            build_next_root_pointer(Some(&gen1), &make_input("tree-main-kiln", 2, 5, "aspen2", 2_000)).expect("gen2");

        // Order-independent deterministic selection.
        let win_a = select_converged_root(&[gen1.clone(), gen2.clone()]).expect("converged");
        let win_b = select_converged_root(&[gen2.clone(), gen1.clone()]).expect("converged");
        assert_eq!(win_a, Some(gen2.clone()));
        assert_eq!(win_b, Some(gen2.clone()));

        // Split-brain: same (generation=2, kiln_fence=5) with differing root_blake3!
        let gen2_fork = build_next_root_pointer(Some(&gen1), &make_input("tree-main-kiln", 42, 5, "aspen3", 2_100))
            .expect("gen2_fork");
        let err = select_converged_root(&[gen2, gen2_fork]).expect_err("split-brain must fail");
        assert!(matches!(err, CaRootError::SplitBrainConflict {
            generation: 2,
            kiln_fence: 5,
            ..
        }));
    }
}
