//! Pure `#![no_std]` wire types, canonical receipt preimage, and deterministic
//! target-triple + live-capacity + Bao CAS warmth worker routing for the Iroh
//! QUIC P2P remote build protocol (`/onix/mantle-remote-build/1`).

use alloc::string::String;
use alloc::vec::Vec;

use crate::resource::Capacity;
use crate::resource::reserve_capacity;

/// Canonical Iroh QUIC ALPN for multi-host P2P remote build dispatch.
pub const REMOTE_BUILD_P2P_ALPN: &[u8] = b"/onix/mantle-remote-build/1";

/// Schema identifier for signed `RemoteBuildReceiptV1` envelopes.
pub const REMOTE_BUILD_RECEIPT_V1_SCHEMA: &str = "mantle-remote-build-receipt-v1";

/// Domain separation prefix for Ed25519 signing of `RemoteBuildReceiptV1`.
pub const REMOTE_BUILD_RECEIPT_V1_SIGNING_DOMAIN: &[u8] = b"mantle/remote-build-receipt/v1\0";

/// Canonical lowercase hexadecimal length of a 32-byte BLAKE3 digest or Ed25519 node ID.
pub const CANONICAL_HEX_32_LEN: usize = 64;

/// Canonical lowercase hexadecimal length of a 64-byte Ed25519 signature.
pub const CANONICAL_HEX_64_LEN: usize = 128;

/// Maximum UTF-8 byte length of a target triple (e.g. `aarch64-linux`, `aarch64-darwin`).
pub const MAX_TARGET_TRIPLE_BYTES: usize = 128;

/// Maximum UTF-8 byte length of an action identifier.
pub const MAX_ACTION_ID_BYTES: usize = 256;

/// Maximum target triples one worker may advertise.
pub const MAX_WORKER_TARGETS: usize = 16;

/// Maximum candidate workers evaluated in one routing pass.
pub const MAX_ROUTE_WORKERS: usize = 256;

/// Maximum input blob digests considered for Bao CAS warmth scoring.
pub const MAX_ROUTE_INPUT_DIGESTS: usize = 1_024;

/// Structural validation errors for P2P remote build protocol records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteP2pProtocolError {
    InvalidSchema,
    InvalidActionId,
    InvalidInputDigest,
    InvalidOutputDigest,
    InvalidWorkerNodeId,
    InvalidTargetTriple,
    InvalidSignatureHex,
}

impl RemoteP2pProtocolError {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSchema => "remote-p2p-receipt-invalid-schema",
            Self::InvalidActionId => "remote-p2p-receipt-invalid-action-id",
            Self::InvalidInputDigest => "remote-p2p-receipt-invalid-input-digest",
            Self::InvalidOutputDigest => "remote-p2p-receipt-invalid-output-digest",
            Self::InvalidWorkerNodeId => "remote-p2p-receipt-invalid-worker-node-id",
            Self::InvalidTargetTriple => "remote-p2p-receipt-invalid-target-triple",
            Self::InvalidSignatureHex => "remote-p2p-receipt-invalid-signature-hex",
        }
    }
}

/// Signed receipt emitted by a P2P remote builder worker upon completion or cache hit.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct RemoteBuildReceiptV1 {
    pub schema: String,
    pub action_id: String,
    pub input_digest: String,
    pub output_digest: String,
    pub worker_node_id: String,
    pub target_triple: String,
    pub cache_hit: bool,
    pub duration_ms: u64,
    pub issued_unix_s: u64,
    pub signature_hex: String,
}

/// Return `true` iff `value` is exact `expected_len` lowercase hex ASCII characters.
#[must_use]
pub fn is_canonical_lower_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a canonical target triple such as `x86_64-linux`, `aarch64-linux`,
/// `aarch64-darwin`, or `x86_64-unknown-linux-gnu`.
#[must_use]
pub fn is_valid_target_triple(triple: &str) -> bool {
    if triple.is_empty() || triple.len() > MAX_TARGET_TRIPLE_BYTES {
        return false;
    }
    let mut segment_count: u32 = 0;
    for segment in triple.split('-') {
        if segment.is_empty() {
            return false;
        }
        let valid_chars =
            segment.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
        if !valid_chars {
            return false;
        }
        segment_count = segment_count.saturating_add(1);
    }
    (2..=4).contains(&segment_count)
}

/// Validate an action identifier (non-empty, bounded, printable ASCII without whitespace).
#[must_use]
pub fn is_valid_action_id(action_id: &str) -> bool {
    !action_id.is_empty()
        && action_id.len() <= MAX_ACTION_ID_BYTES
        && action_id.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'/')
}

/// Fail-closed structural validation of [`RemoteBuildReceiptV1`] before signature verification.
pub fn validate_receipt_v1_structure(receipt: &RemoteBuildReceiptV1) -> Result<(), RemoteP2pProtocolError> {
    if receipt.schema != REMOTE_BUILD_RECEIPT_V1_SCHEMA {
        return Err(RemoteP2pProtocolError::InvalidSchema);
    }
    if !is_valid_action_id(&receipt.action_id) {
        return Err(RemoteP2pProtocolError::InvalidActionId);
    }
    if !is_canonical_lower_hex(&receipt.input_digest, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidInputDigest);
    }
    if !is_canonical_lower_hex(&receipt.output_digest, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidOutputDigest);
    }
    if !is_canonical_lower_hex(&receipt.worker_node_id, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidWorkerNodeId);
    }
    if !is_valid_target_triple(&receipt.target_triple) {
        return Err(RemoteP2pProtocolError::InvalidTargetTriple);
    }
    if !is_canonical_lower_hex(&receipt.signature_hex, CANONICAL_HEX_64_LEN) {
        return Err(RemoteP2pProtocolError::InvalidSignatureHex);
    }
    debug_assert_eq!(receipt.input_digest.len(), CANONICAL_HEX_32_LEN);
    debug_assert_eq!(receipt.signature_hex.len(), CANONICAL_HEX_64_LEN);
    Ok(())
}

/// Build the exact deterministic domain-separated signing preimage for [`RemoteBuildReceiptV1`].
///
/// Covers every field except `signature_hex` using explicit 8-byte big-endian length framing.
pub fn receipt_v1_signing_bytes(receipt: &RemoteBuildReceiptV1) -> Result<Vec<u8>, RemoteP2pProtocolError> {
    if receipt.schema != REMOTE_BUILD_RECEIPT_V1_SCHEMA {
        return Err(RemoteP2pProtocolError::InvalidSchema);
    }
    if !is_valid_action_id(&receipt.action_id) {
        return Err(RemoteP2pProtocolError::InvalidActionId);
    }
    if !is_canonical_lower_hex(&receipt.input_digest, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidInputDigest);
    }
    if !is_canonical_lower_hex(&receipt.output_digest, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidOutputDigest);
    }
    if !is_canonical_lower_hex(&receipt.worker_node_id, CANONICAL_HEX_32_LEN) {
        return Err(RemoteP2pProtocolError::InvalidWorkerNodeId);
    }
    if !is_valid_target_triple(&receipt.target_triple) {
        return Err(RemoteP2pProtocolError::InvalidTargetTriple);
    }

    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(REMOTE_BUILD_RECEIPT_V1_SIGNING_DOMAIN);
    append_framed(&mut buf, receipt.schema.as_bytes());
    append_framed(&mut buf, receipt.action_id.as_bytes());
    append_framed(&mut buf, receipt.input_digest.as_bytes());
    append_framed(&mut buf, receipt.output_digest.as_bytes());
    append_framed(&mut buf, receipt.worker_node_id.as_bytes());
    append_framed(&mut buf, receipt.target_triple.as_bytes());
    buf.push(u8::from(receipt.cache_hit));
    buf.extend_from_slice(&receipt.duration_ms.to_be_bytes());
    buf.extend_from_slice(&receipt.issued_unix_s.to_be_bytes());
    debug_assert!(buf.starts_with(REMOTE_BUILD_RECEIPT_V1_SIGNING_DOMAIN));
    debug_assert!(buf.len() > REMOTE_BUILD_RECEIPT_V1_SIGNING_DOMAIN.len());
    Ok(buf)
}

fn append_framed(buf: &mut Vec<u8>, field: &[u8]) {
    let len_u64 = u64::try_from(field.len()).unwrap_or(u64::MAX);
    buf.extend_from_slice(&len_u64.to_be_bytes());
    buf.extend_from_slice(field);
}

/// Live routing facts for one candidate P2P builder worker.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct P2pWorkerCandidate {
    pub worker_node_id: String,
    pub supported_targets: Vec<String>,
    pub remaining_cpu_units: u32,
    pub remaining_memory_bytes: u64,
    pub remaining_scratch_bytes: u64,
    pub warm_input_digests: Vec<String>,
    pub warm_output_cached: bool,
    pub quarantined: bool,
}

impl P2pWorkerCandidate {
    #[must_use]
    pub const fn remaining_capacity(&self) -> Capacity {
        Capacity {
            cpu_units: self.remaining_cpu_units,
            memory_bytes: self.remaining_memory_bytes,
            scratch_bytes: self.remaining_scratch_bytes,
        }
    }
}

/// Routing request for one P2P remote build action.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct P2pBuildRouteRequest {
    pub target_triple: String,
    pub requested_cpu_units: u32,
    pub requested_memory_bytes: u64,
    pub requested_scratch_bytes: u64,
    pub required_input_digests: Vec<String>,
    pub excluded_workers: Vec<String>,
}

impl P2pBuildRouteRequest {
    #[must_use]
    pub const fn requested_capacity(&self) -> Capacity {
        Capacity {
            cpu_units: self.requested_cpu_units,
            memory_bytes: self.requested_memory_bytes,
            scratch_bytes: self.requested_scratch_bytes,
        }
    }
}

/// Deterministic denial reason when no P2P worker can accept a build action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P2pRouteDenial {
    InvalidTargetTriple,
    BoundsExceeded,
    NoAvailableWorkers,
    NoCompatibleTarget,
    InsufficientCapacity,
}

/// Pure deterministic P2P worker routing decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum P2pRouteDecision {
    Selected {
        worker_node_id: String,
        warm_input_matches: u32,
        warm_output_cached: bool,
    },
    Rejected(P2pRouteDenial),
}

/// Deterministically select the best P2P worker for `request` by:
/// 1. Hard gate: non-quarantined, non-excluded, exact `target_triple` match, and sufficient live
///    `Capacity` (`reserve_capacity` succeeds).
/// 2. Ranking: `warm_output_cached` DESC -> Bao CAS `warm_input_matches` DESC ->
///    `remaining_cpu_units` DESC -> `remaining_memory_bytes` DESC -> `worker_node_id` ASC.
#[must_use]
pub fn select_p2p_build_worker(request: &P2pBuildRouteRequest, workers: &[P2pWorkerCandidate]) -> P2pRouteDecision {
    if !is_valid_target_triple(&request.target_triple) {
        return P2pRouteDecision::Rejected(P2pRouteDenial::InvalidTargetTriple);
    }
    if workers.len() > MAX_ROUTE_WORKERS || request.required_input_digests.len() > MAX_ROUTE_INPUT_DIGESTS {
        return P2pRouteDecision::Rejected(P2pRouteDenial::BoundsExceeded);
    }

    let mut active_count: u32 = 0;
    let mut target_match_count: u32 = 0;
    let mut best: Option<(&P2pWorkerCandidate, u32)> = None;
    let requested = request.requested_capacity();

    for worker in workers {
        if worker.quarantined || request.excluded_workers.iter().any(|id| id == &worker.worker_node_id) {
            continue;
        }
        if worker.worker_node_id.is_empty() || worker.supported_targets.len() > MAX_WORKER_TARGETS {
            continue;
        }
        active_count = active_count.saturating_add(1);
        if !worker.supported_targets.iter().any(|target| target == &request.target_triple) {
            continue;
        }
        target_match_count = target_match_count.saturating_add(1);
        if reserve_capacity(worker.remaining_capacity(), requested).is_err() {
            continue;
        }
        let warm_matches = count_warm_input_matches(&request.required_input_digests, &worker.warm_input_digests);
        let replace = match best {
            None => true,
            Some((current, current_warm)) => is_better_worker(worker, warm_matches, current, current_warm),
        };
        if replace {
            best = Some((worker, warm_matches));
        }
    }

    debug_assert!(target_match_count <= active_count);
    if let Some((chosen, warm_input_matches)) = best {
        debug_assert!(chosen.supported_targets.iter().any(|t| t == &request.target_triple));
        return P2pRouteDecision::Selected {
            worker_node_id: chosen.worker_node_id.clone(),
            warm_input_matches,
            warm_output_cached: chosen.warm_output_cached,
        };
    }
    if active_count == 0 {
        P2pRouteDecision::Rejected(P2pRouteDenial::NoAvailableWorkers)
    } else if target_match_count == 0 {
        P2pRouteDecision::Rejected(P2pRouteDenial::NoCompatibleTarget)
    } else {
        P2pRouteDecision::Rejected(P2pRouteDenial::InsufficientCapacity)
    }
}

fn count_warm_input_matches(required: &[String], warm: &[String]) -> u32 {
    let mut matches: u32 = 0;
    for digest in required {
        if warm.iter().any(|candidate| candidate == digest) {
            matches = matches.saturating_add(1);
        }
    }
    debug_assert!(usize::try_from(matches).unwrap_or(usize::MAX) <= required.len());
    debug_assert!(required.len() <= MAX_ROUTE_INPUT_DIGESTS);
    matches
}

fn is_better_worker(
    candidate: &P2pWorkerCandidate,
    candidate_warm: u32,
    current: &P2pWorkerCandidate,
    current_warm: u32,
) -> bool {
    let candidate_key = (
        candidate.warm_output_cached,
        candidate_warm,
        candidate.remaining_cpu_units,
        candidate.remaining_memory_bytes,
    );
    let current_key = (
        current.warm_output_cached,
        current_warm,
        current.remaining_cpu_units,
        current.remaining_memory_bytes,
    );
    debug_assert!(!candidate.worker_node_id.is_empty());
    debug_assert!(!current.worker_node_id.is_empty());
    match candidate_key.cmp(&current_key) {
        core::cmp::Ordering::Greater => true,
        core::cmp::Ordering::Less => false,
        core::cmp::Ordering::Equal => candidate.worker_node_id < current.worker_node_id,
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn hex32(byte: u8) -> String {
        let nibble = match byte % 16 {
            0..=9 => (b'0' + (byte % 16)) as char,
            n => (b'a' + (n - 10)) as char,
        };
        core::iter::repeat_n(nibble, CANONICAL_HEX_32_LEN).collect()
    }

    fn hex64(byte: u8) -> String {
        let nibble = match byte % 16 {
            0..=9 => (b'0' + (byte % 16)) as char,
            n => (b'a' + (n - 10)) as char,
        };
        core::iter::repeat_n(nibble, CANONICAL_HEX_64_LEN).collect()
    }

    fn worker(
        id: &str,
        targets: &[&str],
        cpu: u32,
        mem: u64,
        warm_inputs: &[String],
        warm_output: bool,
    ) -> P2pWorkerCandidate {
        P2pWorkerCandidate {
            worker_node_id: id.to_string(),
            supported_targets: targets.iter().map(|t| (*t).to_string()).collect(),
            remaining_cpu_units: cpu,
            remaining_memory_bytes: mem,
            remaining_scratch_bytes: 10_000_000_000,
            warm_input_digests: warm_inputs.to_vec(),
            warm_output_cached: warm_output,
            quarantined: false,
        }
    }

    #[test]
    fn routes_by_target_triple_capacity_and_bao_cas_warmth() {
        let blob_a = hex32(1);
        let blob_b = hex32(2);
        let workers = vec![
            worker("aspen2-x86", &["x86_64-linux"], 16, 32_000_000_000, &[blob_a.clone()], false),
            worker("aspen3-x86-warm", &["x86_64-linux"], 8, 16_000_000_000, &[blob_a.clone(), blob_b.clone()], false),
            worker("britton-mac-pro", &["aarch64-linux"], 12, 32_000_000_000, &[], false),
            worker("britton-air", &["aarch64-darwin"], 8, 16_000_000_000, &[], false),
        ];

        // x86_64-linux prefers Bao CAS warmth (`aspen3-x86-warm`) over raw CPU count.
        let req_x86 = P2pBuildRouteRequest {
            target_triple: "x86_64-linux".to_string(),
            requested_cpu_units: 4,
            requested_memory_bytes: 4_000_000_000,
            requested_scratch_bytes: 1_000_000,
            required_input_digests: vec![blob_a.clone(), blob_b.clone()],
            excluded_workers: Vec::new(),
        };
        assert_eq!(select_p2p_build_worker(&req_x86, &workers), P2pRouteDecision::Selected {
            worker_node_id: "aspen3-x86-warm".to_string(),
            warm_input_matches: 2,
            warm_output_cached: false,
        });

        // aarch64-linux routes strictly to britton-mac-pro (never an x86_64 worker).
        let req_arm_linux = P2pBuildRouteRequest {
            target_triple: "aarch64-linux".to_string(),
            requested_cpu_units: 4,
            requested_memory_bytes: 4_000_000_000,
            requested_scratch_bytes: 1_000_000,
            required_input_digests: Vec::new(),
            excluded_workers: Vec::new(),
        };
        assert_eq!(select_p2p_build_worker(&req_arm_linux, &workers), P2pRouteDecision::Selected {
            worker_node_id: "britton-mac-pro".to_string(),
            warm_input_matches: 0,
            warm_output_cached: false,
        });

        // aarch64-darwin routes strictly to britton-air.
        let req_darwin = P2pBuildRouteRequest {
            target_triple: "aarch64-darwin".to_string(),
            requested_cpu_units: 4,
            requested_memory_bytes: 4_000_000_000,
            requested_scratch_bytes: 1_000_000,
            required_input_digests: Vec::new(),
            excluded_workers: Vec::new(),
        };
        assert_eq!(select_p2p_build_worker(&req_darwin, &workers), P2pRouteDecision::Selected {
            worker_node_id: "britton-air".to_string(),
            warm_input_matches: 0,
            warm_output_cached: false,
        });

        // Over-capacity request for aarch64-darwin fails closed with InsufficientCapacity.
        let req_too_big = P2pBuildRouteRequest {
            target_triple: "aarch64-darwin".to_string(),
            requested_cpu_units: 32,
            requested_memory_bytes: 4_000_000_000,
            requested_scratch_bytes: 1_000_000,
            required_input_digests: Vec::new(),
            excluded_workers: Vec::new(),
        };
        assert_eq!(
            select_p2p_build_worker(&req_too_big, &workers),
            P2pRouteDecision::Rejected(P2pRouteDenial::InsufficientCapacity)
        );

        // Unsupported target triple never selects any worker.
        let req_riscv = P2pBuildRouteRequest {
            target_triple: "riscv64-linux".to_string(),
            requested_cpu_units: 1,
            requested_memory_bytes: 1_024,
            requested_scratch_bytes: 1_024,
            required_input_digests: Vec::new(),
            excluded_workers: Vec::new(),
        };
        assert_eq!(
            select_p2p_build_worker(&req_riscv, &workers),
            P2pRouteDecision::Rejected(P2pRouteDenial::NoCompatibleTarget)
        );
    }

    #[test]
    fn receipt_v1_validates_structure_and_binds_all_fields_into_signing_preimage() {
        let receipt = RemoteBuildReceiptV1 {
            schema: REMOTE_BUILD_RECEIPT_V1_SCHEMA.to_string(),
            action_id: "action-hello-1".to_string(),
            input_digest: hex32(1),
            output_digest: hex32(2),
            worker_node_id: hex32(3),
            target_triple: "aarch64-linux".to_string(),
            cache_hit: false,
            duration_ms: 42,
            issued_unix_s: 1_700_000_000,
            signature_hex: hex64(4),
        };
        assert_eq!(validate_receipt_v1_structure(&receipt), Ok(()));
        let preimage_a = receipt_v1_signing_bytes(&receipt).expect("signing preimage");

        let mut mutated = receipt.clone();
        mutated.cache_hit = true;
        let preimage_b = receipt_v1_signing_bytes(&mutated).expect("mutated preimage");
        assert_ne!(preimage_a, preimage_b);

        let mut bad_sig = receipt.clone();
        bad_sig.signature_hex = "not-hex".to_string();
        assert_eq!(validate_receipt_v1_structure(&bad_sig), Err(RemoteP2pProtocolError::InvalidSignatureHex));

        let mut bad_target = receipt;
        bad_target.target_triple = "INVALID".to_string();
        assert_eq!(validate_receipt_v1_structure(&bad_target), Err(RemoteP2pProtocolError::InvalidTargetTriple));
    }
}
