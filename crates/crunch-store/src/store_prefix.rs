#![forbid(unsafe_code)]
//! Canonical `/mantle/store`-first store prefix narrow waist.
//!
//! All store-path prefix stripping, canonical root detection, and entry-path
//! admission across `crunch-store`, `crunch-build`, `crunch-glue`, and the
//! `mantle` CLI collapse onto this single pure module so `--store-prefix
//! /mantle/store` is a first-class citizen everywhere while preserving
//! `/nix/store` compatibility without ad-hoc string prefix duplication.

use std::fmt;
use std::str::FromStr;

use nix_compat::store_path::StorePathRef;
use serde::Deserialize;
use serde::Serialize;

/// Canonical native Mantle store root directory (no trailing slash).
pub const MANTLE_STORE_ROOT: &str = "/mantle/store";

/// Canonical native Mantle store directory prefix (with trailing slash).
pub const MANTLE_STORE_PREFIX: &str = "/mantle/store/";

/// Compatibility Nix store root directory (no trailing slash).
pub const NIX_STORE_ROOT: &str = "/nix/store";

/// Compatibility Nix store directory prefix (with trailing slash).
pub const NIX_STORE_PREFIX: &str = "/nix/store/";

/// Ordered canonical store roots (`/mantle/store`-first, `/nix/store` second).
pub const CANONICAL_STORE_ROOTS: [&str; 2] = [MANTLE_STORE_ROOT, NIX_STORE_ROOT];

/// Ordered canonical store prefixes with trailing slash (`/mantle/store/`-first).
pub const CANONICAL_STORE_PREFIXES: [&str; 2] = [MANTLE_STORE_PREFIX, NIX_STORE_PREFIX];

/// Exact byte length of a nixbase32 store path digest.
pub const STORE_HASH_LEN: usize = 32;

/// Canonical store prefix selector, defaulting to `/mantle/store`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize
)]
#[serde(rename_all = "lowercase")]
pub enum CanonicalStorePrefix {
    /// Primary native Mantle immutable content-addressed store (`/mantle/store`).
    #[default]
    Mantle,
    /// Compatibility Nix store (`/nix/store`).
    Nix,
}

impl CanonicalStorePrefix {
    /// All canonical store prefixes in priority order (`/mantle/store` first).
    pub const ALL: [Self; 2] = [Self::Mantle, Self::Nix];

    /// Root directory without trailing slash (`"/mantle/store"` or `"/nix/store"`).
    #[must_use]
    pub const fn root(self) -> &'static str {
        match self {
            Self::Mantle => MANTLE_STORE_ROOT,
            Self::Nix => NIX_STORE_ROOT,
        }
    }

    /// Directory prefix with trailing slash (`"/mantle/store/"` or `"/nix/store/"`).
    #[must_use]
    pub const fn prefix_with_slash(self) -> &'static str {
        match self {
            Self::Mantle => MANTLE_STORE_PREFIX,
            Self::Nix => NIX_STORE_PREFIX,
        }
    }

    /// Alternate canonical store prefix for explicit compatibility fallbacks.
    #[must_use]
    pub const fn fallback(self) -> Self {
        match self {
            Self::Mantle => Self::Nix,
            Self::Nix => Self::Mantle,
        }
    }

    /// Parse an exact canonical store root (`"/mantle/store"` or `"/nix/store"`).
    #[must_use]
    pub fn from_root(root: &str) -> Option<Self> {
        match root {
            MANTLE_STORE_ROOT => Some(Self::Mantle),
            NIX_STORE_ROOT => Some(Self::Nix),
            _ => None,
        }
    }

    /// Parse a configured store root after validating and stripping a single trailing slash.
    #[must_use]
    pub fn from_configured_root(root: &str) -> Option<Self> {
        let normalized = normalize_store_root(root).ok()?;
        Self::from_root(normalized)
    }

    /// Identify the canonical store prefix for a path inside `/mantle/store/...`
    /// or `/nix/store/...`, rejecting control chars, `..`, `//`, and empty remainders.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        if has_forbidden_path_syntax(path) {
            return None;
        }
        for candidate in Self::ALL {
            if let Some(rest) = path.strip_prefix(candidate.prefix_with_slash())
                && !rest.is_empty()
                && !rest.starts_with('/')
            {
                return Some(candidate);
            }
        }
        None
    }

    /// Strip this canonical store prefix from `path`, returning the non-empty
    /// remainder if `path` is safe and resides under this prefix.
    #[must_use]
    pub fn strip_from(self, path: &str) -> Option<&str> {
        if has_forbidden_path_syntax(path) {
            return None;
        }
        let rest = path.strip_prefix(self.prefix_with_slash())?;
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        Some(rest)
    }

    /// Format a validated `<32-nixbase32>-<name>` store entry under this prefix.
    pub fn join_entry(self, entry: &str) -> Result<String, StorePrefixError> {
        validate_store_entry_basename(entry)?;
        Ok(format!("{}{entry}", self.prefix_with_slash()))
    }
}

impl fmt::Display for CanonicalStorePrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.root())
    }
}

impl AsRef<str> for CanonicalStorePrefix {
    fn as_ref(&self) -> &str {
        self.root()
    }
}

impl FromStr for CanonicalStorePrefix {
    type Err = StorePrefixError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::from_root(value).ok_or_else(|| StorePrefixError::InvalidStoreRoot {
            root: value.to_string(),
            reason: "expected '/mantle/store' or '/nix/store'",
        })
    }
}

/// Fail-closed validation errors returned by the canonical store prefix waist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorePrefixError {
    #[error("store path must not be empty")]
    Empty,
    #[error("store path contains forbidden control character or NUL byte")]
    ControlCharacter,
    #[error("store path contains forbidden '..' path traversal")]
    PathTraversal,
    #[error("store path contains forbidden duplicate slash '//'")]
    DuplicateSlash,
    #[error("store path must not have a trailing slash '/'")]
    TrailingSlash,
    #[error("store path contains forbidden backslash '\\\\'")]
    Backslash,
    #[error("store path '{path}' must start with '{MANTLE_STORE_PREFIX}' or '{NIX_STORE_PREFIX}'")]
    UnsupportedPrefix { path: String },
    #[error("store entry path must not contain nested '/' path segments")]
    NestedPath,
    #[error("invalid store entry name: {reason}")]
    InvalidEntryName { reason: String },
    #[error("invalid store root '{root}': {reason}")]
    InvalidStoreRoot { root: String, reason: &'static str },
}

/// Strip a canonical store prefix (`/mantle/store/` first, then `/nix/store/`)
/// from `path`, returning the non-empty relative remainder (entry or entry subpath).
///
/// Rejects empty remainders, control characters/NUL, `..` traversal, `//`, and
/// backslashes fail-closed.
#[must_use]
pub fn strip_canonical_store_prefix(path: &str) -> Option<&str> {
    let prefix = CanonicalStorePrefix::from_path(path)?;
    prefix.strip_from(path)
}

/// Return `true` iff `path` is a strictly valid canonical store entry path
/// (`/mantle/store/<32-nixbase32>-<name>` or `/nix/store/<32-nixbase32>-<name>`).
#[must_use]
pub fn is_canonical_store_path(path: &str) -> bool {
    validate_store_entry_path(path).is_ok()
}

/// Return the canonical store root (`"/mantle/store"` or `"/nix/store"`) for a
/// path residing inside a canonical store, checking `/mantle/store/` first.
#[must_use]
pub fn store_root_for_path(path: &str) -> Option<&'static str> {
    CanonicalStorePrefix::from_path(path).map(CanonicalStorePrefix::root)
}

/// Validate that `path` is a single canonical store entry directly under
/// `/mantle/store/` or `/nix/store/` (`<root>/<32-nixbase32>-<name>`),
/// returning `Ok((store_root, entry_basename))`.
///
/// Fails closed on empty paths, NUL/control characters, `..` traversal,
/// duplicate slashes `//`, trailing `/`, backslashes, nested subpaths,
/// non-store prefixes, or malformed `<32-nixbase32>-<name>` entries.
pub fn validate_store_entry_path(path: &str) -> Result<(&'static str, &str), StorePrefixError> {
    if path.is_empty() {
        return Err(StorePrefixError::Empty);
    }
    if path.chars().any(char::is_control) {
        return Err(StorePrefixError::ControlCharacter);
    }
    if path.contains("..") {
        return Err(StorePrefixError::PathTraversal);
    }
    if path.contains("//") {
        return Err(StorePrefixError::DuplicateSlash);
    }
    if path.contains('\\') {
        return Err(StorePrefixError::Backslash);
    }
    if path.ends_with('/') {
        return Err(StorePrefixError::TrailingSlash);
    }

    let (prefix, entry) = if let Some(rest) = path.strip_prefix(MANTLE_STORE_PREFIX) {
        (CanonicalStorePrefix::Mantle, rest)
    } else if let Some(rest) = path.strip_prefix(NIX_STORE_PREFIX) {
        (CanonicalStorePrefix::Nix, rest)
    } else {
        return Err(StorePrefixError::UnsupportedPrefix { path: path.to_string() });
    };

    validate_store_entry_basename(entry)?;
    debug_assert!(!entry.is_empty());
    debug_assert!(!entry.contains('/'));
    Ok((prefix.root(), entry))
}

/// Return `true` if `text` contains either canonical store prefix
/// (`/mantle/store/` or `/nix/store/`), e.g., for diagnostic redaction checks.
#[must_use]
pub fn contains_canonical_store_prefix(text: &str) -> bool {
    text.contains(MANTLE_STORE_PREFIX) || text.contains(NIX_STORE_PREFIX)
}

/// Validate and normalize a configured absolute store root directory
/// (such as `/mantle/store`, `/nix/store`, or a custom `/opt/crunch`),
/// trimming surrounding whitespace and a single trailing slash.
pub fn normalize_store_root(root: &str) -> Result<&str, StorePrefixError> {
    let trimmed = root.trim();
    if trimmed.is_empty() {
        return Err(StorePrefixError::InvalidStoreRoot {
            root: root.to_string(),
            reason: "store root must not be empty",
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorePrefixError::ControlCharacter);
    }
    if trimmed.contains("..") {
        return Err(StorePrefixError::PathTraversal);
    }
    if trimmed.contains("//") {
        return Err(StorePrefixError::DuplicateSlash);
    }
    if trimmed.contains('\\') {
        return Err(StorePrefixError::Backslash);
    }
    let normalized = trimmed.strip_suffix('/').unwrap_or(trimmed);
    if !normalized.starts_with('/') || normalized.len() < 2 {
        return Err(StorePrefixError::InvalidStoreRoot {
            root: root.to_string(),
            reason: "store root must be an absolute non-root path",
        });
    }
    debug_assert!(normalized.starts_with('/'));
    debug_assert!(!normalized.ends_with('/'));
    Ok(normalized)
}

/// Strip an arbitrary normalized `store_dir` plus `'/'` boundary from `path`,
/// returning the non-empty remainder when `path` lies directly inside `store_dir`.
///
/// Rejects sibling-prefix spoofing (e.g. `/mantle/storex/...` for `/mantle/store`),
/// control chars, `..`, `//`, and empty remainders.
#[must_use]
pub fn strip_store_dir_prefix<'a>(path: &'a str, store_dir: &str) -> Option<&'a str> {
    if has_forbidden_path_syntax(path) {
        return None;
    }
    let root = normalize_store_root(store_dir).ok()?;
    let after_root = path.strip_prefix(root)?;
    let rest = after_root.strip_prefix('/')?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    Some(rest)
}

/// Resolve the effective store prefix for a path on a configured store target.
///
/// On canonical targets (`/mantle/store` or `/nix/store`), paths carrying either
/// canonical prefix retain their own canonical prefix so hybrid closures never
/// silently rewrite `/mantle/store/<entry>` to `/nix/store/<entry>` (or vice
/// versa). Custom non-canonical store targets (e.g. `/opt/crunch`) remain
/// strictly bound to `configured_store_dir`.
#[must_use]
pub fn resolve_hybrid_store_prefix<'a>(path_text: &str, configured_store_dir: &'a str) -> &'a str {
    if CanonicalStorePrefix::from_configured_root(configured_store_dir).is_some()
        && let Some(canonical_root) = store_root_for_path(path_text)
    {
        return canonical_root;
    }
    configured_store_dir
}

fn has_forbidden_path_syntax(path: &str) -> bool {
    path.is_empty()
        || path.chars().any(char::is_control)
        || path.contains("..")
        || path.contains("//")
        || path.contains('\\')
}

fn validate_store_entry_basename(entry: &str) -> Result<(), StorePrefixError> {
    if entry.is_empty() {
        return Err(StorePrefixError::Empty);
    }
    if entry.chars().any(char::is_control) {
        return Err(StorePrefixError::ControlCharacter);
    }
    if entry.contains("..") {
        return Err(StorePrefixError::PathTraversal);
    }
    if entry.contains('/') {
        return Err(StorePrefixError::NestedPath);
    }
    if entry.contains('\\') {
        return Err(StorePrefixError::Backslash);
    }
    if entry == "." {
        return Err(StorePrefixError::InvalidEntryName {
            reason: "entry basename must not be '.'".to_string(),
        });
    }
    let parsed = StorePathRef::from_bytes(entry.as_bytes()).map_err(|err| StorePrefixError::InvalidEntryName {
        reason: err.to_string(),
    })?;
    let name = *parsed.name();
    if name == "." || name == ".." {
        return Err(StorePrefixError::InvalidEntryName {
            reason: format!("store entry name '{name}' is forbidden"),
        });
    }
    debug_assert_eq!(parsed.digest().len(), 20);
    debug_assert!(entry.len() > STORE_HASH_LEN + 1);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    const VALID_ENTRY: &str = "0123456789abcdfghijklmnpqrsvwxyz-mantle-1.0.0+git_rev=abc";

    #[test]
    fn constants_and_enum_default_are_mantle_first() {
        assert_eq!(MANTLE_STORE_ROOT, "/mantle/store");
        assert_eq!(MANTLE_STORE_PREFIX, "/mantle/store/");
        assert_eq!(NIX_STORE_ROOT, "/nix/store");
        assert_eq!(NIX_STORE_PREFIX, "/nix/store/");
        assert_eq!(CANONICAL_STORE_ROOTS, ["/mantle/store", "/nix/store"]);
        assert_eq!(CANONICAL_STORE_PREFIXES, ["/mantle/store/", "/nix/store/"]);

        assert_eq!(CanonicalStorePrefix::default(), CanonicalStorePrefix::Mantle);
        assert_eq!(CanonicalStorePrefix::ALL, [CanonicalStorePrefix::Mantle, CanonicalStorePrefix::Nix]);
        assert_eq!(CanonicalStorePrefix::Mantle.root(), MANTLE_STORE_ROOT);
        assert_eq!(CanonicalStorePrefix::Mantle.prefix_with_slash(), MANTLE_STORE_PREFIX);
        assert_eq!(CanonicalStorePrefix::Mantle.fallback(), CanonicalStorePrefix::Nix);
        assert_eq!(CanonicalStorePrefix::Nix.root(), NIX_STORE_ROOT);
        assert_eq!(CanonicalStorePrefix::Nix.prefix_with_slash(), NIX_STORE_PREFIX);
        assert_eq!(CanonicalStorePrefix::Nix.fallback(), CanonicalStorePrefix::Mantle);
        assert_eq!(CanonicalStorePrefix::Mantle.to_string(), "/mantle/store");
        assert_eq!(CanonicalStorePrefix::Nix.as_ref(), "/nix/store");
    }

    #[test]
    fn canonical_store_prefix_parsing_and_formatting() {
        assert_eq!(CanonicalStorePrefix::from_root("/mantle/store"), Some(CanonicalStorePrefix::Mantle));
        assert_eq!(CanonicalStorePrefix::from_root("/nix/store"), Some(CanonicalStorePrefix::Nix));
        assert_eq!(CanonicalStorePrefix::from_root("/mantle/store/"), None);
        assert_eq!(CanonicalStorePrefix::from_root("/opt/store"), None);

        assert_eq!(CanonicalStorePrefix::from_configured_root("/mantle/store/"), Some(CanonicalStorePrefix::Mantle));
        assert_eq!(CanonicalStorePrefix::from_configured_root("/nix/store/"), Some(CanonicalStorePrefix::Nix));
        assert_eq!(CanonicalStorePrefix::from_configured_root("/mantle/store//"), None);
        assert_eq!(CanonicalStorePrefix::from_configured_root("/opt/store"), None);

        assert_eq!("/mantle/store".parse::<CanonicalStorePrefix>(), Ok(CanonicalStorePrefix::Mantle));
        assert_eq!("/nix/store".parse::<CanonicalStorePrefix>(), Ok(CanonicalStorePrefix::Nix));
        assert!("/tmp/store".parse::<CanonicalStorePrefix>().is_err());

        let joined_mantle = CanonicalStorePrefix::Mantle.join_entry(VALID_ENTRY).unwrap();
        assert_eq!(joined_mantle, format!("/mantle/store/{VALID_ENTRY}"));
        let joined_nix = CanonicalStorePrefix::Nix.join_entry(VALID_ENTRY).unwrap();
        assert_eq!(joined_nix, format!("/nix/store/{VALID_ENTRY}"));
        assert!(CanonicalStorePrefix::Mantle.join_entry("../escape").is_err());
        assert!(CanonicalStorePrefix::Mantle.join_entry("short-name").is_err());
    }

    #[test]
    fn validate_store_entry_path_admits_mantle_and_nix_entries() {
        let mantle_path = format!("/mantle/store/{VALID_ENTRY}");
        let nix_path = format!("/nix/store/{VALID_ENTRY}");

        assert_eq!(validate_store_entry_path(&mantle_path), Ok((MANTLE_STORE_ROOT, VALID_ENTRY)));
        assert_eq!(validate_store_entry_path(&nix_path), Ok((NIX_STORE_ROOT, VALID_ENTRY)));
        assert!(is_canonical_store_path(&mantle_path));
        assert!(is_canonical_store_path(&nix_path));
        assert_eq!(store_root_for_path(&mantle_path), Some(MANTLE_STORE_ROOT));
        assert_eq!(store_root_for_path(&nix_path), Some(NIX_STORE_ROOT));
        assert_eq!(strip_canonical_store_prefix(&mantle_path), Some(VALID_ENTRY));
        assert_eq!(strip_canonical_store_prefix(&nix_path), Some(VALID_ENTRY));
    }

    #[test]
    fn validate_store_entry_path_rejects_all_malformed_and_adversarial_inputs() {
        assert_eq!(validate_store_entry_path(""), Err(StorePrefixError::Empty));

        // Control chars & NUL
        for bad in [
            format!("/mantle/store/{VALID_HASH}-foo\0bar"),
            format!("/nix/store/{VALID_HASH}-foo\nbar"),
            format!("/mantle/store/{VALID_HASH}-foo\tbar"),
            format!("/nix/store/{VALID_HASH}-foo\x1bbar"),
        ] {
            assert_eq!(validate_store_entry_path(&bad), Err(StorePrefixError::ControlCharacter), "for {bad:?}");
            assert!(!is_canonical_store_path(&bad));
            assert_eq!(strip_canonical_store_prefix(&bad), None);
        }

        // Path traversal (..)
        for bad in [
            "/mantle/store/../escape".to_string(),
            "/nix/store/../escape".to_string(),
            format!("/mantle/store/{VALID_HASH}-pkg..escape"),
            format!("/nix/store/{VALID_HASH}-../escape"),
        ] {
            assert_eq!(validate_store_entry_path(&bad), Err(StorePrefixError::PathTraversal), "for {bad:?}");
            assert!(!is_canonical_store_path(&bad));
            assert_eq!(strip_canonical_store_prefix(&bad), None);
        }

        // Duplicate slashes (//)
        for bad in [
            format!("/mantle/store//{VALID_ENTRY}"),
            format!("/nix/store//{VALID_ENTRY}"),
            format!("//mantle/store/{VALID_ENTRY}"),
        ] {
            assert_eq!(validate_store_entry_path(&bad), Err(StorePrefixError::DuplicateSlash), "for {bad:?}");
            assert!(!is_canonical_store_path(&bad));
            assert_eq!(strip_canonical_store_prefix(&bad), None);
        }

        // Trailing slash (/)
        for bad in [
            "/mantle/store/",
            "/nix/store/",
            &format!("/mantle/store/{VALID_ENTRY}/"),
        ] {
            assert_eq!(validate_store_entry_path(bad), Err(StorePrefixError::TrailingSlash), "for {bad:?}");
            assert!(!is_canonical_store_path(bad));
        }

        // Backslash
        let backslash = format!("/mantle/store/{VALID_HASH}-foo\\bar");
        assert_eq!(validate_store_entry_path(&backslash), Err(StorePrefixError::Backslash));

        // Non-store prefixes & sibling prefix spoofing
        for bad in [
            format!("/tmp/store/{VALID_ENTRY}"),
            format!("/mantle/storex/{VALID_ENTRY}"),
            format!("/nix/storex/{VALID_ENTRY}"),
            "/mantle/store".to_string(),
            "/nix/store".to_string(),
            VALID_ENTRY.to_string(),
        ] {
            assert!(
                matches!(validate_store_entry_path(&bad), Err(StorePrefixError::UnsupportedPrefix { .. })),
                "expected UnsupportedPrefix for {bad:?}"
            );
            assert!(!is_canonical_store_path(&bad));
            assert_eq!(store_root_for_path(&bad), None);
        }

        // Nested subpath inside entry
        for bad in [
            format!("/mantle/store/{VALID_ENTRY}/bin/tool"),
            format!("/nix/store/{VALID_ENTRY}/lib/libc.so"),
        ] {
            assert_eq!(validate_store_entry_path(&bad), Err(StorePrefixError::NestedPath), "for {bad:?}");
            assert!(!is_canonical_store_path(&bad));
            // strip_canonical_store_prefix intentionally preserves safe subpaths for callers like causal_trace
            assert!(strip_canonical_store_prefix(&bad).is_some());
        }

        // Invalid nixbase32 hashes (forbidden e/o/t/u, uppercase, wrong length) and bad names
        for bad in [
            "/mantle/store/e123456789abcdfghijklmnpqrsvwxyz-pkg",
            "/mantle/store/o123456789abcdfghijklmnpqrsvwxyz-pkg",
            "/mantle/store/t123456789abcdfghijklmnpqrsvwxyz-pkg",
            "/mantle/store/u123456789abcdfghijklmnpqrsvwxyz-pkg",
            "/nix/store/0123456789ABCDFGHJKLMNPQRSVWXYZ0-pkg",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxy-pkg",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz0-pkg",
            "/mantle/store/short-pkg",
            &format!("/mantle/store/{VALID_HASH}-"),
            &format!("/nix/store/{VALID_HASH}-."),
        ] {
            assert!(
                matches!(validate_store_entry_path(bad), Err(StorePrefixError::InvalidEntryName { .. })),
                "expected InvalidEntryName for {bad:?}, got {:?}",
                validate_store_entry_path(bad)
            );
            assert!(!is_canonical_store_path(bad));
        }
    }

    #[test]
    fn helper_functions_handle_mantle_nix_and_custom_roots() {
        assert!(contains_canonical_store_prefix("error in /mantle/store/abc"));
        assert!(contains_canonical_store_prefix("error in /nix/store/abc"));
        assert!(!contains_canonical_store_prefix("error in /opt/store/abc"));

        assert_eq!(normalize_store_root("/mantle/store"), Ok("/mantle/store"));
        assert_eq!(normalize_store_root("/mantle/store/"), Ok("/mantle/store"));
        assert_eq!(normalize_store_root(" /opt/crunch/ "), Ok("/opt/crunch"));
        assert!(normalize_store_root("").is_err());
        assert!(normalize_store_root("/").is_err());
        assert!(normalize_store_root("relative/store").is_err());
        assert!(normalize_store_root("/mantle//store").is_err());
        assert!(normalize_store_root("/mantle/../store").is_err());
        assert!(normalize_store_root("/mantle/\0store").is_err());

        assert_eq!(strip_store_dir_prefix("/mantle/store/abc-foo/bin/x", "/mantle/store"), Some("abc-foo/bin/x"));
        assert_eq!(strip_store_dir_prefix("/mantle/storex/abc-foo", "/mantle/store"), None);
        assert_eq!(strip_store_dir_prefix("/mantle/store/", "/mantle/store"), None);
        assert_eq!(strip_store_dir_prefix("/opt/crunch/abc-foo", "/opt/crunch"), Some("abc-foo"));

        // Hybrid canonical preservation
        let mantle_path = format!("/mantle/store/{VALID_ENTRY}");
        let nix_path = format!("/nix/store/{VALID_ENTRY}");
        assert_eq!(resolve_hybrid_store_prefix(&mantle_path, NIX_STORE_ROOT), MANTLE_STORE_ROOT);
        assert_eq!(resolve_hybrid_store_prefix(&nix_path, MANTLE_STORE_ROOT), NIX_STORE_ROOT);
        assert_eq!(resolve_hybrid_store_prefix(&mantle_path, MANTLE_STORE_ROOT), MANTLE_STORE_ROOT);
        assert_eq!(resolve_hybrid_store_prefix(&nix_path, NIX_STORE_ROOT), NIX_STORE_ROOT);
        // Custom non-canonical store stays isolated
        assert_eq!(resolve_hybrid_store_prefix(&mantle_path, "/opt/crunch"), "/opt/crunch");
        assert_eq!(resolve_hybrid_store_prefix(&nix_path, "/opt/crunch"), "/opt/crunch");
    }

    #[test]
    fn no_adhoc_nix_store_prefix_checks_remain_in_m3_collapsed_modules() {
        let collapsed_sources: [(&str, &str); 11] = [
            ("crates/crunch-store/src/lazy_store.rs", include_str!("lazy_store.rs")),
            ("crates/crunch-build/src/build_request.rs", include_str!("../../crunch-build/src/build_request.rs")),
            ("crates/crunch-build/src/causal_trace.rs", include_str!("../../crunch-build/src/causal_trace.rs")),
            ("crates/crunch-build/src/dynamic.rs", include_str!("../../crunch-build/src/dynamic.rs")),
            ("crates/crunch-build/src/signing.rs", include_str!("../../crunch-build/src/signing.rs")),
            (
                "crates/crunch-build/src/distributed/remote_failure_debug.rs",
                include_str!("../../crunch-build/src/distributed/remote_failure_debug.rs"),
            ),
            ("crates/crunch-glue/src/capabilities.rs", include_str!("../../crunch-glue/src/capabilities.rs")),
            ("crates/crunch-glue/src/convert.rs", include_str!("../../crunch-glue/src/convert.rs")),
            ("src/shell_cmd.rs", include_str!("../../../src/shell_cmd.rs")),
            ("src/store_delta_cmd.rs", include_str!("../../../src/store_delta_cmd.rs")),
            (
                "crates/crunch-eval/src/hermetic_closure.rs",
                include_str!("../../crunch-eval/src/hermetic_closure.rs"),
            ),
        ];

        let forbidden_patterns = [
            ".starts_with(\"/nix/store",
            ".strip_prefix(\"/nix/store",
            ".contains(\"/nix/store",
            ".starts_with(\"/mantle/store",
            ".strip_prefix(\"/mantle/store",
            ".contains(\"/mantle/store",
            "const NIX_STORE_PREFIX",
            "const MANTLE_STORE_PREFIX",
            "const DEFAULT_STORE_PREFIX: &str = \"/nix/store\"",
        ];

        for (file_label, source) in collapsed_sources {
            let non_test = source.split("#[cfg(test)]").next().unwrap_or(source);
            for pattern in forbidden_patterns {
                assert!(
                    !non_test.contains(pattern),
                    "ad-hoc store prefix pattern `{pattern}` found in non-test code of `{file_label}`"
                );
            }
            // Also verify zero non-comment `"/nix/store"` string literals in non-test code.
            for (idx, line) in non_test.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                assert!(
                    !trimmed.contains("\"/nix/store"),
                    "hardcoded \"/nix/store\" literal remains at {file_label}:{}: {trimmed}",
                    idx + 1
                );
            }
        }
    }
}
