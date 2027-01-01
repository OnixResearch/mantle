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
use crunch_store::distributed_ca_store::DEFAULT_LARGE_BLOB_CHUNK_BYTES;
use crunch_store::distributed_ca_store::DeltaFetchBasis;
use crunch_store::distributed_ca_store::DistributedCaStoreError;
use crunch_store::distributed_ca_store::FetchReceipt;
use crunch_store::distributed_ca_store::LargeBlobGetReceipt;
use crunch_store::distributed_ca_store::LargeBlobPutReceipt;
use crunch_store::distributed_ca_store::LargeBlobVerifyReceipt;
use crunch_store::distributed_ca_store::PublishReceipt;
use crunch_store::distributed_ca_store::SyncDirReceipt;
use crunch_store::distributed_ca_store::UNIFIED_CAS_DIR_DEFAULT;
use crunch_store::distributed_ca_store::UNIFIED_STATE_DIR_DEFAULT;
use crunch_store::distributed_ca_store::UnifiedCasBlobPermit;
use crunch_store::distributed_ca_store::UnifiedStatePlan;
use crunch_store::distributed_ca_store::UnifyBlobsOptions;
use crunch_store::distributed_ca_store::UnifyCasBlobsReport;
use crunch_store::distributed_ca_store::check_cas_http_health;
use crunch_store::distributed_ca_store::fetch_store_path_with_fallback_and_delta_basis;
use crunch_store::distributed_ca_store::get_large_blob_from_cas;
use crunch_store::distributed_ca_store::inspect_local_state_facts;
use crunch_store::distributed_ca_store::publish_store_path_to_cas_with_delta_base;
use crunch_store::distributed_ca_store::put_large_blob_to_cas;
use crunch_store::distributed_ca_store::sync_dir_to_cas;
use crunch_store::distributed_ca_store::unify_local_blobs_into_cas_with_options;
use crunch_store::distributed_ca_store::unify_state_plan;
use crunch_store::distributed_ca_store::verify_large_blob_manifest;
use serde::Serialize;

use crate::ca_root_cmd::CaRootSetRequest;
use crate::ca_root_cmd::run_ca_root_set;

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

        /// Optional previous store path used to compute `delta.v1` (`zstd --patch-from`) patches
        #[arg(long)]
        delta_base: Option<PathBuf>,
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

        /// Optional local basis directory (previous store path or store root) for `delta.v1`
        /// reconstruction
        #[arg(long = "delta-basis-dir")]
        delta_basis_dirs: Vec<PathBuf>,

        /// Optional local sharded Aspen CAS directory checked for local delta basis blobs
        #[arg(long)]
        local_cas_dir: Option<PathBuf>,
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
    /// Stream a large file into fixed-size BLAKE3 chunks and publish a sealed manifest to Aspen CAS
    PutLarge {
        /// Local file path to chunk and publish (e.g. a multi-GB GGUF model)
        file: PathBuf,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Chunk size in bytes (default: 4 MiB)
        #[arg(long, default_value_t = DEFAULT_LARGE_BLOB_CHUNK_BYTES)]
        chunk_bytes: usize,

        /// Direct local sharded CAS directory (avoids HTTP body overhead for huge files)
        #[arg(long)]
        hardlink_cas_dir: Option<PathBuf>,

        /// Optional replicated CA root name to advance to the published manifest digest
        #[arg(long)]
        cas_root_name: Option<String>,

        /// Optional manifest asset basename override (defaults to file basename)
        #[arg(long)]
        name: Option<String>,
    },
    /// Stream-reassemble and BLAKE3-verify a chunked large blob from Aspen CAS to disk
    GetLarge {
        /// 64-hex BLAKE3 digest of the VerifiedChunkedBlobManifest object
        manifest_digest: String,

        /// Destination file path for atomic verified write
        dest: PathBuf,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Optional direct local sharded CAS directory to read from instead of HTTP
        #[arg(long)]
        local_cas_dir: Option<PathBuf>,
    },
    /// Stream-verify a chunked large-blob manifest and every referenced chunk fail-closed
    VerifyLarge {
        /// 64-hex BLAKE3 digest of the VerifiedChunkedBlobManifest object
        manifest_digest: String,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Optional direct local sharded CAS directory to verify against instead of HTTP
        #[arg(long)]
        local_cas_dir: Option<PathBuf>,
    },
    /// Hardlink/reflink-unify local blobs under `<state-dir>/blobs` and optional `--store-dir`
    /// trees into `<cas-dir>/objects/<aa>/<64-hex>`
    UnifyBlobs {
        /// Canonical unified host state directory
        #[arg(long, default_value = UNIFIED_STATE_DIR_DEFAULT)]
        state_dir: PathBuf,

        /// Canonical unified Aspen CAS directory
        #[arg(long, default_value = UNIFIED_CAS_DIR_DEFAULT)]
        cas_dir: PathBuf,

        /// Optional store directory (e.g. /mantle/store) whose read-only files are unified into CAS
        #[arg(long = "store-dir")]
        store_dirs: Vec<PathBuf>,

        /// Allow byte-copy fallback when hardlink and FICLONE reflink are unavailable (preflights
        /// available disk space for total copy bytes + 20% headroom before copying)
        #[arg(long, default_value_t = false)]
        allow_copy: bool,
    },
    /// Deterministically index a local directory into Aspen CAS via idempotent UCAN PUT
    SyncDir {
        /// Local directory to index into Aspen CAS
        dir: PathBuf,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780)
        #[arg(long, default_value = DEFAULT_CAS_HTTP_URL, env = "MANTLE_CAS_URL")]
        cas_url: String,

        /// Optional logical manifest key recorded in the deterministic directory manifest
        #[arg(long)]
        manifest_key: Option<String>,

        /// Optional replicated CA root name to advance to the synced directory manifest digest
        #[arg(long)]
        cas_root_name: Option<String>,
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
            if let Ok(Some(bytes)) =
                self.client.get_keyed_json(endpoint_id, IROH_CAS_ALPN, CasKeyedNamespace::Narinfo, store_hash32)
            {
                return Ok(Some((format!("iroh-peer:{host}"), bytes)));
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
            delta_base,
        } => {
            let receipt = run_publish_with_delta_base(&store_path, &cas_url, delta_base.as_deref(), timeout)
                .map_err(|err| err.to_string())?;
            emit_publish_output(&receipt, cli.json)
        }
        CaStoreAction::Fetch {
            store_ref,
            cas_url,
            peers_file,
            dest_store,
            state_dir: _,
            delta_basis_dirs,
            local_cas_dir,
        } => {
            let effective_local_cas_dir = local_cas_dir.or_else(|| {
                let default_cas = PathBuf::from(UNIFIED_CAS_DIR_DEFAULT);
                default_cas.is_dir().then_some(default_cas)
            });
            let basis = DeltaFetchBasis {
                local_cas_dir: effective_local_cas_dir,
                delta_basis_dirs,
            };
            let receipt = run_fetch_with_delta_basis(
                &store_ref,
                &cas_url,
                peers_file.as_deref(),
                &dest_store,
                Some(&basis),
                timeout,
            )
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
        CaStoreAction::PutLarge {
            file,
            cas_url,
            chunk_bytes,
            hardlink_cas_dir,
            cas_root_name,
            name,
        } => {
            let receipt = run_put_large(
                &file,
                name.as_deref(),
                chunk_bytes,
                &cas_url,
                hardlink_cas_dir.as_deref(),
                cas_root_name.as_deref(),
                timeout,
            )?;
            emit_put_large_output(&receipt, cli.json)
        }
        CaStoreAction::GetLarge {
            manifest_digest,
            dest,
            cas_url,
            local_cas_dir,
        } => {
            let receipt = run_get_large(&manifest_digest, &dest, &cas_url, local_cas_dir.as_deref(), timeout)
                .map_err(|err| err.to_string())?;
            emit_get_large_output(&receipt, cli.json)
        }
        CaStoreAction::VerifyLarge {
            manifest_digest,
            cas_url,
            local_cas_dir,
        } => {
            let receipt = run_verify_large(&manifest_digest, &cas_url, local_cas_dir.as_deref(), timeout)
                .map_err(|err| err.to_string())?;
            emit_verify_large_output(&receipt, cli.json)
        }
        CaStoreAction::UnifyBlobs {
            state_dir,
            cas_dir,
            store_dirs,
            allow_copy,
        } => {
            let report = run_unify_blobs_with_options(&state_dir, &cas_dir, &store_dirs, allow_copy)
                .map_err(|err| err.to_string())?;
            emit_unify_blobs_output(&report, cli.json)
        }
        CaStoreAction::SyncDir {
            dir,
            cas_url,
            manifest_key,
            cas_root_name,
        } => {
            let receipt = run_sync_dir(&dir, &cas_url, manifest_key.as_deref(), cas_root_name.as_deref(), timeout)?;
            emit_sync_dir_output(&receipt, cli.json)
        }
    }
}

/// Publish a store path closure into Aspen CAS.
pub fn run_publish(
    store_path: &Path,
    cas_url: &str,
    timeout: Duration,
) -> Result<PublishReceipt, DistributedCaStoreError> {
    run_publish_with_delta_base(store_path, cas_url, None, timeout)
}

/// Publish a store path closure into Aspen CAS with an optional `--delta-base` store path
/// for `delta.v1` (`zstd --patch-from`) patch generation.
pub fn run_publish_with_delta_base(
    store_path: &Path,
    cas_url: &str,
    delta_base: Option<&Path>,
    timeout: Duration,
) -> Result<PublishReceipt, DistributedCaStoreError> {
    publish_store_path_to_cas_with_delta_base(store_path, cas_url, delta_base, timeout)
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
    run_fetch_with_delta_basis(store_ref, cas_url, peers_file, dest_store, None, timeout)
}

/// Fetch and atomically materialize a verified store path closure from Aspen CAS
/// with optional Iroh peer fallback and optional local `delta.v1` basis lookup.
pub fn run_fetch_with_delta_basis(
    store_ref: &str,
    cas_url: &str,
    peers_file: Option<&Path>,
    dest_store: &Path,
    delta_basis: Option<&DeltaFetchBasis>,
    timeout: Duration,
) -> Result<FetchReceipt, DistributedCaStoreError> {
    let local_host = current_local_host();
    let iroh_pool = peers_file.and_then(|path| IrohFallbackPool::open(path, &local_host));
    fetch_store_path_with_fallback_and_delta_basis(
        store_ref,
        cas_url,
        dest_store,
        delta_basis,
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

/// Stream a large file into fixed-size BLAKE3 chunks and publish its sealed manifest,
/// optionally advancing a replicated CA root (`--cas-root-name`).
pub fn run_put_large(
    file: &Path,
    name_override: Option<&str>,
    chunk_bytes: usize,
    cas_url: &str,
    hardlink_cas_dir: Option<&Path>,
    cas_root_name: Option<&str>,
    timeout: Duration,
) -> Result<LargeBlobPutReceipt, String> {
    let mut receipt = put_large_blob_to_cas(file, name_override, chunk_bytes, cas_url, hardlink_cas_dir, timeout)
        .map_err(|err| err.to_string())?;
    if let Some(root_name) = cas_root_name {
        let root_resp = run_ca_root_set(&CaRootSetRequest {
            name: root_name.to_string(),
            root_blake3: receipt.manifest_blake3.clone(),
            host: current_local_host(),
            kiln_fence: 0,
            cas_url: cas_url.to_string(),
            timestamp_ms: None,
        })
        .map_err(|err| err.to_string())?;
        receipt.cas_root_name = Some(root_resp.pointer.name);
        receipt.cas_root_generation = Some(root_resp.pointer.generation);
    }
    Ok(receipt)
}

/// Stream-reassemble and BLAKE3-verify a chunked large blob from Aspen CAS to `dest`.
pub fn run_get_large(
    manifest_digest: &str,
    dest: &Path,
    cas_url: &str,
    local_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<LargeBlobGetReceipt, DistributedCaStoreError> {
    get_large_blob_from_cas(manifest_digest, dest, cas_url, local_cas_dir, timeout)
}

/// Stream-verify a chunked large-blob manifest and every referenced chunk fail-closed.
pub fn run_verify_large(
    manifest_digest: &str,
    cas_url: &str,
    local_cas_dir: Option<&Path>,
    timeout: Duration,
) -> Result<LargeBlobVerifyReceipt, DistributedCaStoreError> {
    verify_large_blob_manifest(manifest_digest, cas_url, local_cas_dir, timeout)
}

/// Attempt a zero-copy Linux `FICLONE` CoW reflink ONLY (NEVER falls back to byte copying).
#[cfg(target_os = "linux")]
fn try_reflink_only(src: &Path, dst: &Path) -> std::io::Result<bool> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if !src_meta.file_type().is_file() {
        return Ok(false);
    }
    let src_file = std::fs::File::open(src)?;
    let dst_file = std::fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    match rustix::fs::ioctl_ficlone(&dst_file, &src_file) {
        Ok(()) => {
            drop(dst_file);
            if let Err(err) = std::fs::set_permissions(dst, src_meta.permissions()) {
                let _ = std::fs::remove_file(dst);
                return Err(err);
            }
            Ok(true)
        }
        Err(errno) => {
            let err = std::io::Error::from(errno);
            drop(dst_file);
            let _ = std::fs::remove_file(dst);
            if matches!(
                err.raw_os_error(),
                Some(
                    libc::EOPNOTSUPP
                        | libc::EXDEV
                        | libc::EINVAL
                        | libc::ENOSYS
                        | libc::ENOTTY
                        | libc::EPERM
                        | libc::ETXTBSY
                )
            ) {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn try_reflink_only(_src: &Path, _dst: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// Admit a sealed [`UnifiedCasBlobPermit`] and hardlink-unify `<state-dir>/blobs` into
/// `<cas-dir>/objects/<aa>/<64-hex>`.
pub fn run_unify_blobs(state_dir: &Path, cas_dir: &Path) -> Result<UnifyCasBlobsReport, DistributedCaStoreError> {
    run_unify_blobs_with_store_dirs(state_dir, cas_dir, &[])
}

/// Admit a sealed [`UnifiedCasBlobPermit`] and unify `<state-dir>/blobs` plus any
/// read-only regular files (`0444`/`0555`) under `extra_store_dirs` (e.g. `/mantle/store`) into
/// `<cas-dir>/objects/<aa>/<64-hex>` using zero-copy hardlinks or Linux `FICLONE` CoW reflinks
/// (`allow_copy = false`).
pub fn run_unify_blobs_with_store_dirs(
    state_dir: &Path,
    cas_dir: &Path,
    extra_store_dirs: &[PathBuf],
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError> {
    run_unify_blobs_with_options(state_dir, cas_dir, extra_store_dirs, false)
}

/// Admit a sealed [`UnifiedCasBlobPermit`] and unify `<state-dir>/blobs` plus any
/// read-only regular files (`0444`/`0555`) under `extra_store_dirs` into
/// `<cas-dir>/objects/<aa>/<64-hex>` with explicit `allow_copy` control.
pub fn run_unify_blobs_with_options(
    state_dir: &Path,
    cas_dir: &Path,
    extra_store_dirs: &[PathBuf],
    allow_copy: bool,
) -> Result<UnifyCasBlobsReport, DistributedCaStoreError> {
    let permit = UnifiedCasBlobPermit::admit(state_dir, cas_dir)?;
    unify_local_blobs_into_cas_with_options(
        &permit,
        extra_store_dirs,
        UnifyBlobsOptions { allow_copy },
        try_reflink_only,
    )
}

/// Deterministically index a local directory into Aspen CAS via idempotent UCAN `PUT`,
/// optionally advancing a replicated CA root (`--cas-root-name`).
pub fn run_sync_dir(
    dir: &Path,
    cas_url: &str,
    manifest_key: Option<&str>,
    cas_root_name: Option<&str>,
    timeout: Duration,
) -> Result<SyncDirReceipt, String> {
    let mut receipt = sync_dir_to_cas(dir, cas_url, manifest_key, timeout).map_err(|err| err.to_string())?;
    if let Some(root_name) = cas_root_name {
        let root_resp = run_ca_root_set(&CaRootSetRequest {
            name: root_name.to_string(),
            root_blake3: receipt.manifest_blake3.clone(),
            host: current_local_host(),
            kiln_fence: 0,
            cas_url: cas_url.to_string(),
            timestamp_ms: None,
        })
        .map_err(|err| err.to_string())?;
        receipt.cas_root_name = Some(root_resp.pointer.name);
        receipt.cas_root_generation = Some(root_resp.pointer.generation);
    }
    Ok(receipt)
}

fn emit_publish_output(receipt: &PublishReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered = serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize publish JSON: {err}"))?;
        println!("{rendered}");
    } else if receipt.delta_patched_files > 0 {
        println!(
            "published {} (hash32={}, nar_blake3={}, manifest_blake3={}, chunks={}, reused={}, bytes={}, delta_files={}, delta_patch_bytes={}/{})",
            receipt.store_path,
            receipt.store_hash32,
            receipt.nar_blake3,
            receipt.manifest_blake3,
            receipt.chunk_count,
            receipt.dedup_reused_chunks,
            receipt.total_bytes,
            receipt.delta_patched_files,
            receipt.delta_patch_bytes,
            receipt.delta_target_bytes
        );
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
    } else if receipt.delta_reconstructed_files > 0 {
        println!(
            "fetched {} -> {} (nar_blake3={}, source={}, delta_files={}, delta_patch_bytes={}, already_present={})",
            receipt.store_hash32,
            receipt.dest_path,
            receipt.nar_blake3,
            receipt.source,
            receipt.delta_reconstructed_files,
            receipt.delta_patch_bytes_fetched,
            receipt.already_present
        );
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

fn emit_put_large_output(receipt: &LargeBlobPutReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered =
            serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize put-large JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "put-large {} (manifest_blake3={}, file_blake3={}, chunks={}, bytes={}, transport={})",
            receipt.name,
            receipt.manifest_blake3,
            receipt.file_blake3,
            receipt.chunk_count,
            receipt.total_bytes,
            receipt.transport
        );
    }
    Ok(())
}

fn emit_get_large_output(receipt: &LargeBlobGetReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered =
            serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize get-large JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "get-large {} -> {} (file_blake3={}, chunks={}, bytes={}, source={})",
            receipt.manifest_blake3,
            receipt.dest_path,
            receipt.file_blake3,
            receipt.chunk_count,
            receipt.total_bytes,
            receipt.source
        );
    }
    Ok(())
}

fn emit_verify_large_output(receipt: &LargeBlobVerifyReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered =
            serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize verify-large JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "verify-large {} ok={} (file_blake3={}, chunks={}, bytes={}, source={})",
            receipt.manifest_blake3,
            receipt.verified,
            receipt.file_blake3,
            receipt.chunk_count,
            receipt.total_bytes,
            receipt.source
        );
    }
    Ok(())
}

fn emit_unify_blobs_output(report: &UnifyCasBlobsReport, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered =
            serde_json::to_string_pretty(report).map_err(|err| format!("serialize unify-blobs JSON: {err}"))?;
        println!("{rendered}");
    } else if report.store_files_scanned > 0 || report.skipped_writable_or_symlink > 0 || report.skipped_needs_copy > 0
    {
        println!(
            "unify-blobs scanned={} hardlinked={} already_in_cas={} copied={} store_scanned={} store_hardlinked={} store_reflinked={} store_copied={} bytes_deduplicated={} skipped_writable_or_symlink={} skipped_needs_copy={} bytes={} zero_double_storage={}",
            report.blobs_scanned,
            report.blobs_hardlinked,
            report.blobs_already_in_cas,
            report.blobs_copied_fallback,
            report.store_files_scanned,
            report.store_files_unified_hardlink,
            report.store_files_unified_reflink,
            report.store_files_copied,
            report.bytes_deduplicated,
            report.skipped_writable_or_symlink,
            report.skipped_needs_copy,
            report.bytes_unified,
            report.zero_double_storage
        );
    } else {
        println!(
            "unify-blobs scanned={} hardlinked={} already_in_cas={} copied={} bytes={} zero_double_storage={}",
            report.blobs_scanned,
            report.blobs_hardlinked,
            report.blobs_already_in_cas,
            report.blobs_copied_fallback,
            report.bytes_unified,
            report.zero_double_storage
        );
    }
    Ok(())
}

fn emit_sync_dir_output(receipt: &SyncDirReceipt, is_json: bool) -> Result<(), String> {
    if is_json {
        let rendered =
            serde_json::to_string_pretty(receipt).map_err(|err| format!("serialize sync-dir JSON: {err}"))?;
        println!("{rendered}");
    } else {
        println!(
            "sync-dir {} (manifest_blake3={}, files={}, uploaded={}, reused={}, bytes={})",
            receipt.dir,
            receipt.manifest_blake3,
            receipt.files_indexed,
            receipt.objects_uploaded,
            receipt.dedup_reused_objects,
            receipt.total_bytes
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

    #[test]
    fn loopback_cas_http_server_large_blob_unify_blobs_and_sync_dir() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let cas_root = temp.path().join("cas-data");
        let state_dir = temp.path().join("state");
        fs::create_dir_all(state_dir.join("blobs")).expect("create state blobs");

        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_root.clone())
            .expect("bind real CasHttpServer")
            .spawn()
            .expect("spawn real CasHttpServer");
        let cas_url = format!("http://{}", server.local_addr());
        let timeout = Duration::from_secs(5);

        // 1. put-large (with --cas-root-name) -> verify-large -> get-large against real CasHttpServer.
        let model_file = temp.path().join("test-model.gguf");
        let model_bytes = vec![0x42_u8; 64 * 1024 + 777];
        fs::write(&model_file, &model_bytes).expect("write model");

        let put_receipt =
            run_put_large(&model_file, None, 16 * 1024, &cas_url, None, Some("model-assets-root"), timeout)
                .expect("run_put_large");
        assert_eq!(put_receipt.chunk_count, 5);
        assert_eq!(put_receipt.cas_root_name.as_deref(), Some("model-assets-root"));
        assert_eq!(put_receipt.cas_root_generation, Some(1));

        let verify_receipt =
            run_verify_large(&put_receipt.manifest_blake3, &cas_url, None, timeout).expect("run_verify_large");
        assert!(verify_receipt.verified);

        let restored = temp.path().join("restored-model.gguf");
        let get_receipt =
            run_get_large(&put_receipt.manifest_blake3, &restored, &cas_url, None, timeout).expect("run_get_large");
        assert_eq!(get_receipt.file_blake3, put_receipt.file_blake3);
        assert_eq!(fs::read(&restored).expect("read restored"), model_bytes);

        // 2. unify-blobs hardlinks <state>/blobs into <cas>/objects with zero double storage.
        fs::write(state_dir.join("blobs/sample.blob"), b"unified-blob-payload").expect("write blob");
        let unify_report = run_unify_blobs(&state_dir, &cas_root).expect("run_unify_blobs");
        assert_eq!(unify_report.blobs_scanned, 1);
        assert_eq!(unify_report.blobs_hardlinked, 1);
        assert!(unify_report.zero_double_storage);

        // 3. sync-dir indexes a cache directory and advances --cas-root-name.
        let sync_dir = temp.path().join("vein-cache");
        fs::create_dir_all(&sync_dir).expect("create sync dir");
        fs::write(sync_dir.join("dep1.bin"), b"vein-dep-1").expect("write dep1");
        fs::write(sync_dir.join("dep2.bin"), b"vein-dep-2").expect("write dep2");
        let sync_receipt = run_sync_dir(&sync_dir, &cas_url, Some("vein-deps"), Some("app-state-root"), timeout)
            .expect("run_sync_dir");
        assert_eq!(sync_receipt.files_indexed, 2);
        assert_eq!(sync_receipt.cas_root_name.as_deref(), Some("app-state-root"));
        assert_eq!(sync_receipt.cas_root_generation, Some(1));
    }

    #[test]
    fn cli_parses_new_ca_store_subcommands() {
        let put_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "--json",
            "put-large",
            "/tmp/model.gguf",
            "--chunk-bytes",
            "4194304",
            "--cas-root-name",
            "model-assets-root",
        ])
        .expect("parse put-large");
        assert!(put_cli.json);
        assert!(matches!(put_cli.action, CaStoreAction::PutLarge { .. }));

        let get_cli = CaStoreCli::try_parse_from(["mantle ca-store", "get-large", &"00".repeat(32), "/tmp/out.gguf"])
            .expect("parse get-large");
        assert!(matches!(get_cli.action, CaStoreAction::GetLarge { .. }));

        let verify_cli = CaStoreCli::try_parse_from(["mantle ca-store", "verify-large", &"11".repeat(32)])
            .expect("parse verify-large");
        assert!(matches!(verify_cli.action, CaStoreAction::VerifyLarge { .. }));

        let unify_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "unify-blobs",
            "--state-dir",
            "/var/lib/kiln-mantle/state",
            "--cas-dir",
            "/var/lib/kiln-mantle/cas",
            "--store-dir",
            "/mantle/store",
        ])
        .expect("parse unify-blobs");
        assert!(matches!(
            unify_cli.action,
            CaStoreAction::UnifyBlobs { ref store_dirs, allow_copy: false, .. }
                if store_dirs == &[PathBuf::from("/mantle/store")]
        ));

        let unify_allow_copy_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "unify-blobs",
            "--store-dir",
            "/mantle/store",
            "--allow-copy",
        ])
        .expect("parse unify-blobs --allow-copy");
        assert!(matches!(unify_allow_copy_cli.action, CaStoreAction::UnifyBlobs { allow_copy: true, .. }));

        let publish_delta_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "publish",
            "/mantle/store/1123456789abcdfghijklmnpqrsvwxyz-v2",
            "--delta-base",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-v1",
        ])
        .expect("parse publish --delta-base");
        assert!(matches!(
            publish_delta_cli.action,
            CaStoreAction::Publish { delta_base: Some(ref base), .. }
                if base == &PathBuf::from("/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-v1")
        ));

        let fetch_delta_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "fetch",
            "1123456789abcdfghijklmnpqrsvwxyz",
            "--delta-basis-dir",
            "/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-v1",
            "--local-cas-dir",
            "/var/lib/kiln-mantle/cas",
        ])
        .expect("parse fetch --delta-basis-dir");
        assert!(matches!(
            fetch_delta_cli.action,
            CaStoreAction::Fetch {
                ref delta_basis_dirs,
                local_cas_dir: Some(ref cas_dir),
                ..
            } if delta_basis_dirs == &[PathBuf::from("/mantle/store/0123456789abcdfghijklmnpqrsvwxyz-v1")]
                && cas_dir == &PathBuf::from("/var/lib/kiln-mantle/cas")
        ));

        let sync_cli = CaStoreCli::try_parse_from([
            "mantle ca-store",
            "sync-dir",
            "/tmp/vein-deps",
            "--manifest-key",
            "vein-deps",
        ])
        .expect("parse sync-dir");
        assert!(matches!(sync_cli.action, CaStoreAction::SyncDir { .. }));
    }

    #[test]
    fn unify_blobs_cli_rejects_nix_store_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let cas_dir = temp.path().join("cas");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&cas_dir).expect("create cas dir");

        let err = run_unify_blobs_with_store_dirs(&state_dir, &cas_dir, &[PathBuf::from("/nix/store")])
            .expect_err("/nix/store must be rejected by unify-blobs");
        assert!(matches!(err, DistributedCaStoreError::InvalidPath { .. }));
    }
}
