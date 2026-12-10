//! Thin imperative CLI shell for `mantle rust-cache cas-serve`,
//! `mantle rust-cache cas-fetch`, and `mantle rust-cache cas-push`.
//!
//! All Tailscale/RFC1918 bind-address policy, peer manifest validation,
//! deterministic peer ranking, and BLAKE3 digest verification delegate to
//! `crunch-rust-cache` and `crunch-rust-cache-core`.

use std::fs;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;

use crunch_rust_cache::cas_http::CasHttpError;
use crunch_rust_cache::cas_http::CasObjectId;
use crunch_rust_cache::cas_http::CasPeerEndpoint;
use crunch_rust_cache::cas_http::CasPeerLookupPlan;
use crunch_rust_cache::cas_http::CasTransportMode;
use crunch_rust_cache::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache::cas_http::select_peer_endpoints_for_mode;
use crunch_rust_cache::cas_http::transport_mode_for_manifest;
use crunch_rust_cache::cas_http::validate_cas_bind_addr;
use crunch_rust_cache::cas_http::validate_iroh_cas_bind_addr;
use crunch_rust_cache::cas_http::validate_payload_size;
use crunch_rust_cache::cas_iroh::CasIrohServer;
use crunch_rust_cache::cas_iroh::CasIrohServerHandle;
use crunch_rust_cache::cas_iroh::IrohCasTransport;
use crunch_rust_cache::cas_iroh::build_iroh_client_for_manifest;
use crunch_rust_cache::cas_iroh::load_or_generate_iroh_signing_key;
use crunch_rust_cache::cas_server::CasHttpClient;
use crunch_rust_cache::cas_server::CasHttpServer;
use crunch_rust_cache::cas_server::CasServerHandle;
use crunch_rust_cache::fleet_peers::rank_peers_for_host;
use crunch_rust_cache::load_fleet_cas_peers;
use serde::Serialize;
use tempfile::NamedTempFile;

use crate::errors::RunError;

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
    let manifest = load_fleet_cas_peers(input.peers).map_err(|error| RunError::Build(error.to_string()))?;
    let mode = transport_mode_for_manifest(&manifest);
    let plan = CasPeerLookupPlan::from_manifest_with_mode(&manifest, input.host, input.capability, object_id, mode);
    let mut client = CasHttpClient::default().with_transport_mode(mode);
    if let Some(iroh_client) =
        build_iroh_client_for_manifest(&manifest, input.host).map_err(|error| RunError::Build(error.to_string()))?
    {
        client = client.with_iroh_transport(iroh_client);
    }
    let bytes = match client.fetch_through_plan(&plan, None).map_err(|error| RunError::Build(error.to_string()))? {
        Some(bytes) => bytes,
        None => return Err(RunError::Build(format!("cas-http-not-found:{}", plan.object_id))),
    };

    write_file_atomic(input.out, &bytes)?;
    assert!(input.out.is_file());
    Ok(CasFetchSummary {
        status: "fetched",
        object: plan.object_id.to_string(),
        bytes: bytes.len(),
        out: input.out.display().to_string(),
    })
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
    let manifest = load_fleet_cas_peers(input.peers).map_err(|error| RunError::Build(error.to_string()))?;
    let mode = transport_mode_for_manifest(&manifest);

    let (target_host, target_endpoint) = if let Some(explicit_peer) = input.peer {
        if explicit_peer == input.host {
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
        (peer.host.clone(), endpoint)
    } else {
        let ranked = rank_peers_for_host(&manifest, input.host, input.capability);
        let mut chosen = None;
        for peer in ranked {
            let Ok(parsed) = CasPeerEndpoint::parse(&peer.cache_endpoint) else {
                continue;
            };
            if let Ok(selected) = select_peer_endpoints_for_mode(&[parsed], mode)
                && let Some(endpoint) = selected.into_iter().next()
            {
                chosen = Some((peer.host.clone(), endpoint));
                break;
            }
        }
        chosen.ok_or_else(|| RunError::Build("cas-push: no eligible remote peer in manifest".to_string()))?
    };

    match target_endpoint {
        CasPeerEndpoint::Iroh { endpoint_id, alpn } => {
            let iroh_client = build_iroh_client_for_manifest(&manifest, input.host)
                .map_err(|error| RunError::Build(error.to_string()))?
                .ok_or_else(|| {
                    RunError::Build(format!("cas-push: no direct Iroh address resolved for peer {target_host}"))
                })?;
            iroh_client
                .put_object(&endpoint_id, alpn, &object_id, &bytes)
                .map_err(|error| RunError::Build(error.to_string()))?;
        }
        CasPeerEndpoint::HttpTailnet { url } => {
            let (addr, _prefix) = parse_peer_http_endpoint(&url).map_err(|error| RunError::Build(error.to_string()))?;
            let client = CasHttpClient::default().with_transport_mode(mode);
            client
                .put_object(SocketAddr::V4(addr), &object_id, &bytes)
                .map_err(|error| RunError::Build(error.to_string()))?;
        }
    }

    assert!(!target_host.is_empty());
    Ok(CasPushSummary {
        status: "pushed",
        object: object_id.to_string(),
        bytes: bytes.len(),
        peer: target_host,
    })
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
}
