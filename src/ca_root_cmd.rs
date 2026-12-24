//! Imperative shell for Layer 5 replicated 32-byte BLAKE3 CA control-plane roots
//! (`mantle root {set, get, sync}`).
//!
//! Stores immutable envelope history at `/v1/cas/objects/<envelope_digest>` and
//! atomically updates deterministic slot pointers at `/v1/cas/abi-meta/<slot_key>.json`
//! across local and fleet Aspen CAS endpoints (HTTP Tailscale/loopback and Iroh QUIC).

use std::collections::BTreeSet;
use std::io::Read;
use std::io::Write;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache::cas_iroh::CasIrohClient;
use crunch_rust_cache::cas_iroh::IrohCasTransport;
use crunch_rust_cache::load_fleet_cas_peers;
use crunch_rust_cache::load_ucan_token_from_env;
use crunch_rust_cache_core::ca_roots::CA_ROOT_POINTER_SCHEMA;
use crunch_rust_cache_core::ca_roots::CaRootAdvanceInput;
use crunch_rust_cache_core::ca_roots::CaRootPointer;
use crunch_rust_cache_core::ca_roots::MAX_CONVERGENCE_CANDIDATES;
use crunch_rust_cache_core::ca_roots::MAX_ROOT_POINTER_JSON_BYTES;
use crunch_rust_cache_core::ca_roots::RootName;
use crunch_rust_cache_core::ca_roots::build_next_root_pointer;
use crunch_rust_cache_core::ca_roots::derive_root_slot_key;
use crunch_rust_cache_core::ca_roots::parse_root_pointer_json;
use crunch_rust_cache_core::ca_roots::select_converged_root;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::CasPeerEndpoint;
use crunch_rust_cache_core::cas_http::DEFAULT_CAS_IROH_PORT;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::IROH_ENDPOINT_ID_BYTES;
use crunch_rust_cache_core::cas_http::IROH_URI_SCHEME;
use crunch_rust_cache_core::cas_http::MAX_HTTP_HEADER_BYTES;
use crunch_rust_cache_core::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache_core::cas_http::validate_cas_bind_addr;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Schema for `mantle root sync` JSON convergence reports.
pub const CA_ROOT_SYNC_REPORT_SCHEMA: &str = "mantle.ca-root-sync-report.v1";

/// Default local Aspen CAS HTTP URL.
pub const DEFAULT_CA_ROOT_CAS_URL: &str = "http://127.0.0.1:7780";

const DEFAULT_IO_TIMEOUT_MS: u64 = 10_000;
const HEADER_TERMINATOR: &[u8] = b"\r\n\r\n";
const MAX_CLI_ARGS: usize = 256;
const MAX_HTTP_RESPONSE_BYTES: usize = 65_536;
const READ_CHUNK_BYTES: usize = 4_096;

/// Request payload for `mantle root set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaRootSetRequest {
    pub name: String,
    pub root_blake3: String,
    pub host: String,
    pub kiln_fence: u64,
    pub cas_url: String,
    pub timestamp_ms: Option<u64>,
}

/// Request payload for `mantle root get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaRootGetRequest {
    pub name: String,
    pub cas_url: String,
}

/// Request payload for `mantle root sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaRootSyncRequest {
    pub name: String,
    pub cas_url: String,
    pub peer_urls: Vec<String>,
    pub peers_file: Option<PathBuf>,
}

/// JSON output emitted by `mantle root set` and `mantle root get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaRootPointerResponse {
    #[serde(flatten)]
    pub pointer: CaRootPointer,
    pub slot_key: String,
    pub slot_path: String,
    pub object_path: String,
    pub cas_url: String,
}

/// Per-endpoint status included in [`CaRootSyncReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaRootEndpointStatus {
    pub endpoint: String,
    pub is_reachable: bool,
    pub observed_generation: Option<u64>,
    pub is_updated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// JSON convergence report emitted by `mantle root sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaRootSyncReport {
    pub schema: String,
    pub name: String,
    pub slot_key: String,
    pub converged: bool,
    pub winning_generation: Option<u64>,
    pub winning_root: Option<String>,
    pub winning_envelope_digest: Option<String>,
    pub winning_kiln_fence: Option<u64>,
    pub peers_checked: u64,
    pub peers_updated: u64,
    pub peers_unreachable: u64,
    pub endpoints: Vec<CaRootEndpointStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedRootCommand {
    Help,
    Set { req: CaRootSetRequest, is_json: bool },
    Get { req: CaRootGetRequest, is_json: bool },
    Sync { req: CaRootSyncRequest, is_json: bool },
}

#[derive(Debug, Clone)]
enum CasRootEndpoint {
    Http {
        label: String,
        addr: SocketAddrV4,
        prefix: String,
    },
    Iroh {
        label: String,
        endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
        alpn: String,
        direct_addr: Option<SocketAddr>,
    },
}

impl CasRootEndpoint {
    fn label(&self) -> &str {
        match self {
            Self::Http { label, .. } | Self::Iroh { label, .. } => label,
        }
    }

    fn parse_url(raw: &str) -> Result<Self, RunError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RunError::Internal("ca-root-empty-cas-url".to_string()));
        }
        if trimmed.starts_with(IROH_URI_SCHEME) {
            let parsed = CasPeerEndpoint::parse(trimmed)
                .map_err(|err| RunError::Internal(format!("ca-root-invalid-iroh-url:{trimmed}:{err}")))?;
            match parsed {
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
                    return Ok(Self::Iroh {
                        label: trimmed.to_string(),
                        endpoint_id,
                        alpn: alpn.to_string(),
                        direct_addr: None,
                    });
                }
                CasPeerEndpoint::HttpTailnet { .. } => {
                    return Err(RunError::Internal(format!("ca-root-unexpected-endpoint-kind:{trimmed}")));
                }
            }
        }
        let (addr, prefix) = parse_peer_http_endpoint(trimmed)
            .map_err(|err| RunError::Internal(format!("ca-root-invalid-http-url:{trimmed}:{err}")))?;
        let validated = validate_cas_bind_addr(SocketAddr::V4(addr))
            .map_err(|err| RunError::Internal(format!("ca-root-disallowed-http-addr:{trimmed}:{err}")))?;
        assert_eq!(validated, addr);
        Ok(Self::Http {
            label: trimmed.trim_end_matches('/').to_string(),
            addr: validated,
            prefix,
        })
    }

    fn get_slot_bytes(&self, slot_key: &str, timeout: Duration) -> Result<Option<Vec<u8>>, RunError> {
        let path = CasKeyedNamespace::AbiMeta.canonical_path(slot_key);
        match self {
            Self::Http { addr, prefix, .. } => {
                let full_path = join_http_prefix(prefix, &path);
                let (status, body) = send_http_request(*addr, "GET", &full_path, &[], None, timeout)?;
                if status == 404 {
                    return Ok(None);
                }
                if status != 200 {
                    return Err(RunError::Build(format!(
                        "ca-root-get-slot-status:{status}:{}",
                        String::from_utf8_lossy(&body)
                    )));
                }
                Ok(Some(body))
            }
            Self::Iroh {
                endpoint_id,
                alpn,
                direct_addr,
                ..
            } => {
                let client = build_iroh_client(*endpoint_id, *direct_addr, timeout)?;
                client
                    .get_keyed_json(endpoint_id, alpn, CasKeyedNamespace::AbiMeta, slot_key)
                    .map_err(|err| RunError::Build(format!("ca-root-iroh-get-slot:{err}")))
            }
        }
    }

    fn put_envelope_and_slot(
        &self,
        slot_key: &str,
        pointer: &CaRootPointer,
        timeout: Duration,
    ) -> Result<(), RunError> {
        let payload_bytes = pointer
            .canonical_payload_bytes()
            .map_err(|err| RunError::Internal(format!("ca-root-encode-payload:{err}")))?;
        let object_id = CasObjectId::parse(&pointer.envelope_digest)
            .map_err(|err| RunError::Internal(format!("ca-root-invalid-envelope-digest:{err}")))?;
        let pointer_bytes =
            serde_json::to_vec(pointer).map_err(|err| RunError::Internal(format!("ca-root-encode-pointer:{err}")))?;
        let max_bytes = usize::try_from(MAX_ROOT_POINTER_JSON_BYTES).unwrap_or(16_384);
        assert!(payload_bytes.len() <= max_bytes);
        assert!(pointer_bytes.len() <= max_bytes);

        match self {
            Self::Http { addr, prefix, .. } => {
                let auth_header = resolve_optional_http_auth_header()?;
                let obj_path = join_http_prefix(prefix, &object_id.object_path());
                let (obj_status, obj_body) =
                    send_http_request(*addr, "PUT", &obj_path, &payload_bytes, auth_header.as_deref(), timeout)?;
                if obj_status != 200 && obj_status != 201 {
                    return Err(RunError::Build(format!(
                        "ca-root-put-object-status:{obj_status}:{}",
                        String::from_utf8_lossy(&obj_body)
                    )));
                }
                let slot_path = join_http_prefix(prefix, &CasKeyedNamespace::AbiMeta.canonical_path(slot_key));
                let (slot_status, slot_body) =
                    send_http_request(*addr, "PUT", &slot_path, &pointer_bytes, auth_header.as_deref(), timeout)?;
                if slot_status != 200 && slot_status != 201 {
                    return Err(RunError::Build(format!(
                        "ca-root-put-slot-status:{slot_status}:{}",
                        String::from_utf8_lossy(&slot_body)
                    )));
                }
                Ok(())
            }
            Self::Iroh {
                endpoint_id,
                alpn,
                direct_addr,
                ..
            } => {
                let client = build_iroh_client(*endpoint_id, *direct_addr, timeout)?;
                client
                    .put_object(endpoint_id, alpn, &object_id, &payload_bytes)
                    .map_err(|err| RunError::Build(format!("ca-root-iroh-put-object:{err}")))?;
                client
                    .put_keyed_json(endpoint_id, alpn, CasKeyedNamespace::AbiMeta, slot_key, &pointer_bytes)
                    .map_err(|err| RunError::Build(format!("ca-root-iroh-put-slot:{err}")))?;
                Ok(())
            }
        }
    }
}

/// Fast-path CLI dispatcher for `mantle [--json] root {set, get, sync}`.
pub(crate) fn try_dispatch_ca_root_main() -> Option<ExitCode> {
    let raw_args: Vec<String> = std::env::args().skip(1).take(MAX_CLI_ARGS).collect();
    let (is_leading_json, tail) = strip_leading_root_prefix(&raw_args)?;
    let parsed = match parse_root_command_args(tail, is_leading_json) {
        Ok(cmd) => cmd,
        Err(err) => {
            emit_error(&err, is_leading_json || tail.iter().any(|tok| tok == "--json"));
            return Some(err.exit_code());
        }
    };
    Some(execute_parsed_command(parsed))
}

fn strip_leading_root_prefix(raw_args: &[String]) -> Option<(bool, &[String])> {
    let mut index = 0usize;
    let mut is_leading_json = false;
    if raw_args.get(index).map(String::as_str) == Some("--json") {
        is_leading_json = true;
        index = index.saturating_add(1);
    }
    if raw_args.get(index).map(String::as_str) != Some("root") {
        return None;
    }
    Some((is_leading_json, &raw_args[index.saturating_add(1)..]))
}

fn execute_parsed_command(command: ParsedRootCommand) -> ExitCode {
    match command {
        ParsedRootCommand::Help => {
            println!("{}", root_usage_text());
            ExitCode::from(0)
        }
        ParsedRootCommand::Set { req, is_json } => match run_ca_root_set(&req) {
            Ok(resp) => print_json_stdout(&resp, is_json),
            Err(err) => {
                emit_error(&err, is_json);
                err.exit_code()
            }
        },
        ParsedRootCommand::Get { req, is_json } => match run_ca_root_get(&req) {
            Ok(resp) => print_json_stdout(&resp, is_json),
            Err(err) => {
                emit_error(&err, is_json);
                err.exit_code()
            }
        },
        ParsedRootCommand::Sync { req, is_json } => match run_ca_root_sync(&req) {
            Ok(report) => print_json_stdout(&report, is_json),
            Err(err) => {
                emit_error(&err, is_json);
                err.exit_code()
            }
        },
    }
}

/// Advance a named 32-byte CA root pointer monotonically on `<cas-url>`.
pub fn run_ca_root_set(req: &CaRootSetRequest) -> Result<CaRootPointerResponse, RunError> {
    let root_name = RootName::parse(&req.name).map_err(|err| RunError::Eval(err.to_string()))?;
    let slot_key = derive_root_slot_key(&root_name);
    let endpoint = CasRootEndpoint::parse_url(&req.cas_url)?;
    let timeout = Duration::from_millis(DEFAULT_IO_TIMEOUT_MS);

    let current = fetch_verified_slot(&endpoint, &root_name, &slot_key, timeout)?;
    let timestamp_ms = req.timestamp_ms.unwrap_or_else(current_epoch_ms);
    let advance_input = CaRootAdvanceInput {
        name: root_name.clone(),
        root_blake3: req.root_blake3.clone(),
        kiln_fence: req.kiln_fence,
        host: req.host.clone(),
        timestamp_ms,
    };
    let next_pointer =
        build_next_root_pointer(current.as_ref(), &advance_input).map_err(|err| RunError::Build(err.to_string()))?;

    endpoint.put_envelope_and_slot(&slot_key, &next_pointer, timeout)?;

    assert_eq!(next_pointer.schema, CA_ROOT_POINTER_SCHEMA);
    assert_eq!(next_pointer.name, root_name.as_str());
    Ok(build_pointer_response(next_pointer, slot_key, endpoint.label().to_string()))
}

/// Fetch and cryptographically verify the current root pointer for `--name` from `<cas-url>`.
pub fn run_ca_root_get(req: &CaRootGetRequest) -> Result<CaRootPointerResponse, RunError> {
    let root_name = RootName::parse(&req.name).map_err(|err| RunError::Eval(err.to_string()))?;
    let slot_key = derive_root_slot_key(&root_name);
    let endpoint = CasRootEndpoint::parse_url(&req.cas_url)?;
    let timeout = Duration::from_millis(DEFAULT_IO_TIMEOUT_MS);

    let pointer = fetch_verified_slot(&endpoint, &root_name, &slot_key, timeout)?
        .ok_or_else(|| RunError::Build(format!("ca-root-not-found:{}", root_name.as_str())))?;

    assert_eq!(pointer.schema, CA_ROOT_POINTER_SCHEMA);
    assert_eq!(pointer.name, root_name.as_str());
    Ok(build_pointer_response(pointer, slot_key, endpoint.label().to_string()))
}

/// Query local + peer Aspen CAS endpoints, resolve the deterministic converged highest-generation
/// root pointer, and replicate it to every lagging reachable endpoint.
pub fn run_ca_root_sync(req: &CaRootSyncRequest) -> Result<CaRootSyncReport, RunError> {
    let root_name = RootName::parse(&req.name).map_err(|err| RunError::Eval(err.to_string()))?;
    let slot_key = derive_root_slot_key(&root_name);
    let endpoints = collect_sync_endpoints(req)?;
    let max_candidates = usize::try_from(MAX_CONVERGENCE_CANDIDATES).unwrap_or(256);
    if endpoints.len() > max_candidates {
        return Err(RunError::Eval(format!("ca-root-too-many-sync-endpoints:{}>{max_candidates}", endpoints.len())));
    }

    let timeout = Duration::from_millis(DEFAULT_IO_TIMEOUT_MS);
    let mut observations: Vec<Option<CaRootPointer>> = Vec::with_capacity(endpoints.len());
    let mut statuses: Vec<CaRootEndpointStatus> = Vec::with_capacity(endpoints.len());
    let mut verified_candidates: Vec<CaRootPointer> = Vec::new();
    let mut peers_unreachable: u64 = 0;

    for endpoint in &endpoints {
        match fetch_verified_slot(endpoint, &root_name, &slot_key, timeout) {
            Ok(Some(ptr)) => {
                let gen_num = ptr.generation;
                verified_candidates.push(ptr.clone());
                observations.push(Some(ptr));
                statuses.push(CaRootEndpointStatus {
                    endpoint: endpoint.label().to_string(),
                    is_reachable: true,
                    observed_generation: Some(gen_num),
                    is_updated: false,
                    error: None,
                });
            }
            Ok(None) => {
                observations.push(None);
                statuses.push(CaRootEndpointStatus {
                    endpoint: endpoint.label().to_string(),
                    is_reachable: true,
                    observed_generation: None,
                    is_updated: false,
                    error: None,
                });
            }
            Err(err) => {
                if is_integrity_error(&err) {
                    return Err(err);
                }
                peers_unreachable = peers_unreachable.saturating_add(1);
                observations.push(None);
                statuses.push(CaRootEndpointStatus {
                    endpoint: endpoint.label().to_string(),
                    is_reachable: false,
                    observed_generation: None,
                    is_updated: false,
                    error: Some(err.message().to_string()),
                });
            }
        }
    }

    let peers_checked = u64::try_from(endpoints.len()).unwrap_or(u64::MAX);
    if peers_unreachable == peers_checked {
        return Err(RunError::Build(format!(
            "ca-root-sync-all-endpoints-unreachable:name={}:checked={peers_checked}",
            root_name.as_str()
        )));
    }

    let winner = select_converged_root(&verified_candidates).map_err(|err| RunError::Build(err.to_string()))?;
    let (peers_updated, is_all_pushed) =
        replicate_winner_to_lagging(&endpoints, &observations, &mut statuses, winner.as_ref(), &slot_key, timeout);

    let report = CaRootSyncReport {
        schema: CA_ROOT_SYNC_REPORT_SCHEMA.to_string(),
        name: root_name.as_str().to_string(),
        slot_key,
        converged: is_all_pushed,
        winning_generation: winner.as_ref().map(|ptr| ptr.generation),
        winning_root: winner.as_ref().map(|ptr| ptr.root_blake3.clone()),
        winning_envelope_digest: winner.as_ref().map(|ptr| ptr.envelope_digest.clone()),
        winning_kiln_fence: winner.as_ref().map(|ptr| ptr.kiln_fence),
        peers_checked,
        peers_updated,
        peers_unreachable,
        endpoints: statuses,
    };

    assert_eq!(report.peers_checked, peers_checked);
    assert!(report.peers_updated <= report.peers_checked);
    if !report.converged {
        return Err(RunError::Build(format!(
            "ca-root-sync-incomplete:name={}:updated={}:checked={}",
            report.name, report.peers_updated, report.peers_checked
        )));
    }
    Ok(report)
}

fn replicate_winner_to_lagging(
    endpoints: &[CasRootEndpoint],
    observations: &[Option<CaRootPointer>],
    statuses: &mut [CaRootEndpointStatus],
    winner: Option<&CaRootPointer>,
    slot_key: &str,
    timeout: Duration,
) -> (u64, bool) {
    let Some(winning_ptr) = winner else {
        return (0, true);
    };
    let mut peers_updated: u64 = 0;
    let mut is_all_pushed = true;

    for idx in 0..endpoints.len() {
        if !statuses[idx].is_reachable {
            continue;
        }
        let needs_update = observations[idx].as_ref() != Some(winning_ptr);
        if !needs_update {
            continue;
        }
        if let Some(current_ptr) = observations[idx].as_ref() {
            let is_non_regressing = winning_ptr.generation > current_ptr.generation
                || (winning_ptr.generation == current_ptr.generation
                    && winning_ptr.kiln_fence >= current_ptr.kiln_fence);
            assert!(is_non_regressing);
        }
        match endpoints[idx].put_envelope_and_slot(slot_key, winning_ptr, timeout) {
            Ok(()) => {
                statuses[idx].is_updated = true;
                peers_updated = peers_updated.saturating_add(1);
            }
            Err(err) => {
                statuses[idx].error = Some(err.message().to_string());
                is_all_pushed = false;
            }
        }
    }
    (peers_updated, is_all_pushed)
}

fn collect_sync_endpoints(req: &CaRootSyncRequest) -> Result<Vec<CasRootEndpoint>, RunError> {
    let mut endpoints: Vec<CasRootEndpoint> = Vec::new();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();

    let local = CasRootEndpoint::parse_url(&req.cas_url)?;
    if seen_labels.insert(local.label().to_string()) {
        endpoints.push(local);
    }

    for peer_url in &req.peer_urls {
        let ep = CasRootEndpoint::parse_url(peer_url)?;
        if seen_labels.insert(ep.label().to_string()) {
            endpoints.push(ep);
        }
    }

    if let Some(peers_path) = req.peers_file.as_deref() {
        let manifest = load_fleet_cas_peers(peers_path)
            .map_err(|err| RunError::Internal(format!("ca-root-load-peers-file:{}:{err}", peers_path.display())))?;
        for peer in &manifest.peers {
            let ep = parse_manifest_peer_endpoint(peer)?;
            if seen_labels.insert(ep.label().to_string()) {
                endpoints.push(ep);
            }
        }
    }

    assert!(!endpoints.is_empty());
    assert_eq!(endpoints.len(), seen_labels.len());
    Ok(endpoints)
}

fn parse_manifest_peer_endpoint(
    peer: &crunch_rust_cache_core::fleet_peers::FleetCasPeer,
) -> Result<CasRootEndpoint, RunError> {
    if peer.cache_endpoint.starts_with(IROH_URI_SCHEME) {
        let parsed = CasPeerEndpoint::parse(&peer.cache_endpoint)
            .map_err(|err| RunError::Internal(format!("ca-root-invalid-manifest-iroh:{}:{err}", peer.host)))?;
        let ip: IpAddr = peer
            .address
            .parse()
            .map_err(|err| RunError::Internal(format!("ca-root-invalid-manifest-ip:{}:{err}", peer.host)))?;
        let port = peer.iroh_port.unwrap_or(DEFAULT_CAS_IROH_PORT);
        let direct_addr = SocketAddr::new(ip, port);
        match parsed {
            CasPeerEndpoint::Iroh { endpoint_id, alpn } => Ok(CasRootEndpoint::Iroh {
                label: peer.cache_endpoint.clone(),
                endpoint_id,
                alpn: if alpn.is_empty() {
                    IROH_CAS_ALPN.to_string()
                } else {
                    alpn.to_string()
                },
                direct_addr: Some(direct_addr),
            }),
            CasPeerEndpoint::HttpTailnet { .. } => {
                Err(RunError::Internal(format!("ca-root-unexpected-manifest-endpoint:{}", peer.host)))
            }
        }
    } else {
        CasRootEndpoint::parse_url(&peer.cache_endpoint)
    }
}

fn fetch_verified_slot(
    endpoint: &CasRootEndpoint,
    expected_name: &RootName,
    slot_key: &str,
    timeout: Duration,
) -> Result<Option<CaRootPointer>, RunError> {
    let Some(bytes) = endpoint.get_slot_bytes(slot_key, timeout)? else {
        return Ok(None);
    };
    let pointer = parse_root_pointer_json(&bytes).map_err(|err| RunError::Build(err.to_string()))?;
    if pointer.name != expected_name.as_str() {
        return Err(RunError::Build(format!(
            "ca-root-name-mismatch:expected={}:actual={}",
            expected_name.as_str(),
            pointer.name
        )));
    }
    assert_eq!(pointer.name, expected_name.as_str());
    assert!(pointer.generation >= 1);
    Ok(Some(pointer))
}

fn is_integrity_error(err: &RunError) -> bool {
    let msg = err.message();
    msg.starts_with("ca-root-digest-mismatch:")
        || msg.starts_with("ca-root-invalid-")
        || msg.starts_with("ca-root-name-mismatch:")
        || msg.starts_with("ca-root-prev-digest-mismatch:")
        || msg.starts_with("ca-root-payload-too-large:")
}

fn build_pointer_response(pointer: CaRootPointer, slot_key: String, cas_url: String) -> CaRootPointerResponse {
    let slot_path = CasKeyedNamespace::AbiMeta.canonical_path(&slot_key);
    let object_path = format!("/v1/cas/objects/{}", pointer.envelope_digest);
    CaRootPointerResponse {
        pointer,
        slot_key,
        slot_path,
        object_path,
        cas_url,
    }
}

fn build_iroh_client(
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
    direct_addr: Option<SocketAddr>,
    _timeout: Duration,
) -> Result<CasIrohClient, RunError> {
    let client = CasIrohClient::with_default_timeout()
        .map_err(|err| RunError::Internal(format!("ca-root-iroh-client-init:{err}")))?;
    if let Some(addr) = direct_addr {
        client
            .register_peer(endpoint_id, addr)
            .map_err(|err| RunError::Internal(format!("ca-root-iroh-register-peer:{err}")))?;
    }
    Ok(client)
}

fn join_http_prefix(prefix: &str, path: &str) -> String {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        path.to_string()
    } else {
        format!("{trimmed}{path}")
    }
}

fn resolve_optional_http_auth_header() -> Result<Option<String>, RunError> {
    if let Some(ucan) =
        load_ucan_token_from_env().map_err(|err| RunError::Build(format!("ca-root-ucan-token:{err}")))?
    {
        return Ok(Some(format!("Authorization: Ucan {ucan}\r\n")));
    }
    if let Ok(bearer) = std::env::var("MANTLE_CAS_BEARER_TOKEN") {
        let trimmed = bearer.trim();
        if !trimmed.is_empty() {
            return Ok(Some(format!("Authorization: Bearer {trimmed}\r\n")));
        }
    }
    Ok(None)
}

fn send_http_request(
    addr: SocketAddrV4,
    method: &str,
    path: &str,
    body: &[u8],
    auth_header: Option<&str>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), RunError> {
    let mut stream = TcpStream::connect_timeout(&SocketAddr::V4(addr), timeout)
        .map_err(|err| RunError::Build(format!("ca-root-http-connect:{addr}:{err}")))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| RunError::Internal(format!("ca-root-http-read-timeout:{err}")))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| RunError::Internal(format!("ca-root-http-write-timeout:{err}")))?;

    let auth_line = auth_header.unwrap_or("");
    let request_head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request_head.as_bytes())
        .map_err(|err| RunError::Build(format!("ca-root-http-write-head:{addr}:{err}")))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|err| RunError::Build(format!("ca-root-http-write-body:{addr}:{err}")))?;
    }
    stream.flush().map_err(|err| RunError::Build(format!("ca-root-http-flush:{addr}:{err}")))?;

    read_bounded_http_response(&mut stream, timeout)
}

fn read_bounded_http_response(stream: &mut TcpStream, timeout: Duration) -> Result<(u16, Vec<u8>), RunError> {
    let deadline = Instant::now() + timeout;
    let mut raw = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    let mut header_end: Option<usize> = None;

    while header_end.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RunError::Build("ca-root-http-timeout-headers".to_string()));
        }
        let read_bytes =
            stream.read(&mut chunk).map_err(|err| RunError::Build(format!("ca-root-http-read-headers:{err}")))?;
        if read_bytes == 0 {
            return Err(RunError::Build("ca-root-http-eof-in-headers".to_string()));
        }
        raw.extend_from_slice(&chunk[..read_bytes]);
        if let Some(pos) = find_header_terminator(&raw) {
            header_end = Some(pos);
        } else if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err(RunError::Build("ca-root-http-headers-too-large".to_string()));
        }
    }

    let head_end_idx = header_end.ok_or_else(|| RunError::Internal("ca-root-http-missing-header-end".to_string()))?;
    let head_str = std::str::from_utf8(&raw[..head_end_idx])
        .map_err(|_| RunError::Build("ca-root-http-non-utf8-headers".to_string()))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| RunError::Build("ca-root-http-empty-response".to_string()))?;
    let status_code = parse_http_status(status_line)?;
    let content_length = parse_http_content_length(lines)?;

    let body_start = head_end_idx.saturating_add(HEADER_TERMINATOR.len());
    let mut body = raw[body_start..].to_vec();
    let max_body = content_length.unwrap_or(MAX_HTTP_RESPONSE_BYTES);
    if max_body > MAX_HTTP_RESPONSE_BYTES {
        return Err(RunError::Build(format!("ca-root-http-body-too-large:{max_body}>{MAX_HTTP_RESPONSE_BYTES}")));
    }

    while body.len() < max_body {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RunError::Build("ca-root-http-timeout-body".to_string()));
        }
        let read_bytes =
            stream.read(&mut chunk).map_err(|err| RunError::Build(format!("ca-root-http-read-body:{err}")))?;
        if read_bytes == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read_bytes]);
        if body.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(RunError::Build(format!(
                "ca-root-http-body-too-large:{}>{MAX_HTTP_RESPONSE_BYTES}",
                body.len()
            )));
        }
    }

    if let Some(expected_len) = content_length {
        if body.len() < expected_len {
            return Err(RunError::Build(format!("ca-root-http-truncated-body:{}<{expected_len}", body.len())));
        }
        body.truncate(expected_len);
    }

    assert!(status_code >= 100);
    assert!(body.len() <= MAX_HTTP_RESPONSE_BYTES);
    Ok((status_code, body))
}

fn find_header_terminator(bytes: &[u8]) -> Option<usize> {
    bytes.windows(HEADER_TERMINATOR.len()).position(|window| window == HEADER_TERMINATOR)
}

fn parse_http_status(status_line: &str) -> Result<u16, RunError> {
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(RunError::Build(format!("ca-root-http-invalid-status-line:{status_line}")));
    }
    code_str
        .parse::<u16>()
        .map_err(|_| RunError::Build(format!("ca-root-http-invalid-status-code:{code_str}")))
}

fn parse_http_content_length<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Option<usize>, RunError> {
    let mut found: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = val
                .trim()
                .parse::<usize>()
                .map_err(|_| RunError::Build(format!("ca-root-http-invalid-content-length:{val}")))?;
            found = Some(parsed);
        }
    }
    Ok(found)
}

fn default_cas_url() -> String {
    match std::env::var("MANTLE_CAS_URL") {
        Ok(val) if !val.trim().is_empty() => val.trim().to_string(),
        _ => DEFAULT_CA_ROOT_CAS_URL.to_string(),
    }
}

fn current_epoch_ms() -> u64 {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis()).unwrap_or(0);
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn parse_root_command_args(args: &[String], is_leading_json: bool) -> Result<ParsedRootCommand, RunError> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Ok(ParsedRootCommand::Help);
    };
    let rest = &args[1..];
    match subcmd {
        "-h" | "--help" | "help" => Ok(ParsedRootCommand::Help),
        "set" => parse_set_args(rest, is_leading_json),
        "get" => parse_get_args(rest, is_leading_json),
        "sync" => parse_sync_args(rest, is_leading_json),
        other => Err(RunError::Eval(format!("unknown `mantle root` subcommand `{other}` (expected: set, get, sync)"))),
    }
}

fn parse_set_args(args: &[String], is_leading_json: bool) -> Result<ParsedRootCommand, RunError> {
    let mut name: Option<String> = None;
    let mut root_blake3: Option<String> = None;
    let mut host: Option<String> = None;
    let mut kiln_fence: u64 = 0;
    let mut cas_url = default_cas_url();
    let mut is_json = is_leading_json;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(ParsedRootCommand::Help);
        }
        if tok == "--json" {
            is_json = true;
            idx = idx.saturating_add(1);
            continue;
        }
        let (flag, val, step) = parse_flag_value(args, idx)?;
        match flag {
            "--name" => name = Some(val.to_string()),
            "--root" => root_blake3 = Some(val.to_string()),
            "--host" => host = Some(val.to_string()),
            "--fence" => {
                kiln_fence =
                    val.parse::<u64>().map_err(|_| RunError::Eval(format!("invalid --fence value `{val}`")))?;
            }
            "--cas-url" => cas_url = val.to_string(),
            other => return Err(RunError::Eval(format!("unknown flag for `mantle root set`: `{other}`"))),
        }
        idx = idx.saturating_add(step);
    }

    let req = CaRootSetRequest {
        name: name.ok_or_else(|| RunError::Eval("`mantle root set` requires --name <root-name>".to_string()))?,
        root_blake3: root_blake3
            .ok_or_else(|| RunError::Eval("`mantle root set` requires --root <64-hex>".to_string()))?,
        host: host.ok_or_else(|| RunError::Eval("`mantle root set` requires --host <host>".to_string()))?,
        kiln_fence,
        cas_url,
        timestamp_ms: None,
    };
    Ok(ParsedRootCommand::Set { req, is_json })
}

fn parse_get_args(args: &[String], is_leading_json: bool) -> Result<ParsedRootCommand, RunError> {
    let mut name: Option<String> = None;
    let mut cas_url = default_cas_url();
    let mut is_json = is_leading_json;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(ParsedRootCommand::Help);
        }
        if tok == "--json" {
            is_json = true;
            idx = idx.saturating_add(1);
            continue;
        }
        let (flag, val, step) = parse_flag_value(args, idx)?;
        match flag {
            "--name" => name = Some(val.to_string()),
            "--cas-url" => cas_url = val.to_string(),
            other => return Err(RunError::Eval(format!("unknown flag for `mantle root get`: `{other}`"))),
        }
        idx = idx.saturating_add(step);
    }

    let req = CaRootGetRequest {
        name: name.ok_or_else(|| RunError::Eval("`mantle root get` requires --name <root-name>".to_string()))?,
        cas_url,
    };
    Ok(ParsedRootCommand::Get { req, is_json })
}

fn parse_sync_args(args: &[String], is_leading_json: bool) -> Result<ParsedRootCommand, RunError> {
    let mut name: Option<String> = None;
    let mut cas_url = default_cas_url();
    let mut peer_urls: Vec<String> = Vec::new();
    let mut peers_file: Option<PathBuf> = None;
    let mut is_json = is_leading_json;
    let mut idx = 0usize;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "-h" || tok == "--help" {
            return Ok(ParsedRootCommand::Help);
        }
        if tok == "--json" {
            is_json = true;
            idx = idx.saturating_add(1);
            continue;
        }
        let (flag, val, step) = parse_flag_value(args, idx)?;
        match flag {
            "--name" => name = Some(val.to_string()),
            "--cas-url" => cas_url = val.to_string(),
            "--peer-url" => peer_urls.push(val.to_string()),
            "--peers-file" => peers_file = Some(PathBuf::from(val)),
            other => return Err(RunError::Eval(format!("unknown flag for `mantle root sync`: `{other}`"))),
        }
        idx = idx.saturating_add(step);
    }

    let req = CaRootSyncRequest {
        name: name.ok_or_else(|| RunError::Eval("`mantle root sync` requires --name <root-name>".to_string()))?,
        cas_url,
        peer_urls,
        peers_file,
    };
    Ok(ParsedRootCommand::Sync { req, is_json })
}

fn parse_flag_value<'a>(args: &'a [String], idx: usize) -> Result<(&'a str, &'a str, usize), RunError> {
    let tok = args[idx].as_str();
    if let Some((flag, val)) = tok.split_once('=') {
        return Ok((flag, val, 1));
    }
    let next_idx = idx.saturating_add(1);
    let Some(val) = args.get(next_idx).map(String::as_str) else {
        return Err(RunError::Eval(format!("missing value for flag `{tok}`")));
    };
    Ok((tok, val, 2))
}

fn print_json_stdout<T: Serialize>(value: &T, is_pretty: bool) -> ExitCode {
    let encoded = if is_pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    match encoded {
        Ok(text) => {
            println!("{text}");
            ExitCode::from(0)
        }
        Err(err) => {
            eprintln!("error: failed to serialize CA root JSON output: {err}");
            ExitCode::from(3)
        }
    }
}

fn emit_error(err: &RunError, is_json: bool) {
    let rendered = if is_json { err.format_json() } else { err.format_human() };
    if !rendered.is_empty() {
        eprintln!("{rendered}");
    }
}

fn root_usage_text() -> &'static str {
    "Usage:
  mantle root set  --name <root-name> --root <64-hex> --host <host> [--fence <u64>] [--cas-url <url>] [--json]
  mantle root get  --name <root-name> [--cas-url <url>] [--json]
  mantle root sync --name <root-name> [--cas-url <url>] [--peer-url <url>]... [--peers-file <path>] [--json]"
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crunch_rust_cache::cas_server::CasHttpClient;
    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_PEERS_SCHEMA;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_STORE_PREFIX;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_TAILSCALE_ONLY;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeer;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;
    use tempfile::TempDir;

    use super::*;

    fn hex_root(tag: &[u8]) -> String {
        blake3::hash(tag).to_hex().to_string()
    }

    fn spawn_loopback_cas() -> (TempDir, crunch_rust_cache::cas_server::CasServerHandle, String) {
        let dir = TempDir::new().expect("temp cas dir");
        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), dir.path().to_path_buf())
            .expect("bind loopback cas");
        let handle = server.spawn().expect("spawn loopback cas");
        let url = format!("http://{}", handle.local_addr());
        (dir, handle, url)
    }

    #[test]
    fn monotonic_set_gen1_gen2_gen3_and_immutable_history_objects() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_dir, server, cas_url) = spawn_loopback_cas();
        let client = CasHttpClient::new(Duration::from_secs(5));
        let server_addr = SocketAddr::V4(server.local_addr());

        let r1 = run_ca_root_set(&CaRootSetRequest {
            name: "pathinfo-root".to_string(),
            root_blake3: hex_root(b"root-v1"),
            host: "aspen2".to_string(),
            kiln_fence: 1,
            cas_url: cas_url.clone(),
            timestamp_ms: Some(10_000),
        })
        .expect("gen 1 set must succeed");
        assert_eq!(r1.pointer.generation, 1);
        assert_eq!(r1.pointer.prev_envelope_digest, None);

        let r2 = run_ca_root_set(&CaRootSetRequest {
            name: "pathinfo-root".to_string(),
            root_blake3: hex_root(b"root-v2"),
            host: "aspen2".to_string(),
            kiln_fence: 2,
            cas_url: cas_url.clone(),
            timestamp_ms: Some(20_000),
        })
        .expect("gen 2 set must succeed");
        assert_eq!(r2.pointer.generation, 2);
        assert_eq!(r2.pointer.prev_envelope_digest.as_deref(), Some(r1.pointer.envelope_digest.as_str()));

        let r3 = run_ca_root_set(&CaRootSetRequest {
            name: "pathinfo-root".to_string(),
            root_blake3: hex_root(b"root-v3"),
            host: "aspen3".to_string(),
            kiln_fence: 2,
            cas_url: cas_url.clone(),
            timestamp_ms: Some(30_000),
        })
        .expect("gen 3 set must succeed");
        assert_eq!(r3.pointer.generation, 3);
        assert_eq!(r3.pointer.prev_envelope_digest.as_deref(), Some(r2.pointer.envelope_digest.as_str()));

        let fetched = run_ca_root_get(&CaRootGetRequest {
            name: "pathinfo-root".to_string(),
            cas_url: cas_url.clone(),
        })
        .expect("get must succeed");
        assert_eq!(fetched.pointer, r3.pointer);

        // Verify all 3 immutable history envelopes exist in /v1/cas/objects/<digest>.
        for resp in [&r1, &r2, &r3] {
            let obj_id = CasObjectId::parse(&resp.pointer.envelope_digest).expect("valid object id");
            let bytes =
                client.get_object(server_addr, &obj_id).expect("object fetch").expect("history object must exist");
            assert_eq!(bytes, resp.pointer.canonical_payload_bytes().expect("payload"));
        }

        server.shutdown();
    }

    #[test]
    fn set_rejects_fence_regression_and_forged_slot_fail_closed() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (dir, server, cas_url) = spawn_loopback_cas();

        let r1 = run_ca_root_set(&CaRootSetRequest {
            name: "receipt-chain-head".to_string(),
            root_blake3: hex_root(b"head-v1"),
            host: "aspen2".to_string(),
            kiln_fence: 10,
            cas_url: cas_url.clone(),
            timestamp_ms: Some(1_000),
        })
        .expect("gen 1");

        // Fence regression (9 < 10) must be rejected fail-closed.
        let err = run_ca_root_set(&CaRootSetRequest {
            name: "receipt-chain-head".to_string(),
            root_blake3: hex_root(b"head-v2"),
            host: "aspen3".to_string(),
            kiln_fence: 9,
            cas_url: cas_url.clone(),
            timestamp_ms: Some(2_000),
        })
        .expect_err("fence regression must fail");
        assert!(err.message().contains("ca-root-fence-regression"));

        // Slot must remain intact at gen 1.
        let after_reject = run_ca_root_get(&CaRootGetRequest {
            name: "receipt-chain-head".to_string(),
            cas_url: cas_url.clone(),
        })
        .expect("slot still intact");
        assert_eq!(after_reject.pointer, r1.pointer);

        // Tamper with slot JSON on disk -> get and set must fail closed on digest mismatch.
        let slot_key = r1.slot_key.clone();
        let shard = &slot_key[..2];
        let slot_file = dir.path().join("keyed").join("abi-meta").join(shard).join(format!("{slot_key}.json"));
        let mut tampered = r1.pointer.clone();
        tampered.root_blake3 = hex_root(b"evil-tampered-root");
        fs::write(&slot_file, serde_json::to_vec(&tampered).expect("encode tampered")).expect("overwrite slot");

        let get_err = run_ca_root_get(&CaRootGetRequest {
            name: "receipt-chain-head".to_string(),
            cas_url: cas_url.clone(),
        })
        .expect_err("tampered slot must fail closed");
        assert!(get_err.message().contains("ca-root-digest-mismatch"));

        server.shutdown();
    }

    #[test]
    fn multi_server_sync_converges_aspen3_gen1_to_aspen2_gen2() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_dir_a, aspen2, aspen2_url) = spawn_loopback_cas();
        let (_dir_b, aspen3, aspen3_url) = spawn_loopback_cas();

        // Seed gen 1 on aspen2 and sync to aspen3 so aspen3 is at gen 1.
        let _gen1 = run_ca_root_set(&CaRootSetRequest {
            name: "lattice-store-root".to_string(),
            root_blake3: hex_root(b"lattice-v1"),
            host: "aspen2".to_string(),
            kiln_fence: 5,
            cas_url: aspen2_url.clone(),
            timestamp_ms: Some(1_000),
        })
        .expect("aspen2 gen1");

        let first_sync = run_ca_root_sync(&CaRootSyncRequest {
            name: "lattice-store-root".to_string(),
            cas_url: aspen2_url.clone(),
            peer_urls: vec![aspen3_url.clone()],
            peers_file: None,
        })
        .expect("initial sync");
        assert!(first_sync.converged);
        assert_eq!(first_sync.winning_generation, Some(1));
        assert_eq!(first_sync.peers_checked, 2);
        assert_eq!(first_sync.peers_updated, 1);

        // Advance aspen2 to gen 2 while aspen3 stays at gen 1.
        let gen2 = run_ca_root_set(&CaRootSetRequest {
            name: "lattice-store-root".to_string(),
            root_blake3: hex_root(b"lattice-v2"),
            host: "aspen2".to_string(),
            kiln_fence: 6,
            cas_url: aspen2_url.clone(),
            timestamp_ms: Some(2_000),
        })
        .expect("aspen2 gen2");

        // Run sync from lagging aspen3 with aspen2 as peer via peers_file!
        let manifest_dir = TempDir::new().expect("manifest dir");
        let peers_path = manifest_dir.path().join("mantle-cas-peers.json");
        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "aspen2".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: aspen2_url.clone(),
                    role: "primary".to_string(),
                    capabilities: vec!["cas-http".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "aspen3".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: aspen3_url.clone(),
                    role: "failover".to_string(),
                    capabilities: vec!["cas-http".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("encode manifest")).expect("write manifest");

        let sync_report = run_ca_root_sync(&CaRootSyncRequest {
            name: "lattice-store-root".to_string(),
            cas_url: aspen3_url.clone(),
            peer_urls: Vec::new(),
            peers_file: Some(peers_path),
        })
        .expect("converging sync must succeed");

        assert!(sync_report.converged);
        assert_eq!(sync_report.winning_generation, Some(2));
        assert_eq!(sync_report.winning_root.as_deref(), Some(gen2.pointer.root_blake3.as_str()));
        assert_eq!(sync_report.peers_checked, 2);
        assert_eq!(sync_report.peers_updated, 1);

        // Both aspen2 and aspen3 now return identical gen 2 pointer AND immutable object.
        let aspen3_after = run_ca_root_get(&CaRootGetRequest {
            name: "lattice-store-root".to_string(),
            cas_url: aspen3_url.clone(),
        })
        .expect("aspen3 get after sync");
        assert_eq!(aspen3_after.pointer, gen2.pointer);

        let client = CasHttpClient::new(Duration::from_secs(5));
        let obj_id = CasObjectId::parse(&gen2.pointer.envelope_digest).expect("valid obj id");
        let replicated_obj = client
            .get_object(SocketAddr::V4(aspen3.local_addr()), &obj_id)
            .expect("aspen3 object fetch")
            .expect("gen2 immutable object must be replicated to aspen3");
        assert_eq!(replicated_obj, gen2.pointer.canonical_payload_bytes().expect("payload"));

        // Second sync is idempotent (0 updates).
        let idempotent = run_ca_root_sync(&CaRootSyncRequest {
            name: "lattice-store-root".to_string(),
            cas_url: aspen3_url,
            peer_urls: vec![aspen2_url],
            peers_file: None,
        })
        .expect("idempotent sync");
        assert!(idempotent.converged);
        assert_eq!(idempotent.peers_updated, 0);

        aspen2.shutdown();
        aspen3.shutdown();
    }

    #[test]
    fn multi_server_sync_rejects_split_brain_fail_closed() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_dir_a, aspen2, aspen2_url) = spawn_loopback_cas();
        let (_dir_b, aspen3, aspen3_url) = spawn_loopback_cas();

        let _a = run_ca_root_set(&CaRootSetRequest {
            name: "tree-main-mantle".to_string(),
            root_blake3: hex_root(b"fork-a"),
            host: "aspen2".to_string(),
            kiln_fence: 7,
            cas_url: aspen2_url.clone(),
            timestamp_ms: Some(1_000),
        })
        .expect("aspen2 set");

        let _b = run_ca_root_set(&CaRootSetRequest {
            name: "tree-main-mantle".to_string(),
            root_blake3: hex_root(b"fork-b"),
            host: "aspen3".to_string(),
            kiln_fence: 7,
            cas_url: aspen3_url.clone(),
            timestamp_ms: Some(1_001),
        })
        .expect("aspen3 set");

        let err = run_ca_root_sync(&CaRootSyncRequest {
            name: "tree-main-mantle".to_string(),
            cas_url: aspen2_url,
            peer_urls: vec![aspen3_url],
            peers_file: None,
        })
        .expect_err("split-brain must fail closed");
        assert!(err.message().contains("ca-root-split-brain-conflict"));

        aspen2.shutdown();
        aspen3.shutdown();
    }

    #[test]
    fn cli_parser_parses_set_get_sync_and_rejects_unknown_flags() {
        let root_hex = hex_root(b"cli-test");
        let set_args: Vec<String> = vec![
            "set",
            "--name",
            "tree-main-kiln",
            "--root",
            root_hex.as_str(),
            "--host=aspen2",
            "--fence",
            "42",
            "--cas-url",
            "http://127.0.0.1:7780",
            "--json",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        match parse_root_command_args(&set_args, false).expect("set parse") {
            ParsedRootCommand::Set { req, is_json } => {
                assert!(is_json);
                assert_eq!(req.name, "tree-main-kiln");
                assert_eq!(req.root_blake3, root_hex);
                assert_eq!(req.host, "aspen2");
                assert_eq!(req.kiln_fence, 42);
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let sync_args: Vec<String> = vec![
            "sync",
            "--name=pathinfo-root",
            "--cas-url=http://127.0.0.1:7780",
            "--peer-url",
            "http://127.0.0.1:17780",
            "--peer-url=http://127.0.0.1:17781",
            "--peers-file",
            "/etc/kiln/mantle-cas-peers.json",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        match parse_root_command_args(&sync_args, true).expect("sync parse") {
            ParsedRootCommand::Sync { req, is_json } => {
                assert!(is_json);
                assert_eq!(req.peer_urls.len(), 2);
                assert_eq!(req.peers_file, Some(PathBuf::from("/etc/kiln/mantle-cas-peers.json")));
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }

        let bad: Vec<String> = vec!["get".to_string(), "--bogus".to_string(), "1".to_string()];
        assert!(parse_root_command_args(&bad, false).is_err());
    }
}
