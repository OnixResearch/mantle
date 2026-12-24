//! Thin imperative CLI shell for `mantle rust-cache cas-serve`,
//! `mantle rust-cache cas-fetch`, `mantle rust-cache cas-push`,
//! `mantle rust-cache cas-push-store`, and `mantle rust-cache cas-pull-store`.
//!
//! All Tailscale/RFC1918 bind-address policy, peer manifest validation,
//! deterministic peer ranking, and BLAKE3 digest verification delegate to
//! `crunch-rust-cache` and `crunch-rust-cache-core`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;

use crunch_delta::store_transfer::FastCdcPeerDeltaNegotiator;
use crunch_delta::store_transfer::PeerDeltaFallbackReason;
use crunch_delta::store_transfer::PeerDeltaPullRequest;
use crunch_delta::store_transfer::PeerDeltaWireFrame;
use crunch_rust_cache::cas_http::CasHttpError;
use crunch_rust_cache::cas_http::CasObjectId;
use crunch_rust_cache::cas_http::CasPeerEndpoint;
use crunch_rust_cache::cas_http::CasPeerLookupPlan;
use crunch_rust_cache::cas_http::CasTransportMode;
use crunch_rust_cache::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache::cas_http::RemoteRustcRequest;
use crunch_rust_cache::cas_http::RemoteRustcResponse;
use crunch_rust_cache::cas_http::parse_direct_iroh_peer_uri;
use crunch_rust_cache::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache::cas_http::select_peer_endpoints_for_mode;
use crunch_rust_cache::cas_http::transport_mode_for_manifest;
use crunch_rust_cache::cas_http::validate_cas_bind_addr;
use crunch_rust_cache::cas_http::validate_iroh_cas_bind_addr;
use crunch_rust_cache::cas_http::validate_payload_size;
use crunch_rust_cache::cas_http::verify_remote_rustc_attestation;
use crunch_rust_cache::cas_iroh::CasIrohClient;
use crunch_rust_cache::cas_iroh::CasIrohServer;
use crunch_rust_cache::cas_iroh::CasIrohServerHandle;
use crunch_rust_cache::cas_iroh::IrohCasTransport;
use crunch_rust_cache::cas_iroh::build_iroh_client_for_manifest;
use crunch_rust_cache::cas_iroh::format_endpoint_id_hex;
use crunch_rust_cache::cas_iroh::load_or_generate_iroh_signing_key;
use crunch_rust_cache::cas_server::CasHttpClient;
use crunch_rust_cache::cas_server::CasHttpServer;
use crunch_rust_cache::cas_server::CasServerHandle;
use crunch_rust_cache::fleet_peers::FleetCasPeerManifest;
use crunch_rust_cache::load_fleet_cas_peers;
use crunch_rust_cache_core::mesh_health::rank_peers_with_health;
use serde::Serialize;
use snix_store::pathinfoservice::PathInfoService;
use tempfile::NamedTempFile;

use crate::errors::RunError;
use crate::signing_key::load_configured_trusted_public_keys;
use crate::signing_key::load_or_generate_signing_keypair;

const STORE_CAS_LOCK_WAIT_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Serialize)]
struct CasServeReadyLine {
    status: &'static str,
    bind: String,
    store: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    iroh_bind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iroh_endpoint_id: Option<String>,
    read_through_peers: bool,
}

pub(crate) struct CasServeInput<'a> {
    pub(crate) bind: SocketAddr,
    pub(crate) store: &'a Path,
    pub(crate) iroh_bind: Option<SocketAddr>,
    pub(crate) iroh_secret_key: Option<&'a Path>,
    pub(crate) peers: Option<&'a Path>,
    pub(crate) host: Option<&'a str>,
}

pub(crate) struct RunningCasServer {
    pub(crate) http: CasServerHandle,
    pub(crate) iroh: Option<CasIrohServerHandle>,
}

impl RunningCasServer {
    #[cfg(test)]
    pub(crate) const fn local_addr(&self) -> std::net::SocketAddrV4 {
        self.http.local_addr()
    }

    pub(crate) fn shutdown(self) {
        if let Some(iroh) = self.iroh {
            iroh.shutdown();
        }
        self.http.shutdown();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CasFetchSummary {
    pub(crate) status: &'static str,
    pub(crate) object: String,
    pub(crate) bytes: usize,
    pub(crate) out: String,
}

pub(crate) struct CasFetchInput<'a> {
    pub(crate) peers: &'a Path,
    pub(crate) host: &'a str,
    pub(crate) object: &'a str,
    pub(crate) out: &'a Path,
    pub(crate) capability: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CasPushSummary {
    pub(crate) status: &'static str,
    pub(crate) object: String,
    pub(crate) bytes: usize,
    pub(crate) peer: String,
}

pub(crate) struct CasPushInput<'a> {
    pub(crate) peers: &'a Path,
    pub(crate) host: &'a str,
    pub(crate) file: &'a Path,
    pub(crate) peer: Option<&'a str>,
    pub(crate) capability: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(crate) struct CasStoreContext<'a> {
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) store_dir: &'a str,
    pub(crate) base_state_dirs: &'a [PathBuf],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CasStorePushSummary {
    pub(crate) status: &'static str,
    pub(crate) object: String,
    pub(crate) bytes: usize,
    pub(crate) exported_paths: u32,
    pub(crate) peer: String,
    pub(crate) roots: Vec<String>,
}

pub(crate) struct CasStorePushInput<'a> {
    pub(crate) store: CasStoreContext<'a>,
    pub(crate) to: Option<&'a str>,
    pub(crate) peers: Option<&'a Path>,
    pub(crate) host: Option<&'a str>,
    pub(crate) peer: Option<&'a str>,
    pub(crate) capability: Option<&'a str>,
    pub(crate) is_trust_unsigned: bool,
    pub(crate) paths: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CasStorePullSummary {
    pub(crate) status: &'static str,
    pub(crate) object: String,
    pub(crate) bytes: usize,
    pub(crate) imported: u32,
    pub(crate) skipped_present: u32,
    pub(crate) paths: Vec<String>,
}

pub(crate) struct CasStorePullInput<'a> {
    pub(crate) store: CasStoreContext<'a>,
    pub(crate) from: Option<&'a str>,
    pub(crate) peers: Option<&'a Path>,
    pub(crate) host: Option<&'a str>,
    pub(crate) object: &'a str,
    pub(crate) capability: Option<&'a str>,
    pub(crate) explicit_trusted_public_keys: &'a [String],
    pub(crate) is_trust_unsigned: bool,
    pub(crate) is_materialize: bool,
}

/// Validate `--bind` (and optional `--iroh-bind` / `--peers`), bind the
/// Tailscale-only HTTP (+ optional Iroh QUIC) CAS server, emit the ready JSON
/// line to `stdout`, and serve until `SIGINT` or `SIGTERM`.
pub(crate) fn run_rust_cache_cas_serve(input: CasServeInput<'_>) -> Result<(), RunError> {
    let mut stdout = std::io::stdout().lock();
    let handle = start_cas_server_with_options(input, &mut stdout)?;
    drop(stdout);
    let wait_result = wait_for_shutdown_signal();
    handle.shutdown();
    wait_result
}

/// Bind and spawn the Tailscale-only HTTP CAS server and emit its ready JSON line.
#[cfg(test)]
pub(crate) fn start_cas_server(
    bind: SocketAddr,
    store: &Path,
    writer: &mut impl Write,
) -> Result<RunningCasServer, RunError> {
    start_cas_server_with_options(
        CasServeInput {
            bind,
            store,
            iroh_bind: None,
            iroh_secret_key: None,
            peers: None,
            host: None,
        },
        writer,
    )
}

/// Bind and spawn the Tailscale-only HTTP (+ optional Iroh QUIC + read-through peers) CAS server.
pub(crate) fn start_cas_server_with_options(
    input: CasServeInput<'_>,
    writer: &mut impl Write,
) -> Result<RunningCasServer, RunError> {
    let validated_bind = validate_cas_bind_addr(input.bind).map_err(|error| RunError::Build(error.to_string()))?;
    let validated_iroh_bind = input
        .iroh_bind
        .map(validate_iroh_cas_bind_addr)
        .transpose()
        .map_err(|error| RunError::Build(error.to_string()))?;

    let read_through_spec = if let Some(peers_path) = input.peers {
        let local_host = input
            .host
            .ok_or_else(|| RunError::Build("cas-serve: --host is required when --peers is specified".to_string()))?;
        let manifest = load_fleet_cas_peers(peers_path).map_err(|error| RunError::Build(error.to_string()))?;
        let peer_mode = transport_mode_for_manifest(&manifest);
        if peer_mode == CasTransportMode::IrohOnly && !validated_bind.ip().is_loopback() {
            return Err(RunError::Build(
                CasHttpError::TransportPolicyRejected(format!(
                    "mode={peer_mode}:http-non-loopback-bind-rejected:{validated_bind}"
                ))
                .to_string(),
            ));
        }
        Some((manifest, local_host.to_string()))
    } else {
        None
    };

    let mut server = CasHttpServer::bind(SocketAddr::V4(validated_bind), input.store.to_path_buf())
        .map_err(|error| RunError::Build(error.to_string()))?
        .with_ucan_verifying_key_from_env()
        .map_err(|error| RunError::Build(error.to_string()))?;

    let read_through_peers = if let Some((manifest, local_host)) = read_through_spec {
        server = server.with_read_through(manifest, local_host).map_err(|error| RunError::Build(error.to_string()))?;
        true
    } else {
        false
    };

    let shared_metrics = std::sync::Arc::clone(server.metrics());
    let iroh_handle = if let Some(validated_iroh) = validated_iroh_bind {
        let signing_key = load_or_generate_iroh_signing_key(input.iroh_secret_key)
            .map_err(|error| RunError::Build(error.to_string()))?;
        let iroh_server = CasIrohServer::bind_with_metrics(
            SocketAddr::V4(validated_iroh),
            input.store.to_path_buf(),
            &signing_key,
            shared_metrics,
        )
        .map_err(|error| RunError::Build(error.to_string()))?;
        let handle = iroh_server
            .spawn()
            .map_err(|error| RunError::Internal(format!("spawning CAS Iroh QUIC server: {error}")))?;
        Some(handle)
    } else {
        None
    };

    let http_handle =
        server.spawn().map_err(|error| RunError::Internal(format!("spawning CAS HTTP server: {error}")))?;
    let ready = CasServeReadyLine {
        status: "listening",
        bind: http_handle.local_addr().to_string(),
        store: input.store.display().to_string(),
        iroh_bind: iroh_handle.as_ref().map(|h| h.local_addr().to_string()),
        iroh_endpoint_id: iroh_handle.as_ref().map(|h| h.iroh_uri()),
        read_through_peers,
    };
    let line = serde_json::to_string(&ready)
        .map_err(|error| RunError::Internal(format!("serializing CAS server ready line: {error}")))?;
    writeln!(writer, "{line}")
        .and_then(|()| writer.flush())
        .map_err(|error| RunError::Internal(format!("writing CAS server ready line: {error}")))?;
    assert!(!ready.bind.is_empty());
    assert_eq!(ready.status, "listening");
    Ok(RunningCasServer {
        http: http_handle,
        iroh: iroh_handle,
    })
}

/// Load a fleet peer manifest, build an ordered peer lookup plan, fetch and
/// BLAKE3-verify the requested CAS object, atomically write it to `--out`, and
/// emit a JSON summary line to `stdout`.
pub(crate) fn run_rust_cache_cas_fetch(input: CasFetchInput<'_>) -> Result<(), RunError> {
    let summary = fetch_cas_object_to_path(&input)?;
    let line = serde_json::to_string(&summary)
        .map_err(|error| RunError::Internal(format!("serializing CAS fetch summary: {error}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|error| RunError::Internal(format!("writing CAS fetch summary: {error}")))?;
    assert_eq!(summary.status, "fetched");
    Ok(())
}

/// Execute `cas-fetch` and return its structured summary without writing to stdout.
pub(crate) fn fetch_cas_object_to_path(input: &CasFetchInput<'_>) -> Result<CasFetchSummary, RunError> {
    let object_id = CasObjectId::parse(input.object).map_err(|error| RunError::Build(error.to_string()))?;
    let target_digest = decode_cas_object_digest(&object_id)?;
    let max_payload_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    let negotiator = FastCdcPeerDeltaNegotiator::default_16k()
        .with_max_payload_bytes(max_payload_bytes)
        .map_err(|error| RunError::Internal(format!("configuring peer delta negotiator: {error}")))?;

    let local_base = try_read_existing_local_base(input.out);
    let local_base_digest = local_base.as_deref().map(|bytes| *blake3::hash(bytes).as_bytes());
    let request = PeerDeltaPullRequest::new(target_digest, local_base_digest).with_max_payload_bytes(max_payload_bytes);

    if local_base_digest == Some(target_digest) {
        let verified = negotiator
            .receive_frame(&request, local_base.as_deref(), &PeerDeltaWireFrame::Identical)
            .map_err(|error| RunError::Build(format!("verifying local CAS base object: {error}")))?;
        assert!(input.out.is_file());
        return Ok(CasFetchSummary {
            status: "fetched",
            object: object_id.to_string(),
            bytes: verified.payload.len(),
            out: input.out.display().to_string(),
        });
    }

    let bytes = fetch_bytes_from_manifest_peers(input.peers, input.host, input.capability, &object_id)?;
    let fallback_reason = if local_base_digest.is_some() {
        PeerDeltaFallbackReason::BaseUnavailable
    } else {
        PeerDeltaFallbackReason::NoLocalBase
    };
    let verified = negotiator
        .receive_frame(&request, local_base.as_deref(), &PeerDeltaWireFrame::FullBlob {
            target_blake3: target_digest,
            fallback_reason,
            payload: bytes,
        })
        .map_err(|error| RunError::Build(format!("verifying fetched CAS object: {error}")))?;

    write_file_atomic(input.out, &verified.payload)?;
    assert!(input.out.is_file());
    Ok(CasFetchSummary {
        status: "fetched",
        object: object_id.to_string(),
        bytes: verified.payload.len(),
        out: input.out.display().to_string(),
    })
}

/// Fetch, BLAKE3-verify, and atomically write a CAS object using a pre-warmed persistent
/// [`RankedCasSession`] (used by `mantle fast-daemon` to reuse live Ed25519-pinned Iroh QUIC
/// connections across CLI invocations).
pub(crate) fn fetch_cas_object_with_session(
    session: &RankedCasSession,
    object: &str,
    out: &Path,
) -> Result<CasFetchSummary, RunError> {
    let object_id = CasObjectId::parse(object).map_err(|error| RunError::Build(error.to_string()))?;
    let target_digest = decode_cas_object_digest(&object_id)?;
    let max_payload_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    let negotiator = FastCdcPeerDeltaNegotiator::default_16k()
        .with_max_payload_bytes(max_payload_bytes)
        .map_err(|error| RunError::Internal(format!("configuring peer delta negotiator: {error}")))?;

    let local_base = try_read_existing_local_base(out);
    let local_base_digest = local_base.as_deref().map(|bytes| *blake3::hash(bytes).as_bytes());
    let request = PeerDeltaPullRequest::new(target_digest, local_base_digest).with_max_payload_bytes(max_payload_bytes);

    if local_base_digest == Some(target_digest) {
        let verified = negotiator
            .receive_frame(&request, local_base.as_deref(), &PeerDeltaWireFrame::Identical)
            .map_err(|error| RunError::Build(format!("verifying local CAS base object: {error}")))?;
        assert!(out.is_file());
        return Ok(CasFetchSummary {
            status: "fetched",
            object: object_id.to_string(),
            bytes: verified.payload.len(),
            out: out.display().to_string(),
        });
    }

    let (_peer, bytes) = session.fetch_object(&object_id)?;
    let fallback_reason = if local_base_digest.is_some() {
        PeerDeltaFallbackReason::BaseUnavailable
    } else {
        PeerDeltaFallbackReason::NoLocalBase
    };
    let verified = negotiator
        .receive_frame(&request, local_base.as_deref(), &PeerDeltaWireFrame::FullBlob {
            target_blake3: target_digest,
            fallback_reason,
            payload: bytes,
        })
        .map_err(|error| RunError::Build(format!("verifying fetched CAS object: {error}")))?;

    write_file_atomic(out, &verified.payload)?;
    assert!(out.is_file());
    Ok(CasFetchSummary {
        status: "fetched",
        object: object_id.to_string(),
        bytes: verified.payload.len(),
        out: out.display().to_string(),
    })
}

fn decode_cas_object_digest(object_id: &CasObjectId) -> Result<[u8; 32], RunError> {
    let raw = data_encoding::HEXLOWER
        .decode(object_id.as_str().as_bytes())
        .map_err(|error| RunError::Build(format!("decoding CAS object BLAKE3 hex {}: {error}", object_id.as_str())))?;
    let digest: [u8; 32] = raw
        .try_into()
        .map_err(|_| RunError::Build(format!("invalid CAS object BLAKE3 digest length: {}", object_id.as_str())))?;
    debug_assert_eq!(data_encoding::HEXLOWER.encode(&digest), object_id.as_str());
    debug_assert_eq!(digest.len(), 32);
    Ok(digest)
}

fn try_read_existing_local_base(path: &Path) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    let bytes = read_bounded_cas_file(path).ok()?;
    debug_assert!(bytes.len() <= MAX_CAS_OBJECT_BYTES);
    Some(bytes)
}

pub(crate) fn fetch_bytes_from_manifest_peers(
    peers: &Path,
    host: &str,
    capability: Option<&str>,
    object_id: &CasObjectId,
) -> Result<Vec<u8>, RunError> {
    let manifest = load_fleet_cas_peers(peers).map_err(|error| RunError::Build(error.to_string()))?;
    let mode = transport_mode_for_manifest(&manifest);
    if mode == CasTransportMode::IrohOnly {
        let session = RankedCasSession::open(peers, host, capability)?;
        let (_peer, bytes) = session.fetch_object(object_id)?;
        return Ok(bytes);
    }
    let plan = CasPeerLookupPlan::from_manifest_with_mode(&manifest, host, capability, object_id.clone(), mode);
    let mut client = CasHttpClient::default().with_transport_mode(mode);
    if let Some(iroh_client) =
        build_iroh_client_for_manifest(&manifest, host).map_err(|error| RunError::Build(error.to_string()))?
    {
        client = client.with_iroh_transport(iroh_client);
    }
    match client.fetch_through_plan(&plan, None).map_err(|error| RunError::Build(error.to_string()))? {
        Some(bytes) => Ok(bytes),
        None => Err(RunError::Build(format!("cas-http-not-found:{}", plan.object_id))),
    }
}

/// Read a bounded local file, BLAKE3-hash it, push it to a ranked or explicit
/// fleet CAS peer over Ed25519-pinned Iroh QUIC or Tailscale HTTP, and emit a
/// JSON summary line to `stdout`.
pub(crate) fn run_rust_cache_cas_push(input: CasPushInput<'_>) -> Result<(), RunError> {
    let summary = push_file_to_cas_peer(&input)?;
    let line = serde_json::to_string(&summary)
        .map_err(|error| RunError::Internal(format!("serializing CAS push summary: {error}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|error| RunError::Internal(format!("writing CAS push summary: {error}")))?;
    assert_eq!(summary.status, "pushed");
    Ok(())
}

/// Execute `cas-push` and return its structured summary without writing to stdout.
pub(crate) fn push_file_to_cas_peer(input: &CasPushInput<'_>) -> Result<CasPushSummary, RunError> {
    let bytes = read_bounded_cas_file(input.file)?;
    let object_id = CasObjectId::from_bytes(&bytes);
    let target_host =
        push_bytes_to_manifest_peer(input.peers, input.host, input.peer, input.capability, &object_id, &bytes)?;

    assert!(!target_host.is_empty());
    Ok(CasPushSummary {
        status: "pushed",
        object: object_id.to_string(),
        bytes: bytes.len(),
        peer: target_host,
    })
}

fn put_bytes_to_endpoint(
    manifest: &FleetCasPeerManifest,
    host: &str,
    mode: CasTransportMode,
    target_host: &str,
    target_endpoint: CasPeerEndpoint,
    object_id: &CasObjectId,
    bytes: &[u8],
) -> Result<(), RunError> {
    assert!(!target_host.is_empty(), "target_host must not be empty");
    assert!(bytes.len() <= MAX_CAS_OBJECT_BYTES, "CAS payload exceeds bound");
    match target_endpoint {
        CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
            let iroh_client = build_iroh_client_for_manifest(manifest, host)
                .map_err(|error| RunError::Build(error.to_string()))?
                .ok_or_else(|| {
                    RunError::Build(format!("cas-push: no direct Iroh address resolved for peer {target_host}"))
                })?;
            iroh_client
                .put_object(&endpoint_id, alpn, object_id, bytes)
                .map_err(|error| RunError::Build(error.to_string()))
        }
        CasPeerEndpoint::HttpTailnet { url } => {
            let (addr, _prefix) = parse_peer_http_endpoint(&url).map_err(|error| RunError::Build(error.to_string()))?;
            let client = CasHttpClient::default().with_transport_mode(mode);
            client
                .put_object(SocketAddr::V4(addr), object_id, bytes)
                .map_err(|error| RunError::Build(error.to_string()))
        }
    }
}

/// Health-ranked multi-peer CAS session that probes peers once (with a short-lived local
/// peer-health cache and self-healing failover), caches the Iroh QUIC client across
/// requests, and fails over cleanly across live endpoints.
pub(crate) struct RankedCasSession {
    peers_path: PathBuf,
    host: String,
    capability: Option<String>,
    used_cached_health: bool,
    iroh_client: Option<std::sync::Arc<CasIrohClient>>,
    http_client: CasHttpClient,
    candidates: Vec<(String, CasPeerEndpoint)>,
}

impl RankedCasSession {
    pub(crate) fn open(peers: &Path, host: &str, capability: Option<&str>) -> Result<Self, RunError> {
        Self::open_with_cache(peers, host, capability, true)
    }

    fn open_with_cache(
        peers: &Path,
        host: &str,
        capability: Option<&str>,
        allow_cache: bool,
    ) -> Result<Self, RunError> {
        assert!(!host.is_empty(), "host must not be empty");
        let manifest = load_fleet_cas_peers(peers).map_err(|error| RunError::Build(error.to_string()))?;
        let mode = transport_mode_for_manifest(&manifest);
        let (probe, used_cached_health) =
            crate::aspen_mesh_cmd::probe_fleet_peers_for_session(&manifest, host, allow_cache);
        let ranked = rank_peers_with_health(&manifest, host, capability, &probe.samples, probe.observed_epoch_ms);
        let mut candidates = Vec::with_capacity(ranked.len());
        for peer in ranked {
            if let Ok(parsed) = CasPeerEndpoint::parse(&peer.cache_endpoint)
                && let Ok(selected) = select_peer_endpoints_for_mode(&[parsed], mode)
                && let Some(endpoint) = selected.into_iter().next()
            {
                candidates.push((peer.host.clone(), endpoint));
            }
        }
        let iroh_client =
            build_iroh_client_for_manifest(&manifest, host).map_err(|error| RunError::Build(error.to_string()))?;
        let http_client = CasHttpClient::default().with_transport_mode(mode);
        assert!(candidates.len() <= manifest.peers.len());
        Ok(Self {
            peers_path: peers.to_path_buf(),
            host: host.to_string(),
            capability: capability.map(str::to_string),
            used_cached_health,
            iroh_client,
            http_client,
            candidates,
        })
    }

    fn reopen_fresh(&self) -> Result<Self, RunError> {
        if let Ok(manifest) = load_fleet_cas_peers(&self.peers_path) {
            crate::aspen_mesh_cmd::invalidate_cached_mesh_health(&manifest, &self.host);
        }
        Self::open_with_cache(&self.peers_path, &self.host, self.capability.as_deref(), false)
    }

    pub(crate) fn push_object(&self, object_id: &CasObjectId, bytes: &[u8]) -> Result<String, RunError> {
        assert!(bytes.len() <= MAX_CAS_OBJECT_BYTES, "CAS payload exceeds bound");
        let mut last_error: Option<RunError> = None;
        for (peer_host, endpoint) in &self.candidates {
            let result = match endpoint {
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => match self.iroh_client.as_ref() {
                    Some(client) => client
                        .put_object(endpoint_id, alpn, object_id, bytes)
                        .map_err(|error| RunError::Build(error.to_string())),
                    None => {
                        Err(RunError::Build(format!("cas-push: no direct Iroh address resolved for peer {peer_host}")))
                    }
                },
                CasPeerEndpoint::HttpTailnet { url } => parse_peer_http_endpoint(url)
                    .map_err(|error| RunError::Build(error.to_string()))
                    .and_then(|(addr, _)| {
                        self.http_client
                            .put_object(SocketAddr::V4(addr), object_id, bytes)
                            .map_err(|error| RunError::Build(error.to_string()))
                    }),
            };
            match result {
                Ok(()) => return Ok(peer_host.clone()),
                Err(error) => last_error = Some(error),
            }
        }
        if self.used_cached_health {
            let refreshed = self.reopen_fresh()?;
            return refreshed.push_object(object_id, bytes);
        }
        Err(last_error.unwrap_or_else(|| RunError::Build("cas-push: no eligible remote peer in manifest".to_string())))
    }

    pub(crate) fn fetch_object(&self, object_id: &CasObjectId) -> Result<(String, Vec<u8>), RunError> {
        assert_eq!(object_id.as_str().len(), 64, "object_id must be 64-char hex");
        let mut any_transport_error = false;
        for (peer_host, endpoint) in &self.candidates {
            let outcome: Result<Option<Vec<u8>>, ()> = match endpoint {
                CasPeerEndpoint::Iroh { endpoint_id, alpn } => match self.iroh_client.as_ref() {
                    Some(client) => client.get_object(endpoint_id, alpn, object_id).map_err(|_| ()),
                    None => Err(()),
                },
                CasPeerEndpoint::HttpTailnet { url } => match parse_peer_http_endpoint(url) {
                    Ok((addr, _)) => self.http_client.get_object(SocketAddr::V4(addr), object_id).map_err(|_| ()),
                    Err(_) => Err(()),
                },
            };
            match outcome {
                Ok(Some(bytes)) => {
                    assert!(bytes.len() <= MAX_CAS_OBJECT_BYTES);
                    return Ok((peer_host.clone(), bytes));
                }
                Ok(None) => {}
                Err(()) => {
                    any_transport_error = true;
                }
            }
        }
        if self.used_cached_health && (any_transport_error || self.candidates.is_empty()) {
            let refreshed = self.reopen_fresh()?;
            return refreshed.fetch_object(object_id);
        }
        Err(RunError::Build(format!("cas-http-not-found:{object_id}")))
    }

    pub(crate) fn get_keyed_json(
        &self,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
    ) -> Option<(String, Vec<u8>)> {
        for (peer_host, endpoint) in &self.candidates {
            if let CasPeerEndpoint::Iroh { endpoint_id, alpn } = endpoint
                && let Some(client) = self.iroh_client.as_ref()
                && let Ok(Some(bytes)) = client.get_keyed_json(endpoint_id, alpn, namespace, key)
            {
                return Some((peer_host.clone(), bytes));
            }
        }
        None
    }

    pub(crate) fn put_keyed_json(
        &self,
        namespace: crunch_rust_cache_core::cas_http::CasKeyedNamespace,
        key: &str,
        bytes: &[u8],
    ) -> Option<String> {
        for (peer_host, endpoint) in &self.candidates {
            if let CasPeerEndpoint::Iroh { endpoint_id, alpn } = endpoint
                && let Some(client) = self.iroh_client.as_ref()
                && client.put_keyed_json(endpoint_id, alpn, namespace, key, bytes).is_ok()
            {
                return Some(peer_host.clone());
            }
        }
        None
    }

    /// Execute a 0-RTT inline QUIC remote `rustc` compilation (`POST /v1/exec/rustc`) against
    /// healthy ranked Iroh peers, cryptographically verifying BOTH the artifact BLAKE3 digest
    /// AND the peer's persistent Ed25519 attestation signature against its pinned public key.
    ///
    /// Fails closed immediately on any digest or Ed25519 signature mismatch.
    pub(crate) fn exec_rustc_action(
        &self,
        req: &RemoteRustcRequest,
    ) -> Result<(String, RemoteRustcResponse, Vec<u8>), RunError> {
        let _validated = req
            .validate_and_decode()
            .map_err(|error| RunError::Build(format!("remote-exec invalid request: {error}")))?;
        let mut last_error: Option<RunError> = None;
        let mut any_transport_error = false;
        for (peer_host, endpoint) in &self.candidates {
            let CasPeerEndpoint::Iroh { endpoint_id, .. } = endpoint else {
                continue;
            };
            let Some(client) = self.iroh_client.as_ref() else {
                last_error =
                    Some(RunError::Build(format!("remote-exec: no direct Iroh address resolved for peer {peer_host}")));
                any_transport_error = true;
                continue;
            };
            let peer_node_id = format_endpoint_id_hex(endpoint_id);
            match client.exec_rustc_action(&peer_node_id, None, req) {
                Ok(resp) => {
                    if resp.crate_name != req.crate_name {
                        return Err(RunError::Build(format!(
                            "remote-exec attestation crate mismatch from {peer_host}: expected {}, got {}",
                            req.crate_name, resp.crate_name
                        )));
                    }
                    let artifact_bytes = verify_remote_rustc_attestation(endpoint_id, &resp).map_err(|error| {
                        RunError::Build(format!(
                            "remote-exec cryptographic verification failed for peer {peer_host}: {error}"
                        ))
                    })?;
                    let actual_blake3 = blake3::hash(&artifact_bytes).to_hex().to_string();
                    if actual_blake3 != resp.artifact_blake3 {
                        return Err(RunError::Build(format!(
                            "remote-exec BLAKE3 mismatch from {peer_host}: expected {}, actual {actual_blake3}",
                            resp.artifact_blake3
                        )));
                    }
                    return Ok((peer_host.clone(), resp, artifact_bytes));
                }
                Err(err) => {
                    if err.starts_with("remote-exec-integrity-failed:") {
                        return Err(RunError::Build(format!(
                            "remote-exec cryptographic verification failed for peer {peer_host}: {err}"
                        )));
                    }
                    any_transport_error = true;
                    last_error = Some(RunError::Build(format!("remote-exec on peer {peer_host} failed: {err}")));
                }
            }
        }
        if self.used_cached_health && (any_transport_error || self.candidates.is_empty()) {
            let refreshed = self.reopen_fresh()?;
            return refreshed.exec_rustc_action(req);
        }
        Err(last_error
            .unwrap_or_else(|| RunError::Build("remote-exec: no eligible Iroh QUIC peer in manifest".to_string())))
    }
}

pub(crate) fn push_bytes_to_manifest_peer(
    peers: &Path,
    host: &str,
    explicit_peer: Option<&str>,
    capability: Option<&str>,
    object_id: &CasObjectId,
    bytes: &[u8],
) -> Result<String, RunError> {
    if let Some(explicit_peer) = explicit_peer {
        let manifest = load_fleet_cas_peers(peers).map_err(|error| RunError::Build(error.to_string()))?;
        let mode = transport_mode_for_manifest(&manifest);
        if explicit_peer == host {
            return Err(RunError::Build(format!("cas-push: target --peer must differ from --host ({explicit_peer})")));
        }
        let peer =
            manifest.peers.iter().find(|peer| peer.host == explicit_peer).ok_or_else(|| {
                RunError::Build(format!("cas-push: target peer not found in manifest: {explicit_peer}"))
            })?;
        let parsed =
            CasPeerEndpoint::parse(&peer.cache_endpoint).map_err(|error| RunError::Build(error.to_string()))?;
        let selected =
            select_peer_endpoints_for_mode(&[parsed], mode).map_err(|error| RunError::Build(error.to_string()))?;
        let endpoint = selected.into_iter().next().ok_or_else(|| {
            RunError::Build(format!("cas-push: target peer rejected by transport mode: {explicit_peer}"))
        })?;
        put_bytes_to_endpoint(&manifest, host, mode, &peer.host, endpoint, object_id, bytes)?;
        return Ok(peer.host.clone());
    }

    let session = RankedCasSession::open(peers, host, capability)?;
    session.push_object(object_id, bytes)
}

/// Export one or more store path closures into a signed `mantle-store-archive-v1`
/// payload, push it over Ed25519-pinned Iroh QUIC (direct `--to iroh://...` or
/// fleet `--peers`), and emit a JSON summary line to `stdout`.
pub(crate) fn run_rust_cache_cas_push_store(input: CasStorePushInput<'_>) -> Result<(), RunError> {
    let summary = push_store_closure_to_cas_peer(&input)?;
    let line = serde_json::to_string(&summary)
        .map_err(|error| RunError::Internal(format!("serializing CAS store push summary: {error}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|error| RunError::Internal(format!("writing CAS store push summary: {error}")))?;
    assert_eq!(summary.status, "pushed");
    Ok(())
}

/// Execute `cas-push-store` and return its structured summary without writing to stdout.
pub(crate) fn push_store_closure_to_cas_peer(input: &CasStorePushInput<'_>) -> Result<CasStorePushSummary, RunError> {
    if input.paths.is_empty() {
        return Err(RunError::Build("cas-push-store: provide at least one store path".to_string()));
    }
    let direct_target = match (input.to, input.peers, input.host) {
        (Some(to_uri), None, None) => {
            let (endpoint_id, addr) =
                parse_direct_iroh_peer_uri(to_uri).map_err(|error| RunError::Build(error.to_string()))?;
            Some((to_uri.to_string(), endpoint_id, addr))
        }
        (None, Some(_), Some(_)) => None,
        _ => {
            return Err(RunError::Build(
                "cas-push-store: specify either --to iroh://<64-hex>@<ip>[:<port>] or --peers with --host".to_string(),
            ));
        }
    };

    let parsed_paths = parse_store_path_selectors(input.paths, input.store.store_dir)?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("creating CAS store push runtime: {error}")))?;
    let (archive_bytes, export_report, root_labels) = runtime.block_on(async {
        let store = open_cas_store_handle(input.store).await?;
        let mut selected = Vec::with_capacity(parsed_paths.len());
        let mut seen_digests = BTreeSet::new();
        for store_path in &parsed_paths {
            if !seen_digests.insert(*store_path.digest()) {
                continue;
            }
            let path_info = store
                .pathinfo_service()
                .get(*store_path.digest())
                .await
                .map_err(|error| RunError::Internal(format!("reading PathInfo for {store_path}: {error}")))?
                .ok_or_else(|| RunError::Build(format!("cas-push-store: store path not found: {store_path}")))?;
            if path_info.store_path != *store_path {
                return Err(RunError::Build(format!("cas-push-store: store path identity mismatch for {store_path}")));
            }
            selected.push(path_info);
        }
        let roots = selected
            .iter()
            .map(|pi| pi.store_path.to_absolute_path_with_prefix(input.store.store_dir))
            .collect::<Vec<_>>();
        let mut archive_bytes = Vec::new();
        let report = crunch_store::export_store_archive(
            &store,
            &selected,
            &mut archive_bytes,
            &crunch_store::ArchiveExportOptions {
                trust_unsigned: input.is_trust_unsigned,
            },
        )
        .await
        .map_err(|error| RunError::Build(format!("cas-push-store: exporting store closure archive: {error}")))?;
        Ok::<_, RunError>((archive_bytes, report, roots))
    })?;
    drop(runtime);

    validate_payload_size(archive_bytes.len()).map_err(|error| RunError::Build(error.to_string()))?;
    let object_id = CasObjectId::from_bytes(&archive_bytes);

    let peer_label = if let Some((to_uri, endpoint_id, addr)) = direct_target {
        let client = CasIrohClient::with_default_timeout().map_err(|error| RunError::Build(error.to_string()))?;
        client
            .register_peer(endpoint_id, SocketAddr::V4(addr))
            .map_err(|error| RunError::Build(error.to_string()))?;
        client
            .put_object(&endpoint_id, IROH_CAS_ALPN, &object_id, &archive_bytes)
            .map_err(|error| RunError::Build(error.to_string()))?;
        to_uri
    } else {
        let peers = input.peers.ok_or_else(|| RunError::Build("cas-push-store: --peers missing".to_string()))?;
        let host = input.host.ok_or_else(|| RunError::Build("cas-push-store: --host missing".to_string()))?;
        push_bytes_to_manifest_peer(peers, host, input.peer, input.capability, &object_id, &archive_bytes)?
    };

    assert!(!peer_label.is_empty());
    assert!(export_report.exported_count >= 1);
    Ok(CasStorePushSummary {
        status: "pushed",
        object: object_id.to_string(),
        bytes: archive_bytes.len(),
        exported_paths: export_report.exported_count,
        peer: peer_label,
        roots: root_labels,
    })
}

/// Fetch a BLAKE3-verified `mantle-store-archive-v1` object over Ed25519-pinned
/// Iroh QUIC (direct `--from iroh://...` or fleet `--peers`), import its verified
/// closure into the local Mantle store, and emit a JSON summary line to `stdout`.
pub(crate) fn run_rust_cache_cas_pull_store(input: CasStorePullInput<'_>) -> Result<(), RunError> {
    let summary = pull_store_closure_from_cas_peer(&input)?;
    let line = serde_json::to_string(&summary)
        .map_err(|error| RunError::Internal(format!("serializing CAS store pull summary: {error}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|error| RunError::Internal(format!("writing CAS store pull summary: {error}")))?;
    assert_eq!(summary.status, "pulled");
    Ok(())
}

/// Execute `cas-pull-store` and return its structured summary without writing to stdout.
pub(crate) fn pull_store_closure_from_cas_peer(input: &CasStorePullInput<'_>) -> Result<CasStorePullSummary, RunError> {
    let object_id = CasObjectId::parse(input.object).map_err(|error| RunError::Build(error.to_string()))?;
    let bytes = match (input.from, input.peers, input.host) {
        (Some(from_uri), None, None) => {
            let (endpoint_id, addr) =
                parse_direct_iroh_peer_uri(from_uri).map_err(|error| RunError::Build(error.to_string()))?;
            let client = CasIrohClient::with_default_timeout().map_err(|error| RunError::Build(error.to_string()))?;
            client
                .register_peer(endpoint_id, SocketAddr::V4(addr))
                .map_err(|error| RunError::Build(error.to_string()))?;
            match client
                .get_object(&endpoint_id, IROH_CAS_ALPN, &object_id)
                .map_err(|error| RunError::Build(error.to_string()))?
            {
                Some(bytes) => bytes,
                None => return Err(RunError::Build(format!("cas-http-not-found:{object_id}"))),
            }
        }
        (None, Some(peers), Some(host)) => fetch_bytes_from_manifest_peers(peers, host, input.capability, &object_id)?,
        _ => {
            return Err(RunError::Build(
                "cas-pull-store: specify either --from iroh://<64-hex>@<ip>[:<port>] or --peers with --host"
                    .to_string(),
            ));
        }
    };

    let parsed_explicit = crate::store_cmd::parse_trusted_public_keys(input.explicit_trusted_public_keys)?;
    let configured_keys = load_configured_trusted_public_keys(parsed_explicit.as_deref(), input.store.state_dir)?;
    let trusted_public_keys = if input.store.backend == crunch_store::StoreBackend::Casita {
        configured_keys.unwrap_or_default()
    } else {
        let keypair = load_or_generate_signing_keypair(None, input.store.state_dir, true)?;
        crunch_build::build_trusted_keys(&keypair, configured_keys.as_deref())
    };

    crunch_store::StoreConfig::preflight_backend_identity_for(
        input.store.backend,
        input.store.state_dir,
        input.store.store_dir,
        input.store.base_state_dirs,
        None,
    )
    .map_err(|error| RunError::Internal(format!("opening store: {error}")))?;
    let _guard = crunch_store::StoreMutationGuard::acquire_wait_bounded(
        input.store.state_dir,
        "mantle rust-cache cas-pull-store",
        STORE_CAS_LOCK_WAIT_TIMEOUT_MS,
    )
    .map_err(|error| RunError::Internal(format!("acquiring store mutation lock: {error}")))?;

    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("creating CAS store pull runtime: {error}")))?;
    let import_report = runtime.block_on(async {
        let mut store = open_cas_store_handle(input.store).await?;
        if input.store.backend == crunch_store::StoreBackend::Casita {
            store
                .recover_casita_gc_under_guard(&_guard)
                .await
                .map_err(|error| RunError::Build(format!("recovering Casita GC before store import: {error}")))?;
        }
        let mut cursor = Cursor::new(bytes.as_slice());
        crunch_store::import_store_archive(&store, &mut cursor, &crunch_store::ArchiveImportOptions {
            trust_unsigned: input.is_trust_unsigned,
            trusted_public_keys,
            materialize: input.is_materialize,
        })
        .await
        .map_err(|error| RunError::Build(format!("cas-pull-store: importing store closure archive: {error}")))
    })?;

    Ok(CasStorePullSummary {
        status: "pulled",
        object: object_id.to_string(),
        bytes: bytes.len(),
        imported: import_report.imported_count,
        skipped_present: import_report.skipped_already_present_count,
        paths: import_report.paths.into_iter().map(|entry| entry.store_path).collect(),
    })
}

fn parse_store_path_selectors(
    selectors: &[String],
    store_dir: &str,
) -> Result<Vec<nix_compat::store_path::StorePath<String>>, RunError> {
    let mut parsed = Vec::with_capacity(selectors.len());
    for selector in selectors {
        let store_path = if selector.starts_with('/') {
            nix_compat::store_path::StorePath::from_absolute_path_with_prefix(selector.as_bytes(), store_dir).map_err(
                |error| {
                    RunError::Build(format!(
                        "cas-push-store: invalid logical store path '{selector}' under {store_dir}: {error}"
                    ))
                },
            )?
        } else {
            nix_compat::store_path::StorePath::from_bytes(selector.as_bytes())
                .map_err(|error| RunError::Build(format!("cas-push-store: invalid store path '{selector}': {error}")))?
        };
        parsed.push(store_path);
    }
    Ok(parsed)
}

async fn open_cas_store_handle(ctx: CasStoreContext<'_>) -> Result<crunch_store::StoreHandle, RunError> {
    if ctx.store_dir.is_empty() || !Path::new(ctx.store_dir).is_absolute() {
        return Err(RunError::Internal(format!(
            "logical store directory must be absolute and non-empty: {:?}",
            ctx.store_dir
        )));
    }
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: ctx.backend,
        state_dir: ctx.state_dir.to_path_buf(),
        output_dir: ctx.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: ctx.store_dir.to_string(),
        base_state_dirs: ctx.base_state_dirs.to_vec(),
        source_admission: None,
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening store: {error}")))
}

fn read_bounded_cas_file(path: &Path) -> Result<Vec<u8>, RunError> {
    let file = fs::File::open(path)
        .map_err(|error| RunError::Build(format!("opening CAS push input {}: {error}", path.display())))?;
    let read_limit = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|error| RunError::Build(format!("reading CAS push input {}: {error}", path.display())))?;
    validate_payload_size(bytes.len()).map_err(|error| RunError::Build(error.to_string()))?;
    Ok(bytes)
}

fn write_file_atomic(out: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = match out.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            fs::create_dir_all(dir).map_err(|error| {
                RunError::Internal(format!("creating CAS output directory {}: {error}", dir.display()))
            })?;
            dir
        }
        Some(_) | None => Path::new("."),
    };
    let mut temp = NamedTempFile::new_in(parent).map_err(|error| {
        RunError::Internal(format!("creating temporary CAS output in {}: {error}", parent.display()))
    })?;
    temp.write_all(bytes)
        .map_err(|error| RunError::Internal(format!("writing CAS output {}: {error}", out.display())))?;
    temp.as_file()
        .sync_all()
        .map_err(|error| RunError::Internal(format!("syncing CAS output {}: {error}", out.display())))?;
    temp.persist(out)
        .map_err(|error| RunError::Internal(format!("persisting CAS output {}: {}", out.display(), error.error)))?;
    assert!(out.is_file());
    Ok(())
}

fn wait_for_shutdown_signal() -> Result<(), RunError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RunError::Internal(format!("creating CAS server signal runtime: {error}")))?;
    runtime.block_on(async {
        let mut termination = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| RunError::Internal(format!("registering CAS server SIGTERM handler: {error}")))?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.map_err(|error| RunError::Internal(format!("waiting for CAS server Ctrl-C: {error}")))?;
            }
            _ = termination.recv() => {}
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::net::Ipv4Addr;

    use crunch_rust_cache::cas_server::CasDirectoryStore;
    use crunch_rust_cache::fleet_peers::FLEET_CAS_PEERS_SCHEMA;
    use crunch_rust_cache::fleet_peers::FLEET_CAS_STORE_PREFIX;
    use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_TAILSCALE_ONLY;
    use crunch_rust_cache::fleet_peers::FleetCasPeer;
    use crunch_rust_cache::fleet_peers::FleetCasPeerManifest;

    use super::*;

    #[test]
    fn cas_serve_rejects_wildcard_and_public_bind_addresses_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_path = temp.path().join("cas-store");

        for rejected in [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 7780),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 7780),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 7780),
        ] {
            let mut ready_buf = Vec::new();
            let err = start_cas_server(rejected, &store_path, &mut ready_buf)
                .err()
                .expect("non-Tailscale bind must fail closed");
            assert!(
                err.message().contains("cas-http-non-tailscale-bind"),
                "unexpected error for {rejected}: {}",
                err.message()
            );
            assert!(ready_buf.is_empty(), "must not emit ready line on rejected bind");
            assert!(!store_path.exists(), "must not initialize store directory before bind policy passes");
        }
    }

    #[test]
    fn cas_fetch_rejects_invalid_64_hex_object_id_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let peers_path = temp.path().join("peers.json");
        let out_path = temp.path().join("out.bin");

        for bad_id in [
            "",
            "deadbeef",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let err = fetch_cas_object_to_path(&CasFetchInput {
                peers: &peers_path,
                host: "local-box",
                object: bad_id,
                out: &out_path,
                capability: None,
            })
            .expect_err("invalid 64-hex object ID must fail closed");
            assert!(
                err.message().contains("cas-http-invalid-object-id"),
                "unexpected error for {bad_id:?}: {}",
                err.message()
            );
            assert!(!out_path.exists());
        }
    }

    #[test]
    fn cas_serve_and_cas_fetch_loopback_roundtrip_verifies_blake3_and_writes_atomically() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_path = temp.path().join("cas-store");
        let payload = b"mantle-p3b-tailscale-cas-roundtrip-payload";
        let object_id = CasObjectId::from_bytes(payload);

        let store = CasDirectoryStore::open(store_path.clone()).expect("open store");
        store.put(&object_id, payload).expect("seed object");

        let mut ready_buf = Vec::new();
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let handle = start_cas_server(bind_addr, &store_path, &mut ready_buf).expect("start server");

        let ready_text = String::from_utf8(ready_buf).expect("utf8 ready line");
        let ready_json: serde_json::Value = serde_json::from_str(ready_text.trim()).expect("valid JSON ready line");
        assert_eq!(ready_json["status"], "listening");
        assert_eq!(ready_json["bind"], handle.local_addr().to_string());
        assert_eq!(ready_json["store"], store_path.display().to_string());

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "local-worker".to_string(),
                    address: "100.64.0.2".to_string(),
                    cache_endpoint: "http://100.64.0.2:7780".to_string(),
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
                FleetCasPeer {
                    host: "seed-peer".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: format!("http://{}", handle.local_addr()),
                    role: "coordinator".to_string(),
                    capabilities: vec!["rust-cache".to_string(), "nix-eval".to_string()],
                    transport: FLEET_CAS_TRANSPORT_TAILSCALE_ONLY.to_string(),
                    iroh_port: None,
                },
            ],
        };
        let peers_path = temp.path().join("peers.json");
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("manifest json")).expect("write peers");

        let out_path = temp.path().join("nested/output.bin");
        let summary = fetch_cas_object_to_path(&CasFetchInput {
            peers: &peers_path,
            host: "local-worker",
            object: object_id.as_str(),
            out: &out_path,
            capability: Some("rust-cache"),
        })
        .expect("cas-fetch roundtrip should succeed");

        assert_eq!(summary.status, "fetched");
        assert_eq!(summary.object, object_id.as_str());
        assert_eq!(summary.bytes, payload.len());
        assert_eq!(summary.out, out_path.display().to_string());
        assert_eq!(fs::read(&out_path).expect("read fetched file"), payload);

        let missing_id = CasObjectId::from_bytes(b"missing-object");
        let missing_out = temp.path().join("missing.bin");
        let missing_err = fetch_cas_object_to_path(&CasFetchInput {
            peers: &peers_path,
            host: "local-worker",
            object: missing_id.as_str(),
            out: &missing_out,
            capability: None,
        })
        .expect_err("missing object must fail closed");
        assert!(missing_err.message().contains("cas-http-not-found"));
        assert!(!missing_out.exists());

        handle.shutdown();
    }

    #[test]
    fn cas_serve_and_cas_fetch_iroh_only_end_to_end_over_quic() {
        use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;

        let temp = tempfile::tempdir().expect("tempdir");
        let store_a = temp.path().join("store-a");
        let store_b = temp.path().join("store-b");
        let key_a_path = temp.path().join("host-a.key");
        let key_b_path = temp.path().join("host-b.key");

        let payload = b"mantle-wave9-cli-cas-serve-and-cas-fetch-iroh-only-payload";
        let object_id = CasObjectId::from_bytes(payload);
        CasDirectoryStore::open(store_a.clone())
            .expect("open store a")
            .put(&object_id, payload)
            .expect("seed object in store a");

        // Start host-a with loopback HTTP + loopback Iroh QUIC.
        let mut ready_a = Vec::new();
        let server_a = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_a,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&key_a_path),
                peers: None,
                host: None,
            },
            &mut ready_a,
        )
        .expect("start host-a server");
        let iroh_a = server_a.iroh.as_ref().expect("host-a iroh handle");
        let host_a_iroh_uri = iroh_a.iroh_uri();
        let host_a_iroh_port = iroh_a.local_addr().port();

        let key_b = load_or_generate_iroh_signing_key(Some(&key_b_path)).expect("generate key b");
        let host_b_iroh_uri = crunch_rust_cache::cas_iroh::format_iroh_uri(&key_b.verifying_key().to_bytes());

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "host-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: host_a_iroh_uri,
                    role: "coordinator".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(host_a_iroh_port),
                },
                FleetCasPeer {
                    host: "host-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: host_b_iroh_uri,
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7781),
                },
            ],
        };
        let peers_path = temp.path().join("peers-iroh-only.json");
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("manifest json")).expect("write peers");

        // 1. Verify `cas-fetch` directly fetches from host-a over Iroh QUIC.
        let out_path = temp.path().join("fetched-via-iroh.bin");
        let summary = fetch_cas_object_to_path(&CasFetchInput {
            peers: &peers_path,
            host: "host-b",
            object: object_id.as_str(),
            out: &out_path,
            capability: Some("rust-cache"),
        })
        .expect("cas-fetch over iroh-only manifest should succeed");
        assert_eq!(summary.status, "fetched");
        assert_eq!(summary.bytes, payload.len());
        assert_eq!(fs::read(&out_path).expect("read output"), payload);

        // 2. Verify `cas-serve` refuses non-loopback HTTP bind with iroh-only manifest.
        let mut rejected_buf = Vec::new();
        let rejected = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10)), 7780),
                store: &store_b,
                iroh_bind: None,
                iroh_secret_key: None,
                peers: Some(&peers_path),
                host: Some("host-b"),
            },
            &mut rejected_buf,
        )
        .err()
        .expect("iroh-only manifest must reject non-loopback HTTP bind");
        assert!(
            rejected.message().contains("cas-http-transport-policy-rejected"),
            "unexpected error: {}",
            rejected.message()
        );
        assert!(!store_b.exists(), "must not create store before rejecting non-loopback bind");

        // 3. Start host-b on loopback HTTP with iroh-only read-through + companion Iroh QUIC listener.
        let mut ready_b = Vec::new();
        let server_b = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_b,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&key_b_path),
                peers: Some(&peers_path),
                host: Some("host-b"),
            },
            &mut ready_b,
        )
        .expect("start host-b server with iroh-only read-through");

        let local_client = CasHttpClient::default();
        let http_addr_b = SocketAddr::V4(server_b.local_addr());
        let fetched = local_client
            .get_object(http_addr_b, &object_id)
            .expect("HTTP GET on host-b must read-through over Iroh QUIC")
            .expect("object must be found");
        assert_eq!(fetched, payload);

        let metrics = local_client.metrics_text(http_addr_b).expect("GET /v1/cas/metrics");
        assert!(metrics.contains("mantle_cas_peer_hits_total 1\n"), "metrics:\n{metrics}");
        assert!(metrics.contains("mantle_cas_peer_hit_rate_permille 1000\n"), "metrics:\n{metrics}");

        server_b.shutdown();
        server_a.shutdown();
    }

    #[test]
    fn cas_serve_iroh_bind_policy_allows_rfc1918_peers_and_rejects_public_wildcard_link_local() {
        use std::net::Ipv6Addr;

        use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;

        let temp = tempfile::tempdir().expect("tempdir");
        let store_path = temp.path().join("cas-store");

        // 1. `--iroh-bind` must reject 0.0.0.0, public IPs, link-local, and IPv6 fail-closed before
        //    touching the store directory.
        for bad_iroh_bind in [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 7781),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 7781),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)), 7781),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 7781),
        ] {
            let mut ready_buf = Vec::new();
            let err = start_cas_server_with_options(
                CasServeInput {
                    bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    store: &store_path,
                    iroh_bind: Some(bad_iroh_bind),
                    iroh_secret_key: None,
                    peers: None,
                    host: None,
                },
                &mut ready_buf,
            )
            .err()
            .expect("disallowed --iroh-bind must fail closed");
            assert!(
                err.message().contains("cas-http-non-tailscale-bind"),
                "unexpected error for {bad_iroh_bind}: {}",
                err.message()
            );
            assert!(ready_buf.is_empty(), "must not emit ready line on rejected --iroh-bind");
            assert!(!store_path.exists(), "must not create store directory on rejected --iroh-bind");
        }

        // 2. An `iroh-only` manifest with RFC1918 LAN IPv4 peers wires read-through cleanly when HTTP
        //    `--bind` is loopback (`127.0.0.1`).
        let iroh_hex_a = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let iroh_hex_b = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let lan_manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "host-a".to_string(),
                    address: "192.168.1.252".to_string(),
                    cache_endpoint: format!("iroh://{iroh_hex_a}"),
                    role: "coordinator".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7781),
                },
                FleetCasPeer {
                    host: "host-b".to_string(),
                    address: "192.168.1.100".to_string(),
                    cache_endpoint: format!("iroh://{iroh_hex_b}"),
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7781),
                },
            ],
        };
        let peers_path = temp.path().join("peers-lan-iroh.json");
        fs::write(&peers_path, serde_json::to_vec(&lan_manifest).expect("manifest json")).expect("write peers");

        let mut ready_buf = Vec::new();
        let handle = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_path,
                iroh_bind: None,
                iroh_secret_key: None,
                peers: Some(&peers_path),
                host: Some("host-b"),
            },
            &mut ready_buf,
        )
        .expect("loopback HTTP + RFC1918 LAN iroh-only manifest must start cleanly");
        let ready_json: serde_json::Value =
            serde_json::from_slice(&ready_buf).expect("valid ready JSON line for LAN iroh-only manifest");
        assert_eq!(ready_json["status"], "listening");
        assert_eq!(ready_json["read_through_peers"], true);
        handle.shutdown();
    }

    #[test]
    fn cas_push_and_cas_fetch_iroh_only_roundtrip_and_rejects_self_or_unknown_peer() {
        use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;

        let temp = tempfile::tempdir().expect("tempdir");
        let store_a = temp.path().join("store-a");
        let key_a_path = temp.path().join("host-a.key");
        let key_b_path = temp.path().join("host-b.key");

        let mut ready_a = Vec::new();
        let server_a = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_a,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&key_a_path),
                peers: None,
                host: None,
            },
            &mut ready_a,
        )
        .expect("start host-a iroh server");
        let iroh_a = server_a.iroh.as_ref().expect("host-a iroh handle");
        let host_a_uri = iroh_a.iroh_uri();
        let host_a_port = iroh_a.local_addr().port();

        let key_b = load_or_generate_iroh_signing_key(Some(&key_b_path)).expect("generate key b");
        let host_b_uri = crunch_rust_cache::cas_iroh::format_iroh_uri(&key_b.verifying_key().to_bytes());

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "host-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: host_a_uri,
                    role: "coordinator".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(host_a_port),
                },
                FleetCasPeer {
                    host: "host-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: host_b_uri,
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7781),
                },
            ],
        };
        let peers_path = temp.path().join("peers-push.json");
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("manifest json")).expect("write peers");

        let payload = b"mantle-wave11-direct-lan-iroh-cas-push-fetch-roundtrip";
        let input_file = temp.path().join("input.bin");
        fs::write(&input_file, payload).expect("write input");

        // Reject self-host and unknown peers fail-closed.
        let self_err = push_file_to_cas_peer(&CasPushInput {
            peers: &peers_path,
            host: "host-b",
            file: &input_file,
            peer: Some("host-b"),
            capability: None,
        })
        .expect_err("self-host cas-push must fail closed");
        assert!(self_err.message().contains("must differ from --host"));

        let missing_err = push_file_to_cas_peer(&CasPushInput {
            peers: &peers_path,
            host: "host-b",
            file: &input_file,
            peer: Some("unknown-host"),
            capability: None,
        })
        .expect_err("unknown peer cas-push must fail closed");
        assert!(missing_err.message().contains("target peer not found"));

        // Push from host-b to host-a over Ed25519-pinned QUIC/TLS 1.3.
        let pushed = push_file_to_cas_peer(&CasPushInput {
            peers: &peers_path,
            host: "host-b",
            file: &input_file,
            peer: Some("host-a"),
            capability: None,
        })
        .expect("cas-push over Iroh QUIC should succeed");
        assert_eq!(pushed.status, "pushed");
        assert_eq!(pushed.peer, "host-a");
        assert_eq!(pushed.bytes, payload.len());
        assert_eq!(pushed.object, CasObjectId::from_bytes(payload).as_str());

        // Fetch it back via cas-fetch over Ed25519-pinned QUIC/TLS 1.3 and verify bytes.
        let out_file = temp.path().join("fetched.bin");
        let fetched = fetch_cas_object_to_path(&CasFetchInput {
            peers: &peers_path,
            host: "host-b",
            object: &pushed.object,
            out: &out_file,
            capability: Some("rust-cache"),
        })
        .expect("cas-fetch after cas-push should succeed");
        assert_eq!(fetched.status, "fetched");
        assert_eq!(fetched.bytes, payload.len());
        assert_eq!(fs::read(&out_file).expect("read fetched"), payload);

        server_a.shutdown();
    }

    #[test]
    fn cas_push_store_and_cas_pull_store_iroh_quic_closure_roundtrip_and_fail_closed_gates() {
        use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;
        use nix_compat::store_path::StorePath;
        use snix_store::nar::ingest_nar_and_hash;
        use snix_store::path_info::PathInfo;
        use tokio::io::AsyncWriteExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let cas_dir_a = temp.path().join("cas-a");
        let iroh_key_a_path = temp.path().join("peer-a-iroh.key");

        let peer_a_store_out = temp.path().join("peer-a-store");
        let peer_a_state = temp.path().join("peer-a-state");
        let peer_b_store_out = temp.path().join("peer-b-store");
        let peer_b_state = temp.path().join("peer-b-state");
        let peer_c_store_out = temp.path().join("peer-c-store");
        let peer_c_state = temp.path().join("peer-c-state");
        let peer_d_store_out = temp.path().join("peer-d-store");
        let peer_d_state = temp.path().join("peer-d-state");
        for dir in [
            &peer_a_store_out,
            &peer_a_state,
            &peer_b_store_out,
            &peer_b_state,
            &peer_c_store_out,
            &peer_c_state,
            &peer_d_store_out,
            &peer_d_state,
        ] {
            fs::create_dir_all(dir).expect("create test dir");
        }

        let store_prefix = "/mantle/store";
        let peer_a_keypair =
            load_or_generate_signing_keypair(None, &peer_a_state, true).expect("peer-a signing keypair");
        let peer_a_pub_key = peer_a_keypair.verifying_key.to_string();

        // Populate Peer A's Mantle store with a signed 2-path closure: root -> child.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (child_path, root_path) = rt.block_on(async {
            let store_a = crunch_store::StoreHandle::open(crunch_store::StoreConfig {
                backend: crunch_store::StoreBackend::Snix,
                state_dir: peer_a_state.clone(),
                output_dir: peer_a_store_out.clone(),
                remote_cache_urls: Vec::new(),
                fallback_mode: crunch_store::StoreFallbackMode::Practical,
                store_dir: store_prefix.to_string(),
                base_state_dirs: Vec::new(),
                source_admission: None,
            })
            .await
            .expect("open peer A store");

            async fn seed_signed_file(
                store: &crunch_store::StoreHandle,
                signing_key: &nix_compat::narinfo::SigningKey<ed25519_dalek::SigningKey>,
                name: &str,
                content: &[u8],
                references: Vec<StorePath<String>>,
            ) -> StorePath<String> {
                let mut nar_buf = Vec::new();
                {
                    let nar_writer = nix_compat::nar::writer::r#async::open(&mut nar_buf).await.expect("open nar");
                    let mut reader = std::io::Cursor::new(content);
                    nar_writer.file(false, content.len() as u64, &mut reader).await.expect("write nar file");
                    AsyncWriteExt::flush(&mut nar_buf).await.expect("flush nar");
                }
                let mut cursor = std::io::Cursor::new(nar_buf.as_slice());
                let (node, nar_sha256, nar_size) =
                    ingest_nar_and_hash(store.blob_service(), store.directory_service(), &mut cursor, &None)
                        .await
                        .expect("ingest nar");
                let digest_hash = blake3::hash(&nar_buf);
                let mut sp_digest = [0_u8; 20];
                sp_digest.copy_from_slice(&digest_hash.as_bytes()[..20]);
                let store_path: StorePath<String> =
                    StorePath::from_name_and_digest_fixed(name, sp_digest).expect("store path");
                let mut pi = PathInfo {
                    store_path: store_path.clone(),
                    node,
                    references,
                    nar_sha256,
                    nar_size,
                    signatures: Vec::new(),
                    deriver: None,
                    ca: None,
                };
                let sp_ref = pi.store_path.as_ref();
                let ref_refs = pi.references.iter().map(StorePath::as_ref).collect::<Vec<_>>();
                let fp = nix_compat::narinfo::fingerprint_with_store_dir(
                    &sp_ref,
                    &pi.nar_sha256,
                    pi.nar_size,
                    ref_refs.iter(),
                    store.store_dir(),
                );
                let sig = signing_key.sign(fp.as_bytes()).to_owned();
                pi.signatures.push(sig);
                store.pathinfo_service().put(pi).await.expect("persist pathinfo");
                store_path
            }

            let child = seed_signed_file(
                &store_a,
                &peer_a_keypair.signing_key,
                "iroh-dep-child",
                b"child-payload-over-quic",
                Vec::new(),
            )
            .await;
            let root = seed_signed_file(
                &store_a,
                &peer_a_keypair.signing_key,
                "iroh-app-root",
                b"root-payload-referencing-child",
                vec![child.clone()],
            )
            .await;
            (child, root)
        });
        drop(rt);

        // Start Peer A's Ed25519-pinned Iroh QUIC CAS server (zero HTTP Harmonia server!).
        let mut ready_a = Vec::new();
        let server_a = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &cas_dir_a,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&iroh_key_a_path),
                peers: None,
                host: None,
            },
            &mut ready_a,
        )
        .expect("start peer A Iroh QUIC server");
        let iroh_a = server_a.iroh.as_ref().expect("peer A Iroh server handle");
        let peer_a_direct_uri = format!("{}@{}", iroh_a.iroh_uri(), iroh_a.local_addr());

        // 1. Peer A exports the signed closure (root + child) and pushes over Ed25519-pinned Iroh QUIC.
        let root_abs = root_path.to_absolute_path_with_prefix(store_prefix);
        let push_summary = push_store_closure_to_cas_peer(&CasStorePushInput {
            store: CasStoreContext {
                output_dir: &peer_a_store_out,
                state_dir: &peer_a_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            to: Some(&peer_a_direct_uri),
            peers: None,
            host: None,
            peer: None,
            capability: None,
            is_trust_unsigned: false,
            paths: std::slice::from_ref(&root_abs),
        })
        .expect("cas-push-store over direct Iroh QUIC should succeed");
        assert_eq!(push_summary.status, "pushed");
        assert_eq!(push_summary.exported_paths, 2);
        assert_eq!(push_summary.roots, vec![root_abs.clone()]);

        // 2. Peer B pulls over Ed25519-pinned Iroh QUIC into Peer B's fresh Mantle store.
        let pull_summary = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_b_store_out,
                state_dir: &peer_b_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: Some(&peer_a_direct_uri),
            peers: None,
            host: None,
            object: &push_summary.object,
            capability: None,
            explicit_trusted_public_keys: std::slice::from_ref(&peer_a_pub_key),
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect("cas-pull-store over direct Iroh QUIC should succeed");
        assert_eq!(pull_summary.status, "pulled");
        assert_eq!(pull_summary.object, push_summary.object);
        assert_eq!(pull_summary.imported, 2);
        assert_eq!(pull_summary.skipped_present, 0);

        // Verify Peer B materialized both root and child with exact payload bytes and PathInfo!
        let peer_b_child_disk = peer_b_store_out.join(child_path.to_string());
        let peer_b_root_disk = peer_b_store_out.join(root_path.to_string());
        assert_eq!(fs::read(&peer_b_child_disk).expect("read peer B child"), b"child-payload-over-quic");
        assert_eq!(fs::read(&peer_b_root_disk).expect("read peer B root"), b"root-payload-referencing-child");

        // Repeat pull into Peer B is idempotent.
        let repeat_summary = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_b_store_out,
                state_dir: &peer_b_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: Some(&peer_a_direct_uri),
            peers: None,
            host: None,
            object: &push_summary.object,
            capability: None,
            explicit_trusted_public_keys: std::slice::from_ref(&peer_a_pub_key),
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect("repeat cas-pull-store should be idempotent");
        assert_eq!(repeat_summary.imported, 0);
        assert_eq!(repeat_summary.skipped_present, 2);

        // 3. Fail-closed gate A: wrong pinned Ed25519 endpoint ID rejected during TLS 1.3 handshake.
        let wrong_id_uri =
            format!("iroh://ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff@{}", iroh_a.local_addr());
        let bad_peer_err = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_c_store_out,
                state_dir: &peer_c_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: Some(&wrong_id_uri),
            peers: None,
            host: None,
            object: &push_summary.object,
            capability: None,
            explicit_trusted_public_keys: std::slice::from_ref(&peer_a_pub_key),
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect_err("wrong Ed25519 endpoint ID must fail closed");
        assert!(
            bad_peer_err.message().contains("iroh-quic-handshake"),
            "unexpected error for wrong Ed25519 pin: {}",
            bad_peer_err.message()
        );
        assert!(!peer_c_store_out.join(root_path.to_string()).exists());

        // 4. Fail-closed gate B: untrusted NAR signature rejected before admitting any path into Peer C.
        let untrusted_err = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_c_store_out,
                state_dir: &peer_c_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: Some(&peer_a_direct_uri),
            peers: None,
            host: None,
            object: &push_summary.object,
            capability: None,
            explicit_trusted_public_keys: &[],
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect_err("untrusted NAR signatures must fail closed");
        assert!(
            untrusted_err.message().contains("untrusted") || untrusted_err.message().contains("signature"),
            "unexpected error for untrusted signatures: {}",
            untrusted_err.message()
        );
        assert!(!peer_c_store_out.join(root_path.to_string()).exists());

        // 5. Fail-closed gate C: public IP rejected before any socket I/O.
        let public_uri = format!("{}@8.8.8.8:7781", iroh_a.iroh_uri());
        let public_err = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_c_store_out,
                state_dir: &peer_c_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: Some(&public_uri),
            peers: None,
            host: None,
            object: &push_summary.object,
            capability: None,
            explicit_trusted_public_keys: std::slice::from_ref(&peer_a_pub_key),
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect_err("public IP Iroh URI must fail closed");
        assert!(public_err.message().contains("cas-http-non-tailscale-bind"));

        // 6. Manifest (`--peers` + `--host`) iroh-only mode also pulls verified closure into Peer D.
        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "peer-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: iroh_a.iroh_uri(),
                    role: "coordinator".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(iroh_a.local_addr().port()),
                },
                FleetCasPeer {
                    host: "peer-d".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: "iroh://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                        .to_string(),
                    role: "worker".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7781),
                },
            ],
        };
        let peers_path = temp.path().join("peers-store-iroh.json");
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("manifest json")).expect("write peers");

        let manifest_pull = pull_store_closure_from_cas_peer(&CasStorePullInput {
            store: CasStoreContext {
                output_dir: &peer_d_store_out,
                state_dir: &peer_d_state,
                backend: crunch_store::StoreBackend::Snix,
                store_dir: store_prefix,
                base_state_dirs: &[],
            },
            from: None,
            peers: Some(&peers_path),
            host: Some("peer-d"),
            object: &push_summary.object,
            capability: Some("rust-cache"),
            explicit_trusted_public_keys: std::slice::from_ref(&peer_a_pub_key),
            is_trust_unsigned: false,
            is_materialize: true,
        })
        .expect("manifest iroh-only cas-pull-store should succeed");
        assert_eq!(manifest_pull.imported, 2);
        assert_eq!(
            fs::read(peer_d_store_out.join(root_path.to_string())).expect("read peer D root"),
            b"root-payload-referencing-child"
        );

        server_a.shutdown();
    }

    #[test]
    fn cas_peer_delta_pull_over_loopback_tcp_transfers_under_4_percent_and_falls_back_or_fails_closed() {
        use crunch_delta::store_transfer::PeerDeltaPullTelemetry;
        use crunch_delta::store_transfer::PeerDeltaTransferMode;
        use crunch_delta::store_transfer::encode_peer_delta_frame_bytes;
        use crunch_delta::store_transfer::read_peer_delta_request;
        use crunch_delta::store_transfer::write_peer_delta_frame;
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::TcpListener;
        use tokio::net::TcpStream;

        const HALF_MIB: usize = 512 * 1024;

        fn deterministic_bytes(len_bytes: usize, seed: u64) -> Vec<u8> {
            let mut out = Vec::with_capacity(len_bytes);
            let mut state = seed;
            for _ in 0..len_bytes {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                out.push((state >> 56) as u8);
            }
            out
        }

        fn cas_id_from_digest(digest: &[u8; 32]) -> CasObjectId {
            CasObjectId::parse(&data_encoding::HEXLOWER.encode(digest)).expect("valid 64-hex CasObjectId")
        }

        async fn run_one_tcp_pull(
            cas_dir: PathBuf,
            negotiator: FastCdcPeerDeltaNegotiator,
            request: PeerDeltaPullRequest,
            local_base: Option<&[u8]>,
            out_path: &Path,
            tamper_last_wire_byte: bool,
        ) -> Result<(PeerDeltaPullTelemetry, u64), String> {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback TCP peer listener");
            let peer_addr = listener.local_addr().expect("local addr");

            let server_task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept peer client");
                let req = read_peer_delta_request(&mut stream).await.expect("server read delta request");
                let store = CasDirectoryStore::open(cas_dir).expect("open sender CasDirectoryStore");
                let target_id = cas_id_from_digest(&req.target_digest);
                let target_bytes = store.get(&target_id).expect("read target").expect("target present in sender CAS");
                let base_bytes = req.base_digest.and_then(|digest| {
                    let base_id = cas_id_from_digest(&digest);
                    store.get(&base_id).expect("lookup base")
                });
                let frame =
                    negotiator.serve_bytes(&req, &target_bytes, base_bytes.as_deref()).expect("sender negotiate frame");
                if tamper_last_wire_byte {
                    let mut raw = encode_peer_delta_frame_bytes(&frame, req.max_payload_bytes).expect("encode frame");
                    let idx = raw.len() - 1;
                    raw[idx] ^= 0x01;
                    stream.write_all(&raw).await.expect("write tampered frame");
                    stream.flush().await.expect("flush tampered frame");
                } else {
                    let _written = write_peer_delta_frame(&mut stream, &frame, req.max_payload_bytes)
                        .await
                        .expect("write verified frame");
                }
            });

            let mut client = TcpStream::connect(peer_addr).await.expect("connect to loopback peer");
            let pull_res = negotiator.pull_over_stream(&mut client, &request, local_base).await;
            server_task.await.expect("server task join");
            let (outcome, framed_wire_bytes) = pull_res.map_err(|err| err.to_string())?;
            write_file_atomic(out_path, &outcome.payload).map_err(|err| err.to_string())?;
            Ok((outcome.telemetry, framed_wire_bytes))
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let cas_dir = temp.path().join("sender-cas");
        let store = CasDirectoryStore::open(cas_dir.clone()).expect("open sender CAS");

        let base_payload = deterministic_bytes(HALF_MIB, 0x3110_0000_0000_0001);
        let mut target_1b_payload = base_payload.clone();
        target_1b_payload[HALF_MIB / 2] ^= 0x01;
        let unrelated_random_payload = deterministic_bytes(HALF_MIB, 0x3110_0000_0000_0002);
        let absent_base_payload = deterministic_bytes(HALF_MIB, 0x3110_0000_0000_0003);

        let base_digest = *blake3::hash(&base_payload).as_bytes();
        let target_1b_digest = *blake3::hash(&target_1b_payload).as_bytes();
        let unrelated_digest = *blake3::hash(&unrelated_random_payload).as_bytes();
        let absent_base_digest = *blake3::hash(&absent_base_payload).as_bytes();

        store.put(&cas_id_from_digest(&base_digest), &base_payload).expect("seed base");
        store.put(&cas_id_from_digest(&target_1b_digest), &target_1b_payload).expect("seed 1-byte target");
        store
            .put(&cas_id_from_digest(&unrelated_digest), &unrelated_random_payload)
            .expect("seed random target");

        let negotiator = FastCdcPeerDeltaNegotiator::small_4k();
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");

        rt.block_on(async {
            // 1. 512 KiB 1-byte mutation over loopback TCP transfers < 4% bytes (VerifiedDelta).
            let out_delta = temp.path().join("out_delta.bin");
            let req_delta = PeerDeltaPullRequest::new(target_1b_digest, Some(base_digest));
            let (telemetry_delta, framed_delta_bytes) =
                run_one_tcp_pull(cas_dir.clone(), negotiator, req_delta, Some(&base_payload), &out_delta, false)
                    .await
                    .expect("512 KiB 1-byte mutation delta pull must succeed");
            assert_eq!(telemetry_delta.mode, PeerDeltaTransferMode::VerifiedDelta);
            assert_eq!(telemetry_delta.fallback_reason, None);
            assert_eq!(telemetry_delta.target_blake3, target_1b_digest);
            assert!(
                telemetry_delta.wire_bytes * 25 < HALF_MIB as u64,
                "expected < 4% delta wire bytes, got {} / {} bytes",
                telemetry_delta.wire_bytes,
                HALF_MIB,
            );
            assert!(
                framed_delta_bytes * 25 < HALF_MIB as u64,
                "expected < 4% TCP framed wire bytes, got {} / {} bytes",
                framed_delta_bytes,
                HALF_MIB,
            );
            println!(
                "cas loopback TCP 512KiB 1-byte mutation: target_bytes={} raw_wire_bytes={} ({:.2}%) framed_wire_bytes={} ({:.2}%) savings_bps={}",
                telemetry_delta.target_bytes,
                telemetry_delta.wire_bytes,
                (telemetry_delta.wire_bytes as f64 / telemetry_delta.target_bytes as f64) * 100.0,
                framed_delta_bytes,
                (framed_delta_bytes as f64 / telemetry_delta.target_bytes as f64) * 100.0,
                telemetry_delta.savings_bps,
            );
            assert_eq!(fs::read(&out_delta).expect("read delta output"), target_1b_payload);

            // 2. Absent base in sender CAS triggers clean FullBlob fallback (BaseUnavailable).
            let out_absent = temp.path().join("out_absent_base.bin");
            let req_absent = PeerDeltaPullRequest::new(target_1b_digest, Some(absent_base_digest));
            let (telemetry_absent, _) = run_one_tcp_pull(
                cas_dir.clone(),
                negotiator,
                req_absent,
                Some(&absent_base_payload),
                &out_absent,
                false,
            )
            .await
            .expect("absent base fallback must succeed");
            assert_eq!(telemetry_absent.mode, PeerDeltaTransferMode::FullBlob);
            assert_eq!(telemetry_absent.fallback_reason, Some(PeerDeltaFallbackReason::BaseUnavailable));
            assert_eq!(fs::read(&out_absent).expect("read absent-base output"), target_1b_payload);

            // 3. Unbeneficial random payload triggers clean FullBlob fallback (BelowSavingsThreshold).
            let out_random = temp.path().join("out_random_fallback.bin");
            let req_random = PeerDeltaPullRequest::new(unrelated_digest, Some(base_digest));
            let (telemetry_random, _) =
                run_one_tcp_pull(cas_dir.clone(), negotiator, req_random, Some(&base_payload), &out_random, false)
                    .await
                    .expect("unbeneficial random fallback must succeed");
            assert_eq!(telemetry_random.mode, PeerDeltaTransferMode::FullBlob);
            assert_eq!(telemetry_random.fallback_reason, Some(PeerDeltaFallbackReason::BelowSavingsThreshold));
            assert_eq!(fs::read(&out_random).expect("read random output"), unrelated_random_payload);

            // 4. 1-bit wire tamper in VerifiedDelta fails closed with zero corrupted write!
            let out_tampered_delta = temp.path().join("out_tampered_delta.bin");
            let err_delta = run_one_tcp_pull(
                cas_dir.clone(),
                negotiator,
                req_delta,
                Some(&base_payload),
                &out_tampered_delta,
                true,
            )
            .await
            .expect_err("1-bit wire tamper in VerifiedDelta must fail closed");
            assert!(err_delta.contains("digest verification"), "unexpected tamper delta error: {err_delta}");
            assert!(!out_tampered_delta.exists(), "tampered VerifiedDelta must never write output file");

            // 5. 1-bit wire tamper in FullBlob fails closed with zero corrupted write!
            let out_tampered_full = temp.path().join("out_tampered_full.bin");
            let err_full = run_one_tcp_pull(
                cas_dir.clone(),
                negotiator,
                req_absent,
                Some(&absent_base_payload),
                &out_tampered_full,
                true,
            )
            .await
            .expect_err("1-bit wire tamper in FullBlob must fail closed");
            assert!(err_full.contains("BLAKE3 verification"), "unexpected tamper full error: {err_full}");
            assert!(!out_tampered_full.exists(), "tampered FullBlob must never write output file");
        });

        // 6. Live `fetch_cas_object_to_path` identical local output short-circuits with zero network I/O.
        let identical_out = temp.path().join("already_present.bin");
        fs::write(&identical_out, &target_1b_payload).expect("seed local output");
        let missing_peers_path = temp.path().join("unused-peers.json");
        let identical_summary = fetch_cas_object_to_path(&CasFetchInput {
            peers: &missing_peers_path,
            host: "local-worker",
            object: cas_id_from_digest(&target_1b_digest).as_str(),
            out: &identical_out,
            capability: None,
        })
        .expect("identical local file must verify via Identical fast-path without peer network I/O");
        assert_eq!(identical_summary.status, "fetched");
        assert_eq!(identical_summary.bytes, HALF_MIB);
    }

    #[test]
    fn ranked_cas_session_uses_health_cache_and_self_heals_when_cached_peer_drops() {
        use crunch_rust_cache::fleet_peers::FLEET_CAS_TRANSPORT_IROH_ONLY;

        let temp = tempfile::tempdir().expect("tempdir");
        let store_a = temp.path().join("store-a");
        let store_b = temp.path().join("store-b");
        let key_a_path = temp.path().join("host-a.key");
        let key_b_path = temp.path().join("host-b.key");
        let key_c_path = temp.path().join("host-client.key");
        let key_dead_path = temp.path().join("host-dead.key");

        let payload_1 = b"mantle-cached-health-iroh-quic-payload-1";
        let payload_2 = b"mantle-cached-health-failover-payload-2";
        let obj_1 = CasObjectId::from_bytes(payload_1);
        let obj_2 = CasObjectId::from_bytes(payload_2);

        CasDirectoryStore::open(store_a.clone()).expect("store a").put(&obj_1, payload_1).expect("put a");
        CasDirectoryStore::open(store_b.clone()).expect("store b").put(&obj_2, payload_2).expect("put b");

        let mut ready_a = Vec::new();
        let server_a = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_a,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&key_a_path),
                peers: None,
                host: None,
            },
            &mut ready_a,
        )
        .expect("start server a");
        let mut ready_b = Vec::new();
        let server_b = start_cas_server_with_options(
            CasServeInput {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                store: &store_b,
                iroh_bind: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                iroh_secret_key: Some(&key_b_path),
                peers: None,
                host: None,
            },
            &mut ready_b,
        )
        .expect("start server b");

        let iroh_a = server_a.iroh.as_ref().expect("iroh a");
        let iroh_b = server_b.iroh.as_ref().expect("iroh b");
        let key_c = load_or_generate_iroh_signing_key(Some(&key_c_path)).expect("key c");
        let key_dead = load_or_generate_iroh_signing_key(Some(&key_dead_path)).expect("key dead");

        // Reserve an unused loopback port for the offline peer.
        let dead_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind dead udp");
        let dead_port = dead_sock.local_addr().expect("dead addr").port();
        drop(dead_sock);

        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
            peers: vec![
                FleetCasPeer {
                    host: "host-a".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: iroh_a.iroh_uri(),
                    role: "builder".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(iroh_a.local_addr().port()),
                },
                FleetCasPeer {
                    host: "host-b".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: iroh_b.iroh_uri(),
                    role: "builder".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(iroh_b.local_addr().port()),
                },
                FleetCasPeer {
                    host: "host-dead".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: crunch_rust_cache::cas_iroh::format_iroh_uri(&key_dead.verifying_key().to_bytes()),
                    role: "builder".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(dead_port),
                },
                FleetCasPeer {
                    host: "host-client".to_string(),
                    address: "127.0.0.1".to_string(),
                    cache_endpoint: crunch_rust_cache::cas_iroh::format_iroh_uri(&key_c.verifying_key().to_bytes()),
                    role: "workstation".to_string(),
                    capabilities: vec!["rust-cache".to_string()],
                    transport: FLEET_CAS_TRANSPORT_IROH_ONLY.to_string(),
                    iroh_port: Some(7789),
                },
            ],
        };
        let peers_path = temp.path().join("peers-cache-test.json");
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("json")).expect("write peers");

        // 1. Cold open probes with grace window (does not wait full 1200ms on host-dead) and populates
        //    cache.
        let session_cold = RankedCasSession::open(&peers_path, "host-client", Some("rust-cache")).expect("cold open");
        assert!(!session_cold.used_cached_health, "first open for fresh manifest must probe live");
        let (peer1, bytes1) = session_cold.fetch_object(&obj_1).expect("fetch obj_1");
        assert_eq!(peer1, "host-a");
        assert_eq!(bytes1, payload_1);

        // 2. Warm open reuses the local health cache without re-probing.
        let session_warm = RankedCasSession::open(&peers_path, "host-client", Some("rust-cache")).expect("warm open");
        assert!(session_warm.used_cached_health, "second open must hit peer-health cache");

        // 3. Drop host-a; warm session must fail over cleanly to host-b for obj_2 and push!
        server_a.shutdown();
        let (peer2, bytes2) = session_warm.fetch_object(&obj_2).expect("failover fetch obj_2 from host-b");
        assert_eq!(peer2, "host-b");
        assert_eq!(bytes2, payload_2);

        let pushed_payload = b"mantle-failover-push-after-host-a-dropped";
        let pushed_id = CasObjectId::from_bytes(pushed_payload);
        let pushed_peer = session_warm.push_object(&pushed_id, pushed_payload).expect("failover push to host-b");
        assert_eq!(pushed_peer, "host-b");

        server_b.shutdown();
    }
}
