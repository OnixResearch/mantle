#![forbid(unsafe_code)]
//! CLI subcommand shell for `mantle ca-store {publish, fetch, status}` (Layer 1:
//! Distributed Lazy Store & Unified Host State Overlay).

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use clap::Subcommand;
use crunch_rust_cache::cas_iroh::CasIrohClient;
use crunch_rust_cache::cas_iroh::IrohCasTransport;
use crunch_rust_cache::cas_iroh::build_iroh_client_for_manifest;
use crunch_rust_cache::cas_server::CasServerError;
use crunch_rust_cache::load_fleet_cas_peers;
use crunch_rust_cache_core::cas_http::CasHttpError;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::IROH_ENDPOINT_ID_BYTES;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_id;
use crunch_store::distributed_ca_store::CasHealthReport;
use crunch_store::distributed_ca_store::DEFAULT_CAS_HTTP_TIMEOUT_SECS;
use crunch_store::distributed_ca_store::DEFAULT_CAS_HTTP_URL;
use crunch_store::distributed_ca_store::DEFAULT_DEST_STORE_DIR;
use crunch_store::distributed_ca_store::DistributedCaStoreError;
use crunch_store::distributed_ca_store::FetchReceipt;
use crunch_store::distributed_ca_store::PublishReceipt;
use crunch_store::distributed_ca_store::UNIFIED_STATE_DIR_DEFAULT;
use crunch_store::distributed_ca_store::UnifiedStatePlan;
use crunch_store::distributed_ca_store::check_cas_http_health;
use crunch_store::distributed_ca_store::fetch_store_path_with_fallback;
use crunch_store::distributed_ca_store::inspect_local_state_facts;
use crunch_store::distributed_ca_store::publish_store_path_to_cas;
use crunch_store::distributed_ca_store::unify_state_plan;
use serde::Serialize;

const DEFAULT_FLEET_PEERS_PATH: &str = "/etc/kiln/mantle-cas-peers.json";
const STATUS_REPORT_SCHEMA: &str = "mantle.ca-store-status.v1";

#[derive(Parser, Debug)]
#[command(
    name = "mantle ca-store",
    about = "Distributed content-addressed store closure publication, verified fetch, and unified host state overlay"
)]
struct CaStoreCli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    action: CaStoreAction,
}

#[derive(Subcommand, Debug)]
enum CaStoreAction {
    /// Publish a store path into Aspen CAS (FastCDC chunks + closure manifest + narinfo index)
    Publish {
        /// Local store path to publish
        store_path: PathBuf,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Mantle/Kiln host state directory
        #[arg(long, default_value = UNIFIED_STATE_DIR_DEFAULT)]
        state_dir: PathBuf,
    },
    /// Fetch and atomically materialize a BLAKE3-verified store path closure from Aspen CAS
    Fetch {
        /// Store path or 32-char nixbase32 store hash to fetch
        store_ref: String,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Optional fleet Iroh CAS peers JSON manifest for peer fallback
        #[arg(long, env = "MANTLE_CAS_PEERS_FILE")]
        peers_file: Option<PathBuf>,

        /// Destination physical store directory for atomic materialization
        #[arg(long, default_value = DEFAULT_DEST_STORE_DIR)]
        dest_store: PathBuf,

        /// Mantle/Kiln host state directory
        #[arg(long, default_value = UNIFIED_STATE_DIR_DEFAULT)]
        state_dir: PathBuf,
    },
    /// Inspect Aspen CAS health and unified host state overlay status
    Status {
        /// Mantle/Kiln host state directory
        #[arg(long, default_value = UNIFIED_STATE_DIR_DEFAULT)]
        state_dir: PathBuf,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Optional fleet Iroh CAS peers JSON manifest
        #[arg(long, env = "MANTLE_CAS_PEERS_FILE")]
        peers_file: Option<PathBuf>,

        /// Local physical store directory to inspect
        #[arg(long, default_value = DEFAULT_DEST_STORE_DIR)]
        dest_store: PathBuf,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct CaStoreStatusOutput {
    pub schema: String,
    pub health: CasHealthReport,
    pub plan: UnifiedStatePlan,
}

struct IrohFallbackPool {
    client: Arc<CasIrohClient>,
    peers: Vec<(String, [u8; IROH_ENDPOINT_ID_BYTES])>,
}

impl IrohFallbackPool {
    fn open(peers_file: &Path, local_host: &str) -> Option<Self> {
        let manifest = load_fleet_cas_peers(peers_file).ok()?;
        let client = build_iroh_client_for_manifest(&manifest, local_host).ok()??;
        let mut peers = Vec::new();
        for peer in &manifest.peers {
            if peer.host == local_host {
                continue;
            }
            if let Ok(endpoint_id) = parse_iroh_endpoint_id(&peer.cache_endpoint) {
                peers.push((peer.host.clone(), endpoint_id));
            }
        }
        if peers.is_empty() {
            return None;
        }
        Some(Self { client, peers })
    }

    fn get_narinfo(&self, store_hash32: &str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError> {
        for (host, endpoint_id) in &self.peers {
            match self.client.get_keyed_json(endpoint_id, IROH_CAS_ALPN, CasKeyedNamespace::Narinfo, store_hash32) {
                Ok(Some(bytes)) => return Ok(Some((format!("iroh-peer:{host}"), bytes))),
                Ok(None) | Err(_) => {}
            }
        }
        Ok(None)
    }

    fn get_object(&self, digest_hex: &str) -> Result<Option<(String, Vec<u8>)>, DistributedCaStoreError> {
        let id =
            CasObjectId::parse(digest_hex).map_err(|err| DistributedCaStoreError::InvalidDigestHex(err.to_string()))?;
        for (host, endpoint_id) in &self.peers {
            match self.client.get_object(endpoint_id, IROH_CAS_ALPN, &id) {
                Ok(Some(bytes)) => return Ok(Some((format!("iroh-peer:{host}"), bytes))),
                Ok(None) => {}
                Err(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })) => {
                    return Err(DistributedCaStoreError::DigestMismatch {
                        context: format!("iroh-peer:{host}"),
                        expected,
                        actual,
                    });
                }
                Err(_) => {}
            }
        }
        Ok(None)
    }
}

fn current_local_host() -> String {
    if let Ok(host) = std::env::var("HOSTNAME")
        && !host.trim().is_empty()
    {
        return host.trim().to_string();
    }
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname")
        && !raw.trim().is_empty()
    {
        return raw.trim().to_string();
    }
    "localhost".to_string()
}

/// Fast-path CLI dispatcher invoked at the top of `cli::main()`.
///
/// Returns `None` if the invocation is not targeting `ca-store`, leaving all other
/// Mantle subcommands completely untouched.
pub fn try_main() -> Option<ExitCode> {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let (is_match, normalized_args) = extract_ca_store_args(&raw_args);
    if !is_match {
        return None;
    }

    let cli = match CaStoreCli::try_parse_from(normalized_args) {
        Ok(cli) => cli,
        Err(error) => {
            let exit_code = if error.use_stderr() { 2 } else { 0 };
            let _ = error.print();
            return Some(ExitCode::from(exit_code));
        }
    };

    let code = match execute_cli(cli) {
        Ok(()) => ExitCode::from(0),
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    };
    Some(code)
}

fn extract_ca_store_args(raw_args: &[OsString]) -> (bool, Vec<OsString>) {
    let mut forwarded: Vec<OsString> = Vec::new();
    let mut global_json = false;
    let mut idx = 1usize;

    while let Some(arg) = raw_args.get(idx) {
        if arg == "--json" {
            global_json = true;
            idx = idx.saturating_add(1);
            continue;
        }
        if arg == "ca-store" {
            forwarded.push(OsString::from("mantle ca-store"));
            if global_json {
                forwarded.push(OsString::from("--json"));
            }
            if let Some(rest) = raw_args.get(idx.saturating_add(1)..) {
                forwarded.extend_from_slice(rest);
            }
            return (true, forwarded);
        }
        return (false, Vec::new());
    }
    (false, Vec::new())
}

fn execute_cli(cli: CaStoreCli) -> Result<(), String> {
    let timeout = Duration::from_secs(DEFAULT_CAS_HTTP_TIMEOUT_SECS);
    match cli.action {
        CaStoreAction::Publish {
            store_path,
            cas_url,
            state_dir: _,
        } => {
            let receipt = run_publish(&store_path, &cas_url, timeout).map_err(|err| err.to_string())?;
            emit_publish_output(&receipt, cli.json)
        }
        CaStoreAction::Fetch {
            store_ref,
            cas_url,
            peers_file,
            dest_store,
            state_dir: _,
        } => {
            let receipt = run_fetch(&store_ref, &cas_url, peers_file.as_deref(), &dest_store, timeout)
                .map_err(|err| err.to_string())?;
            emit_fetch_output(&receipt, cli.json)
        }
        CaStoreAction::Status {
            state_dir,
            cas_url,
            peers_file,
            dest_store,
        } => {
            let status = run_status(&state_dir, &cas_url, peers_file.as_deref(), &dest_store, timeout);
            emit_status_output(&status, cli.json)
        }
    }
}

/// Publish a store path closure into Aspen CAS.
pub fn run_publish(
    store_path: &Path,
    cas_url: &str,
    timeout: Duration,
) -> Result<PublishReceipt, DistributedCaStoreError> {
    publish_store_path_to_cas(store_path, cas_url, timeout)
}

/// Fetch and atomically materialize a verified store path closure from Aspen CAS
/// with optional Iroh peer fallback.
pub fn run_fetch(
    store_ref: &str,
    cas_url: &str,
    peers_file: Option<&Path>,
    dest_store: &Path,
    timeout: Duration,
) -> Result<FetchReceipt, DistributedCaStoreError> {
    let local_host = current_local_host();
    let iroh_pool = peers_file.and_then(|path| IrohFallbackPool::open(path, &local_host));
    fetch_store_path_with_fallback(
        store_ref,
        cas_url,
        dest_store,
        timeout,
        |hash32| match iroh_pool.as_ref() {
            Some(pool) => pool.get_narinfo(hash32),
            None => Ok(None),
        },
        |digest| match iroh_pool.as_ref() {
            Some(pool) => pool.get_object(digest),
            None => Ok(None),
        },
    )
}

/// Inspect Aspen CAS health and unified host state overlay status.
#[must_use]
pub fn run_status(
    state_dir: &Path,
    cas_url: &str,
    peers_file: Option<&Path>,
    dest_store: &Path,
    timeout: Duration,
) -> CaStoreStatusOutput {
    let health = check_cas_http_health(cas_url, timeout);
    let effective_peers = peers_file.map(Path::to_path_buf).or_else(|| {
        let default_path = PathBuf::from(DEFAULT_FLEET_PEERS_PATH);
        if default_path.is_file() {
            Some(default_path)
        } else {
            None
        }
    });
    let peer_count = effective_peers
        .as_deref()
        .and_then(|path| load_fleet_cas_peers(path).ok())
        .map_or(0_u64, |manifest| u64::try_from(manifest.peers.len()).unwrap_or(u64::MAX));
    let facts = inspect_local_state_facts(state_dir, dest_store, cas_url, health.healthy, peer_count);
    let plan = unify_state_plan(&facts);
    CaStoreStatusOutput {
        schema: STATUS_REPORT_SCHEMA.to_string(),
        health,
        plan,
    }
}

fn emit_publish_output(receipt: &PublishReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered = serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize publish JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "published {} (hash32={}, nar_blake3={}, manifest_blake3={}, chunks={}, reused={}, bytes={})",
            receipt.store_path,
            receipt.store_hash32,
            receipt.nar_blake3,
            receipt.manifest_blake3,
            receipt.chunk_count,
            receipt.dedup_reused_chunks,
            receipt.total_bytes
        );
    }
    Ok(())
}

fn emit_fetch_output(receipt: &FetchReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered = serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize fetch JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "fetched {} -> {} (nar_blake3={}, source={}, chunks_fetched={}/{}, already_present={})",
            receipt.store_hash32,
            receipt.dest_path,
            receipt.nar_blake3,
            receipt.source,
            receipt.fetched_chunks,
            receipt.chunk_count,
            receipt.already_present
        );
    }
    Ok(())
}

fn emit_status_output(status: &CaStoreStatusOutput, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered = serde_json::to_string_pretty(status).map_err(|err| format!("serialize status JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "ca-store status: unified={} mode={:?} cas_healthy={} cas_url={} peers={} state_dir={}",
            status.plan.is_unified,
            status.plan.overlay_mode,
            status.health.healthy,
            status.health.cas_url,
            status.plan.cas_peer_count,
            status.plan.configured_state_dir
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::SocketAddr;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use crunch_rust_cache::cas_server::CasDirectoryStore;
    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_store::distributed_ca_store::StoreClosureManifest;

    use super::*;

    #[test]
    fn loopback_cas_http_server_publish_remove_fetch_and_status() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let cas_root = temp.path().join("cas-data");
        let store_dir = temp.path().join("store");
        let state_dir = temp.path().join("state");
        fs::create_dir_all(&store_dir).expect("create store dir");
        fs::create_dir_all(&state_dir).expect("create state dir");

        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_root.clone())
            .expect("bind real CasHttpServer")
            .spawn()
            .expect("spawn real CasHttpServer");
        let cas_url = format!("http://{}", server.local_addr());
        let timeout = Duration::from_secs(5);

        let status = run_status(&state_dir, &cas_url, None, &store_dir, timeout);
        assert!(status.health.healthy, "real CasHttpServer health endpoint must be healthy");
        assert_eq!(status.health.service.as_deref(), Some("mantle-cas-http"));
        assert!(status.plan.cas_healthy);

        let pkg_name = "2123456789abcdfghijklmnpqrsvwxyz-real-cas-pkg";
        let pkg_dir = store_dir.join(pkg_name);
        fs::create_dir_all(pkg_dir.join("bin")).expect("create bin dir");
        let bin_file = pkg_dir.join("bin/tool");
        let mut payload = b"#!/usr/bin/env nu\nprint 'layer1'\n".to_vec();
        payload.extend((0_u32..80_000).map(|idx| (idx.wrapping_mul(2_654_435_761) >> 24) as u8));
        fs::write(&bin_file, &payload).expect("write tool");
        #[cfg(unix)]
        fs::set_permissions(&bin_file, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        fs::write(pkg_dir.join("data.txt"), b"bit-identical-data").expect("write data");

        let pub_receipt = run_publish(&pkg_dir, &cas_url, timeout).expect("publish to real CasHttpServer");
        assert_eq!(pub_receipt.store_hash32, "2123456789abcdfghijklmnpqrsvwxyz");
        assert!(pub_receipt.chunk_count >= 2);
        assert_eq!(pub_receipt.dedup_reused_chunks, 0);

        fs::remove_dir_all(&pkg_dir).expect("remove original store path");
        assert!(!pkg_dir.exists());

        let fetch_receipt = run_fetch(&pub_receipt.store_hash32, &cas_url, None, &store_dir, timeout)
            .expect("fetch from real CasHttpServer");
        assert_eq!(fetch_receipt.nar_blake3, pub_receipt.nar_blake3);
        assert!(!fetch_receipt.already_present);
        assert_eq!(fs::read(&bin_file).expect("read restored tool"), payload);
        assert_eq!(fs::read(pkg_dir.join("data.txt")).expect("read restored data"), b"bit-identical-data");
        #[cfg(unix)]
        {
            let mode = fs::metadata(&bin_file).expect("stat restored tool").permissions().mode();
            assert_ne!(mode & 0o111, 0, "executable bit must be preserved across CasHttpServer round-trip");
        }

        // Tamper a chunk on disk inside CasDirectoryStore and verify fail-closed rejection before touching
        // dest.
        let dest2 = temp.path().join("store-tamper");
        fs::create_dir_all(&dest2).expect("create dest2");
        let cas_store = CasDirectoryStore::open(cas_root).expect("open CasDirectoryStore");
        let manifest_bytes = cas_store
            .get_keyed(CasKeyedNamespace::Narinfo, &pub_receipt.store_hash32)
            .expect("read narinfo")
            .expect("narinfo present");
        let manifest = StoreClosureManifest::from_json_bytes_verified(&manifest_bytes).expect("parse manifest");
        let first_chunk_id = CasObjectId::parse(&manifest.chunks[0].blake3).expect("parse chunk id");
        let chunk_path = cas_store.object_path(&first_chunk_id);
        let mut corrupt = fs::read(&chunk_path).expect("read chunk file");
        corrupt[0] ^= 0xff;
        fs::write(&chunk_path, corrupt).expect("corrupt chunk on disk");

        let err = run_fetch(&pub_receipt.store_hash32, &cas_url, None, &dest2, timeout)
            .expect_err("corrupted chunk must fail closed");
        assert!(
            matches!(
                err,
                DistributedCaStoreError::DigestMismatch { .. }
                    | DistributedCaStoreError::HttpStatus { status: 400, .. }
            ),
            "expected fail-closed digest rejection, got {err:?}"
        );
        assert!(!dest2.join(pkg_name).exists(), "dest must not be touched when CAS rejects corrupted chunk");
    }

    #[test]
    fn cli_arg_extraction_matches_ca_store_only() {
        let matched = extract_ca_store_args(&[
            OsString::from("mantle"),
            OsString::from("--json"),
            OsString::from("ca-store"),
            OsString::from("status"),
        ]);
        assert!(matched.0);
        assert_eq!(matched.1, vec![
            OsString::from("mantle ca-store"),
            OsString::from("--json"),
            OsString::from("status"),
        ]);

        let unmatched = extract_ca_store_args(&[OsString::from("mantle"), OsString::from("status")]);
        assert!(!unmatched.0);
    }
}
