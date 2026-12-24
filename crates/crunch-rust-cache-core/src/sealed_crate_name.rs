//! Sealed, unforgeable witness type for validated Rust crate identifiers.
//!
//! # Security Invariant
//! A [`SafeCrateName`] can ONLY be constructed via [`SafeCrateName::parse`],
//! which delegates to the Verus `--no-cheating` verified validator
//! [`crate::determinism_proof::validate_safe_crate_name`].
//!
//! Because its inner field is private and it implements neither `Default` nor
//! `serde::Deserialize`, no code outside this module can forge a `SafeCrateName`
//! containing `/`, `\`, `.`, `..`, or NUL bytes:
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;
//! let _forged = SafeCrateName("../escape".to_string());
//! ```
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;
//! let _forged = SafeCrateName::default();
//! ```
//!
//! ```compile_fail
//! use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;
//! let mut name = SafeCrateName::parse("valid_crate").unwrap();
//! name.0.push_str("/../escape");
//! ```
//!
//! ```
//! use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;
//! assert!(SafeCrateName::parse("../escape").is_none());
//! assert!(SafeCrateName::parse("/abs/path").is_none());
//! assert!(SafeCrateName::parse("").is_none());
//! let valid = SafeCrateName::parse("mantle_core_01").expect("valid crate name");
//! assert_eq!(valid.as_str(), "mantle_core_01");
//! ```

use core::fmt;
use std::path::Path;

use crate::determinism_proof::validate_safe_crate_name;

/// Unforgeable witness proving a Rust crate identifier satisfies
/// `[A-Za-z_][A-Za-z0-9_]{0,63}` with zero path-traversal or NUL bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeCrateName(String);

impl SafeCrateName {
    /// Parse and seal a raw crate identifier through the Verus-verified
    /// `validate_safe_crate_name` gate. Returns `None` on any invalid byte.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if validate_safe_crate_name(raw.as_bytes()) {
            Some(Self(raw.to_string()))
        } else {
            None
        }
    }

    /// Borrow the verified crate identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SafeCrateName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<Path> for SafeCrateName {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

impl fmt::Display for SafeCrateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
