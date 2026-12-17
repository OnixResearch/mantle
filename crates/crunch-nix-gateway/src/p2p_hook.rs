//! Zero-Trust P2P Nix/Mantle Builder Pool runtime daemon, Nix `build-hook` shim,
//! and local fleet CLI (`status`, `link`, `register-peer`, `record-result`).
//!
//! Bridges the `#![no_std]` pure cores:
//! - `crunch_nix_gateway_core::build_hook` (8-byte Nix wire framing, `HookPrefer` routing,
//!   mandatory `builders-use-substitutes = true` rewriting, `evaluate_zero_trust_admission`)
//! - `crunch_remote_core::p2p_pool` (`place_p2p_build`, `SpeedBenchmark`, weekly credit decay,
//!   `built_by` cache-warmth affinity, distinct-owner quorum placement, equivocation quarantine)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crunch_nix_gateway_core::build_hook::{
    BuildQuestion, HookAction, HookPrefer, HookReply, MAX_WIRE_STRING_BYTES, PoolAnswer,
    PoolOutputAttestation, StaticBuildersStatus, StoreAdmissionVerdict, WIRE_PADDING_BYTES,
    ZeroTrustAdmissionPolicy, decode_wire_string, encode_wire_string,
    evaluate_zero_trust_admission, rewrite_settings_for_peer, route_hook_question,
};
use crunch_remote_core::p2p_pool::{
    PoolPlacementVerdict, PoolWant, PoolWorker, SpeedBenchmark, build_credit_delta_milli,
    decay_credit_milli, place_p2p_build,
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Default Unix domain socket shared between `mantle-p2p-hook hook` and `daemon`.
pub const DEFAULT_SOCKET_PATH: &str = "/run/p2p-builder-pool/socket";

/// Default pool name when none is explicitly configured.
pub const DEFAULT_POOL_NAME: &str = "default";

/// Default and maximum lifetime for single-use pairing link codes (10 minutes).
pub const LINK_CODE_MAX_TTL_SECS: u64 = 600;

/// Maximum JSON-line RPC payload size accepted by the local Unix-socket daemon (256 KiB).
pub const MAX_RPC_LINE_BYTES: u64 = 256 * 1024;

/// Domain separation prefix for Ed25519 builder output attestations.
pub const ATTESTATION_SIGNING_DOMAIN: &[u8] = b"mantle-p2p-attest-v1";

/// Exit code emitted by `hook` when zero-trust store admission fails closed.
pub const EXIT_ADMISSION_DENIED: i32 = 3;

/// Admission mode CLI enum matching `onix-core/modules/p2p-builder-pool/schema.ncl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdmissionMode {
    Quorum,
    TrustedFleet,
    ReplayVerified,
}

impl AdmissionMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "quorum" => Ok(Self::Quorum),
            "trusted-fleet" => Ok(Self::TrustedFleet),
            "replay-verified" => Ok(Self::ReplayVerified),
            other => Err(format!(
                "invalid --admission-mode '{other}': expected quorum, trusted-fleet, or replay-verified"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quorum => "quorum",
            Self::TrustedFleet => "trusted-fleet",
            Self::ReplayVerified => "replay-verified",
        }
    }
}

/// Lending resource cap configuration (mirrored by systemd `CPUQuota` / `MemoryMax`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LendConfig {
    pub cpus: u32,
    pub memory: String,
    pub jobs: u32,
}

/// Daemon startup configuration matching `onix-core/modules/p2p-builder-pool/default.nix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub group: String,
    pub pool: String,
    pub relay: Option<String>,
    pub admission_mode: AdmissionMode,
    pub quorum_min_builders: u8,
    pub trusted_builder_keys: BTreeSet<String>,
    pub lend: Option<LendConfig>,
    pub initial_speed_milli: u64,
}

impl DaemonConfig {
    /// Enforce the same fail-closed startup invariants as `modules/p2p-builder-pool/default.nix`.
    pub fn validate(&self) -> Result<(), String> {
        if self.admission_mode == AdmissionMode::Quorum && self.quorum_min_builders < 2 {
            return Err(
                "admission-mode='quorum' requires --quorum-min-builders >= 2 (fail-closed zero-trust boundary)"
                    .to_string(),
            );
        }
        if self.admission_mode == AdmissionMode::TrustedFleet && self.trusted_builder_keys.is_empty()
        {
            return Err(
                "admission-mode='trusted-fleet' requires at least one --trusted-builder-key"
                    .to_string(),
            );
        }
        if let Some(ref lend) = self.lend {
            if lend.cpus == 0 || lend.cpus > 256 {
                return Err("--cpus must be in 1..=256 when --lend is enabled".to_string());
            }
            if lend.jobs == 0 || lend.jobs > lend.cpus {
                return Err("--jobs must be in 1..=--cpus when --lend is enabled".to_string());
            }
            if lend.memory.trim().is_empty() {
                return Err("--memory must be non-empty when --lend is enabled".to_string());
            }
        }
        Ok(())
    }
}

/// Hook invocation configuration matching `onix-core/modules/p2p-builder-pool/default.nix`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookConfig {
    pub socket_path: PathBuf,
    pub prefer: HookPrefer,
    pub admission_mode: AdmissionMode,
    pub quorum_min_builders: u8,
    pub trusted_builder_keys: BTreeSet<String>,
    pub expected_replay_digest: Option<[u8; 32]>,
    pub client_id: String,
    pub member: String,
    pub pool: String,
    pub local_system: String,
    pub rewritten_settings_wire_out: Option<PathBuf>,
}

impl HookConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.admission_mode == AdmissionMode::Quorum && self.quorum_min_builders < 2 {
            return Err(
                "admission-mode='quorum' requires --quorum-min-builders >= 2 (fail-closed zero-trust boundary)"
                    .to_string(),
            );
        }
        if self.admission_mode == AdmissionMode::TrustedFleet && self.trusted_builder_keys.is_empty()
        {
            return Err(
                "admission-mode='trusted-fleet' requires at least one --trusted-builder-key"
                    .to_string(),
            );
        }
        if self.admission_mode == AdmissionMode::ReplayVerified
            && self.expected_replay_digest.is_none()
        {
            return Err(
                "admission-mode='replay-verified' requires --expected-replay-digest=<64-hex>"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn admission_policy(&self) -> ZeroTrustAdmissionPolicy {
        match self.admission_mode {
            AdmissionMode::Quorum => ZeroTrustAdmissionPolicy::QuorumVerified {
                min_distinct_builders: self.quorum_min_builders.max(2),
            },
            AdmissionMode::TrustedFleet => ZeroTrustAdmissionPolicy::TrustedFleetOnly {
                trusted_builder_keys: self.trusted_builder_keys.clone(),
            },
            AdmissionMode::ReplayVerified => ZeroTrustAdmissionPolicy::ReplayVerified {
                expected_replay_digest: self.expected_replay_digest.unwrap_or([0u8; 32]),
            },
        }
    }

    pub fn quorum_required(&self) -> u8 {
        match self.admission_mode {
            AdmissionMode::Quorum => self.quorum_min_builders.max(2),
            AdmissionMode::TrustedFleet | AdmissionMode::ReplayVerified => 1,
        }
    }
}

/// Serializable peer record exposed in `status` and `register-peer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSummary {
    pub worker_id: String,
    pub owner_member: String,
    pub pools: Vec<String>,
    pub systems: Vec<String>,
    pub features: Vec<String>,
    pub speed_milli: u64,
    pub physical_cores: u32,
    pub free_slots: u32,
    pub builder_uri: String,
    pub ed25519_pubkey_hex: Option<String>,
    pub quarantined: bool,
}

#[derive(Debug, Clone)]
struct RegisteredPeer {
    worker: PoolWorker,
    builder_uri: String,
    ed25519_pubkey_hex: Option<String>,
}

/// Stored attestation for a derivation produced by a remote peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAttestation {
    pub builder_key_id: String,
    pub drv_hash_hex: String,
    pub output_digest_hex: String,
    pub signature_verified: bool,
}

#[derive(Debug, Clone)]
struct StoredAttestation {
    builder_key_id: String,
    drv_hash: [u8; 32],
    output_digest: [u8; 32],
    signature_hex: Option<String>,
    trusted_local_verified: bool,
}

/// Single-use 10-minute pool pairing link code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkCodeRecord {
    pub code: String,
    pub pool: String,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
    pub redeemed_by: Option<String>,
    pub revoked: bool,
}

/// JSON-line RPC request sent over the Unix domain socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum RpcRequest {
    Status,
    HookRoute {
        client_id: String,
        member: String,
        pool: String,
        system: String,
        drv_path: String,
        required_features: Vec<String>,
        quorum_required: u8,
    },
    QuarantinePeers {
        peers: Vec<String>,
        reason: String,
    },
    RecordAdmissionSuccess {
        drv_path: String,
        workers: Vec<String>,
        member: String,
        pool: String,
        cpu_secs: u64,
    },
    RegisterPeer {
        worker_id: String,
        owner_member: String,
        pools: Vec<String>,
        systems: Vec<String>,
        features: Vec<String>,
        speed_milli: u64,
        physical_cores: u32,
        free_slots: u32,
        builder_uri: Option<String>,
        ed25519_pubkey_hex: Option<String>,
    },
    RecordResult {
        drv_path: String,
        builder_key_id: String,
        output_digest_hex: String,
        signature_hex: Option<String>,
        signature_verified: Option<bool>,
        drv_hash_hex: Option<String>,
    },
    LinkCreate {
        pool: Option<String>,
        ttl_secs: Option<u64>,
    },
    LinkRedeem {
        code: String,
        peer: String,
    },
    LinkRevoke {
        code: String,
    },
    ObserveSpeed {
        sample_speed_milli: u64,
    },
    Shutdown,
}

/// JSON-line RPC response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum RpcResponse {
    Ok { payload: serde_json::Value },
    Error { message: String },
}

/// Response payload for `RpcRequest::Status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusPayload {
    pub socket_path: String,
    pub group: String,
    pub pool: String,
    pub relay: Option<String>,
    pub admission_mode: AdmissionMode,
    pub quorum_min_builders: u8,
    pub trusted_builder_keys: Vec<String>,
    pub lend: Option<LendConfig>,
    pub local_speed_milli: u64,
    pub peers: Vec<PeerSummary>,
    pub quarantined: Vec<String>,
    pub active_link_codes: usize,
    pub total_link_codes: usize,
    pub credits: BTreeMap<String, i64>,
}

/// Response payload for `RpcRequest::HookRoute`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRoutePayload {
    pub verdict: String,
    pub workers: Vec<String>,
    pub builder_uri: Option<String>,
    pub pool: Option<String>,
    pub drv_hash_hex: String,
    pub quarantined: Vec<String>,
    pub attestations: Vec<WireAttestation>,
}

/// Structured receipt emitted on `stdout` by `mantle-p2p-hook hook` when delegating or rejecting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookDelegationReceipt {
    pub drv_path: String,
    pub drv_hash_hex: String,
    pub builder_uri: String,
    pub assigned_workers: Vec<String>,
    pub rewritten_settings: Vec<(String, String)>,
    pub verdict: String,
    pub output_digest_hex: Option<String>,
    pub attesting_builders: Vec<String>,
    pub conflicting_builders: Vec<String>,
    pub detail: Option<String>,
}

struct DaemonState {
    config: DaemonConfig,
    speed_benchmark: SpeedBenchmark,
    peers: BTreeMap<String, RegisteredPeer>,
    credits: BTreeMap<(String, String), i64>,
    last_decay_unix_secs: u64,
    quarantined: BTreeSet<String>,
    built_by: BTreeMap<String, BTreeSet<String>>,
    results: BTreeMap<String, Vec<StoredAttestation>>,
    next_turn: u64,
    link_codes: BTreeMap<String, LinkCodeRecord>,
}

impl DaemonState {
    fn new(config: DaemonConfig) -> Self {
        let now = now_unix_secs();
        let speed = SpeedBenchmark::new(config.initial_speed_milli);
        Self {
            config,
            speed_benchmark: speed,
            peers: BTreeMap::new(),
            credits: BTreeMap::new(),
            last_decay_unix_secs: now,
            quarantined: BTreeSet::new(),
            built_by: BTreeMap::new(),
            results: BTreeMap::new(),
            next_turn: 1,
            link_codes: BTreeMap::new(),
        }
    }

    fn apply_credit_decay(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.last_decay_unix_secs);
        if elapsed == 0 {
            return;
        }
        for balance in self.credits.values_mut() {
            *balance = decay_credit_milli(*balance, elapsed);
        }
        self.last_decay_unix_secs = now;
    }

    fn verify_stored_attestation(&self, att: &StoredAttestation) -> bool {
        if let Some(ref sig_hex) = att.signature_hex {
            let Some(peer) = self.peers.get(&att.builder_key_id) else {
                return false;
            };
            let Some(ref pk_hex) = peer.ed25519_pubkey_hex else {
                return false;
            };
            return verify_ed25519_attestation(pk_hex, sig_hex, &att.drv_hash, &att.output_digest);
        }
        att.trusted_local_verified
    }

    fn status_payload(&mut self) -> StatusPayload {
        let now = now_unix_secs();
        self.apply_credit_decay(now);

        let peers = self
            .peers
            .values()
            .map(|p| PeerSummary {
                worker_id: p.worker.worker_id.clone(),
                owner_member: p.worker.owner_member.clone(),
                pools: p.worker.pools.iter().cloned().collect(),
                systems: p.worker.systems.iter().cloned().collect(),
                features: p.worker.features.iter().cloned().collect(),
                speed_milli: p.worker.speed_milli,
                physical_cores: p.worker.physical_cores,
                free_slots: p.worker.free_slots,
                builder_uri: p.builder_uri.clone(),
                ed25519_pubkey_hex: p.ed25519_pubkey_hex.clone(),
                quarantined: self.quarantined.contains(&p.worker.worker_id),
            })
            .collect();

        let active_link_codes = self
            .link_codes
            .values()
            .filter(|rec| !rec.revoked && rec.redeemed_by.is_none() && now <= rec.expires_at_unix)
            .count();

        let credits = self
            .credits
            .iter()
            .map(|((member, pool), val)| (format!("{member}@{pool}"), *val))
            .collect();

        StatusPayload {
            socket_path: self.config.socket_path.display().to_string(),
            group: self.config.group.clone(),
            pool: self.config.pool.clone(),
            relay: self.config.relay.clone(),
            admission_mode: self.config.admission_mode,
            quorum_min_builders: self.config.quorum_min_builders,
            trusted_builder_keys: self.config.trusted_builder_keys.iter().cloned().collect(),
            lend: self.config.lend.clone(),
            local_speed_milli: self.speed_benchmark.speed_milli(),
            peers,
            quarantined: self.quarantined.iter().cloned().collect(),
            active_link_codes,
            total_link_codes: self.link_codes.len(),
            credits,
        }
    }

    fn handle_rpc(&mut self, req: RpcRequest, shutdown: &AtomicBool) -> RpcResponse {
        match req {
            RpcRequest::Status => {
                let payload = self.status_payload();
                ok_json(&payload)
            }
            RpcRequest::HookRoute {
                client_id,
                member,
                pool,
                system,
                drv_path,
                required_features,
                quorum_required,
            } => {
                let now = now_unix_secs();
                self.apply_credit_decay(now);

                let turn = self.next_turn;
                self.next_turn = self.next_turn.saturating_add(1);

                let built_by = self.built_by.get(&drv_path).cloned().unwrap_or_default();
                let target_pool = if pool.is_empty() {
                    self.config.pool.clone()
                } else {
                    pool
                };
                let want = PoolWant {
                    client_id,
                    member,
                    pools: vec![target_pool],
                    system: system.clone(),
                    required_features: required_features.into_iter().collect(),
                    built_by,
                    turn,
                };
                let workers: Vec<PoolWorker> =
                    self.peers.values().map(|p| p.worker.clone()).collect();
                let placement = place_p2p_build(
                    0,
                    &[want],
                    &workers,
                    &self.credits,
                    &self.quarantined,
                    quorum_required,
                );

                let drv_hash = drv_path_hash(&drv_path);
                let attestations = self
                    .results
                    .get(&drv_path)
                    .map(|list| {
                        list.iter()
                            .map(|att| WireAttestation {
                                builder_key_id: att.builder_key_id.clone(),
                                drv_hash_hex: encode_hex(&att.drv_hash),
                                output_digest_hex: encode_hex(&att.output_digest),
                                signature_verified: self.verify_stored_attestation(att),
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let payload = match placement {
                    PoolPlacementVerdict::Place {
                        workers: chosen,
                        pool,
                    } => {
                        let primary_uri = chosen.first().map(|w| {
                            self.peers
                                .get(w)
                                .map(|p| p.builder_uri.clone())
                                .unwrap_or_else(|| format!("iroh://{w} {system}"))
                        });
                        HookRoutePayload {
                            verdict: "place".to_string(),
                            workers: chosen,
                            builder_uri: primary_uri,
                            pool: Some(pool),
                            drv_hash_hex: encode_hex(&drv_hash),
                            quarantined: self.quarantined.iter().cloned().collect(),
                            attestations,
                        }
                    }
                    PoolPlacementVerdict::Busy => HookRoutePayload {
                        verdict: "busy".to_string(),
                        workers: Vec::new(),
                        builder_uri: None,
                        pool: None,
                        drv_hash_hex: encode_hex(&drv_hash),
                        quarantined: self.quarantined.iter().cloned().collect(),
                        attestations,
                    },
                    PoolPlacementVerdict::Nobody => HookRoutePayload {
                        verdict: "nobody".to_string(),
                        workers: Vec::new(),
                        builder_uri: None,
                        pool: None,
                        drv_hash_hex: encode_hex(&drv_hash),
                        quarantined: self.quarantined.iter().cloned().collect(),
                        attestations,
                    },
                };
                ok_json(&payload)
            }
            RpcRequest::QuarantinePeers { peers, reason } => {
                for peer in peers {
                    if !peer.is_empty() {
                        self.quarantined.insert(peer);
                    }
                }
                ok_json(&serde_json::json!({
                    "reason": reason,
                    "quarantined": self.quarantined.iter().cloned().collect::<Vec<_>>(),
                }))
            }
            RpcRequest::RecordAdmissionSuccess {
                drv_path,
                workers,
                member,
                pool,
                cpu_secs,
            } => {
                let target_pool = if pool.is_empty() {
                    self.config.pool.clone()
                } else {
                    pool
                };
                let entry = self.built_by.entry(drv_path).or_default();
                for worker_id in &workers {
                    entry.insert(worker_id.clone());
                    if let Some(peer) = self.peers.get(worker_id) {
                        let delta = build_credit_delta_milli(cpu_secs, peer.worker.speed_milli);
                        *self
                            .credits
                            .entry((peer.worker.owner_member.clone(), target_pool.clone()))
                            .or_insert(0) += delta;
                        *self
                            .credits
                            .entry((member.clone(), target_pool.clone()))
                            .or_insert(0) -= delta;
                    }
                }
                ok_json(&serde_json::json!({
                    "recorded_workers": workers,
                }))
            }
            RpcRequest::RegisterPeer {
                worker_id,
                owner_member,
                pools,
                systems,
                features,
                speed_milli,
                physical_cores,
                free_slots,
                builder_uri,
                ed25519_pubkey_hex,
            } => {
                if worker_id.trim().is_empty() || owner_member.trim().is_empty() {
                    return RpcResponse::Error {
                        message: "worker_id and owner_member must be non-empty".to_string(),
                    };
                }
                if let Some(ref pk_hex) = ed25519_pubkey_hex
                    && decode_hex_32(pk_hex).is_err()
                {
                    return RpcResponse::Error {
                        message: "ed25519_pubkey_hex must be 64 hex characters".to_string(),
                    };
                }
                let pool_set: BTreeSet<String> = if pools.is_empty() {
                    BTreeSet::from([self.config.pool.clone()])
                } else {
                    pools.into_iter().collect()
                };
                let system_set: BTreeSet<String> = if systems.is_empty() {
                    BTreeSet::from([default_local_system().to_string()])
                } else {
                    systems.into_iter().collect()
                };
                let primary_sys = system_set
                    .iter()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| default_local_system().to_string());
                let resolved_uri =
                    builder_uri.unwrap_or_else(|| format!("iroh://{worker_id} {primary_sys}"));

                let worker = PoolWorker {
                    worker_id: worker_id.clone(),
                    owner_member,
                    pools: pool_set,
                    systems: system_set,
                    features: features.into_iter().collect(),
                    speed_milli: speed_milli.max(1),
                    physical_cores: physical_cores.max(1),
                    free_slots,
                };
                self.peers.insert(
                    worker_id.clone(),
                    RegisteredPeer {
                        worker,
                        builder_uri: resolved_uri,
                        ed25519_pubkey_hex,
                    },
                );
                ok_json(&serde_json::json!({
                    "worker_id": worker_id,
                    "peer_count": self.peers.len(),
                }))
            }
            RpcRequest::RecordResult {
                drv_path,
                builder_key_id,
                output_digest_hex,
                signature_hex,
                signature_verified,
                drv_hash_hex,
            } => {
                let output_digest = match decode_hex_32(&output_digest_hex) {
                    Ok(d) => d,
                    Err(e) => {
                        return RpcResponse::Error {
                            message: format!("invalid output_digest_hex: {e}"),
                        };
                    }
                };
                let drv_hash = match drv_hash_hex {
                    Some(h) => match decode_hex_32(&h) {
                        Ok(d) => d,
                        Err(e) => {
                            return RpcResponse::Error {
                                message: format!("invalid drv_hash_hex: {e}"),
                            };
                        }
                    },
                    None => drv_path_hash(&drv_path),
                };
                let entry = self.results.entry(drv_path).or_default();
                entry.push(StoredAttestation {
                    builder_key_id,
                    drv_hash,
                    output_digest,
                    signature_hex,
                    trusted_local_verified: signature_verified.unwrap_or(false),
                });
                ok_json(&serde_json::json!({
                    "attestation_count": entry.len(),
                }))
            }
            RpcRequest::LinkCreate { pool, ttl_secs } => {
                let now = now_unix_secs();
                let ttl = ttl_secs
                    .unwrap_or(LINK_CODE_MAX_TTL_SECS)
                    .clamp(1, LINK_CODE_MAX_TTL_SECS);
                let code = match generate_link_code() {
                    Ok(c) => c,
                    Err(e) => {
                        return RpcResponse::Error {
                            message: format!("failed to generate secure link code: {e}"),
                        };
                    }
                };
                let record = LinkCodeRecord {
                    code: code.clone(),
                    pool: pool.unwrap_or_else(|| self.config.pool.clone()),
                    created_at_unix: now,
                    expires_at_unix: now.saturating_add(ttl),
                    redeemed_by: None,
                    revoked: false,
                };
                self.link_codes.insert(code, record.clone());
                ok_json(&record)
            }
            RpcRequest::LinkRedeem { code, peer } => {
                let now = now_unix_secs();
                let Some(record) = self.link_codes.get_mut(&code) else {
                    return RpcResponse::Error {
                        message: "link code not found".to_string(),
                    };
                };
                if record.revoked {
                    return RpcResponse::Error {
                        message: "link code revoked".to_string(),
                    };
                }
                if record.redeemed_by.is_some() {
                    return RpcResponse::Error {
                        message: "link code already redeemed (single-use)".to_string(),
                    };
                }
                if now > record.expires_at_unix {
                    return RpcResponse::Error {
                        message: "link code expired".to_string(),
                    };
                }
                if peer.trim().is_empty() {
                    return RpcResponse::Error {
                        message: "peer identifier must be non-empty".to_string(),
                    };
                }
                record.redeemed_by = Some(peer);
                let updated = record.clone();
                ok_json(&updated)
            }
            RpcRequest::LinkRevoke { code } => {
                let Some(record) = self.link_codes.get_mut(&code) else {
                    return RpcResponse::Error {
                        message: "link code not found".to_string(),
                    };
                };
                record.revoked = true;
                let updated = record.clone();
                ok_json(&updated)
            }
            RpcRequest::ObserveSpeed { sample_speed_milli } => {
                self.speed_benchmark.observe(sample_speed_milli);
                ok_json(&serde_json::json!({
                    "local_speed_milli": self.speed_benchmark.speed_milli(),
                }))
            }
            RpcRequest::Shutdown => {
                shutdown.store(true, Ordering::Release);
                ok_json(&serde_json::json!({ "shutting_down": true }))
            }
        }
    }
}

fn ok_json<T: Serialize>(value: &T) -> RpcResponse {
    match serde_json::to_value(value) {
        Ok(payload) => RpcResponse::Ok { payload },
        Err(e) => RpcResponse::Error {
            message: format!("serialization error: {e}"),
        },
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Deterministic BLAKE3 digest of a Nix derivation path for attestation binding.
pub fn drv_path_hash(drv_path: &str) -> [u8; 32] {
    *blake3::hash(drv_path.as_bytes()).as_bytes()
}

/// Canonical domain-separated signing payload for builder output attestations.
pub fn attestation_signing_payload(drv_hash: &[u8; 32], output_digest: &[u8; 32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(ATTESTATION_SIGNING_DOMAIN.len() + 64);
    payload.extend_from_slice(ATTESTATION_SIGNING_DOMAIN);
    payload.extend_from_slice(drv_hash);
    payload.extend_from_slice(output_digest);
    payload
}

/// Strictly verify an Ed25519 builder attestation over `(drv_hash, output_digest)`.
pub fn verify_ed25519_attestation(
    pubkey_hex: &str,
    signature_hex: &str,
    drv_hash: &[u8; 32],
    output_digest: &[u8; 32],
) -> bool {
    let Ok(pk_bytes) = decode_hex_32(pubkey_hex) else {
        return false;
    };
    let Ok(sig_bytes) = decode_hex_64(signature_hex) else {
        return false;
    };
    let Ok(verifying_key) = VerifyingKey::from_bytes(&pk_bytes) else {
        return false;
    };
    let signature = Signature::from_bytes(&sig_bytes);
    let payload = attestation_signing_payload(drv_hash, output_digest);
    verifying_key.verify_strict(&payload, &signature).is_ok()
}

fn generate_link_code() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(format!("mantle-link-{}", encode_hex(&bytes)))
}

/// Encode bytes as lowercase hex.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_n<const N: usize>(input: &str) -> Result<[u8; N], String> {
    let trimmed = input.trim();
    if trimmed.len() != N * 2 {
        return Err(format!(
            "expected {} hex chars, got {}",
            N * 2,
            trimmed.len()
        ));
    }
    let mut out = [0u8; N];
    let raw = trimmed.as_bytes();
    for i in 0..N {
        let hi = hex_nibble(raw[i * 2])?;
        let lo = hex_nibble(raw[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

pub fn decode_hex_32(input: &str) -> Result<[u8; 32], String> {
    decode_hex_n::<32>(input)
}

pub fn decode_hex_64(input: &str) -> Result<[u8; 64], String> {
    decode_hex_n::<64>(input)
}

fn default_local_system() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        "x86_64-linux"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        "aarch64-linux"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-darwin"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-darwin"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "macos"),
        all(target_arch = "x86_64", target_os = "macos"),
    )))]
    {
        "unknown-linux"
    }
}

/// Run the persistent Unix-domain-socket daemon until receiving `Shutdown`.
pub fn run_daemon(config: DaemonConfig) -> Result<(), String> {
    config.validate()?;
    let socket_path = config.socket_path.clone();
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create socket parent dir: {e}"))?;
    }
    if socket_path.exists() {
        fs::remove_file(&socket_path)
            .map_err(|e| format!("failed to remove stale socket {}: {e}", socket_path.display()))?;
    }

    let listener = UnixListener::bind(&socket_path)
        .map_err(|e| format!("failed to bind Unix socket {}: {e}", socket_path.display()))?;
    // Group-accessible (0o660), never world-writable.
    let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o660));

    let state = Arc::new(Mutex::new(DaemonState::new(config)));
    let shutdown = Arc::new(AtomicBool::new(false));

    for incoming in listener.incoming() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                return Err(format!("Unix accept error: {e}"));
            }
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let state_ref = Arc::clone(&state);
        let shutdown_ref = Arc::clone(&shutdown);
        let wake_path = socket_path.clone();
        thread::spawn(move || {
            let _ = handle_client_connection(stream, &state_ref, &shutdown_ref, &wake_path);
        });
    }

    let _ = fs::remove_file(&socket_path);
    Ok(())
}

fn handle_client_connection(
    stream: UnixStream,
    state: &Arc<Mutex<DaemonState>>,
    shutdown: &Arc<AtomicBool>,
    wake_path: &Path,
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut line = String::new();
    {
        let mut reader = BufReader::new((&stream).take(MAX_RPC_LINE_BYTES));
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
    }

    let response = match serde_json::from_str::<RpcRequest>(line.trim()) {
        Ok(req) => {
            let mut guard = state
                .lock()
                .map_err(|_| io::Error::other("daemon state mutex poisoned"))?;
            guard.handle_rpc(req, shutdown)
        }
        Err(e) => RpcResponse::Error {
            message: format!("invalid RPC request JSON: {e}"),
        },
    };

    let mut writer = stream;
    let serialized = serde_json::to_string(&response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(serialized.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;

    if shutdown.load(Ordering::Acquire) {
        // Wake blocking `listener.accept()` immediately without polling.
        let _ = UnixStream::connect(wake_path);
    }
    Ok(())
}

/// Send one JSON-line RPC request to the local daemon over the Unix domain socket.
pub fn send_rpc(socket_path: &Path, request: &RpcRequest) -> Result<serde_json::Value, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed to connect to daemon socket {}: {e}",
            socket_path.display()
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let encoded = serde_json::to_string(request).map_err(|e| e.to_string())?;
    stream
        .write_all(encoded.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed to write RPC request: {e}"))?;

    let mut line = String::new();
    let mut reader = BufReader::new(stream.take(MAX_RPC_LINE_BYTES));
    reader
        .read_line(&mut line)
        .map_err(|e| format!("failed to read RPC response: {e}"))?;

    let resp: RpcResponse = serde_json::from_str(line.trim())
        .map_err(|e| format!("invalid RPC response JSON: {e}"))?;
    match resp {
        RpcResponse::Ok { payload } => Ok(payload),
        RpcResponse::Error { message } => Err(message),
    }
}

/// Read an optional 64-bit little-endian integer; returns `Ok(None)` on clean 0-byte EOF.
fn read_u64_opt(reader: &mut impl Read) -> io::Result<Option<u64>> {
    let mut buf = [0u8; 8];
    let first = reader.read(&mut buf[..1])?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut buf[1..])?;
    Ok(Some(u64::from_le_bytes(buf)))
}

fn read_wire_string_with_len(reader: &mut impl Read, raw_len: u64) -> io::Result<String> {
    if raw_len > MAX_WIRE_STRING_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wire string exceeds MAX_WIRE_STRING_BYTES",
        ));
    }
    let len = raw_len as usize;
    let pad = (WIRE_PADDING_BYTES - (len % WIRE_PADDING_BYTES)) % WIRE_PADDING_BYTES;
    let total = 8usize
        .checked_add(len)
        .and_then(|n| n.checked_add(pad))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "wire string length overflow"))?;
    let mut frame = vec![0u8; total];
    frame[..8].copy_from_slice(&raw_len.to_le_bytes());
    reader.read_exact(&mut frame[8..])?;
    let (decoded, consumed) = decode_wire_string(&frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("wire error: {e:?}")))?;
    if consumed != total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wire string frame length mismatch",
        ));
    }
    Ok(decoded)
}

fn read_wire_string_opt(reader: &mut impl Read) -> io::Result<Option<String>> {
    let Some(raw_len) = read_u64_opt(reader)? else {
        return Ok(None);
    };
    read_wire_string_with_len(reader, raw_len).map(Some)
}

fn read_wire_string(reader: &mut impl Read) -> io::Result<String> {
    read_wire_string_opt(reader)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF in wire frame"))
}

/// Write settings in Nix 8-byte-padded wire format (`u64(1) key val ... u64(0)`).
pub fn write_settings_wire(
    writer: &mut impl Write,
    settings: &[(String, String)],
) -> io::Result<()> {
    for (key, value) in settings {
        writer.write_all(&1u64.to_le_bytes())?;
        let key_frame = encode_wire_string(key)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
        let val_frame = encode_wire_string(value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
        writer.write_all(&key_frame)?;
        writer.write_all(&val_frame)?;
    }
    writer.write_all(&0u64.to_le_bytes())?;
    writer.flush()
}

/// Parsed Nix `build-hook` settings preamble and optional first `try` line.
type SettingsPreamble = (Vec<(String, String)>, Option<String>);

/// Read the initial Nix `build-hook` settings stream (`1 key val ... 0`), also tolerating
/// a stream that starts directly with a `try ...` wire string (length > 1).
fn read_settings_preamble(reader: &mut impl Read) -> io::Result<SettingsPreamble> {
    let Some(first_word) = read_u64_opt(reader)? else {
        return Ok((Vec::new(), None));
    };
    if first_word == 0 {
        return Ok((Vec::new(), None));
    }
    if first_word > 1 {
        let first_question = read_wire_string_with_len(reader, first_word)?;
        return Ok((Vec::new(), Some(first_question)));
    }
    // `first_word == 1`: Nix settings preamble loop until `0`.
    let mut settings = Vec::new();
    let mut tag = first_word;
    while tag == 1 {
        let key = read_wire_string(reader)?;
        let value = read_wire_string(reader)?;
        settings.push((key, value));
        tag = read_u64_opt(reader)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading Nix settings preamble",
            )
        })?;
    }
    if tag != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected settings terminator tag {tag}"),
        ));
    }
    Ok((settings, None))
}

/// Maximum number of required features accepted in a single Nix binary `try` question.
const MAX_TRY_REQUIRED_FEATURES: u64 = 1024;

/// Decode Nix 2.x `HookInstance` binary `try` arguments following the `"try"` wire string:
/// `u64(am_willing) + wire_string(system) + wire_string(drv_path) + StringSet(required_features)`.
fn read_nix_binary_try_question(reader: &mut impl Read) -> io::Result<BuildQuestion> {
    let free_slots_here = read_u64_opt(reader)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "EOF reading am_willing in Nix binary try question",
        )
    })?;
    let system = read_wire_string(reader)?;
    let derivation = read_wire_string(reader)?;
    let feature_count = read_u64_opt(reader)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "EOF reading required_features count in Nix binary try question",
        )
    })?;
    if feature_count > MAX_TRY_REQUIRED_FEATURES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("required_features count {feature_count} exceeds limit {MAX_TRY_REQUIRED_FEATURES}"),
        ));
    }
    let mut required_features = BTreeSet::new();
    for _ in 0..feature_count {
        let feat = read_wire_string(reader)?;
        let trimmed = feat.trim();
        if !trimmed.is_empty() && trimmed != "-" {
            required_features.insert(trimmed.to_string());
        }
    }
    Ok(BuildQuestion {
        free_slots_here,
        system,
        derivation,
        required_features,
    })
}

/// Parse one Nix `build-hook` `try <free_slots_here> <system> <derivation> [features]` question.
pub fn parse_try_question(line: &str) -> Result<BuildQuestion, String> {
    let mut parts = line.split_whitespace();
    let Some(cmd) = parts.next() else {
        return Err("empty build-hook question".to_string());
    };
    if cmd != "try" {
        return Err(format!("unsupported build-hook verb '{cmd}'"));
    }
    let free_slots_raw = parts
        .next()
        .ok_or_else(|| "missing free_slots_here in try question".to_string())?;
    let free_slots_here = free_slots_raw
        .parse::<u64>()
        .map_err(|e| format!("invalid free_slots_here '{free_slots_raw}': {e}"))?;
    let system = parts
        .next()
        .ok_or_else(|| "missing system in try question".to_string())?
        .to_string();
    let derivation = parts
        .next()
        .ok_or_else(|| "missing derivation path in try question".to_string())?
        .to_string();

    let mut required_features = BTreeSet::new();
    for token in parts {
        for feat in token.split(',') {
            let trimmed = feat.trim();
            if !trimmed.is_empty() && trimmed != "-" {
                required_features.insert(trimmed.to_string());
            }
        }
    }

    Ok(BuildQuestion {
        free_slots_here,
        system,
        derivation,
        required_features,
    })
}

/// Execute the Nix `build-hook` wire loop over `stdin`, `stdout` (receipts/logs), and `stderr`
/// (`# accept` / `# decline` / `# postpone` / `# decline-permanently`).
///
/// Returns the process exit code (`0` on normal completion or admitted build,
/// `EXIT_ADMISSION_DENIED` on fail-closed store admission rejection).
pub fn run_hook(
    config: &HookConfig,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<i32, String> {
    config.validate()?;
    let (settings, mut pending_question) =
        read_settings_preamble(stdin).map_err(|e| format!("wire settings decode error: {e}"))?;

    loop {
        let question_line = match pending_question.take() {
            Some(line) => line,
            None => match read_wire_string_opt(stdin) {
                Ok(Some(line)) => line,
                Ok(None) => return Ok(0),
                Err(e) => return Err(format!("wire question decode error: {e}")),
            },
        };

        let question = if question_line.trim() == "try" {
            read_nix_binary_try_question(stdin)
                .map_err(|e| format!("wire binary try decode error: {e}"))?
        } else {
            parse_try_question(&question_line)?
        };
        let local_can_build_now =
            question.free_slots_here > 0 && question.system == config.local_system;

        // If `prefer == Here` and a local slot can build now, decline immediately without
        // reserving a remote pool worker.
        if config.prefer == HookPrefer::Here && local_can_build_now {
            let action = route_hook_question(
                config.prefer,
                true,
                StaticBuildersStatus::Nobody,
                PoolAnswer::Nobody,
            );
            if let HookAction::Reply(reply) = action {
                writeln!(stderr, "{}", reply.wire_line())
                    .and_then(|()| stderr.flush())
                    .map_err(|e| format!("failed to write hook reply: {e}"))?;
                continue;
            }
        }

        // Consult the persistent local P2P pool daemon for placement + attestations.
        let route_req = RpcRequest::HookRoute {
            client_id: config.client_id.clone(),
            member: config.member.clone(),
            pool: config.pool.clone(),
            system: question.system.clone(),
            drv_path: question.derivation.clone(),
            required_features: question.required_features.iter().cloned().collect(),
            quorum_required: config.quorum_required(),
        };

        let route_payload: Option<HookRoutePayload> = match send_rpc(&config.socket_path, &route_req)
        {
            Ok(val) => serde_json::from_value(val).ok(),
            Err(_) => None,
        };

        let pool_answer = match route_payload.as_ref() {
            Some(resp) if resp.verdict == "place" => match resp.builder_uri.clone() {
                Some(builder_uri) => PoolAnswer::Assigned { builder_uri },
                None => PoolAnswer::Nobody,
            },
            Some(resp) if resp.verdict == "busy" => PoolAnswer::Busy,
            _ => PoolAnswer::Nobody,
        };

        let action = route_hook_question(
            config.prefer,
            local_can_build_now,
            StaticBuildersStatus::Nobody,
            pool_answer,
        );

        match action {
            HookAction::Reply(reply) => {
                writeln!(stderr, "{}", reply.wire_line())
                    .and_then(|()| stderr.flush())
                    .map_err(|e| format!("failed to write hook reply: {e}"))?;
            }
            HookAction::DelegateStaticBuilder => {
                writeln!(stderr, "{}", HookReply::Accept.wire_line())
                    .and_then(|()| stderr.flush())
                    .map_err(|e| format!("failed to write hook reply: {e}"))?;
                return Ok(0);
            }
            HookAction::DelegatePoolPeer { builder_uri } => {
                let rewritten = rewrite_settings_for_peer(&settings, &builder_uri);
                if let Some(ref out_path) = config.rewritten_settings_wire_out {
                    let mut file = fs::File::create(out_path).map_err(|e| {
                        format!(
                            "failed to write rewritten settings to {}: {e}",
                            out_path.display()
                        )
                    })?;
                    write_settings_wire(&mut file, &rewritten)
                        .map_err(|e| format!("failed to encode rewritten wire settings: {e}"))?;
                }

                let route = route_payload.ok_or_else(|| {
                    "internal error: DelegatePoolPeer without daemon route payload".to_string()
                })?;
                let expected_drv_hash = decode_hex_32(&route.drv_hash_hex)?;
                let quarantined: BTreeSet<String> = route.quarantined.iter().cloned().collect();

                let mut attestations = Vec::with_capacity(route.attestations.len());
                for att in &route.attestations {
                    let drv_hash = decode_hex_32(&att.drv_hash_hex)?;
                    let output_digest = decode_hex_32(&att.output_digest_hex)?;
                    attestations.push(PoolOutputAttestation {
                        builder_key_id: att.builder_key_id.clone(),
                        drv_hash,
                        output_digest,
                        signature_verified: att.signature_verified,
                    });
                }

                let policy = config.admission_policy();
                let verdict = evaluate_zero_trust_admission(
                    &policy,
                    expected_drv_hash,
                    &quarantined,
                    &attestations,
                );

                match verdict {
                    StoreAdmissionVerdict::Admitted {
                        output_digest,
                        attesting_builders,
                    } => {
                        let _ = send_rpc(
                            &config.socket_path,
                            &RpcRequest::RecordAdmissionSuccess {
                                drv_path: question.derivation.clone(),
                                workers: route.workers.clone(),
                                member: config.member.clone(),
                                pool: route.pool.unwrap_or_else(|| config.pool.clone()),
                                cpu_secs: 1,
                            },
                        );

                        let receipt = HookDelegationReceipt {
                            drv_path: question.derivation.clone(),
                            drv_hash_hex: route.drv_hash_hex,
                            builder_uri,
                            assigned_workers: route.workers,
                            rewritten_settings: rewritten,
                            verdict: "admitted".to_string(),
                            output_digest_hex: Some(encode_hex(&output_digest)),
                            attesting_builders: attesting_builders.into_iter().collect(),
                            conflicting_builders: Vec::new(),
                            detail: None,
                        };
                        writeln!(stderr, "{}", HookReply::Accept.wire_line())
                            .and_then(|()| stderr.flush())
                            .map_err(|e| format!("failed to write accept reply: {e}"))?;
                        let json = serde_json::to_string(&receipt).map_err(|e| e.to_string())?;
                        writeln!(stdout, "{json}")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| format!("failed to write delegation receipt: {e}"))?;
                        return Ok(0);
                    }
                    StoreAdmissionVerdict::EquivocationQuarantined {
                        conflicting_builders,
                    } => {
                        let conflicting: Vec<String> =
                            conflicting_builders.iter().cloned().collect();
                        let _ = send_rpc(
                            &config.socket_path,
                            &RpcRequest::QuarantinePeers {
                                peers: conflicting.clone(),
                                reason: format!(
                                    "equivocation detected for derivation {}",
                                    question.derivation
                                ),
                            },
                        );
                        let receipt = HookDelegationReceipt {
                            drv_path: question.derivation.clone(),
                            drv_hash_hex: route.drv_hash_hex,
                            builder_uri,
                            assigned_workers: route.workers,
                            rewritten_settings: rewritten,
                            verdict: "equivocation_quarantined".to_string(),
                            output_digest_hex: None,
                            attesting_builders: Vec::new(),
                            conflicting_builders: conflicting,
                            detail: Some(
                                "divergent output digests across builders; peers quarantined fail-closed"
                                    .to_string(),
                            ),
                        };
                        writeln!(stderr, "{}", HookReply::Decline.wire_line())
                            .and_then(|()| stderr.flush())
                            .map_err(|e| format!("failed to write decline reply: {e}"))?;
                        let json = serde_json::to_string(&receipt).map_err(|e| e.to_string())?;
                        writeln!(stdout, "{json}")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| format!("failed to write denial receipt: {e}"))?;
                        return Ok(EXIT_ADMISSION_DENIED);
                    }
                    other_denial => {
                        let (verdict_label, detail) = match other_denial {
                            StoreAdmissionVerdict::DeniedInsufficientQuorum {
                                observed,
                                required,
                            } => (
                                "denied_insufficient_quorum",
                                format!("observed {observed} attestations, required {required}"),
                            ),
                            StoreAdmissionVerdict::DeniedUntrustedBuilder { builder_key_id } => (
                                "denied_untrusted_builder",
                                format!("builder '{builder_key_id}' is untrusted or quarantined"),
                            ),
                            StoreAdmissionVerdict::DeniedUnverifiedSignature { builder_key_id } => (
                                "denied_unverified_signature",
                                format!("signature unverified for builder '{builder_key_id}'"),
                            ),
                            StoreAdmissionVerdict::DeniedDerivationMismatch => (
                                "denied_derivation_mismatch",
                                "attestation derivation hash mismatch".to_string(),
                            ),
                            StoreAdmissionVerdict::DeniedReplayMismatch {
                                observed_digest,
                                expected_digest,
                            } => (
                                "denied_replay_mismatch",
                                format!(
                                    "observed {} != expected {}",
                                    encode_hex(&observed_digest),
                                    encode_hex(&expected_digest)
                                ),
                            ),
                            StoreAdmissionVerdict::Admitted { .. }
                            | StoreAdmissionVerdict::EquivocationQuarantined { .. } => {
                                unreachable!()
                            }
                        };
                        let receipt = HookDelegationReceipt {
                            drv_path: question.derivation.clone(),
                            drv_hash_hex: route.drv_hash_hex,
                            builder_uri,
                            assigned_workers: route.workers,
                            rewritten_settings: rewritten,
                            verdict: verdict_label.to_string(),
                            output_digest_hex: None,
                            attesting_builders: Vec::new(),
                            conflicting_builders: Vec::new(),
                            detail: Some(detail),
                        };
                        writeln!(stderr, "{}", HookReply::Decline.wire_line())
                            .and_then(|()| stderr.flush())
                            .map_err(|e| format!("failed to write decline reply: {e}"))?;
                        let json = serde_json::to_string(&receipt).map_err(|e| e.to_string())?;
                        writeln!(stdout, "{json}")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| format!("failed to write denial receipt: {e}"))?;
                        return Ok(EXIT_ADMISSION_DENIED);
                    }
                }
            }
        }
    }
}

/// Take the value for `--flag=val` or `--flag val`.
fn take_flag_value(
    args: &[String],
    idx: &mut usize,
    flag_name: &str,
) -> Result<Option<String>, String> {
    let arg = &args[*idx];
    let eq_prefix = format!("{flag_name}=");
    if let Some(val) = arg.strip_prefix(&eq_prefix) {
        return Ok(Some(val.to_string()));
    }
    if arg == flag_name {
        *idx += 1;
        let val = args
            .get(*idx)
            .ok_or_else(|| format!("missing value for {flag_name}"))?;
        return Ok(Some(val.clone()));
    }
    Ok(None)
}

/// Top-level CLI entrypoint for `mantle-p2p-hook`.
pub fn run_cli<I, S>(
    raw_args: I,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<i32, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args: Vec<String> = raw_args.into_iter().map(Into::into).collect();
    let mut socket_path = PathBuf::from(DEFAULT_SOCKET_PATH);
    let mut idx = 0usize;

    // Parse leading global options (`--socket=...` / `--help`).
    while idx < args.len() {
        if let Some(sock) = take_flag_value(&args, &mut idx, "--socket")? {
            socket_path = PathBuf::from(sock);
            idx += 1;
            continue;
        }
        if args[idx] == "--help" || args[idx] == "-h" {
            writeln!(
                stdout,
                "Usage: mantle-p2p-hook [--socket=<path>] <daemon|hook|status|link|register-peer|record-result|shutdown> [options]"
            )
            .map_err(|e| e.to_string())?;
            return Ok(0);
        }
        break;
    }

    let Some(subcommand) = args.get(idx).map(String::as_str) else {
        return Err(
            "missing subcommand: expected daemon, hook, status, link, register-peer, record-result, or shutdown"
                .to_string(),
        );
    };
    let sub_args = &args[idx + 1..];

    match subcommand {
        "daemon" => {
            let cfg = parse_daemon_args(socket_path, sub_args)?;
            run_daemon(cfg)?;
            Ok(0)
        }
        "hook" => {
            let cfg = parse_hook_args(socket_path, sub_args)?;
            run_hook(&cfg, stdin, stdout, stderr)
        }
        "status" => run_status_cli(socket_path, sub_args, stdout),
        "link" => run_link_cli(socket_path, sub_args, stdout),
        "register-peer" => run_register_peer_cli(socket_path, sub_args, stdout),
        "record-result" => run_record_result_cli(socket_path, sub_args, stdout),
        "shutdown" => {
            let mut sock = socket_path;
            let mut i = 0;
            while i < sub_args.len() {
                if let Some(s) = take_flag_value(sub_args, &mut i, "--socket")? {
                    sock = PathBuf::from(s);
                } else {
                    return Err(format!("unknown argument for shutdown: {}", sub_args[i]));
                }
                i += 1;
            }
            let payload = send_rpc(&sock, &RpcRequest::Shutdown)?;
            writeln!(
                stdout,
                "{}",
                serde_json::to_string(&payload).map_err(|e| e.to_string())?
            )
            .map_err(|e| e.to_string())?;
            Ok(0)
        }
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

fn parse_daemon_args(mut socket_path: PathBuf, args: &[String]) -> Result<DaemonConfig, String> {
    let mut group = "wheel".to_string();
    let mut pool = DEFAULT_POOL_NAME.to_string();
    let mut relay: Option<String> = None;
    let mut admission_mode = AdmissionMode::Quorum;
    let mut quorum_min_builders: u8 = 2;
    let mut trusted_builder_keys = BTreeSet::new();
    let mut lend_enable = false;
    let mut lend_cpus: u32 = 4;
    let mut lend_memory = "8G".to_string();
    let mut lend_jobs: u32 = 1;
    let mut initial_speed_milli: u64 = 1_000;

    let mut i = 0;
    while i < args.len() {
        if let Some(v) = take_flag_value(args, &mut i, "--socket")? {
            socket_path = PathBuf::from(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--group")? {
            group = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--pool")? {
            pool = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--relay")? {
            relay = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--admission-mode")? {
            admission_mode = AdmissionMode::parse(&v)?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--quorum-min-builders")? {
            quorum_min_builders = v
                .parse::<u8>()
                .map_err(|e| format!("invalid --quorum-min-builders '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--trusted-builder-key")? {
            trusted_builder_keys.insert(v);
        } else if args[i] == "--lend" {
            lend_enable = true;
        } else if let Some(v) = take_flag_value(args, &mut i, "--cpus")? {
            lend_cpus = v
                .parse::<u32>()
                .map_err(|e| format!("invalid --cpus '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--memory")? {
            lend_memory = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--jobs")? {
            lend_jobs = v
                .parse::<u32>()
                .map_err(|e| format!("invalid --jobs '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--speed-milli")? {
            initial_speed_milli = v
                .parse::<u64>()
                .map_err(|e| format!("invalid --speed-milli '{v}': {e}"))?;
        } else {
            return Err(format!("unknown daemon argument '{}'", args[i]));
        }
        i += 1;
    }

    let cfg = DaemonConfig {
        socket_path,
        group,
        pool,
        relay,
        admission_mode,
        quorum_min_builders,
        trusted_builder_keys,
        lend: if lend_enable {
            Some(LendConfig {
                cpus: lend_cpus,
                memory: lend_memory,
                jobs: lend_jobs,
            })
        } else {
            None
        },
        initial_speed_milli,
    };
    cfg.validate()?;
    Ok(cfg)
}

fn parse_hook_args(mut socket_path: PathBuf, args: &[String]) -> Result<HookConfig, String> {
    let mut prefer = HookPrefer::Here;
    let mut admission_mode = AdmissionMode::Quorum;
    let mut quorum_min_builders: u8 = 2;
    let mut trusted_builder_keys = BTreeSet::new();
    let mut expected_replay_digest: Option<[u8; 32]> = None;
    let mut client_id = "local-host".to_string();
    let mut member = "local-member".to_string();
    let mut pool = DEFAULT_POOL_NAME.to_string();
    let mut local_system = default_local_system().to_string();
    let mut rewritten_settings_wire_out: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        if let Some(v) = take_flag_value(args, &mut i, "--socket")? {
            socket_path = PathBuf::from(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--prefer")? {
            prefer = match v.as_str() {
                "here" => HookPrefer::Here,
                "pool" => HookPrefer::Pool,
                other => {
                    return Err(format!(
                        "invalid --prefer '{other}': expected 'here' or 'pool'"
                    ));
                }
            };
        } else if let Some(v) = take_flag_value(args, &mut i, "--admission-mode")? {
            admission_mode = AdmissionMode::parse(&v)?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--quorum-min-builders")? {
            quorum_min_builders = v
                .parse::<u8>()
                .map_err(|e| format!("invalid --quorum-min-builders '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--trusted-builder-key")? {
            trusted_builder_keys.insert(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--expected-replay-digest")? {
            expected_replay_digest = Some(decode_hex_32(&v)?);
        } else if let Some(v) = take_flag_value(args, &mut i, "--client-id")? {
            client_id = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--member")? {
            member = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--pool")? {
            pool = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--local-system")? {
            local_system = v;
        } else if let Some(v) = take_flag_value(args, &mut i, "--rewritten-settings-wire-out")? {
            rewritten_settings_wire_out = Some(PathBuf::from(v));
        } else if !args[i].starts_with("--") {
            // `nix-daemon` appends positional verbosity args (e.g. `1`) to `build-hook`.
        } else {
            return Err(format!("unknown hook argument '{}'", args[i]));
        }
        i += 1;
    }

    let cfg = HookConfig {
        socket_path,
        prefer,
        admission_mode,
        quorum_min_builders,
        trusted_builder_keys,
        expected_replay_digest,
        client_id,
        member,
        pool,
        local_system,
        rewritten_settings_wire_out,
    };
    cfg.validate()?;
    Ok(cfg)
}

fn run_status_cli(
    mut socket_path: PathBuf,
    args: &[String],
    stdout: &mut impl Write,
) -> Result<i32, String> {
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        if let Some(v) = take_flag_value(args, &mut i, "--socket")? {
            socket_path = PathBuf::from(v);
        } else if args[i] == "--json" {
            as_json = true;
        } else {
            return Err(format!("unknown status argument '{}'", args[i]));
        }
        i += 1;
    }

    let payload = send_rpc(&socket_path, &RpcRequest::Status)?;
    if as_json {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
    } else {
        let status: StatusPayload =
            serde_json::from_value(payload).map_err(|e| format!("invalid status payload: {e}"))?;
        writeln!(
            stdout,
            "pool={} admission={} quorum_min={} speed_milli={} peers={} quarantined={} active_links={}",
            status.pool,
            status.admission_mode.as_str(),
            status.quorum_min_builders,
            status.local_speed_milli,
            status.peers.len(),
            status.quarantined.len(),
            status.active_link_codes
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(0)
}

fn run_link_cli(
    mut socket_path: PathBuf,
    args: &[String],
    stdout: &mut impl Write,
) -> Result<i32, String> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err("missing link action: expected create, redeem, or revoke".to_string());
    };
    let rest = &args[1..];
    let mut as_json = false;

    let request = match action {
        "create" => {
            let mut pool: Option<String> = None;
            let mut ttl_secs: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if let Some(v) = take_flag_value(rest, &mut i, "--socket")? {
                    socket_path = PathBuf::from(v);
                } else if let Some(v) = take_flag_value(rest, &mut i, "--pool")? {
                    pool = Some(v);
                } else if let Some(v) = take_flag_value(rest, &mut i, "--ttl-secs")? {
                    ttl_secs = Some(
                        v.parse::<u64>()
                            .map_err(|e| format!("invalid --ttl-secs '{v}': {e}"))?,
                    );
                } else if rest[i] == "--json" {
                    as_json = true;
                } else {
                    return Err(format!("unknown link create argument '{}'", rest[i]));
                }
                i += 1;
            }
            RpcRequest::LinkCreate { pool, ttl_secs }
        }
        "redeem" => {
            let mut code: Option<String> = None;
            let mut peer = "anonymous-peer".to_string();
            let mut i = 0;
            while i < rest.len() {
                if let Some(v) = take_flag_value(rest, &mut i, "--socket")? {
                    socket_path = PathBuf::from(v);
                } else if let Some(v) = take_flag_value(rest, &mut i, "--peer")? {
                    peer = v;
                } else if let Some(v) = take_flag_value(rest, &mut i, "--code")? {
                    code = Some(v);
                } else if rest[i] == "--json" {
                    as_json = true;
                } else if !rest[i].starts_with("--") && code.is_none() {
                    code = Some(rest[i].clone());
                } else {
                    return Err(format!("unknown link redeem argument '{}'", rest[i]));
                }
                i += 1;
            }
            let code = code.ok_or_else(|| "link redeem requires <code>".to_string())?;
            RpcRequest::LinkRedeem { code, peer }
        }
        "revoke" => {
            let mut code: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if let Some(v) = take_flag_value(rest, &mut i, "--socket")? {
                    socket_path = PathBuf::from(v);
                } else if let Some(v) = take_flag_value(rest, &mut i, "--code")? {
                    code = Some(v);
                } else if rest[i] == "--json" {
                    as_json = true;
                } else if !rest[i].starts_with("--") && code.is_none() {
                    code = Some(rest[i].clone());
                } else {
                    return Err(format!("unknown link revoke argument '{}'", rest[i]));
                }
                i += 1;
            }
            let code = code.ok_or_else(|| "link revoke requires <code>".to_string())?;
            RpcRequest::LinkRevoke { code }
        }
        other => {
            return Err(format!(
                "unknown link action '{other}': expected create, redeem, or revoke"
            ));
        }
    };

    let payload = send_rpc(&socket_path, &request)?;
    if as_json {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
    } else {
        let record: LinkCodeRecord =
            serde_json::from_value(payload).map_err(|e| format!("invalid link payload: {e}"))?;
        writeln!(stdout, "{}", record.code).map_err(|e| e.to_string())?;
    }
    Ok(0)
}

fn run_register_peer_cli(
    mut socket_path: PathBuf,
    args: &[String],
    stdout: &mut impl Write,
) -> Result<i32, String> {
    let mut worker_id: Option<String> = None;
    let mut owner_member: Option<String> = None;
    let mut pools = Vec::new();
    let mut systems = Vec::new();
    let mut features = Vec::new();
    let mut speed_milli: u64 = 1_000;
    let mut physical_cores: u32 = 4;
    let mut free_slots: u32 = 1;
    let mut builder_uri: Option<String> = None;
    let mut ed25519_pubkey_hex: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        if let Some(v) = take_flag_value(args, &mut i, "--socket")? {
            socket_path = PathBuf::from(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--worker-id")? {
            worker_id = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--owner")? {
            owner_member = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--pool")? {
            pools.push(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--system")? {
            systems.push(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--feature")? {
            features.push(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--speed-milli")? {
            speed_milli = v
                .parse::<u64>()
                .map_err(|e| format!("invalid --speed-milli '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--physical-cores")? {
            physical_cores = v
                .parse::<u32>()
                .map_err(|e| format!("invalid --physical-cores '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--free-slots")? {
            free_slots = v
                .parse::<u32>()
                .map_err(|e| format!("invalid --free-slots '{v}': {e}"))?;
        } else if let Some(v) = take_flag_value(args, &mut i, "--builder-uri")? {
            builder_uri = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--pubkey-hex")? {
            ed25519_pubkey_hex = Some(v);
        } else if args[i] == "--json" {
            // always emits JSON
        } else {
            return Err(format!("unknown register-peer argument '{}'", args[i]));
        }
        i += 1;
    }

    let req = RpcRequest::RegisterPeer {
        worker_id: worker_id.ok_or_else(|| "register-peer requires --worker-id".to_string())?,
        owner_member: owner_member.ok_or_else(|| "register-peer requires --owner".to_string())?,
        pools,
        systems,
        features,
        speed_milli,
        physical_cores,
        free_slots,
        builder_uri,
        ed25519_pubkey_hex,
    };
    let payload = send_rpc(&socket_path, &req)?;
    writeln!(
        stdout,
        "{}",
        serde_json::to_string(&payload).map_err(|e| e.to_string())?
    )
    .map_err(|e| e.to_string())?;
    Ok(0)
}

fn run_record_result_cli(
    mut socket_path: PathBuf,
    args: &[String],
    stdout: &mut impl Write,
) -> Result<i32, String> {
    let mut drv_path: Option<String> = None;
    let mut builder_key_id: Option<String> = None;
    let mut output_digest_hex: Option<String> = None;
    let mut signature_hex: Option<String> = None;
    let mut signature_verified: Option<bool> = None;
    let mut drv_hash_hex: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        if let Some(v) = take_flag_value(args, &mut i, "--socket")? {
            socket_path = PathBuf::from(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--drv")? {
            drv_path = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--builder")? {
            builder_key_id = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--output-digest")? {
            output_digest_hex = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--signature-hex")? {
            signature_hex = Some(v);
        } else if let Some(v) = take_flag_value(args, &mut i, "--drv-hash")? {
            drv_hash_hex = Some(v);
        } else if args[i] == "--verified" {
            signature_verified = Some(true);
        } else if args[i] == "--unverified" {
            signature_verified = Some(false);
        } else if args[i] == "--json" {
            // always emits JSON
        } else {
            return Err(format!("unknown record-result argument '{}'", args[i]));
        }
        i += 1;
    }

    let req = RpcRequest::RecordResult {
        drv_path: drv_path.ok_or_else(|| "record-result requires --drv".to_string())?,
        builder_key_id: builder_key_id
            .ok_or_else(|| "record-result requires --builder".to_string())?,
        output_digest_hex: output_digest_hex
            .ok_or_else(|| "record-result requires --output-digest".to_string())?,
        signature_hex,
        signature_verified,
        drv_hash_hex,
    };
    let payload = send_rpc(&socket_path, &req)?;
    writeln!(
        stdout,
        "{}",
        serde_json::to_string(&payload).map_err(|e| e.to_string())?
    )
    .map_err(|e| e.to_string())?;
    Ok(0)
}
