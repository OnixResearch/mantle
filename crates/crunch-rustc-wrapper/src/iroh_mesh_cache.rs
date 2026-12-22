//! Live Iroh QUIC P2P [`RustResultSource`] and Ed25519 quorum attestation sync
//! for `crunch-rustc-wrapper` over `mantle-iroh-mesh` (`/onix/rust-cache/1` +
//! Bao-verified `/onix/store-blobs/1`).
//!
//! Fail-closed invariants:
//! - Every remote `.rlib`/`.rmeta`/NAR object is streamed through Bao Merkle verification and
//!   re-hashed with BLAKE3 against its typed `object_ref`.
//! - Every candidate envelope is verified by `crunch-rust-cache` against `RustResultTrustPolicy`
//!   Ed25519 keys (unsigned/untrusted artifacts are rejected fail-closed).
//! - Quorum attestations pulled from remote peers are cryptographically verified via
//!   `RustCache::record_builder_attestation_and_evaluate` before promotion.

use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crunch_rust_cache::RustCache;
use crunch_rust_cache::quorum::QuorumEvaluationOutcome;
use crunch_rust_cache::quorum::QuorumPromotionPolicy;
use crunch_rust_cache::quorum::SignedBuilderAttestation;
use crunch_rust_cache::shared::RustResultSource;
use crunch_rust_cache::shared::SharedRustCandidateClaim;
use crunch_rust_cache::shared::SharedSourceLookup;
use crunch_rust_cache::shared::SourceError;
use crunch_rust_cache_core::wrapper::is_valid_iroh_mesh_endpoint_uri;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::SecretKey;
use iroh::TransportAddr;
use mantle_iroh_mesh::UnifiedMeshConfig;
use mantle_iroh_mesh::UnifiedMeshNode;
use mantle_iroh_mesh::blake3_hash_hex;
use mantle_iroh_mesh::rust_cache_mesh::MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION;
use mantle_iroh_mesh::rust_cache_mesh::MAX_RUST_CACHE_OBJECT_BYTES;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshCandidate;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshClient;
use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;
use mantle_iroh_mesh::store_mesh::parse_canonical_endpoint_id;

use crate::Error;

const IROH_SOURCE_ID_PREFIX: &str = "mantle-rust-source://blake3/";
const IROH_SOURCE_ID_DOMAIN: &[u8] = b"mantle.shared-rust.iroh-mesh.v1\0";
const IROH_URI_PREFIX: &str = "iroh://";
const MAX_QUORUM_ATTESTATION_JSON_BYTES: usize = 65_536;

/// Compute the canonical `mantle-rust-source://blake3/...` identifier for an Iroh mesh peer.
#[must_use]
pub fn iroh_mesh_source_id(peer_id: EndpointId) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(IROH_SOURCE_ID_DOMAIN);
    hasher.update(peer_id.to_string().as_bytes());
    let digest = hasher.finalize().to_hex().to_string();
    let id = format!("{IROH_SOURCE_ID_PREFIX}{digest}");
    debug_assert!(id.starts_with(IROH_SOURCE_ID_PREFIX));
    debug_assert_eq!(digest.len(), 64);
    id
}

/// Parse an `iroh://<64-hex-endpoint-id>[?addr=<ip:port>(&addr=<ip:port>)*]` URI into an
/// [`EndpointAddr`], rejecting fragments, empty queries, unknown query keys, invalid socket
/// addresses, and whitespace/control characters fail-closed.
pub fn parse_iroh_mesh_endpoint(endpoint: &str) -> Result<EndpointAddr, Error> {
    if !is_valid_iroh_mesh_endpoint_uri(endpoint) {
        return Err(Error::Policy("rustc-wrapper-iroh-endpoint-uri-invalid".to_owned()));
    }
    let Some(rest) = endpoint.strip_prefix(IROH_URI_PREFIX) else {
        return Err(Error::Policy("rustc-wrapper-iroh-endpoint-scheme-invalid".to_owned()));
    };
    let (id_part, query_part) = match rest.split_once('?') {
        Some((id, query)) => (id, Some(query)),
        None => (rest, None),
    };
    let endpoint_id = parse_canonical_endpoint_id(id_part)
        .map_err(|_| Error::Policy("rustc-wrapper-iroh-endpoint-id-invalid".to_owned()))?;
    let mut addrs = Vec::new();
    if let Some(query) = query_part {
        if query.is_empty() {
            return Err(Error::Policy("rustc-wrapper-iroh-endpoint-query-empty".to_owned()));
        }
        for pair in query.split('&') {
            let Some(raw_addr) = pair.strip_prefix("addr=") else {
                return Err(Error::Policy("rustc-wrapper-iroh-endpoint-query-key-invalid".to_owned()));
            };
            let parsed = SocketAddr::from_str(raw_addr)
                .map_err(|_| Error::Policy("rustc-wrapper-iroh-endpoint-addr-invalid".to_owned()))?;
            addrs.push(TransportAddr::Ip(parsed));
        }
    }
    let addr = EndpointAddr::from_parts(endpoint_id, addrs);
    debug_assert_eq!(addr.id, endpoint_id);
    debug_assert_eq!(id_part.len(), 64);
    Ok(addr)
}

/// Shared Rust cache [`RustResultSource`] backed by a live Iroh 1.5.0 QUIC mesh peer
/// (`/onix/rust-cache/1` metadata + `/onix/store-blobs/1` Bao Merkle-verified objects).
pub struct IrohMeshRustResultSource {
    source_id: String,
    peer_addr: EndpointAddr,
    client: RustCacheMeshClient,
    _owned_node: Option<Arc<UnifiedMeshNode>>,
    _owned_runtime: Option<Arc<tokio::runtime::Runtime>>,
}

impl Drop for IrohMeshRustResultSource {
    fn drop(&mut self) {
        // Drop the owned Iroh node first while the owned multi-thread Tokio runtime is still live,
        // then shut the runtime down in the background so dropping inside an async context never panics.
        drop(self._owned_node.take());
        if let Some(runtime_arc) = self._owned_runtime.take()
            && let Ok(runtime) = Arc::try_unwrap(runtime_arc)
        {
            runtime.shutdown_background();
        }
    }
}

impl std::fmt::Debug for IrohMeshRustResultSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IrohMeshRustResultSource")
            .field("source_id", &self.source_id)
            .field("peer_id", &self.peer_addr.id.to_string())
            .finish_non_exhaustive()
    }
}

impl IrohMeshRustResultSource {
    /// Construct a source using an already-running [`RustCacheMeshClient`] and remote
    /// [`EndpointAddr`].
    #[must_use]
    pub fn from_mesh_client(client: RustCacheMeshClient, peer_addr: EndpointAddr) -> Self {
        let source_id = iroh_mesh_source_id(peer_addr.id);
        debug_assert!(source_id.starts_with(IROH_SOURCE_ID_PREFIX));
        debug_assert_eq!(peer_addr.id.to_string().len(), 64);
        Self {
            source_id,
            peer_addr,
            client,
            _owned_node: None,
            _owned_runtime: None,
        }
    }

    /// Construct a source from a policy `iroh://<64-hex>[?addr=<ip:port>]` endpoint string by
    /// binding an ephemeral client [`UnifiedMeshNode`] on an owned multi-thread Tokio runtime
    /// kept alive for the lifetime of this source.
    pub fn open_from_endpoint_uri(endpoint_uri: &str, timeout: Duration) -> Result<Self, Error> {
        Self::open_from_endpoint_uri_with_secret_key(endpoint_uri, SecretKey::generate(), timeout)
    }

    /// Construct a source from a policy `iroh://` endpoint URI with an explicit client Ed25519
    /// [`SecretKey`], keeping the owned multi-thread Tokio runtime alive until drop.
    pub fn open_from_endpoint_uri_with_secret_key(
        endpoint_uri: &str,
        secret_key: SecretKey,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let peer_addr = parse_iroh_mesh_endpoint(endpoint_uri)?;
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([secret_key.public(), peer_addr.id])
            .map_err(|err| Error::Process(format!("iroh-mesh-policy:{err}")))?;
        let mut store_config = StoreMeshConfig::default();
        if !timeout.is_zero() {
            store_config.rpc_timeout = timeout.min(Duration::from_secs(300));
        }
        let config = UnifiedMeshConfig {
            bind_port: Some(0),
            store_config,
        };
        let rt =
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|source| Error::Io {
                    context: "create-iroh-mesh-source-runtime".to_owned(),
                    source,
                })?;
        // Bind on the owned multi-thread runtime via a bounded sync channel so this constructor
        // works safely from both synchronous callers and inside an existing Tokio runtime.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let bound = UnifiedMeshNode::bind_with_secret_key(secret_key, config, policy).await;
            let _ = tx.send(bound);
        });
        let node = rx
            .recv()
            .map_err(|_| Error::Process("bind-iroh-mesh-source:channel-closed".to_owned()))?
            .map_err(|err| Error::Process(format!("bind-iroh-mesh-source:{err}")))?;
        let _ = node.register_peer_addr(&peer_addr);
        let client = node.rust_cache_client();
        let source_id = iroh_mesh_source_id(peer_addr.id);
        debug_assert!(source_id.starts_with(IROH_SOURCE_ID_PREFIX));
        Ok(Self {
            source_id,
            peer_addr,
            client,
            _owned_node: Some(Arc::new(node)),
            _owned_runtime: Some(Arc::new(rt)),
        })
    }

    /// Return the local [`EndpointId`] when this source owns its own [`UnifiedMeshNode`].
    #[must_use]
    pub fn local_endpoint_id(&self) -> Option<EndpointId> {
        self._owned_node.as_ref().map(|node| node.endpoint_id())
    }

    /// Return the remote peer's [`EndpointAddr`].
    #[must_use]
    pub fn peer_addr(&self) -> &EndpointAddr {
        &self.peer_addr
    }

    /// Return the underlying [`RustCacheMeshClient`].
    #[must_use]
    pub fn mesh_client(&self) -> &RustCacheMeshClient {
        &self.client
    }
}

#[async_trait]
impl RustResultSource for IrohMeshRustResultSource {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn is_remote(&self) -> bool {
        true
    }

    async fn lookup(
        &self,
        action_ref: &str,
        max_candidates: u32,
        max_metadata_bytes: u64,
    ) -> Result<SharedSourceLookup, SourceError> {
        let raw_candidates = self
            .client
            .lookup_candidates(&self.peer_addr, action_ref, max_candidates)
            .await
            .map_err(|_| SourceError::new("iroh-mesh-lookup-failed"))?;

        let mut candidates = Vec::with_capacity(raw_candidates.len());
        let mut metadata_bytes: u64 = 0;
        for candidate in raw_candidates {
            let claim = SharedRustCandidateClaim {
                schema: candidate.schema,
                action_ref: candidate.action_ref,
                envelope_ref: candidate.envelope_ref,
                result_ref: candidate.result_ref,
            };
            let encoded_len =
                serde_json::to_vec(&claim).map_or(u64::MAX, |bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            metadata_bytes = metadata_bytes.saturating_add(encoded_len);
            if metadata_bytes > max_metadata_bytes {
                return Err(SourceError::new("iroh-mesh-lookup-metadata-limit-exceeded"));
            }
            candidates.push(claim);
        }
        Ok(SharedSourceLookup {
            candidates,
            metadata_bytes,
        })
    }

    async fn fetch_envelope(&self, envelope_ref: &str, max_metadata_bytes: u64) -> Result<Vec<u8>, SourceError> {
        let max_bytes = usize::try_from(max_metadata_bytes).unwrap_or(usize::MAX);
        self.client
            .fetch_envelope(&self.peer_addr, envelope_ref, max_bytes)
            .await
            .map_err(|_| SourceError::new("iroh-mesh-fetch-envelope-failed"))
    }

    async fn fetch_object(
        &self,
        object_ref: &str,
        destination: &Path,
        max_transfer_bytes: u64,
    ) -> Result<u64, SourceError> {
        let max_bytes = usize::try_from(max_transfer_bytes)
            .unwrap_or(MAX_RUST_CACHE_OBJECT_BYTES)
            .min(MAX_RUST_CACHE_OBJECT_BYTES);
        let bytes = self
            .client
            .fetch_object_bao_verified(&self.peer_addr, object_ref, max_bytes)
            .await
            .map_err(|_| SourceError::new("iroh-mesh-bao-object-verification-failed"))?;

        let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size_bytes > max_transfer_bytes {
            return Err(SourceError::new("iroh-mesh-object-transfer-limit-exceeded"));
        }
        let parent = destination.parent().ok_or_else(|| SourceError::new("iroh-mesh-object-dest-parent-missing"))?;
        let mut temp = tempfile::Builder::new()
            .prefix(".iroh-rust-obj-")
            .tempfile_in(parent)
            .map_err(|_| SourceError::new("iroh-mesh-object-temp-create-failed"))?;
        temp.as_file_mut()
            .write_all(&bytes)
            .map_err(|_| SourceError::new("iroh-mesh-object-temp-write-failed"))?;
        temp.as_file_mut().sync_all().map_err(|_| SourceError::new("iroh-mesh-object-temp-sync-failed"))?;
        temp.persist(destination).map_err(|_| SourceError::new("iroh-mesh-object-persist-failed"))?;
        Ok(size_bytes)
    }

    async fn publish_object(&self, object_ref: &str, source: &Path, size_bytes: u64) -> Result<(), SourceError> {
        if size_bytes > MAX_RUST_CACHE_OBJECT_BYTES as u64 {
            return Err(SourceError::new("iroh-mesh-publish-object-too-large"));
        }
        let file = fs::File::open(source).map_err(|_| SourceError::new("iroh-mesh-publish-object-open-failed"))?;
        let mut bytes = Vec::with_capacity(usize::try_from(size_bytes).unwrap_or(0));
        let limit = size_bytes.saturating_add(1);
        file.take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| SourceError::new("iroh-mesh-publish-object-read-failed"))?;
        if bytes.len() as u64 != size_bytes {
            return Err(SourceError::new("iroh-mesh-publish-object-size-mismatch"));
        }
        let expected_hex = object_ref
            .strip_prefix(crunch_rust_cache_core::shared::SHARED_RUST_OBJECT_REF_PREFIX)
            .ok_or_else(|| SourceError::new("iroh-mesh-publish-object-ref-invalid"))?;
        let actual_hex = blake3_hash_hex(&bytes);
        if actual_hex != expected_hex {
            return Err(SourceError::new("iroh-mesh-publish-object-digest-mismatch"));
        }
        self.client
            .publish_object(&self.peer_addr, object_ref, bytes)
            .await
            .map_err(|_| SourceError::new("iroh-mesh-publish-object-failed"))
    }

    async fn publish_envelope(&self, envelope_ref: &str, bytes: &[u8]) -> Result<(), SourceError> {
        self.client
            .publish_envelope(&self.peer_addr, envelope_ref, bytes.to_vec())
            .await
            .map_err(|_| SourceError::new("iroh-mesh-publish-envelope-failed"))
    }

    async fn publish_candidate(&self, candidate: &SharedRustCandidateClaim) -> Result<(), SourceError> {
        let mesh_candidate = RustCacheMeshCandidate {
            schema: candidate.schema.clone(),
            action_ref: candidate.action_ref.clone(),
            envelope_ref: candidate.envelope_ref.clone(),
            result_ref: candidate.result_ref.clone(),
        };
        self.client
            .publish_candidate(&self.peer_addr, mesh_candidate)
            .await
            .map_err(|_| SourceError::new("iroh-mesh-publish-candidate-failed"))
    }
}

/// Publish a signed Ed25519 builder quorum attestation over `/onix/rust-cache/1` to `peer_addr`.
pub async fn publish_quorum_attestation_to_mesh(
    client: &RustCacheMeshClient,
    peer_addr: &EndpointAddr,
    attestation: &SignedBuilderAttestation,
) -> Result<(), Error> {
    let encoded = serde_json::to_vec(attestation).map_err(|source| Error::Json {
        context: "encode-quorum-attestation".to_owned(),
        source,
    })?;
    if encoded.len() > MAX_QUORUM_ATTESTATION_JSON_BYTES {
        return Err(Error::Bound("quorum-attestation-oversized".to_owned()));
    }
    client
        .publish_quorum_attestation(
            peer_addr,
            &attestation.payload.action_digest_blake3,
            &attestation.payload.builder_id,
            encoded,
        )
        .await
        .map_err(|err| Error::Process(format!("publish-quorum-attestation:{err}")))?;
    Ok(())
}

/// Pull replicated builder attestations for `action_digest_blake3` from `peer_addr`,
/// cryptographically verify each Ed25519 signature against `policy`, and evaluate quorum
/// promotion inside `cache` (failing closed on forged signatures or reproducibility divergence).
pub async fn sync_quorum_attestations_from_mesh(
    client: &RustCacheMeshClient,
    peer_addr: &EndpointAddr,
    cache: &RustCache,
    policy: &QuorumPromotionPolicy,
    action_digest_blake3: &str,
) -> Result<Option<QuorumEvaluationOutcome>, Error> {
    let raw_items = client
        .fetch_quorum_attestations(peer_addr, action_digest_blake3)
        .await
        .map_err(|err| Error::Process(format!("fetch-quorum-attestations:{err}")))?;
    if raw_items.len() > MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION {
        return Err(Error::Bound("quorum-attestation-count-exceeded".to_owned()));
    }
    let mut last_outcome = None;
    for raw in raw_items {
        if raw.len() > MAX_QUORUM_ATTESTATION_JSON_BYTES {
            return Err(Error::Bound("quorum-attestation-oversized".to_owned()));
        }
        let attestation: SignedBuilderAttestation = serde_json::from_slice(&raw).map_err(|source| Error::Json {
            context: "decode-remote-quorum-attestation".to_owned(),
            source,
        })?;
        if attestation.payload.action_digest_blake3 != action_digest_blake3 {
            return Err(Error::Policy("quorum-attestation-action-digest-mismatch".to_owned()));
        }
        let outcome = cache
            .record_builder_attestation_and_evaluate(policy, &attestation)
            .map_err(|err| Error::Policy(format!("quorum-verify-failed:{err}")))?;
        last_outcome = Some(outcome);
    }
    Ok(last_outcome)
}
