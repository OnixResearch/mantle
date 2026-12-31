#![forbid(unsafe_code)]
//! Imperative shell for Go 1.24+ `GOCACHEPROG` JSON-lines compile caching.
//!
//! Pure wire types, bounded decoding, and canonical Mantle key helpers live in
//! [`crunch_rust_cache_core::gocache`]. This module owns pluggable storage
//! backends ([`GoCacheBackend`], [`DiskGoCacheBackend`],
//! [`FailOpenGoCacheBackend`]) and the bounded stdin/stdout session loop
//! ([`run_gocache_prog_session`]).

use std::fmt;
use std::fs;
use std::fs::File;
use std::io::BufRead;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::gocache::GOCACHEPROG_HANDSHAKE_JSON;
use crunch_rust_cache_core::gocache::GoCacheCoreError;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_BODY_BYTES;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_ID_BYTES;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_LINE_BYTES;
use crunch_rust_cache_core::gocache::ProgCommand;
use crunch_rust_cache_core::gocache::ProgRequest;
use crunch_rust_cache_core::gocache::ProgResponse;
use crunch_rust_cache_core::gocache::compute_output_blake3_hex;
use crunch_rust_cache_core::gocache::decode_go_body_b64;
use crunch_rust_cache_core::gocache::decode_go_id_b64;
use crunch_rust_cache_core::gocache::decode_prog_body_json_line;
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

/// File permission mode applied to persisted cache objects and action metadata.
#[cfg(unix)]
const CACHE_FILE_MODE: u32 = 0o600;

/// Directory permission mode applied to created shard directories.
#[cfg(unix)]
const CACHE_DIR_MODE: u32 = 0o700;

/// Maximum serialized byte size of an action metadata JSON file on disk (64 KiB).
const MAX_ACTION_METADATA_BYTES: u64 = 64 * 1024;

/// Streaming read buffer size used for BLAKE3 integrity verification on disk.
const HASH_READ_BUFFER_BYTES: usize = 64 * 1024;

/// Error returned by `GOCACHEPROG` backends or session framing.
#[derive(Debug)]
pub enum GoCacheError {
    /// Wire-protocol or pure validation error from `crunch-rust-cache-core`.
    Core(GoCacheCoreError),
    /// Bounded framing or size-cap violation.
    Bound(String),
    /// Filesystem or stdio I/O failure.
    Io { context: String, source: std::io::Error },
    /// JSON serialization or deserialization failure.
    Json { context: String, source: serde_json::Error },
    /// Upstream/daemon transport or service failure.
    Backend(String),
    /// On-disk metadata or artifact failed integrity/BLAKE3 verification.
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

/// Local sharded filesystem [`GoCacheBackend`] with atomic temp-file + `0o600`
/// + rename publication and BLAKE3 integrity verification on read.
///
/// Layout inside `disk_dir`:
/// - `a/<hex[0..2]>/<hex>.json` — action metadata JSON (`output_id`, `size`, `blake3`,
///   `time_rfc3339`)
/// - `o/<hex[0..2]>/<hex>` — raw output object bytes
#[derive(Debug, Clone)]
pub struct DiskGoCacheBackend {
    disk_dir: PathBuf,
}

impl DiskGoCacheBackend {
    /// Creates a new local disk backend rooted at `disk_dir`.
    #[must_use]
    pub fn new(disk_dir: impl Into<PathBuf>) -> Self {
        Self {
            disk_dir: disk_dir.into(),
        }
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
}

impl GoCacheBackend for DiskGoCacheBackend {
    fn get_action(&self, action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError> {
        let path = self.action_path(action_id)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: "stat-gocache-action".to_string(),
                    source,
                });
            }
        };
        if !meta.file_type().is_file() {
            return Err(GoCacheError::CorruptEntry("gocache action metadata is not a regular file".to_string()));
        }
        if meta.len() > MAX_ACTION_METADATA_BYTES {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache action metadata exceeds {} bytes",
                MAX_ACTION_METADATA_BYTES
            )));
        }
        let raw = fs::read(&path).map_err(|source| GoCacheError::Io {
            context: "read-gocache-action".to_string(),
            source,
        })?;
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
        let path = self.output_path(output_id)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: "stat-gocache-output".to_string(),
                    source,
                });
            }
        };
        if !meta.file_type().is_file() {
            return Err(GoCacheError::CorruptEntry("gocache output path is not a regular file".to_string()));
        }
        if meta.len() > MAX_GOCACHE_BODY_BYTES as u64 {
            return Err(GoCacheError::CorruptEntry("gocache output file exceeds max body bytes".to_string()));
        }
        if meta.len() != expected_size {
            return Err(GoCacheError::CorruptEntry(format!(
                "gocache output size mismatch: expected {expected_size}, got {}",
                meta.len()
            )));
        }
        let (actual_size, actual_blake3) = hash_file_blake3_bounded(&path, expected_size)?;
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

    fn put_action_and_output(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError> {
        if body.len() > MAX_GOCACHE_BODY_BYTES {
            return Err(GoCacheError::Bound(format!("gocache body exceeds max {} bytes", MAX_GOCACHE_BODY_BYTES)));
        }
        let output_path = self.output_path(output_id)?;
        let action_path = self.action_path(action_id)?;

        // Write output payload first so an action entry never points to a missing object.
        atomic_write_file_0600(&output_path, body, "gocache-output")?;

        let blake3_hex = compute_output_blake3_hex(body);
        let time_rfc3339 = current_time_rfc3339();
        let output_id_b64 = encode_go_id_b64(output_id)?;
        let size = body.len() as u64;
        let record = ActionMetadataRecord {
            output_id: output_id_b64,
            size,
            blake3: blake3_hex,
            time_rfc3339: time_rfc3339.clone(),
        };
        let meta_bytes = serde_json::to_vec(&record).map_err(|source| GoCacheError::Json {
            context: "encode-gocache-action-metadata".to_string(),
            source,
        })?;
        atomic_write_file_0600(&action_path, &meta_bytes, "gocache-action")?;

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
/// - `get_action` and `get_output` fail open to a clean miss (`Ok(None)`),
/// - `put_action_and_output` writes the artifact to a local [`DiskGoCacheBackend`] so `go build`
///   still receives a valid `DiskPath` and never crashes when the cache daemon is down.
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
            Ok(entry) => Ok(entry),
            Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                Ok(None)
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
            Ok(entry) => Ok(entry),
            Err(GoCacheError::CorruptEntry(reason)) => Err(GoCacheError::CorruptEntry(reason)),
            Err(_) => {
                self.upstream_errors.fetch_add(1, Ordering::Relaxed);
                Ok(None)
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

/// Runs a complete Go 1.24+ `GOCACHEPROG` JSON-lines session over `reader` and
/// `writer` backed by `backend`.
///
/// Immediately emits and flushes [`GOCACHEPROG_HANDSHAKE_JSON`], then serves
/// `get`, `put`, and `close` commands until `close` or EOF on `reader`.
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

    while let Some(line) = read_bounded_line(&mut reader, max_line_bytes)? {
        if line.trim().is_empty() {
            continue;
        }
        let request = parse_prog_request_line(&line)?;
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
    // Always consume any expected streamed body line first so the JSON-lines
    // stream remains synchronized even if ActionID/OutputID validation fails.
    let body_result: Result<Vec<u8>, GoCacheCoreError> = if let Some(inline_b64) = request.body.as_deref() {
        decode_go_body_b64(inline_b64, request.body_size, max_body_bytes)
    } else {
        match request.validated_body_size(max_body_bytes) {
            Ok(0) => Ok(Vec::new()),
            Ok(expected_size) => {
                let raw_size = request.body_size.unwrap_or(0);
                let line_limit = max_body_json_line_bytes(expected_size, max_body_bytes);
                let body_line = read_next_non_empty_line(reader, line_limit)?
                    .ok_or(GoCacheError::Core(GoCacheCoreError::MissingField("Body")))?;
                decode_prog_body_json_line(&body_line, raw_size, max_body_bytes)
            }
            Err(err) => {
                if matches!(err, GoCacheCoreError::BodyTooLarge { .. }) {
                    // Cannot safely drain an unbounded streamed body line.
                    return Err(GoCacheError::Core(err));
                }
                Err(err)
            }
        }
    };

    let body = match body_result {
        Ok(bytes) => bytes,
        Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
    };

    let Some(action_id_b64) = request.action_id.as_deref() else {
        return Ok(ProgResponse::error(request.id, GoCacheCoreError::MissingField("ActionID").to_string()));
    };
    let action_id = match decode_go_id_b64(action_id_b64) {
        Ok(id) => id,
        Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
    };

    let Some(output_id_b64) = request.output_id.as_deref() else {
        return Ok(ProgResponse::error(request.id, GoCacheCoreError::MissingField("OutputID").to_string()));
    };
    let output_id = match decode_go_id_b64(output_id_b64) {
        Ok(id) => id,
        Err(err) => return Ok(ProgResponse::error(request.id, err.to_string())),
    };

    match backend.put_action_and_output(&action_id, &output_id, &body) {
        Ok(hit) => {
            stats.puts = stats.puts.saturating_add(1);
            stats.put_bytes = stats.put_bytes.saturating_add(body.len() as u64);
            Ok(ProgResponse::put_ok(request.id, hit.disk_path.to_string_lossy().into_owned()))
        }
        Err(err) => Ok(ProgResponse::error(request.id, err.to_string())),
    }
}

fn read_next_non_empty_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<String>, GoCacheError> {
    while let Some(line) = read_bounded_line(reader, max_bytes)? {
        if !line.trim().is_empty() {
            return Ok(Some(line));
        }
    }
    Ok(None)
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<String>, GoCacheError> {
    let mut raw = Vec::new();
    let mut saw_any = false;

    loop {
        let chunk = reader.fill_buf().map_err(|source| GoCacheError::Io {
            context: "read-gocache-line".to_string(),
            source,
        })?;
        if chunk.is_empty() {
            if !saw_any {
                return Ok(None);
            }
            break;
        }
        saw_any = true;
        if let Some(newline_pos) = chunk.iter().position(|&byte| byte == b'\n') {
            let payload_len = raw.len().saturating_add(newline_pos);
            if payload_len > max_bytes {
                return Err(GoCacheError::Bound(format!("gocache input line exceeded {max_bytes} bytes")));
            }
            raw.extend_from_slice(&chunk[..newline_pos]);
            reader.consume(newline_pos + 1);
            break;
        }
        let next_len = raw.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(GoCacheError::Bound(format!("gocache input line exceeded {max_bytes} bytes")));
        }
        raw.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }

    if raw.last() == Some(&b'\r') {
        raw.pop();
    }
    let line = String::from_utf8(raw)
        .map_err(|err| GoCacheError::Core(GoCacheCoreError::InvalidJson(format!("invalid utf-8: {err}"))))?;
    Ok(Some(line))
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

fn hash_file_blake3_bounded(path: &Path, expected_size: u64) -> Result<(u64, String), GoCacheError> {
    let mut file = File::open(path).map_err(|source| GoCacheError::Io {
        context: "open-gocache-output".to_string(),
        source,
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; HASH_READ_BUFFER_BYTES];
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

fn atomic_write_file_0600(destination: &Path, bytes: &[u8], context: &str) -> Result<(), GoCacheError> {
    let parent = destination
        .parent()
        .ok_or_else(|| GoCacheError::Bound(format!("{context}: destination has no parent directory")))?;
    create_private_dir_all(parent)?;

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

fn create_private_dir_all(dir: &Path) -> Result<(), GoCacheError> {
    fs::create_dir_all(dir).map_err(|source| GoCacheError::Io {
        context: "create-gocache-dir".to_string(),
        source,
    })?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(CACHE_DIR_MODE)).map_err(|source| GoCacheError::Io {
        context: "chmod-gocache-dir".to_string(),
        source,
    })?;
    Ok(())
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
        let output_id = [0xbb_u8; 32];
        let body = b"go-archive-object-payload";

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
    fn disk_backend_detects_corrupt_output_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let backend = DiskGoCacheBackend::new(dir.path());
        let action_id = [0x10_u8; 32];
        let output_id = [0x20_u8; 32];
        let hit = backend.put_action_and_output(&action_id, &output_id, b"original-bytes").unwrap();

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
    fn bounded_line_reader_rejects_oversized_line() {
        let input = format!("{}\n", "x".repeat(64));
        let mut cursor = Cursor::new(input.into_bytes());
        let err = read_bounded_line(&mut cursor, 32).unwrap_err();
        assert!(matches!(err, GoCacheError::Bound(_)));
    }
}
