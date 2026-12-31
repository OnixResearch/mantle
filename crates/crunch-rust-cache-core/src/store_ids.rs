//! Pure, zero-I/O store-file identity, store-root confinement, and negative
//! header lookup (`$ABSENT_LOG`) manifest verification for C/C++ compile caching.
//!
//! This module contains no filesystem, process, network, or environment access
//! and forbids `unsafe` code. Shell code in `crunch-rust-cache::store_ids`
//! performs bounded I/O and delegates confinement, canonical log parsing,
//! manifest fingerprinting, and snapshot validation here.

#![forbid(unsafe_code)]

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Maximum number of unique negative header lookup entries permitted in one
/// [`AbsentLookupLog`].
pub const MAX_ABSENT_LOOKUPS: usize = 16_384;

/// Maximum byte length of a single path in store confinement or absent logs.
pub const MAX_PATH_BYTES: usize = 4_096;

/// Maximum number of configured store root prefixes in [`StoreRootConfinement`].
pub const MAX_STORE_ROOTS: usize = 64;

/// Maximum serialized byte length accepted by [`AbsentLookupLog::parse`].
pub const MAX_ABSENT_LOG_BYTES: usize = MAX_ABSENT_LOOKUPS * (MAX_PATH_BYTES + 1);

/// Default immutable store root prefixes accepted by [`StoreRootConfinement`].
pub const DEFAULT_STORE_ROOTS: &[&str] = &["/mantle/store", "/nix/store"];

/// Prefix for full 256-bit BLAKE3 store-file identities (`b3:<64-hex>`).
pub const FULL_IDENTITY_PREFIX: &str = "b3:";

/// Prefix for ekacache-compatible 128-bit compact identities (`C:<32-hex>`).
pub const COMPACT_IDENTITY_PREFIX: &str = "C:";

/// Number of lowercase hex characters in a full BLAKE3-256 digest.
pub const FULL_HEX_CHARS: usize = 64;

/// Number of bytes truncated from BLAKE3-256 for compact `C:<32-hex>` display.
pub const COMPACT_DIGEST_BYTES: usize = 16;

/// Number of lowercase hex characters in a compact `C:<32-hex>` digest.
pub const COMPACT_HEX_CHARS: usize = 32;

const MANIFEST_DIGEST_DOMAIN: &[u8] = b"mantle.cc-store-ids-absent-manifest.v1";
const MANIFEST_ABSENT_SECTION_TAG: &[u8] = b"absent-lookups";
const DOMAIN_SEPARATOR: u8 = 0;

/// Fail-closed error type for store-file identity lookup, confinement, and
/// absent-lookup manifest validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreIdError {
    /// Store root prefix configuration is empty, unbounded, or malformed.
    InvalidStoreRoot { root: String, reason: &'static str },
    /// Candidate or lookup path failed syntactic validation (relative, traversal,
    /// NUL byte, control character, or length bound).
    InvalidPath { path: String, reason: &'static str },
    /// Candidate path is outside all configured store root prefixes or names a
    /// bare store root itself.
    OutsideStoreRoot { path: String },
    /// A symlink inside a store root resolved outside all configured store roots.
    SymlinkEscape { path: String, resolved: String },
    /// Symlink resolution exceeded the maximum hop bound.
    SymlinkLoop { path: String, max_hops: usize },
    /// Encoded store-file identity string failed parsing or hex validation.
    InvalidIdentity { value: String, reason: &'static str },
    /// Absent lookup log exceeded [`MAX_ABSENT_LOOKUPS`].
    TooManyAbsentLookups { count: usize, max: usize },
    /// Raw absent lookup log exceeded [`MAX_ABSENT_LOG_BYTES`].
    AbsentLogTooLarge { bytes: usize, max: usize },
    /// Candidate regular file exceeded the configured maximum hashable byte bound.
    FileTooLarge { path: String, bytes: u64, max_bytes: u64 },
    /// Underlying filesystem I/O failure reported by the shell.
    Io { path: String, detail: String },
}

impl StoreIdError {
    /// Machine-readable error code for structured diagnostics and receipts.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidStoreRoot { .. } => "store-id-invalid-store-root",
            Self::InvalidPath { .. } => "store-id-invalid-path",
            Self::OutsideStoreRoot { .. } => "store-id-outside-store-root",
            Self::SymlinkEscape { .. } => "store-id-symlink-escape",
            Self::SymlinkLoop { .. } => "store-id-symlink-loop",
            Self::InvalidIdentity { .. } => "store-id-invalid-identity",
            Self::TooManyAbsentLookups { .. } => "store-id-too-many-absent-lookups",
            Self::AbsentLogTooLarge { .. } => "store-id-absent-log-too-large",
            Self::FileTooLarge { .. } => "store-id-file-too-large",
            Self::Io { .. } => "store-id-io",
        }
    }
}

impl fmt::Display for StoreIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStoreRoot { root, reason } => {
                write!(formatter, "{}:{reason}:{root}", self.code())
            }
            Self::InvalidPath { path, reason } => {
                write!(formatter, "{}:{reason}:{path}", self.code())
            }
            Self::OutsideStoreRoot { path } => {
                write!(formatter, "{}:{path}", self.code())
            }
            Self::SymlinkEscape { path, resolved } => {
                write!(formatter, "{}:{path}->{resolved}", self.code())
            }
            Self::SymlinkLoop { path, max_hops } => {
                write!(formatter, "{}:{path}:hops>{max_hops}", self.code())
            }
            Self::InvalidIdentity { value, reason } => {
                write!(formatter, "{}:{reason}:{value}", self.code())
            }
            Self::TooManyAbsentLookups { count, max } => {
                write!(formatter, "{}:{count}>{max}", self.code())
            }
            Self::AbsentLogTooLarge { bytes, max } => {
                write!(formatter, "{}:{bytes}>{max}", self.code())
            }
            Self::FileTooLarge { path, bytes, max_bytes } => {
                write!(formatter, "{}:{path}:{bytes}>{max_bytes}", self.code())
            }
            Self::Io { path, detail } => {
                write!(formatter, "{}:{path}:{detail}", self.code())
            }
        }
    }
}

impl Error for StoreIdError {}

/// Filesystem metadata stamp used as the memoization key alongside a canonical
/// store path so GC + rebuild at the same path invalidates cached digests.
///
/// Includes `ctime_sec`/`ctime_nsec` in addition to `mtime` because Nix/Mantle
/// stores normalize `mtime` to `1`, making `ctime` essential to detect GC +
/// rebuild inode reuse of same-size files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreFileStamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

/// Content identity of a store or build-tree input file.
///
/// Stores the full 32-byte BLAKE3-256 digest and renders both the canonical
/// full format (`b3:<64-hex>`) and the ekacache-compatible 128-bit compact
/// format (`C:<32-hex>`) derived from the first 16 bytes of BLAKE3-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StoreFileIdentity {
    bytes: [u8; 32],
}

impl StoreFileIdentity {
    /// Construct an identity from raw 32-byte BLAKE3-256 output.
    #[must_use]
    pub const fn from_blake3_bytes(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }

    /// Construct an identity from a [`blake3::Hash`].
    #[must_use]
    pub fn from_blake3_hash(hash: blake3::Hash) -> Self {
        Self::from_blake3_bytes(*hash.as_bytes())
    }

    /// Compute a [`StoreFileIdentity`] directly from an in-memory byte slice.
    #[must_use]
    pub fn hash_bytes(data: &[u8]) -> Self {
        Self::from_blake3_hash(blake3::hash(data))
    }

    /// Borrow the raw 32-byte BLAKE3-256 digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// Format the raw 64-character lowercase BLAKE3-256 hex string.
    #[must_use]
    pub fn blake3_hex(&self) -> String {
        encode_lower_hex(&self.bytes)
    }

    /// Format the canonical full identity (`b3:<64-hex>`).
    #[must_use]
    pub fn full_id(&self) -> String {
        let mut out = String::with_capacity(FULL_IDENTITY_PREFIX.len() + FULL_HEX_CHARS);
        out.push_str(FULL_IDENTITY_PREFIX);
        append_lower_hex(&mut out, &self.bytes);
        out
    }

    /// Format the ekacache-compatible 128-bit compact identity (`C:<32-hex>`),
    /// derived from the first 16 bytes of the BLAKE3-256 digest.
    #[must_use]
    pub fn compact_ekacache_id(&self) -> String {
        let mut out = String::with_capacity(COMPACT_IDENTITY_PREFIX.len() + COMPACT_HEX_CHARS);
        out.push_str(COMPACT_IDENTITY_PREFIX);
        append_lower_hex(&mut out, &self.bytes[..COMPACT_DIGEST_BYTES]);
        out
    }

    /// Parse a canonical full identity (`b3:<64-lower-hex>`).
    pub fn parse_full_id(raw: &str) -> Result<Self, StoreIdError> {
        let Some(hex) = raw.strip_prefix(FULL_IDENTITY_PREFIX) else {
            return Err(StoreIdError::InvalidIdentity {
                value: raw.to_string(),
                reason: "missing-b3-prefix",
            });
        };
        Self::parse_blake3_hex(hex)
    }

    /// Parse a raw 64-character lowercase hex BLAKE3-256 digest.
    pub fn parse_blake3_hex(raw: &str) -> Result<Self, StoreIdError> {
        if raw.len() != FULL_HEX_CHARS {
            return Err(StoreIdError::InvalidIdentity {
                value: raw.to_string(),
                reason: "invalid-hex-length",
            });
        }
        let mut bytes = [0u8; 32];
        let raw_bytes = raw.as_bytes();
        for index in 0..32 {
            let hi = decode_lower_hex_nibble(raw_bytes[index * 2]).ok_or_else(|| StoreIdError::InvalidIdentity {
                value: raw.to_string(),
                reason: "non-lowercase-hex",
            })?;
            let lo =
                decode_lower_hex_nibble(raw_bytes[index * 2 + 1]).ok_or_else(|| StoreIdError::InvalidIdentity {
                    value: raw.to_string(),
                    reason: "non-lowercase-hex",
                })?;
            bytes[index] = (hi << 4) | lo;
        }
        Ok(Self { bytes })
    }

    /// Check whether a compact `C:<32-hex>` string matches this identity's
    /// 128-bit prefix.
    #[must_use]
    pub fn matches_compact_id(&self, compact: &str) -> bool {
        let Some(hex) = compact.strip_prefix(COMPACT_IDENTITY_PREFIX) else {
            return false;
        };
        if hex.len() != COMPACT_HEX_CHARS {
            return false;
        }
        self.compact_ekacache_id() == compact
    }
}

impl fmt::Display for StoreFileIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.full_id())
    }
}

impl From<StoreFileIdentity> for String {
    fn from(identity: StoreFileIdentity) -> Self {
        identity.full_id()
    }
}

impl TryFrom<String> for StoreFileIdentity {
    type Error = StoreIdError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse_full_id(&raw)
    }
}

/// Pure path validator restricting lookups to configured immutable store
/// prefixes (for example `/mantle/store` and `/nix/store`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreRootConfinement {
    roots: Vec<String>,
}

impl StoreRootConfinement {
    /// Construct a validated confinement policy from one or more absolute
    /// store root prefixes.
    pub fn new<I, S>(roots: I) -> Result<Self, StoreIdError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut normalized = BTreeSet::new();
        for raw in roots {
            let root = normalize_store_root(&raw.into())?;
            if normalized.len() >= MAX_STORE_ROOTS && !normalized.contains(&root) {
                return Err(StoreIdError::InvalidStoreRoot {
                    root,
                    reason: "too-many-store-roots",
                });
            }
            normalized.insert(root);
        }
        if normalized.is_empty() {
            return Err(StoreIdError::InvalidStoreRoot {
                root: String::new(),
                reason: "empty-store-roots",
            });
        }
        Ok(Self {
            roots: normalized.into_iter().collect(),
        })
    }

    /// Default store root confinement accepting `/mantle/store` and `/nix/store`.
    #[must_use]
    pub fn default_store_roots() -> Self {
        Self::new(DEFAULT_STORE_ROOTS.iter().copied()).expect("default store roots are valid")
    }

    /// Return the canonically sorted, deduplicated store root prefixes.
    #[must_use]
    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    /// Validate that `path` is syntactically clean and strictly inside one of
    /// the configured store root prefixes, returning the matching root prefix.
    pub fn matching_root<'a>(&'a self, path: &str) -> Result<&'a str, StoreIdError> {
        validate_absolute_clean_path(path)?;
        let trimmed = path.trim_end_matches('/');
        for root in &self.roots {
            if trimmed == root.as_str() {
                return Err(StoreIdError::OutsideStoreRoot { path: path.to_string() });
            }
            if let Some(rest) = path.strip_prefix(root.as_str())
                && rest.starts_with('/')
                && rest.len() > 1
            {
                return Ok(root.as_str());
            }
        }
        Err(StoreIdError::OutsideStoreRoot { path: path.to_string() })
    }

    /// Validate that `path` is strictly confined within an allowed store root.
    pub fn validate_path<'a>(&self, path: &'a str) -> Result<&'a str, StoreIdError> {
        self.matching_root(path)?;
        Ok(path)
    }

    /// Validate a symlink-resolved realpath against this confinement policy,
    /// mapping any out-of-root destination to [`StoreIdError::SymlinkEscape`].
    pub fn validate_resolved_path<'a>(
        &self,
        original_path: &str,
        resolved_path: &'a str,
    ) -> Result<&'a str, StoreIdError> {
        match self.matching_root(resolved_path) {
            Ok(_) => Ok(resolved_path),
            Err(StoreIdError::OutsideStoreRoot { .. }) => Err(StoreIdError::SymlinkEscape {
                path: original_path.to_string(),
                resolved: resolved_path.to_string(),
            }),
            Err(other) => Err(other),
        }
    }

    /// Return `true` iff `path` passes strict store-root confinement.
    #[must_use]
    pub fn is_within_store(&self, path: &str) -> bool {
        self.matching_root(path).is_ok()
    }
}

/// One validated negative header lookup path recorded during C/C++ compilation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbsentLookupEntry {
    pub path: String,
}

impl AbsentLookupEntry {
    /// Validate and construct one absent lookup entry.
    pub fn new(path: impl Into<String>) -> Result<Self, StoreIdError> {
        let path = path.into();
        validate_absent_lookup_path(&path)?;
        Ok(Self { path })
    }

    /// Borrow the recorded missing path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.path
    }
}

/// Canonical, bounded, deduplicated, sorted set of negative header lookup
/// paths (`$ABSENT_LOG`) observed while compiling a C/C++ translation unit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbsentLookupLog {
    entries: Vec<AbsentLookupEntry>,
}

impl AbsentLookupLog {
    /// Construct an empty absent lookup log.
    #[must_use]
    pub const fn empty() -> Self {
        Self { entries: Vec::new() }
    }

    /// Construct a canonical log from an iterator of [`AbsentLookupEntry`].
    pub fn from_entries<I>(entries: I) -> Result<Self, StoreIdError>
    where I: IntoIterator<Item = AbsentLookupEntry> {
        let mut unique = BTreeSet::new();
        for entry in entries {
            validate_absent_lookup_path(&entry.path)?;
            if !unique.contains(&entry) && unique.len() >= MAX_ABSENT_LOOKUPS {
                return Err(StoreIdError::TooManyAbsentLookups {
                    count: unique.len() + 1,
                    max: MAX_ABSENT_LOOKUPS,
                });
            }
            unique.insert(entry);
        }
        Ok(Self {
            entries: unique.into_iter().collect(),
        })
    }

    /// Construct a canonical log from an iterator of raw path strings.
    pub fn from_paths<I, S>(paths: I) -> Result<Self, StoreIdError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut unique = BTreeSet::new();
        for raw in paths {
            let entry = AbsentLookupEntry::new(raw)?;
            if !unique.contains(&entry) && unique.len() >= MAX_ABSENT_LOOKUPS {
                return Err(StoreIdError::TooManyAbsentLookups {
                    count: unique.len() + 1,
                    max: MAX_ABSENT_LOOKUPS,
                });
            }
            unique.insert(entry);
        }
        Ok(Self {
            entries: unique.into_iter().collect(),
        })
    }

    /// Parse a newline-delimited `$ABSENT_LOG` payload into a canonically
    /// deduplicated and sorted [`AbsentLookupLog`].
    ///
    /// Every non-empty entry MUST already be a normalized absolute path; use
    /// [`Self::from_lines_with_cwd`] or [`Self::parse_with_cwd`] when entries
    /// may contain relative paths or `.`/`..` segments.
    pub fn parse(raw: &str) -> Result<Self, StoreIdError> {
        if raw.len() > MAX_ABSENT_LOG_BYTES {
            return Err(StoreIdError::AbsentLogTooLarge {
                bytes: raw.len(),
                max: MAX_ABSENT_LOG_BYTES,
            });
        }
        let mut unique = BTreeSet::new();
        for line in raw.split('\n') {
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            if trimmed.is_empty() {
                continue;
            }
            let entry = AbsentLookupEntry::new(trimmed)?;
            if !unique.contains(&entry) && unique.len() >= MAX_ABSENT_LOOKUPS {
                return Err(StoreIdError::TooManyAbsentLookups {
                    count: unique.len() + 1,
                    max: MAX_ABSENT_LOOKUPS,
                });
            }
            unique.insert(entry);
        }
        Ok(Self {
            entries: unique.into_iter().collect(),
        })
    }

    /// Construct a canonical [`AbsentLookupLog`] from raw lines by resolving
    /// relative paths against an explicit absolute `cwd` and lexically
    /// normalizing `.`, `..`, and duplicate `/` segments.
    pub fn from_lines_with_cwd<I, S>(lines: I, cwd: &str) -> Result<Self, StoreIdError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let cwd_segments = normalize_cwd_segments(cwd)?;
        let mut unique = BTreeSet::new();
        for line in lines {
            let raw = line.as_ref();
            let trimmed = raw.strip_suffix('\r').unwrap_or(raw);
            if trimmed.is_empty() {
                continue;
            }
            let normalized = normalize_absent_lookup_path_with_cwd(trimmed, &cwd_segments)?;
            let entry = AbsentLookupEntry::new(normalized)?;
            if !unique.contains(&entry) && unique.len() >= MAX_ABSENT_LOOKUPS {
                return Err(StoreIdError::TooManyAbsentLookups {
                    count: unique.len() + 1,
                    max: MAX_ABSENT_LOOKUPS,
                });
            }
            unique.insert(entry);
        }
        Ok(Self {
            entries: unique.into_iter().collect(),
        })
    }

    /// Parse a newline-delimited `$ABSENT_LOG` payload while resolving relative
    /// entries against `cwd` and normalizing path segments.
    pub fn parse_with_cwd(raw: &str, cwd: &str) -> Result<Self, StoreIdError> {
        if raw.len() > MAX_ABSENT_LOG_BYTES {
            return Err(StoreIdError::AbsentLogTooLarge {
                bytes: raw.len(),
                max: MAX_ABSENT_LOG_BYTES,
            });
        }
        Self::from_lines_with_cwd(raw.split('\n'), cwd)
    }

    /// Serialize into canonical newline-delimited form.
    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        let capacity: usize = self.entries.iter().map(|entry| entry.path.len() + 1).sum();
        let mut out = String::with_capacity(capacity);
        for entry in &self.entries {
            out.push_str(&entry.path);
            out.push('\n');
        }
        out
    }

    /// Borrow the canonically sorted, deduplicated entries.
    #[must_use]
    pub fn entries(&self) -> &[AbsentLookupEntry] {
        &self.entries
    }

    /// Number of unique absent lookup entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the log contains zero absent lookup entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Check whether `path` is recorded in this log.
    #[must_use]
    pub fn contains_path(&self, path: &str) -> bool {
        self.entries.binary_search_by(|entry| entry.path.as_str().cmp(path)).is_ok()
    }

    /// Compute the domain-separated, length-prefixed BLAKE3 manifest digest
    /// binding BOTH present input identities AND absent lookup paths.
    ///
    /// Adding a shadowing header or altering any present input or absent lookup
    /// path produces a different manifest digest.
    #[must_use]
    pub fn manifest_digest(&self, present_inputs: &BTreeMap<String, StoreFileIdentity>) -> StoreFileIdentity {
        let mut hasher = blake3::Hasher::new();
        hasher.update(MANIFEST_DIGEST_DOMAIN);
        hasher.update(&[DOMAIN_SEPARATOR]);
        hasher.update(&(present_inputs.len() as u64).to_le_bytes());
        for (path, identity) in present_inputs {
            hasher.update(&(path.len() as u64).to_le_bytes());
            hasher.update(path.as_bytes());
            hasher.update(identity.as_bytes());
        }
        hasher.update(MANIFEST_ABSENT_SECTION_TAG);
        hasher.update(&[DOMAIN_SEPARATOR]);
        hasher.update(&(self.entries.len() as u64).to_le_bytes());
        for entry in &self.entries {
            hasher.update(&(entry.path.len() as u64).to_le_bytes());
            hasher.update(entry.path.as_bytes());
        }
        StoreFileIdentity::from_blake3_hash(hasher.finalize())
    }
}

/// Outcome of validating a cached C/C++ compile manifest against observed
/// on-disk input identities and negative header lookup existence facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ManifestValidationOutcome {
    /// Every recorded present input matched and every recorded absent path is
    /// still absent.
    Valid,
    /// A recorded present input still exists but its content digest changed.
    StalePresentInput { path: String },
    /// A previously-absent header search path now exists on disk, potentially
    /// shadowing a later include directory.
    ShadowedByNewFile { absent_path: String },
    /// A recorded present input is missing or no longer a regular file.
    MissingInput { path: String },
}

impl ManifestValidationOutcome {
    /// Return `true` iff the cached manifest remains valid.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid)
    }
}

/// Pure manifest snapshot validator.
///
/// Checks negative header lookup paths first (detecting header shadowing), then
/// verifies that every recorded present input exists with the exact expected
/// [`StoreFileIdentity`].
#[must_use]
pub fn validate_manifest_snapshot(
    present_entries: &BTreeMap<String, StoreFileIdentity>,
    absent_paths: &AbsentLookupLog,
    observed_present: &BTreeMap<String, Option<StoreFileIdentity>>,
    observed_absent_exists: &BTreeSet<String>,
) -> ManifestValidationOutcome {
    for entry in absent_paths.entries() {
        if observed_absent_exists.contains(&entry.path) {
            return ManifestValidationOutcome::ShadowedByNewFile {
                absent_path: entry.path.clone(),
            };
        }
    }
    for (path, expected_identity) in present_entries {
        match observed_present.get(path) {
            Some(Some(observed_identity)) if observed_identity == expected_identity => {}
            Some(Some(_)) => {
                return ManifestValidationOutcome::StalePresentInput { path: path.clone() };
            }
            Some(None) | None => {
                return ManifestValidationOutcome::MissingInput { path: path.clone() };
            }
        }
    }
    ManifestValidationOutcome::Valid
}

/// Validate a non-store build-tree path (rejecting empty, overlong, NUL,
/// backslash, or `..` traversal components while permitting relative or
/// absolute paths).
pub fn validate_input_path(path: &str) -> Result<(), StoreIdError> {
    if path.is_empty() {
        return Err(StoreIdError::InvalidPath {
            path: String::new(),
            reason: "empty-path",
        });
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "path-too-long",
        });
    }
    if path.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "nul-byte",
        });
    }
    if path.contains('\\') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "backslash-forbidden",
        });
    }
    if path.split('/').any(|segment| segment == "..") {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "parent-traversal",
        });
    }
    Ok(())
}

fn normalize_store_root(raw: &str) -> Result<String, StoreIdError> {
    if raw.is_empty() {
        return Err(StoreIdError::InvalidStoreRoot {
            root: String::new(),
            reason: "empty-root",
        });
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidStoreRoot {
            root: truncate_for_error(raw),
            reason: "root-too-long",
        });
    }
    if raw.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidStoreRoot {
            root: truncate_for_error(raw),
            reason: "nul-byte",
        });
    }
    if raw.contains('\\') {
        return Err(StoreIdError::InvalidStoreRoot {
            root: truncate_for_error(raw),
            reason: "backslash-forbidden",
        });
    }
    if !raw.starts_with('/') {
        return Err(StoreIdError::InvalidStoreRoot {
            root: raw.to_string(),
            reason: "relative-root",
        });
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(StoreIdError::InvalidStoreRoot {
            root: raw.to_string(),
            reason: "filesystem-root-forbidden",
        });
    }
    for segment in trimmed[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(StoreIdError::InvalidStoreRoot {
                root: raw.to_string(),
                reason: "invalid-root-segment",
            });
        }
    }
    Ok(trimmed.to_string())
}

fn validate_absolute_clean_path(path: &str) -> Result<(), StoreIdError> {
    if path.is_empty() {
        return Err(StoreIdError::InvalidPath {
            path: String::new(),
            reason: "empty-path",
        });
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "path-too-long",
        });
    }
    if path.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "nul-byte",
        });
    }
    if path.contains('\\') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "backslash-forbidden",
        });
    }
    if !path.starts_with('/') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "relative-path",
        });
    }
    if path == "/" {
        return Err(StoreIdError::OutsideStoreRoot { path: path.to_string() });
    }
    for segment in path[1..].split('/') {
        if segment == ".." {
            return Err(StoreIdError::InvalidPath {
                path: truncate_for_error(path),
                reason: "parent-traversal",
            });
        }
        if segment == "." {
            return Err(StoreIdError::InvalidPath {
                path: truncate_for_error(path),
                reason: "dot-segment",
            });
        }
    }
    // Reject empty interior segments (`//`) while permitting trailing `/` to
    // flow into the bare-root check in `matching_root`.
    let without_trailing = path.trim_end_matches('/');
    if !without_trailing.is_empty() && without_trailing[1..].split('/').any(str::is_empty) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "empty-path-segment",
        });
    }
    Ok(())
}

fn validate_absent_lookup_path(path: &str) -> Result<(), StoreIdError> {
    if path.is_empty() {
        return Err(StoreIdError::InvalidPath {
            path: String::new(),
            reason: "empty-absent-path",
        });
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "absent-path-too-long",
        });
    }
    if path.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "nul-byte",
        });
    }
    if path.contains('\n') || path.contains('\r') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "newline-in-path",
        });
    }
    if path.contains('\\') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "backslash-forbidden",
        });
    }
    if !path.starts_with('/') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "relative-path",
        });
    }
    if path == "/" {
        return Err(StoreIdError::InvalidPath {
            path: path.to_string(),
            reason: "filesystem-root-forbidden",
        });
    }
    if path.ends_with('/') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(path),
            reason: "trailing-slash",
        });
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() {
            return Err(StoreIdError::InvalidPath {
                path: truncate_for_error(path),
                reason: "empty-path-segment",
            });
        }
        if segment == "." {
            return Err(StoreIdError::InvalidPath {
                path: truncate_for_error(path),
                reason: "dot-segment",
            });
        }
        if segment == ".." {
            return Err(StoreIdError::InvalidPath {
                path: truncate_for_error(path),
                reason: "parent-traversal",
            });
        }
    }
    Ok(())
}

fn normalize_cwd_segments(cwd: &str) -> Result<Vec<&str>, StoreIdError> {
    if cwd.is_empty() {
        return Err(StoreIdError::InvalidPath {
            path: String::new(),
            reason: "empty-cwd",
        });
    }
    if cwd.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(cwd),
            reason: "cwd-too-long",
        });
    }
    if cwd.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(cwd),
            reason: "nul-byte",
        });
    }
    if cwd.contains('\n') || cwd.contains('\r') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(cwd),
            reason: "newline-in-path",
        });
    }
    if cwd.contains('\\') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(cwd),
            reason: "backslash-forbidden",
        });
    }
    if !cwd.starts_with('/') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(cwd),
            reason: "relative-cwd",
        });
    }
    let mut segments = Vec::new();
    for segment in cwd[1..].split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            let _ = segments.pop();
        } else {
            segments.push(segment);
        }
    }
    Ok(segments)
}

fn normalize_absent_lookup_path_with_cwd(raw: &str, cwd_segments: &[&str]) -> Result<String, StoreIdError> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(raw),
            reason: "absent-path-too-long",
        });
    }
    if raw.as_bytes().contains(&0) {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(raw),
            reason: "nul-byte",
        });
    }
    if raw.contains('\n') || raw.contains('\r') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(raw),
            reason: "newline-in-path",
        });
    }
    if raw.contains('\\') {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(raw),
            reason: "backslash-forbidden",
        });
    }
    let mut segments: Vec<&str> = if raw.starts_with('/') {
        Vec::new()
    } else {
        cwd_segments.to_vec()
    };
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            let _ = segments.pop();
        } else {
            segments.push(segment);
        }
    }
    if segments.is_empty() {
        return Err(StoreIdError::InvalidPath {
            path: "/".to_string(),
            reason: "filesystem-root-forbidden",
        });
    }
    let total_len: usize = segments.iter().map(|segment| 1 + segment.len()).sum();
    if total_len > MAX_PATH_BYTES {
        return Err(StoreIdError::InvalidPath {
            path: truncate_for_error(raw),
            reason: "absent-path-too-long",
        });
    }
    let mut normalized = String::with_capacity(total_len);
    for segment in segments {
        normalized.push('/');
        normalized.push_str(segment);
    }
    Ok(normalized)
}

fn truncate_for_error(value: &str) -> String {
    const MAX_PREVIEW_BYTES: usize = 128;
    if value.len() <= MAX_PREVIEW_BYTES {
        return value.to_string();
    }
    let mut end = MAX_PREVIEW_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    append_lower_hex(&mut out, bytes);
    out
}

fn append_lower_hex(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

const fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_abc_exact_full_and_compact_ekacache_vector() {
        let id = StoreFileIdentity::hash_bytes(b"abc");
        assert_eq!(id.blake3_hex(), "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85");
        assert_eq!(id.full_id(), "b3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85");
        assert_eq!(id.compact_ekacache_id(), "C:6437b3ac38465133ffb63b75273a8db5");
        assert!(id.matches_compact_id("C:6437b3ac38465133ffb63b75273a8db5"));
        assert!(!id.matches_compact_id("C:00000000000000000000000000000000"));
        assert_eq!(StoreFileIdentity::parse_full_id(&id.full_id()), Ok(id));
    }

    #[test]
    fn store_file_identity_serde_round_trip_and_rejection() {
        let id = StoreFileIdentity::from_blake3_bytes([0xab; 32]);
        let json = serde_json::to_string(&id).expect("serialize");
        assert_eq!(json, format!("\"b3:{}\"", "ab".repeat(32)));
        let decoded: StoreFileIdentity = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, id);

        let bad_uppercase = format!("\"b3:{}\"", "AB".repeat(32));
        assert!(serde_json::from_str::<StoreFileIdentity>(&bad_uppercase).is_err());
        assert!(serde_json::from_str::<StoreFileIdentity>("\"not-a-digest\"").is_err());
    }

    #[test]
    fn store_root_confinement_accepts_strict_children_and_rejects_escapes() {
        let confinement = StoreRootConfinement::default_store_roots();
        assert_eq!(confinement.roots(), &["/mantle/store".to_string(), "/nix/store".to_string()]);

        assert!(confinement.validate_path("/mantle/store/abc-pkg/include/foo.h").is_ok());
        assert!(confinement.validate_path("/nix/store/0000-glibc/include/stdio.h").is_ok());

        // Relative paths
        assert!(matches!(
            confinement.validate_path("mantle/store/foo.h"),
            Err(StoreIdError::InvalidPath {
                reason: "relative-path",
                ..
            })
        ));
        // Traversal
        assert!(matches!(
            confinement.validate_path("/mantle/store/../etc/hosts"),
            Err(StoreIdError::InvalidPath {
                reason: "parent-traversal",
                ..
            })
        ));
        assert!(matches!(
            confinement.validate_path("/nix/store/pkg/./header.h"),
            Err(StoreIdError::InvalidPath {
                reason: "dot-segment",
                ..
            })
        ));
        // NUL byte
        assert!(matches!(
            confinement.validate_path("/mantle/store/foo\0bar"),
            Err(StoreIdError::InvalidPath { reason: "nul-byte", .. })
        ));
        // Bare store roots
        assert!(matches!(confinement.validate_path("/mantle/store"), Err(StoreIdError::OutsideStoreRoot { .. })));
        assert!(matches!(confinement.validate_path("/mantle/store/"), Err(StoreIdError::OutsideStoreRoot { .. })));
        assert!(matches!(confinement.validate_path("/nix/store"), Err(StoreIdError::OutsideStoreRoot { .. })));
        // Prefix boundary attack
        assert!(matches!(
            confinement.validate_path("/mantle/store-evil/foo.h"),
            Err(StoreIdError::OutsideStoreRoot { .. })
        ));
        // Outside store
        assert!(matches!(confinement.validate_path("/etc/hosts"), Err(StoreIdError::OutsideStoreRoot { .. })));
        // Resolved symlink escape
        assert!(matches!(
            confinement.validate_resolved_path("/mantle/store/link", "/etc/shadow"),
            Err(StoreIdError::SymlinkEscape { .. })
        ));
    }

    #[test]
    fn store_root_confinement_rejects_bad_roots() {
        assert!(StoreRootConfinement::new::<[&str; 0], &str>([]).is_err());
        assert!(StoreRootConfinement::new(["/"]).is_err());
        assert!(StoreRootConfinement::new(["relative/store"]).is_err());
        assert!(StoreRootConfinement::new(["/mantle/../store"]).is_err());
        assert!(StoreRootConfinement::new(["/mantle/store\0"]).is_err());
    }

    #[test]
    fn absent_lookup_log_parses_deduplicates_sorts_and_hashes_manifest() {
        let raw = "/build/inc/z.h\r\n/build/inc/a.h\n\n/build/inc/z.h\n/build/inc/m.h\n";
        let log = AbsentLookupLog::parse(raw).expect("parse absent log");
        assert_eq!(log.len(), 3);
        let paths: Vec<&str> = log.entries().iter().map(AbsentLookupEntry::as_str).collect();
        assert_eq!(paths, vec!["/build/inc/a.h", "/build/inc/m.h", "/build/inc/z.h"]);
        assert!(log.contains_path("/build/inc/m.h"));
        assert!(!log.contains_path("/build/inc/missing.h"));

        let canonical = log.to_canonical_string();
        assert_eq!(canonical, "/build/inc/a.h\n/build/inc/m.h\n/build/inc/z.h\n");
        assert_eq!(AbsentLookupLog::parse(&canonical), Ok(log.clone()));

        let mut present = BTreeMap::new();
        present.insert("/mantle/store/pkg/foo.h".to_string(), StoreFileIdentity::hash_bytes(b"abc"));

        let d1 = log.manifest_digest(&present);
        let d2 = AbsentLookupLog::empty().manifest_digest(&present);
        assert_ne!(d1, d2, "absent lookups must contribute to manifest digest");

        let mut present_modified = present.clone();
        present_modified.insert("/mantle/store/pkg/foo.h".to_string(), StoreFileIdentity::hash_bytes(b"abcd"));
        let d3 = log.manifest_digest(&present_modified);
        assert_ne!(d1, d3, "present input change must alter manifest digest");
    }

    #[test]
    fn absent_lookup_log_enforces_bounds() {
        let overlong = "a".repeat(MAX_PATH_BYTES + 1);
        assert!(matches!(
            AbsentLookupLog::parse(&overlong),
            Err(StoreIdError::InvalidPath {
                reason: "absent-path-too-long",
                ..
            })
        ));

        let too_many: Vec<String> = (0..=MAX_ABSENT_LOOKUPS).map(|i| format!("/inc/h{i}.h")).collect();
        assert!(matches!(
            AbsentLookupLog::from_paths(too_many),
            Err(StoreIdError::TooManyAbsentLookups {
                max: MAX_ABSENT_LOOKUPS,
                ..
            })
        ));
    }

    #[test]
    fn validate_manifest_snapshot_covers_all_outcomes() {
        let id_a = StoreFileIdentity::hash_bytes(b"header-a");
        let id_a_v2 = StoreFileIdentity::hash_bytes(b"header-a-v2");
        let mut present = BTreeMap::new();
        present.insert("/mantle/store/pkg/a.h".to_string(), id_a);

        let absent = AbsentLookupLog::from_paths(["/build/include/a.h"]).expect("log");

        let mut observed_present = BTreeMap::new();
        observed_present.insert("/mantle/store/pkg/a.h".to_string(), Some(id_a));
        let empty_absent_exists = BTreeSet::new();

        assert_eq!(
            validate_manifest_snapshot(&present, &absent, &observed_present, &empty_absent_exists),
            ManifestValidationOutcome::Valid
        );

        // Shadowed by newly appearing file at absent path
        let mut shadowed = BTreeSet::new();
        shadowed.insert("/build/include/a.h".to_string());
        assert_eq!(
            validate_manifest_snapshot(&present, &absent, &observed_present, &shadowed),
            ManifestValidationOutcome::ShadowedByNewFile {
                absent_path: "/build/include/a.h".to_string(),
            }
        );

        // Stale present input
        let mut stale_present = BTreeMap::new();
        stale_present.insert("/mantle/store/pkg/a.h".to_string(), Some(id_a_v2));
        assert_eq!(
            validate_manifest_snapshot(&present, &absent, &stale_present, &empty_absent_exists),
            ManifestValidationOutcome::StalePresentInput {
                path: "/mantle/store/pkg/a.h".to_string(),
            }
        );

        // Missing present input
        let mut missing_present = BTreeMap::new();
        missing_present.insert("/mantle/store/pkg/a.h".to_string(), None);
        assert_eq!(
            validate_manifest_snapshot(&present, &absent, &missing_present, &empty_absent_exists),
            ManifestValidationOutcome::MissingInput {
                path: "/mantle/store/pkg/a.h".to_string(),
            }
        );
    }

    #[test]
    fn store_file_stamp_distinguishes_ctime_when_mtime_is_normalized() {
        let base = StoreFileStamp {
            dev: 42,
            ino: 9999,
            size: 128,
            mtime_sec: 1,
            mtime_nsec: 0,
            ctime_sec: 1_700_000_000,
            ctime_nsec: 123_456_789,
        };
        let same_ctime = base;
        let newer_ctime_sec = StoreFileStamp {
            ctime_sec: base.ctime_sec + 1,
            ..base
        };
        let newer_ctime_nsec = StoreFileStamp {
            ctime_nsec: base.ctime_nsec + 1,
            ..base
        };
        assert_eq!(base, same_ctime);
        assert_ne!(base, newer_ctime_sec);
        assert_ne!(base, newer_ctime_nsec);
    }

    #[test]
    fn absent_lookup_log_rejects_unnormalized_and_relative_paths_and_resolves_with_cwd() {
        for (raw, expected_reason) in [
            ("include/foo.h", "relative-path"),
            ("./foo.h", "relative-path"),
            ("/build/./foo.h", "dot-segment"),
            ("/build/../foo.h", "parent-traversal"),
            ("/build//foo.h", "empty-path-segment"),
            ("/build/inc/", "trailing-slash"),
            ("/", "filesystem-root-forbidden"),
        ] {
            assert!(
                matches!(
                    AbsentLookupLog::parse(raw),
                    Err(StoreIdError::InvalidPath { reason, .. }) if reason == expected_reason
                ),
                "expected {expected_reason} for {raw:?}"
            );
        }

        // Resolving via from_lines_with_cwd normalizes relative, dot, parent, and duplicate slashes.
        let log = AbsentLookupLog::from_lines_with_cwd(
            [
                "include/foo.h",
                "./include//foo.h",
                "../shared/./bar.h",
                "/opt/sdk/include/../sys/baz.h",
                "",
            ],
            "/work/project/build",
        )
        .expect("from_lines_with_cwd");
        let resolved: Vec<&str> = log.entries().iter().map(AbsentLookupEntry::as_str).collect();
        assert_eq!(resolved, vec![
            "/opt/sdk/sys/baz.h",
            "/work/project/build/include/foo.h",
            "/work/project/shared/bar.h",
        ]);

        // Relative cwd itself is rejected.
        assert!(matches!(
            AbsentLookupLog::from_lines_with_cwd(["foo.h"], "relative/cwd"),
            Err(StoreIdError::InvalidPath {
                reason: "relative-cwd",
                ..
            })
        ));
    }
}
