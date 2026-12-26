//! Canonical `#![no_std]` fail-closed domain identity newtypes (`Blake3Hex` and
//! `GitRevision`) shared across Mantle crates.

use alloc::string::String;
use core::borrow::Borrow;
use core::fmt;
use core::ops::Deref;
use core::str::FromStr;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

/// Required lowercase hexadecimal length of a canonical 32-byte BLAKE3 digest.
pub const BLAKE3_HEX_LEN: usize = 64;

/// Required lowercase hexadecimal length of a canonical 20-byte Git commit revision.
pub const GIT_REVISION_HEX_LEN: usize = 40;

/// Domain identity kind carried by [`DomainIdentityError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DomainIdentityKind {
    Blake3Hex,
    GitRevision,
}

impl DomainIdentityKind {
    /// Human-readable label for diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Blake3Hex => "blake3 hex digest",
            Self::GitRevision => "git revision hex",
        }
    }

    /// Required lowercase hex character length for this identity kind.
    #[must_use]
    pub const fn expected_len(self) -> usize {
        match self {
            Self::Blake3Hex => BLAKE3_HEX_LEN,
            Self::GitRevision => GIT_REVISION_HEX_LEN,
        }
    }
}

/// Fail-closed parsing error returned by [`Blake3Hex`] and [`GitRevision`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DomainIdentityError {
    InvalidLength {
        kind: DomainIdentityKind,
        expected: usize,
        actual: usize,
    },
    InvalidHexByte {
        kind: DomainIdentityKind,
        offset: usize,
    },
}

impl fmt::Display for DomainIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidLength { kind, expected, actual } => {
                write!(f, "invalid {}: expected {} lowercase hex chars, got {} bytes", kind.label(), expected, actual)
            }
            Self::InvalidHexByte { kind, offset } => {
                write!(f, "invalid {}: non-lowercase-hex byte at offset {}", kind.label(), offset)
            }
        }
    }
}

impl core::error::Error for DomainIdentityError {}

fn parse_lower_hex_owned(value: String, kind: DomainIdentityKind) -> Result<String, DomainIdentityError> {
    let expected = kind.expected_len();
    if value.len() != expected {
        return Err(DomainIdentityError::InvalidLength {
            kind,
            expected,
            actual: value.len(),
        });
    }
    for (offset, byte) in value.as_bytes().iter().enumerate() {
        if !matches!(byte, b'0'..=b'9' | b'a'..=b'f') {
            return Err(DomainIdentityError::InvalidHexByte { kind, offset });
        }
    }
    Ok(value)
}

fn nibble_to_lower_hex(nibble: u8) -> u8 {
    match nibble & 0x0f {
        v @ 0..=9 => b'0' + v,
        v => b'a' + (v - 10),
    }
}

macro_rules! define_lower_hex_identity {
    (
        $(#[$meta:meta])*
        pub struct $name:ident($kind:expr);
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Parse and validate a borrowed lowercase hexadecimal domain identity.
            pub fn parse(value: &str) -> Result<Self, DomainIdentityError> {
                Self::parse_owned(String::from(value))
            }

            /// Parse and validate an owned lowercase hexadecimal domain identity without reallocating.
            pub fn parse_owned(value: String) -> Result<Self, DomainIdentityError> {
                parse_lower_hex_owned(value, $kind).map(Self)
            }

            /// Borrow the validated lowercase hexadecimal string.
            #[must_use]
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }

            /// Unwrap into the underlying validated `String`.
            #[must_use]
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &Self::Target {
                self.as_str()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = DomainIdentityError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = DomainIdentityError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = DomainIdentityError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse_owned(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.as_str() == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.as_str() == *other
            }
        }

        impl PartialEq<String> for $name {
            fn eq(&self, other: &String) -> bool {
                self.as_str() == other.as_str()
            }
        }

        impl PartialEq<$name> for str {
            fn eq(&self, other: &$name) -> bool {
                self == other.as_str()
            }
        }

        impl PartialEq<$name> for &str {
            fn eq(&self, other: &$name) -> bool {
                *self == other.as_str()
            }
        }

        impl PartialEq<$name> for String {
            fn eq(&self, other: &$name) -> bool {
                self.as_str() == other.as_str()
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                Self::parse_owned(raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_lower_hex_identity! {
    /// Canonical 64-character lowercase hexadecimal BLAKE3 digest.
    pub struct Blake3Hex(DomainIdentityKind::Blake3Hex);
}

impl Blake3Hex {
    /// Encode a 32-byte BLAKE3 digest directly into a validated [`Blake3Hex`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let mut out = String::with_capacity(BLAKE3_HEX_LEN);
        for &byte in bytes {
            out.push(char::from(nibble_to_lower_hex(byte >> 4)));
            out.push(char::from(nibble_to_lower_hex(byte)));
        }
        Self(out)
    }
}

define_lower_hex_identity! {
    /// Canonical 40-character lowercase hexadecimal Git commit revision.
    pub struct GitRevision(DomainIdentityKind::GitRevision);
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    const VALID_BLAKE3: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const VALID_GIT_REV: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn blake3_hex_accepts_canonical_and_rejects_malformed() {
        let parsed = Blake3Hex::parse(VALID_BLAKE3);
        assert_eq!(parsed.as_ref().map(Blake3Hex::as_str), Ok(VALID_BLAKE3));
        if let Ok(hex) = parsed {
            assert_eq!(hex, VALID_BLAKE3);
            assert_eq!(VALID_BLAKE3, hex);
            assert_eq!(hex, String::from(VALID_BLAKE3));
            assert_eq!(hex.len(), BLAKE3_HEX_LEN);
            assert_eq!(hex.to_string(), VALID_BLAKE3);
            let borrowed: &str = hex.borrow();
            assert_eq!(borrowed, VALID_BLAKE3);
            assert_eq!(String::from(hex), VALID_BLAKE3);
        }

        assert_eq!(
            Blake3Hex::parse("abcd"),
            Err(DomainIdentityError::InvalidLength {
                kind: DomainIdentityKind::Blake3Hex,
                expected: BLAKE3_HEX_LEN,
                actual: 4,
            })
        );
        let upper = VALID_BLAKE3.to_ascii_uppercase();
        assert_eq!(
            Blake3Hex::parse(&upper),
            Err(DomainIdentityError::InvalidHexByte {
                kind: DomainIdentityKind::Blake3Hex,
                offset: 10,
            })
        );
    }

    #[test]
    fn blake3_hex_from_bytes_is_canonical() {
        let bytes: [u8; 32] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23,
            0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
        ];
        let hex = Blake3Hex::from_bytes(&bytes);
        assert_eq!(hex, VALID_BLAKE3);
        assert_eq!(Blake3Hex::parse(hex.as_str()), Ok(hex));
    }

    #[test]
    fn git_revision_accepts_canonical_and_rejects_malformed() {
        let parsed = GitRevision::parse(VALID_GIT_REV);
        assert_eq!(parsed.as_ref().map(GitRevision::as_str), Ok(VALID_GIT_REV));
        if let Ok(rev) = parsed {
            assert_eq!(rev, VALID_GIT_REV);
            assert_eq!(VALID_GIT_REV, rev);
            assert_eq!(rev.to_string(), VALID_GIT_REV);
            assert_eq!(String::from(rev), VALID_GIT_REV);
        }

        assert_eq!(
            GitRevision::parse("0123456789"),
            Err(DomainIdentityError::InvalidLength {
                kind: DomainIdentityKind::GitRevision,
                expected: GIT_REVISION_HEX_LEN,
                actual: 10,
            })
        );
        assert_eq!(
            GitRevision::parse("0123456789abcdef0123456789abcdef0123456g"),
            Err(DomainIdentityError::InvalidHexByte {
                kind: DomainIdentityKind::GitRevision,
                offset: 39,
            })
        );
    }

    #[test]
    fn deserialize_is_fail_closed() {
        use serde::de::IntoDeserializer;
        use serde::de::value::Error as DeError;

        let ok_b3 =
            Blake3Hex::deserialize(VALID_BLAKE3.into_deserializer() as serde::de::value::StrDeserializer<'_, DeError>);
        assert_eq!(ok_b3.as_ref().map(Blake3Hex::as_str), Ok(VALID_BLAKE3));

        let bad_b3 = Blake3Hex::deserialize(
            "not-a-digest".into_deserializer() as serde::de::value::StrDeserializer<'_, DeError>
        );
        assert!(bad_b3.is_err());

        let ok_git = GitRevision::deserialize(
            VALID_GIT_REV.into_deserializer() as serde::de::value::StrDeserializer<'_, DeError>
        );
        assert_eq!(ok_git.as_ref().map(GitRevision::as_str), Ok(VALID_GIT_REV));

        let bad_git =
            GitRevision::deserialize("DEAD".into_deserializer() as serde::de::value::StrDeserializer<'_, DeError>);
        assert!(bad_git.is_err());
    }
}
