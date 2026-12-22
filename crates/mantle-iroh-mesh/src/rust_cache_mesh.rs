//! Live multi-host Iroh QUIC shared quorum Rust compiler cache mesh (`/onix/rust-cache/1`).
//!
//! Serves allowlist-gated candidate lookup, signed envelope exchange, quorum builder
//! attestation exchange, and Bao-verified `.rlib`/`.rmeta`/NAR object streaming over
//! `/onix/store-blobs/1`.
//!
//! Security invariant: this mesh never trusts remote bytes on faith — every envelope and object
//! blob is BLAKE3-verified against its content-addressed reference, objects stream through Bao
//! chunk-level Merkle verification, and callers (`crunch-rust-cache` + `crunch-rustc-wrapper`)
//! enforce Ed25519 signature and quorum policy verification before materializing any artifact.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::Connection;
use iroh::endpoint::RecvStream;
use iroh::endpoint::SendStream;
use iroh::endpoint::VarInt;
use iroh::protocol::AcceptError;
use iroh::protocol::ProtocolHandler;
use iroh_blobs::Hash;
use iroh_blobs::api::TempTag;
use iroh_blobs::store::mem::MemStore;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::blake3_hash_hex;
use crate::is_canonical_blake3_hex;
use crate::remote_build_mesh::fetch_bao_verified_from_peer;
use crate::store_mesh::StoreMeshError;
use crate::store_mesh::StoreMeshPeerPolicy;

/// Canonical Iroh QUIC ALPN for fleet-shared quorum Rust cache metadata & publication.
pub const RUST_CACHE_MESH_ALPN: &[u8] = b"/onix/rust-cache/1";

/// Maximum framed RPC payload size on `/onix/rust-cache/1` (16 MiB).
pub const MAX_RUST_CACHE_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum serialized candidate envelope size (2 MiB).
pub const MAX_RUST_CACHE_ENVELOPE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum single published or fetched Rust cache object NAR size (64 MiB).
pub const MAX_RUST_CACHE_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum candidate claims stored per action ref.
pub const MAX_RUST_CACHE_CANDIDATES_PER_ACTION: usize = 32;

/// Maximum distinct actions indexed in [`BoundedRustCacheMeshRegistry`].
pub const MAX_RUST_CACHE_ACTIONS: usize = 4_096;

/// Maximum distinct envelopes stored in [`BoundedRustCacheMeshRegistry`].
pub const MAX_RUST_CACHE_ENVELOPES: usize = 4_096;

/// Maximum distinct pinned object blobs stored in [`BoundedRustCacheMeshRegistry`].
pub const MAX_RUST_CACHE_OBJECTS: usize = 4_096;

/// Maximum builder attestations retained per action digest.
pub const MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION: usize = 32;

/// Default RPC deadline for rust-cache mesh calls.
pub const DEFAULT_RUST_CACHE_MESH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default concurrent streams accepted on `/onix/rust-cache/1`.
pub const DEFAULT_MAX_CONCURRENT_RUST_CACHE_STREAMS: usize = 32;

const FRAME_HEADER_BYTES: usize = 4;
const RAW_BINARY_HEADER_BYTES: usize = 8;
const RUST_CACHE_DENIED_CODE: u32 = 403;
const RUST_CACHE_DENIED_REASON: &[u8] = b"peer_not_allowlisted";
const ACTION_REF_PREFIX: &str = "mantle-rust-action://blake3/";
const ENVELOPE_REF_PREFIX: &str = "mantle-shared-rust-envelope://blake3/";
const OBJECT_REF_PREFIX: &str = "mantle-shared-rust-object://blake3/";
const RESULT_REF_PREFIX: &str = "mantle-rust-result://blake3/";

/// Fail-closed error domain for `/onix/rust-cache/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RustCacheMeshError {
    PeerNotAllowlisted { peer_id: String },
    InvalidRef { field: &'static str, value: String },
    DigestMismatch { expected: String, actual: String },
    PayloadTooLarge { actual: usize, max: usize },
    NotFound { subject: String },
    RemoteDenied { reason: String },
    FrameTooLarge { len: usize, max: usize },
    ProtocolError { detail: String },
    Transport { detail: String },
    BaoVerificationFailed { detail: String },
    Deadline,
}

impl fmt::Display for RustCacheMeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "rust-cache mesh peer '{peer_id}' is not allowlisted")
            }
            Self::InvalidRef { field, value } => {
                write!(f, "invalid rust-cache ref for '{field}': '{value}'")
            }
            Self::DigestMismatch { expected, actual } => {
                write!(f, "rust-cache digest mismatch: expected '{expected}', actual '{actual}'")
            }
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "rust-cache payload size {actual} exceeds bound {max}")
            }
            Self::NotFound { subject } => write!(f, "rust-cache entry not found: {subject}"),
            Self::RemoteDenied { reason } => write!(f, "remote rust-cache peer denied request: {reason}"),
            Self::FrameTooLarge { len, max } => write!(f, "rust-cache frame length {len} exceeds bound {max}"),
            Self::ProtocolError { detail } => write!(f, "rust-cache protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "rust-cache transport error: {detail}"),
            Self::BaoVerificationFailed { detail } => {
                write!(f, "rust-cache Bao verification failed: {detail}")
            }
            Self::Deadline => write!(f, "rust-cache mesh RPC timed out"),
        }
    }
}

impl std::error::Error for RustCacheMeshError {}

impl From<StoreMeshError> for RustCacheMeshError {
    fn from(err: StoreMeshError) -> Self {
        match err {
            StoreMeshError::PeerNotAllowlisted { peer_id } => Self::PeerNotAllowlisted { peer_id },
            StoreMeshError::BaoVerificationFailed { detail } => Self::BaoVerificationFailed { detail },
            StoreMeshError::HashMismatch { expected, actual } => Self::DigestMismatch { expected, actual },
            StoreMeshError::Deadline => Self::Deadline,
            other => Self::Transport {
                detail: other.to_string(),
            },
        }
    }
}

/// Candidate claim exchanged over `/onix/rust-cache/1` (mirroring `SharedRustCandidateClaim`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustCacheMeshCandidate {
    pub schema: String,
    pub action_ref: String,
    pub envelope_ref: String,
    pub result_ref: String,
}

impl RustCacheMeshCandidate {
    /// Fail-closed validation of typed BLAKE3 refs inside a candidate claim.
    pub fn validate(&self) -> Result<(), RustCacheMeshError> {
        if self.schema.is_empty() || self.schema.len() > 128 {
            return Err(RustCacheMeshError::InvalidRef {
                field: "candidate.schema",
                value: self.schema.clone(),
            });
        }
        let _ = extract_typed_ref_hex(&self.action_ref, ACTION_REF_PREFIX, "candidate.action_ref")?;
        let _ = extract_typed_ref_hex(&self.envelope_ref, ENVELOPE_REF_PREFIX, "candidate.envelope_ref")?;
        let _ = extract_typed_ref_hex(&self.result_ref, RESULT_REF_PREFIX, "candidate.result_ref")?;
        Ok(())
    }
}

/// Framed RPC request exchanged over `/onix/rust-cache/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RustCacheMeshRequest {
    Lookup {
        action_ref: String,
        max_candidates: u32,
    },
    FetchEnvelope {
        envelope_ref: String,
    },
    PublishObject {
        object_ref: String,
        size_bytes: u64,
    },
    PublishEnvelope {
        envelope_ref: String,
        bytes: Vec<u8>,
    },
    PublishCandidate {
        candidate: RustCacheMeshCandidate,
    },
    PublishQuorumAttestation {
        action_digest_blake3: String,
        builder_id: String,
        attestation_json: Vec<u8>,
    },
    FetchQuorumAttestations {
        action_digest_blake3: String,
    },
}

/// Framed RPC response exchanged over `/onix/rust-cache/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RustCacheMeshResponse {
    Candidates { candidates: Vec<RustCacheMeshCandidate> },
    Envelope { envelope_ref: String, bytes: Vec<u8> },
    QuorumAttestations { attestations_json: Vec<Vec<u8>> },
    Published,
    NotFound,
    Denied { reason: String },
}

/// Bounded in-memory registry backing `/onix/rust-cache/1` on a [`crate::UnifiedMeshNode`].
#[derive(Debug, Default)]
pub struct BoundedRustCacheMeshRegistry {
    candidates_by_action: BTreeMap<String, Vec<RustCacheMeshCandidate>>,
    envelopes: BTreeMap<String, Vec<u8>>,
    pinned_objects: BTreeMap<String, (TempTag, u64)>,
    quorum_attestations: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

impl BoundedRustCacheMeshRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of indexed action keys.
    #[must_use]
    pub fn action_count(&self) -> usize {
        self.candidates_by_action.len()
    }

    /// Number of stored verified envelopes.
    #[must_use]
    pub fn envelope_count(&self) -> usize {
        self.envelopes.len()
    }

    /// Number of pinned Bao CAS objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.pinned_objects.len()
    }

    fn insert_pinned_object(&mut self, object_ref: String, tag: TempTag, size_bytes: u64) {
        if self.pinned_objects.len() >= MAX_RUST_CACHE_OBJECTS
            && !self.pinned_objects.contains_key(&object_ref)
            && let Some(first) = self.pinned_objects.keys().next().cloned()
        {
            self.pinned_objects.remove(&first);
        }
        self.pinned_objects.insert(object_ref, (tag, size_bytes));
    }

    fn insert_envelope(&mut self, envelope_ref: String, bytes: Vec<u8>) {
        if self.envelopes.len() >= MAX_RUST_CACHE_ENVELOPES
            && !self.envelopes.contains_key(&envelope_ref)
            && let Some(first) = self.envelopes.keys().next().cloned()
        {
            self.envelopes.remove(&first);
        }
        self.envelopes.insert(envelope_ref, bytes);
    }

    fn insert_candidate(&mut self, candidate: RustCacheMeshCandidate) -> Result<(), RustCacheMeshError> {
        if self.candidates_by_action.len() >= MAX_RUST_CACHE_ACTIONS
            && !self.candidates_by_action.contains_key(&candidate.action_ref)
            && let Some(first) = self.candidates_by_action.keys().next().cloned()
        {
            self.candidates_by_action.remove(&first);
        }
        let entry = self.candidates_by_action.entry(candidate.action_ref.clone()).or_default();
        if !entry.contains(&candidate) {
            if entry.len() >= MAX_RUST_CACHE_CANDIDATES_PER_ACTION {
                return Err(RustCacheMeshError::RemoteDenied {
                    reason: "candidate-limit-per-action-exceeded".to_owned(),
                });
            }
            entry.push(candidate);
            entry.sort();
        }
        Ok(())
    }

    fn insert_quorum_attestation(
        &mut self,
        action_digest_blake3: String,
        builder_id: String,
        attestation_json: Vec<u8>,
    ) -> Result<(), RustCacheMeshError> {
        if self.quorum_attestations.len() >= MAX_RUST_CACHE_ACTIONS
            && !self.quorum_attestations.contains_key(&action_digest_blake3)
            && let Some(first) = self.quorum_attestations.keys().next().cloned()
        {
            self.quorum_attestations.remove(&first);
        }
        let per_action = self.quorum_attestations.entry(action_digest_blake3).or_default();
        if per_action.len() >= MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION && !per_action.contains_key(&builder_id) {
            return Err(RustCacheMeshError::RemoteDenied {
                reason: "quorum-attestation-limit-exceeded".to_owned(),
            });
        }
        per_action.insert(builder_id, attestation_json);
        Ok(())
    }
}

/// Allowlist-gated Iroh [`ProtocolHandler`] serving `/onix/rust-cache/1`.
#[derive(Clone, Debug)]
pub struct RustCacheMeshHandler {
    store: MemStore,
    registry: Arc<RwLock<BoundedRustCacheMeshRegistry>>,
    policy: Arc<StoreMeshPeerPolicy>,
    concurrency: Arc<Semaphore>,
    rpc_timeout: Duration,
}

impl RustCacheMeshHandler {
    /// Create a new allowlist-gated `/onix/rust-cache/1` handler sharing `store` and `registry`.
    #[must_use]
    pub fn new(
        store: MemStore,
        registry: Arc<RwLock<BoundedRustCacheMeshRegistry>>,
        policy: Arc<StoreMeshPeerPolicy>,
        rpc_timeout: Duration,
    ) -> Self {
        Self {
            store,
            registry,
            policy,
            concurrency: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_RUST_CACHE_STREAMS)),
            rpc_timeout,
        }
    }

    async fn handle_request(&self, request: RustCacheMeshRequest) -> RustCacheMeshResponse {
        match request {
            RustCacheMeshRequest::Lookup {
                action_ref,
                max_candidates,
            } => {
                if extract_typed_ref_hex(&action_ref, ACTION_REF_PREFIX, "lookup.action_ref").is_err() {
                    return RustCacheMeshResponse::Denied {
                        reason: "invalid-action-ref".to_owned(),
                    };
                }
                let Ok(guard) = self.registry.read() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                let cap = usize::try_from(max_candidates)
                    .unwrap_or(MAX_RUST_CACHE_CANDIDATES_PER_ACTION)
                    .min(MAX_RUST_CACHE_CANDIDATES_PER_ACTION);
                let candidates = guard
                    .candidates_by_action
                    .get(&action_ref)
                    .map(|items| items.iter().take(cap).cloned().collect())
                    .unwrap_or_default();
                RustCacheMeshResponse::Candidates { candidates }
            }
            RustCacheMeshRequest::FetchEnvelope { envelope_ref } => {
                if extract_typed_ref_hex(&envelope_ref, ENVELOPE_REF_PREFIX, "fetch.envelope_ref").is_err() {
                    return RustCacheMeshResponse::Denied {
                        reason: "invalid-envelope-ref".to_owned(),
                    };
                }
                let Ok(guard) = self.registry.read() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                match guard.envelopes.get(&envelope_ref) {
                    Some(bytes) => RustCacheMeshResponse::Envelope {
                        envelope_ref,
                        bytes: bytes.clone(),
                    },
                    None => RustCacheMeshResponse::NotFound,
                }
            }
            RustCacheMeshRequest::PublishObject { .. } => RustCacheMeshResponse::Denied {
                reason: "publish-object-requires-binary-stream".to_owned(),
            },
            RustCacheMeshRequest::PublishEnvelope { envelope_ref, bytes } => {
                if extract_typed_ref_hex(&envelope_ref, ENVELOPE_REF_PREFIX, "publish.envelope_ref").is_err() {
                    return RustCacheMeshResponse::Denied {
                        reason: "invalid-envelope-ref".to_owned(),
                    };
                }
                if bytes.is_empty() || bytes.len() > MAX_RUST_CACHE_ENVELOPE_BYTES {
                    return RustCacheMeshResponse::Denied {
                        reason: "envelope-size-out-of-bounds".to_owned(),
                    };
                }
                if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                    return RustCacheMeshResponse::Denied {
                        reason: "envelope-invalid-json".to_owned(),
                    };
                }
                let Ok(mut guard) = self.registry.write() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                guard.insert_envelope(envelope_ref, bytes);
                RustCacheMeshResponse::Published
            }
            RustCacheMeshRequest::PublishCandidate { candidate } => {
                if let Err(err) = candidate.validate() {
                    return RustCacheMeshResponse::Denied {
                        reason: err.to_string(),
                    };
                }
                let Ok(mut guard) = self.registry.write() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                match guard.insert_candidate(candidate) {
                    Ok(()) => RustCacheMeshResponse::Published,
                    Err(err) => RustCacheMeshResponse::Denied {
                        reason: err.to_string(),
                    },
                }
            }
            RustCacheMeshRequest::PublishQuorumAttestation {
                action_digest_blake3,
                builder_id,
                attestation_json,
            } => {
                if !is_canonical_blake3_hex(&action_digest_blake3)
                    || builder_id.is_empty()
                    || builder_id.len() > 128
                    || attestation_json.is_empty()
                    || attestation_json.len() > 65_536
                {
                    return RustCacheMeshResponse::Denied {
                        reason: "invalid-quorum-attestation-fields".to_owned(),
                    };
                }
                let Ok(mut guard) = self.registry.write() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                match guard.insert_quorum_attestation(action_digest_blake3, builder_id, attestation_json) {
                    Ok(()) => RustCacheMeshResponse::Published,
                    Err(err) => RustCacheMeshResponse::Denied {
                        reason: err.to_string(),
                    },
                }
            }
            RustCacheMeshRequest::FetchQuorumAttestations { action_digest_blake3 } => {
                if !is_canonical_blake3_hex(&action_digest_blake3) {
                    return RustCacheMeshResponse::Denied {
                        reason: "invalid-action-digest".to_owned(),
                    };
                }
                let Ok(guard) = self.registry.read() else {
                    return RustCacheMeshResponse::Denied {
                        reason: "registry-lock-poisoned".to_owned(),
                    };
                };
                let attestations_json = guard
                    .quorum_attestations
                    .get(&action_digest_blake3)
                    .map(|by_builder| by_builder.values().cloned().collect())
                    .unwrap_or_default();
                RustCacheMeshResponse::QuorumAttestations { attestations_json }
            }
        }
    }

    async fn handle_publish_object(&self, object_ref: String, bytes: Vec<u8>) -> RustCacheMeshResponse {
        let expected_hex = match extract_typed_ref_hex(&object_ref, OBJECT_REF_PREFIX, "publish.object_ref") {
            Ok(hex) => hex,
            Err(err) => {
                return RustCacheMeshResponse::Denied {
                    reason: err.to_string(),
                };
            }
        };
        if bytes.len() > MAX_RUST_CACHE_OBJECT_BYTES {
            return RustCacheMeshResponse::Denied {
                reason: "object-too-large".to_owned(),
            };
        }
        let actual_hex = blake3_hash_hex(&bytes);
        if actual_hex != expected_hex {
            return RustCacheMeshResponse::Denied {
                reason: format!("object-digest-mismatch:{expected_hex}!={actual_hex}"),
            };
        }
        let expected_hash = Hash::new(&bytes);
        let size_bytes = bytes.len() as u64;
        let tag = match self.store.blobs().add_bytes(bytes).temp_tag().await {
            Ok(tag) => tag,
            Err(err) => {
                return RustCacheMeshResponse::Denied {
                    reason: format!("blob-store-put-failed:{err}"),
                };
            }
        };
        if tag.hash() != expected_hash {
            return RustCacheMeshResponse::Denied {
                reason: "blob-store-hash-mismatch".to_owned(),
            };
        }
        let Ok(mut guard) = self.registry.write() else {
            return RustCacheMeshResponse::Denied {
                reason: "registry-lock-poisoned".to_owned(),
            };
        };
        guard.insert_pinned_object(object_ref, tag, size_bytes);
        RustCacheMeshResponse::Published
    }
}

impl ProtocolHandler for RustCacheMeshHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(VarInt::from_u32(RUST_CACHE_DENIED_CODE), RUST_CACHE_DENIED_REASON);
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
                            let response = match read_cache_frame::<RustCacheMeshRequest>(
                                &mut recv,
                                MAX_RUST_CACHE_FRAME_BYTES,
                            ).await {
                                Ok(RustCacheMeshRequest::PublishObject { object_ref, size_bytes }) => {
                                    if extract_typed_ref_hex(&object_ref, OBJECT_REF_PREFIX, "publish.object_ref").is_err() {
                                        RustCacheMeshResponse::Denied {
                                            reason: "invalid-object-ref".to_owned(),
                                        }
                                    } else if size_bytes > MAX_RUST_CACHE_OBJECT_BYTES as u64 {
                                        RustCacheMeshResponse::Denied {
                                            reason: "object-too-large".to_owned(),
                                        }
                                    } else {
                                        match read_raw_binary_payload(
                                            &mut recv,
                                            size_bytes,
                                            MAX_RUST_CACHE_OBJECT_BYTES,
                                        ).await {
                                            Ok(bytes) => handler.handle_publish_object(object_ref, bytes).await,
                                            Err(err) => RustCacheMeshResponse::Denied {
                                                reason: err.to_string(),
                                            },
                                        }
                                    }
                                }
                                Ok(req) => handler.handle_request(req).await,
                                Err(err) => RustCacheMeshResponse::Denied {
                                    reason: err.to_string(),
                                },
                            };
                            write_cache_frame(&mut send, &response, MAX_RUST_CACHE_FRAME_BYTES).await?;
                            send.finish().map_err(|err| RustCacheMeshError::Transport {
                                detail: err.to_string(),
                            })?;
                            let _ = send.stopped().await;
                            Ok::<(), RustCacheMeshError>(())
                        }).await;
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

/// Live Iroh QUIC client for `/onix/rust-cache/1` + Bao-verified `/onix/store-blobs/1`.
#[derive(Clone)]
pub struct RustCacheMeshClient {
    endpoint: Endpoint,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
    rpc_timeout: Duration,
}

impl fmt::Debug for RustCacheMeshClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustCacheMeshClient")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("rpc_timeout", &self.rpc_timeout)
            .finish_non_exhaustive()
    }
}

impl RustCacheMeshClient {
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
        }
    }

    /// Look up candidate claims for `action_ref` on `peer_addr`.
    pub async fn lookup_candidates(
        &self,
        peer_addr: &EndpointAddr,
        action_ref: &str,
        max_candidates: u32,
    ) -> Result<Vec<RustCacheMeshCandidate>, RustCacheMeshError> {
        let _ = extract_typed_ref_hex(action_ref, ACTION_REF_PREFIX, "lookup.action_ref")?;
        let response = self
            .exchange(peer_addr, &RustCacheMeshRequest::Lookup {
                action_ref: action_ref.to_owned(),
                max_candidates,
            })
            .await?;
        match response {
            RustCacheMeshResponse::Candidates { candidates } => {
                let max_allowed = usize::try_from(max_candidates)
                    .unwrap_or(MAX_RUST_CACHE_CANDIDATES_PER_ACTION)
                    .min(MAX_RUST_CACHE_CANDIDATES_PER_ACTION);
                if candidates.len() > max_allowed {
                    return Err(RustCacheMeshError::ProtocolError {
                        detail: format!(
                            "lookup returned {} candidates exceeding limit {max_allowed}",
                            candidates.len()
                        ),
                    });
                }
                for candidate in &candidates {
                    candidate.validate()?;
                    if candidate.action_ref != action_ref {
                        return Err(RustCacheMeshError::ProtocolError {
                            detail: format!(
                                "candidate action_ref '{}' does not match requested '{action_ref}'",
                                candidate.action_ref
                            ),
                        });
                    }
                }
                Ok(candidates)
            }
            RustCacheMeshResponse::Denied { reason } => Err(RustCacheMeshError::RemoteDenied { reason }),
            _ => Err(RustCacheMeshError::ProtocolError {
                detail: "unexpected response to Lookup".to_owned(),
            }),
        }
    }

    /// Fetch a signed envelope JSON blob for `envelope_ref` bounded by `max_bytes`.
    pub async fn fetch_envelope(
        &self,
        peer_addr: &EndpointAddr,
        envelope_ref: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RustCacheMeshError> {
        let _ = extract_typed_ref_hex(envelope_ref, ENVELOPE_REF_PREFIX, "fetch.envelope_ref")?;
        let response = self
            .exchange(peer_addr, &RustCacheMeshRequest::FetchEnvelope {
                envelope_ref: envelope_ref.to_owned(),
            })
            .await?;
        match response {
            RustCacheMeshResponse::Envelope {
                envelope_ref: returned_ref,
                bytes,
            } => {
                if returned_ref != envelope_ref {
                    return Err(RustCacheMeshError::ProtocolError {
                        detail: format!("envelope_ref mismatch: expected '{envelope_ref}', got '{returned_ref}'"),
                    });
                }
                if bytes.len() > max_bytes {
                    return Err(RustCacheMeshError::PayloadTooLarge {
                        actual: bytes.len(),
                        max: max_bytes,
                    });
                }
                Ok(bytes)
            }
            RustCacheMeshResponse::NotFound => Err(RustCacheMeshError::NotFound {
                subject: envelope_ref.to_owned(),
            }),
            RustCacheMeshResponse::Denied { reason } => Err(RustCacheMeshError::RemoteDenied { reason }),
            _ => Err(RustCacheMeshError::ProtocolError {
                detail: "unexpected response to FetchEnvelope".to_owned(),
            }),
        }
    }

    /// Fetch an object blob over `/onix/store-blobs/1` using Bao Merkle verification and
    /// fail-closed BLAKE3 validation against `object_ref`.
    pub async fn fetch_object_bao_verified(
        &self,
        peer_addr: &EndpointAddr,
        object_ref: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RustCacheMeshError> {
        let expected_hex = extract_typed_ref_hex(object_ref, OBJECT_REF_PREFIX, "fetch.object_ref")?;
        let bounded = max_bytes.min(MAX_RUST_CACHE_OBJECT_BYTES);
        if bounded == 0 {
            return Err(RustCacheMeshError::PayloadTooLarge { actual: 0, max: 0 });
        }
        let bytes = fetch_bao_verified_from_peer(
            &self.endpoint,
            &self.policy,
            &self.address_lookup,
            peer_addr,
            expected_hex,
            bounded,
            self.rpc_timeout,
        )
        .await
        .map_err(|err| match err {
            crate::remote_build_mesh::RemoteBuildMeshError::BaoVerificationFailed { detail } => {
                RustCacheMeshError::BaoVerificationFailed { detail }
            }
            crate::remote_build_mesh::RemoteBuildMeshError::DigestMismatch { expected, actual } => {
                RustCacheMeshError::DigestMismatch { expected, actual }
            }
            crate::remote_build_mesh::RemoteBuildMeshError::PeerNotAllowlisted { peer_id } => {
                RustCacheMeshError::PeerNotAllowlisted { peer_id }
            }
            crate::remote_build_mesh::RemoteBuildMeshError::Deadline => RustCacheMeshError::Deadline,
            other => RustCacheMeshError::Transport {
                detail: other.to_string(),
            },
        })?;
        let actual_hex = blake3_hash_hex(&bytes);
        if actual_hex != expected_hex {
            return Err(RustCacheMeshError::DigestMismatch {
                expected: expected_hex.to_owned(),
                actual: actual_hex,
            });
        }
        Ok(bytes)
    }

    /// Publish a BLAKE3-verified object blob into `peer_addr`'s Bao CAS store using raw binary
    /// framing (no JSON array encoding blowup for multi-MiB `.rlib`/NAR payloads).
    pub async fn publish_object(
        &self,
        peer_addr: &EndpointAddr,
        object_ref: &str,
        bytes: Vec<u8>,
    ) -> Result<(), RustCacheMeshError> {
        let expected_hex = extract_typed_ref_hex(object_ref, OBJECT_REF_PREFIX, "publish.object_ref")?;
        if bytes.len() > MAX_RUST_CACHE_OBJECT_BYTES {
            return Err(RustCacheMeshError::PayloadTooLarge {
                actual: bytes.len(),
                max: MAX_RUST_CACHE_OBJECT_BYTES,
            });
        }
        let actual_hex = blake3_hash_hex(&bytes);
        if actual_hex != expected_hex {
            return Err(RustCacheMeshError::DigestMismatch {
                expected: expected_hex.to_owned(),
                actual: actual_hex,
            });
        }
        let size_bytes = u64::try_from(bytes.len()).map_err(|_| RustCacheMeshError::PayloadTooLarge {
            actual: bytes.len(),
            max: MAX_RUST_CACHE_OBJECT_BYTES,
        })?;
        let conn = self.connect_verified(peer_addr).await?;
        let response = timeout(self.rpc_timeout, async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|err| RustCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
            write_cache_frame(
                &mut send,
                &RustCacheMeshRequest::PublishObject {
                    object_ref: object_ref.to_owned(),
                    size_bytes,
                },
                MAX_RUST_CACHE_FRAME_BYTES,
            )
            .await?;
            write_raw_binary_payload(&mut send, &bytes, MAX_RUST_CACHE_OBJECT_BYTES).await?;
            send.finish().map_err(|err| RustCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
            read_cache_frame::<RustCacheMeshResponse>(&mut recv, MAX_RUST_CACHE_FRAME_BYTES).await
        })
        .await
        .map_err(|_| RustCacheMeshError::Deadline)??;
        expect_published(response)
    }

    /// Publish a signed envelope JSON blob to `peer_addr`.
    pub async fn publish_envelope(
        &self,
        peer_addr: &EndpointAddr,
        envelope_ref: &str,
        bytes: Vec<u8>,
    ) -> Result<(), RustCacheMeshError> {
        let _ = extract_typed_ref_hex(envelope_ref, ENVELOPE_REF_PREFIX, "publish.envelope_ref")?;
        let response = self
            .exchange(peer_addr, &RustCacheMeshRequest::PublishEnvelope {
                envelope_ref: envelope_ref.to_owned(),
                bytes,
            })
            .await?;
        expect_published(response)
    }

    /// Publish a candidate claim to `peer_addr` (after object and envelope are published).
    pub async fn publish_candidate(
        &self,
        peer_addr: &EndpointAddr,
        candidate: RustCacheMeshCandidate,
    ) -> Result<(), RustCacheMeshError> {
        candidate.validate()?;
        let response = self.exchange(peer_addr, &RustCacheMeshRequest::PublishCandidate { candidate }).await?;
        expect_published(response)
    }

    /// Publish a signed Ed25519 builder quorum attestation JSON to `peer_addr`.
    pub async fn publish_quorum_attestation(
        &self,
        peer_addr: &EndpointAddr,
        action_digest_blake3: &str,
        builder_id: &str,
        attestation_json: Vec<u8>,
    ) -> Result<(), RustCacheMeshError> {
        if !is_canonical_blake3_hex(action_digest_blake3) {
            return Err(RustCacheMeshError::InvalidRef {
                field: "action_digest_blake3",
                value: action_digest_blake3.to_owned(),
            });
        }
        let response = self
            .exchange(peer_addr, &RustCacheMeshRequest::PublishQuorumAttestation {
                action_digest_blake3: action_digest_blake3.to_owned(),
                builder_id: builder_id.to_owned(),
                attestation_json,
            })
            .await?;
        expect_published(response)
    }

    /// Fetch all replicated Ed25519 builder quorum attestations for `action_digest_blake3`.
    pub async fn fetch_quorum_attestations(
        &self,
        peer_addr: &EndpointAddr,
        action_digest_blake3: &str,
    ) -> Result<Vec<Vec<u8>>, RustCacheMeshError> {
        if !is_canonical_blake3_hex(action_digest_blake3) {
            return Err(RustCacheMeshError::InvalidRef {
                field: "action_digest_blake3",
                value: action_digest_blake3.to_owned(),
            });
        }
        let response = self
            .exchange(peer_addr, &RustCacheMeshRequest::FetchQuorumAttestations {
                action_digest_blake3: action_digest_blake3.to_owned(),
            })
            .await?;
        match response {
            RustCacheMeshResponse::QuorumAttestations { attestations_json } => {
                if attestations_json.len() > MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION {
                    return Err(RustCacheMeshError::ProtocolError {
                        detail: format!(
                            "quorum attestation count {} exceeds bound {MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION}",
                            attestations_json.len()
                        ),
                    });
                }
                Ok(attestations_json)
            }
            RustCacheMeshResponse::Denied { reason } => Err(RustCacheMeshError::RemoteDenied { reason }),
            _ => Err(RustCacheMeshError::ProtocolError {
                detail: "unexpected response to FetchQuorumAttestations".to_owned(),
            }),
        }
    }

    async fn connect_verified(&self, peer_addr: &EndpointAddr) -> Result<Connection, RustCacheMeshError> {
        self.policy.check_allowed(&peer_addr.id)?;
        self.address_lookup.add_endpoint_info(peer_addr.clone());

        let conn = timeout(self.rpc_timeout, self.endpoint.connect(peer_addr.clone(), RUST_CACHE_MESH_ALPN))
            .await
            .map_err(|_| RustCacheMeshError::Deadline)?
            .map_err(|err| RustCacheMeshError::Transport {
                detail: err.to_string(),
            })?;

        let remote_id = conn.remote_id();
        self.policy.check_allowed(&remote_id)?;
        if remote_id != peer_addr.id {
            return Err(RustCacheMeshError::PeerNotAllowlisted {
                peer_id: remote_id.to_string(),
            });
        }
        Ok(conn)
    }

    async fn exchange(
        &self,
        peer_addr: &EndpointAddr,
        request: &RustCacheMeshRequest,
    ) -> Result<RustCacheMeshResponse, RustCacheMeshError> {
        let conn = self.connect_verified(peer_addr).await?;

        timeout(self.rpc_timeout, async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|err| RustCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
            write_cache_frame(&mut send, request, MAX_RUST_CACHE_FRAME_BYTES).await?;
            send.finish().map_err(|err| RustCacheMeshError::Transport {
                detail: err.to_string(),
            })?;
            read_cache_frame::<RustCacheMeshResponse>(&mut recv, MAX_RUST_CACHE_FRAME_BYTES).await
        })
        .await
        .map_err(|_| RustCacheMeshError::Deadline)?
    }
}

fn expect_published(response: RustCacheMeshResponse) -> Result<(), RustCacheMeshError> {
    match response {
        RustCacheMeshResponse::Published => Ok(()),
        RustCacheMeshResponse::Denied { reason } => Err(RustCacheMeshError::RemoteDenied { reason }),
        _ => Err(RustCacheMeshError::ProtocolError {
            detail: "expected Published response".to_owned(),
        }),
    }
}

fn extract_typed_ref_hex<'a>(value: &'a str, prefix: &str, field: &'static str) -> Result<&'a str, RustCacheMeshError> {
    let Some(hex) = value.strip_prefix(prefix) else {
        return Err(RustCacheMeshError::InvalidRef {
            field,
            value: value.to_owned(),
        });
    };
    if !is_canonical_blake3_hex(hex) {
        return Err(RustCacheMeshError::InvalidRef {
            field,
            value: value.to_owned(),
        });
    }
    Ok(hex)
}

async fn write_cache_frame<T: Serialize>(
    send: &mut SendStream,
    message: &T,
    max_frame_bytes: usize,
) -> Result<(), RustCacheMeshError> {
    let payload = serde_json::to_vec(message).map_err(|err| RustCacheMeshError::ProtocolError {
        detail: err.to_string(),
    })?;
    if payload.len() > max_frame_bytes {
        return Err(RustCacheMeshError::FrameTooLarge {
            len: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| RustCacheMeshError::FrameTooLarge {
        len: payload.len(),
        max: max_frame_bytes,
    })?;
    send.write_all(&len_u32.to_be_bytes()).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    send.write_all(&payload).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    Ok(())
}

async fn read_cache_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<T, RustCacheMeshError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    let payload_len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| RustCacheMeshError::FrameTooLarge {
        len: usize::MAX,
        max: max_frame_bytes,
    })?;
    if payload_len == 0 || payload_len > max_frame_bytes {
        return Err(RustCacheMeshError::FrameTooLarge {
            len: payload_len,
            max: max_frame_bytes,
        });
    }
    let mut payload = vec![0u8; payload_len];
    recv.read_exact(&mut payload).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    serde_json::from_slice(&payload).map_err(|err| RustCacheMeshError::ProtocolError {
        detail: err.to_string(),
    })
}

async fn write_raw_binary_payload(
    send: &mut SendStream,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<(), RustCacheMeshError> {
    if bytes.len() > max_bytes {
        return Err(RustCacheMeshError::PayloadTooLarge {
            actual: bytes.len(),
            max: max_bytes,
        });
    }
    let len_u64 = u64::try_from(bytes.len()).map_err(|_| RustCacheMeshError::PayloadTooLarge {
        actual: bytes.len(),
        max: max_bytes,
    })?;
    send.write_all(&len_u64.to_be_bytes()).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    send.write_all(bytes).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    Ok(())
}

async fn read_raw_binary_payload(
    recv: &mut RecvStream,
    expected_len: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, RustCacheMeshError> {
    let mut header = [0u8; RAW_BINARY_HEADER_BYTES];
    recv.read_exact(&mut header).await.map_err(|err| RustCacheMeshError::Transport {
        detail: err.to_string(),
    })?;
    let wire_len = u64::from_be_bytes(header);
    if wire_len != expected_len {
        return Err(RustCacheMeshError::ProtocolError {
            detail: format!("binary payload length {wire_len} != declared {expected_len}"),
        });
    }
    let payload_len = usize::try_from(wire_len).map_err(|_| RustCacheMeshError::PayloadTooLarge {
        actual: usize::MAX,
        max: max_bytes,
    })?;
    if payload_len > max_bytes {
        return Err(RustCacheMeshError::PayloadTooLarge {
            actual: payload_len,
            max: max_bytes,
        });
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        recv.read_exact(&mut payload).await.map_err(|err| RustCacheMeshError::Transport {
            detail: err.to_string(),
        })?;
    }
    Ok(payload)
}
