#![forbid(unsafe_code)]
//! Layer 1: Distributed Lazy Store & Unified Host State Overlay (`mantle ca-store`).
//!
//! Pure-core closure manifest validation, deterministic FastCDC chunking via
//! `crunch_delta_core::fastcdc`, canonical NAR serialization, fail-closed BLAKE3-verified
//! atomic materialization, unified state overlay planning, and Aspen CAS HTTP transport.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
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

use crunch_delta_core::DEFAULT_MAX_DELTA_PAYLOAD_BYTES;
use crunch_delta_core::DEFAULT_ZSTD_COMPRESSION_LEVEL;
use crunch_delta_core::ZSTD_PATCH_HEADER_BYTES;
use crunch_delta_core::ZstdPatchDeltaHeader;
use crunch_delta_core::ZstdPatchLimits;
use crunch_delta_core::blake3_digest;
use crunch_delta_core::compute_patch_window_log;
use crunch_delta_core::fastcdc::FastCdcConfig;
use crunch_delta_core::fastcdc::chunk_bytes;
use crunch_delta_core::verify_delta_payload_digest;
use mantle_store_contract::Blake3Hex;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;
use thiserror::Error;
use url::Url;
use zstd::zstd_safe;
use zstd::zstd_safe::CCtx;
use zstd::zstd_safe::CParameter;
use zstd::zstd_safe::DCtx;
use zstd::zstd_safe::DParameter;
use zstd::zstd_safe::InBuffer;
use zstd::zstd_safe::OutBuffer;

/// Canonical schema version for a distributed CA store closure manifest.
pub const STORE_CLOSURE_MANIFEST_SCHEMA: &str = "mantle.ca-store-closure.v1";

/// Canonical schema version for a publish receipt.
pub const STORE_PUBLISH_RECEIPT_SCHEMA: &str = "mantle.ca-store-publish-receipt.v1";

/// Canonical schema version for a fetch receipt.
pub const STORE_FETCH_RECEIPT_SCHEMA: &str = "mantle.ca-store-fetch-receipt.v1";

/// Canonical schema version for unified host state overlay plans.
pub const UNIFIED_STATE_PLAN_SCHEMA: &str = "mantle.ca-store-state-plan.v1";

/// Canonical schema version for chunked large-blob CA manifests.
pub const CHUNKED_BLOB_MANIFEST_SCHEMA: &str = "mantle.chunked-blob.v1";

/// Canonical schema version for `mantle ca-store put-large` receipts.
pub const LARGE_BLOB_PUT_RECEIPT_SCHEMA: &str = "mantle.chunked-blob-put-receipt.v1";

/// Canonical schema version for `mantle ca-store get-large` receipts.
pub const LARGE_BLOB_GET_RECEIPT_SCHEMA: &str = "mantle.chunked-blob-get-receipt.v1";

/// Canonical schema version for `mantle ca-store verify-large` receipts.
pub const LARGE_BLOB_VERIFY_RECEIPT_SCHEMA: &str = "mantle.chunked-blob-verify-receipt.v1";

/// Canonical schema version for `mantle ca-store unify-blobs` reports.
pub const UNIFY_BLOBS_REPORT_SCHEMA: &str = "mantle.ca-store-unify-blobs.v1";

/// Canonical schema version for `mantle ca-store sync-dir` manifests.
pub const SYNC_DIR_MANIFEST_SCHEMA: &str = "mantle.ca-store-dir-manifest.v1";

/// Canonical schema version for `mantle ca-store sync-dir` receipts.
pub const SYNC_DIR_RECEIPT_SCHEMA: &str = "mantle.ca-store-sync-dir-receipt.v1";

/// Canonical unified host state directory across Mantle and Kiln services.
pub const UNIFIED_STATE_DIR_DEFAULT: &str = "/var/lib/kiln-mantle/state";

/// Canonical unified Aspen CAS directory across Mantle and Kiln services.
pub const UNIFIED_CAS_DIR_DEFAULT: &str = "/var/lib/kiln-mantle/cas";

/// Banned legacy split state directory segments forbidden by [`UnifiedCasBlobPermit::admit`].
pub const LEGACY_SPLIT_STATE_DIR_NAMES: &[&str] = &["rust-cache-state", "mantle-store-state", "eval-daemon-state"];

/// Default loopback Aspen CAS HTTP base URL.
pub const DEFAULT_CAS_HTTP_URL: &str = "http://127.0.0.1:7780";

/// Default destination store directory for materialized store paths.
pub const DEFAULT_DEST_STORE_DIR: &str = "/mantle/store";

/// Default chunk size for streaming large-blob CAS manifests (4 MiB).
pub const DEFAULT_LARGE_BLOB_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Minimum permitted chunk size for large-blob CAS manifests (4 KiB).
pub const MIN_LARGE_BLOB_CHUNK_BYTES: usize = 4 * 1024;

/// Maximum permitted chunk size for large-blob CAS manifests (64 MiB, aligned with
/// `CasHttpServer::MAX_CAS_OBJECT_BYTES`).
pub const MAX_LARGE_BLOB_CHUNK_BYTES: usize = 64 * 1024 * 1024;

/// Maximum chunk count permitted in a [`VerifiedChunkedBlobManifest`] (65,536 * 4 MiB = 256 GiB).
pub const MAX_LARGE_BLOB_CHUNKS: usize = 65_536;

/// Maximum serialized JSON size accepted for a chunked large-blob manifest (16 MiB).
pub const MAX_LARGE_BLOB_MANIFEST_JSON_BYTES: usize = 16 * 1024 * 1024;

/// Default I/O timeout for Aspen CAS HTTP requests.
pub const DEFAULT_CAS_HTTP_TIMEOUT_SECS: u64 = 15;

/// Maximum canonical archive size accepted in bytes (512 MiB).
pub const MAX_CLOSURE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum directory nesting depth during serialization or extraction.
pub const MAX_CLOSURE_TREE_DEPTH: usize = 64;

/// Maximum filesystem entry count during serialization or extraction.
pub const MAX_CLOSURE_TREE_ENTRIES: usize = 100_000;

/// Maximum local blob entries scanned during host-wide `unify-blobs` migration (`2,000,000`).
pub const MAX_UNIFY_BLOBS_ENTRIES: usize = 2_000_000;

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

/// Minimum regular file size in bytes eligible for `delta.v1` (`zstd --patch-from`) encoding (64
/// KiB).
pub const DELTA_MIN_FILE_BYTES: u64 = 64 * 1024;

/// Maximum permitted `delta.v1` patch size as a strict upper percentage of the target file size (`<
/// 80%`).
pub const DELTA_MAX_RATIO_PERCENT: u64 = 80;

/// Maximum top-level store entries scanned when searching a local store directory for a delta basis
/// file.
const MAX_DELTA_BASIS_STORE_ENTRIES: usize = 4_096;

/// Streaming decompression chunk size for `delta.v1` reconstruction.
const DELTA_STREAM_DECOMPRESS_CHUNK_BYTES: usize = 64 * 1024;

/// Upper cap for upfront output vector preallocation during `delta.v1` decompression.
const DELTA_INITIAL_OUTPUT_PREALLOC_CAP_BYTES: usize = 64 * 1024;

/// Maximum total in-memory bytes permitted across `resolved_files` during `delta.v1` fetch
/// (512 MiB, fail-closed).
pub const MAX_DELTA_FETCH_IN_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum chained symlink hops followed during manifest symlink containment validation.
const MAX_SYMLINK_CHAIN_HOPS: usize = 40;

/// Maximum path components expanded while validating a manifest symlink chain.
const MAX_SYMLINK_EXPANSION_COMPONENTS: usize = 1_024;

const fn is_false(value: &bool) -> bool {
    !*value
}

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
    pub blake3: Blake3Hex,
    pub offset: u64,
    pub length: u64,
}

/// Reference to a `delta.v1` (`zstd --patch-from`) patch blob stored in Aspen CAS
/// transforming a local `base_blake3` file into `target_blake3`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeltaPatchRef {
    pub base_blake3: Blake3Hex,
    pub patch_blake3: Blake3Hex,
    pub patch_size: u64,
    pub target_blake3: Blake3Hex,
    pub target_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_size: Option<u64>,
}

/// Filesystem entry kind recorded inside a delta-capable [`StoreClosureFileEntry`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreClosureEntryKind {
    File,
    Directory,
    Symlink,
}

/// Optional per-entry closure record enabling `delta.v1` file reconstruction on fetch
/// without downloading full FastCDC NAR chunks when a local base is available.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureFileEntry {
    pub rel_path: String,
    pub kind: StoreClosureEntryKind,
    #[serde(default, skip_serializing_if = "is_false")]
    pub executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<Blake3Hex>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_patch: Option<DeltaPatchRef>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<StoreClosureFileEntry>,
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

        if !self.files.is_empty() {
            if self.files.len() > MAX_CLOSURE_TREE_ENTRIES {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "manifest.files".to_string(),
                    actual: u64::try_from(self.files.len()).unwrap_or(u64::MAX),
                    max: u64::try_from(MAX_CLOSURE_TREE_ENTRIES).unwrap_or(u64::MAX),
                });
            }
            let max_delta_wire_bytes =
                DEFAULT_MAX_DELTA_PAYLOAD_BYTES.saturating_add(u64::try_from(ZSTD_PATCH_HEADER_BYTES).unwrap_or(0));
            let mut seen_rel_paths: BTreeSet<&str> = BTreeSet::new();
            let mut symlink_targets: BTreeMap<&str, &str> = BTreeMap::new();
            let mut file_paths: BTreeSet<&str> = BTreeSet::new();
            let mut total_declared_file_bytes: u64 = 0;
            for entry in &self.files {
                if !seen_rel_paths.insert(entry.rel_path.as_str()) {
                    return Err(DistributedCaStoreError::InvalidManifest(format!(
                        "duplicate file entry rel_path '{}'",
                        entry.rel_path
                    )));
                }
                if entry.rel_path.is_empty() {
                    if self.files.len() != 1 {
                        return Err(DistributedCaStoreError::InvalidManifest(
                            "empty rel_path is only valid for single-entry closures".to_string(),
                        ));
                    }
                } else {
                    validate_closure_rel_path(&entry.rel_path)?;
                }
                match entry.kind {
                    StoreClosureEntryKind::Directory => {
                        if entry.executable
                            || entry.symlink_target.is_some()
                            || entry.blake3.is_some()
                            || entry.size.is_some()
                            || entry.delta_patch.is_some()
                        {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "directory entry '{}' must not carry file/symlink/delta fields",
                                entry.rel_path
                            )));
                        }
                    }
                    StoreClosureEntryKind::Symlink => {
                        let Some(target) = entry.symlink_target.as_deref() else {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "symlink entry '{}' missing symlink_target",
                                entry.rel_path
                            )));
                        };
                        if target.is_empty()
                            || target.contains('\0')
                            || contains_forbidden_backslash_bytes(target.as_bytes())
                        {
                            return Err(DistributedCaStoreError::SymlinkEscape {
                                link_path: entry.rel_path.clone(),
                                target: target.to_string(),
                            });
                        }
                        if entry.executable
                            || entry.blake3.is_some()
                            || entry.size.is_some()
                            || entry.delta_patch.is_some()
                        {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "symlink entry '{}' must not carry file/delta fields",
                                entry.rel_path
                            )));
                        }
                        let _ = symlink_targets.insert(entry.rel_path.as_str(), target);
                    }
                    StoreClosureEntryKind::File => {
                        if entry.symlink_target.is_some() {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "file entry '{}' must not carry symlink_target",
                                entry.rel_path
                            )));
                        }
                        let Some(file_b3) = entry.blake3.as_ref() else {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "file entry '{}' missing blake3 digest",
                                entry.rel_path
                            )));
                        };
                        let _ = validate_blake3_hex(file_b3)?;
                        let Some(file_size) = entry.size else {
                            return Err(DistributedCaStoreError::InvalidManifest(format!(
                                "file entry '{}' missing size",
                                entry.rel_path
                            )));
                        };
                        if file_size > MAX_CLOSURE_ARCHIVE_BYTES {
                            return Err(DistributedCaStoreError::BoundExceeded {
                                context: format!("manifest.files[{}].size", entry.rel_path),
                                actual: file_size,
                                max: MAX_CLOSURE_ARCHIVE_BYTES,
                            });
                        }
                        total_declared_file_bytes = total_declared_file_bytes.checked_add(file_size).ok_or(
                            DistributedCaStoreError::BoundExceeded {
                                context: "manifest.files.total_bytes".to_string(),
                                actual: u64::MAX,
                                max: MAX_DELTA_FETCH_IN_MEMORY_BYTES,
                            },
                        )?;
                        if total_declared_file_bytes > MAX_DELTA_FETCH_IN_MEMORY_BYTES {
                            return Err(DistributedCaStoreError::BoundExceeded {
                                context: "manifest.files.total_bytes".to_string(),
                                actual: total_declared_file_bytes,
                                max: MAX_DELTA_FETCH_IN_MEMORY_BYTES,
                            });
                        }
                        if let Some(dp) = entry.delta_patch.as_ref() {
                            let _ = validate_blake3_hex(&dp.base_blake3)?;
                            let _ = validate_blake3_hex(&dp.patch_blake3)?;
                            let _ = validate_blake3_hex(&dp.target_blake3)?;
                            if dp.target_blake3 != *file_b3 || dp.target_size != file_size {
                                return Err(DistributedCaStoreError::InvalidManifest(format!(
                                    "delta_patch target metadata mismatches file entry '{}'",
                                    entry.rel_path
                                )));
                            }
                            if dp.patch_size == 0 || dp.patch_size > max_delta_wire_bytes {
                                return Err(DistributedCaStoreError::InvalidManifest(format!(
                                    "delta_patch patch_size {} out of bounds for '{}'",
                                    dp.patch_size, entry.rel_path
                                )));
                            }
                        }
                        let _ = file_paths.insert(entry.rel_path.as_str());
                    }
                }
            }

            // Shift-left tree & symlink-chain containment:
            // 1. Reject any entry whose ancestor path component is a Symlink (blocks `a->.`, `b->a/..`,
            //    `b/escaped` and any write-through-symlink staging escape) or regular File.
            // 2. Validate every symlink target (and any chained symlink hops through other manifest symlink
            //    entries) stays strictly contained within the store root.
            for entry in &self.files {
                if entry.rel_path.is_empty() {
                    continue;
                }
                for (slash_idx, byte) in entry.rel_path.bytes().enumerate() {
                    if byte != b'/' {
                        continue;
                    }
                    let ancestor = &entry.rel_path[..slash_idx];
                    if symlink_targets.contains_key(ancestor) {
                        return Err(DistributedCaStoreError::SymlinkEscape {
                            link_path: ancestor.to_string(),
                            target: format!(
                                "manifest entry '{}' traverses symlink ancestor '{ancestor}'",
                                entry.rel_path
                            ),
                        });
                    }
                    if file_paths.contains(ancestor) {
                        return Err(DistributedCaStoreError::InvalidManifest(format!(
                            "manifest entry '{}' traverses regular file ancestor '{ancestor}'",
                            entry.rel_path
                        )));
                    }
                }
            }

            let store_root = Path::new(&self.store_path);
            for (&link_rel_path, &target) in &symlink_targets {
                validate_manifest_symlink_chain(link_rel_path, target, &symlink_targets, store_root)?;
            }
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
    #[serde(default)]
    pub delta_patched_files: u64,
    #[serde(default)]
    pub delta_patch_bytes: u64,
    #[serde(default)]
    pub delta_target_bytes: u64,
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
    #[serde(default)]
    pub delta_reconstructed_files: u64,
    #[serde(default)]
    pub delta_patch_bytes_fetched: u64,
}

/// Local basis search locations used during `mantle ca-store fetch` to resolve
/// `DeltaPatchRef::base_blake3` locally before applying `delta.v1` patches.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeltaFetchBasis {
    pub local_cas_dir: Option<PathBuf>,
    pub delta_basis_dirs: Vec<PathBuf>,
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

/// Return `true` iff `bytes` contains a forbidden backslash sequence.
///
/// On Unix, literal `\` is a valid POSIX filename byte (for example systemd escaped unit
/// names such as `system-systemd\x2dmute\x2dconsole.slice`), not a path separator; only
/// Windows-style traversal sequences (`..\` and `\..`) are rejected as defense-in-depth.
/// On non-Unix platforms, any `\` is rejected unconditionally.
#[must_use]
fn contains_forbidden_backslash_bytes(bytes: &[u8]) -> bool {
    #[cfg(unix)]
    {
        bytes.windows(3).any(|window| window == b"..\\" || window == b"\\..")
    }
    #[cfg(not(unix))]
    {
        bytes.contains(&b'\\')
    }
}

/// Validate a single archive directory entry name, rejecting empty names, `.`, `..`,
/// slashes, NUL bytes, and forbidden backslash sequences fail-closed.
pub fn validate_archive_entry_name(name: &[u8]) -> Result<&str, DistributedCaStoreError> {
    if name.is_empty()
        || name == b"."
        || name == b".."
        || name.contains(&0)
        || name.contains(&b'/')
        || contains_forbidden_backslash_bytes(name)
    {
        return Err(DistributedCaStoreError::PathTraversal {
            entry: String::from_utf8_lossy(name).into_owned(),
        });
    }
    std::str::from_utf8(name).map_err(|_| DistributedCaStoreError::InvalidArchive("non-UTF-8 entry name".to_string()))
}

/// Validate a slash-separated relative path inside a [`StoreClosureFileEntry`], rejecting
/// absolute paths, empty segments, `.`, `..`, NUL bytes, and forbidden backslash sequences
/// fail-closed.
fn validate_closure_rel_path(rel_path: &str) -> Result<(), DistributedCaStoreError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\0')
        || contains_forbidden_backslash_bytes(rel_path.as_bytes())
    {
        return Err(DistributedCaStoreError::PathTraversal {
            entry: rel_path.to_string(),
        });
    }
    for segment in rel_path.split('/') {
        let _ = validate_archive_entry_name(segment.as_bytes())?;
    }
    Ok(())
}

/// Validate that a symlink target inside an extracted archive cannot escape `dest`.
///
/// Rejects empty targets, NUL bytes, forbidden backslash sequences, absolute symlinks that
/// do not stay strictly within `dest`, and relative symlinks whose `..` components traverse
/// above the archive root.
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
    if contains_forbidden_backslash_bytes(target) {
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

fn strip_store_root_for_symlink(
    abs_target: &str,
    store_root: &Path,
    link_rel_path: &str,
    orig_target: &str,
) -> Result<Vec<String>, DistributedCaStoreError> {
    let escape_err = || DistributedCaStoreError::SymlinkEscape {
        link_path: link_rel_path.to_string(),
        target: orig_target.to_string(),
    };
    if !abs_target.starts_with('/')
        || abs_target.contains('\0')
        || contains_forbidden_backslash_bytes(abs_target.as_bytes())
    {
        return Err(escape_err());
    }
    let Some(norm_store_root) = normalize_lexical_absolute(store_root) else {
        return Err(escape_err());
    };
    let mut root_segments: Vec<&str> = Vec::new();
    for component in norm_store_root.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(seg) => {
                let Some(seg_str) = seg.to_str() else {
                    return Err(escape_err());
                };
                root_segments.push(seg_str);
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(escape_err());
            }
        }
    }

    // Match the literal normalized `store_root` prefix first (ignoring only empty
    // repeated-slash segments and `.`), NEVER collapsing `..` across either prefix
    // or post-prefix components. Any `..` inside the prefix fails the literal match,
    // and any `..` after the prefix is returned raw so `validate_manifest_symlink_chain`
    // expands intermediate symlinks before evaluating `..`.
    let mut raw_segments = abs_target.split('/').filter(|seg| !seg.is_empty() && *seg != ".");
    for expected in &root_segments {
        let Some(actual) = raw_segments.next() else {
            return Err(escape_err());
        };
        if actual != *expected {
            return Err(escape_err());
        }
    }
    Ok(raw_segments.map(str::to_string).collect())
}

/// Validate that a manifest symlink target — including any chained hops through other
/// symlinks declared in `symlink_targets` — stays strictly contained within `store_root`.
///
/// Rejects single-hop escapes (`..` above store root, absolute paths outside `store_root`),
/// chained relative escapes (`a -> .`, `b -> a/..`), symlink cycles, and expansion bombs.
fn validate_manifest_symlink_chain(
    link_rel_path: &str,
    target: &str,
    symlink_targets: &BTreeMap<&str, &str>,
    store_root: &Path,
) -> Result<(), DistributedCaStoreError> {
    if target.is_empty() || target.contains('\0') || contains_forbidden_backslash_bytes(target.as_bytes()) {
        return Err(DistributedCaStoreError::SymlinkEscape {
            link_path: link_rel_path.to_string(),
            target: target.to_string(),
        });
    }

    let (mut cur, mut queue): (Vec<String>, VecDeque<String>) = if target.starts_with('/') {
        let remainder = strip_store_root_for_symlink(target, store_root, link_rel_path, target)?;
        (Vec::new(), VecDeque::from(remainder))
    } else {
        let parent: Vec<String> = match link_rel_path.rsplit_once('/') {
            Some((dir, _)) => dir.split('/').map(str::to_string).collect(),
            None => Vec::new(),
        };
        let segs: VecDeque<String> = target.split('/').map(str::to_string).collect();
        (parent, segs)
    };

    let mut hops: usize = 0;
    let mut steps: usize = 0;
    while let Some(seg) = queue.pop_front() {
        steps = steps.saturating_add(1);
        if steps > MAX_SYMLINK_EXPANSION_COMPONENTS {
            return Err(DistributedCaStoreError::SymlinkEscape {
                link_path: link_rel_path.to_string(),
                target: target.to_string(),
            });
        }
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if cur.pop().is_none() {
                return Err(DistributedCaStoreError::SymlinkEscape {
                    link_path: link_rel_path.to_string(),
                    target: target.to_string(),
                });
            }
            continue;
        }
        cur.push(seg);
        let candidate = cur.join("/");
        if let Some(&next_target) = symlink_targets.get(candidate.as_str()) {
            hops = hops.saturating_add(1);
            if hops > MAX_SYMLINK_CHAIN_HOPS {
                return Err(DistributedCaStoreError::SymlinkEscape {
                    link_path: link_rel_path.to_string(),
                    target: target.to_string(),
                });
            }
            let _ = cur.pop();
            if next_target.starts_with('/') {
                let remainder = strip_store_root_for_symlink(next_target, store_root, link_rel_path, target)?;
                cur.clear();
                for comp in remainder.into_iter().rev() {
                    queue.push_front(comp);
                }
            } else {
                for comp in next_target.split('/').rev() {
                    queue.push_front(comp.to_string());
                }
            }
            if queue.len() > MAX_SYMLINK_EXPANSION_COMPONENTS {
                return Err(DistributedCaStoreError::SymlinkEscape {
                    link_path: link_rel_path.to_string(),
                    target: target.to_string(),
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
        let digest = Blake3Hex::from_bytes(blake3::hash(slice).as_bytes());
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
        files: Vec::new(),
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
                expected: expected_chunk.blake3.as_str().to_string(),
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

fn slices_overlap_in_memory(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let a_start = a.as_ptr().addr();
    let a_end = a_start.saturating_add(a.len());
    let b_start = b.as_ptr().addr();
    let b_end = b_start.saturating_add(b.len());
    a_start < b_end && b_start < a_end
}

fn map_zstd_code_err(op: &str, code: usize) -> DistributedCaStoreError {
    DistributedCaStoreError::InvalidArchive(format!("{op}: {}", zstd_safe::get_error_name(code)))
}

/// Encode a `delta.v1` (`zstd --patch-from`) patch transforming `base` into `target`.
///
/// Produces the exact wire format validated by `crunch_delta_core::ZstdPatchDeltaHeader`
/// (`MNTLDLT1` header + zstd raw-prefix compressed frame) with zero `unsafe` code.
pub fn encode_delta_v1_patch(base: &[u8], target: &[u8]) -> Result<Vec<u8>, DistributedCaStoreError> {
    let limits = ZstdPatchLimits::default();
    limits
        .validate()
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 limits: {err}")))?;

    let base_len = u64::try_from(base.len()).unwrap_or(u64::MAX);
    let target_len = u64::try_from(target.len()).unwrap_or(u64::MAX);
    if base_len > limits.max_base_blob_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta.base_bytes".to_string(),
            actual: base_len,
            max: limits.max_base_blob_bytes,
        });
    }
    if target_len > limits.max_target_blob_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta.target_bytes".to_string(),
            actual: target_len,
            max: limits.max_target_blob_bytes,
        });
    }

    let window_log = compute_patch_window_log(base_len, target_len, limits.max_window_log)
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 window_log: {err}")))?;

    let owned_disjoint_base = if slices_overlap_in_memory(base, target) {
        Some(base.to_vec())
    } else {
        None
    };
    let effective_base = owned_disjoint_base.as_deref().unwrap_or(base);

    let mut cctx = CCtx::try_create()
        .ok_or_else(|| DistributedCaStoreError::InvalidArchive("allocate zstd CCtx failed".to_string()))?;
    cctx.set_parameter(CParameter::CompressionLevel(DEFAULT_ZSTD_COMPRESSION_LEVEL))
        .map_err(|code| map_zstd_code_err("zstd set compression level", code))?;
    cctx.set_parameter(CParameter::WindowLog(window_log))
        .map_err(|code| map_zstd_code_err("zstd set window log", code))?;
    cctx.set_parameter(CParameter::ContentSizeFlag(true))
        .map_err(|code| map_zstd_code_err("zstd set content size flag", code))?;
    cctx.set_parameter(CParameter::ChecksumFlag(true))
        .map_err(|code| map_zstd_code_err("zstd set checksum flag", code))?;
    if base_len.saturating_add(target_len) > 0 {
        cctx.set_parameter(CParameter::EnableLongDistanceMatching(true))
            .map_err(|code| map_zstd_code_err("zstd set LDM", code))?;
    }
    cctx.ref_prefix(effective_base).map_err(|code| map_zstd_code_err("zstd ref_prefix", code))?;

    let bound = zstd_safe::compress_bound(target.len());
    let mut payload = Vec::with_capacity(bound);
    let _written = cctx.compress2(&mut payload, target).map_err(|code| map_zstd_code_err("zstd compress2", code))?;

    let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    if payload_len == 0 || payload_len > limits.max_delta_payload_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta.payload_bytes".to_string(),
            actual: payload_len,
            max: limits.max_delta_payload_bytes,
        });
    }

    let header = ZstdPatchDeltaHeader::new(
        DEFAULT_ZSTD_COMPRESSION_LEVEL,
        blake3_digest(base),
        blake3_digest(target),
        base_len,
        target_len,
        payload_len,
        blake3_digest(&payload),
    )
    .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 header build: {err}")))?;
    header
        .validate(&limits)
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 header validate: {err}")))?;

    let mut wire_bytes = Vec::with_capacity(ZSTD_PATCH_HEADER_BYTES.saturating_add(payload.len()));
    wire_bytes.extend_from_slice(&header.to_bytes());
    wire_bytes.extend_from_slice(&payload);
    Ok(wire_bytes)
}

/// Apply and cryptographically verify a `delta.v1` (`zstd --patch-from`) patch against `base`.
///
/// Enforces fail-closed validation of header magic/version/bounds, base BLAKE3, compressed
/// payload BLAKE3, frame content size, streaming output cap (decompression bomb guard),
/// exact single-frame completion, and reconstructed target BLAKE3.
pub fn apply_delta_v1_patch(base: &[u8], patch_bytes: &[u8]) -> Result<Vec<u8>, DistributedCaStoreError> {
    let limits = ZstdPatchLimits::default();
    limits
        .validate()
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 limits: {err}")))?;

    let (header, payload) = ZstdPatchDeltaHeader::parse_delta_blob(patch_bytes, &limits)
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 parse: {err}")))?;

    let actual_base_len = u64::try_from(base.len()).unwrap_or(u64::MAX);
    if actual_base_len != header.base_size {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "delta.v1 base size mismatch: expected {}, got {actual_base_len}",
            header.base_size
        )));
    }
    let actual_base_digest = blake3_digest(base);
    if !constant_time_eq(&actual_base_digest, &header.base_digest) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "delta.v1-base".to_string(),
            expected: Blake3Hex::from_bytes(&header.base_digest).as_str().to_string(),
            actual: Blake3Hex::from_bytes(&actual_base_digest).as_str().to_string(),
        });
    }

    verify_delta_payload_digest(&header, payload).map_err(|err| DistributedCaStoreError::DigestMismatch {
        context: format!("delta.v1-payload: {err}"),
        expected: Blake3Hex::from_bytes(&header.payload_blake3).as_str().to_string(),
        actual: Blake3Hex::from_bytes(&blake3_digest(payload)).as_str().to_string(),
    })?;

    let frame_size = match zstd_safe::get_frame_content_size(payload) {
        Ok(Some(size)) => size,
        Ok(None) => {
            return Err(DistributedCaStoreError::InvalidArchive(
                "delta.v1 zstd frame missing content size".to_string(),
            ));
        }
        Err(_) => {
            return Err(DistributedCaStoreError::InvalidArchive("delta.v1 zstd frame header corrupt".to_string()));
        }
    };
    if frame_size > limits.max_target_blob_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta.frame_content_size".to_string(),
            actual: frame_size,
            max: limits.max_target_blob_bytes,
        });
    }
    if frame_size != header.target_size {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "delta.v1 frame size {frame_size} mismatches header target_size {}",
            header.target_size
        )));
    }

    let expected_target_len =
        usize::try_from(header.target_size).map_err(|_| DistributedCaStoreError::BoundExceeded {
            context: "delta.target_size".to_string(),
            actual: header.target_size,
            max: limits.max_target_blob_bytes,
        })?;
    let max_target_len = usize::try_from(limits.max_target_blob_bytes).unwrap_or(usize::MAX);
    let hard_cap = expected_target_len.min(max_target_len);

    let window_log = compute_patch_window_log(header.base_size, header.target_size, limits.max_window_log)
        .map_err(|err| DistributedCaStoreError::InvalidArchive(format!("delta.v1 window_log: {err}")))?;
    let mut dctx = DCtx::try_create()
        .ok_or_else(|| DistributedCaStoreError::InvalidArchive("allocate zstd DCtx failed".to_string()))?;
    dctx.set_parameter(DParameter::WindowLogMax(window_log))
        .map_err(|code| map_zstd_code_err("zstd set WindowLogMax", code))?;
    dctx.ref_prefix(base).map_err(|code| map_zstd_code_err("zstd DCtx ref_prefix", code))?;

    let mut output = Vec::with_capacity(hard_cap.min(DELTA_INITIAL_OUTPUT_PREALLOC_CAP_BYTES));
    let mut scratch = vec![0_u8; DELTA_STREAM_DECOMPRESS_CHUNK_BYTES];
    let mut in_buf = InBuffer::around(payload);

    loop {
        let mut out_buf = OutBuffer::around(&mut scratch[..]);
        let prev_in_pos = in_buf.pos;
        let remaining_hint = dctx
            .decompress_stream(&mut out_buf, &mut in_buf)
            .map_err(|code| map_zstd_code_err("zstd decompress_stream", code))?;
        let written = out_buf.pos();

        let next_len = output.len().checked_add(written).ok_or_else(|| DistributedCaStoreError::BoundExceeded {
            context: "delta.decompress_output".to_string(),
            actual: u64::MAX,
            max: limits.max_target_blob_bytes,
        })?;
        if next_len > hard_cap {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "delta.decompress_output".to_string(),
                actual: u64::try_from(next_len).unwrap_or(u64::MAX),
                max: u64::try_from(hard_cap).unwrap_or(u64::MAX),
            });
        }
        output.extend_from_slice(&scratch[..written]);

        if remaining_hint == 0 {
            if in_buf.pos != payload.len() {
                return Err(DistributedCaStoreError::InvalidArchive(format!(
                    "delta.v1 trailing frame data: consumed {} of {} bytes",
                    in_buf.pos,
                    payload.len()
                )));
            }
            break;
        }
        if written == 0 && in_buf.pos == prev_in_pos {
            return Err(DistributedCaStoreError::InvalidArchive("delta.v1 truncated zstd frame".to_string()));
        }
    }

    let actual_target_len = u64::try_from(output.len()).unwrap_or(u64::MAX);
    if actual_target_len != header.target_size {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "delta.v1 target size mismatch: expected {}, got {actual_target_len}",
            header.target_size
        )));
    }
    let actual_target_digest = blake3_digest(&output);
    if !constant_time_eq(&actual_target_digest, &header.target_digest) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "delta.v1-target".to_string(),
            expected: Blake3Hex::from_bytes(&header.target_digest).as_str().to_string(),
            actual: Blake3Hex::from_bytes(&actual_target_digest).as_str().to_string(),
        });
    }

    Ok(output)
}

struct BuiltDeltaClosureEntries {
    entries: Vec<StoreClosureFileEntry>,
    patch_blobs: Vec<(String, Vec<u8>)>,
    non_delta_file_blobs: Vec<(String, Vec<u8>)>,
    delta_patched_files: u64,
    delta_patch_bytes: u64,
    delta_target_bytes: u64,
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, DistributedCaStoreError> {
    let meta = fs::symlink_metadata(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("symlink-metadata:{}", path.display()),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: path.display().to_string(),
            reason: "expected regular non-symlink file".to_string(),
        });
    }
    if meta.len() > max_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: format!("read-bounded-file:{}", path.display()),
            actual: meta.len(),
            max: max_bytes,
        });
    }
    let file = File::open(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("open-bounded-file:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-bounded-file:{}", path.display()),
            source,
        })?;
    let actual_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_len > max_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: format!("read-bounded-file:{}", path.display()),
            actual: actual_len,
            max: max_bytes,
        });
    }
    Ok(bytes)
}

fn resolve_delta_base_candidate_no_symlinks(delta_base: &Path, rel_path: &str) -> Option<PathBuf> {
    let base_root_meta = fs::symlink_metadata(delta_base).ok()?;
    if base_root_meta.file_type().is_symlink() {
        return None;
    }
    if rel_path.is_empty() {
        return base_root_meta.file_type().is_file().then(|| delta_base.to_path_buf());
    }
    if !base_root_meta.file_type().is_dir() {
        return None;
    }
    let mut current = delta_base.to_path_buf();
    let segments: Vec<&str> = rel_path.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        current.push(seg);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        let is_last = idx + 1 == segments.len();
        if is_last {
            if !meta.file_type().is_file() {
                return None;
            }
        } else if !meta.file_type().is_dir() {
            return None;
        }
    }
    Some(current)
}

fn collect_closure_entries_with_delta_base(
    store_path: &Path,
    delta_base: &Path,
) -> Result<BuiltDeltaClosureEntries, DistributedCaStoreError> {
    let mut built = BuiltDeltaClosureEntries {
        entries: Vec::new(),
        patch_blobs: Vec::new(),
        non_delta_file_blobs: Vec::new(),
        delta_patched_files: 0,
        delta_patch_bytes: 0,
        delta_target_bytes: 0,
    };
    let root_meta = fs::symlink_metadata(store_path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("delta-scan-root:{}", store_path.display()),
        source,
    })?;
    if root_meta.file_type().is_dir() {
        walk_closure_dir_for_delta(store_path, store_path, delta_base, 0, &mut built)?;
    } else {
        visit_closure_leaf_for_delta(store_path, "", &root_meta, delta_base, &mut built)?;
    }
    Ok(built)
}

fn walk_closure_dir_for_delta(
    root: &Path,
    dir: &Path,
    delta_base: &Path,
    depth: usize,
    built: &mut BuiltDeltaClosureEntries,
) -> Result<(), DistributedCaStoreError> {
    if depth > MAX_CLOSURE_TREE_DEPTH {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta_scan.depth".to_string(),
            actual: u64::try_from(depth).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_DEPTH).unwrap_or(u64::MAX),
        });
    }
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    let read_dir = fs::read_dir(dir).map_err(|source| DistributedCaStoreError::Io {
        context: format!("delta-read-dir:{}", dir.display()),
        source,
    })?;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|source| DistributedCaStoreError::Io {
            context: format!("delta-read-dir-entry:{}", dir.display()),
            source,
        })?;
        let raw_name = entry.file_name();
        let name_bytes = os_str_to_bytes(&raw_name)?;
        let safe_name = validate_archive_entry_name(name_bytes)?.to_string();
        children.push((safe_name, entry.path()));
    }
    children.sort_by(|left, right| left.0.cmp(&right.0));

    for (_, child_path) in children {
        if built.entries.len() >= MAX_CLOSURE_TREE_ENTRIES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "delta_scan.entries".to_string(),
                actual: u64::try_from(built.entries.len().saturating_add(1)).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_CLOSURE_TREE_ENTRIES).unwrap_or(u64::MAX),
            });
        }
        let rel = child_path.strip_prefix(root).map_err(|_| DistributedCaStoreError::InvalidPath {
            path: child_path.display().to_string(),
            reason: "delta scan child escaped root".to_string(),
        })?;
        let mut segments = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_str().ok_or_else(|| DistributedCaStoreError::InvalidPath {
                        path: child_path.display().to_string(),
                        reason: "non-UTF-8 relative path segment".to_string(),
                    })?;
                    let _ = validate_archive_entry_name(s.as_bytes())?;
                    segments.push(s);
                }
                _ => {
                    return Err(DistributedCaStoreError::PathTraversal {
                        entry: child_path.display().to_string(),
                    });
                }
            }
        }
        let rel_path = segments.join("/");
        let meta = fs::symlink_metadata(&child_path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("delta-symlink-metadata:{}", child_path.display()),
            source,
        })?;
        if meta.file_type().is_dir() {
            built.entries.push(StoreClosureFileEntry {
                rel_path,
                kind: StoreClosureEntryKind::Directory,
                executable: false,
                symlink_target: None,
                blake3: None,
                size: None,
                delta_patch: None,
            });
            walk_closure_dir_for_delta(root, &child_path, delta_base, depth.saturating_add(1), built)?;
        } else {
            visit_closure_leaf_for_delta(&child_path, &rel_path, &meta, delta_base, built)?;
        }
    }
    Ok(())
}

fn visit_closure_leaf_for_delta(
    path: &Path,
    rel_path: &str,
    meta: &fs::Metadata,
    delta_base: &Path,
    built: &mut BuiltDeltaClosureEntries,
) -> Result<(), DistributedCaStoreError> {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("delta-read-link:{}", path.display()),
            source,
        })?;
        let target_str = target.to_str().ok_or_else(|| {
            DistributedCaStoreError::InvalidArchive(format!("non-UTF-8 symlink target at {}", path.display()))
        })?;
        if target_str.is_empty() || target_str.contains('\0') {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "invalid symlink target at {}",
                path.display()
            )));
        }
        built.entries.push(StoreClosureFileEntry {
            rel_path: rel_path.to_string(),
            kind: StoreClosureEntryKind::Symlink,
            executable: false,
            symlink_target: Some(target_str.to_string()),
            blake3: None,
            size: None,
            delta_patch: None,
        });
        return Ok(());
    }

    if file_type.is_file() {
        let executable = is_metadata_executable(meta);
        let limits = ZstdPatchLimits::default();
        let file_bytes = read_bounded_regular_file(path, MAX_CLOSURE_ARCHIVE_BYTES)?;
        let target_size = u64::try_from(file_bytes.len()).unwrap_or(u64::MAX);
        let target_blake3 = Blake3Hex::from_bytes(blake3::hash(&file_bytes).as_bytes());
        let mut delta_patch: Option<DeltaPatchRef> = None;

        if target_size >= DELTA_MIN_FILE_BYTES
            && target_size <= limits.max_target_blob_bytes
            && let Some(base_candidate) = resolve_delta_base_candidate_no_symlinks(delta_base, rel_path)
            && let Ok(base_bytes) = read_bounded_regular_file(&base_candidate, limits.max_base_blob_bytes)
            && let Ok(patch_bytes) = encode_delta_v1_patch(&base_bytes, &file_bytes)
        {
            let patch_size = u64::try_from(patch_bytes.len()).unwrap_or(u64::MAX);
            let is_beneficial = u128::from(patch_size).saturating_mul(100)
                < u128::from(target_size).saturating_mul(DELTA_MAX_RATIO_PERCENT.into());
            if is_beneficial {
                let base_blake3 = Blake3Hex::from_bytes(blake3::hash(&base_bytes).as_bytes());
                let patch_blake3 = Blake3Hex::from_bytes(blake3::hash(&patch_bytes).as_bytes());
                let base_size = u64::try_from(base_bytes.len()).unwrap_or(u64::MAX);
                built.patch_blobs.push((patch_blake3.as_str().to_string(), patch_bytes));
                built.delta_patched_files = built.delta_patched_files.saturating_add(1);
                built.delta_patch_bytes = built.delta_patch_bytes.saturating_add(patch_size);
                built.delta_target_bytes = built.delta_target_bytes.saturating_add(target_size);
                delta_patch = Some(DeltaPatchRef {
                    base_blake3,
                    patch_blake3,
                    patch_size,
                    target_blake3: target_blake3.clone(),
                    target_size,
                    base_size: Some(base_size),
                });
            }
        }

        let max_cas_object = u64::try_from(MAX_CAS_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX);
        if delta_patch.is_none() && target_size <= max_cas_object {
            built.non_delta_file_blobs.push((target_blake3.as_str().to_string(), file_bytes));
        }

        built.entries.push(StoreClosureFileEntry {
            rel_path: rel_path.to_string(),
            kind: StoreClosureEntryKind::File,
            executable,
            symlink_target: None,
            blake3: Some(target_blake3),
            size: Some(target_size),
            delta_patch,
        });
        return Ok(());
    }

    Err(DistributedCaStoreError::InvalidArchive(format!(
        "unsupported special filesystem entry at {}",
        path.display()
    )))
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
    publish_store_path_to_cas_with_delta_base(store_path, cas_url, None, timeout)
}

/// Publish a local store path into Aspen CAS, optionally computing `delta.v1`
/// (`zstd --patch-from`) patches against `delta_base` for regular files `>= 64 KiB`
/// when the patch is strictly smaller than 80% of the full file size.
pub fn publish_store_path_to_cas_with_delta_base(
    store_path: &Path,
    cas_url: &str,
    delta_base: Option<&Path>,
    timeout: Duration,
) -> Result<PublishReceipt, DistributedCaStoreError> {
    let nar_bytes = serialize_store_path_canonical(store_path)?;
    let nar_hash = blake3::hash(&nar_bytes);
    let store_hash32 = extract_or_derive_store_hash32(store_path, nar_hash.as_bytes())?;
    let store_path_str = store_path.display().to_string();
    let mut manifest = build_store_closure_manifest(&store_path_str, &store_hash32, &nar_bytes, Vec::new())?;

    let mut seen_digests: BTreeSet<String> = BTreeSet::new();
    let mut dedup_reused_chunks: u64 = 0;

    for chunk in &manifest.chunks {
        if seen_digests.contains(chunk.blake3.as_str()) {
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
        let _ = seen_digests.insert(chunk.blake3.as_str().to_string());
    }

    let mut delta_patched_files: u64 = 0;
    let mut delta_patch_bytes: u64 = 0;
    let mut delta_target_bytes: u64 = 0;

    if let Some(base_path) = delta_base {
        if !base_path.exists() {
            return Err(DistributedCaStoreError::InvalidPath {
                path: base_path.display().to_string(),
                reason: "delta_base path does not exist".to_string(),
            });
        }
        let built = collect_closure_entries_with_delta_base(store_path, base_path)?;
        if built.delta_patched_files > 0 {
            for (patch_b3, patch_bytes) in &built.patch_blobs {
                if !seen_digests.contains(patch_b3.as_str()) {
                    cas_http_put_object(cas_url, patch_b3, patch_bytes, timeout)?;
                    let _ = seen_digests.insert(patch_b3.clone());
                }
            }
            for (file_b3, file_bytes) in &built.non_delta_file_blobs {
                if !seen_digests.contains(file_b3.as_str()) {
                    cas_http_put_object(cas_url, file_b3, file_bytes, timeout)?;
                    let _ = seen_digests.insert(file_b3.clone());
                }
            }
            manifest.files = built.entries;
            delta_patched_files = built.delta_patched_files;
            delta_patch_bytes = built.delta_patch_bytes;
            delta_target_bytes = built.delta_target_bytes;
        }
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
        delta_patched_files,
        delta_patch_bytes,
        delta_target_bytes,
    })
}

fn read_verified_local_file_matching(
    candidate: &Path,
    expected_blake3: &str,
    expected_size: Option<u64>,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(candidate).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    if let Some(sz) = expected_size
        && meta.len() != sz
    {
        return None;
    }
    if meta.len() > max_bytes {
        return None;
    }
    let bytes = read_bounded_regular_file(candidate, max_bytes).ok()?;
    let actual = blake3::hash(&bytes).to_hex().to_string();
    if constant_time_eq(actual.as_bytes(), expected_blake3.as_bytes()) {
        Some(bytes)
    } else {
        None
    }
}

fn find_matching_file_in_basis_dir(
    dir: &Path,
    rel_path: &str,
    expected_blake3: &str,
    expected_size: Option<u64>,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    if meta.file_type().is_file() {
        if rel_path.is_empty() {
            return read_verified_local_file_matching(dir, expected_blake3, expected_size, max_bytes);
        }
        return None;
    }
    if !meta.file_type().is_dir() {
        return None;
    }

    // 1. O(1) sharded local CAS layout check (`<dir>/objects/<aa>/<64-hex>`).
    if let Ok(cas_candidate) = local_cas_object_path(dir, expected_blake3)
        && let Some(bytes) =
            read_verified_local_file_matching(&cas_candidate, expected_blake3, expected_size, max_bytes)
    {
        return Some(bytes);
    }

    // 2. Direct store-path relative lookup (`<dir>/<rel_path>`).
    if !rel_path.is_empty()
        && let Some(direct) = resolve_delta_base_candidate_no_symlinks(dir, rel_path)
        && let Some(bytes) = read_verified_local_file_matching(&direct, expected_blake3, expected_size, max_bytes)
    {
        return Some(bytes);
    }

    // 3. Bounded 1-level store root scan (`<dir>/<pkg>/<rel_path>` or `<dir>/<file>`).
    let read_dir = fs::read_dir(dir).ok()?;
    for entry_res in read_dir.take(MAX_DELTA_BASIS_STORE_ENTRIES) {
        let Ok(entry) = entry_res else {
            continue;
        };
        let child_path = entry.path();
        let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        if child_meta.file_type().is_symlink() {
            continue;
        }
        if rel_path.is_empty() {
            if child_meta.file_type().is_file()
                && let Some(bytes) =
                    read_verified_local_file_matching(&child_path, expected_blake3, expected_size, max_bytes)
            {
                return Some(bytes);
            }
        } else if child_meta.file_type().is_dir()
            && let Some(candidate) = resolve_delta_base_candidate_no_symlinks(&child_path, rel_path)
            && let Some(bytes) =
                read_verified_local_file_matching(&candidate, expected_blake3, expected_size, max_bytes)
        {
            return Some(bytes);
        }
    }
    None
}

fn locate_local_blob_for_delta(
    delta_basis: Option<&DeltaFetchBasis>,
    dest_store: &Path,
    rel_path: &str,
    expected_blake3: &str,
    expected_size: Option<u64>,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    if let Some(basis) = delta_basis {
        if let Some(local_cas_dir) = basis.local_cas_dir.as_deref()
            && let Ok(Some(bytes)) = read_local_cas_object_verified(local_cas_dir, expected_blake3)
            && u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max_bytes
            && expected_size.is_none_or(|sz| u64::try_from(bytes.len()).unwrap_or(u64::MAX) == sz)
        {
            return Some(bytes);
        }
        for basis_dir in &basis.delta_basis_dirs {
            if let Some(bytes) =
                find_matching_file_in_basis_dir(basis_dir, rel_path, expected_blake3, expected_size, max_bytes)
            {
                return Some(bytes);
            }
        }
    }
    if dest_store.is_dir()
        && let Some(bytes) =
            find_matching_file_in_basis_dir(dest_store, rel_path, expected_blake3, expected_size, max_bytes)
    {
        return Some(bytes);
    }
    None
}

fn fetch_cas_object_with_fallback_verified<FC>(
    digest_hex: &str,
    cas_url: &str,
    timeout: Duration,
    source_label: &mut String,
    fallback_chunk: &mut FC,
) -> Result<Option<Vec<u8>>, DistributedCaStoreError>
where
    FC: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
{
    let fetched = match cas_http_get_object(cas_url, digest_hex, timeout) {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(DistributedCaStoreError::HttpTransport(_)) => match fallback_chunk(digest_hex)? {
            Some((peer_source, bytes)) => {
                *source_label = peer_source;
                bytes
            }
            None => return Ok(None),
        },
        Err(error) => return Err(error),
    };
    let actual_digest = blake3::hash(&fetched).to_hex().to_string();
    if !constant_time_eq(actual_digest.as_bytes(), digest_hex.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("fetched-object:{digest_hex}"),
            expected: digest_hex.to_string(),
            actual: actual_digest,
        });
    }
    Ok(Some(fetched))
}

fn insert_resolved_delta_file(
    resolved_files: &mut BTreeMap<String, Vec<u8>>,
    resolved_files_bytes: &mut u64,
    rel_path: String,
    bytes: Vec<u8>,
    max_bytes: u64,
) -> Result<(), DistributedCaStoreError> {
    let file_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let next_total = resolved_files_bytes.checked_add(file_len).ok_or(DistributedCaStoreError::BoundExceeded {
        context: "delta_fetch.resolved_files_bytes".to_string(),
        actual: u64::MAX,
        max: max_bytes,
    })?;
    if next_total > max_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "delta_fetch.resolved_files_bytes".to_string(),
            actual: next_total,
            max: max_bytes,
        });
    }
    *resolved_files_bytes = next_total;
    let _ = resolved_files.insert(rel_path, bytes);
    Ok(())
}

fn open_staged_file_create_new_nofollow(path: &Path) -> Result<File, DistributedCaStoreError> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-staged-delta-file:{}", path.display()),
        source,
    })
}

/// Walk `staged_root` component-by-component through `segments`, verifying via
/// `symlink_metadata` that every existing component is a real directory (NEVER a symlink or
/// regular file) and creating missing directories one component at a time.
fn ensure_staged_dir_components_no_symlink(
    staged_root: &Path,
    segments: &[&str],
    full_rel_path: &str,
) -> Result<PathBuf, DistributedCaStoreError> {
    let mut cur = staged_root.to_path_buf();
    for &seg in segments {
        let _ = validate_archive_entry_name(seg.as_bytes())?;
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(DistributedCaStoreError::SymlinkEscape {
                        link_path: cur.display().to_string(),
                        target: full_rel_path.to_string(),
                    });
                }
                if !meta.file_type().is_dir() {
                    return Err(DistributedCaStoreError::InvalidArchive(format!(
                        "non-directory ancestor '{}' while staging '{full_rel_path}'",
                        cur.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|source| DistributedCaStoreError::Io {
                    context: format!("create-staged-delta-dir:{}", cur.display()),
                    source,
                })?;
            }
            Err(source) => {
                return Err(DistributedCaStoreError::Io {
                    context: format!("stat-staged-delta-dir:{}", cur.display()),
                    source,
                });
            }
        }
    }
    Ok(cur)
}

fn ensure_staged_dir_no_symlink(staged_root: &Path, rel_path: &str) -> Result<PathBuf, DistributedCaStoreError> {
    validate_closure_rel_path(rel_path)?;
    let segments: Vec<&str> = rel_path.split('/').collect();
    ensure_staged_dir_components_no_symlink(staged_root, &segments, rel_path)
}

fn ensure_staged_parent_dirs_no_symlink(
    staged_root: &Path,
    rel_path: &str,
) -> Result<PathBuf, DistributedCaStoreError> {
    validate_closure_rel_path(rel_path)?;
    let segments: Vec<&str> = rel_path.split('/').collect();
    let (&leaf, parents) = segments.split_last().ok_or_else(|| DistributedCaStoreError::PathTraversal {
        entry: rel_path.to_string(),
    })?;
    let mut path = ensure_staged_dir_components_no_symlink(staged_root, parents, rel_path)?;
    path.push(leaf);
    Ok(path)
}

/// Materialize delta-reconstructed closure entries into `staged_root` in strict 3-phase order:
/// 1. `Directory` entries first (verifying every component via `symlink_metadata`).
/// 2. `File` entries second (verifying every parent via `symlink_metadata`, opening with
///    `create_new(true)` + `O_NOFOLLOW` before any symlink exists in `staged_root`).
/// 3. `Symlink` entries LAST (re-verifying ancestors and chained target containment).
fn materialize_delta_entries_staged(
    manifest: &StoreClosureManifest,
    resolved_files: &BTreeMap<String, Vec<u8>>,
    staged_root: &Path,
    dest_path: &Path,
) -> Result<(), DistributedCaStoreError> {
    let is_single_root_entry = manifest.files.len() == 1 && manifest.files[0].rel_path.is_empty();
    if is_single_root_entry {
        let entry = &manifest.files[0];
        match entry.kind {
            StoreClosureEntryKind::File => {
                let bytes = resolved_files
                    .get(&entry.rel_path)
                    .ok_or_else(|| DistributedCaStoreError::InvalidArchive("missing resolved root file".to_string()))?;
                let mut file = open_staged_file_create_new_nofollow(staged_root)?;
                file.write_all(bytes).map_err(|source| DistributedCaStoreError::Io {
                    context: format!("write-staged-delta-root-file:{}", staged_root.display()),
                    source,
                })?;
                set_file_executable_mode(&file, entry.executable, staged_root)?;
            }
            StoreClosureEntryKind::Symlink => {
                let target = entry
                    .symlink_target
                    .as_deref()
                    .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing symlink target".to_string()))?;
                validate_symlink_target_within_dest(Path::new(""), target.as_bytes(), dest_path)?;
                create_symlink_bytes(target.as_bytes(), staged_root)?;
            }
            StoreClosureEntryKind::Directory => {
                fs::create_dir(staged_root).map_err(|source| DistributedCaStoreError::Io {
                    context: format!("create-staged-delta-root-dir:{}", staged_root.display()),
                    source,
                })?;
            }
        }
        return Ok(());
    }

    fs::create_dir(staged_root).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-staged-delta-root:{}", staged_root.display()),
        source,
    })?;

    // Phase 1: Directory entries ONLY.
    for entry in &manifest.files {
        if entry.kind == StoreClosureEntryKind::Directory {
            let _ = ensure_staged_dir_no_symlink(staged_root, &entry.rel_path)?;
        }
    }

    // Phase 2: Regular file entries ONLY (zero symlinks exist in staged_root yet; every parent
    // verified via symlink_metadata; leaf opened with create_new + O_NOFOLLOW).
    for entry in &manifest.files {
        if entry.kind == StoreClosureEntryKind::File {
            let file_path = ensure_staged_parent_dirs_no_symlink(staged_root, &entry.rel_path)?;
            let bytes = resolved_files.get(&entry.rel_path).ok_or_else(|| {
                DistributedCaStoreError::InvalidArchive(format!("missing resolved file '{}'", entry.rel_path))
            })?;
            let mut file = open_staged_file_create_new_nofollow(&file_path)?;
            file.write_all(bytes).map_err(|source| DistributedCaStoreError::Io {
                context: format!("write-staged-delta-file:{}", file_path.display()),
                source,
            })?;
            set_file_executable_mode(&file, entry.executable, &file_path)?;
        }
    }

    // Phase 3: Symlink entries LAST (only after all directories and regular files are written).
    let mut symlink_targets: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in &manifest.files {
        if entry.kind == StoreClosureEntryKind::Symlink {
            let target = entry
                .symlink_target
                .as_deref()
                .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing symlink target".to_string()))?;
            let _ = symlink_targets.insert(entry.rel_path.as_str(), target);
        }
    }
    for entry in &manifest.files {
        if entry.kind == StoreClosureEntryKind::Symlink {
            let link_path = ensure_staged_parent_dirs_no_symlink(staged_root, &entry.rel_path)?;
            if fs::symlink_metadata(&link_path).is_ok() {
                return Err(DistributedCaStoreError::InvalidArchive(format!(
                    "staged symlink path '{}' collides with an existing entry",
                    entry.rel_path
                )));
            }
            let target = entry
                .symlink_target
                .as_deref()
                .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing symlink target".to_string()))?;
            let rel_parent = Path::new(&entry.rel_path).parent().unwrap_or_else(|| Path::new(""));
            validate_symlink_target_within_dest(rel_parent, target.as_bytes(), dest_path)?;
            validate_manifest_symlink_chain(&entry.rel_path, target, &symlink_targets, dest_path)?;
            create_symlink_bytes(target.as_bytes(), &link_path)?;
        }
    }

    Ok(())
}

fn try_fetch_and_materialize_via_delta<FC>(
    manifest: &StoreClosureManifest,
    manifest_blake3: &str,
    cas_url: &str,
    dest_store: &Path,
    dest_path: &Path,
    delta_basis: Option<&DeltaFetchBasis>,
    timeout: Duration,
    source_label: &mut String,
    fallback_chunk: &mut FC,
) -> Result<Option<FetchReceipt>, DistributedCaStoreError>
where
    FC: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
{
    if manifest.files.is_empty() || !manifest.files.iter().any(|entry| entry.delta_patch.is_some()) {
        return Ok(None);
    }

    // Fail-closed pre-check: sum of declared file sizes must not exceed
    // MAX_DELTA_FETCH_IN_MEMORY_BYTES.
    let mut declared_file_bytes: u64 = 0;
    for entry in &manifest.files {
        if entry.kind == StoreClosureEntryKind::File {
            let expected_size = entry
                .size
                .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing file size".to_string()))?;
            declared_file_bytes =
                declared_file_bytes.checked_add(expected_size).ok_or(DistributedCaStoreError::BoundExceeded {
                    context: "delta_fetch.resolved_files_bytes".to_string(),
                    actual: u64::MAX,
                    max: MAX_DELTA_FETCH_IN_MEMORY_BYTES,
                })?;
            if declared_file_bytes > MAX_DELTA_FETCH_IN_MEMORY_BYTES {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "delta_fetch.resolved_files_bytes".to_string(),
                    actual: declared_file_bytes,
                    max: MAX_DELTA_FETCH_IN_MEMORY_BYTES,
                });
            }
        }
    }

    let limits = ZstdPatchLimits::default();
    let mut local_bases: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut local_bases_bytes: u64 = 0;
    for entry in &manifest.files {
        if let Some(dp) = entry.delta_patch.as_ref()
            && let Some(base_bytes) = locate_local_blob_for_delta(
                delta_basis,
                dest_store,
                &entry.rel_path,
                &dp.base_blake3,
                dp.base_size,
                limits.max_base_blob_bytes,
            )
        {
            let base_len = u64::try_from(base_bytes.len()).unwrap_or(u64::MAX);
            let Some(next_bases_bytes) = local_bases_bytes.checked_add(base_len) else {
                break;
            };
            if next_bases_bytes > MAX_DELTA_FETCH_IN_MEMORY_BYTES {
                break;
            }
            local_bases_bytes = next_bases_bytes;
            let _ = local_bases.insert(entry.rel_path.clone(), base_bytes);
        }
    }

    if local_bases.is_empty() {
        return Ok(None);
    }

    let mut resolved_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut resolved_files_bytes: u64 = 0;
    let mut delta_reconstructed_files: u64 = 0;
    let mut delta_patch_bytes_fetched: u64 = 0;
    let mut fetched_objects: u64 = 0;

    for entry in &manifest.files {
        if entry.kind != StoreClosureEntryKind::File {
            continue;
        }
        let expected_b3 = entry
            .blake3
            .as_ref()
            .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing file blake3".to_string()))?;
        let expected_size = entry
            .size
            .ok_or_else(|| DistributedCaStoreError::InvalidManifest("missing file size".to_string()))?;

        if let Some(dp) = entry.delta_patch.as_ref()
            && let Some(base_bytes) = local_bases.remove(&entry.rel_path)
        {
            let Some(patch_bytes) = fetch_cas_object_with_fallback_verified(
                &dp.patch_blake3,
                cas_url,
                timeout,
                source_label,
                fallback_chunk,
            )?
            else {
                // Patch object absent (404): seamlessly fall back to FastCDC NAR chunks.
                return Ok(None);
            };
            let actual_patch_len = u64::try_from(patch_bytes.len()).unwrap_or(u64::MAX);
            if actual_patch_len != dp.patch_size {
                return Err(DistributedCaStoreError::InvalidArchive(format!(
                    "delta patch '{}' length mismatch: expected {}, got {actual_patch_len}",
                    dp.patch_blake3, dp.patch_size
                )));
            }
            let reconstructed = apply_delta_v1_patch(&base_bytes, &patch_bytes)?;
            drop(base_bytes);
            let actual_target_len = u64::try_from(reconstructed.len()).unwrap_or(u64::MAX);
            if actual_target_len != dp.target_size {
                return Err(DistributedCaStoreError::InvalidArchive(format!(
                    "delta reconstructed '{}' length mismatch: expected {}, got {actual_target_len}",
                    entry.rel_path, dp.target_size
                )));
            }
            let actual_target_b3 = blake3::hash(&reconstructed).to_hex().to_string();
            if !constant_time_eq(actual_target_b3.as_bytes(), dp.target_blake3.as_bytes()) {
                return Err(DistributedCaStoreError::DigestMismatch {
                    context: format!("delta-reconstructed:{}", entry.rel_path),
                    expected: dp.target_blake3.as_str().to_string(),
                    actual: actual_target_b3,
                });
            }
            delta_reconstructed_files = delta_reconstructed_files.saturating_add(1);
            delta_patch_bytes_fetched = delta_patch_bytes_fetched.saturating_add(actual_patch_len);
            insert_resolved_delta_file(
                &mut resolved_files,
                &mut resolved_files_bytes,
                entry.rel_path.clone(),
                reconstructed,
                MAX_DELTA_FETCH_IN_MEMORY_BYTES,
            )?;
            continue;
        }

        // Non-delta file or file without local base: check local basis/CAS first, then CAS HTTP.
        if let Some(local_bytes) = locate_local_blob_for_delta(
            delta_basis,
            dest_store,
            &entry.rel_path,
            expected_b3,
            Some(expected_size),
            MAX_CLOSURE_ARCHIVE_BYTES,
        ) {
            insert_resolved_delta_file(
                &mut resolved_files,
                &mut resolved_files_bytes,
                entry.rel_path.clone(),
                local_bytes,
                MAX_DELTA_FETCH_IN_MEMORY_BYTES,
            )?;
            continue;
        }
        let Some(remote_bytes) =
            fetch_cas_object_with_fallback_verified(expected_b3, cas_url, timeout, source_label, fallback_chunk)?
        else {
            // Non-delta blob absent (404): seamlessly fall back to FastCDC NAR chunks.
            return Ok(None);
        };
        if u64::try_from(remote_bytes.len()).unwrap_or(u64::MAX) != expected_size {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "fetched file '{}' length mismatch: expected {}, got {}",
                entry.rel_path,
                expected_size,
                remote_bytes.len()
            )));
        }
        fetched_objects = fetched_objects.saturating_add(1);
        insert_resolved_delta_file(
            &mut resolved_files,
            &mut resolved_files_bytes,
            entry.rel_path.clone(),
            remote_bytes,
            MAX_DELTA_FETCH_IN_MEMORY_BYTES,
        )?;
    }

    fs::create_dir_all(dest_store).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-dest-parent:{}", dest_store.display()),
        source,
    })?;
    let stage_dir = Builder::new().prefix(".mantle-ca-delta-stage-").tempdir_in(dest_store).map_err(|source| {
        DistributedCaStoreError::Io {
            context: format!("create-delta-stage-dir:{}", dest_store.display()),
            source,
        }
    })?;
    let staged_root = stage_dir.path().join("payload");

    materialize_delta_entries_staged(manifest, &resolved_files, &staged_root, dest_path)?;

    // Fail-closed whole-closure canonical NAR verification before atomic promotion to dest_path.
    let reconstructed_nar = serialize_store_path_canonical(&staged_root)?;
    let reconstructed_nar_b3 = blake3::hash(&reconstructed_nar).to_hex().to_string();
    if !constant_time_eq(reconstructed_nar_b3.as_bytes(), manifest.nar_blake3.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: "delta-reconstructed-nar".to_string(),
            expected: manifest.nar_blake3.clone(),
            actual: reconstructed_nar_b3,
        });
    }

    match fs::rename(&staged_root, dest_path) {
        Ok(()) => {}
        Err(rename_err) => {
            if fs::symlink_metadata(dest_path).is_ok() {
                let existing_nar = serialize_store_path_canonical(dest_path)?;
                let existing_digest = blake3::hash(&existing_nar).to_hex().to_string();
                if constant_time_eq(existing_digest.as_bytes(), manifest.nar_blake3.as_bytes()) {
                    return Ok(Some(FetchReceipt {
                        schema: STORE_FETCH_RECEIPT_SCHEMA.to_string(),
                        store_path: manifest.store_path.clone(),
                        store_hash32: manifest.store_hash32.clone(),
                        dest_path: dest_path.display().to_string(),
                        manifest_blake3: manifest_blake3.to_string(),
                        nar_blake3: manifest.nar_blake3.clone(),
                        chunk_count: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
                        total_bytes: manifest.total_bytes,
                        fetched_chunks: 0,
                        source: "local-idempotent".to_string(),
                        already_present: true,
                        delta_reconstructed_files: 0,
                        delta_patch_bytes_fetched: 0,
                    }));
                }
            }
            return Err(DistributedCaStoreError::Io {
                context: format!("atomic-rename-delta-to-dest:{}", dest_path.display()),
                source: rename_err,
            });
        }
    }

    let delta_source = format!("{source_label}+delta.v1");
    Ok(Some(FetchReceipt {
        schema: STORE_FETCH_RECEIPT_SCHEMA.to_string(),
        store_path: manifest.store_path.clone(),
        store_hash32: manifest.store_hash32.clone(),
        dest_path: dest_path.display().to_string(),
        manifest_blake3: manifest_blake3.to_string(),
        nar_blake3: manifest.nar_blake3.clone(),
        chunk_count: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
        total_bytes: manifest.total_bytes,
        fetched_chunks: fetched_objects,
        source: delta_source,
        already_present: false,
        delta_reconstructed_files,
        delta_patch_bytes_fetched,
    }))
}

/// Fetch a store path closure from Aspen CAS HTTP without peer fallback.
pub fn fetch_store_path_from_cas(
    store_ref: &str,
    cas_url: &str,
    dest_store: &Path,
    timeout: Duration,
) -> Result<FetchReceipt, DistributedCaStoreError> {
    fetch_store_path_with_fallback_and_delta_basis(
        store_ref,
        cas_url,
        dest_store,
        None,
        timeout,
        |_hash32| Ok(None),
        |_digest| Ok(None),
    )
}

/// Fetch a store path closure from Aspen CAS HTTP using optional local `delta.v1` basis
/// directories / local CAS objects before falling back seamlessly to FastCDC chunks.
pub fn fetch_store_path_from_cas_with_delta_basis(
    store_ref: &str,
    cas_url: &str,
    dest_store: &Path,
    delta_basis: &DeltaFetchBasis,
    timeout: Duration,
) -> Result<FetchReceipt, DistributedCaStoreError> {
    fetch_store_path_with_fallback_and_delta_basis(
        store_ref,
        cas_url,
        dest_store,
        Some(delta_basis),
        timeout,
        |_hash32| Ok(None),
        |_digest| Ok(None),
    )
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
    fallback_manifest: FM,
    fallback_chunk: FC,
) -> Result<FetchReceipt, DistributedCaStoreError>
where
    FM: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
    FC: FnMut(&str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError>,
{
    fetch_store_path_with_fallback_and_delta_basis(
        store_ref,
        cas_url,
        dest_store,
        None,
        timeout,
        fallback_manifest,
        fallback_chunk,
    )
}

/// Fetch a store path closure from Aspen CAS HTTP with both pluggable peer fallback closures
/// AND optional local `delta.v1` reconstruction basis lookup.
pub fn fetch_store_path_with_fallback_and_delta_basis<FM, FC>(
    store_ref: &str,
    cas_url: &str,
    dest_store: &Path,
    delta_basis: Option<&DeltaFetchBasis>,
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
                delta_reconstructed_files: 0,
                delta_patch_bytes_fetched: 0,
            });
        }
        return Err(DistributedCaStoreError::AlreadyExistsWithMismatch {
            dest: dest_path.display().to_string(),
            expected: manifest.nar_blake3,
            actual: existing_digest,
        });
    }

    if let Some(delta_receipt) = try_fetch_and_materialize_via_delta(
        &manifest,
        &manifest_blake3,
        cas_url,
        dest_store,
        &dest_path,
        delta_basis,
        timeout,
        &mut source_label,
        &mut fallback_chunk,
    )? {
        return Ok(delta_receipt);
    }

    let mut chunk_cache: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut chunk_payloads: Vec<Vec<u8>> = Vec::with_capacity(manifest.chunks.len());
    let mut fetched_chunks: u64 = 0;

    for chunk in &manifest.chunks {
        if let Some(cached) = chunk_cache.get(chunk.blake3.as_str()) {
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
                expected: chunk.blake3.as_str().to_string(),
                actual: actual_digest,
            });
        }
        fetched_chunks = fetched_chunks.saturating_add(1);
        let _ = chunk_cache.insert(chunk.blake3.as_str().to_string(), fetched.clone());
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
        delta_reconstructed_files: 0,
        delta_patch_bytes_fetched: 0,
    })
}

/// Wire representation of a chunked large-blob CA manifest (`mantle.chunked-blob.v1`).
///
/// Must pass [`VerifiedChunkedBlobManifest::verify_and_admit`] before use.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkedBlobManifest {
    pub schema: String,
    pub name: String,
    pub file_blake3: String,
    pub total_bytes: u64,
    pub chunks: Vec<StoreChunkRef>,
}

/// Compile-time sealed witness proving a [`ChunkedBlobManifest`] passed schema,
/// safe filename, BLAKE3 digest, and contiguous non-zero chunk coverage validation.
///
/// External callers cannot forge a verified manifest via struct literal construction,
/// `Default`, or `serde::Deserialize`:
///
/// ```compile_fail
/// use crunch_store::distributed_ca_store::VerifiedChunkedBlobManifest;
/// let _forged = VerifiedChunkedBlobManifest::default();
/// ```
///
/// ```compile_fail
/// use crunch_store::distributed_ca_store::VerifiedChunkedBlobManifest;
/// let _forged = VerifiedChunkedBlobManifest {
///     schema: "mantle.chunked-blob.v1".to_string(),
///     name: "model.gguf".to_string(),
///     file_blake3: "00".repeat(32),
///     total_bytes: 0,
///     chunks: Vec::new(),
/// };
/// ```
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedChunkedBlobManifest {
    schema: String,
    name: String,
    file_blake3: String,
    total_bytes: u64,
    chunks: Vec<StoreChunkRef>,
}

impl VerifiedChunkedBlobManifest {
    /// Validate every schema, name, BLAKE3 digest, and contiguous chunk-coverage invariant
    /// fail-closed before admitting a [`VerifiedChunkedBlobManifest`] witness.
    pub fn verify_and_admit(manifest: ChunkedBlobManifest) -> Result<Self, DistributedCaStoreError> {
        if manifest.schema != CHUNKED_BLOB_MANIFEST_SCHEMA {
            return Err(DistributedCaStoreError::InvalidManifest(format!(
                "unsupported chunked-blob schema '{}', expected '{CHUNKED_BLOB_MANIFEST_SCHEMA}'",
                manifest.schema
            )));
        }
        let _ = validate_archive_entry_name(manifest.name.as_bytes())?;
        let _ = validate_blake3_hex(&manifest.file_blake3)?;

        if manifest.chunks.len() > MAX_LARGE_BLOB_CHUNKS {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "chunked_blob_manifest.chunks".to_string(),
                actual: u64::try_from(manifest.chunks.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_LARGE_BLOB_CHUNKS).unwrap_or(u64::MAX),
            });
        }

        let max_chunk_bytes = u64::try_from(MAX_CAS_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX);
        let mut expected_offset: u64 = 0;
        for chunk in &manifest.chunks {
            let _ = validate_blake3_hex(&chunk.blake3)?;
            if chunk.length == 0 {
                return Err(DistributedCaStoreError::InvalidManifest(
                    "chunked-blob chunk length must be non-zero".to_string(),
                ));
            }
            if chunk.length > max_chunk_bytes {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "chunked_blob_manifest.chunk.length".to_string(),
                    actual: chunk.length,
                    max: max_chunk_bytes,
                });
            }
            if chunk.offset != expected_offset {
                return Err(DistributedCaStoreError::InvalidManifest(format!(
                    "non-contiguous chunked-blob offset {}, expected {expected_offset}",
                    chunk.offset
                )));
            }
            expected_offset = expected_offset.checked_add(chunk.length).ok_or_else(|| {
                DistributedCaStoreError::InvalidManifest("chunked-blob offset overflowed u64".to_string())
            })?;
        }

        if expected_offset != manifest.total_bytes {
            return Err(DistributedCaStoreError::InvalidManifest(format!(
                "chunked-blob chunk total {expected_offset} does not equal total_bytes {}",
                manifest.total_bytes
            )));
        }
        if manifest.total_bytes == 0 {
            let empty_digest = blake3::hash(&[]).to_hex().to_string();
            if !constant_time_eq(manifest.file_blake3.as_bytes(), empty_digest.as_bytes()) {
                return Err(DistributedCaStoreError::DigestMismatch {
                    context: "chunked-blob-empty-file".to_string(),
                    expected: empty_digest,
                    actual: manifest.file_blake3,
                });
            }
        }

        Ok(Self {
            schema: manifest.schema,
            name: manifest.name,
            file_blake3: manifest.file_blake3,
            total_bytes: manifest.total_bytes,
            chunks: manifest.chunks,
        })
    }

    /// Parse and strictly admit a [`VerifiedChunkedBlobManifest`] from JSON bytes.
    pub fn from_json_bytes_verified(bytes: &[u8]) -> Result<Self, DistributedCaStoreError> {
        if bytes.len() > MAX_LARGE_BLOB_MANIFEST_JSON_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "chunked_blob_manifest.json_bytes".to_string(),
                actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_LARGE_BLOB_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
            });
        }
        let raw: ChunkedBlobManifest = serde_json::from_slice(bytes).map_err(|error| {
            DistributedCaStoreError::InvalidManifest(format!("parse chunked-blob manifest JSON: {error}"))
        })?;
        Self::verify_and_admit(raw)
    }

    /// Serialize this verified manifest into bounded canonical JSON bytes.
    pub fn to_canonical_json_bytes(&self) -> Result<Vec<u8>, DistributedCaStoreError> {
        let bytes = serde_json::to_vec(self).map_err(|error| {
            DistributedCaStoreError::InvalidManifest(format!("serialize chunked-blob manifest: {error}"))
        })?;
        if bytes.len() > MAX_LARGE_BLOB_MANIFEST_JSON_BYTES {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "chunked_blob_manifest.json_bytes".to_string(),
                actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_LARGE_BLOB_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
            });
        }
        Ok(bytes)
    }

    /// Return the validated schema string (`"mantle.chunked-blob.v1"`).
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Return the validated asset basename.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the validated whole-file 64-hex BLAKE3 digest.
    #[must_use]
    pub fn file_blake3(&self) -> &str {
        &self.file_blake3
    }

    /// Return the validated total file length in bytes.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Return the validated contiguous chunk list.
    #[must_use]
    pub fn chunks(&self) -> &[StoreChunkRef] {
        &self.chunks
    }
}

/// Compile-time sealed witness admitting a validated `(state_dir, cas_dir)` pair for
/// unified CAS blob migration (`mantle ca-store unify-blobs`).
///
/// Guarantees both paths are safe canonical directories outside `/nix/store` and
/// `/run/secrets`, contain no `..` traversal components, and do not reference banned
/// legacy split state directories (`rust-cache-state`, `mantle-store-state`,
/// `eval-daemon-state`).
///
/// Cannot be forged via struct literal construction, `Default`, or `serde::Deserialize`:
///
/// ```compile_fail
/// use crunch_store::distributed_ca_store::UnifiedCasBlobPermit;
/// let _forged = UnifiedCasBlobPermit::default();
/// ```
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use crunch_store::distributed_ca_store::UnifiedCasBlobPermit;
/// let _forged = UnifiedCasBlobPermit {
///     state_dir: PathBuf::from("/var/lib/kiln-mantle/rust-cache-state"),
///     cas_dir: PathBuf::from("/var/lib/kiln-mantle/cas"),
/// };
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnifiedCasBlobPermit {
    state_dir: PathBuf,
    cas_dir: PathBuf,
}

impl UnifiedCasBlobPermit {
    /// Validate and admit `(state_dir, cas_dir)` fail-closed.
    pub fn admit(state_dir: impl AsRef<Path>, cas_dir: impl AsRef<Path>) -> Result<Self, DistributedCaStoreError> {
        let valid_state = validate_unified_cas_dir(state_dir.as_ref(), "state_dir")?;
        let valid_cas = validate_unified_cas_dir(cas_dir.as_ref(), "cas_dir")?;
        Ok(Self {
            state_dir: valid_state,
            cas_dir: valid_cas,
        })
    }

    /// Return the validated unified state directory path.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Return the validated Aspen CAS root directory path.
    #[must_use]
    pub fn cas_dir(&self) -> &Path {
        &self.cas_dir
    }
}

fn check_disallowed_unified_dir_segments(path: &Path, label: &str) -> Result<(), DistributedCaStoreError> {
    if path == Path::new("/") {
        return Err(DistributedCaStoreError::InvalidPath {
            path: path.display().to_string(),
            reason: format!("{label} must not be filesystem root '/'"),
        });
    }
    if path.starts_with(Path::new("/nix/store")) {
        return Err(DistributedCaStoreError::InvalidPath {
            path: path.display().to_string(),
            reason: format!("{label} must be outside /nix/store"),
        });
    }
    if path.starts_with(Path::new("/run/secrets")) {
        return Err(DistributedCaStoreError::InvalidPath {
            path: path.display().to_string(),
            reason: format!("{label} must be outside /run/secrets"),
        });
    }
    for component in path.components() {
        if let Component::Normal(seg) = component {
            let Some(seg_str) = seg.to_str() else {
                return Err(DistributedCaStoreError::InvalidPath {
                    path: path.display().to_string(),
                    reason: format!("{label} contains non-UTF-8 path segment"),
                });
            };
            if LEGACY_SPLIT_STATE_DIR_NAMES.contains(&seg_str) {
                return Err(DistributedCaStoreError::InvalidPath {
                    path: path.display().to_string(),
                    reason: format!("{label} references banned legacy split state directory '{seg_str}'"),
                });
            }
        }
    }
    Ok(())
}

fn validate_unified_cas_dir(path: &Path, label: &str) -> Result<PathBuf, DistributedCaStoreError> {
    let raw = path.to_str().ok_or_else(|| DistributedCaStoreError::InvalidPath {
        path: path.display().to_string(),
        reason: format!("{label} is not valid UTF-8"),
    })?;
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
        return Err(DistributedCaStoreError::InvalidPath {
            path: raw.to_string(),
            reason: format!("{label} must be non-empty without NUL or backslash"),
        });
    }
    if !path.is_absolute() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: raw.to_string(),
            reason: format!("{label} must be an absolute path"),
        });
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DistributedCaStoreError::PathTraversal { entry: raw.to_string() });
        }
    }
    let normalized = normalize_lexical_absolute(path).ok_or_else(|| DistributedCaStoreError::InvalidPath {
        path: raw.to_string(),
        reason: format!("{label} failed lexical normalization"),
    })?;
    check_disallowed_unified_dir_segments(&normalized, label)?;
    if path.exists() {
        let canonical = fs::canonicalize(path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("canonicalize-{label}:{}", path.display()),
            source,
        })?;
        check_disallowed_unified_dir_segments(&canonical, label)?;
        if !canonical.is_dir() {
            return Err(DistributedCaStoreError::InvalidPath {
                path: canonical.display().to_string(),
                reason: format!("{label} exists but is not a directory"),
            });
        }
        return Ok(canonical);
    }
    Ok(normalized)
}

/// Receipt emitted by `mantle ca-store put-large`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LargeBlobPutReceipt {
    pub schema: String,
    pub name: String,
    pub file_blake3: String,
    pub manifest_blake3: String,
    pub total_bytes: u64,
    pub chunk_bytes: u64,
    pub chunk_count: u64,
    pub dedup_reused_chunks: u64,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_root_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_root_generation: Option<u64>,
}

/// Receipt emitted by `mantle ca-store get-large`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LargeBlobGetReceipt {
    pub schema: String,
    pub name: String,
    pub manifest_blake3: String,
    pub file_blake3: String,
    pub dest_path: String,
    pub total_bytes: u64,
    pub chunk_count: u64,
    pub source: String,
}

/// Receipt emitted by `mantle ca-store verify-large`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LargeBlobVerifyReceipt {
    pub schema: String,
    pub name: String,
    pub manifest_blake3: String,
    pub file_blake3: String,
    pub total_bytes: u64,
    pub chunk_count: u64,
    pub verified: bool,
    pub source: String,
}

/// Deterministic JSON report emitted by `mantle ca-store unify-blobs`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnifyCasBlobsReport {
    pub schema: String,
    pub state_dir: String,
    pub cas_dir: String,
    pub blobs_dir: String,
    pub blobs_scanned: u64,
    pub blobs_hardlinked: u64,
    pub blobs_copied_fallback: u64,
    pub blobs_already_in_cas: u64,
    pub bytes_unified: u64,
    pub zero_double_storage: bool,
    #[serde(default)]
    pub store_files_scanned: u64,
    #[serde(default)]
    pub store_files_unified_hardlink: u64,
    #[serde(default)]
    pub store_files_unified_reflink: u64,
    #[serde(default)]
    pub store_files_copied: u64,
    #[serde(default)]
    pub bytes_deduplicated: u64,
    #[serde(default)]
    pub skipped_writable_or_symlink: u64,
    #[serde(default)]
    pub skipped_needs_copy: u64,
}

/// Alias matching the Wave A+B store-unification report naming.
pub type UnifyBlobsReport = UnifyCasBlobsReport;

/// Options controlling [`unify_local_blobs_into_cas_with_options`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UnifyBlobsOptions {
    /// When `false` (the default), files that cannot be zero-copy hardlinked or `FICLONE`
    /// reflinked are skipped and counted in `skipped_needs_copy` rather than silently
    /// byte-copied (preventing unexpected disk-fill under `fs.protected_hardlinks=1` or `EXDEV`).
    ///
    /// When `true`, a `statvfs` disk-space preflight ensures available bytes cover the total
    /// pending copy bytes plus 20% headroom before copying.
    pub allow_copy: bool,
}

/// Outcome of a pluggable fallback clone attempt (e.g. Linux `FICLONE` CoW reflink ->
/// hardlink -> atomic byte copy) used when unifying `--store-dir` files into Aspen CAS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreCloneFallbackOutcome {
    Reflinked,
    Hardlinked,
    Copied,
}

/// Single deterministic file entry in a [`SyncedDirManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncedDirFileEntry {
    pub rel_path: String,
    pub blake3: Blake3Hex,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunked_manifest_blake3: Option<String>,
}

/// Deterministic directory manifest stored in Aspen CAS by `mantle ca-store sync-dir`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncedDirManifest {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_key: Option<String>,
    pub file_count: u64,
    pub total_bytes: u64,
    pub entries: Vec<SyncedDirFileEntry>,
}

/// Receipt emitted by `mantle ca-store sync-dir`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncDirReceipt {
    pub schema: String,
    pub dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_key: Option<String>,
    pub manifest_blake3: String,
    pub files_indexed: u64,
    pub objects_uploaded: u64,
    pub dedup_reused_objects: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_root_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas_root_generation: Option<u64>,
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, std::io::Error> {
    let mut filled = 0_usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled = filled.saturating_add(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn hash_file_streaming(path: &Path) -> Result<(String, u64), DistributedCaStoreError> {
    let mut file = File::open(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("open-hash-file:{}", path.display()),
        source,
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0_u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-hash-file:{}", path.display()),
            source,
        })?;
        if n == 0 {
            break;
        }
        let _ = hasher.update(&buf[..n]);
        let added = u64::try_from(n).unwrap_or(u64::MAX);
        total = total.checked_add(added).ok_or_else(|| DistributedCaStoreError::BoundExceeded {
            context: format!("file-bytes:{}", path.display()),
            actual: u64::MAX,
            max: u64::MAX,
        })?;
    }
    Ok((hasher.finalize().to_hex().to_string(), total))
}

fn local_cas_object_path(cas_dir: &Path, digest_hex: &str) -> Result<PathBuf, DistributedCaStoreError> {
    let _ = validate_blake3_hex(digest_hex)?;
    Ok(cas_dir.join("objects").join(&digest_hex[..2]).join(digest_hex))
}

fn write_local_cas_object_atomic(
    cas_dir: &Path,
    digest_hex: &str,
    bytes: &[u8],
) -> Result<(), DistributedCaStoreError> {
    let _ = validate_blake3_hex(digest_hex)?;
    let actual = blake3::hash(bytes).to_hex().to_string();
    if !constant_time_eq(actual.as_bytes(), digest_hex.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("local-cas-put:{digest_hex}"),
            expected: digest_hex.to_string(),
            actual,
        });
    }
    let target = local_cas_object_path(cas_dir, digest_hex)?;
    if target.is_file() {
        let (existing_digest, _) = hash_file_streaming(&target)?;
        if constant_time_eq(existing_digest.as_bytes(), digest_hex.as_bytes()) {
            return Ok(());
        }
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("local-cas-existing:{digest_hex}"),
            expected: digest_hex.to_string(),
            actual: existing_digest,
        });
    }
    let Some(shard_dir) = target.parent() else {
        return Err(DistributedCaStoreError::InvalidPath {
            path: target.display().to_string(),
            reason: "missing shard parent directory".to_string(),
        });
    };
    fs::create_dir_all(shard_dir).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-cas-shard:{}", shard_dir.display()),
        source,
    })?;
    let mut temp = Builder::new().prefix(".mantle-cas-obj-").tempfile_in(shard_dir).map_err(|source| {
        DistributedCaStoreError::Io {
            context: format!("create-cas-temp:{}", shard_dir.display()),
            source,
        }
    })?;
    temp.write_all(bytes).map_err(|source| DistributedCaStoreError::Io {
        context: format!("write-cas-temp:{}", target.display()),
        source,
    })?;
    temp.as_file().sync_all().map_err(|source| DistributedCaStoreError::Io {
        context: format!("sync-cas-temp:{}", target.display()),
        source,
    })?;
    match temp.persist_noclobber(&target) {
        Ok(_) => Ok(()),
        Err(persist_err) if persist_err.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let (existing_digest, _) = hash_file_streaming(&target)?;
            if constant_time_eq(existing_digest.as_bytes(), digest_hex.as_bytes()) {
                return Ok(());
            }
            Err(DistributedCaStoreError::DigestMismatch {
                context: format!("local-cas-existing-race:{digest_hex}"),
                expected: digest_hex.to_string(),
                actual: existing_digest,
            })
        }
        Err(persist_err) => Err(DistributedCaStoreError::Io {
            context: format!("persist-cas-object:{}", target.display()),
            source: persist_err.error,
        }),
    }
}

fn read_local_cas_object_verified(
    cas_dir: &Path,
    digest_hex: &str,
) -> Result<Option<Vec<u8>>, DistributedCaStoreError> {
    let target = local_cas_object_path(cas_dir, digest_hex)?;
    let file = match File::open(&target) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(DistributedCaStoreError::Io {
                context: format!("open-local-cas-object:{}", target.display()),
                source,
            });
        }
    };
    let max_bytes = u64::try_from(MAX_CAS_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-local-cas-object:{}", target.display()),
            source,
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: format!("local-cas-object:{digest_hex}"),
            actual: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            max: max_bytes,
        });
    }
    let actual = blake3::hash(&bytes).to_hex().to_string();
    if !constant_time_eq(actual.as_bytes(), digest_hex.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("local-cas-get:{digest_hex}"),
            expected: digest_hex.to_string(),
            actual,
        });
    }
    Ok(Some(bytes))
}

fn fetch_cas_object_verified(
    digest_hex: &str,
    cas_url: &str,
    local_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<(Vec<u8>, &'static str), DistributedCaStoreError> {
    if let Some(cas_dir) = local_cas_dir {
        let bytes = read_local_cas_object_verified(cas_dir, digest_hex)?
            .ok_or_else(|| DistributedCaStoreError::NotFound(format!("local-cas/objects/{digest_hex}")))?;
        return Ok((bytes, "local-cas-dir"));
    }
    let bytes = cas_http_get_object(cas_url, digest_hex, timeout)?
        .ok_or_else(|| DistributedCaStoreError::NotFound(format!("objects/{digest_hex}")))?;
    Ok((bytes, "cas-http"))
}

/// Stream a large file into fixed-size BLAKE3 chunks (default 4 MiB) and publish both
/// chunks and a sealed [`VerifiedChunkedBlobManifest`] into Aspen CAS.
///
/// Supports either idempotent UCAN-authenticated HTTP `PUT /v1/cas/objects/<b3>` or direct
/// sharded local CAS writes (`hardlink_cas_dir`, using hardlinks for single-chunk files and
/// zero HTTP body overhead for multi-gigabyte assets such as 92 GB GGUF models).
pub fn put_large_blob_to_cas(
    file_path: &Path,
    name_override: Option<&str>,
    chunk_bytes: usize,
    cas_url: &str,
    hardlink_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<LargeBlobPutReceipt, DistributedCaStoreError> {
    if !(MIN_LARGE_BLOB_CHUNK_BYTES..=MAX_LARGE_BLOB_CHUNK_BYTES).contains(&chunk_bytes) {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "put_large_blob.chunk_bytes".to_string(),
            actual: u64::try_from(chunk_bytes).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_LARGE_BLOB_CHUNK_BYTES).unwrap_or(u64::MAX),
        });
    }
    let asset_name = match name_override {
        Some(raw) => {
            let _ = validate_archive_entry_name(raw.as_bytes())?;
            raw.to_string()
        }
        None => extract_safe_basename(file_path)?,
    };
    let meta = fs::metadata(file_path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("stat-large-blob:{}", file_path.display()),
        source,
    })?;
    if !meta.is_file() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: file_path.display().to_string(),
            reason: "put-large input must be a regular file".to_string(),
        });
    }
    let file_len_hint = meta.len();

    let mut file = File::open(file_path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("open-large-blob:{}", file_path.display()),
        source,
    })?;

    let mut buf = vec![0_u8; chunk_bytes];
    let mut whole_hasher = blake3::Hasher::new();
    let mut chunks: Vec<StoreChunkRef> = Vec::new();
    let mut seen_digests: BTreeSet<String> = BTreeSet::new();
    let mut dedup_reused_chunks: u64 = 0;
    let mut offset: u64 = 0;

    loop {
        let n = read_exact_or_eof(&mut file, &mut buf).map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-large-blob:{}", file_path.display()),
            source,
        })?;
        if n == 0 {
            break;
        }
        if chunks.len() >= MAX_LARGE_BLOB_CHUNKS {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "put_large_blob.chunk_count".to_string(),
                actual: u64::try_from(chunks.len().saturating_add(1)).unwrap_or(u64::MAX),
                max: u64::try_from(MAX_LARGE_BLOB_CHUNKS).unwrap_or(u64::MAX),
            });
        }
        let slice = &buf[..n];
        let _ = whole_hasher.update(slice);
        let chunk_digest = Blake3Hex::from_bytes(blake3::hash(slice).as_bytes());
        let len_u64 = u64::try_from(n).unwrap_or(u64::MAX);

        if seen_digests.contains(chunk_digest.as_str()) {
            dedup_reused_chunks = dedup_reused_chunks.saturating_add(1);
        } else {
            if let Some(cas_dir) = hardlink_cas_dir {
                let target = local_cas_object_path(cas_dir, &chunk_digest)?;
                if let Ok(existing_meta) = fs::metadata(&target)
                    && existing_meta.is_file()
                    && existing_meta.len() == len_u64
                {
                    dedup_reused_chunks = dedup_reused_chunks.saturating_add(1);
                } else {
                    let single_chunk_exact = offset == 0 && len_u64 == file_len_hint;
                    let mut linked = false;
                    if single_chunk_exact {
                        if let Some(shard_dir) = target.parent() {
                            let _ = fs::create_dir_all(shard_dir);
                        }
                        if !target.exists() && fs::hard_link(file_path, &target).is_ok() {
                            linked = true;
                        }
                    }
                    if !linked {
                        write_local_cas_object_atomic(cas_dir, &chunk_digest, slice)?;
                    }
                }
            } else {
                cas_http_put_object(cas_url, &chunk_digest, slice, timeout)?;
            }
            let _ = seen_digests.insert(chunk_digest.as_str().to_string());
        }

        chunks.push(StoreChunkRef {
            blake3: chunk_digest,
            offset,
            length: len_u64,
        });
        offset = offset.checked_add(len_u64).ok_or_else(|| DistributedCaStoreError::BoundExceeded {
            context: "put_large_blob.total_bytes".to_string(),
            actual: u64::MAX,
            max: u64::MAX,
        })?;
    }

    let file_blake3 = whole_hasher.finalize().to_hex().to_string();
    let verified = VerifiedChunkedBlobManifest::verify_and_admit(ChunkedBlobManifest {
        schema: CHUNKED_BLOB_MANIFEST_SCHEMA.to_string(),
        name: asset_name,
        file_blake3,
        total_bytes: offset,
        chunks,
    })?;
    let manifest_bytes = verified.to_canonical_json_bytes()?;
    let manifest_blake3 = blake3::hash(&manifest_bytes).to_hex().to_string();

    let transport = if let Some(cas_dir) = hardlink_cas_dir {
        write_local_cas_object_atomic(cas_dir, &manifest_blake3, &manifest_bytes)?;
        "local-cas-dir"
    } else {
        cas_http_put_object(cas_url, &manifest_blake3, &manifest_bytes, timeout)?;
        "cas-http"
    };

    Ok(LargeBlobPutReceipt {
        schema: LARGE_BLOB_PUT_RECEIPT_SCHEMA.to_string(),
        name: verified.name().to_string(),
        file_blake3: verified.file_blake3().to_string(),
        manifest_blake3,
        total_bytes: verified.total_bytes(),
        chunk_bytes: u64::try_from(chunk_bytes).unwrap_or(u64::MAX),
        chunk_count: u64::try_from(verified.chunks().len()).unwrap_or(u64::MAX),
        dedup_reused_chunks,
        transport: transport.to_string(),
        cas_root_name: None,
        cas_root_generation: None,
    })
}

/// Stream-reassemble a chunked large blob from Aspen CAS (or a local sharded CAS dir) into
/// `dest_path`, verifying every chunk's length & BLAKE3 digest AND the whole-file BLAKE3
/// digest before atomically persisting to `dest_path`.
pub fn get_large_blob_from_cas(
    manifest_digest: &str,
    dest_path: &Path,
    cas_url: &str,
    local_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<LargeBlobGetReceipt, DistributedCaStoreError> {
    let _ = validate_blake3_hex(manifest_digest)?;
    let _ = extract_safe_basename(dest_path)?;
    let parent = dest_path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        DistributedCaStoreError::InvalidPath {
            path: dest_path.display().to_string(),
            reason: "destination path has no parent directory".to_string(),
        }
    })?;

    let (manifest_bytes, source) = fetch_cas_object_verified(manifest_digest, cas_url, local_cas_dir, timeout)?;
    let verified = VerifiedChunkedBlobManifest::from_json_bytes_verified(&manifest_bytes)?;

    fs::create_dir_all(parent).map_err(|source_err| DistributedCaStoreError::Io {
        context: format!("create-large-blob-dest-parent:{}", parent.display()),
        source: source_err,
    })?;
    let mut temp = Builder::new().prefix(".mantle-large-blob-").tempfile_in(parent).map_err(|source_err| {
        DistributedCaStoreError::Io {
            context: format!("create-large-blob-temp:{}", parent.display()),
            source: source_err,
        }
    })?;

    let mut whole_hasher = blake3::Hasher::new();
    let mut bytes_written: u64 = 0;

    for (idx, chunk) in verified.chunks().iter().enumerate() {
        let (chunk_bytes, _) = fetch_cas_object_verified(&chunk.blake3, cas_url, local_cas_dir, timeout)?;
        let actual_len = u64::try_from(chunk_bytes.len()).unwrap_or(u64::MAX);
        if actual_len != chunk.length {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "large-blob chunk[{idx}] length mismatch: expected {}, got {actual_len}",
                chunk.length
            )));
        }
        let _ = whole_hasher.update(&chunk_bytes);
        temp.write_all(&chunk_bytes).map_err(|source_err| DistributedCaStoreError::Io {
            context: format!("write-large-blob-chunk[{idx}]:{}", dest_path.display()),
            source: source_err,
        })?;
        bytes_written = bytes_written.saturating_add(actual_len);
    }

    if bytes_written != verified.total_bytes() {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "large-blob total bytes mismatch: expected {}, wrote {bytes_written}",
            verified.total_bytes()
        )));
    }
    let actual_file_blake3 = whole_hasher.finalize().to_hex().to_string();
    if !constant_time_eq(actual_file_blake3.as_bytes(), verified.file_blake3().as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("large-blob-file:{manifest_digest}"),
            expected: verified.file_blake3().to_string(),
            actual: actual_file_blake3,
        });
    }

    temp.as_file().sync_all().map_err(|source_err| DistributedCaStoreError::Io {
        context: format!("sync-large-blob-temp:{}", dest_path.display()),
        source: source_err,
    })?;
    let _ = temp.persist(dest_path).map_err(|persist_err| DistributedCaStoreError::Io {
        context: format!("persist-large-blob:{}", dest_path.display()),
        source: persist_err.error,
    })?;

    Ok(LargeBlobGetReceipt {
        schema: LARGE_BLOB_GET_RECEIPT_SCHEMA.to_string(),
        name: verified.name().to_string(),
        manifest_blake3: manifest_digest.to_string(),
        file_blake3: verified.file_blake3().to_string(),
        dest_path: dest_path.display().to_string(),
        total_bytes: verified.total_bytes(),
        chunk_count: u64::try_from(verified.chunks().len()).unwrap_or(u64::MAX),
        source: source.to_string(),
    })
}

/// Stream-verify a chunked large-blob manifest and every referenced chunk in Aspen CAS
/// (or a local sharded CAS dir) fail-closed without materializing to disk.
pub fn verify_large_blob_manifest(
    manifest_digest: &str,
    cas_url: &str,
    local_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<LargeBlobVerifyReceipt, DistributedCaStoreError> {
    let _ = validate_blake3_hex(manifest_digest)?;
    let (manifest_bytes, source) = fetch_cas_object_verified(manifest_digest, cas_url, local_cas_dir, timeout)?;
    let verified = VerifiedChunkedBlobManifest::from_json_bytes_verified(&manifest_bytes)?;

    let mut whole_hasher = blake3::Hasher::new();
    let mut bytes_verified: u64 = 0;

    for (idx, chunk) in verified.chunks().iter().enumerate() {
        let (chunk_bytes, _) = fetch_cas_object_verified(&chunk.blake3, cas_url, local_cas_dir, timeout)?;
        let actual_len = u64::try_from(chunk_bytes.len()).unwrap_or(u64::MAX);
        if actual_len != chunk.length {
            return Err(DistributedCaStoreError::InvalidArchive(format!(
                "verify-large chunk[{idx}] length mismatch: expected {}, got {actual_len}",
                chunk.length
            )));
        }
        let _ = whole_hasher.update(&chunk_bytes);
        bytes_verified = bytes_verified.saturating_add(actual_len);
    }

    if bytes_verified != verified.total_bytes() {
        return Err(DistributedCaStoreError::InvalidArchive(format!(
            "verify-large total bytes mismatch: expected {}, got {bytes_verified}",
            verified.total_bytes()
        )));
    }
    let actual_file_blake3 = whole_hasher.finalize().to_hex().to_string();
    if !constant_time_eq(actual_file_blake3.as_bytes(), verified.file_blake3().as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("verify-large-file:{manifest_digest}"),
            expected: verified.file_blake3().to_string(),
            actual: actual_file_blake3,
        });
    }

    Ok(LargeBlobVerifyReceipt {
        schema: LARGE_BLOB_VERIFY_RECEIPT_SCHEMA.to_string(),
        name: verified.name().to_string(),
        manifest_blake3: manifest_digest.to_string(),
        file_blake3: verified.file_blake3().to_string(),
        total_bytes: verified.total_bytes(),
        chunk_count: u64::try_from(verified.chunks().len()).unwrap_or(u64::MAX),
        verified: true,
        source: source.to_string(),
    })
}

fn collect_regular_files_deterministic(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), DistributedCaStoreError> {
    collect_regular_files_deterministic_bounded(root, dir, depth, MAX_CLOSURE_TREE_ENTRIES, out)
}

fn collect_regular_files_deterministic_bounded(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_entries: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), DistributedCaStoreError> {
    if depth > MAX_CLOSURE_TREE_DEPTH {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "dir_scan.depth".to_string(),
            actual: u64::try_from(depth).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_DEPTH).unwrap_or(u64::MAX),
        });
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let read_dir = fs::read_dir(dir).map_err(|source| DistributedCaStoreError::Io {
        context: format!("read-dir:{}", dir.display()),
        source,
    })?;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-dir-entry:{}", dir.display()),
            source,
        })?;
        let raw_name = entry.file_name();
        let name_bytes = os_str_to_bytes(&raw_name)?;
        let safe_name = validate_archive_entry_name(name_bytes)?.to_string();
        entries.push((safe_name, entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    for (_, child_path) in entries {
        let meta = fs::symlink_metadata(&child_path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("symlink-metadata:{}", child_path.display()),
            source,
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_regular_files_deterministic_bounded(root, &child_path, depth.saturating_add(1), max_entries, out)?;
        } else if file_type.is_file() {
            if out.len() >= max_entries {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "dir_scan.entries".to_string(),
                    actual: u64::try_from(out.len().saturating_add(1)).unwrap_or(u64::MAX),
                    max: u64::try_from(max_entries).unwrap_or(u64::MAX),
                });
            }
            let rel = child_path.strip_prefix(root).map_err(|_| DistributedCaStoreError::InvalidPath {
                path: child_path.display().to_string(),
                reason: "scanned file escaped scan root".to_string(),
            })?;
            let mut rel_segments = Vec::new();
            for comp in rel.components() {
                match comp {
                    Component::Normal(seg) => {
                        let s = seg.to_str().ok_or_else(|| DistributedCaStoreError::InvalidPath {
                            path: child_path.display().to_string(),
                            reason: "non-UTF-8 relative path segment".to_string(),
                        })?;
                        let _ = validate_archive_entry_name(s.as_bytes())?;
                        rel_segments.push(s);
                    }
                    _ => {
                        return Err(DistributedCaStoreError::PathTraversal {
                            entry: child_path.display().to_string(),
                        });
                    }
                }
            }
            out.push((rel_segments.join("/"), child_path));
        }
    }
    Ok(())
}

fn open_readonly_file_nofollow(src: &Path) -> std::io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(src)
}

fn stream_copy_and_hash_blake3(src: &mut File, dst: &mut File) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let _ = hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
    }
    dst.sync_all()?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn copy_file_to_cas_atomic(
    src_path: &Path,
    target_path: &Path,
    expected_digest: &str,
) -> Result<(), DistributedCaStoreError> {
    let Some(shard_dir) = target_path.parent() else {
        return Err(DistributedCaStoreError::InvalidPath {
            path: target_path.display().to_string(),
            reason: "missing shard directory".to_string(),
        });
    };
    let mut src_file = open_readonly_file_nofollow(src_path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("open-blob-src:{}", src_path.display()),
        source,
    })?;
    let meta = src_file.metadata().map_err(|source| DistributedCaStoreError::Io {
        context: format!("fstat-blob-src:{}", src_path.display()),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: src_path.display().to_string(),
            reason: "blob copy source must be a regular file".to_string(),
        });
    }
    let mut temp = Builder::new().prefix(".mantle-unify-blob-").tempfile_in(shard_dir).map_err(|source| {
        DistributedCaStoreError::Io {
            context: format!("create-unify-temp:{}", shard_dir.display()),
            source,
        }
    })?;
    let copied_digest = stream_copy_and_hash_blake3(&mut src_file, temp.as_file_mut()).map_err(|source| {
        DistributedCaStoreError::Io {
            context: format!("copy-unify-blob:{}", target_path.display()),
            source,
        }
    })?;
    if !constant_time_eq(copied_digest.as_bytes(), expected_digest.as_bytes()) {
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("copy-unify-blob:{}", src_path.display()),
            expected: expected_digest.to_string(),
            actual: copied_digest,
        });
    }
    match temp.persist_noclobber(target_path) {
        Ok(_) => Ok(()),
        Err(persist_err) if persist_err.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(persist_err) => Err(DistributedCaStoreError::Io {
            context: format!("persist-unify-blob:{}", target_path.display()),
            source: persist_err.error,
        }),
    }
}

/// Return `true` iff `rel_path` (relative to `<state_dir>/blobs`) is a Snix-encoded
/// blob metadata (`blobs/b3/...`) or zstd-compressed chunk (`chunks/b3/...`) entry whose
/// filename is the *uncompressed* BLAKE3 digest rather than the on-disk bytes' BLAKE3 digest.
#[must_use]
pub fn is_snix_encoded_blob_rel_path(rel_path: &str) -> bool {
    rel_path.starts_with("blobs/b3/") || rel_path.starts_with("chunks/b3/")
}

#[cfg(unix)]
fn is_readonly_immutable_store_file(meta: &fs::Metadata) -> bool {
    let perm_bits = meta.permissions().mode() & 0o7777;
    matches!(perm_bits, 0o444 | 0o555)
}

#[cfg(not(unix))]
fn is_readonly_immutable_store_file(meta: &fs::Metadata) -> bool {
    meta.permissions().readonly()
}

#[cfg(unix)]
fn current_effective_uid() -> Result<u32, DistributedCaStoreError> {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut fields = rest.split_whitespace();
                let _real = fields.next();
                if let Some(euid_str) = fields.next()
                    && let Ok(euid) = euid_str.parse::<u32>()
                {
                    return Ok(euid);
                }
            }
        }
    }
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").map(|meta| meta.uid()).map_err(|source| DistributedCaStoreError::Io {
        context: "read-current-euid:/proc/self".to_string(),
        source,
    })
}

fn check_cas_dir_owner_euid(cas_dir: &Path, owner_uid: u32, current_euid: u32) -> Result<(), DistributedCaStoreError> {
    if owner_uid != current_euid {
        return Err(DistributedCaStoreError::InvalidPath {
            path: cas_dir.display().to_string(),
            reason: format!(
                "CAS directory owner uid {owner_uid} does not match current effective uid {current_euid}; refusing to run to avoid creating wrong-owner shard directories"
            ),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn verify_cas_dir_ownership_matches_current_euid(cas_dir: &Path) -> Result<(), DistributedCaStoreError> {
    use std::os::unix::fs::MetadataExt;

    let euid = current_effective_uid()?;
    if let Ok(meta) = fs::symlink_metadata(cas_dir) {
        check_cas_dir_owner_euid(cas_dir, meta.uid(), euid)?;
        let objects_dir = cas_dir.join("objects");
        if let Ok(objects_meta) = fs::symlink_metadata(&objects_dir) {
            check_cas_dir_owner_euid(&objects_dir, objects_meta.uid(), euid)?;
        }
        return Ok(());
    }

    // If `cas_dir` does not exist yet and we are running as root (euid 0), refuse to create
    // a root-owned CAS directory inside a non-root-owned parent directory.
    if euid == 0 {
        for ancestor in cas_dir.ancestors().skip(1) {
            if ancestor == Path::new("/") {
                break;
            }
            if let Ok(meta) = fs::symlink_metadata(ancestor) {
                check_cas_dir_owner_euid(cas_dir, meta.uid(), euid)?;
                break;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_cas_dir_ownership_matches_current_euid(_cas_dir: &Path) -> Result<(), DistributedCaStoreError> {
    Ok(())
}

/// Compute required free disk bytes for copying `total_copy_bytes` with 20% headroom
/// (`ceil(total_copy_bytes * 1.20)`), saturating at `u64::MAX`.
#[must_use]
fn required_copy_bytes_with_headroom(total_copy_bytes: u64) -> u64 {
    let total = u128::from(total_copy_bytes);
    let headroom = total.div_ceil(5);
    u64::try_from(total.saturating_add(headroom)).unwrap_or(u64::MAX)
}

fn validate_unify_store_dir(path: &Path) -> Result<PathBuf, DistributedCaStoreError> {
    let raw = path.to_str().ok_or_else(|| DistributedCaStoreError::InvalidPath {
        path: path.display().to_string(),
        reason: "store_dir is not valid UTF-8".to_string(),
    })?;
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
        return Err(DistributedCaStoreError::InvalidPath {
            path: raw.to_string(),
            reason: "store_dir must be non-empty without NUL or backslash".to_string(),
        });
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(DistributedCaStoreError::PathTraversal { entry: raw.to_string() });
        }
    }
    if path == Path::new("/")
        || path.starts_with(Path::new("/nix/store"))
        || path.starts_with(Path::new("/run/secrets"))
    {
        return Err(DistributedCaStoreError::InvalidPath {
            path: raw.to_string(),
            reason: "store_dir must not be '/', under /nix/store, or under /run/secrets".to_string(),
        });
    }
    if let Some(normalized) = normalize_lexical_absolute(path)
        && (normalized == Path::new("/")
            || normalized.starts_with(Path::new("/nix/store"))
            || normalized.starts_with(Path::new("/run/secrets")))
    {
        return Err(DistributedCaStoreError::InvalidPath {
            path: raw.to_string(),
            reason: "store_dir must not be '/', under /nix/store, or under /run/secrets".to_string(),
        });
    }
    let canonical = fs::canonicalize(path).map_err(|source| DistributedCaStoreError::Io {
        context: format!("canonicalize-store-dir:{}", path.display()),
        source,
    })?;
    if canonical == Path::new("/")
        || canonical.starts_with(Path::new("/nix/store"))
        || canonical.starts_with(Path::new("/run/secrets"))
    {
        return Err(DistributedCaStoreError::InvalidPath {
            path: canonical.display().to_string(),
            reason: "canonical store_dir must not be '/', under /nix/store, or under /run/secrets".to_string(),
        });
    }
    if !canonical.is_dir() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: canonical.display().to_string(),
            reason: "store_dir must be an existing directory".to_string(),
        });
    }
    Ok(canonical)
}

fn collect_store_files_for_unify(
    dir: &Path,
    depth: usize,
    max_entries: usize,
    readonly_files: &mut Vec<PathBuf>,
    skipped_writable_or_symlink: &mut u64,
) -> Result<(), DistributedCaStoreError> {
    if depth > MAX_CLOSURE_TREE_DEPTH {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "unify_store_dir.depth".to_string(),
            actual: u64::try_from(depth).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_CLOSURE_TREE_DEPTH).unwrap_or(u64::MAX),
        });
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let read_dir = fs::read_dir(dir).map_err(|source| DistributedCaStoreError::Io {
        context: format!("read-store-dir:{}", dir.display()),
        source,
    })?;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|source| DistributedCaStoreError::Io {
            context: format!("read-store-dir-entry:{}", dir.display()),
            source,
        })?;
        let raw_name = entry.file_name();
        let name_bytes = os_str_to_bytes(&raw_name)?;
        let safe_name = validate_archive_entry_name(name_bytes)?.to_string();
        entries.push((safe_name, entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    for (_, child_path) in entries {
        let meta = fs::symlink_metadata(&child_path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("symlink-metadata-store:{}", child_path.display()),
            source,
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            *skipped_writable_or_symlink = skipped_writable_or_symlink.saturating_add(1);
            continue;
        }
        if file_type.is_dir() {
            collect_store_files_for_unify(
                &child_path,
                depth.saturating_add(1),
                max_entries,
                readonly_files,
                skipped_writable_or_symlink,
            )?;
        } else if file_type.is_file() {
            if !is_readonly_immutable_store_file(&meta) {
                *skipped_writable_or_symlink = skipped_writable_or_symlink.saturating_add(1);
                continue;
            }
            if readonly_files.len() >= max_entries {
                return Err(DistributedCaStoreError::BoundExceeded {
                    context: "unify_store_dir.entries".to_string(),
                    actual: u64::try_from(readonly_files.len().saturating_add(1)).unwrap_or(u64::MAX),
                    max: u64::try_from(max_entries).unwrap_or(u64::MAX),
                });
            }
            readonly_files.push(child_path);
        }
    }
    Ok(())
}

fn copy_store_file_to_temp_atomic(
    src: &Path,
    dst: &Path,
    expected_digest: &str,
) -> Result<(), DistributedCaStoreError> {
    let mut src_file = open_readonly_file_nofollow(src).map_err(|source| DistributedCaStoreError::Io {
        context: format!("open-store-copy-src:{}", src.display()),
        source,
    })?;
    let meta = src_file.metadata().map_err(|source| DistributedCaStoreError::Io {
        context: format!("fstat-store-copy-src:{}", src.display()),
        source,
    })?;
    if !meta.file_type().is_file() || !is_readonly_immutable_store_file(&meta) {
        return Err(DistributedCaStoreError::InvalidPath {
            path: src.display().to_string(),
            reason: "store copy source must be a read-only regular file (0444/0555)".to_string(),
        });
    }
    let mut dst_opts = fs::OpenOptions::new();
    dst_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        dst_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut dst_file = dst_opts.open(dst).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-store-copy-temp:{}", dst.display()),
        source,
    })?;
    let copy_result = stream_copy_and_hash_blake3(&mut src_file, &mut dst_file);
    drop(dst_file);
    let copied_digest = match copy_result {
        Ok(digest) => digest,
        Err(source) => {
            let _ = fs::remove_file(dst);
            return Err(DistributedCaStoreError::Io {
                context: format!("copy-store-file-to-cas:{}", dst.display()),
                source,
            });
        }
    };
    if !constant_time_eq(copied_digest.as_bytes(), expected_digest.as_bytes()) {
        let _ = fs::remove_file(dst);
        return Err(DistributedCaStoreError::DigestMismatch {
            context: format!("copy-store-file-to-cas:{}", src.display()),
            expected: expected_digest.to_string(),
            actual: copied_digest,
        });
    }
    Ok(())
}

fn publish_temp_blob_noclobber(
    tmp_path: &Path,
    target_path: &Path,
    expected_digest: &str,
) -> Result<bool, DistributedCaStoreError> {
    match fs::hard_link(tmp_path, target_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let (existing_digest, _) = hash_file_streaming(target_path)?;
            if !constant_time_eq(existing_digest.as_bytes(), expected_digest.as_bytes()) {
                return Err(DistributedCaStoreError::DigestMismatch {
                    context: format!("unify-store-cas-race:{}", target_path.display()),
                    expected: expected_digest.to_string(),
                    actual: existing_digest,
                });
            }
            Ok(false)
        }
        Err(_) => {
            fs::rename(tmp_path, target_path).map_err(|source| DistributedCaStoreError::Io {
                context: format!("rename-unify-store-blob:{}", target_path.display()),
                source,
            })?;
            Ok(true)
        }
    }
}

/// Unify local blobs under `<state_dir>/blobs` into the sharded Aspen CAS directory
/// `<cas_dir>/objects/<aa>/<64-hex>` using BLAKE3 verification and hardlinks for zero double
/// storage (`allow_copy = false` by default).
///
/// Snix-encoded `blobs/b3/...` and `chunks/b3/...` entries are keyed in CAS by their
/// on-disk BLAKE3 digest (with an O(1) `nlink() >= 2` stat fast-path on Unix), while
/// non-Snix raw 64-hex blobs retain strict fail-closed filename `DigestMismatch` checking.
pub fn unify_local_blobs_into_cas(
    permit: &UnifiedCasBlobPermit,
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError> {
    unify_local_blobs_into_cas_with_store_dirs(permit, &[])
}

/// Unify both `<state_dir>/blobs` and read-only regular files (`0444`/`0555`) under
/// `extra_store_dirs` (e.g. `/mantle/store`) into `<cas_dir>/objects/<aa>/<64-hex>` with
/// `allow_copy = false` (zero disk-fill risk).
///
/// Never mutates writable files or follows symlinks; counts skipped entries in
/// `skipped_writable_or_symlink` and files needing byte-copy in `skipped_needs_copy`.
pub fn unify_local_blobs_into_cas_with_store_dirs(
    permit: &UnifiedCasBlobPermit,
    extra_store_dirs: &[PathBuf],
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError> {
    unify_local_blobs_into_cas_with_options(permit, extra_store_dirs, UnifyBlobsOptions::default(), |_src, _dst| {
        Ok(false)
    })
}

/// Unify `<state_dir>/blobs` and read-only regular files (`0444`/`0555`) under
/// `extra_store_dirs` into `<cas_dir>/objects/<aa>/<64-hex>`, invoking `clone_fallback` for
/// zero-copy reflink/hardlink attempts with `allow_copy = false`.
pub fn unify_local_blobs_into_cas_with_store_dirs_and_clone<F>(
    permit: &UnifiedCasBlobPermit,
    extra_store_dirs: &[PathBuf],
    mut clone_fallback: F,
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError>
where
    F: FnMut(&Path, &Path) -> std::io::Result<StoreCloneFallbackOutcome>,
{
    unify_local_blobs_into_cas_with_options(permit, extra_store_dirs, UnifyBlobsOptions::default(), |src, dst| {
        match clone_fallback(src, dst)? {
            StoreCloneFallbackOutcome::Reflinked | StoreCloneFallbackOutcome::Hardlinked => Ok(true),
            StoreCloneFallbackOutcome::Copied => {
                let _ = fs::remove_file(dst);
                Ok(false)
            }
        }
    })
}

/// Unify `<state_dir>/blobs` and read-only regular files (`0444`/`0555`) under
/// `extra_store_dirs` into `<cas_dir>/objects/<aa>/<64-hex>` with explicit [`UnifyBlobsOptions`]
/// and a zero-copy `try_reflink(src, fresh_dst) -> io::Result<bool>` hook (for Linux `FICLONE`).
///
/// - Fail-closed ownership guard: refuses when `current_euid != owner(cas_dir)`.
/// - Rejects `/nix/store` (and `/nix/store/...`) in `extra_store_dirs`.
/// - Existing CAS object relink uses ONLY direct `hard_link` (never copies-then-discards).
/// - When `!options.allow_copy`, files whose hardlink and `try_reflink` both fail are skipped and
///   counted in `skipped_needs_copy` with zero disk-fill risk.
/// - When `options.allow_copy`, preflights `statvfs` (`fs2::available_space`) ensuring available
///   bytes cover total pending copy bytes + 20% headroom before copying a single byte.
pub fn unify_local_blobs_into_cas_with_options<RF>(
    permit: &UnifiedCasBlobPermit,
    extra_store_dirs: &[PathBuf],
    options: UnifyBlobsOptions,
    try_reflink: RF,
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError>
where
    RF: FnMut(&Path, &Path) -> std::io::Result<bool>,
{
    unify_local_blobs_into_cas_inner(
        permit,
        extra_store_dirs,
        options,
        |src, dst| fs::hard_link(src, dst),
        try_reflink,
        |path| fs2::available_space(path),
    )
}

struct PendingUnifyCopy {
    src_path: PathBuf,
    target_path: PathBuf,
    digest: String,
    file_bytes: u64,
    is_store_file: bool,
}

fn unify_local_blobs_into_cas_inner<HL, RF, SP>(
    permit: &UnifiedCasBlobPermit,
    extra_store_dirs: &[PathBuf],
    options: UnifyBlobsOptions,
    mut try_hard_link: HL,
    mut try_reflink: RF,
    mut available_space_fn: SP,
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError>
where
    HL: FnMut(&Path, &Path) -> std::io::Result<()>,
    RF: FnMut(&Path, &Path) -> std::io::Result<bool>,
    SP: FnMut(&Path) -> std::io::Result<u64>,
{
    let state_dir = permit.state_dir();
    let cas_dir = permit.cas_dir();
    let blobs_dir = state_dir.join("blobs");
    let objects_dir = cas_dir.join("objects");

    // Fail-closed ownership guard BEFORE creating any CAS directory or shard directory.
    verify_cas_dir_ownership_matches_current_euid(cas_dir)?;

    let mut validated_store_dirs: Vec<PathBuf> = Vec::with_capacity(extra_store_dirs.len());
    for dir in extra_store_dirs {
        validated_store_dirs.push(validate_unify_store_dir(dir)?);
    }

    fs::create_dir_all(&objects_dir).map_err(|source| DistributedCaStoreError::Io {
        context: format!("create-cas-objects-dir:{}", objects_dir.display()),
        source,
    })?;

    let mut blobs_scanned: u64 = 0;
    let mut blobs_hardlinked: u64 = 0;
    let mut blobs_copied_fallback: u64 = 0;
    let mut blobs_already_in_cas: u64 = 0;
    let mut bytes_unified: u64 = 0;
    let mut skipped_needs_copy: u64 = 0;

    let mut pending_copies: Vec<PendingUnifyCopy> = Vec::new();
    let mut queued_copy_digests: BTreeSet<String> = BTreeSet::new();
    let mut total_copy_bytes: u64 = 0;
    let mut duplicate_pending_unified_bytes: u64 = 0;

    if blobs_dir.exists() {
        if !blobs_dir.is_dir() {
            return Err(DistributedCaStoreError::InvalidPath {
                path: blobs_dir.display().to_string(),
                reason: "blobs path exists but is not a directory".to_string(),
            });
        }

        let mut files = Vec::new();
        collect_regular_files_deterministic_bounded(&blobs_dir, &blobs_dir, 0, MAX_UNIFY_BLOBS_ENTRIES, &mut files)?;

        for (rel_path, blob_path) in files {
            blobs_scanned = blobs_scanned.saturating_add(1);
            let is_snix_encoded = is_snix_encoded_blob_rel_path(&rel_path);

            // O(1) stat fast-path for already-unified hardlinked blobs:
            // - Snix `blobs/b3/` & `chunks/b3/`: `nlink() >= 2` proves the inode is already hardlinked into CAS
            //   without re-reading or re-hashing hundreds of thousands of blobs.
            // - Raw/flat 64-hex blobs: exact `(dev, ino)` match against `<cas_dir>/objects/<aa>/<fname>`.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if is_snix_encoded {
                    if let Ok(src_meta) = fs::metadata(&blob_path)
                        && src_meta.nlink() >= 2
                    {
                        blobs_already_in_cas = blobs_already_in_cas.saturating_add(1);
                        bytes_unified = bytes_unified.saturating_add(src_meta.len());
                        continue;
                    }
                } else if let Some(fname) = blob_path.file_name().and_then(OsStr::to_str)
                    && validate_blake3_hex(fname).is_ok()
                    && let Ok(candidate) = local_cas_object_path(cas_dir, fname)
                    && let (Ok(src_meta), Ok(dst_meta)) = (fs::metadata(&blob_path), fs::metadata(&candidate))
                    && src_meta.dev() == dst_meta.dev()
                    && src_meta.ino() == dst_meta.ino()
                {
                    blobs_already_in_cas = blobs_already_in_cas.saturating_add(1);
                    bytes_unified = bytes_unified.saturating_add(src_meta.len());
                    continue;
                }
            }

            let (digest, file_bytes) = hash_file_streaming(&blob_path)?;

            // For non-Snix (raw/flat) blobs, if the filename itself is a 64-hex BLAKE3 digest,
            // fail closed on corruption. Snix `blobs/b3/` and `chunks/b3/` filenames store the
            // *uncompressed* BLAKE3 digest while on-disk bytes are encoded (protobuf/zstd), so
            // they are keyed in CAS by their on-disk BLAKE3 (`digest`).
            if !is_snix_encoded
                && let Some(fname) = blob_path.file_name().and_then(OsStr::to_str)
                && validate_blake3_hex(fname).is_ok()
                && !constant_time_eq(fname.as_bytes(), digest.as_bytes())
            {
                return Err(DistributedCaStoreError::DigestMismatch {
                    context: format!("unify-blob:{}", blob_path.display()),
                    expected: fname.to_string(),
                    actual: digest,
                });
            }

            let target_path = local_cas_object_path(cas_dir, &digest)?;
            if let Some(shard_dir) = target_path.parent() {
                fs::create_dir_all(shard_dir).map_err(|source| DistributedCaStoreError::Io {
                    context: format!("create-cas-shard-dir:{}", shard_dir.display()),
                    source,
                })?;
            }

            if target_path.exists() {
                let (existing_digest, _) = hash_file_streaming(&target_path)?;
                if !constant_time_eq(existing_digest.as_bytes(), digest.as_bytes()) {
                    return Err(DistributedCaStoreError::DigestMismatch {
                        context: format!("unify-cas-existing:{}", target_path.display()),
                        expected: digest,
                        actual: existing_digest,
                    });
                }
                blobs_already_in_cas = blobs_already_in_cas.saturating_add(1);
                bytes_unified = bytes_unified.saturating_add(file_bytes);
                continue;
            }

            match try_hard_link(&blob_path, &target_path) {
                Ok(()) => {
                    blobs_hardlinked = blobs_hardlinked.saturating_add(1);
                    bytes_unified = bytes_unified.saturating_add(file_bytes);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let (existing_digest, _) = hash_file_streaming(&target_path)?;
                    if !constant_time_eq(existing_digest.as_bytes(), digest.as_bytes()) {
                        return Err(DistributedCaStoreError::DigestMismatch {
                            context: format!("unify-cas-race:{}", target_path.display()),
                            expected: digest,
                            actual: existing_digest,
                        });
                    }
                    blobs_already_in_cas = blobs_already_in_cas.saturating_add(1);
                    bytes_unified = bytes_unified.saturating_add(file_bytes);
                }
                Err(_) => {
                    if !options.allow_copy {
                        skipped_needs_copy = skipped_needs_copy.saturating_add(1);
                        continue;
                    }
                    if queued_copy_digests.insert(digest.clone()) {
                        total_copy_bytes = total_copy_bytes.saturating_add(file_bytes);
                        pending_copies.push(PendingUnifyCopy {
                            src_path: blob_path,
                            target_path,
                            digest,
                            file_bytes,
                            is_store_file: false,
                        });
                    } else {
                        duplicate_pending_unified_bytes = duplicate_pending_unified_bytes.saturating_add(file_bytes);
                    }
                }
            }
        }
    }

    let mut store_files_scanned: u64 = 0;
    let mut store_files_unified_hardlink: u64 = 0;
    let mut store_files_unified_reflink: u64 = 0;
    let mut store_files_copied: u64 = 0;
    let mut bytes_deduplicated: u64 = 0;
    let mut skipped_writable_or_symlink: u64 = 0;

    for store_dir in &validated_store_dirs {
        let mut readonly_files: Vec<PathBuf> = Vec::new();
        collect_store_files_for_unify(
            store_dir,
            0,
            MAX_UNIFY_BLOBS_ENTRIES,
            &mut readonly_files,
            &mut skipped_writable_or_symlink,
        )?;

        for src_path in readonly_files {
            // Re-verify symlink_metadata right before hashing/linking so we never follow symlinks
            // or link non-immutable files even under concurrent activity.
            let src_meta = fs::symlink_metadata(&src_path).map_err(|source| DistributedCaStoreError::Io {
                context: format!("recheck-store-file:{}", src_path.display()),
                source,
            })?;
            if src_meta.file_type().is_symlink()
                || !src_meta.file_type().is_file()
                || !is_readonly_immutable_store_file(&src_meta)
            {
                skipped_writable_or_symlink = skipped_writable_or_symlink.saturating_add(1);
                continue;
            }

            store_files_scanned = store_files_scanned.saturating_add(1);
            let (digest, file_bytes) = hash_file_streaming(&src_path)?;
            let target_path = local_cas_object_path(cas_dir, &digest)?;
            let Some(shard_dir) = target_path.parent() else {
                return Err(DistributedCaStoreError::InvalidPath {
                    path: target_path.display().to_string(),
                    reason: "missing shard directory".to_string(),
                });
            };
            fs::create_dir_all(shard_dir).map_err(|source| DistributedCaStoreError::Io {
                context: format!("create-cas-shard-dir:{}", shard_dir.display()),
                source,
            })?;

            if let Ok(dst_meta) = fs::symlink_metadata(&target_path) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if dst_meta.file_type().is_file()
                        && src_meta.dev() == dst_meta.dev()
                        && src_meta.ino() == dst_meta.ino()
                    {
                        bytes_unified = bytes_unified.saturating_add(file_bytes);
                        continue;
                    }
                }
                if !dst_meta.file_type().is_file() {
                    return Err(DistributedCaStoreError::InvalidPath {
                        path: target_path.display().to_string(),
                        reason: "existing CAS object path is not a regular file".to_string(),
                    });
                }
                let (existing_digest, existing_bytes) = hash_file_streaming(&target_path)?;
                if existing_bytes != file_bytes || !constant_time_eq(existing_digest.as_bytes(), digest.as_bytes()) {
                    return Err(DistributedCaStoreError::DigestMismatch {
                        context: format!("unify-store-cas-existing:{}", target_path.display()),
                        expected: digest,
                        actual: existing_digest,
                    });
                }

                // CAS object already exists with identical verified bytes on a different inode.
                // Relink ONLY via direct hard_link: if hard_link returns EPERM/EXDEV/etc., skip
                // cleanly and NEVER copy the file just to discard it.
                let tmp_dir =
                    Builder::new().prefix(".mantle-unify-relink-").tempdir_in(shard_dir).map_err(|source| {
                        DistributedCaStoreError::Io {
                            context: format!("create-unify-relink-dir:{}", shard_dir.display()),
                            source,
                        }
                    })?;
                let tmp_path = tmp_dir.path().join("blob");
                if try_hard_link(&src_path, &tmp_path).is_ok() {
                    fs::rename(&tmp_path, &target_path).map_err(|source| DistributedCaStoreError::Io {
                        context: format!("atomic-relink-cas-object:{}", target_path.display()),
                        source,
                    })?;
                    store_files_unified_hardlink = store_files_unified_hardlink.saturating_add(1);
                    bytes_deduplicated = bytes_deduplicated.saturating_add(file_bytes);
                    bytes_unified = bytes_unified.saturating_add(file_bytes);
                    continue;
                }
                bytes_unified = bytes_unified.saturating_add(file_bytes);
                continue;
            }

            // CAS object does not exist yet: try zero-copy hardlink first, then zero-copy
            // FICLONE reflink ONLY. Never silently byte-copy when `!options.allow_copy`.
            match try_hard_link(&src_path, &target_path) {
                Ok(()) => {
                    store_files_unified_hardlink = store_files_unified_hardlink.saturating_add(1);
                    bytes_deduplicated = bytes_deduplicated.saturating_add(file_bytes);
                    bytes_unified = bytes_unified.saturating_add(file_bytes);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let (existing_digest, _) = hash_file_streaming(&target_path)?;
                    if !constant_time_eq(existing_digest.as_bytes(), digest.as_bytes()) {
                        return Err(DistributedCaStoreError::DigestMismatch {
                            context: format!("unify-store-cas-race:{}", target_path.display()),
                            expected: digest,
                            actual: existing_digest,
                        });
                    }
                    bytes_unified = bytes_unified.saturating_add(file_bytes);
                }
                Err(_) => {
                    let tmp_dir =
                        Builder::new().prefix(".mantle-unify-clone-").tempdir_in(shard_dir).map_err(|source| {
                            DistributedCaStoreError::Io {
                                context: format!("create-unify-clone-dir:{}", shard_dir.display()),
                                source,
                            }
                        })?;
                    let tmp_path = tmp_dir.path().join("blob");
                    let reflinked =
                        try_reflink(&src_path, &tmp_path).map_err(|source| DistributedCaStoreError::Io {
                            context: format!("reflink-store-file-to-cas:{}", target_path.display()),
                            source,
                        })?;
                    if reflinked {
                        let published = publish_temp_blob_noclobber(&tmp_path, &target_path, &digest)?;
                        if published {
                            store_files_unified_reflink = store_files_unified_reflink.saturating_add(1);
                            bytes_deduplicated = bytes_deduplicated.saturating_add(file_bytes);
                        }
                        bytes_unified = bytes_unified.saturating_add(file_bytes);
                        continue;
                    }
                    drop(tmp_dir);

                    if !options.allow_copy {
                        skipped_needs_copy = skipped_needs_copy.saturating_add(1);
                        continue;
                    }
                    if queued_copy_digests.insert(digest.clone()) {
                        total_copy_bytes = total_copy_bytes.saturating_add(file_bytes);
                        pending_copies.push(PendingUnifyCopy {
                            src_path,
                            target_path,
                            digest,
                            file_bytes,
                            is_store_file: true,
                        });
                    } else {
                        duplicate_pending_unified_bytes = duplicate_pending_unified_bytes.saturating_add(file_bytes);
                    }
                }
            }
        }
    }

    if !pending_copies.is_empty() {
        let required_bytes = required_copy_bytes_with_headroom(total_copy_bytes);
        let available_bytes = available_space_fn(&objects_dir).map_err(|source| DistributedCaStoreError::Io {
            context: format!("statvfs-cas-objects-dir:{}", objects_dir.display()),
            source,
        })?;
        if available_bytes < required_bytes {
            return Err(DistributedCaStoreError::BoundExceeded {
                context: "unify_blobs.copy_disk_space_preflight".to_string(),
                actual: required_bytes,
                max: available_bytes,
            });
        }

        for pending in pending_copies {
            if pending.is_store_file {
                let src_meta =
                    fs::symlink_metadata(&pending.src_path).map_err(|source| DistributedCaStoreError::Io {
                        context: format!("recheck-store-copy-file:{}", pending.src_path.display()),
                        source,
                    })?;
                if src_meta.file_type().is_symlink()
                    || !src_meta.file_type().is_file()
                    || !is_readonly_immutable_store_file(&src_meta)
                {
                    skipped_writable_or_symlink = skipped_writable_or_symlink.saturating_add(1);
                    continue;
                }
                let Some(shard_dir) = pending.target_path.parent() else {
                    return Err(DistributedCaStoreError::InvalidPath {
                        path: pending.target_path.display().to_string(),
                        reason: "missing shard directory".to_string(),
                    });
                };
                let tmp_dir = Builder::new().prefix(".mantle-unify-copy-").tempdir_in(shard_dir).map_err(|source| {
                    DistributedCaStoreError::Io {
                        context: format!("create-unify-copy-dir:{}", shard_dir.display()),
                        source,
                    }
                })?;
                let tmp_path = tmp_dir.path().join("blob");
                copy_store_file_to_temp_atomic(&pending.src_path, &tmp_path, &pending.digest)?;
                let published = publish_temp_blob_noclobber(&tmp_path, &pending.target_path, &pending.digest)?;
                if published {
                    store_files_copied = store_files_copied.saturating_add(1);
                }
                bytes_unified = bytes_unified.saturating_add(pending.file_bytes);
            } else {
                copy_file_to_cas_atomic(&pending.src_path, &pending.target_path, &pending.digest)?;
                blobs_copied_fallback = blobs_copied_fallback.saturating_add(1);
                bytes_unified = bytes_unified.saturating_add(pending.file_bytes);
            }
        }
        bytes_unified = bytes_unified.saturating_add(duplicate_pending_unified_bytes);
    }

    Ok(UnifyCasBlobsReport {
        schema: UNIFY_BLOBS_REPORT_SCHEMA.to_string(),
        state_dir: state_dir.display().to_string(),
        cas_dir: cas_dir.display().to_string(),
        blobs_dir: blobs_dir.display().to_string(),
        blobs_scanned,
        blobs_hardlinked,
        blobs_copied_fallback,
        blobs_already_in_cas,
        bytes_unified,
        zero_double_storage: blobs_copied_fallback == 0 && store_files_copied == 0,
        store_files_scanned,
        store_files_unified_hardlink,
        store_files_unified_reflink,
        store_files_copied,
        bytes_deduplicated,
        skipped_writable_or_symlink,
        skipped_needs_copy,
    })
}

/// Deterministically index every regular file in `dir` into Aspen CAS via idempotent
/// UCAN-authenticated `PUT /v1/cas/objects/<b3>` and publish a canonical
/// [`SyncedDirManifest`] returning its BLAKE3 manifest digest and JSON receipt.
pub fn sync_dir_to_cas(
    dir: &Path,
    cas_url: &str,
    manifest_key: Option<&str>,
    timeout: Duration,
) -> Result<SyncDirReceipt, DistributedCaStoreError> {
    if !dir.is_dir() {
        return Err(DistributedCaStoreError::InvalidPath {
            path: dir.display().to_string(),
            reason: "sync-dir target must be an existing directory".to_string(),
        });
    }
    let validated_key = match manifest_key {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 128
                || trimmed.contains("..")
                || trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed.bytes().any(|b| b.is_ascii_control())
            {
                return Err(DistributedCaStoreError::InvalidManifest(format!("invalid sync-dir manifest key '{raw}'")));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let mut files = Vec::new();
    collect_regular_files_deterministic(dir, dir, 0, &mut files)?;

    let mut entries: Vec<SyncedDirFileEntry> = Vec::with_capacity(files.len());
    let mut seen_digests: BTreeSet<String> = BTreeSet::new();
    let mut objects_uploaded: u64 = 0;
    let mut dedup_reused_objects: u64 = 0;
    let mut total_bytes: u64 = 0;
    let direct_limit = u64::try_from(DEFAULT_LARGE_BLOB_CHUNK_BYTES).unwrap_or(u64::MAX);

    for (rel_path, file_path) in files {
        let meta = fs::metadata(&file_path).map_err(|source| DistributedCaStoreError::Io {
            context: format!("stat-sync-file:{}", file_path.display()),
            source,
        })?;
        let file_len = meta.len();
        total_bytes = total_bytes.saturating_add(file_len);

        if file_len <= direct_limit {
            let bytes = fs::read(&file_path).map_err(|source| DistributedCaStoreError::Io {
                context: format!("read-sync-file:{}", file_path.display()),
                source,
            })?;
            let digest = Blake3Hex::from_bytes(blake3::hash(&bytes).as_bytes());
            if seen_digests.contains(digest.as_str()) {
                dedup_reused_objects = dedup_reused_objects.saturating_add(1);
            } else {
                cas_http_put_object(cas_url, &digest, &bytes, timeout)?;
                let _ = seen_digests.insert(digest.as_str().to_string());
                objects_uploaded = objects_uploaded.saturating_add(1);
            }
            entries.push(SyncedDirFileEntry {
                rel_path,
                blake3: digest,
                bytes: file_len,
                chunked_manifest_blake3: None,
            });
        } else {
            let large_receipt =
                put_large_blob_to_cas(&file_path, None, DEFAULT_LARGE_BLOB_CHUNK_BYTES, cas_url, None, timeout)?;
            objects_uploaded = objects_uploaded.saturating_add(
                large_receipt.chunk_count.saturating_sub(large_receipt.dedup_reused_chunks).saturating_add(1),
            );
            dedup_reused_objects = dedup_reused_objects.saturating_add(large_receipt.dedup_reused_chunks);
            let file_blake3 = Blake3Hex::parse(&large_receipt.file_blake3).map_err(|err| {
                DistributedCaStoreError::InvalidManifest(format!("large blob receipt file_blake3: {err}"))
            })?;
            entries.push(SyncedDirFileEntry {
                rel_path,
                blake3: file_blake3,
                bytes: large_receipt.total_bytes,
                chunked_manifest_blake3: Some(large_receipt.manifest_blake3),
            });
        }
    }

    let manifest = SyncedDirManifest {
        schema: SYNC_DIR_MANIFEST_SCHEMA.to_string(),
        manifest_key: validated_key.clone(),
        file_count: u64::try_from(entries.len()).unwrap_or(u64::MAX),
        total_bytes,
        entries,
    };
    let manifest_bytes = serde_json::to_vec(&manifest)
        .map_err(|error| DistributedCaStoreError::InvalidManifest(format!("serialize sync-dir manifest: {error}")))?;
    if manifest_bytes.len() > MAX_LARGE_BLOB_MANIFEST_JSON_BYTES {
        return Err(DistributedCaStoreError::BoundExceeded {
            context: "sync_dir.manifest_json_bytes".to_string(),
            actual: u64::try_from(manifest_bytes.len()).unwrap_or(u64::MAX),
            max: u64::try_from(MAX_LARGE_BLOB_MANIFEST_JSON_BYTES).unwrap_or(u64::MAX),
        });
    }
    let manifest_blake3 = blake3::hash(&manifest_bytes).to_hex().to_string();
    cas_http_put_object(cas_url, &manifest_blake3, &manifest_bytes, timeout)?;
    objects_uploaded = objects_uploaded.saturating_add(1);

    Ok(SyncDirReceipt {
        schema: SYNC_DIR_RECEIPT_SCHEMA.to_string(),
        dir: dir.display().to_string(),
        manifest_key: validated_key,
        manifest_blake3,
        files_indexed: manifest.file_count,
        objects_uploaded,
        dedup_reused_objects,
        total_bytes,
        cas_root_name: None,
        cas_root_generation: None,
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
            let first_chunk_id = manifest.chunks[0].blake3.as_str().to_string();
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
            files: Vec::new(),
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

    #[test]
    fn default_dest_store_dir_is_mantle_store() {
        assert_eq!(DEFAULT_DEST_STORE_DIR, "/mantle/store");
    }

    #[test]
    fn verified_chunked_blob_manifest_admits_valid_and_rejects_malformed() {
        let c1 = Blake3Hex::from_bytes(blake3::hash(b"chunk-1").as_bytes());
        let c2 = Blake3Hex::from_bytes(blake3::hash(b"chunk-2").as_bytes());
        let file_digest = blake3::hash(b"chunk-1chunk-2").to_hex().to_string();
        let valid = ChunkedBlobManifest {
            schema: CHUNKED_BLOB_MANIFEST_SCHEMA.to_string(),
            name: "model-q4.gguf".to_string(),
            file_blake3: file_digest.clone(),
            total_bytes: 14,
            chunks: vec![
                StoreChunkRef {
                    blake3: c1.clone(),
                    offset: 0,
                    length: 7,
                },
                StoreChunkRef {
                    blake3: c2.clone(),
                    offset: 7,
                    length: 7,
                },
            ],
        };
        let verified = VerifiedChunkedBlobManifest::verify_and_admit(valid.clone()).expect("valid manifest");
        assert_eq!(verified.schema(), CHUNKED_BLOB_MANIFEST_SCHEMA);
        assert_eq!(verified.name(), "model-q4.gguf");
        assert_eq!(verified.file_blake3(), file_digest);
        assert_eq!(verified.total_bytes(), 14);
        assert_eq!(verified.chunks().len(), 2);

        let json_bytes = verified.to_canonical_json_bytes().expect("serialize");
        let reparsed = VerifiedChunkedBlobManifest::from_json_bytes_verified(&json_bytes).expect("reparse");
        assert_eq!(reparsed, verified);

        // Wrong schema rejected.
        let mut bad_schema = valid.clone();
        bad_schema.schema = "mantle.chunked-blob.v999".to_string();
        assert!(VerifiedChunkedBlobManifest::verify_and_admit(bad_schema).is_err());

        // Non-contiguous offset rejected.
        let mut bad_offset = valid.clone();
        bad_offset.chunks[1].offset = 8;
        assert!(VerifiedChunkedBlobManifest::verify_and_admit(bad_offset).is_err());

        // Zero-length chunk rejected.
        let mut zero_chunk = valid.clone();
        zero_chunk.chunks[0].length = 0;
        assert!(VerifiedChunkedBlobManifest::verify_and_admit(zero_chunk).is_err());

        // Total bytes mismatch rejected.
        let mut bad_total = valid.clone();
        bad_total.total_bytes = 999;
        assert!(VerifiedChunkedBlobManifest::verify_and_admit(bad_total).is_err());

        // Traversal name rejected.
        let mut bad_name = valid.clone();
        bad_name.name = "../evil.gguf".to_string();
        assert!(VerifiedChunkedBlobManifest::verify_and_admit(bad_name).is_err());

        // Invalid chunk digest rejected at boundary parse & wire deserialization.
        assert!(Blake3Hex::parse("not-hex").is_err());
        let bad_json = String::from_utf8(json_bytes).expect("utf8").replace(c1.as_str(), "not-hex");
        assert!(VerifiedChunkedBlobManifest::from_json_bytes_verified(bad_json.as_bytes()).is_err());
        drop(valid);
    }

    #[test]
    fn unified_cas_blob_permit_enforces_path_safety_and_bans_legacy_split_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        fs::create_dir_all(&state_dir).expect("create state");
        fs::create_dir_all(&cas_dir).expect("create cas");

        let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("safe dirs admitted");
        assert!(permit.state_dir().is_dir());
        assert!(permit.cas_dir().is_dir());

        // Reject /nix/store, /run/secrets, traversal, relative, and legacy split dirs.
        assert!(UnifiedCasBlobPermit::admit("/nix/store/abc", &cas_dir).is_err());
        assert!(UnifiedCasBlobPermit::admit(&state_dir, "/nix/store/cas").is_err());
        assert!(UnifiedCasBlobPermit::admit("/run/secrets/mantle", &cas_dir).is_err());
        assert!(UnifiedCasBlobPermit::admit(&state_dir, "/run/secrets/cas").is_err());
        assert!(UnifiedCasBlobPermit::admit("/var/lib/kiln-mantle/../etc", &cas_dir).is_err());
        assert!(UnifiedCasBlobPermit::admit("relative/state", &cas_dir).is_err());
        for banned in LEGACY_SPLIT_STATE_DIR_NAMES {
            let legacy = format!("/var/lib/kiln-mantle/{banned}");
            assert!(
                UnifiedCasBlobPermit::admit(&legacy, &cas_dir).is_err(),
                "legacy split state dir '{legacy}' must be rejected"
            );
            assert!(
                UnifiedCasBlobPermit::admit(&state_dir, &legacy).is_err(),
                "legacy split cas dir '{legacy}' must be rejected"
            );
        }
    }

    #[test]
    fn large_blob_http_and_local_cas_put_verify_get_round_trip() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let src_file = temp.path().join("weights-5mib.bin");

        // Build a deterministic 5 MiB file spanning two 4 MiB chunks.
        let mut payload = vec![0_u8; 5 * 1024 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8;
        }
        let expected_file_blake3 = blake3::hash(&payload).to_hex().to_string();
        fs::write(&src_file, &payload).expect("write 5 MiB test blob");

        let timeout = Duration::from_secs(5);
        let put_receipt =
            put_large_blob_to_cas(&src_file, None, DEFAULT_LARGE_BLOB_CHUNK_BYTES, &server.url, None, timeout)
                .expect("put-large over HTTP");
        assert_eq!(put_receipt.schema, LARGE_BLOB_PUT_RECEIPT_SCHEMA);
        assert_eq!(put_receipt.file_blake3, expected_file_blake3);
        assert_eq!(put_receipt.chunk_count, 2);
        assert_eq!(put_receipt.total_bytes, 5 * 1024 * 1024);
        assert_eq!(put_receipt.transport, "cas-http");

        let verify_receipt = verify_large_blob_manifest(&put_receipt.manifest_blake3, &server.url, None, timeout)
            .expect("verify-large over HTTP");
        assert!(verify_receipt.verified);
        assert_eq!(verify_receipt.file_blake3, expected_file_blake3);
        assert_eq!(verify_receipt.chunk_count, 2);

        let restored_path = temp.path().join("restored-http.bin");
        let get_receipt =
            get_large_blob_from_cas(&put_receipt.manifest_blake3, &restored_path, &server.url, None, timeout)
                .expect("get-large over HTTP");
        assert_eq!(get_receipt.file_blake3, expected_file_blake3);
        assert_eq!(fs::read(&restored_path).expect("read restored"), payload);

        // Local direct sharded CAS dir round-trip (zero HTTP overhead).
        let local_cas = temp.path().join("local-cas");
        fs::create_dir_all(&local_cas).expect("create local cas");
        let local_put = put_large_blob_to_cas(
            &src_file,
            Some("gguf-asset.bin"),
            DEFAULT_LARGE_BLOB_CHUNK_BYTES,
            &server.url,
            Some(&local_cas),
            timeout,
        )
        .expect("put-large local cas");
        assert_eq!(local_put.transport, "local-cas-dir");
        assert_eq!(local_put.file_blake3, expected_file_blake3);

        let local_verify =
            verify_large_blob_manifest(&local_put.manifest_blake3, &server.url, Some(&local_cas), timeout)
                .expect("verify-large local cas");
        assert!(local_verify.verified);
        assert_eq!(local_verify.source, "local-cas-dir");

        let restored_local = temp.path().join("restored-local.bin");
        let local_get = get_large_blob_from_cas(
            &local_put.manifest_blake3,
            &restored_local,
            &server.url,
            Some(&local_cas),
            timeout,
        )
        .expect("get-large local cas");
        assert_eq!(local_get.file_blake3, expected_file_blake3);
        assert_eq!(fs::read(&restored_local).expect("read restored local"), payload);

        // Tamper a chunk on disk in local CAS and ensure verify/get fail closed.
        let manifest_raw = read_local_cas_object_verified(&local_cas, &local_put.manifest_blake3)
            .expect("read manifest")
            .expect("manifest exists");
        let verified_manifest =
            VerifiedChunkedBlobManifest::from_json_bytes_verified(&manifest_raw).expect("parse manifest");
        let first_chunk_path = local_cas_object_path(&local_cas, &verified_manifest.chunks()[0].blake3).expect("path");
        let mut corrupted = fs::read(&first_chunk_path).expect("read chunk");
        corrupted[0] ^= 0xff;
        fs::write(&first_chunk_path, corrupted).expect("corrupt chunk");

        let tampered_dest = temp.path().join("never-written.bin");
        assert!(matches!(
            verify_large_blob_manifest(&local_put.manifest_blake3, &server.url, Some(&local_cas), timeout),
            Err(DistributedCaStoreError::DigestMismatch { .. })
        ));
        assert!(matches!(
            get_large_blob_from_cas(&local_put.manifest_blake3, &tampered_dest, &server.url, Some(&local_cas), timeout,),
            Err(DistributedCaStoreError::DigestMismatch { .. })
        ));
        assert!(!tampered_dest.exists(), "dest must not be touched on digest failure");
    }

    #[test]
    fn unify_local_blobs_into_cas_hardlinks_with_zero_double_storage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        let blobs_dir = state_dir.join("blobs");
        fs::create_dir_all(blobs_dir.join("nested")).expect("create nested blobs");
        fs::create_dir_all(&cas_dir).expect("create cas");

        let blob_a = b"alpha-mantle-blob-bytes";
        let digest_a = blake3::hash(blob_a).to_hex().to_string();
        let path_a = blobs_dir.join(&digest_a);
        fs::write(&path_a, blob_a).expect("write blob a");

        let blob_b = b"beta-nested-blob-payload";
        let digest_b = blake3::hash(blob_b).to_hex().to_string();
        let path_b = blobs_dir.join("nested").join("beta.bin");
        fs::write(&path_b, blob_b).expect("write blob b");

        let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("admit permit");
        let first = unify_local_blobs_into_cas(&permit).expect("first unify");
        assert_eq!(first.schema, UNIFY_BLOBS_REPORT_SCHEMA);
        assert_eq!(first.blobs_scanned, 2);
        assert_eq!(first.blobs_hardlinked, 2);
        assert_eq!(first.blobs_copied_fallback, 0);
        assert_eq!(first.blobs_already_in_cas, 0);
        assert_eq!(first.bytes_unified, u64::try_from(blob_a.len() + blob_b.len()).expect("len"));
        assert!(first.zero_double_storage);

        let cas_obj_a = local_cas_object_path(&cas_dir, &digest_a).expect("obj a path");
        let cas_obj_b = local_cas_object_path(&cas_dir, &digest_b).expect("obj b path");
        assert_eq!(fs::read(&cas_obj_a).expect("read cas a"), blob_a);
        assert_eq!(fs::read(&cas_obj_b).expect("read cas b"), blob_b);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let src_ino = fs::metadata(&path_a).expect("stat src").ino();
            let dst_ino = fs::metadata(&cas_obj_a).expect("stat dst").ino();
            assert_eq!(src_ino, dst_ino, "hardlinked CAS object must share inode (zero double storage)");
        }

        // Second run must be idempotent.
        let second = unify_local_blobs_into_cas(&permit).expect("second unify");
        assert_eq!(second.blobs_scanned, 2);
        assert_eq!(second.blobs_hardlinked, 0);
        assert_eq!(second.blobs_already_in_cas, 2);
        assert!(second.zero_double_storage);

        // Corrupted 64-hex named blob fails closed.
        let corrupt_digest = blake3::hash(b"expected").to_hex().to_string();
        fs::write(blobs_dir.join(&corrupt_digest), b"tampered").expect("write corrupt blob");
        assert!(matches!(unify_local_blobs_into_cas(&permit), Err(DistributedCaStoreError::DigestMismatch { .. })));
    }

    #[test]
    fn unify_local_blobs_into_cas_handles_snix_b3_nlink_fast_path_and_rejects_raw_corruption() {
        assert!(is_snix_encoded_blob_rel_path(
            "blobs/b3/0000/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(is_snix_encoded_blob_rel_path(
            "chunks/b3/0000/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_snix_encoded_blob_rel_path("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"));
        assert!(!is_snix_encoded_blob_rel_path("nested/chunks/b3/0000/abc"));

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        let blobs_dir = state_dir.join("blobs");
        fs::create_dir_all(blobs_dir.join("chunks/b3/0000")).expect("create snix chunks dir");
        fs::create_dir_all(blobs_dir.join("blobs/b3/0000")).expect("create snix blobs dir");
        fs::create_dir_all(&cas_dir).expect("create cas");

        // Snix chunk filename is the *uncompressed* BLAKE3, while on-disk bytes carry zstd magic.
        let zstd_chunk_bytes = b"\x28\xb5\x2f\xfd\x20\x05\x29\x00\x00hello";
        let uncompressed_chunk_hex = blake3::hash(b"hello").to_hex().to_string();
        let disk_chunk_b3 = blake3::hash(zstd_chunk_bytes).to_hex().to_string();
        assert_ne!(uncompressed_chunk_hex, disk_chunk_b3);
        let chunk_path = blobs_dir.join("chunks/b3/0000").join(&uncompressed_chunk_hex);
        fs::write(&chunk_path, zstd_chunk_bytes).expect("write snix zstd chunk");

        // Snix BlobMeta protobuf filename is the *uncompressed* BLAKE3, while on-disk bytes are protobuf.
        let blob_meta_bytes = b"\x00\x00";
        let uncompressed_blob_hex = blake3::hash(b"uncompressed-snix-blob").to_hex().to_string();
        let disk_blob_b3 = blake3::hash(blob_meta_bytes).to_hex().to_string();
        assert_ne!(uncompressed_blob_hex, disk_blob_b3);
        let blob_meta_path = blobs_dir.join("blobs/b3/0000").join(&uncompressed_blob_hex);
        fs::write(&blob_meta_path, blob_meta_bytes).expect("write snix blob meta");

        let expected_total_bytes = u64::try_from(zstd_chunk_bytes.len() + blob_meta_bytes.len()).expect("len");
        let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("admit permit");

        // First call hashes on-disk bytes and hardlinks directly into <cas_dir>/objects/<aa>/<disk_blake3>.
        let first = unify_local_blobs_into_cas(&permit).expect("first snix unify");
        assert_eq!(first.blobs_scanned, 2);
        assert_eq!(first.blobs_hardlinked, 2);
        assert_eq!(first.blobs_copied_fallback, 0);
        assert_eq!(first.blobs_already_in_cas, 0);
        assert_eq!(first.bytes_unified, expected_total_bytes);
        assert!(first.zero_double_storage);

        let cas_chunk_path = local_cas_object_path(&cas_dir, &disk_chunk_b3).expect("chunk cas path");
        let cas_blob_path = local_cas_object_path(&cas_dir, &disk_blob_b3).expect("blob cas path");
        assert_eq!(fs::read(&cas_chunk_path).expect("read cas chunk"), zstd_chunk_bytes);
        assert_eq!(fs::read(&cas_blob_path).expect("read cas blob meta"), blob_meta_bytes);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let src_chunk_meta = fs::metadata(&chunk_path).expect("stat src chunk");
            let dst_chunk_meta = fs::metadata(&cas_chunk_path).expect("stat cas chunk");
            assert_eq!(src_chunk_meta.ino(), dst_chunk_meta.ino(), "snix chunk must share inode with CAS object");
            assert!(src_chunk_meta.nlink() >= 2, "hardlinked snix chunk must have nlink >= 2");

            let src_blob_meta = fs::metadata(&blob_meta_path).expect("stat src blob meta");
            let dst_blob_meta = fs::metadata(&cas_blob_path).expect("stat cas blob meta");
            assert_eq!(src_blob_meta.ino(), dst_blob_meta.ino(), "snix blob meta must share inode with CAS object");
            assert!(src_blob_meta.nlink() >= 2, "hardlinked snix blob meta must have nlink >= 2");
        }

        // Second call hits the O(1) `nlink >= 2` fast-path for both Snix entries.
        let second = unify_local_blobs_into_cas(&permit).expect("second snix unify");
        assert_eq!(second.blobs_scanned, 2);
        assert_eq!(second.blobs_hardlinked, 0);
        assert_eq!(second.blobs_copied_fallback, 0);
        assert_eq!(second.blobs_already_in_cas, 2);
        assert_eq!(second.bytes_unified, expected_total_bytes);
        assert!(second.zero_double_storage);

        // Raw/flat 64-hex corrupted blob MUST still fail closed with DigestMismatch.
        let raw_expected_hex = blake3::hash(b"authentic-raw-blob").to_hex().to_string();
        fs::write(blobs_dir.join(&raw_expected_hex), b"corrupted-raw-bytes").expect("write corrupted raw blob");
        assert!(matches!(unify_local_blobs_into_cas(&permit), Err(DistributedCaStoreError::DigestMismatch { .. })));
    }

    #[test]
    fn put_large_blob_to_cas_hardlink_cas_dir_deduplicates_on_rerun_and_allows_64mib_chunks() {
        assert_eq!(MAX_LARGE_BLOB_CHUNK_BYTES, 64 * 1024 * 1024);

        let temp = tempfile::tempdir().expect("tempdir");
        let local_cas = temp.path().join("local-cas");
        fs::create_dir_all(&local_cas).expect("create local cas");

        // Build a 20 KiB deterministic payload spanning three distinct 8 KiB chunks (8 + 8 + 4 KiB).
        let mut payload = vec![0_u8; 20 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(17) ^ (i >> 5) ^ (i >> 13)) & 0xff) as u8;
        }
        let src_file = temp.path().join("model-shard.gguf");
        fs::write(&src_file, &payload).expect("write multi-chunk model");

        let timeout = Duration::from_secs(5);
        let chunk_size = 8 * 1024;
        let first = put_large_blob_to_cas(&src_file, None, chunk_size, "http://127.0.0.1:1", Some(&local_cas), timeout)
            .expect("first local-cas put-large");
        assert_eq!(first.transport, "local-cas-dir");
        assert_eq!(first.chunk_count, 3);
        assert_eq!(first.dedup_reused_chunks, 0);

        let manifest_raw = read_local_cas_object_verified(&local_cas, &first.manifest_blake3)
            .expect("read manifest")
            .expect("manifest exists");
        let verified_manifest =
            VerifiedChunkedBlobManifest::from_json_bytes_verified(&manifest_raw).expect("parse manifest");
        #[cfg(unix)]
        let chunk_inodes_before: Vec<u64> = {
            use std::os::unix::fs::MetadataExt;
            verified_manifest
                .chunks()
                .iter()
                .map(|c| {
                    let p = local_cas_object_path(&local_cas, &c.blake3).expect("chunk path");
                    fs::metadata(&p).expect("stat chunk before").ino()
                })
                .collect()
        };

        // Re-running with the same local CAS dir skips rewriting existing chunks and reports full dedup.
        let second =
            put_large_blob_to_cas(&src_file, None, chunk_size, "http://127.0.0.1:1", Some(&local_cas), timeout)
                .expect("second local-cas put-large");
        assert_eq!(second.transport, "local-cas-dir");
        assert_eq!(second.manifest_blake3, first.manifest_blake3);
        assert_eq!(second.chunk_count, 3);
        assert_eq!(second.dedup_reused_chunks, second.chunk_count);

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let chunk_inodes_after: Vec<u64> = verified_manifest
                .chunks()
                .iter()
                .map(|c| {
                    let p = local_cas_object_path(&local_cas, &c.blake3).expect("chunk path");
                    fs::metadata(&p).expect("stat chunk after").ino()
                })
                .collect();
            assert_eq!(chunk_inodes_before, chunk_inodes_after, "existing chunks must not be rewritten");
        }

        // Chunk sizes above 64 MiB still fail closed with BoundExceeded.
        assert!(matches!(
            put_large_blob_to_cas(
                &src_file,
                None,
                MAX_LARGE_BLOB_CHUNK_BYTES + 1,
                "http://127.0.0.1:1",
                Some(&local_cas),
                timeout,
            ),
            Err(DistributedCaStoreError::BoundExceeded { .. })
        ));
    }

    #[test]
    fn sync_dir_to_cas_indexes_directory_deterministically_with_dedup() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_dir = temp.path().join("vein-deps");
        fs::create_dir_all(cache_dir.join("sub")).expect("create sub");

        fs::write(cache_dir.join("a.bin"), b"identical-dep-bytes").expect("write a");
        fs::write(cache_dir.join("b.bin"), b"identical-dep-bytes").expect("write b");
        fs::write(cache_dir.join("sub/c.bin"), b"unique-dep-payload").expect("write c");

        let timeout = Duration::from_secs(5);
        let r1 = sync_dir_to_cas(&cache_dir, &server.url, Some("vein-cache"), timeout).expect("sync-dir 1");
        let r2 = sync_dir_to_cas(&cache_dir, &server.url, Some("vein-cache"), timeout).expect("sync-dir 2");
        assert_eq!(r1.schema, SYNC_DIR_RECEIPT_SCHEMA);
        assert_eq!(r1.manifest_blake3, r2.manifest_blake3, "sync-dir manifest must be deterministic");
        assert_eq!(r1.files_indexed, 3);
        assert_eq!(r1.dedup_reused_objects, 1);
        assert_eq!(r1.objects_uploaded, 3, "2 unique file objects + 1 manifest object");

        let manifest_bytes = cas_http_get_object(&server.url, &r1.manifest_blake3, timeout)
            .expect("get manifest")
            .expect("manifest stored in CAS");
        let manifest: SyncedDirManifest = serde_json::from_slice(&manifest_bytes).expect("parse dir manifest");
        assert_eq!(manifest.schema, SYNC_DIR_MANIFEST_SCHEMA);
        assert_eq!(manifest.manifest_key.as_deref(), Some("vein-cache"));
        assert_eq!(manifest.entries.len(), 3);
        assert_eq!(manifest.entries[0].rel_path, "a.bin");
        assert_eq!(manifest.entries[1].rel_path, "b.bin");
        assert_eq!(manifest.entries[2].rel_path, "sub/c.bin");
    }

    #[test]
    fn unify_blobs_with_store_dir_hardlinks_readonly_files_and_skips_symlinks_and_writable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        let store_dir = temp.path().join("mantle-store");
        let pkg_dir = store_dir.join("0123456789abcdfghijklmnpqrsvwxyz-demo");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&cas_dir).expect("create cas dir");
        fs::create_dir_all(pkg_dir.join("bin")).expect("create bin dir");
        fs::create_dir_all(pkg_dir.join("share")).expect("create share dir");

        // 1. Read-only regular file (0o444) -> must be hardlinked into CAS.
        let ro_data = b"readonly-store-file-bytes-0444";
        let ro_digest = blake3::hash(ro_data).to_hex().to_string();
        let ro_path = pkg_dir.join("share/config.toml");
        fs::write(&ro_path, ro_data).expect("write ro file");
        #[cfg(unix)]
        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

        // 2. Read-only executable file (0o555) -> must be hardlinked into CAS.
        let ro_exec_data = b"#!/usr/bin/env nu\nprint 'readonly-exec-0555'\n";
        let ro_exec_digest = blake3::hash(ro_exec_data).to_hex().to_string();
        let ro_exec_path = pkg_dir.join("bin/tool");
        fs::write(&ro_exec_path, ro_exec_data).expect("write ro exec");
        #[cfg(unix)]
        fs::set_permissions(&ro_exec_path, fs::Permissions::from_mode(0o555)).expect("chmod 0555");

        // 3. Read-only file whose content ALREADY exists in CAS on a separate inode -> must be atomically
        //    relinked to share inode (deduplicating bytes).
        let existing_data = b"already-in-cas-different-inode-payload";
        let existing_digest = blake3::hash(existing_data).to_hex().to_string();
        let existing_store_path = pkg_dir.join("share/dedup.bin");
        fs::write(&existing_store_path, existing_data).expect("write existing store file");
        #[cfg(unix)]
        fs::set_permissions(&existing_store_path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        write_local_cas_object_atomic(&cas_dir, &existing_digest, existing_data).expect("pre-seed CAS object");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let pre_cas_path = local_cas_object_path(&cas_dir, &existing_digest).expect("cas path");
            assert_ne!(
                fs::metadata(&existing_store_path).expect("stat store").ino(),
                fs::metadata(&pre_cas_path).expect("stat cas").ino(),
                "pre-seeded CAS object must initially have a distinct inode"
            );
        }

        // 4. Writable files (0o644 and 0o755) -> MUST be skipped fail-closed!
        let writable_plain_data = b"writable-file-must-never-be-unified";
        let writable_plain_digest = blake3::hash(writable_plain_data).to_hex().to_string();
        let writable_plain_path = pkg_dir.join("share/mutable.txt");
        fs::write(&writable_plain_path, writable_plain_data).expect("write writable file");
        #[cfg(unix)]
        fs::set_permissions(&writable_plain_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        let writable_exec_data = b"writable-exec-must-never-be-unified";
        let writable_exec_digest = blake3::hash(writable_exec_data).to_hex().to_string();
        let writable_exec_path = pkg_dir.join("bin/mutable-tool");
        fs::write(&writable_exec_path, writable_exec_data).expect("write writable exec");
        #[cfg(unix)]
        fs::set_permissions(&writable_exec_path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        // 5. Symlink pointing to a read-only file -> MUST be skipped and never followed!
        #[cfg(unix)]
        std::os::unix::fs::symlink("../bin/tool", pkg_dir.join("share/tool-symlink")).expect("create symlink");

        let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("admit permit");
        let first = unify_local_blobs_into_cas_with_store_dirs(&permit, std::slice::from_ref(&store_dir))
            .expect("unify with store dir");

        let expected_dedup_bytes =
            u64::try_from(ro_data.len() + ro_exec_data.len() + existing_data.len()).expect("len");
        assert_eq!(first.store_files_scanned, 3);
        assert_eq!(first.store_files_unified_hardlink, 3);
        assert_eq!(first.store_files_unified_reflink, 0);
        assert_eq!(first.store_files_copied, 0);
        assert_eq!(first.bytes_deduplicated, expected_dedup_bytes);
        #[cfg(unix)]
        assert_eq!(first.skipped_writable_or_symlink, 3, "2 writable files + 1 symlink must be skipped");
        assert!(first.zero_double_storage);

        // Verify all 3 read-only files exist in CAS and share the EXACT same inode (0 extra bytes).
        for (src, digest, payload) in [
            (&ro_path, &ro_digest, ro_data.as_slice()),
            (&ro_exec_path, &ro_exec_digest, ro_exec_data.as_slice()),
            (&existing_store_path, &existing_digest, existing_data.as_slice()),
        ] {
            let cas_obj = local_cas_object_path(&cas_dir, digest).expect("cas obj path");
            assert_eq!(fs::read(&cas_obj).expect("read cas obj"), payload);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let src_meta = fs::symlink_metadata(src).expect("stat src");
                let dst_meta = fs::symlink_metadata(&cas_obj).expect("stat cas obj");
                assert_eq!(src_meta.dev(), dst_meta.dev());
                assert_eq!(
                    src_meta.ino(),
                    dst_meta.ino(),
                    "store file and CAS object must share inode (0 extra bytes)"
                );
                assert!(src_meta.nlink() >= 2);
            }
        }

        // Writable files MUST NOT have been added to CAS.
        assert!(
            !local_cas_object_path(&cas_dir, &writable_plain_digest).expect("path").exists(),
            "writable 0644 file must never be linked into CAS"
        );
        assert!(
            !local_cas_object_path(&cas_dir, &writable_exec_digest).expect("path").exists(),
            "writable 0755 file must never be linked into CAS"
        );

        // Second run must be idempotent (0 new links, 0 new deduplicated bytes, same skipped count).
        let second = unify_local_blobs_into_cas_with_store_dirs(&permit, std::slice::from_ref(&store_dir))
            .expect("second unify idempotent");
        assert_eq!(second.store_files_scanned, 3);
        assert_eq!(second.store_files_unified_hardlink, 0);
        assert_eq!(second.store_files_unified_reflink, 0);
        assert_eq!(second.store_files_copied, 0);
        assert_eq!(second.bytes_deduplicated, 0);
        #[cfg(unix)]
        assert_eq!(second.skipped_writable_or_symlink, 3);
        assert!(second.zero_double_storage);
    }

    #[test]
    fn ca_store_publish_delta_base_and_fetch_reconstructs_byte_for_byte() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let base_store = temp.path().join("base-store");
        let target_store = temp.path().join("target-store");
        let fetch_dest_basis = temp.path().join("fetch-dest-basis");
        let fetch_dest_local_cas = temp.path().join("fetch-dest-local-cas");
        let fetch_dest_fallback = temp.path().join("fetch-dest-fallback");
        let local_cas_dir = temp.path().join("local-cas");
        fs::create_dir_all(&base_store).expect("create base store");
        fs::create_dir_all(&target_store).expect("create target store");
        fs::create_dir_all(&fetch_dest_basis).expect("create fetch dest basis");
        fs::create_dir_all(&fetch_dest_local_cas).expect("create fetch dest local cas");
        fs::create_dir_all(&fetch_dest_fallback).expect("create fetch dest fallback");
        fs::create_dir_all(&local_cas_dir).expect("create local cas");

        // Build a 256 KiB incompressible synthetic binary (xorshift32 PRNG) so standalone
        // compression cannot trivially shrink it, then apply a small 64-byte edit to create v2.
        let mut v1_bin = vec![0_u8; 256 * 1024];
        let mut prng: u32 = 0x1357_9bdf;
        for byte in &mut v1_bin {
            prng ^= prng << 13;
            prng ^= prng >> 17;
            prng ^= prng << 5;
            *byte = (prng & 0xff) as u8;
        }
        let mut v2_bin = v1_bin.clone();
        for idx in 0..64 {
            v2_bin[128 * 1024 + idx] ^= 0xa5;
        }
        let v1_b3 = blake3::hash(&v1_bin).to_hex().to_string();
        let v2_b3 = blake3::hash(&v2_bin).to_hex().to_string();
        assert_ne!(v1_b3, v2_b3);

        let base_pkg = base_store.join("0123456789abcdfghijklmnpqrsvwxyz-mantle-v1");
        fs::create_dir_all(base_pkg.join("bin")).expect("create base bin");
        fs::create_dir_all(base_pkg.join("share")).expect("create base share");
        fs::write(base_pkg.join("bin/mantle"), &v1_bin).expect("write v1 bin");
        #[cfg(unix)]
        fs::set_permissions(base_pkg.join("bin/mantle"), fs::Permissions::from_mode(0o755)).expect("chmod +x v1");
        fs::write(base_pkg.join("share/version.txt"), b"v1\n").expect("write v1 version");

        let target_pkg_name = "1123456789abcdfghijklmnpqrsvwxyz-mantle-v2";
        let target_pkg = target_store.join(target_pkg_name);
        fs::create_dir_all(target_pkg.join("bin")).expect("create target bin");
        fs::create_dir_all(target_pkg.join("share")).expect("create target share");
        fs::write(target_pkg.join("bin/mantle"), &v2_bin).expect("write v2 bin");
        #[cfg(unix)]
        fs::set_permissions(target_pkg.join("bin/mantle"), fs::Permissions::from_mode(0o755)).expect("chmod +x v2");
        fs::write(target_pkg.join("share/version.txt"), b"v2\n").expect("write v2 version");
        #[cfg(unix)]
        std::os::unix::fs::symlink("../bin/mantle", target_pkg.join("share/mantle-link")).expect("create symlink");

        let timeout = Duration::from_secs(5);
        let pub_receipt = publish_store_path_to_cas_with_delta_base(&target_pkg, &server.url, Some(&base_pkg), timeout)
            .expect("publish with --delta-base");
        assert_eq!(pub_receipt.delta_patched_files, 1);
        assert_eq!(pub_receipt.delta_target_bytes, 256 * 1024);
        assert!(
            pub_receipt.delta_patch_bytes * 10 < pub_receipt.delta_target_bytes,
            "delta patch ({} bytes) must be >10x smaller than full 256 KiB binary ({} bytes)",
            pub_receipt.delta_patch_bytes,
            pub_receipt.delta_target_bytes
        );

        // Verify stored manifest contains DeltaPatchRef and cross-verify wire patch with crunch-delta!
        let (patch_b3, patch_size) = {
            let guard = server.state.lock().expect("lock mock CAS");
            let manifest_raw = guard.narinfo.get(&pub_receipt.store_hash32).expect("narinfo present");
            let manifest = StoreClosureManifest::from_json_bytes_verified(manifest_raw).expect("valid manifest");
            let bin_entry = manifest
                .files
                .iter()
                .find(|entry| entry.rel_path == "bin/mantle")
                .expect("bin/mantle entry present");
            let dp = bin_entry.delta_patch.as_ref().expect("delta_patch recorded on bin/mantle");
            assert_eq!(dp.base_blake3.as_str(), v1_b3);
            assert_eq!(dp.target_blake3.as_str(), v2_b3);
            assert_eq!(dp.target_size, 256 * 1024);
            assert!(dp.patch_size * 10 < dp.target_size);

            let wire_patch = guard.objects.get(dp.patch_blake3.as_str()).expect("patch blob stored in CAS");
            let cross_decoded = crunch_delta::zstd_patch::decode_and_verify_zstd_patch_delta(
                &v1_bin,
                wire_patch,
                &ZstdPatchLimits::default(),
            )
            .expect("crunch-delta must decode our delta.v1 wire blob identically");
            assert_eq!(cross_decoded, v2_bin);
            (dp.patch_blake3.as_str().to_string(), dp.patch_size)
        };

        // 1. Fetch using --delta-basis-dir: reconstructs byte-for-byte fetching ONLY patch + small readme.
        let gets_before = server.state.lock().expect("lock mock CAS").object_get_requests;
        let basis = DeltaFetchBasis {
            local_cas_dir: None,
            delta_basis_dirs: vec![base_pkg.clone()],
        };
        let fetch_receipt = fetch_store_path_from_cas_with_delta_basis(
            &pub_receipt.store_hash32,
            &server.url,
            &fetch_dest_basis,
            &basis,
            timeout,
        )
        .expect("delta fetch with --delta-basis-dir");
        let gets_after = server.state.lock().expect("lock mock CAS").object_get_requests;

        assert!(!fetch_receipt.already_present);
        assert_eq!(fetch_receipt.nar_blake3, pub_receipt.nar_blake3);
        assert_eq!(fetch_receipt.delta_reconstructed_files, 1);
        assert_eq!(fetch_receipt.delta_patch_bytes_fetched, patch_size);
        assert_eq!(
            gets_after - gets_before,
            2,
            "delta fetch must GET only the delta patch and small non-delta file (not all FastCDC chunks)"
        );

        let restored_pkg = fetch_dest_basis.join(target_pkg_name);
        let restored_bin = fs::read(restored_pkg.join("bin/mantle")).expect("read restored bin");
        assert_eq!(restored_bin, v2_bin);
        assert_eq!(blake3::hash(&restored_bin).to_hex().to_string(), v2_b3);
        assert_eq!(fs::read(restored_pkg.join("share/version.txt")).expect("read version"), b"v2\n");
        #[cfg(unix)]
        {
            let mode = fs::metadata(restored_pkg.join("bin/mantle")).expect("stat bin").permissions().mode();
            assert_ne!(mode & 0o111, 0, "executable bit must be preserved by delta fetch");
            assert_eq!(
                fs::read_link(restored_pkg.join("share/mantle-link")).expect("read symlink"),
                PathBuf::from("../bin/mantle")
            );
        }

        // 2. Fetch using local CAS objects dir (`<cas-dir>/objects/<aa>/<base_blake3>`): O(1) basis hit!
        write_local_cas_object_atomic(&local_cas_dir, &v1_b3, &v1_bin).expect("seed base in local CAS");
        let local_cas_basis = DeltaFetchBasis {
            local_cas_dir: Some(local_cas_dir.clone()),
            delta_basis_dirs: Vec::new(),
        };
        let local_cas_fetch = fetch_store_path_from_cas_with_delta_basis(
            &pub_receipt.store_hash32,
            &server.url,
            &fetch_dest_local_cas,
            &local_cas_basis,
            timeout,
        )
        .expect("delta fetch with local CAS basis");
        assert_eq!(local_cas_fetch.delta_reconstructed_files, 1);
        assert_eq!(fs::read(fetch_dest_local_cas.join(target_pkg_name).join("bin/mantle")).expect("read"), v2_bin);

        // 3. Fetch WITHOUT any local basis: seamlessly falls back to FastCDC chunks!
        let fallback_fetch =
            fetch_store_path_from_cas(&pub_receipt.store_hash32, &server.url, &fetch_dest_fallback, timeout)
                .expect("fallback fetch without local basis must succeed via FastCDC chunks");
        assert_eq!(fallback_fetch.delta_reconstructed_files, 0);
        assert!(fallback_fetch.fetched_chunks >= 2);
        assert_eq!(fallback_fetch.nar_blake3, pub_receipt.nar_blake3);
        assert_eq!(fs::read(fetch_dest_fallback.join(target_pkg_name).join("bin/mantle")).expect("read"), v2_bin);

        // 4. Tamper the patch blob in CAS -> MUST fail closed and NEVER touch dest!
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            let entry = guard.objects.get_mut(&patch_b3).expect("patch object exists");
            let last = entry.len() - 1;
            entry[last] ^= 0xff;
        }
        let tamper_dest = temp.path().join("fetch-dest-tamper");
        fs::create_dir_all(&tamper_dest).expect("create tamper dest");
        let err = fetch_store_path_from_cas_with_delta_basis(
            &pub_receipt.store_hash32,
            &server.url,
            &tamper_dest,
            &basis,
            timeout,
        )
        .expect_err("tampered patch blob must fail closed");
        assert!(
            matches!(err, DistributedCaStoreError::DigestMismatch { .. }),
            "expected DigestMismatch on tampered patch, got {err:?}"
        );
        assert!(!tamper_dest.join(target_pkg_name).exists(), "dest must never be created when patch is tampered");

        // 5. Tamper manifest to point patch_blake3 at a valid-BLAKE3 corrupt delta payload -> MUST also
        //    fail closed on delta.v1 verification!
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            let bogus_patch = b"NOT-A-VALID-DELTA-V1-PATCH".to_vec();
            let bogus_b3 = blake3::hash(&bogus_patch).to_hex().to_string();
            let _ = guard.objects.insert(bogus_b3.clone(), bogus_patch.clone());

            let manifest_raw = guard.narinfo.get(&pub_receipt.store_hash32).expect("narinfo").clone();
            let mut manifest = StoreClosureManifest::from_json_bytes_verified(&manifest_raw).expect("parse manifest");
            let bin_entry = manifest.files.iter_mut().find(|entry| entry.rel_path == "bin/mantle").expect("bin/mantle");
            let dp = bin_entry.delta_patch.as_mut().expect("delta_patch");
            dp.patch_blake3 = Blake3Hex::parse(&bogus_b3).expect("hex");
            dp.patch_size = u64::try_from(bogus_patch.len()).expect("len");
            let updated_manifest = manifest.to_canonical_json_bytes().expect("serialize");
            let _ = guard.narinfo.insert(pub_receipt.store_hash32.clone(), updated_manifest);
        }
        let tamper_dest_2 = temp.path().join("fetch-dest-tamper-corrupt-delta");
        fs::create_dir_all(&tamper_dest_2).expect("create tamper dest 2");
        let err2 = fetch_store_path_from_cas_with_delta_basis(
            &pub_receipt.store_hash32,
            &server.url,
            &tamper_dest_2,
            &basis,
            timeout,
        )
        .expect_err("corrupt delta.v1 payload must fail closed");
        assert!(
            matches!(err2, DistributedCaStoreError::InvalidArchive(_) | DistributedCaStoreError::DigestMismatch { .. }),
            "expected fail-closed rejection on corrupt delta.v1 payload, got {err2:?}"
        );
        assert!(
            !tamper_dest_2.join(target_pkg_name).exists(),
            "dest must never be created on corrupt delta.v1 payload"
        );
    }

    #[test]
    fn delta_manifest_blocks_chained_relative_symlink_escape_in_validate_and_fetch() {
        let server = MockCasHttpServer::spawn();
        let temp = tempfile::tempdir().expect("tempdir");
        let base_dir = temp.path().join("basis");
        let dest_store = temp.path().join("dest-store");
        fs::create_dir_all(&base_dir).expect("create basis dir");
        fs::create_dir_all(&dest_store).expect("create dest store");

        let base_payload = vec![0x11_u8; 64 * 1024];
        let mut target_payload = base_payload.clone();
        target_payload[0] ^= 0xff;
        let base_b3 = blake3::hash(&base_payload).to_hex().to_string();
        let target_b3 = blake3::hash(&target_payload).to_hex().to_string();
        let patch_bytes = encode_delta_v1_patch(&base_payload, &target_payload).expect("encode delta patch");
        let patch_b3 = blake3::hash(&patch_bytes).to_hex().to_string();

        // Seed basis and patch objects so a vulnerable fetcher would enter the delta staging path.
        fs::create_dir_all(base_dir.join("b")).expect("create basis b dir");
        fs::write(base_dir.join("b/escaped"), &base_payload).expect("write basis");
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            let _ = guard.objects.insert(patch_b3.clone(), patch_bytes.clone());
            let _ = guard.objects.insert(target_b3.clone(), target_payload.clone());
        }

        let dummy_nar = b"dummy-nar-payload";
        let dummy_nar_b3 = blake3::hash(dummy_nar).to_hex().to_string();
        let store_hash32 = "3123456789abcdfghijklmnpqrsvwxyz".to_string();
        let store_path = format!("/mantle/store/{store_hash32}-symlink-escape");

        // 1. Chained relative symlink escape WITH write-through file (`a -> .`, `b -> a/..`, `b/escaped`):
        //    MUST fail `validate()`!
        let malicious_manifest = StoreClosureManifest {
            schema: STORE_CLOSURE_MANIFEST_SCHEMA.to_string(),
            store_path: store_path.clone(),
            store_hash32: store_hash32.clone(),
            nar_blake3: dummy_nar_b3.clone(),
            total_bytes: u64::try_from(dummy_nar.len()).expect("len"),
            chunks: vec![StoreChunkRef {
                blake3: Blake3Hex::parse(&dummy_nar_b3).expect("hex"),
                offset: 0,
                length: u64::try_from(dummy_nar.len()).expect("len"),
            }],
            references: Vec::new(),
            files: vec![
                StoreClosureFileEntry {
                    rel_path: "a".to_string(),
                    kind: StoreClosureEntryKind::Symlink,
                    executable: false,
                    symlink_target: Some(".".to_string()),
                    blake3: None,
                    size: None,
                    delta_patch: None,
                },
                StoreClosureFileEntry {
                    rel_path: "b".to_string(),
                    kind: StoreClosureEntryKind::Symlink,
                    executable: false,
                    symlink_target: Some("a/..".to_string()),
                    blake3: None,
                    size: None,
                    delta_patch: None,
                },
                StoreClosureFileEntry {
                    rel_path: "b/escaped".to_string(),
                    kind: StoreClosureEntryKind::File,
                    executable: false,
                    symlink_target: None,
                    blake3: Some(Blake3Hex::parse(&target_b3).expect("hex")),
                    size: Some(u64::try_from(target_payload.len()).expect("len")),
                    delta_patch: Some(DeltaPatchRef {
                        base_blake3: Blake3Hex::parse(&base_b3).expect("hex"),
                        patch_blake3: Blake3Hex::parse(&patch_b3).expect("hex"),
                        patch_size: u64::try_from(patch_bytes.len()).expect("len"),
                        target_blake3: Blake3Hex::parse(&target_b3).expect("hex"),
                        target_size: u64::try_from(target_payload.len()).expect("len"),
                        base_size: Some(u64::try_from(base_payload.len()).expect("len")),
                    }),
                },
            ],
        };
        let validate_err = malicious_manifest
            .validate()
            .expect_err("chained symlink + descendant file manifest MUST fail validate()");
        assert!(
            matches!(validate_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape from validate(), got {validate_err:?}"
        );

        // 2. Chained relative symlink escape WITHOUT any descendant file (`a -> .`, `b -> a/..`): MUST ALSO
        //    fail `validate()`!
        let mut chain_only_manifest = malicious_manifest.clone();
        chain_only_manifest.files.truncate(2);
        let chain_err = chain_only_manifest
            .validate()
            .expect_err("chained relative symlink escaping store root MUST fail validate()");
        assert!(
            matches!(chain_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape for chain-only manifest, got {chain_err:?}"
        );

        // 3. Symlink cycle (`x -> y`, `y -> x`) MUST fail `validate()`.
        let mut cycle_manifest = malicious_manifest.clone();
        cycle_manifest.files = vec![
            StoreClosureFileEntry {
                rel_path: "x".to_string(),
                kind: StoreClosureEntryKind::Symlink,
                executable: false,
                symlink_target: Some("y".to_string()),
                blake3: None,
                size: None,
                delta_patch: None,
            },
            StoreClosureFileEntry {
                rel_path: "y".to_string(),
                kind: StoreClosureEntryKind::Symlink,
                executable: false,
                symlink_target: Some("x".to_string()),
                blake3: None,
                size: None,
                delta_patch: None,
            },
        ];
        assert!(matches!(cycle_manifest.validate(), Err(DistributedCaStoreError::SymlinkEscape { .. })));

        // 4. Serve the raw malicious manifest JSON from CAS and call fetch: MUST fail closed and write ZERO
        //    files outside the staging directory!
        let raw_malicious_json = serde_json::to_vec(&malicious_manifest).expect("serialize raw malicious json");
        {
            let mut guard = server.state.lock().expect("lock mock CAS");
            let _ = guard.narinfo.insert(store_hash32.clone(), raw_malicious_json);
        }
        let basis = DeltaFetchBasis {
            local_cas_dir: None,
            delta_basis_dirs: vec![base_dir],
        };
        let fetch_err = fetch_store_path_from_cas_with_delta_basis(
            &store_hash32,
            &server.url,
            &dest_store,
            &basis,
            Duration::from_secs(5),
        )
        .expect_err("fetch of chained-symlink manifest MUST fail closed");
        assert!(
            matches!(fetch_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape from fetch, got {fetch_err:?}"
        );
        assert!(!dest_store.join("escaped").exists(), "zero files written outside staging dir");
        assert!(!temp.path().join("escaped").exists(), "zero files written in parent of dest_store");
        assert!(
            fs::read_dir(&dest_store).expect("read dest_store").next().is_none(),
            "dest_store must remain completely empty after rejected fetch"
        );

        // 5. Defense-in-depth: even invoking `materialize_delta_entries_staged` directly on the unvalidated
        //    malicious manifest fails closed (3-phase order + symlink_metadata checks) with zero files
        //    written outside staged_root!
        let stage_parent = temp.path().join("direct-stage-parent");
        fs::create_dir_all(&stage_parent).expect("create stage parent");
        let staged_root = stage_parent.join("payload");
        let mut resolved = BTreeMap::new();
        let _ = resolved.insert("b/escaped".to_string(), target_payload);
        let stage_err = materialize_delta_entries_staged(
            &malicious_manifest,
            &resolved,
            &staged_root,
            &dest_store.join(format!("{store_hash32}-symlink-escape")),
        )
        .expect_err("direct staging of malicious manifest MUST fail closed");
        assert!(
            matches!(
                stage_err,
                DistributedCaStoreError::SymlinkEscape { .. } | DistributedCaStoreError::InvalidArchive(_)
            ),
            "expected fail-closed error from direct staging, got {stage_err:?}"
        );
        assert!(!stage_parent.join("escaped").exists(), "zero files written outside staged_root");
        assert!(!temp.path().join("escaped").exists(), "zero files written above stage_parent");
    }

    #[test]
    fn delta_fetch_enforces_max_in_memory_resolved_files_cap() {
        // 1. Unit check of `insert_resolved_delta_file` exact boundary.
        let mut map: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut total: u64 = 0;
        insert_resolved_delta_file(&mut map, &mut total, "a".to_string(), vec![0_u8; 64], 100).expect("within cap");
        assert_eq!(total, 64);
        let err = insert_resolved_delta_file(&mut map, &mut total, "b".to_string(), vec![0_u8; 37], 100)
            .expect_err("exceeding cap must fail closed");
        assert!(matches!(err, DistributedCaStoreError::BoundExceeded {
            actual: 101,
            max: 100,
            ..
        }));
        assert_eq!(total, 64);
        assert!(!map.contains_key("b"));

        // 2. Manifest declaring > MAX_DELTA_FETCH_IN_MEMORY_BYTES across files fails closed without
        //    allocating 600 MiB.
        let zero_b3 = Blake3Hex::parse(&"00".repeat(32)).expect("hex");
        let oversize_manifest = StoreClosureManifest {
            schema: STORE_CLOSURE_MANIFEST_SCHEMA.to_string(),
            store_path: "/mantle/store/4123456789abcdfghijklmnpqrsvwxyz-oversize".to_string(),
            store_hash32: "4123456789abcdfghijklmnpqrsvwxyz".to_string(),
            nar_blake3: "00".repeat(32),
            total_bytes: 16,
            chunks: vec![StoreChunkRef {
                blake3: zero_b3.clone(),
                offset: 0,
                length: 16,
            }],
            references: Vec::new(),
            files: vec![
                StoreClosureFileEntry {
                    rel_path: "part1.bin".to_string(),
                    kind: StoreClosureEntryKind::File,
                    executable: false,
                    symlink_target: None,
                    blake3: Some(zero_b3.clone()),
                    size: Some(300 * 1024 * 1024),
                    delta_patch: None,
                },
                StoreClosureFileEntry {
                    rel_path: "part2.bin".to_string(),
                    kind: StoreClosureEntryKind::File,
                    executable: false,
                    symlink_target: None,
                    blake3: Some(zero_b3),
                    size: Some(300 * 1024 * 1024),
                    delta_patch: None,
                },
            ],
        };
        let err = oversize_manifest
            .validate()
            .expect_err("total declared file bytes > MAX_DELTA_FETCH_IN_MEMORY_BYTES must fail closed");
        assert!(matches!(err, DistributedCaStoreError::BoundExceeded {
            max: MAX_DELTA_FETCH_IN_MEMORY_BYTES,
            ..
        }));
    }

    #[test]
    fn unify_blobs_hardening_rejects_nix_store_non_world_readable_silent_copy_and_relink_copy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        let store_dir = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&cas_dir).expect("create cas dir");
        fs::create_dir_all(store_dir.join("pkg")).expect("create store pkg dir");

        let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("admit permit");

        // (a) `/nix/store` and `/nix/store/...` MUST be rejected fail-closed.
        assert!(
            matches!(
                validate_unify_store_dir(Path::new("/nix/store")),
                Err(DistributedCaStoreError::InvalidPath { .. })
            ),
            "/nix/store must be rejected"
        );
        assert!(
            matches!(
                validate_unify_store_dir(Path::new("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-foo")),
                Err(DistributedCaStoreError::InvalidPath { .. })
            ),
            "/nix/store/... must be rejected"
        );
        assert!(
            matches!(
                unify_local_blobs_into_cas_with_store_dirs(&permit, &[PathBuf::from("/nix/store")]),
                Err(DistributedCaStoreError::InvalidPath { .. })
            ),
            "unify-blobs must reject /nix/store in --store-dir"
        );

        // (e) Ownership guard: mismatched owner uid vs euid MUST fail closed.
        assert!(matches!(
            check_cas_dir_owner_euid(Path::new("/var/lib/kiln-mantle/cas"), 1000, 0),
            Err(DistributedCaStoreError::InvalidPath { .. })
        ));
        assert!(check_cas_dir_owner_euid(Path::new("/var/lib/kiln-mantle/cas"), 1000, 1000).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let my_euid = current_effective_uid().expect("current_effective_uid");
            if my_euid != 0
                && let Ok(tmp_meta) = fs::symlink_metadata("/tmp")
                && tmp_meta.uid() != my_euid
            {
                let root_cas_permit = UnifiedCasBlobPermit::admit(&state_dir, "/tmp").expect("admit /tmp");
                assert!(
                    matches!(
                        unify_local_blobs_into_cas(&root_cas_permit),
                        Err(DistributedCaStoreError::InvalidPath { .. })
                    ),
                    "running as non-root against root-owned cas_dir must fail closed"
                );
            }
        }

        // (b) `0400` and `0440` non-world-readable files MUST be skipped (only `0444`/`0555` allowed).
        let secret_0400_data = b"root-only-0400-must-be-skipped";
        let secret_0400_b3 = blake3::hash(secret_0400_data).to_hex().to_string();
        let secret_0400_path = store_dir.join("pkg/mode0400.dat");
        fs::write(&secret_0400_path, secret_0400_data).expect("write 0400");
        #[cfg(unix)]
        fs::set_permissions(&secret_0400_path, fs::Permissions::from_mode(0o400)).expect("chmod 0400");

        let group_0440_data = b"group-only-0440-must-be-skipped";
        let group_0440_b3 = blake3::hash(group_0440_data).to_hex().to_string();
        let group_0440_path = store_dir.join("pkg/mode0440.dat");
        fs::write(&group_0440_path, group_0440_data).expect("write 0440");
        #[cfg(unix)]
        fs::set_permissions(&group_0440_path, fs::Permissions::from_mode(0o440)).expect("chmod 0440");

        let good_0444_data = b"world-readable-immutable-0444-payload";
        let good_0444_b3 = blake3::hash(good_0444_data).to_hex().to_string();
        let good_0444_path = store_dir.join("pkg/mode0444.dat");
        fs::write(&good_0444_path, good_0444_data).expect("write 0444");
        #[cfg(unix)]
        fs::set_permissions(&good_0444_path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

        // (c) Default `allow_copy = false` NEVER byte-copies when hardlink fails (EPERM) and
        //     reflink is unsupported: `skipped_needs_copy > 0` and CAS object is NOT created!
        let report_no_copy = unify_local_blobs_into_cas_inner(
            &permit,
            std::slice::from_ref(&store_dir),
            UnifyBlobsOptions { allow_copy: false },
            |_src, _dst| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated EPERM")),
            |_src, _dst| Ok(false),
            |_dir| Ok(u64::MAX),
        )
        .expect("unify with allow_copy=false must succeed by skipping");
        assert_eq!(report_no_copy.store_files_scanned, 1, "only 0444 file scanned; 0400/0440 skipped");
        #[cfg(unix)]
        assert_eq!(report_no_copy.skipped_writable_or_symlink, 2, "0400 and 0440 files must be skipped");
        assert_eq!(report_no_copy.skipped_needs_copy, 1, "EPERM + no reflink with allow_copy=false must skip");
        assert_eq!(report_no_copy.store_files_copied, 0, "zero bytes copied when allow_copy=false");
        assert!(report_no_copy.zero_double_storage);
        assert!(!local_cas_object_path(&cas_dir, &secret_0400_b3).expect("path").exists());
        assert!(!local_cas_object_path(&cas_dir, &group_0440_b3).expect("path").exists());
        assert!(!local_cas_object_path(&cas_dir, &good_0444_b3).expect("path").exists());

        // (c2) `allow_copy = true` preflights `statvfs` (total copy bytes + 20% headroom) BEFORE
        //      copying a single byte!
        let needed_len = u64::try_from(good_0444_data.len()).expect("len");
        assert_eq!(required_copy_bytes_with_headroom(100), 120);
        let preflight_err = unify_local_blobs_into_cas_inner(
            &permit,
            std::slice::from_ref(&store_dir),
            UnifyBlobsOptions { allow_copy: true },
            |_src, _dst| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated EPERM")),
            |_src, _dst| Ok(false),
            |_dir| Ok(needed_len), // missing 20% headroom!
        )
        .expect_err("insufficient disk space for +20% headroom must fail closed before copying");
        assert!(matches!(preflight_err, DistributedCaStoreError::BoundExceeded { .. }));
        assert!(
            !local_cas_object_path(&cas_dir, &good_0444_b3).expect("path").exists(),
            "failed statvfs preflight must write zero copied bytes to CAS"
        );

        // With sufficient headroom, `allow_copy = true` copies the 0444 file (and still skips 0400/0440).
        let report_copied = unify_local_blobs_into_cas_inner(
            &permit,
            std::slice::from_ref(&store_dir),
            UnifyBlobsOptions { allow_copy: true },
            |_src, _dst| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated EPERM")),
            |_src, _dst| Ok(false),
            |_dir| Ok(required_copy_bytes_with_headroom(needed_len)),
        )
        .expect("unify with allow_copy=true and headroom must copy");
        assert_eq!(report_copied.store_files_copied, 1);
        assert_eq!(report_copied.skipped_needs_copy, 0);
        assert!(!report_copied.zero_double_storage);
        let cas_obj_path = local_cas_object_path(&cas_dir, &good_0444_b3).expect("path");
        assert_eq!(fs::read(&cas_obj_path).expect("read copied CAS obj"), good_0444_data);

        // (d) Relink path on already-existing CAS object (distinct inode) performs ZERO byte copies
        //     and NEVER invokes `try_reflink` when `hard_link` returns EPERM (for both allow_copy values)!
        #[cfg(unix)]
        let cas_ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(&cas_obj_path).expect("stat cas").ino()
        };
        for allow_copy in [false, true] {
            let mut reflink_calls: u64 = 0;
            let relink_report = unify_local_blobs_into_cas_inner(
                &permit,
                std::slice::from_ref(&store_dir),
                UnifyBlobsOptions { allow_copy },
                |_src, _dst| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated EPERM")),
                |_src, _dst| {
                    reflink_calls = reflink_calls.saturating_add(1);
                    Ok(false)
                },
                |_dir| Ok(u64::MAX),
            )
            .expect("relink skip on EPERM must succeed cleanly");
            assert_eq!(
                reflink_calls, 0,
                "existing CAS object relink path must NEVER invoke clone/reflink/copy (allow_copy={allow_copy})"
            );
            assert_eq!(relink_report.store_files_copied, 0);
            assert_eq!(relink_report.skipped_needs_copy, 0);
            assert!(relink_report.zero_double_storage);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::symlink_metadata(&cas_obj_path).expect("stat cas after").ino(),
                cas_ino_before,
                "existing CAS object inode must remain untouched when hard_link fails on relink"
            );
        }
    }

    #[test]
    fn posix_backslash_systemd_unit_names_allowed_while_traversal_remains_rejected() {
        let systemd_slice = r"system-systemd\x2dmute\x2dconsole.slice";
        let systemd_rel_path = format!("lib/systemd/system/{systemd_slice}");
        let systemd_rel_symlink = format!("../{systemd_slice}");
        let dest_root = Path::new("/mantle/store/5123456789abcdfghijklmnpqrsvwxyz-systemd-units");

        // Windows-style backslash traversal, POSIX traversal, absolute escape, and NUL must
        // always fail closed on every platform.
        for bad_entry in [r"..\etc\passwd", r"foo\..\bar", "../escape", "/etc/passwd", "bad\0name"] {
            assert!(
                validate_archive_entry_name(bad_entry.as_bytes()).is_err(),
                "validate_archive_entry_name must reject '{bad_entry}'"
            );
            assert!(
                validate_closure_rel_path(bad_entry).is_err(),
                "validate_closure_rel_path must reject '{bad_entry}'"
            );
            assert!(
                validate_symlink_target_within_dest(Path::new(""), bad_entry.as_bytes(), dest_root).is_err(),
                "validate_symlink_target_within_dest(root) must reject '{bad_entry}'"
            );
        }
        for bad_deep_target in [r"..\etc\passwd", r"foo\..\bar", "/etc/passwd", "bad\0name"] {
            assert!(
                validate_symlink_target_within_dest(Path::new("lib/systemd"), bad_deep_target.as_bytes(), dest_root)
                    .is_err(),
                "validate_symlink_target_within_dest(nested) must reject '{bad_deep_target}'"
            );
        }
        assert!(
            validate_symlink_target_within_dest(Path::new("a"), b"../../outside", dest_root).is_err(),
            "escaping relative symlink must remain rejected"
        );

        #[cfg(unix)]
        {
            assert_eq!(
                validate_archive_entry_name(systemd_slice.as_bytes()).expect("valid POSIX systemd unit name"),
                systemd_slice
            );
            validate_closure_rel_path(&systemd_rel_path).expect("valid POSIX systemd rel path");
            validate_symlink_target_within_dest(
                Path::new("lib/systemd/system/wants"),
                systemd_rel_symlink.as_bytes(),
                dest_root,
            )
            .expect("contained relative symlink to systemd unit must succeed");

            // End-to-end unify_local_blobs_into_cas_with_store_dirs on a store dir containing
            // a read-only systemd escaped unit file.
            let temp = tempfile::tempdir().expect("tempdir");
            let state_dir = temp.path().join("state");
            let cas_dir = temp.path().join("cas");
            let store_dir = temp.path().join("mantle-store");
            let pkg_name = "5123456789abcdfghijklmnpqrsvwxyz-systemd-units";
            let unit_dir = store_dir.join(pkg_name).join("lib/systemd/system");
            let wants_dir = unit_dir.join("wants");
            fs::create_dir_all(&state_dir).expect("create state dir");
            fs::create_dir_all(&cas_dir).expect("create cas dir");
            fs::create_dir_all(&wants_dir).expect("create systemd wants dir");

            let unit_bytes = b"[Unit]\nDescription=Mute Console Slice\n";
            let unit_b3 = blake3::hash(unit_bytes).to_hex().to_string();
            let unit_file = unit_dir.join(systemd_slice);
            fs::write(&unit_file, unit_bytes).expect("write systemd unit");
            fs::set_permissions(&unit_file, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
            std::os::unix::fs::symlink(&systemd_rel_symlink, wants_dir.join("mute.slice"))
                .expect("create systemd wants symlink");

            let permit = UnifiedCasBlobPermit::admit(&state_dir, &cas_dir).expect("admit permit");
            let unify_report = unify_local_blobs_into_cas_with_store_dirs(&permit, std::slice::from_ref(&store_dir))
                .expect("unify-blobs must succeed on POSIX backslash systemd unit filename");
            assert_eq!(unify_report.store_files_scanned, 1);
            assert_eq!(unify_report.store_files_unified_hardlink, 1);
            assert_eq!(
                fs::read(local_cas_object_path(&cas_dir, &unit_b3).expect("cas obj path")).expect("read cas obj"),
                unit_bytes
            );

            // End-to-end publish + fetch round-trip with the POSIX backslash filename and symlink.
            let server = MockCasHttpServer::spawn();
            let dest_store = temp.path().join("dest-store");
            fs::create_dir_all(&dest_store).expect("create dest store");
            let timeout = Duration::from_secs(5);
            let pkg_dir = store_dir.join(pkg_name);
            let publish_receipt = publish_store_path_to_cas(&pkg_dir, &server.url, timeout)
                .expect("publish closure with POSIX backslash filename and symlink");
            let fetch_receipt =
                fetch_store_path_from_cas(&publish_receipt.store_hash32, &server.url, &dest_store, timeout)
                    .expect("fetch closure with POSIX backslash filename and symlink");
            assert_eq!(fetch_receipt.nar_blake3, publish_receipt.nar_blake3);

            let restored_unit = dest_store.join(pkg_name).join(&systemd_rel_path);
            assert_eq!(fs::read(&restored_unit).expect("read restored systemd unit"), unit_bytes);
            let restored_link = dest_store.join(pkg_name).join("lib/systemd/system/wants/mute.slice");
            assert_eq!(
                fs::read_link(&restored_link).expect("read restored systemd symlink"),
                PathBuf::from(&systemd_rel_symlink)
            );
        }

        #[cfg(not(unix))]
        {
            assert!(validate_archive_entry_name(systemd_slice.as_bytes()).is_err());
            assert!(validate_closure_rel_path(&systemd_rel_path).is_err());
            assert!(
                validate_symlink_target_within_dest(
                    Path::new("lib/systemd/system/wants"),
                    systemd_rel_symlink.as_bytes(),
                    dest_root,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn absolute_symlink_dotdot_cannot_bypass_intermediate_symlink_chain_validation() {
        let store_root = Path::new("/mantle/store/5123456789abcdfghijklmnpqrsvwxyz-symlink-poc");
        let mut symlinks: BTreeMap<&str, &str> = BTreeMap::new();
        let _ = symlinks.insert("d1/d2/d3/d4/a", "../../../..");
        let escape_target =
            "/mantle/store/5123456789abcdfghijklmnpqrsvwxyz-symlink-poc/d1/d2/d3/d4/a/../../../../etc/passwd";
        let _ = symlinks.insert("escape", escape_target);

        let err = validate_manifest_symlink_chain("escape", escape_target, &symlinks, store_root)
            .expect_err("absolute symlink + .. over intermediate symlink MUST fail closed");
        assert!(matches!(err, DistributedCaStoreError::SymlinkEscape { .. }), "expected SymlinkEscape, got {err:?}");

        // Also reject `..` inside the store_root prefix itself even if lexical normalization
        // would land back under store_root.
        let prefix_dotdot_target = "/mantle/store/other/../5123456789abcdfghijklmnpqrsvwxyz-symlink-poc/bin/tool";
        let prefix_err = validate_manifest_symlink_chain("prefix_link", prefix_dotdot_target, &symlinks, store_root)
            .expect_err(".. inside store_root prefix MUST fail closed");
        assert!(
            matches!(prefix_err, DistributedCaStoreError::SymlinkEscape { .. }),
            "expected SymlinkEscape for prefix .., got {prefix_err:?}"
        );

        // Benign absolute symlink staying strictly inside store_root (including safe post-prefix
        // `..` over non-escaping components and benign `.` / `//`) must still pass.
        let mut benign_symlinks: BTreeMap<&str, &str> = BTreeMap::new();
        let benign_target = "/mantle/store/5123456789abcdfghijklmnpqrsvwxyz-symlink-poc/./lib//sub/../tool";
        let _ = benign_symlinks.insert("bin/tool", benign_target);
        validate_manifest_symlink_chain("bin/tool", benign_target, &benign_symlinks, store_root)
            .expect("benign absolute symlink contained in store_root must succeed");
    }

    #[test]
    fn copy_store_file_to_temp_atomic_rejects_symlinks_writable_files_and_toctou_digest_mismatch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let valid_bytes = b"immutable-store-payload";
        let valid_digest = blake3::hash(valid_bytes).to_hex().to_string();

        // 1. Valid read-only (0444) regular file with matching digest succeeds.
        let good_src = temp.path().join("good.bin");
        fs::write(&good_src, valid_bytes).expect("write good src");
        #[cfg(unix)]
        fs::set_permissions(&good_src, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        let good_dst = temp.path().join("good.tmp");
        copy_store_file_to_temp_atomic(&good_src, &good_dst, &valid_digest)
            .expect("valid 0444 store file with matching digest must succeed");
        assert_eq!(fs::read(&good_dst).expect("read copied temp"), valid_bytes);

        // 2. Modified file (TOCTOU digest mismatch) fails closed and removes tmp_path.
        let modified_src = temp.path().join("modified.bin");
        fs::write(&modified_src, b"tampered-after-scan").expect("write modified src");
        #[cfg(unix)]
        fs::set_permissions(&modified_src, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        let mismatch_dst = temp.path().join("mismatch.tmp");
        let mismatch_err = copy_store_file_to_temp_atomic(&modified_src, &mismatch_dst, &valid_digest)
            .expect_err("modified store file MUST fail closed with DigestMismatch");
        assert!(
            matches!(mismatch_err, DistributedCaStoreError::DigestMismatch { .. }),
            "expected DigestMismatch, got {mismatch_err:?}"
        );
        assert!(!mismatch_dst.exists(), "temp file must be removed on digest mismatch");

        #[cfg(unix)]
        {
            // 3. Symlink source is rejected via O_NOFOLLOW before creating tmp_path.
            let sym_src = temp.path().join("sym.bin");
            std::os::unix::fs::symlink(&good_src, &sym_src).expect("create symlink");
            let sym_dst = temp.path().join("sym.tmp");
            let sym_err = copy_store_file_to_temp_atomic(&sym_src, &sym_dst, &valid_digest)
                .expect_err("symlink source MUST fail closed via O_NOFOLLOW");
            assert!(
                matches!(sym_err, DistributedCaStoreError::Io { .. }),
                "expected Io error (ELOOP) for symlink, got {sym_err:?}"
            );
            assert!(!sym_dst.exists(), "temp file must not exist when symlink is rejected");

            // 4. Writable regular file (0644) is rejected via fstat check.
            let writable_src = temp.path().join("writable.bin");
            fs::write(&writable_src, valid_bytes).expect("write writable src");
            fs::set_permissions(&writable_src, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
            let writable_dst = temp.path().join("writable.tmp");
            let writable_err = copy_store_file_to_temp_atomic(&writable_src, &writable_dst, &valid_digest)
                .expect_err("writable source MUST fail closed");
            assert!(
                matches!(writable_err, DistributedCaStoreError::InvalidPath { .. }),
                "expected InvalidPath for writable source, got {writable_err:?}"
            );
            assert!(!writable_dst.exists(), "temp file must not exist when writable file is rejected");
        }
    }
}
