#![forbid(unsafe_code)]
//! Imperative shell for Go 1.24+ `GOCACHEPROG` JSON-lines compile caching.
//!
//! Pure wire types, bounded decoding, streaming base64/SHA-256 verification,
//! and canonical Mantle key helpers live in
//! [`crunch_rust_cache_core::gocache`]. This module owns pluggable storage
//! backends ([`GoCacheBackend`], [`DiskGoCacheBackend`],
//! [`CasBackedGoCacheBackend`], [`FailOpenGoCacheBackend`]) and the bounded
//! stdin/stdout session loop ([`run_gocache_prog_session`]).

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache::cas_server::CasHttpClient;
use crunch_rust_cache::cas_server::CasServerError;
use crunch_rust_cache::cas_server::load_ucan_token_from_env;
use crunch_rust_cache_core::cas_http::BoundedPeerConnectTimeout;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::MAX_HTTP_HEADER_BYTES;
use crunch_rust_cache_core::cas_http::parse_peer_http_endpoint;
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
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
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

/// Environment variable configuring the Aspen CAS HTTP endpoint for Go compile caching.
///
/// Unset defaults to [`DEFAULT_GOCACHE_CAS_URL`]. Setting this variable to `""`
/// (empty/whitespace) explicitly disables remote CAS lookups and uploads.
pub const MANTLE_GOCACHE_CAS_URL_ENV: &str = "MANTLE_GOCACHE_CAS_URL";

/// Environment variable configuring comma-separated 64-lowercase-hex Ed25519
/// verifying keys trusted to sign Go cache mappings in Aspen CAS.
///
/// **Fail-closed default**: if unset or empty, remote CAS reads are disabled so
/// an unconfigured host can never be poisoned by untrusted CAS mappings.
pub const MANTLE_GOCACHE_TRUSTED_KEYS_ENV: &str = "MANTLE_GOCACHE_TRUSTED_KEYS";

/// Environment variable pointing to an Ed25519 signing key file (32 raw bytes or
/// 64 lowercase hex characters) used to sign Go cache mappings uploaded to Aspen CAS.
///
/// When unset, falls back to `$CREDENTIALS_DIRECTORY/iroh-secret-key` if present.
/// When no signing key is available, remote CAS puts are skipped cleanly (local disk only).
pub const MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV: &str = "MANTLE_GOCACHE_SIGNING_KEY_FILE";

/// Standard systemd `LoadCredential=` runtime directory environment variable.
const SYSTEMD_CREDENTIALS_DIRECTORY_ENV: &str = "CREDENTIALS_DIRECTORY";

/// Credential filename loaded from `$CREDENTIALS_DIRECTORY/iroh-secret-key` when
/// [`MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV`] is unset.
const IROH_SECRET_KEY_CREDENTIAL_NAME: &str = "iroh-secret-key";

/// Byte length of an Ed25519 secret seed or verifying key.
const ED25519_KEY_BYTES: usize = 32;

/// Hex character length of an Ed25519 secret seed or verifying key.
const ED25519_KEY_HEX_LEN: usize = 64;

/// Byte length of an Ed25519 signature.
const ED25519_SIGNATURE_BYTES: usize = 64;

/// Hex character length of an Ed25519 signature.
const ED25519_SIGNATURE_HEX_LEN: usize = 128;

/// Maximum byte length accepted for [`MANTLE_GOCACHE_TRUSTED_KEYS_ENV`].
const MAX_TRUSTED_KEYS_ENV_BYTES: usize = 64 * 1024;

/// Maximum number of trusted builder verifying keys accepted.
const MAX_TRUSTED_KEYS_COUNT: usize = 256;

/// Default loopback Aspen CAS HTTP base URL (`mantle-cas-http` on `:7780`).
pub const DEFAULT_GOCACHE_CAS_URL: &str = "http://127.0.0.1:7780";

/// Default bounded connect/read/write timeout for remote Aspen CAS calls (1500ms).
pub const DEFAULT_GOCACHE_CAS_TIMEOUT_MS: u64 = 1_500;

/// Canonical schema and domain-separation tag for Go 1.24 action mappings stored in Aspen CAS.
pub const GOCACHE_CAS_MAPPING_SCHEMA: &str = "mantle.gocache.v1";

/// HTTP header terminator sequence.
const CAS_HTTP_HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";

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

    fn materialize_verified_output(
        &self,
        output_id: &[u8],
        body: &[u8],
        expected_blake3_hex: &str,
    ) -> Result<GoCacheOutputEntry, GoCacheError> {
        validate_raw_id(output_id)?;
        let output_hex = HEXLOWER.encode(output_id);
        let output_shard_dir = ensure_private_cache_subdir(&self.disk_dir, &["o", &output_hex[..2]])?;
        let output_path = output_shard_dir.join(&output_hex);
        publish_output_write_once_from_bytes(&output_path, body, expected_blake3_hex)?;
        Ok(GoCacheOutputEntry {
            disk_path: output_path,
            size: body.len() as u64,
            blake3_hex: expected_blake3_hex.to_string(),
        })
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

/// Derives the deterministic 64-character lowercase BLAKE3 Aspen CAS mapping key
/// for a Go `ActionID`: `blake3("mantle.gocache.v1\0" || action_id)`.
#[must_use]
pub fn derive_gocache_cas_mapping_key(action_id: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(GOCACHE_CAS_MAPPING_SCHEMA.as_bytes());
    hasher.update(b"\0");
    hasher.update(action_id);
    hasher.finalize().to_hex().to_string()
}

/// Resolves an optional raw `MANTLE_GOCACHE_CAS_URL` value into the effective
/// remote Aspen CAS base URL.
///
/// - `None` (env var unset) defaults to [`DEFAULT_GOCACHE_CAS_URL`].
/// - `Some("")` or whitespace-only explicitly disables remote CAS (`None`).
/// - Any non-empty value is trimmed and returned as `Some(...)`.
#[must_use]
pub fn resolve_gocache_cas_url(raw: Option<&str>) -> Option<String> {
    match raw {
        None => Some(DEFAULT_GOCACHE_CAS_URL.to_string()),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }
}

/// Resolves the Aspen CAS URL for `mantle-gocache-prog` from
/// [`MANTLE_GOCACHE_CAS_URL_ENV`].
///
/// Unset defaults to [`DEFAULT_GOCACHE_CAS_URL`]; setting
/// `MANTLE_GOCACHE_CAS_URL=""` explicitly disables remote CAS.
#[must_use]
pub fn resolve_gocache_cas_url_from_env() -> Option<String> {
    match env::var(MANTLE_GOCACHE_CAS_URL_ENV) {
        Ok(value) => resolve_gocache_cas_url(Some(&value)),
        Err(env::VarError::NotPresent) => resolve_gocache_cas_url(None),
        Err(env::VarError::NotUnicode(_)) => None,
    }
}

/// Builds the canonical domain-separated bytes signed by Ed25519 for a Go cache
/// CAS mapping record:
/// `"mantle.gocache.v1\0" || action_id || "\0" || output_id || "\0" || body_blake3 || "\0" ||
/// size.to_string()`.
#[must_use]
pub fn gocache_cas_mapping_signing_bytes(action_id: &str, output_id: &str, body_blake3: &str, size: u64) -> Vec<u8> {
    let size_str = size.to_string();
    let mut buf = Vec::with_capacity(
        GOCACHE_CAS_MAPPING_SCHEMA.len()
            + 1
            + action_id.len()
            + 1
            + output_id.len()
            + 1
            + body_blake3.len()
            + 1
            + size_str.len(),
    );
    buf.extend_from_slice(GOCACHE_CAS_MAPPING_SCHEMA.as_bytes());
    buf.push(0);
    buf.extend_from_slice(action_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(output_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(body_blake3.as_bytes());
    buf.push(0);
    buf.extend_from_slice(size_str.as_bytes());
    buf
}

fn decode_ed25519_verifying_key_hex(raw: &str) -> Result<VerifyingKey, String> {
    if raw.len() != ED25519_KEY_HEX_LEN {
        return Err(format!("expected {ED25519_KEY_HEX_LEN} lowercase hex chars, got {}", raw.len()));
    }
    let decoded = HEXLOWER.decode(raw.as_bytes()).map_err(|_| "invalid lowercase hex".to_string())?;
    let bytes: [u8; ED25519_KEY_BYTES] =
        decoded.try_into().map_err(|_| format!("expected {ED25519_KEY_BYTES} key bytes"))?;
    let vk = VerifyingKey::from_bytes(&bytes).map_err(|_| "invalid ed25519 verifying key point".to_string())?;
    if vk.is_weak() {
        return Err("weak/small-order ed25519 verifying key".to_string());
    }
    Ok(vk)
}

fn decode_ed25519_signature_hex(raw: &str) -> Result<[u8; ED25519_SIGNATURE_BYTES], String> {
    if raw.len() != ED25519_SIGNATURE_HEX_LEN {
        return Err(format!("expected {ED25519_SIGNATURE_HEX_LEN} lowercase hex chars, got {}", raw.len()));
    }
    let decoded = HEXLOWER.decode(raw.as_bytes()).map_err(|_| "invalid lowercase hex".to_string())?;
    decoded.try_into().map_err(|_| format!("expected {ED25519_SIGNATURE_BYTES} signature bytes"))
}

/// Parses comma-separated 64-lowercase-hex Ed25519 verifying keys from
/// [`MANTLE_GOCACHE_TRUSTED_KEYS_ENV`].
///
/// Empty/whitespace-only input returns an empty map (which disables remote CAS
/// reads fail-closed). Any malformed key or empty comma entry fails closed with
/// an error.
pub fn parse_gocache_trusted_keys(raw: &str) -> Result<BTreeMap<String, VerifyingKey>, GoCacheError> {
    if raw.len() > MAX_TRUSTED_KEYS_ENV_BYTES {
        return Err(GoCacheError::Bound(format!(
            "{MANTLE_GOCACHE_TRUSTED_KEYS_ENV} exceeds {MAX_TRUSTED_KEYS_ENV_BYTES} bytes"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut keys = BTreeMap::new();
    for part in trimmed.split(',') {
        let key_hex = part.trim();
        if key_hex.is_empty() {
            return Err(GoCacheError::Bound(format!("empty key entry in {MANTLE_GOCACHE_TRUSTED_KEYS_ENV}")));
        }
        let vk = decode_ed25519_verifying_key_hex(key_hex).map_err(|reason| {
            GoCacheError::Bound(format!("invalid key in {MANTLE_GOCACHE_TRUSTED_KEYS_ENV}: {reason}"))
        })?;
        if !keys.contains_key(key_hex) && keys.len() >= MAX_TRUSTED_KEYS_COUNT {
            return Err(GoCacheError::Bound(format!(
                "{MANTLE_GOCACHE_TRUSTED_KEYS_ENV} exceeds max {MAX_TRUSTED_KEYS_COUNT} keys"
            )));
        }
        keys.insert(key_hex.to_string(), vk);
    }
    Ok(keys)
}

/// Resolves trusted Ed25519 verifying keys from [`MANTLE_GOCACHE_TRUSTED_KEYS_ENV`].
///
/// Unset or empty returns `Ok(BTreeMap::new())`, which disables remote CAS reads
/// fail-closed. Non-UTF-8 or malformed entries fail closed with `Err`.
pub fn resolve_gocache_trusted_keys_from_env() -> Result<BTreeMap<String, VerifyingKey>, GoCacheError> {
    match env::var(MANTLE_GOCACHE_TRUSTED_KEYS_ENV) {
        Ok(raw) => parse_gocache_trusted_keys(&raw),
        Err(env::VarError::NotPresent) => Ok(BTreeMap::new()),
        Err(env::VarError::NotUnicode(_)) => {
            Err(GoCacheError::Bound(format!("{MANTLE_GOCACHE_TRUSTED_KEYS_ENV} is not valid UTF-8")))
        }
    }
}

fn validate_safe_key_path(raw: &str, label: &str) -> Result<PathBuf, GoCacheError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | b'\0')) {
        return Err(GoCacheError::Bound(format!("invalid {label}: empty or forbidden control byte")));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() || path.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(GoCacheError::Bound(format!("invalid {label}: must be absolute without parent traversal")));
    }
    Ok(path.to_path_buf())
}

/// Loads an Ed25519 signing key from a regular non-symlink file containing
/// either 32 raw seed bytes or 64 lowercase hex characters (with optional
/// trailing `\n` / `\r\n`).
pub fn load_gocache_signing_key_file(path: &Path) -> Result<SigningKey, GoCacheError> {
    let sym_meta = fs::symlink_metadata(path).map_err(|source| GoCacheError::Io {
        context: format!("stat-gocache-signing-key:{}", path.display()),
        source,
    })?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(GoCacheError::Bound(format!("gocache signing key path is not a regular file: {}", path.display())));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path).map_err(|source| GoCacheError::Io {
        context: format!("open-gocache-signing-key:{}", path.display()),
        source,
    })?;
    let meta = file.metadata().map_err(|source| GoCacheError::Io {
        context: format!("fstat-gocache-signing-key:{}", path.display()),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(GoCacheError::Bound(format!("gocache signing key is not a regular file: {}", path.display())));
    }

    const MAX_SIGNING_KEY_FILE_BYTES: usize = ED25519_KEY_HEX_LEN + 2;
    let mut bytes = Vec::new();
    file.take((MAX_SIGNING_KEY_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| GoCacheError::Io {
            context: format!("read-gocache-signing-key:{}", path.display()),
            source,
        })?;
    if bytes.len() > MAX_SIGNING_KEY_FILE_BYTES {
        return Err(GoCacheError::Bound(format!(
            "gocache signing key file exceeds {MAX_SIGNING_KEY_FILE_BYTES} bytes"
        )));
    }

    let seed: [u8; ED25519_KEY_BYTES] = if bytes.len() == ED25519_KEY_BYTES {
        bytes
            .try_into()
            .map_err(|_| GoCacheError::Bound("gocache signing key byte length invalid".to_string()))?
    } else {
        let trimmed = bytes.strip_suffix(b"\r\n").or_else(|| bytes.strip_suffix(b"\n")).unwrap_or(&bytes);
        if trimmed.len() != ED25519_KEY_HEX_LEN {
            return Err(GoCacheError::Bound(
                "gocache signing key file must be 32 raw bytes or 64 lowercase hex chars".to_string(),
            ));
        }
        let decoded = HEXLOWER
            .decode(trimmed)
            .map_err(|_| GoCacheError::Bound("gocache signing key file has invalid lowercase hex".to_string()))?;
        decoded
            .try_into()
            .map_err(|_| GoCacheError::Bound("gocache signing key decoded length invalid".to_string()))?
    };

    Ok(SigningKey::from_bytes(&seed))
}

fn resolve_gocache_signing_key_with(
    key_file_env: Option<&str>,
    credentials_dir_env: Option<&str>,
) -> Result<Option<SigningKey>, GoCacheError> {
    if let Some(raw_path) = key_file_env {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let key_path = validate_safe_key_path(trimmed, MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV)?;
        return load_gocache_signing_key_file(&key_path).map(Some);
    }

    if let Some(raw_dir) = credentials_dir_env {
        let trimmed = raw_dir.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let dir_path = validate_safe_key_path(trimmed, SYSTEMD_CREDENTIALS_DIRECTORY_ENV)?;
        match fs::symlink_metadata(&dir_path) {
            Ok(dir_meta) => {
                if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
                    return Err(GoCacheError::Bound(format!(
                        "invalid {SYSTEMD_CREDENTIALS_DIRECTORY_ENV}: not a real directory"
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: format!("stat-{SYSTEMD_CREDENTIALS_DIRECTORY_ENV}:{}", dir_path.display()),
                    source,
                });
            }
        }
        let cred_path = dir_path.join(IROH_SECRET_KEY_CREDENTIAL_NAME);
        match fs::symlink_metadata(&cred_path) {
            Ok(_) => return load_gocache_signing_key_file(&cred_path).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(GoCacheError::Io {
                    context: format!("stat-gocache-credential-key:{}", cred_path.display()),
                    source,
                });
            }
        }
    }

    Ok(None)
}

/// Resolves an optional Ed25519 signing key for Go cache CAS puts from
/// [`MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV`], or if unset from
/// `$CREDENTIALS_DIRECTORY/iroh-secret-key`.
///
/// Returns `Ok(None)` when no signing key is configured so remote CAS puts are
/// skipped cleanly (local disk only).
pub fn resolve_gocache_signing_key_from_env() -> Result<Option<SigningKey>, GoCacheError> {
    let key_file_env = match env::var(MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(GoCacheError::Bound(format!("{MANTLE_GOCACHE_SIGNING_KEY_FILE_ENV} is not valid UTF-8")));
        }
    };
    let credentials_dir_env = match env::var(SYSTEMD_CREDENTIALS_DIRECTORY_ENV) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            return Err(GoCacheError::Bound(format!("{SYSTEMD_CREDENTIALS_DIRECTORY_ENV} is not valid UTF-8")));
        }
    };
    resolve_gocache_signing_key_with(key_file_env.as_deref(), credentials_dir_env.as_deref())
}

/// Atomic telemetry snapshot for [`CasBackedGoCacheBackend`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CasGoCacheStats {
    pub local_hits: u64,
    pub cas_hits: u64,
    pub cas_misses: u64,
    pub cas_errors: u64,
    pub cas_corrupt_rejections: u64,
    pub cas_puts: u64,
    pub cas_put_errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCasEndpoint {
    addr: SocketAddrV4,
    prefix: String,
}

/// Ed25519-signed JSON mapping record stored under `/v1/cas/rustc-cache/<mapping_key>.json`
/// binding a Go `ActionID` to its content-addressed body blob in Aspen CAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CasGoCacheMappingRecord {
    schema: String,
    action_id: String,
    output_id: String,
    body_blake3: String,
    size: u64,
    signer_verifying_key_hex: String,
    signature_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time_rfc3339: Option<String>,
}

enum CasKeyedLookupError {
    Transport,
    Corrupt(String),
}

fn is_cas_transport_error(err: &CasServerError) -> bool {
    match err {
        CasServerError::Io { .. } => true,
        CasServerError::RemoteStatus { status, .. } => *status >= 500,
        CasServerError::Protocol(_) => false,
    }
}

/// Fleet-wide Go 1.24 `GOCACHEPROG` backend layering local per-UID `0o700`
/// [`DiskGoCacheBackend`] in front of Aspen CAS (`CasHttpClient` over `:7780` /
/// Iroh QUIC `:7781` read-through).
///
/// Security and reliability invariants:
/// - All local disk storage and `DiskPath` materialization strictly delegate to
///   [`DiskGoCacheBackend`] (`0o700` per-UID directories, `O_NOFOLLOW`, `0o600` write-once
///   immutable output inodes).
/// - **Fail-closed reads by default**: remote CAS `get` requires a non-empty trusted builder
///   Ed25519 verifying-key set (`MANTLE_GOCACHE_TRUSTED_KEYS`). When empty, remote CAS reads are
///   disabled fail-closed.
/// - Every remote CAS mapping is verified via Ed25519 `verify_strict` against the trusted key set
///   and every fetched body blob is verified fail-closed on **both** BLAKE3 and SHA-256/`size`
///   *before* touching local disk; tampered, unsigned, or rogue-signed CAS records fail closed to
///   `Miss` (`corrupt_misses`) and never poison local storage.
/// - Remote CAS `put` signs mappings with an Ed25519 signing key (`MANTLE_GOCACHE_SIGNING_KEY_FILE`
///   or `$CREDENTIALS_DIRECTORY/iroh-secret-key`); when no signing key is configured, remote CAS
///   puts are skipped cleanly (local disk only).
/// - A per-session `AtomicBool` circuit breaker trips on the first CAS transport error or timeout
///   so subsequent `get`/`put` calls in the same build session skip remote CAS in O(1), and every
///   remote CAS operation enforces a bounded total request deadline.
#[derive(Debug)]
pub struct CasBackedGoCacheBackend {
    local: DiskGoCacheBackend,
    cas_endpoint: Option<ResolvedCasEndpoint>,
    cas_client: CasHttpClient,
    timeout: Duration,
    total_deadline: Duration,
    ucan_token: Option<String>,
    trusted_keys: BTreeMap<String, VerifyingKey>,
    signing_key: Option<SigningKey>,
    cas_circuit_open: AtomicBool,
    local_hits: AtomicU64,
    cas_hits: AtomicU64,
    cas_misses: AtomicU64,
    cas_errors: AtomicU64,
    cas_corrupt_rejections: AtomicU64,
    cas_puts: AtomicU64,
    cas_put_errors: AtomicU64,
}

impl CasBackedGoCacheBackend {
    /// Creates a CAS-backed Go cache using the canonical bounded timeout
    /// (`1500ms`) so offline hosts add zero drag.
    ///
    /// **Fail-closed default**: starts with an empty trusted-key set (remote CAS
    /// reads disabled) and no signing key (remote CAS puts skipped) until
    /// configured via [`Self::with_trusted_keys`] / [`Self::with_trusted_verifying_keys`]
    /// and [`Self::with_signing_key`].
    ///
    /// Passing `None`, an empty string, or an invalid/non-Tailscale URL cleanly
    /// disables remote CAS so the backend operates purely locally on `local`.
    #[must_use]
    pub fn new(local: DiskGoCacheBackend, cas_url: Option<&str>) -> Self {
        Self::with_timeout(local, cas_url, BoundedPeerConnectTimeout::canonical_default().as_duration())
    }

    /// Creates a CAS-backed Go cache with an explicit bounded connect/I/O and
    /// total per-operation deadline.
    #[must_use]
    pub fn with_timeout(local: DiskGoCacheBackend, cas_url: Option<&str>, timeout: Duration) -> Self {
        let effective_timeout = if timeout.is_zero() {
            Duration::from_millis(DEFAULT_GOCACHE_CAS_TIMEOUT_MS)
        } else {
            timeout
        };
        let cas_endpoint = cas_url
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| parse_peer_http_endpoint(raw).ok())
            .map(|(addr, prefix)| ResolvedCasEndpoint { addr, prefix });
        Self {
            local,
            cas_endpoint,
            cas_client: CasHttpClient::new(effective_timeout),
            timeout: effective_timeout,
            total_deadline: effective_timeout,
            ucan_token: None,
            trusted_keys: BTreeMap::new(),
            signing_key: None,
            cas_circuit_open: AtomicBool::new(false),
            local_hits: AtomicU64::new(0),
            cas_hits: AtomicU64::new(0),
            cas_misses: AtomicU64::new(0),
            cas_errors: AtomicU64::new(0),
            cas_corrupt_rejections: AtomicU64::new(0),
            cas_puts: AtomicU64::new(0),
            cas_put_errors: AtomicU64::new(0),
        }
    }

    /// Overrides the cumulative total request deadline applied across each
    /// remote CAS `get` or `put` operation (covering both mapping and blob RPCs).
    #[must_use]
    pub fn with_total_deadline(mut self, deadline: Duration) -> Self {
        self.total_deadline = if deadline.is_zero() {
            Duration::from_millis(DEFAULT_GOCACHE_CAS_TIMEOUT_MS)
        } else {
            deadline
        };
        self
    }

    /// Configures the trusted builder Ed25519 verifying-key map (64-lowercase-hex
    /// key -> [`VerifyingKey`]) required to accept remote CAS mappings.
    #[must_use]
    pub fn with_trusted_keys(mut self, trusted_keys: BTreeMap<String, VerifyingKey>) -> Self {
        self.trusted_keys = trusted_keys;
        self
    }

    /// Configures trusted builder Ed25519 verifying keys from an iterator of
    /// [`VerifyingKey`] values.
    #[must_use]
    pub fn with_trusted_verifying_keys(mut self, keys: impl IntoIterator<Item = VerifyingKey>) -> Self {
        let mut map = BTreeMap::new();
        for vk in keys {
            map.insert(HEXLOWER.encode(vk.as_bytes()), vk);
        }
        self.trusted_keys = map;
        self
    }

    /// Configures the Ed25519 signing key used to sign Go cache mappings on
    /// remote CAS `put`.
    #[must_use]
    pub fn with_signing_key(mut self, signing_key: SigningKey) -> Self {
        self.signing_key = Some(signing_key);
        self
    }

    /// Configures an optional Ed25519 signing key for remote CAS `put`.
    #[must_use]
    pub fn with_optional_signing_key(mut self, signing_key: Option<SigningKey>) -> Self {
        self.signing_key = signing_key;
        self
    }

    /// Overrides the underlying [`CasHttpClient`] used for content-addressed
    /// `/v1/cas/objects/<blake3>` requests.
    #[must_use]
    pub fn with_cas_client(mut self, cas_client: CasHttpClient) -> Self {
        self.cas_client = cas_client;
        self
    }

    /// Attaches an explicit Ed25519 UCAN token sent as `Authorization: Ucan <token>`
    /// on CAS `PUT` requests (otherwise `MANTLE_CAS_UCAN_TOKEN`,
    /// `MANTLE_CAS_UCAN_TOKEN_FILE`, and `$CREDENTIALS_DIRECTORY/cas-put.ucan`
    /// are auto-loaded on each `PUT`).
    #[must_use]
    pub fn with_ucan_token(mut self, token: impl Into<String>) -> Self {
        let tok = token.into();
        let trimmed = tok.trim();
        if !trimmed.is_empty() {
            self.cas_client = self.cas_client.with_ucan_token(trimmed);
            self.ucan_token = Some(trimmed.to_string());
        }
        self
    }

    /// Returns a reference to the local per-UID `0o700` disk backend.
    #[must_use]
    pub const fn local(&self) -> &DiskGoCacheBackend {
        &self.local
    }

    /// Returns `true` when remote CAS reads are enabled (valid endpoint AND
    /// non-empty trusted builder key set).
    #[must_use]
    pub fn cas_reads_enabled(&self) -> bool {
        self.cas_endpoint.is_some() && !self.trusted_keys.is_empty()
    }

    /// Returns `true` when remote CAS writes are enabled (valid endpoint AND
    /// configured Ed25519 signing key).
    #[must_use]
    pub const fn cas_writes_enabled(&self) -> bool {
        self.cas_endpoint.is_some() && self.signing_key.is_some()
    }

    /// Returns `true` when remote CAS reads or writes are enabled.
    #[must_use]
    pub fn cas_enabled(&self) -> bool {
        self.cas_reads_enabled() || self.cas_writes_enabled()
    }

    /// Returns `true` if the per-session remote CAS circuit breaker has tripped.
    #[must_use]
    pub fn cas_circuit_open(&self) -> bool {
        self.cas_circuit_open.load(Ordering::Acquire)
    }

    fn trip_cas_circuit(&self) {
        self.cas_circuit_open.store(true, Ordering::Release);
    }

    /// Captures a point-in-time snapshot of local/CAS hit, miss, error, and
    /// tamper-rejection counters.
    #[must_use]
    pub fn stats(&self) -> CasGoCacheStats {
        CasGoCacheStats {
            local_hits: self.local_hits.load(Ordering::Relaxed),
            cas_hits: self.cas_hits.load(Ordering::Relaxed),
            cas_misses: self.cas_misses.load(Ordering::Relaxed),
            cas_errors: self.cas_errors.load(Ordering::Relaxed),
            cas_corrupt_rejections: self.cas_corrupt_rejections.load(Ordering::Relaxed),
            cas_puts: self.cas_puts.load(Ordering::Relaxed),
            cas_put_errors: self.cas_put_errors.load(Ordering::Relaxed),
        }
    }

    fn verify_remote_output_sha256(&self, output_id: &[u8], body: &[u8]) -> Result<(), GoCacheError> {
        let actual_sha256 = compute_output_sha256(body);
        if self.local.strict_sha256_output_id() && output_id.len() != SHA256_OUTPUT_ID_BYTES {
            return Err(GoCacheError::CorruptEntry(format!(
                "remote cas gocache OutputID length {} != {SHA256_OUTPUT_ID_BYTES} under strict sha256 mode",
                output_id.len()
            )));
        }
        self.local.verify_output_id_sha256(output_id, &actual_sha256)
    }

    fn verify_mapping_signature(&self, mapping: &CasGoCacheMappingRecord) -> Result<(), GoCacheError> {
        let signer_vk = decode_ed25519_verifying_key_hex(&mapping.signer_verifying_key_hex).map_err(|reason| {
            GoCacheError::CorruptEntry(format!("invalid cas gocache mapping signer key: {reason}"))
        })?;
        let Some(trusted_vk) = self.trusted_keys.get(&mapping.signer_verifying_key_hex) else {
            return Err(GoCacheError::CorruptEntry(format!(
                "untrusted cas gocache mapping signer: {}",
                mapping.signer_verifying_key_hex
            )));
        };
        if trusted_vk != &signer_vk {
            return Err(GoCacheError::CorruptEntry("cas gocache mapping signer key mismatch".to_string()));
        }
        let sig_bytes = decode_ed25519_signature_hex(&mapping.signature_hex)
            .map_err(|reason| GoCacheError::CorruptEntry(format!("invalid cas gocache mapping signature: {reason}")))?;
        let signature = Signature::from_bytes(&sig_bytes);
        let signing_bytes = gocache_cas_mapping_signing_bytes(
            &mapping.action_id,
            &mapping.output_id,
            &mapping.body_blake3,
            mapping.size,
        );
        trusted_vk.verify_strict(&signing_bytes, &signature).map_err(|_| {
            GoCacheError::CorruptEntry("cas gocache mapping ed25519 signature verification failed".to_string())
        })
    }

    fn fetch_mapping_from_cas(
        &self,
        endpoint: &ResolvedCasEndpoint,
        action_id: &[u8],
        deadline: Instant,
    ) -> Result<Option<CasGoCacheMappingRecord>, CasKeyedLookupError> {
        let mapping_key = derive_gocache_cas_mapping_key(action_id);
        let path = format!("{}{}", endpoint.prefix, CasKeyedNamespace::RustcCache.canonical_path(&mapping_key));
        let (status, body) = send_cas_keyed_http_request(
            endpoint.addr,
            "GET",
            &path,
            &[],
            None,
            deadline,
            MAX_ACTION_METADATA_BYTES as usize,
        )
        .map_err(|_| CasKeyedLookupError::Transport)?;

        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            return Err(CasKeyedLookupError::Transport);
        }
        let record: CasGoCacheMappingRecord = serde_json::from_slice(&body)
            .map_err(|err| CasKeyedLookupError::Corrupt(format!("corrupt cas gocache mapping json: {err}")))?;
        Ok(Some(record))
    }

    fn fetch_and_verify_body_from_cas(
        &self,
        endpoint: &ResolvedCasEndpoint,
        output_id: &[u8],
        expected_size: u64,
        expected_blake3_hex: &str,
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>, GoCacheError> {
        let Ok(body_id) = CasObjectId::parse(expected_blake3_hex) else {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("invalid cas gocache body_blake3 digest".to_string()));
        };
        let Ok(remaining) = remaining_cas_timeout(deadline) else {
            self.trip_cas_circuit();
            self.cas_errors.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        };
        let bounded_client = self.cas_client.clone().with_timeout(remaining.min(self.timeout));
        let body = match bounded_client.get_object(SocketAddr::V4(endpoint.addr), &body_id) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.cas_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })) => {
                self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
                return Err(GoCacheError::CorruptEntry(format!(
                    "cas gocache body blake3 mismatch: expected {expected}, got {actual}"
                )));
            }
            Err(CasServerError::Protocol(CasHttpError::PayloadTooLarge { size, max })) => {
                self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
                return Err(GoCacheError::CorruptEntry(format!(
                    "cas gocache body exceeds payload limit: {size} > {max}"
                )));
            }
            Err(_) => {
                self.trip_cas_circuit();
                self.cas_errors.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        };

        if body.len() as u64 != expected_size {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry(format!(
                "cas gocache body size mismatch: expected {expected_size}, got {}",
                body.len()
            )));
        }
        let actual_blake3 = compute_output_blake3_hex(&body);
        if actual_blake3 != expected_blake3_hex {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry(format!(
                "cas gocache body blake3 mismatch: expected {expected_blake3_hex}, got {actual_blake3}"
            )));
        }
        if let Err(err) = self.verify_remote_output_sha256(output_id, &body) {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        Ok(Some(body))
    }

    fn best_effort_publish_to_cas(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
        blake3_hex: &str,
        time_rfc3339: &str,
    ) {
        if self.cas_circuit_open() {
            return;
        }
        let (Some(endpoint), Some(signing_key)) = (&self.cas_endpoint, &self.signing_key) else {
            return;
        };
        if body.len() > MAX_CAS_OBJECT_BYTES {
            return;
        }
        let Ok(body_id) = CasObjectId::parse(blake3_hex) else {
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };

        let (Ok(action_id_b64), Ok(output_id_b64)) = (encode_go_id_b64(action_id), encode_go_id_b64(output_id)) else {
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let size = body.len() as u64;
        let signing_bytes = gocache_cas_mapping_signing_bytes(&action_id_b64, &output_id_b64, blake3_hex, size);
        let signature = signing_key.sign(&signing_bytes);
        let record = CasGoCacheMappingRecord {
            schema: GOCACHE_CAS_MAPPING_SCHEMA.to_string(),
            action_id: action_id_b64,
            output_id: output_id_b64,
            body_blake3: blake3_hex.to_string(),
            size,
            signer_verifying_key_hex: HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
            signature_hex: HEXLOWER.encode(&signature.to_bytes()),
            time_rfc3339: Some(time_rfc3339.to_string()),
        };
        let Ok(record_bytes) = serde_json::to_vec(&record) else {
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if record_bytes.len() as u64 > MAX_ACTION_METADATA_BYTES {
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let deadline = Instant::now() + self.total_deadline;
        let Ok(remaining_obj) = remaining_cas_timeout(deadline) else {
            self.trip_cas_circuit();
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let bounded_client = self.cas_client.clone().with_timeout(remaining_obj.min(self.timeout));

        // Publish body blob FIRST so no peer ever reads a mapping pointing to an absent blob.
        if let Err(err) = bounded_client.put_object(SocketAddr::V4(endpoint.addr), &body_id, body) {
            if is_cas_transport_error(&err) {
                self.trip_cas_circuit();
            }
            self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let env_ucan = if self.ucan_token.is_none() {
            match load_ucan_token_from_env() {
                Ok(token) => token,
                Err(_) => {
                    self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        } else {
            None
        };
        let effective_ucan = self.ucan_token.as_deref().or(env_ucan.as_deref());

        let mapping_key = derive_gocache_cas_mapping_key(action_id);
        let path = format!("{}{}", endpoint.prefix, CasKeyedNamespace::RustcCache.canonical_path(&mapping_key));
        match send_cas_keyed_http_request(
            endpoint.addr,
            "PUT",
            &path,
            &record_bytes,
            effective_ucan,
            deadline,
            MAX_ACTION_METADATA_BYTES as usize,
        ) {
            Ok((200 | 201 | 204, _)) => {
                self.cas_puts.fetch_add(1, Ordering::Relaxed);
            }
            Ok((status, _)) => {
                if status >= 500 {
                    self.trip_cas_circuit();
                }
                self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.trip_cas_circuit();
                self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl GoCacheBackend for CasBackedGoCacheBackend {
    fn get_action(&self, action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError> {
        validate_raw_id(action_id)?;

        // 1. Fast local disk check first (enforces strict per-UID 0o700 DiskGoCacheBackend).
        match self.local.get_action(action_id) {
            Ok(Some(entry)) => {
                self.local_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(entry));
            }
            Ok(None) => {}
            Err(err) => return Err(err),
        }

        // 2. Local miss -> fail-closed unless trusted keys are configured and circuit is closed.
        if !self.cas_reads_enabled() || self.cas_circuit_open() {
            return Ok(None);
        }
        let Some(endpoint) = &self.cas_endpoint else {
            return Ok(None);
        };
        let deadline = Instant::now() + self.total_deadline;
        let mapping = match self.fetch_mapping_from_cas(endpoint, action_id, deadline) {
            Ok(Some(record)) => record,
            Ok(None) => {
                self.cas_misses.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(CasKeyedLookupError::Transport) => {
                self.trip_cas_circuit();
                self.cas_errors.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(CasKeyedLookupError::Corrupt(reason)) => {
                self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
                return Err(GoCacheError::CorruptEntry(reason));
            }
        };

        if mapping.schema != GOCACHE_CAS_MAPPING_SCHEMA {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry(format!("corrupt cas gocache mapping schema: {}", mapping.schema)));
        }
        let Ok(mapped_action_id) = decode_go_id_b64(&mapping.action_id) else {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("corrupt cas gocache mapping action_id".to_string()));
        };
        if mapped_action_id.as_slice() != action_id {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("cas gocache mapping action_id mismatch".to_string()));
        }
        let Ok(output_id) = decode_go_id_b64(&mapping.output_id) else {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("corrupt cas gocache mapping output_id".to_string()));
        };
        if !is_valid_blake3_hex(&mapping.body_blake3) {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("corrupt cas gocache mapping body_blake3".to_string()));
        }
        if mapping.size > MAX_CAS_OBJECT_BYTES as u64 || mapping.size > MAX_GOCACHE_BODY_BYTES as u64 {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(GoCacheError::CorruptEntry("cas gocache mapping size exceeds limit".to_string()));
        }
        if let Err(err) = self.verify_mapping_signature(&mapping) {
            self.cas_corrupt_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }

        // 3. Fetch body blob and verify size + BLAKE3 + SHA-256 fail-closed BEFORE local write.
        let Some(body) =
            self.fetch_and_verify_body_from_cas(endpoint, &output_id, mapping.size, &mapping.body_blake3, deadline)?
        else {
            return Ok(None);
        };

        // 4. Atomically materialize verified artifact into local 0o700/0o600 DiskGoCacheBackend.
        let hit = self.local.put_action_and_output(action_id, &output_id, &body)?;
        self.cas_hits.fetch_add(1, Ordering::Relaxed);

        Ok(Some(GoCacheActionEntry {
            output_id: hit.output_id,
            size: hit.size,
            blake3_hex: mapping.body_blake3,
            time_rfc3339: hit.time_rfc3339,
        }))
    }

    fn get_output(
        &self,
        output_id: &[u8],
        expected_size: u64,
        expected_blake3_hex: &str,
    ) -> Result<Option<GoCacheOutputEntry>, GoCacheError> {
        match self.local.get_output(output_id, expected_size, expected_blake3_hex) {
            Ok(Some(entry)) => return Ok(Some(entry)),
            Ok(None) => {}
            Err(err) => return Err(err),
        }

        if !self.cas_reads_enabled() || self.cas_circuit_open() {
            return Ok(None);
        }
        let Some(endpoint) = &self.cas_endpoint else {
            return Ok(None);
        };
        if expected_size > MAX_CAS_OBJECT_BYTES as u64 {
            return Ok(None);
        }
        let deadline = Instant::now() + self.total_deadline;
        let Some(body) =
            self.fetch_and_verify_body_from_cas(endpoint, output_id, expected_size, expected_blake3_hex, deadline)?
        else {
            return Ok(None);
        };
        let output = self.local.materialize_verified_output(output_id, &body, expected_blake3_hex)?;
        self.cas_hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(output))
    }

    fn staging_dir(&self, output_id: &[u8]) -> Result<Option<PathBuf>, GoCacheError> {
        self.local.staging_dir(output_id)
    }

    fn put_action_and_output_staged(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        staged: &StagedGoCacheBody,
    ) -> Result<GoCacheHit, GoCacheError> {
        // Store locally first for immediate read-after-write consistency and local security checks.
        let hit = self.local.put_action_and_output_staged(action_id, output_id, staged)?;

        if self.cas_writes_enabled() && !self.cas_circuit_open() && staged.size() <= MAX_CAS_OBJECT_BYTES as u64 {
            let read_result =
                open_verified_regular_file(&hit.disk_path, "read-gocache-output-for-cas").and_then(|opened| {
                    let Some((file, _meta)) = opened else {
                        return Err(GoCacheError::Backend("local-gocache-output-missing-after-put".to_string()));
                    };
                    let mut bytes = Vec::with_capacity(staged.size() as usize);
                    file.take(staged.size().saturating_add(1)).read_to_end(&mut bytes).map_err(|source| {
                        GoCacheError::Io {
                            context: "read-gocache-output-for-cas".to_string(),
                            source,
                        }
                    })?;
                    if bytes.len() as u64 != staged.size() {
                        return Err(GoCacheError::Backend("local-gocache-output-size-changed".to_string()));
                    }
                    Ok(bytes)
                });
            match read_result {
                Ok(bytes) => {
                    self.best_effort_publish_to_cas(
                        action_id,
                        output_id,
                        &bytes,
                        staged.blake3_hex(),
                        &hit.time_rfc3339,
                    );
                }
                Err(_) => {
                    self.cas_put_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        Ok(hit)
    }

    fn put_action_and_output(
        &self,
        action_id: &[u8],
        output_id: &[u8],
        body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError> {
        // Store locally first for immediate read-after-write consistency and local security checks.
        let hit = self.local.put_action_and_output(action_id, output_id, body)?;

        if self.cas_writes_enabled() && !self.cas_circuit_open() && body.len() <= MAX_CAS_OBJECT_BYTES {
            let blake3_hex = compute_output_blake3_hex(body);
            self.best_effort_publish_to_cas(action_id, output_id, body, &blake3_hex, &hit.time_rfc3339);
        }

        Ok(hit)
    }
}

fn send_cas_keyed_http_request(
    addr: SocketAddrV4,
    method: &str,
    path: &str,
    body: &[u8],
    ucan_token: Option<&str>,
    deadline: Instant,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>), String> {
    let connect_budget = remaining_cas_timeout(deadline)?;
    let mut stream = TcpStream::connect_timeout(&SocketAddr::V4(addr), connect_budget)
        .map_err(|err| format!("connect-cas-keyed:{addr}:{err}"))?;
    let remaining = remaining_cas_timeout(deadline)?;
    stream.set_read_timeout(Some(remaining)).map_err(|err| format!("set-read-timeout:{err}"))?;
    stream.set_write_timeout(Some(remaining)).map_err(|err| format!("set-write-timeout:{err}"))?;

    let auth_hdr = match (method, ucan_token) {
        ("PUT", Some(token)) => {
            let trimmed = token.trim();
            if trimmed.is_empty() || trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
                return Err("invalid-ucan-token".to_string());
            }
            format!("Authorization: Ucan {trimmed}\r\n")
        }
        _ => String::new(),
    };
    let content_type_hdr = if method == "PUT" {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}{content_type_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(|err| format!("write-cas-keyed-head:{err}"))?;
    if !body.is_empty() {
        let remaining = remaining_cas_timeout(deadline)?;
        stream.set_write_timeout(Some(remaining)).map_err(|err| format!("set-write-timeout:{err}"))?;
        stream.write_all(body).map_err(|err| format!("write-cas-keyed-body:{err}"))?;
    }
    stream.flush().map_err(|err| format!("flush-cas-keyed:{err}"))?;

    read_cas_keyed_http_response(&mut stream, deadline, max_response_bytes)
}

fn remaining_cas_timeout(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "cas-keyed-http-timeout".to_string())
}

fn read_cas_keyed_http_response(
    stream: &mut TcpStream,
    deadline: Instant,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>), String> {
    let mut header_buf = Vec::new();
    let mut chunk = [0_u8; 4_096];
    let header_end = loop {
        if let Some(pos) =
            header_buf.windows(CAS_HTTP_HEADER_TERMINATOR.len()).position(|w| w == CAS_HTTP_HEADER_TERMINATOR)
        {
            break pos;
        }
        if header_buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err("cas-keyed-response-headers-too-large".to_string());
        }
        let remaining = remaining_cas_timeout(deadline)?;
        stream.set_read_timeout(Some(remaining)).map_err(|err| format!("set-read-timeout:{err}"))?;
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read-cas-keyed-head:{err}")),
        };
        if n == 0 {
            return Err("unexpected-eof-in-cas-keyed-headers".to_string());
        }
        header_buf.extend_from_slice(&chunk[..n]);
    };

    let head_str = std::str::from_utf8(&header_buf[..header_end])
        .map_err(|_| "non-utf8-cas-keyed-response-headers".to_string())?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| "empty-cas-keyed-response".to_string())?;
    let mut status_parts = status_line.split(' ');
    let version = status_parts.next().ok_or_else(|| "missing-http-version".to_string())?;
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(format!("unsupported-http-version:{version}"));
    }
    let status: u16 = status_parts
        .next()
        .ok_or_else(|| "missing-http-status".to_string())?
        .parse()
        .map_err(|_| "invalid-http-status".to_string())?;

    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err("malformed-cas-keyed-header".to_string());
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = val.trim().parse::<usize>().map_err(|_| "invalid-cas-keyed-content-length".to_string())?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err("conflicting-cas-keyed-content-length".to_string());
            }
            content_length = Some(parsed);
        }
    }

    let body_start = header_end + CAS_HTTP_HEADER_TERMINATOR.len();
    let mut body = header_buf[body_start..].to_vec();
    if let Some(expected_len) = content_length {
        if expected_len > max_response_bytes {
            return Err(format!("cas-keyed-body-too-large:{expected_len}>{max_response_bytes}"));
        }
        if body.len() > expected_len {
            return Err("cas-keyed-body-exceeds-content-length".to_string());
        }
        while body.len() < expected_len {
            let remaining = remaining_cas_timeout(deadline)?;
            stream.set_read_timeout(Some(remaining)).map_err(|err| format!("set-read-timeout:{err}"))?;
            let to_read = (expected_len - body.len()).min(chunk.len());
            let n = match stream.read(&mut chunk[..to_read]) {
                Ok(0) => return Err("truncated-cas-keyed-response-body".to_string()),
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("read-cas-keyed-body:{err}")),
            };
            body.extend_from_slice(&chunk[..n]);
        }
    } else {
        loop {
            if body.len() > max_response_bytes {
                return Err(format!("cas-keyed-body-too-large:>{max_response_bytes}"));
            }
            let remaining = remaining_cas_timeout(deadline)?;
            stream.set_read_timeout(Some(remaining)).map_err(|err| format!("set-read-timeout:{err}"))?;
            let n = match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("read-cas-keyed-body:{err}")),
            };
            body.extend_from_slice(&chunk[..n]);
        }
    }

    Ok((status, body))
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

    fn parse_session_responses(raw: &[u8]) -> Vec<ProgResponse> {
        let text = String::from_utf8(raw.to_vec()).expect("valid utf-8 session output");
        text.lines()
            .skip(1) // skip handshake line
            .map(|line| serde_json::from_str::<ProgResponse>(line).expect("valid ProgResponse json"))
            .collect()
    }

    #[test]
    fn resolve_gocache_cas_url_defaults_disables_and_overrides() {
        assert_eq!(resolve_gocache_cas_url(None).as_deref(), Some(DEFAULT_GOCACHE_CAS_URL));
        assert_eq!(resolve_gocache_cas_url(Some("")), None);
        assert_eq!(resolve_gocache_cas_url(Some("   ")), None);
        assert_eq!(
            resolve_gocache_cas_url(Some(" http://100.108.13.4:7780 ")).as_deref(),
            Some("http://100.108.13.4:7780")
        );

        let action_id = [0x42_u8; 32];
        let key_a = derive_gocache_cas_mapping_key(&action_id);
        let key_b = derive_gocache_cas_mapping_key(&action_id);
        assert_eq!(key_a, key_b);
        assert!(is_valid_blake3_hex(&key_a));
        assert_ne!(key_a, compute_output_blake3_hex(&action_id));

        let disabled_dir = tempfile::tempdir().unwrap();
        let disabled = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(disabled_dir.path()), None);
        assert!(!disabled.cas_enabled());
        assert!(!disabled.cas_reads_enabled());
        assert!(!disabled.cas_writes_enabled());
        let invalid = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(disabled_dir.path()), Some("not-a-url"));
        assert!(!invalid.cas_enabled());
        let unconfigured =
            CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(disabled_dir.path()), Some(DEFAULT_GOCACHE_CAS_URL));
        assert!(!unconfigured.cas_enabled(), "empty trusted_keys and no signing_key must disable CAS fail-closed");
    }

    fn sign_mapping_record(
        signing_key: &SigningKey,
        action_id_b64: String,
        output_id_b64: String,
        body_blake3: String,
        size: u64,
        time_rfc3339: Option<String>,
    ) -> CasGoCacheMappingRecord {
        let signing_bytes = gocache_cas_mapping_signing_bytes(&action_id_b64, &output_id_b64, &body_blake3, size);
        let signature = signing_key.sign(&signing_bytes);
        CasGoCacheMappingRecord {
            schema: GOCACHE_CAS_MAPPING_SCHEMA.to_string(),
            action_id: action_id_b64,
            output_id: output_id_b64,
            body_blake3,
            size,
            signer_verifying_key_hex: HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
            signature_hex: HEXLOWER.encode(&signature.to_bytes()),
            time_rfc3339,
        }
    }

    #[test]
    fn cas_backed_e2e_node_a_put_node_b_empty_local_gets_cas_hit() {
        use crunch_rust_cache::cas_server::CasHttpServer;
        use data_encoding::BASE64;

        let cas_dir = tempfile::tempdir().unwrap();
        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_dir.path().to_path_buf())
            .expect("bind local CasHttpServer");
        let cas_url = format!("http://{}", server.local_addr());
        let handle = server.spawn().expect("spawn local CasHttpServer");

        let builder_key = SigningKey::from_bytes(&[0x31_u8; 32]);
        let builder_vk = builder_key.verifying_key();

        let node_a_dir = tempfile::tempdir().unwrap();
        let node_b_dir = tempfile::tempdir().unwrap();
        let node_a = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_a_dir.path()), Some(&cas_url))
            .with_signing_key(builder_key)
            .with_trusted_verifying_keys([builder_vk]);
        let node_b = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_b_dir.path()), Some(&cas_url))
            .with_trusted_verifying_keys([builder_vk]);
        assert!(node_a.cas_enabled());
        assert!(node_a.cas_writes_enabled());
        assert!(node_b.cas_enabled());
        assert!(node_b.cas_reads_enabled());
        assert!(!node_b.cas_writes_enabled());

        let action_id = [0xab_u8; 32];
        let body = b"go-1.24-compiled-pkg-archive-fleet-cas-bytes";
        let output_id = compute_output_sha256(body);
        let action_b64 = encode_go_id_b64(&action_id).unwrap();
        let output_b64 = encode_go_id_b64(&output_id).unwrap();
        let body_b64 = BASE64.encode(body);

        // Node A streams a Go 1.24 put -> writes local dir A + publishes signed mapping to Aspen CAS.
        let put_transcript = format!(
            "{{\"ID\":1,\"Command\":\"put\",\"ActionID\":\"{action_b64}\",\"OutputID\":\"{output_b64}\",\"BodySize\":{}}}\n\"{body_b64}\"\n{{\"ID\":2,\"Command\":\"close\"}}\n",
            body.len()
        );
        let mut put_out = Vec::new();
        let put_stats = run_gocache_prog_session(
            Cursor::new(put_transcript.into_bytes()),
            &mut put_out,
            &node_a,
            &GoCacheSessionConfig::default(),
        )
        .expect("node A put session");
        assert_eq!(put_stats.puts, 1);
        assert_eq!(put_stats.put_bytes, body.len() as u64);
        assert_eq!(node_a.stats().cas_puts, 1);
        assert_eq!(node_a.stats().cas_put_errors, 0);

        let put_resps = parse_session_responses(&put_out);
        assert_eq!(put_resps.len(), 2);
        assert!(put_resps[0].err.is_none());
        let node_a_disk = PathBuf::from(put_resps[0].disk_path.as_deref().expect("node A DiskPath"));
        assert!(node_a_disk.starts_with(node_a_dir.path()));

        // Node B starts with a completely empty local directory and trusted key -> 100% verified CAS HIT.
        let get_transcript = format!(
            "{{\"ID\":10,\"Command\":\"get\",\"ActionID\":\"{action_b64}\"}}\n{{\"ID\":11,\"Command\":\"get\",\"ActionID\":\"{action_b64}\"}}\n{{\"ID\":12,\"Command\":\"close\"}}\n"
        );
        let mut get_out = Vec::new();
        let get_stats = run_gocache_prog_session(
            Cursor::new(get_transcript.into_bytes()),
            &mut get_out,
            &node_b,
            &GoCacheSessionConfig::default(),
        )
        .expect("node B get session");
        assert_eq!(get_stats.gets, 2);
        assert_eq!(get_stats.hits, 2);
        assert_eq!(get_stats.misses, 0);
        assert_eq!(get_stats.corrupt_misses, 0);
        assert_eq!(node_b.stats().cas_hits, 1);
        assert_eq!(node_b.stats().local_hits, 1);
        assert_eq!(node_b.stats().cas_errors, 0);

        let get_resps = parse_session_responses(&get_out);
        assert_eq!(get_resps.len(), 3);
        let hit = &get_resps[0];
        assert_eq!(hit.id, Some(10));
        assert!(!hit.miss);
        assert!(hit.err.is_none());
        assert_eq!(hit.output_id.as_deref(), Some(output_b64.as_str()));
        assert_eq!(hit.size, Some(body.len() as i64));

        let node_b_disk = PathBuf::from(hit.disk_path.as_deref().expect("node B DiskPath"));
        assert!(node_b_disk.starts_with(node_b_dir.path()));
        assert_eq!(fs::read(&node_b_disk).unwrap(), body);
        #[cfg(unix)]
        {
            let file_mode = fs::metadata(&node_b_disk).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, CACHE_FILE_MODE);
            let dir_mode = fs::metadata(node_b_disk.parent().unwrap()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, CACHE_DIR_MODE);
        }

        handle.shutdown();
    }

    #[test]
    fn cas_backed_tampered_cas_object_and_hash_mismatch_fail_closed_to_miss_without_local_poison() {
        use std::net::TcpListener;
        use std::thread;

        use crunch_rust_cache::cas_server::CasHttpServer;

        let cas_dir = tempfile::tempdir().unwrap();
        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_dir.path().to_path_buf())
            .expect("bind local CasHttpServer");
        let cas_url = format!("http://{}", server.local_addr());
        let handle = server.spawn().expect("spawn local CasHttpServer");

        let builder_key = SigningKey::from_bytes(&[0x55_u8; 32]);
        let builder_vk = builder_key.verifying_key();

        let node_a_dir = tempfile::tempdir().unwrap();
        let node_a = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_a_dir.path()), Some(&cas_url))
            .with_signing_key(builder_key.clone());

        let action_id = [0xcd_u8; 32];
        let body = b"authentic-go-object-bytes-1234";
        let output_id = compute_output_sha256(body);
        let body_blake3 = compute_output_blake3_hex(body);
        let action_b64 = encode_go_id_b64(&action_id).unwrap();

        node_a.put_action_and_output(&action_id, &output_id, body).expect("node A put");
        assert_eq!(node_a.stats().cas_puts, 1);

        // 1. Tamper the CAS object bytes on disk -> must fail closed to Miss and NEVER write to Node B1.
        let obj_path = cas_dir.path().join("objects").join(&body_blake3[..2]).join(&body_blake3);
        fs::write(&obj_path, b"TAMPERED-go-object-bytes-1234!").unwrap();

        let node_b1_dir = tempfile::tempdir().unwrap();
        let node_b1 = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_b1_dir.path()), Some(&cas_url))
            .with_trusted_verifying_keys([builder_vk]);
        let get_transcript = format!(
            "{{\"ID\":1,\"Command\":\"get\",\"ActionID\":\"{action_b64}\"}}\n{{\"ID\":2,\"Command\":\"close\"}}\n"
        );
        let mut out_b1 = Vec::new();
        let stats_b1 = run_gocache_prog_session(
            Cursor::new(get_transcript.as_bytes()),
            &mut out_b1,
            &node_b1,
            &GoCacheSessionConfig::default(),
        )
        .expect("node B1 session");
        assert_eq!(stats_b1.hits, 0);
        assert_eq!(stats_b1.misses, 1);
        assert_eq!(stats_b1.corrupt_misses, 1);
        assert_eq!(node_b1.stats().cas_corrupt_rejections, 1);
        let resps_b1 = parse_session_responses(&out_b1);
        assert!(resps_b1[0].miss);
        assert!(resps_b1[0].err.is_none());
        assert!(!node_b1.local().output_path(&output_id).unwrap().exists());
        assert!(!node_b1.local().action_path(&action_id).unwrap().exists());

        // 2. Point mapping (even if signed) to a DIFFERENT valid CAS blob whose BLAKE3 is valid, but whose
        //    SHA-256 does NOT match the claimed OutputID -> must fail closed to Miss!
        let decoy_body = b"different-valid-cas-object-len";
        let decoy_id = CasObjectId::from_bytes(decoy_body);
        CasHttpClient::default()
            .put_object(SocketAddr::V4(handle.local_addr()), &decoy_id, decoy_body)
            .expect("store valid decoy CAS object");
        let mapping_key = derive_gocache_cas_mapping_key(&action_id);
        let forged_mapping = sign_mapping_record(
            &builder_key,
            action_b64.clone(),
            encode_go_id_b64(&output_id).unwrap(),
            decoy_id.as_str().to_string(),
            decoy_body.len() as u64,
            None,
        );
        let mapping_file = cas_dir
            .path()
            .join("keyed")
            .join("rustc-cache")
            .join(&mapping_key[..2])
            .join(format!("{mapping_key}.json"));
        fs::write(&mapping_file, serde_json::to_vec(&forged_mapping).unwrap()).unwrap();

        let node_b2_dir = tempfile::tempdir().unwrap();
        let node_b2 = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_b2_dir.path()), Some(&cas_url))
            .with_trusted_verifying_keys([builder_vk]);
        let mut out_b2 = Vec::new();
        let stats_b2 = run_gocache_prog_session(
            Cursor::new(get_transcript.as_bytes()),
            &mut out_b2,
            &node_b2,
            &GoCacheSessionConfig::default(),
        )
        .expect("node B2 session");
        assert_eq!(stats_b2.hits, 0);
        assert_eq!(stats_b2.misses, 1);
        assert_eq!(stats_b2.corrupt_misses, 1);
        assert_eq!(node_b2.stats().cas_corrupt_rejections, 1);
        assert!(!node_b2.local().output_path(&output_id).unwrap().exists());
        assert!(!node_b2.local().action_path(&action_id).unwrap().exists());

        handle.shutdown();

        // 3. Rogue HTTP server returning 200 OK with valid signed mapping + tampered bytes on wire.
        let rogue_listener = TcpListener::bind("127.0.0.1:0").expect("bind rogue server");
        let rogue_addr = rogue_listener.local_addr().unwrap();
        let rogue_url = format!("http://{rogue_addr}");
        let valid_mapping_json = serde_json::to_vec(&sign_mapping_record(
            &builder_key,
            action_b64.clone(),
            encode_go_id_b64(&output_id).unwrap(),
            body_blake3.clone(),
            body.len() as u64,
            None,
        ))
        .unwrap();
        let rogue_thread = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = rogue_listener.accept().unwrap();
                let mut req_buf = [0_u8; 2048];
                let _ = stream.read(&mut req_buf);
                if idx == 0 {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        valid_mapping_json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(&valid_mapping_json);
                } else {
                    let poisoned = b"POISONED-wire-payload-bytes!!!";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        poisoned.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(poisoned);
                }
                let _ = stream.flush();
            }
        });

        let node_b3_dir = tempfile::tempdir().unwrap();
        let node_b3 = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(node_b3_dir.path()), Some(&rogue_url))
            .with_trusted_verifying_keys([builder_vk]);
        let mut out_b3 = Vec::new();
        let stats_b3 = run_gocache_prog_session(
            Cursor::new(get_transcript.as_bytes()),
            &mut out_b3,
            &node_b3,
            &GoCacheSessionConfig::default(),
        )
        .expect("node B3 session");
        rogue_thread.join().unwrap();

        assert_eq!(stats_b3.hits, 0);
        assert_eq!(stats_b3.misses, 1);
        assert_eq!(stats_b3.corrupt_misses, 1);
        assert_eq!(node_b3.stats().cas_corrupt_rejections, 1);
        assert!(!node_b3.local().output_path(&output_id).unwrap().exists());
        assert!(!node_b3.local().action_path(&action_id).unwrap().exists());
    }

    #[test]
    fn cas_backed_unreachable_url_and_ucan_read_only_fail_open_cleanly() {
        use std::net::TcpListener;

        use crunch_rust_cache::cas_server::CasHttpServer;
        use crunch_rust_cache_core::ucan::UCAN_SCHEMA_V1;
        use crunch_rust_cache_core::ucan::UcanCapability;
        use crunch_rust_cache_core::ucan::UcanPayload;
        use crunch_rust_cache_core::ucan::encode_ed25519_key_hex;
        use crunch_rust_cache_core::ucan::mint_ucan_token;
        use data_encoding::BASE64;

        let seed = [0x77_u8; 32];
        let signing_key = SigningKey::from_bytes(&seed);
        let builder_vk = signing_key.verifying_key();
        let vk_hex = encode_ed25519_key_hex(builder_vk.as_bytes());

        // 1. Unreachable CAS URL (closed loopback port) fails open cleanly to local disk and trips the
        //    per-session circuit breaker on the 1st error.
        let closed_listener = TcpListener::bind("127.0.0.1:0").expect("reserve closed port");
        let closed_url = format!("http://{}", closed_listener.local_addr().unwrap());
        drop(closed_listener);

        let local_dir = tempfile::tempdir().unwrap();
        let offline = CasBackedGoCacheBackend::with_timeout(
            DiskGoCacheBackend::new(local_dir.path()),
            Some(&closed_url),
            Duration::from_millis(500),
        )
        .with_trusted_verifying_keys([builder_vk])
        .with_signing_key(signing_key.clone());

        let action_id = [0xef_u8; 32];
        let body = b"offline-local-fallback-go-payload";
        let output_id = compute_output_sha256(body);
        let action_b64 = encode_go_id_b64(&action_id).unwrap();
        let output_b64 = encode_go_id_b64(&output_id).unwrap();
        let body_b64 = BASE64.encode(body);

        let transcript = format!(
            "{{\"ID\":1,\"Command\":\"get\",\"ActionID\":\"{action_b64}\"}}\n\
             {{\"ID\":2,\"Command\":\"put\",\"ActionID\":\"{action_b64}\",\"OutputID\":\"{output_b64}\",\"BodySize\":{}}}\n\
             \"{body_b64}\"\n\
             {{\"ID\":3,\"Command\":\"get\",\"ActionID\":\"{action_b64}\"}}\n\
             {{\"ID\":4,\"Command\":\"close\"}}\n",
            body.len()
        );
        let mut out = Vec::new();
        let stats = run_gocache_prog_session(
            Cursor::new(transcript.into_bytes()),
            &mut out,
            &offline,
            &GoCacheSessionConfig::default(),
        )
        .expect("offline session must fail open cleanly");
        assert_eq!(stats.gets, 2);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.puts, 1);
        assert_eq!(stats.corrupt_misses, 0);
        assert!(offline.cas_circuit_open(), "1st transport error must trip circuit breaker");
        assert_eq!(offline.stats().cas_errors, 1);
        assert_eq!(offline.stats().cas_put_errors, 0, "open circuit breaker must skip put in O(1)");
        assert_eq!(offline.stats().local_hits, 1);

        let resps = parse_session_responses(&out);
        assert!(resps[0].miss && resps[0].err.is_none());
        assert!(resps[1].err.is_none() && resps[1].disk_path.is_some());
        assert!(!resps[2].miss && resps[2].err.is_none());
        assert_eq!(fs::read(resps[2].disk_path.as_deref().unwrap()).unwrap(), body);

        // 2. UCAN-enforced CasHttpServer: unauthorized PUT (401) fails open locally without tripping the
        //    read circuit breaker, authorized UCAN PUT publishes signed mapping, and read-only Node B with
        //    trusted key gets 100% CAS hit.
        let cas_dir = tempfile::tempdir().unwrap();
        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_dir.path().to_path_buf())
            .expect("bind ucan CasHttpServer")
            .with_ucan_verifying_key(&vk_hex)
            .expect("configure ucan verifying key");
        let cas_url = format!("http://{}", server.local_addr());
        let handle = server.spawn().expect("spawn ucan CasHttpServer");

        let ro_dir = tempfile::tempdir().unwrap();
        let ro_node = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(ro_dir.path()), Some(&cas_url))
            .with_signing_key(signing_key.clone())
            .with_trusted_verifying_keys([builder_vk]);
        let ro_hit = ro_node
            .put_action_and_output(&action_id, &output_id, body)
            .expect("unauthorized CAS PUT must fail open to local disk");
        assert_eq!(fs::read(&ro_hit.disk_path).unwrap(), body);
        assert_eq!(ro_node.stats().cas_puts, 0);
        assert_eq!(ro_node.stats().cas_put_errors, 1);
        assert!(!ro_node.cas_circuit_open(), "401 auth rejection must not trip transport circuit breaker");

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let token = mint_ucan_token(&seed, &UcanPayload {
            schema: UCAN_SCHEMA_V1.to_string(),
            issuer_key_hex: vk_hex,
            audience: "gocache-writer".to_string(),
            capabilities: vec![UcanCapability::CasPut],
            resource_prefix: "/v1/cas/".to_string(),
            issued_at_secs: now.saturating_sub(30),
            expires_at_secs: now.saturating_add(300),
            nonce_hex: "0123456789abcdef0123456789abcdef".to_string(),
        })
        .expect("mint cas:put ucan");

        let writer_dir = tempfile::tempdir().unwrap();
        let writer = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(writer_dir.path()), Some(&cas_url))
            .with_ucan_token(token)
            .with_signing_key(signing_key);
        writer.put_action_and_output(&action_id, &output_id, body).expect("ucan-authorized put");
        assert_eq!(writer.stats().cas_puts, 1);
        assert_eq!(writer.stats().cas_put_errors, 0);

        let reader_dir = tempfile::tempdir().unwrap();
        let reader = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(reader_dir.path()), Some(&cas_url))
            .with_trusted_verifying_keys([builder_vk]);
        let fetched_action = reader.get_action(&action_id).unwrap().expect("read-only CAS hit");
        assert_eq!(fetched_action.output_id, output_id);
        let fetched_output = reader
            .get_output(&fetched_action.output_id, fetched_action.size, &fetched_action.blake3_hex)
            .unwrap()
            .expect("materialized local output");
        assert_eq!(fs::read(&fetched_output.disk_path).unwrap(), body);
        assert_eq!(reader.stats().cas_hits, 1);

        handle.shutdown();
    }

    #[test]
    fn cas_backed_rejects_unsigned_and_rogue_signed_mappings_fail_closed() {
        use crunch_rust_cache::cas_server::CasHttpServer;

        let cas_dir = tempfile::tempdir().unwrap();
        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_dir.path().to_path_buf())
            .expect("bind local CasHttpServer");
        let cas_url = format!("http://{}", server.local_addr());
        let handle = server.spawn().expect("spawn local CasHttpServer");

        let trusted_key = SigningKey::from_bytes(&[0x11_u8; 32]);
        let trusted_vk = trusted_key.verifying_key();
        let rogue_key = SigningKey::from_bytes(&[0x22_u8; 32]);

        let body = b"poisoned-go-artifact-body";
        let output_id = compute_output_sha256(body);
        let body_id = CasObjectId::from_bytes(body);
        CasHttpClient::default()
            .put_object(SocketAddr::V4(handle.local_addr()), &body_id, body)
            .expect("store body blob");

        let write_mapping_file = |action_id: &[u8], raw_json: &[u8]| {
            let mapping_key = derive_gocache_cas_mapping_key(action_id);
            let dir = cas_dir.path().join("keyed").join("rustc-cache").join(&mapping_key[..2]);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("{mapping_key}.json")), raw_json).unwrap();
        };

        // Case 1: Unsigned legacy mapping JSON (missing signer_verifying_key_hex & signature_hex).
        let unsigned_action = [0x01_u8; 32];
        let unsigned_action_b64 = encode_go_id_b64(&unsigned_action).unwrap();
        let output_b64 = encode_go_id_b64(&output_id).unwrap();
        let unsigned_json = serde_json::json!({
            "schema": GOCACHE_CAS_MAPPING_SCHEMA,
            "action_id": unsigned_action_b64,
            "output_id": output_b64,
            "body_blake3": body_id.as_str(),
            "size": body.len(),
        });
        write_mapping_file(&unsigned_action, &serde_json::to_vec(&unsigned_json).unwrap());

        // Case 2: Valid Ed25519 signature by an UNTRUSTED rogue builder key.
        let rogue_action = [0x02_u8; 32];
        let rogue_action_b64 = encode_go_id_b64(&rogue_action).unwrap();
        let rogue_mapping = sign_mapping_record(
            &rogue_key,
            rogue_action_b64.clone(),
            output_b64.clone(),
            body_id.as_str().to_string(),
            body.len() as u64,
            None,
        );
        write_mapping_file(&rogue_action, &serde_json::to_vec(&rogue_mapping).unwrap());

        // Case 3: Trusted key claimed, but signature bytes tampered.
        let bad_sig_action = [0x03_u8; 32];
        let bad_sig_action_b64 = encode_go_id_b64(&bad_sig_action).unwrap();
        let mut bad_sig_mapping = sign_mapping_record(
            &trusted_key,
            bad_sig_action_b64.clone(),
            output_b64.clone(),
            body_id.as_str().to_string(),
            body.len() as u64,
            None,
        );
        let mut sig_bytes = HEXLOWER.decode(bad_sig_mapping.signature_hex.as_bytes()).unwrap();
        sig_bytes[0] ^= 0xff;
        bad_sig_mapping.signature_hex = HEXLOWER.encode(&sig_bytes);
        write_mapping_file(&bad_sig_action, &serde_json::to_vec(&bad_sig_mapping).unwrap());

        let reader_dir = tempfile::tempdir().unwrap();
        let reader = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(reader_dir.path()), Some(&cas_url))
            .with_trusted_verifying_keys([trusted_vk]);

        let transcript = format!(
            "{{\"ID\":1,\"Command\":\"get\",\"ActionID\":\"{unsigned_action_b64}\"}}\n\
             {{\"ID\":2,\"Command\":\"get\",\"ActionID\":\"{rogue_action_b64}\"}}\n\
             {{\"ID\":3,\"Command\":\"get\",\"ActionID\":\"{bad_sig_action_b64}\"}}\n\
             {{\"ID\":4,\"Command\":\"close\"}}\n"
        );
        let mut out = Vec::new();
        let stats = run_gocache_prog_session(
            Cursor::new(transcript.into_bytes()),
            &mut out,
            &reader,
            &GoCacheSessionConfig::default(),
        )
        .expect("session with poisoned mappings");

        assert_eq!(stats.gets, 3);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.corrupt_misses, 3);
        assert_eq!(reader.stats().cas_corrupt_rejections, 3);
        assert!(!reader.cas_circuit_open(), "signature rejections must not trip transport circuit breaker");
        for resp in &parse_session_responses(&out)[..3] {
            assert!(resp.miss);
            assert!(resp.err.is_none());
        }
        assert!(!reader.local().output_path(&output_id).unwrap().exists());

        handle.shutdown();
    }

    #[test]
    fn cas_backed_empty_trusted_keys_disables_remote_reads_and_missing_signing_key_skips_puts() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting listener");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicU64::new(0));
        let stop_bg = Arc::clone(&stop);
        let attempts_bg = Arc::clone(&attempts);
        let server_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                if listener.accept().is_ok() {
                    attempts_bg.fetch_add(1, Ordering::Relaxed);
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let local_dir = tempfile::tempdir().unwrap();
        // No trusted_keys and no signing_key -> fail-closed local-only mode!
        let backend = CasBackedGoCacheBackend::new(DiskGoCacheBackend::new(local_dir.path()), Some(&url));
        assert!(!backend.cas_reads_enabled());
        assert!(!backend.cas_writes_enabled());
        assert!(!backend.cas_enabled());

        let action_id = [0x99_u8; 32];
        let body = b"local-only-when-unconfigured";
        let output_id = compute_output_sha256(body);
        let blake3_hex = compute_output_blake3_hex(body);

        assert!(backend.get_action(&action_id).unwrap().is_none());
        assert!(backend.get_output(&output_id, body.len() as u64, &blake3_hex).unwrap().is_none());
        let hit = backend.put_action_and_output(&action_id, &output_id, body).unwrap();
        assert_eq!(fs::read(&hit.disk_path).unwrap(), body);
        assert!(backend.get_action(&action_id).unwrap().is_some());

        stop.store(true, Ordering::Release);
        server_thread.join().unwrap();

        assert_eq!(attempts.load(Ordering::Relaxed), 0, "unconfigured host must make ZERO remote CAS network attempts");
        assert_eq!(backend.stats().cas_hits, 0);
        assert_eq!(backend.stats().cas_misses, 0);
        assert_eq!(backend.stats().cas_errors, 0);
        assert_eq!(backend.stats().cas_puts, 0);
        assert_eq!(backend.stats().cas_put_errors, 0);
        assert_eq!(backend.stats().local_hits, 1);
    }

    #[test]
    fn cas_backed_circuit_breaker_trips_on_first_error_so_subsequent_ten_misses_make_zero_network_attempts() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::thread;

        let trusted_vk = SigningKey::from_bytes(&[0x44_u8; 32]).verifying_key();

        // 1. Counting listener that immediately closes (transport EOF) on every accept.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting listener");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let accepts = Arc::new(AtomicU64::new(0));
        let stop_bg = Arc::clone(&stop);
        let accepts_bg = Arc::clone(&accepts);
        let server_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepts_bg.fetch_add(1, Ordering::Relaxed);
                        drop(stream);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
        });

        let local_dir = tempfile::tempdir().unwrap();
        let backend = CasBackedGoCacheBackend::with_timeout(
            DiskGoCacheBackend::new(local_dir.path()),
            Some(&url),
            Duration::from_millis(250),
        )
        .with_trusted_verifying_keys([trusted_vk]);

        // 1st miss hits the broken server and trips the circuit breaker.
        assert!(backend.get_action(&[0x01_u8; 32]).unwrap().is_none());
        assert!(backend.cas_circuit_open());
        assert_eq!(backend.stats().cas_errors, 1);

        // Subsequent 10 misses must make 0 network attempts and finish in O(1).
        for idx in 2_u8..=11_u8 {
            assert!(backend.get_action(&[idx; 32]).unwrap().is_none());
        }

        stop.store(true, Ordering::Release);
        server_thread.join().unwrap();

        assert_eq!(
            accepts.load(Ordering::Relaxed),
            1,
            "circuit breaker must prevent all network attempts after the 1st transport error"
        );
        assert_eq!(backend.stats().cas_errors, 1);

        // 2. Stalled listener enforces bounded total_deadline and trips circuit breaker.
        let stall_listener = TcpListener::bind("127.0.0.1:0").expect("bind stalled listener");
        let stall_addr = stall_listener.local_addr().unwrap();
        let stall_url = format!("http://{stall_addr}");
        let stall_accepts = Arc::new(AtomicU64::new(0));
        let stall_accepts_bg = Arc::clone(&stall_accepts);
        let release_stall = Arc::new(AtomicBool::new(false));
        let release_stall_bg = Arc::clone(&release_stall);
        let stall_thread = thread::spawn(move || {
            if let Ok((_held_stream, _)) = stall_listener.accept() {
                stall_accepts_bg.fetch_add(1, Ordering::Relaxed);
                while !release_stall_bg.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let stall_dir = tempfile::tempdir().unwrap();
        let stalled_backend = CasBackedGoCacheBackend::with_timeout(
            DiskGoCacheBackend::new(stall_dir.path()),
            Some(&stall_url),
            Duration::from_millis(120),
        )
        .with_total_deadline(Duration::from_millis(120))
        .with_trusted_verifying_keys([trusted_vk]);

        let t0 = Instant::now();
        assert!(stalled_backend.get_action(&[0xaa_u8; 32]).unwrap().is_none());
        let first_elapsed = t0.elapsed();
        assert!(
            first_elapsed < Duration::from_millis(1_000),
            "total request deadline must bound stalled CAS request, took {first_elapsed:?}"
        );
        assert!(stalled_backend.cas_circuit_open());

        let t1 = Instant::now();
        for idx in 1_u8..=10_u8 {
            assert!(stalled_backend.get_action(&[0xb0 + idx; 32]).unwrap().is_none());
        }
        let burst_elapsed = t1.elapsed();
        assert!(
            burst_elapsed < Duration::from_millis(100),
            "10 post-breaker misses must complete in O(1), took {burst_elapsed:?}"
        );

        release_stall.store(true, Ordering::Release);
        stall_thread.join().unwrap();
        assert_eq!(stall_accepts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn parse_trusted_keys_and_resolve_signing_key_helpers_fail_closed() {
        let sk_a = SigningKey::from_bytes(&[0x1a_u8; 32]);
        let sk_b = SigningKey::from_bytes(&[0x2b_u8; 32]);
        let vk_a_hex = HEXLOWER.encode(sk_a.verifying_key().as_bytes());
        let vk_b_hex = HEXLOWER.encode(sk_b.verifying_key().as_bytes());

        // Empty / whitespace -> empty trusted key map (fail-closed disabled).
        assert!(parse_gocache_trusted_keys("").unwrap().is_empty());
        assert!(parse_gocache_trusted_keys("   \t\n ").unwrap().is_empty());

        // Single and comma-separated lowercase hex keys.
        let parsed = parse_gocache_trusted_keys(&format!(" {vk_a_hex} , {vk_b_hex} ")).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get(&vk_a_hex), Some(&sk_a.verifying_key()));
        assert_eq!(parsed.get(&vk_b_hex), Some(&sk_b.verifying_key()));

        // Uppercase hex, empty comma entries, wrong length, and weak/small-order keys -> fail closed.
        assert!(parse_gocache_trusted_keys(&vk_a_hex.to_uppercase()).is_err());
        assert!(parse_gocache_trusted_keys(&format!("{vk_a_hex},")).is_err());
        assert!(parse_gocache_trusted_keys("deadbeef").is_err());
        let all_zero_weak_key = "00".repeat(ED25519_KEY_BYTES);
        let identity_weak_key = format!("01{}", "00".repeat(ED25519_KEY_BYTES - 1));
        for weak_hex in [all_zero_weak_key.as_str(), identity_weak_key.as_str()] {
            let err = parse_gocache_trusted_keys(weak_hex)
                .expect_err("weak/small-order Ed25519 verifying key must be rejected at parse time");
            assert!(err.to_string().contains("weak"), "expected weak-key error for {weak_hex}, got: {err}");
        }

        // Signing key loading: raw 32-byte and 64-hex (+ newline) files, precedence, and fail-closed
        // checks.
        let tmp = tempfile::tempdir().unwrap();
        let raw_key_path = tmp.path().join("raw.key");
        fs::write(&raw_key_path, sk_a.to_bytes()).unwrap();
        let hex_key_path = tmp.path().join("hex.key");
        fs::write(&hex_key_path, format!("{}\n", HEXLOWER.encode(&sk_b.to_bytes()))).unwrap();

        let creds_dir = tmp.path().join("creds");
        fs::create_dir(&creds_dir).unwrap();
        fs::write(creds_dir.join(IROH_SECRET_KEY_CREDENTIAL_NAME), sk_b.to_bytes()).unwrap();

        // Explicit key file overrides CREDENTIALS_DIRECTORY.
        let loaded_explicit =
            resolve_gocache_signing_key_with(Some(raw_key_path.to_str().unwrap()), Some(creds_dir.to_str().unwrap()))
                .unwrap()
                .expect("explicit key");
        assert_eq!(loaded_explicit.to_bytes(), sk_a.to_bytes());

        // Unset key file falls back to $CREDENTIALS_DIRECTORY/iroh-secret-key.
        let loaded_cred = resolve_gocache_signing_key_with(None, Some(creds_dir.to_str().unwrap()))
            .unwrap()
            .expect("credential key");
        assert_eq!(loaded_cred.to_bytes(), sk_b.to_bytes());

        // Hex key file with trailing newline loads cleanly.
        let loaded_hex = resolve_gocache_signing_key_with(Some(hex_key_path.to_str().unwrap()), None)
            .unwrap()
            .expect("hex key");
        assert_eq!(loaded_hex.to_bytes(), sk_b.to_bytes());

        // Empty explicit key file disables puts cleanly without falling through to CREDENTIALS_DIRECTORY.
        assert!(resolve_gocache_signing_key_with(Some(""), Some(creds_dir.to_str().unwrap())).unwrap().is_none());
        assert!(resolve_gocache_signing_key_with(None, None).unwrap().is_none());

        // Corrupt key file, relative path, and traversal fail closed.
        let bad_key = tmp.path().join("bad.key");
        fs::write(&bad_key, b"not-a-valid-key").unwrap();
        assert!(resolve_gocache_signing_key_with(Some(bad_key.to_str().unwrap()), None).is_err());
        assert!(resolve_gocache_signing_key_with(Some("relative/key"), None).is_err());
        assert!(resolve_gocache_signing_key_with(Some("/tmp/../etc/passwd"), None).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_key = tmp.path().join("sym.key");
            symlink(&raw_key_path, &sym_key).unwrap();
            assert!(resolve_gocache_signing_key_with(Some(sym_key.to_str().unwrap()), None).is_err());
        }
    }
}
