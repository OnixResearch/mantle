//! Root `mantle` Iroh QUIC P2P remote build transport integration.
//!
//! Bridges `mantle-iroh-mesh`'s live `/onix/mantle-remote-build/1` + Bao CAS
//! `/onix/store-blobs/1` transport with Mantle's receiver-side attenuated UCAN
//! admission (`src/remote_build/attenuated_admission.rs`) and `crunch-remote-core`
//! target-triple + live-capacity + Bao-warmth routing.

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use crunch_build::distributed::PoolGoalExecutor;
use crunch_build::distributed::PoolGoalObservation;
use crunch_build::distributed::PreparedPoolGoal;
use crunch_build::distributed::RemoteResourceRequirements;
use crunch_build::distributed::RemoteResourceVector;
use crunch_build::distributed::record_pool_observation;
use crunch_remote_core::p2p_protocol::CANONICAL_HEX_32_LEN;
use crunch_remote_core::p2p_protocol::CANONICAL_HEX_64_LEN;
use crunch_remote_core::p2p_protocol::MAX_WORKER_TARGETS;
use crunch_remote_core::p2p_protocol::P2pBuildRouteRequest;
use crunch_remote_core::p2p_protocol::P2pRouteDecision;
use crunch_remote_core::p2p_protocol::is_canonical_lower_hex;
use crunch_remote_core::p2p_protocol::is_valid_action_id;
use crunch_remote_core::p2p_protocol::is_valid_target_triple;
use crunch_remote_core::resource::Capacity;
use mantle_iroh_mesh::EndpointAddr;
use mantle_iroh_mesh::EndpointId;
use mantle_iroh_mesh::SecretKey;
use mantle_iroh_mesh::TransportAddr;
use mantle_iroh_mesh::UnifiedMeshConfig;
use mantle_iroh_mesh::UnifiedMeshNode;
use mantle_iroh_mesh::remote_build_mesh::MAX_REMOTE_BUILD_ARGS;
use mantle_iroh_mesh::remote_build_mesh::MAX_REMOTE_BUILD_BLOB_BYTES;
use mantle_iroh_mesh::remote_build_mesh::MAX_REMOTE_BUILD_FRAME_BYTES;
use mantle_iroh_mesh::remote_build_mesh::MAX_REMOTE_BUILD_INPUTS;
use mantle_iroh_mesh::remote_build_mesh::MAX_REMOTE_BUILD_OUTPUTS;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildActionRequest;
#[cfg(all(test, target_os = "linux"))]
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionHook;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionToken;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildBlobRef;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildMeshError;
use mantle_iroh_mesh::remote_build_mesh::VerifiedRemoteBuildOutcome;
use mantle_iroh_mesh::remote_build_mesh::compute_action_input_digest;
use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;
use mantle_iroh_mesh::store_mesh::parse_canonical_endpoint_id;
use snix_build::buildservice::BuildResult;

use super::ConcreteBuildRequest;
use super::RemoteConcreteBuildPayload;
#[cfg(all(test, target_os = "linux"))]
use super::attenuated_admission::ATTENUATED_GRANT_DENIED;
use super::attenuated_admission::AttenuatedGrantPresentation;
#[cfg(all(test, target_os = "linux"))]
use super::attenuated_admission::AttenuationAdmission;
#[cfg(all(test, target_os = "linux"))]
use super::attenuated_admission::admit_presented_grant;
#[cfg(test)]
use crate::errors::RunError;
#[cfg(all(test, target_os = "linux"))]
use crate::nix_gateway::authority::GatewayVerifier;

const MAX_UCAN_PRESENTATION_JSON_BYTES: usize = 64 * 1024;
const MAX_UCAN_REQUEST_JSON_BYTES: usize = 128 * 1024;

/// Maximum byte length of an `iroh://<64-hex>[?addr=<ip:port>...]` worker URI.
pub const MAX_P2P_ENDPOINT_URI_BYTES: usize = 1_024;
/// Maximum direct socket addresses carried in one P2P worker URI or `EndpointAddr`.
pub const MAX_P2P_ENDPOINT_ADDRS: usize = 16;
/// Minimum per-RPC timeout accepted by a P2P pool endpoint (seconds).
pub const MIN_P2P_POOL_RPC_TIMEOUT_SECS: u64 = 1;
/// Maximum per-RPC timeout accepted by a P2P pool endpoint (seconds; matches `StoreMeshConfig`).
pub const MAX_P2P_POOL_RPC_TIMEOUT_SECS: u64 = 300;
/// Maximum framed control message size for P2P pool dispatch (256 KiB).
pub const MAX_P2P_FRAME_BYTES: usize = MAX_REMOTE_BUILD_FRAME_BYTES;
/// Maximum single input/output blob payload size for P2P pool dispatch (64 MiB).
pub const MAX_P2P_PAYLOAD_BYTES: usize = MAX_REMOTE_BUILD_BLOB_BYTES;
/// Maximum JSON bytes read from a caller-owned FD for a P2P admission token.
pub const MAX_P2P_ADMISSION_TOKEN_JSON_BYTES: usize = MAX_P2P_FRAME_BYTES;

const P2P_IROH_URI_PREFIX: &str = "iroh://";
/// Canonical 24-byte Nix NAR header prefix (`length=13` u64 LE + `"nix-archive-1"` + 3 zero pad
/// bytes).
const NAR_HEADER_PREFIX: &[u8; 24] = b"\x0d\x00\x00\x00\x00\x00\x00\x00nix-archive-1\x00\x00\x00";

/// Encode a holder-signed [`AttenuatedGrantPresentation`] and its bound
/// [`ConcreteBuildRequest`] into a wire [`RemoteBuildAdmissionToken::AttenuatedUcan`].
#[cfg(test)]
pub fn encode_ucan_admission_token(
    presentation: &AttenuatedGrantPresentation,
    request: &ConcreteBuildRequest,
) -> Result<RemoteBuildAdmissionToken, RunError> {
    let presentation_json = serde_json::to_vec(presentation)
        .map_err(|err| RunError::Internal(format!("remote-p2p:encode-ucan-presentation:{err}")))?;
    if presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES {
        return Err(RunError::Internal("remote-p2p:ucan-presentation-oversized".to_owned()));
    }
    let request_json = serde_json::to_vec(request)
        .map_err(|err| RunError::Internal(format!("remote-p2p:encode-ucan-request:{err}")))?;
    if request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES {
        return Err(RunError::Internal("remote-p2p:ucan-request-oversized".to_owned()));
    }
    debug_assert!(!presentation_json.is_empty());
    debug_assert!(!request_json.is_empty());
    Ok(RemoteBuildAdmissionToken::AttenuatedUcan {
        presentation_json,
        request_json,
    })
}

/// Production receiver-side [`RemoteBuildAdmissionHook`] enforcing holder-attenuated
/// UCAN capability grants over `/onix/mantle-remote-build/1` using
/// [`admit_presented_grant`].
///
/// Fail-closed invariants:
/// - Rejects any non-UCAN token, oversized JSON, malformed presentation, or absent operator
///   authority with the constant string [`ATTENUATED_GRANT_DENIED`].
/// - Verifies that the signed [`ConcreteBuildRequest`] is bound to the exact `action_id`,
///   `input_digest`, and `target_triple` of the wire build request before invoking
///   `admit_presented_grant` (preventing confused-deputy substitution).
/// - Never leaks caveat, path, job, or denial-reason details across the wire.
#[cfg(all(test, target_os = "linux"))]
pub struct AttenuatedUcanAdmissionHook {
    verifier: Option<Arc<GatewayVerifier>>,
    endpoint_id: String,
    project_scope: String,
}

#[cfg(all(test, target_os = "linux"))]
impl std::fmt::Debug for AttenuatedUcanAdmissionHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttenuatedUcanAdmissionHook")
            .field("endpoint_id", &self.endpoint_id)
            .field("project_scope", &self.project_scope)
            .field("has_verifier", &self.verifier.is_some())
            .finish()
    }
}

#[cfg(all(test, target_os = "linux"))]
impl AttenuatedUcanAdmissionHook {
    /// Construct an attenuated UCAN admission hook for one P2P worker endpoint.
    ///
    /// Passing `verifier = None` explicitly fails closed on every presented grant.
    #[must_use]
    pub fn new(verifier: Option<Arc<GatewayVerifier>>, endpoint_id: String, project_scope: String) -> Self {
        debug_assert!(!endpoint_id.is_empty());
        debug_assert!(!project_scope.is_empty());
        Self {
            verifier,
            endpoint_id,
            project_scope,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
impl RemoteBuildAdmissionHook for AttenuatedUcanAdmissionHook {
    fn verify_admission(
        &self,
        _caller_endpoint_id: EndpointId,
        request: &RemoteBuildActionRequest,
        now_unix_s: u64,
    ) -> Result<(), String> {
        let denied = || ATTENUATED_GRANT_DENIED.to_owned();
        let RemoteBuildAdmissionToken::AttenuatedUcan {
            presentation_json,
            request_json,
        } = &request.admission_token
        else {
            return Err(denied());
        };
        if presentation_json.is_empty()
            || presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES
            || request_json.is_empty()
            || request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES
        {
            return Err(denied());
        }

        let presentation: AttenuatedGrantPresentation =
            serde_json::from_slice(presentation_json).map_err(|_| denied())?;
        let concrete: ConcreteBuildRequest = serde_json::from_slice(request_json).map_err(|_| denied())?;

        // Bind the UCAN-signed ConcreteBuildRequest strictly to this wire build action.
        if concrete.request_id != request.action_id {
            return Err(denied());
        }
        let RemoteConcreteBuildPayload::Action { action_id, spec_json } = &concrete.payload else {
            return Err(denied());
        };
        if action_id != &request.action_id {
            return Err(denied());
        }
        let spec: serde_json::Value = serde_json::from_str(spec_json).map_err(|_| denied())?;
        let bound_input = spec.get("input_digest").and_then(serde_json::Value::as_str);
        let bound_target = spec.get("target_triple").and_then(serde_json::Value::as_str);
        if bound_input != Some(request.input_digest.as_str()) || bound_target != Some(request.target_triple.as_str()) {
            return Err(denied());
        }
        // Fail-closed binding of wire capacity reservation against the UCAN-signed resource requirements.
        let Some(ref requirements) = concrete.resource_requirements else {
            return Err(denied());
        };
        if request.requested_cpu_units != requirements.quantities.cpu_units
            || request.requested_memory_bytes != requirements.quantities.memory_bytes
            || request.requested_scratch_bytes != requirements.quantities.scratch_bytes
        {
            return Err(denied());
        }

        let admission = AttenuationAdmission {
            verifier: self.verifier.as_deref(),
            endpoint_id: &self.endpoint_id,
            project_scope: &self.project_scope,
        };
        let _chain = admit_presented_grant(&admission, &presentation, &concrete, now_unix_s).map_err(|_| denied())?;
        debug_assert_eq!(concrete.request_id, request.action_id);
        Ok(())
    }
}

/// High-level coordinator helper that routes a P2P build action across live
/// [`UnifiedMeshNode`] workers by target triple (`x86_64-linux`, `aarch64-linux`,
/// `aarch64-darwin`), live `Capacity`, and Bao CAS warmth, then verifies the
/// returned `RemoteBuildReceiptV1` and Bao-verified output artifacts byte-for-byte.
pub async fn dispatch_p2p_routed_build(
    coordinator: &UnifiedMeshNode,
    worker_addrs: &[EndpointAddr],
    route_request: &P2pBuildRouteRequest,
    build_request: RemoteBuildActionRequest,
) -> Result<(P2pRouteDecision, VerifiedRemoteBuildOutcome), RemoteBuildMeshError> {
    let client = coordinator.remote_build_client();
    let (selected_addr, decision) =
        client.select_worker_for_action(worker_addrs, route_request, &build_request.input_digest).await?;
    let outcome = client.submit_build_verified(&selected_addr, build_request).await?;
    debug_assert_eq!(outcome.receipt.worker_node_id, selected_addr.id.to_string());
    Ok((decision, outcome))
}

/// Parse an `iroh://<64-hex-endpoint-id>[?addr=<ip:port>(&addr=<ip:port>)*]` worker URI
/// into a validated [`EndpointAddr`], failing closed on malformed IDs, unknown query keys,
/// duplicate or invalid socket addresses, fragments, or control characters.
pub fn parse_p2p_worker_endpoint_uri(uri: &str) -> Result<EndpointAddr, String> {
    if uri.is_empty()
        || uri.len() > MAX_P2P_ENDPOINT_URI_BYTES
        || uri.bytes().any(|b| !b.is_ascii_graphic() || b == b'@' || b == b'#')
    {
        return Err("remote-p2p:endpoint-uri-invalid".to_owned());
    }
    let Some(rest) = uri.strip_prefix(P2P_IROH_URI_PREFIX) else {
        return Err("remote-p2p:endpoint-uri-scheme-invalid".to_owned());
    };
    let (id_part, query_part) = match rest.split_once('?') {
        Some((id, query)) => (id, Some(query)),
        None => (rest, None),
    };
    let endpoint_id = parse_canonical_endpoint_id(id_part).map_err(|_| "remote-p2p:endpoint-id-invalid".to_owned())?;
    let mut addrs = Vec::new();
    let mut seen_sockets = BTreeSet::new();
    if let Some(query) = query_part {
        if query.is_empty() || query.contains('?') {
            return Err("remote-p2p:endpoint-query-invalid".to_owned());
        }
        for pair in query.split('&') {
            let Some(raw_addr) = pair.strip_prefix("addr=") else {
                return Err("remote-p2p:endpoint-query-key-invalid".to_owned());
            };
            if raw_addr.is_empty() {
                return Err("remote-p2p:endpoint-addr-empty".to_owned());
            }
            let parsed = SocketAddr::from_str(raw_addr).map_err(|_| "remote-p2p:endpoint-addr-invalid".to_owned())?;
            if parsed.port() == 0 || parsed.ip().is_unspecified() {
                return Err("remote-p2p:endpoint-addr-unspecified-or-zero-port".to_owned());
            }
            if !seen_sockets.insert(parsed) {
                return Err("remote-p2p:endpoint-addr-duplicate".to_owned());
            }
            if addrs.len() >= MAX_P2P_ENDPOINT_ADDRS {
                return Err("remote-p2p:endpoint-addr-limit-exceeded".to_owned());
            }
            addrs.push(TransportAddr::Ip(parsed));
        }
    }
    let addr = EndpointAddr::from_parts(endpoint_id, addrs);
    debug_assert_eq!(addr.id, endpoint_id);
    debug_assert_eq!(id_part.len(), CANONICAL_HEX_32_LEN);
    Ok(addr)
}

/// Fail-closed structural validation of a worker [`EndpointAddr`].
pub fn validate_p2p_worker_addr(addr: &EndpointAddr, require_direct_addr: bool) -> Result<(), String> {
    let id_str = addr.id.to_string();
    if !is_canonical_lower_hex(&id_str, CANONICAL_HEX_32_LEN) {
        return Err("remote-p2p:worker-endpoint-id-invalid".to_owned());
    }
    if addr.addrs.len() > MAX_P2P_ENDPOINT_ADDRS {
        return Err("remote-p2p:worker-endpoint-addr-limit-exceeded".to_owned());
    }
    if require_direct_addr && !addr.addrs.iter().any(|candidate| matches!(candidate, TransportAddr::Ip(_))) {
        return Err("remote-p2p:worker-endpoint-direct-addr-required".to_owned());
    }
    debug_assert_eq!(id_str.len(), CANONICAL_HEX_32_LEN);
    Ok(())
}

/// Fail-closed structural validation of a [`RemoteBuildAdmissionToken`] before sending on
/// `/onix/mantle-remote-build/1` (never substitutes for worker-side cryptographic verification).
pub fn validate_p2p_admission_token_structure(
    token: &RemoteBuildAdmissionToken,
    expected_action_id: &str,
    expected_target_triple: &str,
    expected_worker_id: EndpointId,
) -> Result<(), String> {
    match token {
        RemoteBuildAdmissionToken::AttenuatedUcan {
            presentation_json,
            request_json,
        } => {
            if presentation_json.is_empty()
                || presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES
                || request_json.is_empty()
                || request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES
            {
                return Err("remote-p2p:ucan-token-bounds-invalid".to_owned());
            }
            let presentation: AttenuatedGrantPresentation = serde_json::from_slice(presentation_json)
                .map_err(|_| "remote-p2p:ucan-presentation-malformed".to_owned())?;
            if presentation.compact_token.is_empty() || presentation.holder_signature.is_empty() {
                return Err("remote-p2p:ucan-presentation-incomplete".to_owned());
            }
            let concrete: ConcreteBuildRequest =
                serde_json::from_slice(request_json).map_err(|_| "remote-p2p:ucan-request-malformed".to_owned())?;
            if concrete.request_id != expected_action_id {
                return Err("remote-p2p:ucan-request-action-mismatch".to_owned());
            }
            if concrete.resource_requirements.is_none() {
                return Err("remote-p2p:ucan-resource-requirements-missing".to_owned());
            }
            let RemoteConcreteBuildPayload::Action { action_id, spec_json } = &concrete.payload else {
                return Err("remote-p2p:ucan-payload-kind-invalid".to_owned());
            };
            if action_id != expected_action_id {
                return Err("remote-p2p:ucan-payload-action-mismatch".to_owned());
            }
            let spec: serde_json::Value =
                serde_json::from_str(spec_json).map_err(|_| "remote-p2p:ucan-spec-malformed".to_owned())?;
            let bound_target = spec.get("target_triple").and_then(serde_json::Value::as_str);
            if bound_target != Some(expected_target_triple) {
                return Err("remote-p2p:ucan-target-triple-mismatch".to_owned());
            }
            Ok(())
        }
        RemoteBuildAdmissionToken::SignedCapabilityV1 { capability } => {
            if !is_canonical_lower_hex(&capability.issuer_pubkey_hex, CANONICAL_HEX_32_LEN)
                || !is_canonical_lower_hex(&capability.holder_endpoint_id, CANONICAL_HEX_32_LEN)
                || !is_canonical_lower_hex(&capability.worker_endpoint_id, CANONICAL_HEX_32_LEN)
                || !is_canonical_lower_hex(&capability.nonce_hex, CANONICAL_HEX_32_LEN)
                || !is_canonical_lower_hex(&capability.signature_hex, CANONICAL_HEX_64_LEN)
            {
                return Err("remote-p2p:signed-capability-hex-invalid".to_owned());
            }
            if capability.worker_endpoint_id != expected_worker_id.to_string() {
                return Err("remote-p2p:signed-capability-worker-mismatch".to_owned());
            }
            if capability.allowed_targets.is_empty()
                || capability.allowed_targets.len() > MAX_WORKER_TARGETS
                || !capability.allowed_targets.iter().all(|target| is_valid_target_triple(target))
            {
                return Err("remote-p2p:signed-capability-targets-invalid".to_owned());
            }
            if !capability.allowed_targets.iter().any(|target| target == expected_target_triple) {
                return Err("remote-p2p:signed-capability-target-not-allowed".to_owned());
            }
            if capability.not_before_unix_s > capability.expires_unix_s {
                return Err("remote-p2p:signed-capability-time-bounds-invalid".to_owned());
            }
            Ok(())
        }
    }
}

/// Fail-closed structural validation of a static [`RemoteBuildAdmissionToken`] loaded before
/// per-goal action IDs exist (e.g., from a caller-owned `--builder-ticket-fd`).
pub fn validate_static_p2p_admission_token(
    token: &RemoteBuildAdmissionToken,
    expected_target_triple: &str,
    expected_worker_id: EndpointId,
) -> Result<(), String> {
    match token {
        RemoteBuildAdmissionToken::AttenuatedUcan {
            presentation_json,
            request_json,
        } => {
            if presentation_json.is_empty()
                || presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES
                || request_json.is_empty()
                || request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES
            {
                return Err("remote-p2p:ucan-token-bounds-invalid".to_owned());
            }
            let presentation: AttenuatedGrantPresentation = serde_json::from_slice(presentation_json)
                .map_err(|_| "remote-p2p:ucan-presentation-malformed".to_owned())?;
            if presentation.compact_token.is_empty() || presentation.holder_signature.is_empty() {
                return Err("remote-p2p:ucan-presentation-incomplete".to_owned());
            }
            let concrete: ConcreteBuildRequest =
                serde_json::from_slice(request_json).map_err(|_| "remote-p2p:ucan-request-malformed".to_owned())?;
            if concrete.request_id.is_empty() || concrete.resource_requirements.is_none() {
                return Err("remote-p2p:ucan-request-incomplete".to_owned());
            }
            Ok(())
        }
        RemoteBuildAdmissionToken::SignedCapabilityV1 { .. } => {
            validate_p2p_admission_token_structure(token, "", expected_target_triple, expected_worker_id)
        }
    }
}

/// Read a JSON-encoded [`RemoteBuildAdmissionToken`] from a caller-owned file descriptor
/// without `unsafe`, enforcing non-standard FD bounds, non-TTY check, bounded byte limits,
/// and fail-closed JSON deserialization.
pub fn read_p2p_admission_token_from_owned_fd(fd: i32) -> Result<RemoteBuildAdmissionToken, String> {
    if fd <= 2 {
        return Err("remote-p2p:admission-fd-reserved".to_owned());
    }
    #[cfg(target_os = "linux")]
    let fd_path = format!("/proc/self/fd/{fd}");
    #[cfg(all(unix, not(target_os = "linux")))]
    let fd_path = format!("/dev/fd/{fd}");
    #[cfg(not(unix))]
    {
        return Err("remote-p2p:admission-fd-unsupported".to_owned());
    }
    #[cfg(unix)]
    {
        use std::io::IsTerminal as _;
        use std::io::Read as _;
        let file =
            std::fs::File::open(Path::new(&fd_path)).map_err(|_| "remote-p2p:admission-fd-unreadable".to_owned())?;
        if file.is_terminal() {
            return Err("remote-p2p:admission-fd-terminal-forbidden".to_owned());
        }
        let max_bytes = MAX_P2P_ADMISSION_TOKEN_JSON_BYTES as u64;
        let mut raw = zeroize::Zeroizing::new(Vec::new());
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|_| "remote-p2p:admission-fd-read-failed".to_owned())?;
        if raw.is_empty() {
            return Err("remote-p2p:admission-token-empty".to_owned());
        }
        if raw.len() > MAX_P2P_ADMISSION_TOKEN_JSON_BYTES {
            return Err("remote-p2p:admission-token-oversized".to_owned());
        }
        let token: RemoteBuildAdmissionToken =
            serde_json::from_slice(&raw).map_err(|_| "remote-p2p:admission-token-malformed".to_owned())?;
        Ok(token)
    }
}

/// Action-bound context passed to a [`P2pAdmissionTokenProvider`] for minting or selecting a
/// fail-closed wire [`RemoteBuildAdmissionToken`].
pub struct P2pAdmissionTokenContext<'a> {
    pub worker_endpoint_id: EndpointId,
    pub holder_endpoint_id: EndpointId,
    pub concrete_request: &'a ConcreteBuildRequest,
}

/// Fail-closed supplier of wire [`RemoteBuildAdmissionToken`] credentials for each dispatched
/// P2P pool goal.
pub trait P2pAdmissionTokenProvider: Send + Sync {
    fn issue_admission_token(&self, ctx: &P2pAdmissionTokenContext<'_>) -> Result<RemoteBuildAdmissionToken, String>;
}

/// Static admission-token provider backed by one pre-validated token (for example, loaded from
/// a caller-owned `--builder-ticket-fd`).
#[derive(Clone, Debug)]
pub struct StaticP2pAdmissionTokenProvider {
    token: RemoteBuildAdmissionToken,
}

impl StaticP2pAdmissionTokenProvider {
    pub fn new(
        token: RemoteBuildAdmissionToken,
        expected_target_triple: &str,
        expected_worker_id: EndpointId,
    ) -> Result<Self, String> {
        validate_static_p2p_admission_token(&token, expected_target_triple, expected_worker_id)?;
        Ok(Self { token })
    }
}

impl P2pAdmissionTokenProvider for StaticP2pAdmissionTokenProvider {
    fn issue_admission_token(&self, ctx: &P2pAdmissionTokenContext<'_>) -> Result<RemoteBuildAdmissionToken, String> {
        if ctx.concrete_request.request_id.is_empty() {
            return Err("remote-p2p:admission-context-request-id-empty".to_owned());
        }
        if !is_canonical_lower_hex(&ctx.holder_endpoint_id.to_string(), CANONICAL_HEX_32_LEN) {
            return Err("remote-p2p:admission-context-holder-id-invalid".to_owned());
        }
        if let RemoteBuildAdmissionToken::SignedCapabilityV1 { capability } = &self.token
            && capability.worker_endpoint_id != ctx.worker_endpoint_id.to_string()
        {
            return Err("remote-p2p:signed-capability-worker-mismatch".to_owned());
        }
        Ok(self.token.clone())
    }
}

/// How a P2P pool endpoint acquires its live Iroh 1.5.0 [`UnifiedMeshNode`].
#[derive(Clone)]
pub enum P2pPoolMeshBinding {
    /// Reuse a caller-managed live [`UnifiedMeshNode`]; its allowlist must admit the worker.
    #[cfg(test)]
    ExistingNode(Arc<UnifiedMeshNode>),
    /// Bind an ephemeral client [`UnifiedMeshNode`] on an owned multi-thread Tokio runtime
    /// whose `Drop` shuts down in the background without panicking inside async contexts.
    BindEphemeral {
        secret_key: Option<Box<SecretKey>>,
        store_config: Box<StoreMeshConfig>,
    },
}

impl std::fmt::Debug for P2pPoolMeshBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(test)]
            Self::ExistingNode(node) => formatter
                .debug_struct("ExistingNode")
                .field("endpoint_id", &node.endpoint_id().to_string())
                .finish(),
            Self::BindEphemeral {
                secret_key,
                store_config,
            } => formatter
                .debug_struct("BindEphemeral")
                .field("has_secret_key", &secret_key.is_some())
                .field("bind_loopback_only", &store_config.bind_loopback_only)
                .field("relay_enabled", &store_config.relay_enabled)
                .finish(),
        }
    }
}

/// Owns a live [`UnifiedMeshNode`] and, when ephemerally bound, its dedicated multi-thread
/// Tokio runtime.
///
/// Safe to construct and drop both inside and outside active Tokio async contexts: `Drop`
/// releases the Iroh node first and then calls `Runtime::shutdown_background()` so dropping
/// inside an async worker thread never panics.
pub struct P2pMeshHandle {
    node: Option<Arc<UnifiedMeshNode>>,
    owned_runtime: Option<Arc<tokio::runtime::Runtime>>,
}

impl std::fmt::Debug for P2pMeshHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("P2pMeshHandle")
            .field("endpoint_id", &self.node.as_ref().map(|node| node.endpoint_id().to_string()))
            .field("owns_runtime", &self.owned_runtime.is_some())
            .finish()
    }
}

impl Drop for P2pMeshHandle {
    fn drop(&mut self) {
        // Drop the UnifiedMeshNode while the owned multi-thread Tokio runtime is still live,
        // then shut down the runtime in the background so dropping inside an async context
        // never triggers Tokio's blocking-runtime-drop panic.
        drop(self.node.take());
        if let Some(runtime_arc) = self.owned_runtime.take()
            && let Ok(runtime) = Arc::try_unwrap(runtime_arc)
        {
            runtime.shutdown_background();
        }
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl P2pMeshHandle {
    /// Wrap a caller-owned live [`UnifiedMeshNode`] without creating a new Tokio runtime.
    #[cfg(test)]
    #[must_use]
    pub fn from_existing(node: Arc<UnifiedMeshNode>) -> Self {
        Self {
            node: Some(node),
            owned_runtime: None,
        }
    }

    /// Bind an ephemeral [`UnifiedMeshNode`] on an owned multi-thread Tokio runtime.
    ///
    /// Safe to call from both synchronous code and inside an active Tokio runtime without
    /// nested `block_on` or runtime-drop panics.
    pub fn bind_ephemeral(
        secret_key: SecretKey,
        config: UnifiedMeshConfig,
        policy: StoreMeshPeerPolicy,
        bind_timeout: Duration,
    ) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| format!("remote-p2p:mesh-runtime-create:{err}"))?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let bind_handle = rt.spawn(async move {
            let bound = UnifiedMeshNode::bind_with_secret_key(secret_key, config, policy).await;
            if let Err(err) = tx.send(bound) {
                tracing::debug!("p2p mesh bind receiver dropped before bind completed: {err}");
            }
        });
        let effective_timeout = bind_timeout.clamp(Duration::from_secs(1), Duration::from_secs(30));
        let bound = match rx.recv_timeout(effective_timeout) {
            Ok(Ok(node)) => node,
            Ok(Err(err)) => {
                bind_handle.abort();
                rt.shutdown_background();
                return Err(format!("remote-p2p:mesh-bind-failed:{err}"));
            }
            Err(_) => {
                bind_handle.abort();
                rt.shutdown_background();
                return Err("remote-p2p:mesh-bind-timeout".to_owned());
            }
        };
        Ok(Self {
            node: Some(Arc::new(bound)),
            owned_runtime: Some(Arc::new(rt)),
        })
    }

    /// Borrow the live [`UnifiedMeshNode`].
    pub fn node(&self) -> Result<&Arc<UnifiedMeshNode>, String> {
        self.node.as_ref().ok_or_else(|| "remote-p2p:mesh-node-closed".to_owned())
    }

    /// Run an async Iroh mesh operation on the runtime that owns the [`UnifiedMeshNode`].
    async fn run_on_mesh<T, F, Fut>(&self, work: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(Arc<UnifiedMeshNode>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
    {
        let node = Arc::clone(self.node()?);
        let Some(runtime) = self.owned_runtime.as_ref() else {
            return work(node).await;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = runtime.spawn(async move {
            let result = work(node).await;
            if tx.send(result).is_err() {
                tracing::debug!("p2p mesh caller dropped before operation result arrived");
            }
        });
        let mut guard = AbortOnDrop(Some(handle));
        let outcome = rx.await.map_err(|_| "remote-p2p:mesh-task-cancelled".to_owned())?;
        guard.disarm();
        outcome
    }
}

/// Fail-closed configuration for one `RemoteTransportMode::P2p` pool endpoint.
#[derive(Clone)]
pub struct P2pPoolEndpointConfig {
    pub worker_addr: EndpointAddr,
    pub target_triple: String,
    pub store_prefix: String,
    pub trusted_output_keys: Vec<String>,
    pub rpc_timeout: Duration,
    pub max_frame_bytes: usize,
    pub max_payload_bytes: usize,
    pub admission_provider: Arc<dyn P2pAdmissionTokenProvider>,
    pub mesh_binding: P2pPoolMeshBinding,
}

impl std::fmt::Debug for P2pPoolEndpointConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("P2pPoolEndpointConfig")
            .field("worker_id", &self.worker_addr.id.to_string())
            .field("target_triple", &self.target_triple)
            .field("rpc_timeout", &self.rpc_timeout)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("max_payload_bytes", &self.max_payload_bytes)
            .field("mesh_binding", &self.mesh_binding)
            .finish_non_exhaustive()
    }
}

impl P2pPoolEndpointConfig {
    /// Fail-closed validation of worker endpoint ID/addresses, target triple, timeouts,
    /// bounded frame/payload limits, and allowlist coherence.
    pub fn validate(&self) -> Result<(), String> {
        let is_direct_addr_required = match &self.mesh_binding {
            P2pPoolMeshBinding::BindEphemeral { store_config, .. } => {
                store_config.validate().map_err(|err| format!("remote-p2p:store-mesh-config-invalid:{err}"))?;
                !store_config.relay_enabled
            }
            #[cfg(test)]
            P2pPoolMeshBinding::ExistingNode(node) => {
                if !node.policy().is_allowed(&self.worker_addr.id) {
                    return Err("remote-p2p:worker-not-allowlisted".to_owned());
                }
                false
            }
        };
        validate_p2p_worker_addr(&self.worker_addr, is_direct_addr_required)?;
        if !is_valid_target_triple(&self.target_triple) {
            return Err("remote-p2p:target-triple-invalid".to_owned());
        }
        if self.store_prefix.is_empty() || !self.store_prefix.starts_with('/') {
            return Err("remote-p2p:store-prefix-invalid".to_owned());
        }
        if self.rpc_timeout < Duration::from_secs(MIN_P2P_POOL_RPC_TIMEOUT_SECS)
            || self.rpc_timeout > Duration::from_secs(MAX_P2P_POOL_RPC_TIMEOUT_SECS)
        {
            return Err("remote-p2p:rpc-timeout-out-of-bounds".to_owned());
        }
        if self.max_frame_bytes == 0 || self.max_frame_bytes > MAX_P2P_FRAME_BYTES {
            return Err("remote-p2p:max-frame-bytes-out-of-bounds".to_owned());
        }
        if self.max_payload_bytes == 0 || self.max_payload_bytes > MAX_P2P_PAYLOAD_BYTES {
            return Err("remote-p2p:max-payload-bytes-out-of-bounds".to_owned());
        }
        debug_assert!(is_valid_target_triple(&self.target_triple));
        debug_assert!(self.max_frame_bytes <= MAX_P2P_FRAME_BYTES);
        Ok(())
    }
}

/// Runtime inputs for one live P2P pool endpoint executor.
#[derive(Clone)]
pub struct P2pPoolEndpointDispatch {
    pub endpoint_name: String,
    pub worker_generation: u64,
    pub worker_concurrency: u32,
    pub config: P2pPoolEndpointConfig,
    pub mesh: Arc<P2pMeshHandle>,
    pub transfer: crunch_store::OwnedTransferObjectStore,
    pub observations: Option<Arc<Mutex<Vec<PoolGoalObservation>>>>,
}

/// Live Iroh 1.5.0 QUIC [`PoolGoalExecutor`] for `RemoteTransportMode::P2p` endpoints.
pub struct P2pPoolGoalExecutor {
    dispatch: P2pPoolEndpointDispatch,
    concurrency: Arc<tokio::sync::Semaphore>,
}

impl std::fmt::Debug for P2pPoolGoalExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("P2pPoolGoalExecutor")
            .field("endpoint_name", &self.dispatch.endpoint_name)
            .field("worker_id", &self.dispatch.config.worker_addr.id.to_string())
            .field("target_triple", &self.dispatch.config.target_triple)
            .finish_non_exhaustive()
    }
}

impl P2pPoolGoalExecutor {
    pub fn new(dispatch: P2pPoolEndpointDispatch) -> Result<Self, String> {
        dispatch.config.validate()?;
        if dispatch.endpoint_name.is_empty() {
            return Err("remote-p2p:endpoint-name-empty".to_owned());
        }
        if dispatch.worker_concurrency == 0 {
            return Err("remote-p2p:worker-concurrency-zero".to_owned());
        }
        let permits = usize::try_from(dispatch.worker_concurrency).unwrap_or(tokio::sync::Semaphore::MAX_PERMITS);
        Ok(Self {
            dispatch,
            concurrency: Arc::new(tokio::sync::Semaphore::new(permits)),
        })
    }

    async fn execute_inner(&self, goal: PreparedPoolGoal) -> io::Result<BuildResult> {
        let _permit =
            self.concurrency.acquire().await.map_err(|_| p2p_pool_io_error("concurrency-semaphore-closed"))?;
        let prepared = self.prepare_p2p_goal(&goal)?;
        let input_blobs = self.collect_bounded_input_blobs(&goal, &prepared.input_refs).await?;
        let published = self.publish_p2p_inputs(input_blobs).await?;
        let (build_request, route_request) = self.build_p2p_action_request(&goal, &prepared, published)?;
        let outcome = self.dispatch_p2p_action(route_request, build_request).await?;
        let imported =
            self.ingest_verified_p2p_outputs(&prepared.derivation, &prepared.expected_outputs, &outcome).await?;
        let outputs = super::pool_goal_executor::match_pool_outputs(
            &goal.request.outputs,
            &imported,
            &prepared.derivation,
            &self.dispatch.config.store_prefix,
        )?;
        self.record_p2p_observation(&goal, &prepared.action_id, &outcome);
        let receipt_summary = format!(
            "p2p-receipt:worker={};action={};output_digest={};cache_hit={};duration_ms={}",
            outcome.receipt.worker_node_id,
            outcome.receipt.action_id,
            outcome.receipt.output_digest,
            outcome.receipt.cache_hit,
            outcome.receipt.duration_ms
        );
        Ok(BuildResult {
            outputs,
            log: Some(receipt_summary),
            timing: None,
        })
    }

    fn prepare_p2p_goal(&self, goal: &PreparedPoolGoal) -> io::Result<PreparedP2pGoal> {
        let cfg = &self.dispatch.config;
        if !is_valid_target_triple(&goal.system) {
            return Err(p2p_pool_io_error("p2p-goal-target-triple-invalid"));
        }
        if goal.system != cfg.target_triple {
            return Err(p2p_pool_io_error(&format!(
                "p2p-target-triple-mismatch:goal={}:endpoint={}",
                goal.system, cfg.target_triple
            )));
        }
        let derivation = super::parse_remote_derivation_json(&goal.derivation_json)
            .map_err(|err| p2p_pool_io_error(&format!("p2p-derivation-json-invalid:{err}")))?;
        if derivation.system != goal.system {
            return Err(p2p_pool_io_error("p2p-derivation-system-mismatch"));
        }
        let drv_path = nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(
            goal.drv_path.as_bytes(),
            &cfg.store_prefix,
        )
        .map_err(|_| p2p_pool_io_error("p2p-derivation-path-invalid"))?;
        let expected_outputs = super::remote_expected_outputs_from_derivation(&derivation, &cfg.store_prefix)
            .map_err(|err| p2p_pool_io_error(&err))?;
        let input_refs = super::pool_goal_executor::pool_goal_input_refs(goal, &derivation, &cfg.store_prefix)
            .map_err(|err| p2p_pool_io_error(&err))?;
        let source_input_refs = super::remote_source_input_refs_from_derivation(&derivation, &cfg.store_prefix);
        let action_id = super::remote_client_request_id(&goal.action_ref, &drv_path, &cfg.store_prefix);
        if !is_valid_action_id(&action_id) {
            return Err(p2p_pool_io_error("p2p-action-id-invalid"));
        }
        let command_args = p2p_command_args_for_goal(goal, &derivation)?;
        Ok(PreparedP2pGoal {
            derivation,
            expected_outputs,
            input_refs,
            source_input_refs,
            action_id,
            command_args,
        })
    }

    async fn publish_p2p_inputs(&self, input_blobs: Vec<(String, Vec<u8>)>) -> io::Result<PublishedP2pInputs> {
        let mut upload_bytes: u64 = 0;
        for (_, bytes) in &input_blobs {
            let blob_len = u64::try_from(bytes.len()).map_err(|_| p2p_pool_io_error("p2p-input-size-overflow"))?;
            upload_bytes =
                upload_bytes.checked_add(blob_len).ok_or_else(|| p2p_pool_io_error("p2p-input-bytes-overflow"))?;
        }
        let (requester_addr, blobs) = self
            .dispatch
            .mesh
            .run_on_mesh(move |node| async move {
                let mut refs = Vec::with_capacity(input_blobs.len());
                for (name, bytes) in input_blobs {
                    let size_bytes = u64::try_from(bytes.len()).map_err(|_| "p2p-input-size-overflow".to_owned())?;
                    let blake3_hex =
                        node.publish_cas_blob(bytes).await.map_err(|err| format!("p2p-cas-publish-failed:{err}"))?;
                    let blake3_hex = mantle_iroh_mesh::Blake3Hex::parse_owned(blake3_hex)
                        .map_err(|err| format!("p2p-cas-publish-invalid-digest:{err}"))?;
                    refs.push(RemoteBuildBlobRef {
                        name,
                        blake3_hex,
                        size_bytes,
                    });
                }
                Ok((node.endpoint_addr(), refs))
            })
            .await
            .map_err(|err| p2p_pool_io_error(&err))?;
        Ok(PublishedP2pInputs {
            requester_addr,
            blobs,
            upload_bytes,
        })
    }

    fn build_p2p_action_request(
        &self,
        goal: &PreparedPoolGoal,
        prepared: &PreparedP2pGoal,
        published: PublishedP2pInputs,
    ) -> io::Result<(RemoteBuildActionRequest, P2pBuildRouteRequest)> {
        let cfg = &self.dispatch.config;
        let input_digest =
            compute_action_input_digest(&prepared.action_id, &goal.system, &prepared.command_args, &published.blobs);
        let required_input_digests: Vec<String> =
            published.blobs.iter().map(|blob| blob.blake3_hex.as_str().to_owned()).collect();
        let (concrete_request, requested_capacity) =
            build_concrete_p2p_request(cfg, goal, prepared, &input_digest, published.upload_bytes);
        let admission_ctx = P2pAdmissionTokenContext {
            worker_endpoint_id: cfg.worker_addr.id,
            holder_endpoint_id: published.requester_addr.id,
            concrete_request: &concrete_request,
        };
        let admission_token = cfg
            .admission_provider
            .issue_admission_token(&admission_ctx)
            .map_err(|err| p2p_pool_io_error(&format!("p2p-admission-provider-denied:{err}")))?;
        validate_p2p_admission_token_structure(&admission_token, &prepared.action_id, &goal.system, cfg.worker_addr.id)
            .map_err(|err| p2p_pool_io_error(&err))?;
        let build_request = RemoteBuildActionRequest {
            action_id: prepared.action_id.clone(),
            input_digest,
            target_triple: goal.system.clone(),
            requested_cpu_units: requested_capacity.cpu_units,
            requested_memory_bytes: requested_capacity.memory_bytes,
            requested_scratch_bytes: requested_capacity.scratch_bytes,
            command_args: prepared.command_args.clone(),
            inputs: published.blobs,
            requester_addr: published.requester_addr,
            admission_token,
        };
        build_request.validate().map_err(|err| p2p_pool_io_error(&format!("p2p-request-invalid:{err}")))?;
        let encoded_frame_len = serde_json::to_vec(&build_request)
            .map_err(|err| p2p_pool_io_error(&format!("p2p-request-encode:{err}")))?
            .len();
        if encoded_frame_len > cfg.max_frame_bytes {
            return Err(p2p_pool_io_error(&format!(
                "p2p-request-frame-oversized:{encoded_frame_len}>{}",
                cfg.max_frame_bytes
            )));
        }
        let route_request = P2pBuildRouteRequest {
            target_triple: goal.system.clone(),
            requested_cpu_units: requested_capacity.cpu_units,
            requested_memory_bytes: requested_capacity.memory_bytes,
            requested_scratch_bytes: requested_capacity.scratch_bytes,
            required_input_digests,
            excluded_workers: Vec::new(),
        };
        Ok((build_request, route_request))
    }

    async fn dispatch_p2p_action(
        &self,
        route_request: P2pBuildRouteRequest,
        build_request: RemoteBuildActionRequest,
    ) -> io::Result<VerifiedRemoteBuildOutcome> {
        let worker_addr = self.dispatch.config.worker_addr.clone();
        let rpc_timeout = self.dispatch.config.rpc_timeout;
        let (_decision, outcome) = self
            .dispatch
            .mesh
            .run_on_mesh(move |node| async move {
                node.register_peer_addr(&worker_addr)
                    .map_err(|err| format!("p2p-register-peer-addr-failed:{err}"))?;
                tokio::time::timeout(
                    rpc_timeout,
                    dispatch_p2p_routed_build(&node, &[worker_addr], &route_request, build_request),
                )
                .await
                .map_err(|_| "p2p-rpc-timeout".to_owned())?
                .map_err(|err| format!("p2p-dispatch-failed:{err}"))
            })
            .await
            .map_err(|err| p2p_pool_io_error(&err))?;
        Ok(outcome)
    }

    fn record_p2p_observation(&self, goal: &PreparedPoolGoal, action_id: &str, outcome: &VerifiedRemoteBuildOutcome) {
        if let Some(sink) = self.dispatch.observations.as_ref() {
            let short_digest = outcome.receipt.output_digest.get(..16).unwrap_or(&outcome.receipt.output_digest);
            record_pool_observation(sink, PoolGoalObservation {
                drv_key: goal.drv_path.clone(),
                endpoint_id: self.dispatch.endpoint_name.clone(),
                worker_generation: self.dispatch.worker_generation,
                job_id: action_id.to_owned(),
                attempt_id: format!("p2p-{short_digest}"),
                fence_generation: 1,
                trusted_output_key_names: self.dispatch.config.trusted_output_keys.clone(),
            });
        }
    }

    async fn collect_bounded_input_blobs(
        &self,
        goal: &PreparedPoolGoal,
        input_refs: &[String],
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        let max_payload = self.dispatch.config.max_payload_bytes;
        let mut blobs: Vec<(String, Vec<u8>)> = Vec::with_capacity(input_refs.len().saturating_add(2));
        let mut total_bytes: usize = 0;

        push_bounded_input_blob(
            &mut blobs,
            &mut total_bytes,
            max_payload,
            "derivation.json".to_owned(),
            goal.derivation_json.as_bytes().to_vec(),
        )?;
        if !goal.closure.is_empty() {
            let closure_json = encode_goal_closure_json(goal)?;
            push_bounded_input_blob(
                &mut blobs,
                &mut total_bytes,
                max_payload,
                "closure.json".to_owned(),
                closure_json,
            )?;
        }

        for (index, input_ref) in input_refs.iter().enumerate() {
            let host_path = resolve_p2p_input_host_path(
                self.dispatch.transfer.output_dir_str(),
                &self.dispatch.config.store_prefix,
                input_ref,
            )?;
            if !host_path.exists() {
                return Err(p2p_pool_io_error(&format!("p2p-input-missing:{input_ref}")));
            }
            let node = self
                .dispatch
                .transfer
                .ingest_host_path(&host_path)
                .await
                .map_err(|err| p2p_pool_io_error(&format!("p2p-input-ingest:{err}")))?;
            let remaining_budget = max_payload.saturating_sub(total_bytes);
            let mut bounded_writer = BoundedNarVecWriter::new(remaining_budget);
            self.dispatch
                .transfer
                .render_nar(&node, &mut bounded_writer)
                .await
                .map_err(|err| p2p_pool_io_error(&format!("p2p-input-nar-render:{err}")))?;
            push_bounded_input_blob(
                &mut blobs,
                &mut total_bytes,
                max_payload,
                format!("input-{index:04}.nar"),
                bounded_writer.into_inner(),
            )?;
        }
        Ok(blobs)
    }

    async fn ingest_verified_p2p_outputs(
        &self,
        derivation: &nix_compat::derivation::Derivation,
        expected_outputs: &[super::RemoteExpectedOutput],
        outcome: &VerifiedRemoteBuildOutcome,
    ) -> io::Result<Vec<(String, snix_castore::Node)>> {
        if outcome.outputs.len() > MAX_REMOTE_BUILD_OUTPUTS || outcome.outputs.len() != expected_outputs.len() {
            return Err(p2p_pool_io_error("p2p-output-count-mismatch"));
        }
        let max_payload = self.dispatch.config.max_payload_bytes;
        let mut total_output_bytes: usize = 0;
        let mut imported = Vec::with_capacity(expected_outputs.len());
        let mut matched_indices = BTreeSet::new();
        for expected in expected_outputs {
            let Some((idx, (_name, raw_bytes))) = outcome.outputs.iter().enumerate().find(|(idx, (name, _))| {
                !matched_indices.contains(idx)
                    && (name == &expected.name || name.strip_suffix(".nar") == Some(expected.name.as_str()))
            }) else {
                return Err(p2p_pool_io_error(&format!("p2p-output-missing:{}", expected.name)));
            };
            matched_indices.insert(idx);
            if raw_bytes.len() > max_payload {
                return Err(p2p_pool_io_error(&format!("p2p-output-oversized:{}", expected.name)));
            }
            let next_total = total_output_bytes
                .checked_add(raw_bytes.len())
                .ok_or_else(|| p2p_pool_io_error("p2p-output-total-bytes-overflow"))?;
            if next_total > max_payload {
                return Err(p2p_pool_io_error("p2p-output-total-bytes-limit-exceeded"));
            }
            total_output_bytes = next_total;

            let expected_ca_hash = derivation.outputs.get(&expected.name).and_then(|output| output.ca_hash.clone());
            let nar_bytes = if raw_bytes.starts_with(NAR_HEADER_PREFIX) {
                raw_bytes.clone()
            } else {
                wrap_regular_file_as_nar(raw_bytes)?
            };
            let expected_nar_len =
                u64::try_from(nar_bytes.len()).map_err(|_| p2p_pool_io_error("p2p-output-nar-size-overflow"))?;
            let mut cursor = io::Cursor::new(nar_bytes.as_slice());
            let (node, nar_sha256, nar_size) = self
                .dispatch
                .transfer
                .ingest_nar(&mut cursor, &expected_ca_hash)
                .await
                .map_err(|err| p2p_pool_io_error(&format!("p2p-output-nar-ingest:{err}")))?;
            if nar_size != expected_nar_len {
                return Err(p2p_pool_io_error(&format!("p2p-output-nar-size-mismatch:{}", expected.name)));
            }
            // Re-verify canonical NAR byte count and SHA-256 without extra allocation so trailing
            // unparsed bytes buffered by `BufReader` after NAR EOF cannot pass unnoticed.
            let mut canonical_verifier = CanonicalNarVerifyWriter::new(expected_nar_len);
            self.dispatch
                .transfer
                .render_nar(&node, &mut canonical_verifier)
                .await
                .map_err(|err| p2p_pool_io_error(&format!("p2p-output-nar-verify:{err}")))?;
            let (canonical_len, canonical_sha256) = canonical_verifier.finish();
            if canonical_len != expected_nar_len {
                return Err(p2p_pool_io_error(&format!("p2p-output-nar-trailing-bytes:{}", expected.name)));
            }
            if canonical_sha256 != nar_sha256 {
                return Err(p2p_pool_io_error(&format!("p2p-output-nar-digest-mismatch:{}", expected.name)));
            }
            let logical_path = match expected.logical_path.as_ref() {
                Some(path) => {
                    self.dispatch
                        .transfer
                        .export_node_to_output(&node, path)
                        .await
                        .map_err(|err| p2p_pool_io_error(&format!("p2p-output-export:{err}")))?;
                    path.clone()
                }
                None => format!("{}/p2p-ca-{}", self.dispatch.config.store_prefix.trim_end_matches('/'), expected.name),
            };
            imported.push((logical_path, node));
        }
        Ok(imported)
    }
}

#[async_trait::async_trait]
impl PoolGoalExecutor for P2pPoolGoalExecutor {
    async fn execute(&self, goal: PreparedPoolGoal) -> io::Result<BuildResult> {
        self.execute_inner(goal).await
    }

    async fn execute_cancellable(
        &self,
        goal: PreparedPoolGoal,
        mut cancellation: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<BuildResult> {
        if *cancellation.borrow() {
            return Err(p2p_pool_io_error("cancelled-before-dispatch"));
        }
        let cancelled = async {
            while cancellation.changed().await.is_ok() {
                if *cancellation.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            result = self.execute_inner(goal) => result,
            () = cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "remote-pool:cancelled-in-flight")),
        }
    }
}

struct PreparedP2pGoal {
    derivation: nix_compat::derivation::Derivation,
    expected_outputs: Vec<super::RemoteExpectedOutput>,
    input_refs: Vec<String>,
    source_input_refs: Vec<String>,
    action_id: String,
    command_args: Vec<String>,
}

struct PublishedP2pInputs {
    requester_addr: EndpointAddr,
    blobs: Vec<RemoteBuildBlobRef>,
    upload_bytes: u64,
}

fn effective_p2p_resource_requirements(goal: &PreparedPoolGoal) -> (RemoteResourceRequirements, Capacity) {
    let effective_requirements = goal.resource_requirements.clone().unwrap_or_else(|| RemoteResourceRequirements {
        quantities: RemoteResourceVector {
            cpu_units: goal.requested.cpu_units,
            memory_bytes: goal.requested.memory_bytes,
            scratch_bytes: goal.requested.scratch_bytes,
            accelerators: Vec::new(),
            named_tokens: Vec::new(),
        },
        semantic_accelerator_classes: goal.semantic_accelerator_classes.clone(),
    });
    let requested_capacity = Capacity {
        cpu_units: effective_requirements.quantities.cpu_units,
        memory_bytes: effective_requirements.quantities.memory_bytes,
        scratch_bytes: effective_requirements.quantities.scratch_bytes,
    };
    (effective_requirements, requested_capacity)
}

fn build_concrete_p2p_request(
    cfg: &P2pPoolEndpointConfig,
    goal: &PreparedPoolGoal,
    prepared: &PreparedP2pGoal,
    input_digest: &str,
    upload_bytes: u64,
) -> (ConcreteBuildRequest, Capacity) {
    let (effective_requirements, requested_capacity) = effective_p2p_resource_requirements(goal);
    let concrete_request = ConcreteBuildRequest {
        request_id: prepared.action_id.clone(),
        endpoint_binding: None,
        store_prefix: cfg.store_prefix.clone(),
        input_refs: prepared.input_refs.clone(),
        source_input_refs: prepared.source_input_refs.clone(),
        upload_bytes,
        build_time_limit_secs: cfg.rpc_timeout.as_secs(),
        contains_raw_frontend_eval: false,
        payload: RemoteConcreteBuildPayload::Action {
            action_id: prepared.action_id.clone(),
            spec_json: serde_json::json!({
                "input_digest": input_digest,
                "target_triple": goal.system,
                "drv_path": goal.drv_path,
            })
            .to_string(),
        },
        expected_outputs: prepared.expected_outputs.clone(),
        production_attempt: None,
        transfer_policy: None,
        resource_requirements: Some(effective_requirements),
        locality_scope: None,
        failure_debug_policy: super::pool_goal_executor::default_failure_debug_policy(),
        failure_replay: None,
    };
    (concrete_request, requested_capacity)
}

fn push_bounded_input_blob(
    blobs: &mut Vec<(String, Vec<u8>)>,
    total_bytes: &mut usize,
    max_payload: usize,
    name: String,
    bytes: Vec<u8>,
) -> io::Result<()> {
    if blobs.len() >= MAX_REMOTE_BUILD_INPUTS {
        return Err(p2p_pool_io_error("p2p-input-count-limit-exceeded"));
    }
    if bytes.len() > max_payload {
        return Err(p2p_pool_io_error("p2p-input-blob-size-limit-exceeded"));
    }
    let next_total =
        total_bytes.checked_add(bytes.len()).ok_or_else(|| p2p_pool_io_error("p2p-input-bytes-overflow"))?;
    if next_total > max_payload {
        return Err(p2p_pool_io_error("p2p-input-total-bytes-limit-exceeded"));
    }
    *total_bytes = next_total;
    blobs.push((name, bytes));
    Ok(())
}

fn encode_goal_closure_json(goal: &PreparedPoolGoal) -> io::Result<Vec<u8>> {
    let closure: Vec<super::RemoteClosureEntry> = goal
        .closure
        .iter()
        .map(|entry| super::RemoteClosureEntry {
            drv_path: entry.drv_path.clone(),
            hash_derivation_modulo: entry.hash_derivation_modulo.clone(),
            derivation_json: entry.derivation_json.clone(),
            outputs: entry
                .outputs
                .iter()
                .map(|output| super::RemoteClosureOutput {
                    name: output.name.clone(),
                    logical_path: output.logical_path.clone(),
                })
                .collect(),
        })
        .collect();
    serde_json::to_vec(&closure).map_err(|err| p2p_pool_io_error(&format!("p2p-closure-encode:{err}")))
}

fn p2p_command_args_for_goal(
    goal: &PreparedPoolGoal,
    derivation: &nix_compat::derivation::Derivation,
) -> io::Result<Vec<String>> {
    let args = if !goal.request.command_args.is_empty() {
        goal.request.command_args.clone()
    } else {
        let mut derived = Vec::with_capacity(derivation.arguments.len().saturating_add(1));
        if !derivation.builder.is_empty() {
            derived.push(derivation.builder.clone());
        }
        derived.extend(derivation.arguments.iter().cloned());
        derived
    };
    if args.is_empty() || args.len() > MAX_REMOTE_BUILD_ARGS {
        return Err(p2p_pool_io_error("p2p-command-args-out-of-bounds"));
    }
    Ok(args)
}

fn wrap_regular_file_as_nar(contents: &[u8]) -> io::Result<Vec<u8>> {
    let len_u64 = u64::try_from(contents.len()).map_err(|_| p2p_pool_io_error("p2p-output-size-overflow"))?;
    let mut nar_buf = Vec::with_capacity(contents.len().saturating_add(128));
    let nar = nix_compat::nar::writer::open(&mut nar_buf)
        .map_err(|err| p2p_pool_io_error(&format!("p2p-output-nar-open:{err}")))?;
    nar.file(false, len_u64, &mut io::Cursor::new(contents))
        .map_err(|err| p2p_pool_io_error(&format!("p2p-output-nar-write:{err}")))?;
    Ok(nar_buf)
}

fn p2p_pool_io_error(code: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("remote-pool:{code}"))
}

/// Parse an input store reference fail-closed via `StorePath` so prefix confusion
/// (`/mantle/store-evil/...`) and path traversal (`../../etc/passwd`) cannot escape `output_dir`.
fn resolve_p2p_input_host_path(output_dir: &str, store_prefix: &str, input_ref: &str) -> io::Result<PathBuf> {
    let store_path =
        nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(input_ref.as_bytes(), store_prefix)
            .map_err(|_| p2p_pool_io_error("p2p-input-ref-invalid"))?;
    Ok(Path::new(output_dir).join(store_path.to_string()))
}

/// Bounded in-memory `AsyncWrite` sink that fails closed during NAR rendering before allocating
/// past `limit` bytes.
struct BoundedNarVecWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedNarVecWriter {
    fn new(limit: usize) -> Self {
        Self { buf: Vec::new(), limit }
    }

    fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}

impl tokio::io::AsyncWrite for BoundedNarVecWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        chunk: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let next_len = self.buf.len().checked_add(chunk.len());
        if next_len.is_none_or(|len| len > self.limit) {
            return std::task::Poll::Ready(Err(p2p_pool_io_error("p2p-input-nar-size-limit-exceeded")));
        }
        self.buf.extend_from_slice(chunk);
        std::task::Poll::Ready(Ok(chunk.len()))
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Allocation-free `AsyncWrite` verifier that counts canonical NAR bytes and hashes SHA-256
/// within a strict ceiling to reject trailing unparsed bytes after NAR EOF.
struct CanonicalNarVerifyWriter {
    hasher: sha2::Sha256,
    written: u64,
    limit: u64,
}

impl CanonicalNarVerifyWriter {
    fn new(limit: u64) -> Self {
        use sha2::Digest as _;
        Self {
            hasher: sha2::Sha256::new(),
            written: 0,
            limit,
        }
    }

    fn finish(self) -> (u64, [u8; 32]) {
        use sha2::Digest as _;
        let digest = self.hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        (self.written, out)
    }
}

impl tokio::io::AsyncWrite for CanonicalNarVerifyWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        chunk: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use sha2::Digest as _;
        let Ok(chunk_len) = u64::try_from(chunk.len()) else {
            return std::task::Poll::Ready(Err(p2p_pool_io_error("p2p-output-nar-size-overflow")));
        };
        let next = self.written.checked_add(chunk_len);
        if next.is_none_or(|total| total > self.limit) {
            return std::task::Poll::Ready(Err(p2p_pool_io_error("p2p-output-nar-size-mismatch")));
        }
        self.written = next.unwrap_or(self.limit);
        self.hasher.update(chunk);
        std::task::Poll::Ready(Ok(chunk.len()))
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use basalt::ucan::AudienceDid;
    use basalt::ucan::CapabilityDocument;
    use basalt::ucan::CapabilitySet;
    use basalt::ucan::Ed25519InMemorySigner;
    use basalt::ucan::HolderInvocationLimits;
    use basalt::ucan::HolderInvocationNonce;
    use basalt::ucan::HolderInvocationSigningRequest;
    use basalt::ucan::ProofReferences;
    use basalt::ucan::TokenSigner as _;
    use basalt::ucan::TokenTimeBounds;
    use basalt::ucan::VerificationLimits;
    use basalt::ucan::{self};
    use crunch_build::distributed::RemoteFailureDebugPolicy;
    use crunch_build::distributed::RemoteResourceRequirements;
    use crunch_build::distributed::RemoteResourceVector;
    use crunch_remote_core::resource::Capacity;
    use mantle_iroh_mesh::SecretKey;
    use mantle_iroh_mesh::UnifiedMeshConfig;
    use mantle_iroh_mesh::remote_build_mesh::BuildMeshClock;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildBlobRef;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutionContext;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutor;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildWorkerConfig;
    use mantle_iroh_mesh::remote_build_mesh::compute_action_input_digest;
    use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
    use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

    use super::*;
    use crate::nix_gateway::authority::Operation;
    use crate::nix_gateway::authority::OperationRequest;
    use crate::remote_build::RemoteExpectedOutput;
    use crate::remote_build::attenuated_admission::bind_remote_job;
    use crate::remote_build::attenuated_admission::open_operator_authority;

    const SCOPE: &str = "p2p-liquid-builds";
    const ACCOUNT: &str = "account-onix";
    const AUDIENCE: &str = "mantle-p2p-builder";
    const GENERATION: u64 = 1;
    const ROOT_SEED: u8 = 21;
    const DELEGATE_SEED: u8 = 23;
    const HOLDER_SEED: u8 = 29;
    const ENDPOINT_NAME: &str = "aspen2-p2p-worker";

    struct CountingActionExecutor {
        executions: Arc<AtomicU64>,
    }

    impl RemoteBuildExecutor for CountingActionExecutor {
        fn execute<'a>(
            &'a self,
            ctx: RemoteBuildExecutionContext,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>> {
            let counter = Arc::clone(&self.executions);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let src = ctx.verified_inputs.get("input.rs").cloned().unwrap_or_default();
                let mut out = Vec::with_capacity(src.len() + 32);
                out.extend_from_slice(b"built-under-ucan:");
                out.extend_from_slice(ctx.target_triple.as_bytes());
                out.push(b':');
                out.extend_from_slice(&src);
                Ok(vec![("out.rlib".to_owned(), out)])
            })
        }
    }

    fn ucan_signer(seed: u8) -> Ed25519InMemorySigner {
        Ed25519InMemorySigner::from_seed_bytes([seed; 32])
    }

    fn ucan_pubkey(seed: u8) -> [u8; 32] {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32]).verifying_key().to_bytes()
    }

    fn write_private_json(path: &Path, doc: &serde_json::Value) {
        use std::io::Write as _;
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(path).expect("open private json");
        file.write_all(&serde_json::to_vec(doc).expect("encode json")).expect("write json");
        file.sync_all().expect("sync json");
    }

    struct UcanFixture {
        state_dir: std::path::PathBuf,
        verifier: Arc<GatewayVerifier>,
        document: serde_json::Value,
        proofs: Vec<String>,
        next_nonce: u8,
        now_s: u64,
    }

    impl UcanFixture {
        fn new(state_dir: &Path, now_s: u64) -> Self {
            let issuer = ucan_signer(ROOT_SEED);
            let doc = serde_json::json!({
                "version": 1,
                "revision": 1,
                "generation": GENERATION,
                "issued_unix_s": now_s - 1000,
                "expires_unix_s": now_s + 7200,
                "endpoint": ENDPOINT_NAME,
                "audience": AUDIENCE,
                "policy_json": basalt::DEFAULT_POLICY_JSON,
                "policy_blake3": blake3::hash(basalt::DEFAULT_POLICY_JSON.as_bytes()).to_hex().to_string(),
                "trusted_roots": [issuer.issuer().unwrap().as_str()],
                "keys": [ucan_pubkey(ROOT_SEED), ucan_pubkey(DELEGATE_SEED), ucan_pubkey(HOLDER_SEED)],
                "proofs": [],
                "revoked": []
            });
            write_private_json(&state_dir.join("attenuation-authority.json"), &doc);
            let replay = state_dir.join("attenuation-replay");
            std::fs::create_dir(&replay).expect("mkdir replay");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&replay, std::fs::Permissions::from_mode(0o700)).expect("chmod replay");
            }
            let verifier =
                open_operator_authority(state_dir).expect("open operator authority").expect("verifier present");
            Self {
                state_dir: state_dir.to_path_buf(),
                verifier: Arc::new(verifier),
                document: doc,
                proofs: Vec::new(),
                next_nonce: 1,
                now_s,
            }
        }

        fn mint_token(
            &mut self,
            concrete: &ConcreteBuildRequest,
            caveats: Vec<ucan::CaveatDocument>,
            not_before: u64,
            expires: u64,
        ) -> RemoteBuildAdmissionToken {
            let binding = bind_remote_job(concrete, ENDPOINT_NAME).expect("bind remote job");
            let holder = ucan_signer(HOLDER_SEED);
            let op = OperationRequest {
                operation: Operation::BuildSubmit,
                subject: holder.issuer().unwrap().as_str().into(),
                account: ACCOUNT.into(),
                project: SCOPE.into(),
                endpoint: ENDPOINT_NAME.into(),
                audience: AUDIENCE.into(),
                generation: GENERATION,
                request_digest: binding.request_digest,
                target: binding.target,
            };
            let exact = self.verifier.enforcement(&op, self.now_s).expect("enforcement");
            let cap = CapabilitySet::new(vec![
                CapabilityDocument::with_caveats(exact.resource().into(), exact.ability().into(), caveats).unwrap(),
            ])
            .unwrap();
            let audience = AudienceDid::from(holder.issuer().unwrap());
            let proof = ucan::issue_token_with_signer(
                &ucan_signer(ROOT_SEED),
                &AudienceDid::from(ucan_signer(DELEGATE_SEED).issuer().unwrap()),
                &cap,
                &ProofReferences::empty(),
                TokenTimeBounds::new(self.now_s - 600, self.now_s + 3600).unwrap(),
            )
            .unwrap();
            let token = ucan::issue_token_with_signer(
                &ucan_signer(DELEGATE_SEED),
                &audience,
                &cap,
                &ProofReferences::from_references(vec![ucan::proof_reference(&proof)]),
                TokenTimeBounds::new(not_before, expires).unwrap(),
            )
            .unwrap();
            self.proofs.push(proof.as_str().to_owned());
            self.document["revision"] = serde_json::json!(self.document["revision"].as_u64().unwrap() + 1);
            self.document["proofs"] = serde_json::json!(self.proofs);
            write_private_json(&self.state_dir.join("attenuation-authority.json"), &self.document);

            let nonce_bytes = [self.next_nonce; 32];
            self.next_nonce = self.next_nonce.wrapping_add(1);
            let bound = basalt::ucan_enforcement::bind_enforcement_action(op.operation.action(), &exact).unwrap();
            let sig = ucan::sign_holder_invocation(
                &HolderInvocationSigningRequest::new(
                    token.as_str(),
                    &audience,
                    exact.resource(),
                    exact.ability(),
                    bound,
                    HolderInvocationNonce::from_bytes(nonce_bytes),
                ),
                &holder,
                VerificationLimits::default(),
                HolderInvocationLimits::default(),
            )
            .unwrap();
            let presentation = AttenuatedGrantPresentation {
                compact_token: token.as_str().to_owned(),
                nonce: nonce_bytes,
                holder_signature: sig.as_bytes().to_vec(),
                subject: op.subject,
                account: op.account,
                project: op.project,
                audience: op.audience,
                generation: op.generation,
            };
            encode_ucan_admission_token(&presentation, concrete).expect("encode ucan token")
        }
    }

    fn concrete_action_request(action_id: &str, input_digest: &str, target_triple: &str) -> ConcreteBuildRequest {
        ConcreteBuildRequest {
            request_id: action_id.to_owned(),
            endpoint_binding: None,
            store_prefix: "/mantle/store".to_owned(),
            input_refs: Vec::new(),
            source_input_refs: Vec::new(),
            upload_bytes: 0,
            build_time_limit_secs: 60,
            contains_raw_frontend_eval: false,
            payload: RemoteConcreteBuildPayload::Action {
                action_id: action_id.to_owned(),
                spec_json: serde_json::json!({
                    "input_digest": input_digest,
                    "target_triple": target_triple,
                })
                .to_string(),
            },
            expected_outputs: vec![RemoteExpectedOutput {
                name: "out".to_owned(),
                logical_path: Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out".to_owned()),
            }],
            production_attempt: None,
            transfer_policy: None,
            resource_requirements: Some(RemoteResourceRequirements {
                quantities: RemoteResourceVector {
                    cpu_units: 2,
                    memory_bytes: 1024 * 1024,
                    scratch_bytes: 1024 * 1024,
                    accelerators: Vec::new(),
                    named_tokens: Vec::new(),
                },
                semantic_accelerator_classes: Vec::new(),
            }),
            locality_scope: None,
            failure_debug_policy: RemoteFailureDebugPolicy::default(),
            failure_replay: None,
        }
    }

    #[tokio::test]
    async fn live_iroh_quic_p2p_build_enforces_real_attenuated_ucan_admission_and_caches_for_node_c() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let now_s = crate::unix_time_now_s().expect("unix time");
        let mut fixture = UcanFixture::new(tmp.path(), now_s);

        let key_a = SecretKey::generate();
        let key_b = SecretKey::generate();
        let key_c = SecretKey::generate();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_a.public(), key_b.public(), key_c.public()])
            .expect("peer policy");

        let loopback = || UnifiedMeshConfig {
            bind_port: Some(0),
            store_config: StoreMeshConfig::loopback(),
        };

        let executions = Arc::new(AtomicU64::new(0));
        let ucan_hook = Arc::new(AttenuatedUcanAdmissionHook::new(
            Some(Arc::clone(&fixture.verifier)),
            ENDPOINT_NAME.to_owned(),
            SCOPE.to_owned(),
        ));

        let node_a = UnifiedMeshNode::bind_with_secret_key(key_a, loopback(), policy.clone()).await.expect("bind A");
        let node_c = UnifiedMeshNode::bind_with_secret_key(key_c, loopback(), policy.clone()).await.expect("bind C");
        let worker_b = UnifiedMeshNode::bind_with_remote_build(key_b, loopback(), policy, RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 8,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                scratch_bytes: 32 * 1024 * 1024 * 1024,
            },
            admission: ucan_hook,
            executor: Arc::new(CountingActionExecutor {
                executions: Arc::clone(&executions),
            }),
            clock: BuildMeshClock::fixed(now_s),
            rpc_timeout: Duration::from_secs(20),
            max_concurrent_streams: 16,
        })
        .await
        .expect("bind worker B");

        let src_bytes = b"pub fn liquid_compute() -> u32 { 42 }\n".to_vec();
        let src_hex = node_a.publish_cas_blob(src_bytes.clone()).await.expect("publish input");
        let input_ref = RemoteBuildBlobRef {
            name: "input.rs".to_owned(),
            blake3_hex: mantle_iroh_mesh::Blake3Hex::parse(&src_hex).expect("canonical blake3 hex"),
            size_bytes: src_bytes.len() as u64,
        };
        let args = vec!["rustc".to_owned(), "--crate-type=rlib".to_owned()];
        let action_id = "ucan-action-1";
        let input_digest =
            compute_action_input_digest(action_id, "x86_64-linux", &args, std::slice::from_ref(&input_ref));
        let concrete = concrete_action_request(action_id, &input_digest, "x86_64-linux");

        // 1. Negative: expired UCAN fails closed with constant ATTENUATED_GRANT_DENIED!
        let expired_token = fixture.mint_token(&concrete, Vec::new(), now_s - 600, now_s - 10);
        let expired_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: expired_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), expired_req)
            .await
            .expect_err("expired UCAN must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2. Negative: caveat-rejected UCAN (over-privileged / denied job target) fails closed!
        let job_target = bind_remote_job(&concrete, ENDPOINT_NAME).expect("bind").target;
        let reject_caveat = ucan::CaveatDocument::new(
            "mantle".into(),
            "filter-v1".into(),
            "deny-job".into(),
            format!(r#"{{"kind":"reject","pattern":"{job_target}"}}"#).into_bytes(),
        )
        .unwrap();
        let denied_caveat_token = fixture.mint_token(&concrete, vec![reject_caveat], now_s - 60, now_s + 600);
        let denied_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: denied_caveat_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), denied_req)
            .await
            .expect_err("caveat-rejected UCAN must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2b. Negative: wire capacity exceeding or mismatching UCAN-bound resource_requirements fails
        // closed!
        let over_cpu_token = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let over_cpu_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 4, // UCAN binds cpu_units = 2
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: over_cpu_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), over_cpu_req)
            .await
            .expect_err("over-CPU UCAN request must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2c. Negative: ConcreteBuildRequest with resource_requirements = None fails closed!
        let mut unbounded_concrete = concrete.clone();
        unbounded_concrete.resource_requirements = None;
        let unbounded_token = fixture.mint_token(&unbounded_concrete, Vec::new(), now_s - 60, now_s + 600);
        let unbounded_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: unbounded_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), unbounded_req)
            .await
            .expect_err("UCAN without resource_requirements must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 3. Positive: valid holder-signed UCAN admits routed build over live Iroh QUIC!
        let valid_token = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let route_req = P2pBuildRouteRequest {
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            required_input_digests: vec![src_hex],
            excluded_workers: Vec::new(),
        };
        let build_req_a = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: valid_token.clone(),
        };
        let (_decision, outcome_a) =
            dispatch_p2p_routed_build(&node_a, &[worker_b.endpoint_addr()], &route_req, build_req_a.clone())
                .await
                .expect("valid UCAN build succeeds");
        assert!(!outcome_a.receipt.cache_hit);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(
            outcome_a.outputs[0].1,
            [b"built-under-ucan:x86_64-linux:".as_slice(), src_bytes.as_slice()].concat()
        );

        // 4. Negative: replaying the exact same UCAN presentation nonce fails closed!
        let replay_err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), build_req_a)
            .await
            .expect_err("replayed UCAN nonce must fail closed");
        assert_eq!(replay_err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });

        // 5. Positive: Node C submits with a fresh valid UCAN -> hits verified cache without re-executing!
        let token_c = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let build_req_c = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest,
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args,
            inputs: vec![input_ref],
            requester_addr: node_c.endpoint_addr(),
            admission_token: token_c,
        };
        let outcome_c = node_c
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), build_req_c)
            .await
            .expect("Node C verified UCAN cache hit");
        assert!(outcome_c.receipt.cache_hit);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(outcome_c.outputs, outcome_a.outputs);

        node_c.shutdown().await;
        node_a.shutdown().await;
        worker_b.shutdown().await;
    }

    #[tokio::test]
    async fn b1_input_path_traversal_prefix_confusion_bounded_nar_and_uri_hygiene_fail_closed() {
        use tokio::io::AsyncWriteExt as _;

        // B1: Prefix confusion and path traversal fail closed via StorePath validation.
        let valid = resolve_p2p_input_host_path(
            "/tmp/store-out",
            "/mantle/store",
            "/mantle/store/00000000000000000000000000000000-src",
        )
        .expect("valid store path resolves");
        assert_eq!(valid, PathBuf::from("/tmp/store-out/00000000000000000000000000000000-src"));

        for bad_ref in [
            "/mantle/store-evil/00000000000000000000000000000000-src",
            "/mantle/store/../../etc/passwd",
            "/mantle/store/../secret",
            "/mantle/store/00000000000000000000000000000000-src/nested",
            "/other/store/00000000000000000000000000000000-src",
            "00000000000000000000000000000000-src",
        ] {
            let err = resolve_p2p_input_host_path("/tmp/store-out", "/mantle/store", bad_ref)
                .expect_err("traversal or prefix-confused input ref must fail closed");
            assert!(err.to_string().contains("p2p-input-ref-invalid"), "ref={bad_ref} err={err}");
        }

        // B1: BoundedNarVecWriter fails closed as soon as NAR render exceeds remaining budget.
        let mut bounded = BoundedNarVecWriter::new(64);
        bounded.write_all(&[0xAA; 32]).await.expect("within limit");
        let overflow = bounded.write_all(&[0xBB; 33]).await.expect_err("exceeding limit must fail closed");
        assert!(overflow.to_string().contains("p2p-input-nar-size-limit-exceeded"), "got {overflow}");
        assert_eq!(bounded.into_inner().len(), 32);

        // M1 & M2: Reject unspecified IP, zero port, and relay-only EndpointAddr when direct IP required.
        let key = SecretKey::generate();
        let id = key.public();
        for bad_uri in [
            format!("iroh://{id}?addr=0.0.0.0:4433"),
            format!("iroh://{id}?addr=[::]:4433"),
            format!("iroh://{id}?addr=127.0.0.1:0"),
        ] {
            let err = parse_p2p_worker_endpoint_uri(&bad_uri).expect_err("unspecified/zero-port must fail closed");
            assert!(err.contains("endpoint-addr-unspecified-or-zero-port"), "uri={bad_uri} err={err}");
        }
        let relay_only = EndpointAddr::from_parts(id, [TransportAddr::Relay(
            "https://relay.example.com".parse().expect("relay url"),
        )]);
        let direct_err = validate_p2p_worker_addr(&relay_only, true)
            .expect_err("relay-only EndpointAddr must fail closed when direct IP is required");
        assert!(direct_err.contains("worker-endpoint-direct-addr-required"), "got {direct_err}");
    }
}
