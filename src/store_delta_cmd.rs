//! Fail-closed `mantle store delta` CLI command (`plan`, `apply`, `verify`, `serve`, `pull`,
//! `sync`).
//!
//! Exposes `crunch_delta::FastCdcStoreTransfer` and
//! `crunch_delta::store_transfer::FastCdcPeerDeltaNegotiator` directly at the
//! `mantle store` CLI boundary for content-defined chunk delta planning,
//! BLAKE3/Merkle-verified reconstruction, dry-run envelope verification,
//! live `MPR1`/`MPD1` peer delta serve/pull transfers, and single-session
//! multi-object batch sync over TCP or Ed25519-authenticated QUIC/TLS 1.3
//! (`ALPN /onix/mantle-delta/1`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use clap::Subcommand;
use clap::ValueEnum;
use crunch_delta::FastCdcStoreTransfer;
use crunch_delta::MAX_STORE_DELTA_PAYLOAD_BYTES;
use crunch_delta::StoreDeltaTransferEnvelope;
use crunch_delta::StoreDeltaTransferRequest;
use crunch_delta::StoreDeltaTransferTelemetry;
use crunch_delta::store_transfer::DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS;
use crunch_delta::store_transfer::FastCdcPeerDeltaNegotiator;
use crunch_delta::store_transfer::MAX_PEER_DELTA_SAVINGS_BPS;
use crunch_delta::store_transfer::PeerDeltaFallbackReason;
use crunch_delta::store_transfer::PeerDeltaPullRequest;
use crunch_delta::store_transfer::PeerDeltaTransferMode;
use crunch_delta::store_transfer::PeerDeltaWireFrame;
use crunch_delta::store_transfer::read_peer_delta_request;
use crunch_delta::store_transfer::write_peer_delta_frame;
use crunch_glue::capabilities::CatalogLock;
use crunch_glue::capabilities::CatalogSystem;
use crunch_rust_cache::cas_iroh::MAX_CONCURRENT_STREAMS_PER_QUIC_CONN;
use crunch_rust_cache::cas_iroh::QuicAlpnConnection;
use crunch_rust_cache::cas_iroh::QuicAlpnServer;
use crunch_rust_cache::cas_iroh::QuicAlpnStream;
use crunch_rust_cache::cas_iroh::bind_quic_alpn_server_from_key_file;
use crunch_rust_cache::cas_iroh::connect_quic_alpn_bi;
use crunch_rust_cache::cas_iroh::connect_quic_alpn_session;
use crunch_rust_cache_core::cas_http::IROH_DELTA_ALPN;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_hex;
use futures::StreamExt as _;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use snix_castore::blobservice::BlobService;
use snix_castore::directoryservice::DirectoryService;
use snix_store::pathinfoservice::PathInfoService;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::errors::RunError;

/// Parts-per-million scale (`1_000_000` ppm == `100.0000%`).
const WIRE_RATIO_PPM_SCALE: u128 = 1_000_000;
/// Conservative upper expansion factor for JSON-encoded byte arrays (`u8` elements).
const ENVELOPE_JSON_EXPANSION_FACTOR: u64 = 6;
/// Fixed JSON metadata overhead bound for serialized delta envelopes (4 MiB).
const ENVELOPE_JSON_OVERHEAD_BYTES: u64 = 4 * 1024 * 1024;
/// Expected lowercase hex string length for a 32-byte BLAKE3 digest.
const BLAKE3_HEX_LEN: usize = 64;
/// Byte length of a raw BLAKE3 digest.
const BLAKE3_DIGEST_BYTES: usize = 32;
/// Maximum number of per-request telemetry entries retained in `StoreDeltaServeReport`.
const MAX_RECORDED_SERVE_REQUESTS: usize = 1_024;
/// Maximum permitted size of a `mantle store delta sync` JSON manifest file (4 MiB).
const MAX_SYNC_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum permitted size of a `mantle store delta sync --from-catalog` JSON file (16 MiB).
const MAX_SYNC_CATALOG_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum permitted number of entries in a single `mantle store delta sync` manifest or catalog.
const MAX_SYNC_MANIFEST_ITEMS: usize = 4_096;
/// Maximum number of entries scanned from `--basis-dir` during catalog-driven delta sync.
const MAX_BASIS_DIR_ENTRIES: usize = 65_536;
/// Maximum bidirectional streams served on a single QUIC peer connection.
const MAX_STREAMS_PER_QUIC_CONNECTION: u64 = 4_096;
/// Maximum bounded concurrent pipelined streams for `mantle store delta sync` (`1..=8`).
pub const MAX_SYNC_CONCURRENCY: usize = MAX_CONCURRENT_STREAMS_PER_QUIC_CONN;
/// Default sequential stream concurrency for `mantle store delta sync`.
const DEFAULT_SYNC_CONCURRENCY: usize = 1;
/// Per-connection I/O timeout for `MPR1`/`MPD1` peer delta requests (seconds).
const PEER_DELTA_IO_TIMEOUT_SECS: u64 = 30;
/// Client transfer timeout for `mantle store delta pull` and per-object `sync` streams (seconds).
const PEER_DELTA_PULL_TIMEOUT_SECS: u64 = 120;
/// Bounded server-side drain timeout after finishing a QUIC response stream (seconds).
const QUIC_SERVE_DRAIN_TIMEOUT_SECS: u64 = 2;
/// Bounded wait timeout when acquiring the local store mutation lock for `--import-store` (ms).
const STORE_DELTA_LOCK_WAIT_TIMEOUT_MS: u64 = 300_000;
/// Maximum `PathInfo` records scanned at `serve --from-catalog` startup when indexing
/// previous-generation basis candidates for same-package FastCDC delta negotiation.
const MAX_STORE_BASIS_PATHINFO_SCAN: usize = 100_000;
/// Maximum previous-generation basis store paths retained per catalog package name.
const MAX_STORE_BASIS_CANDIDATES_PER_PACKAGE: usize = 8;
/// Cap on initial upfront buffer allocation when exporting a NAR in memory (1 MiB).
const MAX_NAR_EXPORT_INITIAL_CAPACITY_BYTES: usize = 1024 * 1024;
/// Default bounded in-memory verified-NAR LRU cache size in MiB for `mantle store delta serve`.
pub const DEFAULT_SERVE_NAR_CACHE_MB: u64 = 256;
/// Maximum permitted in-memory verified-NAR LRU cache size in MiB (`4 GiB`).
pub const MAX_SERVE_NAR_CACHE_MB: u64 = 4_096;
/// Default maximum number of concurrent peer connections served simultaneously by
/// `mantle store delta serve`.
pub const DEFAULT_SERVE_MAX_CONCURRENT_PEERS: usize = 4;
/// Maximum permitted number of concurrent peer connections served simultaneously by
/// `mantle store delta serve`.
pub const MAX_SERVE_MAX_CONCURRENT_PEERS: usize = 16;
/// Minimum permitted periodic telemetry flush interval in seconds for `mantle store delta serve`.
pub const MIN_SERVE_STATS_INTERVAL_SECS: u64 = 1;
/// Maximum permitted periodic telemetry flush interval in seconds (`24h`) for
/// `mantle store delta serve`.
pub const MAX_SERVE_STATS_INTERVAL_SECS: u64 = 86_400;
/// Canonical JSONL schema identifier emitted on stderr by
/// `mantle store delta serve --stats-interval-secs`.
pub const SERVE_STATS_SCHEMA: &str = "mantle.store-delta-serve-stats.v1";
/// Maximum bounded single-flight retry iterations if a leader aborts before publishing.
const MAX_SINGLE_FLIGHT_WAIT_ATTEMPTS: usize = 2;
/// Bytes per MiB (`1024 * 1024`).
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Wire transport for `mantle store delta serve` and `mantle store delta pull`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreDeltaTransport {
    /// Plain TCP transport (default, backwards-compatible).
    #[default]
    Tcp,
    /// Ed25519-authenticated QUIC/TLS 1.3 transport over ALPN `/onix/mantle-delta/1`.
    Quic,
}

impl StoreDeltaTransport {
    /// Canonical lowercase transport label (`"tcp"` or `"quic"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Quic => "quic",
        }
    }
}

/// Subcommands under `mantle store delta`.
#[derive(Subcommand, Debug, Clone)]
pub enum StoreDeltaAction {
    /// Plan a verified FastCDC chunk delta envelope from a base file to a target file
    Plan {
        /// Base artifact file already present on the receiver
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Target artifact file to encode as a verified delta
        #[arg(long, value_name = "FILE")]
        target: PathBuf,

        /// Output path for the canonical serialized delta envelope JSON
        #[arg(long, value_name = "ENVELOPE_FILE")]
        output: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
    /// Verify and apply a FastCDC delta envelope against a local base file
    Apply {
        /// Local base artifact file to reconstruct from
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Serialized FastCDC delta envelope JSON file
        #[arg(long, value_name = "ENVELOPE_FILE")]
        delta: PathBuf,

        /// Output path written only after cryptographic verification succeeds
        #[arg(long, value_name = "TARGET_FILE")]
        output: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
    /// Dry-run cryptographic verification of a FastCDC delta envelope against a base file
    Verify {
        /// Local base artifact file to verify against
        #[arg(long, value_name = "FILE")]
        base: PathBuf,

        /// Serialized FastCDC delta envelope JSON file
        #[arg(long, value_name = "ENVELOPE_FILE")]
        delta: PathBuf,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,
    },
    /// Serve BLAKE3-indexed blobs or live Mantle store NARs over TCP or Ed25519-authenticated QUIC
    /// using the MPR1/MPD1 FastCDC peer delta protocol
    Serve {
        /// Listen address (`HOST:PORT`)
        #[arg(long, value_name = "HOST:PORT")]
        listen: String,

        /// Directory containing BLAKE3-indexed blobs (`<store-dir>/<64-hex>`). Required unless
        /// `--from-catalog` is provided; when combined with `--from-catalog`, checked first as a
        /// read-only on-disk blob cache before exporting from the live Mantle store.
        #[arg(long = "store-dir", value_name = "DIR", required_unless_present = "from_catalog")]
        store_dir: Option<PathBuf>,

        /// Path to an OnixOS/Mantle `CatalogLock` JSON file (`schema_version = 1`) mapping BLAKE3
        /// digests to local Mantle store paths for live read-only on-demand NAR serving
        #[arg(
            long = "from-catalog",
            value_name = "CATALOG_JSON",
            required_unless_present = "store_dir"
        )]
        from_catalog: Option<PathBuf>,

        /// Optional target architecture (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`,
        /// `x86_64-darwin`, or canonical Nickel enum tag) that must match the catalog lock's
        /// `system` field (fail-closed cross-arch guard)
        #[arg(long = "system", value_name = "SYSTEM", requires = "from_catalog")]
        system: Option<String>,

        /// Wire transport (`tcp` or `quic`; default: `tcp`)
        #[arg(long, value_enum, default_value_t = StoreDeltaTransport::Tcp)]
        transport: StoreDeltaTransport,

        /// Optional Ed25519 signing key file (32 raw bytes or 64-hex) for `--transport quic`
        /// (ephemeral key generated if omitted)
        #[arg(long = "secret-key-file", value_name = "PATH")]
        secret_key_file: Option<PathBuf>,

        /// Optional bounded request count before graceful shutdown (unlimited if omitted)
        #[arg(long = "max-requests", value_name = "COUNT")]
        max_requests: Option<u64>,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,

        /// Minimum savings floor in basis points (`0..=10000`) required to stream a delta
        #[arg(long = "min-savings-bps", value_name = "BPS")]
        min_savings_bps: Option<u16>,

        /// Bounded in-memory LRU cache budget in MiB for verified NARs/blobs (`0` disables
        /// caching; default: `256`, max: `4096`)
        #[arg(long = "nar-cache-mb", value_name = "MIB", default_value_t = DEFAULT_SERVE_NAR_CACHE_MB)]
        nar_cache_mb: u64,

        /// Maximum number of concurrent peer connections served simultaneously (`1..=16`;
        /// default: `4`)
        #[arg(
            long = "max-concurrent-peers",
            value_name = "N",
            default_value_t = DEFAULT_SERVE_MAX_CONCURRENT_PEERS
        )]
        max_concurrent_peers: usize,

        /// Optional interval in seconds (`1..=86400`) to emit 1-line JSONL telemetry snapshots on
        /// stderr while serving (disabled if omitted)
        #[arg(long = "stats-interval-secs", value_name = "SECS")]
        stats_interval_secs: Option<u64>,
    },
    /// Pull and cryptographically verify a target blob over TCP or Ed25519-authenticated QUIC using
    /// MPR1/MPD1 FastCDC delta negotiation
    Pull {
        /// Remote peer address (`HOST:PORT`)
        #[arg(long, value_name = "HOST:PORT")]
        from: String,

        /// Expected 64-character lowercase hex BLAKE3 digest of the target blob
        #[arg(long = "target-digest", value_name = "B3_HEX")]
        target_digest: String,

        /// Output path written atomically only after cryptographic verification succeeds
        #[arg(long, value_name = "FILE")]
        output: PathBuf,

        /// Wire transport (`tcp` or `quic`; default: `tcp`)
        #[arg(long, value_enum, default_value_t = StoreDeltaTransport::Tcp)]
        transport: StoreDeltaTransport,

        /// Expected 64-character lowercase hex Ed25519 endpoint ID of the peer (required for
        /// `--transport quic`)
        #[arg(long = "endpoint-id", value_name = "ED25519_HEX")]
        endpoint_id: Option<String>,

        /// Optional local base artifact file to negotiate a FastCDC chunk delta against
        #[arg(long, value_name = "FILE")]
        base: Option<PathBuf>,

        /// Maximum permitted payload size in bytes (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,

        /// Minimum bandwidth savings in basis points (`0..=10000`) required to stream a delta
        #[arg(long = "min-savings-bps", value_name = "BPS")]
        min_savings_bps: Option<u16>,
    },
    /// Synchronize a manifest or OnixOS `CatalogLock` JSON of BLAKE3-indexed blobs over a single
    /// Ed25519-authenticated QUIC session (or TCP fallback) using MPR1/MPD1 FastCDC delta
    /// negotiation
    Sync {
        /// Remote peer address (`HOST:PORT`)
        #[arg(long, value_name = "HOST:PORT")]
        addr: String,

        /// Path to a JSON array manifest of `{ "object_id", "basis", "output" }` sync entries
        #[arg(
            long,
            value_name = "MANIFEST_JSON",
            conflicts_with = "from_catalog",
            required_unless_present = "from_catalog"
        )]
        manifest: Option<PathBuf>,

        /// Path to an OnixOS/Mantle `CatalogLock` JSON file (`schema_version = 1`)
        #[arg(
            long = "from-catalog",
            value_name = "CATALOG_JSON",
            conflicts_with = "manifest",
            required_unless_present = "manifest",
            requires = "output_dir"
        )]
        from_catalog: Option<PathBuf>,

        /// Output directory where verified catalog objects are atomically persisted under their
        /// validated store basename (required with `--from-catalog`)
        #[arg(
            long = "output-dir",
            value_name = "DIR",
            requires = "from_catalog",
            conflicts_with = "manifest"
        )]
        output_dir: Option<PathBuf>,

        /// Optional directory of local previous/basis files matched by exact store basename or
        /// `*-<package>` name prefix for FastCDC delta / identical short-circuiting
        #[arg(
            long = "basis-dir",
            value_name = "DIR",
            requires = "from_catalog",
            conflicts_with = "manifest"
        )]
        basis_dir: Option<PathBuf>,

        /// Automatically discover exact or same-package previous-generation basis NARs from the
        /// local Mantle store (read-only pre-network scan; `--basis-dir` takes precedence if both
        /// are specified)
        #[arg(long = "basis-from-store", requires = "from_catalog", conflicts_with = "manifest")]
        basis_from_store: bool,

        /// Optional target architecture (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`,
        /// `x86_64-darwin`, or canonical Nickel enum tag) that must match the catalog lock's
        /// `system` field (fail-closed cross-arch guard)
        #[arg(long, value_name = "SYSTEM", requires = "from_catalog", conflicts_with = "manifest")]
        system: Option<String>,

        /// Optional repeatable package key filter when using `--from-catalog` (fails closed if any
        /// requested package is absent from the catalog)
        #[arg(
            long = "package",
            value_name = "NAME",
            requires = "from_catalog",
            conflicts_with = "manifest"
        )]
        packages: Vec<String>,

        /// Wire transport (`quic` or `tcp`; default: `quic`)
        #[arg(long, value_enum, default_value_t = StoreDeltaTransport::Quic)]
        transport: StoreDeltaTransport,

        /// Expected 64-character lowercase hex Ed25519 endpoint ID of the peer (required for
        /// `--transport quic`)
        #[arg(long = "endpoint-id", value_name = "ED25519_HEX")]
        endpoint_id: Option<String>,

        /// Maximum permitted payload size in bytes per object (default: 64 MiB)
        #[arg(long = "max-payload-bytes", value_name = "BYTES")]
        max_payload_bytes: Option<u64>,

        /// Minimum bandwidth savings in basis points (`0..=10000`) required to stream a delta
        #[arg(long = "min-savings-bps", value_name = "BPS")]
        min_savings_bps: Option<u16>,

        /// Maximum concurrent pipelined streams over the single QUIC session (`1..=8`; default:
        /// `1`)
        #[arg(long, default_value_t = DEFAULT_SYNC_CONCURRENCY, value_name = "COUNT")]
        concurrency: usize,

        /// After all synced catalog NARs verify BLAKE3/Merkle integrity, open the local Mantle
        /// store once and batch-import and materialize every synced catalog NAR
        #[arg(long, requires = "from_catalog", conflicts_with = "manifest")]
        import_store: bool,
    },
}

/// Configuration for `mantle store delta serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDeltaServeConfig {
    pub listen: String,
    pub store_dir: Option<PathBuf>,
    pub from_catalog: Option<PathBuf>,
    pub system: Option<String>,
    pub transport: StoreDeltaTransport,
    pub secret_key_file: Option<PathBuf>,
    pub max_requests: Option<u64>,
    pub max_payload_bytes: Option<u64>,
    pub min_savings_bps: Option<u16>,
    pub nar_cache_mb: u64,
    pub max_concurrent_peers: usize,
    pub stats_interval_secs: Option<u64>,
}

/// Configuration for `mantle store delta pull`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDeltaPullConfig {
    pub from: String,
    pub target_digest: String,
    pub output: PathBuf,
    pub transport: StoreDeltaTransport,
    pub endpoint_id: Option<String>,
    pub base: Option<PathBuf>,
    pub max_payload_bytes: Option<u64>,
    pub min_savings_bps: Option<u16>,
}

/// Configuration for `mantle store delta sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDeltaSyncConfig {
    pub addr: String,
    pub manifest: Option<PathBuf>,
    pub from_catalog: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub basis_dir: Option<PathBuf>,
    pub basis_from_store: bool,
    pub system: Option<String>,
    pub packages: Vec<String>,
    pub transport: StoreDeltaTransport,
    pub endpoint_id: Option<String>,
    pub max_payload_bytes: Option<u64>,
    pub min_savings_bps: Option<u16>,
    pub concurrency: usize,
    pub import_store: bool,
}

/// Local Mantle store target used when `mantle store delta sync --import-store` is enabled.
#[derive(Debug, Clone)]
pub struct StoreImportTarget {
    pub output_dir: PathBuf,
    pub state_dir: PathBuf,
    pub backend: crunch_store::StoreBackend,
    pub store_dir: String,
    pub base_state_dirs: Vec<PathBuf>,
    pub source_admission: Option<Arc<dyn crunch_store::StoreSourceAdmission>>,
}

/// Single object entry in a `mantle store delta sync --manifest` JSON array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreDeltaSyncManifestEntry {
    pub object_id: String,
    #[serde(default)]
    pub basis: Option<PathBuf>,
    pub output: PathBuf,
}

/// Deterministic telemetry report emitted by `mantle store delta {plan,apply,verify}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaReport {
    pub action: String,
    pub source_blake3: String,
    pub target_blake3: String,
    pub chunk_merkle_root: String,
    pub target_bytes: u64,
    pub wire_bytes: u64,
    pub reused_bytes: u64,
    pub wire_ratio_ppm: u64,
    pub savings_bps: u16,
    pub reused_chunks: u64,
    pub transferred_chunks: u64,
    pub total_chunks: u64,
    pub envelope_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(rename = "verified")]
    pub is_verified: bool,
}

/// Structured per-request telemetry emitted by `mantle store delta serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaServeRequestReport {
    pub mode: PeerDeltaTransferMode,
    pub target_blake3: String,
    pub source_blake3: Option<String>,
    pub target_bytes: u64,
    pub wire_bytes: u64,
    pub framed_wire_bytes: u64,
    pub wire_ratio_ppm: u64,
    pub savings_bps: u16,
    pub fallback_reason: Option<PeerDeltaFallbackReason>,
}

/// Deterministic summary report emitted by `mantle store delta serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaServeReport {
    pub action: String,
    pub transport: StoreDeltaTransport,
    pub listen_addr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpn: Option<String>,
    pub store_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_entries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_backed_exports: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nar_cache_hits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nar_cache_evictions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_flight_coalesced: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_peers: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_concurrent_peers: Option<u64>,
    pub accepted_connections: u64,
    pub served_requests: u64,
    pub failed_requests: u64,
    pub requests: Vec<StoreDeltaServeRequestReport>,
}

/// Bounded 1-line JSONL telemetry snapshot emitted periodically on stderr by
/// `mantle store delta serve --stats-interval-secs <N>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaServeStatsSnapshot {
    pub schema: String,
    pub accepted_connections: u64,
    pub served_requests: u64,
    pub failed_requests: u64,
    pub active_peers: u64,
    pub peak_concurrent_peers: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_backed_exports: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nar_cache_hits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nar_cache_evictions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_flight_coalesced: Option<u64>,
}

/// Deterministic telemetry report emitted by `mantle store delta pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaPullReport {
    pub action: String,
    pub transport: StoreDeltaTransport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpn: Option<String>,
    pub mode: PeerDeltaTransferMode,
    pub target_blake3: String,
    pub source_blake3: Option<String>,
    pub target_bytes: u64,
    pub wire_bytes: u64,
    pub framed_wire_bytes: u64,
    pub wire_ratio_ppm: u64,
    pub framed_wire_ratio_ppm: u64,
    pub savings_bps: u16,
    pub fallback_reason: Option<PeerDeltaFallbackReason>,
    pub output_path: String,
    #[serde(rename = "verified")]
    pub is_verified: bool,
}

/// Per-object telemetry item inside [`StoreDeltaSyncReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreDeltaSyncItemReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub object_id: String,
    pub mode: PeerDeltaTransferMode,
    pub raw_bytes: u64,
    pub wire_bytes: u64,
    pub framed_wire_bytes: u64,
    pub blake3: crunch_store::Blake3Hex,
    pub output: String,
    pub savings_bps: u16,
    pub fallback_reason: Option<PeerDeltaFallbackReason>,
    #[serde(rename = "verified")]
    pub is_verified: bool,
}

/// Summary of post-sync local Mantle store NAR ingestion and materialization when `--import-store`
/// is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDeltaImportReport(pub crunch_store::CatalogNarImportReport);

impl std::ops::Deref for StoreDeltaImportReport {
    type Target = crunch_store::CatalogNarImportReport;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for StoreDeltaImportReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut state = serializer.serialize_struct("StoreDeltaImportReport", 4)?;
        state.serialize_field("imported_count", &self.0.imported_count)?;
        state.serialize_field("skipped_already_present_count", &self.0.skipped_already_present_count)?;
        state.serialize_field("total_nar_bytes", &self.0.total_nar_bytes)?;
        state.serialize_field("imported_store_paths", &self.0.imported_store_paths)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for StoreDeltaImportReport {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map: BTreeMap<String, serde_json::Value> = BTreeMap::deserialize(deserializer)?;
        let imported_count = serde_json::from_value(
            map.remove("imported_count").ok_or_else(|| serde::de::Error::missing_field("imported_count"))?,
        )
        .map_err(serde::de::Error::custom)?;
        let skipped_already_present_count = serde_json::from_value(
            map.remove("skipped_already_present_count")
                .ok_or_else(|| serde::de::Error::missing_field("skipped_already_present_count"))?,
        )
        .map_err(serde::de::Error::custom)?;
        let total_nar_bytes = serde_json::from_value(
            map.remove("total_nar_bytes").ok_or_else(|| serde::de::Error::missing_field("total_nar_bytes"))?,
        )
        .map_err(serde::de::Error::custom)?;
        let imported_store_paths = serde_json::from_value(
            map.remove("imported_store_paths")
                .ok_or_else(|| serde::de::Error::missing_field("imported_store_paths"))?,
        )
        .map_err(serde::de::Error::custom)?;
        Ok(Self(crunch_store::CatalogNarImportReport {
            imported_count,
            skipped_already_present_count,
            total_nar_bytes,
            imported_store_paths,
        }))
    }
}

/// Deterministic summary report emitted by `mantle store delta sync`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreDeltaSyncReport {
    pub action: String,
    pub transport: StoreDeltaTransport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_packages_selected: Option<usize>,
    pub concurrency: usize,
    pub handshake_count: u64,
    pub total_objects: u64,
    pub identical_count: u64,
    pub delta_count: u64,
    pub full_count: u64,
    pub raw_bytes_total: u64,
    pub wire_bytes_total: u64,
    pub framed_wire_bytes_total: u64,
    pub wire_ratio: f64,
    pub wire_ratio_ppm: u64,
    pub bytes_saved: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_basis_hits: Option<u64>,
    pub items: Vec<StoreDeltaSyncItemReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_import: Option<StoreDeltaImportReport>,
}

/// Execute `mantle store delta <action>` and emit deterministic human or JSON output.
pub fn run(action: StoreDeltaAction, is_json_output: bool) -> Result<(), RunError> {
    run_with_store_target(action, None, is_json_output)
}

/// Execute `mantle store delta <action>` with an optional local Mantle store target for
/// `sync --import-store`.
pub fn run_with_store_target(
    action: StoreDeltaAction,
    store_target: Option<&StoreImportTarget>,
    is_json_output: bool,
) -> Result<(), RunError> {
    match action {
        StoreDeltaAction::Plan { .. } | StoreDeltaAction::Apply { .. } | StoreDeltaAction::Verify { .. } => {
            let report = execute_action(&action)?;
            let rendered = render_report(&report, is_json_output)?;
            debug_assert!(!rendered.is_empty());
            debug_assert!(rendered.ends_with('\n'));
            write_stdout_output(rendered.as_bytes())
        }
        StoreDeltaAction::Serve { .. } | StoreDeltaAction::Pull { .. } | StoreDeltaAction::Sync { .. } => {
            let runtime =
                tokio::runtime::Runtime::new().map_err(|err| RunError::Internal(format!("tokio runtime: {err}")))?;
            runtime.block_on(run_async_with_store_target(action, store_target, is_json_output))
        }
    }
}

/// Async execution entrypoint for `mantle store delta <action>`.
pub async fn run_async(action: StoreDeltaAction, is_json_output: bool) -> Result<(), RunError> {
    run_async_with_store_target(action, None, is_json_output).await
}

/// Async execution entrypoint for `mantle store delta <action>` with an optional local Mantle
/// store target for `sync --import-store`.
pub async fn run_async_with_store_target(
    action: StoreDeltaAction,
    store_target: Option<&StoreImportTarget>,
    is_json_output: bool,
) -> Result<(), RunError> {
    let rendered = match action {
        StoreDeltaAction::Plan { .. } | StoreDeltaAction::Apply { .. } | StoreDeltaAction::Verify { .. } => {
            let report = execute_action(&action)?;
            render_report(&report, is_json_output)?
        }
        StoreDeltaAction::Serve {
            listen,
            store_dir,
            from_catalog,
            system,
            transport,
            secret_key_file,
            max_requests,
            max_payload_bytes,
            min_savings_bps,
            nar_cache_mb,
            max_concurrent_peers,
            stats_interval_secs,
        } => {
            let config = StoreDeltaServeConfig {
                listen,
                store_dir,
                from_catalog,
                system,
                transport,
                secret_key_file,
                max_requests,
                max_payload_bytes,
                min_savings_bps,
                nar_cache_mb,
                max_concurrent_peers,
                stats_interval_secs,
            };
            let report = execute_serve_with_store_target(&config, store_target).await?;
            render_serve_report(&report, is_json_output)?
        }
        StoreDeltaAction::Pull {
            from,
            target_digest,
            output,
            transport,
            endpoint_id,
            base,
            max_payload_bytes,
            min_savings_bps,
        } => {
            let config = StoreDeltaPullConfig {
                from,
                target_digest,
                output,
                transport,
                endpoint_id,
                base,
                max_payload_bytes,
                min_savings_bps,
            };
            let report = execute_pull(&config).await?;
            render_pull_report(&report, is_json_output)?
        }
        StoreDeltaAction::Sync {
            addr,
            manifest,
            from_catalog,
            output_dir,
            basis_dir,
            basis_from_store,
            system,
            packages,
            transport,
            endpoint_id,
            max_payload_bytes,
            min_savings_bps,
            concurrency,
            import_store,
        } => {
            let config = StoreDeltaSyncConfig {
                addr,
                manifest,
                from_catalog,
                output_dir,
                basis_dir,
                basis_from_store,
                system,
                packages,
                transport,
                endpoint_id,
                max_payload_bytes,
                min_savings_bps,
                concurrency,
                import_store,
            };
            let report = execute_sync_with_store_import(&config, store_target).await?;
            render_sync_report(&report, is_json_output)?
        }
    };
    debug_assert!(!rendered.is_empty());
    debug_assert!(rendered.ends_with('\n'));
    write_stdout_output(rendered.as_bytes())
}

/// Execute a local envelope `StoreDeltaAction` (`plan`, `apply`, `verify`) and return its report.
pub fn execute_action(action: &StoreDeltaAction) -> Result<StoreDeltaReport, RunError> {
    match action {
        StoreDeltaAction::Plan {
            base,
            target,
            output,
            max_payload_bytes,
        } => execute_plan(base, target, output, *max_payload_bytes),
        StoreDeltaAction::Apply {
            base,
            delta,
            output,
            max_payload_bytes,
        } => execute_apply(base, delta, output, *max_payload_bytes),
        StoreDeltaAction::Verify {
            base,
            delta,
            max_payload_bytes,
        } => execute_verify(base, delta, *max_payload_bytes),
        StoreDeltaAction::Serve { .. } | StoreDeltaAction::Pull { .. } | StoreDeltaAction::Sync { .. } => {
            Err(RunError::Internal(
                "network store delta actions require execute_serve/execute_pull/execute_sync or run_async".to_string(),
            ))
        }
    }
}

/// Bind a TCP listener for `mantle store delta serve`.
pub async fn bind_delta_listener(listen: &str) -> Result<TcpListener, RunError> {
    let trimmed = listen.trim();
    if trimmed.is_empty() {
        return Err(RunError::Internal("--listen address must not be empty".to_string()));
    }
    let listener = TcpListener::bind(trimmed)
        .await
        .map_err(|err| RunError::Internal(format!("binding store delta TCP listener on {trimmed}: {err}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| RunError::Internal(format!("inspecting bound store delta TCP address: {err}")))?;
    debug_assert!(!trimmed.is_empty());
    debug_assert!(local_addr.port() > 0);
    Ok(listener)
}

/// Bind an Ed25519-authenticated QUIC/TLS 1.3 listener on ALPN `/onix/mantle-delta/1`
/// for `mantle store delta serve --transport quic`.
///
/// Must be called from within an active Tokio runtime context.
pub fn bind_quic_delta_server(listen: &str, secret_key_file: Option<&Path>) -> Result<QuicAlpnServer, RunError> {
    let trimmed = listen.trim();
    if trimmed.is_empty() {
        return Err(RunError::Internal("--listen address must not be empty".to_string()));
    }
    let addr = trimmed
        .parse::<SocketAddr>()
        .map_err(|err| RunError::Internal(format!("parsing store delta QUIC --listen address '{trimmed}': {err}")))?;
    let server = bind_quic_alpn_server_from_key_file(addr, secret_key_file, IROH_DELTA_ALPN)
        .map_err(|err| RunError::Internal(format!("binding store delta QUIC server on {trimmed}: {err}")))?;
    debug_assert_eq!(server.alpn(), IROH_DELTA_ALPN);
    debug_assert!(server.local_addr().port() > 0);
    Ok(server)
}

/// Execute `mantle store delta serve`, binding a TCP or Ed25519-authenticated QUIC listener
/// and serving `MPR1`/`MPD1` peer delta requests.
pub async fn execute_serve(config: &StoreDeltaServeConfig) -> Result<StoreDeltaServeReport, RunError> {
    execute_serve_with_store_target(config, None).await
}

/// Execute `mantle store delta serve` with an optional local Mantle store target used when
/// `config.from_catalog` is enabled.
///
/// Opens `StoreHandle` at most ONCE in strictly read-only mode (never acquiring
/// `StoreMutationGuard`) before binding the TCP/QUIC listener, and fails closed on invalid
/// catalogs, unknown digests, oversized NARs, or BLAKE3/SHA-256 verification mismatches.
pub async fn execute_serve_with_store_target(
    config: &StoreDeltaServeConfig,
    store_target: Option<&StoreImportTarget>,
) -> Result<StoreDeltaServeReport, RunError> {
    let backing = prepare_serve_backing(config, store_target).await?;
    let report = match config.transport {
        StoreDeltaTransport::Tcp => {
            let listener = bind_delta_listener(&config.listen).await?;
            serve_on_listener_with_backing(listener, config, backing).await?
        }
        StoreDeltaTransport::Quic => {
            let server = bind_quic_delta_server(&config.listen, config.secret_key_file.as_deref())?;
            serve_on_quic_server_with_backing(server, config, backing).await?
        }
    };
    debug_assert_eq!(report.action, "serve");
    debug_assert!(report.requests.len() <= MAX_RECORDED_SERVE_REQUESTS);
    Ok(report)
}

/// Serve `MPR1`/`MPD1` peer delta requests on an already-bound `TcpListener`.
pub async fn serve_on_listener(
    listener: TcpListener,
    config: &StoreDeltaServeConfig,
) -> Result<StoreDeltaServeReport, RunError> {
    serve_on_listener_with_store_target(listener, config, None).await
}

/// Serve `MPR1`/`MPD1` peer delta requests on an already-bound `TcpListener` with an optional
/// local Mantle store target for `--from-catalog` live NAR serving.
pub async fn serve_on_listener_with_store_target(
    listener: TcpListener,
    config: &StoreDeltaServeConfig,
    store_target: Option<&StoreImportTarget>,
) -> Result<StoreDeltaServeReport, RunError> {
    let backing = prepare_serve_backing(config, store_target).await?;
    serve_on_listener_with_backing(listener, config, backing).await
}

struct ServeCoordinator {
    max_requests: Option<u64>,
    claimed_slots: AtomicU64,
    shutdown_requested: AtomicBool,
    stop_notify: Notify,
    active_peers: AtomicU64,
    peak_peers: AtomicU64,
    accepted_connections: AtomicU64,
    served_requests: AtomicU64,
    failed_requests: AtomicU64,
}

impl ServeCoordinator {
    fn new(max_requests: Option<u64>) -> Self {
        Self {
            max_requests,
            claimed_slots: AtomicU64::new(0),
            shutdown_requested: AtomicBool::new(false),
            stop_notify: Notify::new(),
            active_peers: AtomicU64::new(0),
            peak_peers: AtomicU64::new(0),
            accepted_connections: AtomicU64::new(0),
            served_requests: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
        }
    }

    fn is_exhausted(&self) -> bool {
        match self.max_requests {
            Some(limit) => self.claimed_slots.load(Ordering::Acquire) >= limit,
            None => false,
        }
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    fn is_stopped(&self) -> bool {
        self.is_shutdown() || self.is_exhausted()
    }

    fn try_claim_slot(&self) -> bool {
        match self.max_requests {
            None => {
                let _ = self.claimed_slots.fetch_add(1, Ordering::AcqRel);
                true
            }
            Some(limit) => {
                let mut current = self.claimed_slots.load(Ordering::Acquire);
                loop {
                    if current >= limit {
                        return false;
                    }
                    let next = current.saturating_add(1);
                    match self.claimed_slots.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
                        Ok(_) => {
                            if next >= limit {
                                self.stop_notify.notify_waiters();
                            }
                            return true;
                        }
                        Err(actual) => current = actual,
                    }
                }
            }
        }
    }

    fn record_failure_slot(&self) -> bool {
        self.try_claim_slot()
    }

    fn record_accepted_connection(&self) {
        let _ = self.accepted_connections.fetch_add(1, Ordering::AcqRel);
    }

    fn record_served_request(&self) {
        let _ = self.served_requests.fetch_add(1, Ordering::AcqRel);
    }

    fn record_failed_request(&self) {
        let _ = self.failed_requests.fetch_add(1, Ordering::AcqRel);
    }

    fn accepted_connections(&self) -> u64 {
        self.accepted_connections.load(Ordering::Acquire)
    }

    fn served_requests(&self) -> u64 {
        self.served_requests.load(Ordering::Acquire)
    }

    fn failed_requests(&self) -> u64 {
        self.failed_requests.load(Ordering::Acquire)
    }

    fn active_peers(&self) -> u64 {
        self.active_peers.load(Ordering::Acquire)
    }

    fn trigger_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
    }

    async fn wait_stop(&self) {
        loop {
            let notified = self.stop_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }

    async fn wait_shutdown(&self) {
        loop {
            let notified = self.stop_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_shutdown() {
                return;
            }
            notified.await;
        }
    }

    fn enter_peer(self: &Arc<Self>) -> ActivePeerGuard {
        let prev = self.active_peers.fetch_add(1, Ordering::AcqRel);
        let current = prev.saturating_add(1);
        let mut observed_peak = self.peak_peers.load(Ordering::Acquire);
        while current > observed_peak {
            match self.peak_peers.compare_exchange_weak(observed_peak, current, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(actual) => observed_peak = actual,
            }
        }
        ActivePeerGuard {
            coordinator: Arc::clone(self),
        }
    }

    fn peak_concurrent_peers(&self) -> u64 {
        self.peak_peers.load(Ordering::Acquire)
    }
}

struct ActivePeerGuard {
    coordinator: Arc<ServeCoordinator>,
}

impl Drop for ActivePeerGuard {
    fn drop(&mut self) {
        let prev = self.coordinator.active_peers.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0);
    }
}

struct ServeRuntimeControls {
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    stats_interval: Option<Duration>,
    stats_sink: Option<Box<dyn FnMut(String) + Send>>,
}

impl ServeRuntimeControls {
    fn from_config(config: &StoreDeltaServeConfig) -> Self {
        Self {
            shutdown_rx: None,
            stats_interval: config.stats_interval_secs.map(Duration::from_secs),
            stats_sink: None,
        }
    }
}

struct ShutdownWatcherHandle {
    task: tokio::task::JoinHandle<()>,
}

impl ShutdownWatcherHandle {
    fn spawn(coordinator: Arc<ServeCoordinator>, shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>) -> Self {
        let task = tokio::spawn(async move {
            match shutdown_rx {
                Some(mut rx) => {
                    tokio::select! {
                        ctrl_c_res = tokio::signal::ctrl_c() => {
                            if let Err(err) = ctrl_c_res {
                                tracing::warn!(
                                    target: "mantle::store_delta",
                                    error = %err,
                                    "ctrl-c signal handler error"
                                );
                                return;
                            }
                            coordinator.trigger_shutdown();
                        }
                        res = rx.wait_for(|triggered| *triggered) => {
                            if res.is_ok() {
                                coordinator.trigger_shutdown();
                            }
                        }
                    }
                }
                None => {
                    if let Err(err) = tokio::signal::ctrl_c().await {
                        tracing::warn!(target: "mantle::store_delta", error = %err, "ctrl-c signal handler error");
                        return;
                    }
                    tracing::info!(
                        target: "mantle::store_delta",
                        "received ctrl-c; initiating graceful store delta server shutdown"
                    );
                    coordinator.trigger_shutdown();
                }
            }
        });
        Self { task }
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

struct StatsReporterHandle {
    cancel_tx: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl StatsReporterHandle {
    fn spawn(
        interval: Duration,
        coordinator: Arc<ServeCoordinator>,
        backend: Arc<StoreServeBackend>,
        sink: Option<Box<dyn FnMut(String) + Send>>,
    ) -> Self {
        assert!(!interval.is_zero(), "stats interval must be non-zero");
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let mut emit_line: Box<dyn FnMut(String) + Send> = sink.unwrap_or_else(|| {
            Box::new(|line: String| {
                let mut stderr = io::stderr().lock();
                let _ = stderr.write_all(line.as_bytes());
                let _ = stderr.flush();
            })
        });
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let snapshot = build_serve_stats_snapshot(&coordinator, &backend);
                        if let Ok(line) = format_serve_stats_jsonl_line(&snapshot) {
                            emit_line(line);
                        }
                    }
                    _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                        break;
                    }
                }
            }
        });
        Self { cancel_tx, task }
    }

    async fn stop(self) {
        let _ = self.cancel_tx.send(true);
        let _ = self.task.await;
    }
}

fn build_serve_stats_snapshot(
    coordinator: &ServeCoordinator,
    backend: &StoreServeBackend,
) -> StoreDeltaServeStatsSnapshot {
    let cache_stats = backend.nar_cache_stats();
    StoreDeltaServeStatsSnapshot {
        schema: SERVE_STATS_SCHEMA.to_string(),
        accepted_connections: coordinator.accepted_connections(),
        served_requests: coordinator.served_requests(),
        failed_requests: coordinator.failed_requests(),
        active_peers: coordinator.active_peers(),
        peak_concurrent_peers: coordinator.peak_concurrent_peers(),
        store_backed_exports: backend.store_backed_exports_count(),
        nar_cache_hits: cache_stats.map(|stats| stats.hits),
        nar_cache_evictions: cache_stats.map(|stats| stats.evictions),
        single_flight_coalesced: Some(backend.single_flight_coalesced_count()),
    }
}

fn format_serve_stats_jsonl_line(snapshot: &StoreDeltaServeStatsSnapshot) -> Result<String, RunError> {
    let mut line = serde_json::to_string(snapshot)
        .map_err(|err| RunError::Internal(format!("serializing store delta serve stats snapshot: {err}")))?;
    debug_assert!(!line.contains('\n'));
    line.push('\n');
    Ok(line)
}

enum TcpPeerOutcome {
    Served(StoreDeltaServeRequestReport),
    Failed,
    Shutdown,
}

struct ServeCounters {
    served_count: u64,
    failed_count: u64,
    requests: Vec<StoreDeltaServeRequestReport>,
}

async fn acquire_peer_permit_or_stop<T: 'static>(
    peer_semaphore: &Arc<Semaphore>,
    peer_tasks: &mut JoinSet<T>,
    coordinator: &ServeCoordinator,
    on_joined: &mut impl FnMut(Option<Result<T, tokio::task::JoinError>>),
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    loop {
        if coordinator.is_stopped() {
            return None;
        }
        if let Ok(permit) = Arc::clone(peer_semaphore).try_acquire_owned() {
            return Some(permit);
        }
        debug_assert!(!peer_tasks.is_empty());
        tokio::select! {
            joined = peer_tasks.join_next() => {
                on_joined(joined);
            }
            _ = coordinator.wait_stop() => {
                return None;
            }
        }
    }
}

async fn drain_peer_tasks_gracefully<T: 'static>(
    peer_tasks: &mut JoinSet<T>,
    on_joined: &mut impl FnMut(Option<Result<T, tokio::task::JoinError>>),
) {
    while let Some(joined) = peer_tasks.join_next().await {
        on_joined(Some(joined));
    }
    debug_assert!(peer_tasks.is_empty());
}

fn record_tcp_peer_outcome(
    joined: Option<Result<TcpPeerOutcome, tokio::task::JoinError>>,
    coordinator: &ServeCoordinator,
    counters: &mut ServeCounters,
) {
    match joined {
        Some(Ok(TcpPeerOutcome::Served(request_report))) => {
            coordinator.record_served_request();
            counters.served_count = counters.served_count.saturating_add(1);
            if counters.requests.len() < MAX_RECORDED_SERVE_REQUESTS {
                counters.requests.push(request_report);
            }
        }
        Some(Ok(TcpPeerOutcome::Failed)) => {
            coordinator.record_failed_request();
            counters.failed_count = counters.failed_count.saturating_add(1);
        }
        Some(Ok(TcpPeerOutcome::Shutdown)) | None => {}
        Some(Err(join_err)) => {
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "tcp",
                error = %join_err,
                "TCP peer delta worker task failed"
            );
            coordinator.record_failed_request();
            counters.failed_count = counters.failed_count.saturating_add(1);
        }
    }
}

fn merge_peer_serve_outcome(
    joined: Option<Result<ServeCounters, tokio::task::JoinError>>,
    coordinator: &ServeCoordinator,
    counters: &mut ServeCounters,
) {
    match joined {
        Some(Ok(outcome)) => {
            counters.served_count = counters.served_count.saturating_add(outcome.served_count);
            counters.failed_count = counters.failed_count.saturating_add(outcome.failed_count);
            let remaining = MAX_RECORDED_SERVE_REQUESTS.saturating_sub(counters.requests.len());
            if remaining > 0 {
                counters.requests.extend(outcome.requests.into_iter().take(remaining));
            }
            debug_assert!(counters.requests.len() <= MAX_RECORDED_SERVE_REQUESTS);
        }
        Some(Err(join_err)) => {
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "quic",
                error = %join_err,
                "QUIC peer delta connection worker task failed"
            );
            coordinator.record_failed_request();
            counters.failed_count = counters.failed_count.saturating_add(1);
        }
        None => {}
    }
}

async fn serve_on_listener_with_backing(
    listener: TcpListener,
    config: &StoreDeltaServeConfig,
    backing: ServeBackingHandle,
) -> Result<StoreDeltaServeReport, RunError> {
    serve_on_listener_with_controls(listener, config, backing, ServeRuntimeControls::from_config(config)).await
}

async fn serve_on_listener_with_controls(
    listener: TcpListener,
    config: &StoreDeltaServeConfig,
    backing: ServeBackingHandle,
    controls: ServeRuntimeControls,
) -> Result<StoreDeltaServeReport, RunError> {
    let negotiator = build_negotiator(config.max_payload_bytes)?;
    let server_min_savings_bps = config.min_savings_bps.unwrap_or(0);
    let local_addr = listener
        .local_addr()
        .map_err(|err| RunError::Internal(format!("reading store delta listener address: {err}")))?;
    let listen_addr = local_addr.to_string();

    tracing::info!(
        target: "mantle::store_delta",
        transport = "tcp",
        listen_addr = %listen_addr,
        store_dir = %backing.store_dir_label,
        catalog_entries = ?backing.backend.catalog_entries_count(),
        nar_cache_mb = config.nar_cache_mb,
        max_concurrent_peers = config.max_concurrent_peers,
        stats_interval_secs = ?config.stats_interval_secs,
        max_requests = ?config.max_requests,
        max_payload_bytes = negotiator.transfer().max_payload_bytes(),
        min_savings_bps = server_min_savings_bps,
        "store delta server listening"
    );

    let initial_cap = config
        .max_requests
        .and_then(|limit| usize::try_from(limit).ok())
        .map_or(0, |count| count.min(MAX_RECORDED_SERVE_REQUESTS));
    let mut counters = ServeCounters {
        served_count: 0,
        failed_count: 0,
        requests: Vec::with_capacity(initial_cap),
    };
    let peer_semaphore = Arc::new(Semaphore::new(config.max_concurrent_peers));
    let coordinator = Arc::new(ServeCoordinator::new(config.max_requests));
    let shutdown_watcher = ShutdownWatcherHandle::spawn(Arc::clone(&coordinator), controls.shutdown_rx);
    let stats_reporter = controls.stats_interval.map(|interval| {
        StatsReporterHandle::spawn(
            interval,
            Arc::clone(&coordinator),
            Arc::clone(&backing.backend),
            controls.stats_sink,
        )
    });
    let mut peer_tasks: JoinSet<TcpPeerOutcome> = JoinSet::new();

    'accept: loop {
        let Some(permit) = acquire_peer_permit_or_stop(&peer_semaphore, &mut peer_tasks, &coordinator, &mut |joined| {
            record_tcp_peer_outcome(joined, &coordinator, &mut counters)
        })
        .await
        else {
            break 'accept;
        };

        let accepted = loop {
            tokio::select! {
                joined = peer_tasks.join_next(), if !peer_tasks.is_empty() => {
                    record_tcp_peer_outcome(joined, &coordinator, &mut counters);
                }
                _ = coordinator.wait_stop() => {
                    drop(permit);
                    break 'accept;
                }
                accepted = listener.accept() => {
                    break accepted;
                }
            }
        };

        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                drop(permit);
                coordinator.trigger_shutdown();
                drain_peer_tasks_gracefully(&mut peer_tasks, &mut |joined| {
                    record_tcp_peer_outcome(joined, &coordinator, &mut counters);
                })
                .await;
                if let Some(reporter) = stats_reporter {
                    reporter.stop().await;
                }
                shutdown_watcher.stop().await;
                return Err(RunError::Internal(format!("accepting store delta TCP connection: {err}")));
            }
        };

        if !coordinator.try_claim_slot() {
            drop(permit);
            drop(stream);
            break 'accept;
        }
        coordinator.record_accepted_connection();

        let active_guard = coordinator.enter_peer();
        let task_backend = Arc::clone(&backing.backend);
        let task_coordinator = Arc::clone(&coordinator);
        peer_tasks.spawn(async move {
            let _permit = permit;
            let _active_guard = active_guard;
            let conn_fut =
                dispatch_peer_connection(stream, peer_addr, &task_backend, negotiator, server_min_savings_bps);
            tokio::pin!(conn_fut);
            tokio::select! {
                outcome = &mut conn_fut => match outcome {
                    Some(request_report) => TcpPeerOutcome::Served(request_report),
                    None => TcpPeerOutcome::Failed,
                },
                _ = task_coordinator.wait_shutdown() => {
                    match tokio::time::timeout(
                        Duration::from_secs(QUIC_SERVE_DRAIN_TIMEOUT_SECS),
                        &mut conn_fut,
                    )
                    .await
                    {
                        Ok(Some(request_report)) => TcpPeerOutcome::Served(request_report),
                        Ok(None) => TcpPeerOutcome::Failed,
                        Err(_) => TcpPeerOutcome::Shutdown,
                    }
                }
            }
        });
    }

    drain_peer_tasks_gracefully(&mut peer_tasks, &mut |joined| {
        record_tcp_peer_outcome(joined, &coordinator, &mut counters);
    })
    .await;

    if let Some(reporter) = stats_reporter {
        reporter.stop().await;
    }
    shutdown_watcher.stop().await;

    let accepted_connections = coordinator.accepted_connections();
    let peak_concurrent_peers = coordinator.peak_concurrent_peers();
    let catalog_entries = backing.backend.catalog_entries_count();
    let store_backed_exports = backing.backend.store_backed_exports_count();
    let cache_stats = backing.backend.nar_cache_stats();
    let nar_cache_hits = cache_stats.map(|stats| stats.hits);
    let nar_cache_evictions = cache_stats.map(|stats| stats.evictions);
    let single_flight_coalesced = Some(backing.backend.single_flight_coalesced_count());
    let store_dir_label = backing.store_dir_label;
    drop(backing._store_handle);

    debug_assert!(counters.requests.len() <= MAX_RECORDED_SERVE_REQUESTS);
    debug_assert!(u64::try_from(counters.requests.len()).unwrap_or(u64::MAX) <= counters.served_count);
    debug_assert!(peak_concurrent_peers <= u64::try_from(config.max_concurrent_peers).unwrap_or(u64::MAX));
    Ok(StoreDeltaServeReport {
        action: "serve".to_string(),
        transport: StoreDeltaTransport::Tcp,
        listen_addr,
        endpoint_id: None,
        alpn: None,
        store_dir: store_dir_label,
        catalog_entries,
        store_backed_exports,
        nar_cache_hits,
        nar_cache_evictions,
        single_flight_coalesced,
        max_concurrent_peers: Some(config.max_concurrent_peers),
        peak_concurrent_peers: Some(peak_concurrent_peers),
        accepted_connections,
        served_requests: counters.served_count,
        failed_requests: counters.failed_count,
        requests: counters.requests,
    })
}

enum QuicStreamAcceptOutcome {
    Stream(QuicAlpnStream),
    ClosedCleanly,
    Stopped,
    Error(String),
    TimedOut,
}

/// Serve `MPR1`/`MPD1` peer delta requests on an already-bound Ed25519-authenticated
/// [`QuicAlpnServer`] over ALPN `/onix/mantle-delta/1`.
///
/// Up to `config.max_concurrent_peers` (`1..=16`, default `4`) authenticated peer connections are
/// served concurrently without head-of-line blocking, sharing the same bounded
/// `VerifiedNarLruCache` and global `--max-requests` budget. Each accepted QUIC connection may
/// multiplex multiple bidirectional streams sequentially or concurrently (up to
/// `MAX_CONCURRENT_STREAMS_PER_QUIC_CONN = 8` in-flight streams per connection and
/// `MAX_STREAMS_PER_QUIC_CONNECTION` total) until the peer closes the connection cleanly,
/// supporting single-stream `mantle store delta pull`, sequential `--concurrency 1`, and
/// pipelined multi-stream `mantle store delta sync`.
pub async fn serve_on_quic_server(
    server: QuicAlpnServer,
    config: &StoreDeltaServeConfig,
) -> Result<StoreDeltaServeReport, RunError> {
    serve_on_quic_server_with_store_target(server, config, None).await
}

/// Serve `MPR1`/`MPD1` peer delta requests on an already-bound Ed25519-authenticated
/// [`QuicAlpnServer`] with an optional local Mantle store target for `--from-catalog` live NAR
/// serving.
pub async fn serve_on_quic_server_with_store_target(
    server: QuicAlpnServer,
    config: &StoreDeltaServeConfig,
    store_target: Option<&StoreImportTarget>,
) -> Result<StoreDeltaServeReport, RunError> {
    if config.transport != StoreDeltaTransport::Quic {
        return Err(RunError::Internal("serve_on_quic_server requires StoreDeltaTransport::Quic".to_string()));
    }
    let backing = prepare_serve_backing(config, store_target).await?;
    serve_on_quic_server_with_backing(server, config, backing).await
}

async fn serve_on_quic_server_with_backing(
    server: QuicAlpnServer,
    config: &StoreDeltaServeConfig,
    backing: ServeBackingHandle,
) -> Result<StoreDeltaServeReport, RunError> {
    serve_on_quic_server_with_controls(server, config, backing, ServeRuntimeControls::from_config(config)).await
}

async fn serve_on_quic_server_with_controls(
    server: QuicAlpnServer,
    config: &StoreDeltaServeConfig,
    backing: ServeBackingHandle,
    controls: ServeRuntimeControls,
) -> Result<StoreDeltaServeReport, RunError> {
    if config.transport != StoreDeltaTransport::Quic {
        return Err(RunError::Internal("serve_on_quic_server requires StoreDeltaTransport::Quic".to_string()));
    }
    let negotiator = build_negotiator(config.max_payload_bytes)?;
    let server_min_savings_bps = config.min_savings_bps.unwrap_or(0);
    let listen_addr = server.local_addr().to_string();
    let endpoint_id_hex = server.endpoint_id_hex();
    let alpn = server.alpn().to_string();
    debug_assert_eq!(endpoint_id_hex.len(), BLAKE3_HEX_LEN);
    debug_assert_eq!(alpn, IROH_DELTA_ALPN);

    tracing::info!(
        target: "mantle::store_delta",
        transport = "quic",
        listen_addr = %listen_addr,
        endpoint_id = %endpoint_id_hex,
        alpn = %alpn,
        store_dir = %backing.store_dir_label,
        catalog_entries = ?backing.backend.catalog_entries_count(),
        nar_cache_mb = config.nar_cache_mb,
        max_concurrent_peers = config.max_concurrent_peers,
        stats_interval_secs = ?config.stats_interval_secs,
        max_requests = ?config.max_requests,
        max_payload_bytes = negotiator.transfer().max_payload_bytes(),
        min_savings_bps = server_min_savings_bps,
        "store delta QUIC server listening"
    );

    let initial_cap = config
        .max_requests
        .and_then(|limit| usize::try_from(limit).ok())
        .map_or(0, |count| count.min(MAX_RECORDED_SERVE_REQUESTS));
    let mut counters = ServeCounters {
        served_count: 0,
        failed_count: 0,
        requests: Vec::with_capacity(initial_cap),
    };
    let peer_semaphore = Arc::new(Semaphore::new(config.max_concurrent_peers));
    let coordinator = Arc::new(ServeCoordinator::new(config.max_requests));
    let shutdown_watcher = ShutdownWatcherHandle::spawn(Arc::clone(&coordinator), controls.shutdown_rx);
    let stats_reporter = controls.stats_interval.map(|interval| {
        StatsReporterHandle::spawn(
            interval,
            Arc::clone(&coordinator),
            Arc::clone(&backing.backend),
            controls.stats_sink,
        )
    });
    let mut peer_tasks: JoinSet<ServeCounters> = JoinSet::new();

    'accept: loop {
        let Some(permit) = acquire_peer_permit_or_stop(&peer_semaphore, &mut peer_tasks, &coordinator, &mut |joined| {
            merge_peer_serve_outcome(joined, &coordinator, &mut counters)
        })
        .await
        else {
            break 'accept;
        };

        // Pin `accept_connection` across `peer_tasks.join_next()` completions so an in-progress
        // TLS 1.3 handshake is never cancelled when an unrelated peer finishes.
        let accept_fut = server.accept_connection();
        tokio::pin!(accept_fut);

        let accepted_result = loop {
            tokio::select! {
                joined = peer_tasks.join_next(), if !peer_tasks.is_empty() => {
                    merge_peer_serve_outcome(joined, &coordinator, &mut counters);
                }
                _ = coordinator.wait_stop() => {
                    drop(permit);
                    break 'accept;
                }
                accepted = &mut accept_fut => {
                    match accepted {
                        Some(result) => break result,
                        None => {
                            drop(permit);
                            break 'accept;
                        }
                    }
                }
            }
        };

        match accepted_result {
            Ok(conn) => {
                coordinator.record_accepted_connection();
                if coordinator.is_stopped() {
                    drop(permit);
                    conn.close(0, b"max-requests");
                    break 'accept;
                }
                let active_guard = coordinator.enter_peer();
                let task_backend = Arc::clone(&backing.backend);
                let task_coordinator = Arc::clone(&coordinator);
                peer_tasks.spawn(async move {
                    let _permit = permit;
                    let _active_guard = active_guard;
                    serve_quic_connection(conn, task_coordinator, task_backend, negotiator, server_min_savings_bps)
                        .await
                });
            }
            Err(err) => {
                drop(permit);
                tracing::warn!(
                    target: "mantle::store_delta",
                    error = %err,
                    "QUIC peer delta handshake failed closed"
                );
                if coordinator.record_failure_slot() {
                    coordinator.record_failed_request();
                    counters.failed_count = counters.failed_count.saturating_add(1);
                }
            }
        }
    }

    drain_peer_tasks_gracefully(&mut peer_tasks, &mut |joined| {
        merge_peer_serve_outcome(joined, &coordinator, &mut counters);
    })
    .await;

    if let Some(reporter) = stats_reporter {
        reporter.stop().await;
    }
    shutdown_watcher.stop().await;

    let accepted_connections = server.accepted_connections();
    server.close().await;

    let peak_concurrent_peers = coordinator.peak_concurrent_peers();
    let catalog_entries = backing.backend.catalog_entries_count();
    let store_backed_exports = backing.backend.store_backed_exports_count();
    let cache_stats = backing.backend.nar_cache_stats();
    let nar_cache_hits = cache_stats.map(|stats| stats.hits);
    let nar_cache_evictions = cache_stats.map(|stats| stats.evictions);
    let single_flight_coalesced = Some(backing.backend.single_flight_coalesced_count());
    let store_dir_label = backing.store_dir_label;
    drop(backing._store_handle);

    debug_assert!(counters.requests.len() <= MAX_RECORDED_SERVE_REQUESTS);
    debug_assert!(u64::try_from(counters.requests.len()).unwrap_or(u64::MAX) <= counters.served_count);
    debug_assert!(peak_concurrent_peers <= u64::try_from(config.max_concurrent_peers).unwrap_or(u64::MAX));
    Ok(StoreDeltaServeReport {
        action: "serve".to_string(),
        transport: StoreDeltaTransport::Quic,
        listen_addr,
        endpoint_id: Some(endpoint_id_hex),
        alpn: Some(alpn),
        store_dir: store_dir_label,
        catalog_entries,
        store_backed_exports,
        nar_cache_hits,
        nar_cache_evictions,
        single_flight_coalesced,
        max_concurrent_peers: Some(config.max_concurrent_peers),
        peak_concurrent_peers: Some(peak_concurrent_peers),
        accepted_connections,
        served_requests: counters.served_count,
        failed_requests: counters.failed_count,
        requests: counters.requests,
    })
}

async fn serve_quic_connection(
    conn: QuicAlpnConnection,
    coordinator: Arc<ServeCoordinator>,
    backend: Arc<StoreServeBackend>,
    negotiator: FastCdcPeerDeltaNegotiator,
    server_min_savings_bps: u16,
) -> ServeCounters {
    assert!(backend.has_source());
    assert!(server_min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    let peer_addr = conn.remote_addr();
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS_PER_QUIC_CONN));
    let mut in_flight: JoinSet<Option<StoreDeltaServeRequestReport>> = JoinSet::new();
    let mut counters = ServeCounters {
        served_count: 0,
        failed_count: 0,
        requests: Vec::new(),
    };
    let mut streams_on_conn: u64 = 0;
    let mut peer_closed = false;

    loop {
        if coordinator.is_shutdown() {
            drain_quic_tasks_gracefully_on_shutdown(&mut in_flight, &coordinator, &mut counters).await;
            conn.close(0, b"shutdown");
            break;
        }

        let reached_stream_cap = streams_on_conn >= MAX_STREAMS_PER_QUIC_CONNECTION;
        let reached_request_cap = coordinator.is_exhausted();
        let can_accept = !peer_closed && !reached_stream_cap && !reached_request_cap;

        if !can_accept && in_flight.is_empty() {
            if !peer_closed {
                if reached_request_cap && streams_on_conn == 0 {
                    conn.close(0, b"max-requests");
                } else {
                    conn.wait_closed(Duration::from_secs(QUIC_SERVE_DRAIN_TIMEOUT_SECS)).await;
                    if reached_request_cap {
                        conn.close(0, b"max-requests");
                    } else if reached_stream_cap {
                        conn.close(0, b"max-streams-per-conn");
                    }
                }
            }
            break;
        }

        let maybe_permit = if can_accept && in_flight.len() < MAX_CONCURRENT_STREAMS_PER_QUIC_CONN {
            Arc::clone(&semaphore).try_acquire_owned().ok()
        } else {
            None
        };

        let Some(permit) = maybe_permit else {
            debug_assert!(!in_flight.is_empty());
            match drain_next_quic_task_or_shutdown(&mut in_flight, &coordinator, &mut counters).await {
                QuicTaskDrainOutcome::Continue => continue,
                QuicTaskDrainOutcome::StreamFailed => {
                    conn.close(1, b"delta-error");
                    abort_and_drain_quic_tasks(&mut in_flight).await;
                    break;
                }
                QuicTaskDrainOutcome::Shutdown => {
                    drain_quic_tasks_gracefully_on_shutdown(&mut in_flight, &coordinator, &mut counters).await;
                    conn.close(0, b"shutdown");
                    break;
                }
            }
        };

        tokio::select! {
            joined = in_flight.join_next(), if !in_flight.is_empty() => {
                drop(permit);
                if !record_quic_stream_outcome(joined, &coordinator, &mut counters) {
                    conn.close(1, b"delta-error");
                    abort_and_drain_quic_tasks(&mut in_flight).await;
                    break;
                }
            }
            outcome = accept_quic_stream_or_stop(&conn, &coordinator) => {
                match outcome {
                    QuicStreamAcceptOutcome::Stream(mut stream) => {
                        if !coordinator.try_claim_slot() {
                            drop(permit);
                            stream.reset_send(0);
                            continue;
                        }
                        streams_on_conn = streams_on_conn.saturating_add(1);
                        let task_backend = Arc::clone(&backend);
                        in_flight.spawn(async move {
                            let _permit = permit;
                            dispatch_quic_stream(
                                stream,
                                peer_addr,
                                &task_backend,
                                negotiator,
                                server_min_savings_bps,
                            )
                            .await
                        });
                    }
                    QuicStreamAcceptOutcome::ClosedCleanly => {
                        drop(permit);
                        peer_closed = true;
                    }
                    QuicStreamAcceptOutcome::Stopped => {
                        drop(permit);
                    }
                    QuicStreamAcceptOutcome::Error(err) => {
                        drop(permit);
                        tracing::warn!(
                            target: "mantle::store_delta",
                            transport = "quic",
                            peer_addr = %peer_addr,
                            error = %err,
                            "QUIC peer delta stream accept failed closed"
                        );
                        conn.close(1, b"accept-bi-error");
                        abort_and_drain_quic_tasks(&mut in_flight).await;
                        if streams_on_conn == 0 && coordinator.record_failure_slot() {
                            coordinator.record_failed_request();
                            counters.failed_count = counters.failed_count.saturating_add(1);
                        }
                        break;
                    }
                    QuicStreamAcceptOutcome::TimedOut => {
                        drop(permit);
                        if !in_flight.is_empty() {
                            continue;
                        }
                        tracing::warn!(
                            target: "mantle::store_delta",
                            transport = "quic",
                            peer_addr = %peer_addr,
                            timeout_secs = PEER_DELTA_IO_TIMEOUT_SECS,
                            "QUIC peer delta connection idle timed out"
                        );
                        conn.close(0, b"idle-timeout");
                        if streams_on_conn == 0 && coordinator.record_failure_slot() {
                            coordinator.record_failed_request();
                            counters.failed_count = counters.failed_count.saturating_add(1);
                        }
                        break;
                    }
                }
            }
        }
    }

    counters
}

enum QuicTaskDrainOutcome {
    Continue,
    StreamFailed,
    Shutdown,
}

async fn drain_next_quic_task_or_shutdown(
    in_flight: &mut JoinSet<Option<StoreDeltaServeRequestReport>>,
    coordinator: &ServeCoordinator,
    counters: &mut ServeCounters,
) -> QuicTaskDrainOutcome {
    assert!(!in_flight.is_empty());
    tokio::select! {
        joined = in_flight.join_next() => {
            if record_quic_stream_outcome(joined, coordinator, counters) {
                QuicTaskDrainOutcome::Continue
            } else {
                QuicTaskDrainOutcome::StreamFailed
            }
        }
        _ = coordinator.wait_shutdown() => QuicTaskDrainOutcome::Shutdown,
    }
}

async fn drain_quic_tasks_gracefully_on_shutdown(
    in_flight: &mut JoinSet<Option<StoreDeltaServeRequestReport>>,
    coordinator: &ServeCoordinator,
    counters: &mut ServeCounters,
) {
    if in_flight.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(QUIC_SERVE_DRAIN_TIMEOUT_SECS);
    while !in_flight.is_empty() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, in_flight.join_next()).await {
            Ok(joined) => {
                let _ = record_quic_stream_outcome(joined, coordinator, counters);
            }
            Err(_) => break,
        }
    }
    if !in_flight.is_empty() {
        abort_and_drain_quic_tasks(in_flight).await;
    }
}

fn record_quic_stream_outcome(
    joined: Option<Result<Option<StoreDeltaServeRequestReport>, tokio::task::JoinError>>,
    coordinator: &ServeCoordinator,
    counters: &mut ServeCounters,
) -> bool {
    match joined {
        Some(Ok(Some(request_report))) => {
            coordinator.record_served_request();
            counters.served_count = counters.served_count.saturating_add(1);
            if counters.requests.len() < MAX_RECORDED_SERVE_REQUESTS {
                counters.requests.push(request_report);
            }
            debug_assert!(counters.requests.len() <= MAX_RECORDED_SERVE_REQUESTS);
            true
        }
        Some(Ok(None)) => {
            coordinator.record_failed_request();
            counters.failed_count = counters.failed_count.saturating_add(1);
            false
        }
        Some(Err(join_err)) => {
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "quic",
                error = %join_err,
                "QUIC peer delta stream worker task failed"
            );
            coordinator.record_failed_request();
            counters.failed_count = counters.failed_count.saturating_add(1);
            false
        }
        None => true,
    }
}

async fn abort_and_drain_quic_tasks<T: 'static>(in_flight: &mut JoinSet<T>) {
    in_flight.abort_all();
    while in_flight.join_next().await.is_some() {}
    debug_assert!(in_flight.is_empty());
}

async fn accept_quic_stream_or_stop(
    conn: &QuicAlpnConnection,
    coordinator: &ServeCoordinator,
) -> QuicStreamAcceptOutcome {
    tokio::select! {
        accepted = tokio::time::timeout(Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS), conn.accept_bi()) => {
            match accepted {
                Ok(Ok(Some(stream))) => QuicStreamAcceptOutcome::Stream(stream),
                Ok(Ok(None)) => QuicStreamAcceptOutcome::ClosedCleanly,
                Ok(Err(err)) => QuicStreamAcceptOutcome::Error(err.to_string()),
                Err(_) => QuicStreamAcceptOutcome::TimedOut,
            }
        }
        _ = coordinator.wait_stop() => QuicStreamAcceptOutcome::Stopped,
    }
}

async fn dispatch_peer_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    backend: &StoreServeBackend,
    negotiator: FastCdcPeerDeltaNegotiator,
    server_min_savings_bps: u16,
) -> Option<StoreDeltaServeRequestReport> {
    assert!(backend.has_source());
    assert!(server_min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    let conn_future = handle_peer_delta_connection(&mut stream, backend, negotiator, server_min_savings_bps);
    match tokio::time::timeout(Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS), conn_future).await {
        Ok(Ok(request_report)) => {
            tracing::info!(
                target: "mantle::store_delta",
                transport = "tcp",
                peer_addr = %peer_addr,
                mode = ?request_report.mode,
                target_blake3 = %request_report.target_blake3,
                wire_bytes = request_report.wire_bytes,
                framed_wire_bytes = request_report.framed_wire_bytes,
                target_bytes = request_report.target_bytes,
                savings_bps = request_report.savings_bps,
                fallback_reason = ?request_report.fallback_reason,
                "served peer delta request"
            );
            Some(request_report)
        }
        Ok(Err(err)) => {
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "tcp",
                peer_addr = %peer_addr,
                error = %err,
                "peer delta request failed closed"
            );
            None
        }
        Err(_) => {
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "tcp",
                peer_addr = %peer_addr,
                timeout_secs = PEER_DELTA_IO_TIMEOUT_SECS,
                "peer delta request timed out"
            );
            None
        }
    }
}

async fn dispatch_quic_stream(
    mut stream: QuicAlpnStream,
    peer_addr: SocketAddr,
    backend: &StoreServeBackend,
    negotiator: FastCdcPeerDeltaNegotiator,
    server_min_savings_bps: u16,
) -> Option<StoreDeltaServeRequestReport> {
    assert!(backend.has_source());
    assert!(server_min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    let conn_future = handle_peer_delta_connection(&mut stream, backend, negotiator, server_min_savings_bps);
    match tokio::time::timeout(Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS), conn_future).await {
        Ok(Ok(request_report)) => {
            let _ = stream.finish_send();
            tracing::info!(
                target: "mantle::store_delta",
                transport = "quic",
                alpn = IROH_DELTA_ALPN,
                peer_addr = %peer_addr,
                mode = ?request_report.mode,
                target_blake3 = %request_report.target_blake3,
                wire_bytes = request_report.wire_bytes,
                framed_wire_bytes = request_report.framed_wire_bytes,
                target_bytes = request_report.target_bytes,
                savings_bps = request_report.savings_bps,
                fallback_reason = ?request_report.fallback_reason,
                "served peer delta request over QUIC"
            );
            Some(request_report)
        }
        Ok(Err(err)) => {
            stream.reset_send(1);
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "quic",
                peer_addr = %peer_addr,
                error = %err,
                "QUIC peer delta request failed closed"
            );
            None
        }
        Err(_) => {
            stream.reset_send(1);
            tracing::warn!(
                target: "mantle::store_delta",
                transport = "quic",
                peer_addr = %peer_addr,
                timeout_secs = PEER_DELTA_IO_TIMEOUT_SECS,
                "QUIC peer delta request timed out"
            );
            None
        }
    }
}

/// Execute `mantle store delta pull`, negotiating `MPR1`/`MPD1` over TCP or Ed25519-authenticated
/// QUIC (`ALPN /onix/mantle-delta/1`) and writing atomically on verification.
pub async fn execute_pull(config: &StoreDeltaPullConfig) -> Result<StoreDeltaPullReport, RunError> {
    let remote_addr = config.from.trim();
    if remote_addr.is_empty() {
        return Err(RunError::Internal("--from address must not be empty".to_string()));
    }
    if config.output.as_os_str().is_empty() {
        return Err(RunError::Internal("--output path must not be empty".to_string()));
    }
    let target_digest = parse_blake3_hex(&config.target_digest)?;
    let negotiator = build_negotiator(config.max_payload_bytes)?;
    let limit_bytes = negotiator.transfer().max_payload_bytes();
    let min_savings_bps = config.min_savings_bps.unwrap_or(DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS);
    validate_min_savings_bps(min_savings_bps)?;

    let validated_quic_target = match config.transport {
        StoreDeltaTransport::Tcp => {
            if config.endpoint_id.is_some() {
                return Err(RunError::Internal("--endpoint-id is only valid with --transport quic".to_string()));
            }
            None
        }
        StoreDeltaTransport::Quic => {
            let raw_id = config.endpoint_id.as_deref().ok_or_else(|| {
                RunError::Internal("--endpoint-id <64-hex> is required when --transport quic is selected".to_string())
            })?;
            let trimmed_id = raw_id.trim();
            let parsed_id = parse_iroh_endpoint_hex(trimmed_id).map_err(|err| {
                RunError::Internal(format!("invalid --endpoint-id '{trimmed_id}' for --transport quic: {err}"))
            })?;
            let peer_sock = remote_addr.parse::<SocketAddr>().map_err(|err| {
                RunError::Internal(format!("parsing store delta QUIC --from address '{remote_addr}': {err}"))
            })?;
            Some((peer_sock, parsed_id, trimmed_id.to_string()))
        }
    };

    let local_base = resolve_local_pull_base(config.base.as_deref(), &config.output, &target_digest, limit_bytes)?;
    let base_digest = local_base.as_ref().map(|base| base.digest);
    let local_base_bytes = local_base.as_ref().map(|base| base.bytes.as_slice());

    let request = PeerDeltaPullRequest::new(target_digest, base_digest)
        .with_max_payload_bytes(limit_bytes)
        .with_min_savings_bps(min_savings_bps);

    let (outcome, framed_wire_bytes, report_endpoint_id, report_alpn) = match validated_quic_target {
        None => {
            let mut stream =
                tokio::time::timeout(Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS), TcpStream::connect(remote_addr))
                    .await
                    .map_err(|_| {
                        RunError::Internal(format!(
                            "timed out connecting to store delta peer {remote_addr} after {PEER_DELTA_IO_TIMEOUT_SECS}s"
                        ))
                    })?
                    .map_err(|err| {
                        RunError::Internal(format!("connecting to store delta peer {remote_addr}: {err}"))
                    })?;

            let (outcome, framed_wire_bytes) = tokio::time::timeout(
                Duration::from_secs(PEER_DELTA_PULL_TIMEOUT_SECS),
                negotiator.pull_over_stream(&mut stream, &request, local_base_bytes),
            )
            .await
            .map_err(|_| {
                RunError::Internal(format!(
                    "timed out pulling store delta from {remote_addr} after {PEER_DELTA_PULL_TIMEOUT_SECS}s"
                ))
            })?
            .map_err(|err| RunError::Internal(format!("pulling FastCDC store delta from {remote_addr}: {err}")))?;

            (outcome, framed_wire_bytes, None, None)
        }
        Some((peer_sock, expected_endpoint_id, endpoint_id_hex)) => {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS),
                connect_quic_alpn_bi(peer_sock, expected_endpoint_id, IROH_DELTA_ALPN),
            )
            .await
            .map_err(|_| {
                RunError::Internal(format!(
                    "timed out connecting to QUIC store delta peer {peer_sock} after {PEER_DELTA_IO_TIMEOUT_SECS}s"
                ))
            })?
            .map_err(|err| {
                RunError::Internal(format!("connecting to Ed25519 QUIC store delta peer {peer_sock}: {err}"))
            })?;

            let pull_result = tokio::time::timeout(
                Duration::from_secs(PEER_DELTA_PULL_TIMEOUT_SECS),
                negotiator.pull_over_stream(&mut stream, &request, local_base_bytes),
            )
            .await;

            match pull_result {
                Ok(Ok((outcome, framed_wire_bytes))) => {
                    stream.close_gracefully(0, b"done").await;
                    (outcome, framed_wire_bytes, Some(endpoint_id_hex), Some(IROH_DELTA_ALPN.to_string()))
                }
                Ok(Err(err)) => {
                    stream.close_gracefully(1, b"pull-failed").await;
                    return Err(RunError::Internal(format!(
                        "pulling FastCDC store delta over QUIC from {peer_sock}: {err}"
                    )));
                }
                Err(_) => {
                    stream.close_gracefully(1, b"pull-timeout").await;
                    return Err(RunError::Internal(format!(
                        "timed out pulling QUIC store delta from {peer_sock} after {PEER_DELTA_PULL_TIMEOUT_SECS}s"
                    )));
                }
            }
        }
    };

    // Fail-closed final BLAKE3 verification MUST succeed before touching `--output`.
    let verified_blake3 = *blake3::hash(&outcome.payload).as_bytes();
    if verified_blake3 != target_digest {
        return Err(RunError::Internal("pulled target payload failed final BLAKE3 verification".to_string()));
    }

    write_atomic_bytes(&config.output, &outcome.payload, "pulled target")?;
    debug_assert_eq!(outcome.telemetry.target_blake3, target_digest);
    debug_assert_eq!(u64::try_from(outcome.payload.len()).unwrap_or(u64::MAX), outcome.telemetry.target_bytes);

    let target_blake3 = encode_digest_hex(&outcome.telemetry.target_blake3);
    let source_blake3 = outcome.telemetry.base_blake3.as_ref().map(encode_digest_hex);
    let target_bytes = outcome.telemetry.target_bytes;
    let wire_bytes = outcome.telemetry.wire_bytes;

    Ok(StoreDeltaPullReport {
        action: "pull".to_string(),
        transport: config.transport,
        endpoint_id: report_endpoint_id,
        alpn: report_alpn,
        mode: outcome.telemetry.mode,
        target_blake3,
        source_blake3,
        target_bytes,
        wire_bytes,
        framed_wire_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(wire_bytes, target_bytes),
        framed_wire_ratio_ppm: compute_wire_ratio_ppm(framed_wire_bytes, target_bytes),
        savings_bps: outcome.telemetry.savings_bps,
        fallback_reason: outcome.telemetry.fallback_reason,
        output_path: config.output.display().to_string(),
        is_verified: true,
    })
}

#[derive(Debug, Clone)]
struct ValidatedSyncEntry {
    package: Option<String>,
    store_path: Option<String>,
    nar_hash: Option<String>,
    object_id: String,
    target_digest: [u8; 32],
    basis: Option<PathBuf>,
    output: PathBuf,
}

#[derive(Debug, Default)]
struct CatalogSyncMetadata {
    catalog_system: Option<String>,
    catalog_packages_selected: Option<usize>,
    candidate_store_paths: Vec<String>,
}

enum ValidatedSyncSource {
    Manifest(PathBuf),
    Catalog {
        catalog_path: PathBuf,
        output_dir: PathBuf,
        basis_dir: Option<PathBuf>,
        expected_system: Option<CatalogSystem>,
        package_filter: Vec<String>,
    },
}

enum ValidatedSyncTarget {
    Tcp {
        remote_addr: String,
    },
    Quic {
        peer_sock: SocketAddr,
        expected_endpoint_id: [u8; 32],
        endpoint_id_hex: String,
    },
}

/// Execute `mantle store delta sync`, syncing a bounded manifest or OnixOS `CatalogLock` JSON of
/// BLAKE3-indexed blobs over a single Ed25519-authenticated QUIC session (`handshake_count == 1`,
/// with bounded `--concurrency 1..=8` multi-stream pipelining) or sequential TCP fallback,
/// verifying every object's BLAKE3 digest before atomically persisting it.
pub async fn execute_sync(config: &StoreDeltaSyncConfig) -> Result<StoreDeltaSyncReport, RunError> {
    execute_sync_with_store_import(config, None).await
}

/// Execute `mantle store delta sync` with an optional local Mantle store target used when
/// `config.basis_from_store == true` and/or `config.import_store == true`.
///
/// Lock hygiene across phases:
/// 1. Phase 1 (Pre-network, read-only, only if `config.basis_from_store`): open `StoreHandle`
///    without `StoreMutationGuard`, scan bounded same-package `PathInfo` candidates, export
///    SHA-256-verified basis NARs into an isolated temporary directory, and DROP `StoreHandle`
///    before any network I/O begins.
/// 2. Phase 2 (Network I/O): run pipelined QUIC/TCP delta sync with ZERO `redb` lock held.
/// 3. Phase 3 (Post-network, only if `config.import_store`): acquire `StoreMutationGuard` and open
///    writable `StoreHandle` once to batch-import and materialize every verified catalog NAR.
pub async fn execute_sync_with_store_import(
    config: &StoreDeltaSyncConfig,
    store_target: Option<&StoreImportTarget>,
) -> Result<StoreDeltaSyncReport, RunError> {
    let concurrency = validate_sync_concurrency(config.concurrency, config.transport)?;
    let target = validate_sync_target(config)?;
    let source = validate_sync_source(config)?;
    let validated_basis_target = validate_sync_store_basis_target(config.basis_from_store, &source, store_target)?;
    let validated_import_target = validate_sync_store_import_target(config.import_store, &source, store_target)?;
    let negotiator = build_negotiator(config.max_payload_bytes)?;
    let min_savings_bps = config.min_savings_bps.unwrap_or(DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS);
    validate_min_savings_bps(min_savings_bps)?;

    let (mut entries, catalog_meta) = match source {
        ValidatedSyncSource::Manifest(manifest_path) => {
            (read_and_validate_sync_manifest(&manifest_path)?, CatalogSyncMetadata::default())
        }
        ValidatedSyncSource::Catalog {
            catalog_path,
            output_dir,
            basis_dir,
            expected_system,
            package_filter,
        } => read_and_validate_sync_catalog(
            &catalog_path,
            &output_dir,
            basis_dir.as_deref(),
            expected_system,
            &package_filter,
        )?,
    };
    assert!(!entries.is_empty());
    assert!(entries.len() <= MAX_SYNC_MANIFEST_ITEMS);

    let (store_basis_tempdir, store_basis_hits) = match validated_basis_target {
        Some(basis_target) => {
            let (tempdir, hits) =
                discover_store_basis_for_entries(basis_target, &mut entries, negotiator.transfer().max_payload_bytes())
                    .await?;
            (tempdir, Some(hits))
        }
        None => (None, None),
    };

    let candidate_store_paths = catalog_meta.candidate_store_paths.clone();
    let mut report = match target {
        ValidatedSyncTarget::Quic {
            peer_sock,
            expected_endpoint_id,
            endpoint_id_hex,
        } => {
            execute_sync_quic(
                QuicSyncPeer {
                    peer_sock,
                    expected_endpoint_id,
                    endpoint_id_hex,
                },
                &entries,
                catalog_meta,
                negotiator,
                min_savings_bps,
                concurrency,
            )
            .await?
        }
        ValidatedSyncTarget::Tcp { remote_addr } => {
            execute_sync_tcp(&remote_addr, &entries, catalog_meta, negotiator, min_savings_bps, concurrency).await?
        }
    };
    report.store_basis_hits = store_basis_hits;
    drop(store_basis_tempdir);

    if let Some(import_target) = validated_import_target {
        let import_report = import_synced_catalog_into_store(import_target, &entries, &candidate_store_paths).await?;
        report.store_import = Some(import_report);
    }

    debug_assert_eq!(report.action, "sync");
    debug_assert_eq!(report.concurrency, concurrency);
    debug_assert_eq!(report.total_objects, u64::try_from(entries.len()).unwrap_or(u64::MAX));
    debug_assert_eq!(report.store_basis_hits.is_some(), config.basis_from_store);
    debug_assert_eq!(report.store_import.is_some(), config.import_store);
    Ok(report)
}

fn validate_store_target_dirs(target: &StoreImportTarget) -> Result<(), RunError> {
    if target.store_dir.is_empty() || !Path::new(&target.store_dir).is_absolute() {
        return Err(RunError::Internal(format!(
            "logical store directory must be absolute and non-empty: {:?}",
            target.store_dir
        )));
    }
    if target.output_dir.as_os_str().is_empty() {
        return Err(RunError::Internal("Mantle store output directory must not be empty".to_string()));
    }
    if target.state_dir.as_os_str().is_empty() {
        return Err(RunError::Internal("Mantle store state directory must not be empty".to_string()));
    }
    Ok(())
}

fn validate_sync_store_basis_target<'a>(
    basis_from_store: bool,
    source: &ValidatedSyncSource,
    store_target: Option<&'a StoreImportTarget>,
) -> Result<Option<&'a StoreImportTarget>, RunError> {
    if !basis_from_store {
        return Ok(None);
    }
    if !matches!(source, ValidatedSyncSource::Catalog { .. }) {
        return Err(RunError::Internal("--basis-from-store is only valid with --from-catalog".to_string()));
    }
    let target = store_target.ok_or_else(|| {
        RunError::Internal(
            "--basis-from-store requires a local Mantle store target (invoke through `mantle store delta sync`)"
                .to_string(),
        )
    })?;
    validate_store_target_dirs(target)?;
    Ok(Some(target))
}

fn validate_sync_store_import_target<'a>(
    import_store: bool,
    source: &ValidatedSyncSource,
    store_target: Option<&'a StoreImportTarget>,
) -> Result<Option<&'a StoreImportTarget>, RunError> {
    if !import_store {
        return Ok(None);
    }
    let ValidatedSyncSource::Catalog {
        output_dir: sync_output_dir,
        ..
    } = source
    else {
        return Err(RunError::Internal("--import-store is only valid with --from-catalog".to_string()));
    };
    let target = store_target.ok_or_else(|| {
        RunError::Internal(
            "--import-store requires a local Mantle store target (invoke through `mantle store delta sync`)"
                .to_string(),
        )
    })?;
    validate_store_target_dirs(target)?;
    let same_dir = match (fs::canonicalize(sync_output_dir), fs::canonicalize(&target.output_dir)) {
        (Ok(left), Ok(right)) => left == right,
        _ => sync_output_dir == &target.output_dir,
    };
    if same_dir {
        return Err(RunError::Internal(format!(
            "--import-store requires sync --output-dir ({}) to be distinct from the Mantle store materialization directory ({})",
            sync_output_dir.display(),
            target.output_dir.display(),
        )));
    }
    Ok(Some(target))
}

async fn discover_store_basis_for_entries(
    target: &StoreImportTarget,
    entries: &mut [ValidatedSyncEntry],
    max_payload_bytes: u64,
) -> Result<(Option<tempfile::TempDir>, u64), RunError> {
    assert!(!entries.is_empty());
    assert!(max_payload_bytes > 0);
    assert!(!target.store_dir.is_empty());

    let mut needed_packages: BTreeSet<String> = BTreeSet::new();
    let mut needs_discovery = false;
    for entry in entries.iter() {
        if entry.basis.is_none() {
            needs_discovery = true;
            if let Some(pkg_name) = entry.package.as_deref() {
                needed_packages.insert(pkg_name.to_string());
            }
        }
    }
    if !needs_discovery {
        return Ok((None, 0));
    }

    crunch_store::StoreConfig::preflight_backend_identity_for(
        target.backend,
        &target.state_dir,
        &target.store_dir,
        &target.base_state_dirs,
        target.source_admission.as_deref(),
    )
    .map_err(|error| RunError::Internal(format!("opening store for sync --basis-from-store: {error}")))?;

    // Phase 1 (Pre-network, strictly read-only): open StoreHandle WITHOUT StoreMutationGuard,
    // export verified basis NARs, and drop the handle + all services before returning!
    let store_handle = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: target.backend,
        state_dir: target.state_dir.clone(),
        output_dir: target.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: target.store_dir.clone(),
        base_state_dirs: target.base_state_dirs.clone(),
        source_admission: target.source_admission.clone(),
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening store for sync --basis-from-store: {error}")))?;

    let pathinfo_service = store_handle.pathinfo_service();
    let blob_service = store_handle.blob_service();
    let directory_service = store_handle.directory_service();
    let basis_candidates_by_package =
        index_store_basis_candidates(&pathinfo_service, &needed_packages, "sync --basis-from-store").await?;

    let mut basis_tempdir: Option<tempfile::TempDir> = None;
    let mut exported_by_digest: BTreeMap<[u8; 20], PathBuf> = BTreeMap::new();
    let mut store_basis_hits: u64 = 0;

    for (index, entry) in entries.iter_mut().enumerate() {
        if entry.basis.is_some() {
            continue;
        }
        let exact_target = entry
            .store_path
            .as_deref()
            .and_then(|sp| StorePath::<String>::from_absolute_path_with_prefix(sp.as_bytes(), &target.store_dir).ok());
        let pkg_name = entry.package.as_deref().unwrap_or("");
        let pkg_candidates = basis_candidates_by_package.get(pkg_name).map_or(&[][..], Vec::as_slice);
        let ordered_candidates = order_store_basis_candidates(exact_target.as_ref(), pkg_name, pkg_candidates);

        for candidate in ordered_candidates {
            let candidate_digest = *candidate.digest();
            if let Some(existing_path) = exported_by_digest.get(&candidate_digest) {
                entry.basis = Some(existing_path.clone());
                store_basis_hits = store_basis_hits.saturating_add(1);
                break;
            }
            let Some(nar_bytes) = try_export_verified_store_basis_nar(
                &pathinfo_service,
                &blob_service,
                &directory_service,
                &candidate,
                max_payload_bytes,
            )
            .await
            else {
                continue;
            };
            let tempdir = match basis_tempdir.as_ref() {
                Some(dir) => dir,
                None => {
                    let created =
                        tempfile::Builder::new().prefix("mantle-delta-store-basis-").tempdir().map_err(|err| {
                            RunError::Internal(format!(
                                "creating temporary basis directory for sync --basis-from-store: {err}"
                            ))
                        })?;
                    basis_tempdir.insert(created)
                }
            };
            let nar_blake3 = *blake3::hash(&nar_bytes).as_bytes();
            let basis_file = tempdir.path().join(format!("basis-{index:04}-{}.nar", encode_digest_hex(&nar_blake3)));
            fs::write(&basis_file, &nar_bytes).map_err(|err| {
                RunError::Internal(format!("writing exported store basis NAR {}: {err}", basis_file.display()))
            })?;
            exported_by_digest.insert(candidate_digest, basis_file.clone());
            entry.basis = Some(basis_file);
            store_basis_hits = store_basis_hits.saturating_add(1);
            break;
        }
    }

    drop(pathinfo_service);
    drop(blob_service);
    drop(directory_service);
    drop(store_handle);

    debug_assert!(store_basis_hits <= u64::try_from(entries.len()).unwrap_or(u64::MAX));
    Ok((basis_tempdir, store_basis_hits))
}

fn basis_candidate_rank(candidate_name: &str, exact_target_name: Option<&str>, pkg_name: &str) -> u8 {
    if exact_target_name == Some(candidate_name) {
        0
    } else if !pkg_name.is_empty() && candidate_name == pkg_name {
        1
    } else {
        2
    }
}

fn order_store_basis_candidates(
    exact_target: Option<&StorePath<String>>,
    pkg_name: &str,
    candidates: &[StorePath<String>],
) -> Vec<StorePath<String>> {
    let mut ordered = Vec::with_capacity(candidates.len().saturating_add(usize::from(exact_target.is_some())));
    let mut seen_digests = BTreeSet::new();
    if let Some(exact) = exact_target {
        seen_digests.insert(*exact.digest());
        ordered.push(exact.clone());
    }
    let exact_target_name = exact_target.map(|sp| sp.name().as_str());
    let mut remaining: Vec<StorePath<String>> =
        candidates.iter().filter(|candidate| seen_digests.insert(*candidate.digest())).cloned().collect();
    remaining.sort_by(|left, right| {
        let left_rank = basis_candidate_rank(left.name().as_str(), exact_target_name, pkg_name);
        let right_rank = basis_candidate_rank(right.name().as_str(), exact_target_name, pkg_name);
        left_rank
            .cmp(&right_rank)
            .then_with(|| right.name().as_str().cmp(left.name().as_str()))
            .then_with(|| left.digest().cmp(right.digest()))
    });
    ordered.extend(remaining);
    ordered
}

async fn try_export_verified_store_basis_nar(
    pathinfo_service: &Arc<dyn PathInfoService>,
    blob_service: &Arc<dyn BlobService>,
    directory_service: &Arc<dyn DirectoryService>,
    candidate_path: &StorePath<String>,
    max_payload_bytes: u64,
) -> Option<Vec<u8>> {
    assert!(max_payload_bytes > 0);
    let path_info = match pathinfo_service.get(*candidate_path.digest()).await {
        Ok(Some(info)) => info,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(
                target: "mantle::store_delta",
                store_path = %candidate_path,
                error = %err,
                "skipping local store basis candidate: failed to query PathInfo"
            );
            return None;
        }
    };
    if path_info.store_path != *candidate_path {
        tracing::warn!(
            target: "mantle::store_delta",
            expected = %candidate_path,
            actual = %path_info.store_path,
            "skipping local store basis candidate: PathInfo store path mismatch"
        );
        return None;
    }
    if path_info.nar_size > max_payload_bytes {
        tracing::warn!(
            target: "mantle::store_delta",
            store_path = %candidate_path,
            nar_size = path_info.nar_size,
            max_payload_bytes,
            "skipping local store basis candidate: NAR size exceeds --max-payload-bytes bound"
        );
        return None;
    }
    let nar_bytes = match export_store_nar_bounded(blob_service, directory_service, &path_info, max_payload_bytes).await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                target: "mantle::store_delta",
                store_path = %candidate_path,
                error = %err,
                "skipping local store basis candidate: bounded NAR export failed"
            );
            return None;
        }
    };
    let actual_len = u64::try_from(nar_bytes.len()).unwrap_or(u64::MAX);
    if actual_len != path_info.nar_size {
        tracing::warn!(
            target: "mantle::store_delta",
            store_path = %candidate_path,
            expected_bytes = path_info.nar_size,
            actual_bytes = actual_len,
            "skipping local store basis candidate: exported NAR length mismatch"
        );
        return None;
    }
    let actual_sha256: [u8; 32] = sha2::Sha256::digest(&nar_bytes).into();
    if actual_sha256 != path_info.nar_sha256 {
        tracing::warn!(
            target: "mantle::store_delta",
            store_path = %candidate_path,
            "skipping local store basis candidate: exported NAR failed PathInfo SHA-256 verification"
        );
        return None;
    }
    Some(nar_bytes)
}

async fn import_synced_catalog_into_store(
    target: &StoreImportTarget,
    entries: &[ValidatedSyncEntry],
    catalog_candidate_store_paths: &[String],
) -> Result<StoreDeltaImportReport, RunError> {
    assert!(!entries.is_empty());
    assert!(!target.store_dir.is_empty());

    let selected_store_paths: BTreeSet<&str> = entries.iter().filter_map(|entry| entry.store_path.as_deref()).collect();
    let extra_catalog_paths: Vec<String> = catalog_candidate_store_paths
        .iter()
        .filter(|path| !selected_store_paths.contains(path.as_str()))
        .cloned()
        .collect();

    let mut import_items = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let store_path = entry.store_path.clone().ok_or_else(|| {
            RunError::Internal(format!(
                "synced entry {} is missing catalog store_path required for --import-store",
                entry.object_id
            ))
        })?;
        import_items.push(crunch_store::CatalogNarImportItem {
            store_path,
            nar_file: entry.output.clone(),
            expected_blake3_hex: entry.object_id.clone(),
            expected_nar_hash_sri: entry.nar_hash.clone(),
            candidate_store_paths: if index == 0 {
                extra_catalog_paths.clone()
            } else {
                Vec::new()
            },
        });
    }

    crunch_store::StoreConfig::preflight_backend_identity_for(
        target.backend,
        &target.state_dir,
        &target.store_dir,
        &target.base_state_dirs,
        target.source_admission.as_deref(),
    )
    .map_err(|error| RunError::Internal(format!("opening store for --import-store: {error}")))?;

    let guard = crunch_store::StoreMutationGuard::acquire_wait_bounded(
        &target.state_dir,
        "mantle store delta sync --import-store",
        STORE_DELTA_LOCK_WAIT_TIMEOUT_MS,
    )
    .map_err(|error| RunError::Internal(format!("acquiring store mutation lock for --import-store: {error}")))?;

    let mut store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: target.backend,
        state_dir: target.state_dir.clone(),
        output_dir: target.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: target.store_dir.clone(),
        base_state_dirs: target.base_state_dirs.clone(),
        source_admission: target.source_admission.clone(),
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening store for --import-store: {error}")))?;

    if target.backend == crunch_store::StoreBackend::Casita {
        store
            .recover_casita_gc_under_guard(&guard)
            .await
            .map_err(|error| RunError::Build(format!("recovering Casita GC before --import-store: {error}")))?;
    }

    let report = crunch_store::import_verified_catalog_nars(&store, &import_items)
        .await
        .map_err(|error| RunError::Internal(format!("importing verified catalog NARs into local store: {error}")))?;

    drop(store);
    drop(guard);

    Ok(StoreDeltaImportReport(report))
}

fn validate_sync_concurrency(concurrency: usize, transport: StoreDeltaTransport) -> Result<usize, RunError> {
    if concurrency == 0 || concurrency > MAX_SYNC_CONCURRENCY {
        return Err(RunError::Internal(format!(
            "--concurrency must be within 1..={MAX_SYNC_CONCURRENCY}, got {concurrency}"
        )));
    }
    if transport == StoreDeltaTransport::Tcp && concurrency > 1 {
        return Err(RunError::Internal(format!(
            "--concurrency {concurrency} > 1 requires --transport quic (TCP fallback is sequential)"
        )));
    }
    debug_assert!((1..=MAX_SYNC_CONCURRENCY).contains(&concurrency));
    debug_assert!(transport == StoreDeltaTransport::Quic || concurrency == 1);
    Ok(concurrency)
}

fn validate_sync_target(config: &StoreDeltaSyncConfig) -> Result<ValidatedSyncTarget, RunError> {
    let remote_addr = config.addr.trim();
    if remote_addr.is_empty() {
        return Err(RunError::Internal("--addr must not be empty".to_string()));
    }
    match config.transport {
        StoreDeltaTransport::Tcp => {
            if config.endpoint_id.is_some() {
                return Err(RunError::Internal("--endpoint-id is only valid with --transport quic".to_string()));
            }
            debug_assert!(!remote_addr.is_empty());
            debug_assert!(config.endpoint_id.is_none());
            Ok(ValidatedSyncTarget::Tcp {
                remote_addr: remote_addr.to_string(),
            })
        }
        StoreDeltaTransport::Quic => {
            let raw_id = config.endpoint_id.as_deref().ok_or_else(|| {
                RunError::Internal("--endpoint-id <64-hex> is required when --transport quic is selected".to_string())
            })?;
            let trimmed_id = raw_id.trim();
            let parsed_id = parse_iroh_endpoint_hex(trimmed_id).map_err(|err| {
                RunError::Internal(format!("invalid --endpoint-id '{trimmed_id}' for --transport quic: {err}"))
            })?;
            let peer_sock = remote_addr.parse::<SocketAddr>().map_err(|err| {
                RunError::Internal(format!("parsing store delta QUIC --addr address '{remote_addr}': {err}"))
            })?;
            debug_assert_eq!(trimmed_id.len(), BLAKE3_HEX_LEN);
            debug_assert!(!remote_addr.is_empty());
            Ok(ValidatedSyncTarget::Quic {
                peer_sock,
                expected_endpoint_id: parsed_id,
                endpoint_id_hex: trimmed_id.to_string(),
            })
        }
    }
}

fn validate_sync_source(config: &StoreDeltaSyncConfig) -> Result<ValidatedSyncSource, RunError> {
    match (&config.manifest, &config.from_catalog) {
        (Some(_), Some(_)) => {
            Err(RunError::Internal("--manifest and --from-catalog are mutually exclusive".to_string()))
        }
        (None, None) => Err(RunError::Internal("either --manifest or --from-catalog is required".to_string())),
        (Some(manifest_path), None) => {
            if manifest_path.as_os_str().is_empty() {
                return Err(RunError::Internal("--manifest path must not be empty".to_string()));
            }
            if config.output_dir.is_some() {
                return Err(RunError::Internal("--output-dir is only valid with --from-catalog".to_string()));
            }
            if config.basis_dir.is_some() {
                return Err(RunError::Internal("--basis-dir is only valid with --from-catalog".to_string()));
            }
            if config.basis_from_store {
                return Err(RunError::Internal("--basis-from-store is only valid with --from-catalog".to_string()));
            }
            if config.system.is_some() {
                return Err(RunError::Internal("--system is only valid with --from-catalog".to_string()));
            }
            if !config.packages.is_empty() {
                return Err(RunError::Internal("--package is only valid with --from-catalog".to_string()));
            }
            if config.import_store {
                return Err(RunError::Internal("--import-store is only valid with --from-catalog".to_string()));
            }
            debug_assert!(!manifest_path.as_os_str().is_empty());
            debug_assert!(config.from_catalog.is_none());
            Ok(ValidatedSyncSource::Manifest(manifest_path.clone()))
        }
        (None, Some(catalog_path)) => {
            if catalog_path.as_os_str().is_empty() {
                return Err(RunError::Internal("--from-catalog path must not be empty".to_string()));
            }
            let output_dir = config.output_dir.clone().ok_or_else(|| {
                RunError::Internal("--output-dir <DIR> is required when --from-catalog is selected".to_string())
            })?;
            if output_dir.as_os_str().is_empty() {
                return Err(RunError::Internal("--output-dir path must not be empty".to_string()));
            }
            if let Some(basis_dir) = config.basis_dir.as_deref()
                && basis_dir.as_os_str().is_empty()
            {
                return Err(RunError::Internal("--basis-dir path must not be empty".to_string()));
            }
            let expected_system = match config.system.as_deref() {
                Some(raw_sys) => Some(parse_sync_catalog_system(raw_sys)?),
                None => None,
            };
            debug_assert!(!catalog_path.as_os_str().is_empty());
            debug_assert!(!output_dir.as_os_str().is_empty());
            Ok(ValidatedSyncSource::Catalog {
                catalog_path: catalog_path.clone(),
                output_dir,
                basis_dir: config.basis_dir.clone(),
                expected_system,
                package_filter: config.packages.clone(),
            })
        }
    }
}

fn parse_sync_catalog_system(raw: &str) -> Result<CatalogSystem, RunError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RunError::Internal("--system must not be empty".to_string()));
    }
    let parsed = CatalogSystem::parse_str(trimmed)
        .map_err(|reason| RunError::Internal(format!("unsupported --system '{trimmed}': {reason}")))?;
    debug_assert!(!parsed.as_triple().is_empty());
    debug_assert!(!parsed.as_tag().is_empty());
    Ok(parsed)
}

fn read_and_validate_sync_catalog(
    catalog_path: &Path,
    output_dir: &Path,
    basis_dir: Option<&Path>,
    expected_system: Option<CatalogSystem>,
    package_filter: &[String],
) -> Result<(Vec<ValidatedSyncEntry>, CatalogSyncMetadata), RunError> {
    assert!(!catalog_path.as_os_str().is_empty());
    assert!(!output_dir.as_os_str().is_empty());

    let raw_bytes = read_bounded_file(catalog_path, "sync catalog", MAX_SYNC_CATALOG_BYTES, "maximum sync catalog")?;
    let raw_text = std::str::from_utf8(&raw_bytes).map_err(|err| {
        RunError::Internal(format!("sync catalog {} is not valid UTF-8: {err}", catalog_path.display()))
    })?;
    let catalog = CatalogLock::from_json_str(raw_text)
        .map_err(|err| RunError::Internal(format!("parsing sync catalog JSON {}: {err}", catalog_path.display())))?;

    if catalog.packages.is_empty() {
        return Err(RunError::Internal(format!(
            "sync catalog {} must contain at least one package entry",
            catalog_path.display()
        )));
    }
    if catalog.packages.len() > MAX_SYNC_MANIFEST_ITEMS {
        return Err(RunError::Internal(format!(
            "sync catalog {} exceeds maximum entry limit ({} > {MAX_SYNC_MANIFEST_ITEMS})",
            catalog_path.display(),
            catalog.packages.len()
        )));
    }
    if let Some(required_system) = expected_system
        && catalog.system != required_system
    {
        return Err(RunError::Internal(format!(
            "sync catalog {} system mismatch: catalog targets '{}' ({}), but --system requires '{}' ({})",
            catalog_path.display(),
            catalog.system.as_triple(),
            catalog.system.as_tag(),
            required_system.as_triple(),
            required_system.as_tag(),
        )));
    }

    let selected_names = select_catalog_package_names(&catalog, catalog_path, package_filter)?;
    let basis_files = match basis_dir {
        Some(dir) => Some(collect_basis_dir_files(dir)?),
        None => None,
    };

    let entries =
        synthesize_catalog_sync_entries(&catalog, &selected_names, output_dir, basis_dir, basis_files.as_deref())?;
    let candidate_store_paths: Vec<String> = catalog
        .packages
        .values()
        .map(|entry| entry.store_path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let metadata = CatalogSyncMetadata {
        catalog_system: Some(catalog.system.as_triple().to_string()),
        catalog_packages_selected: Some(selected_names.len()),
        candidate_store_paths,
    };
    debug_assert!(!entries.is_empty());
    debug_assert!(entries.len() <= MAX_SYNC_MANIFEST_ITEMS);
    Ok((entries, metadata))
}

fn select_catalog_package_names(
    catalog: &CatalogLock,
    catalog_path: &Path,
    package_filter: &[String],
) -> Result<Vec<String>, RunError> {
    assert!(!catalog.packages.is_empty());
    assert!(catalog.packages.len() <= MAX_SYNC_MANIFEST_ITEMS);

    if package_filter.is_empty() {
        let names: Vec<String> = catalog.packages.keys().cloned().collect();
        debug_assert_eq!(names.len(), catalog.packages.len());
        return Ok(names);
    }

    let mut selected_set = BTreeSet::new();
    for raw_name in package_filter {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return Err(RunError::Internal("--package name must not be empty".to_string()));
        }
        if !catalog.packages.contains_key(trimmed) {
            return Err(RunError::Internal(format!(
                "requested --package '{trimmed}' not found in sync catalog {} (system {})",
                catalog_path.display(),
                catalog.system.as_triple()
            )));
        }
        selected_set.insert(trimmed.to_string());
    }

    let names: Vec<String> = selected_set.into_iter().collect();
    debug_assert!(!names.is_empty());
    debug_assert!(names.len() <= catalog.packages.len());
    Ok(names)
}

fn synthesize_catalog_sync_entries(
    catalog: &CatalogLock,
    selected_names: &[String],
    output_dir: &Path,
    basis_dir: Option<&Path>,
    basis_files: Option<&[String]>,
) -> Result<Vec<ValidatedSyncEntry>, RunError> {
    assert!(!selected_names.is_empty());
    assert!(selected_names.len() <= MAX_SYNC_MANIFEST_ITEMS);

    let mut seen_outputs: BTreeMap<PathBuf, ([u8; 32], Option<String>)> = BTreeMap::new();
    let mut entries = Vec::with_capacity(selected_names.len());

    for pkg_name in selected_names {
        let entry = catalog.packages.get(pkg_name).ok_or_else(|| {
            RunError::Internal(format!("selected catalog package '{pkg_name}' missing from catalog map"))
        })?;
        let target_digest = parse_blake3_hex(&entry.blake3).map_err(|err| {
            RunError::Internal(format!("catalog package '{pkg_name}' invalid blake3 '{}': {err}", entry.blake3))
        })?;
        let store_basename = extract_safe_store_basename(pkg_name, &entry.store_path)?;
        let output_path = output_dir.join(&store_basename);

        if let Some((existing_digest, existing_nar_hash)) = seen_outputs.get(&output_path) {
            if *existing_digest == target_digest && *existing_nar_hash == entry.nar_hash {
                continue;
            }
            return Err(RunError::Internal(format!(
                "catalog package '{pkg_name}' conflicts on output path {} with different BLAKE3 or nar_hash digest",
                output_path.display()
            )));
        }
        seen_outputs.insert(output_path.clone(), (target_digest, entry.nar_hash.clone()));

        let basis = match (basis_dir, basis_files) {
            (Some(dir), Some(files)) => find_catalog_basis_file(dir, files, &store_basename, pkg_name),
            _ => None,
        };
        entries.push(ValidatedSyncEntry {
            package: Some(pkg_name.clone()),
            store_path: Some(entry.store_path.clone()),
            nar_hash: entry.nar_hash.clone(),
            object_id: encode_digest_hex(&target_digest),
            target_digest,
            basis,
            output: output_path,
        });
    }

    debug_assert!(!entries.is_empty());
    debug_assert!(entries.len() <= selected_names.len());
    Ok(entries)
}

fn extract_safe_store_basename(package: &str, store_path: &str) -> Result<String, RunError> {
    assert!(!package.is_empty());
    let (_store_root, basename) = crunch_store::store_prefix::validate_store_entry_path(store_path)
        .map_err(|err| RunError::Internal(format!("catalog package '{package}' store_path '{store_path}': {err}")))?;
    debug_assert!(!basename.is_empty());
    debug_assert!(!basename.contains('/'));
    Ok(basename.to_string())
}

fn collect_basis_dir_files(basis_dir: &Path) -> Result<Vec<String>, RunError> {
    assert!(!basis_dir.as_os_str().is_empty());
    if !basis_dir.is_dir() {
        return Err(RunError::Internal(format!(
            "sync --basis-dir {} does not exist or is not a directory",
            basis_dir.display()
        )));
    }
    let entries = fs::read_dir(basis_dir)
        .map_err(|err| RunError::Internal(format!("reading sync --basis-dir {}: {err}", basis_dir.display())))?;
    let mut file_names = Vec::new();
    let mut scanned_count: usize = 0;
    for entry_res in entries {
        scanned_count = scanned_count.saturating_add(1);
        if scanned_count > MAX_BASIS_DIR_ENTRIES {
            return Err(RunError::Internal(format!(
                "sync --basis-dir {} exceeds maximum scanned entry limit ({MAX_BASIS_DIR_ENTRIES})",
                basis_dir.display()
            )));
        }
        let entry = entry_res
            .map_err(|err| RunError::Internal(format!("iterating sync --basis-dir {}: {err}", basis_dir.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|err| RunError::Internal(format!("inspecting basis entry {}: {err}", entry.path().display())))?;
        if !file_type.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            file_names.push(name.to_string());
        }
    }
    file_names.sort();
    debug_assert!(file_names.len() <= MAX_BASIS_DIR_ENTRIES);
    Ok(file_names)
}

fn find_catalog_basis_file(
    basis_dir: &Path,
    basis_files: &[String],
    store_basename: &str,
    pkg_name: &str,
) -> Option<PathBuf> {
    assert!(!store_basename.is_empty());
    assert!(!pkg_name.is_empty());

    if basis_files.binary_search_by(|name| name.as_str().cmp(store_basename)).is_ok() {
        return Some(basis_dir.join(store_basename));
    }
    if let Some(exact_pkg_match) = basis_files.iter().find(|candidate| {
        candidate
            .split_once('-')
            .is_some_and(|(hash_part, name_part)| !hash_part.is_empty() && name_part == pkg_name)
    }) {
        return Some(basis_dir.join(exact_pkg_match));
    }
    basis_files
        .iter()
        .find(|candidate| {
            candidate.split_once('-').is_some_and(|(hash_part, name_part)| {
                !hash_part.is_empty()
                    && name_part.starts_with(pkg_name)
                    && name_part.as_bytes().get(pkg_name.len()) == Some(&b'-')
            })
        })
        .map(|versioned_match| basis_dir.join(versioned_match))
}

fn read_and_validate_sync_manifest(manifest_path: &Path) -> Result<Vec<ValidatedSyncEntry>, RunError> {
    assert!(!manifest_path.as_os_str().is_empty());
    let raw_bytes = read_bounded_payload_file(manifest_path, "sync manifest", MAX_SYNC_MANIFEST_BYTES)?;
    let raw_entries: Vec<StoreDeltaSyncManifestEntry> = serde_json::from_slice(&raw_bytes)
        .map_err(|err| RunError::Internal(format!("parsing sync manifest JSON {}: {err}", manifest_path.display())))?;
    if raw_entries.is_empty() {
        return Err(RunError::Internal(format!(
            "sync manifest {} must contain at least one object entry",
            manifest_path.display()
        )));
    }
    if raw_entries.len() > MAX_SYNC_MANIFEST_ITEMS {
        return Err(RunError::Internal(format!(
            "sync manifest {} exceeds maximum entry limit ({} > {MAX_SYNC_MANIFEST_ITEMS})",
            manifest_path.display(),
            raw_entries.len()
        )));
    }

    let mut seen_outputs = BTreeSet::new();
    let mut validated = Vec::with_capacity(raw_entries.len());
    for (index, entry) in raw_entries.into_iter().enumerate() {
        let target_digest = parse_blake3_hex(&entry.object_id).map_err(|err| {
            RunError::Internal(format!("sync manifest entry[{index}] invalid object_id '{}': {err}", entry.object_id))
        })?;
        if entry.output.as_os_str().is_empty() {
            return Err(RunError::Internal(format!("sync manifest entry[{index}] output path must not be empty")));
        }
        if let Some(basis_path) = entry.basis.as_ref()
            && basis_path.as_os_str().is_empty()
        {
            return Err(RunError::Internal(format!(
                "sync manifest entry[{index}] basis path must not be empty when present"
            )));
        }
        if !seen_outputs.insert(entry.output.clone()) {
            return Err(RunError::Internal(format!(
                "sync manifest entry[{index}] duplicates output path {}",
                entry.output.display()
            )));
        }
        validated.push(ValidatedSyncEntry {
            package: None,
            store_path: None,
            nar_hash: None,
            object_id: encode_digest_hex(&target_digest),
            target_digest,
            basis: entry.basis,
            output: entry.output,
        });
    }
    debug_assert!(!validated.is_empty());
    debug_assert!(validated.len() <= MAX_SYNC_MANIFEST_ITEMS);
    Ok(validated)
}

struct QuicSyncPeer {
    peer_sock: SocketAddr,
    expected_endpoint_id: [u8; 32],
    endpoint_id_hex: String,
}

async fn execute_sync_quic(
    peer: QuicSyncPeer,
    entries: &[ValidatedSyncEntry],
    catalog_meta: CatalogSyncMetadata,
    negotiator: FastCdcPeerDeltaNegotiator,
    min_savings_bps: u16,
    concurrency: usize,
) -> Result<StoreDeltaSyncReport, RunError> {
    let QuicSyncPeer {
        peer_sock,
        expected_endpoint_id,
        endpoint_id_hex,
    } = peer;
    assert!(!entries.is_empty());
    assert!((1..=MAX_SYNC_CONCURRENCY).contains(&concurrency));
    assert!(min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    let limit_bytes = negotiator.transfer().max_payload_bytes();

    let session = Arc::new(
        tokio::time::timeout(
            Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS),
            connect_quic_alpn_session(peer_sock, expected_endpoint_id, IROH_DELTA_ALPN),
        )
        .await
        .map_err(|_| {
            RunError::Internal(format!(
                "timed out connecting to QUIC store delta peer {peer_sock} after {PEER_DELTA_IO_TIMEOUT_SECS}s"
            ))
        })?
        .map_err(|err| RunError::Internal(format!("connecting to Ed25519 QUIC store delta peer {peer_sock}: {err}")))?,
    );

    let handshake_count = session.handshake_count();
    debug_assert_eq!(handshake_count, 1);

    let effective_concurrency = concurrency.min(entries.len());
    let semaphore = Arc::new(Semaphore::new(effective_concurrency));
    let mut join_set: JoinSet<Result<(usize, StoreDeltaSyncItemReport), RunError>> = JoinSet::new();
    let mut ordered_items: Vec<Option<StoreDeltaSyncItemReport>> = vec![None; entries.len()];
    let mut next_index: usize = 0;

    while next_index < entries.len() || !join_set.is_empty() {
        while next_index < entries.len() && join_set.len() < effective_concurrency {
            let permit = Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .map_err(|_| RunError::Internal("QUIC sync concurrency semaphore closed unexpectedly".to_string()))?;
            let task_index = next_index;
            let entry = entries[task_index].clone();
            let task_session = Arc::clone(&session);
            next_index = next_index.saturating_add(1);

            join_set.spawn(async move {
                let _permit = permit;
                let mut stream = task_session.open_bi().await.map_err(|err| {
                    RunError::Internal(format!(
                        "opening QUIC batch sync stream for {} on {peer_sock}: {err}",
                        entry.object_id
                    ))
                })?;
                match sync_single_entry_over_stream(
                    &mut stream,
                    &entry,
                    negotiator,
                    min_savings_bps,
                    limit_bytes,
                    "QUIC",
                )
                .await
                {
                    Ok(item_report) => {
                        let _ = stream.finish_send();
                        Ok((task_index, item_report))
                    }
                    Err(err) => {
                        stream.stop_recv(1);
                        stream.reset_send(1);
                        Err(err)
                    }
                }
            });
        }

        if let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok((idx, item_report))) => {
                    debug_assert!(idx < ordered_items.len());
                    debug_assert!(ordered_items[idx].is_none());
                    ordered_items[idx] = Some(item_report);
                }
                Ok(Err(err)) => {
                    session.close(1, b"sync-failed");
                    abort_and_drain_quic_tasks(&mut join_set).await;
                    session.close_and_wait_idle(1, b"sync-failed").await;
                    return Err(err);
                }
                Err(join_err) => {
                    session.close(1, b"sync-task-failed");
                    abort_and_drain_quic_tasks(&mut join_set).await;
                    session.close_and_wait_idle(1, b"sync-task-failed").await;
                    return Err(RunError::Internal(format!("QUIC batch sync worker task failed: {join_err}")));
                }
            }
        }
    }

    let mut items = Vec::with_capacity(entries.len());
    for maybe_item in ordered_items {
        let item = maybe_item
            .ok_or_else(|| RunError::Internal("QUIC batch sync missing completed item report".to_string()))?;
        items.push(item);
    }

    debug_assert_eq!(session.handshake_count(), 1);
    debug_assert_eq!(session.streams_opened(), u64::try_from(entries.len()).unwrap_or(u64::MAX));
    session.close_and_wait_idle(0, b"done").await;

    Ok(build_sync_report(
        StoreDeltaTransport::Quic,
        Some(endpoint_id_hex),
        Some(IROH_DELTA_ALPN.to_string()),
        catalog_meta,
        concurrency,
        handshake_count,
        items,
    ))
}

async fn execute_sync_tcp(
    remote_addr: &str,
    entries: &[ValidatedSyncEntry],
    catalog_meta: CatalogSyncMetadata,
    negotiator: FastCdcPeerDeltaNegotiator,
    min_savings_bps: u16,
    concurrency: usize,
) -> Result<StoreDeltaSyncReport, RunError> {
    assert!(!entries.is_empty());
    assert_eq!(concurrency, 1);
    assert!(min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    let limit_bytes = negotiator.transfer().max_payload_bytes();

    let mut items = Vec::with_capacity(entries.len());
    let mut handshake_count: u64 = 0;
    for entry in entries {
        let mut stream =
            tokio::time::timeout(Duration::from_secs(PEER_DELTA_IO_TIMEOUT_SECS), TcpStream::connect(remote_addr))
                .await
                .map_err(|_| {
                    RunError::Internal(format!(
                        "timed out connecting to store delta peer {remote_addr} after {PEER_DELTA_IO_TIMEOUT_SECS}s"
                    ))
                })?
                .map_err(|err| RunError::Internal(format!("connecting to store delta peer {remote_addr}: {err}")))?;
        handshake_count = handshake_count.saturating_add(1);

        let item_report =
            sync_single_entry_over_stream(&mut stream, entry, negotiator, min_savings_bps, limit_bytes, "TCP").await?;
        items.push(item_report);
    }

    debug_assert_eq!(handshake_count, u64::try_from(entries.len()).unwrap_or(u64::MAX));
    Ok(build_sync_report(
        StoreDeltaTransport::Tcp,
        None,
        None,
        catalog_meta,
        concurrency,
        handshake_count,
        items,
    ))
}

async fn sync_single_entry_over_stream<S>(
    stream: &mut S,
    entry: &ValidatedSyncEntry,
    negotiator: FastCdcPeerDeltaNegotiator,
    min_savings_bps: u16,
    limit_bytes: u64,
    transport_label: &str,
) -> Result<StoreDeltaSyncItemReport, RunError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    assert!(limit_bytes > 0);
    assert!(min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);

    let local_basis = match entry.basis.as_deref() {
        Some(basis_path) => {
            let basis_bytes = read_bounded_payload_file(basis_path, "sync basis", limit_bytes)?;
            let basis_digest = *blake3::hash(&basis_bytes).as_bytes();
            Some(LocalPullBase {
                digest: basis_digest,
                bytes: basis_bytes,
            })
        }
        None => None,
    };
    let base_digest = local_basis.as_ref().map(|base| base.digest);
    let local_base_bytes = local_basis.as_ref().map(|base| base.bytes.as_slice());

    let request = PeerDeltaPullRequest::new(entry.target_digest, base_digest)
        .with_max_payload_bytes(limit_bytes)
        .with_min_savings_bps(min_savings_bps);

    let (outcome, framed_wire_bytes) = tokio::time::timeout(
        Duration::from_secs(PEER_DELTA_PULL_TIMEOUT_SECS),
        negotiator.pull_over_stream(stream, &request, local_base_bytes),
    )
    .await
    .map_err(|_| {
        RunError::Internal(format!(
            "timed out syncing {} over {transport_label} after {PEER_DELTA_PULL_TIMEOUT_SECS}s",
            entry.object_id
        ))
    })?
    .map_err(|err| {
        RunError::Internal(format!("syncing FastCDC store delta for {} over {transport_label}: {err}", entry.object_id))
    })?;

    // Fail-closed final BLAKE3 verification MUST succeed before touching `entry.output`.
    let verified_blake3 = *blake3::hash(&outcome.payload).as_bytes();
    if verified_blake3 != entry.target_digest {
        return Err(RunError::Internal(format!(
            "synced target payload for {} failed final BLAKE3 verification",
            entry.object_id
        )));
    }

    write_atomic_bytes(&entry.output, &outcome.payload, "synced target")?;
    debug_assert_eq!(outcome.telemetry.target_blake3, entry.target_digest);
    debug_assert_eq!(u64::try_from(outcome.payload.len()).unwrap_or(u64::MAX), outcome.telemetry.target_bytes);

    let blake3_hex = crunch_store::Blake3Hex::from_bytes(&verified_blake3);
    Ok(StoreDeltaSyncItemReport {
        package: entry.package.clone(),
        object_id: entry.object_id.clone(),
        mode: outcome.telemetry.mode,
        raw_bytes: outcome.telemetry.target_bytes,
        wire_bytes: outcome.telemetry.wire_bytes,
        framed_wire_bytes,
        blake3: blake3_hex,
        output: entry.output.display().to_string(),
        savings_bps: outcome.telemetry.savings_bps,
        fallback_reason: outcome.telemetry.fallback_reason,
        is_verified: true,
    })
}

fn build_sync_report(
    transport: StoreDeltaTransport,
    endpoint_id: Option<String>,
    alpn: Option<String>,
    catalog_meta: CatalogSyncMetadata,
    concurrency: usize,
    handshake_count: u64,
    items: Vec<StoreDeltaSyncItemReport>,
) -> StoreDeltaSyncReport {
    let mut identical_count: u64 = 0;
    let mut delta_count: u64 = 0;
    let mut full_count: u64 = 0;
    let mut raw_bytes_total: u64 = 0;
    let mut wire_bytes_total: u64 = 0;
    let mut framed_wire_bytes_total: u64 = 0;

    for item in &items {
        match item.mode {
            PeerDeltaTransferMode::Identical => identical_count = identical_count.saturating_add(1),
            PeerDeltaTransferMode::VerifiedDelta => delta_count = delta_count.saturating_add(1),
            PeerDeltaTransferMode::FullBlob => full_count = full_count.saturating_add(1),
        }
        raw_bytes_total = raw_bytes_total.saturating_add(item.raw_bytes);
        wire_bytes_total = wire_bytes_total.saturating_add(item.wire_bytes);
        framed_wire_bytes_total = framed_wire_bytes_total.saturating_add(item.framed_wire_bytes);
    }

    let total_objects = u64::try_from(items.len()).unwrap_or(u64::MAX);
    let wire_ratio_ppm = compute_wire_ratio_ppm(wire_bytes_total, raw_bytes_total);
    let wire_ratio = if raw_bytes_total == 0 {
        0.0
    } else {
        wire_bytes_total as f64 / raw_bytes_total as f64
    };
    let bytes_saved = raw_bytes_total.saturating_sub(wire_bytes_total);

    debug_assert_eq!(identical_count.saturating_add(delta_count).saturating_add(full_count), total_objects);
    debug_assert!(handshake_count > 0 || total_objects == 0);
    debug_assert!((1..=MAX_SYNC_CONCURRENCY).contains(&concurrency));

    StoreDeltaSyncReport {
        action: "sync".to_string(),
        transport,
        endpoint_id,
        alpn,
        catalog_system: catalog_meta.catalog_system,
        catalog_packages_selected: catalog_meta.catalog_packages_selected,
        concurrency,
        handshake_count,
        total_objects,
        identical_count,
        delta_count,
        full_count,
        raw_bytes_total,
        wire_bytes_total,
        framed_wire_bytes_total,
        wire_ratio,
        wire_ratio_ppm,
        bytes_saved,
        store_basis_hits: None,
        items,
        store_import: None,
    }
}

#[derive(Debug, Clone)]
struct CatalogServeEntry {
    store_path: StorePath<String>,
    expected_nar_sha256: Option<[u8; 32]>,
    package_names: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct CatalogServeIndex {
    entries: BTreeMap<[u8; 32], CatalogServeEntry>,
    package_names: BTreeSet<String>,
}

struct CatalogStoreBackend {
    entries: BTreeMap<[u8; 32], CatalogServeEntry>,
    basis_candidates_by_package: BTreeMap<String, Vec<StorePath<String>>>,
    pathinfo_service: Arc<dyn PathInfoService>,
    blob_service: Arc<dyn BlobService>,
    directory_service: Arc<dyn DirectoryService>,
    store_backed_exports: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct VerifiedNarCacheStats {
    hits: u64,
    misses: u64,
    evictions: u64,
    cached_entries: usize,
    cached_bytes: u64,
}

struct VerifiedNarCacheEntry {
    payload: Arc<Vec<u8>>,
    last_access_tick: u64,
}

/// Pure, bounded, byte-budgeted in-memory LRU cache keyed by verified 32-byte BLAKE3 digest.
///
/// Stores `Arc<Vec<u8>>` for zero-copy sharing across concurrent QUIC/TCP peer delta streams.
/// Callers MUST only insert payloads whose BLAKE3 digest (and SHA-256 / SRI where applicable) has
/// already been cryptographically verified.
struct VerifiedNarLruCache {
    max_bytes: u64,
    current_bytes: u64,
    next_tick: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    entries: HashMap<[u8; 32], VerifiedNarCacheEntry>,
    lru_order: BTreeMap<u64, [u8; 32]>,
}

impl VerifiedNarLruCache {
    fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            next_tick: 1,
            hits: 0,
            misses: 0,
            evictions: 0,
            entries: HashMap::new(),
            lru_order: BTreeMap::new(),
        }
    }

    fn from_mib(max_mib: u64) -> Self {
        Self::new(max_mib.saturating_mul(BYTES_PER_MIB))
    }

    fn get(&mut self, key: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            self.misses = self.misses.saturating_add(1);
            return None;
        }
        let Some(entry) = self.entries.get_mut(key) else {
            self.misses = self.misses.saturating_add(1);
            return None;
        };
        let old_tick = entry.last_access_tick;
        let payload = Arc::clone(&entry.payload);
        let new_tick = self.next_tick;
        self.next_tick = self.next_tick.saturating_add(1);
        entry.last_access_tick = new_tick;
        let removed = self.lru_order.remove(&old_tick);
        debug_assert_eq!(removed, Some(*key));
        self.lru_order.insert(new_tick, *key);
        self.hits = self.hits.saturating_add(1);
        debug_assert_eq!(self.entries.len(), self.lru_order.len());
        Some(payload)
    }

    fn insert_verified(&mut self, key: [u8; 32], payload: Arc<Vec<u8>>) -> bool {
        debug_assert_eq!(
            *blake3::hash(payload.as_slice()).as_bytes(),
            key,
            "VerifiedNarLruCache must only cache BLAKE3-verified payloads"
        );
        let entry_bytes = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        if self.max_bytes == 0 || entry_bytes > self.max_bytes {
            return false;
        }

        if let Some(existing) = self.entries.remove(&key) {
            let removed = self.lru_order.remove(&existing.last_access_tick);
            debug_assert_eq!(removed, Some(key));
            let old_bytes = u64::try_from(existing.payload.len()).unwrap_or(u64::MAX);
            self.current_bytes = self.current_bytes.saturating_sub(old_bytes);
        }

        while self.current_bytes.saturating_add(entry_bytes) > self.max_bytes {
            let Some((_oldest_tick, oldest_key)) = self.lru_order.pop_first() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                let evicted_bytes = u64::try_from(evicted.payload.len()).unwrap_or(u64::MAX);
                self.current_bytes = self.current_bytes.saturating_sub(evicted_bytes);
                self.evictions = self.evictions.saturating_add(1);
            }
        }

        let tick = self.next_tick;
        self.next_tick = self.next_tick.saturating_add(1);
        self.lru_order.insert(tick, key);
        self.entries.insert(key, VerifiedNarCacheEntry {
            payload,
            last_access_tick: tick,
        });
        self.current_bytes = self.current_bytes.saturating_add(entry_bytes);
        debug_assert!(self.current_bytes <= self.max_bytes);
        debug_assert_eq!(self.entries.len(), self.lru_order.len());
        true
    }

    fn stats(&self) -> VerifiedNarCacheStats {
        VerifiedNarCacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            cached_entries: self.entries.len(),
            cached_bytes: self.current_bytes,
        }
    }
}

#[derive(Clone)]
enum SingleFlightState {
    Pending,
    Ready(Arc<Vec<u8>>),
    Aborted,
}

enum LookupOrExportSlot<'a> {
    CacheHit(Arc<Vec<u8>>),
    Follower(tokio::sync::watch::Receiver<SingleFlightState>),
    Leader(InFlightExportGuard<'a>),
}

enum SingleFlightAcquire<'a> {
    Resolved(Arc<Vec<u8>>),
    Leader(Option<InFlightExportGuard<'a>>),
}

struct InFlightExportGuard<'a> {
    backend: &'a StoreServeBackend,
    digest: [u8; 32],
    sender: tokio::sync::watch::Sender<SingleFlightState>,
    is_completed: bool,
}

impl InFlightExportGuard<'_> {
    fn complete_with_payload(mut self, payload: &Arc<Vec<u8>>) {
        // Strict lock order: in_flight_exports -> nar_cache.
        // Insert into VerifiedNarLruCache BEFORE removing from in_flight_exports and broadcasting
        // on the watch channel so no concurrent arrival can observe both an LRU miss and an absent
        // in-flight slot.
        let mut inflight = match self.backend.in_flight_exports.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.backend.insert_verified_nar(self.digest, payload);
        inflight.remove(&self.digest);
        self.is_completed = true;
        let _ = self.sender.send(SingleFlightState::Ready(Arc::clone(payload)));
        drop(inflight);
    }
}

impl Drop for InFlightExportGuard<'_> {
    fn drop(&mut self) {
        if self.is_completed {
            return;
        }
        let mut inflight = match self.backend.in_flight_exports.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inflight.remove(&self.digest);
        let _ = self.sender.send(SingleFlightState::Aborted);
        drop(inflight);
    }
}

struct StoreServeBackend {
    /// Optional read-only on-disk BLAKE3 blob directory (`--store-dir`), checked before
    /// falling back to live `StoreHandle` NAR export when combined with `--from-catalog`.
    store_dir: Option<PathBuf>,
    /// Optional live read-only Mantle store catalog index (`--from-catalog`).
    catalog: Option<Arc<CatalogStoreBackend>>,
    /// Optional bounded in-memory verified-NAR LRU cache (`None` when `--nar-cache-mb 0`).
    nar_cache: Option<Mutex<VerifiedNarLruCache>>,
    /// Per-digest single-flight coalescing table shared by BOTH target and basis NAR lookups so
    /// concurrent peers requesting the same cold digest never stampede `redb`/castore.
    in_flight_exports: Mutex<HashMap<[u8; 32], tokio::sync::watch::Sender<SingleFlightState>>>,
    /// Number of cold follower requests satisfied directly from an in-flight export without
    /// touching `redb`/castore or double-counting as a `VerifiedNarLruCache` hit.
    single_flight_coalesced: AtomicU64,
}

impl StoreServeBackend {
    fn has_source(&self) -> bool {
        let dir_ok = self.store_dir.as_deref().is_none_or(Path::is_dir);
        dir_ok && (self.store_dir.is_some() || self.catalog.is_some())
    }

    fn catalog_entries_count(&self) -> Option<usize> {
        self.catalog.as_ref().map(|catalog| catalog.entries.len())
    }

    fn store_backed_exports_count(&self) -> Option<u64> {
        self.catalog.as_ref().map(|catalog| catalog.store_backed_exports.load(Ordering::Relaxed))
    }

    fn single_flight_coalesced_count(&self) -> u64 {
        self.single_flight_coalesced.load(Ordering::Relaxed)
    }

    fn get_cached_nar(&self, digest: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        let cache = self.nar_cache.as_ref()?;
        let mut guard = match cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(digest)
    }

    fn insert_verified_nar(&self, digest: [u8; 32], payload: &Arc<Vec<u8>>) {
        let Some(cache) = self.nar_cache.as_ref() else {
            return;
        };
        let mut guard = match cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = guard.insert_verified(digest, Arc::clone(payload));
    }

    fn lookup_or_acquire_export_slot(&self, digest: [u8; 32]) -> LookupOrExportSlot<'_> {
        // Strict lock order: in_flight_exports -> nar_cache.
        let mut inflight = match self.in_flight_exports.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cached) = self.get_cached_nar(&digest) {
            return LookupOrExportSlot::CacheHit(cached);
        }
        if let Some(existing_tx) = inflight.get(&digest) {
            return LookupOrExportSlot::Follower(existing_tx.subscribe());
        }
        let (tx, _rx) = tokio::sync::watch::channel(SingleFlightState::Pending);
        inflight.insert(digest, tx.clone());
        LookupOrExportSlot::Leader(InFlightExportGuard {
            backend: self,
            digest,
            sender: tx,
            is_completed: false,
        })
    }

    async fn acquire_cached_or_single_flight(&self, digest: [u8; 32]) -> SingleFlightAcquire<'_> {
        for _attempt in 0..MAX_SINGLE_FLIGHT_WAIT_ATTEMPTS {
            match self.lookup_or_acquire_export_slot(digest) {
                LookupOrExportSlot::CacheHit(cached) => {
                    return SingleFlightAcquire::Resolved(cached);
                }
                LookupOrExportSlot::Leader(guard) => {
                    return SingleFlightAcquire::Leader(Some(guard));
                }
                LookupOrExportSlot::Follower(mut rx) => {
                    let outcome = match rx.wait_for(|state| !matches!(state, SingleFlightState::Pending)).await {
                        Ok(state_ref) => state_ref.clone(),
                        Err(_) => SingleFlightState::Aborted,
                    };
                    match outcome {
                        SingleFlightState::Ready(payload) => {
                            self.single_flight_coalesced.fetch_add(1, Ordering::Relaxed);
                            return SingleFlightAcquire::Resolved(payload);
                        }
                        SingleFlightState::Pending | SingleFlightState::Aborted => {}
                    }
                }
            }
        }
        SingleFlightAcquire::Leader(None)
    }

    fn nar_cache_stats(&self) -> Option<VerifiedNarCacheStats> {
        let cache = self.nar_cache.as_ref()?;
        let guard = match cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Some(guard.stats())
    }
}

struct ServeBackingHandle {
    _store_handle: Option<crunch_store::StoreHandle>,
    backend: Arc<StoreServeBackend>,
    store_dir_label: String,
}

struct BoundedAsyncVecWriter {
    bytes: Vec<u8>,
    max_bytes: std::num::NonZeroUsize,
}

impl BoundedAsyncVecWriter {
    fn with_limit(expected_size: u64, max_bytes: u64) -> Result<Self, RunError> {
        let limit_usize = usize::try_from(max_bytes).ok().and_then(std::num::NonZeroUsize::new).ok_or_else(|| {
            RunError::Internal(format!(
                "configured --max-payload-bytes ({max_bytes}) must be positive and fit in addressable memory"
            ))
        })?;
        let initial_cap = usize::try_from(expected_size)
            .unwrap_or(0)
            .min(limit_usize.get())
            .min(MAX_NAR_EXPORT_INITIAL_CAPACITY_BYTES);
        Ok(Self {
            bytes: Vec::with_capacity(initial_cap),
            max_bytes: limit_usize,
        })
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

impl AsyncWrite for BoundedAsyncVecWriter {
    fn poll_write(mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let next_len = self.bytes.len().saturating_add(buf.len());
        if next_len > self.max_bytes.get() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("exported store NAR exceeds configured --max-payload-bytes bound ({} bytes)", self.max_bytes),
            )));
        }
        self.bytes.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn validate_serve_config(config: &StoreDeltaServeConfig) -> Result<Option<CatalogSystem>, RunError> {
    if config.listen.trim().is_empty() {
        return Err(RunError::Internal("--listen address must not be empty".to_string()));
    }
    if config.transport == StoreDeltaTransport::Tcp && config.secret_key_file.is_some() {
        return Err(RunError::Internal("--secret-key-file is only valid with --transport quic".to_string()));
    }
    if config.transport == StoreDeltaTransport::Quic {
        let trimmed = config.listen.trim();
        let _addr = trimmed.parse::<SocketAddr>().map_err(|err| {
            RunError::Internal(format!("parsing store delta QUIC --listen address '{trimmed}': {err}"))
        })?;
    }
    if config.store_dir.is_none() && config.from_catalog.is_none() {
        return Err(RunError::Internal("either --store-dir or --from-catalog is required for serve".to_string()));
    }
    if config.system.is_some() && config.from_catalog.is_none() {
        return Err(RunError::Internal("--system is only valid with --from-catalog".to_string()));
    }
    if let Some(store_dir) = config.store_dir.as_deref()
        && !store_dir.is_dir()
    {
        return Err(RunError::Internal(format!(
            "store delta --store-dir {} does not exist or is not a directory",
            store_dir.display()
        )));
    }
    if let Some(catalog_path) = config.from_catalog.as_deref()
        && catalog_path.as_os_str().is_empty()
    {
        return Err(RunError::Internal("--from-catalog path must not be empty".to_string()));
    }
    let expected_system = match config.system.as_deref() {
        Some(raw_sys) => Some(parse_sync_catalog_system(raw_sys)?),
        None => None,
    };
    if config.max_requests == Some(0) {
        return Err(RunError::Internal("--max-requests must be greater than zero".to_string()));
    }
    if config.nar_cache_mb > MAX_SERVE_NAR_CACHE_MB {
        return Err(RunError::Internal(format!(
            "--nar-cache-mb must be <= {MAX_SERVE_NAR_CACHE_MB} MiB, got {} MiB",
            config.nar_cache_mb
        )));
    }
    if config.max_concurrent_peers == 0 || config.max_concurrent_peers > MAX_SERVE_MAX_CONCURRENT_PEERS {
        return Err(RunError::Internal(format!(
            "--max-concurrent-peers must be within 1..={MAX_SERVE_MAX_CONCURRENT_PEERS}, got {}",
            config.max_concurrent_peers
        )));
    }
    if let Some(interval_secs) = config.stats_interval_secs
        && !(MIN_SERVE_STATS_INTERVAL_SECS..=MAX_SERVE_STATS_INTERVAL_SECS).contains(&interval_secs)
    {
        return Err(RunError::Internal(format!(
            "--stats-interval-secs must be within {MIN_SERVE_STATS_INTERVAL_SECS}..={MAX_SERVE_STATS_INTERVAL_SECS}, got {interval_secs}"
        )));
    }
    if let Some(min_savings_bps) = config.min_savings_bps {
        validate_min_savings_bps(min_savings_bps)?;
    }
    let _negotiator = build_negotiator(config.max_payload_bytes)?;
    debug_assert!(config.store_dir.is_some() || config.from_catalog.is_some());
    debug_assert!(config.max_requests != Some(0));
    debug_assert!(config.nar_cache_mb <= MAX_SERVE_NAR_CACHE_MB);
    debug_assert!((1..=MAX_SERVE_MAX_CONCURRENT_PEERS).contains(&config.max_concurrent_peers));
    debug_assert!(
        config
            .stats_interval_secs
            .is_none_or(|secs| (MIN_SERVE_STATS_INTERVAL_SECS..=MAX_SERVE_STATS_INTERVAL_SECS).contains(&secs))
    );
    Ok(expected_system)
}

async fn prepare_serve_backing(
    config: &StoreDeltaServeConfig,
    store_target: Option<&StoreImportTarget>,
) -> Result<ServeBackingHandle, RunError> {
    let expected_system = validate_serve_config(config)?;
    let nar_cache = (config.nar_cache_mb > 0).then(|| Mutex::new(VerifiedNarLruCache::from_mib(config.nar_cache_mb)));
    let Some(catalog_path) = config.from_catalog.as_deref() else {
        let store_dir = config.store_dir.clone().ok_or_else(|| {
            RunError::Internal("either --store-dir or --from-catalog is required for serve".to_string())
        })?;
        let store_dir_label = store_dir.display().to_string();
        return Ok(ServeBackingHandle {
            _store_handle: None,
            backend: Arc::new(StoreServeBackend {
                store_dir: Some(store_dir),
                catalog: None,
                nar_cache,
                in_flight_exports: Mutex::new(HashMap::new()),
                single_flight_coalesced: AtomicU64::new(0),
            }),
            store_dir_label,
        });
    };

    let target = store_target.ok_or_else(|| {
        RunError::Internal(
            "--from-catalog requires a local Mantle store target (invoke through `mantle store delta serve`)"
                .to_string(),
        )
    })?;
    validate_store_target_dirs(target)?;

    let index = load_catalog_serve_index(catalog_path, expected_system, &target.store_dir)?;

    crunch_store::StoreConfig::preflight_backend_identity_for(
        target.backend,
        &target.state_dir,
        &target.store_dir,
        &target.base_state_dirs,
        target.source_admission.as_deref(),
    )
    .map_err(|error| RunError::Internal(format!("opening store for serve --from-catalog: {error}")))?;

    // Open StoreHandle ONCE in read-only mode (never acquiring StoreMutationGuard).
    let store_handle = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: target.backend,
        state_dir: target.state_dir.clone(),
        output_dir: target.output_dir.clone(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: target.store_dir.clone(),
        base_state_dirs: target.base_state_dirs.clone(),
        source_admission: target.source_admission.clone(),
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening store for serve --from-catalog: {error}")))?;

    let pathinfo_service = store_handle.pathinfo_service();
    let blob_service = store_handle.blob_service();
    let directory_service = store_handle.directory_service();
    let basis_candidates_by_package =
        index_store_basis_candidates(&pathinfo_service, &index.package_names, "serve --from-catalog").await?;

    let store_dir_label = match config.store_dir.as_deref() {
        Some(dir) => dir.display().to_string(),
        None => target.store_dir.clone(),
    };
    let catalog_backend = Arc::new(CatalogStoreBackend {
        entries: index.entries,
        basis_candidates_by_package,
        pathinfo_service,
        blob_service,
        directory_service,
        store_backed_exports: AtomicU64::new(0),
    });

    Ok(ServeBackingHandle {
        _store_handle: Some(store_handle),
        backend: Arc::new(StoreServeBackend {
            store_dir: config.store_dir.clone(),
            catalog: Some(catalog_backend),
            nar_cache,
            in_flight_exports: Mutex::new(HashMap::new()),
            single_flight_coalesced: AtomicU64::new(0),
        }),
        store_dir_label,
    })
}

fn parse_catalog_nar_sha256_sri(sri: &str) -> Result<[u8; 32], RunError> {
    let trimmed = sri.trim();
    if trimmed.is_empty() {
        return Err(RunError::Internal("catalog NAR expected SRI hash must not be empty".to_string()));
    }
    let parsed = NixHash::from_sri(trimmed)
        .map_err(|err| RunError::Internal(format!("malformed catalog NAR SRI hash '{trimmed}': {err}")))?;
    match parsed {
        NixHash::Sha256(digest) => Ok(digest),
        other => Err(RunError::Internal(format!(
            "unsupported catalog NAR SRI hash algorithm '{}' in '{trimmed}'; expected sha256",
            other.algo()
        ))),
    }
}

fn load_catalog_serve_index(
    catalog_path: &Path,
    expected_system: Option<CatalogSystem>,
    store_dir_prefix: &str,
) -> Result<CatalogServeIndex, RunError> {
    assert!(!catalog_path.as_os_str().is_empty());
    assert!(!store_dir_prefix.is_empty());

    let raw_bytes = read_bounded_file(catalog_path, "serve catalog", MAX_SYNC_CATALOG_BYTES, "maximum serve catalog")?;
    let raw_text = std::str::from_utf8(&raw_bytes).map_err(|err| {
        RunError::Internal(format!("serve catalog {} is not valid UTF-8: {err}", catalog_path.display()))
    })?;
    let catalog = CatalogLock::from_json_str(raw_text)
        .map_err(|err| RunError::Internal(format!("parsing serve catalog JSON {}: {err}", catalog_path.display())))?;

    if catalog.packages.is_empty() {
        return Err(RunError::Internal(format!(
            "serve catalog {} must contain at least one package entry",
            catalog_path.display()
        )));
    }
    if catalog.packages.len() > MAX_SYNC_MANIFEST_ITEMS {
        return Err(RunError::Internal(format!(
            "serve catalog {} exceeds maximum entry limit ({} > {MAX_SYNC_MANIFEST_ITEMS})",
            catalog_path.display(),
            catalog.packages.len()
        )));
    }
    if let Some(required_system) = expected_system
        && catalog.system != required_system
    {
        return Err(RunError::Internal(format!(
            "serve catalog {} system mismatch: catalog targets '{}' ({}), but --system requires '{}' ({})",
            catalog_path.display(),
            catalog.system.as_triple(),
            catalog.system.as_tag(),
            required_system.as_triple(),
            required_system.as_tag(),
        )));
    }

    let mut entries: BTreeMap<[u8; 32], CatalogServeEntry> = BTreeMap::new();
    let mut package_names: BTreeSet<String> = BTreeSet::new();

    for (pkg_name, entry) in &catalog.packages {
        let blake3_digest = parse_blake3_hex(&entry.blake3).map_err(|err| {
            RunError::Internal(format!("serve catalog package '{pkg_name}' invalid blake3 '{}': {err}", entry.blake3))
        })?;
        let _basename = extract_safe_store_basename(pkg_name, &entry.store_path)?;
        let store_path =
            StorePath::<String>::from_absolute_path_with_prefix(entry.store_path.as_bytes(), store_dir_prefix)
                .map_err(|err| {
                    RunError::Internal(format!(
                        "serve catalog package '{pkg_name}' store_path '{}' is invalid for store_dir '{store_dir_prefix}': {err}",
                        entry.store_path
                    ))
                })?;
        let canonical = store_path.to_absolute_path_with_prefix(store_dir_prefix);
        if canonical != entry.store_path {
            return Err(RunError::Internal(format!(
                "serve catalog package '{pkg_name}' store_path '{}' is not canonical (expected '{canonical}')",
                entry.store_path
            )));
        }
        let expected_nar_sha256 = match entry.nar_hash.as_deref() {
            Some(sri) => Some(parse_catalog_nar_sha256_sri(sri).map_err(|err| {
                RunError::Internal(format!("serve catalog package '{pkg_name}' invalid nar_hash: {err}"))
            })?),
            None => None,
        };

        if let Some(existing) = entries.get_mut(&blake3_digest) {
            if existing.store_path != store_path {
                return Err(RunError::Internal(format!(
                    "serve catalog {} has conflicting duplicate blake3 {} mapping to '{}' and '{}'",
                    catalog_path.display(),
                    encode_digest_hex(&blake3_digest),
                    existing.store_path.to_absolute_path_with_prefix(store_dir_prefix),
                    canonical,
                )));
            }
            if let (Some(prev_sha256), Some(next_sha256)) = (existing.expected_nar_sha256, expected_nar_sha256)
                && prev_sha256 != next_sha256
            {
                return Err(RunError::Internal(format!(
                    "serve catalog {} has conflicting nar_hash for duplicate blake3 {} ('{}')",
                    catalog_path.display(),
                    encode_digest_hex(&blake3_digest),
                    canonical,
                )));
            }
            if existing.expected_nar_sha256.is_none() {
                existing.expected_nar_sha256 = expected_nar_sha256;
            }
            existing.package_names.insert(pkg_name.clone());
        } else {
            let mut pkg_set = BTreeSet::new();
            pkg_set.insert(pkg_name.clone());
            entries.insert(blake3_digest, CatalogServeEntry {
                store_path,
                expected_nar_sha256,
                package_names: pkg_set,
            });
        }
        package_names.insert(pkg_name.clone());
    }

    debug_assert!(!entries.is_empty());
    debug_assert!(entries.len() <= MAX_SYNC_MANIFEST_ITEMS);
    Ok(CatalogServeIndex { entries, package_names })
}

fn store_path_name_matches_package(store_path_name: &str, package_name: &str) -> bool {
    !package_name.is_empty()
        && (store_path_name == package_name
            || (store_path_name.starts_with(package_name)
                && store_path_name.as_bytes().get(package_name.len()) == Some(&b'-')))
}

async fn index_store_basis_candidates(
    pathinfo_service: &Arc<dyn PathInfoService>,
    package_names: &BTreeSet<String>,
    context_label: &str,
) -> Result<BTreeMap<String, Vec<StorePath<String>>>, RunError> {
    if package_names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut by_package: BTreeMap<String, BTreeSet<StorePath<String>>> = BTreeMap::new();
    let mut stream = pathinfo_service.list();
    let mut scanned: usize = 0;

    while let Some(item) = stream.next().await {
        scanned = scanned.saturating_add(1);
        if scanned > MAX_STORE_BASIS_PATHINFO_SCAN {
            break;
        }
        let path_info = item
            .map_err(|err| RunError::Internal(format!("scanning store PathInfo index for {context_label}: {err}")))?;
        let candidate_name = path_info.store_path.name().as_ref();
        for pkg_name in package_names {
            if store_path_name_matches_package(candidate_name, pkg_name) {
                let bucket = by_package.entry(pkg_name.clone()).or_default();
                if bucket.len() < MAX_STORE_BASIS_CANDIDATES_PER_PACKAGE {
                    bucket.insert(path_info.store_path.clone());
                }
            }
        }
    }

    Ok(by_package.into_iter().map(|(pkg, set)| (pkg, set.into_iter().collect())).collect())
}

fn validate_min_savings_bps(min_savings_bps: u16) -> Result<(), RunError> {
    if min_savings_bps > MAX_PEER_DELTA_SAVINGS_BPS {
        return Err(RunError::Internal(format!(
            "--min-savings-bps must be <= {MAX_PEER_DELTA_SAVINGS_BPS}, got {min_savings_bps}"
        )));
    }
    debug_assert!(min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);
    Ok(())
}

fn build_negotiator(max_payload_bytes: Option<u64>) -> Result<FastCdcPeerDeltaNegotiator, RunError> {
    let base = FastCdcPeerDeltaNegotiator::small_4k();
    let negotiator = match max_payload_bytes {
        Some(limit_bytes) => base
            .with_max_payload_bytes(limit_bytes)
            .map_err(|err| RunError::Internal(format!("configuring FastCDC peer delta negotiator: {err}")))?,
        None => base,
    };
    debug_assert!(negotiator.transfer().max_payload_bytes() > 0);
    debug_assert_eq!(
        negotiator.transfer().max_payload_bytes(),
        max_payload_bytes.unwrap_or(MAX_STORE_DELTA_PAYLOAD_BYTES)
    );
    Ok(negotiator)
}

async fn handle_peer_delta_connection<S>(
    stream: &mut S,
    backend: &StoreServeBackend,
    negotiator: FastCdcPeerDeltaNegotiator,
    server_min_savings_bps: u16,
) -> Result<StoreDeltaServeRequestReport, RunError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    assert!(backend.has_source());
    assert!(server_min_savings_bps <= MAX_PEER_DELTA_SAVINGS_BPS);

    let request = read_peer_delta_request(stream)
        .await
        .map_err(|err| RunError::Internal(format!("reading MPR1 peer delta request: {err}")))?;
    let effective_max_bytes = request.max_payload_bytes.min(negotiator.transfer().max_payload_bytes());
    let effective_min_savings_bps = request.min_savings_bps.max(server_min_savings_bps);
    let effective_request = PeerDeltaPullRequest::new(request.target_digest, request.base_digest)
        .with_max_payload_bytes(effective_max_bytes)
        .with_min_savings_bps(effective_min_savings_bps);

    let target_payload =
        resolve_serve_target_blob(backend, &effective_request.target_digest, effective_max_bytes).await?;
    let target_len_bytes = u64::try_from(target_payload.len()).unwrap_or(u64::MAX);

    let base_payload = match effective_request.base_digest {
        Some(base_digest) if base_digest != effective_request.target_digest => {
            resolve_serve_optional_base_blob(
                backend,
                &effective_request.target_digest,
                &base_digest,
                effective_max_bytes,
            )
            .await?
        }
        _ => None,
    };

    let frame = negotiator
        .serve_bytes(&effective_request, target_payload.as_slice(), base_payload.as_deref().map(Vec::as_slice))
        .map_err(|err| RunError::Internal(format!("negotiating peer delta frame: {err}")))?;
    let framed_wire_bytes = write_peer_delta_frame(stream, &frame, effective_max_bytes)
        .await
        .map_err(|err| RunError::Internal(format!("writing MPD1 peer delta frame: {err}")))?;

    debug_assert!(framed_wire_bytes > 0);
    Ok(serve_request_report_from_frame(&effective_request, &frame, target_len_bytes, framed_wire_bytes))
}

fn store_dir_has_blob_file(store_dir: &Path, digest: &[u8; 32]) -> bool {
    let hex_digest = encode_digest_hex(digest);
    debug_assert_eq!(hex_digest.len(), BLAKE3_HEX_LEN);
    store_dir.join(&hex_digest).is_file()
        || store_dir.join("objects").join(&hex_digest[..2]).join(&hex_digest).is_file()
}

fn check_cached_blob_bounds(
    cached: Arc<Vec<u8>>,
    target_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Arc<Vec<u8>>, RunError> {
    let cached_len = u64::try_from(cached.len()).unwrap_or(u64::MAX);
    if cached_len > max_payload_bytes {
        return Err(RunError::Internal(format!(
            "cached blob {} exceeds configured --max-payload-bytes bound ({cached_len} > {max_payload_bytes} bytes)",
            encode_digest_hex(target_digest)
        )));
    }
    Ok(cached)
}

fn finish_export_slot(
    backend: &StoreServeBackend,
    export_guard: Option<InFlightExportGuard<'_>>,
    digest: [u8; 32],
    payload: &Arc<Vec<u8>>,
) {
    if let Some(guard) = export_guard {
        guard.complete_with_payload(payload);
    } else {
        backend.insert_verified_nar(digest, payload);
    }
}

async fn resolve_serve_target_blob(
    backend: &StoreServeBackend,
    target_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Arc<Vec<u8>>, RunError> {
    assert!(max_payload_bytes > 0);
    let catalog_entry = backend.catalog.as_deref().and_then(|catalog| catalog.entries.get(target_digest));
    let is_authorized = catalog_entry.is_some()
        || backend.store_dir.as_deref().is_some_and(|dir| store_dir_has_blob_file(dir, target_digest));
    if !is_authorized {
        if backend.catalog.is_some() {
            return Err(RunError::Internal(format!(
                "requested target blob {} not found in serve catalog",
                encode_digest_hex(target_digest)
            )));
        }
        let store_dir_display =
            backend.store_dir.as_deref().map_or_else(|| "<none>".to_string(), |dir| dir.display().to_string());
        return Err(RunError::Internal(format!(
            "requested target blob {} not found in store directory {}",
            encode_digest_hex(target_digest),
            store_dir_display,
        )));
    }

    let export_guard = match backend.acquire_cached_or_single_flight(*target_digest).await {
        SingleFlightAcquire::Resolved(payload) => {
            return check_cached_blob_bounds(payload, target_digest, max_payload_bytes);
        }
        SingleFlightAcquire::Leader(guard) => guard,
    };

    if let Some(store_dir) = backend.store_dir.as_deref()
        && let Some(bytes) = read_store_dir_blob(store_dir, target_digest, max_payload_bytes)?
    {
        let payload = Arc::new(bytes);
        finish_export_slot(backend, export_guard, *target_digest, &payload);
        return Ok(payload);
    }
    if let Some(catalog) = backend.catalog.as_deref() {
        let Some(entry) = catalog_entry else {
            return Err(RunError::Internal(format!(
                "requested target blob {} not found in serve catalog",
                encode_digest_hex(target_digest)
            )));
        };
        let bytes = export_verified_catalog_store_nar(catalog, target_digest, entry, max_payload_bytes).await?;
        let payload = Arc::new(bytes);
        finish_export_slot(backend, export_guard, *target_digest, &payload);
        return Ok(payload);
    }
    let store_dir_display =
        backend.store_dir.as_deref().map_or_else(|| "<none>".to_string(), |dir| dir.display().to_string());
    Err(RunError::Internal(format!(
        "requested target blob {} not found in store directory {}",
        encode_digest_hex(target_digest),
        store_dir_display,
    )))
}

async fn resolve_serve_optional_base_blob(
    backend: &StoreServeBackend,
    target_digest: &[u8; 32],
    base_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Option<Arc<Vec<u8>>>, RunError> {
    assert!(max_payload_bytes > 0);
    let export_guard = match backend.acquire_cached_or_single_flight(*base_digest).await {
        SingleFlightAcquire::Resolved(payload) => {
            let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            if payload_len > max_payload_bytes {
                return Ok(None);
            }
            return Ok(Some(payload));
        }
        SingleFlightAcquire::Leader(guard) => guard,
    };

    if let Some(store_dir) = backend.store_dir.as_deref()
        && let Some(bytes) = read_store_dir_optional_base(store_dir, base_digest, max_payload_bytes)?
    {
        let payload = Arc::new(bytes);
        finish_export_slot(backend, export_guard, *base_digest, &payload);
        return Ok(Some(payload));
    }
    let Some(catalog) = backend.catalog.as_deref() else {
        return Ok(None);
    };

    if let Some(base_entry) = catalog.entries.get(base_digest) {
        return match export_verified_catalog_store_nar(catalog, base_digest, base_entry, max_payload_bytes).await {
            Ok(bytes) => {
                let payload = Arc::new(bytes);
                finish_export_slot(backend, export_guard, *base_digest, &payload);
                Ok(Some(payload))
            }
            Err(err) if err.to_string().contains("exceeds configured --max-payload-bytes bound") => Ok(None),
            Err(other) => Err(other),
        };
    }

    let Some(target_entry) = catalog.entries.get(target_digest) else {
        return Ok(None);
    };

    let mut checked_digests = BTreeSet::new();
    checked_digests.insert(*target_entry.store_path.digest());
    for pkg_name in &target_entry.package_names {
        let Some(candidates) = catalog.basis_candidates_by_package.get(pkg_name) else {
            continue;
        };
        for candidate_path in candidates {
            if !checked_digests.insert(*candidate_path.digest()) {
                continue;
            }
            let Ok(Some(path_info)) = catalog.pathinfo_service.get(*candidate_path.digest()).await else {
                continue;
            };
            if path_info.store_path != *candidate_path || path_info.nar_size > max_payload_bytes {
                continue;
            }
            let Ok(nar_bytes) = export_bounded_store_nar_bytes(catalog, &path_info, max_payload_bytes).await else {
                continue;
            };
            if u64::try_from(nar_bytes.len()).unwrap_or(u64::MAX) != path_info.nar_size {
                continue;
            }
            let actual_sha256: [u8; 32] = sha2::Sha256::digest(&nar_bytes).into();
            if actual_sha256 != path_info.nar_sha256 {
                continue;
            }
            if *blake3::hash(&nar_bytes).as_bytes() == *base_digest {
                catalog.store_backed_exports.fetch_add(1, Ordering::Relaxed);
                let payload = Arc::new(nar_bytes);
                finish_export_slot(backend, export_guard, *base_digest, &payload);
                return Ok(Some(payload));
            }
        }
    }

    Ok(None)
}

async fn export_verified_catalog_store_nar(
    catalog: &CatalogStoreBackend,
    expected_blake3: &[u8; 32],
    entry: &CatalogServeEntry,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, RunError> {
    assert!(max_payload_bytes > 0);
    let hex_digest = encode_digest_hex(expected_blake3);
    let path_info = catalog
        .pathinfo_service
        .get(*entry.store_path.digest())
        .await
        .map_err(|err| RunError::Internal(format!("querying store PathInfo for target {hex_digest}: {err}")))?
        .ok_or_else(|| {
            RunError::Internal(format!("catalog target {hex_digest} is not present in the local Mantle store"))
        })?;
    if path_info.store_path != entry.store_path {
        return Err(RunError::Internal(format!("store PathInfo identity mismatch for catalog target {hex_digest}")));
    }
    if path_info.nar_size > max_payload_bytes {
        return Err(RunError::Internal(format!(
            "store NAR for catalog target {hex_digest} exceeds configured --max-payload-bytes bound ({} > {max_payload_bytes} bytes)",
            path_info.nar_size
        )));
    }
    if let Some(expected_sha256) = entry.expected_nar_sha256
        && path_info.nar_sha256 != expected_sha256
    {
        return Err(RunError::Internal(format!(
            "store PathInfo SHA-256 mismatch against catalog nar_hash for target {hex_digest}"
        )));
    }

    let nar_bytes = export_bounded_store_nar_bytes(catalog, &path_info, max_payload_bytes).await?;
    let actual_len = u64::try_from(nar_bytes.len()).unwrap_or(u64::MAX);
    if actual_len != path_info.nar_size {
        return Err(RunError::Internal(format!(
            "exported store NAR length mismatch for target {hex_digest} (expected {} bytes, got {actual_len} bytes)",
            path_info.nar_size
        )));
    }

    let actual_blake3 = *blake3::hash(&nar_bytes).as_bytes();
    if actual_blake3 != *expected_blake3 {
        return Err(RunError::Internal(format!(
            "exported store NAR failed BLAKE3 integrity check for target {hex_digest} (got {})",
            encode_digest_hex(&actual_blake3)
        )));
    }

    let actual_sha256: [u8; 32] = sha2::Sha256::digest(&nar_bytes).into();
    if actual_sha256 != path_info.nar_sha256 {
        return Err(RunError::Internal(format!(
            "exported store NAR failed PathInfo SHA-256 integrity check for target {hex_digest}"
        )));
    }
    if let Some(expected_sha256) = entry.expected_nar_sha256
        && actual_sha256 != expected_sha256
    {
        return Err(RunError::Internal(format!(
            "exported store NAR failed catalog nar_hash SHA-256 integrity check for target {hex_digest}"
        )));
    }

    catalog.store_backed_exports.fetch_add(1, Ordering::Relaxed);
    debug_assert_eq!(actual_blake3, *expected_blake3);
    Ok(nar_bytes)
}

async fn export_bounded_store_nar_bytes(
    catalog: &CatalogStoreBackend,
    path_info: &snix_store::pathinfoservice::PathInfo,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, RunError> {
    export_store_nar_bounded(&catalog.blob_service, &catalog.directory_service, path_info, max_payload_bytes).await
}

async fn export_store_nar_bounded(
    blob_service: &Arc<dyn BlobService>,
    directory_service: &Arc<dyn DirectoryService>,
    path_info: &snix_store::pathinfoservice::PathInfo,
    max_payload_bytes: u64,
) -> Result<Vec<u8>, RunError> {
    assert!(max_payload_bytes > 0);
    if path_info.nar_size > max_payload_bytes {
        return Err(RunError::Internal(format!(
            "store NAR for {} exceeds configured --max-payload-bytes bound ({} > {max_payload_bytes} bytes)",
            path_info.store_path, path_info.nar_size
        )));
    }
    let mut writer = BoundedAsyncVecWriter::with_limit(path_info.nar_size, max_payload_bytes)?;
    snix_store::nar::write_nar(&mut writer, &path_info.node, Arc::clone(blob_service), Arc::clone(directory_service))
        .await
        .map_err(|err| RunError::Internal(format!("exporting canonical NAR from Mantle store: {err}")))?;
    Ok(writer.into_bytes())
}

fn read_store_dir_optional_base(
    store_dir: &Path,
    base_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Option<Vec<u8>>, RunError> {
    assert!(max_payload_bytes > 0);
    let result = read_store_dir_blob(store_dir, base_digest, max_payload_bytes);
    match result {
        Ok(maybe_bytes) => Ok(maybe_bytes),
        Err(err) if err.to_string().contains("exceeds configured --max-payload-bytes bound") => Ok(None),
        Err(other) => Err(other),
    }
}

fn read_store_dir_blob(
    store_dir: &Path,
    expected_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Option<Vec<u8>>, RunError> {
    assert!(max_payload_bytes > 0);
    let hex_digest = encode_digest_hex(expected_digest);
    debug_assert_eq!(hex_digest.len(), BLAKE3_HEX_LEN);

    let flat_path = store_dir.join(&hex_digest);
    let sharded_path = store_dir.join("objects").join(&hex_digest[..2]).join(&hex_digest);

    let blob_path = if flat_path.is_file() {
        flat_path
    } else if sharded_path.is_file() {
        sharded_path
    } else {
        return Ok(None);
    };

    let bytes = read_bounded_payload_file(&blob_path, "store blob", max_payload_bytes)?;
    let actual_digest = *blake3::hash(&bytes).as_bytes();
    if actual_digest != *expected_digest {
        return Err(RunError::Internal(format!(
            "store blob {} failed BLAKE3 integrity check (expected {}, got {})",
            blob_path.display(),
            hex_digest,
            encode_digest_hex(&actual_digest)
        )));
    }
    debug_assert_eq!(actual_digest, *expected_digest);
    Ok(Some(bytes))
}

struct LocalPullBase {
    digest: [u8; 32],
    bytes: Vec<u8>,
}

fn resolve_local_pull_base(
    explicit_base: Option<&Path>,
    output_path: &Path,
    target_digest: &[u8; 32],
    max_payload_bytes: u64,
) -> Result<Option<LocalPullBase>, RunError> {
    assert!(max_payload_bytes > 0);
    if let Some(base_path) = explicit_base {
        let base_bytes = read_bounded_payload_file(base_path, "base", max_payload_bytes)?;
        let base_digest = *blake3::hash(&base_bytes).as_bytes();
        debug_assert!(u64::try_from(base_bytes.len()).unwrap_or(u64::MAX) <= max_payload_bytes);
        return Ok(Some(LocalPullBase {
            digest: base_digest,
            bytes: base_bytes,
        }));
    }

    if output_path.is_file()
        && let Ok(existing_bytes) = read_bounded_payload_file(output_path, "existing output", max_payload_bytes)
    {
        let existing_digest = *blake3::hash(&existing_bytes).as_bytes();
        if existing_digest == *target_digest {
            debug_assert_eq!(existing_digest, *target_digest);
            return Ok(Some(LocalPullBase {
                digest: existing_digest,
                bytes: existing_bytes,
            }));
        }
    }

    Ok(None)
}

fn serve_request_report_from_frame(
    request: &PeerDeltaPullRequest,
    frame: &PeerDeltaWireFrame,
    target_bytes: u64,
    framed_wire_bytes: u64,
) -> StoreDeltaServeRequestReport {
    let target_blake3 = encode_digest_hex(&request.target_digest);
    let source_blake3 = request.base_digest.as_ref().map(encode_digest_hex);
    let (mode, wire_bytes, savings_bps, fallback_reason) = match frame {
        PeerDeltaWireFrame::Identical => (PeerDeltaTransferMode::Identical, 0u64, MAX_PEER_DELTA_SAVINGS_BPS, None),
        PeerDeltaWireFrame::VerifiedDelta(envelope) => {
            (PeerDeltaTransferMode::VerifiedDelta, envelope.wire_bytes, envelope.savings_bps, None)
        }
        PeerDeltaWireFrame::FullBlob {
            target_blake3: _,
            fallback_reason,
            payload,
        } => {
            let payload_len_bytes = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            (PeerDeltaTransferMode::FullBlob, payload_len_bytes, 0u16, Some(*fallback_reason))
        }
    };
    debug_assert_eq!(target_blake3.len(), BLAKE3_HEX_LEN);
    debug_assert!(framed_wire_bytes > 0);

    StoreDeltaServeRequestReport {
        mode,
        target_blake3,
        source_blake3,
        target_bytes,
        wire_bytes,
        framed_wire_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(wire_bytes, target_bytes),
        savings_bps,
        fallback_reason,
    }
}

fn parse_blake3_hex(hex_str: &str) -> Result<[u8; 32], RunError> {
    let trimmed = hex_str.trim();
    if trimmed.len() != BLAKE3_HEX_LEN {
        return Err(RunError::Internal(format!(
            "invalid BLAKE3 digest length: expected {BLAKE3_HEX_LEN} lowercase hex characters, got {}",
            trimmed.len()
        )));
    }
    let decoded = data_encoding::HEXLOWER
        .decode(trimmed.as_bytes())
        .map_err(|err| RunError::Internal(format!("invalid lowercase hex BLAKE3 digest '{trimmed}': {err}")))?;
    if decoded.len() != BLAKE3_DIGEST_BYTES {
        return Err(RunError::Internal(format!(
            "decoded BLAKE3 digest length mismatch: expected {BLAKE3_DIGEST_BYTES} bytes, got {}",
            decoded.len()
        )));
    }
    let mut digest = [0u8; BLAKE3_DIGEST_BYTES];
    digest.copy_from_slice(&decoded);
    debug_assert_eq!(encode_digest_hex(&digest), trimmed);
    Ok(digest)
}

fn format_transfer_mode(mode: PeerDeltaTransferMode) -> &'static str {
    match mode {
        PeerDeltaTransferMode::Identical => "Identical",
        PeerDeltaTransferMode::VerifiedDelta => "VerifiedDelta",
        PeerDeltaTransferMode::FullBlob => "FullBlob",
    }
}

fn format_fallback_reason(reason: Option<PeerDeltaFallbackReason>) -> &'static str {
    match reason {
        Some(PeerDeltaFallbackReason::NoLocalBase) => "NoLocalBase",
        Some(PeerDeltaFallbackReason::BaseUnavailable) => "BaseUnavailable",
        Some(PeerDeltaFallbackReason::BelowSavingsThreshold) => "BelowSavingsThreshold",
        None => "none",
    }
}

/// Render a deterministic human-readable or JSON report for `mantle store delta pull`.
pub fn render_pull_report(report: &StoreDeltaPullReport, is_json_output: bool) -> Result<String, RunError> {
    assert!(!report.action.is_empty());
    let rendered = if is_json_output {
        let mut json = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("serializing store delta pull report JSON: {err}")))?;
        json.push('\n');
        json
    } else {
        let source_display = report.source_blake3.as_deref().unwrap_or("none");
        let mut out = format!(
            "store delta {} ok: mode={} transport={}",
            report.action,
            format_transfer_mode(report.mode),
            report.transport.as_str(),
        );
        if let Some(endpoint_id) = report.endpoint_id.as_deref() {
            let _ = write!(out, " endpoint_id={endpoint_id}");
        }
        if let Some(alpn) = report.alpn.as_deref() {
            let _ = write!(out, " alpn={alpn}");
        }
        let _ = writeln!(
            out,
            " target_blake3={} source_blake3={} target_bytes={} wire_bytes={} framed_wire_bytes={} savings_bps={} fallback_reason={} output_path={}",
            report.target_blake3,
            source_display,
            report.target_bytes,
            report.wire_bytes,
            report.framed_wire_bytes,
            report.savings_bps,
            format_fallback_reason(report.fallback_reason),
            report.output_path,
        );
        out
    };
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

/// Render a deterministic human-readable or JSON report for `mantle store delta serve`.
pub fn render_serve_report(report: &StoreDeltaServeReport, is_json_output: bool) -> Result<String, RunError> {
    assert!(!report.action.is_empty());
    let rendered = if is_json_output {
        let mut json = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("serializing store delta serve report JSON: {err}")))?;
        json.push('\n');
        json
    } else {
        let mut out = format!(
            "store delta {} ok: transport={} listen_addr={}",
            report.action,
            report.transport.as_str(),
            report.listen_addr,
        );
        if let Some(endpoint_id) = report.endpoint_id.as_deref() {
            let _ = write!(out, " endpoint_id={endpoint_id}");
        }
        if let Some(alpn) = report.alpn.as_deref() {
            let _ = write!(out, " alpn={alpn}");
        }
        let _ = write!(
            out,
            " store_dir={} served_requests={} failed_requests={}",
            report.store_dir, report.served_requests, report.failed_requests,
        );
        if let Some(catalog_entries) = report.catalog_entries {
            let _ = write!(out, " catalog_entries={catalog_entries}");
        }
        if let Some(store_backed_exports) = report.store_backed_exports {
            let _ = write!(out, " store_backed_exports={store_backed_exports}");
        }
        if let Some(nar_cache_hits) = report.nar_cache_hits {
            let _ = write!(out, " nar_cache_hits={nar_cache_hits}");
        }
        if let Some(nar_cache_evictions) = report.nar_cache_evictions {
            let _ = write!(out, " nar_cache_evictions={nar_cache_evictions}");
        }
        if let Some(single_flight_coalesced) = report.single_flight_coalesced {
            let _ = write!(out, " single_flight_coalesced={single_flight_coalesced}");
        }
        if let Some(max_concurrent_peers) = report.max_concurrent_peers {
            let _ = write!(out, " max_concurrent_peers={max_concurrent_peers}");
        }
        if let Some(peak_concurrent_peers) = report.peak_concurrent_peers {
            let _ = write!(out, " peak_concurrent_peers={peak_concurrent_peers}");
        }
        out.push('\n');
        for req in &report.requests {
            let _ = writeln!(
                out,
                "  request mode={} target_blake3={} target_bytes={} wire_bytes={} framed_wire_bytes={} savings_bps={} fallback_reason={}",
                format_transfer_mode(req.mode),
                req.target_blake3,
                req.target_bytes,
                req.wire_bytes,
                req.framed_wire_bytes,
                req.savings_bps,
                format_fallback_reason(req.fallback_reason),
            );
        }
        out
    };
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

/// Render a deterministic human-readable or JSON summary report for `mantle store delta sync`.
pub fn render_sync_report(report: &StoreDeltaSyncReport, is_json_output: bool) -> Result<String, RunError> {
    assert!(!report.action.is_empty());
    let rendered = if is_json_output {
        let mut json = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("serializing store delta sync report JSON: {err}")))?;
        json.push('\n');
        json
    } else {
        let mut out = format!("store delta {} ok: transport={}", report.action, report.transport.as_str(),);
        if let Some(endpoint_id) = report.endpoint_id.as_deref() {
            let _ = write!(out, " endpoint_id={endpoint_id}");
        }
        if let Some(alpn) = report.alpn.as_deref() {
            let _ = write!(out, " alpn={alpn}");
        }
        if let Some(catalog_system) = report.catalog_system.as_deref() {
            let _ = write!(out, " catalog_system={catalog_system}");
        }
        if let Some(catalog_packages_selected) = report.catalog_packages_selected {
            let _ = write!(out, " catalog_packages_selected={catalog_packages_selected}");
        }
        let _ = writeln!(
            out,
            " handshake_count={} total_objects={} identical={} delta={} full={} concurrency={} raw_bytes_total={} wire_bytes_total={} framed_wire_bytes_total={} bytes_saved={} wire_ratio={:.6}",
            report.handshake_count,
            report.total_objects,
            report.identical_count,
            report.delta_count,
            report.full_count,
            report.concurrency,
            report.raw_bytes_total,
            report.wire_bytes_total,
            report.framed_wire_bytes_total,
            report.bytes_saved,
            report.wire_ratio,
        );
        if let Some(store_basis_hits) = report.store_basis_hits {
            let _ = writeln!(out, "  store_basis_hits={store_basis_hits}");
        }
        if let Some(store_import) = report.store_import.as_ref() {
            let _ = writeln!(
                out,
                "  store_import imported_count={} skipped_already_present_count={} total_nar_bytes={} imported_store_paths={}",
                store_import.imported_count,
                store_import.skipped_already_present_count,
                store_import.total_nar_bytes,
                store_import.imported_store_paths.len(),
            );
        }
        for item in &report.items {
            let _ = write!(out, "  item");
            if let Some(package) = item.package.as_deref() {
                let _ = write!(out, " package={package}");
            }
            let _ = writeln!(
                out,
                " object_id={} mode={} raw_bytes={} wire_bytes={} framed_wire_bytes={} blake3={} output={}",
                item.object_id,
                format_transfer_mode(item.mode),
                item.raw_bytes,
                item.wire_bytes,
                item.framed_wire_bytes,
                item.blake3,
                item.output,
            );
        }
        out
    };
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

fn execute_plan(
    base_path: &Path,
    target_path: &Path,
    output_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let target_bytes = read_bounded_payload_file(target_path, "target", limit_bytes)?;

    let envelope = transfer
        .plan(StoreDeltaTransferRequest {
            base_payload: &base_bytes,
            target_payload: &target_bytes,
        })
        .map_err(|err| RunError::Internal(format!("planning FastCDC store delta: {err}")))?;

    let mut encoded = serde_json::to_vec(&envelope)
        .map_err(|err| RunError::Internal(format!("serializing FastCDC delta envelope: {err}")))?;
    encoded.push(b'\n');
    write_atomic_bytes(output_path, &encoded, "delta envelope")?;

    let target_len_bytes = u64::try_from(target_bytes.len()).unwrap_or(u64::MAX);
    debug_assert_eq!(envelope.delta.stats.total_bytes(), target_len_bytes);
    debug_assert_eq!(envelope.wire_bytes.saturating_add(envelope.reused_bytes), target_len_bytes);

    Ok(report_from_envelope("plan", &envelope, output_path))
}

fn execute_apply(
    base_path: &Path,
    delta_path: &Path,
    output_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let envelope = read_delta_envelope(delta_path, limit_bytes)?;

    // Fail-closed cryptographic verification MUST complete before touching `output_path`.
    let applied = transfer
        .apply(&base_bytes, &envelope)
        .map_err(|err| RunError::Internal(format!("applying FastCDC store delta: {err}")))?;

    write_atomic_bytes(output_path, &applied.payload, "reconstructed target")?;
    debug_assert_eq!(u64::try_from(applied.payload.len()).unwrap_or(u64::MAX), applied.telemetry.total_bytes);
    debug_assert_eq!(*blake3::hash(&applied.payload).as_bytes(), applied.telemetry.target_blake3);

    Ok(report_from_telemetry("apply", applied.telemetry, delta_path, Some(output_path)))
}

fn execute_verify(
    base_path: &Path,
    delta_path: &Path,
    max_payload_bytes: Option<u64>,
) -> Result<StoreDeltaReport, RunError> {
    let transfer = build_transfer(max_payload_bytes)?;
    let limit_bytes = transfer.max_payload_bytes();
    let base_bytes = read_bounded_payload_file(base_path, "base", limit_bytes)?;
    let envelope = read_delta_envelope(delta_path, limit_bytes)?;

    let verified = transfer
        .apply(&base_bytes, &envelope)
        .map_err(|err| RunError::Internal(format!("verifying FastCDC store delta: {err}")))?;

    debug_assert_eq!(u64::try_from(verified.payload.len()).unwrap_or(u64::MAX), verified.telemetry.total_bytes);
    debug_assert_eq!(*blake3::hash(&verified.payload).as_bytes(), verified.telemetry.target_blake3);

    Ok(report_from_telemetry("verify", verified.telemetry, delta_path, None))
}

fn build_transfer(max_payload_bytes: Option<u64>) -> Result<FastCdcStoreTransfer, RunError> {
    let base = FastCdcStoreTransfer::default_16k();
    let transfer = match max_payload_bytes {
        Some(limit) => base
            .with_max_payload_bytes(limit)
            .map_err(|err| RunError::Internal(format!("configuring FastCDC store delta transfer: {err}")))?,
        None => base,
    };
    debug_assert!(transfer.max_payload_bytes() > 0);
    debug_assert_eq!(transfer.max_payload_bytes(), max_payload_bytes.unwrap_or(MAX_STORE_DELTA_PAYLOAD_BYTES));
    Ok(transfer)
}

fn envelope_file_limit_bytes(max_payload_bytes: u64) -> u64 {
    let baseline = max_payload_bytes.max(MAX_STORE_DELTA_PAYLOAD_BYTES);
    let limit = baseline.saturating_mul(ENVELOPE_JSON_EXPANSION_FACTOR).saturating_add(ENVELOPE_JSON_OVERHEAD_BYTES);
    debug_assert!(limit >= max_payload_bytes);
    debug_assert!(limit >= ENVELOPE_JSON_OVERHEAD_BYTES);
    limit
}

fn read_bounded_payload_file(path: &Path, label: &str, max_payload_bytes: u64) -> Result<Vec<u8>, RunError> {
    read_bounded_file(path, label, max_payload_bytes, "configured --max-payload-bytes")
}

fn read_bounded_file(path: &Path, label: &str, max_bytes: u64, bound_label: &str) -> Result<Vec<u8>, RunError> {
    assert!(!label.is_empty());
    assert!(max_bytes > 0);
    assert!(!bound_label.is_empty());
    let file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening {label} file {}: {err}", path.display())))?;
    let read_limit_bytes = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    let mut bounded_reader = file.take(read_limit_bytes);
    let _read_count = bounded_reader
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading {label} file {}: {err}", path.display())))?;
    let actual_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_bytes > max_bytes {
        return Err(RunError::Internal(format!(
            "{label} file {} exceeds {bound_label} bound ({actual_bytes} > {max_bytes} bytes)",
            path.display()
        )));
    }
    debug_assert!(actual_bytes <= max_bytes);
    Ok(bytes)
}

fn read_delta_envelope(path: &Path, max_payload_bytes: u64) -> Result<StoreDeltaTransferEnvelope, RunError> {
    assert!(max_payload_bytes > 0);
    let limit_bytes = envelope_file_limit_bytes(max_payload_bytes);
    let file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening delta envelope {}: {err}", path.display())))?;
    let mut bytes = Vec::new();
    let mut bounded_reader = file.take(limit_bytes.saturating_add(1));
    let _read_count = bounded_reader
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading delta envelope {}: {err}", path.display())))?;
    let actual_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_bytes > limit_bytes {
        return Err(RunError::Internal(format!(
            "delta envelope {} exceeds maximum envelope file bound ({actual_bytes} > {limit_bytes} bytes)",
            path.display()
        )));
    }
    debug_assert!(actual_bytes <= limit_bytes);
    serde_json::from_slice(&bytes)
        .map_err(|err| RunError::Internal(format!("parsing delta envelope JSON {}: {err}", path.display())))
}

fn write_atomic_bytes(out_path: &Path, content: &[u8], label: &str) -> Result<(), RunError> {
    assert!(!out_path.as_os_str().is_empty());
    assert!(!label.is_empty());
    let parent = match out_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("creating parent directory {} for {label}: {err}", parent.display()))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temporary {label} file in {}: {err}", parent.display())))?;
    temp.write_all(content)
        .map_err(|err| RunError::Internal(format!("writing {label} {}: {err}", out_path.display())))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| RunError::Internal(format!("syncing {label} {}: {err}", out_path.display())))?;
    temp.persist(out_path)
        .map_err(|err| RunError::Internal(format!("persisting {label} {}: {err}", out_path.display())))?;
    Ok(())
}

fn report_from_envelope(action: &str, envelope: &StoreDeltaTransferEnvelope, envelope_path: &Path) -> StoreDeltaReport {
    let target_bytes = envelope.delta.stats.total_bytes();
    let reused_chunks = envelope.delta.stats.reused_chunks;
    let transferred_chunks = envelope.delta.stats.transferred_chunks;
    let total_chunks = envelope.delta.stats.total_chunks();
    let source_blake3 = encode_digest_hex(&envelope.source_blake3);
    let target_blake3 = encode_digest_hex(&envelope.target_blake3);
    let chunk_merkle_root = encode_digest_hex(&envelope.delta.chunk_merkle_root);
    debug_assert_eq!(source_blake3.len(), BLAKE3_HEX_LEN);
    debug_assert_eq!(target_blake3.len(), BLAKE3_HEX_LEN);

    StoreDeltaReport {
        action: action.to_string(),
        source_blake3,
        target_blake3,
        chunk_merkle_root,
        target_bytes,
        wire_bytes: envelope.wire_bytes,
        reused_bytes: envelope.reused_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(envelope.wire_bytes, target_bytes),
        savings_bps: envelope.savings_bps,
        reused_chunks,
        transferred_chunks,
        total_chunks,
        envelope_path: envelope_path.display().to_string(),
        output_path: None,
        is_verified: true,
    }
}

fn report_from_telemetry(
    action: &str,
    telemetry: StoreDeltaTransferTelemetry,
    envelope_path: &Path,
    output_path: Option<&Path>,
) -> StoreDeltaReport {
    let total_chunks = telemetry.reused_chunks.saturating_add(telemetry.transferred_chunks);
    let source_blake3 = encode_digest_hex(&telemetry.source_blake3);
    let target_blake3 = encode_digest_hex(&telemetry.target_blake3);
    let chunk_merkle_root = encode_digest_hex(&telemetry.chunk_merkle_root);
    debug_assert_eq!(source_blake3.len(), BLAKE3_HEX_LEN);
    debug_assert_eq!(target_blake3.len(), BLAKE3_HEX_LEN);

    StoreDeltaReport {
        action: action.to_string(),
        source_blake3,
        target_blake3,
        chunk_merkle_root,
        target_bytes: telemetry.total_bytes,
        wire_bytes: telemetry.wire_bytes,
        reused_bytes: telemetry.reused_bytes,
        wire_ratio_ppm: compute_wire_ratio_ppm(telemetry.wire_bytes, telemetry.total_bytes),
        savings_bps: telemetry.savings_bps,
        reused_chunks: telemetry.reused_chunks,
        transferred_chunks: telemetry.transferred_chunks,
        total_chunks,
        envelope_path: envelope_path.display().to_string(),
        output_path: output_path.map(|path| path.display().to_string()),
        is_verified: true,
    }
}

fn compute_wire_ratio_ppm(wire_bytes: u64, target_bytes: u64) -> u64 {
    if target_bytes == 0 {
        debug_assert_eq!(wire_bytes, 0);
        return 0;
    }
    let scaled = u128::from(wire_bytes).saturating_mul(WIRE_RATIO_PPM_SCALE);
    let ratio = scaled / u128::from(target_bytes);
    let ppm = u64::try_from(ratio).unwrap_or(u64::MAX);
    debug_assert!(wire_bytes > target_bytes || ppm <= 1_000_000);
    ppm
}

fn encode_digest_hex(digest: &[u8; 32]) -> String {
    let encoded = data_encoding::HEXLOWER.encode(digest);
    debug_assert_eq!(encoded.len(), BLAKE3_HEX_LEN);
    encoded
}

/// Render a deterministic human-readable or JSON telemetry report (trailing newline).
pub fn render_report(report: &StoreDeltaReport, is_json_output: bool) -> Result<String, RunError> {
    assert!(!report.action.is_empty());
    let rendered = if is_json_output {
        let mut json = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("serializing store delta report JSON: {err}")))?;
        json.push('\n');
        json
    } else {
        match report.output_path.as_deref() {
            Some(output_path) => format!(
                "store delta {} ok: source_blake3={} target_blake3={} target_bytes={} wire_bytes={} wire_ratio_ppm={} reused_chunks={} transferred_chunks={} total_chunks={} envelope_path={} output_path={}\n",
                report.action,
                report.source_blake3,
                report.target_blake3,
                report.target_bytes,
                report.wire_bytes,
                report.wire_ratio_ppm,
                report.reused_chunks,
                report.transferred_chunks,
                report.total_chunks,
                report.envelope_path,
                output_path,
            ),
            None => format!(
                "store delta {} ok: source_blake3={} target_blake3={} target_bytes={} wire_bytes={} wire_ratio_ppm={} reused_chunks={} transferred_chunks={} total_chunks={} envelope_path={}\n",
                report.action,
                report.source_blake3,
                report.target_blake3,
                report.target_bytes,
                report.wire_bytes,
                report.wire_ratio_ppm,
                report.reused_chunks,
                report.transferred_chunks,
                report.total_chunks,
                report.envelope_path,
            ),
        }
    };
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

fn write_stdout_output(content: &[u8]) -> Result<(), RunError> {
    assert!(!content.is_empty());
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(content)
        .map_err(|err| RunError::Internal(format!("writing store delta report to stdout: {err}")))?;
    handle
        .flush()
        .map_err(|err| RunError::Internal(format!("flushing store delta report stdout: {err}")))?;
    debug_assert!(content.ends_with(b"\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    const SAMPLE_PAYLOAD_BYTES: usize = 512 * 1024;

    fn deterministic_binary(len_bytes: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len_bytes);
        let mut state = seed;
        for _ in 0..len_bytes {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    fn try_parse_cli(argv: &[&str]) -> Result<crate::Args, clap::Error> {
        let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || crate::Args::try_parse_from(&owned))
            .expect("spawn parser thread")
            .join()
            .expect("join parser thread")
    }

    fn parse_cli(argv: &[&str]) -> crate::Args {
        try_parse_cli(argv).expect("clap must parse store delta command")
    }

    #[test]
    fn store_delta_single_byte_mutation_512kib_roundtrip_and_wire_savings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("delta.envelope.json");
        let reconstructed_path = dir.path().join("reconstructed.bin");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3001_0000_0000_0001);
        let mut target_bytes = base_bytes.clone();
        target_bytes[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write target");

        let plan_report = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("plan must succeed");

        let expected_base_hex = encode_digest_hex(blake3::hash(&base_bytes).as_bytes());
        let expected_target_hex = encode_digest_hex(blake3::hash(&target_bytes).as_bytes());
        println!(
            "512KiB 1-byte mutation: target_bytes={} wire_bytes={} wire_ratio_ppm={} ({:.2}%) savings_bps={} reused_chunks={}/{}",
            plan_report.target_bytes,
            plan_report.wire_bytes,
            plan_report.wire_ratio_ppm,
            plan_report.wire_ratio_ppm as f64 / 10_000.0,
            plan_report.savings_bps,
            plan_report.reused_chunks,
            plan_report.total_chunks,
        );
        assert_eq!(plan_report.action, "plan");
        assert_eq!(plan_report.source_blake3, expected_base_hex);
        assert_eq!(plan_report.target_blake3, expected_target_hex);
        assert_eq!(plan_report.target_bytes, SAMPLE_PAYLOAD_BYTES as u64);
        assert!(
            plan_report.wire_bytes < plan_report.target_bytes / 5,
            "expected wire_bytes < target_bytes / 5 on 512 KiB 1-byte mutation, got {} / {} (ratio_ppm={})",
            plan_report.wire_bytes,
            plan_report.target_bytes,
            plan_report.wire_ratio_ppm,
        );
        assert_eq!(plan_report.reused_chunks + plan_report.transferred_chunks, plan_report.total_chunks);
        assert!(plan_report.reused_chunks > 0);
        assert!(plan_report.transferred_chunks > 0);
        assert_eq!(plan_report.envelope_path, envelope_path.display().to_string());
        assert!(plan_report.is_verified);

        let verify_report = execute_action(&StoreDeltaAction::Verify {
            base: base_path.clone(),
            delta: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("verify must succeed");
        assert_eq!(verify_report.action, "verify");
        assert_eq!(verify_report.target_blake3, expected_target_hex);
        assert_eq!(verify_report.wire_bytes, plan_report.wire_bytes);
        assert_eq!(verify_report.output_path, None);
        assert!(!reconstructed_path.exists(), "verify must not create output file");

        let apply_report = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: envelope_path.clone(),
            output: reconstructed_path.clone(),
            max_payload_bytes: None,
        })
        .expect("apply must succeed");
        assert_eq!(apply_report.action, "apply");
        assert_eq!(apply_report.target_blake3, expected_target_hex);
        assert_eq!(apply_report.output_path, Some(reconstructed_path.display().to_string()));

        let reconstructed = fs::read(&reconstructed_path).expect("read reconstructed output");
        assert_eq!(reconstructed, target_bytes);
        assert_eq!(encode_digest_hex(blake3::hash(&reconstructed).as_bytes()), expected_target_hex);
    }

    #[test]
    fn store_delta_insert_shift_17_bytes_near_start_resynchronizes_with_tiny_wire_transfer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("shifted.bin");
        let envelope_path = dir.path().join("shifted.envelope.json");
        let reconstructed_path = dir.path().join("reconstructed.bin");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3002_0000_0000_0002);
        let insert_offset = 173usize;
        let inserted: [u8; 17] = *b"wave30-shift-17b!";
        let mut target_bytes = Vec::with_capacity(base_bytes.len() + inserted.len());
        target_bytes.extend_from_slice(&base_bytes[..insert_offset]);
        target_bytes.extend_from_slice(&inserted);
        target_bytes.extend_from_slice(&base_bytes[insert_offset..]);

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write shifted target");

        let plan_report = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("plan must succeed");

        println!(
            "512KiB +17B shift mutation: target_bytes={} wire_bytes={} wire_ratio_ppm={} ({:.2}%) savings_bps={} reused_chunks={}/{}",
            plan_report.target_bytes,
            plan_report.wire_bytes,
            plan_report.wire_ratio_ppm,
            plan_report.wire_ratio_ppm as f64 / 10_000.0,
            plan_report.savings_bps,
            plan_report.reused_chunks,
            plan_report.total_chunks,
        );
        assert!(
            plan_report.wire_bytes < plan_report.target_bytes / 5,
            "expected FastCDC resync wire_bytes < target_bytes / 5 after +17B shift, got {} / {} (ratio_ppm={})",
            plan_report.wire_bytes,
            plan_report.target_bytes,
            plan_report.wire_ratio_ppm,
        );
        assert!(plan_report.savings_bps >= 8_000);

        let apply_report = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: envelope_path,
            output: reconstructed_path.clone(),
            max_payload_bytes: None,
        })
        .expect("apply must reconstruct shifted target");
        assert_eq!(apply_report.target_blake3, plan_report.target_blake3);
        assert_eq!(fs::read(&reconstructed_path).expect("read output"), target_bytes);
    }

    #[test]
    fn store_delta_fails_closed_on_tampered_chunk_wrong_base_corrupted_json_and_payload_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let wrong_base_path = dir.path().join("wrong_base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("delta.envelope.json");
        let tampered_chunk_path = dir.path().join("tampered_chunk.envelope.json");
        let corrupted_json_path = dir.path().join("corrupted.envelope.json");

        let base_bytes = deterministic_binary(256 * 1024, 0x3003_0000_0000_0003);
        let mut wrong_base_bytes = base_bytes.clone();
        wrong_base_bytes[0] ^= 0x01;
        let mut target_bytes = base_bytes.clone();
        target_bytes[128 * 1024] ^= 0x55;

        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&wrong_base_path, &wrong_base_bytes).expect("write wrong base");
        fs::write(&target_path, &target_bytes).expect("write target");

        let _ = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path.clone(),
            output: envelope_path.clone(),
            max_payload_bytes: None,
        })
        .expect("initial plan must succeed");

        // 1. 1-bit tampered chunk payload in envelope -> fail closed & never create output.
        let mut tampered_env: StoreDeltaTransferEnvelope =
            serde_json::from_slice(&fs::read(&envelope_path).expect("read envelope")).expect("parse envelope");
        assert!(!tampered_env.delta.transmitted_chunks.is_empty());
        tampered_env.delta.transmitted_chunks[0].bytes[0] ^= 0x80;
        fs::write(&tampered_chunk_path, serde_json::to_vec(&tampered_env).expect("encode tampered"))
            .expect("write tampered envelope");

        let out_tampered = dir.path().join("out_tampered.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: tampered_chunk_path.clone(),
            output: out_tampered.clone(),
            max_payload_bytes: None,
        })
        .expect_err("1-bit tampered chunk payload must fail closed");
        assert!(err.to_string().contains("digest verification"), "unexpected error: {err}");
        assert!(!out_tampered.exists(), "output file must NOT be created on tampered chunk failure");

        let verify_tampered_err = execute_action(&StoreDeltaAction::Verify {
            base: base_path.clone(),
            delta: tampered_chunk_path,
            max_payload_bytes: None,
        })
        .expect_err("verify must reject 1-bit tampered chunk");
        assert!(verify_tampered_err.to_string().contains("digest verification"));

        // 2. Wrong --base file -> fail closed & never create output.
        let out_wrong_base = dir.path().join("out_wrong_base.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: wrong_base_path,
            delta: envelope_path.clone(),
            output: out_wrong_base.clone(),
            max_payload_bytes: None,
        })
        .expect_err("wrong base file must fail closed");
        assert!(err.to_string().contains("BLAKE3 verification"), "unexpected error: {err}");
        assert!(!out_wrong_base.exists(), "output file must NOT be created on wrong base failure");

        // 3. Corrupted envelope JSON -> fail closed & never create output.
        fs::write(&corrupted_json_path, b"{\"delta\": [broken json").expect("write corrupted json");
        let out_corrupted = dir.path().join("out_corrupted.bin");
        let err = execute_action(&StoreDeltaAction::Apply {
            base: base_path.clone(),
            delta: corrupted_json_path,
            output: out_corrupted.clone(),
            max_payload_bytes: None,
        })
        .expect_err("corrupted envelope JSON must fail closed");
        assert!(err.to_string().contains("parsing delta envelope JSON"), "unexpected error: {err}");
        assert!(!out_corrupted.exists(), "output file must NOT be created on corrupted JSON failure");

        // 4. --max-payload-bytes ceiling exceeded on both plan and apply -> fail closed & no output.
        let out_ceiling_plan = dir.path().join("out_ceiling_plan.json");
        let plan_ceiling_err = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: target_path,
            output: out_ceiling_plan.clone(),
            max_payload_bytes: Some(4096),
        })
        .expect_err("plan exceeding --max-payload-bytes must fail closed");
        assert!(plan_ceiling_err.to_string().contains("--max-payload-bytes"), "unexpected error: {plan_ceiling_err}");
        assert!(!out_ceiling_plan.exists(), "envelope file must NOT be created when plan exceeds ceiling");

        let out_ceiling_apply = dir.path().join("out_ceiling_apply.bin");
        let apply_ceiling_err = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: envelope_path,
            output: out_ceiling_apply.clone(),
            max_payload_bytes: Some(4096),
        })
        .expect_err("apply exceeding --max-payload-bytes must fail closed");
        assert!(
            apply_ceiling_err.to_string().contains("--max-payload-bytes"),
            "unexpected error: {apply_ceiling_err}"
        );
        assert!(!out_ceiling_apply.exists(), "output file must NOT be created when apply exceeds ceiling");
    }

    #[test]
    fn store_delta_json_schema_and_clap_parsing_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let target_path = dir.path().join("target.bin");
        let envelope_path = dir.path().join("env.json");
        let output_path = dir.path().join("out.bin");

        let base_bytes = deterministic_binary(256 * 1024, 0x3004_0000_0000_0004);
        let mut target_bytes = base_bytes.clone();
        target_bytes[65_536] ^= 0xAA;
        fs::write(&base_path, &base_bytes).expect("write base");
        fs::write(&target_path, &target_bytes).expect("write target");

        // Verify clap parses global --json in trailing position for plan, apply, and verify.
        let plan_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "plan",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--target",
            target_path.to_str().expect("utf8 path"),
            "--output",
            envelope_path.to_str().expect("utf8 path"),
            "--max-payload-bytes",
            "1048576",
            "--json",
        ]);
        assert!(plan_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: plan_action },
        } = plan_args.command
        else {
            panic!("expected StoreAction::Delta::Plan");
        };
        let plan_report = execute_action(&plan_action).expect("plan action must succeed");
        let plan_json_text = render_report(&plan_report, true).expect("render plan JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&plan_json_text).expect("valid JSON report");
        let obj = parsed_json.as_object().expect("JSON report must be an object");
        for required_key in [
            "action",
            "source_blake3",
            "target_blake3",
            "chunk_merkle_root",
            "target_bytes",
            "wire_bytes",
            "reused_bytes",
            "wire_ratio_ppm",
            "savings_bps",
            "reused_chunks",
            "transferred_chunks",
            "total_chunks",
            "envelope_path",
            "verified",
        ] {
            assert!(obj.contains_key(required_key), "missing required JSON key '{required_key}'");
        }
        assert_eq!(obj["action"], "plan");
        assert_eq!(obj["verified"], true);
        assert_eq!(obj["source_blake3"].as_str().expect("str").len(), BLAKE3_HEX_LEN);
        assert_eq!(obj["target_blake3"].as_str().expect("str").len(), BLAKE3_HEX_LEN);
        assert!(obj.get("output_path").is_none(), "plan report must omit output_path");

        let verify_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "verify",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--delta",
            envelope_path.to_str().expect("utf8 path"),
            "--json",
        ]);
        assert!(verify_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: verify_action },
        } = verify_args.command
        else {
            panic!("expected StoreAction::Delta::Verify");
        };
        let verify_report = execute_action(&verify_action).expect("verify action must succeed");
        assert_eq!(verify_report.action, "verify");

        let apply_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "apply",
            "--base",
            base_path.to_str().expect("utf8 path"),
            "--delta",
            envelope_path.to_str().expect("utf8 path"),
            "--output",
            output_path.to_str().expect("utf8 path"),
            "--json",
        ]);
        assert!(apply_args.json);
        let crate::Command::Store {
            action: crate::StoreAction::Delta { action: apply_action },
        } = apply_args.command
        else {
            panic!("expected StoreAction::Delta::Apply");
        };
        let apply_report = execute_action(&apply_action).expect("apply action must succeed");
        let apply_json_text = render_report(&apply_report, true).expect("render apply JSON");
        let apply_json: serde_json::Value = serde_json::from_str(&apply_json_text).expect("valid apply JSON");
        assert_eq!(apply_json["action"], "apply");
        assert_eq!(apply_json["output_path"], output_path.display().to_string());

        let human_text = render_report(&apply_report, false).expect("render human report");
        assert!(human_text.starts_with("store delta apply ok:"));
        assert!(human_text.contains("wire_ratio_ppm="));
        assert!(human_text.ends_with('\n'));
    }

    #[test]
    fn store_delta_identical_empty_zero_limit_and_apply_target_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let empty_path = dir.path().join("empty.bin");
        let env_identical = dir.path().join("identical.envelope.json");
        let env_empty = dir.path().join("empty.envelope.json");
        let out_empty = dir.path().join("reconstructed_empty.bin");

        let payload = deterministic_binary(256 * 1024, 0x3005_0000_0000_0005);
        fs::write(&base_path, &payload).expect("write base");
        fs::write(&empty_path, b"").expect("write empty");

        // Identical files -> 0 wire bytes, 0 ppm ratio, 10_000 bps savings.
        let identical = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: base_path.clone(),
            output: env_identical,
            max_payload_bytes: None,
        })
        .expect("identical plan must succeed");
        assert_eq!(identical.wire_bytes, 0);
        assert_eq!(identical.wire_ratio_ppm, 0);
        assert_eq!(identical.savings_bps, 10_000);
        assert_eq!(identical.transferred_chunks, 0);

        // Truncation to empty target -> 0 wire bytes and reconstructs an empty file.
        let to_empty = execute_action(&StoreDeltaAction::Plan {
            base: base_path.clone(),
            target: empty_path,
            output: env_empty.clone(),
            max_payload_bytes: None,
        })
        .expect("plan to empty must succeed");
        assert_eq!(to_empty.target_bytes, 0);
        assert_eq!(to_empty.wire_bytes, 0);
        assert_eq!(to_empty.wire_ratio_ppm, 0);
        let applied_empty = execute_action(&StoreDeltaAction::Apply {
            base: base_path,
            delta: env_empty,
            output: out_empty.clone(),
            max_payload_bytes: None,
        })
        .expect("apply empty target must succeed");
        assert_eq!(applied_empty.target_bytes, 0);
        assert!(fs::read(&out_empty).expect("read empty output").is_empty());

        // Zero --max-payload-bytes fails closed before reading files.
        let zero_err = execute_action(&StoreDeltaAction::Plan {
            base: dir.path().join("nonexistent_a.bin"),
            target: dir.path().join("nonexistent_b.bin"),
            output: dir.path().join("never_written.json"),
            max_payload_bytes: Some(0),
        })
        .expect_err("zero max_payload_bytes must fail closed");
        assert!(zero_err.to_string().contains("greater than zero"), "unexpected error: {zero_err}");

        // Small base <= ceiling, larger target > ceiling: apply must reject envelope target bound without
        // writing output.
        let small_base = dir.path().join("small_base.bin");
        let larger_target = dir.path().join("larger_target.bin");
        let grow_env = dir.path().join("grow.envelope.json");
        let grow_out = dir.path().join("grow_out.bin");
        fs::write(&small_base, vec![0x11u8; 512]).expect("write small base");
        fs::write(&larger_target, deterministic_binary(8192, 0x3006_0000_0000_0006)).expect("write larger target");
        let _ = execute_action(&StoreDeltaAction::Plan {
            base: small_base.clone(),
            target: larger_target,
            output: grow_env.clone(),
            max_payload_bytes: None,
        })
        .expect("unbounded plan must succeed");

        let grow_err = execute_action(&StoreDeltaAction::Apply {
            base: small_base,
            delta: grow_env,
            output: grow_out.clone(),
            max_payload_bytes: Some(1024),
        })
        .expect_err("apply exceeding target payload ceiling must fail closed");
        assert!(grow_err.to_string().contains("exceeds configured bound"), "unexpected error: {grow_err}");
        assert!(!grow_out.exists(), "output file must NOT be created when target exceeds apply ceiling");
    }

    fn write_store_blob(store_dir: &Path, payload: &[u8]) -> String {
        let hex = encode_digest_hex(blake3::hash(payload).as_bytes());
        fs::write(store_dir.join(&hex), payload).expect("write store blob");
        hex
    }

    #[tokio::test]
    async fn store_delta_tcp_serve_pull_512kib_1byte_mutation_under_3_percent_framed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("local_base.bin");
        let output_path = dir.path().join("pulled_target.bin");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3201_0000_0000_0001);
        let mut target_bytes = base_bytes.clone();
        target_bytes[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;

        let base_hex = write_store_blob(&store_dir, &base_bytes);
        let target_hex = write_store_blob(&store_dir, &target_bytes);
        fs::write(&base_path, &base_bytes).expect("write local base");

        let listener = bind_delta_listener("127.0.0.1:0").await.expect("bind TCP listener");
        let addr = listener.local_addr().expect("listener local_addr").to_string();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_listener(listener, &serve_cfg).await });

        let pull_report = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: target_hex.clone(),
            output: output_path.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("TCP delta pull must succeed");

        let serve_report = server_task
            .await
            .expect("join serve task")
            .expect("serve_on_listener must exit cleanly after max_requests=1");

        let framed_pct = (pull_report.framed_wire_bytes as f64 / pull_report.target_bytes as f64) * 100.0;
        let raw_pct = (pull_report.wire_bytes as f64 / pull_report.target_bytes as f64) * 100.0;
        println!(
            "TCP loopback 512KiB 1-byte mutation: mode={:?} target_bytes={} wire_bytes={} ({:.2}%) framed_wire_bytes={} ({:.2}%) savings_bps={}",
            pull_report.mode,
            pull_report.target_bytes,
            pull_report.wire_bytes,
            raw_pct,
            pull_report.framed_wire_bytes,
            framed_pct,
            pull_report.savings_bps,
        );

        assert_eq!(pull_report.action, "pull");
        assert_eq!(pull_report.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(pull_report.target_blake3, target_hex);
        assert_eq!(pull_report.source_blake3, Some(base_hex));
        assert_eq!(pull_report.target_bytes, SAMPLE_PAYLOAD_BYTES as u64);
        assert_eq!(pull_report.fallback_reason, None);
        assert_eq!(pull_report.output_path, output_path.display().to_string());
        assert!(pull_report.is_verified);
        assert!(
            pull_report.framed_wire_bytes * 100 < pull_report.target_bytes * 3,
            "expected < 3% framed wire bytes on 512 KiB 1-byte mutation, got {} / {} ({:.2}%)",
            pull_report.framed_wire_bytes,
            pull_report.target_bytes,
            framed_pct,
        );
        assert!(pull_report.savings_bps > 9_700, "expected savings_bps > 9700, got {}", pull_report.savings_bps,);

        let reconstructed = fs::read(&output_path).expect("read pulled output");
        assert_eq!(reconstructed, target_bytes);
        assert_eq!(encode_digest_hex(blake3::hash(&reconstructed).as_bytes()), target_hex);

        assert_eq!(serve_report.action, "serve");
        assert_eq!(serve_report.served_requests, 1);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(serve_report.requests.len(), 1);
        assert_eq!(serve_report.requests[0].mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(serve_report.requests[0].target_blake3, target_hex);
        assert_eq!(serve_report.requests[0].wire_bytes, pull_report.wire_bytes);
        assert_eq!(serve_report.requests[0].framed_wire_bytes, pull_report.framed_wire_bytes);
        assert_eq!(serve_report.requests[0].savings_bps, pull_report.savings_bps);
        assert_eq!(serve_report.requests[0].fallback_reason, None);
    }

    #[tokio::test]
    async fn store_delta_tcp_serve_pull_without_base_falls_back_to_full_blob_no_local_base() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let output_path = dir.path().join("pulled_full.bin");

        let target_bytes = deterministic_binary(256 * 1024, 0x3202_0000_0000_0002);
        let target_hex = write_store_blob(&store_dir, &target_bytes);

        let listener = bind_delta_listener("127.0.0.1:0").await.expect("bind TCP listener");
        let addr = listener.local_addr().expect("listener local_addr").to_string();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_listener(listener, &serve_cfg).await });

        let pull_report = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: target_hex.clone(),
            output: output_path.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("TCP pull without --base must succeed via FullBlob fallback");

        let serve_report = server_task.await.expect("join serve task").expect("serve report");

        assert_eq!(pull_report.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(pull_report.fallback_reason, Some(PeerDeltaFallbackReason::NoLocalBase));
        assert_eq!(pull_report.source_blake3, None);
        assert_eq!(pull_report.target_blake3, target_hex);
        assert_eq!(pull_report.wire_bytes, target_bytes.len() as u64);
        assert_eq!(pull_report.target_bytes, target_bytes.len() as u64);
        assert_eq!(pull_report.savings_bps, 0);
        assert!(pull_report.is_verified);

        let pulled = fs::read(&output_path).expect("read pulled output");
        assert_eq!(pulled, target_bytes);
        assert_eq!(encode_digest_hex(blake3::hash(&pulled).as_bytes()), target_hex);

        assert_eq!(serve_report.served_requests, 1);
        assert_eq!(serve_report.requests[0].mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(serve_report.requests[0].fallback_reason, Some(PeerDeltaFallbackReason::NoLocalBase));
    }

    #[tokio::test]
    async fn store_delta_tcp_serve_pull_identical_base_short_circuits_zero_wire_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("identical_base.bin");
        let output_explicit = dir.path().join("out_explicit_base.bin");
        let output_existing = dir.path().join("out_existing_match.bin");

        let payload = deterministic_binary(256 * 1024, 0x3203_0000_0000_0003);
        let target_hex = write_store_blob(&store_dir, &payload);
        fs::write(&base_path, &payload).expect("write identical base");
        fs::write(&output_existing, &payload).expect("write pre-existing matching output");

        let listener = bind_delta_listener("127.0.0.1:0").await.expect("bind TCP listener");
        let addr = listener.local_addr().expect("listener local_addr").to_string();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_listener(listener, &serve_cfg).await });

        // 1. Explicit --base matching target -> Identical with wire_bytes == 0.
        let pull_explicit = execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: target_hex.clone(),
            output: output_explicit.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("identical explicit-base pull must succeed");

        assert_eq!(pull_explicit.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(pull_explicit.wire_bytes, 0);
        assert_eq!(pull_explicit.savings_bps, MAX_PEER_DELTA_SAVINGS_BPS);
        assert_eq!(pull_explicit.fallback_reason, None);
        assert_eq!(pull_explicit.source_blake3, Some(target_hex.clone()));
        assert_eq!(fs::read(&output_explicit).expect("read explicit output"), payload);

        // 2. No --base, but local existing --output already matches target -> Identical with wire_bytes ==
        //    0.
        let pull_existing = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: target_hex.clone(),
            output: output_existing.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("identical existing-output pull must succeed");

        let serve_report = server_task.await.expect("join serve task").expect("serve report");

        assert_eq!(pull_existing.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(pull_existing.wire_bytes, 0);
        assert_eq!(pull_existing.savings_bps, MAX_PEER_DELTA_SAVINGS_BPS);
        assert_eq!(pull_existing.fallback_reason, None);
        assert_eq!(fs::read(&output_existing).expect("read existing output"), payload);
        assert_eq!(serve_report.served_requests, 2);
        assert_eq!(serve_report.failed_requests, 0);
        assert!(
            serve_report
                .requests
                .iter()
                .all(|req| req.mode == PeerDeltaTransferMode::Identical && req.wire_bytes == 0)
        );
    }

    #[tokio::test]
    async fn store_delta_tcp_pull_rogue_peer_1bit_wire_corruption_fails_closed_without_writing_output() {
        use crunch_delta::store_transfer::encode_peer_delta_frame_bytes;
        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let out_delta = dir.path().join("never_written_delta.bin");
        let out_full = dir.path().join("never_written_full.bin");

        let base_bytes = deterministic_binary(256 * 1024, 0x3204_0000_0000_0004);
        let mut target_bytes = base_bytes.clone();
        target_bytes[128 * 1024] ^= 0x55;
        let target_hex = encode_digest_hex(blake3::hash(&target_bytes).as_bytes());
        fs::write(&base_path, &base_bytes).expect("write base");

        // 1. Rogue peer flips 1 bit in an encoded MPD1 VerifiedDelta frame.
        let rogue_delta_listener = bind_delta_listener("127.0.0.1:0").await.expect("bind rogue delta listener");
        let rogue_delta_addr = rogue_delta_listener.local_addr().expect("rogue delta addr").to_string();
        let rogue_base = base_bytes.clone();
        let rogue_target = target_bytes.clone();
        let rogue_delta_task = tokio::spawn(async move {
            let (mut stream, _) = rogue_delta_listener.accept().await.expect("accept client");
            let req = read_peer_delta_request(&mut stream).await.expect("read MPR1 request");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
            let frame =
                negotiator.serve_bytes(&req, &rogue_target, Some(&rogue_base)).expect("build VerifiedDelta frame");
            assert!(matches!(frame, PeerDeltaWireFrame::VerifiedDelta(_)));
            let mut wire = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes).expect("encode MPD1");
            let last_idx = wire.len() - 1;
            wire[last_idx] ^= 0x01;
            stream.write_all(&wire).await.expect("write corrupted delta wire");
            stream.flush().await.expect("flush corrupted delta wire");
        });

        let delta_err = execute_pull(&StoreDeltaPullConfig {
            from: rogue_delta_addr,
            target_digest: target_hex.clone(),
            output: out_delta.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("1-bit corrupted VerifiedDelta frame from rogue peer must fail closed");
        rogue_delta_task.await.expect("join rogue delta task");
        assert!(
            delta_err.to_string().contains("digest verification"),
            "unexpected error for corrupted VerifiedDelta: {delta_err}"
        );
        assert!(!out_delta.exists(), "--output MUST NOT be created on 1-bit VerifiedDelta corruption");

        // 2. Rogue peer flips 1 bit in an encoded MPD1 FullBlob frame.
        let rogue_full_listener = bind_delta_listener("127.0.0.1:0").await.expect("bind rogue full listener");
        let rogue_full_addr = rogue_full_listener.local_addr().expect("rogue full addr").to_string();
        let rogue_full_target = target_bytes;
        let rogue_full_task = tokio::spawn(async move {
            let (mut stream, _) = rogue_full_listener.accept().await.expect("accept client");
            let req = read_peer_delta_request(&mut stream).await.expect("read MPR1 request");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
            let frame = negotiator.serve_bytes(&req, &rogue_full_target, None).expect("build FullBlob frame");
            assert!(matches!(frame, PeerDeltaWireFrame::FullBlob { .. }));
            let mut wire = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes).expect("encode MPD1");
            let last_idx = wire.len() - 1;
            wire[last_idx] ^= 0x80;
            stream.write_all(&wire).await.expect("write corrupted full wire");
            stream.flush().await.expect("flush corrupted full wire");
        });

        let full_err = execute_pull(&StoreDeltaPullConfig {
            from: rogue_full_addr,
            target_digest: target_hex,
            output: out_full.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("1-bit corrupted FullBlob frame from rogue peer must fail closed");
        rogue_full_task.await.expect("join rogue full task");
        assert!(
            full_err.to_string().contains("BLAKE3 verification"),
            "unexpected error for corrupted FullBlob: {full_err}"
        );
        assert!(!out_full.exists(), "--output MUST NOT be created on 1-bit FullBlob corruption");
    }

    #[tokio::test]
    async fn store_delta_serve_and_pull_clap_parsing_and_json_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("base.bin");
        let output_path = dir.path().join("out.bin");

        let base_bytes = deterministic_binary(256 * 1024, 0x3205_0000_0000_0005);
        let mut target_bytes = base_bytes.clone();
        target_bytes[65_536] ^= 0x42;
        let _ = write_store_blob(&store_dir, &base_bytes);
        let target_hex = write_store_blob(&store_dir, &target_bytes);
        fs::write(&base_path, &base_bytes).expect("write base");

        // Verify clap parses `mantle store delta serve` with all flags and trailing --json.
        let serve_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            store_dir.to_str().expect("utf8 store_dir"),
            "--max-requests",
            "1",
            "--max-payload-bytes",
            "1048576",
            "--min-savings-bps",
            "1500",
            "--json",
        ]);
        assert!(serve_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            listen,
                            store_dir: parsed_store_dir,
                            from_catalog: parsed_from_catalog,
                            system: parsed_system,
                            transport,
                            secret_key_file,
                            max_requests,
                            max_payload_bytes,
                            min_savings_bps,
                            nar_cache_mb,
                            max_concurrent_peers,
                            stats_interval_secs,
                        },
                },
        } = serve_args.command
        else {
            panic!("expected StoreAction::Delta::Serve");
        };
        assert_eq!(listen, "127.0.0.1:0");
        assert_eq!(parsed_store_dir, Some(store_dir));
        assert_eq!(parsed_from_catalog, None);
        assert_eq!(parsed_system, None);
        assert_eq!(transport, StoreDeltaTransport::Tcp);
        assert_eq!(secret_key_file, None);
        assert_eq!(max_requests, Some(1));
        assert_eq!(max_payload_bytes, Some(1_048_576));
        assert_eq!(min_savings_bps, Some(1_500));

        // Bind a real ephemeral listener and execute parsed serve + pull end-to-end.
        let listener = bind_delta_listener(&listen).await.expect("bind listener");
        let addr = listener.local_addr().expect("local_addr").to_string();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: parsed_store_dir,
            from_catalog: parsed_from_catalog,
            system: parsed_system,
            transport,
            secret_key_file,
            max_requests,
            max_payload_bytes,
            min_savings_bps,
            nar_cache_mb,
            max_concurrent_peers,
            stats_interval_secs,
        };
        let server_task = tokio::spawn(async move { serve_on_listener(listener, &serve_cfg).await });

        let pull_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "pull",
            "--from",
            &addr,
            "--target-digest",
            &target_hex,
            "--output",
            output_path.to_str().expect("utf8 output"),
            "--base",
            base_path.to_str().expect("utf8 base"),
            "--max-payload-bytes",
            "1048576",
            "--min-savings-bps",
            "1500",
            "--json",
        ]);
        assert!(pull_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Pull {
                            from,
                            target_digest,
                            output,
                            transport: pull_transport,
                            endpoint_id: pull_endpoint_id,
                            base,
                            max_payload_bytes: pull_max_bytes,
                            min_savings_bps: pull_min_bps,
                        },
                },
        } = pull_args.command
        else {
            panic!("expected StoreAction::Delta::Pull");
        };
        assert_eq!(from, addr);
        assert_eq!(target_digest, target_hex);
        assert_eq!(output, output_path);
        assert_eq!(pull_transport, StoreDeltaTransport::Tcp);
        assert_eq!(pull_endpoint_id, None);
        assert_eq!(base, Some(base_path));
        assert_eq!(pull_max_bytes, Some(1_048_576));
        assert_eq!(pull_min_bps, Some(1_500));

        let pull_report = execute_pull(&StoreDeltaPullConfig {
            from,
            target_digest,
            output,
            transport: pull_transport,
            endpoint_id: pull_endpoint_id,
            base,
            max_payload_bytes: pull_max_bytes,
            min_savings_bps: pull_min_bps,
        })
        .await
        .expect("parsed pull must succeed");
        let serve_report = server_task.await.expect("join serve task").expect("serve report");

        // Validate pull --json output schema.
        let pull_json_text = render_pull_report(&pull_report, true).expect("render pull JSON");
        let pull_json: serde_json::Value = serde_json::from_str(&pull_json_text).expect("valid pull JSON");
        let pull_obj = pull_json.as_object().expect("pull JSON object");
        for key in [
            "action",
            "mode",
            "target_blake3",
            "source_blake3",
            "target_bytes",
            "wire_bytes",
            "framed_wire_bytes",
            "savings_bps",
            "fallback_reason",
            "output_path",
            "verified",
        ] {
            assert!(pull_obj.contains_key(key), "missing required pull JSON key '{key}'");
        }
        assert_eq!(pull_obj["action"], "pull");
        assert_eq!(pull_obj["mode"], "VerifiedDelta");
        assert_eq!(pull_obj["target_blake3"], target_hex);
        assert_eq!(pull_obj["fallback_reason"], serde_json::Value::Null);
        assert_eq!(pull_obj["verified"], true);

        let pull_human = render_pull_report(&pull_report, false).expect("render pull human");
        assert!(pull_human.starts_with("store delta pull ok: mode=VerifiedDelta "));
        assert!(pull_human.ends_with('\n'));

        // Validate serve --json output schema.
        let serve_json_text = render_serve_report(&serve_report, true).expect("render serve JSON");
        let serve_json: serde_json::Value = serde_json::from_str(&serve_json_text).expect("valid serve JSON");
        let serve_obj = serve_json.as_object().expect("serve JSON object");
        for key in [
            "action",
            "listen_addr",
            "store_dir",
            "served_requests",
            "failed_requests",
            "requests",
        ] {
            assert!(serve_obj.contains_key(key), "missing required serve JSON key '{key}'");
        }
        assert_eq!(serve_obj["action"], "serve");
        assert_eq!(serve_obj["served_requests"], 1);
        let req0 = serve_obj["requests"][0].as_object().expect("first request object");
        for key in [
            "mode",
            "target_blake3",
            "wire_bytes",
            "framed_wire_bytes",
            "target_bytes",
            "savings_bps",
            "fallback_reason",
        ] {
            assert!(req0.contains_key(key), "missing required serve request JSON key '{key}'");
        }
        assert_eq!(req0["mode"], "VerifiedDelta");
        assert_eq!(req0["fallback_reason"], serde_json::Value::Null);

        let serve_human = render_serve_report(&serve_report, false).expect("render serve human");
        assert!(serve_human.starts_with("store delta serve ok:"));
        assert!(serve_human.contains("mode=VerifiedDelta"));
        assert!(serve_human.ends_with('\n'));
    }

    #[tokio::test]
    async fn store_delta_quic_alpn_serve_pull_512kib_1byte_mutation_under_2_5_percent_framed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("local_base.bin");
        let output_path = dir.path().join("pulled_quic_target.bin");
        let key_path = dir.path().join("quic-server.key");

        let base_bytes = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x3401_0000_0000_0001);
        let mut target_bytes = base_bytes.clone();
        target_bytes[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;

        let base_hex = write_store_blob(&store_dir, &base_bytes);
        let target_hex = write_store_blob(&store_dir, &target_bytes);
        fs::write(&base_path, &base_bytes).expect("write local base");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", Some(&key_path)).expect("bind QUIC delta server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        assert_eq!(quic_server.alpn(), IROH_DELTA_ALPN);
        assert_eq!(endpoint_id_hex.len(), BLAKE3_HEX_LEN);
        assert!(key_path.is_file(), "expected persisted Ed25519 key file at {}", key_path.display());

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: Some(key_path),
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        let pull_report = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: target_hex.clone(),
            output: output_path.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex.clone()),
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("Ed25519 QUIC ALPN delta pull must succeed");

        let serve_report = server_task
            .await
            .expect("join QUIC serve task")
            .expect("serve_on_quic_server must exit cleanly after max_requests=1");

        let framed_pct = (pull_report.framed_wire_bytes as f64 / pull_report.target_bytes as f64) * 100.0;
        let raw_pct = (pull_report.wire_bytes as f64 / pull_report.target_bytes as f64) * 100.0;
        println!(
            "QUIC ALPN /onix/mantle-delta/1 loopback 512KiB 1-byte mutation: mode={:?} target_bytes={} wire_bytes={} ({:.2}%) framed_wire_bytes={} ({:.2}%) savings_bps={}",
            pull_report.mode,
            pull_report.target_bytes,
            pull_report.wire_bytes,
            raw_pct,
            pull_report.framed_wire_bytes,
            framed_pct,
            pull_report.savings_bps,
        );

        assert_eq!(pull_report.action, "pull");
        assert_eq!(pull_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(pull_report.endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(pull_report.alpn.as_deref(), Some(IROH_DELTA_ALPN));
        assert_eq!(pull_report.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(pull_report.target_blake3, target_hex);
        assert_eq!(pull_report.source_blake3, Some(base_hex));
        assert_eq!(pull_report.target_bytes, SAMPLE_PAYLOAD_BYTES as u64);
        assert_eq!(pull_report.fallback_reason, None);
        assert_eq!(pull_report.output_path, output_path.display().to_string());
        assert!(pull_report.is_verified);
        assert!(
            pull_report.framed_wire_bytes * 1_000 < pull_report.target_bytes * 25,
            "expected < 2.5% framed wire bytes on QUIC 512 KiB 1-byte mutation, got {} / {} ({:.2}%)",
            pull_report.framed_wire_bytes,
            pull_report.target_bytes,
            framed_pct,
        );
        assert!(
            pull_report.savings_bps > 9_800,
            "expected savings_bps > 9800 over QUIC, got {}",
            pull_report.savings_bps,
        );

        let reconstructed = fs::read(&output_path).expect("read pulled QUIC output");
        assert_eq!(reconstructed, target_bytes);
        assert_eq!(encode_digest_hex(blake3::hash(&reconstructed).as_bytes()), target_hex);

        assert_eq!(serve_report.action, "serve");
        assert_eq!(serve_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(serve_report.endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(serve_report.alpn.as_deref(), Some(IROH_DELTA_ALPN));
        assert_eq!(serve_report.served_requests, 1);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(serve_report.requests.len(), 1);
        assert_eq!(serve_report.requests[0].mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(serve_report.requests[0].target_blake3, target_hex);
        assert_eq!(serve_report.requests[0].wire_bytes, pull_report.wire_bytes);
        assert_eq!(serve_report.requests[0].framed_wire_bytes, pull_report.framed_wire_bytes);
        assert_eq!(serve_report.requests[0].savings_bps, pull_report.savings_bps);
        assert_eq!(serve_report.requests[0].fallback_reason, None);
    }

    #[tokio::test]
    async fn store_delta_quic_wrong_endpoint_id_mitm_and_invalid_cli_configs_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("base.bin");
        let output_mitm = dir.path().join("never_written_mitm.bin");
        let output_missing_id = dir.path().join("never_written_missing_id.bin");
        let output_bad_id = dir.path().join("never_written_bad_id.bin");

        let base_bytes = deterministic_binary(128 * 1024, 0x3402_0000_0000_0002);
        let mut target_bytes = base_bytes.clone();
        target_bytes[64 * 1024] ^= 0x55;
        let _ = write_store_blob(&store_dir, &base_bytes);
        let target_hex = write_store_blob(&store_dir, &target_bytes);
        fs::write(&base_path, &base_bytes).expect("write base");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind honest QUIC server");
        let addr = quic_server.local_addr().to_string();
        let honest_endpoint_hex = quic_server.endpoint_id_hex();
        let wrong_endpoint_hex = encode_digest_hex(blake3::hash(b"wrong-ed25519-impersonator-key").as_bytes());
        assert_ne!(wrong_endpoint_hex, honest_endpoint_hex);

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        // 1. Peer impersonation / MITM (wrong --endpoint-id) fails closed at TLS 1.3 handshake.
        let mitm_err = execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: target_hex.clone(),
            output: output_mitm.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(wrong_endpoint_hex),
            base: Some(base_path.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("wrong --endpoint-id must fail closed at TLS 1.3 Ed25519 handshake");
        assert!(
            mitm_err.to_string().contains("quic-alpn-ed25519-handshake"),
            "expected TLS 1.3 Ed25519 handshake rejection, got: {mitm_err}"
        );
        assert!(!output_mitm.exists(), "--output MUST NOT be created on wrong --endpoint-id MITM rejection");

        let serve_report = server_task.await.expect("join QUIC server").expect("server exit");
        assert_eq!(serve_report.served_requests, 0);
        assert_eq!(serve_report.failed_requests, 1);

        // 2. Omitted --endpoint-id with --transport quic fails closed before dialing.
        let missing_err = execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: target_hex.clone(),
            output: output_missing_id.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: None,
            base: Some(base_path.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("omitted --endpoint-id must fail closed for --transport quic");
        assert!(missing_err.to_string().contains("--endpoint-id"), "unexpected error: {missing_err}");
        assert!(!output_missing_id.exists());

        // 3. Malformed --endpoint-id with --transport quic fails closed before dialing.
        let bad_err = execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: target_hex.clone(),
            output: output_bad_id.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some("NOT-VALID-HEX".to_string()),
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("malformed --endpoint-id must fail closed");
        assert!(bad_err.to_string().contains("invalid --endpoint-id"), "unexpected error: {bad_err}");
        assert!(!output_bad_id.exists());

        // 4. --endpoint-id with --transport tcp fails closed.
        let tcp_id_err = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: target_hex,
            output: dir.path().join("never_written_tcp_id.bin"),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: Some(honest_endpoint_hex),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("--endpoint-id must fail closed on --transport tcp");
        assert!(
            tcp_id_err.to_string().contains("only valid with --transport quic"),
            "unexpected error: {tcp_id_err}"
        );

        // 5. --secret-key-file with --transport tcp fails closed.
        let tcp_key_err = execute_serve(&StoreDeltaServeConfig {
            listen: "127.0.0.1:0".to_string(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: Some(dir.path().join("unused.key")),
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        })
        .await
        .expect_err("--secret-key-file must fail closed on --transport tcp");
        assert!(
            tcp_key_err.to_string().contains("only valid with --transport quic"),
            "unexpected error: {tcp_key_err}"
        );
    }

    #[tokio::test]
    async fn store_delta_quic_pull_rogue_peer_1bit_wire_corruption_fails_closed_without_writing_output() {
        use crunch_delta::store_transfer::encode_peer_delta_frame_bytes;
        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.bin");
        let out_delta = dir.path().join("never_written_quic_delta.bin");
        let out_full = dir.path().join("never_written_quic_full.bin");

        let base_bytes = deterministic_binary(256 * 1024, 0x3403_0000_0000_0003);
        let mut target_bytes = base_bytes.clone();
        target_bytes[128 * 1024] ^= 0x55;
        let target_hex = encode_digest_hex(blake3::hash(&target_bytes).as_bytes());
        fs::write(&base_path, &base_bytes).expect("write base");

        // 1. Rogue QUIC peer with valid Ed25519 identity flips 1 bit in encoded MPD1 VerifiedDelta.
        let rogue_delta_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind rogue QUIC delta server");
        let rogue_delta_addr = rogue_delta_server.local_addr().to_string();
        let rogue_delta_id = rogue_delta_server.endpoint_id_hex();
        let rogue_base = base_bytes.clone();
        let rogue_target = target_bytes.clone();
        let rogue_delta_task = tokio::spawn(async move {
            let (mut stream, _) = rogue_delta_server.accept_bi().await.expect("accept option").expect("accept quic bi");
            let req = read_peer_delta_request(&mut stream).await.expect("read MPR1 over QUIC");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
            let frame =
                negotiator.serve_bytes(&req, &rogue_target, Some(&rogue_base)).expect("build VerifiedDelta frame");
            assert!(matches!(frame, PeerDeltaWireFrame::VerifiedDelta(_)));
            let mut wire = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes).expect("encode MPD1");
            let last_idx = wire.len() - 1;
            wire[last_idx] ^= 0x01;
            stream.write_all(&wire).await.expect("write corrupted delta wire over QUIC");
            stream.flush().await.expect("flush corrupted delta wire over QUIC");
            stream.finish_and_drain(Duration::from_secs(2)).await;
            rogue_delta_server.close().await;
        });

        let delta_err = execute_pull(&StoreDeltaPullConfig {
            from: rogue_delta_addr,
            target_digest: target_hex.clone(),
            output: out_delta.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(rogue_delta_id),
            base: Some(base_path),
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("1-bit corrupted VerifiedDelta over QUIC must fail closed");
        rogue_delta_task.await.expect("join rogue QUIC delta task");
        assert!(
            delta_err.to_string().contains("digest verification"),
            "unexpected error for corrupted QUIC VerifiedDelta: {delta_err}"
        );
        assert!(!out_delta.exists(), "--output MUST NOT be created on 1-bit QUIC VerifiedDelta corruption");

        // 2. Rogue QUIC peer flips 1 bit in encoded MPD1 FullBlob.
        let rogue_full_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind rogue QUIC full server");
        let rogue_full_addr = rogue_full_server.local_addr().to_string();
        let rogue_full_id = rogue_full_server.endpoint_id_hex();
        let rogue_full_target = target_bytes;
        let rogue_full_task = tokio::spawn(async move {
            let (mut stream, _) = rogue_full_server.accept_bi().await.expect("accept option").expect("accept quic bi");
            let req = read_peer_delta_request(&mut stream).await.expect("read MPR1 over QUIC");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
            let frame = negotiator.serve_bytes(&req, &rogue_full_target, None).expect("build FullBlob frame");
            assert!(matches!(frame, PeerDeltaWireFrame::FullBlob { .. }));
            let mut wire = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes).expect("encode MPD1");
            let last_idx = wire.len() - 1;
            wire[last_idx] ^= 0x80;
            stream.write_all(&wire).await.expect("write corrupted full wire over QUIC");
            stream.flush().await.expect("flush corrupted full wire over QUIC");
            stream.finish_and_drain(Duration::from_secs(2)).await;
            rogue_full_server.close().await;
        });

        let full_err = execute_pull(&StoreDeltaPullConfig {
            from: rogue_full_addr,
            target_digest: target_hex,
            output: out_full.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(rogue_full_id),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("1-bit corrupted FullBlob over QUIC must fail closed");
        rogue_full_task.await.expect("join rogue QUIC full task");
        assert!(
            full_err.to_string().contains("BLAKE3 verification"),
            "unexpected error for corrupted QUIC FullBlob: {full_err}"
        );
        assert!(!out_full.exists(), "--output MUST NOT be created on 1-bit QUIC FullBlob corruption");
    }

    #[tokio::test]
    async fn store_delta_quic_clap_parsing_and_json_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let base_path = dir.path().join("base.bin");
        let output_path = dir.path().join("out_quic.bin");
        let key_path = dir.path().join("server-ed25519.key");

        let base_bytes = deterministic_binary(256 * 1024, 0x3404_0000_0000_0004);
        let mut target_bytes = base_bytes.clone();
        target_bytes[65_536] ^= 0x42;
        let _ = write_store_blob(&store_dir, &base_bytes);
        let target_hex = write_store_blob(&store_dir, &target_bytes);
        fs::write(&base_path, &base_bytes).expect("write base");

        // Verify clap parses `mantle store delta serve --transport quic --secret-key-file ... --json`.
        let serve_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            store_dir.to_str().expect("utf8 store_dir"),
            "--transport",
            "quic",
            "--secret-key-file",
            key_path.to_str().expect("utf8 key_path"),
            "--max-requests",
            "1",
            "--json",
        ]);
        assert!(serve_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            listen,
                            store_dir: parsed_store_dir,
                            from_catalog: parsed_from_catalog,
                            system: parsed_system,
                            transport,
                            secret_key_file,
                            max_requests,
                            max_payload_bytes,
                            min_savings_bps,
                            nar_cache_mb,
                            max_concurrent_peers,
                            stats_interval_secs,
                        },
                },
        } = serve_args.command
        else {
            panic!("expected StoreAction::Delta::Serve");
        };
        assert_eq!(transport, StoreDeltaTransport::Quic);
        assert_eq!(secret_key_file, Some(key_path.clone()));

        let quic_server = bind_quic_delta_server(&listen, secret_key_file.as_deref()).expect("bind QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: parsed_store_dir,
            from_catalog: parsed_from_catalog,
            system: parsed_system,
            transport,
            secret_key_file,
            max_requests,
            max_payload_bytes,
            min_savings_bps,
            nar_cache_mb,
            max_concurrent_peers,
            stats_interval_secs,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        // Verify clap parses `mantle store delta pull --transport quic --endpoint-id <64-hex> --json`.
        let pull_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "pull",
            "--from",
            &addr,
            "--target-digest",
            &target_hex,
            "--output",
            output_path.to_str().expect("utf8 output"),
            "--transport",
            "quic",
            "--endpoint-id",
            &endpoint_id_hex,
            "--base",
            base_path.to_str().expect("utf8 base"),
            "--json",
        ]);
        assert!(pull_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Pull {
                            from,
                            target_digest,
                            output,
                            transport: pull_transport,
                            endpoint_id: parsed_endpoint_id,
                            base,
                            max_payload_bytes: pull_max_bytes,
                            min_savings_bps: pull_min_bps,
                        },
                },
        } = pull_args.command
        else {
            panic!("expected StoreAction::Delta::Pull");
        };
        assert_eq!(pull_transport, StoreDeltaTransport::Quic);
        assert_eq!(parsed_endpoint_id, Some(endpoint_id_hex.clone()));

        let pull_report = execute_pull(&StoreDeltaPullConfig {
            from,
            target_digest,
            output,
            transport: pull_transport,
            endpoint_id: parsed_endpoint_id,
            base,
            max_payload_bytes: pull_max_bytes,
            min_savings_bps: pull_min_bps,
        })
        .await
        .expect("parsed QUIC pull must succeed");
        let serve_report = server_task.await.expect("join QUIC serve task").expect("QUIC serve report");

        let pull_json_text = render_pull_report(&pull_report, true).expect("render QUIC pull JSON");
        let pull_json: serde_json::Value = serde_json::from_str(&pull_json_text).expect("valid QUIC pull JSON");
        assert_eq!(pull_json["action"], "pull");
        assert_eq!(pull_json["transport"], "quic");
        assert_eq!(pull_json["endpoint_id"], endpoint_id_hex);
        assert_eq!(pull_json["alpn"], IROH_DELTA_ALPN);
        assert_eq!(pull_json["mode"], "VerifiedDelta");
        assert_eq!(pull_json["verified"], true);

        let pull_human = render_pull_report(&pull_report, false).expect("render QUIC pull human");
        assert!(pull_human.starts_with("store delta pull ok: mode=VerifiedDelta transport=quic "));
        assert!(pull_human.contains(&format!("endpoint_id={endpoint_id_hex}")));
        assert!(pull_human.contains(&format!("alpn={IROH_DELTA_ALPN}")));

        let serve_json_text = render_serve_report(&serve_report, true).expect("render QUIC serve JSON");
        let serve_json: serde_json::Value = serde_json::from_str(&serve_json_text).expect("valid QUIC serve JSON");
        assert_eq!(serve_json["action"], "serve");
        assert_eq!(serve_json["transport"], "quic");
        assert_eq!(serve_json["endpoint_id"], endpoint_id_hex);
        assert_eq!(serve_json["alpn"], IROH_DELTA_ALPN);
        assert_eq!(serve_json["served_requests"], 1);
        assert_eq!(serve_json["failed_requests"], 0);
        assert!(serve_json.get("catalog_entries").is_none());
        assert!(serve_json.get("store_backed_exports").is_none());

        let serve_human = render_serve_report(&serve_report, false).expect("render QUIC serve human");
        assert!(serve_human.starts_with("store delta serve ok: transport=quic "));
        assert!(serve_human.contains(&format!("endpoint_id={endpoint_id_hex}")));
        assert!(serve_human.contains(&format!("alpn={IROH_DELTA_ALPN}")));
    }

    #[tokio::test]
    async fn store_delta_quic_batch_sync_single_session_all_three_modes_and_json_schema() {
        const ONE_MIB_BYTES: usize = 1024 * 1024;

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");

        // Object 1: Identical (256 KiB blob already matching local basis -> 0 payload bytes).
        let obj1_bytes = deterministic_binary(256 * 1024, 0x3601_0000_0000_0001);
        let obj1_hex = write_store_blob(&store_dir, &obj1_bytes);
        let obj1_basis = dir.path().join("obj1_basis.bin");
        let obj1_out = dir.path().join("out/obj1_identical.bin");
        fs::write(&obj1_basis, &obj1_bytes).expect("write obj1 basis");

        // Object 2: 1 MiB synthetic binary with 1-byte edit -> VerifiedDelta (< 3% framed wire).
        let obj2_basis_bytes = deterministic_binary(ONE_MIB_BYTES, 0x3602_0000_0000_0002);
        let mut obj2_target_bytes = obj2_basis_bytes.clone();
        obj2_target_bytes[ONE_MIB_BYTES / 2] ^= 0x01;
        let _ = write_store_blob(&store_dir, &obj2_basis_bytes);
        let obj2_hex = write_store_blob(&store_dir, &obj2_target_bytes);
        let obj2_basis = dir.path().join("obj2_basis.bin");
        let obj2_out = dir.path().join("out/obj2_delta.bin");
        fs::write(&obj2_basis, &obj2_basis_bytes).expect("write obj2 basis");

        // Object 3: New object with basis: null -> FullBlob (128 KiB).
        let obj3_bytes = deterministic_binary(128 * 1024, 0x3603_0000_0000_0003);
        let obj3_hex = write_store_blob(&store_dir, &obj3_bytes);
        let obj3_out = dir.path().join("out/obj3_full.bin");

        let manifest_path = dir.path().join("sync-manifest.json");
        let manifest_entries = vec![
            StoreDeltaSyncManifestEntry {
                object_id: obj1_hex.clone(),
                basis: Some(obj1_basis),
                output: obj1_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj2_hex.clone(),
                basis: Some(obj2_basis),
                output: obj2_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj3_hex.clone(),
                basis: None,
                output: obj3_out.clone(),
            },
        ];
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest_entries).expect("encode manifest"))
            .expect("write sync manifest");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC delta server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        // Verify clap parses `mantle store delta sync` with default `--transport quic` and `--json`.
        let sync_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            &addr,
            "--endpoint-id",
            &endpoint_id_hex,
            "--manifest",
            manifest_path.to_str().expect("utf8 manifest"),
            "--json",
        ]);
        assert!(sync_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            addr: parsed_addr,
                            manifest: parsed_manifest,
                            from_catalog: parsed_from_catalog,
                            output_dir: parsed_output_dir,
                            basis_dir: parsed_basis_dir,
                            basis_from_store: parsed_basis_from_store,
                            system: parsed_system,
                            packages: parsed_packages,
                            transport: parsed_transport,
                            endpoint_id: parsed_endpoint_id,
                            max_payload_bytes,
                            min_savings_bps,
                            concurrency,
                            import_store,
                        },
                },
        } = sync_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert_eq!(parsed_transport, StoreDeltaTransport::Quic);
        assert_eq!(parsed_endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(parsed_from_catalog, None);
        assert_eq!(parsed_output_dir, None);
        assert_eq!(parsed_basis_dir, None);
        assert_eq!(parsed_system, None);
        assert!(parsed_packages.is_empty());

        let sync_report = execute_sync(&StoreDeltaSyncConfig {
            addr: parsed_addr,
            manifest: parsed_manifest,
            from_catalog: parsed_from_catalog,
            output_dir: parsed_output_dir,
            basis_dir: parsed_basis_dir,
            basis_from_store: parsed_basis_from_store,
            system: parsed_system,
            packages: parsed_packages,
            transport: parsed_transport,
            endpoint_id: parsed_endpoint_id,
            max_payload_bytes,
            min_savings_bps,
            concurrency,
            import_store,
        })
        .await
        .expect("single-session Ed25519 QUIC batch sync must succeed");

        let serve_report = server_task
            .await
            .expect("join QUIC serve task")
            .expect("serve_on_quic_server must exit cleanly after 3 streams");

        let item0 = &sync_report.items[0];
        let item1 = &sync_report.items[1];
        let item2 = &sync_report.items[2];
        let obj2_framed_pct = (item1.framed_wire_bytes as f64 / item1.raw_bytes as f64) * 100.0;
        println!(
            "QUIC batch sync single-session: handshake_count={} server_accepted_conns={} total_objects={} identical={} delta={} full={} raw_bytes_total={} wire_bytes_total={} framed_wire_bytes_total={} wire_ratio={:.6} bytes_saved={} obj2_1mib_framed={} ({:.2}%)",
            sync_report.handshake_count,
            serve_report.accepted_connections,
            sync_report.total_objects,
            sync_report.identical_count,
            sync_report.delta_count,
            sync_report.full_count,
            sync_report.raw_bytes_total,
            sync_report.wire_bytes_total,
            sync_report.framed_wire_bytes_total,
            sync_report.wire_ratio,
            sync_report.bytes_saved,
            item1.framed_wire_bytes,
            obj2_framed_pct,
        );

        // Single TLS 1.3 / Ed25519 handshake on both client and server for all 3 objects!
        assert_eq!(sync_report.action, "sync");
        assert_eq!(sync_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(sync_report.endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(sync_report.alpn.as_deref(), Some(IROH_DELTA_ALPN));
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 3);
        assert_eq!(serve_report.failed_requests, 0);

        assert_eq!(sync_report.total_objects, 3);
        assert_eq!(sync_report.identical_count, 1);
        assert_eq!(sync_report.delta_count, 1);
        assert_eq!(sync_report.full_count, 1);
        assert_eq!(sync_report.items.len(), 3);

        // Object 1: Identical (0 payload wire bytes).
        assert_eq!(item0.object_id, obj1_hex);
        assert_eq!(item0.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(item0.raw_bytes, obj1_bytes.len() as u64);
        assert_eq!(item0.wire_bytes, 0);
        assert_eq!(item0.blake3, obj1_hex);
        assert_eq!(item0.output, obj1_out.display().to_string());
        assert_eq!(fs::read(&obj1_out).expect("read obj1 output"), obj1_bytes);

        // Object 2: 1 MiB 1-byte edit -> VerifiedDelta (< 3% framed wire ratio).
        assert_eq!(item1.object_id, obj2_hex);
        assert_eq!(item1.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(item1.raw_bytes, ONE_MIB_BYTES as u64);
        assert!(
            item1.framed_wire_bytes * 100 < item1.raw_bytes * 3,
            "expected < 3% framed wire bytes for 1 MiB 1-byte edit, got {} / {} ({:.2}%)",
            item1.framed_wire_bytes,
            item1.raw_bytes,
            obj2_framed_pct,
        );
        assert_eq!(item1.blake3, obj2_hex);
        assert_eq!(item1.output, obj2_out.display().to_string());
        assert_eq!(fs::read(&obj2_out).expect("read obj2 output"), obj2_target_bytes);

        // Object 3: basis=null -> FullBlob.
        assert_eq!(item2.object_id, obj3_hex);
        assert_eq!(item2.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(item2.raw_bytes, obj3_bytes.len() as u64);
        assert_eq!(item2.wire_bytes, obj3_bytes.len() as u64);
        assert_eq!(item2.fallback_reason, Some(PeerDeltaFallbackReason::NoLocalBase));
        assert_eq!(item2.blake3, obj3_hex);
        assert_eq!(item2.output, obj3_out.display().to_string());
        assert_eq!(fs::read(&obj3_out).expect("read obj3 output"), obj3_bytes);

        // Aggregate accounting checks.
        let expected_raw_total = (obj1_bytes.len() + obj2_target_bytes.len() + obj3_bytes.len()) as u64;
        assert_eq!(sync_report.raw_bytes_total, expected_raw_total);
        assert_eq!(sync_report.wire_bytes_total, item0.wire_bytes + item1.wire_bytes + item2.wire_bytes);
        assert_eq!(sync_report.bytes_saved, sync_report.raw_bytes_total - sync_report.wire_bytes_total);
        assert!(sync_report.wire_ratio < 0.12, "expected batch wire_ratio < 0.12, got {}", sync_report.wire_ratio);

        // Verify JSON schema keys and human rendering.
        let json_text = render_sync_report(&sync_report, true).expect("render sync JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&json_text).expect("valid sync JSON");
        let obj = parsed_json.as_object().expect("sync JSON object");
        for key in [
            "transport",
            "endpoint_id",
            "handshake_count",
            "total_objects",
            "identical_count",
            "delta_count",
            "full_count",
            "raw_bytes_total",
            "wire_bytes_total",
            "wire_ratio",
            "bytes_saved",
            "items",
        ] {
            assert!(obj.contains_key(key), "missing required sync JSON key '{key}'");
        }
        assert_eq!(obj["handshake_count"], 1);
        assert_eq!(obj["total_objects"], 3);
        assert!(!obj.contains_key("catalog_system"), "--manifest JSON must omit catalog_system");
        assert!(
            !obj.contains_key("catalog_packages_selected"),
            "--manifest JSON must omit catalog_packages_selected"
        );
        let items_arr = obj["items"].as_array().expect("items array");
        assert_eq!(items_arr.len(), 3);
        for item_val in items_arr {
            let item_obj = item_val.as_object().expect("item object");
            assert!(!item_obj.contains_key("package"), "--manifest item JSON must omit package");
            for key in ["object_id", "mode", "raw_bytes", "wire_bytes", "blake3", "output"] {
                assert!(item_obj.contains_key(key), "missing required sync item JSON key '{key}'");
            }
        }

        let human_text = render_sync_report(&sync_report, false).expect("render sync human");
        assert!(human_text.starts_with("store delta sync ok: transport=quic "));
        assert!(human_text.contains("handshake_count=1 total_objects=3 identical=1 delta=1 full=1"));
        assert!(human_text.ends_with('\n'));
    }

    #[tokio::test]
    async fn store_delta_quic_batch_sync_wrong_endpoint_id_mitm_creates_zero_outputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");

        let obj1_bytes = deterministic_binary(64 * 1024, 0x3604_0000_0000_0001);
        let obj2_bytes = deterministic_binary(64 * 1024, 0x3604_0000_0000_0002);
        let obj1_hex = write_store_blob(&store_dir, &obj1_bytes);
        let obj2_hex = write_store_blob(&store_dir, &obj2_bytes);
        let obj1_basis = dir.path().join("basis1.bin");
        fs::write(&obj1_basis, &obj1_bytes).expect("write basis1");

        let out1 = dir.path().join("mitm_out1.bin");
        let out2 = dir.path().join("mitm_out2.bin");
        let manifest_path = dir.path().join("mitm-manifest.json");
        let entries = vec![
            StoreDeltaSyncManifestEntry {
                object_id: obj1_hex,
                basis: Some(obj1_basis),
                output: out1.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj2_hex,
                basis: None,
                output: out2.clone(),
            },
        ];
        fs::write(&manifest_path, serde_json::to_vec(&entries).expect("encode manifest")).expect("write manifest");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind honest QUIC server");
        let addr = quic_server.local_addr().to_string();
        let wrong_endpoint_hex = encode_digest_hex(blake3::hash(b"mitm-impersonator-batch-sync").as_bytes());
        assert_ne!(wrong_endpoint_hex, quic_server.endpoint_id_hex());

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        let mitm_err = execute_sync(&StoreDeltaSyncConfig {
            addr,
            manifest: Some(manifest_path),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(wrong_endpoint_hex),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("wrong --endpoint-id must reject MITM at TLS 1.3 handshake before opening any stream");

        assert!(
            mitm_err.to_string().contains("quic-alpn-ed25519-handshake"),
            "expected TLS 1.3 Ed25519 handshake rejection, got: {mitm_err}"
        );
        assert!(!out1.exists(), "0 output files must be created on MITM rejection (out1 exists!)");
        assert!(!out2.exists(), "0 output files must be created on MITM rejection (out2 exists!)");

        let serve_report = server_task.await.expect("join server").expect("server exit");
        assert_eq!(serve_report.accepted_connections, 0);
        assert_eq!(serve_report.served_requests, 0);
        assert_eq!(serve_report.failed_requests, 1);
    }

    #[tokio::test]
    async fn store_delta_quic_batch_sync_tampered_and_truncated_object2_fails_closed_without_writing_output() {
        use crunch_delta::store_transfer::encode_peer_delta_frame_bytes;
        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().expect("tempdir");

        let obj1_bytes = deterministic_binary(64 * 1024, 0x3605_0000_0000_0001);
        let obj1_hex = encode_digest_hex(blake3::hash(&obj1_bytes).as_bytes());
        let obj1_basis = dir.path().join("obj1_basis.bin");
        fs::write(&obj1_basis, &obj1_bytes).expect("write obj1 basis");

        let obj2_basis_bytes = deterministic_binary(256 * 1024, 0x3605_0000_0000_0002);
        let mut obj2_target_bytes = obj2_basis_bytes.clone();
        obj2_target_bytes[128 * 1024] ^= 0x55;
        let obj2_hex = encode_digest_hex(blake3::hash(&obj2_target_bytes).as_bytes());
        let obj2_basis = dir.path().join("obj2_basis.bin");
        fs::write(&obj2_basis, &obj2_basis_bytes).expect("write obj2 basis");

        let obj3_bytes = deterministic_binary(32 * 1024, 0x3605_0000_0000_0003);
        let obj3_hex = encode_digest_hex(blake3::hash(&obj3_bytes).as_bytes());

        // Case A: Rogue QUIC server serves Object 1 cleanly, then flips 1 bit in Object 2's MPD1
        // VerifiedDelta.
        let out1_tamper = dir.path().join("tamper_out1.bin");
        let out2_tamper = dir.path().join("tamper_out2_never_written.bin");
        let out3_tamper = dir.path().join("tamper_out3_never_written.bin");
        let manifest_tamper = dir.path().join("tamper-manifest.json");
        let entries_tamper = vec![
            StoreDeltaSyncManifestEntry {
                object_id: obj1_hex.clone(),
                basis: Some(obj1_basis.clone()),
                output: out1_tamper.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj2_hex.clone(),
                basis: Some(obj2_basis.clone()),
                output: out2_tamper.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj3_hex.clone(),
                basis: None,
                output: out3_tamper.clone(),
            },
        ];
        fs::write(&manifest_tamper, serde_json::to_vec(&entries_tamper).expect("encode tamper manifest"))
            .expect("write tamper manifest");

        let rogue_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind rogue QUIC server");
        let rogue_addr = rogue_server.local_addr().to_string();
        let rogue_id = rogue_server.endpoint_id_hex();
        let srv_obj1 = obj1_bytes.clone();
        let srv_obj2_base = obj2_basis_bytes.clone();
        let srv_obj2_target = obj2_target_bytes.clone();
        let rogue_task = tokio::spawn(async move {
            let conn = rogue_server.accept_connection().await.expect("accept opt").expect("accept conn");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();

            // Stream 1: honest Identical frame.
            let mut s1 = conn.accept_bi().await.expect("accept s1").expect("some s1");
            let req1 = read_peer_delta_request(&mut s1).await.expect("read req1");
            let frame1 = negotiator.serve_bytes(&req1, &srv_obj1, Some(&srv_obj1)).expect("frame1");
            let _ = write_peer_delta_frame(&mut s1, &frame1, req1.max_payload_bytes).await.expect("write frame1");
            s1.finish_send().expect("finish s1");

            // Stream 2: 1-bit tampered VerifiedDelta frame.
            let mut s2 = conn.accept_bi().await.expect("accept s2").expect("some s2");
            let req2 = read_peer_delta_request(&mut s2).await.expect("read req2");
            let frame2 = negotiator.serve_bytes(&req2, &srv_obj2_target, Some(&srv_obj2_base)).expect("frame2");
            assert!(matches!(frame2, PeerDeltaWireFrame::VerifiedDelta(_)));
            let mut wire2 = encode_peer_delta_frame_bytes(&frame2, req2.max_payload_bytes).expect("encode frame2");
            let last_idx = wire2.len() - 1;
            wire2[last_idx] ^= 0x01;
            s2.write_all(&wire2).await.expect("write tampered frame2");
            s2.flush().await.expect("flush tampered frame2");
            s2.finish_send().expect("finish s2");

            conn.wait_closed(Duration::from_secs(2)).await;
            rogue_server.close().await;
        });

        let tamper_err = execute_sync(&StoreDeltaSyncConfig {
            addr: rogue_addr,
            manifest: Some(manifest_tamper),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(rogue_id),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("tampered Object 2 response must fail closed with integrity error");
        rogue_task.await.expect("join rogue task");
        assert!(
            tamper_err.to_string().contains("digest verification"),
            "expected digest verification error for tampered Object 2, got: {tamper_err}"
        );
        assert!(!out2_tamper.exists(), "tampered Object 2 output MUST NOT be written");
        assert!(!out3_tamper.exists(), "subsequent Object 3 output MUST NOT be written after failure");

        // Case B: Truncated stream on Object 2 fails closed without writing Object 2 output.
        let out1_trunc = dir.path().join("trunc_out1.bin");
        let out2_trunc = dir.path().join("trunc_out2_never_written.bin");
        let manifest_trunc = dir.path().join("trunc-manifest.json");
        let entries_trunc = vec![
            StoreDeltaSyncManifestEntry {
                object_id: obj1_hex,
                basis: Some(obj1_basis),
                output: out1_trunc,
            },
            StoreDeltaSyncManifestEntry {
                object_id: obj2_hex,
                basis: Some(obj2_basis),
                output: out2_trunc.clone(),
            },
        ];
        fs::write(&manifest_trunc, serde_json::to_vec(&entries_trunc).expect("encode trunc manifest"))
            .expect("write trunc manifest");

        let trunc_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind trunc server");
        let trunc_addr = trunc_server.local_addr().to_string();
        let trunc_id = trunc_server.endpoint_id_hex();
        let trunc_task = tokio::spawn(async move {
            let conn = trunc_server.accept_connection().await.expect("accept opt").expect("accept conn");
            let negotiator = FastCdcPeerDeltaNegotiator::small_4k();

            let mut s1 = conn.accept_bi().await.expect("accept s1").expect("some s1");
            let req1 = read_peer_delta_request(&mut s1).await.expect("read req1");
            let frame1 = negotiator.serve_bytes(&req1, &obj1_bytes, Some(&obj1_bytes)).expect("frame1");
            let _ = write_peer_delta_frame(&mut s1, &frame1, req1.max_payload_bytes).await.expect("write frame1");
            s1.finish_send().expect("finish s1");

            // Stream 2: send only 10 bytes of an MPD1 frame and immediately finish/truncate!
            let mut s2 = conn.accept_bi().await.expect("accept s2").expect("some s2");
            let _req2 = read_peer_delta_request(&mut s2).await.expect("read req2");
            s2.write_all(&[b'M', b'P', b'D', b'1', 0x02, 0x00, 0x00, 0x00, 0x00, 0x10])
                .await
                .expect("write truncated header");
            s2.flush().await.expect("flush truncated header");
            s2.finish_send().expect("finish truncated stream");

            conn.wait_closed(Duration::from_secs(2)).await;
            trunc_server.close().await;
        });

        let trunc_err = execute_sync(&StoreDeltaSyncConfig {
            addr: trunc_addr,
            manifest: Some(manifest_trunc),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(trunc_id),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("truncated stream on Object 2 must fail closed");
        trunc_task.await.expect("join trunc task");
        assert!(trunc_err.to_string().contains("syncing FastCDC store delta"), "unexpected trunc error: {trunc_err}");
        assert!(!out2_trunc.exists(), "truncated Object 2 output MUST NOT be written");

        // Case C: Manifest validation rejects empty manifest and duplicate outputs before dialing.
        let empty_manifest = dir.path().join("empty.json");
        fs::write(&empty_manifest, b"[]").expect("write empty manifest");
        let empty_err = read_and_validate_sync_manifest(&empty_manifest).expect_err("empty manifest must fail closed");
        assert!(empty_err.to_string().contains("at least one object entry"));
    }

    const SAMPLE_CATALOG_SOURCE_REV: &str = "0123456789abcdef0123456789abcdef01234567";

    fn test_blake3(raw: &str) -> crunch_store::Blake3Hex {
        crunch_store::Blake3Hex::parse(raw).expect("valid test blake3 hex")
    }

    fn sample_catalog_entry(
        store_path: &str,
        blake3: &str,
        system: CatalogSystem,
    ) -> crunch_glue::capabilities::CatalogEntry {
        crunch_glue::capabilities::CatalogEntry {
            store_path: store_path.to_string(),
            blake3: test_blake3(blake3),
            system,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: None,
            outputs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn store_delta_quic_from_catalog_single_session_all_three_modes_and_json_schema() {
        const ONE_MIB_BYTES: usize = 1024 * 1024;
        const PKGA_BASENAME: &str = "00000000000000000000000000000000-pkga";
        const PKGB_OLD_BASENAME: &str = "11111111111111111111111111111111-pkgb";
        const PKGB_NEW_BASENAME: &str = "22222222222222222222222222222222-pkgb";
        const PKGC_BASENAME: &str = "33333333333333333333333333333333-pkgc";

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        let basis_dir = dir.path().join("basis");
        let output_dir = dir.path().join("out");
        fs::create_dir_all(&store_dir).expect("create store dir");
        fs::create_dir_all(&basis_dir).expect("create basis dir");

        // Package A: exact basename present in --basis-dir -> Identical (0 payload wire bytes).
        let pkga_bytes = deterministic_binary(256 * 1024, 0x3801_0000_0000_0001);
        let pkga_hex = write_store_blob(&store_dir, &pkga_bytes);
        fs::write(basis_dir.join(PKGA_BASENAME), &pkga_bytes).expect("write pkga basis");

        // Package B: older version (<oldhash>-pkgb) present in --basis-dir with 1-byte diff
        // in 1 MiB blob -> auto-matched by package name -> VerifiedDelta (< 2.5% framed wire!).
        let pkgb_basis_bytes = deterministic_binary(ONE_MIB_BYTES, 0x3802_0000_0000_0002);
        let mut pkgb_target_bytes = pkgb_basis_bytes.clone();
        pkgb_target_bytes[ONE_MIB_BYTES / 2] ^= 0x01;
        let _ = write_store_blob(&store_dir, &pkgb_basis_bytes);
        let pkgb_hex = write_store_blob(&store_dir, &pkgb_target_bytes);
        fs::write(basis_dir.join(PKGB_OLD_BASENAME), &pkgb_basis_bytes).expect("write pkgb old basis");

        // Package C: absent from --basis-dir -> FullBlob (128 KiB).
        let pkgc_bytes = deterministic_binary(128 * 1024, 0x3803_0000_0000_0003);
        let pkgc_hex = write_store_blob(&store_dir, &pkgc_bytes);

        let mut packages = BTreeMap::new();
        packages.insert(
            "pkga".to_string(),
            sample_catalog_entry(&format!("/nix/store/{PKGA_BASENAME}"), &pkga_hex, CatalogSystem::X86_64Linux),
        );
        packages.insert(
            "pkgb".to_string(),
            sample_catalog_entry(&format!("/nix/store/{PKGB_NEW_BASENAME}"), &pkgb_hex, CatalogSystem::X86_64Linux),
        );
        packages.insert(
            "pkgc".to_string(),
            sample_catalog_entry(&format!("/nix/store/{PKGC_BASENAME}"), &pkgc_hex, CatalogSystem::X86_64Linux),
        );
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("aspen-catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog"))
            .expect("write catalog lock JSON");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC delta server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        let sync_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            &addr,
            "--endpoint-id",
            &endpoint_id_hex,
            "--from-catalog",
            catalog_path.to_str().expect("utf8 catalog"),
            "--output-dir",
            output_dir.to_str().expect("utf8 output_dir"),
            "--basis-dir",
            basis_dir.to_str().expect("utf8 basis_dir"),
            "--system",
            "x86_64-linux",
            "--json",
        ]);
        assert!(sync_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            addr: parsed_addr,
                            manifest: parsed_manifest,
                            from_catalog: parsed_from_catalog,
                            output_dir: parsed_output_dir,
                            basis_dir: parsed_basis_dir,
                            basis_from_store: parsed_basis_from_store,
                            system: parsed_system,
                            packages: parsed_packages,
                            transport: parsed_transport,
                            endpoint_id: parsed_endpoint_id,
                            max_payload_bytes,
                            min_savings_bps,
                            concurrency,
                            import_store,
                        },
                },
        } = sync_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert_eq!(parsed_manifest, None);
        assert_eq!(parsed_from_catalog, Some(catalog_path));
        assert_eq!(parsed_output_dir, Some(output_dir.clone()));
        assert_eq!(parsed_basis_dir, Some(basis_dir));
        assert_eq!(parsed_system.as_deref(), Some("x86_64-linux"));
        assert!(parsed_packages.is_empty());
        assert_eq!(parsed_transport, StoreDeltaTransport::Quic);

        let sync_report = execute_sync(&StoreDeltaSyncConfig {
            addr: parsed_addr,
            manifest: parsed_manifest,
            from_catalog: parsed_from_catalog,
            output_dir: parsed_output_dir,
            basis_dir: parsed_basis_dir,
            basis_from_store: parsed_basis_from_store,
            system: parsed_system,
            packages: parsed_packages,
            transport: parsed_transport,
            endpoint_id: parsed_endpoint_id,
            max_payload_bytes,
            min_savings_bps,
            concurrency,
            import_store,
        })
        .await
        .expect("single-session Ed25519 QUIC --from-catalog sync must succeed");

        let serve_report = server_task
            .await
            .expect("join QUIC serve task")
            .expect("serve_on_quic_server must exit cleanly after 3 catalog streams");

        let item_a = &sync_report.items[0];
        let item_b = &sync_report.items[1];
        let item_c = &sync_report.items[2];
        let pkgb_framed_pct = (item_b.framed_wire_bytes as f64 / item_b.raw_bytes as f64) * 100.0;
        println!(
            "QUIC --from-catalog batch sync: system={:?} selected={:?} handshake_count={} server_accepted_conns={} total_objects={} identical={} delta={} full={} raw_bytes_total={} wire_bytes_total={} framed_wire_bytes_total={} wire_ratio={:.6} bytes_saved={} pkgb_1mib_framed={} ({:.2}%)",
            sync_report.catalog_system,
            sync_report.catalog_packages_selected,
            sync_report.handshake_count,
            serve_report.accepted_connections,
            sync_report.total_objects,
            sync_report.identical_count,
            sync_report.delta_count,
            sync_report.full_count,
            sync_report.raw_bytes_total,
            sync_report.wire_bytes_total,
            sync_report.framed_wire_bytes_total,
            sync_report.wire_ratio,
            sync_report.bytes_saved,
            item_b.framed_wire_bytes,
            pkgb_framed_pct,
        );

        assert_eq!(sync_report.action, "sync");
        assert_eq!(sync_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(sync_report.endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(sync_report.alpn.as_deref(), Some(IROH_DELTA_ALPN));
        assert_eq!(sync_report.catalog_system.as_deref(), Some("x86_64-linux"));
        assert_eq!(sync_report.catalog_packages_selected, Some(3));
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 3);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(sync_report.total_objects, 3);
        assert_eq!(sync_report.identical_count, 1);
        assert_eq!(sync_report.delta_count, 1);
        assert_eq!(sync_report.full_count, 1);

        // Package A: exact basename match -> Identical (0 payload wire bytes).
        let out_a = output_dir.join(PKGA_BASENAME);
        assert_eq!(item_a.package.as_deref(), Some("pkga"));
        assert_eq!(item_a.object_id, pkga_hex);
        assert_eq!(item_a.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(item_a.wire_bytes, 0);
        assert_eq!(item_a.output, out_a.display().to_string());
        assert_eq!(fs::read(&out_a).expect("read pkga output"), pkga_bytes);

        // Package B: auto-matched <oldhash>-pkgb -> VerifiedDelta (< 2.5% framed wire!).
        let out_b = output_dir.join(PKGB_NEW_BASENAME);
        assert_eq!(item_b.package.as_deref(), Some("pkgb"));
        assert_eq!(item_b.object_id, pkgb_hex);
        assert_eq!(item_b.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert_eq!(item_b.raw_bytes, ONE_MIB_BYTES as u64);
        assert!(
            item_b.framed_wire_bytes * 1_000 < item_b.raw_bytes * 25,
            "expected < 2.5% framed wire bytes for 1 MiB 1-byte catalog delta, got {} / {} ({:.2}%)",
            item_b.framed_wire_bytes,
            item_b.raw_bytes,
            pkgb_framed_pct,
        );
        assert_eq!(item_b.output, out_b.display().to_string());
        assert_eq!(fs::read(&out_b).expect("read pkgb output"), pkgb_target_bytes);

        // Package C: absent from --basis-dir -> FullBlob.
        let out_c = output_dir.join(PKGC_BASENAME);
        assert_eq!(item_c.package.as_deref(), Some("pkgc"));
        assert_eq!(item_c.object_id, pkgc_hex);
        assert_eq!(item_c.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(item_c.wire_bytes, pkgc_bytes.len() as u64);
        assert_eq!(item_c.fallback_reason, Some(PeerDeltaFallbackReason::NoLocalBase));
        assert_eq!(item_c.output, out_c.display().to_string());
        assert_eq!(fs::read(&out_c).expect("read pkgc output"), pkgc_bytes);

        // Verify enriched JSON report schema and human output.
        let json_text = render_sync_report(&sync_report, true).expect("render catalog sync JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&json_text).expect("valid catalog sync JSON");
        assert_eq!(parsed_json["catalog_system"], "x86_64-linux");
        assert_eq!(parsed_json["catalog_packages_selected"], 3);
        assert_eq!(parsed_json["handshake_count"], 1);
        assert_eq!(parsed_json["items"][0]["package"], "pkga");
        assert_eq!(parsed_json["items"][1]["package"], "pkgb");
        assert_eq!(parsed_json["items"][2]["package"], "pkgc");

        let human_text = render_sync_report(&sync_report, false).expect("render catalog sync human");
        assert!(human_text.contains("catalog_system=x86_64-linux catalog_packages_selected=3"));
        assert!(human_text.contains("package=pkgb"));
    }

    #[tokio::test]
    async fn store_delta_quic_from_catalog_package_filter_subset_and_unknown_fails_closed() {
        const ALPHA_BASENAME: &str = "00000000000000000000000000000000-alpha";
        const BETA_BASENAME: &str = "11111111111111111111111111111111-beta";
        const GAMMA_BASENAME: &str = "22222222222222222222222222222222-gamma";

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        let output_dir = dir.path().join("out");
        fs::create_dir_all(&store_dir).expect("create store dir");

        let alpha_bytes = deterministic_binary(32 * 1024, 0x3810_0000_0000_0001);
        let beta_bytes = deterministic_binary(32 * 1024, 0x3810_0000_0000_0002);
        let gamma_bytes = deterministic_binary(32 * 1024, 0x3810_0000_0000_0003);
        let alpha_hex = write_store_blob(&store_dir, &alpha_bytes);
        let beta_hex = write_store_blob(&store_dir, &beta_bytes);
        let gamma_hex = write_store_blob(&store_dir, &gamma_bytes);

        let mut packages = BTreeMap::new();
        packages.insert(
            "alpha".to_string(),
            sample_catalog_entry(&format!("/nix/store/{ALPHA_BASENAME}"), &alpha_hex, CatalogSystem::Aarch64Linux),
        );
        packages.insert(
            "beta".to_string(),
            sample_catalog_entry(&format!("/nix/store/{BETA_BASENAME}"), &beta_hex, CatalogSystem::Aarch64Linux),
        );
        packages.insert(
            "gamma".to_string(),
            sample_catalog_entry(&format!("/nix/store/{GAMMA_BASENAME}"), &gamma_hex, CatalogSystem::Aarch64Linux),
        );
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::Aarch64Linux,
            packages,
        };
        let catalog_path = dir.path().join("aarch64-catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog"))
            .expect("write catalog JSON");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        // Pass --package in unsorted order (gamma, alpha) and verify deterministic sorted sync!
        let sync_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            &addr,
            "--endpoint-id",
            &endpoint_id_hex,
            "--from-catalog",
            catalog_path.to_str().expect("utf8 catalog"),
            "--output-dir",
            output_dir.to_str().expect("utf8 output_dir"),
            "--system",
            "aarch64-linux",
            "--package",
            "gamma",
            "--package",
            "alpha",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            addr: parsed_addr,
                            manifest,
                            from_catalog,
                            output_dir: parsed_out_dir,
                            basis_dir,
                            basis_from_store,
                            system,
                            packages: parsed_packages,
                            transport,
                            endpoint_id,
                            max_payload_bytes,
                            min_savings_bps,
                            concurrency,
                            import_store,
                        },
                },
        } = sync_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert_eq!(parsed_packages, vec!["gamma".to_string(), "alpha".to_string()]);

        let report = execute_sync(&StoreDeltaSyncConfig {
            addr: parsed_addr,
            manifest,
            from_catalog,
            output_dir: parsed_out_dir,
            basis_dir,
            basis_from_store,
            system,
            packages: parsed_packages,
            transport,
            endpoint_id,
            max_payload_bytes,
            min_savings_bps,
            concurrency,
            import_store,
        })
        .await
        .expect("filtered --package catalog sync must succeed");

        let serve_report = server_task.await.expect("join server").expect("server exit");
        assert_eq!(report.handshake_count, 1);
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 2);
        assert_eq!(report.catalog_system.as_deref(), Some("aarch64-linux"));
        assert_eq!(report.catalog_packages_selected, Some(2));
        assert_eq!(report.total_objects, 2);
        assert_eq!(report.items[0].package.as_deref(), Some("alpha"));
        assert_eq!(report.items[1].package.as_deref(), Some("gamma"));
        assert_eq!(fs::read(output_dir.join(ALPHA_BASENAME)).expect("read alpha"), alpha_bytes);
        assert_eq!(fs::read(output_dir.join(GAMMA_BASENAME)).expect("read gamma"), gamma_bytes);
        assert!(!output_dir.join(BETA_BASENAME).exists(), "unselected package beta must not be written");

        // Unknown --package fails closed BEFORE dialing!
        let unknown_out = dir.path().join("unknown_pkg_out");
        let unknown_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(catalog_path),
            output_dir: Some(unknown_out.clone()),
            basis_dir: None,
            basis_from_store: false,
            system: Some("aarch64-linux".to_string()),
            packages: vec!["nonexistent-pkg".to_string()],
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("unknown --package must fail closed before dialing");
        assert!(
            unknown_err.to_string().contains("not found in sync catalog"),
            "unexpected unknown --package error: {unknown_err}"
        );
        assert!(!unknown_out.exists(), "output dir must not be created when --package fails closed");
    }

    #[tokio::test]
    async fn store_delta_from_catalog_fail_closed_negative_matrix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let valid_blake3 = encode_digest_hex(blake3::hash(b"catalog-negative-test").as_bytes());
        let dummy_endpoint_id = encode_digest_hex(blake3::hash(b"dummy-ed25519-endpoint").as_bytes());
        let valid_manifest = dir.path().join("manifest.json");
        let valid_out_dir = dir.path().join("out");
        fs::write(&valid_manifest, b"[]").expect("write dummy manifest");

        let mut valid_pkgs = BTreeMap::new();
        valid_pkgs.insert(
            "bash".to_string(),
            sample_catalog_entry(
                "/nix/store/00000000000000000000000000000000-bash-5.2",
                &valid_blake3,
                CatalogSystem::X86_64Linux,
            ),
        );
        let valid_catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages: valid_pkgs,
        };
        let valid_catalog_path = dir.path().join("x86_64-catalog.lock.json");
        fs::write(&valid_catalog_path, serde_json::to_vec_pretty(&valid_catalog).expect("encode valid catalog"))
            .expect("write valid catalog");

        // 1. --system cross-arch mismatch (aarch64-linux vs x86_64-linux) rejected BEFORE dialing!
        let cross_arch_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(valid_catalog_path.clone()),
            output_dir: Some(valid_out_dir.clone()),
            basis_dir: None,
            basis_from_store: false,
            system: Some("aarch64-linux".to_string()),
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("cross-arch --system mismatch must fail closed before dialing");
        assert!(
            cross_arch_err.to_string().contains("system mismatch"),
            "expected system mismatch error, got: {cross_arch_err}"
        );
        assert!(!valid_out_dir.exists());

        // 2. Clap & programmatic rejection of mutually exclusive / missing required flags.
        let manifest_str = valid_manifest.to_str().expect("utf8 manifest");
        let catalog_str = valid_catalog_path.to_str().expect("utf8 catalog");
        let out_dir_str = valid_out_dir.to_str().expect("utf8 out_dir");

        // 2a. Both --manifest and --from-catalog rejected by clap and execute_sync.
        assert!(
            try_parse_cli(&[
                "mantle",
                "store",
                "delta",
                "sync",
                "--addr",
                "127.0.0.1:1",
                "--endpoint-id",
                &dummy_endpoint_id,
                "--manifest",
                manifest_str,
                "--from-catalog",
                catalog_str,
                "--output-dir",
                out_dir_str,
            ])
            .is_err(),
            "clap must reject both --manifest and --from-catalog"
        );
        let both_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: Some(valid_manifest.clone()),
            from_catalog: Some(valid_catalog_path.clone()),
            output_dir: Some(valid_out_dir.clone()),
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("execute_sync must reject both --manifest and --from-catalog");
        assert!(both_err.to_string().contains("mutually exclusive"), "got: {both_err}");

        // 2b. Neither --manifest nor --from-catalog rejected by clap and execute_sync.
        assert!(
            try_parse_cli(&[
                "mantle",
                "store",
                "delta",
                "sync",
                "--addr",
                "127.0.0.1:1",
                "--endpoint-id",
                &dummy_endpoint_id,
            ])
            .is_err(),
            "clap must reject neither --manifest nor --from-catalog"
        );
        let neither_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("execute_sync must reject neither --manifest nor --from-catalog");
        assert!(neither_err.to_string().contains("either --manifest or --from-catalog"), "got: {neither_err}");

        // 2c. --from-catalog without --output-dir rejected by clap and execute_sync.
        assert!(
            try_parse_cli(&[
                "mantle",
                "store",
                "delta",
                "sync",
                "--addr",
                "127.0.0.1:1",
                "--endpoint-id",
                &dummy_endpoint_id,
                "--from-catalog",
                catalog_str,
            ])
            .is_err(),
            "clap must reject --from-catalog without --output-dir"
        );
        let missing_out_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(valid_catalog_path.clone()),
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("execute_sync must reject --from-catalog without --output-dir");
        assert!(missing_out_err.to_string().contains("--output-dir"), "got: {missing_out_err}");

        // 2d. --manifest with catalog-only flags rejected by clap and execute_sync.
        assert!(
            try_parse_cli(&[
                "mantle",
                "store",
                "delta",
                "sync",
                "--addr",
                "127.0.0.1:1",
                "--endpoint-id",
                &dummy_endpoint_id,
                "--manifest",
                manifest_str,
                "--output-dir",
                out_dir_str,
            ])
            .is_err(),
            "clap must reject --output-dir with --manifest"
        );
        let manifest_with_sys_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: Some(valid_manifest),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: Some("x86_64-linux".to_string()),
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("execute_sync must reject --system with --manifest");
        assert!(manifest_with_sys_err.to_string().contains("only valid with --from-catalog"));

        // 3. Path traversal in catalog store_path (../escape) rejected BEFORE dialing!
        let traversal_catalog_path = dir.path().join("traversal-catalog.json");
        let traversal_json = format!(
            r#"{{
  "schema_version": 1,
  "system": "X86_64Linux",
  "packages": {{
    "evil": {{
      "store_path": "/nix/store/../escape",
      "blake3": "{valid_blake3}",
      "system": "X86_64Linux",
      "source_rev": "{SAMPLE_CATALOG_SOURCE_REV}"
    }}
  }}
}}"#
        );
        fs::write(&traversal_catalog_path, traversal_json).expect("write traversal catalog");
        let traversal_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(traversal_catalog_path),
            output_dir: Some(valid_out_dir.clone()),
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("store_path with ../escape must fail closed before dialing");
        assert!(traversal_err.to_string().contains(".."), "expected path traversal rejection, got: {traversal_err}");

        // Also directly verify extract_safe_store_basename fails closed on traversal/slashes/NUL.
        for bad_path in [
            "../escape",
            "/nix/store/../escape",
            "/nix/store/sub/nested",
            "/nix/store/nul\0byte",
            "/nix/store/",
            "/tmp/00000000000000000000000000000000-foo",
        ] {
            assert!(
                extract_safe_store_basename("evil", bad_path).is_err(),
                "extract_safe_store_basename must reject '{bad_path}'"
            );
        }
        assert_eq!(
            extract_safe_store_basename("ok", "/mantle/store/00000000000000000000000000000000-ok")
                .expect("mantle store prefix allowed"),
            "00000000000000000000000000000000-ok"
        );

        // 4. Malformed blake3 in catalog rejected BEFORE dialing!
        let bad_b3_catalog_path = dir.path().join("bad-blake3-catalog.json");
        let bad_b3_json = format!(
            r#"{{
  "schema_version": 1,
  "system": "X86_64Linux",
  "packages": {{
    "badb3": {{
      "store_path": "/nix/store/00000000000000000000000000000000-badb3",
      "blake3": "NOT-A-VALID-BLAKE3-HEX",
      "system": "X86_64Linux",
      "source_rev": "{SAMPLE_CATALOG_SOURCE_REV}"
    }}
  }}
}}"#
        );
        fs::write(&bad_b3_catalog_path, bad_b3_json).expect("write bad blake3 catalog");
        let bad_b3_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(bad_b3_catalog_path),
            output_dir: Some(valid_out_dir.clone()),
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("malformed blake3 must fail closed before dialing");
        assert!(bad_b3_err.to_string().contains("blake3"), "expected malformed blake3 rejection, got: {bad_b3_err}");

        // 5. Conflicting duplicate output path (same store_path, different blake3) fails closed.
        let other_blake3 = encode_digest_hex(blake3::hash(b"different-object-digest").as_bytes());
        let conflict_catalog_path = dir.path().join("conflict-catalog.json");
        let mut conflict_pkgs = BTreeMap::new();
        conflict_pkgs.insert(
            "pkg1".to_string(),
            sample_catalog_entry(
                "/nix/store/00000000000000000000000000000000-shared",
                &valid_blake3,
                CatalogSystem::X86_64Linux,
            ),
        );
        conflict_pkgs.insert(
            "pkg2".to_string(),
            sample_catalog_entry(
                "/nix/store/00000000000000000000000000000000-shared",
                &other_blake3,
                CatalogSystem::X86_64Linux,
            ),
        );
        let conflict_catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages: conflict_pkgs,
        };
        fs::write(&conflict_catalog_path, serde_json::to_vec_pretty(&conflict_catalog).expect("encode conflict"))
            .expect("write conflict catalog");
        let conflict_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: None,
            from_catalog: Some(conflict_catalog_path),
            output_dir: Some(valid_out_dir),
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect_err("conflicting duplicate output path must fail closed before dialing");
        assert!(conflict_err.to_string().contains("conflicts on output path"), "got: {conflict_err}");

        // 6. Deterministic lexicographical basis matching (exact, unversioned, versioned, absent).
        let basis_dir = dir.path().join("basis-lex");
        fs::create_dir_all(&basis_dir).expect("create basis-lex");
        for file in [
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-tool",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bash-5.1",
            "cccccccccccccccccccccccccccccccc-bash-5.2",
        ] {
            fs::write(basis_dir.join(file), b"basis").expect("write basis fixture");
        }
        let basis_files = collect_basis_dir_files(&basis_dir).expect("collect basis files");
        // Exact basename wins over lexicographically earlier prefix match.
        assert_eq!(
            find_catalog_basis_file(&basis_dir, &basis_files, "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-tool", "tool"),
            Some(basis_dir.join("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-tool"))
        );
        // Lexicographically first *-tool selected deterministically when exact basename absent.
        assert_eq!(
            find_catalog_basis_file(&basis_dir, &basis_files, "11111111111111111111111111111111-tool", "tool"),
            Some(basis_dir.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool"))
        );
        // Versioned *-<pkg>-<ver> matched deterministically.
        assert_eq!(
            find_catalog_basis_file(&basis_dir, &basis_files, "dddddddddddddddddddddddddddddddd-bash-5.3", "bash"),
            Some(basis_dir.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bash-5.1"))
        );
        // Absent package returns None.
        assert_eq!(
            find_catalog_basis_file(&basis_dir, &basis_files, "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-missing", "missing"),
            None
        );
    }

    #[tokio::test]
    async fn store_delta_quic_from_catalog_nickel_export_aspen2_shape_single_session() {
        const BASH_BASENAME: &str = "kwyi4bq5s2qgwbhz6cs4gjy57c2zdxws-bash-interactive-5.3p20";
        const CORPUS_OLD_BASENAME: &str = "00000000000000000000000000000000-arxiv-corpus";
        const CORPUS_NEW_BASENAME: &str = "n1rs30fr33hwds504bdsy3dn9qrwj942-arxiv-corpus";
        const VAULT_BASENAME: &str = "yp05za4z4rpj03k0dir3q6raqvn4pb1z-aspen-vault-0.1.0-834723235";
        const DELTA_BLOB_BYTES: usize = 512 * 1024;

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        let basis_dir = dir.path().join("basis");
        let output_dir = dir.path().join("out");
        fs::create_dir_all(&store_dir).expect("create store dir");
        fs::create_dir_all(&basis_dir).expect("create basis dir");

        // 1. bash: exact basename match in basis_dir -> Identical.
        let bash_bytes = deterministic_binary(128 * 1024, 0x4002_0000_0000_0001);
        let bash_hex = write_store_blob(&store_dir, &bash_bytes);
        fs::write(basis_dir.join(BASH_BASENAME), &bash_bytes).expect("write bash basis");

        // 2. arxiv-corpus: older basis in basis_dir with 1-byte mutation -> VerifiedDelta.
        let corpus_old_bytes = deterministic_binary(DELTA_BLOB_BYTES, 0x4002_0000_0000_0002);
        let mut corpus_new_bytes = corpus_old_bytes.clone();
        corpus_new_bytes[DELTA_BLOB_BYTES / 2] ^= 0x5A;
        let _ = write_store_blob(&store_dir, &corpus_old_bytes);
        let corpus_hex = write_store_blob(&store_dir, &corpus_new_bytes);
        fs::write(basis_dir.join(CORPUS_OLD_BASENAME), &corpus_old_bytes).expect("write corpus basis");

        // 3. aspen-vault: no basis -> FullBlob.
        let vault_bytes = deterministic_binary(64 * 1024, 0x4002_0000_0000_0003);
        let vault_hex = write_store_blob(&store_dir, &vault_bytes);

        // Exact OnixOS `nickel export` aspen2-catalog.lock JSON shape:
        // system = "x86_64-linux", outputs = ["out"], prefixed source_rev = "nixpkgs/<40-hex>" &
        // "onix-core/<40-hex>".
        let catalog_json = format!(
            r#"{{
  "schema_version": 1,
  "system": "x86_64-linux",
  "packages": {{
    "arxiv-corpus": {{
      "blake3": "{corpus_hex}",
      "nar_hash": "sha256-ZXqrRF3XGtyd6h2H5/pd9c0tC3GGvKJqrpY/xNMr3rQ=",
      "outputs": ["out"],
      "source_rev": "onix-core/c29db363788f4371c882624333bf990cb2eec69d",
      "store_path": "/nix/store/{CORPUS_NEW_BASENAME}",
      "system": "x86_64-linux"
    }},
    "aspen-vault": {{
      "blake3": "{vault_hex}",
      "nar_hash": "sha256-hos0l3/thjkNi3RRWTHPvDZFarDz61z3KwxhBmcVDck=",
      "outputs": ["out", "bin"],
      "source_rev": "834723235d09493f91980fbf51747d6975b34f9f",
      "store_path": "/nix/store/{VAULT_BASENAME}",
      "system": "X86_64Linux"
    }},
    "bash": {{
      "blake3": "{bash_hex}",
      "nar_hash": "sha256-zNlMeOlxfvKTdd2JWQbXPXDxCFUaBEVLh2jkOQoUfTk=",
      "outputs": ["out"],
      "source_rev": "nixpkgs/2fbfb1d73d239d2402a8fe03963e37aab15abe8b",
      "store_path": "/nix/store/{BASH_BASENAME}",
      "system": "x86_64-linux"
    }}
  }}
}}"#
        );
        let catalog_path = dir.path().join("aspen2-catalog.lock.json");
        fs::write(&catalog_path, catalog_json).expect("write nickel-exported aspen2 catalog JSON");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC delta server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        let sync_report = execute_sync(&StoreDeltaSyncConfig {
            addr,
            manifest: None,
            from_catalog: Some(catalog_path),
            output_dir: Some(output_dir.clone()),
            basis_dir: Some(basis_dir),
            basis_from_store: false,
            system: Some("x86_64-linux".to_string()),
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: DEFAULT_SYNC_CONCURRENCY,
            import_store: false,
        })
        .await
        .expect("Ed25519 QUIC --from-catalog sync on Nickel-exported aspen2 JSON must succeed");

        let serve_report = server_task
            .await
            .expect("join QUIC serve task")
            .expect("serve_on_quic_server must exit cleanly after 3 streams");

        assert_eq!(sync_report.action, "sync");
        assert_eq!(sync_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(sync_report.endpoint_id.as_deref(), Some(endpoint_id_hex.as_str()));
        assert_eq!(sync_report.alpn.as_deref(), Some(IROH_DELTA_ALPN));
        assert_eq!(sync_report.catalog_system.as_deref(), Some("x86_64-linux"));
        assert_eq!(sync_report.catalog_packages_selected, Some(3));
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 3);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(sync_report.total_objects, 3);
        assert_eq!(sync_report.identical_count, 1);
        assert_eq!(sync_report.delta_count, 1);
        assert_eq!(sync_report.full_count, 1);

        assert_eq!(fs::read(output_dir.join(BASH_BASENAME)).expect("read bash"), bash_bytes);
        assert_eq!(fs::read(output_dir.join(CORPUS_NEW_BASENAME)).expect("read arxiv-corpus"), corpus_new_bytes);
        assert_eq!(fs::read(output_dir.join(VAULT_BASENAME)).expect("read aspen-vault"), vault_bytes);

        // Fail-closed negative check BEFORE dialing: malformed prefixed source_rev and traversal outputs
        // rejected.
        for (label, bad_field) in [
            ("bad_source_rev", r#""source_rev": "nixpkgs/NOTHEX", "outputs": ["out"]"#),
            (
                "bad_outputs",
                r#""source_rev": "nixpkgs/2fbfb1d73d239d2402a8fe03963e37aab15abe8b", "outputs": ["../escape"]"#,
            ),
            (
                "unknown_field",
                r#""source_rev": "nixpkgs/2fbfb1d73d239d2402a8fe03963e37aab15abe8b", "outputs": ["out"], "bogus": 1"#,
            ),
        ] {
            let bad_path = dir.path().join(format!("{label}.json"));
            let bad_json = format!(
                r#"{{
  "schema_version": 1,
  "system": "x86_64-linux",
  "packages": {{
    "bash": {{
      "store_path": "/nix/store/{BASH_BASENAME}",
      "blake3": "{bash_hex}",
      "system": "x86_64-linux",
      {bad_field}
    }}
  }}
}}"#
            );
            fs::write(&bad_path, bad_json).expect("write negative catalog fixture");
            let err = execute_sync(&StoreDeltaSyncConfig {
                addr: "127.0.0.1:1".to_string(),
                manifest: None,
                from_catalog: Some(bad_path),
                output_dir: Some(dir.path().join(format!("out-{label}"))),
                basis_dir: None,
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint_id_hex.clone()),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: DEFAULT_SYNC_CONCURRENCY,
                import_store: false,
            })
            .await
            .expect_err("malformed Nickel-exported catalog must fail closed before dialing");
            assert!(
                err.to_string().contains("parsing sync catalog JSON"),
                "expected catalog parse/validation error for {label}, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn store_delta_quic_pipelined_batch_sync_concurrency_4_six_objects_deterministic_order() {
        const ONE_MIB_BYTES: usize = 1024 * 1024;

        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&store_dir).expect("create store dir");
        fs::create_dir_all(&out_dir).expect("create out dir");

        // 2x VerifiedDelta (1 MiB each, 1-byte mutation)
        let delta1_base = deterministic_binary(ONE_MIB_BYTES, 0x4101_0000_0000_0001);
        let mut delta1_target = delta1_base.clone();
        delta1_target[ONE_MIB_BYTES / 3] ^= 0x01;
        let _ = write_store_blob(&store_dir, &delta1_base);
        let delta1_hex = write_store_blob(&store_dir, &delta1_target);
        let delta1_basis_path = dir.path().join("delta1_basis.bin");
        fs::write(&delta1_basis_path, &delta1_base).expect("write delta1 basis");
        let delta1_out = out_dir.join("00-delta1.bin");

        let delta2_base = deterministic_binary(ONE_MIB_BYTES, 0x4101_0000_0000_0002);
        let mut delta2_target = delta2_base.clone();
        delta2_target[(2 * ONE_MIB_BYTES) / 3] ^= 0x80;
        let _ = write_store_blob(&store_dir, &delta2_base);
        let delta2_hex = write_store_blob(&store_dir, &delta2_target);
        let delta2_basis_path = dir.path().join("delta2_basis.bin");
        fs::write(&delta2_basis_path, &delta2_base).expect("write delta2 basis");
        let delta2_out = out_dir.join("03-delta2.bin");

        // 2x Identical (exact local basis)
        let ident1_bytes = deterministic_binary(128 * 1024, 0x4101_0000_0000_0003);
        let ident1_hex = write_store_blob(&store_dir, &ident1_bytes);
        let ident1_basis_path = dir.path().join("ident1_basis.bin");
        fs::write(&ident1_basis_path, &ident1_bytes).expect("write ident1 basis");
        let ident1_out = out_dir.join("01-ident1.bin");

        let ident2_bytes = deterministic_binary(256 * 1024, 0x4101_0000_0000_0004);
        let ident2_hex = write_store_blob(&store_dir, &ident2_bytes);
        let ident2_basis_path = dir.path().join("ident2_basis.bin");
        fs::write(&ident2_basis_path, &ident2_bytes).expect("write ident2 basis");
        let ident2_out = out_dir.join("05-ident2.bin");

        // 2x FullBlob (no local basis)
        let full1_bytes = deterministic_binary(96 * 1024, 0x4101_0000_0000_0005);
        let full1_hex = write_store_blob(&store_dir, &full1_bytes);
        let full1_out = out_dir.join("02-full1.bin");

        let full2_bytes = deterministic_binary(64 * 1024, 0x4101_0000_0000_0006);
        let full2_hex = write_store_blob(&store_dir, &full2_bytes);
        let full2_out = out_dir.join("04-full2.bin");

        // Deliberately interleaved manifest order: [Delta1, Identical1, Full1, Delta2, Full2, Identical2]
        let manifest_entries = vec![
            StoreDeltaSyncManifestEntry {
                object_id: delta1_hex.clone(),
                basis: Some(delta1_basis_path),
                output: delta1_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: ident1_hex.clone(),
                basis: Some(ident1_basis_path),
                output: ident1_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: full1_hex.clone(),
                basis: None,
                output: full1_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: delta2_hex.clone(),
                basis: Some(delta2_basis_path),
                output: delta2_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: full2_hex.clone(),
                basis: None,
                output: full2_out.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: ident2_hex.clone(),
                basis: Some(ident2_basis_path),
                output: ident2_out.clone(),
            },
        ];
        let manifest_path = dir.path().join("pipelined-6-manifest.json");
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest_entries).expect("encode manifest"))
            .expect("write pipelined manifest");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC delta server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();

        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(6),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &serve_cfg).await });

        let sync_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            &addr,
            "--endpoint-id",
            &endpoint_id_hex,
            "--manifest",
            manifest_path.to_str().expect("utf8 manifest"),
            "--concurrency",
            "4",
            "--json",
        ]);
        assert!(sync_args.json);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            addr: parsed_addr,
                            manifest: parsed_manifest,
                            from_catalog,
                            output_dir,
                            basis_dir,
                            basis_from_store,
                            system,
                            packages,
                            transport,
                            endpoint_id,
                            max_payload_bytes,
                            min_savings_bps,
                            concurrency,
                            import_store,
                        },
                },
        } = sync_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert_eq!(concurrency, 4);
        assert_eq!(transport, StoreDeltaTransport::Quic);

        let sync_report = execute_sync(&StoreDeltaSyncConfig {
            addr: parsed_addr,
            manifest: parsed_manifest,
            from_catalog,
            output_dir,
            basis_dir,
            basis_from_store,
            system,
            packages,
            transport,
            endpoint_id,
            max_payload_bytes,
            min_savings_bps,
            concurrency,
            import_store,
        })
        .await
        .expect("pipelined QUIC batch sync (--concurrency 4) across 6 objects must succeed");

        let serve_report = server_task
            .await
            .expect("join QUIC serve task")
            .expect("serve_on_quic_server must exit cleanly after 6 concurrent streams");

        let d1_framed_pct =
            (sync_report.items[0].framed_wire_bytes as f64 / sync_report.items[0].raw_bytes as f64) * 100.0;
        let d2_framed_pct =
            (sync_report.items[3].framed_wire_bytes as f64 / sync_report.items[3].raw_bytes as f64) * 100.0;
        println!(
            "QUIC pipelined batch sync (concurrency=4, 6 objects): handshake_count={} server_accepted_conns={} served_requests={} total_objects={} identical={} delta={} full={} raw_bytes_total={} wire_bytes_total={} framed_wire_bytes_total={} wire_ratio={:.6} bytes_saved={} delta1_framed={} ({:.2}%) delta2_framed={} ({:.2}%)",
            sync_report.handshake_count,
            serve_report.accepted_connections,
            serve_report.served_requests,
            sync_report.total_objects,
            sync_report.identical_count,
            sync_report.delta_count,
            sync_report.full_count,
            sync_report.raw_bytes_total,
            sync_report.wire_bytes_total,
            sync_report.framed_wire_bytes_total,
            sync_report.wire_ratio,
            sync_report.bytes_saved,
            sync_report.items[0].framed_wire_bytes,
            d1_framed_pct,
            sync_report.items[3].framed_wire_bytes,
            d2_framed_pct,
        );

        assert_eq!(sync_report.action, "sync");
        assert_eq!(sync_report.transport, StoreDeltaTransport::Quic);
        assert_eq!(sync_report.concurrency, 4);
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 6);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(sync_report.total_objects, 6);
        assert_eq!(sync_report.identical_count, 2);
        assert_eq!(sync_report.delta_count, 2);
        assert_eq!(sync_report.full_count, 2);
        assert_eq!(sync_report.items.len(), 6);

        // Verify EXACT deterministic input order & bit-identical outputs for all 6 objects.
        let expected_items: [(&str, PeerDeltaTransferMode, &Path, &[u8]); 6] = [
            (&delta1_hex, PeerDeltaTransferMode::VerifiedDelta, &delta1_out, &delta1_target),
            (&ident1_hex, PeerDeltaTransferMode::Identical, &ident1_out, &ident1_bytes),
            (&full1_hex, PeerDeltaTransferMode::FullBlob, &full1_out, &full1_bytes),
            (&delta2_hex, PeerDeltaTransferMode::VerifiedDelta, &delta2_out, &delta2_target),
            (&full2_hex, PeerDeltaTransferMode::FullBlob, &full2_out, &full2_bytes),
            (&ident2_hex, PeerDeltaTransferMode::Identical, &ident2_out, &ident2_bytes),
        ];
        for (idx, (expected_hex, expected_mode, expected_path, expected_bytes)) in expected_items.iter().enumerate() {
            let item = &sync_report.items[idx];
            assert_eq!(item.object_id, *expected_hex, "deterministic order mismatch at index {idx}");
            assert_eq!(item.blake3, *expected_hex, "blake3 mismatch at index {idx}");
            assert_eq!(item.mode, *expected_mode, "mode mismatch at index {idx}");
            assert_eq!(item.output, expected_path.display().to_string(), "output mismatch at index {idx}");
            assert_eq!(item.raw_bytes, expected_bytes.len() as u64);
            assert!(item.is_verified);
            assert_eq!(fs::read(expected_path).expect("read synced output"), *expected_bytes);
        }

        // Verify both 1 MiB 1-byte-edit deltas stay strictly < 2.5% framed wire ratio!
        for delta_idx in [0usize, 3usize] {
            let item = &sync_report.items[delta_idx];
            assert!(
                item.framed_wire_bytes * 1_000 < item.raw_bytes * 25,
                "expected < 2.5% framed wire ratio for 1 MiB delta at index {delta_idx}, got {} / {}",
                item.framed_wire_bytes,
                item.raw_bytes,
            );
        }

        let json_text = render_sync_report(&sync_report, true).expect("render pipelined sync JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&json_text).expect("valid pipelined sync JSON");
        assert_eq!(parsed_json["concurrency"], 4);
        assert_eq!(parsed_json["handshake_count"], 1);
        assert_eq!(parsed_json["total_objects"], 6);

        let human_text = render_sync_report(&sync_report, false).expect("render pipelined sync human");
        assert!(human_text.contains("concurrency=4"));
        assert!(human_text.contains("handshake_count=1 total_objects=6 identical=2 delta=2 full=2"));
    }

    #[tokio::test]
    async fn store_delta_sync_concurrency_bounds_fail_closed_before_dialing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dummy_endpoint_id = encode_digest_hex(blake3::hash(b"concurrency-bounds-endpoint").as_bytes());
        let dummy_obj = encode_digest_hex(blake3::hash(b"concurrency-bounds-object").as_bytes());
        let never_written = dir.path().join("never_written.bin");
        let manifest_path = dir.path().join("bounds-manifest.json");
        let manifest = vec![StoreDeltaSyncManifestEntry {
            object_id: dummy_obj,
            basis: None,
            output: never_written.clone(),
        }];
        fs::write(&manifest_path, serde_json::to_vec(&manifest).expect("encode manifest")).expect("write manifest");

        // 1. --concurrency 0 rejected BEFORE dialing.
        let zero_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: Some(manifest_path.clone()),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 0,
            import_store: false,
        })
        .await
        .expect_err("--concurrency 0 must fail closed before dialing");
        assert!(
            zero_err.to_string().contains("--concurrency") && zero_err.to_string().contains("1..=8"),
            "unexpected --concurrency 0 error: {zero_err}"
        );
        assert!(!never_written.exists());

        // 2. --concurrency 9 (> MAX_SYNC_CONCURRENCY) rejected BEFORE dialing.
        let high_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: Some(manifest_path.clone()),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(dummy_endpoint_id.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: MAX_SYNC_CONCURRENCY + 1,
            import_store: false,
        })
        .await
        .expect_err("--concurrency 9 must fail closed before dialing");
        assert!(
            high_err.to_string().contains("--concurrency") && high_err.to_string().contains("1..=8"),
            "unexpected --concurrency 9 error: {high_err}"
        );
        assert!(!never_written.exists());

        // 3. --transport tcp with --concurrency > 1 rejected BEFORE dialing.
        let tcp_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:1".to_string(),
            manifest: Some(manifest_path.clone()),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 2,
            import_store: false,
        })
        .await
        .expect_err("--transport tcp with --concurrency 2 must fail closed before dialing");
        assert!(tcp_err.to_string().contains("--transport quic"), "unexpected TCP concurrency error: {tcp_err}");
        assert!(!never_written.exists());

        // 4. Clap defaults --concurrency to 1 and accepts 8.
        let manifest_str = manifest_path.to_str().expect("utf8 manifest");
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:1",
            "--endpoint-id",
            &dummy_endpoint_id,
            "--manifest",
            manifest_str,
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            concurrency: default_c, ..
                        },
                },
        } = default_args.command
        else {
            panic!("expected StoreDeltaAction::Sync");
        };
        assert_eq!(default_c, 1);

        let max_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:1",
            "--endpoint-id",
            &dummy_endpoint_id,
            "--manifest",
            manifest_str,
            "--concurrency",
            "8",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action: StoreDeltaAction::Sync { concurrency: max_c, .. },
                },
        } = max_args.command
        else {
            panic!("expected StoreDeltaAction::Sync");
        };
        assert_eq!(max_c, 8);
    }

    #[tokio::test]
    async fn store_delta_quic_pipelined_batch_sync_concurrency_4_tampered_object_fails_closed() {
        use crunch_delta::store_transfer::encode_peer_delta_frame_bytes;
        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).expect("create out dir");

        // Build 6 objects; object index 2 (1-bit tampered VerifiedDelta) will be sabotaged mid-batch.
        let obj0_bytes = deterministic_binary(64 * 1024, 0x4103_0000_0000_0001);
        let obj1_bytes = deterministic_binary(64 * 1024, 0x4103_0000_0000_0002);
        let obj2_base = deterministic_binary(256 * 1024, 0x4103_0000_0000_0003);
        let mut obj2_target = obj2_base.clone();
        obj2_target[128 * 1024] ^= 0x55;
        let obj3_bytes = deterministic_binary(64 * 1024, 0x4103_0000_0000_0004);
        let obj4_bytes = deterministic_binary(64 * 1024, 0x4103_0000_0000_0005);
        let obj5_bytes = deterministic_binary(64 * 1024, 0x4103_0000_0000_0006);

        let obj0_digest = *blake3::hash(&obj0_bytes).as_bytes();
        let obj1_digest = *blake3::hash(&obj1_bytes).as_bytes();
        let obj2_digest = *blake3::hash(&obj2_target).as_bytes();
        let obj3_digest = *blake3::hash(&obj3_bytes).as_bytes();
        let obj4_digest = *blake3::hash(&obj4_bytes).as_bytes();
        let obj5_digest = *blake3::hash(&obj5_bytes).as_bytes();

        let obj2_basis_path = dir.path().join("obj2_basis.bin");
        fs::write(&obj2_basis_path, &obj2_base).expect("write obj2 basis");

        let out_paths: Vec<PathBuf> = (0..6).map(|idx| out_dir.join(format!("obj{idx}.bin"))).collect();
        let expected_blobs: Vec<([u8; 32], Vec<u8>)> = vec![
            (obj0_digest, obj0_bytes.clone()),
            (obj1_digest, obj1_bytes.clone()),
            (obj2_digest, obj2_target.clone()),
            (obj3_digest, obj3_bytes.clone()),
            (obj4_digest, obj4_bytes.clone()),
            (obj5_digest, obj5_bytes.clone()),
        ];

        let entries = vec![
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj0_digest),
                basis: None,
                output: out_paths[0].clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj1_digest),
                basis: None,
                output: out_paths[1].clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj2_digest),
                basis: Some(obj2_basis_path),
                output: out_paths[2].clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj3_digest),
                basis: None,
                output: out_paths[3].clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj4_digest),
                basis: None,
                output: out_paths[4].clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: encode_digest_hex(&obj5_digest),
                basis: None,
                output: out_paths[5].clone(),
            },
        ];
        let manifest_path = dir.path().join("concurrent-tamper-manifest.json");
        fs::write(&manifest_path, serde_json::to_vec(&entries).expect("encode tamper manifest"))
            .expect("write tamper manifest");

        let mut blob_map: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
        for (digest, bytes) in &expected_blobs {
            blob_map.insert(*digest, bytes.clone());
        }
        let blob_map = Arc::new(blob_map);
        let obj2_base_arc = Arc::new(obj2_base);

        let rogue_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind rogue QUIC server");
        let rogue_addr = rogue_server.local_addr().to_string();
        let rogue_id = rogue_server.endpoint_id_hex();

        let rogue_task = tokio::spawn(async move {
            let conn = rogue_server.accept_connection().await.expect("accept opt").expect("accept conn");
            let mut workers: JoinSet<()> = JoinSet::new();
            while let Ok(Some(mut stream)) = conn.accept_bi().await {
                let blobs = Arc::clone(&blob_map);
                let base2 = Arc::clone(&obj2_base_arc);
                workers.spawn(async move {
                    let Ok(req) = read_peer_delta_request(&mut stream).await else {
                        return;
                    };
                    let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
                    let Some(target_bytes) = blobs.get(&req.target_digest) else {
                        return;
                    };
                    if req.target_digest == obj2_digest {
                        // Tamper 1 bit in the VerifiedDelta MPD1 wire frame for object 2!
                        let frame = negotiator
                            .serve_bytes(&req, target_bytes, Some(base2.as_slice()))
                            .expect("serve tampered delta");
                        assert!(matches!(frame, PeerDeltaWireFrame::VerifiedDelta(_)));
                        let mut wire = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes)
                            .expect("encode tampered frame");
                        let last = wire.len() - 1;
                        wire[last] ^= 0x01;
                        let _ = stream.write_all(&wire).await;
                        let _ = stream.flush().await;
                        let _ = stream.finish_send();
                    } else {
                        let frame = negotiator.serve_bytes(&req, target_bytes, None).expect("serve honest blob");
                        let _ = write_peer_delta_frame(&mut stream, &frame, req.max_payload_bytes).await;
                        let _ = stream.finish_send();
                    }
                });
            }
            while workers.join_next().await.is_some() {}
            rogue_server.close().await;
        });

        let tamper_err = execute_sync(&StoreDeltaSyncConfig {
            addr: rogue_addr,
            manifest: Some(manifest_path),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(rogue_id),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 4,
            import_store: false,
        })
        .await
        .expect_err("concurrent --concurrency 4 batch sync with 1 tampered object must fail closed");

        rogue_task.await.expect("join rogue server task");
        assert!(
            tamper_err.to_string().contains("digest verification"),
            "expected digest verification error on concurrent tamper, got: {tamper_err}"
        );

        // Tampered object 2 MUST NOT exist on disk!
        assert!(!out_paths[2].exists(), "tampered object 2 output MUST NOT be written");

        // Any sibling object that completed before abort MUST be 100% genuine & verified (ZERO
        // tampered bytes anywhere), and zero stray temp files may remain in out_dir.
        for (idx, (_digest, genuine_bytes)) in expected_blobs.iter().enumerate() {
            if out_paths[idx].exists() {
                assert_ne!(idx, 2, "tampered index 2 must never exist");
                assert_eq!(
                    fs::read(&out_paths[idx]).expect("read surviving verified output"),
                    *genuine_bytes,
                    "surviving output at index {idx} must be 100% verified genuine bytes"
                );
            }
        }
        for entry in fs::read_dir(&out_dir).expect("read out_dir") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            assert!(
                name_str.starts_with("obj") && name_str.ends_with(".bin"),
                "unexpected stray temp or unknown file left in out_dir: {name_str}"
            );
        }
    }

    async fn build_real_catalog_nar_bytes(files: &[(&str, &[u8], bool)]) -> (Vec<u8>, [u8; 32], String, String) {
        use sha2::Digest as _;
        use snix_castore::Directory;
        use snix_castore::Node;
        use snix_castore::PathComponent;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        let scratch = tempfile::tempdir().expect("scratch nar builder tempdir");
        let builder_store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir: scratch.path().join("state"),
            output_dir: scratch.path().join("output"),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .expect("open scratch builder store");
        let blob_service = builder_store.blob_service();
        let dir_service = builder_store.directory_service();

        let mut dir = Directory::new();
        for (name, content, executable) in files {
            let mut writer = blob_service.open_write().await;
            writer.write_all(content).await.expect("write blob");
            let digest = writer.close().await.expect("close blob");
            dir.add(PathComponent::try_from(*name).expect("valid path component"), Node::File {
                digest,
                size: u64::try_from(content.len()).expect("len"),
                executable: *executable,
            })
            .expect("add directory entry");
        }
        let dir_size = dir.size();
        let dir_digest = dir_service.put(dir).await.expect("put directory");
        let root_node = Node::Directory {
            digest: dir_digest,
            size: dir_size,
        };

        let (mut reader, writer) = tokio::io::duplex(64 * 1024);
        let write_task =
            tokio::spawn(
                async move { snix_store::nar::write_nar(writer, &root_node, blob_service, dir_service).await },
            );
        let mut nar_bytes = Vec::new();
        reader.read_to_end(&mut nar_bytes).await.expect("read nar bytes");
        write_task.await.expect("join write_nar").expect("write_nar ok");

        let sha256_bytes: [u8; 32] = sha2::Sha256::digest(&nar_bytes).into();
        let nar_hash_sri = nix_compat::nixhash::NixHash::Sha256(sha256_bytes).to_sri_string();
        let blake3_hex = blake3::hash(&nar_bytes).to_hex().to_string();
        (nar_bytes, sha256_bytes, nar_hash_sri, blake3_hex)
    }

    #[test]
    fn store_delta_sync_import_store_cli_parsing_accepts_catalog_and_rejects_manifest() {
        let dummy_endpoint_id = "ab".repeat(32);

        // 1. Default without --import-store has import_store == false.
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &dummy_endpoint_id,
            "--from-catalog",
            "/tmp/catalog.json",
            "--output-dir",
            "/tmp/nars",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            import_store: default_flag,
                            ..
                        },
                },
        } = default_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert!(!default_flag);

        // 2. --import-store accepted with --from-catalog.
        let enabled_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &dummy_endpoint_id,
            "--from-catalog",
            "/tmp/catalog.json",
            "--output-dir",
            "/tmp/nars",
            "--import-store",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            import_store: enabled_flag,
                            ..
                        },
                },
        } = enabled_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert!(enabled_flag);

        // 3. --import-store rejected with --manifest.
        let conflict_err = try_parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &dummy_endpoint_id,
            "--manifest",
            "/tmp/manifest.json",
            "--import-store",
        ])
        .expect_err("--import-store must conflict with --manifest");
        assert_eq!(conflict_err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[tokio::test]
    async fn store_delta_quic_catalog_sync_import_store_end_to_end_and_idempotent_repeat() {
        use nix_compat::store_path::StorePath;

        let dir = tempfile::tempdir().expect("tempdir");
        let peer_store_dir = dir.path().join("peer-blobs");
        let sync_output_dir = dir.path().join("synced-nars");
        let local_state_dir = dir.path().join("mantle-state");
        let local_store_output_dir = dir.path().join("mantle-store");
        fs::create_dir_all(&peer_store_dir).expect("create peer store dir");
        fs::create_dir_all(&sync_output_dir).expect("create sync output dir");
        fs::create_dir_all(&local_state_dir).expect("create local state dir");
        fs::create_dir_all(&local_store_output_dir).expect("create local store output dir");

        let lib_sp = StorePath::<String>::from_name_and_digest_fixed("delta-lib-1.0", [0x61; 20]).expect("lib sp");
        let app_sp = StorePath::<String>::from_name_and_digest_fixed("delta-app-1.0", [0x62; 20]).expect("app sp");
        let lib_logical = lib_sp.to_absolute_path();
        let app_logical = app_sp.to_absolute_path();

        let (lib_nar, lib_sha256, lib_sri, lib_b3) =
            build_real_catalog_nar_bytes(&[("lib.dat", b"library-content-v1\n", false)]).await;
        let app_script = format!("#!/bin/sh\ncat {lib_logical}/lib.dat\n# self={app_logical}\n");
        let (app_nar, app_sha256, app_sri, app_b3) =
            build_real_catalog_nar_bytes(&[("run", app_script.as_bytes(), true)]).await;

        fs::write(peer_store_dir.join(&lib_b3), &lib_nar).expect("write peer lib nar");
        fs::write(peer_store_dir.join(&app_b3), &app_nar).expect("write peer app nar");

        let mut packages = BTreeMap::new();
        packages.insert("lib".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: lib_logical.clone(),
            blake3: test_blake3(&lib_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(lib_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("app".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: app_logical.clone(),
            blake3: test_blake3(&app_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(app_sri.clone()),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        let import_target = StoreImportTarget {
            output_dir: local_store_output_dir.clone(),
            state_dir: local_state_dir.clone(),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        // Run 1: single QUIC session syncs both NARs, then opens StoreHandle ONCE to import + materialize.
        let quic_server1 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server 1");
        let addr1 = quic_server1.local_addr().to_string();
        let endpoint1 = quic_server1.endpoint_id_hex();
        let serve_cfg1 = StoreDeltaServeConfig {
            listen: addr1.clone(),
            store_dir: Some(peer_store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task1 = tokio::spawn(async move { serve_on_quic_server(quic_server1, &serve_cfg1).await });

        let report1 = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: addr1,
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(sync_output_dir.clone()),
                basis_dir: None,
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint1),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            },
            Some(&import_target),
        )
        .await
        .expect("QUIC catalog sync with --import-store must succeed");
        let serve1 = server_task1.await.expect("join server 1").expect("server 1 ok");
        assert_eq!(serve1.accepted_connections, 1);
        assert_eq!(serve1.served_requests, 2);
        assert_eq!(report1.handshake_count, 1);
        assert_eq!(report1.total_objects, 2);

        let import1 = report1.store_import.as_ref().expect("store_import report must be present");
        assert_eq!(import1.imported_count, 2);
        assert_eq!(import1.skipped_already_present_count, 0);
        assert_eq!(import1.total_nar_bytes, u64::try_from(lib_nar.len() + app_nar.len()).expect("len"));
        let mut expected_paths = vec![lib_logical.clone(), app_logical.clone()];
        expected_paths.sort();
        assert_eq!(import1.imported_store_paths, expected_paths);

        // Verify JSON includes store_import and human rendering includes the concise store_import line.
        let json_rendered = render_sync_report(&report1, true).expect("render JSON");
        let parsed_json: serde_json::Value = serde_json::from_str(&json_rendered).expect("parse JSON");
        assert_eq!(parsed_json["store_import"]["imported_count"], 2);
        let human_rendered = render_sync_report(&report1, false).expect("render human");
        assert!(human_rendered.contains("store_import imported_count=2 skipped_already_present_count=0"));

        // Verify PathInfo persisted in redb with verified SHA-256, size, and scanned references.
        let verify_store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir: local_state_dir.clone(),
            output_dir: local_store_output_dir.clone(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .expect("re-open local Mantle store");
        let lib_pi = verify_store
            .pathinfo_service()
            .get(*lib_sp.digest())
            .await
            .expect("get lib PathInfo")
            .expect("lib PathInfo must exist in redb");
        assert_eq!(lib_pi.nar_sha256, lib_sha256);
        assert_eq!(lib_pi.nar_size, u64::try_from(lib_nar.len()).expect("len"));
        assert!(lib_pi.references.is_empty());

        let app_pi = verify_store
            .pathinfo_service()
            .get(*app_sp.digest())
            .await
            .expect("get app PathInfo")
            .expect("app PathInfo must exist in redb");
        assert_eq!(app_pi.nar_sha256, app_sha256);
        assert_eq!(app_pi.nar_size, u64::try_from(app_nar.len()).expect("len"));
        let app_refs: Vec<String> = app_pi.references.iter().map(ToString::to_string).collect();
        let mut expected_app_refs = vec![lib_sp.to_string(), app_sp.to_string()];
        expected_app_refs.sort();
        assert_eq!(app_refs, expected_app_refs);
        drop(verify_store);

        // Verify materialized files on disk under <local_store_output_dir>/<store_basename>.
        assert_eq!(
            fs::read(local_store_output_dir.join(lib_sp.to_string()).join("lib.dat")).expect("read lib.dat"),
            b"library-content-v1\n"
        );
        assert_eq!(
            fs::read(local_store_output_dir.join(app_sp.to_string()).join("run")).expect("read run"),
            app_script.as_bytes()
        );

        // Run 2: repeat sync with --import-store must skip already-present store paths!
        let quic_server2 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server 2");
        let addr2 = quic_server2.local_addr().to_string();
        let endpoint2 = quic_server2.endpoint_id_hex();
        let serve_cfg2 = StoreDeltaServeConfig {
            listen: addr2.clone(),
            store_dir: Some(peer_store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task2 = tokio::spawn(async move { serve_on_quic_server(quic_server2, &serve_cfg2).await });

        let report2 = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: addr2,
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(sync_output_dir.clone()),
                basis_dir: Some(sync_output_dir.clone()),
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint2),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            },
            Some(&import_target),
        )
        .await
        .expect("second QUIC catalog sync with --import-store must succeed");
        let _serve2 = server_task2.await.expect("join server 2").expect("server 2 ok");
        assert_eq!(report2.identical_count, 2);
        let import2 = report2.store_import.as_ref().expect("store_import report on repeat");
        assert_eq!(import2.imported_count, 0);
        assert_eq!(import2.skipped_already_present_count, 2);
        assert_eq!(import2.total_nar_bytes, 0);
        assert!(import2.imported_store_paths.is_empty());

        // Run 3: without --import-store, `store_import` MUST be omitted from JSON (backwards-compat).
        let quic_server3 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server 3");
        let addr3 = quic_server3.local_addr().to_string();
        let endpoint3 = quic_server3.endpoint_id_hex();
        let serve_cfg3 = StoreDeltaServeConfig {
            listen: addr3.clone(),
            store_dir: Some(peer_store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task3 = tokio::spawn(async move { serve_on_quic_server(quic_server3, &serve_cfg3).await });
        let report3 = execute_sync(&StoreDeltaSyncConfig {
            addr: addr3,
            manifest: None,
            from_catalog: Some(catalog_path),
            output_dir: Some(sync_output_dir.clone()),
            basis_dir: Some(sync_output_dir),
            basis_from_store: false,
            system: Some("x86_64-linux".to_string()),
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint3),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 1,
            import_store: false,
        })
        .await
        .expect("sync without --import-store must succeed");
        let _serve3 = server_task3.await.expect("join server 3").expect("server 3 ok");
        assert!(report3.store_import.is_none());
        let json3 = render_sync_report(&report3, true).expect("render JSON 3");
        let parsed_json3: serde_json::Value = serde_json::from_str(&json3).expect("parse JSON 3");
        assert!(parsed_json3.get("store_import").is_none());
    }

    #[tokio::test]
    async fn store_delta_quic_catalog_sync_import_store_fails_closed_on_wrong_nar_hash_and_corrupt_nar() {
        use nix_compat::store_path::StorePath;

        let dir = tempfile::tempdir().expect("tempdir");
        let peer_store_dir = dir.path().join("peer-blobs");
        let sync_output_dir = dir.path().join("synced-nars");
        let local_state_dir = dir.path().join("mantle-state");
        let local_store_output_dir = dir.path().join("mantle-store");
        fs::create_dir_all(&peer_store_dir).expect("create peer store dir");
        fs::create_dir_all(&sync_output_dir).expect("create sync output dir");
        fs::create_dir_all(&local_state_dir).expect("create local state dir");
        fs::create_dir_all(&local_store_output_dir).expect("create local store output dir");

        let pkg_sp = StorePath::<String>::from_name_and_digest_fixed("bad-nar-1.0", [0x77; 20]).expect("sp");
        let pkg_logical = pkg_sp.to_absolute_path();
        let (real_nar, _real_sha256, _real_sri, real_b3) =
            build_real_catalog_nar_bytes(&[("hello.txt", b"hello\n", false)]).await;
        let wrong_sri = nix_compat::nixhash::NixHash::Sha256([0xCC; 32]).to_sri_string();
        fs::write(peer_store_dir.join(&real_b3), &real_nar).expect("write real nar");

        let corrupt_bytes = b"not a valid nix archive header at all";
        let corrupt_b3 = blake3::hash(corrupt_bytes).to_hex().to_string();
        fs::write(peer_store_dir.join(&corrupt_b3), corrupt_bytes).expect("write corrupt nar");

        let import_target = StoreImportTarget {
            output_dir: local_store_output_dir.clone(),
            state_dir: local_state_dir.clone(),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        // Case 1: wrong catalog nar_hash SRI digest -> fails closed, nothing persisted in redb or store
        // output_dir.
        let mut wrong_sri_pkgs = BTreeMap::new();
        wrong_sri_pkgs.insert("pkg".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_logical.clone(),
            blake3: test_blake3(&real_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(wrong_sri),
            outputs: Vec::new(),
        });
        let wrong_sri_catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages: wrong_sri_pkgs,
        };
        let wrong_sri_catalog_path = dir.path().join("wrong-sri.catalog.json");
        fs::write(
            &wrong_sri_catalog_path,
            serde_json::to_vec_pretty(&wrong_sri_catalog).expect("encode wrong-sri catalog"),
        )
        .expect("write wrong-sri catalog");

        let quic_server1 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind server 1");
        let addr1 = quic_server1.local_addr().to_string();
        let endpoint1 = quic_server1.endpoint_id_hex();
        let serve_cfg1 = StoreDeltaServeConfig {
            listen: addr1.clone(),
            store_dir: Some(peer_store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task1 = tokio::spawn(async move { serve_on_quic_server(quic_server1, &serve_cfg1).await });

        let sri_err = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: addr1,
                manifest: None,
                from_catalog: Some(wrong_sri_catalog_path),
                output_dir: Some(sync_output_dir.clone()),
                basis_dir: None,
                basis_from_store: false,
                system: None,
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint1),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: true,
            },
            Some(&import_target),
        )
        .await
        .expect_err("wrong catalog nar_hash SRI must fail closed");
        let _ = server_task1.await.expect("join server 1");
        assert!(sri_err.to_string().contains("SHA-256 mismatch"), "unexpected error: {sri_err}");
        assert!(!local_store_output_dir.join(pkg_sp.to_string()).exists());

        // Case 2: corrupted non-NAR bytes (valid BLAKE3) -> fails closed, nothing persisted in redb or
        // store output_dir.
        let mut corrupt_pkgs = BTreeMap::new();
        corrupt_pkgs.insert("pkg".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_logical,
            blake3: test_blake3(&corrupt_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: None,
            outputs: Vec::new(),
        });
        let corrupt_catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages: corrupt_pkgs,
        };
        let corrupt_catalog_path = dir.path().join("corrupt.catalog.json");
        fs::write(&corrupt_catalog_path, serde_json::to_vec_pretty(&corrupt_catalog).expect("encode corrupt catalog"))
            .expect("write corrupt catalog");

        let quic_server2 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind server 2");
        let addr2 = quic_server2.local_addr().to_string();
        let endpoint2 = quic_server2.endpoint_id_hex();
        let serve_cfg2 = StoreDeltaServeConfig {
            listen: addr2.clone(),
            store_dir: Some(peer_store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task2 = tokio::spawn(async move { serve_on_quic_server(quic_server2, &serve_cfg2).await });

        let corrupt_err = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: addr2,
                manifest: None,
                from_catalog: Some(corrupt_catalog_path),
                output_dir: Some(sync_output_dir),
                basis_dir: None,
                basis_from_store: false,
                system: None,
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint2),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: true,
            },
            Some(&import_target),
        )
        .await
        .expect_err("corrupted non-NAR bytes must fail closed");
        let _ = server_task2.await.expect("join server 2");
        assert!(corrupt_err.to_string().contains("ingesting catalog NAR"), "unexpected error: {corrupt_err}");
        assert!(!local_store_output_dir.join(pkg_sp.to_string()).exists());

        // Confirm redb contains ZERO persisted PathInfo entries after both failures.
        let verify_store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir: local_state_dir,
            output_dir: local_store_output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .expect("open store for verification");
        assert!(verify_store.pathinfo_service().get(*pkg_sp.digest()).await.expect("get").is_none());
    }

    async fn populate_mantle_store_nars(
        target: &StoreImportTarget,
        staging_dir: &Path,
        entries: &[(&StorePath<String>, &[u8], &str, &str)],
    ) {
        fs::create_dir_all(staging_dir).expect("create staging dir");
        fs::create_dir_all(&target.state_dir).expect("create store state dir");
        fs::create_dir_all(&target.output_dir).expect("create store output dir");

        let mut import_items = Vec::with_capacity(entries.len());
        for (idx, (sp, nar_bytes, b3_hex, nar_sri)) in entries.iter().enumerate() {
            let nar_file = staging_dir.join(format!("seed-{idx}.nar"));
            fs::write(&nar_file, nar_bytes).expect("write seed nar");
            import_items.push(crunch_store::CatalogNarImportItem {
                store_path: sp.to_absolute_path_with_prefix(&target.store_dir),
                nar_file,
                expected_blake3_hex: (*b3_hex).to_string(),
                expected_nar_hash_sri: Some((*nar_sri).to_string()),
                candidate_store_paths: Vec::new(),
            });
        }

        let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: target.backend,
            state_dir: target.state_dir.clone(),
            output_dir: target.output_dir.clone(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: target.store_dir.clone(),
            base_state_dirs: target.base_state_dirs.clone(),
            source_admission: target.source_admission.clone(),
        })
        .await
        .expect("open Mantle store to seed NARs");
        let report = crunch_store::import_verified_catalog_nars(&store, &import_items)
            .await
            .expect("seed Mantle store with real catalog NARs");
        assert_eq!(report.imported_count, u64::try_from(entries.len()).expect("len"));
        drop(store);
        // Remove staging directory so zero pre-dumped NARs remain on disk!
        fs::remove_dir_all(staging_dir).expect("remove temporary staging dir");
    }

    #[tokio::test]
    async fn store_delta_serve_from_catalog_cli_parsing_and_validation_rules() {
        // 1. `serve --from-catalog` WITHOUT `--store-dir` is accepted (with optional `--system`).
        let catalog_only = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--from-catalog",
            "/tmp/aspen.catalog.json",
            "--system",
            "x86_64-linux",
            "--transport",
            "quic",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            store_dir,
                            from_catalog,
                            system,
                            transport,
                            ..
                        },
                },
        } = catalog_only.command
        else {
            panic!("expected StoreAction::Delta::Serve");
        };
        assert_eq!(store_dir, None);
        assert_eq!(from_catalog, Some(PathBuf::from("/tmp/aspen.catalog.json")));
        assert_eq!(system.as_deref(), Some("x86_64-linux"));
        assert_eq!(transport, StoreDeltaTransport::Quic);

        // 2. Hybrid `--store-dir` + `--from-catalog` is accepted.
        let hybrid = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            "/tmp/blob-cache",
            "--from-catalog",
            "/tmp/aspen.catalog.json",
            "--system",
            "X86_64Linux",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            store_dir: hybrid_store_dir,
                            from_catalog: hybrid_catalog,
                            system: hybrid_system,
                            ..
                        },
                },
        } = hybrid.command
        else {
            panic!("expected StoreAction::Delta::Serve");
        };
        assert_eq!(hybrid_store_dir, Some(PathBuf::from("/tmp/blob-cache")));
        assert_eq!(hybrid_catalog, Some(PathBuf::from("/tmp/aspen.catalog.json")));
        assert_eq!(hybrid_system.as_deref(), Some("X86_64Linux"));

        // 3. Neither `--store-dir` nor `--from-catalog` is rejected by clap.
        let neither_err = try_parse_cli(&["mantle", "store", "delta", "serve", "--listen", "127.0.0.1:0"])
            .expect_err("serve without --store-dir or --from-catalog must be rejected");
        assert_eq!(neither_err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        // 4. `--system` without `--from-catalog` is rejected by clap.
        let system_without_catalog_err = try_parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            "/tmp/blob-cache",
            "--system",
            "x86_64-linux",
        ])
        .expect_err("--system without --from-catalog must be rejected");
        assert_eq!(system_without_catalog_err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        // 5. Startup fail-closed check: duplicate conflicting blake3 entries mapping to different store
        //    paths must fail closed at index load time before opening store.
        let dir = tempfile::tempdir().expect("tempdir");
        let sp1 = StorePath::<String>::from_name_and_digest_fixed("dup-a-1.0", [0x11; 20]).expect("sp1");
        let sp2 = StorePath::<String>::from_name_and_digest_fixed("dup-b-1.0", [0x22; 20]).expect("sp2");
        let shared_b3 = "ab".repeat(32);
        let mut dup_pkgs = BTreeMap::new();
        dup_pkgs.insert(
            "a".to_string(),
            sample_catalog_entry(&sp1.to_absolute_path(), &shared_b3, CatalogSystem::X86_64Linux),
        );
        dup_pkgs.insert(
            "b".to_string(),
            sample_catalog_entry(&sp2.to_absolute_path(), &shared_b3, CatalogSystem::X86_64Linux),
        );
        let dup_catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages: dup_pkgs,
        };
        let dup_catalog_path = dir.path().join("dup.catalog.json");
        fs::write(&dup_catalog_path, serde_json::to_vec_pretty(&dup_catalog).expect("encode dup catalog"))
            .expect("write dup catalog");
        let dup_err = load_catalog_serve_index(&dup_catalog_path, Some(CatalogSystem::X86_64Linux), "/nix/store")
            .expect_err("duplicate conflicting blake3 mapping to different store paths must fail closed");
        assert!(dup_err.to_string().contains("conflicting duplicate blake3"), "unexpected error: {dup_err}");

        // 6. Calling execute_serve with --from-catalog and no StoreImportTarget fails closed.
        let no_target_err = execute_serve(&StoreDeltaServeConfig {
            listen: "127.0.0.1:0".to_string(),
            store_dir: None,
            from_catalog: Some(dup_catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        })
        .await
        .expect_err("execute_serve without store_target must fail closed for --from-catalog");
        assert!(
            no_target_err.to_string().contains("requires a local Mantle store target"),
            "unexpected error: {no_target_err}"
        );

        // 7. System mismatch fails closed at startup.
        let sys_err = load_catalog_serve_index(&dup_catalog_path, Some(CatalogSystem::Aarch64Linux), "/nix/store")
            .expect_err("mismatched --system must fail closed");
        assert!(sys_err.to_string().contains("system mismatch"), "unexpected error: {sys_err}");
    }

    #[tokio::test]
    async fn store_delta_quic_serve_from_catalog_live_store_to_store_roundtrip_all_three_modes() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Server Mantle store #1 (live source, ZERO pre-dumped .nar files on disk!).
        let server_target = StoreImportTarget {
            output_dir: dir.path().join("server-mantle-store"),
            state_dir: dir.path().join("server-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        // Client Mantle store #2 (fresh destination store populated by --import-store!).
        let client_target = StoreImportTarget {
            output_dir: dir.path().join("client-mantle-store"),
            state_dir: dir.path().join("client-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        let client_sync_dir = dir.path().join("client-synced-nars");
        let client_basis_dir = dir.path().join("client-basis");
        fs::create_dir_all(&client_sync_dir).expect("create client sync dir");
        fs::create_dir_all(&client_basis_dir).expect("create client basis dir");

        // Build 3 real catalog NARs + 1 previous-version basis NAR for pkgb (1-byte diff in 512 KiB).
        let pkga_sp = StorePath::<String>::from_name_and_digest_fixed("pkga-1.0", [0x81; 20]).expect("pkga sp");
        let pkgb_old_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-1.0", [0x82; 20]).expect("pkgb old sp");
        let pkgb_new_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-1.1", [0x83; 20]).expect("pkgb new sp");
        let pkgc_sp = StorePath::<String>::from_name_and_digest_fixed("pkgc-1.0", [0x84; 20]).expect("pkgc sp");

        let pkga_payload = deterministic_binary(128 * 1024, 0x4401_0000_0000_0001);
        let (pkga_nar, pkga_sha256, pkga_sri, pkga_b3) =
            build_real_catalog_nar_bytes(&[("pkga.bin", &pkga_payload, false)]).await;

        let pkgb_old_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x4401_0000_0000_0002);
        let mut pkgb_new_payload = pkgb_old_payload.clone();
        pkgb_new_payload[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;
        let (pkgb_old_nar, _pkgb_old_sha256, pkgb_old_sri, pkgb_old_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_old_payload, true)]).await;
        let (pkgb_new_nar, pkgb_new_sha256, pkgb_new_sri, pkgb_new_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_new_payload, true)]).await;

        let pkgc_payload = deterministic_binary(64 * 1024, 0x4401_0000_0000_0003);
        let (pkgc_nar, pkgc_sha256, pkgc_sri, pkgc_b3) =
            build_real_catalog_nar_bytes(&[("pkgc.bin", &pkgc_payload, false)]).await;

        // Populate server Mantle Store #1 (and delete temporary staging NARs afterwards).
        populate_mantle_store_nars(&server_target, &dir.path().join("seed-staging"), &[
            (&pkga_sp, &pkga_nar, &pkga_b3, &pkga_sri),
            (&pkgb_old_sp, &pkgb_old_nar, &pkgb_old_b3, &pkgb_old_sri),
            (&pkgb_new_sp, &pkgb_new_nar, &pkgb_new_b3, &pkgb_new_sri),
            (&pkgc_sp, &pkgc_nar, &pkgc_b3, &pkgc_sri),
        ])
        .await;

        // Client basis dir has exact pkga (Identical) and older pkgb-1.0 (VerifiedDelta), no pkgc
        // (FullBlob).
        fs::write(client_basis_dir.join(pkga_sp.to_string()), &pkga_nar).expect("write pkga basis");
        fs::write(client_basis_dir.join(pkgb_old_sp.to_string()), &pkgb_old_nar).expect("write pkgb old basis");

        // Write catalog.lock.json for the 3 target packages (using Nickel-style enum tag too!).
        let mut packages = BTreeMap::new();
        packages.insert("pkga".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkga_sp.to_absolute_path(),
            blake3: test_blake3(&pkga_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkga_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgb".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgb_new_sp.to_absolute_path(),
            blake3: test_blake3(&pkgb_new_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgb_new_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgc".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgc_sp.to_absolute_path(),
            blake3: test_blake3(&pkgc_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgc_sri.clone()),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("live-store-catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        // Start QUIC server backed ONLY by live Mantle Store #1 (--from-catalog, NO --store-dir!).
        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_target_clone = server_target.clone();
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &serve_cfg, Some(&server_target_clone)).await
        });

        // Client syncs all 3 packages over a single QUIC session (--concurrency 2) and imports into Store
        // #2!
        let sync_report = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr,
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(client_sync_dir),
                basis_dir: Some(client_basis_dir),
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint_id_hex),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            },
            Some(&client_target),
        )
        .await
        .expect("live Mantle-to-Mantle zero-pre-dump QUIC catalog sync must succeed");

        let serve_report = server_task
            .await
            .expect("join live store QUIC server")
            .expect("live store QUIC server must exit cleanly after 3 streams");

        // Verify all 3 modes (Identical + VerifiedDelta + FullBlob) over single QUIC session!
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(sync_report.total_objects, 3);
        assert_eq!(sync_report.identical_count, 1);
        assert_eq!(sync_report.delta_count, 1);
        assert_eq!(sync_report.full_count, 1);
        assert_eq!(sync_report.items[0].mode, PeerDeltaTransferMode::Identical);
        assert_eq!(sync_report.items[0].wire_bytes, 0);
        assert_eq!(sync_report.items[1].mode, PeerDeltaTransferMode::VerifiedDelta);
        assert!(
            sync_report.items[1].framed_wire_bytes * 100 < sync_report.items[1].raw_bytes * 3,
            "expected < 3% framed wire on 512 KiB live-store 1-byte delta, got {} / {}",
            sync_report.items[1].framed_wire_bytes,
            sync_report.items[1].raw_bytes,
        );
        assert_eq!(sync_report.items[2].mode, PeerDeltaTransferMode::FullBlob);

        // Verify server report telemetry (catalog_entries + store_backed_exports).
        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 3);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(serve_report.catalog_entries, Some(3));
        assert_eq!(serve_report.store_backed_exports, Some(4)); // 3 target NARs + 1 store-backed basis NAR (pkgb-1.0)
        assert_eq!(serve_report.store_dir, "/nix/store");

        let serve_json_text = render_serve_report(&serve_report, true).expect("render serve JSON");
        let serve_json: serde_json::Value = serde_json::from_str(&serve_json_text).expect("parse serve JSON");
        assert_eq!(serve_json["catalog_entries"], 3);
        assert_eq!(serve_json["store_backed_exports"], 4);
        let serve_human = render_serve_report(&serve_report, false).expect("render serve human");
        assert!(serve_human.contains("catalog_entries=3 store_backed_exports=4"), "{serve_human}");

        // Verify Store #2 has all 3 paths registered in redb AND materialized on disk!
        let import_report = sync_report.store_import.as_ref().expect("store_import present");
        assert_eq!(import_report.imported_count, 3);
        assert_eq!(import_report.skipped_already_present_count, 0);

        let verify_client_store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir: client_target.state_dir.clone(),
            output_dir: client_target.output_dir.clone(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .expect("re-open client Mantle Store #2");

        for (sp, expected_sha256, expected_nar, rel_file, expected_file_bytes) in [
            (&pkga_sp, pkga_sha256, pkga_nar.as_slice(), "pkga.bin", pkga_payload.as_slice()),
            (&pkgb_new_sp, pkgb_new_sha256, pkgb_new_nar.as_slice(), "pkgb.bin", pkgb_new_payload.as_slice()),
            (&pkgc_sp, pkgc_sha256, pkgc_nar.as_slice(), "pkgc.bin", pkgc_payload.as_slice()),
        ] {
            let pi = verify_client_store
                .pathinfo_service()
                .get(*sp.digest())
                .await
                .expect("get client PathInfo")
                .expect("client PathInfo must exist in redb");
            assert_eq!(pi.store_path, *sp);
            assert_eq!(pi.nar_sha256, expected_sha256);
            assert_eq!(pi.nar_size, u64::try_from(expected_nar.len()).expect("len"));
            assert_eq!(
                fs::read(client_target.output_dir.join(sp.to_string()).join(rel_file)).expect("read materialized"),
                expected_file_bytes,
            );
        }
        drop(verify_client_store);

        // Hybrid mode check: --store-dir cache checked first (read-only), live store fallback on miss.
        let hybrid_cache_dir = dir.path().join("hybrid-blob-cache");
        fs::create_dir_all(&hybrid_cache_dir).expect("create hybrid cache dir");
        fs::write(hybrid_cache_dir.join(&pkga_b3), &pkga_nar).expect("seed pkga in hybrid cache");

        let hybrid_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind hybrid QUIC server");
        let hybrid_addr = hybrid_server.local_addr().to_string();
        let hybrid_endpoint = hybrid_server.endpoint_id_hex();
        let hybrid_cfg = StoreDeltaServeConfig {
            listen: hybrid_addr.clone(),
            store_dir: Some(hybrid_cache_dir.clone()),
            from_catalog: Some(catalog_path),
            system: Some("X86_64Linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let hybrid_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(hybrid_server, &hybrid_cfg, Some(&server_target)).await
        });

        let out_hit = dir.path().join("hybrid-hit.nar");
        let out_miss = dir.path().join("hybrid-miss.nar");
        execute_pull(&StoreDeltaPullConfig {
            from: hybrid_addr.clone(),
            target_digest: pkga_b3,
            output: out_hit.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(hybrid_endpoint.clone()),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("hybrid cache hit pull must succeed");
        execute_pull(&StoreDeltaPullConfig {
            from: hybrid_addr,
            target_digest: pkgc_b3.clone(),
            output: out_miss.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(hybrid_endpoint),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("hybrid cache miss -> live store fallback pull must succeed");

        let hybrid_report = hybrid_task.await.expect("join hybrid server").expect("hybrid server ok");
        assert_eq!(hybrid_report.served_requests, 2);
        assert_eq!(hybrid_report.failed_requests, 0);
        assert_eq!(hybrid_report.catalog_entries, Some(3));
        assert_eq!(hybrid_report.store_backed_exports, Some(1)); // only pkgc exported from store!
        assert!(!hybrid_cache_dir.join(&pkgc_b3).exists(), "--store-dir cache must remain strictly read-only");
        assert_eq!(fs::read(&out_hit).expect("read hit"), pkga_nar);
        assert_eq!(fs::read(&out_miss).expect("read miss"), pkgc_nar);
    }

    #[tokio::test]
    async fn store_delta_quic_serve_from_catalog_fails_closed_on_unknown_digest_mismatch_and_oversized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server_target = StoreImportTarget {
            output_dir: dir.path().join("server-store"),
            state_dir: dir.path().join("server-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        let good_sp = StorePath::<String>::from_name_and_digest_fixed("good-pkg-1.0", [0x91; 20]).expect("good sp");
        let bad_b3_sp = StorePath::<String>::from_name_and_digest_fixed("bad-b3-1.0", [0x92; 20]).expect("bad b3 sp");
        let bad_sri_sp =
            StorePath::<String>::from_name_and_digest_fixed("bad-sri-1.0", [0x93; 20]).expect("bad sri sp");

        let (good_nar, _good_sha, good_sri, good_b3) =
            build_real_catalog_nar_bytes(&[("good.txt", b"authentic-store-bytes\n", false)]).await;
        let (bad_b3_nar, _bad_b3_sha, bad_b3_sri, bad_b3_real) =
            build_real_catalog_nar_bytes(&[("b3.txt", b"actual-nar-bytes-different-from-catalog\n", false)]).await;
        let (bad_sri_nar, _bad_sri_sha, bad_sri_real, bad_sri_b3) =
            build_real_catalog_nar_bytes(&[("sri.txt", b"actual-nar-bytes-wrong-sri\n", false)]).await;

        populate_mantle_store_nars(&server_target, &dir.path().join("seed-staging"), &[
            (&good_sp, &good_nar, &good_b3, &good_sri),
            (&bad_b3_sp, &bad_b3_nar, &bad_b3_real, &bad_b3_sri),
            (&bad_sri_sp, &bad_sri_nar, &bad_sri_b3, &bad_sri_real),
        ])
        .await;

        // Fabricate a catalog where:
        // - `good` matches real store NAR
        // - `wrong_b3` advertises a BLAKE3 that disagrees with `bad_b3_sp`'s actual store NAR
        // - `wrong_sri` advertises a SHA-256 SRI that disagrees with `bad_sri_sp`'s actual store NAR
        let claimed_wrong_b3 = blake3::hash(b"mismatched-catalog-blake3-claim").to_hex().to_string();
        assert_ne!(claimed_wrong_b3, bad_b3_real);
        let claimed_wrong_sri = NixHash::Sha256([0xEE; 32]).to_sri_string();
        let unknown_digest = blake3::hash(b"completely-unknown-digest-not-in-catalog").to_hex().to_string();

        let mut packages = BTreeMap::new();
        packages.insert("good".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: good_sp.to_absolute_path(),
            blake3: test_blake3(&good_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(good_sri),
            outputs: Vec::new(),
        });
        packages.insert("wrong_b3".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: bad_b3_sp.to_absolute_path(),
            blake3: test_blake3(&claimed_wrong_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(bad_b3_sri),
            outputs: Vec::new(),
        });
        packages.insert("wrong_sri".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: bad_sri_sp.to_absolute_path(),
            blake3: test_blake3(&bad_sri_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(claimed_wrong_sri),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("fail-closed-serve.catalog.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(4),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_target_clone = server_target.clone();
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &serve_cfg, Some(&server_target_clone)).await
        });

        // 1. Unknown BLAKE3 digest fails closed without crashing the server.
        let out_unknown = dir.path().join("never_unknown.nar");
        execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: unknown_digest,
            output: out_unknown.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex.clone()),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("unknown BLAKE3 digest must be rejected fail-closed");
        assert!(!out_unknown.exists());

        // 2. Catalog blake3 mismatch against actual store NAR bytes fails closed without serving.
        let out_bad_b3 = dir.path().join("never_bad_b3.nar");
        execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: claimed_wrong_b3,
            output: out_bad_b3.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex.clone()),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("catalog blake3 mismatch against store NAR bytes must fail closed");
        assert!(!out_bad_b3.exists());

        // 3. Catalog nar_hash SRI mismatch against store NAR SHA-256 fails closed without serving.
        let out_bad_sri = dir.path().join("never_bad_sri.nar");
        execute_pull(&StoreDeltaPullConfig {
            from: addr.clone(),
            target_digest: bad_sri_b3,
            output: out_bad_sri.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex.clone()),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("catalog nar_hash SRI mismatch must fail closed");
        assert!(!out_bad_sri.exists());

        // 4. Same server is STILL alive and serves the valid `good` catalog entry cleanly!
        let out_good = dir.path().join("good.nar");
        let good_pull = execute_pull(&StoreDeltaPullConfig {
            from: addr,
            target_digest: good_b3.clone(),
            output: out_good.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(endpoint_id_hex),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("server must survive prior fail-closed rejections and serve valid entry");
        assert_eq!(good_pull.target_blake3, good_b3);
        assert_eq!(fs::read(&out_good).expect("read good nar"), good_nar);

        let serve_report = server_task.await.expect("join server").expect("server exit cleanly");
        assert_eq!(serve_report.served_requests, 1);
        assert_eq!(serve_report.failed_requests, 3);
        assert_eq!(serve_report.catalog_entries, Some(3));
        assert_eq!(serve_report.store_backed_exports, Some(1));

        // 5. Oversized NAR (`path_info.nar_size > --max-payload-bytes`) fails closed BEFORE export!
        let capped_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind capped server");
        let capped_addr = capped_server.local_addr().to_string();
        let capped_endpoint = capped_server.endpoint_id_hex();
        let capped_cfg = StoreDeltaServeConfig {
            listen: capped_addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path),
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: Some(16), // smaller than good_nar!
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let capped_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(capped_server, &capped_cfg, Some(&server_target)).await
        });
        let out_oversized = dir.path().join("never_oversized.nar");
        execute_pull(&StoreDeltaPullConfig {
            from: capped_addr,
            target_digest: good_b3,
            output: out_oversized.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(capped_endpoint),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("oversized store NAR must fail closed before exporting");
        assert!(!out_oversized.exists());
        let capped_report = capped_task.await.expect("join capped server").expect("capped server exit");
        assert_eq!(capped_report.served_requests, 0);
        assert_eq!(capped_report.failed_requests, 1);
        assert_eq!(capped_report.store_backed_exports, Some(0));
    }

    #[tokio::test]
    async fn store_delta_sync_basis_from_store_cli_parsing_and_validation_rules() {
        let ep_hex = "ab".repeat(32);

        // 1. Default without --basis-from-store has basis_from_store == false.
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &ep_hex,
            "--from-catalog",
            "/tmp/aspen.catalog.json",
            "--output-dir",
            "/tmp/out-nars",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            basis_from_store: default_flag,
                            basis_dir: default_basis_dir,
                            import_store: default_import,
                            ..
                        },
                },
        } = default_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert!(!default_flag);
        assert_eq!(default_basis_dir, None);
        assert!(!default_import);

        // 2. --basis-from-store accepted with --from-catalog WITHOUT --import-store or --basis-dir.
        let readonly_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &ep_hex,
            "--from-catalog",
            "/tmp/aspen.catalog.json",
            "--output-dir",
            "/tmp/out-nars",
            "--basis-from-store",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            basis_from_store: readonly_flag,
                            basis_dir: readonly_basis_dir,
                            import_store: readonly_import,
                            ..
                        },
                },
        } = readonly_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert!(readonly_flag);
        assert_eq!(readonly_basis_dir, None);
        assert!(!readonly_import);

        // 3. --basis-from-store composes with BOTH --basis-dir AND --import-store.
        let composed_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &ep_hex,
            "--from-catalog",
            "/tmp/aspen.catalog.json",
            "--output-dir",
            "/tmp/out-nars",
            "--basis-dir",
            "/tmp/explicit-basis",
            "--basis-from-store",
            "--import-store",
            "--concurrency",
            "2",
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Sync {
                            basis_from_store: composed_flag,
                            basis_dir: composed_basis_dir,
                            import_store: composed_import,
                            concurrency: composed_concurrency,
                            ..
                        },
                },
        } = composed_args.command
        else {
            panic!("expected StoreAction::Delta::Sync");
        };
        assert!(composed_flag);
        assert_eq!(composed_basis_dir, Some(PathBuf::from("/tmp/explicit-basis")));
        assert!(composed_import);
        assert_eq!(composed_concurrency, 2);

        // 4. --basis-from-store rejected with --manifest by clap.
        let manifest_err = try_parse_cli(&[
            "mantle",
            "store",
            "delta",
            "sync",
            "--addr",
            "127.0.0.1:9000",
            "--endpoint-id",
            &ep_hex,
            "--manifest",
            "/tmp/sync.manifest.json",
            "--basis-from-store",
        ])
        .expect_err("--basis-from-store with --manifest must be rejected by clap");
        assert!(
            matches!(
                manifest_err.kind(),
                clap::error::ErrorKind::ArgumentConflict | clap::error::ErrorKind::MissingRequiredArgument
            ),
            "unexpected clap error kind: {:?}",
            manifest_err.kind()
        );

        // 5. Direct API: --basis-from-store with --manifest fails closed.
        let api_manifest_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:9000".to_string(),
            manifest: Some(PathBuf::from("/tmp/sync.manifest.json")),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: true,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(ep_hex.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 1,
            import_store: false,
        })
        .await
        .expect_err("basis_from_store with manifest must fail closed");
        assert!(
            api_manifest_err.to_string().contains("--basis-from-store is only valid with --from-catalog"),
            "unexpected error: {api_manifest_err}"
        );

        // 6. Direct API: --basis-from-store without a StoreImportTarget fails closed.
        let no_target_err = execute_sync(&StoreDeltaSyncConfig {
            addr: "127.0.0.1:9000".to_string(),
            manifest: None,
            from_catalog: Some(PathBuf::from("/tmp/aspen.catalog.json")),
            output_dir: Some(PathBuf::from("/tmp/out-nars")),
            basis_dir: None,
            basis_from_store: true,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(ep_hex),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 1,
            import_store: false,
        })
        .await
        .expect_err("basis_from_store without store_target must fail closed");
        assert!(
            no_target_err.to_string().contains("requires a local Mantle store target"),
            "unexpected error: {no_target_err}"
        );
    }

    #[tokio::test]
    async fn store_delta_quic_zero_setup_mantle_to_mantle_basis_from_store_e2e() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Store A (server): live Mantle store served with `serve --from-catalog` (ZERO pre-dumped
        // `.nar` files!).
        let server_target = StoreImportTarget {
            output_dir: dir.path().join("store-a-mantle-store"),
            state_dir: dir.path().join("store-a-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        // Store B (client): ALREADY contains v1 of `pkg-delta` + identical `pkg-same` in its local
        // redb+castore (NO `--basis-dir` passed at all!).
        let client_target = StoreImportTarget {
            output_dir: dir.path().join("store-b-mantle-store"),
            state_dir: dir.path().join("store-b-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        let client_sync_dir = dir.path().join("client-synced-nars");
        fs::create_dir_all(&client_sync_dir).expect("create client sync dir");

        let pkg_delta_v1_sp = StorePath::<String>::from_name_and_digest_fixed("pkg-delta-1.0", [0xA1; 20]).expect("sp");
        let pkg_delta_v2_sp = StorePath::<String>::from_name_and_digest_fixed("pkg-delta-2.0", [0xA2; 20]).expect("sp");
        let pkg_same_sp = StorePath::<String>::from_name_and_digest_fixed("pkg-same-1.0", [0xA3; 20]).expect("sp");
        let pkg_full_sp = StorePath::<String>::from_name_and_digest_fixed("pkg-full-1.0", [0xA4; 20]).expect("sp");

        let delta_v1_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x4502_0000_0000_0001);
        let mut delta_v2_payload = delta_v1_payload.clone();
        delta_v2_payload[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;
        let (delta_v1_nar, _delta_v1_sha, delta_v1_sri, delta_v1_b3) =
            build_real_catalog_nar_bytes(&[("delta.bin", &delta_v1_payload, true)]).await;
        let (delta_v2_nar, delta_v2_sha, delta_v2_sri, delta_v2_b3) =
            build_real_catalog_nar_bytes(&[("delta.bin", &delta_v2_payload, true)]).await;

        let same_payload = deterministic_binary(128 * 1024, 0x4502_0000_0000_0002);
        let (same_nar, same_sha, same_sri, same_b3) =
            build_real_catalog_nar_bytes(&[("same.bin", &same_payload, false)]).await;

        let full_payload = deterministic_binary(64 * 1024, 0x4502_0000_0000_0003);
        let (full_nar, full_sha, full_sri, full_b3) =
            build_real_catalog_nar_bytes(&[("full.bin", &full_payload, false)]).await;

        // Seed Store A (server): v1 + v2 of pkg-delta, pkg-same, pkg-full.
        populate_mantle_store_nars(&server_target, &dir.path().join("seed-store-a"), &[
            (&pkg_delta_v1_sp, &delta_v1_nar, &delta_v1_b3, &delta_v1_sri),
            (&pkg_delta_v2_sp, &delta_v2_nar, &delta_v2_b3, &delta_v2_sri),
            (&pkg_same_sp, &same_nar, &same_b3, &same_sri),
            (&pkg_full_sp, &full_nar, &full_b3, &full_sri),
        ])
        .await;

        // Seed Store B (client): ONLY v1 of pkg-delta + identical pkg-same (NO pkg-full, NO
        // pkg-delta v2, NO --basis-dir!).
        populate_mantle_store_nars(&client_target, &dir.path().join("seed-store-b"), &[
            (&pkg_delta_v1_sp, &delta_v1_nar, &delta_v1_b3, &delta_v1_sri),
            (&pkg_same_sp, &same_nar, &same_b3, &same_sri),
        ])
        .await;

        // Write v2 catalog lock covering the 3 target packages (alphabetical: pkg-delta, pkg-full,
        // pkg-same).
        let mut packages = BTreeMap::new();
        packages.insert("pkg-delta".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_delta_v2_sp.to_absolute_path(),
            blake3: test_blake3(&delta_v2_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(delta_v2_sri),
            outputs: Vec::new(),
        });
        packages.insert("pkg-full".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_full_sp.to_absolute_path(),
            blake3: test_blake3(&full_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(full_sri),
            outputs: Vec::new(),
        });
        packages.insert("pkg-same".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_same_sp.to_absolute_path(),
            blake3: test_blake3(&same_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(same_sri),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("zero-setup-catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        // Start QUIC server backed purely by Store A (`serve --from-catalog`).
        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_target_clone = server_target.clone();
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &serve_cfg, Some(&server_target_clone)).await
        });

        // Client syncs with `--basis-from-store --import-store --concurrency 2` and NO `--basis-dir`!
        let sync_report = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr,
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(client_sync_dir.clone()),
                basis_dir: None,
                basis_from_store: true,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint_id_hex),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            },
            Some(&client_target),
        )
        .await
        .expect("zero-setup Mantle-to-Mantle --basis-from-store --import-store sync must succeed");

        let serve_report = server_task
            .await
            .expect("join Store A server")
            .expect("Store A server must exit cleanly after 3 streams");

        // Verify telemetry & modes across all 3 items (order: pkg-delta, pkg-full, pkg-same).
        assert_eq!(sync_report.handshake_count, 1);
        assert_eq!(sync_report.total_objects, 3);
        assert_eq!(sync_report.store_basis_hits, Some(2));
        assert_eq!(sync_report.identical_count, 1);
        assert_eq!(sync_report.delta_count, 1);
        assert_eq!(sync_report.full_count, 1);

        let delta_item = &sync_report.items[0];
        let full_item = &sync_report.items[1];
        let same_item = &sync_report.items[2];
        assert_eq!(delta_item.package.as_deref(), Some("pkg-delta"));
        assert_eq!(delta_item.mode, PeerDeltaTransferMode::VerifiedDelta);
        assert!(
            delta_item.framed_wire_bytes * 100 < delta_item.raw_bytes * 3,
            "expected < 3% framed wire on 512 KiB 1-byte delta via --basis-from-store, got {} / {}",
            delta_item.framed_wire_bytes,
            delta_item.raw_bytes
        );
        assert_eq!(full_item.package.as_deref(), Some("pkg-full"));
        assert_eq!(full_item.mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(same_item.package.as_deref(), Some("pkg-same"));
        assert_eq!(same_item.mode, PeerDeltaTransferMode::Identical);
        assert_eq!(same_item.wire_bytes, 0);

        assert_eq!(serve_report.accepted_connections, 1);
        assert_eq!(serve_report.served_requests, 3);
        assert_eq!(serve_report.failed_requests, 0);

        // Verify JSON and human rendering expose store_basis_hits cleanly.
        let sync_json_text = render_sync_report(&sync_report, true).expect("render sync JSON");
        let sync_json: serde_json::Value = serde_json::from_str(&sync_json_text).expect("parse sync JSON");
        assert_eq!(sync_json["store_basis_hits"], 2);
        let sync_human = render_sync_report(&sync_report, false).expect("render sync human");
        assert!(sync_human.contains("store_basis_hits=2"), "{sync_human}");

        // Verify store_import imported pkg-delta (v2) + pkg-full and skipped already-present pkg-same.
        let import_report = sync_report.store_import.as_ref().expect("store_import present");
        assert_eq!(import_report.imported_count, 2);
        assert_eq!(import_report.skipped_already_present_count, 1);
        assert_eq!(import_report.imported_store_paths.len(), 2);

        // Re-open Store B and confirm all 3 v2 packages exist in redb AND are materialized on disk!
        let verify_store_b = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
            backend: crunch_store::StoreBackend::Snix,
            state_dir: client_target.state_dir.clone(),
            output_dir: client_target.output_dir.clone(),
            remote_cache_urls: Vec::new(),
            fallback_mode: crunch_store::StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        })
        .await
        .expect("re-open Store B for verification");

        for (sp, expected_sha256, expected_nar, rel_file, expected_file_bytes) in [
            (&pkg_delta_v2_sp, delta_v2_sha, delta_v2_nar.as_slice(), "delta.bin", delta_v2_payload.as_slice()),
            (&pkg_same_sp, same_sha, same_nar.as_slice(), "same.bin", same_payload.as_slice()),
            (&pkg_full_sp, full_sha, full_nar.as_slice(), "full.bin", full_payload.as_slice()),
        ] {
            let pi = verify_store_b
                .pathinfo_service()
                .get(*sp.digest())
                .await
                .expect("get Store B PathInfo")
                .expect("Store B PathInfo must exist in redb");
            assert_eq!(pi.store_path, *sp);
            assert_eq!(pi.nar_sha256, expected_sha256);
            assert_eq!(pi.nar_size, u64::try_from(expected_nar.len()).expect("len"));
            assert_eq!(
                fs::read(client_target.output_dir.join(sp.to_string()).join(rel_file)).expect("read materialized"),
                expected_file_bytes,
            );
        }
        drop(verify_store_b);

        // Repeat sync WITHOUT `--import-store` (read-only `--basis-from-store` only):
        // all 3 packages now hit exact store bases -> 3/3 Identical (`wire_bytes_total == 0`)!
        let quic_server2 = bind_quic_delta_server("127.0.0.1:0", None).expect("bind QUIC server 2");
        let addr2 = quic_server2.local_addr().to_string();
        let endpoint2 = quic_server2.endpoint_id_hex();
        let serve_cfg2 = StoreDeltaServeConfig {
            listen: addr2.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_task2 = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server2, &serve_cfg2, Some(&server_target)).await
        });

        let repeat_out_dir = dir.path().join("client-repeat-nars");
        fs::create_dir_all(&repeat_out_dir).expect("create repeat out dir");
        let repeat_report = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: addr2,
                manifest: None,
                from_catalog: Some(catalog_path),
                output_dir: Some(repeat_out_dir),
                basis_dir: None,
                basis_from_store: true,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint2),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: false,
            },
            Some(&client_target),
        )
        .await
        .expect("read-only --basis-from-store repeat sync must succeed");
        let _ = server_task2.await.expect("join server 2").expect("server 2 exit cleanly");
        assert_eq!(repeat_report.store_basis_hits, Some(3));
        assert_eq!(repeat_report.identical_count, 3);
        assert_eq!(repeat_report.wire_bytes_total, 0);
        assert!(repeat_report.store_import.is_none());
    }

    #[tokio::test]
    async fn store_delta_sync_basis_from_store_precedence_and_fail_closed_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");

        let server_target = StoreImportTarget {
            output_dir: dir.path().join("srv-store"),
            state_dir: dir.path().join("srv-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        let client_target = StoreImportTarget {
            output_dir: dir.path().join("cli-store"),
            state_dir: dir.path().join("cli-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        // 1. Precedence: `--basis-dir` has exact pkga v2 (`Identical`) while local store has older pkga v1;
        //    `--basis-dir` has NO pkgb while local store has older pkgb v1 (`VerifiedDelta`).
        let pkga_v1_sp = StorePath::<String>::from_name_and_digest_fixed("pkga-1.0", [0xB1; 20]).expect("sp");
        let pkga_v2_sp = StorePath::<String>::from_name_and_digest_fixed("pkga-2.0", [0xB2; 20]).expect("sp");
        let pkgb_v1_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-1.0", [0xB3; 20]).expect("sp");
        let pkgb_v2_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-2.0", [0xB4; 20]).expect("sp");

        let pkga_v1_payload = deterministic_binary(128 * 1024, 0x4503_0000_0000_0001);
        let mut pkga_v2_payload = pkga_v1_payload.clone();
        pkga_v2_payload[64 * 1024] ^= 0x01;
        let (pkga_v1_nar, _, pkga_v1_sri, pkga_v1_b3) =
            build_real_catalog_nar_bytes(&[("a.bin", &pkga_v1_payload, false)]).await;
        let (pkga_v2_nar, _, pkga_v2_sri, pkga_v2_b3) =
            build_real_catalog_nar_bytes(&[("a.bin", &pkga_v2_payload, false)]).await;

        let pkgb_v1_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x4503_0000_0000_0002);
        let mut pkgb_v2_payload = pkgb_v1_payload.clone();
        pkgb_v2_payload[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;
        let (pkgb_v1_nar, _, pkgb_v1_sri, pkgb_v1_b3) =
            build_real_catalog_nar_bytes(&[("b.bin", &pkgb_v1_payload, false)]).await;
        let (pkgb_v2_nar, _, pkgb_v2_sri, pkgb_v2_b3) =
            build_real_catalog_nar_bytes(&[("b.bin", &pkgb_v2_payload, false)]).await;

        // Corrupted-basis package & oversized-basis package for fail-closed fallback tests.
        let pkg_corrupt_v1_sp = StorePath::<String>::from_name_and_digest_fixed("pkgc-1.0", [0xB5; 20]).expect("sp");
        let pkg_corrupt_v2_sp = StorePath::<String>::from_name_and_digest_fixed("pkgc-2.0", [0xB6; 20]).expect("sp");
        let pkg_oversize_v1_sp = StorePath::<String>::from_name_and_digest_fixed("pkgd-1.0", [0xB7; 20]).expect("sp");
        let pkg_oversize_v2_sp = StorePath::<String>::from_name_and_digest_fixed("pkgd-2.0", [0xB8; 20]).expect("sp");

        let corrupt_v1_payload = deterministic_binary(32 * 1024, 0x4503_0000_0000_0003);
        let corrupt_v2_payload = deterministic_binary(16 * 1024, 0x4503_0000_0000_0004);
        let (corrupt_v1_nar, _, corrupt_v1_sri, corrupt_v1_b3) =
            build_real_catalog_nar_bytes(&[("c.bin", &corrupt_v1_payload, false)]).await;
        let (corrupt_v2_nar, _, corrupt_v2_sri, corrupt_v2_b3) =
            build_real_catalog_nar_bytes(&[("c.bin", &corrupt_v2_payload, false)]).await;

        let oversize_v1_payload = deterministic_binary(128 * 1024, 0x4503_0000_0000_0005);
        let oversize_v2_payload = deterministic_binary(16 * 1024, 0x4503_0000_0000_0006);
        let (oversize_v1_nar, _, oversize_v1_sri, oversize_v1_b3) =
            build_real_catalog_nar_bytes(&[("d.bin", &oversize_v1_payload, false)]).await;
        let (oversize_v2_nar, _, oversize_v2_sri, oversize_v2_b3) =
            build_real_catalog_nar_bytes(&[("d.bin", &oversize_v2_payload, false)]).await;

        populate_mantle_store_nars(&server_target, &dir.path().join("seed-srv"), &[
            (&pkga_v1_sp, &pkga_v1_nar, &pkga_v1_b3, &pkga_v1_sri),
            (&pkga_v2_sp, &pkga_v2_nar, &pkga_v2_b3, &pkga_v2_sri),
            (&pkgb_v1_sp, &pkgb_v1_nar, &pkgb_v1_b3, &pkgb_v1_sri),
            (&pkgb_v2_sp, &pkgb_v2_nar, &pkgb_v2_b3, &pkgb_v2_sri),
            (&pkg_corrupt_v2_sp, &corrupt_v2_nar, &corrupt_v2_b3, &corrupt_v2_sri),
            (&pkg_oversize_v2_sp, &oversize_v2_nar, &oversize_v2_b3, &oversize_v2_sri),
        ])
        .await;

        populate_mantle_store_nars(&client_target, &dir.path().join("seed-cli"), &[
            (&pkga_v1_sp, &pkga_v1_nar, &pkga_v1_b3, &pkga_v1_sri),
            (&pkgb_v1_sp, &pkgb_v1_nar, &pkgb_v1_b3, &pkgb_v1_sri),
            (&pkg_corrupt_v1_sp, &corrupt_v1_nar, &corrupt_v1_b3, &corrupt_v1_sri),
            (&pkg_oversize_v1_sp, &oversize_v1_nar, &oversize_v1_b3, &oversize_v1_sri),
        ])
        .await;

        // Tamper with `pkg_corrupt_v1_sp`'s PathInfo `nar_sha256` inside client local store so
        // SHA-256 verification fails during Phase 1!
        {
            let client_store = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
                backend: crunch_store::StoreBackend::Snix,
                state_dir: client_target.state_dir.clone(),
                output_dir: client_target.output_dir.clone(),
                remote_cache_urls: Vec::new(),
                fallback_mode: crunch_store::StoreFallbackMode::Practical,
                store_dir: "/nix/store".to_string(),
                base_state_dirs: Vec::new(),
                source_admission: None,
            })
            .await
            .expect("open client store to corrupt one basis PathInfo");
            let mut corrupt_pi = client_store
                .pathinfo_service()
                .get(*pkg_corrupt_v1_sp.digest())
                .await
                .expect("get pkgc v1 PathInfo")
                .expect("pkgc v1 PathInfo present");
            corrupt_pi.nar_sha256[0] ^= 0xFF;
            client_store.pathinfo_service().put(corrupt_pi).await.expect("overwrite tampered PathInfo");
            drop(client_store);
        }

        // Write catalog for precedence test (pkga + pkgb).
        let mut prec_pkgs = BTreeMap::new();
        prec_pkgs.insert("pkga".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkga_v2_sp.to_absolute_path(),
            blake3: test_blake3(&pkga_v2_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkga_v2_sri),
            outputs: Vec::new(),
        });
        prec_pkgs.insert("pkgb".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgb_v2_sp.to_absolute_path(),
            blake3: test_blake3(&pkgb_v2_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgb_v2_sri),
            outputs: Vec::new(),
        });
        let prec_catalog_path = dir.path().join("prec.catalog.json");
        fs::write(
            &prec_catalog_path,
            serde_json::to_vec_pretty(&CatalogLock {
                schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
                system: CatalogSystem::X86_64Linux,
                packages: prec_pkgs,
            })
            .expect("encode prec catalog"),
        )
        .expect("write prec catalog");

        let explicit_basis_dir = dir.path().join("explicit-basis");
        let prec_out_dir = dir.path().join("prec-out");
        fs::create_dir_all(&explicit_basis_dir).expect("create explicit basis dir");
        fs::create_dir_all(&prec_out_dir).expect("create prec out dir");
        // Put exact pkga v2 in --basis-dir (should beat local store's pkga v1!).
        fs::write(explicit_basis_dir.join(pkga_v2_sp.to_string()), &pkga_v2_nar).expect("write explicit pkga basis");

        let prec_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind prec server");
        let prec_addr = prec_server.local_addr().to_string();
        let prec_ep = prec_server.endpoint_id_hex();
        let prec_serve_cfg = StoreDeltaServeConfig {
            listen: prec_addr.clone(),
            store_dir: None,
            from_catalog: Some(prec_catalog_path.clone()),
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let srv_clone = server_target.clone();
        let prec_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(prec_server, &prec_serve_cfg, Some(&srv_clone)).await
        });

        let prec_report = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: prec_addr,
                manifest: None,
                from_catalog: Some(prec_catalog_path),
                output_dir: Some(prec_out_dir),
                basis_dir: Some(explicit_basis_dir),
                basis_from_store: true,
                system: None,
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(prec_ep),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: false,
            },
            Some(&client_target),
        )
        .await
        .expect("combined --basis-dir + --basis-from-store sync must succeed");
        let _ = prec_task.await.expect("join prec server").expect("prec server exit");

        assert_eq!(prec_report.store_basis_hits, Some(1), "only pkgb should hit local store basis");
        assert_eq!(prec_report.items[0].package.as_deref(), Some("pkga"));
        assert_eq!(
            prec_report.items[0].mode,
            PeerDeltaTransferMode::Identical,
            "--basis-dir exact v2 must take precedence over local store v1"
        );
        assert_eq!(prec_report.items[0].wire_bytes, 0);
        assert_eq!(prec_report.items[1].package.as_deref(), Some("pkgb"));
        assert_eq!(
            prec_report.items[1].mode,
            PeerDeltaTransferMode::VerifiedDelta,
            "pkgb must fall back to local store v1 basis"
        );

        // 2. Fail-closed fallback: corrupted SHA-256 local store basis (pkgc) AND oversized local store
        //    basis (pkgd: 128 KiB > 64 KiB max_payload_bytes) must NEVER crash sync and must fall back
        //    cleanly to verified FullBlob!
        let mut fallback_pkgs = BTreeMap::new();
        fallback_pkgs.insert("pkgc".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_corrupt_v2_sp.to_absolute_path(),
            blake3: test_blake3(&corrupt_v2_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(corrupt_v2_sri),
            outputs: Vec::new(),
        });
        fallback_pkgs.insert("pkgd".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkg_oversize_v2_sp.to_absolute_path(),
            blake3: test_blake3(&oversize_v2_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(oversize_v2_sri),
            outputs: Vec::new(),
        });
        let fallback_catalog_path = dir.path().join("fallback.catalog.json");
        fs::write(
            &fallback_catalog_path,
            serde_json::to_vec_pretty(&CatalogLock {
                schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
                system: CatalogSystem::X86_64Linux,
                packages: fallback_pkgs,
            })
            .expect("encode fallback catalog"),
        )
        .expect("write fallback catalog");

        let fallback_out_dir = dir.path().join("fallback-out");
        fs::create_dir_all(&fallback_out_dir).expect("create fallback out dir");

        let fb_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind fallback server");
        let fb_addr = fb_server.local_addr().to_string();
        let fb_ep = fb_server.endpoint_id_hex();
        let fb_serve_cfg = StoreDeltaServeConfig {
            listen: fb_addr.clone(),
            store_dir: None,
            from_catalog: Some(fallback_catalog_path.clone()),
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: Some(64 * 1024),
            min_savings_bps: None,
            nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let fb_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(fb_server, &fb_serve_cfg, Some(&server_target)).await
        });

        let fb_report = execute_sync_with_store_import(
            &StoreDeltaSyncConfig {
                addr: fb_addr,
                manifest: None,
                from_catalog: Some(fallback_catalog_path),
                output_dir: Some(fallback_out_dir.clone()),
                basis_dir: None,
                basis_from_store: true,
                system: None,
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(fb_ep),
                max_payload_bytes: Some(64 * 1024),
                min_savings_bps: None,
                concurrency: 2,
                import_store: false,
            },
            Some(&client_target),
        )
        .await
        .expect("corrupted and oversized local store bases must fall back safely to FullBlob");
        let _ = fb_task.await.expect("join fallback server").expect("fallback server exit");

        assert_eq!(fb_report.store_basis_hits, Some(0));
        assert_eq!(fb_report.full_count, 2);
        assert_eq!(fb_report.items[0].mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(fb_report.items[0].blake3, corrupt_v2_b3);
        assert_eq!(fb_report.items[1].mode, PeerDeltaTransferMode::FullBlob);
        assert_eq!(fb_report.items[1].blake3, oversize_v2_b3);
        assert_eq!(fs::read(fallback_out_dir.join(pkg_corrupt_v2_sp.to_string())).expect("read pkgc"), corrupt_v2_nar);
        assert_eq!(
            fs::read(fallback_out_dir.join(pkg_oversize_v2_sp.to_string())).expect("read pkgd"),
            oversize_v2_nar
        );

        // Also confirm JSON omits store_basis_hits when basis_from_store == false.
        let mut omitted_report = fb_report;
        omitted_report.store_basis_hits = None;
        let omitted_json: serde_json::Value =
            serde_json::from_str(&render_sync_report(&omitted_report, true).expect("render omitted JSON"))
                .expect("parse omitted JSON");
        assert!(omitted_json.get("store_basis_hits").is_none());
        let omitted_human = render_sync_report(&omitted_report, false).expect("render omitted human");
        assert!(!omitted_human.contains("store_basis_hits="), "{omitted_human}");
    }

    #[test]
    fn verified_nar_lru_cache_unit_invariants_and_eviction() {
        let make_blob = |len: usize, seed: u64| -> ([u8; 32], Arc<Vec<u8>>) {
            let bytes = deterministic_binary(len, seed);
            let digest = *blake3::hash(&bytes).as_bytes();
            (digest, Arc::new(bytes))
        };

        // 1. Disabled mode (`max_bytes == 0`): rejects inserts, records misses, keeps zero entries.
        let mut disabled = VerifiedNarLruCache::new(0);
        let (k0, v0) = make_blob(16, 0x4700_0001);
        assert!(!disabled.insert_verified(k0, Arc::clone(&v0)));
        assert!(disabled.get(&k0).is_none());
        assert_eq!(disabled.stats(), VerifiedNarCacheStats {
            hits: 0,
            misses: 1,
            evictions: 0,
            cached_entries: 0,
            cached_bytes: 0,
        });

        // 2. Bounded 100-byte cache: hit/miss accounting, zero-copy Arc sharing, touch promotion, strict
        //    LRU eviction, and oversized entry rejection without evicting hot entries.
        let mut cache = VerifiedNarLruCache::new(100);
        let (ka, va) = make_blob(40, 0x4700_0010);
        let (kb, vb) = make_blob(40, 0x4700_0020);
        let (kc, vc) = make_blob(20, 0x4700_0030);
        let (kd, vd) = make_blob(40, 0x4700_0040);
        let (ke, ve) = make_blob(70, 0x4700_0050);
        let (k_oversize, v_oversize) = make_blob(101, 0x4700_0060);

        assert!(cache.get(&ka).is_none());
        assert!(cache.insert_verified(ka, Arc::clone(&va)));
        assert!(cache.insert_verified(kb, Arc::clone(&vb)));
        assert!(cache.insert_verified(kc, Arc::clone(&vc)));
        assert_eq!(cache.stats(), VerifiedNarCacheStats {
            hits: 0,
            misses: 1,
            evictions: 0,
            cached_entries: 3,
            cached_bytes: 100,
        });

        // Re-inserting an existing key refreshes recency without double-counting bytes or evicting.
        assert!(cache.insert_verified(ka, Arc::clone(&va)));
        assert_eq!(cache.stats().cached_entries, 3);
        assert_eq!(cache.stats().cached_bytes, 100);
        assert_eq!(cache.stats().evictions, 0);

        // Touch A via `get`: verifies zero-copy Arc sharing and promotes A ahead of B and C.
        // LRU order is now: B (oldest) < C < A (newest).
        let got_a = cache.get(&ka).expect("A must hit");
        assert!(Arc::ptr_eq(&got_a, &va));
        assert_eq!(cache.stats().hits, 1);

        // Inserting D (40B) into a full 100B cache must evict B (the LRU entry), keeping C, A, D.
        assert!(cache.insert_verified(kd, Arc::clone(&vd)));
        assert_eq!(cache.stats().evictions, 1);
        assert_eq!(cache.stats().cached_entries, 3);
        assert_eq!(cache.stats().cached_bytes, 100);
        assert!(cache.get(&kb).is_none(), "LRU entry B must have been evicted");
        assert!(cache.get(&ka).is_some(), "hot entry A must remain cached");
        assert!(cache.get(&kc).is_some(), "entry C must remain cached");
        assert!(cache.get(&kd).is_some(), "newly inserted entry D must be cached");

        // Oversized single entry (> max_bytes) must be skipped cleanly WITHOUT evicting any hot
        // entries.
        let stats_before_oversize = cache.stats();
        assert!(!cache.insert_verified(k_oversize, Arc::clone(&v_oversize)));
        assert_eq!(cache.stats(), stats_before_oversize);
        assert!(cache.get(&ka).is_some());
        assert!(cache.get(&kc).is_some());
        assert!(cache.get(&kd).is_some());

        // Inserting E (70B) requires evicting multiple older entries until cached_bytes <= 100.
        // Current LRU order after touches above: A (40B) < C (20B) < D (40B).
        // Evict A (60B left; 60+70=130 > 100) -> evict C (40B left; 40+70=110 > 100) ->
        // evict D (0B left; 0+70=70 <= 100) -> insert E (70B).
        let evictions_before_e = cache.stats().evictions;
        assert!(cache.insert_verified(ke, Arc::clone(&ve)));
        assert_eq!(cache.stats().evictions, evictions_before_e + 3);
        assert_eq!(cache.stats().cached_entries, 1);
        assert_eq!(cache.stats().cached_bytes, 70);
        assert!(cache.get(&ka).is_none());
        assert!(cache.get(&kc).is_none());
        assert!(cache.get(&kd).is_none());
        let got_e = cache.get(&ke).expect("E must hit");
        assert!(Arc::ptr_eq(&got_e, &ve));
    }

    #[tokio::test]
    async fn store_delta_serve_nar_cache_mb_cli_parsing_and_fail_closed_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create store dir");

        // 1. Default `--nar-cache-mb` is DEFAULT_SERVE_NAR_CACHE_MB (256 MiB).
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            store_dir.to_str().expect("utf8 store_dir"),
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action: StoreDeltaAction::Serve { nar_cache_mb, .. },
                },
        } = default_args.command
        else {
            panic!("expected StoreDeltaAction::Serve");
        };
        assert_eq!(nar_cache_mb, DEFAULT_SERVE_NAR_CACHE_MB);
        assert_eq!(nar_cache_mb, 256);

        // 2. Explicit `0` and `4096` parse and pass serve config validation.
        for valid_mb in [0u64, MAX_SERVE_NAR_CACHE_MB] {
            let mb_str = valid_mb.to_string();
            let parsed = parse_cli(&[
                "mantle",
                "store",
                "delta",
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--store-dir",
                store_dir.to_str().expect("utf8 store_dir"),
                "--nar-cache-mb",
                &mb_str,
            ]);
            let crate::Command::Store {
                action:
                    crate::StoreAction::Delta {
                        action:
                            StoreDeltaAction::Serve {
                                nar_cache_mb: parsed_mb,
                                ..
                            },
                    },
            } = parsed.command
            else {
                panic!("expected StoreDeltaAction::Serve");
            };
            assert_eq!(parsed_mb, valid_mb);

            let cfg = StoreDeltaServeConfig {
                listen: "127.0.0.1:0".to_string(),
                store_dir: Some(store_dir.clone()),
                from_catalog: None,
                system: None,
                transport: StoreDeltaTransport::Quic,
                secret_key_file: None,
                max_requests: Some(1),
                max_payload_bytes: None,
                min_savings_bps: None,
                nar_cache_mb: parsed_mb,
                max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
                stats_interval_secs: None,
            };
            validate_serve_config(&cfg).expect("valid --nar-cache-mb must pass validation");
        }

        // 3. `--nar-cache-mb 4097` (> MAX_SERVE_NAR_CACHE_MB) fails closed BEFORE binding socket.
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let occupied_addr = occupied.local_addr().expect("occupied local addr").to_string();
        let over_budget_err = execute_serve(&StoreDeltaServeConfig {
            listen: occupied_addr,
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: Some(1),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: MAX_SERVE_NAR_CACHE_MB + 1,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        })
        .await
        .expect_err("--nar-cache-mb 4097 must fail closed before binding socket");
        let err_msg = over_budget_err.to_string();
        assert!(
            err_msg.contains("--nar-cache-mb must be <= 4096 MiB"),
            "expected nar-cache-mb bound error before socket bind, got: {err_msg}"
        );
        drop(occupied);
    }

    #[tokio::test]
    async fn store_delta_quic_serve_from_catalog_multi_host_fanout_nar_lru_cache() {
        let dir = tempfile::tempdir().expect("tempdir");

        let server_target = StoreImportTarget {
            output_dir: dir.path().join("server-mantle-store"),
            state_dir: dir.path().join("server-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        // Build 3 real catalog NARs + 1 previous-generation basis NAR for pkgb.
        let pkga_sp = StorePath::<String>::from_name_and_digest_fixed("pkga-1.0", [0x91; 20]).expect("pkga sp");
        let pkgb_old_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-1.0", [0x92; 20]).expect("pkgb old sp");
        let pkgb_new_sp = StorePath::<String>::from_name_and_digest_fixed("pkgb-1.1", [0x93; 20]).expect("pkgb new sp");
        let pkgc_sp = StorePath::<String>::from_name_and_digest_fixed("pkgc-1.0", [0x94; 20]).expect("pkgc sp");

        let pkga_payload = deterministic_binary(128 * 1024, 0x4701_0000_0000_0001);
        let (pkga_nar, _pkga_sha256, pkga_sri, pkga_b3) =
            build_real_catalog_nar_bytes(&[("pkga.bin", &pkga_payload, false)]).await;

        let pkgb_old_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x4701_0000_0000_0002);
        let mut pkgb_new_payload = pkgb_old_payload.clone();
        pkgb_new_payload[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x01;
        let (pkgb_old_nar, _pkgb_old_sha256, pkgb_old_sri, pkgb_old_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_old_payload, true)]).await;
        let (pkgb_new_nar, _pkgb_new_sha256, pkgb_new_sri, pkgb_new_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_new_payload, true)]).await;

        let pkgc_payload = deterministic_binary(96 * 1024, 0x4701_0000_0000_0003);
        let (pkgc_nar, _pkgc_sha256, pkgc_sri, pkgc_b3) =
            build_real_catalog_nar_bytes(&[("pkgc.bin", &pkgc_payload, false)]).await;

        populate_mantle_store_nars(&server_target, &dir.path().join("seed-staging"), &[
            (&pkga_sp, &pkga_nar, &pkga_b3, &pkga_sri),
            (&pkgb_old_sp, &pkgb_old_nar, &pkgb_old_b3, &pkgb_old_sri),
            (&pkgb_new_sp, &pkgb_new_nar, &pkgb_new_b3, &pkgb_new_sri),
            (&pkgc_sp, &pkgc_nar, &pkgc_b3, &pkgc_sri),
        ])
        .await;

        let mut packages = BTreeMap::new();
        packages.insert("pkga".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkga_sp.to_absolute_path(),
            blake3: test_blake3(&pkga_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkga_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgb".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgb_new_sp.to_absolute_path(),
            blake3: test_blake3(&pkgb_new_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgb_new_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgc".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgc_sp.to_absolute_path(),
            blake3: test_blake3(&pkgc_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgc_sri.clone()),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("fanout-catalog.lock.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        // Part A: `--nar-cache-mb 64 --max-requests 6` — Host 1 warms cache (3 exports), Host 2
        // pulls all 3 directly from RAM (ZERO re-exports, nar_cache_hits == 3)!
        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind cached QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let cached_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(6),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_target_a = server_target.clone();
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &cached_cfg, Some(&server_target_a)).await
        });

        let host1_out = dir.path().join("host1-out");
        let host2_out = dir.path().join("host2-out");
        fs::create_dir_all(&host1_out).expect("create host1 out");
        fs::create_dir_all(&host2_out).expect("create host2 out");

        for out_dir in [&host1_out, &host2_out] {
            let sync_report = execute_sync(&StoreDeltaSyncConfig {
                addr: addr.clone(),
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(out_dir.clone()),
                basis_dir: None,
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint_id_hex.clone()),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: false,
            })
            .await
            .expect("host sync must succeed");
            assert_eq!(sync_report.total_objects, 3);
            assert_eq!(fs::read(out_dir.join(pkga_sp.to_string())).expect("read pkga"), pkga_nar);
            assert_eq!(fs::read(out_dir.join(pkgb_new_sp.to_string())).expect("read pkgb"), pkgb_new_nar);
            assert_eq!(fs::read(out_dir.join(pkgc_sp.to_string())).expect("read pkgc"), pkgc_nar);
        }

        let cached_report = server_task
            .await
            .expect("join cached QUIC server")
            .expect("cached QUIC server must exit cleanly after 6 requests");
        assert_eq!(cached_report.accepted_connections, 2);
        assert_eq!(cached_report.served_requests, 6);
        assert_eq!(cached_report.failed_requests, 0);
        assert_eq!(cached_report.catalog_entries, Some(3));
        assert_eq!(cached_report.store_backed_exports, Some(3));
        assert_eq!(cached_report.nar_cache_hits, Some(3));
        assert_eq!(cached_report.nar_cache_evictions, Some(0));

        let cached_json: serde_json::Value =
            serde_json::from_str(&render_serve_report(&cached_report, true).expect("render cached JSON"))
                .expect("parse cached JSON");
        assert_eq!(cached_json["store_backed_exports"], 3);
        assert_eq!(cached_json["nar_cache_hits"], 3);
        assert_eq!(cached_json["nar_cache_evictions"], 0);

        let cached_human = render_serve_report(&cached_report, false).expect("render cached human");
        assert!(cached_human.contains("catalog_entries=3 store_backed_exports=3"), "{cached_human}");
        assert!(cached_human.contains("nar_cache_hits=3 nar_cache_evictions=0"), "{cached_human}");

        // Part B: Previous-generation basis NARs are also cached across delta-syncing hosts, AND
        // a cached basis NAR that is NOT in `catalog.entries` MUST still be refused if requested
        // directly as a target!
        let delta_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind delta cached QUIC server");
        let delta_addr = delta_server.local_addr().to_string();
        let delta_ep = delta_server.endpoint_id_hex();
        let delta_cfg = StoreDeltaServeConfig {
            listen: delta_addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let server_target_b = server_target.clone();
        let delta_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(delta_server, &delta_cfg, Some(&server_target_b)).await
        });

        let basis_dir = dir.path().join("delta-basis");
        fs::create_dir_all(&basis_dir).expect("create delta basis dir");
        fs::write(basis_dir.join(pkgb_old_sp.to_string()), &pkgb_old_nar).expect("write pkgb old basis");

        for idx in 0..2usize {
            let out_dir = dir.path().join(format!("delta-host-{idx}"));
            fs::create_dir_all(&out_dir).expect("create delta host out");
            let rep = execute_sync(&StoreDeltaSyncConfig {
                addr: delta_addr.clone(),
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(out_dir.clone()),
                basis_dir: Some(basis_dir.clone()),
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: vec!["pkgb".to_string()],
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(delta_ep.clone()),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 1,
                import_store: false,
            })
            .await
            .expect("delta host sync must succeed");
            assert_eq!(rep.delta_count, 1);
            assert_eq!(fs::read(out_dir.join(pkgb_new_sp.to_string())).expect("read pkgb delta"), pkgb_new_nar);
        }

        // Unsolicited pull targeting the cached basis digest (`pkgb_old_b3`) must fail closed.
        let unauth_out = dir.path().join("unauth-basis-pull.nar");
        let _unauth_err = execute_pull(&StoreDeltaPullConfig {
            from: delta_addr,
            target_digest: pkgb_old_b3,
            output: unauth_out.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(delta_ep),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect_err("cached previous-generation basis NAR not in catalog must be refused as target");
        assert!(!unauth_out.exists());

        let delta_report =
            delta_task.await.expect("join delta cached server").expect("delta cached server must exit cleanly");
        assert_eq!(delta_report.served_requests, 2);
        assert_eq!(delta_report.failed_requests, 1);
        assert_eq!(delta_report.store_backed_exports, Some(2)); // 1 target (pkgb-1.1) + 1 basis (pkgb-1.0)
        assert_eq!(delta_report.nar_cache_hits, Some(2)); // Host 2 hit BOTH target & basis in RAM!

        // Part C: `--nar-cache-mb 0` cleanly disables in-memory caching (`store_backed_exports == 6`,
        // `nar_cache_hits == None`, `nar_cache_evictions == None`).
        let uncached_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind uncached QUIC server");
        let uncached_addr = uncached_server.local_addr().to_string();
        let uncached_ep = uncached_server.endpoint_id_hex();
        let uncached_cfg = StoreDeltaServeConfig {
            listen: uncached_addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(6),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 0,
            max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
            stats_interval_secs: None,
        };
        let uncached_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(uncached_server, &uncached_cfg, Some(&server_target)).await
        });

        let host3_out = dir.path().join("host3-out");
        let host4_out = dir.path().join("host4-out");
        fs::create_dir_all(&host3_out).expect("create host3 out");
        fs::create_dir_all(&host4_out).expect("create host4 out");

        for out_dir in [&host3_out, &host4_out] {
            let sync_report = execute_sync(&StoreDeltaSyncConfig {
                addr: uncached_addr.clone(),
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(out_dir.clone()),
                basis_dir: None,
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(uncached_ep.clone()),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: false,
            })
            .await
            .expect("uncached host sync must succeed");
            assert_eq!(sync_report.total_objects, 3);
        }

        let uncached_report = uncached_task
            .await
            .expect("join uncached QUIC server")
            .expect("uncached QUIC server must exit cleanly after 6 requests");
        assert_eq!(uncached_report.accepted_connections, 2);
        assert_eq!(uncached_report.served_requests, 6);
        assert_eq!(uncached_report.failed_requests, 0);
        assert_eq!(uncached_report.store_backed_exports, Some(6));
        assert_eq!(uncached_report.nar_cache_hits, None);
        assert_eq!(uncached_report.nar_cache_evictions, None);

        let uncached_json: serde_json::Value =
            serde_json::from_str(&render_serve_report(&uncached_report, true).expect("render uncached JSON"))
                .expect("parse uncached JSON");
        assert_eq!(uncached_json["store_backed_exports"], 6);
        assert!(uncached_json.get("nar_cache_hits").is_none());
        assert!(uncached_json.get("nar_cache_evictions").is_none());

        let uncached_human = render_serve_report(&uncached_report, false).expect("render uncached human");
        assert!(!uncached_human.contains("nar_cache_hits="), "{uncached_human}");
        assert!(!uncached_human.contains("nar_cache_evictions="), "{uncached_human}");
    }

    #[tokio::test]
    async fn store_delta_serve_max_concurrent_peers_cli_parsing_and_fail_closed_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create store dir");

        // 1. Default `--max-concurrent-peers` is DEFAULT_SERVE_MAX_CONCURRENT_PEERS (4).
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            store_dir.to_str().expect("utf8 store_dir"),
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            max_concurrent_peers, ..
                        },
                },
        } = default_args.command
        else {
            panic!("expected StoreDeltaAction::Serve");
        };
        assert_eq!(max_concurrent_peers, DEFAULT_SERVE_MAX_CONCURRENT_PEERS);
        assert_eq!(max_concurrent_peers, 4);

        // 2. Explicit `1` and `16` parse cleanly and pass serve config validation.
        for valid_peers in [1usize, MAX_SERVE_MAX_CONCURRENT_PEERS] {
            let peers_str = valid_peers.to_string();
            let parsed = parse_cli(&[
                "mantle",
                "store",
                "delta",
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--store-dir",
                store_dir.to_str().expect("utf8 store_dir"),
                "--max-concurrent-peers",
                &peers_str,
            ]);
            let crate::Command::Store {
                action:
                    crate::StoreAction::Delta {
                        action:
                            StoreDeltaAction::Serve {
                                max_concurrent_peers: parsed_peers,
                                ..
                            },
                    },
            } = parsed.command
            else {
                panic!("expected StoreDeltaAction::Serve");
            };
            assert_eq!(parsed_peers, valid_peers);

            let cfg = StoreDeltaServeConfig {
                listen: "127.0.0.1:0".to_string(),
                store_dir: Some(store_dir.clone()),
                from_catalog: None,
                system: None,
                transport: StoreDeltaTransport::Quic,
                secret_key_file: None,
                max_requests: Some(1),
                max_payload_bytes: None,
                min_savings_bps: None,
                nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
                max_concurrent_peers: parsed_peers,
                stats_interval_secs: None,
            };
            validate_serve_config(&cfg).expect("valid --max-concurrent-peers must pass validation");
        }

        // 3. `0` and `17` (> MAX_SERVE_MAX_CONCURRENT_PEERS) fail closed BEFORE binding any socket or
        //    opening StoreHandle.
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let occupied_addr = occupied.local_addr().expect("occupied local addr").to_string();
        let bogus_state = dir.path().join("not-a-store-file");
        fs::write(&bogus_state, b"blocker").expect("write store blocker");
        let bogus_target = StoreImportTarget {
            output_dir: dir.path().join("bogus-out"),
            state_dir: bogus_state,
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        for invalid_peers in [0usize, MAX_SERVE_MAX_CONCURRENT_PEERS + 1] {
            let err = execute_serve_with_store_target(
                &StoreDeltaServeConfig {
                    listen: occupied_addr.clone(),
                    store_dir: Some(store_dir.clone()),
                    from_catalog: None,
                    system: None,
                    transport: StoreDeltaTransport::Tcp,
                    secret_key_file: None,
                    max_requests: Some(1),
                    max_payload_bytes: None,
                    min_savings_bps: None,
                    nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
                    max_concurrent_peers: invalid_peers,
                    stats_interval_secs: None,
                },
                Some(&bogus_target),
            )
            .await
            .expect_err("out-of-range --max-concurrent-peers must fail closed before binding socket");
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("--max-concurrent-peers must be within 1..=16"),
                "expected max-concurrent-peers bound error before socket bind, got: {err_msg}"
            );
            assert!(!err_msg.contains("binding store delta"), "{err_msg}");
            assert!(!err_msg.contains("opening store"), "{err_msg}");
        }
        drop(occupied);
    }

    #[tokio::test]
    async fn store_delta_quic_serve_concurrent_multi_peer_shared_nar_lru_cache_e2e() {
        let dir = tempfile::tempdir().expect("tempdir");

        let server_target = StoreImportTarget {
            output_dir: dir.path().join("server-mantle-store"),
            state_dir: dir.path().join("server-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        let pkga_sp = StorePath::<String>::from_name_and_digest_fixed("peer-pkga-1.0", [0xa1; 20]).expect("pkga sp");
        let pkgb_sp = StorePath::<String>::from_name_and_digest_fixed("peer-pkgb-1.0", [0xa2; 20]).expect("pkgb sp");
        let pkgc_sp = StorePath::<String>::from_name_and_digest_fixed("peer-pkgc-1.0", [0xa3; 20]).expect("pkgc sp");

        let pkga_payload = deterministic_binary(256 * 1024, 0x4801_0000_0000_0001);
        let pkgb_payload = deterministic_binary(320 * 1024, 0x4801_0000_0000_0002);
        let pkgc_payload = deterministic_binary(192 * 1024, 0x4801_0000_0000_0003);

        let (pkga_nar, _pkga_sha, pkga_sri, pkga_b3) =
            build_real_catalog_nar_bytes(&[("pkga.bin", &pkga_payload, true)]).await;
        let (pkgb_nar, _pkgb_sha, pkgb_sri, pkgb_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_payload, false)]).await;
        let (pkgc_nar, _pkgc_sha, pkgc_sri, pkgc_b3) =
            build_real_catalog_nar_bytes(&[("pkgc.bin", &pkgc_payload, false)]).await;

        populate_mantle_store_nars(&server_target, &dir.path().join("seed-staging"), &[
            (&pkga_sp, &pkga_nar, &pkga_b3, &pkga_sri),
            (&pkgb_sp, &pkgb_nar, &pkgb_b3, &pkgb_sri),
            (&pkgc_sp, &pkgc_nar, &pkgc_b3, &pkgc_sri),
        ])
        .await;

        let mut packages = BTreeMap::new();
        packages.insert("pkga".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkga_sp.to_absolute_path(),
            blake3: test_blake3(&pkga_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkga_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgb".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgb_sp.to_absolute_path(),
            blake3: test_blake3(&pkgb_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgb_sri.clone()),
            outputs: Vec::new(),
        });
        packages.insert("pkgc".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgc_sp.to_absolute_path(),
            blake3: test_blake3(&pkgc_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgc_sri.clone()),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("concurrent-peers.catalog.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind concurrent QUIC server");
        let addr = quic_server.local_addr().to_string();
        let endpoint_id_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.clone(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(9),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: 4,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &serve_cfg, Some(&server_target)).await
        });

        let make_client_env = |name: &str| {
            let sync_out = dir.path().join(format!("{name}-nars"));
            fs::create_dir_all(&sync_out).expect("create client sync out dir");
            let dest_target = StoreImportTarget {
                output_dir: dir.path().join(format!("{name}-mantle-store")),
                state_dir: dir.path().join(format!("{name}-mantle-state")),
                backend: crunch_store::StoreBackend::Snix,
                store_dir: "/nix/store".to_string(),
                base_state_dirs: Vec::new(),
                source_admission: None,
            };
            let cfg = StoreDeltaSyncConfig {
                addr: addr.clone(),
                manifest: None,
                from_catalog: Some(catalog_path.clone()),
                output_dir: Some(sync_out.clone()),
                basis_dir: None,
                basis_from_store: false,
                system: Some("x86_64-linux".to_string()),
                packages: Vec::new(),
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(endpoint_id_hex.clone()),
                max_payload_bytes: None,
                min_savings_bps: None,
                concurrency: 2,
                import_store: true,
            };
            (cfg, dest_target, sync_out)
        };

        let (cfg1, target1, out1) = make_client_env("aspen1");
        let (cfg2, target2, out2) = make_client_env("aspen2");
        let (cfg3, target3, out3) = make_client_env("britton-mac-pro");

        let (res1, res2, res3) = tokio::join!(
            execute_sync_with_store_import(&cfg1, Some(&target1)),
            execute_sync_with_store_import(&cfg2, Some(&target2)),
            execute_sync_with_store_import(&cfg3, Some(&target3)),
        );

        for (label, res, dest_target, sync_out) in [
            ("aspen1", res1, &target1, &out1),
            ("aspen2", res2, &target2, &out2),
            ("britton-mac-pro", res3, &target3, &out3),
        ] {
            let sync_report = res.unwrap_or_else(|err| panic!("concurrent client {label} must succeed: {err}"));
            assert_eq!(sync_report.handshake_count, 1, "{label} must use single QUIC handshake");
            assert_eq!(sync_report.total_objects, 3, "{label} total_objects");
            let import_rep = sync_report.store_import.as_ref().expect("store_import report");
            assert_eq!(import_rep.imported_count, 3, "{label} imported_count");
            assert_eq!(import_rep.skipped_already_present_count, 0);

            // Verify synced NAR files and materialized store trees are bit-identical.
            assert_eq!(fs::read(sync_out.join(pkga_sp.to_string())).expect("pkga nar"), pkga_nar);
            assert_eq!(fs::read(sync_out.join(pkgb_sp.to_string())).expect("pkgb nar"), pkgb_nar);
            assert_eq!(fs::read(sync_out.join(pkgc_sp.to_string())).expect("pkgc nar"), pkgc_nar);
            assert_eq!(
                fs::read(dest_target.output_dir.join(pkga_sp.to_string()).join("pkga.bin")).expect("pkga tree"),
                pkga_payload
            );
            assert_eq!(
                fs::read(dest_target.output_dir.join(pkgb_sp.to_string()).join("pkgb.bin")).expect("pkgb tree"),
                pkgb_payload
            );
            assert_eq!(
                fs::read(dest_target.output_dir.join(pkgc_sp.to_string()).join("pkgc.bin")).expect("pkgc tree"),
                pkgc_payload
            );
        }

        let serve_report = server_task
            .await
            .expect("join concurrent QUIC server")
            .expect("concurrent QUIC server must exit cleanly after 9 requests");
        assert_eq!(serve_report.accepted_connections, 3);
        assert_eq!(serve_report.served_requests, 9);
        assert_eq!(serve_report.failed_requests, 0);
        assert_eq!(serve_report.requests.len(), 9);
        assert_eq!(serve_report.max_concurrent_peers, Some(4));
        let peak = serve_report.peak_concurrent_peers.expect("peak_concurrent_peers must be reported");
        assert!((2..=4).contains(&peak), "expected peak_concurrent_peers in 2..=4, got {peak}");
        let exports = serve_report.store_backed_exports.expect("store_backed_exports must be reported");
        assert_eq!(exports, 3, "expected exact 3 cold store exports with single-flight coalescing, got {exports}");
        let hits = serve_report.nar_cache_hits.expect("nar_cache_hits must be reported");
        let coalesced = serve_report.single_flight_coalesced.expect("single_flight_coalesced must be reported");
        assert_eq!(
            hits + coalesced,
            6,
            "expected exact 6 non-leader reuses (nar_cache_hits={hits} + single_flight_coalesced={coalesced})"
        );

        let serve_json: serde_json::Value =
            serde_json::from_str(&render_serve_report(&serve_report, true).expect("render serve JSON"))
                .expect("parse serve JSON");
        assert_eq!(serve_json["max_concurrent_peers"], 4);
        assert_eq!(serve_json["peak_concurrent_peers"], peak);
        assert_eq!(serve_json["single_flight_coalesced"], coalesced);
        let serve_human = render_serve_report(&serve_report, false).expect("render serve human");
        assert!(serve_human.contains("max_concurrent_peers=4"), "{serve_human}");
        assert!(serve_human.contains(&format!("peak_concurrent_peers={peak}")), "{serve_human}");
        assert!(serve_human.contains(&format!("single_flight_coalesced={coalesced}")), "{serve_human}");
    }

    #[tokio::test]
    async fn store_delta_quic_and_tcp_slow_peer_does_not_block_concurrent_peers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create blobs dir");

        let payload_a = deterministic_binary(64 * 1024, 0x4802_0000_0000_0001);
        let payload_b = deterministic_binary(64 * 1024, 0x4802_0000_0000_0002);
        let digest_a = write_store_blob(&store_dir, &payload_a);
        let digest_b = write_store_blob(&store_dir, &payload_b);

        // Part A: QUIC `--max-concurrent-peers 2 --max-requests 3`.
        // Hold Peer #1 open idle while Peer #2 completes a 2-object sync AND Peer #3 completes a
        // 1-object pull, proving zero head-of-line blocking AND bounded permit reuse (`peak == 2`).
        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind slow-peer QUIC server");
        let quic_addr = quic_server.local_addr();
        let quic_addr_str = quic_addr.to_string();
        let quic_ep_id = quic_server.endpoint_id();
        let quic_ep_hex = quic_server.endpoint_id_hex();

        let quic_cfg = StoreDeltaServeConfig {
            listen: quic_addr_str.clone(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(3),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: 2,
            stats_interval_secs: None,
        };
        let quic_server_task = tokio::spawn(async move { serve_on_quic_server(quic_server, &quic_cfg).await });

        // Open Peer #1 and keep it completely idle (no streams opened, not closed yet).
        let slow_quic_peer = connect_quic_alpn_session(quic_addr, quic_ep_id, IROH_DELTA_ALPN)
            .await
            .expect("slow QUIC peer handshake must succeed");

        let peer2_manifest = dir.path().join("peer2-manifest.json");
        let peer2_out_a = dir.path().join("peer2/a.bin");
        let peer2_out_b = dir.path().join("peer2/b.bin");
        let manifest_entries = vec![
            StoreDeltaSyncManifestEntry {
                object_id: digest_a.clone(),
                basis: None,
                output: peer2_out_a.clone(),
            },
            StoreDeltaSyncManifestEntry {
                object_id: digest_b.clone(),
                basis: None,
                output: peer2_out_b.clone(),
            },
        ];
        fs::write(&peer2_manifest, serde_json::to_vec(&manifest_entries).expect("encode manifest"))
            .expect("write manifest");

        let started = std::time::Instant::now();
        let peer2_report = execute_sync(&StoreDeltaSyncConfig {
            addr: quic_addr_str.clone(),
            manifest: Some(peer2_manifest),
            from_catalog: None,
            output_dir: None,
            basis_dir: None,
            basis_from_store: false,
            system: None,
            packages: Vec::new(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(quic_ep_hex.clone()),
            max_payload_bytes: None,
            min_savings_bps: None,
            concurrency: 2,
            import_store: false,
        })
        .await
        .expect("Peer #2 QUIC sync must complete cleanly while Peer #1 is held open idle");
        assert_eq!(peer2_report.total_objects, 2);
        assert_eq!(fs::read(&peer2_out_a).expect("read peer2 a"), payload_a);
        assert_eq!(fs::read(&peer2_out_b).expect("read peer2 b"), payload_b);

        // Peer #3 reuses permit #2 while Peer #1 is STILL held open idle.
        let peer3_out_a = dir.path().join("peer3/a.bin");
        let peer3_report = execute_pull(&StoreDeltaPullConfig {
            from: quic_addr_str,
            target_digest: digest_a.clone(),
            output: peer3_out_a.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(quic_ep_hex),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("Peer #3 QUIC pull must complete cleanly while Peer #1 is still held open idle");
        assert_eq!(peer3_report.target_blake3, digest_a);
        assert_eq!(fs::read(&peer3_out_a).expect("read peer3 a"), payload_a);

        // Both Peer #2 and Peer #3 finished far faster than PEER_DELTA_IO_TIMEOUT_SECS (30s) while
        // Peer #1 was still connected!
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "concurrent peers must not be blocked by idle Peer #1 (elapsed {:?})",
            started.elapsed()
        );

        slow_quic_peer.close_gracefully(0, b"slow-peer-done").await;

        let quic_report = quic_server_task
            .await
            .expect("join QUIC slow-peer server")
            .expect("QUIC slow-peer server must exit cleanly");
        assert_eq!(quic_report.accepted_connections, 3);
        assert_eq!(quic_report.served_requests, 3);
        assert_eq!(quic_report.failed_requests, 0);
        assert_eq!(quic_report.max_concurrent_peers, Some(2));
        assert_eq!(quic_report.peak_concurrent_peers, Some(2));

        // Part B: TCP `--max-concurrent-peers 2 --max-requests 2`.
        // Hold idle TCP Peer #1 open while TCP Peer #2 completes a full pull without blocking.
        let tcp_listener = bind_delta_listener("127.0.0.1:0").await.expect("bind slow-peer TCP listener");
        let tcp_addr = tcp_listener.local_addr().expect("tcp local addr").to_string();
        let tcp_cfg = StoreDeltaServeConfig {
            listen: tcp_addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: Some(2),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: 2,
            stats_interval_secs: None,
        };
        let tcp_server_task = tokio::spawn(async move { serve_on_listener(tcp_listener, &tcp_cfg).await });

        let slow_tcp_peer = TcpStream::connect(&tcp_addr).await.expect("connect idle slow TCP peer");
        let tcp_started = std::time::Instant::now();
        let tcp_out_b = dir.path().join("tcp-peer2/b.bin");
        let tcp_pull = execute_pull(&StoreDeltaPullConfig {
            from: tcp_addr,
            target_digest: digest_b.clone(),
            output: tcp_out_b.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("TCP Peer #2 must complete cleanly while TCP Peer #1 is held open idle");
        assert_eq!(tcp_pull.target_blake3, digest_b);
        assert_eq!(fs::read(&tcp_out_b).expect("read tcp peer2 b"), payload_b);
        assert!(
            tcp_started.elapsed() < Duration::from_secs(10),
            "TCP Peer #2 must not be head-of-line blocked by idle TCP Peer #1 (elapsed {:?})",
            tcp_started.elapsed()
        );
        drop(slow_tcp_peer);

        let tcp_report = tcp_server_task
            .await
            .expect("join TCP slow-peer server")
            .expect("TCP slow-peer server must exit cleanly");
        assert_eq!(tcp_report.accepted_connections, 2);
        assert_eq!(tcp_report.served_requests, 1);
        assert_eq!(tcp_report.failed_requests, 1);
        assert_eq!(tcp_report.max_concurrent_peers, Some(2));
        assert_eq!(tcp_report.peak_concurrent_peers, Some(2));
    }

    #[tokio::test]
    async fn store_delta_serve_single_flight_barrier_guarantees_lru_before_release_and_coalescing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create blobs dir");

        let payload = Arc::new(deterministic_binary(128 * 1024, 0x5101_0000_0000_0001));
        let digest = *blake3::hash(payload.as_slice()).as_bytes();

        let backend = Arc::new(StoreServeBackend {
            store_dir: Some(store_dir),
            catalog: None,
            nar_cache: Some(Mutex::new(VerifiedNarLruCache::from_mib(16))),
            in_flight_exports: Mutex::new(HashMap::new()),
            single_flight_coalesced: AtomicU64::new(0),
        });

        // Leader acquires the cold slot first.
        let leader_guard = match backend.acquire_cached_or_single_flight(digest).await {
            SingleFlightAcquire::Leader(Some(guard)) => guard,
            _ => panic!("first cold caller must become single-flight leader"),
        };

        // Spawn 2 followers that must subscribe to the leader's in-flight slot before release.
        let follower_ready = Arc::new(tokio::sync::Barrier::new(3));
        let mut follower_tasks = Vec::new();
        for _ in 0..2usize {
            let b = Arc::clone(&backend);
            let ready = Arc::clone(&follower_ready);
            follower_tasks.push(tokio::spawn(async move {
                ready.wait().await;
                match b.acquire_cached_or_single_flight(digest).await {
                    SingleFlightAcquire::Resolved(received) => received,
                    SingleFlightAcquire::Leader(_) => {
                        panic!("follower must resolve directly via single-flight Ready");
                    }
                }
            }));
        }
        follower_ready.wait().await;

        // Wait until both followers have subscribed to the watch channel (receiver_count == 2).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while leader_guard.sender.receiver_count() < 2 {
            assert!(tokio::time::Instant::now() < deadline, "followers did not subscribe in time");
            tokio::task::yield_now().await;
        }

        // Complete the leader: inserts into VerifiedNarLruCache BEFORE removing from
        // in_flight_exports and broadcasting Ready(payload).
        leader_guard.complete_with_payload(&payload);

        for task in follower_tasks {
            let received = task.await.expect("join follower task");
            assert_eq!(received.as_slice(), payload.as_slice());
        }

        // Followers received the payload directly from single-flight without double-counting as
        // VerifiedNarLruCache hits.
        assert_eq!(backend.single_flight_coalesced_count(), 2);
        assert_eq!(backend.nar_cache_stats().expect("cache enabled").hits, 0);

        // Immediately after completion, a 4th caller MUST observe a VerifiedNarLruCache hit
        // (zero window between in_flight_exports removal and LRU visibility).
        let fourth = backend.acquire_cached_or_single_flight(digest).await;
        let SingleFlightAcquire::Resolved(cached) = fourth else {
            panic!("post-completion caller must immediately hit VerifiedNarLruCache");
        };
        assert_eq!(cached.as_slice(), payload.as_slice());
        assert_eq!(backend.single_flight_coalesced_count(), 2);
        assert_eq!(backend.nar_cache_stats().expect("cache enabled").hits, 1);
    }

    #[tokio::test]
    async fn store_delta_quic_serve_barrier_cold_single_flight_coalescing_target_and_basis_exact_exports() {
        let dir = tempfile::tempdir().expect("tempdir");

        let server_target = StoreImportTarget {
            output_dir: dir.path().join("server-mantle-store"),
            state_dir: dir.path().join("server-mantle-state"),
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };

        // 4 cold targets + 2 cold previous-generation bases = 6 unique NARs in real redb+castore.
        let pkga_sp = StorePath::<String>::from_name_and_digest_fixed("sf-pkga-1.0", [0xb1; 20]).expect("pkga sp");
        let pkgb_old_sp =
            StorePath::<String>::from_name_and_digest_fixed("sf-pkgb-1.0", [0xb2; 20]).expect("pkgb old sp");
        let pkgb_new_sp =
            StorePath::<String>::from_name_and_digest_fixed("sf-pkgb-2.0", [0xb3; 20]).expect("pkgb new sp");
        let pkgc_sp = StorePath::<String>::from_name_and_digest_fixed("sf-pkgc-1.0", [0xb4; 20]).expect("pkgc sp");
        let pkgd_old_sp =
            StorePath::<String>::from_name_and_digest_fixed("sf-pkgd-1.0", [0xb5; 20]).expect("pkgd old sp");
        let pkgd_new_sp =
            StorePath::<String>::from_name_and_digest_fixed("sf-pkgd-2.0", [0xb6; 20]).expect("pkgd new sp");

        let pkga_payload = deterministic_binary(384 * 1024, 0x5102_0000_0000_0001);
        let pkgb_old_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x5102_0000_0000_0002);
        let mut pkgb_new_payload = pkgb_old_payload.clone();
        pkgb_new_payload[SAMPLE_PAYLOAD_BYTES / 2] ^= 0x55;
        let pkgc_payload = deterministic_binary(320 * 1024, 0x5102_0000_0000_0003);
        let pkgd_old_payload = deterministic_binary(SAMPLE_PAYLOAD_BYTES, 0x5102_0000_0000_0004);
        let mut pkgd_new_payload = pkgd_old_payload.clone();
        pkgd_new_payload[SAMPLE_PAYLOAD_BYTES / 3] ^= 0xaa;

        let (pkga_nar, _a_sha, pkga_sri, pkga_b3) =
            build_real_catalog_nar_bytes(&[("pkga.bin", &pkga_payload, true)]).await;
        let (pkgb_old_nar, _bo_sha, pkgb_old_sri, pkgb_old_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_old_payload, true)]).await;
        let (pkgb_new_nar, _bn_sha, pkgb_new_sri, pkgb_new_b3) =
            build_real_catalog_nar_bytes(&[("pkgb.bin", &pkgb_new_payload, true)]).await;
        let (pkgc_nar, _c_sha, pkgc_sri, pkgc_b3) =
            build_real_catalog_nar_bytes(&[("pkgc.bin", &pkgc_payload, false)]).await;
        let (pkgd_old_nar, _do_sha, pkgd_old_sri, pkgd_old_b3) =
            build_real_catalog_nar_bytes(&[("pkgd.bin", &pkgd_old_payload, true)]).await;
        let (pkgd_new_nar, _dn_sha, pkgd_new_sri, pkgd_new_b3) =
            build_real_catalog_nar_bytes(&[("pkgd.bin", &pkgd_new_payload, true)]).await;

        populate_mantle_store_nars(&server_target, &dir.path().join("seed-staging"), &[
            (&pkga_sp, &pkga_nar, &pkga_b3, &pkga_sri),
            (&pkgb_old_sp, &pkgb_old_nar, &pkgb_old_b3, &pkgb_old_sri),
            (&pkgb_new_sp, &pkgb_new_nar, &pkgb_new_b3, &pkgb_new_sri),
            (&pkgc_sp, &pkgc_nar, &pkgc_b3, &pkgc_sri),
            (&pkgd_old_sp, &pkgd_old_nar, &pkgd_old_b3, &pkgd_old_sri),
            (&pkgd_new_sp, &pkgd_new_nar, &pkgd_new_b3, &pkgd_new_sri),
        ])
        .await;

        let mut packages = BTreeMap::new();
        packages.insert("sf-pkga".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkga_sp.to_absolute_path(),
            blake3: test_blake3(&pkga_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkga_sri),
            outputs: Vec::new(),
        });
        packages.insert("sf-pkgb".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgb_new_sp.to_absolute_path(),
            blake3: test_blake3(&pkgb_new_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgb_new_sri),
            outputs: Vec::new(),
        });
        packages.insert("sf-pkgc".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgc_sp.to_absolute_path(),
            blake3: test_blake3(&pkgc_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgc_sri),
            outputs: Vec::new(),
        });
        packages.insert("sf-pkgd".to_string(), crunch_glue::capabilities::CatalogEntry {
            store_path: pkgd_new_sp.to_absolute_path(),
            blake3: test_blake3(&pkgd_new_b3),
            system: CatalogSystem::X86_64Linux,
            source_rev: SAMPLE_CATALOG_SOURCE_REV.to_string(),
            nar_hash: Some(pkgd_new_sri),
            outputs: Vec::new(),
        });
        let catalog = CatalogLock {
            schema_version: crunch_glue::capabilities::CATALOG_SCHEMA_VERSION,
            system: CatalogSystem::X86_64Linux,
            packages,
        };
        let catalog_path = dir.path().join("wave51-singleflight.catalog.json");
        fs::write(&catalog_path, serde_json::to_vec_pretty(&catalog).expect("encode catalog")).expect("write catalog");

        let basis_dir = dir.path().join("shared-basis");
        fs::create_dir_all(&basis_dir).expect("create shared basis dir");
        let pkgb_basis_path = basis_dir.join(pkgb_old_sp.to_string());
        let pkgd_basis_path = basis_dir.join(pkgd_old_sp.to_string());
        fs::write(&pkgb_basis_path, &pkgb_old_nar).expect("write pkgb old basis");
        fs::write(&pkgd_basis_path, &pkgd_old_nar).expect("write pkgd old basis");

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind single-flight QUIC server");
        let server_addr = quic_server.local_addr();
        let server_ep = quic_server.endpoint_id();
        let serve_cfg = StoreDeltaServeConfig {
            listen: server_addr.to_string(),
            store_dir: None,
            from_catalog: Some(catalog_path.clone()),
            system: Some("x86_64-linux".to_string()),
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: Some(12),
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 64,
            max_concurrent_peers: 4,
            stats_interval_secs: None,
        };
        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_store_target(quic_server, &serve_cfg, Some(&server_target)).await
        });

        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let negotiator = build_negotiator(None).expect("default negotiator");
        let limit_bytes = negotiator.transfer().max_payload_bytes();

        let pkga_digest = parse_blake3_hex(&pkga_b3).expect("pkga digest");
        let pkgb_digest = parse_blake3_hex(&pkgb_new_b3).expect("pkgb digest");
        let pkgc_digest = parse_blake3_hex(&pkgc_b3).expect("pkgc digest");
        let pkgd_digest = parse_blake3_hex(&pkgd_new_b3).expect("pkgd digest");

        let mut peer_handles = Vec::new();
        for peer_idx in 0..3usize {
            let peer_out = dir.path().join(format!("sf-peer-{peer_idx}"));
            fs::create_dir_all(&peer_out).expect("create peer out");
            let peer_barrier = Arc::clone(&barrier);
            let b_basis = pkgb_basis_path.clone();
            let d_basis = pkgd_basis_path.clone();
            let entries = vec![
                ValidatedSyncEntry {
                    package: Some("sf-pkga".to_string()),
                    store_path: None,
                    nar_hash: None,
                    object_id: pkga_b3.clone(),
                    target_digest: pkga_digest,
                    basis: None,
                    output: peer_out.join("pkga.nar"),
                },
                ValidatedSyncEntry {
                    package: Some("sf-pkgb".to_string()),
                    store_path: None,
                    nar_hash: None,
                    object_id: pkgb_new_b3.clone(),
                    target_digest: pkgb_digest,
                    basis: Some(b_basis),
                    output: peer_out.join("pkgb.nar"),
                },
                ValidatedSyncEntry {
                    package: Some("sf-pkgc".to_string()),
                    store_path: None,
                    nar_hash: None,
                    object_id: pkgc_b3.clone(),
                    target_digest: pkgc_digest,
                    basis: None,
                    output: peer_out.join("pkgc.nar"),
                },
                ValidatedSyncEntry {
                    package: Some("sf-pkgd".to_string()),
                    store_path: None,
                    nar_hash: None,
                    object_id: pkgd_new_b3.clone(),
                    target_digest: pkgd_digest,
                    basis: Some(d_basis),
                    output: peer_out.join("pkgd.nar"),
                },
            ];

            peer_handles.push(tokio::spawn(async move {
                // Establish QUIC handshake BEFORE waiting on the barrier so all 3 peers hit the
                // cold server's target + basis resolution simultaneously.
                let session = Arc::new(
                    connect_quic_alpn_session(server_addr, server_ep, IROH_DELTA_ALPN)
                        .await
                        .expect("peer QUIC handshake must succeed"),
                );
                peer_barrier.wait().await;

                let mut stream_tasks = JoinSet::new();
                for entry in entries {
                    let s = Arc::clone(&session);
                    stream_tasks.spawn(async move {
                        let mut stream = s.open_bi().await.expect("open QUIC bi stream");
                        let rep = sync_single_entry_over_stream(
                            &mut stream,
                            &entry,
                            negotiator,
                            DEFAULT_PEER_DELTA_MIN_SAVINGS_BPS,
                            limit_bytes,
                            "QUIC",
                        )
                        .await
                        .expect("sync stream must succeed");
                        let _ = stream.finish_send();
                        (entry.package.unwrap_or_default(), entry.output, rep)
                    });
                }

                let mut results = BTreeMap::new();
                while let Some(joined) = stream_tasks.join_next().await {
                    let (pkg, output, rep) = joined.expect("join stream task");
                    results.insert(pkg, (output, rep));
                }
                session.close_and_wait_idle(0, b"done").await;
                results
            }));
        }

        for (peer_idx, handle) in peer_handles.into_iter().enumerate() {
            let results = handle.await.expect("join peer task");
            assert_eq!(results.len(), 4, "peer {peer_idx} must complete all 4 objects");
            assert_eq!(results["sf-pkga"].1.mode, PeerDeltaTransferMode::FullBlob);
            assert_eq!(results["sf-pkgb"].1.mode, PeerDeltaTransferMode::VerifiedDelta);
            assert_eq!(results["sf-pkgc"].1.mode, PeerDeltaTransferMode::FullBlob);
            assert_eq!(results["sf-pkgd"].1.mode, PeerDeltaTransferMode::VerifiedDelta);
            assert_eq!(fs::read(&results["sf-pkga"].0).expect("read pkga"), pkga_nar);
            assert_eq!(fs::read(&results["sf-pkgb"].0).expect("read pkgb"), pkgb_new_nar);
            assert_eq!(fs::read(&results["sf-pkgc"].0).expect("read pkgc"), pkgc_nar);
            assert_eq!(fs::read(&results["sf-pkgd"].0).expect("read pkgd"), pkgd_new_nar);
        }

        let serve_report = server_task
            .await
            .expect("join single-flight QUIC server")
            .expect("single-flight QUIC server must exit cleanly after 12 requests");
        assert_eq!(serve_report.accepted_connections, 3);
        assert_eq!(serve_report.served_requests, 12);
        assert_eq!(serve_report.failed_requests, 0);
        // EXACT 1 export per unique digest (4 targets + 2 previous-gen bases = 6), ZERO duplicates!
        assert_eq!(
            serve_report.store_backed_exports,
            Some(6),
            "expected exact 6 store_backed_exports across 3 barrier-released peers, got {:?}",
            serve_report.store_backed_exports
        );
        let coalesced = serve_report.single_flight_coalesced.expect("single_flight_coalesced must be reported");
        let hits = serve_report.nar_cache_hits.expect("nar_cache_hits must be reported");
        assert_eq!(
            coalesced + hits,
            12,
            "expected exact single_flight_coalesced ({coalesced}) + nar_cache_hits ({hits}) == 12"
        );
        assert!(coalesced >= 1, "expected barrier-released cold peers to trigger single-flight coalescing");

        let serve_json: serde_json::Value =
            serde_json::from_str(&render_serve_report(&serve_report, true).expect("render serve JSON"))
                .expect("parse serve JSON");
        assert_eq!(serve_json["store_backed_exports"], 6);
        assert_eq!(serve_json["single_flight_coalesced"], coalesced);
        assert_eq!(serve_json["nar_cache_hits"], hits);
    }

    #[tokio::test]
    async fn store_delta_serve_stats_interval_cli_validation_and_periodic_jsonl_telemetry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create store dir");

        // 1. Default `--stats-interval-secs` is `None`.
        let default_args = parse_cli(&[
            "mantle",
            "store",
            "delta",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--store-dir",
            store_dir.to_str().expect("utf8 store_dir"),
        ]);
        let crate::Command::Store {
            action:
                crate::StoreAction::Delta {
                    action:
                        StoreDeltaAction::Serve {
                            stats_interval_secs, ..
                        },
                },
        } = default_args.command
        else {
            panic!("expected StoreDeltaAction::Serve");
        };
        assert_eq!(stats_interval_secs, None);

        // 2. Valid boundaries (`1` and `86400`) parse and pass serve config validation.
        for valid_secs in [MIN_SERVE_STATS_INTERVAL_SECS, MAX_SERVE_STATS_INTERVAL_SECS] {
            let secs_str = valid_secs.to_string();
            let parsed = parse_cli(&[
                "mantle",
                "store",
                "delta",
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--store-dir",
                store_dir.to_str().expect("utf8 store_dir"),
                "--stats-interval-secs",
                &secs_str,
            ]);
            let crate::Command::Store {
                action:
                    crate::StoreAction::Delta {
                        action:
                            StoreDeltaAction::Serve {
                                stats_interval_secs: parsed_secs,
                                ..
                            },
                    },
            } = parsed.command
            else {
                panic!("expected StoreDeltaAction::Serve");
            };
            assert_eq!(parsed_secs, Some(valid_secs));
            let cfg = StoreDeltaServeConfig {
                listen: "127.0.0.1:0".to_string(),
                store_dir: Some(store_dir.clone()),
                from_catalog: None,
                system: None,
                transport: StoreDeltaTransport::Quic,
                secret_key_file: None,
                max_requests: Some(1),
                max_payload_bytes: None,
                min_savings_bps: None,
                nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
                max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
                stats_interval_secs: parsed_secs,
            };
            validate_serve_config(&cfg).expect("valid --stats-interval-secs must pass validation");
        }

        // 3. `0` and `86401` fail closed BEFORE binding any socket or opening StoreHandle.
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("bind occupied port");
        let occupied_addr = occupied.local_addr().expect("occupied local addr").to_string();
        let bogus_state = dir.path().join("stats-blocker");
        fs::write(&bogus_state, b"blocker").expect("write store blocker");
        let bogus_target = StoreImportTarget {
            output_dir: dir.path().join("bogus-out"),
            state_dir: bogus_state,
            backend: crunch_store::StoreBackend::Snix,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: None,
        };
        for invalid_secs in [0u64, MAX_SERVE_STATS_INTERVAL_SECS + 1] {
            let err = execute_serve_with_store_target(
                &StoreDeltaServeConfig {
                    listen: occupied_addr.clone(),
                    store_dir: Some(store_dir.clone()),
                    from_catalog: None,
                    system: None,
                    transport: StoreDeltaTransport::Tcp,
                    secret_key_file: None,
                    max_requests: Some(1),
                    max_payload_bytes: None,
                    min_savings_bps: None,
                    nar_cache_mb: DEFAULT_SERVE_NAR_CACHE_MB,
                    max_concurrent_peers: DEFAULT_SERVE_MAX_CONCURRENT_PEERS,
                    stats_interval_secs: Some(invalid_secs),
                },
                Some(&bogus_target),
            )
            .await
            .expect_err("out-of-range --stats-interval-secs must fail closed before bind/store open");
            let msg = err.to_string();
            assert!(msg.contains("--stats-interval-secs must be within 1..=86400"), "{msg}");
            assert!(!msg.contains("binding store delta"), "{msg}");
            assert!(!msg.contains("opening store"), "{msg}");
        }
        drop(occupied);

        // 4. Periodic 1-line JSONL stats snapshots emit while serving and cancel cleanly on shutdown.
        let payload = deterministic_binary(64 * 1024, 0x5103_0000_0000_0001);
        let digest = write_store_blob(&store_dir, &payload);

        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind stats QUIC server");
        let addr = quic_server.local_addr();
        let ep_id = quic_server.endpoint_id();
        let ep_hex = quic_server.endpoint_id_hex();
        let serve_cfg = StoreDeltaServeConfig {
            listen: addr.to_string(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: None,
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 32,
            max_concurrent_peers: 4,
            stats_interval_secs: Some(1),
        };
        let backing = prepare_serve_backing(&serve_cfg, None).await.expect("prepare backing");

        let captured_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = Arc::clone(&captured_lines);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let controls = ServeRuntimeControls {
            shutdown_rx: Some(shutdown_rx),
            stats_interval: Some(Duration::from_millis(35)),
            stats_sink: Some(Box::new(move |line| {
                sink_lines.lock().expect("lock captured lines").push(line);
            })),
        };

        let server_task = tokio::spawn(async move {
            serve_on_quic_server_with_controls(quic_server, &serve_cfg, backing, controls).await
        });

        // Connect an active peer AND complete 2 pulls so cache hit + active_peers appear in stats.
        let idle_peer = connect_quic_alpn_session(addr, ep_id, IROH_DELTA_ALPN).await.expect("connect active peer");
        for idx in 0..2usize {
            let out = dir.path().join(format!("stats-pull-{idx}.bin"));
            let pull_rep = execute_pull(&StoreDeltaPullConfig {
                from: addr.to_string(),
                target_digest: digest.clone(),
                output: out,
                transport: StoreDeltaTransport::Quic,
                endpoint_id: Some(ep_hex.clone()),
                base: None,
                max_payload_bytes: None,
                min_savings_bps: None,
            })
            .await
            .expect("stats test pull must succeed");
            assert!(pull_rep.is_verified);
        }

        // Wait until at least 2 periodic JSONL snapshots have been emitted after the 2 pulls.
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ready = {
                let guard = captured_lines.lock().expect("lock lines");
                guard.len() >= 2
                    && guard.iter().any(|line| {
                        serde_json::from_str::<StoreDeltaServeStatsSnapshot>(line)
                            .is_ok_and(|snap| snap.served_requests >= 2 && snap.active_peers >= 1)
                    })
            };
            if ready {
                break;
            }
            assert!(tokio::time::Instant::now() < wait_deadline, "timed out waiting for periodic JSONL stats ticks");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Trigger graceful shutdown and verify the reporter stops cleanly with zero trailing lines.
        let _ = shutdown_tx.send(true);
        let report = server_task.await.expect("join stats server").expect("stats server must shut down cleanly");
        idle_peer.close_gracefully(0, b"done").await;

        let count_at_shutdown = captured_lines.lock().expect("lock lines").len();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let count_after_wait = captured_lines.lock().expect("lock lines").len();
        assert_eq!(count_at_shutdown, count_after_wait, "stats interval task must be cancelled cleanly on shutdown");

        let lines = captured_lines.lock().expect("lock lines").clone();
        assert!(lines.len() >= 2);
        let mut saw_live_served = false;
        for line in &lines {
            assert!(line.ends_with('\n'), "JSONL line must end with newline: {line:?}");
            assert_eq!(line.matches('\n').count(), 1, "JSONL snapshot must be strictly 1 line: {line:?}");
            let raw: serde_json::Value = serde_json::from_str(line).expect("parse JSONL snapshot value");
            assert_eq!(raw["schema"], SERVE_STATS_SCHEMA);
            for required_key in [
                "schema",
                "accepted_connections",
                "served_requests",
                "failed_requests",
                "active_peers",
                "peak_concurrent_peers",
                "nar_cache_hits",
                "nar_cache_evictions",
                "single_flight_coalesced",
            ] {
                assert!(raw.get(required_key).is_some(), "missing stats key '{required_key}' in {line}");
            }
            let snap: StoreDeltaServeStatsSnapshot = serde_json::from_str(line).expect("deserialize snapshot struct");
            assert_eq!(snap.schema, SERVE_STATS_SCHEMA);
            if snap.served_requests == 2 && snap.nar_cache_hits == Some(1) && snap.active_peers >= 1 {
                saw_live_served = true;
            }
        }
        assert!(saw_live_served, "expected live periodic snapshot with served_requests=2 & nar_cache_hits=1");
        assert_eq!(report.served_requests, 2);
        assert_eq!(report.nar_cache_hits, Some(1));
        assert_eq!(report.single_flight_coalesced, Some(0));
    }

    #[tokio::test]
    async fn store_delta_serve_graceful_shutdown_drains_peers_and_flushes_final_report() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("blobs");
        fs::create_dir_all(&store_dir).expect("create blobs dir");

        let payload = deterministic_binary(64 * 1024, 0x5104_0000_0000_0001);
        let digest = write_store_blob(&store_dir, &payload);

        // Part A: QUIC unlimited daemon (`max_requests: None`) shut down gracefully.
        let quic_server = bind_quic_delta_server("127.0.0.1:0", None).expect("bind shutdown QUIC server");
        let quic_addr = quic_server.local_addr();
        let quic_ep_id = quic_server.endpoint_id();
        let quic_ep_hex = quic_server.endpoint_id_hex();
        let quic_cfg = StoreDeltaServeConfig {
            listen: quic_addr.to_string(),
            store_dir: Some(store_dir.clone()),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Quic,
            secret_key_file: None,
            max_requests: None,
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 32,
            max_concurrent_peers: 4,
            stats_interval_secs: None,
        };
        let quic_backing = prepare_serve_backing(&quic_cfg, None).await.expect("prepare quic backing");
        let (quic_shutdown_tx, quic_shutdown_rx) = tokio::sync::watch::channel(false);
        let quic_controls = ServeRuntimeControls {
            shutdown_rx: Some(quic_shutdown_rx),
            stats_interval: None,
            stats_sink: None,
        };
        let quic_task = tokio::spawn(async move {
            serve_on_quic_server_with_controls(quic_server, &quic_cfg, quic_backing, quic_controls).await
        });

        // Open an idle peer and complete one real pull while the server runs in unlimited mode.
        let quic_idle = connect_quic_alpn_session(quic_addr, quic_ep_id, IROH_DELTA_ALPN)
            .await
            .expect("connect idle QUIC peer");
        let quic_out = dir.path().join("graceful-quic.bin");
        let quic_pull = execute_pull(&StoreDeltaPullConfig {
            from: quic_addr.to_string(),
            target_digest: digest.clone(),
            output: quic_out.clone(),
            transport: StoreDeltaTransport::Quic,
            endpoint_id: Some(quic_ep_hex),
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("QUIC pull before shutdown must succeed");
        assert!(quic_pull.is_verified);
        assert_eq!(fs::read(&quic_out).expect("read quic out"), payload);

        let shutdown_started = std::time::Instant::now();
        let _ = quic_shutdown_tx.send(true);
        let quic_report = quic_task
            .await
            .expect("join graceful QUIC server")
            .expect("graceful QUIC shutdown must return clean report");
        quic_idle.close_gracefully(0, b"shutdown-ack").await;
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(5),
            "QUIC graceful shutdown took too long: {:?}",
            shutdown_started.elapsed()
        );
        assert_eq!(quic_report.served_requests, 1);
        assert_eq!(quic_report.failed_requests, 0);
        let quic_json_text = render_serve_report(&quic_report, true).expect("render final QUIC JSON report");
        let quic_json: serde_json::Value = serde_json::from_str(&quic_json_text).expect("parse final QUIC JSON");
        assert_eq!(quic_json["action"], "serve");
        assert_eq!(quic_json["served_requests"], 1);

        // Part B: TCP unlimited daemon (`max_requests: None`) shut down gracefully.
        let tcp_listener = bind_delta_listener("127.0.0.1:0").await.expect("bind shutdown TCP listener");
        let tcp_addr = tcp_listener.local_addr().expect("tcp local addr").to_string();
        let tcp_cfg = StoreDeltaServeConfig {
            listen: tcp_addr.clone(),
            store_dir: Some(store_dir),
            from_catalog: None,
            system: None,
            transport: StoreDeltaTransport::Tcp,
            secret_key_file: None,
            max_requests: None,
            max_payload_bytes: None,
            min_savings_bps: None,
            nar_cache_mb: 32,
            max_concurrent_peers: 4,
            stats_interval_secs: None,
        };
        let tcp_backing = prepare_serve_backing(&tcp_cfg, None).await.expect("prepare tcp backing");
        let (tcp_shutdown_tx, tcp_shutdown_rx) = tokio::sync::watch::channel(false);
        let tcp_controls = ServeRuntimeControls {
            shutdown_rx: Some(tcp_shutdown_rx),
            stats_interval: None,
            stats_sink: None,
        };
        let tcp_task = tokio::spawn(async move {
            serve_on_listener_with_controls(tcp_listener, &tcp_cfg, tcp_backing, tcp_controls).await
        });

        let tcp_out = dir.path().join("graceful-tcp.bin");
        let tcp_pull = execute_pull(&StoreDeltaPullConfig {
            from: tcp_addr,
            target_digest: digest,
            output: tcp_out.clone(),
            transport: StoreDeltaTransport::Tcp,
            endpoint_id: None,
            base: None,
            max_payload_bytes: None,
            min_savings_bps: None,
        })
        .await
        .expect("TCP pull before shutdown must succeed");
        assert!(tcp_pull.is_verified);
        assert_eq!(fs::read(&tcp_out).expect("read tcp out"), payload);

        let tcp_shutdown_started = std::time::Instant::now();
        let _ = tcp_shutdown_tx.send(true);
        let tcp_report = tcp_task
            .await
            .expect("join graceful TCP server")
            .expect("graceful TCP shutdown must return clean report");
        assert!(
            tcp_shutdown_started.elapsed() < Duration::from_secs(5),
            "TCP graceful shutdown took too long: {:?}",
            tcp_shutdown_started.elapsed()
        );
        assert_eq!(tcp_report.served_requests, 1);
        assert_eq!(tcp_report.failed_requests, 0);
        let tcp_json_text = render_serve_report(&tcp_report, true).expect("render final TCP JSON report");
        let tcp_json: serde_json::Value = serde_json::from_str(&tcp_json_text).expect("parse final TCP JSON");
        assert_eq!(tcp_json["action"], "serve");
        assert_eq!(tcp_json["served_requests"], 1);
    }

    #[test]
    fn store_delta_catalog_waist_admits_mantle_store_natively_and_fails_closed() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let valid_b3 = encode_digest_hex(blake3::hash(b"mantle-native-payload").as_bytes());
        let mantle_basename = "0123456789abcdfghijklmnpqrsvwxyz-mantle-pkg-1.0";
        let mantle_path = format!("/mantle/store/{mantle_basename}");

        assert_eq!(
            extract_safe_store_basename("mantle-pkg", &mantle_path).expect("mantle path must be admitted"),
            mantle_basename
        );
        for bad in [
            "/mantle/store/",
            "/mantle/store//0123456789abcdfghijklmnpqrsvwxyz-mantle-pkg-1.0",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-mantle-pkg-1.0/",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-../escape",
            "/mantle/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-badhash",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-pkg\0nul",
        ] {
            assert!(extract_safe_store_basename("bad", bad).is_err(), "must reject {bad:?}");
        }

        let catalog_path = dir.path().join("mantle-catalog.json");
        let catalog_json = format!(
            r#"{{
  "schema_version": 1,
  "system": "X86_64Linux",
  "packages": {{
    "mantle-pkg": {{
      "store_path": "{mantle_path}",
      "blake3": "{valid_b3}",
      "system": "X86_64Linux",
      "source_rev": "{SAMPLE_CATALOG_SOURCE_REV}"
    }}
  }}
}}"#
        );
        fs::write(&catalog_path, catalog_json).expect("write mantle catalog");
        let index = load_catalog_serve_index(
            &catalog_path,
            Some(CatalogSystem::X86_64Linux),
            crunch_store::store_prefix::MANTLE_STORE_ROOT,
        )
        .expect("load_catalog_serve_index must accept /mantle/store catalog natively");
        assert_eq!(index.entries.len(), 1);
        let entry = index.entries.values().next().expect("entry");
        assert_eq!(entry.store_path.to_absolute_path_with_prefix("/mantle/store"), mantle_path);
    }
}
