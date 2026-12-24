#![forbid(unsafe_code)]
//! Layer 1: Distributed Lazy Store & Unified Host State Overlay (`mantle ca-store`).
//!
//! Pure-core closure manifest validation, deterministic FastCDC chunking via
//! `crunch_delta_core::fastcdc`, canonical NAR serialization, fail-closed BLAKE3-verified
//! atomic materialization, unified state overlay planning, and Aspen CAS HTTP transport.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Cursor;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use crunch_delta_core::fastcdc::FastCdcConfig;
use crunch_delta_core::fastcdc::chunk_bytes;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;
use thiserror::Error;
use url::Url;

/// Canonical schema version for a distributed CA store closure manifest.
pub const STORE_CLOSURE_MANIFEST_SCHEMA: &str = "mantle.ca-store-closure.v1";

/// Canonical schema version for a publish receipt.
pub const STORE_PUBLISH_RECEIPT_SCHEMA: &str = "mantle.ca-store-publish-receipt.v1";

/// Canonical schema version for a fetch receipt.
pub const STORE_FETCH_RECEIPT_SCHEMA: &str = "mantle.ca-store-fetch-receipt.v1";

/// Canonical schema version for unified host state overlay plans.
pub const UNIFIED_STATE_PLAN_SCHEMA: &str = "mantle.ca-store-state-plan.v1";

/// Canonical unified host state directory across Mantle and Kiln services.
pub const UNIFIED_STATE_DIR_DEFAULT: &str = "/var/lib/kiln-mantle/state";

/// Default loopback Aspen CAS HTTP base URL.
pub const DEFAULT_CAS_HTTP_URL: &str = "http://127.0.0.1:7780";

/// Default destination store directory for materialized store paths.
pub const DEFAULT_DEST_STORE_DIR: &str = "/nix/store";

/// Default I/O timeout for Aspen CAS HTTP requests.
pub const DEFAULT_CAS_HTTP_TIMEOUT_SECS: u64 = 15;

/// Maximum canonical archive size accepted in bytes (512 MiB).
pub const MAX_CLOSURE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum directory nesting depth during serialization or extraction.
pub const MAX_CLOSURE_TREE_DEPTH: usize = 64;

/// Maximum filesystem entry count during serialization or extraction.
pub const MAX_CLOSURE_TREE_ENTRIES: usize = 100_000;

/// Maximum FastCDC chunk count permitted in a single closure manifest.
pub const MAX_CLOSURE_CHUNKS: usize = 65_536;

/// Maximum closure reference count permitted in a single manifest.
pub const MAX_CLOSURE_REFERENCES: usize = 4_096;

/// Maximum CAS manifest JSON size (1 MiB, aligned with `CasDirectoryStore::put_keyed`).
pub const MAX_MANIFEST_JSON_BYTES: usize = 1024 * 1024;

/// Maximum CAS HTTP object response size (64 MiB).
pub const MAX_CAS_HTTP_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum HTTP/1.1 response header block size.
const MAX_HTTP_RESPONSE_HEADER_BYTES: usize = 16_384;

/// Length of a lowercase hex BLAKE3 digest in ASCII characters.
const BLAKE3_HEX_LEN: usize = 64;

/// Length of a Nix store hash in nixbase32 characters.
const NIX_STORE_HASH32_LEN: usize = 32;

/// Number of leading BLAKE3 bytes encoded into a derived 32-char nixbase32 hash (`160 bits`).
const NIX_STORE_HASH_TRUNCATED_BYTES: usize = 20;

/// Maximum local store directory entries counted during status inspection.
const MAX_STATUS_STORE_SCAN_ENTRIES: u64 = 100_000;

/// Errors returned by Layer 1 distributed CA store operations.
#[derive(Debug, Error)]
pub enum DistributedCaStoreError {
    #[error("invalid store path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("path traversal rejected in archive or manifest entry: {entry}")]
    PathTraversal { entry: String },
    #[error("symlink escape rejected at '{link_path}' -> '{target}'")]
    SymlinkEscape { link_path: String, target: String },
    #[error("invalid 32-char nixbase32 store hash: {0}")]
    InvalidStoreHash32(String),
    #[error("invalid 64-char lowercase BLAKE3 hex digest: {0}")]
    InvalidDigestHex(String),
    #[error("invalid store closure manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid canonical store archive: {0}")]
    InvalidArchive(String),
    #[error("BLAKE3 digest mismatch in {context}: expected {expected}, got {actual}")]
    DigestMismatch {
        context: String,
        expected: String,
        actual: String,
    },
    #[error("bound exceeded in {context}: {actual} > {max}")]
    BoundExceeded { context: String, actual: u64, max: u64 },
    #[error("CAS HTTP transport error: {0}")]
    HttpTransport(String),
    #[error("CAS HTTP unexpected status {status} on {path}: {detail}")]
    HttpStatus { status: u16, path: String, detail: String },
    #[error("CAS object or manifest not found: {0}")]
    NotFound(String),
    #[error("destination '{dest}' already exists with mismatched digest (expected {expected}, actual {actual})")]
    AlreadyExistsWithMismatch {
        dest: String,
        expected: String,
        actual: String,
    },
    #[error("store I/O error ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

/// Content-addressed FastCDC chunk reference inside a [`StoreClosureManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreChunkRef {
    pub blake3: String,
    pub offset: u64,
    pub length: u64,
}

/// Deterministic content-addressed store closure manifest (`mantle.ca-store-closure.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureManifest {
    pub schema: String,
    pub store_path: String,
    pub store_hash32: String,
    pub nar_blake3: String,
    pub total_bytes: u64,
    pub chunks: Vec<StoreChunkRef>,
    pub references: Vec<String>,
}

impl StoreClosureManifest {
    /// Validate every schema, digest, path-safety, and chunk-coverage invariant fail-closed.
    pub fn validate(&self) -> Result<(), DistributedCaStoreError> {
        if self.schema != STORE_CLOSURE_MANIFEST_SCHEMA {
            return Err(DistributedCaStoreError::InvalidManifest(format!(
                "unsupported schema '{}', expected '{STORE_CLOSURE_MANIFEST_SCHEMA}'",
                self.schema
            )));
        }
        let _ = validate_store_hash32(&self.store_hash32)?;
        let _ = validate_blake3_hex(&self.nar_blake3)?;
        let _ = validate_manifest_store_path(&self.store_path)?;

        if self.total_bytes > MAX_CLOSURE_ARCHIVE_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "manifest.total_bytes".to_string(),
                actual: self.total_bytes,
                max: MAX_CLOSURE_ARCHIVE_BYTES,
            });
        }
        if self.chunks.len() > MAX_CLOSURE_CHUNKS {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "manifest.chunks".to_string(),
                actual: u64::try_from(self.chunks.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_CLOSURE_CHUNKS).unwrap_or(u64::MAX),
            });
        }
        if self.references.len() > MAX_CLOSURE_REFERENCES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "manifest.references".to_string(),
                actual: u64::try_from(self.references.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_CLOSURE_REFERENCES).unwrap_or(u64::MAX),
            });
        }

        let mut expected_offset: u64 = 0;
        for chunk in &self.chunks {
            let _ = validate_blake3_hex(&chunk.blake3)?;
            if chunk.length == 0 {
                return Err(DistributedCaStoreError::InvalidManifest("chunk length must be non-zero".to_string()));
            }
            if chunk.offset != expected_offset {
                return Err(DistributedCaStoreError::InvalidManifest(format!(
                    "non-contiguous chunk offset {}, expected {expected_offset}",
                    chunk.offset
                )));
            }
            expected_offset = expected_offset.checked_add(chunk.length).ok_or_else(|| {
                DistributedCaStoreError::InvalidManifest("chunk byte offset overflowed u64".to_string())
            })?;
        }
        if expected_offset != self.total_bytes {
            return Err(DistributedCaStoreError::InvalidManifest(format!(
                "chunk total bytes {expected_offset} does not equal manifest total_bytes {}",
                self.total_bytes
            )));
        }

        for reference in &self.references {
            let _ = validate_manifest_store_path(reference)?;
        }

        Ok(())
    }

    /// Return the validated final path component (`basename`) of `self.store_path`.
    pub fn basename(&self) -> Result<&str, DistributedCaStoreError> {
        validate_manifest_store_path(&self.store_path)
    }

    /// Serialize this manifest into bounded deterministic JSON bytes after validation.
    pub fn to_canonical_json_bytes(&self) -> Result<Vec<u8>, DistributedCaStoreError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|error| DistributedCaStoreError::InvalidManifest(format!("serialize manifest: {error}")))?;
        if bytes.len() > MAX_MANIFEST_JSON_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "manifest.json_bytes".to_string(),
                actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
            });
        }
        Ok(bytes)
    }

    /// Parse and strictly validate a closure manifest from JSON bytes.
    pub fn from_json_bytes_verified(bytes: &[u8]) -> Result<Self, DistributedCaStoreError> {
        if bytes.len() > MAX_MANIFEST_JSON_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "manifest.json_bytes".to_string(),
                actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
            });
        }
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| DistributedCaStoreError::InvalidManifest(format!("parse manifest JSON: {error}")))?;
        manifest.validate()?;
        Ok(manifest)
    }
}

/// Receipt emitted by `mantle ca-store publish`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishReceipt {
    pub schema: String,
    pub store_path: String,
    pub store_hash32: String,
    pub manifest_blake3: String,
    pub nar_blake3: String,
    pub chunk_count: u64,
    pub total_bytes: u64,
    pub dedup_reused_chunks: u64,
}

/// Receipt emitted by `mantle ca-store fetch`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchReceipt {
    pub schema: String,
    pub store_path: String,
    pub store_hash32: String,
    pub dest_path: String,
    pub manifest_blake3: String,
    pub nar_blake3: String,
    pub chunk_count: u64,
    pub total_bytes: u64,
    pub fetched_chunks: u64,
    pub source: String,
    pub already_present: bool,
}

/// Classified host state + CAS overlay operational mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayStatusMode {
    UnifiedCasOverlay,
    LocalOnlyCasUnavailable,
    SplitStateDirNeedsMigration,
    Uninitialized,
}

/// Pure observed facts passed into [`unify_state_plan`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnifiedStateFacts {
    pub configured_state_dir: String,
    pub canonical_state_dir: String,
    pub state_dir_exists: bool,
    pub state_dir_is_symlink: bool,
    pub state_dir_symlink_target: Option<String>,
    pub local_store_dir: String,
    pub local_store_exists: bool,
    pub local_store_entry_count: u64,
    pub cas_url: String,
    pub cas_healthy: bool,
    pub cas_peer_count: u64,
}

/// Pure plan reporting whether host state is unified under `/var/lib/kiln-mantle/state`
/// alongside local store and Aspen CAS overlay status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnifiedStatePlan {
    pub schema: String,
    pub is_unified: bool,
    pub overlay_mode: OverlayStatusMode,
    pub configured_state_dir: String,
    pub canonical_state_dir: String,
    pub local_store_dir: String,
    pub local_store_exists: bool,
    pub local_store_entry_count: u64,
    pub cas_url: String,
    pub cas_healthy: bool,
    pub cas_peer_count: u64,
    pub recommendations: Vec<String>,
}

/// Health status returned by probing `<cas-url>/v1/cas/health`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CasHealthReport {
    pub cas_url: String,
    pub healthy: bool,
    pub status_code: Option<u16>,
    pub service: Option<String>,
    pub detail: Option<String>,
}

/// Pure constant-time byte slice equality for digest comparisons.
#[must_use]
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&lhs, &rhs) in left.iter().zip(right.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

/// Return `true` iff `byte` is in the canonical lowercase nixbase32 alphabet
/// (`0-9`, `a-z` excluding `e`, `o`, `t`, `u`).
#[must_use]
const fn is_nixbase32_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9'
            | b'a'..=b'd'
            | b'f'..=b'n'
            | b'p'..=b's'
            | b'v'..=b'z'
    )
}

/// Return `true` iff `raw` is a valid 32-character lowercase nixbase32 store hash.
#[must_use]
pub fn is_valid_nixbase32_hash32(raw: &str) -> bool {
    raw.len() == NIX_STORE_HASH32_LEN && raw.bytes().all(is_nixbase32_byte)
}

/// Validate a 32-character lowercase nixbase32 store hash.
pub fn validate_store_hash32(raw: &str) -> Result<String, DistributedCaStoreError> {
    if !is_valid_nixbase32_hash32(raw) {
        return Err(DistributedCaStoreError::InvalidStoreHash32(raw.to_string()));
    }
    Ok(raw.to_string())
}

/// Validate a 64-character lowercase hexadecimal BLAKE3 digest.
pub fn validate_blake3_hex(raw: &str) -> Result<String, DistributedCaStoreError> {
    let is_valid =
        raw.len() == BLAKE3_HEX_LEN && raw.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !is_valid {
        return Err(DistributedCaStoreError::InvalidDigestHex(raw.to_string()));
    }
    Ok(raw.to_string())
}

/// Parse a 32-character nixbase32 store hash from `<hash32>`, `<hash32>-<name>`,
/// or `<dir>/<hash32>-<name>`, rejecting path traversal and invalid hashes fail-closed.
pub fn parse_store_hash32_ref(raw: &str) -> Result<String, DistributedCaStoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(DistributedCaStoreError::InvalidStoreHash32(raw.to_string()));
    }
    if Path::new(trimmed).components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(DistributedCaStoreError::PathTraversal {
            entry: trimmed.to_string(),
        });
    }
    let basename = trimmed.rsplit('/').next().unwrap_or("");
    if basename.is_empty() || basename == "." || basename == ".." {
        return Err(DistributedCaStoreError::InvalidStoreHash32(raw.to_string()));
    }
    let prefix = basename.split('-').next().unwrap_or("");
    validate_store_hash32(prefix)
}

/// Extract a valid 32-char nixbase32 hash from `store_path`'s basename if present,
/// or deterministically derive one from the first 20 bytes of `nar_blake3_bytes`.
pub fn extract_or_derive_store_hash32(
    store_path: &Path,
    nar_blake3_bytes: &[u8; 32],
) -> Result<String, DistributedCaStoreError> {
    let basename = extract_safe_basename(store_path)?;
    if let Some(prefix) = basename.split('-').next()
        && is_valid_nixbase32_hash32(prefix)
    {
        return Ok(prefix.to_string());
    }
    let derived = nix_compat::nixbase32::encode(&nar_blake3_bytes[..NIX_STORE_HASH_TRUNCATED_BYTES]);
    validate_store_hash32(&derived)
}

/// Validate a manifest `store_path` and return its safe basename component.
pub fn validate_manifest_store_path(store_path: &str) -> Result<&str, DistributedCaStoreError> {
    if store_path.is_empty() || store_path.contains('\0') || store_path.contains('\\') {
        return Err(DistributedCaStoreError::InvalidPath {
            path: store_path.to_string(),
            reason: "empty or contains NUL/backslash".to_string(),
        });
    }
    let path = Path::new(store_path);
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DistributedCaStoreError::PathTraversal {
                entry: store_path.to_string(),
            });
        }
    }
    let basename = path.file_name().and_then(OsStr::to_str).ok_or_else(|| DistributedCaStoreError::InvalidPath {
        path: store_path.to_string(),
        reason: "missing valid UTF-8 basename".to_string(),
    })?;
    let _ = validate_archive_entry_name(basename.as_bytes())?;
    Ok(basename)
}

/// Validate a single archive directory entry name, rejecting empty names, `.`, `..`,
/// slashes, backslashes, and NUL bytes fail-closed.
pub fn validate_archive_entry_name(name: &[u8]) -> Result<&str, DistributedCaStoreError> {
    if name.is_empty()
        || name == b"."
        || name == b".."
        || name.contains(&0)
        || name.contains(&b'/')
        || name.contains(&b'\\')
    {
        return Err(DistributedCaStoreError::PathTraversal {
            entry: String::from_utf8_lossy(name).into_owned(),
        });
    }
    std::str::from_utf8(name).map_err(|_| DistributedCaStoreError::InvalidArchive("non-UTF-8 entry name".to_string()))
}

/// Validate that a symlink target inside an extracted archive cannot escape `dest`.
///
/// Rejects empty targets, NUL bytes, absolute symlinks that do not stay strictly within
/// `dest`, and relative symlinks whose `..` components traverse above the archive root.
pub fn validate_symlink_target_within_dest(
    rel_link_parent: &Path,
    target: &[u8],
    dest: &Path,
) -> Result<(), DistributedCaStoreError> {
    if target.is_empty() || target.contains(&0) {
        return Err(DistributedCaStoreError::SymlinkEscape {
            link_path: rel_link_parent.display().to_string(),
            target: String::from_utf8_lossy(target).into_owned(),
        });
    }
    let target_str = std::str::from_utf8(target).map_err(|_| DistributedCaStoreError::SymlinkEscape {
        link_path: rel_link_parent.display().to_string(),
        target: String::from_utf8_lossy(target).into_owned(),
    })?;
    if target_str.contains('\\') {
        return Err(DistributedCaStoreError::SymlinkEscape {
            link_path: rel_link_parent.display().to_string(),
            target: target_str.to_string(),
        });
    }

    let target_path = Path::new(target_str);
    if target_path.is_absolute() {
        let Some(norm_dest) = normalize_lexical_absolute(dest) else {
            return Err(DistributedCaStoreError::SymlinkEscape {
                link_path: rel_link_parent.display().to_string(),
                target: target_str.to_string(),
            });
        };
        let Some(norm_target) = normalize_lexical_absolute(target_path) else {
            return Err(DistributedCaStoreError::SymlinkEscape {
                link_path: rel_link_parent.display().to_string(),
                target: target_str.to_string(),
            });
        };
        if !norm_target.starts_with(&norm_dest) {
            return Err(DistributedCaStoreError::SymlinkEscape {
                link_path: rel_link_parent.display().to_string(),
                target: target_str.to_string(),
            });
        }
        return Ok(());
    }

    let mut depth: usize =
        rel_link_parent.components().filter(|component| matches!(component, Component::Normal(_))).count();
    for component in target_path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => {
                depth = depth.saturating_add(1);
            }
            Component::ParentDir => {
                let Some(next_depth) = depth.checked_sub(1) else {
                    return Err(DistributedCaStoreError::SymlinkEscape {
                        link_path: rel_link_parent.display().to_string(),
                        target: target_str.to_string(),
                    });
                };
                depth = next_depth;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(DistributedCaStoreError::SymlinkEscape {
                    link_path: rel_link_parent.display().to_string(),
                    target: target_str.to_string(),
                });
            }
        }
    }
    Ok(())
}

fn normalize_lexical_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut stack: Vec<&OsStr> = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => stack.clear(),
            Component::CurDir => {}
            Component::Normal(segment) => stack.push(segment),
            Component::ParentDir => {
                stack.pop()?;
            }
            Component::Prefix(_) => return None,
        }
    }
    let mut normalized = PathBuf::from("/");
    for segment in stack {
        normalized.push(segment);
    }
    Some(normalized)
}

fn extract_safe_basename(path: &Path) -> Result<String, DistributedCaStoreError> {
    if path.as_os_str().is_empty() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: String::new(),
            reason: "path must not be empty".to_string(),
        });
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DistributedCaStoreError::PathTraversal {
                entry: path.display().to_string(),
            });
        }
    }
    let basename = path.file_name().and_then(OsStr::to_str).ok_or_else(|| DistributedCaStoreError::InvalidPath {
        path: path.display().to_string(),
        reason: "missing valid UTF-8 basename".to_string(),
    })?;
    let _ = validate_archive_entry_name(basename.as_bytes())?;
    Ok(basename.to_string())
}

/// Deterministically partition `nar_bytes` into content-addressed FastCDC chunks.
pub fn chunk_bytes_fastcdc(nar_bytes: &[u8]) -> Result<Vec<StoreChunkRef>, DistributedCaStoreError> {
    let total_u64 = u64::try_from(nar_bytes.len()).unwrap_or(u64::MAX);
    if total_u64 > MAX_CLOSURE_ARCHIVE_BYTES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "archive.bytes".to_string(),
            actual: total_u64,
            max: MAX_CLOSURE_ARCHIVE_BYTES,
        });
    }
    let spans = chunk_bytes(nar_bytes, FastCdcConfig::DEFAULT_16K)
        .map_err(|error| DistributedCaStoreError::InvalidArchive(format!("FastCDC chunking failed: {error}")))?;
    if spans.len() > MAX_CLOSURE_CHUNKS {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "archive.chunk_count".to_string(),
            actual: u64::try_from(spans.len()).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_CHUNKS).unwrap_or(u64::MAX),
        });
    }
    let mut refs = Vec::with_capacity(spans.len());
    for span in spans {
        let Some(slice) = span.slice(nar_bytes) else {
            return Err(DistributedCaStoreError::InvalidArchive("FastCDC chunk span out of bounds".to_string()));
        };
        let digest = blake3::hash(slice).to_hex().to_string();
        let offset = u64::try_from(span.offset)
            .map_err(|_| DistributedCaStoreError::InvalidArchive("chunk offset overflowed u64".to_string()))?;
        let length = u64::try_from(span.len)
            .map_err(|_| DistributedCaStoreError::InvalidArchive("chunk length overflowed u64".to_string()))?;
        refs.push(StoreChunkRef {
            blake3: digest,
            offset,
            length,
        });
    }
    Ok(refs)
}

/// Build and validate a deterministic [`StoreClosureManifest`] from canonical NAR bytes.
pub fn build_store_closure_manifest(
    store_path: &str,
    store_hash32: &str,
    nar_bytes: &[u8],
    references: Vec<String>,
) -> Result<StoreClosureManifest, DistributedCaStoreError> {
    let chunks = chunk_bytes_fastcdc(nar_bytes)?;
    let nar_blake3 = blake3::hash(nar_bytes).to_hex().to_string();
    let total_bytes = u64::try_from(nar_bytes.len())
        .map_err(|_| DistributedCaStoreError::InvalidArchive("archive length overflowed u64".to_string()))?;
    let mut sorted_refs = references;
    sorted_refs.sort();
    sorted_refs.dedup();
    let manifest = StoreClosureManifest {
        schema: STORE_CLOSURE_MANIFEST_SCHEMA.to_string(),
        store_path: store_path.to_string(),
        store_hash32: store_hash32.to_string(),
        nar_blake3,
        total_bytes,
        chunks,
        references: sorted_refs,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Reassemble FastCDC chunks against `manifest`, verifying every individual chunk's length
/// and BLAKE3 digest AND the final whole-archive BLAKE3 digest fail-closed.
pub fn reassemble_and_verify_chunks(
    manifest: &StoreClosureManifest,
    chunk_payloads: &[Vec<u8>],
) -> Result<Vec<u8>, DistributedCaStoreError> {
    manifest.validate()?;
    if chunk_payloads.len() != manifest.chunks.len() {
        return Err(DistributedCaStoreError::InvalidManifest(format!(
            "chunk count mismatch: manifest expects {}, got {}",
            manifest.chunks.len(),
            chunk_payloads.len()
        )));
    }
    let total_usize = usize::try_from(manifest.total_bytes).map_err(|_| DistributedCaStoreError::BoundExceeded {
        context: "reassemble.total_bytes".to_string(),
        actual: manifest.total_bytes,
        max: u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    })?;
    let mut archive = Vec::with_capacity(total_usize);
    for (index, (expected_chunk, payload)) in manifest.chunks.iter().zip(chunk_payloads.iter()).enumerate() {
        let actual_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        if actual_len != expected_chunk.length {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "chunk[{index}] length mismatch: expected {}, got {actual_len}",
                expected_chunk.length
            )));
        }
        let actual_digest = blake3::hash(payload).to_hex().to_string();
        if !constant_time_eq(actual_digest.as_bytes(), expected_chunk.blake3.as_bytes()) {
            return Err(DistributedCaStoreError::DigestMismatch {
                context: format!("chunk[{index}]"),
                expected: expected_chunk.blake3.clone(),
                actual: actual_digest,
            });
        }
        archive.extend_from_slice(payload);
    }

    let actual_archive_len = u64::try_from(archive.len()).unwrap_or(u64::MAX);
    if actual_archive_len != manifest.total_bytes {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "assembled archive length {actual_archive_len} != manifest total_bytes {}",
            manifest.total_bytes
        )));
    }
    let actual_nar_blake3 = blake3::hash(&archive).to_hex().to_string();
    if !constant_time_eq(actual_nar_blake3.as_bytes(), manifest.nar_blake3.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "reassembled-nar".to_string(),
            expected: manifest.nar_blake3.clone(),
            actual: actual_nar_blake3,
        });
    }
    Ok(archive)
}

/// Pure helper evaluating whether `/var/lib/kiln-mantle/state` is unified and summarizing
/// local store + Aspen CAS overlay status.
#[must_use]
pub fn unify_state_plan(facts: &UnifiedStateFacts) -> UnifiedStatePlan {
    let canonical = facts.canonical_state_dir.trim_end_matches('/');
    let configured = facts.configured_state_dir.trim_end_matches('/');
    let target_matches = facts
        .state_dir_symlink_target
        .as_deref()
        .is_some_and(|target| target.trim_end_matches('/') == canonical);
    let path_is_unified = configured == canonical || (facts.state_dir_is_symlink && target_matches);
    let is_unified = facts.state_dir_exists && path_is_unified;

    let mut recommendations = Vec::new();
    let overlay_mode = if !facts.state_dir_exists {
        recommendations.push(format!("initialize unified state directory at {}", facts.canonical_state_dir));
        if !facts.cas_healthy {
            recommendations.push(format!("start Aspen CAS HTTP service at {}", facts.cas_url));
        }
        OverlayStatusMode::Uninitialized
    } else if !path_is_unified {
        recommendations.push(format!(
            "migrate or symlink {} to canonical unified state directory {}",
            facts.configured_state_dir, facts.canonical_state_dir
        ));
        if !facts.cas_healthy {
            recommendations.push(format!("start Aspen CAS HTTP service at {}", facts.cas_url));
        }
        OverlayStatusMode::SplitStateDirNeedsMigration
    } else if !facts.cas_healthy {
        recommendations.push(format!("verify mantle-cas-http.service is reachable at {}", facts.cas_url));
        OverlayStatusMode::LocalOnlyCasUnavailable
    } else {
        if !facts.local_store_exists {
            recommendations.push(format!("create local store mountpoint {}", facts.local_store_dir));
        }
        OverlayStatusMode::UnifiedCasOverlay
    };

    UnifiedStatePlan {
        schema: UNIFIED_STATE_PLAN_SCHEMA.to_string(),
        is_unified,
        overlay_mode,
        configured_state_dir: facts.configured_state_dir.clone(),
        canonical_state_dir: facts.canonical_state_dir.clone(),
        local_store_dir: facts.local_store_dir.clone(),
        local_store_exists: facts.local_store_exists,
        local_store_entry_count: facts.local_store_entry_count,
        cas_url: facts.cas_url.clone(),
        cas_healthy: facts.cas_healthy,
        cas_peer_count: facts.cas_peer_count,
        recommendations,
    }
}

/// Inspect local filesystem state directory and store directory into pure [`UnifiedStateFacts`].
#[must_use]
pub fn inspect_local_state_facts(
    state_dir: &Path,
    local_store_dir: &Path,
    cas_url: &str,
    cas_healthy: bool,
    cas_peer_count: u64,
) -> UnifiedStateFacts {
    let state_meta = fs::symlink_metadata(state_dir).ok();
    let state_dir_is_symlink = state_meta.as_ref().is_some_and(|meta| meta.file_type().is_symlink());
    let state_dir_exists = state_dir.exists();
    let state_dir_symlink_target = if state_dir_is_symlink {
        fs::read_link(state_dir).ok().map(|target| target.display().to_string())
    } else {
        None
    };

    let local_store_exists = local_store_dir.is_dir();
    let mut local_store_entry_count: u64 = 0;
    if local_store_exists && let Ok(entries) = fs::read_dir(local_store_dir) {
        for _ in entries.take(usize::try_from(MAX_STATUS_STORE_SCAN_ENTRIES).unwrap_or(usize::MAX)) {
            local_store_entry_count = local_store_entry_count.saturating_add(1);
        }
    }

    UnifiedStateFacts {
        configured_state_dir: state_dir.display().to_string(),
        canonical_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
        state_dir_exists,
        state_dir_is_symlink,
        state_dir_symlink_target,
        local_store_dir: local_store_dir.display().to_string(),
        local_store_exists,
        local_store_entry_count,
        cas_url: cas_url.to_string(),
        cas_healthy,
        cas_peer_count,
    }
}

/// Serialize a filesystem path (file, symlink, or directory tree) into deterministic
/// canonical Nix Archive (NAR) bytes.
///
/// Output is completely independent of mtimes, ownership, inodes, and directory read order,
/// while preserving regular file executable bits and symlink targets.
pub fn serialize_store_path_canonical(path: &Path) -> Result<Vec<u8>, DistributedCaStoreError> {
    let _ = extract_safe_basename(path)?;
    let mut writer = BoundedNarVecWriter::new(MAX_CLOSURE_ARCHIVE_BYTES);
    let mut entry_count: usize = 0;
    {
        let root_node = nix_compat::nar::writer::open(&mut writer).map_err(|source| DistributedCaStoreError::Io {
            context: format!("open-nar-writer:{}", path.display()),
            source,
        })?;
        write_nar_node(path, root_node, 0, &mut entry_count)?;
    }
    if writer.limit_exceeded {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "serialize_store_path_canonical".to_string(),
            actual: writer.bytes_written,
            max: MAX_CLOSURE_ARCHIVE_BYTES,
        });
    }
    Ok(writer.bytes)
}

struct BoundedNarVecWriter {
    bytes: Vec<u8>,
    bytes_written: u64,
    max_bytes: u64,
    limit_exceeded: bool,
}

impl BoundedNarVecWriter {
    fn new(max_bytes: u64) -> Self {
        Self {
            bytes: Vec::new(),
            bytes_written: 0,
            max_bytes,
            limit_exceeded: false,
        }
    }
}

impl Write for BoundedNarVecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let added = u64::try_from(buf.len()).map_err(|_| std::io::Error::other("write length overflow"))?;
        let next = self
            .bytes_written
            .checked_add(added)
            .ok_or_else(|| std::io::Error::other("archive byte count overflow"))?;
        if next > self.max_bytes {
            self.limit_exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "canonical archive exceeded maximum size",
            ));
        }
        self.bytes.extend_from_slice(buf);
        self.bytes_written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_nar_node<W: Write>(
    path: &Path,
    node: nix_compat::nar::writer::Node<'_, W>,
    depth: usize,
    entry_count: &mut usize,
) -> Result<(), DistributedCaStoreError> {
    if depth > MAX_CLOSURE_TREE_DEPTH {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "nar.tree_depth".to_string(),
            actual: u64::try_from(depth).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_DEPTH).unwrap_or(u64::MAX),
        });
    }
    *entry_count = entry_count.saturating_add(1);
    if *entry_count > MAX_CLOSURE_TREE_ENTRIES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "nar.tree_entries".to_string(),
            actual: u64::try_from(*entry_count).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_ENTRIES).unwrap_or(u64::MAX),
        });
    }

    let meta = fs::symlink_metadata(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("symlink-metadata:{}", path.display()),
        source,
    })?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-link:{}", path.display()),
            source,
        })?;
        let target_bytes = os_str_to_bytes(target.as_os_str())?;
        if target_bytes.is_empty() || target_bytes.contains(&0) {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "invalid symlink target at {}",
                path.display()
            )));
        }
        node.symlink(target_bytes).map_err(|source| DistributedCaStoreError::Io {
            context: format!("write-nar-symlink:{}", path.display()),
            source,
        })?;
        return Ok(());
    }

    if file_type.is_file() {
        let is_executable = is_metadata_executable(&meta);
        let file = File::open(path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("open-file:{}", path.display()),
            source,
        })?;
        let mut reader = BufReader::new(file);
        node.file(is_executable, meta.len(), &mut reader).map_err(|source| DistributedCaStoreError::Io {
            context: format!("write-nar-file:{}", path.display()),
            source,
        })?;
        return Ok(());
    }

    if file_type.is_dir() {
        let mut children: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        let read_dir = fs::read_dir(path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-dir:{}", path.display()),
            source,
        })?;
        for entry_res in read_dir {
            let entry = entry_res.map_err(|source| DistributedCaStoreError::Io {
                context: format!("read-dir-entry:{}", path.display()),
                source,
            })?;
            let raw_name = entry.file_name();
            let name_bytes = os_str_to_bytes(&raw_name)?.to_vec();
            let _ = validate_archive_entry_name(&name_bytes)?;
            children.push((name_bytes, entry.path()));
        }
        children.sort_by(|left, right| left.0.cmp(&right.0));

        let mut dir_writer = node.directory().map_err(|source| DistributedCaStoreError::Io {
            context: format!("open-nar-dir:{}", path.display()),
            source,
        })?;
        for (name_bytes, child_path) in children {
            let child_node = dir_writer.entry(&name_bytes).map_err(|source| DistributedCaStoreError::Io {
                context: format!("write-nar-entry:{}", child_path.display()),
                source,
            })?;
            write_nar_node(&child_path, child_node, depth.saturating_add(1), entry_count)?;
        }
        dir_writer.close().map_err(|source| DistributedCaStoreError::Io {
            context: format!("close-nar-dir:{}", path.display()),
            source,
        })?;
        return Ok(());
    }

    Err(DistributedCaStoreError::InvalidArchive(format!(
        "unsupported special filesystem entry at {}",
        path.display()
    )))
}

#[cfg(unix)]
fn is_metadata_executable(meta: &fs::Metadata) -> bool {
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_metadata_executable(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn os_str_to_bytes(os: &OsStr) -> Result<&[u8], DistributedCaStoreError> {
    Ok(os.as_bytes())
}

#[cfg(not(unix))]
fn os_str_to_bytes(os: &OsStr) -> Result<&[u8], DistributedCaStoreError> {
    os.to_str()
        .map(str::as_bytes)
        .ok_or_else(|| DistributedCaStoreError::InvalidArchive("non-UTF-8 path bytes".to_string()))
}

/// Materialize canonical NAR `bytes` into `dest` after fail-closed BLAKE3 verification,
/// path-traversal rejection, symlink-escape rejection, and atomic sibling rename.
///
/// If `dest` does not exist and any verification check fails, `dest` is never created or
/// modified. If `dest` already exists with a matching canonical BLAKE3 digest, this function
/// returns `Ok(())` idempotently.
pub fn materialize_store_path_verified(
    bytes: &[u8],
    dest: &Path,
    expected_blake3: &str,
) -> Result<(), DistributedCaStoreError> {
    let _ = validate_blake3_hex(expected_blake3)?;
    let _ = extract_safe_basename(dest)?;
    let parent = dest.parent().filter(|parent| !parent.as_os_str().is_empty()).ok_or_else(|| {
        DistributedCaStoreError::InvalidPath {
            path: dest.display().to_string(),
            reason: "destination path has no parent directory".to_string(),
        }
    })?;

    let actual_blake3 = blake3::hash(bytes).to_hex().to_string();
    if !constant_time_eq(actual_blake3.as_bytes(), expected_blake3.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "materialize-archive".to_string(),
            expected: expected_blake3.to_string(),
            actual: actual_blake3,
        });
    }

    if fs::symlink_metadata(dest).is_ok() {
        let existing_nar = serialize_store_path_canonical(dest)?;
        let existing_digest = blake3::hash(&existing_nar).to_hex().to_string();
        if constant_time_eq(existing_digest.as_bytes(), expected_blake3.as_bytes()) {
            return Ok(());
        }
        return Err(DistributedCaStoreError::AlreadyExistsWithMismatch {
            dest: dest.display().to_string(),
            expected: expected_blake3.to_string(),
            actual: existing_digest,
        });
    }

    fs::create_dir_all(parent).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-dest-parent:{}", parent.display()),
        source,
    })?;
    let stage_dir = Builder::new().prefix(".mantle-ca-stage-").tempdir_in(parent).map_err(|source| {
        DistributedCaStoreError::Io {
            context: format!("create-stage-dir:{}", parent.display()),
            source,
        }
    })?;
    let staged_root = stage_dir.path().join("payload");

    let mut cursor = Cursor::new(bytes);
    {
        let dyn_reader: &mut (dyn BufRead + Send) = &mut cursor;
        let root_node = nix_compat::nar::reader::open(dyn_reader)
            .map_err(|error| DistributedCaStoreError::InvalidArchive(format!("open NAR stream failed: {error}")))?;
        let mut entry_count: usize = 0;
        extract_nar_node_verified(root_node, Path::new(""), dest, &staged_root, 0, &mut entry_count)?;
    }

    let consumed = usize::try_from(cursor.position()).unwrap_or(usize::MAX);
    if consumed != bytes.len() {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "trailing bytes after NAR root: consumed {consumed} of {}",
            bytes.len()
        )));
    }

    match fs::rename(&staged_root, dest) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            if fs::symlink_metadata(dest).is_ok() {
                let existing_nar = serialize_store_path_canonical(dest)?;
                let existing_digest = blake3::hash(&existing_nar).to_hex().to_string();
                if constant_time_eq(existing_digest.as_bytes(), expected_blake3.as_bytes()) {
                    return Ok(());
                }
            }
            Err(DistributedCaStoreError::Io {
                context: format!("atomic-rename-to-dest:{}", dest.display()),
                source: rename_err,
            })
        }
    }
}

fn extract_nar_node_verified(
    node: nix_compat::nar::reader::Node<'_, '_>,
    rel_parent: &Path,
    final_dest_root: &Path,
    staged_path: &Path,
    depth: usize,
    entry_count: &mut usize,
) -> Result<(), DistributedCaStoreError> {
    if depth > MAX_CLOSURE_TREE_DEPTH {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "extract.tree_depth".to_string(),
            actual: u64::try_from(depth).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_DEPTH).unwrap_or(u64::MAX),
        });
    }
    *entry_count = entry_count.saturating_add(1);
    if *entry_count > MAX_CLOSURE_TREE_ENTRIES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "extract.tree_entries".to_string(),
            actual: u64::try_from(*entry_count).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_ENTRIES).unwrap_or(u64::MAX),
        });
    }

    match node {
        nix_compat::nar::reader::Node::Symlink { target } => {
            validate_symlink_target_within_dest(rel_parent, &target, final_dest_root)?;
            create_symlink_bytes(&target, staged_path)?;
        }
        nix_compat::nar::reader::Node::File { executable, mut reader } => {
            let file = File::create_new(staged_path).map_err(|source| DistributedCaStoreError::Io {
                context: format!("create-staged-file:{}", staged_path.display()),
                source,
            })?;
            let mut writer = BufWriter::new(file);
            reader.copy(&mut writer).map_err(|source| DistributedCaStoreError::Io {
                context: format!("copy-staged-file:{}", staged_path.display()),
                source,
            })?;
            let file = writer.into_inner().map_err(|err| DistributedCaStoreError::Io {
                context: format!("flush-staged-file:{}", staged_path.display()),
                source: err.into_error(),
            })?;
            set_file_executable_mode(&file, executable, staged_path)?;
        }
        nix_compat::nar::reader::Node::Directory(mut dir_reader) => {
            fs::create_dir(staged_path).map_err(|source| DistributedCaStoreError::Io {
                context: format!("create-staged-dir:{}", staged_path.display()),
                source,
            })?;
            while let Some(entry) = dir_reader.next().map_err(|error| {
                if error.kind() == std::io::ErrorKind::InvalidData {
                    DistributedCaStoreError::PathTraversal {
                        entry: format!("invalid NAR directory entry under '{}': {error}", rel_parent.display()),
                    }
                } else {
                    DistributedCaStoreError::InvalidArchive(format!("read NAR directory entry failed: {error}"))
                }
            })? {
                let nix_compat::nar::reader::Entry { name, node } = entry;
                let safe_name = validate_archive_entry_name(name)?;
                let child_rel_parent = if depth == 0 && rel_parent.as_os_str().is_empty() {
                    PathBuf::new()
                } else {
                    rel_parent.to_path_buf()
                };
                let next_rel_for_child = match &node {
                    nix_compat::nar::reader::Node::Directory(_) => child_rel_parent.join(safe_name),
                    nix_compat::nar::reader::Node::File { .. } | nix_compat::nar::reader::Node::Symlink { .. } => {
                        child_rel_parent
                    }
                };
                let child_staged = staged_path.join(safe_name);
                extract_nar_node_verified(
                    node,
                    &next_rel_for_child,
                    final_dest_root,
                    &child_staged,
                    depth.saturating_add(1),
                    entry_count,
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink_bytes(target: &[u8], dest: &Path) -> Result<(), DistributedCaStoreError> {
    std::os::unix::fs::symlink(OsStr::from_bytes(target), dest).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-staged-symlink:{}", dest.display()),
        source,
    })
}

#[cfg(not(unix))]
fn create_symlink_bytes(_target: &[u8], dest: &Path) -> Result<(), DistributedCaStoreError> {
    Err(DistributedCaStoreError::InvalidArchive(format!(
        "symlinks unsupported on this target: {}",
        dest.display()
    )))
}

#[cfg(unix)]
fn set_file_executable_mode(file: &File, is_executable: bool, path: &Path) -> Result<(), DistributedCaStoreError> {
    let mode = if is_executable { 0o755 } else { 0o644 };
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|source| DistributedCaStoreError::Io {
            context: format!("chmod-staged-file:{}", path.display()),
            source,
        })
}

#[cfg(not(unix))]
fn set_file_executable_mode(_file: &File, _is_executable: bool, _path: &Path) -> Result<(), DistributedCaStoreError> {
    Ok(())
}

/// Parse an HTTP base URL into `(host, port, base_path_prefix)`.
pub fn parse_http_base_url(raw_url: &str) -> Result<(String, u16, String), DistributedCaStoreError> {
    let parsed = Url::parse(raw_url)
        .map_err(|error| DistributedCaStoreError::HttpTransport(format!("invalid CAS URL '{raw_url}': {error}")))?;
    if parsed.scheme() != "http" {
        return Err(DistributedCaStoreError::HttpTransport(format!(
            "unsupported CAS URL scheme '{}', expected 'http'",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| DistributedCaStoreError::HttpTransport(format!("CAS URL '{raw_url}' missing host")))?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let prefix = parsed.path().trim_end_matches('/').to_string();
    Ok((host, port, prefix))
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

const MAX_UCAN_TOKEN_FILE_BYTES: u64 = 32_768;

fn load_optional_ucan_token_from_env() -> Result<Option<String>, DistributedCaStoreError> {
    let raw = match std::env::var("MANTLE_CAS_UCAN_TOKEN") {
        Ok(val) if !val.trim().is_empty() => val,
        Ok(_) | Err(std::env::VarError::NotPresent) => match std::env::var("MANTLE_CAS_UCAN_TOKEN_FILE") {
            Ok(path) if !path.trim().is_empty() => {
                let file = File::open(path.trim()).map_err(|err| {
                    DistributedCaStoreError::HttpTransport(format!("open MANTLE_CAS_UCAN_TOKEN_FILE: {err}"))
                })?;
                let mut buf = Vec::new();
                file.take(MAX_UCAN_TOKEN_FILE_BYTES.saturating_add(1)).read_to_end(&mut buf).map_err(|err| {
                    DistributedCaStoreError::HttpTransport(format!("read MANTLE_CAS_UCAN_TOKEN_FILE: {err}"))
                })?;
                if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_UCAN_TOKEN_FILE_BYTES {
                    return Err(DistributedCaStoreError::HttpTransport(
                        "MANTLE_CAS_UCAN_TOKEN_FILE exceeds 32 KiB limit".to_string(),
                    ));
                }
                let text = String::from_utf8(buf).map_err(|_| {
                    DistributedCaStoreError::HttpTransport("MANTLE_CAS_UCAN_TOKEN_FILE is not valid UTF-8".to_string())
                })?;
                if text.trim().is_empty() {
                    return Err(DistributedCaStoreError::HttpTransport(
                        "MANTLE_CAS_UCAN_TOKEN_FILE is empty".to_string(),
                    ));
                }
                text
            }
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(DistributedCaStoreError::HttpTransport(
                    "MANTLE_CAS_UCAN_TOKEN_FILE is not valid UTF-8".to_string(),
                ));
            }
        },
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(DistributedCaStoreError::HttpTransport("MANTLE_CAS_UCAN_TOKEN is not valid UTF-8".to_string()));
        }
    };
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Err(DistributedCaStoreError::HttpTransport(
            "MANTLE_CAS_UCAN_TOKEN contains forbidden CR/LF/NUL byte".to_string(),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn send_cas_http_request(
    cas_url: &str,
    method: &str,
    path: &str,
    body: &[u8],
    content_type: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, DistributedCaStoreError> {
    let (host, port, prefix) = parse_http_base_url(cas_url)?;
    let full_path = if prefix.is_empty() {
        path.to_string()
    } else {
        format!("{prefix}{path}")
    };
    let addr = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|error| DistributedCaStoreError::HttpTransport(format!("resolve {host}:{port}: {error}")))?
        .next()
        .ok_or_else(|| DistributedCaStoreError::HttpTransport(format!("no socket addresses for {host}:{port}")))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| DistributedCaStoreError::HttpTransport(format!("connect {addr}: {error}")))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut header = format!("{method} {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n");
    if let Some(ct) = content_type {
        header.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if method == "PUT" || !body.is_empty() {
        header.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if method == "PUT" {
        if let Some(ucan) = load_optional_ucan_token_from_env()? {
            header.push_str(&format!("Authorization: Ucan {ucan}\r\n"));
        } else if let Ok(token) = std::env::var("MANTLE_CAS_PUT_TOKEN")
            && !token.trim().is_empty()
        {
            header.push_str(&format!("Authorization: Bearer {}\r\n", token.trim()));
        }
    }
    header.push_str("\r\n");

    stream
        .write_all(header.as_bytes())
        .map_err(|error| DistributedCaStoreError::HttpTransport(format!("write request headers: {error}")))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|error| DistributedCaStoreError::HttpTransport(format!("write request body: {error}")))?;
    }
    stream
        .flush()
        .map_err(|error| DistributedCaStoreError::HttpTransport(format!("flush request: {error}")))?;

    read_http_response(&mut stream)
}

fn read_http_response(stream: &mut TcpStream) -> Result<HttpResponse, DistributedCaStoreError> {
    let mut header_buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 4_096];
    let header_end = loop {
        let n = stream
            .read(&mut chunk)
            .map_err(|error| DistributedCaStoreError::HttpTransport(format!("read response headers: {error}")))?;
        if n == 0 {
            return Err(DistributedCaStoreError::HttpTransport(
                "unexpected EOF while reading HTTP response headers".to_string(),
            ));
        }
        header_buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_terminator(&header_buf) {
            break pos;
        }
        if header_buf.len() > MAX_HTTP_RESPONSE_HEADER_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "http.response_headers".to_string(),
                actual: u64::try_from(header_buf.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_HTTP_RESPONSE_HEADER_BYTES).unwrap_or(u64::MAX),
            });
        }
    };

    let header_text = std::str::from_utf8(&header_buf[..header_end])
        .map_err(|_| DistributedCaStoreError::HttpTransport("HTTP response headers are not valid UTF-8".to_string()))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| DistributedCaStoreError::HttpTransport("empty HTTP response status line".to_string()))?;
    let status =
        status_line.split_whitespace().nth(1).and_then(|code| code.parse::<u16>().ok()).ok_or_else(|| {
            DistributedCaStoreError::HttpTransport(format!("malformed HTTP status line '{status_line}'"))
        })?;

    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = val.trim().parse::<usize>().map_err(|_| {
                DistributedCaStoreError::HttpTransport(format!("invalid Content-Length header '{val}'"))
            })?;
            content_length = Some(parsed);
        }
    }

    let body_start = header_end.saturating_add(4);
    let mut body = header_buf[body_start..].to_vec();
    if let Some(expected_len) = content_length {
        if expected_len > MAX_CAS_HTTP_RESPONSE_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "http.response_body".to_string(),
                actual: u64::try_from(expected_len).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_CAS_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX),
            });
        }
        if body.len() > expected_len {
            body.truncate(expected_len);
        }
        while body.len() < expected_len {
            let remaining = expected_len.saturating_sub(body.len());
            let to_read = remaining.min(chunk.len());
            let n = stream
                .read(&mut chunk[..to_read])
                .map_err(|error| DistributedCaStoreError::HttpTransport(format!("read response body: {error}")))?;
            if n == 0 {
                return Err(DistributedCaStoreError::HttpTransport(format!(
                    "truncated HTTP body: got {} of {expected_len} bytes",
                    body.len()
                )));
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else {
        let cap = MAX_CAS_HTTP_RESPONSE_BYTES.saturating_add(1);
        loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|error| DistributedCaStoreError::HttpTransport(format!("read response body: {error}")))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() >= cap {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "http.response_body".to_string(),
                    actual: u64::try_from(body.len()).unwrap_or(u64::MAX),
                    max: u64::try_from(MAX_CAS_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX),
                });
            }
        }
    }

    Ok(HttpResponse { status, body })
}

fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Probe `<cas-url>/v1/cas/health` and return a structured [`CasHealthReport`].
#[must_use]
pub fn check_cas_http_health(cas_url: &str, timeout: Duration) -> CasHealthReport {
    match send_cas_http_request(cas_url, "GET", "/v1/cas/health", &[], None, timeout) {
        Ok(resp) => {
            let service = serde_json::from_slice::<serde_json::Value>(&resp.body)
                .ok()
                .and_then(|val| val.get("service").and_then(serde_json::Value::as_str).map(String::from));
            let is_healthy = resp.status == 200;
            let detail = if is_healthy {
                None
            } else {
                Some(String::from_utf8_lossy(&resp.body).into_owned())
            };
            CasHealthReport {
                cas_url: cas_url.to_string(),
                healthy: is_healthy,
                status_code: Some(resp.status),
                service,
                detail,
            }
        }
        Err(error) => CasHealthReport {
            cas_url: cas_url.to_string(),
            healthy: false,
            status_code: None,
            service: None,
            detail: Some(error.to_string()),
        },
    }
}

/// Fetch a BLAKE3 content-addressed object from `<cas-url>/v1/cas/objects/<digest_hex>`,
/// verifying the returned bytes against `digest_hex` fail-closed.
pub fn cas_http_get_object(
    cas_url: &str,
    digest_hex: &str,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, DistributedCaStoreError> {
    let _ = validate_blake3_hex(digest_hex)?;
    let path = format!("/v1/cas/objects/{digest_hex}");
    let resp = send_cas_http_request(cas_url, "GET", &path, &[], None, timeout)?;
    if resp.status == 404 {
        return Ok(None);
    }
    if resp.status != 200 {
        return Err(DistributedCaStoreError::HttpStatus {
            status: resp.status,
            path,
            detail: String::from_utf8_lossy(&resp.body).into_owned(),
        });
    }
    let actual = blake3::hash(&resp.body).to_hex().to_string();
    if !constant_time_eq(actual.as_bytes(), digest_hex.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("cas-http-get-object:{digest_hex}"),
            expected: digest_hex.to_string(),
            actual,
        });
    }
    Ok(Some(resp.body))
}

/// Store a BLAKE3 content-addressed object at `<cas-url>/v1/cas/objects/<digest_hex>`.
pub fn cas_http_put_object(
    cas_url: &str,
    digest_hex: &str,
    bytes: &[u8],
    timeout: Duration,
) -> Result<(), DistributedCaStoreError> {
    let _ = validate_blake3_hex(digest_hex)?;
    let actual = blake3::hash(bytes).to_hex().to_string();
    if !constant_time_eq(actual.as_bytes(), digest_hex.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "cas-http-put-object".to_string(),
            expected: digest_hex.to_string(),
            actual,
        });
    }
    let path = format!("/v1/cas/objects/{digest_hex}");
    let resp = send_cas_http_request(cas_url, "PUT", &path, bytes, Some("application/octet-stream"), timeout)?;
    if matches!(resp.status, 200 | 201 | 204) {
        return Ok(());
    }
    Err(DistributedCaStoreError::HttpStatus {
        status: resp.status,
        path,
        detail: String::from_utf8_lossy(&resp.body).into_owned(),
    })
}

/// Fetch a keyed closure manifest from `<cas-url>/v1/cas/narinfo/<store_hash32>.json`.
pub fn cas_http_get_narinfo(
    cas_url: &str,
    store_hash32: &str,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, DistributedCaStoreError> {
    let _ = validate_store_hash32(store_hash32)?;
    let path = format!("/v1/cas/narinfo/{store_hash32}.json");
    let resp = send_cas_http_request(cas_url, "GET", &path, &[], None, timeout)?;
    if resp.status == 404 {
        return Ok(None);
    }
    if resp.status != 200 {
        return Err(DistributedCaStoreError::HttpStatus {
            status: resp.status,
            path,
            detail: String::from_utf8_lossy(&resp.body).into_owned(),
        });
    }
    if resp.body.len() > MAX_MANIFEST_JSON_BYTES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "cas-http-get-narinfo".to_string(),
            actual: u64::try_from(resp.body.len()).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
        });
    }
    Ok(Some(resp.body))
}

/// Index a closure manifest at `<cas-url>/v1/cas/narinfo/<store_hash32>.json`.
pub fn cas_http_put_narinfo(
    cas_url: &str,
    store_hash32: &str,
    manifest_json: &[u8],
    timeout: Duration,
) -> Result<(), DistributedCaStoreError> {
    let _ = validate_store_hash32(store_hash32)?;
    if manifest_json.len() > MAX_MANIFEST_JSON_BYTES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "cas-http-put-narinfo".to_string(),
            actual: u64::try_from(manifest_json.len()).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
        });
    }
    let path = format!("/v1/cas/narinfo/{store_hash32}.json");
    let resp = send_cas_http_request(cas_url, "PUT", &path, manifest_json, Some("application/json"), timeout)?;
    if resp.status == 200 || resp.status == 201 {
        return Ok(());
    }
    Err(DistributedCaStoreError::HttpStatus {
        status: resp.status,
        path,
        detail: String::from_utf8_lossy(&resp.body).into_owned(),
    })
}

/// Publish a local store path into Aspen CAS:
/// 1. Deterministically serializes `store_path` to canonical NAR bytes.
/// 2. Chunks the archive with FastCDC (`crunch_delta_core::fastcdc`).
/// 3. Deduplicates intra-closure chunks and idempotently PUTs each unique chunk to
///    `<cas-url>/v1/cas/objects/<b3>` without triggering read-through pre-GETs.
/// 4. PUTs the `StoreClosureManifest` to `<cas-url>/v1/cas/objects/<manifest_b3>` AND indexes it at
///    `<cas-url>/v1/cas/narinfo/<store_hash32>.json`.
pub fn publish_store_path_to_cas(
    store_path: &Path,
    cas_url: &str,
    timeout: Duration,
) -> Result<PublishReceipt, DistributedCaStoreError> {
    let nar_bytes = serialize_store_path_canonical(store_path)?;
    let nar_hash = blake3::hash(&nar_bytes);
    let store_hash32 = extract_or_derive_store_hash32(store_path, nar_hash.as_bytes())?;
    let store_path_str = store_path.display().to_string();
    let manifest = build_store_closure_manifest(&store_path_str, &store_hash32, &nar_bytes, Vec::new())?;

    let mut seen_digests: BTreeSet<String> = BTreeSet::new();
    let mut dedup_reused_chunks: u64 = 0;

    for chunk in &manifest.chunks {
        if seen_digests.contains(&chunk.blake3) {
            dedup_reused_chunks = dedup_reused_chunks.saturating_add(1);
            continue;
        }
        let start = usize::try_from(chunk.offset)
            .map_err(|_| DistributedCaStoreError::InvalidArchive("chunk offset overflow".to_string()))?;
        let len = usize::try_from(chunk.length)
            .map_err(|_| DistributedCaStoreError::InvalidArchive("chunk length overflow".to_string()))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| DistributedCaStoreError::InvalidArchive("chunk end overflow".to_string()))?;
        let chunk_slice = nar_bytes
            .get(start..end)
            .ok_or_else(|| DistributedCaStoreError::InvalidArchive("chunk slice out of bounds".to_string()))?;

        // Content-addressed PUT is idempotent on CasHttpServer; skip any pre-GET so missing chunks
        // never trigger slow peer read-through fanout.
        cas_http_put_object(cas_url, &chunk.blake3, chunk_slice, timeout)?;
        let _ = seen_digests.insert(chunk.blake3.clone());
    }

    let manifest_bytes = manifest.to_canonical_json_bytes()?;
    let manifest_blake3 = blake3::hash(&manifest_bytes).to_hex().to_string();
    cas_http_put_object(cas_url, &manifest_blake3, &manifest_bytes, timeout)?;
    cas_http_put_narinfo(cas_url, &manifest.store_hash32, &manifest_bytes, timeout)?;

    Ok(PublishReceipt {
        schema: STORE_PUBLISH_RECEIPT_SCHEMA.to_string(),
        store_path: manifest.store_path,
        store_hash32: manifest.store_hash32,
        manifest_blake3,
        nar_blake3: manifest.nar_blake3,
        chunk_count: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
        total_bytes: manifest.total_bytes,
        dedup_reused_chunks,
    })
}

/// Fetch a store path closure from Aspen CAS HTTP without peer fallback.
pub fn fetch_store_path_from_cas(
    store_ref: &str,
    cas_url: &str,
    dest_store: &Path,
    timeout: Duration,
) -> Result<FetchReceipt, DistributedCaStoreError> {
    fetch_store_path_with_fallback(store_ref, cas_url, dest_store, timeout, |_hash32| Ok(None), |_digest| Ok(None))
}

/// Fetch a store path closure from Aspen CAS HTTP with pluggable peer fallback closures
/// (used by the CLI shell to fall back to Iroh QUIC peers on miss/outage).
///
/// Verifies every chunk BLAKE3 digest AND the reassembled archive BLAKE3 digest fail-closed
/// before atomically materializing into `<dest_store>/<basename>`.
pub fn fetch_store_path_with_fallback<FM, FC>(
    store_ref: &str,
    cas_url: &str,
    dest_store: &Path,
    timeout: Duration,
    mut fallback_manifest: FM,
    mut fallback_chunk: FC,
) -> Result<FetchReceipt, DistributedCaStoreError>
where
    FM: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
    FC: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
{
    let store_hash32 = parse_store_hash32_ref(store_ref)?;
    let (mut source_label, manifest_bytes) = match cas_http_get_narinfo(cas_url, &store_hash32, timeout) {
        Ok(Some(bytes)) => ("cas-http".to_string(), bytes),
        Ok(None) | Err(DistributedCaStoreError::HttpTransport(_)) => match fallback_manifest(&store_hash32)? {
            Some((peer_source, bytes)) => (peer_source, bytes),
            None => {
                return Err(DistributedCaStoreError::NotFound(format!("narinfo/{store_hash32}.json")));
            }
        },
        Err(error) => return Err(error),
    };

    let manifest = StoreClosureManifest::from_json_bytes_verified(&manifest_bytes)?;
    if manifest.store_hash32 != store_hash32 {
        return Err(DistributedCaStoreError::InvalidManifest(format!(
            "manifest store_hash32 '{}' does not match requested '{store_hash32}'",
            manifest.store_hash32
        )));
    }
    let manifest_blake3 = blake3::hash(&manifest_bytes).to_hex().to_string();
    let basename = manifest.basename()?;
    let dest_path = dest_store.join(basename);

    if fs::symlink_metadata(&dest_path).is_ok() {
        let existing_nar = serialize_store_path_canonical(&dest_path)?;
        let existing_digest = blake3::hash(&existing_nar).to_hex().to_string();
        if constant_time_eq(existing_digest.as_bytes(), manifest.nar_blake3.as_bytes()) {
            return Ok(FetchReceipt {
                schema: STORE_FETCH_RECEIPT_SCHEMA.to_string(),
                store_path: manifest.store_path,
                store_hash32: manifest.store_hash32,
                dest_path: dest_path.display().to_string(),
                manifest_blake3,
                nar_blake3: manifest.nar_blake3,
                chunk_count: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
                total_bytes: manifest.total_bytes,
                fetched_chunks: 0,
                source: "local-idempotent".to_string(),
                already_present: true,
            });
        }
        return Err(DistributedCaStoreError::AlreadyExistsWithMismatch {
            dest: dest_path.display().to_string(),
            expected: manifest.nar_blake3,
            actual: existing_digest,
        });
    }

    let mut chunk_cache: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut chunk_payloads: Vec<Vec<u8>> = Vec::with_capacity(manifest.chunks.len());
    let mut fetched_chunks: u64 = 0;

    for chunk in &manifest.chunks {
        if let Some(cached) = chunk_cache.get(&chunk.blake3) {
            chunk_payloads.push(cached.clone());
            continue;
        }
        let fetched = match cas_http_get_object(cas_url, &chunk.blake3, timeout) {
            Ok(Some(bytes)) => bytes,
            Ok(None) | Err(DistributedCaStoreError::HttpTransport(_)) => match fallback_chunk(&chunk.blake3)? {
                Some((peer_source, bytes)) => {
                    source_label = peer_source;
                    bytes
                }
                None => {
                    return Err(DistributedCaStoreError::NotFound(format!("objects/{}", chunk.blake3)));
                }
            },
            Err(error) => return Err(error),
        };
        let actual_digest = blake3::hash(&fetched).to_hex().to_string();
        if !constant_time_eq(actual_digest.as_bytes(), chunk.blake3.as_bytes()) {
            return Err(DistributedCaStoreError::DigestMismatch {
                context: format!("fetched-chunk:{}", chunk.blake3),
                expected: chunk.blake3.clone(),
                actual: actual_digest,
            });
        }
        fetched_chunks = fetched_chunks.saturating_add(1);
        let _ = chunk_cache.insert(chunk.blake3.clone(), fetched.clone());
        chunk_payloads.push(fetched);
    }

    let archive_bytes = reassemble_and_verify_chunks(&manifest, &chunk_payloads)?;
    materialize_store_path_verified(&archive_bytes, &dest_path, &manifest.nar_blake3)?;

    Ok(FetchReceipt {
        schema: STORE_FETCH_RECEIPT_SCHEMA.to_string(),
        store_path: manifest.store_path,
        store_hash32: manifest.store_hash32,
        dest_path: dest_path.display().to_string(),
        manifest_blake3,
        nar_blake3: manifest.nar_blake3,
        chunk_count: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
        total_bytes: manifest.total_bytes,
        fetched_chunks,
        source: source_label,
        already_present: false,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::thread;

    use super::*;

    struct MockCasHttpState {
        objects: HashMap<String, Vec<u8>>,
        narinfo: HashMap<String, Vec<u8>>,
        object_get_requests: u64,
        object_put_requests: u64,
        fail_object_get: bool,
        object_put_status: u16,
    }

    struct MockCasHttpServer {
        url: String,
        state: Arc<Mutex<MockCasHttpState>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockCasHttpServer {
        fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock CAS");
            let addr = listener.local_addr().expect("local addr");
            listener.set_nonblocking(true).expect("set nonblocking");
            let state = Arc::new(Mutex::new(MockCasHttpState {
                objects: HashMap::new(),
                narinfo: HashMap::new(),
                object_get_requests: 0,
                object_put_requests: 0,
                fail_object_get: false,
                object_put_status: 200,
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let state_bg = Arc::clone(&state);
            let stop_bg = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            handle_mock_cas_connection(&mut stream, &state_bg);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://{addr}"),
                state,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockCasHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_mock_cas_connection(stream: &mut TcpStream, state: &Arc<Mutex<MockCasHttpState>>) {
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 4_096];
        let header_end = loop {
            let Ok(n) = stream.read(&mut tmp) else {
                return;
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_terminator(&buf) {
                break pos;
            }
        };
        let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_str.split("\r\n");
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let content_len: usize = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buf[header_end.saturating_add(4)..].to_vec();
        while body.len() < content_len {
            let Ok(n) = stream.read(&mut tmp) else {
                return;
            };
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);

        if method == "GET" && path == "/v1/cas/health" {
            let resp_body = br#"{"status":"ok","service":"mantle-cas-http"}"#;
            write_mock_response(stream, 200, "OK", "application/json", resp_body);
            return;
        }
        if let Some(digest) = path.strip_prefix("/v1/cas/objects/") {
            let mut guard = state.lock().expect("lock mock CAS");
            match method {
                "GET" => {
                    guard.object_get_requests = guard.object_get_requests.saturating_add(1);
                    if guard.fail_object_get {
                        write_mock_response(
                            stream,
                            503,
                            "Service Unavailable",
                            "application/json",
                            br#"{"error":"peer-read-through-timeout"}"#,
                        );
                    } else {
                        match guard.objects.get(digest) {
                            Some(bytes) => write_mock_response(stream, 200, "OK", "application/octet-stream", bytes),
                            None => write_mock_response(stream, 404, "Not Found", "application/json", b"{}"),
                        }
                    }
                }
                "PUT" => {
                    guard.object_put_requests = guard.object_put_requests.saturating_add(1);
                    let _ = guard.objects.insert(digest.to_string(), body);
                    match guard.object_put_status {
                        201 => {
                            write_mock_response(stream, 201, "Created", "application/json", br#"{"status":"stored"}"#)
                        }
                        204 => write_mock_response(stream, 204, "No Content", "application/json", b""),
                        _ => write_mock_response(stream, 200, "OK", "application/json", br#"{"status":"stored"}"#),
                    }
                }
                _ => write_mock_response(stream, 405, "Method Not Allowed", "application/json", b"{}"),
            }
            return;
        }
        if let Some(rest) = path.strip_prefix("/v1/cas/narinfo/")
            && let Some(hash32) = rest.strip_suffix(".json")
        {
            let mut guard = state.lock().expect("lock mock CAS");
            match method {
                "GET" => match guard.narinfo.get(hash32) {
                    Some(bytes) => write_mock_response(stream, 200, "OK", "application/json", bytes),
                    None => write_mock_response(stream, 404, "Not Found", "application/json", b"{}"),
                },
                "PUT" => {
                    let _ = guard.narinfo.insert(hash32.to_string(), body);
                    write_mock_response(stream, 200, "OK", "application/json", br#"{"status":"stored"}"#);
                }
                _ => write_mock_response(stream, 405, "Method Not Allowed", "application/json", b"{}"),
            }
            return;
        }
        write_mock_response(stream, 404, "Not Found", "application/json", b"{}");
    }

    fn write_mock_response(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
        let header = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn write_nar_string(out: &mut Vec<u8>, data: &[u8]) {
        let len_u64 = u64::try_from(data.len()).expect("len fits u64");
        out.extend_from_slice(&len_u64.to_le_bytes());
        out.extend_from_slice(data);
        let pad = (8 - (data.len() % 8)) % 8;
        out.extend(std::iter::repeat_n(0_u8, pad));
    }

    fn craft_nar_with_entry_name(entry_name: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for tok in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"directory",
            b"entry",
            b"(",
            b"name",
            entry_name,
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"evil",
            b")",
            b")",
            b")",
        ] {
            write_nar_string(&mut out, tok);
        }
        out
    }

    #[test]
    fn publish_remove_fetch_preserves_contents_and_executable_mode() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");

        let pkg_name = "0123456789abcdfghijklmnpqrsvwxyz-demo-pkg-1.0";
        let pkg_dir = store_dir.join(pkg_name);
        fs::create_dir_all(pkg_dir.join("bin")).expect("create bin");
        fs::create_dir_all(pkg_dir.join("share")).expect("create share");

        let bin_path = pkg_dir.join("bin/demo");
        let mut bin_bytes = b"#!/usr/bin/env nu\nprint 'hello'\n".to_vec();
        bin_bytes.extend((0_u32..80_000).map(|idx| (idx.wrapping_mul(2_654_435_761) >> 24) as u8));
        fs::write(&bin_path, &bin_bytes).expect("write executable");
        #[cfg(unix)]
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("chmod +x");

        let doc_path = pkg_dir.join("share/readme.txt");
        let doc_bytes = b"deterministic content-addressed store payload\n";
        fs::write(&doc_path, doc_bytes).expect("write doc");

        #[cfg(unix)]
        std::os::unix::fs::symlink("../bin/demo", pkg_dir.join("share/demo-link")).expect("create internal symlink");

        let timeout = Duration::from_secs(5);
        let pub_receipt = publish_store_path_to_cas(&pkg_dir, &server.url, timeout).expect("publish");
        assert_eq!(pub_receipt.store_hash32, "0123456789abcdfghijklmnpqrsvwxyz");
        assert!(pub_receipt.chunk_count >= 2, "40 KiB payload should span multiple FastCDC chunks");
        assert_eq!(pub_receipt.dedup_reused_chunks, 0);

        let pub_again = publish_store_path_to_cas(&pkg_dir, &server.url, timeout).expect("re-publish idempotent");
        assert_eq!(pub_again.nar_blake3, pub_receipt.nar_blake3);
        assert_eq!(pub_again.manifest_blake3, pub_receipt.manifest_blake3);
        assert_eq!(pub_again.chunk_count, pub_receipt.chunk_count);
        assert_eq!(pub_again.dedup_reused_chunks, 0);
        assert_eq!(
            server.state.lock().expect("lock mock CAS").object_get_requests,
            0,
            "publish must PUT chunks directly without issuing pre-GET requests"
        );

        fs::remove_dir_all(&pkg_dir).expect("remove original dest");
        assert!(!pkg_dir.exists());

        let fetch_receipt =
            fetch_store_path_from_cas(&pub_receipt.store_hash32, &server.url, &store_dir, timeout).expect("fetch");
        assert!(!fetch_receipt.already_present);
        assert_eq!(fetch_receipt.nar_blake3, pub_receipt.nar_blake3);
        assert_eq!(fetch_receipt.dest_path, pkg_dir.display().to_string());

        assert_eq!(fs::read(&bin_path).expect("read fetched bin"), bin_bytes);
        assert_eq!(fs::read(&doc_path).expect("read fetched doc"), doc_bytes);
        #[cfg(unix)]
        {
            let mode = fs::metadata(&bin_path).expect("stat fetched bin").permissions().mode();
            assert_ne!(mode & 0o111, 0, "executable bit must be preserved");
            let doc_mode = fs::metadata(&doc_path).expect("stat fetched doc").permissions().mode();
            assert_eq!(doc_mode & 0o111, 0, "non-executable file must remain non-executable");
            assert_eq!(
                fs::read_link(pkg_dir.join("share/demo-link")).expect("read internal symlink"),
                PathBuf::from("../bin/demo")
            );
        }

        let idempotent = fetch_store_path_from_cas(&pub_receipt.store_hash32, &server.url, &store_dir, timeout)
            .expect("idempotent fetch");
        assert!(idempotent.already_present);
        assert_eq!(idempotent.fetched_chunks, 0);
        assert_eq!(idempotent.source, "local-idempotent");
    }

    #[test]
    fn publish_republish_is_idempotent_without_pre_get_and_accepts_201_204() {
        let server = MockCasHttpServer::spawn();
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            guard.fail_object_get = true;
            guard.object_put_status = 201;
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");

        let pkg_name = "2123456789abcdfghijklmnpqrsvwxyz-idempotent-put-test";
        let pkg_dir = store_dir.join(pkg_name);
        fs::create_dir_all(&pkg_dir).expect("create pkg dir");
        // Uniform 256 KiB payload spans multiple identical FastCDC chunks to exercise intra-closure dedup.
        let repeated_payload = vec![0x5a_u8; 256 * 1024];
        fs::write(pkg_dir.join("repeated.bin"), &repeated_payload).expect("write repeated payload");

        let timeout = Duration::from_secs(5);
        let first = publish_store_path_to_cas(&pkg_dir, &server.url, timeout)
            .expect("first publish must succeed without issuing object GETs");
        assert!(first.chunk_count >= 2, "expected multiple FastCDC chunks");
        assert!(first.dedup_reused_chunks >= 1, "expected intra-closure duplicate chunks to be counted");
        let expected_puts_per_publish = first.chunk_count - first.dedup_reused_chunks + 1;
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            assert_eq!(guard.object_get_requests, 0, "first publish must not issue any object GET");
            assert_eq!(guard.object_put_requests, expected_puts_per_publish);
            guard.object_put_status = 204;
        }

        let second = publish_store_path_to_cas(&pkg_dir, &server.url, timeout)
            .expect("re-publish must be idempotent without pre-GET and accept 204");
        assert_eq!(second, first);
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            assert_eq!(guard.object_get_requests, 0, "re-publish must not issue any object GET");
            assert_eq!(guard.object_put_requests, expected_puts_per_publish * 2);
            guard.fail_object_get = false;
        }

        fs::remove_dir_all(&pkg_dir).expect("remove local pkg");
        let fetched = fetch_store_path_from_cas(&first.store_hash32, &server.url, &store_dir, timeout)
            .expect("fetch after idempotent re-publish");
        assert_eq!(fetched.nar_blake3, first.nar_blake3);
        assert_eq!(fs::read(pkg_dir.join("repeated.bin")).expect("read fetched payload"), repeated_payload);
    }

    #[test]
    fn tampered_chunk_digest_rejected_fail_closed_before_touching_dest() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let src_store = temp.path().join("src-store");
        let dest_store = temp.path().join("dest-store");
        fs::create_dir_all(&src_store).expect("create src store");
        fs::create_dir_all(&dest_store).expect("create dest store");

        let pkg_name = "1123456789abcdfghijklmnpqrsvwxyz-tamper-test";
        let src_pkg = src_store.join(pkg_name);
        fs::create_dir_all(&src_pkg).expect("create src pkg");
        fs::write(src_pkg.join("payload.bin"), vec![0x5a_u8; 32_768]).expect("write payload");

        let timeout = Duration::from_secs(5);
        let receipt = publish_store_path_to_cas(&src_pkg, &server.url, timeout).expect("publish");

        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            let manifest_raw = guard.narinfo.get(&receipt.store_hash32).expect("manifest stored").clone();
            let manifest = StoreClosureManifest::from_json_bytes_verified(&manifest_raw).expect("valid manifest");
            let first_chunk_id = manifest.chunks[0].blake3.clone();
            let chunk_entry = guard.objects.get_mut(&first_chunk_id).expect("chunk exists");
            chunk_entry[0] ^= 0xff;
        }

        let dest_pkg = dest_store.join(pkg_name);
        let err = fetch_store_path_from_cas(&receipt.store_hash32, &server.url, &dest_store, timeout)
            .expect_err("tampered chunk must fail closed");
        assert!(
            matches!(err, DistributedCaStoreError::DigestMismatch { .. }),
            "expected DigestMismatch, got {err:?}"
        );
        assert!(!dest_pkg.exists(), "dest must never be created on tampered chunk");
    }

    #[test]
    fn path_traversal_entries_in_manifest_and_archive_rejected_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest = temp.path().join("target-pkg");

        // 1. Archive with ".." entry rejected fail-closed before touching dest.
        let evil_nar = craft_nar_with_entry_name(b"..");
        let evil_digest = blake3::hash(&evil_nar).to_hex().to_string();
        let err = materialize_store_path_verified(&evil_nar, &dest, &evil_digest)
            .expect_err("archive with '..' must be rejected");
        assert!(
            matches!(err, DistributedCaStoreError::PathTraversal { .. } | DistributedCaStoreError::InvalidArchive(_)),
            "expected PathTraversal/InvalidArchive, got {err:?}"
        );
        assert!(!dest.exists(), "dest must not exist after rejected traversal archive");

        // 2. Archive with "../escape" entry rejected fail-closed.
        let slash_nar = craft_nar_with_entry_name(b"../escape");
        let slash_digest = blake3::hash(&slash_nar).to_hex().to_string();
        let err_slash = materialize_store_path_verified(&slash_nar, &dest, &slash_digest)
            .expect_err("archive with '../escape' must be rejected");
        assert!(
            matches!(
                err_slash,
                DistributedCaStoreError::PathTraversal { .. } | DistributedCaStoreError::InvalidArchive(_)
            ),
            "expected PathTraversal/InvalidArchive, got {err_slash:?}"
        );
        assert!(!dest.exists());

        // 3. Absolute symlink escaping dest rejected fail-closed.
        let mut sym_nar = Vec::new();
        {
            let root = nix_compat::nar::writer::open(&mut sym_nar).expect("open nar");
            let mut dir = root.directory().expect("dir");
            let entry = dir.entry(b"escape").expect("entry");
            entry.symlink(b"/etc/passwd").expect("symlink");
            dir.close().expect("close");
        }
        let sym_digest = blake3::hash(&sym_nar).to_hex().to_string();
        let sym_err = materialize_store_path_verified(&sym_nar, &dest, &sym_digest)
            .expect_err("absolute escaping symlink must be rejected");
        assert!(
            matches!(sym_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape, got {sym_err:?}"
        );
        assert!(!dest.exists());

        // 4. Relative symlink escaping dest rejected fail-closed.
        let mut rel_sym_nar = Vec::new();
        {
            let root = nix_compat::nar::writer::open(&mut rel_sym_nar).expect("open nar");
            let mut dir = root.directory().expect("dir");
            let entry = dir.entry(b"escape").expect("entry");
            entry.symlink(b"../../outside").expect("symlink");
            dir.close().expect("close");
        }
        let rel_sym_digest = blake3::hash(&rel_sym_nar).to_hex().to_string();
        let rel_sym_err = materialize_store_path_verified(&rel_sym_nar, &dest, &rel_sym_digest)
            .expect_err("relative escaping symlink must be rejected");
        assert!(
            matches!(rel_sym_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape, got {rel_sym_err:?}"
        );
        assert!(!dest.exists());

        // 5. Manifest with traversal store_path rejected fail-closed.
        let bad_manifest = StoreClosureManifest {
            schema: STORE_CLOSURE_MANIFEST_SCHEMA.to_string(),
            store_path: "/nix/store/../../etc/passwd".to_string(),
            store_hash32: "0123456789abcdfghijklmnpqrsvwxyz".to_string(),
            nar_blake3: sym_digest,
            total_bytes: u64::try_from(sym_nar.len()).expect("len"),
            chunks: chunk_bytes_fastcdc(&sym_nar).expect("chunk"),
            references: Vec::new(),
        };
        let manifest_err = bad_manifest.validate().expect_err("manifest with '..' store_path must fail");
        assert!(matches!(manifest_err, DistributedCaStoreError::PathTraversal { .. }));
    }

    #[test]
    fn unify_state_plan_classifies_unified_split_and_offline_states() {
        let unified_healthy = unify_state_plan(&UnifiedStateFacts {
            configured_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
            canonical_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
            state_dir_exists: true,
            state_dir_is_symlink: false,
            state_dir_symlink_target: None,
            local_store_dir: DEFAULT_DEST_STORE_DIR.to_string(),
            local_store_exists: true,
            local_store_entry_count: 42,
            cas_url: DEFAULT_CAS_HTTP_URL.to_string(),
            cas_healthy: true,
            cas_peer_count: 3,
        });
        assert!(unified_healthy.is_unified);
        assert_eq!(unified_healthy.overlay_mode, OverlayStatusMode::UnifiedCasOverlay);
        assert!(unified_healthy.recommendations.is_empty());

        let split_state = unify_state_plan(&UnifiedStateFacts {
            configured_state_dir: "/tmp/legacy-state".to_string(),
            canonical_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
            state_dir_exists: true,
            state_dir_is_symlink: false,
            state_dir_symlink_target: None,
            local_store_dir: DEFAULT_DEST_STORE_DIR.to_string(),
            local_store_exists: true,
            local_store_entry_count: 10,
            cas_url: DEFAULT_CAS_HTTP_URL.to_string(),
            cas_healthy: true,
            cas_peer_count: 2,
        });
        assert!(!split_state.is_unified);
        assert_eq!(split_state.overlay_mode, OverlayStatusMode::SplitStateDirNeedsMigration);
        assert!(!split_state.recommendations.is_empty());

        let cas_down = unify_state_plan(&UnifiedStateFacts {
            configured_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
            canonical_state_dir: UNIFIED_STATE_DIR_DEFAULT.to_string(),
            state_dir_exists: true,
            state_dir_is_symlink: false,
            state_dir_symlink_target: None,
            local_store_dir: DEFAULT_DEST_STORE_DIR.to_string(),
            local_store_exists: true,
            local_store_entry_count: 10,
            cas_url: DEFAULT_CAS_HTTP_URL.to_string(),
            cas_healthy: false,
            cas_peer_count: 0,
        });
        assert!(cas_down.is_unified);
        assert_eq!(cas_down.overlay_mode, OverlayStatusMode::LocalOnlyCasUnavailable);
    }
}
