//! Live multi-host Iroh QUIC P2P remote build protocol (`/onix/mantle-remote-build/1`).
//!
//! Combines:
//! - Allowlist-gated Iroh 1.5.0 QUIC transport (`StoreMeshPeerPolicy`),
//! - Fail-closed attenuated capability admission (`RemoteBuildAdmissionHook` /
//!   `SignedCapabilityAdmissionVerifier`, plus `AttenuatedUcan` wire transport for
//!   `src/remote_build/attenuated_admission.rs`),
//! - Target-triple (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`) + live `Capacity` + Bao CAS
//!   warmth routing via `crunch_remote_core::p2p_protocol`,
//! - On-demand Bao-verified CAS input/output streaming over `/onix/store-blobs/1`,
//! - Worker-signed `RemoteBuildReceiptV1` verified fail-closed by clients.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;

use crunch_remote_core::p2p_protocol::CANONICAL_HEX_32_LEN;
use crunch_remote_core::p2p_protocol::CANONICAL_HEX_64_LEN;
use crunch_remote_core::p2p_protocol::MAX_WORKER_TARGETS;
use crunch_remote_core::p2p_protocol::P2pBuildRouteRequest;
use crunch_remote_core::p2p_protocol::P2pRouteDecision;
use crunch_remote_core::p2p_protocol::P2pRouteDenial;
use crunch_remote_core::p2p_protocol::P2pWorkerCandidate;
pub use crunch_remote_core::p2p_protocol::REMOTE_BUILD_P2P_ALPN as REMOTE_BUILD_ALPN;
pub use crunch_remote_core::p2p_protocol::REMOTE_BUILD_RECEIPT_V1_SCHEMA;
pub use crunch_remote_core::p2p_protocol::RemoteBuildReceiptV1;
use crunch_remote_core::p2p_protocol::is_canonical_lower_hex;
use crunch_remote_core::p2p_protocol::is_valid_action_id;
use crunch_remote_core::p2p_protocol::is_valid_target_triple;
use crunch_remote_core::p2p_protocol::receipt_v1_signing_bytes;
use crunch_remote_core::p2p_protocol::select_p2p_build_worker;
use crunch_remote_core::p2p_protocol::validate_receipt_v1_structure;
use crunch_remote_core::resource::Capacity;
use crunch_remote_core::resource::remaining_capacity;
use crunch_remote_core::resource::reserve_capacity;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::SecretKey;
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
use crate::parse_blake3_hex;
use crate::store_mesh::STORE_BLOBS_ALPN;
use crate::store_mesh::StoreMeshError;
use crate::store_mesh::StoreMeshPeerPolicy;
use crate::store_mesh::fetch_bao_verified_blob;
use crate::store_mesh::parse_blob_hash_hex;

/// Maximum serialized wire frame size on `/onix/mantle-remote-build/1` (256 KiB).
pub const MAX_REMOTE_BUILD_FRAME_BYTES: usize = 256 * 1024;

/// Maximum single input or output blob size transferred over Bao CAS (64 MiB).
pub const MAX_REMOTE_BUILD_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// Maximum input blobs declared in one build action.
pub const MAX_REMOTE_BUILD_INPUTS: usize = 256;

/// Maximum output blobs returned by one build action.
pub const MAX_REMOTE_BUILD_OUTPUTS: usize = 64;

/// Maximum command arguments in one P2P build action.
pub const MAX_REMOTE_BUILD_ARGS: usize = 256;

/// Maximum cached verified build receipts retained per worker.
pub const MAX_WORKER_CACHED_ACTIONS: usize = 1_024;

/// Maximum pinned CAS blobs retained per worker.
pub const MAX_WORKER_PINNED_BLOBS: usize = 4_096;

/// Deterministic ceiling on warm blob digests advertised in [`WorkerLiveStatus`].
///
/// Bounded so worst-case `RemoteBuildWireResponse::Status` stays strictly below
/// [`MAX_REMOTE_BUILD_FRAME_BYTES`] (~107 KiB < 256 KiB).
pub const MAX_STATUS_ADVERTISED_WARM_BLOBS: usize = 1_024;

/// Deterministic ceiling on cached action digests advertised in [`WorkerLiveStatus`].
///
/// Bounded so worst-case `RemoteBuildWireResponse::Status` stays strictly below
/// [`MAX_REMOTE_BUILD_FRAME_BYTES`] (~107 KiB < 256 KiB).
pub const MAX_STATUS_ADVERTISED_CACHED_ACTIONS: usize = 512;

/// Maximum replay nonces retained in [`SignedCapabilityAdmissionVerifier`].
pub const MAX_ADMISSION_REPLAY_NONCES: usize = 16_384;

/// Default RPC deadline for P2P remote build requests.
pub const DEFAULT_REMOTE_BUILD_TIMEOUT: Duration = Duration::from_secs(60);

/// Default concurrent streams accepted per worker on `/onix/mantle-remote-build/1`.
pub const DEFAULT_MAX_CONCURRENT_BUILD_STREAMS: usize = 32;

const FRAME_HEADER_BYTES: usize = 4;
const BUILD_MESH_DENIED_CODE: u32 = 403;
const BUILD_MESH_DENIED_REASON: &[u8] = b"peer_not_allowlisted";
const CAPABILITY_SIGNING_DOMAIN: &[u8] = b"mantle/remote-build-capability/v1\0";
const OUTPUT_DIGEST_DOMAIN: &[u8] = b"mantle/remote-build-outputs/v1\0";
const INPUT_DIGEST_DOMAIN: &[u8] = b"mantle/remote-build-inputs/v1\0";

/// Fail-closed error domain for `/onix/mantle-remote-build/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteBuildMeshError {
    PeerNotAllowlisted { peer_id: String },
    AdmissionDenied { reason: String },
    InvalidRequest { detail: String },
    TargetMismatch { expected: String, actual: String },
    NoCompatibleWorker { reason: String },
    InsufficientCapacity { detail: String },
    ReceiptInvalid { detail: String },
    SignatureInvalid { detail: String },
    BaoVerificationFailed { detail: String },
    DigestMismatch { expected: String, actual: String },
    RemoteFailed { code: String, detail: String },
    FrameTooLarge { len: usize, max: usize },
    ProtocolError { detail: String },
    Transport { detail: String },
    Deadline,
}

impl fmt::Display for RemoteBuildMeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerNotAllowlisted { peer_id } => {
                write!(f, "remote build peer '{peer_id}' is not allowlisted")
            }
            Self::AdmissionDenied { reason } => write!(f, "remote build admission denied: {reason}"),
            Self::InvalidRequest { detail } => write!(f, "invalid remote build request: {detail}"),
            Self::TargetMismatch { expected, actual } => {
                write!(f, "remote build target mismatch: expected '{expected}', got '{actual}'")
            }
            Self::NoCompatibleWorker { reason } => write!(f, "no compatible P2P build worker: {reason}"),
            Self::InsufficientCapacity { detail } => write!(f, "worker capacity insufficient: {detail}"),
            Self::ReceiptInvalid { detail } => write!(f, "invalid RemoteBuildReceiptV1: {detail}"),
            Self::SignatureInvalid { detail } => write!(f, "signature verification failed: {detail}"),
            Self::BaoVerificationFailed { detail } => write!(f, "Bao CAS verification failed: {detail}"),
            Self::DigestMismatch { expected, actual } => {
                write!(f, "digest mismatch: expected '{expected}', actual '{actual}'")
            }
            Self::RemoteFailed { code, detail } => write!(f, "remote worker failed ({code}): {detail}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "remote build frame length {len} exceeds bound {max}")
            }
            Self::ProtocolError { detail } => write!(f, "remote build protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "remote build transport error: {detail}"),
            Self::Deadline => write!(f, "remote build RPC timed out"),
        }
    }
}

impl std::error::Error for RemoteBuildMeshError {}

impl From<StoreMeshError> for RemoteBuildMeshError {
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

/// Content-addressed blob reference in a P2P remote build input/output closure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteBuildBlobRef {
    pub name: String,
    pub blake3_hex: String,
    pub size_bytes: u64,
}

impl RemoteBuildBlobRef {
    /// Fail-closed validation of blob reference name, canonical BLAKE3 hex, and size bound.
    pub fn validate(&self) -> Result<(), RemoteBuildMeshError> {
        if self.name.is_empty()
            || self.name.len() > 256
            || self.name.contains("..")
            || self.name.starts_with('/')
            || self.name.contains('\0')
            || !self.name.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("invalid blob ref name '{}'", self.name),
            });
        }
        if !is_canonical_blake3_hex(&self.blake3_hex) {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("invalid blake3_hex for blob '{}'", self.name),
            });
        }
        if self.size_bytes > MAX_REMOTE_BUILD_BLOB_BYTES as u64 {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("blob '{}' size {} exceeds limit", self.name, self.size_bytes),
            });
        }
        debug_assert_eq!(self.blake3_hex.len(), CANONICAL_HEX_32_LEN);
        debug_assert!(!self.name.is_empty());
        Ok(())
    }
}

/// Signed attenuated capability token for built-in fail-closed admission on
/// `/onix/mantle-remote-build/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedBuildCapabilityV1 {
    pub issuer_pubkey_hex: String,
    pub holder_endpoint_id: String,
    pub worker_endpoint_id: String,
    pub allowed_targets: Vec<String>,
    pub max_cpu_units: u32,
    pub max_memory_bytes: u64,
    pub max_scratch_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_digest_scope: Option<String>,
    pub not_before_unix_s: u64,
    pub expires_unix_s: u64,
    pub nonce_hex: String,
    pub signature_hex: String,
}

/// Parameters for issuing a signed [`SignedBuildCapabilityV1`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildCapabilitySpec {
    pub holder_endpoint_id: EndpointId,
    pub worker_endpoint_id: EndpointId,
    pub allowed_targets: Vec<String>,
    pub max_capacity: Capacity,
    pub action_digest_scope: Option<String>,
    pub not_before_unix_s: u64,
    pub expires_unix_s: u64,
    pub nonce: [u8; 32],
}

impl SignedBuildCapabilityV1 {
    /// Sign a bounded attenuated build capability with `issuer_key`.
    pub fn sign(issuer_key: &SigningKey, spec: BuildCapabilitySpec) -> Result<Self, RemoteBuildMeshError> {
        if spec.allowed_targets.is_empty() || spec.allowed_targets.len() > MAX_WORKER_TARGETS {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: "allowed_targets must contain 1..=16 valid target triples".to_owned(),
            });
        }
        for target in &spec.allowed_targets {
            if !is_valid_target_triple(target) {
                return Err(RemoteBuildMeshError::InvalidRequest {
                    detail: format!("invalid allowed target '{target}'"),
                });
            }
        }
        if let Some(ref scope) = spec.action_digest_scope
            && !is_canonical_blake3_hex(scope)
        {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: "action_digest_scope must be canonical 64-hex BLAKE3".to_owned(),
            });
        }
        let mut cap = Self {
            issuer_pubkey_hex: encode_lower_hex(issuer_key.verifying_key().as_bytes()),
            holder_endpoint_id: spec.holder_endpoint_id.to_string(),
            worker_endpoint_id: spec.worker_endpoint_id.to_string(),
            allowed_targets: spec.allowed_targets,
            max_cpu_units: spec.max_capacity.cpu_units,
            max_memory_bytes: spec.max_capacity.memory_bytes,
            max_scratch_bytes: spec.max_capacity.scratch_bytes,
            action_digest_scope: spec.action_digest_scope,
            not_before_unix_s: spec.not_before_unix_s,
            expires_unix_s: spec.expires_unix_s,
            nonce_hex: encode_lower_hex(&spec.nonce),
            signature_hex: String::new(),
        };
        let preimage = cap.signing_preimage();
        let sig = issuer_key.sign(&preimage);
        cap.signature_hex = encode_lower_hex(&sig.to_bytes());
        debug_assert_eq!(cap.signature_hex.len(), CANONICAL_HEX_64_LEN);
        debug_assert_eq!(cap.nonce_hex.len(), CANONICAL_HEX_32_LEN);
        Ok(cap)
    }

    #[must_use]
    pub fn signing_preimage(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(CAPABILITY_SIGNING_DOMAIN);
        frame_bytes(&mut out, self.issuer_pubkey_hex.as_bytes());
        frame_bytes(&mut out, self.holder_endpoint_id.as_bytes());
        frame_bytes(&mut out, self.worker_endpoint_id.as_bytes());
        let count_u64 = u64::try_from(self.allowed_targets.len()).unwrap_or(u64::MAX);
        out.extend_from_slice(&count_u64.to_be_bytes());
        for target in &self.allowed_targets {
            frame_bytes(&mut out, target.as_bytes());
        }
        out.extend_from_slice(&self.max_cpu_units.to_be_bytes());
        out.extend_from_slice(&self.max_memory_bytes.to_be_bytes());
        out.extend_from_slice(&self.max_scratch_bytes.to_be_bytes());
        match &self.action_digest_scope {
            Some(scope) => {
                out.push(1);
                frame_bytes(&mut out, scope.as_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&self.not_before_unix_s.to_be_bytes());
        out.extend_from_slice(&self.expires_unix_s.to_be_bytes());
        frame_bytes(&mut out, self.nonce_hex.as_bytes());
        debug_assert!(out.starts_with(CAPABILITY_SIGNING_DOMAIN));
        debug_assert!(out.len() > CAPABILITY_SIGNING_DOMAIN.len());
        out
    }
}

/// Admission credential carried on every P2P build submission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteBuildAdmissionToken {
    /// Built-in Ed25519-signed attenuated capability verified by
    /// [`SignedCapabilityAdmissionVerifier`].
    SignedCapabilityV1 { capability: SignedBuildCapabilityV1 },
    /// Holder-signed UCAN presentation + bound request JSON verified by
    /// `src/remote_build/attenuated_admission::admit_presented_grant`.
    AttenuatedUcan {
        presentation_json: Vec<u8>,
        request_json: Vec<u8>,
    },
}

/// P2P build action request sent by a coordinator/client to a worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteBuildActionRequest {
    pub action_id: String,
    pub input_digest: String,
    pub target_triple: String,
    pub requested_cpu_units: u32,
    pub requested_memory_bytes: u64,
    pub requested_scratch_bytes: u64,
    pub command_args: Vec<String>,
    pub inputs: Vec<RemoteBuildBlobRef>,
    pub requester_addr: EndpointAddr,
    pub admission_token: RemoteBuildAdmissionToken,
}

impl RemoteBuildActionRequest {
    /// Fail-closed structural and digest validation before admission or I/O.
    pub fn validate(&self) -> Result<(), RemoteBuildMeshError> {
        if !is_valid_action_id(&self.action_id) {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("invalid action_id '{}'", self.action_id),
            });
        }
        if !is_canonical_blake3_hex(&self.input_digest) {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: "input_digest must be canonical 64-hex BLAKE3".to_owned(),
            });
        }
        if !is_valid_target_triple(&self.target_triple) {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("invalid target_triple '{}'", self.target_triple),
            });
        }
        if self.command_args.is_empty() || self.command_args.len() > MAX_REMOTE_BUILD_ARGS {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!(
                    "command_args count {} out of bounds 1..={MAX_REMOTE_BUILD_ARGS}",
                    self.command_args.len()
                ),
            });
        }
        if self.inputs.len() > MAX_REMOTE_BUILD_INPUTS {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("inputs count {} exceeds {MAX_REMOTE_BUILD_INPUTS}", self.inputs.len()),
            });
        }
        let mut seen_input_names = BTreeSet::new();
        for input in &self.inputs {
            input.validate()?;
            if !seen_input_names.insert(input.name.as_str()) {
                return Err(RemoteBuildMeshError::InvalidRequest {
                    detail: format!("duplicate input blob name '{}'", input.name),
                });
            }
        }
        let expected_input_digest =
            compute_action_input_digest(&self.action_id, &self.target_triple, &self.command_args, &self.inputs);
        if self.input_digest != expected_input_digest {
            return Err(RemoteBuildMeshError::DigestMismatch {
                expected: expected_input_digest,
                actual: self.input_digest.clone(),
            });
        }
        debug_assert_eq!(self.input_digest.len(), CANONICAL_HEX_32_LEN);
        debug_assert!(!self.command_args.is_empty());
        Ok(())
    }

    #[must_use]
    pub const fn requested_capacity(&self) -> Capacity {
        Capacity {
            cpu_units: self.requested_cpu_units,
            memory_bytes: self.requested_memory_bytes,
            scratch_bytes: self.requested_scratch_bytes,
        }
    }
}

/// Live worker status returned by `QueryStatus` for target-triple, capacity, and Bao warmth
/// routing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLiveStatus {
    pub worker_node_id: String,
    pub supported_targets: Vec<String>,
    pub remaining_cpu_units: u32,
    pub remaining_memory_bytes: u64,
    pub remaining_scratch_bytes: u64,
    pub warm_blob_digests: Vec<String>,
    pub cached_action_digests: Vec<String>,
}

impl WorkerLiveStatus {
    /// Project live worker status into a pure `crunch-remote-core` routing candidate.
    #[must_use]
    pub fn to_route_candidate(&self, desired_input_digest: &str) -> P2pWorkerCandidate {
        let warm_output_cached = self.cached_action_digests.iter().any(|d| d == desired_input_digest);
        P2pWorkerCandidate {
            worker_node_id: self.worker_node_id.clone(),
            supported_targets: self.supported_targets.clone(),
            remaining_cpu_units: self.remaining_cpu_units,
            remaining_memory_bytes: self.remaining_memory_bytes,
            remaining_scratch_bytes: self.remaining_scratch_bytes,
            warm_input_digests: self.warm_blob_digests.clone(),
            warm_output_cached,
            quarantined: false,
        }
    }
}

/// Framed wire request over `/onix/mantle-remote-build/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteBuildWireRequest {
    QueryStatus,
    SubmitBuild { request: Box<RemoteBuildActionRequest> },
}

/// Framed wire response over `/onix/mantle-remote-build/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteBuildWireResponse {
    Status {
        status: WorkerLiveStatus,
    },
    Completed {
        outputs: Vec<RemoteBuildBlobRef>,
        receipt: RemoteBuildReceiptV1,
        worker_addr: EndpointAddr,
    },
    Denied {
        code: String,
        detail: String,
    },
}

/// Verified build output returned to a client after receipt signature + Bao CAS verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedRemoteBuildOutcome {
    pub receipt: RemoteBuildReceiptV1,
    pub outputs: Vec<(String, Vec<u8>)>,
}

/// Fail-closed admission verifier plug-in evaluated before pulling inputs or executing a build.
pub trait RemoteBuildAdmissionHook: Send + Sync {
    fn verify_admission(
        &self,
        caller_endpoint_id: EndpointId,
        request: &RemoteBuildActionRequest,
        now_unix_s: u64,
    ) -> Result<(), String>;
}

/// Deny-all default admission hook used when a node is not configured as a build worker.
#[derive(Clone, Copy, Debug, Default)]
pub struct DenyAllBuildAdmission;

impl RemoteBuildAdmissionHook for DenyAllBuildAdmission {
    fn verify_admission(
        &self,
        _caller_endpoint_id: EndpointId,
        _request: &RemoteBuildActionRequest,
        _now_unix_s: u64,
    ) -> Result<(), String> {
        Err("remote-build-worker-disabled".to_owned())
    }
}

/// Built-in fail-closed verifier for [`SignedBuildCapabilityV1`] with issuer trust roots,
/// validity window enforcement, scope/capacity attenuation, and replay-nonce rejection.
pub struct SignedCapabilityAdmissionVerifier {
    worker_endpoint_id: EndpointId,
    trusted_issuers: BTreeSet<[u8; 32]>,
    seen_nonces: Mutex<BTreeMap<String, u64>>,
}

impl fmt::Debug for SignedCapabilityAdmissionVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedCapabilityAdmissionVerifier")
            .field("worker_endpoint_id", &self.worker_endpoint_id.to_string())
            .field("trusted_issuers", &self.trusted_issuers.len())
            .finish_non_exhaustive()
    }
}

impl SignedCapabilityAdmissionVerifier {
    /// Construct a fail-closed verifier bound to `worker_endpoint_id` and `trusted_issuers`.
    pub fn new(
        worker_endpoint_id: EndpointId,
        trusted_issuers: impl IntoIterator<Item = VerifyingKey>,
    ) -> Result<Self, RemoteBuildMeshError> {
        let mut issuers = BTreeSet::new();
        for key in trusted_issuers {
            if key.is_weak() {
                return Err(RemoteBuildMeshError::SignatureInvalid {
                    detail: "weak Ed25519 issuer public key rejected".to_owned(),
                });
            }
            issuers.insert(key.to_bytes());
        }
        if issuers.is_empty() {
            return Err(RemoteBuildMeshError::AdmissionDenied {
                reason: "trusted_issuers must be non-empty".to_owned(),
            });
        }
        debug_assert!(!issuers.is_empty());
        debug_assert_eq!(worker_endpoint_id.to_string().len(), CANONICAL_HEX_32_LEN);
        Ok(Self {
            worker_endpoint_id,
            trusted_issuers: issuers,
            seen_nonces: Mutex::new(BTreeMap::new()),
        })
    }
}

impl RemoteBuildAdmissionHook for SignedCapabilityAdmissionVerifier {
    fn verify_admission(
        &self,
        caller_endpoint_id: EndpointId,
        request: &RemoteBuildActionRequest,
        now_unix_s: u64,
    ) -> Result<(), String> {
        let RemoteBuildAdmissionToken::SignedCapabilityV1 { capability } = &request.admission_token else {
            return Err("unsupported-admission-token-kind".to_owned());
        };
        let issuer_bytes =
            parse_blake3_hex(&capability.issuer_pubkey_hex).ok_or_else(|| "capability-issuer-invalid".to_owned())?;
        if !self.trusted_issuers.contains(&issuer_bytes) {
            return Err("capability-issuer-untrusted".to_owned());
        }
        let verifying_key =
            VerifyingKey::from_bytes(&issuer_bytes).map_err(|_| "capability-issuer-key-malformed".to_owned())?;
        if verifying_key.is_weak() {
            return Err("capability-issuer-key-weak".to_owned());
        }
        let sig_bytes =
            parse_lower_hex_64(&capability.signature_hex).ok_or_else(|| "capability-signature-malformed".to_owned())?;
        let signature = Signature::from_bytes(&sig_bytes);
        let preimage = capability.signing_preimage();
        verifying_key
            .verify_strict(&preimage, &signature)
            .map_err(|_| "capability-signature-invalid".to_owned())?;

        if capability.holder_endpoint_id != caller_endpoint_id.to_string() {
            return Err("capability-holder-mismatch".to_owned());
        }
        if capability.worker_endpoint_id != self.worker_endpoint_id.to_string() {
            return Err("capability-worker-mismatch".to_owned());
        }
        if now_unix_s < capability.not_before_unix_s || now_unix_s > capability.expires_unix_s {
            return Err("capability-expired-or-not-yet-valid".to_owned());
        }
        if !capability.allowed_targets.iter().any(|t| t == &request.target_triple) {
            return Err("capability-target-not-authorized".to_owned());
        }
        let granted = Capacity {
            cpu_units: capability.max_cpu_units,
            memory_bytes: capability.max_memory_bytes,
            scratch_bytes: capability.max_scratch_bytes,
        };
        if reserve_capacity(granted, request.requested_capacity()).is_err() {
            return Err("capability-capacity-exceeded".to_owned());
        }
        if let Some(ref scope) = capability.action_digest_scope
            && scope != &request.input_digest
        {
            return Err("capability-action-scope-mismatch".to_owned());
        }
        if !is_canonical_lower_hex(&capability.nonce_hex, CANONICAL_HEX_32_LEN) {
            return Err("capability-nonce-malformed".to_owned());
        }
        let mut nonces = self.seen_nonces.lock().map_err(|_| "capability-replay-lock-poisoned".to_owned())?;
        nonces.retain(|_, expires_s| *expires_s >= now_unix_s);
        if nonces.contains_key(&capability.nonce_hex) {
            return Err("capability-nonce-replayed".to_owned());
        }
        if nonces.len() >= MAX_ADMISSION_REPLAY_NONCES {
            return Err("capability-replay-ledger-full".to_owned());
        }
        nonces.insert(capability.nonce_hex.clone(), capability.expires_unix_s);
        debug_assert!(nonces.contains_key(&capability.nonce_hex));
        debug_assert!(now_unix_s >= capability.not_before_unix_s);
        Ok(())
    }
}

/// Verified input context handed to a worker's [`RemoteBuildExecutor`].
#[derive(Clone, Debug)]
pub struct RemoteBuildExecutionContext {
    pub action_id: String,
    pub input_digest: String,
    pub target_triple: String,
    pub command_args: Vec<String>,
    pub verified_inputs: BTreeMap<String, Vec<u8>>,
}

/// Boxed future returned by [`RemoteBuildExecutor::execute`].
pub type RemoteBuildExecFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>>;

/// Async build execution backend injected into a P2P remote build worker.
pub trait RemoteBuildExecutor: Send + Sync {
    fn execute<'a>(&'a self, ctx: RemoteBuildExecutionContext) -> RemoteBuildExecFuture<'a>;
}

/// Default no-op executor that fails closed when a mesh node is not configured to execute builds.
#[derive(Clone, Copy, Debug, Default)]
pub struct DisabledBuildExecutor;

impl RemoteBuildExecutor for DisabledBuildExecutor {
    fn execute<'a>(&'a self, _ctx: RemoteBuildExecutionContext) -> RemoteBuildExecFuture<'a> {
        Box::pin(async { Err("remote-build-executor-not-configured".to_owned()) })
    }
}

/// Injectable Unix-seconds clock port for deterministic admission expiry and receipt timestamps.
#[derive(Clone)]
pub struct BuildMeshClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl fmt::Debug for BuildMeshClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BuildMeshClock(<fn>)")
    }
}

impl BuildMeshClock {
    #[must_use]
    pub fn from_fn(f: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    #[must_use]
    pub fn fixed(unix_s: u64) -> Self {
        Self(Arc::new(move || unix_s))
    }

    #[must_use]
    pub fn now_unix_s(&self) -> u64 {
        (self.0)()
    }
}

/// Worker configuration for serving `/onix/mantle-remote-build/1` on a [`crate::UnifiedMeshNode`].
pub struct RemoteBuildWorkerConfig {
    pub supported_targets: Vec<String>,
    pub total_capacity: Capacity,
    pub admission: Arc<dyn RemoteBuildAdmissionHook>,
    pub executor: Arc<dyn RemoteBuildExecutor>,
    pub clock: BuildMeshClock,
    pub rpc_timeout: Duration,
    pub max_concurrent_streams: usize,
}

impl fmt::Debug for RemoteBuildWorkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBuildWorkerConfig")
            .field("supported_targets", &self.supported_targets)
            .field("total_capacity", &self.total_capacity)
            .field("rpc_timeout", &self.rpc_timeout)
            .field("max_concurrent_streams", &self.max_concurrent_streams)
            .finish_non_exhaustive()
    }
}

impl RemoteBuildWorkerConfig {
    /// Disabled fail-closed default worker config for non-builder mesh nodes.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            supported_targets: Vec::new(),
            total_capacity: Capacity {
                cpu_units: 0,
                memory_bytes: 0,
                scratch_bytes: 0,
            },
            admission: Arc::new(DenyAllBuildAdmission),
            executor: Arc::new(DisabledBuildExecutor),
            clock: BuildMeshClock::fixed(0),
            rpc_timeout: DEFAULT_REMOTE_BUILD_TIMEOUT,
            max_concurrent_streams: DEFAULT_MAX_CONCURRENT_BUILD_STREAMS,
        }
    }
}

#[derive(Clone, Debug)]
struct CachedActionEntry {
    outputs: Vec<RemoteBuildBlobRef>,
    output_digest: String,
    target_triple: String,
}

#[derive(Debug)]
struct WorkerRuntimeState {
    used_capacity: Capacity,
    pinned_blobs: BTreeMap<String, (TempTag, Vec<u8>)>,
    action_cache: BTreeMap<(String, String), CachedActionEntry>,
}

impl WorkerRuntimeState {
    fn new() -> Self {
        Self {
            used_capacity: Capacity {
                cpu_units: 0,
                memory_bytes: 0,
                scratch_bytes: 0,
            },
            pinned_blobs: BTreeMap::new(),
            action_cache: BTreeMap::new(),
        }
    }
}

/// Allowlist-gated Iroh [`ProtocolHandler`] serving `/onix/mantle-remote-build/1`.
#[derive(Clone)]
pub struct RemoteBuildMeshHandler {
    endpoint: Endpoint,
    signing_key: SigningKey,
    store: MemStore,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
    supported_targets: Vec<String>,
    total_capacity: Capacity,
    admission: Arc<dyn RemoteBuildAdmissionHook>,
    executor: Arc<dyn RemoteBuildExecutor>,
    clock: BuildMeshClock,
    concurrency: Arc<Semaphore>,
    rpc_timeout: Duration,
    state: Arc<RwLock<WorkerRuntimeState>>,
}

impl fmt::Debug for RemoteBuildMeshHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBuildMeshHandler")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("supported_targets", &self.supported_targets)
            .field("total_capacity", &self.total_capacity)
            .finish_non_exhaustive()
    }
}

impl RemoteBuildMeshHandler {
    /// Construct a live `/onix/mantle-remote-build/1` handler sharing `endpoint`, `store`,
    /// `policy`, and `address_lookup` with its parent [`crate::UnifiedMeshNode`].
    #[must_use]
    pub fn new(
        endpoint: Endpoint,
        secret_key: &SecretKey,
        store: MemStore,
        policy: Arc<StoreMeshPeerPolicy>,
        address_lookup: MemoryLookup,
        config: RemoteBuildWorkerConfig,
    ) -> Self {
        let signing_key = SigningKey::from_bytes(&secret_key.to_bytes());
        let max_streams = config.max_concurrent_streams.clamp(1, 1_024);
        Self {
            endpoint,
            signing_key,
            store,
            policy,
            address_lookup,
            supported_targets: config.supported_targets,
            total_capacity: config.total_capacity,
            admission: config.admission,
            executor: config.executor,
            clock: config.clock,
            concurrency: Arc::new(Semaphore::new(max_streams)),
            rpc_timeout: config.rpc_timeout,
            state: Arc::new(RwLock::new(WorkerRuntimeState::new())),
        }
    }

    /// Pre-warm a blob into this worker's Bao CAS store (used for warmth routing tests and
    /// seeding).
    pub async fn seed_warm_blob(&self, bytes: Vec<u8>) -> Result<String, RemoteBuildMeshError> {
        self.pin_blob_bytes(bytes).await
    }

    /// Snapshot this worker's live capacity, supported targets, and Bao CAS warmth.
    pub fn live_status(&self) -> Result<WorkerLiveStatus, RemoteBuildMeshError> {
        let guard = self.state.read().map_err(|_| RemoteBuildMeshError::ProtocolError {
            detail: "worker_state_lock_poisoned".to_owned(),
        })?;
        let remaining = remaining_capacity(self.total_capacity, guard.used_capacity).unwrap_or(Capacity {
            cpu_units: 0,
            memory_bytes: 0,
            scratch_bytes: 0,
        });
        let warm_blob_digests: Vec<String> =
            guard.pinned_blobs.keys().take(MAX_STATUS_ADVERTISED_WARM_BLOBS).cloned().collect();
        let mut seen_cached_actions = BTreeSet::new();
        let mut cached_action_digests = Vec::new();
        for (input_digest, _) in guard.action_cache.keys() {
            if cached_action_digests.len() >= MAX_STATUS_ADVERTISED_CACHED_ACTIONS {
                break;
            }
            if seen_cached_actions.insert(input_digest.as_str()) {
                cached_action_digests.push(input_digest.clone());
            }
        }
        Ok(WorkerLiveStatus {
            worker_node_id: self.endpoint.id().to_string(),
            supported_targets: self.supported_targets.clone(),
            remaining_cpu_units: remaining.cpu_units,
            remaining_memory_bytes: remaining.memory_bytes,
            remaining_scratch_bytes: remaining.scratch_bytes,
            warm_blob_digests,
            cached_action_digests,
        })
    }

    async fn handle_wire_request(
        &self,
        remote_id: EndpointId,
        wire: RemoteBuildWireRequest,
    ) -> RemoteBuildWireResponse {
        match wire {
            RemoteBuildWireRequest::QueryStatus => match self.live_status() {
                Ok(status) => RemoteBuildWireResponse::Status { status },
                Err(err) => RemoteBuildWireResponse::Denied {
                    code: "status-error".to_owned(),
                    detail: err.to_string(),
                },
            },
            RemoteBuildWireRequest::SubmitBuild { request } => self.handle_submit_build(remote_id, *request).await,
        }
    }

    async fn handle_submit_build(
        &self,
        remote_id: EndpointId,
        request: RemoteBuildActionRequest,
    ) -> RemoteBuildWireResponse {
        let started = Instant::now();
        if let Err(err) = request.validate() {
            return RemoteBuildWireResponse::Denied {
                code: "invalid-request".to_owned(),
                detail: err.to_string(),
            };
        }
        if request.requester_addr.id != remote_id {
            return RemoteBuildWireResponse::Denied {
                code: "requester-identity-mismatch".to_owned(),
                detail: "requester_addr.id does not match authenticated QUIC peer".to_owned(),
            };
        }
        if !self.supported_targets.iter().any(|t| t == &request.target_triple) {
            return RemoteBuildWireResponse::Denied {
                code: "target-mismatch".to_owned(),
                detail: format!("worker does not support target '{}'", request.target_triple),
            };
        }
        let now_unix_s = self.clock.now_unix_s();
        if let Err(reason) = self.admission.verify_admission(remote_id, &request, now_unix_s) {
            return RemoteBuildWireResponse::Denied {
                code: "admission-denied".to_owned(),
                detail: reason,
            };
        }

        // Fast path: verified action cache hit on this worker.
        if let Some(cached) = self.lookup_cached_action(&request.input_digest, &request.target_triple) {
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            return match self.sign_receipt(ReceiptSignInput {
                action_id: &request.action_id,
                input_digest: &request.input_digest,
                output_digest: &cached.output_digest,
                target_triple: &cached.target_triple,
                cache_hit: true,
                duration_ms,
                issued_unix_s: now_unix_s,
            }) {
                Ok(receipt) => RemoteBuildWireResponse::Completed {
                    outputs: cached.outputs,
                    receipt,
                    worker_addr: self.endpoint.addr(),
                },
                Err(err) => RemoteBuildWireResponse::Denied {
                    code: "receipt-sign-failed".to_owned(),
                    detail: err.to_string(),
                },
            };
        }

        let requested_cap = request.requested_capacity();
        if let Err(err) = self.try_reserve_capacity(requested_cap) {
            return RemoteBuildWireResponse::Denied {
                code: "insufficient-capacity".to_owned(),
                detail: err.to_string(),
            };
        }
        let capacity_guard = CapacityReleaseGuard {
            state: Arc::clone(&self.state),
            reserved: requested_cap,
        };

        let verified_inputs = match self.pull_missing_inputs(&request).await {
            Ok(inputs) => inputs,
            Err(err) => {
                drop(capacity_guard);
                return RemoteBuildWireResponse::Denied {
                    code: "bao-input-pull-failed".to_owned(),
                    detail: err.to_string(),
                };
            }
        };

        let exec_ctx = RemoteBuildExecutionContext {
            action_id: request.action_id.clone(),
            input_digest: request.input_digest.clone(),
            target_triple: request.target_triple.clone(),
            command_args: request.command_args.clone(),
            verified_inputs,
        };
        let raw_outputs = match self.executor.execute(exec_ctx).await {
            Ok(outputs) => outputs,
            Err(detail) => {
                drop(capacity_guard);
                return RemoteBuildWireResponse::Denied {
                    code: "build-execution-failed".to_owned(),
                    detail,
                };
            }
        };
        drop(capacity_guard);

        if raw_outputs.is_empty() || raw_outputs.len() > MAX_REMOTE_BUILD_OUTPUTS {
            return RemoteBuildWireResponse::Denied {
                code: "invalid-outputs".to_owned(),
                detail: format!(
                    "executor returned {} outputs (allowed 1..={MAX_REMOTE_BUILD_OUTPUTS})",
                    raw_outputs.len()
                ),
            };
        }

        let mut output_refs = Vec::with_capacity(raw_outputs.len());
        let mut seen_output_names = BTreeSet::new();
        for (name, bytes) in raw_outputs {
            if !seen_output_names.insert(name.clone()) {
                return RemoteBuildWireResponse::Denied {
                    code: "duplicate-output-name".to_owned(),
                    detail: format!("executor returned duplicate output name '{name}'"),
                };
            }
            let size_bytes = bytes.len() as u64;
            let blake3_hex = match self.pin_blob_bytes(bytes).await {
                Ok(hex) => hex,
                Err(err) => {
                    return RemoteBuildWireResponse::Denied {
                        code: "bao-output-publish-failed".to_owned(),
                        detail: err.to_string(),
                    };
                }
            };
            let blob_ref = RemoteBuildBlobRef {
                name,
                blake3_hex,
                size_bytes,
            };
            if let Err(err) = blob_ref.validate() {
                return RemoteBuildWireResponse::Denied {
                    code: "invalid-output-ref".to_owned(),
                    detail: err.to_string(),
                };
            }
            output_refs.push(blob_ref);
        }
        output_refs.sort_by(|a, b| a.name.cmp(&b.name));
        let output_digest = compute_outputs_digest(&output_refs);

        self.store_cached_action(request.input_digest.clone(), request.target_triple.clone(), CachedActionEntry {
            outputs: output_refs.clone(),
            output_digest: output_digest.clone(),
            target_triple: request.target_triple.clone(),
        });

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match self.sign_receipt(ReceiptSignInput {
            action_id: &request.action_id,
            input_digest: &request.input_digest,
            output_digest: &output_digest,
            target_triple: &request.target_triple,
            cache_hit: false,
            duration_ms,
            issued_unix_s: now_unix_s,
        }) {
            Ok(receipt) => RemoteBuildWireResponse::Completed {
                outputs: output_refs,
                receipt,
                worker_addr: self.endpoint.addr(),
            },
            Err(err) => RemoteBuildWireResponse::Denied {
                code: "receipt-sign-failed".to_owned(),
                detail: err.to_string(),
            },
        }
    }

    async fn pull_missing_inputs(
        &self,
        request: &RemoteBuildActionRequest,
    ) -> Result<BTreeMap<String, Vec<u8>>, RemoteBuildMeshError> {
        let mut resolved = BTreeMap::new();
        self.address_lookup.add_endpoint_info(request.requester_addr.clone());
        for input in &request.inputs {
            if let Some(local_bytes) = self.get_pinned_blob(&input.blake3_hex) {
                let actual = blake3_hash_hex(&local_bytes);
                if actual == input.blake3_hex && local_bytes.len() as u64 == input.size_bytes {
                    resolved.insert(input.name.clone(), local_bytes);
                    continue;
                }
            }
            let max_bytes = usize::try_from(input.size_bytes)
                .unwrap_or(MAX_REMOTE_BUILD_BLOB_BYTES)
                .clamp(1, MAX_REMOTE_BUILD_BLOB_BYTES);
            let pulled = fetch_bao_verified_from_peer(
                &self.endpoint,
                &self.policy,
                &self.address_lookup,
                &request.requester_addr,
                &input.blake3_hex,
                max_bytes,
                self.rpc_timeout,
            )
            .await?;
            if pulled.len() as u64 != input.size_bytes {
                return Err(RemoteBuildMeshError::BaoVerificationFailed {
                    detail: format!(
                        "input '{}' size mismatch: expected {}, got {}",
                        input.name,
                        input.size_bytes,
                        pulled.len()
                    ),
                });
            }
            let _ = self.pin_blob_bytes(pulled.clone()).await?;
            resolved.insert(input.name.clone(), pulled);
        }
        debug_assert_eq!(resolved.len(), request.inputs.len());
        Ok(resolved)
    }

    async fn pin_blob_bytes(&self, bytes: Vec<u8>) -> Result<String, RemoteBuildMeshError> {
        if bytes.len() > MAX_REMOTE_BUILD_BLOB_BYTES {
            return Err(RemoteBuildMeshError::InvalidRequest {
                detail: format!("blob size {} exceeds {MAX_REMOTE_BUILD_BLOB_BYTES}", bytes.len()),
            });
        }
        let expected_hash = Hash::new(&bytes);
        let blake3_hex = expected_hash.to_hex();
        let tag = self.store.blobs().add_bytes(bytes.clone()).temp_tag().await.map_err(|err| {
            RemoteBuildMeshError::Transport {
                detail: format!("iroh-blobs add_bytes failed: {err}"),
            }
        })?;
        if tag.hash() != expected_hash {
            return Err(RemoteBuildMeshError::DigestMismatch {
                expected: blake3_hex,
                actual: tag.hash().to_hex(),
            });
        }
        let mut guard = self.state.write().map_err(|_| RemoteBuildMeshError::ProtocolError {
            detail: "worker_state_lock_poisoned".to_owned(),
        })?;
        if guard.pinned_blobs.len() >= MAX_WORKER_PINNED_BLOBS
            && !guard.pinned_blobs.contains_key(&blake3_hex)
            && let Some(first_key) = guard.pinned_blobs.keys().next().cloned()
        {
            guard.pinned_blobs.remove(&first_key);
        }
        guard.pinned_blobs.insert(blake3_hex.clone(), (tag, bytes));
        Ok(blake3_hex)
    }

    fn get_pinned_blob(&self, blake3_hex: &str) -> Option<Vec<u8>> {
        self.state
            .read()
            .ok()
            .and_then(|guard| guard.pinned_blobs.get(blake3_hex).map(|(_, bytes)| bytes.clone()))
    }

    fn lookup_cached_action(&self, input_digest: &str, target_triple: &str) -> Option<CachedActionEntry> {
        let guard = self.state.read().ok()?;
        let entry = guard.action_cache.get(&(input_digest.to_owned(), target_triple.to_owned()))?;
        let all_pinned = entry.outputs.iter().all(|out| guard.pinned_blobs.contains_key(&out.blake3_hex));
        if all_pinned { Some(entry.clone()) } else { None }
    }

    fn store_cached_action(&self, input_digest: String, target_triple: String, entry: CachedActionEntry) {
        if let Ok(mut guard) = self.state.write() {
            let key = (input_digest, target_triple);
            if guard.action_cache.len() >= MAX_WORKER_CACHED_ACTIONS
                && !guard.action_cache.contains_key(&key)
                && let Some(first_key) = guard.action_cache.keys().next().cloned()
            {
                guard.action_cache.remove(&first_key);
            }
            guard.action_cache.insert(key, entry);
        }
    }

    fn try_reserve_capacity(&self, requested: Capacity) -> Result<(), RemoteBuildMeshError> {
        let mut guard = self.state.write().map_err(|_| RemoteBuildMeshError::ProtocolError {
            detail: "worker_state_lock_poisoned".to_owned(),
        })?;
        let available = remaining_capacity(self.total_capacity, guard.used_capacity).ok_or_else(|| {
            RemoteBuildMeshError::InsufficientCapacity {
                detail: "capacity accounting underflow".to_owned(),
            }
        })?;
        reserve_capacity(available, requested).map_err(|shortfall| RemoteBuildMeshError::InsufficientCapacity {
            detail: format!("shortfall on {shortfall:?}"),
        })?;
        guard.used_capacity = Capacity {
            cpu_units: guard.used_capacity.cpu_units.saturating_add(requested.cpu_units),
            memory_bytes: guard.used_capacity.memory_bytes.saturating_add(requested.memory_bytes),
            scratch_bytes: guard.used_capacity.scratch_bytes.saturating_add(requested.scratch_bytes),
        };
        Ok(())
    }

    fn sign_receipt(&self, input: ReceiptSignInput<'_>) -> Result<RemoteBuildReceiptV1, RemoteBuildMeshError> {
        let mut receipt = RemoteBuildReceiptV1 {
            schema: REMOTE_BUILD_RECEIPT_V1_SCHEMA.to_owned(),
            action_id: input.action_id.to_owned(),
            input_digest: input.input_digest.to_owned(),
            output_digest: input.output_digest.to_owned(),
            worker_node_id: self.endpoint.id().to_string(),
            target_triple: input.target_triple.to_owned(),
            cache_hit: input.cache_hit,
            duration_ms: input.duration_ms,
            issued_unix_s: input.issued_unix_s,
            signature_hex: String::new(),
        };
        let preimage = receipt_v1_signing_bytes(&receipt).map_err(|err| RemoteBuildMeshError::ReceiptInvalid {
            detail: err.as_str().to_owned(),
        })?;
        let signature = self.signing_key.sign(&preimage);
        receipt.signature_hex = encode_lower_hex(&signature.to_bytes());
        validate_receipt_v1_structure(&receipt).map_err(|err| RemoteBuildMeshError::ReceiptInvalid {
            detail: err.as_str().to_owned(),
        })?;
        Ok(receipt)
    }
}

struct ReceiptSignInput<'a> {
    action_id: &'a str,
    input_digest: &'a str,
    output_digest: &'a str,
    target_triple: &'a str,
    cache_hit: bool,
    duration_ms: u64,
    issued_unix_s: u64,
}

struct CapacityReleaseGuard {
    state: Arc<RwLock<WorkerRuntimeState>>,
    reserved: Capacity,
}

impl Drop for CapacityReleaseGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.write() {
            guard.used_capacity = Capacity {
                cpu_units: guard.used_capacity.cpu_units.saturating_sub(self.reserved.cpu_units),
                memory_bytes: guard.used_capacity.memory_bytes.saturating_sub(self.reserved.memory_bytes),
                scratch_bytes: guard.used_capacity.scratch_bytes.saturating_sub(self.reserved.scratch_bytes),
            };
        }
    }
}

impl ProtocolHandler for RemoteBuildMeshHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(VarInt::from_u32(BUILD_MESH_DENIED_CODE), BUILD_MESH_DENIED_REASON);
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
                            let response = match read_build_frame::<RemoteBuildWireRequest>(
                                &mut recv,
                                MAX_REMOTE_BUILD_FRAME_BYTES,
                            ).await {
                                Ok(req) => handler.handle_wire_request(remote_id, req).await,
                                Err(err) => RemoteBuildWireResponse::Denied {
                                    code: "frame-error".to_owned(),
                                    detail: err.to_string(),
                                },
                            };
                            write_build_frame(&mut send, &response, MAX_REMOTE_BUILD_FRAME_BYTES).await?;
                            send.finish().map_err(|err| RemoteBuildMeshError::Transport {
                                detail: err.to_string(),
                            })?;
                            let _ = send.stopped().await;
                            Ok::<(), RemoteBuildMeshError>(())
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

/// Live Iroh QUIC client for querying, routing, and submitting P2P builds over
/// `/onix/mantle-remote-build/1` with Bao CAS verification over `/onix/store-blobs/1`.
#[derive(Clone)]
pub struct RemoteBuildMeshClient {
    endpoint: Endpoint,
    policy: Arc<StoreMeshPeerPolicy>,
    address_lookup: MemoryLookup,
    rpc_timeout: Duration,
}

impl fmt::Debug for RemoteBuildMeshClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBuildMeshClient")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("rpc_timeout", &self.rpc_timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteBuildMeshClient {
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
        }
    }

    /// Query a worker's live target triples, remaining capacity, and Bao CAS warmth.
    pub async fn query_worker_status(
        &self,
        worker_addr: &EndpointAddr,
    ) -> Result<WorkerLiveStatus, RemoteBuildMeshError> {
        let response = self.exchange(worker_addr, &RemoteBuildWireRequest::QueryStatus).await?;
        match response {
            RemoteBuildWireResponse::Status { status } => {
                if status.worker_node_id != worker_addr.id.to_string() {
                    return Err(RemoteBuildMeshError::ProtocolError {
                        detail: "worker status node id mismatch".to_owned(),
                    });
                }
                if status.warm_blob_digests.len() > MAX_STATUS_ADVERTISED_WARM_BLOBS
                    || status.cached_action_digests.len() > MAX_STATUS_ADVERTISED_CACHED_ACTIONS
                {
                    return Err(RemoteBuildMeshError::ProtocolError {
                        detail: "worker status digest advertisement exceeds bound".to_owned(),
                    });
                }
                Ok(status)
            }
            RemoteBuildWireResponse::Denied { code, detail } => {
                Err(RemoteBuildMeshError::RemoteFailed { code, detail })
            }
            RemoteBuildWireResponse::Completed { .. } => Err(RemoteBuildMeshError::ProtocolError {
                detail: "unexpected Completed response to QueryStatus".to_owned(),
            }),
        }
    }

    /// Query all candidate workers, route deterministically by target triple + live `Capacity`
    /// + Bao CAS warmth via `crunch-remote-core`, and return the selected worker's
    ///   [`EndpointAddr`].
    pub async fn select_worker_for_action(
        &self,
        worker_addrs: &[EndpointAddr],
        route_request: &P2pBuildRouteRequest,
        desired_input_digest: &str,
    ) -> Result<(EndpointAddr, P2pRouteDecision), RemoteBuildMeshError> {
        let mut addr_by_id: BTreeMap<String, EndpointAddr> = BTreeMap::new();
        let mut candidates = Vec::with_capacity(worker_addrs.len());
        for addr in worker_addrs {
            if let Ok(status) = self.query_worker_status(addr).await {
                addr_by_id.insert(status.worker_node_id.clone(), addr.clone());
                candidates.push(status.to_route_candidate(desired_input_digest));
            }
        }
        let decision = select_p2p_build_worker(route_request, &candidates);
        match &decision {
            P2pRouteDecision::Selected { worker_node_id, .. } => {
                let addr = addr_by_id.get(worker_node_id).cloned().ok_or_else(|| {
                    RemoteBuildMeshError::NoCompatibleWorker {
                        reason: format!("selected worker '{worker_node_id}' missing EndpointAddr"),
                    }
                })?;
                Ok((addr, decision))
            }
            P2pRouteDecision::Rejected(denial) => Err(map_route_denial(*denial)),
        }
    }

    /// Submit a validated build action over live Iroh QUIC, verify the returned worker-signed
    /// [`RemoteBuildReceiptV1`], and pull + Bao-verify all output artifacts byte-for-byte.
    pub async fn submit_build_verified(
        &self,
        worker_addr: &EndpointAddr,
        request: RemoteBuildActionRequest,
    ) -> Result<VerifiedRemoteBuildOutcome, RemoteBuildMeshError> {
        request.validate()?;
        let response = self
            .exchange(worker_addr, &RemoteBuildWireRequest::SubmitBuild {
                request: Box::new(request.clone()),
            })
            .await?;
        match response {
            RemoteBuildWireResponse::Denied { code, detail } => {
                if code == "admission-denied" {
                    Err(RemoteBuildMeshError::AdmissionDenied { reason: detail })
                } else if code == "target-mismatch" {
                    Err(RemoteBuildMeshError::TargetMismatch {
                        expected: request.target_triple,
                        actual: detail,
                    })
                } else if code == "insufficient-capacity" {
                    Err(RemoteBuildMeshError::InsufficientCapacity { detail })
                } else {
                    Err(RemoteBuildMeshError::RemoteFailed { code, detail })
                }
            }
            RemoteBuildWireResponse::Status { .. } => Err(RemoteBuildMeshError::ProtocolError {
                detail: "unexpected Status response to SubmitBuild".to_owned(),
            }),
            RemoteBuildWireResponse::Completed {
                outputs,
                receipt,
                worker_addr: returned_worker_addr,
            } => {
                if returned_worker_addr.id != worker_addr.id {
                    return Err(RemoteBuildMeshError::ProtocolError {
                        detail: "completed worker_addr.id does not match dialed worker".to_owned(),
                    });
                }
                verify_remote_build_receipt(
                    &receipt,
                    worker_addr.id,
                    &request.action_id,
                    &request.input_digest,
                    &request.target_triple,
                )?;
                if outputs.is_empty() || outputs.len() > MAX_REMOTE_BUILD_OUTPUTS {
                    return Err(RemoteBuildMeshError::ReceiptInvalid {
                        detail: "completed response output count out of bounds".to_owned(),
                    });
                }
                let mut sorted_refs = outputs;
                sorted_refs.sort_by(|a, b| a.name.cmp(&b.name));
                let mut seen_output_names = BTreeSet::new();
                for blob_ref in &sorted_refs {
                    blob_ref.validate()?;
                    if !seen_output_names.insert(blob_ref.name.as_str()) {
                        return Err(RemoteBuildMeshError::ReceiptInvalid {
                            detail: format!("duplicate output blob name '{}'", blob_ref.name),
                        });
                    }
                }
                let declared_output_digest = compute_outputs_digest(&sorted_refs);
                if declared_output_digest != receipt.output_digest {
                    return Err(RemoteBuildMeshError::DigestMismatch {
                        expected: receipt.output_digest,
                        actual: declared_output_digest,
                    });
                }

                let mut verified_outputs = Vec::with_capacity(sorted_refs.len());
                let mut recomputed_refs = Vec::with_capacity(sorted_refs.len());
                for blob_ref in &sorted_refs {
                    let max_bytes = usize::try_from(blob_ref.size_bytes)
                        .unwrap_or(MAX_REMOTE_BUILD_BLOB_BYTES)
                        .clamp(1, MAX_REMOTE_BUILD_BLOB_BYTES);
                    let bytes = fetch_bao_verified_from_peer(
                        &self.endpoint,
                        &self.policy,
                        &self.address_lookup,
                        &returned_worker_addr,
                        &blob_ref.blake3_hex,
                        max_bytes,
                        self.rpc_timeout,
                    )
                    .await?;
                    if bytes.len() as u64 != blob_ref.size_bytes {
                        return Err(RemoteBuildMeshError::BaoVerificationFailed {
                            detail: format!(
                                "output '{}' byte size {} != declared {}",
                                blob_ref.name,
                                bytes.len(),
                                blob_ref.size_bytes
                            ),
                        });
                    }
                    let actual_hex = blake3_hash_hex(&bytes);
                    if actual_hex != blob_ref.blake3_hex {
                        return Err(RemoteBuildMeshError::DigestMismatch {
                            expected: blob_ref.blake3_hex.clone(),
                            actual: actual_hex,
                        });
                    }
                    recomputed_refs.push(RemoteBuildBlobRef {
                        name: blob_ref.name.clone(),
                        blake3_hex: actual_hex,
                        size_bytes: bytes.len() as u64,
                    });
                    verified_outputs.push((blob_ref.name.clone(), bytes));
                }
                let actual_output_digest = compute_outputs_digest(&recomputed_refs);
                if actual_output_digest != receipt.output_digest {
                    return Err(RemoteBuildMeshError::DigestMismatch {
                        expected: receipt.output_digest,
                        actual: actual_output_digest,
                    });
                }
                Ok(VerifiedRemoteBuildOutcome {
                    receipt,
                    outputs: verified_outputs,
                })
            }
        }
    }

    async fn exchange(
        &self,
        worker_addr: &EndpointAddr,
        wire: &RemoteBuildWireRequest,
    ) -> Result<RemoteBuildWireResponse, RemoteBuildMeshError> {
        self.policy.check_allowed(&worker_addr.id)?;
        self.address_lookup.add_endpoint_info(worker_addr.clone());

        let conn = timeout(self.rpc_timeout, self.endpoint.connect(worker_addr.clone(), REMOTE_BUILD_ALPN))
            .await
            .map_err(|_| RemoteBuildMeshError::Deadline)?
            .map_err(|err| RemoteBuildMeshError::Transport {
                detail: err.to_string(),
            })?;

        let remote_id = conn.remote_id();
        self.policy.check_allowed(&remote_id)?;
        if remote_id != worker_addr.id {
            return Err(RemoteBuildMeshError::PeerNotAllowlisted {
                peer_id: remote_id.to_string(),
            });
        }

        timeout(self.rpc_timeout, async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|err| RemoteBuildMeshError::Transport {
                detail: err.to_string(),
            })?;
            write_build_frame(&mut send, wire, MAX_REMOTE_BUILD_FRAME_BYTES).await?;
            send.finish().map_err(|err| RemoteBuildMeshError::Transport {
                detail: err.to_string(),
            })?;
            read_build_frame::<RemoteBuildWireResponse>(&mut recv, MAX_REMOTE_BUILD_FRAME_BYTES).await
        })
        .await
        .map_err(|_| RemoteBuildMeshError::Deadline)?
    }
}

/// Compute the deterministic BLAKE3 input digest binding `action_id`, `target_triple`,
/// `command_args`, and sorted `inputs`.
#[must_use]
pub fn compute_action_input_digest(
    action_id: &str,
    target_triple: &str,
    command_args: &[String],
    inputs: &[RemoteBuildBlobRef],
) -> String {
    let mut sorted_inputs: Vec<&RemoteBuildBlobRef> = inputs.iter().collect();
    sorted_inputs.sort_by(|a, b| a.name.cmp(&b.name));
    let mut hasher = blake3::Hasher::new();
    hasher.update(INPUT_DIGEST_DOMAIN);
    hash_framed(&mut hasher, action_id.as_bytes());
    hash_framed(&mut hasher, target_triple.as_bytes());
    hasher.update(&u64::try_from(command_args.len()).unwrap_or(u64::MAX).to_be_bytes());
    for arg in command_args {
        hash_framed(&mut hasher, arg.as_bytes());
    }
    hasher.update(&u64::try_from(sorted_inputs.len()).unwrap_or(u64::MAX).to_be_bytes());
    for input in sorted_inputs {
        hash_framed(&mut hasher, input.name.as_bytes());
        hash_framed(&mut hasher, input.blake3_hex.as_bytes());
        hasher.update(&input.size_bytes.to_be_bytes());
    }
    let hex = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(hex.len(), CANONICAL_HEX_32_LEN);
    debug_assert!(is_canonical_blake3_hex(&hex));
    hex
}

/// Compute the deterministic BLAKE3 aggregate digest over sorted output blob references.
#[must_use]
pub fn compute_outputs_digest(outputs: &[RemoteBuildBlobRef]) -> String {
    let mut sorted: Vec<&RemoteBuildBlobRef> = outputs.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut hasher = blake3::Hasher::new();
    hasher.update(OUTPUT_DIGEST_DOMAIN);
    hasher.update(&u64::try_from(sorted.len()).unwrap_or(u64::MAX).to_be_bytes());
    for out in sorted {
        hash_framed(&mut hasher, out.name.as_bytes());
        hash_framed(&mut hasher, out.blake3_hex.as_bytes());
        hasher.update(&out.size_bytes.to_be_bytes());
    }
    let hex = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(hex.len(), CANONICAL_HEX_32_LEN);
    debug_assert!(is_canonical_blake3_hex(&hex));
    hex
}

/// Cryptographically verify a worker-signed [`RemoteBuildReceiptV1`] against `expected_worker`,
/// `expected_action_id`, `expected_input_digest`, and `expected_target_triple`.
pub fn verify_remote_build_receipt(
    receipt: &RemoteBuildReceiptV1,
    expected_worker: EndpointId,
    expected_action_id: &str,
    expected_input_digest: &str,
    expected_target_triple: &str,
) -> Result<(), RemoteBuildMeshError> {
    validate_receipt_v1_structure(receipt).map_err(|err| RemoteBuildMeshError::ReceiptInvalid {
        detail: err.as_str().to_owned(),
    })?;
    if receipt.worker_node_id != expected_worker.to_string() {
        return Err(RemoteBuildMeshError::ReceiptInvalid {
            detail: format!("worker_node_id '{}' != expected '{}'", receipt.worker_node_id, expected_worker),
        });
    }
    if receipt.action_id != expected_action_id {
        return Err(RemoteBuildMeshError::ReceiptInvalid {
            detail: format!("action_id '{}' != expected '{expected_action_id}'", receipt.action_id),
        });
    }
    if receipt.input_digest != expected_input_digest {
        return Err(RemoteBuildMeshError::DigestMismatch {
            expected: expected_input_digest.to_owned(),
            actual: receipt.input_digest.clone(),
        });
    }
    if receipt.target_triple != expected_target_triple {
        return Err(RemoteBuildMeshError::TargetMismatch {
            expected: expected_target_triple.to_owned(),
            actual: receipt.target_triple.clone(),
        });
    }
    let pubkey_bytes =
        parse_blake3_hex(&receipt.worker_node_id).ok_or_else(|| RemoteBuildMeshError::ReceiptInvalid {
            detail: "invalid worker_node_id hex".to_owned(),
        })?;
    let verifying_key =
        VerifyingKey::from_bytes(&pubkey_bytes).map_err(|_| RemoteBuildMeshError::SignatureInvalid {
            detail: "malformed worker Ed25519 public key".to_owned(),
        })?;
    if verifying_key.is_weak() {
        return Err(RemoteBuildMeshError::SignatureInvalid {
            detail: "weak worker Ed25519 public key rejected".to_owned(),
        });
    }
    let sig_bytes =
        parse_lower_hex_64(&receipt.signature_hex).ok_or_else(|| RemoteBuildMeshError::SignatureInvalid {
            detail: "malformed receipt Ed25519 signature hex".to_owned(),
        })?;
    let signature = Signature::from_bytes(&sig_bytes);
    let preimage = receipt_v1_signing_bytes(receipt).map_err(|err| RemoteBuildMeshError::ReceiptInvalid {
        detail: err.as_str().to_owned(),
    })?;
    verifying_key
        .verify_strict(&preimage, &signature)
        .map_err(|_| RemoteBuildMeshError::SignatureInvalid {
            detail: "RemoteBuildReceiptV1 Ed25519 signature verification failed".to_owned(),
        })?;
    debug_assert_eq!(receipt.worker_node_id, expected_worker.to_string());
    debug_assert_eq!(receipt.input_digest, expected_input_digest);
    Ok(())
}

/// Pull a blob over live Iroh QUIC `/onix/store-blobs/1` with Bao chunk-level Merkle verification
/// and exact full-payload BLAKE3 match.
pub async fn fetch_bao_verified_from_peer(
    endpoint: &Endpoint,
    policy: &StoreMeshPeerPolicy,
    address_lookup: &MemoryLookup,
    peer_addr: &EndpointAddr,
    expected_blake3_hex: &str,
    max_bytes: usize,
    rpc_timeout: Duration,
) -> Result<Vec<u8>, RemoteBuildMeshError> {
    let expected_hash = parse_blob_hash_hex(expected_blake3_hex, "expected_blake3_hex")?;
    policy.check_allowed(&peer_addr.id)?;
    address_lookup.add_endpoint_info(peer_addr.clone());

    let conn = timeout(rpc_timeout, endpoint.connect(peer_addr.clone(), STORE_BLOBS_ALPN))
        .await
        .map_err(|_| RemoteBuildMeshError::Deadline)?
        .map_err(|err| RemoteBuildMeshError::Transport {
            detail: err.to_string(),
        })?;

    let remote_id = conn.remote_id();
    policy.check_allowed(&remote_id)?;
    if remote_id != peer_addr.id {
        return Err(RemoteBuildMeshError::PeerNotAllowlisted {
            peer_id: remote_id.to_string(),
        });
    }

    let bytes = timeout(rpc_timeout, fetch_bao_verified_blob(conn, expected_hash, max_bytes))
        .await
        .map_err(|_| RemoteBuildMeshError::Deadline)??;

    let actual_hex = blake3_hash_hex(&bytes);
    if actual_hex != expected_blake3_hex {
        return Err(RemoteBuildMeshError::DigestMismatch {
            expected: expected_blake3_hex.to_owned(),
            actual: actual_hex,
        });
    }
    Ok(bytes)
}

fn map_route_denial(denial: P2pRouteDenial) -> RemoteBuildMeshError {
    match denial {
        P2pRouteDenial::InvalidTargetTriple => RemoteBuildMeshError::InvalidRequest {
            detail: "invalid target_triple".to_owned(),
        },
        P2pRouteDenial::BoundsExceeded => RemoteBuildMeshError::InvalidRequest {
            detail: "worker routing bounds exceeded".to_owned(),
        },
        P2pRouteDenial::NoAvailableWorkers => RemoteBuildMeshError::NoCompatibleWorker {
            reason: "no reachable non-quarantined workers".to_owned(),
        },
        P2pRouteDenial::NoCompatibleTarget => RemoteBuildMeshError::NoCompatibleWorker {
            reason: "no worker matches requested target_triple".to_owned(),
        },
        P2pRouteDenial::InsufficientCapacity => RemoteBuildMeshError::InsufficientCapacity {
            detail: "all target-compatible workers lack sufficient live capacity".to_owned(),
        },
    }
}

fn frame_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn hash_framed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(bytes);
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn parse_lower_hex_64(hex: &str) -> Option<[u8; 64]> {
    if !is_canonical_lower_hex(hex, CANONICAL_HEX_64_LEN) {
        return None;
    }
    let mut out = [0u8; 64];
    let bytes = hex.as_bytes();
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = decode_nibble(bytes[idx * 2])?;
        let lo = decode_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn decode_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

async fn write_build_frame<T: Serialize>(
    send: &mut SendStream,
    message: &T,
    max_frame_bytes: usize,
) -> Result<(), RemoteBuildMeshError> {
    let payload = serde_json::to_vec(message).map_err(|err| RemoteBuildMeshError::ProtocolError {
        detail: err.to_string(),
    })?;
    if payload.len() > max_frame_bytes {
        return Err(RemoteBuildMeshError::FrameTooLarge {
            len: payload.len(),
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| RemoteBuildMeshError::FrameTooLarge {
        len: payload.len(),
        max: max_frame_bytes,
    })?;
    send.write_all(&len_u32.to_be_bytes()).await.map_err(|err| RemoteBuildMeshError::Transport {
        detail: err.to_string(),
    })?;
    send.write_all(&payload).await.map_err(|err| RemoteBuildMeshError::Transport {
        detail: err.to_string(),
    })?;
    Ok(())
}

async fn read_build_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<T, RemoteBuildMeshError> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header).await.map_err(|err| RemoteBuildMeshError::Transport {
        detail: err.to_string(),
    })?;
    let payload_len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| RemoteBuildMeshError::FrameTooLarge {
        len: usize::MAX,
        max: max_frame_bytes,
    })?;
    if payload_len == 0 || payload_len > max_frame_bytes {
        return Err(RemoteBuildMeshError::FrameTooLarge {
            len: payload_len,
            max: max_frame_bytes,
        });
    }
    let mut payload = vec![0u8; payload_len];
    recv.read_exact(&mut payload).await.map_err(|err| RemoteBuildMeshError::Transport {
        detail: err.to_string(),
    })?;
    serde_json::from_slice(&payload).map_err(|err| RemoteBuildMeshError::ProtocolError {
        detail: err.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_endpoint_id(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn weak_ed25519_keys_are_rejected_in_capability_verifier_and_receipt_verification() {
        // Ed25519 identity point (0, 1) encoded as compressed bytes [1, 0, ..., 0] is a valid
        // curve point with small order (is_weak() == true).
        let mut identity_point = [0u8; 32];
        identity_point[0] = 1;
        let weak_key = VerifyingKey::from_bytes(&identity_point).expect("identity point decodes");
        assert!(weak_key.is_weak());

        let worker_id = test_endpoint_id(7);
        let err = SignedCapabilityAdmissionVerifier::new(worker_id, [weak_key])
            .expect_err("weak issuer key must be rejected");
        assert!(matches!(err, RemoteBuildMeshError::SignatureInvalid { .. }));

        let weak_worker_id = EndpointId::from_bytes(&identity_point).expect("endpoint id from identity point");
        let receipt = RemoteBuildReceiptV1 {
            schema: REMOTE_BUILD_RECEIPT_V1_SCHEMA.to_owned(),
            action_id: "weak-key-action".to_owned(),
            input_digest: "a".repeat(64),
            output_digest: "b".repeat(64),
            worker_node_id: weak_worker_id.to_string(),
            target_triple: "x86_64-linux".to_owned(),
            cache_hit: false,
            duration_ms: 1,
            issued_unix_s: 1_700_000_000,
            signature_hex: "0".repeat(128),
        };
        let receipt_err =
            verify_remote_build_receipt(&receipt, weak_worker_id, "weak-key-action", &"a".repeat(64), "x86_64-linux")
                .expect_err("weak worker key in receipt must be rejected");
        assert!(matches!(receipt_err, RemoteBuildMeshError::SignatureInvalid { .. }));
    }

    #[test]
    fn expired_admission_nonces_are_pruned_before_capacity_exhaustion() {
        let issuer = SigningKey::from_bytes(&[11u8; 32]);
        let holder = test_endpoint_id(12);
        let worker = test_endpoint_id(13);
        let verifier = SignedCapabilityAdmissionVerifier::new(worker, [issuer.verifying_key()]).expect("verifier");

        // Pre-populate the replay ledger to full capacity with nonces expiring at t = 1_000.
        {
            let mut nonces = verifier.seen_nonces.lock().expect("lock");
            for i in 0..MAX_ADMISSION_REPLAY_NONCES {
                nonces.insert(format!("{i:064x}"), 1_000);
            }
            assert_eq!(nonces.len(), MAX_ADMISSION_REPLAY_NONCES);
        }

        let input = RemoteBuildBlobRef {
            name: "src.rs".to_owned(),
            blake3_hex: blake3_hash_hex(b"fn a() {}"),
            size_bytes: 9,
        };
        let args = vec!["rustc".to_owned()];
        let input_digest =
            compute_action_input_digest("act-prune", "x86_64-linux", &args, std::slice::from_ref(&input));
        let cap = SignedBuildCapabilityV1::sign(&issuer, BuildCapabilitySpec {
            holder_endpoint_id: holder,
            worker_endpoint_id: worker,
            allowed_targets: vec!["x86_64-linux".to_owned()],
            max_capacity: Capacity {
                cpu_units: 4,
                memory_bytes: 4096,
                scratch_bytes: 4096,
            },
            action_digest_scope: Some(input_digest.clone()),
            not_before_unix_s: 900,
            expires_unix_s: 2_000,
            nonce: [0xee; 32],
        })
        .expect("sign cap");
        let req = RemoteBuildActionRequest {
            action_id: "act-prune".to_owned(),
            input_digest,
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 1,
            requested_memory_bytes: 512,
            requested_scratch_bytes: 512,
            command_args: args,
            inputs: vec![input],
            requester_addr: EndpointAddr::from_parts(holder, Vec::new()),
            admission_token: RemoteBuildAdmissionToken::SignedCapabilityV1 { capability: cap },
        };

        // At t = 1_000, all existing nonces are still unexpired -> fails closed as full.
        let full_err = verifier.verify_admission(holder, &req, 1_000).expect_err("ledger full at t=1000");
        assert_eq!(full_err, "capability-replay-ledger-full");

        // At t = 1_001, all 16,384 expired nonces are pruned -> new valid request succeeds!
        verifier.verify_admission(holder, &req, 1_001).expect("expired nonces pruned");
        assert_eq!(verifier.seen_nonces.lock().expect("lock").len(), 1);

        // Replaying the newly inserted unexpired nonce still fails closed!
        let replay_err = verifier.verify_admission(holder, &req, 1_002).expect_err("replay rejected");
        assert_eq!(replay_err, "capability-nonce-replayed");
    }

    #[test]
    fn duplicate_input_blob_names_fail_closed_in_validation() {
        let holder = test_endpoint_id(21);
        let worker = test_endpoint_id(22);
        let issuer = SigningKey::from_bytes(&[23u8; 32]);
        let dup_inputs = vec![
            RemoteBuildBlobRef {
                name: "lib.rs".to_owned(),
                blake3_hex: blake3_hash_hex(b"first"),
                size_bytes: 5,
            },
            RemoteBuildBlobRef {
                name: "lib.rs".to_owned(),
                blake3_hex: blake3_hash_hex(b"second"),
                size_bytes: 6,
            },
        ];
        let args = vec!["rustc".to_owned()];
        let input_digest = compute_action_input_digest("dup-in", "x86_64-linux", &args, &dup_inputs);
        let cap = SignedBuildCapabilityV1::sign(&issuer, BuildCapabilitySpec {
            holder_endpoint_id: holder,
            worker_endpoint_id: worker,
            allowed_targets: vec!["x86_64-linux".to_owned()],
            max_capacity: Capacity {
                cpu_units: 2,
                memory_bytes: 1024,
                scratch_bytes: 1024,
            },
            action_digest_scope: None,
            not_before_unix_s: 0,
            expires_unix_s: 100,
            nonce: [1u8; 32],
        })
        .expect("cap");
        let req = RemoteBuildActionRequest {
            action_id: "dup-in".to_owned(),
            input_digest,
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 1,
            requested_memory_bytes: 128,
            requested_scratch_bytes: 128,
            command_args: args,
            inputs: dup_inputs,
            requester_addr: EndpointAddr::from_parts(holder, Vec::new()),
            admission_token: RemoteBuildAdmissionToken::SignedCapabilityV1 { capability: cap },
        };
        let err = req.validate().expect_err("duplicate input name must fail closed");
        assert!(matches!(err, RemoteBuildMeshError::InvalidRequest { .. }));
    }

    #[test]
    fn worst_case_worker_live_status_strictly_fits_within_frame_bound() {
        let status = WorkerLiveStatus {
            worker_node_id: "f".repeat(64),
            supported_targets: (0..MAX_WORKER_TARGETS).map(|idx| format!("arch{idx}-vendor-os-abi")).collect(),
            remaining_cpu_units: u32::MAX,
            remaining_memory_bytes: u64::MAX,
            remaining_scratch_bytes: u64::MAX,
            warm_blob_digests: (0..MAX_STATUS_ADVERTISED_WARM_BLOBS).map(|idx| format!("{idx:064x}")).collect(),
            cached_action_digests: (0..MAX_STATUS_ADVERTISED_CACHED_ACTIONS).map(|idx| format!("{idx:064x}")).collect(),
        };
        let encoded = serde_json::to_vec(&RemoteBuildWireResponse::Status { status }).expect("encode status");
        assert!(
            encoded.len() < MAX_REMOTE_BUILD_FRAME_BYTES,
            "worst-case WorkerLiveStatus frame ({} bytes) must fit strictly below MAX_REMOTE_BUILD_FRAME_BYTES ({MAX_REMOTE_BUILD_FRAME_BYTES})",
            encoded.len()
        );
    }
}
