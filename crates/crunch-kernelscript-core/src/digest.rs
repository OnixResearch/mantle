use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::marker::PhantomData;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

pub const BLAKE3_HEX_LENGTH: usize = 64;
pub const SHA256_HEX_LENGTH: usize = 64;
pub const MAX_CANONICAL_IDENTITY_BYTES: u32 = 4_194_304;
const CANONICAL_IDENTITY_OVERFLOW_BYTES: u32 = MAX_CANONICAL_IDENTITY_BYTES.saturating_add(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestError {
    InvalidBlake3,
    InvalidSha256,
    CanonicalValueTooLarge { actual_bytes: u32, maximum_bytes: u32 },
    CanonicalSerialization,
}

impl fmt::Display for DigestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBlake3 => formatter.write_str("expected a 64-character lowercase BLAKE3 hex identity"),
            Self::InvalidSha256 => formatter.write_str("expected a 64-character lowercase SHA-256 hex identity"),
            Self::CanonicalValueTooLarge {
                actual_bytes,
                maximum_bytes,
            } => write!(formatter, "canonical identity input exceeds bound: {actual_bytes} > {maximum_bytes} bytes"),
            Self::CanonicalSerialization => formatter.write_str("canonical JSON serialization failed"),
        }
    }
}

pub trait DigestKind {
    const HEX_LENGTH: usize;
    fn invalid_error() -> DigestError;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Blake3Kind {}

impl DigestKind for Blake3Kind {
    const HEX_LENGTH: usize = BLAKE3_HEX_LENGTH;
    fn invalid_error() -> DigestError {
        DigestError::InvalidBlake3
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Sha256Kind {}

impl DigestKind for Sha256Kind {
    const HEX_LENGTH: usize = SHA256_HEX_LENGTH;
    fn invalid_error() -> DigestError {
        DigestError::InvalidSha256
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HexDigest<K>(String, PhantomData<K>);

pub type Blake3Digest = HexDigest<Blake3Kind>;
pub type Sha256Digest = HexDigest<Sha256Kind>;

impl<K: DigestKind> HexDigest<K> {
    pub fn parse(hex: String) -> Result<Self, DigestError> {
        is_lower_hex(&hex, K::HEX_LENGTH).then_some(Self(hex, PhantomData)).ok_or_else(K::invalid_error)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Blake3Digest {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self::from_slice(&bytes)
    }

    pub fn from_slice(bytes: &[u8]) -> Self {
        Self(String::from(blake3::hash(bytes).to_hex().as_str()), PhantomData)
    }

    pub fn into_hex(self) -> String {
        self.0
    }
}

impl<K> fmt::Display for HexDigest<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<K> Serialize for HexDigest<K> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.serialize_str(&self.0)
    }
}

impl<'de, K: DigestKind> Deserialize<'de> for HexDigest<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).and_then(|v| Self::parse(v).map_err(serde::de::Error::custom))
    }
}

pub(crate) fn canonical_identity<T>(value: &T) -> Result<Blake3Digest, DigestError>
where T: Serialize {
    let bytes = serde_json::to_vec(value).map_err(|_| DigestError::CanonicalSerialization)?;
    let byte_count = u32::try_from(bytes.len()).map_err(|_| DigestError::CanonicalValueTooLarge {
        actual_bytes: CANONICAL_IDENTITY_OVERFLOW_BYTES,
        maximum_bytes: MAX_CANONICAL_IDENTITY_BYTES,
    })?;
    if byte_count > MAX_CANONICAL_IDENTITY_BYTES {
        return Err(DigestError::CanonicalValueTooLarge {
            actual_bytes: byte_count,
            maximum_bytes: MAX_CANONICAL_IDENTITY_BYTES,
        });
    }
    debug_assert!(!bytes.is_empty());
    debug_assert!(byte_count <= MAX_CANONICAL_IDENTITY_BYTES);
    Ok(Blake3Digest::from_bytes(bytes))
}

pub(crate) fn count_above_bound(count: usize, maximum: u32) -> bool {
    !u32::try_from(count).is_ok_and(|actual| actual <= maximum)
}

pub(crate) fn is_lower_hex(value: &str, expected_length: usize) -> bool {
    value.len() == expected_length && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
