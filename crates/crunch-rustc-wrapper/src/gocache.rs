#![forbid(unsafe_code)]
//! Imperative shell for Go 1.24+ `GOCACHEPROG` JSON-lines compile caching.
//!
//! Pure wire types, bounded decoding, streaming base64/SHA-256 verification,
//! and canonical Mantle key helpers live in
//! [`crunch_rust_cache_core::gocache`]. This module owns pluggable storage
//! backends ([`GoCacheBackend`], [`DiskGoCacheBackend`],
//! [`FailOpenGoCacheBackend`]) and the bounded stdin/stdout session loop
//! ([`run_gocache_prog_session`]).

use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::gocache::GOCACHEPROG_HANDSHAKE_JSON;
use crunch_rust_cache_core::gocache::GoCacheCoreError;
use crunch_rust_cache_core::gocache::JsonBase64BodyDecoder;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_BODY_BYTES;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_ID_BYTES;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_LINE_BYTES;
use crunch_rust_cache_core::gocache::ProgCommand;
use crunch_rust_cache_core::gocache::ProgRequest;
use crunch_rust_cache_core::gocache::ProgResponse;
use crunch_rust_cache_core::gocache::Sha256Hasher;
use crunch_rust_cache_core::gocache::compute_output_blake3_hex;
use crunch_rust_cache_core::gocache::compute_output_sha256;
use crunch_rust_cache_core::gocache::decode_go_body_b64;
use crunch_rust_cache_core::gocache::decode_go_id_b64;
use crunch_rust_cache_core::gocache::encode_go_id_b64;
use crunch_rust_cache_core::gocache::is_valid_blake3_hex;
use crunch_rust_cache_core::gocache::max_body_json_line_bytes;
use crunch_rust_cache_core::gocache::parse_prog_request_line;
use crunch_rust_cache_core::gocache::render_prog_response_line;
use crunch_rust_cache_core::gocache::unix_secs_to_rfc3339;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;
use tempfile::NamedTempFile;

/// File permission mode applied to persisted cache objects and action metadata.
#[cfg(unix)]
const CACHE_FILE_MODE: u32 = 0o600;

/// Directory permission mode applied to created cache directories.
#[cfg(unix)]
const CACHE_DIR_MODE: u32 = 0o700;

/// Expected byte length of a Go 1.24 SHA-256 `OutputID`.
const SHA256_OUTPUT_ID_BYTES: usize = 32;

/// Maximum serialized byte size of an action metadata JSON file on disk (64 KiB).
const MAX_ACTION_METADATA_BYTES: u64 = 64 * 1024;

/// Streaming I/O buffer size used for hashing, decoding, and file copies (64 KiB).
const STREAM_IO_BUFFER_BYTES: usize = 64 * 1024;

/// Error returned by `GOCACHEPROG` backends or session framing.
#[derive(Debug)]
pub enum GoCacheError {
    /// Wire-protocol or pure validation error from `crunch-rust-cache-core`.
    Core(GoCacheCoreError),
    /// Bounded framing, size-cap, or directory ownership boundary violation.
    Bound(String),
    /// Filesystem or stdio I/O failure.
    Io { context: String, source: std::io::Error },
    /// JSON serialization or deserialization failure.
    Json { context: String, source: serde_json::Error },
    /// Upstream/daemon transport or service failure.
    Backend(String),
    /// On-disk metadata or artifact failed integrity/BLAKE3/SHA-256 verification.
    CorruptEntry(String),
}

impl fmt::Display for GoCacheError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(err) => write!(formatter, "{err}"),
            Self::Bound(msg) | Self::Backend(msg) | Self::CorruptEntry(msg) => formatter.write_str(msg),
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Json { context, source } => write!(formatter, "{context}: {source}"),
        }
    }
}

impl std::error::Error for GoCacheError {}

impl From<GoCacheCoreError> for GoCacheError {
    fn from(err: GoCacheCoreError) -> Self {
        Self::Core(err)
    }
}

/// Verified action-to-output mapping returned by [`GoCacheBackend::get_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoCacheActionEntry {
    pub output_id: Vec<u8>,
    pub size: u64,
    pub blake3_hex: String,
    pub time_rfc3339: String,
}

/// Verified on-disk output artifact returned by [`GoCacheBackend::get_output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoCacheOutputEntry {
    pub disk_path: PathBuf,
    pub size: u64,
    pub blake3_hex: String,
}

/// Complete cache hit or stored artifact description carrying the materialized
/// `DiskPath` returned to `go`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoCacheHit {
    pub output_id: Vec<u8>,
    pub size: u64,
    pub time_rfc3339: String,
    pub disk_path: PathBuf,
}

/// Stream-decoded output payload staged into a private `0o600` temporary file
/// with precomputed `size`, `blake3_hex`, and `sha256` digests.
///
/// Keeps peak heap usage under 1 MiB even for 512 MiB `put` requests.
#[derive(Debug)]
pub struct StagedGoCacheBody {
    temp: NamedTempFile,
    size: u64,
    blake3_hex: String,
    sha256: [u8; 32],
}

impl StagedGoCacheBody {
    /// Path to the staged `0o600` temporary file on disk.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.temp.path()
    }

    /// Exact decoded byte length of the staged payload.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Lowercase hexadecimal BLAKE3 digest computed while streaming the body.
    #[must_use]
    pub fn blake3_hex(&self) -> &str {
        &self.blake3_hex
    }

    /// 32-byte SHA-256 digest computed while streaming the body.
    #[must_use]
    pub const fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
}

/// Pluggable storage backend for `GOCACHEPROG`.
///
/// Allows the same JSON-lines session loop to run against local sharded disk
/// storage ([`DiskGoCacheBackend`]), `mantle-rust-cache-daemon` over UDS, or
/// remote UCAN/quorum caches wrapped in [`FailOpenGoCacheBackend`].
pub trait GoCacheBackend {
    /// Looks up cached action metadata for `action_id`.
    ///
    /// Returns `Ok(None)` on a clean miss, or `Err(GoCacheError::CorruptEntry(_))`
    /// when a stored record fails validation/integrity checks.
    fn get_action(&self, action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError>;

    /// Verifies and locates the cached output artifact for `output_id` on disk.
    ///
    /// Implementations must verify that the artifact matches `expected_size`
    /// and `expected_blake3_hex`, returning `Err(GoCacheError::CorruptEntry(_))`
    /// if the bytes on disk are corrupted or tampered with.
    fn get_output(
        &self,
        output_id: &[u8],
        expected_size: u64,
        expected_blake3_hex: &str,
    ) -> Result<Option<GoCacheOutputEntry>, GoCacheError>;

    /// Persists an output artifact and its action mapping atomically and returns
    /// the materialized `DiskPath` for `go` to read.
    fn put_action_and_output(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError>;

    /// Optional staging directory on the same filesystem as final output
    /// storage so streaming `put` sessions can publish via zero-copy
    /// write-once `hard_link`.
    fn staging_dir(&self, _output_id: &[u8]) -> Result<Option<PathBuf>, GoCacheError> {
        Ok(None)
    }

    /// Publishes an output artifact from a pre-staged temporary file without
    /// loading the entire payload into RAM.
    ///
    /// The default implementation reads the staged file into memory (bounded by
    /// [`MAX_GOCACHE_BODY_BYTES`]) and delegates to [`Self::put_action_and_output`].
    fn put_action_and_output_staged(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        staged: &StagedGoCacheBody,
    ) -> Result<GoCacheHit, GoCacheError> {
        if staged.size() > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::Bound(format!("gocache body exceeds max {} bytes", MAX_GOCACHE_BODY_BYTES)));
        }
        let file = File::open(staged.path()).map_err(|source| GoCacheError::Io {
            context: "open-staged-gocache-body".to_string(),
            source,
        })?;
        let mut bytes = Vec::with_capacity(staged.size() as usize);
        file.take(MAX_GOCACHE_BODY_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| GoCacheError::Io {
                context: "read-staged-gocache-body".to_string(),
                source,
            })?;
        if bytes.len() as u64 != staged.size() {
            return Err(GoCacheError::CorruptEntry(format!(
                "staged gocache body size mismatch: expected {}, got {}",
                staged.size(),
                bytes.len()
            )));
        }
        self.put_action_and_output(action_id, output_id, &bytes)
    }
}

/// On-disk JSON metadata record stored under `<disk_dir>/a/<shard>/<hex>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionMetadataRecord {
    output_id: String,
    size: u64,
    blake3: String,
    time_rfc3339: String,
}

/// Local sharded filesystem [`GoCacheBackend`] with private directory ownership
/// verification, `O_NOFOLLOW` leaf opens, write-once `DiskPath` immutability,
/// optional strict `OutputID == sha256(body)` verification, and BLAKE3
/// integrity verification on read.
///
/// Layout inside `disk_dir`:
/// - `a/<hex[0..2]>/<hex>.json` — action metadata JSON (`output_id`, `size`, `blake3`,
///   `time_rfc3339`)
/// - `o/<hex[0..2]>/<hex>` — raw output object bytes (write-once immutable)
#[derive(Debug, Clone)]
pub struct DiskGoCacheBackend {
    disk_dir: PathBuf,
    strict_sha256_output_id: bool,
}

impl DiskGoCacheBackend {
    /// Creates a new local disk backend rooted at `disk_dir`.
    ///
    /// Strict `OutputID == sha256(body)` verification for 32-byte Go 1.24
    /// `OutputID`s is enabled by default.
    #[must_use]
    pub fn new(disk_dir: impl Into<PathBuf>) -> Self {
        Self {
            disk_dir: disk_dir.into(),
            strict_sha256_output_id: true,
        }
    }

    /// Configures whether 32-byte `OutputID`s must match `sha256(body)` on
    /// `put` (Go 1.24's invariant).
    #[must_use]
    pub const fn with_strict_sha256_output_id(mut self, strict: bool) -> Self {
        self.strict_sha256_output_id = strict;
        self
    }

    /// Returns whether strict 32-byte `OutputID == sha256(body)` verification
    /// is enabled.
    #[must_use]
    pub const fn strict_sha256_output_id(&self) -> bool {
        self.strict_sha256_output_id
    }

    /// Returns the configured root directory.
    #[must_use]
    pub fn disk_dir(&self) -> &Path {
        &self.disk_dir
    }

    /// Computes the sharded action metadata path `a/<shard>/<hex>.json`.
    pub fn action_path(&self, action_id: &[u8]) -> Result<PathBuf, GoCacheError> {
        validate_raw_id(action_id)?;
        let hex = HEXLOWER.encode(action_id);
        Ok(self.disk_dir.join("a").join(&hex[..2]).join(format!("{hex}.json")))
    }

    /// Computes the sharded output object path `o/<shard>/<hex>`.
    pub fn output_path(&self, output_id: &[u8]) -> Result<PathBuf, GoCacheError> {
        validate_raw_id(output_id)?;
        let hex = HEXLOWER.encode(output_id);
        Ok(self.disk_dir.join("o").join(&hex[..2]).join(hex))
    }

    fn verify_output_id_sha256(&self, output_id: &[u8], actual_sha256: &[u8; 32]) -> Result<(), GoCacheError> {
        if self.strict_sha256_output_id
            && output_id.len() == SHA256_OUTPUT_ID_BYTES
            && actual_sha256.as_slice() != output_id
        {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache OutputID {} does not match sha256(body) {}",
                HEXLOWER.encode(output_id),
                HEXLOWER.encode(actual_sha256),
            )));
        }
        Ok(())
    }
}

impl GoCacheBackend for DiskGoCacheBackend {
    fn get_action(&self, action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError> {
        validate_raw_id(action_id)?;
        let hex = HEXLOWER.encode(action_id);
        if !verify_existing_private_cache_subdir(&self.disk_dir, &["a", &hex[..2]])? {
            return Ok(None);
        }
        let path = self.disk_dir.join("a").join(&hex[..2]).join(format!("{hex}.json"));
        let Some((file, meta)) = open_verified_regular_file(&path, "open-gocache-action")? else {
            return Ok(None);
        };
        if meta.len() > MAX_ACTION_METADATA_BYTES {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache action metadata exceeds {} bytes",
                MAX_ACTION_METADATA_BYTES
            )));
        }
        let mut raw = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_ACTION_METADATA_BYTES + 1).read_to_end(&mut raw).map_err(|source| GoCacheError::Io {
            context: "read-gocache-action".to_string(),
            source,
        })?;
        if raw.len() as u64 > MAX_ACTION_METADATA_BYTES {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache action metadata grew beyond {} bytes",
                MAX_ACTION_METADATA_BYTES
            )));
        }
        let record: ActionMetadataRecord = serde_json::from_slice(&raw)
            .map_err(|err| GoCacheError::CorruptEntry(format!("corrupt gocache action metadata json: {err}")))?;
        let output_id = decode_go_id_b64(&record.output_id)
            .map_err(|err| GoCacheError::CorruptEntry(format!("corrupt gocache action output_id: {err}")))?;
        if !is_valid_blake3_hex(&record.blake3) {
            return Err(GoCacheError::CorruptEntry("corrupt gocache action blake3 digest".to_string()));
        }
        if record.size > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::CorruptEntry("corrupt gocache action size exceeds limit".to_string()));
        }
        Ok(Some(GoCacheActionEntry {
            output_id,
            size: record.size,
            blake3_hex: record.blake3,
            time_rfc3339: record.time_rfc3339,
        }))
    }

    fn get_output(
        &self,
        output_id: &[u8],
        expected_size: u64,
        expected_blake3_hex: &str,
    ) -> Result<Option<GoCacheOutputEntry>, GoCacheError> {
        if !is_valid_blake3_hex(expected_blake3_hex) {
            return Err(GoCacheError::CorruptEntry("invalid expected blake3 digest".to_string()));
        }
        validate_raw_id(output_id)?;
        let hex = HEXLOWER.encode(output_id);
        if !verify_existing_private_cache_subdir(&self.disk_dir, &["o", &hex[..2]])? {
            return Ok(None);
        }
        let path = self.disk_dir.join("o").join(&hex[..2]).join(&hex);
        let Some((file, meta)) = open_verified_regular_file(&path, "open-gocache-output")? else {
            return Ok(None);
        };
        if meta.len() > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::CorruptEntry("gocache output file exceeds max body bytes".to_string()));
        }
        if meta.len() != expected_size {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache output size mismatch: expected {expected_size}, got {}",
                meta.len()
            )));
        }
        let (actual_size, actual_blake3) = hash_open_file_blake3_bounded(file, expected_size)?;
        if actual_size != expected_size {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache output read size mismatch: expected {expected_size}, got {actual_size}"
            )));
        }
        if actual_blake3 != expected_blake3_hex {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache output blake3 mismatch: expected {expected_blake3_hex}, got {actual_blake3}"
            )));
        }
        Ok(Some(GoCacheOutputEntry {
            disk_path: path,
            size: actual_size,
            blake3_hex: actual_blake3,
        }))
    }

    fn staging_dir(&self, output_id: &[u8]) -> Result<Option<PathBuf>, GoCacheError> {
        validate_raw_id(output_id)?;
        let hex = HEXLOWER.encode(output_id);
        let dir = ensure_private_cache_subdir(&self.disk_dir, &["o", &hex[..2]])?;
        Ok(Some(dir))
    }

    fn put_action_and_output_staged(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        staged: &StagedGoCacheBody,
    ) -> Result<GoCacheHit, GoCacheError> {
        validate_raw_id(action_id)?;
        validate_raw_id(output_id)?;
        if staged.size() > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::Bound(format!("gocache body exceeds max {} bytes", MAX_GOCACHE_BODY_BYTES)));
        }
        self.verify_output_id_sha256(output_id, staged.sha256())?;

        let output_hex = HEXLOWER.encode(output_id);
        let action_hex = HEXLOWER.encode(action_id);
        let output_shard_dir = ensure_private_cache_subdir(&self.disk_dir, &["o", &output_hex[..2]])?;
        let output_path = output_shard_dir.join(&output_hex);

        // Publish output payload first so an action entry never points to a missing object.
        publish_output_write_once_from_staged(&output_path, staged)?;

        let action_shard_dir = ensure_private_cache_subdir(&self.disk_dir, &["a", &action_hex[..2]])?;
        let action_path = action_shard_dir.join(format!("{action_hex}.json"));
        let time_rfc3339 = write_action_metadata(&action_path, output_id, staged.size(), staged.blake3_hex())?;

        Ok(GoCacheHit {
            output_id: output_id.to_vec(),
            size: staged.size(),
            time_rfc3339,
            disk_path: output_path,
        })
    }

    fn put_action_and_output(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError> {
        validate_raw_id(action_id)?;
        validate_raw_id(output_id)?;
        if body.len() > MAX_GOCACHE_BODY_BYTES {
            return Err(GoCacheError::Bound(format!("gocache body exceeds max {} bytes", MAX_GOCACHE_BODY_BYTES)));
        }
        let sha256 = compute_output_sha256(body);
        self.verify_output_id_sha256(output_id, &sha256)?;
        let blake3_hex = compute_output_blake3_hex(body);

        let output_hex = HEXLOWER.encode(output_id);
        let action_hex = HEXLOWER.encode(action_id);
        let output_shard_dir = ensure_private_cache_subdir(&self.disk_dir, &["o", &output_hex[..2]])?;
        let output_path = output_shard_dir.join(&output_hex);

        // Publish output payload first so an action entry never points to a missing object.
        publish_output_write_once_from_bytes(&output_path, body, &blake3_hex)?;

        let action_shard_dir = ensure_private_cache_subdir(&self.disk_dir, &["a", &action_hex[..2]])?;
        let action_path = action_shard_dir.join(format!("{action_hex}.json"));
        let size = body.len() as u64;
        let time_rfc3339 = write_action_metadata(&action_path, output_id, size, &blake3_hex)?;

        Ok(GoCacheHit {
            output_id: output_id.to_vec(),
            size,
            time_rfc3339,
            disk_path: output_path,
        })
    }
}

/// Fail-open [`GoCacheBackend`] wrapper around an upstream/daemon backend.
///
/// If the upstream backend returns a transport or service error:
/// - `get_action` and `get_output` fall back to reading [`Self::local_fallback`] so entries written
///   during an outage hit on subsequent reads (preserving Go `prog.go` read-after-write semantics),
///   only returning a clean miss (`Ok(None)`) when absent from both upstream and local fallback,
/// - `put_action_and_output` and `put_action_and_output_staged` write the artifact to
///   [`Self::local_fallback`] so `go build` still receives a valid `DiskPath` and never crashes
///   when the cache daemon is down.
///
/// Corrupt-entry errors are preserved so the session can record
/// `corrupt_misses` while still returning `Miss: true` to `go`.
#[derive(Debug)]
pub struct FailOpenGoCacheBackend<B> {
    upstream: B,
    local_fallback: DiskGoCacheBackend,
    upstream_errors: AtomicU64,
}

impl<B> FailOpenGoCacheBackend<B> {
    /// Creates a fail-open wrapper using `upstream` and `local_fallback`.
    #[must_use]
    pub fn new(upstream: B, local_fallback: DiskGoCacheBackend) -> Self {
        Self {
            upstream,
            local_fallback,
            upstream_errors: AtomicU64::new(0),
        }
    }

    /// Creates a fail-open wrapper using `upstream` and a local fallback
    /// directory for `DiskPath` writes.
    #[must_use]
    pub fn with_fallback_dir(upstream: B, fallback_dir: impl Into<PathBuf>) -> Self {
        Self::new(upstream, DiskGoCacheBackend::new(fallback_dir))
    }

    /// Returns the number of upstream backend errors suppressed via fail-open.
    #[must_use]
    pub fn upstream_error_count(&self) -> u64 {
        self.upstream_errors.load(Ordering::Relaxed)
    }

    /// Returns a reference to the wrapped upstream backend.
    #[must_use]
    pub fn upstream(&self) -> &B {
        &self.upstream
    }

    /// Returns a reference to the local fallback disk backend.
    #[must_use]
    pub fn local_fallback(&self) -> &DiskGoCacheBackend {
        &self.local_fallback
    }
}

impl<B: GoCacheBackend> GoCacheBackend for FailOpenGoCacheBackend<B> {
    fn get_action(&self, action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError> {
        match self.upstream.get_action(action_id) {
            Ok(Some(entry)) => Ok(Some(entry)),
            Ok(None) => match self.local_fallback.get_action(action_id) {
                Ok(entry) => Ok(entry),
                Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
                Err(_) => Ok(None),
            },
            Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                match self.local_fallback.get_action(action_id) {
                    Ok(entry) => Ok(entry),
                    Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
                    Err(_) => Ok(None),
                }
            }
        }
    }

    fn get_output(
        &self,
        output_id: &[u8],
        expected_size: u64,
        expected_blake3_hex: &str,
    ) -> Result<Option<GoCacheOutputEntry>, GoCacheError> {
        match self.upstream.get_output(output_id, expected_size, expected_blake3_hex) {
            Ok(Some(entry)) => Ok(Some(entry)),
            Ok(None) => match self.local_fallback.get_output(output_id, expected_size, expected_blake3_hex) {
                Ok(entry) => Ok(entry),
                Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
                Err(_) => Ok(None),
            },
            Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                match self.local_fallback.get_output(output_id, expected_size, expected_blake3_hex) {
                    Ok(entry) => Ok(entry),
                    Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
                    Err(_) => Ok(None),
                }
            }
        }
    }

    fn staging_dir(&self, output_id: &[u8]) -> Result<Option<PathBuf>, GoCacheError> {
        match self.upstream.staging_dir(output_id) {
            Ok(Some(dir)) => Ok(Some(dir)),
            _ => self.local_fallback.staging_dir(output_id),
        }
    }

    fn put_action_and_output_staged(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        staged: &StagedGoCacheBody,
    ) -> Result<GoCacheHit, GoCacheError> {
        match self.upstream.put_action_and_output_staged(action_id, output_id, staged) {
            Ok(hit) => Ok(hit),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                self.local_fallback.put_action_and_output_staged(action_id, output_id, staged)
            }
        }
    }

    fn put_action_and_output(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError> {
        match self.upstream.put_action_and_output(action_id, output_id, body) {
            Ok(hit) => Ok(hit),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                self.local_fallback.put_action_and_output(action_id, output_id, body)
            }
        }
    }
}

/// Bounded framing limits for [`run_gocache_prog_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoCacheSessionConfig {
    /// Maximum byte length of a single JSON request/response header line.
    pub max_line_bytes: usize,
    /// Maximum decoded byte length of a cached object body.
    pub max_body_bytes: usize,
}

impl Default for GoCacheSessionConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_GOCACHE_LINE_BYTES,
            max_body_bytes: MAX_GOCACHE_BODY_BYTES,
        }
    }
}

impl GoCacheSessionConfig {
    fn effective_max_line_bytes(&self) -> usize {
        self.max_line_bytes.clamp(1, MAX_GOCACHE_LINE_BYTES)
    }

    fn effective_max_body_bytes(&self) -> usize {
        self.max_body_bytes.min(MAX_GOCACHE_BODY_BYTES)
    }
}

/// Accounting counters produced when a `GOCACHEPROG` session finishes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoCacheSessionStats {
    pub gets: u64,
    pub hits: u64,
    pub misses: u64,
    pub puts: u64,
    pub put_bytes: u64,
    pub hit_bytes: u64,
    pub corrupt_misses: u64,
}

/// Verifies that `dir` is a real directory (not a symlink), owned by the
/// current user on Unix, and neither group- nor world-writable (`mode & 0o022 == 0`).
pub fn verify_private_dir_ownership(dir: &Path) -> Result<(), GoCacheError> {
    verify_dir_permissions(dir, false)
}

/// Verifies that `dir` is a real directory (not a symlink), owned by the
/// current user on Unix, and strictly `0o700`-private (`mode & 0o077 == 0`).
pub fn verify_strictly_private_dir(dir: &Path) -> Result<(), GoCacheError> {
    verify_dir_permissions(dir, true)
}

fn verify_dir_permissions(dir: &Path, require_0700: bool) -> Result<(), GoCacheError> {
    let meta = fs::symlink_metadata(dir).map_err(|source| GoCacheError::Io {
        context: format!("stat-gocache-dir:{}", dir.display()),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(GoCacheError::Bound(format!("refusing symlink gocache directory: {}", dir.display())));
    }
    if !meta.file_type().is_dir() {
        return Err(GoCacheError::Bound(format!("gocache directory path is not a directory: {}", dir.display())));
    }
    #[cfg(unix)]
    {
        let expected_uid = current_uid()?;
        if meta.uid() != expected_uid {
            return Err(GoCacheError::Bound(format!(
                "gocache directory {} owned by uid {}, expected uid {expected_uid}",
                dir.display(),
                meta.uid()
            )));
        }
        let mode = meta.permissions().mode() & 0o777;
        let forbidden_mask = if require_0700 { 0o077 } else { 0o022 };
        if (mode & forbidden_mask) != 0 {
            return Err(GoCacheError::Bound(format!(
                "gocache directory {} has unsafe permissions {mode:04o}",
                dir.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = require_0700;
    Ok(())
}

/// Runs a complete Go 1.24+ `GOCACHEPROG` JSON-lines session over `reader` and
/// `writer` backed by `backend`.
///
/// Immediately emits and flushes [`GOCACHEPROG_HANDSHAKE_JSON`], then serves
/// `get`, `put`, and `close` commands until `close` or EOF on `reader`.
///
/// Recoverable framing or size errors (`BodyTooLarge`, oversized header lines,
/// malformed JSON) drain to newline, emit a correlated `ProgResponse::error`,
/// and keep the session alive so Go 1.24 never aborts with `base.Fatalf` on an
/// unexpected pre-`close` exit.
pub fn run_gocache_prog_session<R: BufRead, W: Write, B: GoCacheBackend>(
    mut reader: R,
    mut writer: W,
    backend: &B,
    config: &GoCacheSessionConfig,
) -> Result<GoCacheSessionStats, GoCacheError> {
    let max_line_bytes = config.effective_max_line_bytes();
    let max_body_bytes = config.effective_max_body_bytes();

    write_raw_line(&mut writer, GOCACHEPROG_HANDSHAKE_JSON)?;

    let mut stats = GoCacheSessionStats::default();

    loop {
        let line = match read_bounded_header_line(&mut reader, max_line_bytes)? {
            HeaderLine::Eof => break,
            HeaderLine::TooLarge { max } => {
                let response = ProgResponse::error(0, format!("gocache request line exceeded {max} bytes"));
                write_response(&mut writer, &response)?;
                continue;
            }
            HeaderLine::Malformed(reason) => {
                let response = ProgResponse::error(0, reason);
                write_response(&mut writer, &response)?;
                continue;
            }
            HeaderLine::Line(line) => line,
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = match parse_prog_request_line(&line) {
            Ok(req) => req,
            Err(err) => {
                let response = ProgResponse::error(0, err.to_string());
                write_response(&mut writer, &response)?;
                continue;
            }
        };
        match request.parsed_command() {
            Ok(ProgCommand::Get) => {
                let response = handle_get(&request, backend, &mut stats);
                write_response(&mut writer, &response)?;
            }
            Ok(ProgCommand::Put) => {
                let response = handle_put(&request, &mut reader, backend, max_body_bytes, &mut stats)?;
                write_response(&mut writer, &response)?;
            }
            Ok(ProgCommand::Close) => {
                let response = ProgResponse::close_ok(request.id);
                write_response(&mut writer, &response)?;
                break;
            }
            Err(err) => {
                let response = ProgResponse::error(request.id, err.to_string());
                write_response(&mut writer, &response)?;
            }
        }
    }

    writer.flush().map_err(|source| GoCacheError::Io {
        context: "flush-gocache-session".to_string(),
        source,
    })?;
    Ok(stats)
}

fn handle_get<B: GoCacheBackend>(request: &ProgRequest, backend: &B, stats: &mut GoCacheSessionStats) -> ProgResponse {
    let Some(action_id_b64) = request.action_id.as_deref() else {
        return ProgResponse::error(request.id, GoCacheCoreError::MissingField("ActionID").to_string());
    };
    let action_id = match decode_go_id_b64(action_id_b64) {
        Ok(id) => id,
        Err(err) => return ProgResponse::error(request.id, err.to_string()),
    };

    stats.gets = stats.gets.saturating_add(1);

    let action_entry = match backend.get_action(&action_id) {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            stats.misses = stats.misses.saturating_add(1);
            return ProgResponse::miss(request.id);
        }
        Err(GoCacheError::CorruptEntry(_)) => {
            stats.misses = stats.misses.saturating_add(1);
            stats.corrupt_misses = stats.corrupt_misses.saturating_add(1);
            return ProgResponse::miss(request.id);
        }
        Err(err) => return ProgResponse::error(request.id, err.to_string()),
    };

    let output_entry = match backend.get_output(&action_entry.output_id, action_entry.size, &action_entry.blake3_hex) {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            stats.misses = stats.misses.saturating_add(1);
            return ProgResponse::miss(request.id);
        }
        Err(GoCacheError::CorruptEntry(_)) => {
            stats.misses = stats.misses.saturating_add(1);
            stats.corrupt_misses = stats.corrupt_misses.saturating_add(1);
            return ProgResponse::miss(request.id);
        }
        Err(err) => return ProgResponse::error(request.id, err.to_string()),
    };

    if output_entry.size != action_entry.size || output_entry.blake3_hex != action_entry.blake3_hex {
        stats.misses = stats.misses.saturating_add(1);
        stats.corrupt_misses = stats.corrupt_misses.saturating_add(1);
        return ProgResponse::miss(request.id);
    }

    let output_id_b64 = match encode_go_id_b64(&action_entry.output_id) {
        Ok(b64) => b64,
        Err(_) => {
            stats.misses = stats.misses.saturating_add(1);
            stats.corrupt_misses = stats.corrupt_misses.saturating_add(1);
            return ProgResponse::miss(request.id);
        }
    };
    let Ok(size_i64) = i64::try_from(output_entry.size) else {
        stats.misses = stats.misses.saturating_add(1);
        stats.corrupt_misses = stats.corrupt_misses.saturating_add(1);
        return ProgResponse::miss(request.id);
    };

    stats.hits = stats.hits.saturating_add(1);
    stats.hit_bytes = stats.hit_bytes.saturating_add(output_entry.size);
    ProgResponse::hit(
        request.id,
        output_id_b64,
        size_i64,
        Some(action_entry.time_rfc3339),
        output_entry.disk_path.to_string_lossy().into_owned(),
    )
}

fn handle_put<R: BufRead, B: GoCacheBackend>(
    request: &ProgRequest,
    reader: &mut R,
    backend: &B,
    max_body_bytes: usize,
    stats: &mut GoCacheSessionStats,
) -> Result<ProgResponse, GoCacheError> {
    let parsed_ids = parse_put_ids(request);

    if let Some(inline_b64) = request.body.as_deref() {
        let body = match decode_go_body_b64(inline_b64, request.body_size, max_body_bytes) {
            Ok(bytes) => bytes,
            Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
        };
        let (action_id, output_id) = match parsed_ids {
            Ok(ids) => ids,
            Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
        };
        return match backend.put_action_and_output(&action_id, &output_id, &body) {
            Ok(hit) => {
                stats.puts = stats.puts.saturating_add(1);
                stats.put_bytes = stats.put_bytes.saturating_add(body.len() as u64);
                Ok(ProgResponse::put_ok(request.id, hit.disk_path.to_string_lossy().into_owned()))
            }
            Err(err) => Ok(ProgResponse::error(request.id, err.to_string())),
        };
    }

    match request.validated_body_size(max_body_bytes) {
        Ok(0) => {
            let (action_id, output_id) = match parsed_ids {
                Ok(ids) => ids,
                Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
            };
            match backend.put_action_and_output(&action_id, &output_id, &[]) {
                Ok(hit) => {
                    stats.puts = stats.puts.saturating_add(1);
                    Ok(ProgResponse::put_ok(request.id, hit.disk_path.to_string_lossy().into_owned()))
                }
                Err(err) => Ok(ProgResponse::error(request.id, err.to_string())),
            }
        }
        Ok(expected_size) => {
            let (action_id, output_id) = match parsed_ids {
                Ok(ids) => ids,
                Err(err) => {
                    if !discard_next_non_empty_line(reader)? {
                        return Err(GoCacheError::Core(GoCacheCoreError::MissingField("Body")));
                    }
                    return Ok(ProgResponse::error(request.id, err.to_string()));
                }
            };

            let staging_dir = match backend.staging_dir(&output_id) {
                Ok(dir) => dir,
                Err(err) => {
                    if !discard_next_non_empty_line(reader)? {
                        return Err(GoCacheError::Core(GoCacheCoreError::MissingField("Body")));
                    }
                    return Ok(ProgResponse::error(request.id, err.to_string()));
                }
            };

            let staged = match stream_next_body_line_to_staged_file(
                reader,
                expected_size,
                max_body_bytes,
                staging_dir.as_deref(),
            )? {
                Ok(staged) => staged,
                Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
            };

            match backend.put_action_and_output_staged(&action_id, &output_id, &staged) {
                Ok(hit) => {
                    stats.puts = stats.puts.saturating_add(1);
                    stats.put_bytes = stats.put_bytes.saturating_add(staged.size());
                    Ok(ProgResponse::put_ok(request.id, hit.disk_path.to_string_lossy().into_owned()))
                }
                Err(err) => Ok(ProgResponse::error(request.id, err.to_string())),
            }
        }
        Err(GoCacheCoreError::BodyTooLarge { actual, max }) => {
            // Go 1.24 still writes the second JSON body line whenever BodySize > 0.
            // Drain it in O(1) RAM so the session remains synchronized and alive.
            if !discard_next_non_empty_line(reader)? {
                return Err(GoCacheError::Io {
                    context: "discard-oversized-gocache-body".to_string(),
                    source: std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "unexpected EOF while draining oversized gocache body line",
                    ),
                });
            }
            Ok(ProgResponse::error(request.id, format!("body exceeds max_body_bytes: {actual} bytes (max {max})")))
        }
        Err(err) => Ok(ProgResponse::error(request.id, err.to_string())),
    }
}

fn parse_put_ids(request: &ProgRequest) -> Result<(Vec<u8>, Vec<u8>), GoCacheCoreError> {
    let action_id_b64 = request.action_id.as_deref().ok_or(GoCacheCoreError::MissingField("ActionID"))?;
    let action_id = decode_go_id_b64(action_id_b64)?;
    let output_id_b64 = request.output_id.as_deref().ok_or(GoCacheCoreError::MissingField("OutputID"))?;
    let output_id = decode_go_id_b64(output_id_b64)?;
    Ok((action_id, output_id))
}

enum HeaderLine {
    Eof,
    Line(String),
    TooLarge { max: usize },
    Malformed(String),
}

fn read_bounded_header_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<HeaderLine, GoCacheError> {
    let mut raw = Vec::new();
    let mut saw_any = false;

    loop {
        let chunk = reader.fill_buf().map_err(|source| GoCacheError::Io {
            context: "read-gocache-line".to_string(),
            source,
        })?;
        if chunk.is_empty() {
            if !saw_any {
                return Ok(HeaderLine::Eof);
            }
            break;
        }
        saw_any = true;
        if let Some(newline_pos) = chunk.iter().position(|&byte| byte == b'\n') {
            let payload_len = raw.len().saturating_add(newline_pos);
            if payload_len > max_bytes {
                reader.consume(newline_pos + 1);
                return Ok(HeaderLine::TooLarge { max: max_bytes });
            }
            raw.extend_from_slice(&chunk[..newline_pos]);
            reader.consume(newline_pos + 1);
            break;
        }
        let next_len = raw.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            let consumed = chunk.len();
            reader.consume(consumed);
            discard_rest_of_line(reader)?;
            return Ok(HeaderLine::TooLarge { max: max_bytes });
        }
        raw.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }

    if raw.last() == Some(&b'\r') {
        raw.pop();
    }
    match String::from_utf8(raw) {
        Ok(line) => Ok(HeaderLine::Line(line)),
        Err(err) => Ok(HeaderLine::Malformed(format!("invalid gocache utf-8: {err}"))),
    }
}

/// Discards bytes from `reader` in O(1) RAM until `\n` is consumed or EOF.
/// Returns `Ok(true)` if `\n` was consumed, or `Ok(false)` on EOF before `\n`.
fn discard_rest_of_line<R: BufRead>(reader: &mut R) -> Result<bool, GoCacheError> {
    loop {
        let chunk = reader.fill_buf().map_err(|source| GoCacheError::Io {
            context: "discard-gocache-line".to_string(),
            source,
        })?;
        if chunk.is_empty() {
            return Ok(false);
        }
        if let Some(newline_pos) = chunk.iter().position(|&byte| byte == b'\n') {
            reader.consume(newline_pos + 1);
            return Ok(true);
        }
        let consumed = chunk.len();
        reader.consume(consumed);
    }
}

/// Skips any blank lines and discards the next non-empty line in O(1) RAM up
/// through its terminating `\n`. Returns `Ok(true)` when a full line ending in
/// `\n` was drained, or `Ok(false)` when EOF occurred before `\n`.
fn discard_next_non_empty_line<R: BufRead>(reader: &mut R) -> Result<bool, GoCacheError> {
    let mut saw_non_ws = false;
    loop {
        let chunk = reader.fill_buf().map_err(|source| GoCacheError::Io {
            context: "discard-gocache-body".to_string(),
            source,
        })?;
        if chunk.is_empty() {
            return Ok(false);
        }
        if !saw_non_ws {
            if let Some(pos) = chunk.iter().position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
                reader.consume(pos);
                saw_non_ws = true;
            } else {
                let consumed = chunk.len();
                reader.consume(consumed);
            }
            continue;
        }
        if let Some(newline_pos) = chunk.iter().position(|&byte| byte == b'\n') {
            reader.consume(newline_pos + 1);
            return Ok(true);
        }
        let consumed = chunk.len();
        reader.consume(consumed);
    }
}

/// Streams the second JSON-quoted base64 body line directly into a private
/// `0o600` temporary file while simultaneously computing BLAKE3 and SHA-256.
///
/// Outer `Err` indicates a fatal stdin I/O error or unexpected EOF before the
/// body line began. Inner `Err` indicates a recoverable per-request error
/// whose line has already been drained through `\n` so the session stays
/// synchronized.
fn stream_next_body_line_to_staged_file<R: BufRead>(
    reader: &mut R,
    expected_size: usize,
    max_body_bytes: usize,
    staging_dir: Option<&Path>,
) -> Result<Result<StagedGoCacheBody, GoCacheError>, GoCacheError> {
    let line_limit = max_body_json_line_bytes(expected_size, max_body_bytes);
    let mut decoder = match JsonBase64BodyDecoder::new(expected_size, max_body_bytes) {
        Ok(dec) => dec,
        Err(err) => {
            if !discard_next_non_empty_line(reader)? {
                return Err(GoCacheError::Core(GoCacheCoreError::MissingField("Body")));
            }
            return Ok(Err(err.into()));
        }
    };

    let temp = match create_staged_temp_file(staging_dir) {
        Ok(file) => file,
        Err(err) => {
            if !discard_next_non_empty_line(reader)? {
                return Err(GoCacheError::Core(GoCacheCoreError::MissingField("Body")));
            }
            return Ok(Err(err));
        }
    };

    let mut blake3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256Hasher::new();
    let mut saw_non_ws = false;
    let mut line_bytes: usize = 0;

    {
        let mut writer = BufWriter::with_capacity(STREAM_IO_BUFFER_BYTES, temp.as_file());
        loop {
            let chunk = reader.fill_buf().map_err(|source| GoCacheError::Io {
                context: "read-gocache-body-line".to_string(),
                source,
            })?;
            if chunk.is_empty() {
                if !saw_non_ws {
                    return Err(GoCacheError::Core(GoCacheCoreError::MissingField("Body")));
                }
                break;
            }
            if !saw_non_ws {
                if let Some(pos) = chunk.iter().position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
                    reader.consume(pos);
                    saw_non_ws = true;
                } else {
                    let consumed = chunk.len();
                    reader.consume(consumed);
                }
                continue;
            }

            let (slice_len, hit_newline, consume_len) = match chunk.iter().position(|&byte| byte == b'\n') {
                Some(nl) => (nl, true, nl + 1),
                None => (chunk.len(), false, chunk.len()),
            };

            line_bytes = line_bytes.saturating_add(slice_len);
            if line_bytes > line_limit {
                reader.consume(consume_len);
                if !hit_newline {
                    discard_rest_of_line(reader)?;
                }
                return Ok(Err(GoCacheError::Bound(format!("gocache body line exceeded {line_limit} bytes"))));
            }

            let decode_res: Result<(), GoCacheError> = decoder.push_chunk(&chunk[..slice_len], |decoded| {
                writer.write_all(decoded).map_err(|source| GoCacheError::Io {
                    context: "write-staged-gocache-body".to_string(),
                    source,
                })?;
                blake3_hasher.update(decoded);
                sha256_hasher.update(decoded);
                Ok(())
            });
            reader.consume(consume_len);

            if let Err(err) = decode_res {
                if !hit_newline {
                    discard_rest_of_line(reader)?;
                }
                return Ok(Err(err));
            }
            if hit_newline {
                break;
            }
        }

        if let Err(source) = writer.flush() {
            return Ok(Err(GoCacheError::Io {
                context: "flush-staged-gocache-body".to_string(),
                source,
            }));
        }
    }

    let decoded_len = match decoder.finish() {
        Ok(len) => len,
        Err(err) => return Ok(Err(err.into())),
    };

    Ok(Ok(StagedGoCacheBody {
        temp,
        size: decoded_len as u64,
        blake3_hex: blake3_hasher.finalize().to_hex().to_string(),
        sha256: sha256_hasher.finalize(),
    }))
}

fn create_staged_temp_file(staging_dir: Option<&Path>) -> Result<NamedTempFile, GoCacheError> {
    let temp = match staging_dir {
        Some(dir) => Builder::new().prefix(".tmp-gocache-").tempfile_in(dir),
        None => Builder::new().prefix(".tmp-gocache-").tempfile(),
    }
    .map_err(|source| GoCacheError::Io {
        context: "create-temp-gocache-stream".to_string(),
        source,
    })?;
    #[cfg(unix)]
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(CACHE_FILE_MODE)).map_err(|source| {
        GoCacheError::Io {
            context: "chmod-temp-gocache-stream".to_string(),
            source,
        }
    })?;
    Ok(temp)
}

fn write_response<W: Write>(writer: &mut W, response: &ProgResponse) -> Result<(), GoCacheError> {
    let line = render_prog_response_line(response)?;
    write_raw_line(writer, &line)
}

fn write_raw_line<W: Write>(writer: &mut W, line: &str) -> Result<(), GoCacheError> {
    writer.write_all(line.as_bytes()).map_err(|source| GoCacheError::Io {
        context: "write-gocache-response".to_string(),
        source,
    })?;
    writer.write_all(b"\n").map_err(|source| GoCacheError::Io {
        context: "write-gocache-newline".to_string(),
        source,
    })?;
    writer.flush().map_err(|source| GoCacheError::Io {
        context: "flush-gocache-response".to_string(),
        source,
    })
}

fn validate_raw_id(id: &[u8]) -> Result<(), GoCacheError> {
    if id.is_empty() {
        return Err(GoCacheError::Core(GoCacheCoreError::EmptyId));
    }
    if id.len() > MAX_GOCACHE_ID_BYTES {
        return Err(GoCacheError::Core(GoCacheCoreError::IdTooLarge {
            actual: id.len(),
            max: MAX_GOCACHE_ID_BYTES,
        }));
    }
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> Result<u32, GoCacheError> {
    static CACHED_UID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = CACHED_UID.get() {
        return Ok(uid);
    }
    let uid = if let Ok(meta) = fs::metadata("/proc/self") {
        meta.uid()
    } else {
        tempfile::tempfile().and_then(|file| file.metadata()).map(|meta| meta.uid()).map_err(|source| {
            GoCacheError::Io {
                context: "determine-current-uid".to_string(),
                source,
            }
        })?
    };
    let _ = CACHED_UID.set(uid);
    Ok(uid)
}

/// Opens `path` without following symlinks (`O_NOFOLLOW` on Unix) and verifies
/// via `fstat` on the open descriptor that it is a regular file owned by the
/// current user.
fn open_verified_regular_file(path: &Path, context: &str) -> Result<Option<(File, fs::Metadata)>, GoCacheError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(GoCacheError::CorruptEntry(format!("{context}: refusing to follow symlink")));
        }
        Err(source) => {
            return Err(GoCacheError::Io {
                context: context.to_string(),
                source,
            });
        }
    };
    let meta = file.metadata().map_err(|source| GoCacheError::Io {
        context: format!("fstat-{context}"),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(GoCacheError::CorruptEntry(format!("{context}: path is not a regular file")));
    }
    #[cfg(unix)]
    {
        let expected_uid = current_uid()?;
        if meta.uid() != expected_uid {
            return Err(GoCacheError::CorruptEntry(format!(
                "{context}: file owned by uid {}, expected uid {expected_uid}",
                meta.uid()
            )));
        }
    }
    Ok(Some((file, meta)))
}

fn hash_open_file_blake3_bounded(mut file: File, expected_size: u64) -> Result<(u64, String), GoCacheError> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; STREAM_IO_BUFFER_BYTES];
    let mut total: u64 = 0;

    loop {
        let count = file.read(&mut buffer).map_err(|source| GoCacheError::Io {
            context: "read-gocache-output".to_string(),
            source,
        })?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > expected_size || total > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache output grew beyond expected {expected_size} bytes"
            )));
        }
        hasher.update(&buffer[..count]);
    }
    Ok((total, hasher.finalize().to_hex().to_string()))
}

fn existing_output_matches(path: &Path, expected_size: u64, expected_blake3_hex: &str) -> bool {
    let Ok(Some((file, meta))) = open_verified_regular_file(path, "check-existing-gocache-output") else {
        return false;
    };
    if meta.len() != expected_size {
        return false;
    }
    matches!(
        hash_open_file_blake3_bounded(file, expected_size),
        Ok((actual_size, actual_blake3)) if actual_size == expected_size && actual_blake3 == expected_blake3_hex
    )
}

/// Publishes a staged temp file to `destination` enforcing write-once
/// immutability: if `destination` already exists with matching verified bytes,
/// its existing inode is preserved untouched.
fn publish_output_write_once_from_staged(destination: &Path, staged: &StagedGoCacheBody) -> Result<(), GoCacheError> {
    if existing_output_matches(destination, staged.size(), staged.blake3_hex()) {
        return Ok(());
    }

    match fs::hard_link(staged.path(), destination) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            if existing_output_matches(destination, staged.size(), staged.blake3_hex()) {
                return Ok(());
            }
            // Existing entry is corrupt/tampered; self-heal atomically via rename.
            let parent = destination.parent().ok_or_else(|| {
                GoCacheError::Bound("gocache-output: destination has no parent directory".to_string())
            })?;
            let copy = copy_file_to_temp_0600(staged.path(), parent, "gocache-output-heal")?;
            copy.persist(destination).map_err(|persist_err| GoCacheError::Io {
                context: "heal-gocache-output".to_string(),
                source: persist_err.error,
            })?;
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::CrossesDevices => {
            let parent = destination.parent().ok_or_else(|| {
                GoCacheError::Bound("gocache-output: destination has no parent directory".to_string())
            })?;
            let copy = copy_file_to_temp_0600(staged.path(), parent, "gocache-output-copy")?;
            publish_temp_write_once(copy, destination, staged.size(), staged.blake3_hex())
        }
        Err(source) => Err(GoCacheError::Io {
            context: "link-gocache-output".to_string(),
            source,
        }),
    }
}

/// Publishes an in-memory payload to `destination` enforcing write-once
/// immutability when a matching verified object already exists.
fn publish_output_write_once_from_bytes(
    destination: &Path,
    bytes: &[u8],
    expected_blake3_hex: &str,
) -> Result<(), GoCacheError> {
    let expected_size = bytes.len() as u64;
    if existing_output_matches(destination, expected_size, expected_blake3_hex) {
        return Ok(());
    }

    let parent = destination
        .parent()
        .ok_or_else(|| GoCacheError::Bound("gocache-output: destination has no parent directory".to_string()))?;
    let mut temp = Builder::new().prefix(".tmp-gocache-").tempfile_in(parent).map_err(|source| GoCacheError::Io {
        context: "create-temp-gocache-output".to_string(),
        source,
    })?;
    #[cfg(unix)]
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(CACHE_FILE_MODE)).map_err(|source| {
        GoCacheError::Io {
            context: "chmod-temp-gocache-output".to_string(),
            source,
        }
    })?;
    temp.write_all(bytes).map_err(|source| GoCacheError::Io {
        context: "write-temp-gocache-output".to_string(),
        source,
    })?;
    temp.flush().map_err(|source| GoCacheError::Io {
        context: "flush-temp-gocache-output".to_string(),
        source,
    })?;
    publish_temp_write_once(temp, destination, expected_size, expected_blake3_hex)
}

fn publish_temp_write_once(
    temp: NamedTempFile,
    destination: &Path,
    expected_size: u64,
    expected_blake3_hex: &str,
) -> Result<(), GoCacheError> {
    match fs::hard_link(temp.path(), destination) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            if existing_output_matches(destination, expected_size, expected_blake3_hex) {
                return Ok(());
            }
            temp.persist(destination).map_err(|persist_err| GoCacheError::Io {
                context: "heal-gocache-output".to_string(),
                source: persist_err.error,
            })?;
            Ok(())
        }
        Err(source) => Err(GoCacheError::Io {
            context: "link-gocache-output".to_string(),
            source,
        }),
    }
}

fn copy_file_to_temp_0600(src_path: &Path, parent: &Path, context: &str) -> Result<NamedTempFile, GoCacheError> {
    let mut src = File::open(src_path).map_err(|source| GoCacheError::Io {
        context: format!("open-src-{context}"),
        source,
    })?;
    let mut dst = Builder::new().prefix(".tmp-gocache-").tempfile_in(parent).map_err(|source| GoCacheError::Io {
        context: format!("create-temp-{context}"),
        source,
    })?;
    #[cfg(unix)]
    fs::set_permissions(dst.path(), fs::Permissions::from_mode(CACHE_FILE_MODE)).map_err(|source| {
        GoCacheError::Io {
            context: format!("chmod-temp-{context}"),
            source,
        }
    })?;
    let mut buf = [0_u8; STREAM_IO_BUFFER_BYTES];
    loop {
        let count = src.read(&mut buf).map_err(|source| GoCacheError::Io {
            context: format!("read-src-{context}"),
            source,
        })?;
        if count == 0 {
            break;
        }
        dst.write_all(&buf[..count]).map_err(|source| GoCacheError::Io {
            context: format!("write-temp-{context}"),
            source,
        })?;
    }
    dst.flush().map_err(|source| GoCacheError::Io {
        context: format!("flush-temp-{context}"),
        source,
    })?;
    Ok(dst)
}

fn write_action_metadata(
    action_path: &Path,
    output_id: &[u8],
    size: u64,
    blake3_hex: &str,
) -> Result<String, GoCacheError> {
    let time_rfc3339 = current_time_rfc3339();
    let output_id_b64 = encode_go_id_b64(output_id)?;
    let record = ActionMetadataRecord {
        output_id: output_id_b64,
        size,
        blake3: blake3_hex.to_string(),
        time_rfc3339: time_rfc3339.clone(),
    };
    let meta_bytes = serde_json::to_vec(&record).map_err(|source| GoCacheError::Json {
        context: "encode-gocache-action-metadata".to_string(),
        source,
    })?;
    atomic_write_file_0600(action_path, &meta_bytes, "gocache-action")?;
    Ok(time_rfc3339)
}

fn atomic_write_file_0600(destination: &Path, bytes: &[u8], context: &str) -> Result<(), GoCacheError> {
    let parent = destination
        .parent()
        .ok_or_else(|| GoCacheError::Bound(format!("{context}: destination has no parent directory")))?;
    let mut temp = Builder::new().prefix(".tmp-gocache-").tempfile_in(parent).map_err(|source| GoCacheError::Io {
        context: format!("create-temp-{context}"),
        source,
    })?;
    #[cfg(unix)]
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(CACHE_FILE_MODE)).map_err(|source| {
        GoCacheError::Io {
            context: format!("chmod-temp-{context}"),
            source,
        }
    })?;
    temp.write_all(bytes).map_err(|source| GoCacheError::Io {
        context: format!("write-temp-{context}"),
        source,
    })?;
    temp.flush().map_err(|source| GoCacheError::Io {
        context: format!("flush-temp-{context}"),
        source,
    })?;
    temp.persist(destination).map_err(|err| GoCacheError::Io {
        context: format!("rename-{context}"),
        source: err.error,
    })?;
    Ok(())
}

/// Verifies `root` and every component of `rel_components` if they exist.
/// Returns `Ok(false)` when any component does not exist yet (clean miss).
fn verify_existing_private_cache_subdir(root: &Path, rel_components: &[&str]) -> Result<bool, GoCacheError> {
    match fs::symlink_metadata(root) {
        Ok(_) => verify_private_dir_ownership(root)?,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(GoCacheError::Io {
                context: format!("stat-gocache-dir:{}", root.display()),
                source,
            });
        }
    }
    let mut current = root.to_path_buf();
    for component in rel_components {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(_) => verify_private_dir_ownership(&current)?,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: format!("stat-gocache-dir:{}", current.display()),
                    source,
                });
            }
        }
    }
    Ok(true)
}

/// Creates (with `0o700`) and ownership-verifies `root` and each component in
/// `rel_components`.
fn ensure_private_cache_subdir(root: &Path, rel_components: &[&str]) -> Result<PathBuf, GoCacheError> {
    match fs::symlink_metadata(root) {
        Ok(_) => verify_private_dir_ownership(root)?,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(root).map_err(|source| GoCacheError::Io {
                context: "create-gocache-root-dir".to_string(),
                source,
            })?;
            #[cfg(unix)]
            fs::set_permissions(root, fs::Permissions::from_mode(CACHE_DIR_MODE)).map_err(|source| {
                GoCacheError::Io {
                    context: "chmod-gocache-root-dir".to_string(),
                    source,
                }
            })?;
            verify_private_dir_ownership(root)?;
        }
        Err(source) => {
            return Err(GoCacheError::Io {
                context: "stat-gocache-root-dir".to_string(),
                source,
            });
        }
    }

    let mut current = root.to_path_buf();
    for component in rel_components {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(_) => verify_private_dir_ownership(&current)?,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {
                        #[cfg(unix)]
                        fs::set_permissions(&current, fs::Permissions::from_mode(CACHE_DIR_MODE)).map_err(
                            |source| GoCacheError::Io {
                                context: "chmod-gocache-subdir".to_string(),
                                source,
                            },
                        )?;
                    }
                    Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                    Err(source) => {
                        return Err(GoCacheError::Io {
                            context: "create-gocache-subdir".to_string(),
                            source,
                        });
                    }
                }
                verify_private_dir_ownership(&current)?;
            }
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: "stat-gocache-subdir".to_string(),
                    source,
                });
            }
        }
    }
    Ok(current)
}

fn current_time_rfc3339() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    unix_secs_to_rfc3339(secs)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn disk_backend_atomic_put_and_verified_get() {
        let dir = tempfile::tempdir().unwrap();
        let backend = DiskGoCacheBackend::new(dir.path());
        let action_id = [0xaa_u8; 32];
        let body = b"go-archive-object-payload";
        let output_id = compute_output_sha256(body);

        assert!(backend.get_action(&action_id).unwrap().is_none());

        let hit = backend.put_action_and_output(&action_id, &output_id, body).unwrap();
        assert_eq!(hit.size, body.len() as u64);
        assert_eq!(fs::read(&hit.disk_path).unwrap(), body);

        #[cfg(unix)]
        {
            let mode = fs::metadata(&hit.disk_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, CACHE_FILE_MODE);
        }

        let action = backend.get_action(&action_id).unwrap().unwrap();
        assert_eq!(action.output_id, output_id);
        assert_eq!(action.size, body.len() as u64);

        let output = backend.get_output(&action.output_id, action.size, &action.blake3_hex).unwrap().unwrap();
        assert_eq!(output.disk_path, hit.disk_path);
        assert_eq!(output.size, body.len() as u64);
    }

    #[test]
    fn disk_backend_rejects_mismatched_sha256_output_id_when_strict() {
        let dir = tempfile::tempdir().unwrap();
        let strict = DiskGoCacheBackend::new(dir.path());
        let action_id = [0x12_u8; 32];
        let forged_output_id = [0x34_u8; 32];
        let err = strict.put_action_and_output(&action_id, &forged_output_id, b"honest-body").unwrap_err();
        assert!(matches!(err, GoCacheError::CorruptEntry(_)));

        let relaxed = DiskGoCacheBackend::new(dir.path()).with_strict_sha256_output_id(false);
        assert!(relaxed.put_action_and_output(&action_id, &forged_output_id, b"honest-body").is_ok());
    }

    #[test]
    fn disk_backend_detects_corrupt_output_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let backend = DiskGoCacheBackend::new(dir.path());
        let action_id = [0x10_u8; 32];
        let body = b"original-bytes";
        let output_id = compute_output_sha256(body);
        let hit = backend.put_action_and_output(&action_id, &output_id, body).unwrap();

        // Corrupt one byte of the output file (same length, different BLAKE3).
        fs::write(&hit.disk_path, b"corruptedbytes").unwrap();
        let action = backend.get_action(&action_id).unwrap().unwrap();
        assert!(matches!(
            backend.get_output(&action.output_id, action.size, &action.blake3_hex),
            Err(GoCacheError::CorruptEntry(_))
        ));

        // Corrupt the action metadata JSON.
        let action_path = backend.action_path(&action_id).unwrap();
        fs::write(&action_path, b"{not-valid-json").unwrap();
        assert!(matches!(backend.get_action(&action_id), Err(GoCacheError::CorruptEntry(_))));
    }

    #[test]
    fn bounded_header_reader_drains_oversized_line_and_preserves_next_line() {
        let input = format!("{}\n{{\"ID\":2,\"Command\":\"close\"}}\n", "x".repeat(64));
        let mut cursor = Cursor::new(input.into_bytes());
        assert!(matches!(read_bounded_header_line(&mut cursor, 32).unwrap(), HeaderLine::TooLarge { max: 32 }));
        let next = read_bounded_header_line(&mut cursor, 64).unwrap();
        match next {
            HeaderLine::Line(line) => assert_eq!(line, r#"{"ID":2,"Command":"close"}"#),
            _ => panic!("expected next line after draining oversized frame"),
        }
    }
}
