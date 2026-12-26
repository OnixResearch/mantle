//! Domain-separated BLAKE3 identities for Rust-plan facts.

use alloc::string::String;

use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;

/// Exact lowercase hexadecimal identity length.
pub const BLAKE3_HEX_LENGTH: usize = 64;

/// A 64-character lowercase hexadecimal BLAKE3 identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blake3Digest(String);

impl Blake3Digest {
    /// Parse an exact lowercase 64-character hex identity.
    pub fn parse(value: String) -> Result<Self, DigestError> {
        is_lowercase_blake3_hex(&value).then_some(Self(value)).ok_or(DigestError::InvalidBlake3)
    }

    /// Hash bytes into an identity.
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self(String::from(blake3::hash(bytes).to_hex().as_str()))
    }

    /// The identity as lowercase hex.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for Blake3Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blake3Digest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).and_then(|v| Self::parse(v).map_err(serde::de::Error::custom))
    }
}

/// Digest construction failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestError {
    /// The value is not exact lowercase 64-character hex.
    InvalidBlake3,
}

impl core::fmt::Display for DigestError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("invalid blake3 identity")
    }
}

/// Hash a canonical serialization under one explicit domain tag.
pub fn domain_digest<T: Serialize>(domain: &[u8], value: &T) -> Result<Blake3Digest, DigestError> {
    let bytes = serde_json::to_vec(value).map_err(|_| DigestError::InvalidBlake3)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&bytes);
    Ok(Blake3Digest(String::from(hasher.finalize().to_hex().as_str())))
}

/// Check whether `value` is an exact 64-character lowercase hexadecimal digest.
pub fn is_lowercase_blake3_hex(value: &str) -> bool {
    if value.len() != BLAKE3_HEX_LENGTH {
        return false;
    }
    debug_assert_eq!(value.len(), BLAKE3_HEX_LENGTH);
    let is_lowercase_hex = value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !is_lowercase_hex {
        return false;
    }
    debug_assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit()));
    true
}

/// Normalize an optional `b3:` / `blake3:` prefixed 64-char hex digest to lowercase.
pub fn normalize_blake3_hex(value: &str) -> Option<String> {
    let candidate = value.strip_prefix("b3:").or_else(|| value.strip_prefix("blake3:")).unwrap_or(value);
    debug_assert!(candidate.len() <= value.len());
    if candidate.len() != BLAKE3_HEX_LENGTH {
        return None;
    }
    if !candidate.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let normalized = candidate.to_ascii_lowercase();
    debug_assert_eq!(normalized.len(), BLAKE3_HEX_LENGTH);
    Some(normalized)
}
