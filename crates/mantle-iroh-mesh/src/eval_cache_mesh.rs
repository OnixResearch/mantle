//! Fleet-shared BLAKE3 eval-cache & drvcs-proof mesh over live Iroh QUIC.
//!
//! Provides:
//! - Canonical ALPN [`EVAL_CACHE_ALPN`] (`/onix/eval-cache/1`).
//! - Typed cache domains [`EvalCacheDomain::OnixosNickelEvalV1`] (`"onixos-eval-cache-v1"`)
//!   and [`EvalCacheDomain::MantleDrvcsProofV1`] (`"mantle-drvcs-commutativity-proof-v1"`).
//! - Bounded in-memory / optional disk-backed [`BoundedEvalCacheStore`] enforcing
//!   `MAX_EVAL_CACHE_ENTRIES = 512`, `MAX_EVAL_CACHE_ENTRY_BYTES = 16 MiB`, and
//!   `MAX_EVAL_CACHE_TOTAL_BYTES = 128 MiB` with LRU eviction, symlink rejection,
//!   bounded disk reads, unique `create_new` atomic persistence, and write-before-mutate
//!   crash/error safety.
//! - Live allowlist-gated [`EvalCacheMeshHandler`], [`EvalCacheMeshClient`], and
//!   [`EvalCacheMeshNode`] over `iroh::Endpoint` + `iroh::protocol::Router` with
//!   immediate unallowlisted rejection, bounded slowloris-safe stream cleanup,
//!   incremental wire reads, and fail-closed verification of key identity, byte bounds,
//!   BLAKE3 digest (before JSON parsing), and JSON syntax.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::store_mesh::{StoreMeshError, StoreMeshPeerPolicy};
use crate::{BLAKE3_HEX_LEN, blake3_hash_hex, is_canonical_blake3_hex};

/// Canonical ALPN for fleet-shared BLAKE3 eval-cache & drvcs-proof queries.
pub const EVAL_CACHE_ALPN: &[u8] = b"/onix/eval-cache/1";

/// Wire identifier for [`EvalCacheDomain::OnixosNickelEvalV1`].
pub const ONIXOS_NICKEL_EVAL_DOMAIN_V1: &str = "onixos-eval-cache-v1";

/// Wire identifier for [`EvalCacheDomain::MantleDrvcsProofV1`].
pub const MANTLE_DRVCS_PROOF_DOMAIN_V1: &str = "mantle-drvcs-commutativity-proof-v1";

/// Maximum entries retained in one [`BoundedEvalCacheStore`].
pub const MAX_EVAL_CACHE_ENTRIES: usize = 512;

/// Maximum serialized JSON byte size for one cache entry (16 MiB).
pub const MAX_EVAL_CACHE_ENTRY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum aggregate JSON payload bytes across all entries in one [`BoundedEvalCacheStore`] (128 MiB).
pub const MAX_EVAL_CACHE_TOTAL_BYTES: usize = 128 * 1024 * 1024;

/// Maximum wire header frame size for request/response metadata envelopes (4 KiB).
pub const MAX_EVAL_CACHE_HEADER_BYTES: usize = 4 * 1024;

/// Default RPC deadline per eval-cache query.
pub const DEFAULT_EVAL_CACHE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum concurrent bi-streams handled per [`EvalCacheMeshHandler`].
pub const DEFAULT_MAX_CONCURRENT_EVAL_STREAMS: usize = 32;

const FRAME_LEN_BYTES: usize = 4;
const INITIAL_STREAM_BUF_CAPACITY: usize = 64 * 1024;
const DISK_ENVELOPE_OVERHEAD_BYTES: usize = 4096;
const ENDPOINT_ADDR_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const EVAL_CACHE_DENIED_CODE: u32 = 403;
const EVAL_CACHE_DENIED_REASON: &[u8] = b"peer_not_allowlisted";

static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Typed cache domains partitioned within the eval-cache mesh.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum EvalCacheDomain {
    #[serde(rename = "onixos-eval-cache-v1")]
    OnixosNickelEvalV1,
    #[serde(rename = "mantle-drvcs-commutativity-proof-v1")]
    MantleDrvcsProofV1,
}

impl EvalCacheDomain {
    /// Canonical string name of this cache domain.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnixosNickelEvalV1 => ONIXOS_NICKEL_EVAL_DOMAIN_V1,
            Self::MantleDrvcsProofV1 => MANTLE_DRVCS_PROOF_DOMAIN_V1,
        }
    }

    /// All admitted cache domains in deterministic order.
    #[must_use]
    pub const fn all() -> [Self; 2] {
        [Self::OnixosNickelEvalV1, Self::MantleDrvcsProofV1]
    }
}

impl fmt::Display for EvalCacheDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EvalCacheDomain {
    type Err = EvalCacheMeshError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            ONIXOS_NICKEL_EVAL_DOMAIN_V1 => Ok(Self::OnixosNickelEvalV1),
            MANTLE_DRVCS_PROOF_DOMAIN_V1 => Ok(Self::MantleDrvcsProofV1),
            other => Err(EvalCacheMeshError::UnknownDomain {
                domain: other.to_owned(),
            }),
        }
    }
}

/// Fail-closed error domain for fleet eval-cache & drvcs-proof replication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalCacheMeshError {
    UnknownDomain {
        domain: String,
    },
    InvalidDigest {
        field: &'static str,
    },
    InvalidBounds {
        detail: String,
    },
    PeerNotAllowlisted {
        peer_id: String,
    },
    RemoteDenied {
        reason: String,
    },
    KeyMismatch {
        requested: String,
        responded: String,
    },
    DigestMismatch {
        expected: String,
        actual: String,
    },
    InvalidJsonPayload {
        detail: String,
    },
    PayloadTooLarge {
        actual: usize,
        max: usize,
    },
    FrameTooLarge {
        len: usize,
        max: usize,
    },
    ProtocolError {
        detail: String,
    },
    Transport {
        detail: String,
    },
    Deadline,
    Io {
        detail: String,
    },
}

impl From<StoreMeshError> for EvalCacheMeshError {
    fn from(err: StoreMeshError) -> Self {
        match err {
            StoreMeshError::PeerNotAllowlisted { peer_id } => Self::PeerNotAllowlisted { peer_id },
            StoreMeshError::Deadline => Self::Deadline,
            StoreMeshError::Io { detail } => Self::Io { detail },
            other => Self::Transport {
                detail: other.to_string(),
            },
        }
    }
}

impl fmt::Display for EvalCacheMeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDomain { domain } => write!(f, "unsupported eval-cache domain '{domain}'"),
            Self::InvalidDigest { field } => write!(
                f,
                "field '{field}' must be a canonical lowercase {BLAKE3_HEX_LEN}-hex BLAKE3 digest"
            ),
            Self::InvalidBounds { detail } => write!(f, "invalid eval-cache bounds: {detail}"),
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "remote peer '{peer_id}' is not in eval-cache allowlist")
            }
            Self::RemoteDenied { reason } => {
                write!(f, "remote eval-cache peer denied request: {reason}")
            }
            Self::KeyMismatch {
                requested,
                responded,
            } => write!(
                f,
                "eval-cache response key '{responded}' does not match requested '{requested}'"
            ),
            Self::DigestMismatch { expected, actual } => write!(
                f,
                "eval-cache payload BLAKE3 mismatch: claimed '{expected}', computed '{actual}'"
            ),
            Self::InvalidJsonPayload { detail } => {
                write!(f, "eval-cache payload is not valid JSON: {detail}")
            }
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "eval-cache payload size {actual} exceeds bound {max}")
            }
            Self::FrameTooLarge { len, max } => {
                write!(f, "eval-cache frame length {len} exceeds bound {max}")
            }
            Self::ProtocolError { detail } => write!(f, "eval-cache protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "eval-cache transport error: {detail}"),
            Self::Deadline => write!(f, "eval-cache operation timed out"),
            Self::Io { detail } => write!(f, "eval-cache I/O error: {detail}"),
        }
    }
}

impl std::error::Error for EvalCacheMeshError {}

/// Verified cached entry storing exact canonical JSON bytes and their BLAKE3 digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalCacheEntry {
    pub domain: EvalCacheDomain,
    pub key_blake3: String,
    pub payload_blake3: String,
    pub json_bytes: Vec<u8>,
}

impl EvalCacheEntry {
    /// Construct and verify a cache entry from raw JSON bytes.
    pub fn from_json_bytes(
        domain: EvalCacheDomain,
        key_blake3: String,
        json_bytes: Vec<u8>,
        max_entry_bytes: usize,
    ) -> Result<Self, EvalCacheMeshError> {
        validate_digest(&key_blake3, "entry.key_blake3")?;
        validate_payload_size(&json_bytes, max_entry_bytes)?;
        validate_json_syntax(&json_bytes)?;
        let payload_blake3 = blake3_hash_hex(&json_bytes);
        Ok(Self {
            domain,
            key_blake3,
            payload_blake3,
            json_bytes,
        })
    }

    /// Re-verify bounds, BLAKE3 digest (before JSON parsing), and JSON syntax fail-closed.
    pub fn verify(&self, max_entry_bytes: usize) -> Result<(), EvalCacheMeshError> {
        validate_digest(&self.key_blake3, "entry.key_blake3")?;
        validate_digest(&self.payload_blake3, "entry.payload_blake3")?;
        validate_payload_size(&self.json_bytes, max_entry_bytes)?;
        let actual = blake3_hash_hex(&self.json_bytes);
        if actual != self.payload_blake3 {
            return Err(EvalCacheMeshError::DigestMismatch {
                expected: self.payload_blake3.clone(),
                actual,
            });
        }
        validate_json_syntax(&self.json_bytes)?;
        Ok(())
    }
}

/// Wire request exchanged over [`EVAL_CACHE_ALPN`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvalCacheRequest {
    Get {
        domain: EvalCacheDomain,
        key_blake3: String,
    },
}

impl EvalCacheRequest {
    /// Fail-closed validation of an incoming [`EvalCacheRequest`].
    pub fn validate(&self) -> Result<(), EvalCacheMeshError> {
        match self {
            Self::Get { key_blake3, .. } => validate_digest(key_blake3, "request.key_blake3"),
        }
    }
}

/// Logical RPC response exchanged over [`EVAL_CACHE_ALPN`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvalCacheResponse {
    Hit {
        key_blake3: String,
        payload_blake3: String,
        json_bytes: Vec<u8>,
    },
    Miss,
    Denied {
        reason: String,
    },
}

/// Verified outcome returned to clients querying a peer over [`EVAL_CACHE_ALPN`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EvalCacheLookupOutcome {
    Hit(EvalCacheEntry),
    Miss,
}

/// Pure fail-closed verification of a raw [`EvalCacheResponse`] against a request.
///
/// Enforces key match, byte bounds, exact BLAKE3 digest match **before** JSON
/// parsing, and valid JSON syntax.
pub fn verify_eval_cache_response(
    domain: EvalCacheDomain,
    requested_key_blake3: &str,
    max_bytes: usize,
    response: EvalCacheResponse,
) -> Result<EvalCacheLookupOutcome, EvalCacheMeshError> {
    validate_digest(requested_key_blake3, "request.key_blake3")?;
    if max_bytes == 0 || max_bytes > MAX_EVAL_CACHE_ENTRY_BYTES {
        return Err(EvalCacheMeshError::InvalidBounds {
            detail: format!("max_bytes must be in 1..={MAX_EVAL_CACHE_ENTRY_BYTES}"),
        });
    }
    match response {
        EvalCacheResponse::Miss => Ok(EvalCacheLookupOutcome::Miss),
        EvalCacheResponse::Denied { reason } => Err(EvalCacheMeshError::RemoteDenied { reason }),
        EvalCacheResponse::Hit {
            key_blake3,
            payload_blake3,
            json_bytes,
        } => {
            validate_digest(&key_blake3, "response.key_blake3")?;
            validate_digest(&payload_blake3, "response.payload_blake3")?;
            if key_blake3 != requested_key_blake3 {
                return Err(EvalCacheMeshError::KeyMismatch {
                    requested: requested_key_blake3.to_owned(),
                    responded: key_blake3,
                });
            }
            validate_payload_size(&json_bytes, max_bytes)?;
            // Cryptographically verify BLAKE3 BEFORE parsing untrusted JSON.
            let computed = blake3_hash_hex(&json_bytes);
            if computed != payload_blake3 {
                return Err(EvalCacheMeshError::DigestMismatch {
                    expected: payload_blake3,
                    actual: computed,
                });
            }
            validate_json_syntax(&json_bytes)?;
            Ok(EvalCacheLookupOutcome::Hit(EvalCacheEntry {
                domain,
                key_blake3,
                payload_blake3,
                json_bytes,
            }))
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct CacheKey {
    domain: EvalCacheDomain,
    key_blake3: String,
}

#[derive(Clone, Debug)]
struct StoredCacheRecord {
    entry: EvalCacheEntry,
    last_accessed_seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskEntryEnvelope {
    domain: EvalCacheDomain,
    key_blake3: String,
    payload_blake3: String,
    json_utf8: String,
}

/// Bounded in-memory (and optionally disk-persisted) eval-cache & drvcs-proof store
/// with LRU eviction and strict BLAKE3 + JSON validation.
#[derive(Clone, Debug)]
pub struct BoundedEvalCacheStore {
    max_entries: usize,
    max_entry_bytes: usize,
    max_total_bytes: usize,
    total_bytes: usize,
    access_seq: u64,
    entries: BTreeMap<CacheKey, StoredCacheRecord>,
    disk_dir: Option<PathBuf>,
}

impl Default for BoundedEvalCacheStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedEvalCacheStore {
    /// Create an empty in-memory store with default bounds (`512` entries, `16 MiB`/entry, `128 MiB` total).
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_entries: MAX_EVAL_CACHE_ENTRIES,
            max_entry_bytes: MAX_EVAL_CACHE_ENTRY_BYTES,
            max_total_bytes: MAX_EVAL_CACHE_TOTAL_BYTES,
            total_bytes: 0,
            access_seq: 0,
            entries: BTreeMap::new(),
            disk_dir: None,
        }
    }

    /// Create an empty in-memory store with explicit custom ceilings (`<=` hard crate caps).
    pub fn with_limits(
        max_entries: usize,
        max_entry_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<Self, EvalCacheMeshError> {
        if max_entries == 0 || max_entries > MAX_EVAL_CACHE_ENTRIES {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: format!("max_entries must be in 1..={MAX_EVAL_CACHE_ENTRIES}"),
            });
        }
        if max_entry_bytes == 0 || max_entry_bytes > MAX_EVAL_CACHE_ENTRY_BYTES {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: format!("max_entry_bytes must be in 1..={MAX_EVAL_CACHE_ENTRY_BYTES}"),
            });
        }
        if max_total_bytes < max_entry_bytes || max_total_bytes > MAX_EVAL_CACHE_TOTAL_BYTES {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: format!(
                    "max_total_bytes must be in max_entry_bytes..={MAX_EVAL_CACHE_TOTAL_BYTES}"
                ),
            });
        }
        Ok(Self {
            max_entries,
            max_entry_bytes,
            max_total_bytes,
            total_bytes: 0,
            access_seq: 0,
            entries: BTreeMap::new(),
            disk_dir: None,
        })
    }

    /// Open a disk-backed store under `dir`, loading and cryptographically verifying any
    /// existing entries (failing closed on symlinks, oversized files, misnamed files, or
    /// tampered digests).
    pub fn open_disk(dir: PathBuf) -> Result<Self, EvalCacheMeshError> {
        Self::open_disk_with_limits(
            dir,
            MAX_EVAL_CACHE_ENTRIES,
            MAX_EVAL_CACHE_ENTRY_BYTES,
            MAX_EVAL_CACHE_TOTAL_BYTES,
        )
    }

    /// Open a disk-backed store with explicit custom ceilings.
    pub fn open_disk_with_limits(
        dir: PathBuf,
        max_entries: usize,
        max_entry_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<Self, EvalCacheMeshError> {
        let mut store = Self::with_limits(max_entries, max_entry_bytes, max_total_bytes)?;
        ensure_real_directory(&dir)?;

        let max_disk_file_bytes = max_entry_bytes.saturating_add(DISK_ENVELOPE_OVERHEAD_BYTES);
        for domain in EvalCacheDomain::all() {
            let domain_dir = dir.join(domain.as_str());
            match fs::symlink_metadata(&domain_dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(EvalCacheMeshError::Io {
                            detail: format!(
                                "domain path '{}' must be a real directory (symlinks rejected)",
                                domain_dir.display()
                            ),
                        });
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(EvalCacheMeshError::Io {
                        detail: err.to_string(),
                    });
                }
            }

            let read_dir = fs::read_dir(&domain_dir).map_err(|err| EvalCacheMeshError::Io {
                detail: err.to_string(),
            })?;
            let mut file_paths = Vec::new();
            for item in read_dir {
                let entry = item.map_err(|err| EvalCacheMeshError::Io {
                    detail: err.to_string(),
                })?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json") {
                    file_paths.push(path);
                }
            }
            file_paths.sort();

            for path in file_paths {
                let meta = fs::symlink_metadata(&path).map_err(|err| EvalCacheMeshError::Io {
                    detail: err.to_string(),
                })?;
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(EvalCacheMeshError::Io {
                        detail: format!(
                            "cache entry '{}' must be a regular file (symlinks rejected)",
                            path.display()
                        ),
                    });
                }

                let raw = read_bounded_disk_file(&path, max_disk_file_bytes)?;
                let envelope: DiskEntryEnvelope = serde_json::from_slice(&raw).map_err(|err| {
                    EvalCacheMeshError::InvalidJsonPayload {
                        detail: format!("corrupt disk cache file '{}': {err}", path.display()),
                    }
                })?;
                if envelope.domain != domain {
                    return Err(EvalCacheMeshError::ProtocolError {
                        detail: format!(
                            "disk entry domain '{}' mismatches directory '{}'",
                            envelope.domain, domain
                        ),
                    });
                }
                let expected_stem = path.file_stem().and_then(|s| s.to_str());
                if expected_stem != Some(envelope.key_blake3.as_str()) {
                    return Err(EvalCacheMeshError::KeyMismatch {
                        requested: expected_stem.unwrap_or("<missing>").to_owned(),
                        responded: envelope.key_blake3,
                    });
                }

                let entry = EvalCacheEntry {
                    domain: envelope.domain,
                    key_blake3: envelope.key_blake3,
                    payload_blake3: envelope.payload_blake3,
                    json_bytes: envelope.json_utf8.into_bytes(),
                };
                entry.verify(store.max_entry_bytes)?;
                let evicted = store.insert_memory_only(entry)?;
                for evicted_key in evicted {
                    let evicted_path =
                        disk_entry_path(&dir, evicted_key.domain, &evicted_key.key_blake3);
                    let _ = fs::remove_file(evicted_path);
                }
            }
        }
        store.disk_dir = Some(dir);
        Ok(store)
    }

    /// Number of entries currently resident in the store.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` iff the store contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total JSON payload bytes currently resident across all entries.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Insert verified JSON bytes under `(domain, key_blake3)`, evicting LRU entries as needed.
    pub fn put_json_bytes(
        &mut self,
        domain: EvalCacheDomain,
        key_blake3: impl Into<String>,
        json_bytes: Vec<u8>,
    ) -> Result<EvalCacheEntry, EvalCacheMeshError> {
        let entry = EvalCacheEntry::from_json_bytes(
            domain,
            key_blake3.into(),
            json_bytes,
            self.max_entry_bytes,
        )?;
        self.put_verified(entry.clone())?;
        Ok(entry)
    }

    /// Insert an already-constructed [`EvalCacheEntry`] after re-verifying digest, JSON, and bounds.
    ///
    /// Persists atomically to disk BEFORE mutating in-memory state or evicting existing
    /// entries so disk I/O errors never leave memory and disk diverged.
    pub fn put_verified(&mut self, entry: EvalCacheEntry) -> Result<(), EvalCacheMeshError> {
        entry.verify(self.max_entry_bytes)?;
        if let Some(root_dir) = &self.disk_dir {
            persist_entry_atomic(root_dir, &entry)?;
        }
        let inserted_key = CacheKey {
            domain: entry.domain,
            key_blake3: entry.key_blake3.clone(),
        };
        let evicted = self.insert_memory_only(entry)?;
        if let Some(root_dir) = &self.disk_dir {
            for evicted_key in evicted {
                if evicted_key != inserted_key {
                    let path =
                        disk_entry_path(root_dir, evicted_key.domain, &evicted_key.key_blake3);
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    /// Look up `(domain, key_blake3)`, refreshing LRU recency on hit.
    pub fn get(
        &mut self,
        domain: EvalCacheDomain,
        key_blake3: &str,
    ) -> Result<Option<EvalCacheEntry>, EvalCacheMeshError> {
        validate_digest(key_blake3, "get.key_blake3")?;
        let key = CacheKey {
            domain,
            key_blake3: key_blake3.to_owned(),
        };
        if let Some(record) = self.entries.get_mut(&key) {
            self.access_seq = self.access_seq.saturating_add(1);
            record.last_accessed_seq = self.access_seq;
            return Ok(Some(record.entry.clone()));
        }
        Ok(None)
    }

    /// Read-only peek without updating LRU order.
    pub fn peek(
        &self,
        domain: EvalCacheDomain,
        key_blake3: &str,
    ) -> Result<Option<EvalCacheEntry>, EvalCacheMeshError> {
        validate_digest(key_blake3, "peek.key_blake3")?;
        let key = CacheKey {
            domain,
            key_blake3: key_blake3.to_owned(),
        };
        Ok(self.entries.get(&key).map(|record| record.entry.clone()))
    }

    fn insert_memory_only(
        &mut self,
        entry: EvalCacheEntry,
    ) -> Result<Vec<CacheKey>, EvalCacheMeshError> {
        let new_len = entry.json_bytes.len();
        if new_len > self.max_entry_bytes {
            return Err(EvalCacheMeshError::PayloadTooLarge {
                actual: new_len,
                max: self.max_entry_bytes,
            });
        }
        let key = CacheKey {
            domain: entry.domain,
            key_blake3: entry.key_blake3.clone(),
        };
        if let Some(existing) = self.entries.remove(&key) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(existing.entry.json_bytes.len());
        }

        let mut evicted = Vec::new();
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(new_len) > self.max_total_bytes
        {
            let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, record)| record.last_accessed_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&lru_key) {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(removed.entry.json_bytes.len());
                evicted.push(lru_key);
            }
        }

        self.access_seq = self.access_seq.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(new_len);
        self.entries.insert(
            key,
            StoredCacheRecord {
                entry,
                last_accessed_seq: self.access_seq,
            },
        );
        Ok(evicted)
    }
}

/// Allowlist-gated Iroh [`ProtocolHandler`] serving [`EVAL_CACHE_ALPN`] (`/onix/eval-cache/1`).
#[derive(Clone, Debug)]
pub struct EvalCacheMeshHandler {
    store: Arc<RwLock<BoundedEvalCacheStore>>,
    policy: Arc<StoreMeshPeerPolicy>,
    concurrency: Arc<Semaphore>,
    rpc_timeout: Duration,
    max_entry_bytes: usize,
}

impl EvalCacheMeshHandler {
    /// Create a new allowlist-gated handler backed by `store` and `policy`.
    #[must_use]
    pub fn new(
        store: Arc<RwLock<BoundedEvalCacheStore>>,
        policy: Arc<StoreMeshPeerPolicy>,
    ) -> Self {
        Self {
            store,
            policy,
            concurrency: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_EVAL_STREAMS)),
            rpc_timeout: DEFAULT_EVAL_CACHE_TIMEOUT,
            max_entry_bytes: MAX_EVAL_CACHE_ENTRY_BYTES,
        }
    }

    /// Override the per-stream RPC timeout.
    #[must_use]
    pub fn with_rpc_timeout(mut self, rpc_timeout: Duration) -> Self {
        self.rpc_timeout = rpc_timeout;
        self
    }

    /// Override the concurrent bi-stream limit (`1..=1024`).
    pub fn with_max_concurrent_streams(
        mut self,
        max_streams: usize,
    ) -> Result<Self, EvalCacheMeshError> {
        if max_streams == 0 || max_streams > 1024 {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: "max_concurrent_streams must be in 1..=1024".to_owned(),
            });
        }
        self.concurrency = Arc::new(Semaphore::new(max_streams));
        Ok(self)
    }

    /// Override the maximum entry size served by this handler (`<= MAX_EVAL_CACHE_ENTRY_BYTES`).
    pub fn with_max_entry_bytes(
        mut self,
        max_entry_bytes: usize,
    ) -> Result<Self, EvalCacheMeshError> {
        if max_entry_bytes == 0 || max_entry_bytes > MAX_EVAL_CACHE_ENTRY_BYTES {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: format!("max_entry_bytes must be in 1..={MAX_EVAL_CACHE_ENTRY_BYTES}"),
            });
        }
        self.max_entry_bytes = max_entry_bytes;
        Ok(self)
    }

    fn handle_request(&self, request: EvalCacheRequest) -> EvalCacheResponse {
        if let Err(err) = request.validate() {
            return EvalCacheResponse::Denied {
                reason: err.to_string(),
            };
        }
        let EvalCacheRequest::Get { domain, key_blake3 } = request;
        let Ok(mut guard) = self.store.write() else {
            return EvalCacheResponse::Denied {
                reason: "eval_cache_lock_poisoned".to_owned(),
            };
        };
        match guard.get(domain, &key_blake3) {
            Ok(Some(entry)) => EvalCacheResponse::Hit {
                key_blake3: entry.key_blake3,
                payload_blake3: entry.payload_blake3,
                json_bytes: entry.json_bytes,
            },
            Ok(None) => EvalCacheResponse::Miss,
            Err(err) => EvalCacheResponse::Denied {
                reason: err.to_string(),
            },
        }
    }
}

impl ProtocolHandler for EvalCacheMeshHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            // Immediate fail-closed rejection: never accept streams, read payload, or wait.
            conn.close(
                VarInt::from_u32(EVAL_CACHE_DENIED_CODE),
                EVAL_CACHE_DENIED_REASON,
            );
            return Ok(());
        }

        let mut tasks = JoinSet::new();
        let closed = conn.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                accepted = conn.accept_bi() => {
                    let Ok((mut send, mut recv)) = accepted else {
                        break;
                    };
                    let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
                        let _ = send.reset(0u32.into());
                        let _ = recv.stop(0u32.into());
                        continue;
                    };
                    let handler = self.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        let outcome = timeout(handler.rpc_timeout, async {
                            let response = match read_eval_request(&mut recv).await {
                                Ok(req) => handler.handle_request(req),
                                Err(err) => EvalCacheResponse::Denied {
                                    reason: err.to_string(),
                                },
                            };
                            write_eval_response(&mut send, &response, handler.max_entry_bytes)
                                .await?;
                            send.finish().map_err(|err| EvalCacheMeshError::Transport {
                                detail: err.to_string(),
                            })?;
                            let _ = send.stopped().await;
                            Ok::<(), EvalCacheMeshError>(())
                        })
                        .await;
                        if !matches!(outcome, Ok(Ok(()))) {
                            let _ = send.reset(0u32.into());
                            let _ = recv.stop(0u32.into());
                        }
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

/// Fail-closed Iroh QUIC client querying allowlisted peers on [`EVAL_CACHE_ALPN`].
#[derive(Clone, Debug)]
pub struct EvalCacheMeshClient {
    endpoint: Endpoint,
    policy: Arc<StoreMeshPeerPolicy>,
    local_cache: Option<Arc<RwLock<BoundedEvalCacheStore>>>,
    rpc_timeout: Duration,
}

impl EvalCacheMeshClient {
    /// Construct a client bound to `endpoint` and allowlist `policy`.
    #[must_use]
    pub fn new(endpoint: Endpoint, policy: Arc<StoreMeshPeerPolicy>) -> Self {
        Self {
            endpoint,
            policy,
            local_cache: None,
            rpc_timeout: DEFAULT_EVAL_CACHE_TIMEOUT,
        }
    }

    /// Attach a local [`BoundedEvalCacheStore`] that admits only cryptographically
    /// verified, JSON-valid remote hits.
    #[must_use]
    pub fn with_local_cache(mut self, local_cache: Arc<RwLock<BoundedEvalCacheStore>>) -> Self {
        self.local_cache = Some(local_cache);
        self
    }

    /// Override the per-query RPC timeout.
    #[must_use]
    pub fn with_rpc_timeout(mut self, rpc_timeout: Duration) -> Self {
        self.rpc_timeout = rpc_timeout;
        self
    }

    /// Query `peer_addr` over live Iroh QUIC ([`EVAL_CACHE_ALPN`]) for `(domain, key_blake3)`,
    /// enforcing allowlist, `max_bytes`, key match, BLAKE3 digest match, and valid JSON
    /// before admitting the result into `local_cache`.
    pub async fn get_verified(
        &self,
        peer_addr: &EndpointAddr,
        domain: EvalCacheDomain,
        key_blake3: &str,
        max_bytes: usize,
    ) -> Result<EvalCacheLookupOutcome, EvalCacheMeshError> {
        validate_digest(key_blake3, "request.key_blake3")?;
        if max_bytes == 0 || max_bytes > MAX_EVAL_CACHE_ENTRY_BYTES {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: format!("max_bytes must be in 1..={MAX_EVAL_CACHE_ENTRY_BYTES}"),
            });
        }
        self.policy.check_allowed(&peer_addr.id)?;

        let conn = timeout(
            self.rpc_timeout,
            self.endpoint.connect(peer_addr.clone(), EVAL_CACHE_ALPN),
        )
        .await
        .map_err(|_| EvalCacheMeshError::Deadline)?
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;

        let remote_id = conn.remote_id();
        self.policy.check_allowed(&remote_id)?;
        if remote_id != peer_addr.id {
            return Err(EvalCacheMeshError::PeerNotAllowlisted {
                peer_id: remote_id.to_string(),
            });
        }

        let raw_response = timeout(self.rpc_timeout, async {
            let (mut send, mut recv) =
                conn.open_bi()
                    .await
                    .map_err(|err| EvalCacheMeshError::Transport {
                        detail: err.to_string(),
                    })?;
            let request = EvalCacheRequest::Get {
                domain,
                key_blake3: key_blake3.to_owned(),
            };
            write_eval_request(&mut send, &request).await?;
            send.finish().map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
            read_eval_response(&mut recv, max_bytes).await
        })
        .await
        .map_err(|_| EvalCacheMeshError::Deadline)??;

        let verified = verify_eval_cache_response(domain, key_blake3, max_bytes, raw_response)?;
        if let EvalCacheLookupOutcome::Hit(ref entry) = verified
            && let Some(local_cache) = &self.local_cache
        {
            let mut guard = local_cache
                .write()
                .map_err(|_| EvalCacheMeshError::ProtocolError {
                    detail: "local eval-cache lock poisoned".to_owned(),
                })?;
            guard.put_verified(entry.clone())?;
        }
        Ok(verified)
    }
}

/// Configuration for binding a full [`EvalCacheMeshNode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvalCacheMeshConfig {
    pub bind_loopback_only: bool,
    pub relay_enabled: bool,
    pub rpc_timeout: Duration,
    pub max_concurrent_streams: usize,
}

impl Default for EvalCacheMeshConfig {
    fn default() -> Self {
        Self {
            bind_loopback_only: false,
            relay_enabled: false,
            rpc_timeout: DEFAULT_EVAL_CACHE_TIMEOUT,
            max_concurrent_streams: DEFAULT_MAX_CONCURRENT_EVAL_STREAMS,
        }
    }
}

impl EvalCacheMeshConfig {
    /// Loopback-only, relay-disabled configuration for deterministic local tests.
    #[must_use]
    pub fn loopback() -> Self {
        Self {
            bind_loopback_only: true,
            relay_enabled: false,
            ..Self::default()
        }
    }
}

/// Convenience node bundling `iroh::Endpoint` + `Router` + [`EvalCacheMeshHandler`] +
/// [`EvalCacheMeshClient`] + shared [`BoundedEvalCacheStore`].
pub struct EvalCacheMeshNode {
    endpoint: Endpoint,
    router: Router,
    store: Arc<RwLock<BoundedEvalCacheStore>>,
    client: EvalCacheMeshClient,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
}

impl fmt::Debug for EvalCacheMeshNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvalCacheMeshNode")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("allowed_peers", &self.policy.allowed_peers().len())
            .finish_non_exhaustive()
    }
}

impl EvalCacheMeshNode {
    /// Bind a new node with a fresh Ed25519 keypair and empty in-memory cache store.
    pub async fn bind(
        config: EvalCacheMeshConfig,
        policy: StoreMeshPeerPolicy,
    ) -> Result<Self, EvalCacheMeshError> {
        Self::bind_with_store(
            SecretKey::generate(),
            config,
            policy,
            BoundedEvalCacheStore::new(),
        )
        .await
    }

    /// Bind a new node with an explicit [`SecretKey`] and [`BoundedEvalCacheStore`].
    pub async fn bind_with_store(
        secret_key: SecretKey,
        config: EvalCacheMeshConfig,
        policy: StoreMeshPeerPolicy,
        store: BoundedEvalCacheStore,
    ) -> Result<Self, EvalCacheMeshError> {
        if config.rpc_timeout.is_zero() || config.rpc_timeout > Duration::from_secs(300) {
            return Err(EvalCacheMeshError::InvalidBounds {
                detail: "rpc_timeout must be in 1ms..=300s".to_owned(),
            });
        }
        let address_lookup = MemoryLookup::new();
        let mut builder = if config.relay_enabled {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        };
        builder = builder
            .secret_key(secret_key)
            .address_lookup(address_lookup.clone());
        if config.bind_loopback_only {
            let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
            builder =
                builder
                    .bind_addr(loopback_v4)
                    .map_err(|err| EvalCacheMeshError::Transport {
                        detail: format!("bind_addr failed: {err}"),
                    })?;
        }
        let endpoint = builder
            .bind()
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: format!("endpoint bind failed: {err}"),
            })?;
        wait_for_endpoint_addrs(&endpoint).await?;

        let policy = Arc::new(policy);
        let store = Arc::new(RwLock::new(store));
        let handler = EvalCacheMeshHandler::new(Arc::clone(&store), Arc::clone(&policy))
            .with_rpc_timeout(config.rpc_timeout)
            .with_max_concurrent_streams(config.max_concurrent_streams)?;
        let router = Router::builder(endpoint.clone())
            .accept(EVAL_CACHE_ALPN, handler)
            .spawn();
        let client = EvalCacheMeshClient::new(endpoint.clone(), Arc::clone(&policy))
            .with_local_cache(Arc::clone(&store))
            .with_rpc_timeout(config.rpc_timeout);

        Ok(Self {
            endpoint,
            router,
            store,
            client,
            policy,
            address_lookup,
        })
    }

    /// Return this node's Ed25519 [`EndpointId`].
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Return this node's current [`EndpointAddr`].
    #[must_use]
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Return the underlying [`Endpoint`].
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Return the underlying [`EvalCacheMeshClient`].
    #[must_use]
    pub fn client(&self) -> &EvalCacheMeshClient {
        &self.client
    }

    /// Return the shared [`BoundedEvalCacheStore`].
    #[must_use]
    pub fn store(&self) -> &Arc<RwLock<BoundedEvalCacheStore>> {
        &self.store
    }

    /// Publish verified JSON bytes into this node's local cache so allowlisted peers can fetch it.
    pub fn publish_json_bytes(
        &self,
        domain: EvalCacheDomain,
        key_blake3: impl Into<String>,
        json_bytes: Vec<u8>,
    ) -> Result<EvalCacheEntry, EvalCacheMeshError> {
        let mut guard = self
            .store
            .write()
            .map_err(|_| EvalCacheMeshError::ProtocolError {
                detail: "eval-cache lock poisoned".to_owned(),
            })?;
        guard.put_json_bytes(domain, key_blake3, json_bytes)
    }

    /// Query `peer_addr` over live Iroh QUIC and admit verified hits into this node's local cache.
    pub async fn fetch_from_peer(
        &self,
        peer_addr: &EndpointAddr,
        domain: EvalCacheDomain,
        key_blake3: &str,
        max_bytes: usize,
    ) -> Result<EvalCacheLookupOutcome, EvalCacheMeshError> {
        self.policy.check_allowed(&peer_addr.id)?;
        self.address_lookup.add_endpoint_info(peer_addr.clone());
        self.client
            .get_verified(peer_addr, domain, key_blake3, max_bytes)
            .await
    }

    /// Gracefully shut down the Iroh router.
    pub async fn shutdown(self) -> Result<(), EvalCacheMeshError> {
        self.router
            .shutdown()
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireResponseHeader {
    Hit {
        key_blake3: String,
        payload_blake3: String,
    },
    Miss,
    Denied {
        reason: String,
    },
}

async fn write_eval_request(
    send: &mut SendStream,
    request: &EvalCacheRequest,
) -> Result<(), EvalCacheMeshError> {
    let header_bytes =
        serde_json::to_vec(request).map_err(|err| EvalCacheMeshError::ProtocolError {
            detail: err.to_string(),
        })?;
    if header_bytes.len() > MAX_EVAL_CACHE_HEADER_BYTES {
        return Err(EvalCacheMeshError::FrameTooLarge {
            len: header_bytes.len(),
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        });
    }
    let len_u32 =
        u32::try_from(header_bytes.len()).map_err(|_| EvalCacheMeshError::FrameTooLarge {
            len: header_bytes.len(),
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        })?;
    send.write_all(&len_u32.to_be_bytes())
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    send.write_all(&header_bytes)
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    Ok(())
}

async fn read_eval_request(recv: &mut RecvStream) -> Result<EvalCacheRequest, EvalCacheMeshError> {
    let mut len_buf = [0u8; FRAME_LEN_BYTES];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    let len = usize::try_from(u32::from_be_bytes(len_buf)).map_err(|_| {
        EvalCacheMeshError::FrameTooLarge {
            len: usize::MAX,
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        }
    })?;
    if len == 0 || len > MAX_EVAL_CACHE_HEADER_BYTES {
        return Err(EvalCacheMeshError::FrameTooLarge {
            len,
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        });
    }
    let body = read_exact_incremental(recv, len).await?;
    serde_json::from_slice(&body).map_err(|err| EvalCacheMeshError::ProtocolError {
        detail: err.to_string(),
    })
}

async fn write_eval_response(
    send: &mut SendStream,
    response: &EvalCacheResponse,
    max_payload_bytes: usize,
) -> Result<(), EvalCacheMeshError> {
    let (header, payload_slice): (WireResponseHeader, &[u8]) = match response {
        EvalCacheResponse::Hit {
            key_blake3,
            payload_blake3,
            json_bytes,
        } => (
            WireResponseHeader::Hit {
                key_blake3: key_blake3.clone(),
                payload_blake3: payload_blake3.clone(),
            },
            json_bytes.as_slice(),
        ),
        EvalCacheResponse::Miss => (WireResponseHeader::Miss, &[]),
        EvalCacheResponse::Denied { reason } => (
            WireResponseHeader::Denied {
                reason: reason.clone(),
            },
            &[],
        ),
    };
    if payload_slice.len() > max_payload_bytes {
        return Err(EvalCacheMeshError::PayloadTooLarge {
            actual: payload_slice.len(),
            max: max_payload_bytes,
        });
    }
    let header_bytes =
        serde_json::to_vec(&header).map_err(|err| EvalCacheMeshError::ProtocolError {
            detail: err.to_string(),
        })?;
    if header_bytes.len() > MAX_EVAL_CACHE_HEADER_BYTES {
        return Err(EvalCacheMeshError::FrameTooLarge {
            len: header_bytes.len(),
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        });
    }
    let header_len_u32 =
        u32::try_from(header_bytes.len()).map_err(|_| EvalCacheMeshError::FrameTooLarge {
            len: header_bytes.len(),
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        })?;
    let payload_len_u32 =
        u32::try_from(payload_slice.len()).map_err(|_| EvalCacheMeshError::PayloadTooLarge {
            actual: payload_slice.len(),
            max: max_payload_bytes,
        })?;
    send.write_all(&header_len_u32.to_be_bytes())
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    send.write_all(&header_bytes)
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    send.write_all(&payload_len_u32.to_be_bytes())
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    if !payload_slice.is_empty() {
        send.write_all(payload_slice)
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
    }
    Ok(())
}

async fn read_eval_response(
    recv: &mut RecvStream,
    max_payload_bytes: usize,
) -> Result<EvalCacheResponse, EvalCacheMeshError> {
    let mut header_len_buf = [0u8; FRAME_LEN_BYTES];
    recv.read_exact(&mut header_len_buf)
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    let header_len = usize::try_from(u32::from_be_bytes(header_len_buf)).map_err(|_| {
        EvalCacheMeshError::FrameTooLarge {
            len: usize::MAX,
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        }
    })?;
    if header_len == 0 || header_len > MAX_EVAL_CACHE_HEADER_BYTES {
        return Err(EvalCacheMeshError::FrameTooLarge {
            len: header_len,
            max: MAX_EVAL_CACHE_HEADER_BYTES,
        });
    }
    let header_bytes = read_exact_incremental(recv, header_len).await?;
    let header: WireResponseHeader =
        serde_json::from_slice(&header_bytes).map_err(|err| EvalCacheMeshError::ProtocolError {
            detail: err.to_string(),
        })?;

    let mut payload_len_buf = [0u8; FRAME_LEN_BYTES];
    recv.read_exact(&mut payload_len_buf)
        .await
        .map_err(|err| EvalCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    let payload_len = usize::try_from(u32::from_be_bytes(payload_len_buf)).map_err(|_| {
        EvalCacheMeshError::PayloadTooLarge {
            actual: usize::MAX,
            max: max_payload_bytes,
        }
    })?;
    if payload_len > max_payload_bytes {
        return Err(EvalCacheMeshError::PayloadTooLarge {
            actual: payload_len,
            max: max_payload_bytes,
        });
    }

    match header {
        WireResponseHeader::Hit {
            key_blake3,
            payload_blake3,
        } => {
            if payload_len == 0 {
                return Err(EvalCacheMeshError::InvalidJsonPayload {
                    detail: "empty hit payload".to_owned(),
                });
            }
            // Read incrementally starting from <= 64 KiB capacity (never eager-allocate unverified wire lengths).
            let json_bytes = read_exact_incremental(recv, payload_len).await?;
            Ok(EvalCacheResponse::Hit {
                key_blake3,
                payload_blake3,
                json_bytes,
            })
        }
        WireResponseHeader::Miss => {
            if payload_len != 0 {
                return Err(EvalCacheMeshError::ProtocolError {
                    detail: "Miss response must not carry payload bytes".to_owned(),
                });
            }
            Ok(EvalCacheResponse::Miss)
        }
        WireResponseHeader::Denied { reason } => {
            if payload_len != 0 {
                return Err(EvalCacheMeshError::ProtocolError {
                    detail: "Denied response must not carry payload bytes".to_owned(),
                });
            }
            Ok(EvalCacheResponse::Denied { reason })
        }
    }
}

async fn read_exact_incremental(
    recv: &mut RecvStream,
    expected_len: usize,
) -> Result<Vec<u8>, EvalCacheMeshError> {
    let mut out = Vec::with_capacity(expected_len.min(INITIAL_STREAM_BUF_CAPACITY));
    let mut chunk = [0u8; 8192];
    while out.len() < expected_len {
        let remaining = expected_len.saturating_sub(out.len());
        let to_read = remaining.min(chunk.len());
        let Some(slice) = chunk.get_mut(..to_read) else {
            return Err(EvalCacheMeshError::ProtocolError {
                detail: "chunk slice calculation failed".to_owned(),
            });
        };
        let Some(n) = recv
            .read(slice)
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?
        else {
            return Err(EvalCacheMeshError::Transport {
                detail: format!(
                    "unexpected EOF after {} of {expected_len} payload bytes",
                    out.len()
                ),
            });
        };
        if n == 0 {
            return Err(EvalCacheMeshError::Transport {
                detail: "zero-byte read before payload completion".to_owned(),
            });
        }
        let Some(filled) = slice.get(..n) else {
            return Err(EvalCacheMeshError::ProtocolError {
                detail: "read length exceeded chunk buffer".to_owned(),
            });
        };
        out.extend_from_slice(filled);
    }
    Ok(out)
}

fn validate_digest(value: &str, field: &'static str) -> Result<(), EvalCacheMeshError> {
    if !is_canonical_blake3_hex(value) {
        return Err(EvalCacheMeshError::InvalidDigest { field });
    }
    Ok(())
}

fn validate_payload_size(bytes: &[u8], max_bytes: usize) -> Result<(), EvalCacheMeshError> {
    if bytes.is_empty() {
        return Err(EvalCacheMeshError::InvalidJsonPayload {
            detail: "payload is empty".to_owned(),
        });
    }
    if bytes.len() > max_bytes {
        return Err(EvalCacheMeshError::PayloadTooLarge {
            actual: bytes.len(),
            max: max_bytes,
        });
    }
    Ok(())
}

fn validate_json_syntax(bytes: &[u8]) -> Result<(), EvalCacheMeshError> {
    let _parsed: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|err| EvalCacheMeshError::InvalidJsonPayload {
            detail: err.to_string(),
        })?;
    Ok(())
}

fn reject_if_symlink(path: &Path) -> Result<(), EvalCacheMeshError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(EvalCacheMeshError::Io {
            detail: format!("symlink rejected at '{}'", path.display()),
        }),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(EvalCacheMeshError::Io {
            detail: err.to_string(),
        }),
    }
}

fn ensure_real_directory(dir: &Path) -> Result<(), EvalCacheMeshError> {
    reject_if_symlink(dir)?;
    fs::create_dir_all(dir).map_err(|err| EvalCacheMeshError::Io {
        detail: err.to_string(),
    })?;
    let meta = fs::symlink_metadata(dir).map_err(|err| EvalCacheMeshError::Io {
        detail: err.to_string(),
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(EvalCacheMeshError::Io {
            detail: format!("path '{}' is not a real directory", dir.display()),
        });
    }
    Ok(())
}

fn read_bounded_disk_file(
    path: &Path,
    max_file_bytes: usize,
) -> Result<Vec<u8>, EvalCacheMeshError> {
    reject_if_symlink(path)?;
    let file = File::open(path).map_err(|err| EvalCacheMeshError::Io {
        detail: err.to_string(),
    })?;
    let limit_u64 = u64::try_from(max_file_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut reader = file.take(limit_u64);
    let mut buf = Vec::with_capacity(max_file_bytes.min(INITIAL_STREAM_BUF_CAPACITY));
    reader
        .read_to_end(&mut buf)
        .map_err(|err| EvalCacheMeshError::Io {
            detail: err.to_string(),
        })?;
    if buf.len() > max_file_bytes {
        return Err(EvalCacheMeshError::PayloadTooLarge {
            actual: buf.len(),
            max: max_file_bytes,
        });
    }
    Ok(buf)
}

fn disk_entry_path(root: &Path, domain: EvalCacheDomain, key_blake3: &str) -> PathBuf {
    root.join(domain.as_str())
        .join(format!("{key_blake3}.json"))
}

fn unique_temp_path(domain_dir: &Path, key_blake3: &str) -> PathBuf {
    let seq = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let rand_bytes = SecretKey::generate().to_bytes();
    let mut material = Vec::with_capacity(44);
    material.extend_from_slice(&seq.to_le_bytes());
    material.extend_from_slice(&std::process::id().to_le_bytes());
    material.extend_from_slice(&rand_bytes);
    let suffix_full = blake3_hash_hex(&material);
    let suffix: String = suffix_full.chars().take(16).collect();
    domain_dir.join(format!(".{key_blake3}.{suffix}.tmp"))
}

fn persist_entry_atomic(root: &Path, entry: &EvalCacheEntry) -> Result<(), EvalCacheMeshError> {
    ensure_real_directory(root)?;
    let domain_dir = root.join(entry.domain.as_str());
    ensure_real_directory(&domain_dir)?;

    let final_path = disk_entry_path(root, entry.domain, &entry.key_blake3);
    reject_if_symlink(&final_path)?;

    let json_utf8 = String::from_utf8(entry.json_bytes.clone()).map_err(|err| {
        EvalCacheMeshError::InvalidJsonPayload {
            detail: err.to_string(),
        }
    })?;
    let envelope = DiskEntryEnvelope {
        domain: entry.domain,
        key_blake3: entry.key_blake3.clone(),
        payload_blake3: entry.payload_blake3.clone(),
        json_utf8,
    };
    let encoded = serde_json::to_vec(&envelope).map_err(|err| EvalCacheMeshError::Io {
        detail: err.to_string(),
    })?;

    let tmp_path = unique_temp_path(&domain_dir, &entry.key_blake3);
    reject_if_symlink(&tmp_path)?;

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|err| EvalCacheMeshError::Io {
            detail: err.to_string(),
        })?;

    let write_and_rename = (|| -> Result<(), EvalCacheMeshError> {
        file.write_all(&encoded)
            .map_err(|err| EvalCacheMeshError::Io {
                detail: err.to_string(),
            })?;
        file.sync_all().map_err(|err| EvalCacheMeshError::Io {
            detail: err.to_string(),
        })?;
        drop(file);
        reject_if_symlink(&final_path)?;
        fs::rename(&tmp_path, &final_path).map_err(|err| EvalCacheMeshError::Io {
            detail: err.to_string(),
        })?;
        Ok(())
    })();

    if write_and_rename.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_and_rename
}

async fn wait_for_endpoint_addrs(endpoint: &Endpoint) -> Result<(), EvalCacheMeshError> {
    let mut addr_watcher = endpoint.watch_addr();
    timeout(ENDPOINT_ADDR_INIT_TIMEOUT, async {
        loop {
            if !addr_watcher.get().addrs.is_empty() {
                return Ok::<(), EvalCacheMeshError>(());
            }
            if addr_watcher.updated().await.is_err() {
                return Err(EvalCacheMeshError::Transport {
                    detail: "endpoint address watcher closed before initialization".to_owned(),
                });
            }
        }
    })
    .await
    .map_err(|_| EvalCacheMeshError::Deadline)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_hex(seed: &[u8]) -> String {
        blake3_hash_hex(seed)
    }

    #[test]
    fn bounded_store_enforces_lru_hardened_disk_and_write_before_mutate()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = BoundedEvalCacheStore::with_limits(2, 1024, 2048)?;
        let k1 = key_hex(b"eval-1");
        let k2 = key_hex(b"eval-2");
        let k3 = key_hex(b"eval-3");

        store.put_json_bytes(
            EvalCacheDomain::OnixosNickelEvalV1,
            k1.clone(),
            br#"{"host":"aspen1"}"#.to_vec(),
        )?;
        store.put_json_bytes(
            EvalCacheDomain::OnixosNickelEvalV1,
            k2.clone(),
            br#"{"host":"aspen2"}"#.to_vec(),
        )?;
        // Touch k1 so k2 becomes least-recently-used.
        assert!(
            store
                .get(EvalCacheDomain::OnixosNickelEvalV1, &k1)?
                .is_some()
        );

        // Inserting k3 evicts k2, keeping k1 and k3.
        store.put_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            k3.clone(),
            br#"{"commutes":true}"#.to_vec(),
        )?;
        assert_eq!(store.len(), 2);
        assert!(
            store
                .peek(EvalCacheDomain::OnixosNickelEvalV1, &k1)?
                .is_some()
        );
        assert!(
            store
                .peek(EvalCacheDomain::OnixosNickelEvalV1, &k2)?
                .is_none()
        );
        assert!(
            store
                .peek(EvalCacheDomain::MantleDrvcsProofV1, &k3)?
                .is_some()
        );

        // Invalid JSON fails closed.
        assert!(matches!(
            store.put_json_bytes(
                EvalCacheDomain::OnixosNickelEvalV1,
                key_hex(b"bad-json"),
                b"{not-valid-json".to_vec(),
            ),
            Err(EvalCacheMeshError::InvalidJsonPayload { .. })
        ));

        // Verify BLAKE3 is checked BEFORE JSON syntax in verify_eval_cache_response.
        let non_json_wrong_digest = verify_eval_cache_response(
            EvalCacheDomain::OnixosNickelEvalV1,
            &k1,
            1024,
            EvalCacheResponse::Hit {
                key_blake3: k1.clone(),
                payload_blake3: key_hex(b"wrong-digest"),
                json_bytes: b"<<<invalid-json>>>".to_vec(),
            },
        );
        assert!(matches!(
            non_json_wrong_digest,
            Err(EvalCacheMeshError::DigestMismatch { .. })
        ));

        // Symlink rejection guard rejects real OS symlinks (e.g. /proc/self/exe on Linux).
        let proc_self_exe = Path::new("/proc/self/exe");
        if fs::symlink_metadata(proc_self_exe).is_ok_and(|meta| meta.file_type().is_symlink()) {
            assert!(matches!(
                reject_if_symlink(proc_self_exe),
                Err(EvalCacheMeshError::Io { .. })
            ));
        }

        // Disk persistence round-trip, write-before-mutate, eviction cleanup, oversized & misnamed guards.
        let temp_dir = tempfile::tempdir()?;
        let mut disk = BoundedEvalCacheStore::open_disk_with_limits(
            temp_dir.path().to_path_buf(),
            2,
            1024,
            2048,
        )?;
        let e1 = disk.put_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            k1.clone(),
            br#"{"commutes":true,"id":1}"#.to_vec(),
        )?;
        let e2 = disk.put_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            k2.clone(),
            br#"{"commutes":true,"id":2}"#.to_vec(),
        )?;

        // Write-before-mutate: block k3's final path with a non-empty directory so rename fails.
        // Memory must NOT be mutated or evicted, and the unique temp file must be cleaned up!
        let k3_final = disk_entry_path(temp_dir.path(), EvalCacheDomain::MantleDrvcsProofV1, &k3);
        fs::create_dir_all(&k3_final)?;
        fs::write(k3_final.join("blocker"), b"hold")?;
        let blocked_res = disk.put_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            k3.clone(),
            br#"{"commutes":true,"id":3}"#.to_vec(),
        );
        assert!(matches!(blocked_res, Err(EvalCacheMeshError::Io { .. })));
        // Neither e1 nor e2 was evicted from memory, and no leftover `.tmp` file remains.
        assert_eq!(disk.len(), 2);
        assert_eq!(
            disk.peek(EvalCacheDomain::MantleDrvcsProofV1, &k1)?,
            Some(e1)
        );
        assert_eq!(
            disk.peek(EvalCacheDomain::MantleDrvcsProofV1, &k2)?,
            Some(e2.clone())
        );
        let domain_dir = temp_dir
            .path()
            .join(EvalCacheDomain::MantleDrvcsProofV1.as_str());
        for item in fs::read_dir(&domain_dir)? {
            let entry = item?;
            let name = entry.file_name();
            assert!(!name.to_string_lossy().ends_with(".tmp"));
        }
        fs::remove_dir_all(&k3_final)?;

        // Reopening with max_entries = 1 evicts the older disk entry AND deletes its file on disk.
        let shrunk = BoundedEvalCacheStore::open_disk_with_limits(
            temp_dir.path().to_path_buf(),
            1,
            1024,
            2048,
        )?;
        assert_eq!(shrunk.len(), 1);
        let remaining_json_files: Vec<_> = fs::read_dir(&domain_dir)?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
            .collect();
        assert_eq!(remaining_json_files.len(), 1);

        // Misnamed disk file (`<k3>.json` containing key `<k2>`) fails closed on reopen.
        let misnamed_dir = tempfile::tempdir()?;
        let mut misnamed_store =
            BoundedEvalCacheStore::open_disk(misnamed_dir.path().to_path_buf())?;
        misnamed_store.put_json_bytes(
            EvalCacheDomain::OnixosNickelEvalV1,
            k2.clone(),
            br#"{"ok":true}"#.to_vec(),
        )?;
        let src = disk_entry_path(
            misnamed_dir.path(),
            EvalCacheDomain::OnixosNickelEvalV1,
            &k2,
        );
        let dst = disk_entry_path(
            misnamed_dir.path(),
            EvalCacheDomain::OnixosNickelEvalV1,
            &k3,
        );
        fs::rename(&src, &dst)?;
        assert!(matches!(
            BoundedEvalCacheStore::open_disk(misnamed_dir.path().to_path_buf()),
            Err(EvalCacheMeshError::KeyMismatch { .. })
        ));

        // Oversized disk file fails closed via bounded Read::take without unbounded allocation.
        let big_dir = tempfile::tempdir()?;
        let big_domain = big_dir
            .path()
            .join(EvalCacheDomain::OnixosNickelEvalV1.as_str());
        fs::create_dir_all(&big_domain)?;
        let big_file = disk_entry_path(big_dir.path(), EvalCacheDomain::OnixosNickelEvalV1, &k1);
        fs::write(&big_file, vec![b' '; 6000])?;
        assert!(matches!(
            BoundedEvalCacheStore::open_disk_with_limits(
                big_dir.path().to_path_buf(),
                4,
                512,
                1024
            ),
            Err(EvalCacheMeshError::PayloadTooLarge { .. })
        ));

        // Tampered disk file fails closed with DigestMismatch.
        let tamper_dir = tempfile::tempdir()?;
        let mut tamper_store = BoundedEvalCacheStore::open_disk(tamper_dir.path().to_path_buf())?;
        tamper_store.put_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            k3.clone(),
            br#"{"commutes":true,"proof":"z3-verified"}"#.to_vec(),
        )?;
        let entry_path =
            disk_entry_path(tamper_dir.path(), EvalCacheDomain::MantleDrvcsProofV1, &k3);
        let original = fs::read_to_string(&entry_path)?;
        let tampered = original.replace("z3-verified", "forged-proof");
        fs::write(&entry_path, tampered)?;
        assert!(matches!(
            BoundedEvalCacheStore::open_disk(tamper_dir.path().to_path_buf()),
            Err(EvalCacheMeshError::DigestMismatch { .. })
        ));
        Ok(())
    }

    #[derive(Clone, Debug)]
    struct RogueEvalServer {
        response: EvalCacheResponse,
    }

    impl ProtocolHandler for RogueEvalServer {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let _ = read_eval_request(&mut recv).await;
                let _ = write_eval_response(&mut send, &self.response, MAX_EVAL_CACHE_ENTRY_BYTES)
                    .await;
                let _ = send.finish();
                let _ = send.stopped().await;
            }
            Ok(())
        }
    }

    /// Rogue server advertising a 16 MiB payload length then immediately closing the stream
    /// to verify the client does NOT eagerly allocate 16 MiB and fails cleanly on EOF.
    #[derive(Clone, Debug)]
    struct TruncatedHugeLengthServer {
        key_blake3: String,
    }

    impl ProtocolHandler for TruncatedHugeLengthServer {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let _ = read_eval_request(&mut recv).await;
                let header = WireResponseHeader::Hit {
                    key_blake3: self.key_blake3.clone(),
                    payload_blake3: self.key_blake3.clone(),
                };
                if let Ok(header_bytes) = serde_json::to_vec(&header)
                    && let Ok(header_len) = u32::try_from(header_bytes.len())
                {
                    let _ = send.write_all(&header_len.to_be_bytes()).await;
                    let _ = send.write_all(&header_bytes).await;
                    let fake_len = u32::try_from(MAX_EVAL_CACHE_ENTRY_BYTES).unwrap_or(u32::MAX);
                    let _ = send.write_all(&fake_len.to_be_bytes()).await;
                    let _ = send.finish();
                    let _ = send.stopped().await;
                }
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn loopback_eval_cache_hits_misses_allowlist_slowloris_and_corrupt_rejection()
    -> Result<(), EvalCacheMeshError> {
        let key_a = SecretKey::generate();
        let key_b = SecretKey::generate();
        let key_c = SecretKey::generate();
        let id_a = key_a.public();
        let id_b = key_b.public();
        let id_c = key_c.public();

        let fleet_policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a, id_b])?;
        let peer_c_policy = StoreMeshPeerPolicy::from_endpoint_ids([id_a, id_b, id_c])?;

        let mut cfg_a = EvalCacheMeshConfig::loopback();
        cfg_a.rpc_timeout = Duration::from_secs(2);
        cfg_a.max_concurrent_streams = 1;

        let node_a = EvalCacheMeshNode::bind_with_store(
            key_a,
            cfg_a,
            fleet_policy.clone(),
            BoundedEvalCacheStore::new(),
        )
        .await?;
        let node_b = EvalCacheMeshNode::bind_with_store(
            key_b,
            EvalCacheMeshConfig::loopback(),
            fleet_policy,
            BoundedEvalCacheStore::new(),
        )
        .await?;
        let node_c = EvalCacheMeshNode::bind_with_store(
            key_c,
            EvalCacheMeshConfig::loopback(),
            peer_c_policy,
            BoundedEvalCacheStore::new(),
        )
        .await?;

        // Peer A publishes a Nickel eval JSON and a Mantle Drvcs commutativity proof JSON.
        let eval_key = key_hex(b"onixos:aspen3:rev-42");
        let eval_json = br#"{"schema":"onixos-eval-cache-v1","host":"aspen3","drv":"/nix/store/0123456789abcdef0123456789abcdef-system.drv"}"#.to_vec();
        let published_eval = node_a.publish_json_bytes(
            EvalCacheDomain::OnixosNickelEvalV1,
            eval_key.clone(),
            eval_json.clone(),
        )?;

        let proof_key = key_hex(b"mantle:drvcs:pair-a-b");
        let proof_json = br#"{"schema":"mantle-drvcs-commutativity-proof-v1","commutes":true,"witness":"blake3-ok"}"#.to_vec();
        let published_proof = node_a.publish_json_bytes(
            EvalCacheDomain::MantleDrvcsProofV1,
            proof_key.clone(),
            proof_json.clone(),
        )?;

        // Peer B fetches both over live QUIC -> verified hits + admitted into Peer B's local cache!
        let eval_hit = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::OnixosNickelEvalV1,
                &eval_key,
                1024 * 1024,
            )
            .await?;
        assert_eq!(
            eval_hit,
            EvalCacheLookupOutcome::Hit(published_eval.clone())
        );

        let proof_hit = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::MantleDrvcsProofV1,
                &proof_key,
                1024 * 1024,
            )
            .await?;
        assert_eq!(
            proof_hit,
            EvalCacheLookupOutcome::Hit(published_proof.clone())
        );

        // Confirm Peer B admitted both entries into its local cache.
        {
            let guard = node_b
                .store()
                .read()
                .map_err(|_| EvalCacheMeshError::ProtocolError {
                    detail: "lock poisoned".to_owned(),
                })?;
            assert_eq!(
                guard.peek(EvalCacheDomain::OnixosNickelEvalV1, &eval_key)?,
                Some(published_eval.clone())
            );
            assert_eq!(
                guard.peek(EvalCacheDomain::MantleDrvcsProofV1, &proof_key)?,
                Some(published_proof)
            );
        }

        // Slowloris regression test: with max_concurrent_streams = 1 and rpc_timeout = 2s,
        // Peer B opens a bi-stream, sends a valid request, and stalls without reading.
        // Peer A must time out `send.stopped().await`, release the permit, and serve the next query!
        let slow_conn = node_b
            .endpoint()
            .connect(node_a.endpoint_addr(), EVAL_CACHE_ALPN)
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
        let (mut slow_send, _slow_recv_held_unpolled) =
            slow_conn
                .open_bi()
                .await
                .map_err(|err| EvalCacheMeshError::Transport {
                    detail: err.to_string(),
                })?;
        write_eval_request(
            &mut slow_send,
            &EvalCacheRequest::Get {
                domain: EvalCacheDomain::OnixosNickelEvalV1,
                key_blake3: eval_key.clone(),
            },
        )
        .await?;
        slow_send
            .finish()
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let recovered = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::OnixosNickelEvalV1,
                &eval_key,
                1024 * 1024,
            )
            .await?;
        assert_eq!(recovered, EvalCacheLookupOutcome::Hit(published_eval));

        // Cache miss returns Miss cleanly (both missing key and cross-domain lookup).
        let miss_key = key_hex(b"missing-entry");
        let miss = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::OnixosNickelEvalV1,
                &miss_key,
                1024 * 1024,
            )
            .await?;
        assert_eq!(miss, EvalCacheLookupOutcome::Miss);

        let wrong_domain_miss = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::MantleDrvcsProofV1,
                &eval_key,
                1024 * 1024,
            )
            .await?;
        assert_eq!(wrong_domain_miss, EvalCacheLookupOutcome::Miss);

        // Unallowlisted Peer C is immediately closed (without waiting for any bi-stream!).
        let c_idle_conn = node_c
            .endpoint()
            .connect(node_a.endpoint_addr(), EVAL_CACHE_ALPN)
            .await;
        if let Ok(conn) = c_idle_conn {
            // Peer A must close the idle unallowlisted connection immediately (< 1s).
            let closed = timeout(Duration::from_secs(1), conn.closed()).await;
            assert!(closed.is_ok());
        }

        let c_res = node_c
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::OnixosNickelEvalV1,
                &eval_key,
                1024 * 1024,
            )
            .await;
        assert!(matches!(
            c_res,
            Err(EvalCacheMeshError::RemoteDenied { .. } | EvalCacheMeshError::Transport { .. })
        ));

        // Oversized hit fails closed.
        let tiny_limit = node_b
            .fetch_from_peer(
                &node_a.endpoint_addr(),
                EvalCacheDomain::OnixosNickelEvalV1,
                &eval_key,
                16,
            )
            .await;
        assert!(matches!(
            tiny_limit,
            Err(EvalCacheMeshError::PayloadTooLarge { .. })
        ));

        // Corrupt BLAKE3 digest from a rogue peer fails closed and is NOT admitted into local cache.
        let bad_digest_key = key_hex(b"corrupt-digest");
        let rogue_digest_err = run_against_rogue_server(
            &bad_digest_key,
            EvalCacheResponse::Hit {
                key_blake3: bad_digest_key.clone(),
                payload_blake3: key_hex(b"wrong-hash"),
                json_bytes: br#"{"tampered":true}"#.to_vec(),
            },
        )
        .await;
        assert!(matches!(
            rogue_digest_err,
            Err(EvalCacheMeshError::DigestMismatch { .. })
        ));

        // Corrupt non-JSON payload with a matching BLAKE3 digest STILL fails closed!
        let bad_json_key = key_hex(b"corrupt-json");
        let corrupt_bytes = b"<<<not-valid-json>>>".to_vec();
        let corrupt_hash = blake3_hash_hex(&corrupt_bytes);
        let rogue_json_err = run_against_rogue_server(
            &bad_json_key,
            EvalCacheResponse::Hit {
                key_blake3: bad_json_key.clone(),
                payload_blake3: corrupt_hash,
                json_bytes: corrupt_bytes,
            },
        )
        .await;
        assert!(matches!(
            rogue_json_err,
            Err(EvalCacheMeshError::InvalidJsonPayload { .. })
        ));

        // Wrong key_blake3 in response fails closed.
        let req_key = key_hex(b"requested-key");
        let other_key = key_hex(b"different-key");
        let ok_bytes = br#"{"ok":true}"#.to_vec();
        let rogue_key_err = run_against_rogue_server(
            &req_key,
            EvalCacheResponse::Hit {
                key_blake3: other_key,
                payload_blake3: blake3_hash_hex(&ok_bytes),
                json_bytes: ok_bytes,
            },
        )
        .await;
        assert!(matches!(
            rogue_key_err,
            Err(EvalCacheMeshError::KeyMismatch { .. })
        ));

        // Truncated stream claiming 16 MiB payload fails cleanly on EOF without eager 16 MiB alloc.
        let huge_key = key_hex(b"truncated-16mib");
        let rogue_key = SecretKey::generate();
        let rogue_id = rogue_key.public();
        let rogue_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .secret_key(rogue_key)
            .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?
            .bind()
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
        wait_for_endpoint_addrs(&rogue_ep).await?;
        let rogue_addr = rogue_ep.addr();
        let rogue_router = Router::builder(rogue_ep)
            .accept(
                EVAL_CACHE_ALPN,
                TruncatedHugeLengthServer {
                    key_blake3: huge_key.clone(),
                },
            )
            .spawn();
        let client_vs_truncated = EvalCacheMeshNode::bind(
            EvalCacheMeshConfig::loopback(),
            StoreMeshPeerPolicy::from_endpoint_ids([rogue_id])?,
        )
        .await?;
        let truncated_res = client_vs_truncated
            .fetch_from_peer(
                &rogue_addr,
                EvalCacheDomain::OnixosNickelEvalV1,
                &huge_key,
                MAX_EVAL_CACHE_ENTRY_BYTES,
            )
            .await;
        assert!(matches!(
            truncated_res,
            Err(EvalCacheMeshError::Transport { .. })
        ));
        let _ = rogue_router.shutdown().await;
        client_vs_truncated.shutdown().await?;

        node_c.shutdown().await?;
        node_b.shutdown().await?;
        node_a.shutdown().await?;
        Ok(())
    }

    async fn run_against_rogue_server(
        requested_key: &str,
        forged_response: EvalCacheResponse,
    ) -> Result<EvalCacheLookupOutcome, EvalCacheMeshError> {
        let rogue_key = SecretKey::generate();
        let rogue_id = rogue_key.public();
        let rogue_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .secret_key(rogue_key)
            .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?
            .bind()
            .await
            .map_err(|err| EvalCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
        wait_for_endpoint_addrs(&rogue_ep).await?;
        let rogue_addr = rogue_ep.addr();
        let rogue_router = Router::builder(rogue_ep)
            .accept(
                EVAL_CACHE_ALPN,
                RogueEvalServer {
                    response: forged_response,
                },
            )
            .spawn();

        let client_node = EvalCacheMeshNode::bind(
            EvalCacheMeshConfig::loopback(),
            StoreMeshPeerPolicy::from_endpoint_ids([rogue_id])?,
        )
        .await?;

        let result = client_node
            .fetch_from_peer(
                &rogue_addr,
                EvalCacheDomain::OnixosNickelEvalV1,
                requested_key,
                1024 * 1024,
            )
            .await;

        // Verify nothing was admitted into local cache on failure.
        if result.is_err()
            && let Ok(guard) = client_node.store().read()
        {
            assert!(guard.is_empty());
        }

        let _ = rogue_router.shutdown().await;
        client_node.shutdown().await?;
        result
    }
}
