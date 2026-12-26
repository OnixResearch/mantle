//! Authoritative Mantle Iroh 1.5.0 mesh crate.
//!
//! Owns:
//! - [`store_mesh`]: Bao-verified `iroh-blobs` store & generation mesh (`/onix/store-blobs/1`,
//!   `/onix/store-lookup/1`, `onix.store-have.v1`).
//! - [`eval_cache_mesh`]: Fleet-shared BLAKE3 eval-cache & drvcs-proof mesh (`/onix/eval-cache/1`).
//! - [`ticket_share`]: Live P2P `BlobTicket` sharing & Bao-verified pulling (`mantle share` /
//!   `mantle pull`).
//! - [`UnifiedMeshNode`]: Single live Iroh `Endpoint` + `Router` serving all four Mantle mesh
//!   protocols simultaneously (`mantle serve mesh`).
//! - [`load_iroh_fleet_summary`]: Read-only, non-fatal `/etc/kiln/iroh-fleet.json`
//!   (`onix.iroh-fleet.v1`) fleet peer visibility for `mantle status`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::fs::{self};
use std::io::Read;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use iroh::Endpoint;
pub use iroh::EndpointAddr;
pub use iroh::EndpointId;
use iroh::RelayMode;
pub use iroh::SecretKey;
pub use iroh::TransportAddr;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::Connection;
use iroh::endpoint::RecvStream;
use iroh::endpoint::SendStream;
use iroh::endpoint::VarInt;
use iroh::endpoint::presets;
use iroh::protocol::AcceptError;
use iroh::protocol::Router;
use iroh_blobs::Hash;
use iroh_blobs::api::TempTag;
use iroh_blobs::store::mem::MemStore;
use iroh_gossip::Gossip;
use iroh_smol_kv::Client as KvClient;
use iroh_smol_kv::Config as KvConfig;
use iroh_smol_kv::ExpiryConfig;
use iroh_smol_kv::WriteScope;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

pub mod bao_outboard_cas;
pub mod bao_pagefault;
pub mod bao_range_stream;
pub mod drvcs_bridge;
pub mod eval_cache_mesh;
pub mod fleet_memo_crdt;
pub mod remote_build_mesh;
pub mod rust_cache_mesh;
pub mod self_populating_store;
pub mod store_mesh;
pub mod streaming_remote_build;
pub mod striped_swarm;
pub mod ticket_share;

pub use bao_outboard_cas::BAO_BLOCK_SIZE;
pub use bao_outboard_cas::BAO_CHUNK_LOG;
pub use bao_outboard_cas::BAO_CHUNKS_PER_GROUP;
pub use bao_outboard_cas::BAO_GROUP_BYTES;
pub use bao_outboard_cas::BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES;
pub use bao_outboard_cas::BaoCasStore;
pub use bao_outboard_cas::BaoIngestReceipt;
pub use bao_outboard_cas::BaoRangePeer;
pub use bao_outboard_cas::CasBaoPeer;
pub use bao_outboard_cas::OpenedBaoOutboard;
pub use bao_outboard_cas::StripedPullPlan;
pub use bao_outboard_cas::StripedPullReport;
pub use bao_outboard_cas::VerifiedRangeSlice;
pub use bao_outboard_cas::striped_pull_verified;
pub use bao_pagefault::BaoPageFaultError;
pub use bao_pagefault::ElfPrefetchPlan;
pub use bao_pagefault::MAX_ELF_DT_NEEDED;
pub use bao_pagefault::MAX_ELF_DYNAMIC_ENTRIES;
pub use bao_pagefault::MAX_ELF_PHDRS;
pub use bao_pagefault::MAX_ELF_PREFETCH_GROUPS_PER_SEGMENT;
pub use bao_pagefault::MAX_ELF_PREFETCH_TOTAL_BYTES;
pub use bao_pagefault::MAX_ELF_PREFETCH_WINDOWS;
pub use bao_pagefault::VerifiedBaoRangePage;
pub use bao_pagefault::fetch_verified_bao_page;
pub use bao_pagefault::fetch_verified_bao_page_with_endpoint;
pub use bao_pagefault::fetch_verified_bao_page_with_options;
pub use bao_pagefault::inspect_elf_prefetch_plan;
pub use bao_pagefault::plan_elf_prefetch_ranges;
pub use bao_pagefault::verify_bao_range_page;
pub use bao_range_stream::BAO_CHUNK_BYTES;
pub use bao_range_stream::BAO_CHUNK_GROUP_BYTES;
pub use bao_range_stream::BaoRangeError;
pub use bao_range_stream::DEFAULT_RANGE_FETCH_TIMEOUT;
pub use bao_range_stream::MAX_RANGE_FETCH_BYTES;
pub use bao_range_stream::RangeFetchResult;
pub use bao_range_stream::bind_range_client_endpoint;
pub use bao_range_stream::byte_range_to_chunk_range;
pub use bao_range_stream::fetch_bao_verified_byte_range;
pub use bao_range_stream::fetch_bao_verified_byte_range_with_endpoint;
pub use bao_range_stream::fetch_bao_verified_byte_range_with_endpoint_timeout;
pub use bao_range_stream::fetch_bao_verified_byte_range_with_options;
pub use bao_range_stream::parse_raw_blob_ticket;
pub use drvcs_bridge::ClosureSyncItem;
pub use drvcs_bridge::ClosureSyncReport;
pub use drvcs_bridge::DRVCS_EVAL_MEMO_SCHEMA;
pub use drvcs_bridge::DrvcsBridgeError;
pub use drvcs_bridge::DrvcsEvalMemoRecord;
pub use drvcs_bridge::DrvcsMemoQuery;
pub use drvcs_bridge::EarlyCutoffDecision;
pub use drvcs_bridge::EarlyCutoffLedger;
pub use drvcs_bridge::MAX_CLOSURE_SYNC_ITEMS;
pub use drvcs_bridge::MAX_DRVCS_ARTIFACT_BYTES;
pub use drvcs_bridge::MAX_DRVCS_MEMO_JSON_BYTES;
pub use drvcs_bridge::MAX_EARLY_CUTOFF_LEDGER_ENTRIES;
pub use drvcs_bridge::MAX_NIX_STORE_NAME_BYTES;
pub use drvcs_bridge::MaterializedSource;
pub use drvcs_bridge::SyncedClosureArtifact;
pub use drvcs_bridge::compute_drvcs_memo_key;
pub use drvcs_bridge::evaluate_early_cutoff;
pub use drvcs_bridge::evaluate_memo_early_cutoff;
pub use drvcs_bridge::fetch_drvcs_memo_verified;
pub use drvcs_bridge::format_drvcs_blake3_digest;
pub use drvcs_bridge::materialize_verified_atomic;
pub use drvcs_bridge::publish_drvcs_memo;
pub use drvcs_bridge::publish_drvcs_output;
pub use drvcs_bridge::store_path_basename;
pub use drvcs_bridge::strip_drvcs_blake3_prefix;
pub use drvcs_bridge::sync_closure_from_ranked_peers;
pub use drvcs_bridge::validate_strict_nix_store_path;
use eval_cache_mesh::BoundedEvalCacheStore;
use eval_cache_mesh::EVAL_CACHE_ALPN;
use eval_cache_mesh::EvalCacheMeshHandler;
use remote_build_mesh::REMOTE_BUILD_ALPN;
use remote_build_mesh::RemoteBuildMeshClient;
use remote_build_mesh::RemoteBuildMeshHandler;
use remote_build_mesh::RemoteBuildWorkerConfig;
use rust_cache_mesh::BoundedRustCacheMeshRegistry;
use rust_cache_mesh::RUST_CACHE_MESH_ALPN;
use rust_cache_mesh::RustCacheMeshClient;
use rust_cache_mesh::RustCacheMeshHandler;
use store_mesh::AllowlistedBlobsProtocol;
use store_mesh::AllowlistedGossipProtocol;
use store_mesh::IrohFleetConfig;
use store_mesh::LocalStoreCatalog;
use store_mesh::STORE_BLOBS_ALPN;
use store_mesh::STORE_LOOKUP_ALPN;
use store_mesh::StoreLookupProtocolHandler;
use store_mesh::StoreMeshConfig;
use store_mesh::StoreMeshError;
use store_mesh::StoreMeshPeerPolicy;
use store_mesh::wait_for_endpoint_addrs;
pub use ticket_share::DEFAULT_TICKET_TRANSFER_TIMEOUT;
pub use ticket_share::MAX_TICKET_BLOB_BYTES;
pub use ticket_share::PullBlobReport;
pub use ticket_share::SharedBlobHandle;
pub use ticket_share::TicketShareError;
pub use ticket_share::pull_blob_ticket_to_file;
pub use ticket_share::pull_blob_ticket_to_file_with_options;
pub use ticket_share::start_sharing_file_ticket;
pub use ticket_share::start_sharing_file_ticket_with_options;

/// Canonical lowercase hex length of a 32-byte BLAKE3 digest.
pub const BLAKE3_HEX_LEN: usize = 64;

/// Maximum byte size accepted when reading `/etc/kiln/iroh-fleet.json` for status summaries.
const MAX_FLEET_SUMMARY_JSON_BYTES: u64 = 1024 * 1024;

/// Return `true` iff `value` is a canonical 64-character lowercase hexadecimal BLAKE3 digest.
pub use crunch_remote_core::is_canonical_blake3_hex;
pub use mantle_store_contract::Blake3Hex;

/// Compute the canonical lowercase 64-hex BLAKE3 digest of `input`.
#[must_use]
pub fn blake3_hash_hex(input: &[u8]) -> String {
    blake3::hash(input).to_hex().to_string()
}

/// Decode a canonical lowercase 64-hex BLAKE3 digest into its 32-byte representation.
#[must_use]
pub fn parse_blake3_hex(hex: &str) -> Option<[u8; 32]> {
    parse_lower_hex_array(hex)
}

/// Decode a fixed-length canonical lowercase hexadecimal string into `[u8; N]`.
#[must_use]
pub(crate) fn parse_lower_hex_array<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 || !hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; N];
    for (idx, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[idx * 2..idx * 2 + 2], 16).ok()?;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Shared bounded length-prefixed JSON framing & incremental stream reading
// ---------------------------------------------------------------------------

const FRAME_HEADER_BYTES: usize = 4;
const INITIAL_STREAM_BUF_CAPACITY: usize = 64 * 1024;

/// Transport/framing error returned by shared length-prefixed mesh I/O helpers.
pub(crate) enum FramedIoError {
    Codec(String),
    FrameTooLarge { len: usize, max: usize },
    Transport(String),
    Protocol(String),
}

impl FramedIoError {
    pub(crate) fn map_into<E>(
        self,
        codec: impl FnOnce(String) -> E,
        too_large: impl FnOnce(usize, usize) -> E,
        transport: impl FnOnce(String) -> E,
        protocol: impl FnOnce(String) -> E,
    ) -> E {
        match self {
            Self::Codec(detail) => codec(detail),
            Self::FrameTooLarge { len, max } => too_large(len, max),
            Self::Transport(detail) => transport(detail),
            Self::Protocol(detail) => protocol(detail),
        }
    }
}

pub(crate) async fn read_exact_incremental(
    recv: &mut RecvStream,
    expected_len: usize,
) -> Result<Vec<u8>, FramedIoError> {
    let mut out = Vec::with_capacity(expected_len.min(INITIAL_STREAM_BUF_CAPACITY));
    let mut chunk = [0u8; 8192];
    while out.len() < expected_len {
        let remaining = expected_len.saturating_sub(out.len());
        let to_read = remaining.min(chunk.len());
        let Some(slice) = chunk.get_mut(..to_read) else {
            return Err(FramedIoError::Protocol("chunk slice calculation failed".to_owned()));
        };
        let Some(n) = recv.read(slice).await.map_err(|err| FramedIoError::Transport(err.to_string()))? else {
            return Err(FramedIoError::Transport(format!(
                "unexpected EOF after {} of {expected_len} frame bytes",
                out.len()
            )));
        };
        if n == 0 {
            return Err(FramedIoError::Transport("zero-byte read before frame completion".to_owned()));
        }
        let Some(filled) = slice.get(..n) else {
            return Err(FramedIoError::Protocol("read length exceeded chunk buffer".to_owned()));
        };
        out.extend_from_slice(filled);
    }
    Ok(out)
}

pub(crate) async fn write_json_frame<T: Serialize>(
    send: &mut SendStream,
    message: &T,
    max_frame_bytes: usize,
) -> Result<(), FramedIoError> {
    let payload = serde_json::to_vec(message).map_err(|err| FramedIoError::Codec(err.to_string()))?;
    if payload.len() > max_frame_bytes {
        return Err(FramedIoError::FrameTooLarge {
            len: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| FramedIoError::FrameTooLarge {
        len: payload.len(),
        max: max_frame_bytes,
    })?;
    send.write_all(&len_u32.to_be_bytes())
        .await
        .map_err(|err| FramedIoError::Transport(err.to_string()))?;
    send.write_all(&payload).await.map_err(|err| FramedIoError::Transport(err.to_string()))?;
    Ok(())
}

pub(crate) async fn read_json_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<T, FramedIoError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header).await.map_err(|err| FramedIoError::Transport(err.to_string()))?;
    let payload_len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| FramedIoError::FrameTooLarge {
        len: usize::MAX,
        max: max_frame_bytes,
    })?;
    if payload_len == 0 || payload_len > max_frame_bytes {
        return Err(FramedIoError::FrameTooLarge {
            len: payload_len,
            max: max_frame_bytes,
        });
    }
    let body = read_exact_incremental(recv, payload_len).await?;
    serde_json::from_slice(&body).map_err(|err| FramedIoError::Codec(err.to_string()))
}

// ---------------------------------------------------------------------------
// Shared allowlist-gated bounded framed-stream ProtocolHandler accept loop
// ---------------------------------------------------------------------------

/// Policy, concurrency, timeout, and rejection parameters for
/// [`accept_allowlisted_framed_streams`].
pub(crate) struct FramedStreamAcceptConfig<'a> {
    pub(crate) policy: &'a StoreMeshPeerPolicy,
    pub(crate) concurrency: &'a Arc<Semaphore>,
    pub(crate) rpc_timeout: Duration,
    pub(crate) denied_code: u32,
    pub(crate) denied_reason: &'static [u8],
}

impl<'a> FramedStreamAcceptConfig<'a> {
    pub(crate) fn new(
        policy: &'a StoreMeshPeerPolicy,
        concurrency: &'a Arc<Semaphore>,
        rpc_timeout: Duration,
        denied_code: u32,
        denied_reason: &'static [u8],
    ) -> Self {
        Self {
            policy,
            concurrency,
            rpc_timeout,
            denied_code,
            denied_reason,
        }
    }
}

/// Protocol-specific request/response hooks executed inside [`accept_allowlisted_framed_streams`].
pub(crate) trait FramedStreamHandler: Clone + Send + Sync + 'static {
    type Request: Send;
    type Response: Send + Sync;
    type Error: fmt::Display + Send;

    fn accept_config(&self) -> FramedStreamAcceptConfig<'_>;

    fn read_request(
        &self,
        recv: &mut RecvStream,
    ) -> impl std::future::Future<Output = Result<Self::Request, Self::Error>> + Send;

    fn dispatch_request(
        &self,
        remote_id: EndpointId,
        request: Self::Request,
        recv: &mut RecvStream,
    ) -> impl std::future::Future<Output = Self::Response> + Send;

    fn denied_response(&self, err: Self::Error) -> Self::Response;

    fn write_response(
        &self,
        send: &mut SendStream,
        response: &Self::Response,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send;
}

/// Shared allowlist-gated, concurrency-bounded, timeout-enforced bi-stream accept loop
/// for Mantle's framed mesh protocols (`/onix/eval-cache/1`, `/onix/mantle-remote-build/1`,
/// `/onix/rust-cache/1`, `/onix/store-lookup/1`).
pub(crate) async fn accept_allowlisted_framed_streams<H: FramedStreamHandler>(
    handler: &H,
    conn: Connection,
) -> Result<(), AcceptError> {
    let config = handler.accept_config();
    let remote_id = conn.remote_id();
    if !config.policy.is_allowed(&remote_id) {
        // Immediate fail-closed rejection: never accept streams, read payload, or wait.
        conn.close(VarInt::from_u32(config.denied_code), config.denied_reason);
        return Ok(());
    }

    let concurrency = Arc::clone(config.concurrency);
    let rpc_timeout = config.rpc_timeout;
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
                let Ok(permit) = Arc::clone(&concurrency).try_acquire_owned() else {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                    continue;
                };
                let handler = handler.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let outcome = timeout(rpc_timeout, async {
                        let response = match handler.read_request(&mut recv).await {
                            Ok(req) => handler.dispatch_request(remote_id, req, &mut recv).await,
                            Err(err) => handler.denied_response(err),
                        };
                        handler.write_response(&mut send, &response).await.map_err(|_| ())?;
                        send.finish().map_err(|_| ())?;
                        let _ = send.stopped().await;
                        Ok::<(), ()>(())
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

// ---------------------------------------------------------------------------
// Read-only `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`) visibility
// ---------------------------------------------------------------------------

/// Summary of one peer entry from `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FleetPeerSummary {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv4: Option<String>,
}

/// Read-only fleet summary parsed from `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FleetSummary {
    pub config_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub peer_count: usize,
    pub peers: Vec<FleetPeerSummary>,
}

/// Read `/etc/kiln/iroh-fleet.json` (`onix.iroh-fleet.v1`) in read-only, non-fatal mode.
///
/// Returns `None` if the file does not exist, cannot be read, exceeds 1 MiB, or is not
/// a valid `onix.iroh-fleet.v1` JSON document.
#[must_use]
pub fn load_iroh_fleet_summary(path: &Path) -> Option<FleetSummary> {
    let file = File::open(path).ok()?;
    let mut raw = String::new();
    file.take(MAX_FLEET_SUMMARY_JSON_BYTES.saturating_add(1)).read_to_string(&mut raw).ok()?;
    if raw.len() as u64 > MAX_FLEET_SUMMARY_JSON_BYTES {
        return None;
    }

    let cfg: IrohFleetConfig = serde_json::from_str(&raw).ok()?;
    if let Some(schema) = cfg.schema.as_deref()
        && schema != "onix.iroh-fleet.v1"
    {
        return None;
    }

    let peers: Vec<FleetPeerSummary> = cfg
        .peers
        .into_iter()
        .map(|peer| {
            let endpoint_id = peer.mantle_endpoint_id.or(peer.endpoint_id).or(peer.kiln_endpoint_id);
            let host = peer
                .host
                .or_else(|| peer.lan_ipv4.clone())
                .or_else(|| endpoint_id.clone())
                .unwrap_or_else(|| "unknown".to_owned());
            FleetPeerSummary {
                host,
                endpoint_id,
                role: peer.role,
                lan_ipv4: peer.lan_ipv4,
            }
        })
        .collect();

    let peer_count = peers.len().max(cfg.allowed_peers.len());

    Some(FleetSummary {
        config_path: path.to_path_buf(),
        host: cfg.host,
        peer_count,
        peers,
    })
}

// ---------------------------------------------------------------------------
// Unified Live Mesh Server (`mantle serve mesh`)
// ---------------------------------------------------------------------------

/// Configuration for [`UnifiedMeshNode`].
#[derive(Clone, Debug, Default)]
pub struct UnifiedMeshConfig {
    /// Optional explicit UDP bind port (defaults to OS-assigned ephemeral port).
    pub bind_port: Option<u16>,
    /// Underlying store-mesh configuration (timeouts, concurrency, relay, loopback).
    pub store_config: StoreMeshConfig,
}

/// Load a 32-byte raw or 64-hex Ed25519 [`SecretKey`] from `path`, or generate a fresh
/// ephemeral key when `path` is `None`.
pub fn load_or_generate_secret_key(path: Option<&Path>) -> Result<SecretKey, StoreMeshError> {
    let Some(path) = path else {
        return Ok(SecretKey::generate());
    };
    let bytes = fs::read(path).map_err(|err| StoreMeshError::Io {
        detail: format!("failed to read secret key {}: {err}", path.display()),
    })?;
    if bytes.len() == 32 {
        let mut raw = [0u8; 32];
        raw.copy_from_slice(&bytes);
        return Ok(SecretKey::from_bytes(&raw));
    }
    if let Ok(text) = std::str::from_utf8(&bytes) {
        let trimmed = text.trim();
        if let Some(raw) = parse_blake3_hex(&trimmed.to_ascii_lowercase()) {
            return Ok(SecretKey::from_bytes(&raw));
        }
    }
    Err(StoreMeshError::InvalidFleetConfig {
        detail: format!("secret key {} must be 32 raw bytes or 64 hex characters", path.display()),
    })
}

/// Unified live Iroh 1.5.0 mesh server serving all six Mantle mesh protocols on one
/// [`iroh::Endpoint`] + [`iroh::protocol::Router`]:
/// - `/onix/store-blobs/1` (Bao-verified `iroh-blobs` transfers)
/// - `/onix/store-lookup/1` (framed store-path/BLAKE3 lookup)
/// - `iroh-gossip` (`onix.store-have.v1` signed have announcements)
/// - `/onix/eval-cache/1` (BLAKE3 eval-cache & drvcs-proof mesh)
/// - `/onix/mantle-remote-build/1` (attenuated P2P remote build dispatch)
/// - `/onix/rust-cache/1` (fleet-shared quorum `rustc` cache mesh)
pub struct UnifiedMeshNode {
    endpoint: Endpoint,
    router: Router,
    store: MemStore,
    _kv: KvClient,
    _write_scope: WriteScope,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
    rpc_timeout: Duration,
    eval_cache: Arc<RwLock<BoundedEvalCacheStore>>,
    rust_cache_registry: Arc<RwLock<BoundedRustCacheMeshRegistry>>,
    remote_build_handler: RemoteBuildMeshHandler,
    pinned_cas_blobs: Arc<RwLock<BTreeMap<String, TempTag>>>,
}

/// Marker trait naming the mesh protocol served by a [`MeshClient`].
pub trait MeshClientProtocol {
    const DEBUG_NAME: &'static str;
}

/// Live Iroh QUIC client parameterized by its protocol marker.
pub struct MeshClient<P> {
    pub(crate) endpoint: Endpoint,
    pub(crate) policy: Arc<StoreMeshPeerPolicy>,
    pub(crate) address_lookup: MemoryLookup,
    pub(crate) rpc_timeout: Duration,
    _protocol: std::marker::PhantomData<fn() -> P>,
}

impl<P> Clone for MeshClient<P> {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            policy: Arc::clone(&self.policy),
            address_lookup: self.address_lookup.clone(),
            rpc_timeout: self.rpc_timeout,
            _protocol: std::marker::PhantomData,
        }
    }
}

impl<P: MeshClientProtocol> fmt::Debug for MeshClient<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(P::DEBUG_NAME)
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("rpc_timeout", &self.rpc_timeout)
            .finish_non_exhaustive()
    }
}

impl<P> MeshClient<P> {
    /// Construct a client sharing a live node's `Endpoint`, allowlist policy, and address lookup.
    #[must_use]
    pub fn new(
        endpoint: Endpoint,
        policy: Arc<StoreMeshPeerPolicy>,
        address_lookup: MemoryLookup,
        rpc_timeout: Duration,
    ) -> Self {
        Self {
            endpoint,
            policy,
            address_lookup,
            rpc_timeout,
            _protocol: std::marker::PhantomData,
        }
    }
}

pub(crate) fn map_store_mesh_error<E>(
    err: StoreMeshError,
    not_allowlisted: impl FnOnce(String) -> E,
    bao_failed: impl FnOnce(String) -> E,
    digest_mismatch: impl FnOnce(String, String) -> E,
    deadline: impl FnOnce() -> E,
    transport: impl FnOnce(String) -> E,
) -> E {
    match err {
        StoreMeshError::PeerNotAllowlisted { peer_id } => not_allowlisted(peer_id),
        StoreMeshError::BaoVerificationFailed { detail } => bao_failed(detail),
        StoreMeshError::HashMismatch { expected, actual } => digest_mismatch(expected, actual),
        StoreMeshError::Deadline => deadline(),
        other => transport(other.to_string()),
    }
}

pub(crate) fn fmt_mesh_node_debug(
    name: &str,
    endpoint: &Endpoint,
    policy: &StoreMeshPeerPolicy,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    f.debug_struct(name)
        .field("endpoint_id", &endpoint.id().to_string())
        .field("allowed_peers", &policy.allowed_peers().len())
        .finish_non_exhaustive()
}

pub(crate) fn register_allowlisted_peer_addr(
    policy: &StoreMeshPeerPolicy,
    address_lookup: &MemoryLookup,
    addr: &EndpointAddr,
) -> Result<(), StoreMeshError> {
    policy.check_allowed(&addr.id)?;
    address_lookup.add_endpoint_info(addr.clone());
    Ok(())
}

pub(crate) async fn shutdown_mesh_components(router: Router, store: MemStore, endpoint: Endpoint) {
    let _ = router.shutdown().await;
    let _ = store.shutdown().await;
    endpoint.close().await;
}

impl fmt::Debug for UnifiedMeshNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_mesh_node_debug("UnifiedMeshNode", &self.endpoint, &self.policy, f)
    }
}

impl UnifiedMeshNode {
    /// Bind and start a unified live mesh server with `secret_key`, `config`, and `policy`.
    pub async fn bind_with_secret_key(
        secret_key: SecretKey,
        config: UnifiedMeshConfig,
        policy: StoreMeshPeerPolicy,
    ) -> Result<Self, StoreMeshError> {
        Self::bind_with_remote_build(secret_key, config, policy, RemoteBuildWorkerConfig::disabled()).await
    }

    /// Bind and start a unified live mesh server with an explicit [`RemoteBuildWorkerConfig`]
    /// serving `/onix/mantle-remote-build/1` alongside Bao CAS and `/onix/rust-cache/1`.
    pub async fn bind_with_remote_build(
        secret_key: SecretKey,
        config: UnifiedMeshConfig,
        policy: StoreMeshPeerPolicy,
        remote_build_config: RemoteBuildWorkerConfig,
    ) -> Result<Self, StoreMeshError> {
        config.store_config.validate()?;

        let address_lookup = MemoryLookup::new();
        let mut builder = if config.store_config.relay_enabled {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        };
        builder = builder.secret_key(secret_key.clone()).address_lookup(address_lookup.clone());

        if config.store_config.bind_loopback_only {
            let port = config.bind_port.unwrap_or(0);
            let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
            builder = builder.bind_addr(loopback_v4).map_err(|err| StoreMeshError::Transport {
                detail: format!("bind_addr failed: {err}"),
            })?;
        } else if let Some(port) = config.bind_port {
            let bind_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
            builder = builder.bind_addr(bind_v4).map_err(|err| StoreMeshError::Transport {
                detail: format!("bind_addr failed: {err}"),
            })?;
        }

        let endpoint = builder.bind().await.map_err(|err| StoreMeshError::Transport {
            detail: format!("endpoint bind failed: {err}"),
        })?;

        wait_for_endpoint_addrs(&endpoint).await?;

        let store = MemStore::new();
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let policy = Arc::new(policy);
        let catalog = Arc::new(RwLock::new(LocalStoreCatalog::new(
            config.store_config.max_local_published_artifacts,
            config.store_config.max_local_published_bytes,
        )));
        let eval_cache = Arc::new(RwLock::new(BoundedEvalCacheStore::new()));
        let rust_cache_registry = Arc::new(RwLock::new(BoundedRustCacheMeshRegistry::new()));

        let blobs_handler = AllowlistedBlobsProtocol {
            store: store.clone().into(),
            policy: Arc::clone(&policy),
            concurrency: Arc::new(Semaphore::new(config.store_config.max_concurrent_blob_connections)),
            transfer_timeout: config.store_config.rpc_timeout,
        };
        let lookup_handler = StoreLookupProtocolHandler {
            policy: Arc::clone(&policy),
            catalog,
            concurrency: Arc::new(Semaphore::new(config.store_config.max_concurrent_lookup_streams)),
            rpc_timeout: config.store_config.rpc_timeout,
        };
        let gossip_handler = AllowlistedGossipProtocol {
            gossip: gossip.clone(),
            policy: Arc::clone(&policy),
        };
        let eval_cache_handler = EvalCacheMeshHandler::new(Arc::clone(&eval_cache), Arc::clone(&policy))
            .with_rpc_timeout(config.store_config.rpc_timeout);
        let remote_build_handler = RemoteBuildMeshHandler::new(
            endpoint.clone(),
            &secret_key,
            store.clone(),
            Arc::clone(&policy),
            address_lookup.clone(),
            remote_build_config,
        );
        let rust_cache_handler = RustCacheMeshHandler::new(
            store.clone(),
            Arc::clone(&rust_cache_registry),
            Arc::clone(&policy),
            config.store_config.rpc_timeout,
        );

        let router = Router::builder(endpoint.clone())
            .accept(STORE_BLOBS_ALPN, blobs_handler)
            .accept(STORE_LOOKUP_ALPN, lookup_handler)
            .accept(iroh_gossip::ALPN, gossip_handler)
            .accept(EVAL_CACHE_ALPN, eval_cache_handler)
            .accept(REMOTE_BUILD_ALPN, remote_build_handler.clone())
            .accept(RUST_CACHE_MESH_ALPN, rust_cache_handler)
            .spawn();

        let topic =
            timeout(config.store_config.rpc_timeout, gossip.subscribe(config.store_config.gossip_topic_id, Vec::new()))
                .await
                .map_err(|_| StoreMeshError::Deadline)?
                .map_err(|err| StoreMeshError::Transport {
                    detail: format!("gossip subscribe failed: {err}"),
                })?;
        let kv_config = KvConfig {
            anti_entropy_interval: Duration::from_secs(5),
            fast_anti_entropy_interval: Duration::from_millis(250),
            expiry: Some(ExpiryConfig {
                horizon: config.store_config.gossip_expiry_horizon,
                check_interval: config.store_config.gossip_expiry_check_interval,
            }),
        };
        let kv = KvClient::local(topic, kv_config);
        let write_scope = kv.write(secret_key);

        Ok(Self {
            endpoint,
            router,
            store,
            _kv: kv,
            _write_scope: write_scope,
            policy,
            address_lookup,
            rpc_timeout: config.store_config.rpc_timeout,
            eval_cache,
            rust_cache_registry,
            remote_build_handler,
            pinned_cas_blobs: Arc::new(RwLock::new(BTreeMap::new())),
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

    /// Return this node's underlying Iroh [`Endpoint`].
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Return this node's active peer allowlist policy.
    #[must_use]
    pub fn policy(&self) -> &StoreMeshPeerPolicy {
        &self.policy
    }

    /// Register an allowlisted peer's [`EndpointAddr`] for direct QUIC dialing.
    pub fn register_peer_addr(&self, addr: &EndpointAddr) -> Result<(), StoreMeshError> {
        register_allowlisted_peer_addr(&self.policy, &self.address_lookup, addr)
    }

    /// Publish raw bytes into this node's Bao-verified CAS (`MemStore`) so allowlisted
    /// peers can pull them over `/onix/store-blobs/1`.
    pub async fn publish_cas_blob(&self, bytes: Vec<u8>) -> Result<String, StoreMeshError> {
        if bytes.len() > store_mesh::MAX_STORE_BLOB_BYTES {
            return Err(StoreMeshError::PayloadTooLarge {
                actual: bytes.len() as u64,
                max: store_mesh::MAX_STORE_BLOB_BYTES,
            });
        }
        let expected_hash = Hash::new(&bytes);
        let hex = expected_hash.to_hex();
        let tag = self.store.blobs().add_bytes(bytes).temp_tag().await.map_err(|err| StoreMeshError::Transport {
            detail: format!("iroh-blobs add_bytes failed: {err}"),
        })?;
        if tag.hash() != expected_hash {
            return Err(StoreMeshError::HashMismatch {
                expected: hex,
                actual: tag.hash().to_hex(),
            });
        }
        let mut guard = self.pinned_cas_blobs.write().map_err(|_| StoreMeshError::ProtocolError {
            detail: "pinned_cas_blobs lock poisoned".to_owned(),
        })?;
        if guard.len() >= store_mesh::MAX_LOCAL_PUBLISHED_ARTIFACTS
            && !guard.contains_key(&hex)
            && let Some(first) = guard.keys().next().cloned()
        {
            guard.remove(&first);
        }
        guard.insert(hex.clone(), tag);
        Ok(hex)
    }

    /// Return a client handle for querying and submitting P2P remote builds over
    /// `/onix/mantle-remote-build/1`.
    #[must_use]
    pub fn remote_build_client(&self) -> RemoteBuildMeshClient {
        RemoteBuildMeshClient::new(
            self.endpoint.clone(),
            Arc::clone(&self.policy),
            self.address_lookup.clone(),
            self.rpc_timeout,
        )
    }

    /// Return a client handle for querying and publishing to the fleet Rust cache mesh
    /// (`/onix/rust-cache/1`).
    #[must_use]
    pub fn rust_cache_client(&self) -> RustCacheMeshClient {
        RustCacheMeshClient::new(
            self.endpoint.clone(),
            Arc::clone(&self.policy),
            self.address_lookup.clone(),
            self.rpc_timeout,
        )
    }

    /// Return this node's `/onix/mantle-remote-build/1` handler (for seeding warm blobs or reading
    /// live status).
    #[must_use]
    pub fn remote_build_handler(&self) -> &RemoteBuildMeshHandler {
        &self.remote_build_handler
    }

    /// Return the shared eval-cache store served on `/onix/eval-cache/1`.
    #[must_use]
    pub fn eval_cache(&self) -> &Arc<RwLock<BoundedEvalCacheStore>> {
        &self.eval_cache
    }

    /// Return the shared rust-cache registry served on `/onix/rust-cache/1`.
    #[must_use]
    pub fn rust_cache_registry(&self) -> &Arc<RwLock<BoundedRustCacheMeshRegistry>> {
        &self.rust_cache_registry
    }

    /// Gracefully shut down the router, store, and underlying Iroh endpoint.
    pub async fn shutdown(self) {
        shutdown_mesh_components(self.router, self.store, self.endpoint).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn blake3_helpers_round_trip_and_reject_non_canonical() {
        let digest = blake3_hash_hex(b"mantle-iroh-mesh");
        assert_eq!(digest.len(), BLAKE3_HEX_LEN);
        assert!(is_canonical_blake3_hex(&digest));
        assert!(!is_canonical_blake3_hex(&digest.to_ascii_uppercase()));
        assert!(!is_canonical_blake3_hex("deadbeef"));

        let bytes = parse_blake3_hex(&digest).expect("parse canonical digest");
        assert_eq!(bytes, *blake3::hash(b"mantle-iroh-mesh").as_bytes());
        assert!(parse_blake3_hex(&digest.to_ascii_uppercase()).is_none());
    }

    #[test]
    fn load_iroh_fleet_summary_handles_missing_and_valid_configs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("does-not-exist.json");
        assert!(load_iroh_fleet_summary(&missing).is_none());

        let invalid = tmp.path().join("bad.json");
        fs::write(&invalid, "not-json").expect("write bad");
        assert!(load_iroh_fleet_summary(&invalid).is_none());

        let valid = tmp.path().join("iroh-fleet.json");
        fs::write(
            &valid,
            r#"{
                "schema": "onix.iroh-fleet.v1",
                "host": "aspen3",
                "peers": [
                    { "host": "aspen1", "lan_ipv4": "10.0.0.1", "role": "builder", "mantle_endpoint_id": "aaaa" },
                    { "host": "aspen2", "lan_ipv4": "10.0.0.2", "role": "cache", "endpoint_id": "bbbb" }
                ],
                "allowed_peers": ["aaaa", "bbbb"]
            }"#,
        )
        .expect("write valid");

        let summary = load_iroh_fleet_summary(&valid).expect("valid summary");
        assert_eq!(summary.host.as_deref(), Some("aspen3"));
        assert_eq!(summary.peer_count, 2);
        assert_eq!(summary.peers.len(), 2);
        assert_eq!(summary.peers[0].host, "aspen1");
        assert_eq!(summary.peers[0].endpoint_id.as_deref(), Some("aaaa"));
        assert_eq!(summary.peers[1].host, "aspen2");
        assert_eq!(summary.peers[1].endpoint_id.as_deref(), Some("bbbb"));
    }

    #[tokio::test]
    async fn live_loopback_blob_ticket_share_and_pull_e2e() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_path = tmp.path().join("payload.bin");
        let dst_path = tmp.path().join("nested").join("pulled.bin");

        // 96 KiB deterministic payload spanning multiple 16 KiB Bao chunk groups.
        let payload: Vec<u8> = (0..(96 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(&src_path, &payload).expect("write source payload");

        let handle = start_sharing_file_ticket_with_options(&src_path, false, true)
            .await
            .expect("start sharing file ticket");
        assert_eq!(handle.bytes, payload.len() as u64);
        assert_eq!(handle.hash_hex, blake3_hash_hex(&payload));
        assert!(handle.ticket.starts_with("blob"));

        let report =
            pull_blob_ticket_to_file_with_options(&handle.ticket, &dst_path, false, true, Duration::from_secs(15))
                .await
                .expect("pull blob ticket to file");

        assert_eq!(report.hash_hex, handle.hash_hex);
        assert_eq!(report.bytes, handle.bytes);
        assert_eq!(report.endpoint_id, handle.endpoint_id);
        assert_eq!(report.out_path, dst_path);

        let pulled = fs::read(&dst_path).expect("read pulled file");
        assert_eq!(pulled, payload);

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn unified_mesh_node_binds_all_protocols_on_loopback() {
        let key = SecretKey::generate();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([key.public()]).expect("policy");
        let config = UnifiedMeshConfig {
            bind_port: Some(0),
            store_config: StoreMeshConfig::loopback(),
        };
        let node = UnifiedMeshNode::bind_with_secret_key(key.clone(), config, policy)
            .await
            .expect("bind unified mesh node");
        assert_eq!(node.endpoint_id(), key.public());
        assert!(!node.endpoint_addr().addrs.is_empty());
        node.shutdown().await;
    }
}
