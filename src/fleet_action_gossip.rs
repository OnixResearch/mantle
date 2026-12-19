//! Fleet-Wide Live In-Flight Action Coalescing & Work Stealing Over Gossip
//! (Frontier Pillar #5).
//!
//! Provides Ed25519-signed gossip envelopes (`onix.action-inflight.v1`) that plug
//! directly into `iroh-gossip` topic payloads or the built-in live Tokio TCP peer
//! mesh transport (`FleetGossipNode`). Prevents duplicate builds across a fleet by
//! coalescing concurrent requests for the same `action_digest`, wakes attached peers
//! immediately upon `Completed` broadcasts, and supports deterministic single-winner
//! work stealing (`WorkOffer` / `WorkClaim`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use parking_lot::RwLock;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use crate::errors::RunError;

/// Canonical schema identifier for fleet in-flight action gossip envelopes.
pub const FLEET_ACTION_GOSSIP_SCHEMA: &str = "onix.action-inflight.v1";

/// Canonical `iroh-gossip` topic name for fleet in-flight action gossip.
pub const FLEET_ACTION_GOSSIP_TOPIC: &str = "onix.action-inflight.v1";

const MAX_WIRE_FRAME_BYTES: usize = 1024 * 1024;
const PEER_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const BROADCAST_CHANNEL_CAPACITY: usize = 256;

/// Fleet-wide action lifecycle and work-stealing events broadcast over gossip.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionGossipEvent {
    Started {
        action_digest: String,
        worker_id: String,
        sandbox_profile_hash: String,
        estimated_ms: u64,
    },
    Completed {
        action_digest: String,
        worker_id: String,
        output_blake3: String,
        blob_ticket: Option<String>,
        elapsed_ms: u64,
    },
    Failed {
        action_digest: String,
        worker_id: String,
        reason: String,
    },
    WorkOffer {
        action_digest: String,
        origin_worker_id: String,
        sandbox_profile_hash: String,
        priority: u32,
    },
    WorkClaim {
        action_digest: String,
        thief_worker_id: String,
        origin_worker_id: String,
    },
}

/// Ed25519-signed wire envelope for [`ActionGossipEvent`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignedActionGossipEnvelope {
    pub schema: String,
    pub sender_pubkey_hex: String,
    pub timestamp_ms: u64,
    pub event: ActionGossipEvent,
    pub signature_hex: String,
}

impl SignedActionGossipEnvelope {
    /// Sign `event` with `signing_key` at `timestamp_ms` under [`FLEET_ACTION_GOSSIP_SCHEMA`].
    #[must_use]
    pub fn sign(signing_key: &SigningKey, timestamp_ms: u64, event: ActionGossipEvent) -> Self {
        let sender_pubkey_hex = encode_lower_hex(signing_key.verifying_key().as_bytes());
        let payload = canonical_signing_payload(
            FLEET_ACTION_GOSSIP_SCHEMA,
            &sender_pubkey_hex,
            timestamp_ms,
            &event,
        );
        let signature = signing_key.sign(&payload);
        Self {
            schema: FLEET_ACTION_GOSSIP_SCHEMA.to_owned(),
            sender_pubkey_hex,
            timestamp_ms,
            event,
            signature_hex: encode_lower_hex(&signature.to_bytes()),
        }
    }

    /// Verify schema, Ed25519 public key, and signature over the canonical payload.
    pub fn verify(&self) -> Result<(), RunError> {
        if self.schema != FLEET_ACTION_GOSSIP_SCHEMA {
            return Err(RunError::Internal(format!(
                "invalid action gossip schema '{}', expected '{FLEET_ACTION_GOSSIP_SCHEMA}'",
                self.schema
            )));
        }
        let pubkey_bytes: [u8; 32] = decode_lower_hex_fixed(&self.sender_pubkey_hex)
            .ok_or_else(|| {
                RunError::Internal("invalid sender_pubkey_hex in action gossip envelope".to_owned())
            })?;
        let verifying_key = VerifyingKey::from_bytes(&pubkey_bytes).map_err(|err| {
            RunError::Internal(format!(
                "invalid Ed25519 sender public key in action gossip envelope: {err}"
            ))
        })?;

        let sig_bytes: [u8; 64] = decode_lower_hex_fixed(&self.signature_hex).ok_or_else(|| {
            RunError::Internal("invalid signature_hex in action gossip envelope".to_owned())
        })?;
        let signature = Signature::from_bytes(&sig_bytes);

        let payload = canonical_signing_payload(
            &self.schema,
            &self.sender_pubkey_hex,
            self.timestamp_ms,
            &self.event,
        );
        verifying_key.verify(&payload, &signature).map_err(|err| {
            RunError::Internal(format!(
                "action gossip envelope Ed25519 signature verification failed: {err}"
            ))
        })
    }

    /// Encode this envelope into canonical wire JSON bytes (suitable for `iroh-gossip` payloads).
    pub fn to_wire_bytes(&self) -> Result<Vec<u8>, RunError> {
        let bytes = serde_json::to_vec(self).map_err(|err| {
            RunError::Internal(format!("failed to serialize action gossip envelope: {err}"))
        })?;
        if bytes.len() > MAX_WIRE_FRAME_BYTES {
            return Err(RunError::Internal(format!(
                "action gossip envelope exceeds max wire frame size ({} > {MAX_WIRE_FRAME_BYTES})",
                bytes.len()
            )));
        }
        Ok(bytes)
    }

    /// Decode and Ed25519-verify an envelope from wire bytes.
    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self, RunError> {
        if bytes.len() > MAX_WIRE_FRAME_BYTES {
            return Err(RunError::Internal(format!(
                "incoming action gossip frame exceeds max size ({} > {MAX_WIRE_FRAME_BYTES})",
                bytes.len()
            )));
        }
        let envelope: Self = serde_json::from_slice(bytes).map_err(|err| {
            RunError::Internal(format!("failed to decode action gossip envelope: {err}"))
        })?;
        envelope.verify()?;
        Ok(envelope)
    }
}

/// Generate a fresh Ed25519 [`SigningKey`] from OS entropy.
#[must_use]
pub fn generate_signing_key() -> SigningKey {
    let mut secret = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut secret);
    SigningKey::from_bytes(&secret)
}

/// Live in-flight execution record reported by a fleet peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InFlightPeerEntry {
    pub action_digest: String,
    pub worker_id: String,
    pub sandbox_profile_hash: String,
    pub estimated_ms: u64,
    pub started_at_ms: u64,
    pub sender_pubkey_hex: String,
}

/// Completed action record reported by a fleet peer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompletedActionEntry {
    pub action_digest: String,
    pub worker_id: String,
    pub output_blake3: String,
    pub blob_ticket: Option<String>,
    pub elapsed_ms: u64,
    pub completed_at_ms: u64,
}

/// Ready-frontier work item offered by a busy peer for work stealing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkOfferEntry {
    pub action_digest: String,
    pub origin_worker_id: String,
    pub sandbox_profile_hash: String,
    pub priority: u32,
    pub offered_at_ms: u64,
}

/// Deterministic single-winner claim for a stolen work item.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkClaimWinner {
    pub action_digest: String,
    pub thief_worker_id: String,
    pub origin_worker_id: String,
    pub claimed_at_ms: u64,
}

/// Coalescing decision made before executing an action locally.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CoalesceDecision {
    ExecuteLocally,
    AttachToInFlight {
        owner_worker_id: String,
    },
    AlreadyCompleted {
        output_blake3: String,
        blob_ticket: Option<String>,
    },
}

/// Pure deterministic state machine tracking fleet in-flight actions, completions,
/// work offers, and single-winner work-stealing claims.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetActionCoordinator {
    local_worker_id: String,
    in_flight: BTreeMap<String, InFlightPeerEntry>,
    completed: BTreeMap<String, CompletedActionEntry>,
    work_offers: BTreeMap<String, WorkOfferEntry>,
    work_claims: BTreeMap<String, WorkClaimWinner>,
}

impl FleetActionCoordinator {
    /// Create a new coordinator for `local_worker_id`.
    #[must_use]
    pub fn new(local_worker_id: impl Into<String>) -> Self {
        Self {
            local_worker_id: local_worker_id.into(),
            in_flight: BTreeMap::new(),
            completed: BTreeMap::new(),
            work_offers: BTreeMap::new(),
            work_claims: BTreeMap::new(),
        }
    }

    /// Return the local worker identifier.
    #[must_use]
    pub fn local_worker_id(&self) -> &str {
        &self.local_worker_id
    }

    /// Return currently tracked in-flight peer actions keyed by `action_digest`.
    #[must_use]
    pub fn in_flight(&self) -> &BTreeMap<String, InFlightPeerEntry> {
        &self.in_flight
    }

    /// Return completed peer actions keyed by `action_digest`.
    #[must_use]
    pub fn completed(&self) -> &BTreeMap<String, CompletedActionEntry> {
        &self.completed
    }

    /// Return open work-stealing offers keyed by `action_digest`.
    #[must_use]
    pub fn work_offers(&self) -> &BTreeMap<String, WorkOfferEntry> {
        &self.work_offers
    }

    /// Return deterministic work-claim winners keyed by `action_digest`.
    #[must_use]
    pub fn work_claims(&self) -> &BTreeMap<String, WorkClaimWinner> {
        &self.work_claims
    }

    /// Return the current deterministic work-claim winner for `action_digest`, if any.
    #[must_use]
    pub fn claim_winner(&self, action_digest: &str) -> Option<&WorkClaimWinner> {
        self.work_claims.get(action_digest)
    }

    /// Decide whether `local_worker_id` should execute `action_digest` locally, attach
    /// to an in-flight peer, or consume an already-completed result.
    #[must_use]
    pub fn coalesce_decision(&self, action_digest: &str) -> CoalesceDecision {
        if let Some(done) = self.completed.get(action_digest) {
            return CoalesceDecision::AlreadyCompleted {
                output_blake3: done.output_blake3.clone(),
                blob_ticket: done.blob_ticket.clone(),
            };
        }
        if let Some(entry) = self.in_flight.get(action_digest)
            && entry.worker_id != self.local_worker_id
        {
            return CoalesceDecision::AttachToInFlight {
                owner_worker_id: entry.worker_id.clone(),
            };
        }
        CoalesceDecision::ExecuteLocally
    }

    /// Verify and apply a signed gossip envelope to the coordinator state.
    ///
    /// Conflict resolution for `Started` and `WorkClaim` is deterministic and
    /// commutative: `(timestamp_ms, worker_id)` lexicographical minimum always wins,
    /// ensuring all peers converge to identical state regardless of message ordering.
    pub fn apply_verified_envelope(
        &mut self,
        envelope: &SignedActionGossipEnvelope,
    ) -> Result<(), RunError> {
        envelope.verify()?;
        match &envelope.event {
            ActionGossipEvent::Started {
                action_digest,
                worker_id,
                sandbox_profile_hash,
                estimated_ms,
            } => {
                if self.completed.contains_key(action_digest) {
                    return Ok(());
                }
                let candidate = InFlightPeerEntry {
                    action_digest: action_digest.clone(),
                    worker_id: worker_id.clone(),
                    sandbox_profile_hash: sandbox_profile_hash.clone(),
                    estimated_ms: *estimated_ms,
                    started_at_ms: envelope.timestamp_ms,
                    sender_pubkey_hex: envelope.sender_pubkey_hex.clone(),
                };
                match self.in_flight.get(action_digest) {
                    Some(existing)
                        if (existing.started_at_ms, existing.worker_id.as_str())
                            <= (candidate.started_at_ms, candidate.worker_id.as_str()) => {}
                    _ => {
                        self.in_flight.insert(action_digest.clone(), candidate);
                    }
                }
            }
            ActionGossipEvent::Completed {
                action_digest,
                worker_id,
                output_blake3,
                blob_ticket,
                elapsed_ms,
            } => {
                self.in_flight.remove(action_digest);
                self.work_offers.remove(action_digest);
                self.completed.insert(
                    action_digest.clone(),
                    CompletedActionEntry {
                        action_digest: action_digest.clone(),
                        worker_id: worker_id.clone(),
                        output_blake3: output_blake3.clone(),
                        blob_ticket: blob_ticket.clone(),
                        elapsed_ms: *elapsed_ms,
                        completed_at_ms: envelope.timestamp_ms,
                    },
                );
            }
            ActionGossipEvent::Failed {
                action_digest,
                worker_id,
                ..
            } => {
                if self
                    .in_flight
                    .get(action_digest)
                    .is_some_and(|entry| entry.worker_id == *worker_id)
                {
                    self.in_flight.remove(action_digest);
                }
            }
            ActionGossipEvent::WorkOffer {
                action_digest,
                origin_worker_id,
                sandbox_profile_hash,
                priority,
            } => {
                if self.completed.contains_key(action_digest) {
                    return Ok(());
                }
                self.work_offers.insert(
                    action_digest.clone(),
                    WorkOfferEntry {
                        action_digest: action_digest.clone(),
                        origin_worker_id: origin_worker_id.clone(),
                        sandbox_profile_hash: sandbox_profile_hash.clone(),
                        priority: *priority,
                        offered_at_ms: envelope.timestamp_ms,
                    },
                );
            }
            ActionGossipEvent::WorkClaim {
                action_digest,
                thief_worker_id,
                origin_worker_id,
            } => {
                if self.completed.contains_key(action_digest) {
                    return Ok(());
                }
                let candidate = WorkClaimWinner {
                    action_digest: action_digest.clone(),
                    thief_worker_id: thief_worker_id.clone(),
                    origin_worker_id: origin_worker_id.clone(),
                    claimed_at_ms: envelope.timestamp_ms,
                };
                match self.work_claims.get(action_digest) {
                    Some(existing)
                        if (existing.claimed_at_ms, existing.thief_worker_id.as_str())
                            <= (candidate.claimed_at_ms, candidate.thief_worker_id.as_str()) => {}
                    _ => {
                        self.work_claims.insert(action_digest.clone(), candidate);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Pluggable gossip transport abstraction so [`FleetGossipNode`] can publish
/// [`SignedActionGossipEnvelope`] wire payloads over loopback/LAN TCP meshes
/// or directly into `iroh-gossip` topic senders.
#[async_trait]
pub trait GossipTransport: Send + Sync {
    /// Publish a serialized, signed gossip envelope payload onto `topic`.
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), RunError>;
}

/// Live framed-TCP peer mesh transport used by [`FleetGossipNode`].
#[derive(Clone, Debug, Default)]
pub struct TcpPeerMeshTransport {
    peers: Arc<RwLock<BTreeSet<SocketAddr>>>,
}

impl TcpPeerMeshTransport {
    /// Create an empty TCP peer mesh transport.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a peer socket address to broadcast envelopes to.
    pub fn add_peer(&self, addr: SocketAddr) {
        self.peers.write().insert(addr);
    }

    /// Return a snapshot of currently registered peer addresses.
    #[must_use]
    pub fn peers(&self) -> Vec<SocketAddr> {
        self.peers.read().iter().copied().collect()
    }
}

#[async_trait]
impl GossipTransport for TcpPeerMeshTransport {
    async fn publish(&self, _topic: &str, payload: Vec<u8>) -> Result<(), RunError> {
        let len_u32 = u32::try_from(payload.len()).map_err(|_| {
            RunError::Internal(format!("gossip frame too large ({} bytes)", payload.len()))
        })?;
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&len_u32.to_be_bytes());
        frame.extend_from_slice(&payload);
        let frame = Arc::new(frame);

        let peers = self.peers();
        let mut handles = Vec::with_capacity(peers.len());
        for peer in peers {
            let bytes = Arc::clone(&frame);
            handles.push(tokio::spawn(async move {
                let _ = timeout(PEER_SEND_TIMEOUT, async {
                    if let Ok(mut stream) = TcpStream::connect(peer).await {
                        let _ = stream.write_all(&bytes).await;
                        let _ = stream.shutdown().await;
                    }
                })
                .await;
            }));
        }
        for handle in handles {
            let _ = handle.await;
        }
        Ok(())
    }
}

/// Live asynchronous fleet gossip node bound to a real loopback/LAN TCP socket.
///
/// Receives Ed25519-signed [`SignedActionGossipEnvelope`] frames from peers,
/// verifies signatures, updates [`FleetActionCoordinator`], and immediately wakes
/// coalesced waiters via an internal broadcast channel.
pub struct FleetGossipNode {
    worker_id: String,
    signing_key: SigningKey,
    local_addr: SocketAddr,
    transport: TcpPeerMeshTransport,
    coordinator: Arc<RwLock<FleetActionCoordinator>>,
    events_tx: broadcast::Sender<SignedActionGossipEnvelope>,
    listener_task: JoinHandle<()>,
}

impl FleetGossipNode {
    /// Bind a live gossip node for `worker_id` on `bind_addr` (e.g. `127.0.0.1:0`).
    pub async fn bind(
        worker_id: impl Into<String>,
        signing_key: SigningKey,
        bind_addr: SocketAddr,
    ) -> Result<Self, RunError> {
        let worker_id = worker_id.into();
        let listener = TcpListener::bind(bind_addr).await.map_err(|err| {
            RunError::Internal(format!(
                "failed to bind FleetGossipNode on {bind_addr}: {err}"
            ))
        })?;
        let local_addr = listener.local_addr().map_err(|err| {
            RunError::Internal(format!("failed to query FleetGossipNode local_addr: {err}"))
        })?;

        let coordinator = Arc::new(RwLock::new(FleetActionCoordinator::new(worker_id.clone())));
        let (events_tx, _) = broadcast::channel(BROADCAST_CHANNEL_CAPACITY);
        let transport = TcpPeerMeshTransport::new();

        let task_coord = Arc::clone(&coordinator);
        let task_tx = events_tx.clone();
        let listener_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _peer_addr)) = listener.accept().await else {
                    break;
                };
                let coord = Arc::clone(&task_coord);
                let tx = task_tx.clone();
                tokio::spawn(async move {
                    let mut len_buf = [0u8; 4];
                    if stream.read_exact(&mut len_buf).await.is_err() {
                        return;
                    }
                    let frame_len = u32::from_be_bytes(len_buf) as usize;
                    if frame_len == 0 || frame_len > MAX_WIRE_FRAME_BYTES {
                        return;
                    }
                    let mut payload = vec![0u8; frame_len];
                    if stream.read_exact(&mut payload).await.is_err() {
                        return;
                    }
                    let Ok(envelope) = SignedActionGossipEnvelope::from_wire_bytes(&payload) else {
                        return;
                    };
                    if coord.write().apply_verified_envelope(&envelope).is_ok() {
                        let _ = tx.send(envelope);
                    }
                });
            }
        });

        Ok(Self {
            worker_id,
            signing_key,
            local_addr,
            transport,
            coordinator,
            events_tx,
            listener_task,
        })
    }

    /// Return this node's bound socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Return this node's worker identifier.
    #[must_use]
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// Register a peer socket address for gossip fan-out.
    pub fn add_peer(&self, peer_addr: SocketAddr) {
        if peer_addr != self.local_addr {
            self.transport.add_peer(peer_addr);
        }
    }

    /// Return a clone of the current [`FleetActionCoordinator`] state.
    #[must_use]
    pub fn coordinator_snapshot(&self) -> FleetActionCoordinator {
        self.coordinator.read().clone()
    }

    /// Return the current deterministic work-claim winner for `action_digest`, if any.
    #[must_use]
    pub fn claim_winner(&self, action_digest: &str) -> Option<WorkClaimWinner> {
        self.coordinator.read().claim_winner(action_digest).cloned()
    }

    /// Sign, apply locally, and broadcast an [`ActionGossipEvent`] to all registered peers.
    pub async fn broadcast_event(
        &self,
        event: ActionGossipEvent,
    ) -> Result<SignedActionGossipEnvelope, RunError> {
        let envelope = SignedActionGossipEnvelope::sign(&self.signing_key, unix_now_ms(), event);
        self.coordinator
            .write()
            .apply_verified_envelope(&envelope)?;
        let _ = self.events_tx.send(envelope.clone());
        let wire = envelope.to_wire_bytes()?;
        self.transport
            .publish(FLEET_ACTION_GOSSIP_TOPIC, wire)
            .await?;
        Ok(envelope)
    }

    /// Check whether `action_digest` is already completed or in-flight on a peer.
    ///
    /// If no peer is currently building it, announces `Started` across the fleet
    /// and returns [`CoalesceDecision::ExecuteLocally`]. Otherwise returns
    /// [`CoalesceDecision::AttachToInFlight`] or [`CoalesceDecision::AlreadyCompleted`]
    /// without starting a duplicate build.
    pub async fn decide_or_announce_start(
        &self,
        action_digest: &str,
        sandbox_profile_hash: &str,
        estimated_ms: u64,
    ) -> Result<CoalesceDecision, RunError> {
        let decision = self.coordinator.read().coalesce_decision(action_digest);
        if decision != CoalesceDecision::ExecuteLocally {
            return Ok(decision);
        }

        self.broadcast_event(ActionGossipEvent::Started {
            action_digest: action_digest.to_owned(),
            worker_id: self.worker_id.clone(),
            sandbox_profile_hash: sandbox_profile_hash.to_owned(),
            estimated_ms,
        })
        .await?;

        Ok(CoalesceDecision::ExecuteLocally)
    }

    /// Broadcast `Completed` for `action_digest` with its verified `output_blake3`
    /// and optional `iroh-blobs` `blob_ticket`.
    pub async fn announce_completed(
        &self,
        action_digest: &str,
        output_blake3: &str,
        blob_ticket: Option<String>,
        elapsed_ms: u64,
    ) -> Result<SignedActionGossipEnvelope, RunError> {
        self.broadcast_event(ActionGossipEvent::Completed {
            action_digest: action_digest.to_owned(),
            worker_id: self.worker_id.clone(),
            output_blake3: output_blake3.to_owned(),
            blob_ticket,
            elapsed_ms,
        })
        .await
    }

    /// Broadcast `Failed` for `action_digest` so attached peers can fail over or retry.
    pub async fn announce_failed(
        &self,
        action_digest: &str,
        reason: &str,
    ) -> Result<SignedActionGossipEnvelope, RunError> {
        self.broadcast_event(ActionGossipEvent::Failed {
            action_digest: action_digest.to_owned(),
            worker_id: self.worker_id.clone(),
            reason: reason.to_owned(),
        })
        .await
    }

    /// Wait reactively for `action_digest` to complete via peer gossip.
    ///
    /// Wakes immediately when the owning peer broadcasts `Completed`. Returns an error
    /// if the peer broadcasts `Failed` or if `wait_timeout` expires.
    pub async fn wait_for_coalesced_completion(
        &self,
        action_digest: &str,
        wait_timeout: Duration,
    ) -> Result<CompletedActionEntry, RunError> {
        let mut rx = self.events_tx.subscribe();
        if let Some(done) = self.coordinator.read().completed().get(action_digest) {
            return Ok(done.clone());
        }

        let deadline = Instant::now() + wait_timeout;
        loop {
            match timeout_at(deadline, rx.recv()).await {
                Err(_) => {
                    return Err(RunError::Internal(format!(
                        "timed out waiting for coalesced completion of action {action_digest}"
                    )));
                }
                Ok(Ok(envelope)) => match &envelope.event {
                    ActionGossipEvent::Completed {
                        action_digest: done_digest,
                        ..
                    } if done_digest == action_digest => {
                        if let Some(done) = self.coordinator.read().completed().get(action_digest) {
                            return Ok(done.clone());
                        }
                    }
                    ActionGossipEvent::Failed {
                        action_digest: failed_digest,
                        worker_id,
                        reason,
                    } if failed_digest == action_digest => {
                        return Err(RunError::Build(format!(
                            "in-flight peer {worker_id} failed action {action_digest}: {reason}"
                        )));
                    }
                    _ => {}
                },
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(done) = self.coordinator.read().completed().get(action_digest) {
                        return Ok(done.clone());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(RunError::Internal(format!(
                        "gossip channel closed while waiting for action {action_digest}"
                    )));
                }
            }
        }
    }

    /// Broadcast a `WorkOffer` for a ready-frontier action so idle peers can steal it.
    pub async fn offer_work(
        &self,
        action_digest: &str,
        sandbox_profile_hash: &str,
        priority: u32,
    ) -> Result<SignedActionGossipEnvelope, RunError> {
        self.broadcast_event(ActionGossipEvent::WorkOffer {
            action_digest: action_digest.to_owned(),
            origin_worker_id: self.worker_id.clone(),
            sandbox_profile_hash: sandbox_profile_hash.to_owned(),
            priority,
        })
        .await
    }

    /// Attempt to steal an offered ready-frontier action by broadcasting a signed `WorkClaim`.
    ///
    /// Returns `Ok(Some(winner))` with the deterministic winner if an offer exists,
    /// or `Ok(None)` if no offer is currently known for `action_digest`.
    pub async fn try_steal_work(
        &self,
        action_digest: &str,
    ) -> Result<Option<WorkClaimWinner>, RunError> {
        let origin_worker_id = {
            let guard = self.coordinator.read();
            if guard.completed().contains_key(action_digest) {
                return Ok(None);
            }
            let Some(offer) = guard.work_offers().get(action_digest) else {
                return Ok(None);
            };
            offer.origin_worker_id.clone()
        };

        self.broadcast_event(ActionGossipEvent::WorkClaim {
            action_digest: action_digest.to_owned(),
            thief_worker_id: self.worker_id.clone(),
            origin_worker_id,
        })
        .await?;

        Ok(self.claim_winner(action_digest))
    }

    /// Wait reactively until an in-flight entry for `action_digest` is observed.
    pub async fn wait_for_in_flight(
        &self,
        action_digest: &str,
        wait_timeout: Duration,
    ) -> Result<InFlightPeerEntry, RunError> {
        let mut rx = self.events_tx.subscribe();
        if let Some(entry) = self.coordinator.read().in_flight().get(action_digest) {
            return Ok(entry.clone());
        }
        let deadline = Instant::now() + wait_timeout;
        loop {
            match timeout_at(deadline, rx.recv()).await {
                Err(_) => {
                    return Err(RunError::Internal(format!(
                        "timed out waiting for in-flight announcement of {action_digest}"
                    )));
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(entry) = self.coordinator.read().in_flight().get(action_digest) {
                        return Ok(entry.clone());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(RunError::Internal(
                        "gossip channel closed while waiting for in-flight entry".to_owned(),
                    ));
                }
            }
        }
    }

    /// Wait reactively until a `WorkOffer` for `action_digest` is observed.
    pub async fn wait_for_work_offer(
        &self,
        action_digest: &str,
        wait_timeout: Duration,
    ) -> Result<WorkOfferEntry, RunError> {
        let mut rx = self.events_tx.subscribe();
        if let Some(offer) = self.coordinator.read().work_offers().get(action_digest) {
            return Ok(offer.clone());
        }
        let deadline = Instant::now() + wait_timeout;
        loop {
            match timeout_at(deadline, rx.recv()).await {
                Err(_) => {
                    return Err(RunError::Internal(format!(
                        "timed out waiting for work offer {action_digest}"
                    )));
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(offer) = self.coordinator.read().work_offers().get(action_digest) {
                        return Ok(offer.clone());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(RunError::Internal(
                        "gossip channel closed while waiting for work offer".to_owned(),
                    ));
                }
            }
        }
    }

    /// Wait reactively until a deterministic `WorkClaimWinner` for `action_digest` is observed.
    pub async fn wait_for_work_claim(
        &self,
        action_digest: &str,
        wait_timeout: Duration,
    ) -> Result<WorkClaimWinner, RunError> {
        let mut rx = self.events_tx.subscribe();
        if let Some(winner) = self.coordinator.read().claim_winner(action_digest) {
            return Ok(winner.clone());
        }
        let deadline = Instant::now() + wait_timeout;
        loop {
            match timeout_at(deadline, rx.recv()).await {
                Err(_) => {
                    return Err(RunError::Internal(format!(
                        "timed out waiting for work claim {action_digest}"
                    )));
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(winner) = self.coordinator.read().claim_winner(action_digest) {
                        return Ok(winner.clone());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(RunError::Internal(
                        "gossip channel closed while waiting for work claim".to_owned(),
                    ));
                }
            }
        }
    }

    /// Shut down the background listener task.
    pub fn shutdown(self) {
        self.listener_task.abort();
    }
}

impl Drop for FleetGossipNode {
    fn drop(&mut self) {
        self.listener_task.abort();
    }
}

fn unix_now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn canonical_signing_payload(
    schema: &str,
    sender_pubkey_hex: &str,
    timestamp_ms: u64,
    event: &ActionGossipEvent,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    push_lp_str(&mut out, schema);
    push_lp_str(&mut out, sender_pubkey_hex);
    out.extend_from_slice(&timestamp_ms.to_le_bytes());

    match event {
        ActionGossipEvent::Started {
            action_digest,
            worker_id,
            sandbox_profile_hash,
            estimated_ms,
        } => {
            out.push(1);
            push_lp_str(&mut out, action_digest);
            push_lp_str(&mut out, worker_id);
            push_lp_str(&mut out, sandbox_profile_hash);
            out.extend_from_slice(&estimated_ms.to_le_bytes());
        }
        ActionGossipEvent::Completed {
            action_digest,
            worker_id,
            output_blake3,
            blob_ticket,
            elapsed_ms,
        } => {
            out.push(2);
            push_lp_str(&mut out, action_digest);
            push_lp_str(&mut out, worker_id);
            push_lp_str(&mut out, output_blake3);
            match blob_ticket {
                None => out.push(0),
                Some(ticket) => {
                    out.push(1);
                    push_lp_str(&mut out, ticket);
                }
            }
            out.extend_from_slice(&elapsed_ms.to_le_bytes());
        }
        ActionGossipEvent::Failed {
            action_digest,
            worker_id,
            reason,
        } => {
            out.push(3);
            push_lp_str(&mut out, action_digest);
            push_lp_str(&mut out, worker_id);
            push_lp_str(&mut out, reason);
        }
        ActionGossipEvent::WorkOffer {
            action_digest,
            origin_worker_id,
            sandbox_profile_hash,
            priority,
        } => {
            out.push(4);
            push_lp_str(&mut out, action_digest);
            push_lp_str(&mut out, origin_worker_id);
            push_lp_str(&mut out, sandbox_profile_hash);
            out.extend_from_slice(&priority.to_le_bytes());
        }
        ActionGossipEvent::WorkClaim {
            action_digest,
            thief_worker_id,
            origin_worker_id,
        } => {
            out.push(5);
            push_lp_str(&mut out, action_digest);
            push_lp_str(&mut out, thief_worker_id);
            push_lp_str(&mut out, origin_worker_id);
        }
    }

    out
}

fn push_lp_str(out: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_lower_hex_fixed<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; N];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = decode_lower_hex_nibble(bytes[idx * 2])?;
        let lo = decode_lower_hex_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn loopback_ephemeral() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    }

    #[test]
    fn signed_envelope_roundtrip_and_tamper_rejection() {
        let key = SigningKey::from_bytes(&[0x42u8; 32]);
        let event = ActionGossipEvent::Started {
            action_digest: "blake3:1111111111111111111111111111111111111111111111111111111111111111"
                .to_owned(),
            worker_id: "aspen-1".to_owned(),
            sandbox_profile_hash: "blake3:2222".to_owned(),
            estimated_ms: 1500,
        };

        let envelope = SignedActionGossipEnvelope::sign(&key, 1_700_000_000_000, event);
        envelope.verify().expect("valid signature must verify");

        let wire = envelope.to_wire_bytes().expect("serialize wire");
        let decoded = SignedActionGossipEnvelope::from_wire_bytes(&wire).expect("decode wire");
        assert_eq!(decoded, envelope);

        // Flip 1 bit in signature_hex -> must reject.
        let mut tampered_sig = envelope.clone();
        let mut sig_bytes = tampered_sig.signature_hex.into_bytes();
        sig_bytes[0] = if sig_bytes[0] == b'0' { b'1' } else { b'0' };
        tampered_sig.signature_hex = String::from_utf8(sig_bytes).expect("utf8");
        assert!(
            tampered_sig.verify().is_err(),
            "1-bit flipped signature must fail Ed25519 verification"
        );

        // Tamper with payload field -> must reject.
        let mut tampered_ts = envelope;
        tampered_ts.timestamp_ms ^= 1;
        assert!(
            tampered_ts.verify().is_err(),
            "1-bit flipped timestamp must fail Ed25519 verification"
        );
    }

    #[test]
    fn deterministic_work_claim_tiebreak_converges_regardless_of_order() {
        let key_b = SigningKey::from_bytes(&[0x11u8; 32]);
        let key_c = SigningKey::from_bytes(&[0x22u8; 32]);
        let digest = "blake3:action-tiebreak";

        let claim_c = SignedActionGossipEnvelope::sign(
            &key_c,
            1000,
            ActionGossipEvent::WorkClaim {
                action_digest: digest.to_owned(),
                thief_worker_id: "worker-c".to_owned(),
                origin_worker_id: "worker-a".to_owned(),
            },
        );
        let claim_b = SignedActionGossipEnvelope::sign(
            &key_b,
            1000,
            ActionGossipEvent::WorkClaim {
                action_digest: digest.to_owned(),
                thief_worker_id: "worker-b".to_owned(),
                origin_worker_id: "worker-a".to_owned(),
            },
        );

        let mut coord_1 = FleetActionCoordinator::new("worker-a");
        coord_1.apply_verified_envelope(&claim_c).expect("apply c");
        coord_1.apply_verified_envelope(&claim_b).expect("apply b");

        let mut coord_2 = FleetActionCoordinator::new("worker-a");
        coord_2.apply_verified_envelope(&claim_b).expect("apply b");
        coord_2.apply_verified_envelope(&claim_c).expect("apply c");

        assert_eq!(coord_1.claim_winner(digest), coord_2.claim_winner(digest));
        assert_eq!(
            coord_1.claim_winner(digest).expect("winner").thief_worker_id,
            "worker-b"
        );
    }

    #[tokio::test]
    async fn live_two_node_loopback_action_coalescing_and_immediate_wakeup() {
        let node_a = FleetGossipNode::bind("worker-a", generate_signing_key(), loopback_ephemeral())
            .await
            .expect("bind node A");
        let node_b = FleetGossipNode::bind("worker-b", generate_signing_key(), loopback_ephemeral())
            .await
            .expect("bind node B");

        node_a.add_peer(node_b.local_addr());
        node_b.add_peer(node_a.local_addr());

        let action_digest =
            "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sandbox_hash =
            "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let output_blake3 =
            "blake3:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let ticket = Some("blobaaabbbccc123".to_owned());

        // Node A decides to execute locally and announces Started.
        let dec_a = node_a
            .decide_or_announce_start(action_digest, sandbox_hash, 250)
            .await
            .expect("node A start");
        assert_eq!(dec_a, CoalesceDecision::ExecuteLocally);

        // Wait reactively for Node B to receive Node A's Started announcement.
        let inflight_b = node_b
            .wait_for_in_flight(action_digest, Duration::from_secs(2))
            .await
            .expect("node B sees in-flight");
        assert_eq!(inflight_b.worker_id, "worker-a");

        // Node B requests the same action -> must coalesce (0 duplicate execution!).
        let dec_b = node_b
            .decide_or_announce_start(action_digest, sandbox_hash, 250)
            .await
            .expect("node B coalesce decision");
        assert_eq!(
            dec_b,
            CoalesceDecision::AttachToInFlight {
                owner_worker_id: "worker-a".to_owned(),
            }
        );

        // Node B awaits coalesced completion while Node A finishes and broadcasts Completed.
        let wait_fut = node_b.wait_for_coalesced_completion(action_digest, Duration::from_secs(2));
        let start_wait = Instant::now();

        let (completed_b, announced_a) = tokio::join!(
            wait_fut,
            node_a.announce_completed(action_digest, output_blake3, ticket.clone(), 42)
        );
        announced_a.expect("node A announce completed");
        let completed_b = completed_b.expect("node B woke up with completion");
        let wake_elapsed = start_wait.elapsed();

        assert!(
            wake_elapsed < Duration::from_millis(50),
            "expected coalesced wakeup in <50ms, took {wake_elapsed:?}"
        );
        assert_eq!(completed_b.output_blake3, output_blake3);
        assert_eq!(completed_b.blob_ticket, ticket);
        assert_eq!(completed_b.worker_id, "worker-a");

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn live_two_node_work_stealing_converges_on_identical_winner() {
        let node_a = FleetGossipNode::bind("busy-a", generate_signing_key(), loopback_ephemeral())
            .await
            .expect("bind busy-a");
        let node_b = FleetGossipNode::bind("idle-b", generate_signing_key(), loopback_ephemeral())
            .await
            .expect("bind idle-b");

        node_a.add_peer(node_b.local_addr());
        node_b.add_peer(node_a.local_addr());

        let action_digest =
            "blake3:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let sandbox_hash =
            "blake3:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

        // Busy Node A emits a WorkOffer.
        node_a
            .offer_work(action_digest, sandbox_hash, 10)
            .await
            .expect("node A offer work");

        // Idle Node B receives the WorkOffer and claims it.
        let offer_b = node_b
            .wait_for_work_offer(action_digest, Duration::from_secs(2))
            .await
            .expect("node B receives offer");
        assert_eq!(offer_b.origin_worker_id, "busy-a");
        assert_eq!(offer_b.priority, 10);

        let winner_b = node_b
            .try_steal_work(action_digest)
            .await
            .expect("node B steal work")
            .expect("expected claim winner on node B");
        assert_eq!(winner_b.thief_worker_id, "idle-b");
        assert_eq!(winner_b.origin_worker_id, "busy-a");

        // Busy Node A observes the verified WorkClaim and converges to the exact same winner.
        let winner_a = node_a
            .wait_for_work_claim(action_digest, Duration::from_secs(2))
            .await
            .expect("node A receives claim");
        assert_eq!(winner_a, winner_b);

        node_a.shutdown();
        node_b.shutdown();
    }
}
