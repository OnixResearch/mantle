//! Sealed, unforgeable witness type for validated 32-character nixbase32
//! `/nix/store` hashes.
//!
//! # Security Invariant
//! A [`NixStoreHash32`] can ONLY be constructed via [`NixStoreHash32::parse`]
//! (or [`NixStoreHash32::parse_from_store_ref`], which delegates to `parse`),
//! routing every construction through the Verus `--no-cheating` verified
//! validator [`crate::rising_tide::validate_nixbase32_hash_32`].
//!
//! Because its inner field is private and it implements neither `Default` nor
//! `serde::Deserialize`, no code outside this module can forge a
//! `NixStoreHash32` containing `/`, `\`, `.`, `..`, NUL bytes, wrong length, or
//! non-nixbase32 characters:
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
//! let _forged = NixStoreHash32("..".into());
//! ```
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
//! let _forged = NixStoreHash32::default();
//! ```
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
//! let mut hash = NixStoreHash32::parse("0123456789abcdfghijklmnpqrsvwxyz").unwrap();
//! hash.0.push_str("/../escape");
//! ```
//!
//! ```
//! use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
//! assert!(NixStoreHash32::parse("../escape").is_none());
//! assert!(NixStoreHash32::parse("/abs/path").is_none());
//! assert!(NixStoreHash32::parse("").is_none());
//! assert!(NixStoreHash32::parse("0123456789abcdeghijklmnpqrsvwxyz").is_none());
//! let valid = NixStoreHash32::parse("0123456789abcdfghijklmnpqrsvwxyz")
//!     .expect("valid 32-char nixbase32 hash");
//! assert_eq!(valid.as_str(), "0123456789abcdfghijklmnpqrsvwxyz");
//! let from_path =
//!     NixStoreHash32::parse_from_store_ref("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello-1.0")
//!         .expect("valid store path");
//! assert_eq!(from_path, valid);
//! let from_name = NixStoreHash32::parse_from_store_ref("0123456789abcdfghijklmnpqrsvwxyz-hello")
//!     .expect("valid hash-name ref");
//! assert_eq!(from_name, valid);
//! assert!(NixStoreHash32::parse_from_store_ref("/nix/store/../../etc/passwd").is_none());
//! ```

use core::fmt;
use std::path::Path;

use crate::rising_tide::validate_nixbase32_hash_32;

/// Unforgeable witness proving a Nix store hash is exactly 32 lowercase
/// nixbase32 bytes with zero path-traversal or NUL bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NixStoreHash32(String);

impl NixStoreHash32 {
    /// Parse and seal a raw 32-char nixbase32 hash through the Verus-verified
    /// `validate_nixbase32_hash_32` gate. Returns `None` on any invalid length
    /// or byte.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if validate_nixbase32_hash_32(raw.as_bytes()) {
            Some(Self(raw.to_string()))
        } else {
            None
        }
    }

    /// Extract the 32-char store hash prefix from `/nix/store/<32>-...`,
    /// `<32>-...`, or `<32>`, sealing it through [`Self::parse`].
    #[must_use]
    pub fn parse_from_store_ref(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let candidate = if let Some(rest) = trimmed.strip_prefix("/nix/store/") {
            rest.split('-').next().unwrap_or("")
        } else {
            trimmed.split('-').next().unwrap_or("")
        };
        Self::parse(candidate)
    }

    /// Borrow the verified 32-char nixbase32 store hash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for NixStoreHash32 {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<Path> for NixStoreHash32 {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

impl fmt::Display for NixStoreHash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
