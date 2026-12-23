//! Imperative shells for Wave 2 (Fleet Supercomputer Mode):
//! 1. Gear-hash FastCDC Content-Defined Chunking delta sync & hydrate over pooled Ed25519-pinned
//!    Aspen LAN QUIC (`cdc_chunk_bytes`, `run_cdc_delta_sync`, `run_cdc_delta_hydrate`).
//! 2. Pooled-QUIC `.rmeta`-pipelined & ABI-cutoff multi-crate Rust workspace builder
//!    (`run_fleet_workspace_build`).
//!
//! All core decision boundaries delegate to the Verus `--no-cheating` formally verified
//! pure state machines in `crunch_rust_cache_core::build_singularity` and
//! `crunch_rust_cache_core::rising_tide`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::build_singularity::AbiCutoffAction;
use crunch_rust_cache_core::build_singularity::AbiCutoffDigest;
use crunch_rust_cache_core::build_singularity::RemoteExecDecision;
use crunch_rust_cache_core::build_singularity::RmetaPipelineAction;
use crunch_rust_cache_core::build_singularity::decide_abi_early_cutoff;
use crunch_rust_cache_core::build_singularity::decide_inline_quic_exec;
use crunch_rust_cache_core::build_singularity::decide_rmeta_pipeline_action;
use crunch_rust_cache_core::build_singularity::plan_cdc_delta_transfer;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::rising_tide::RustcFleetAction;
use crunch_rust_cache_core::rising_tide::decide_rustc_fleet_action;
use crunch_rust_cache_core::rising_tide::validate_hex_digest_64;
use serde::Deserialize;
use serde::Serialize;

use crate::build_singularity_cmd::compute_rust_abi_cutoff_digest;
use crate::errors::RunError;
use crate::rust_cache_cas_cmd::RankedCasSession;

const MIN_CHUNK: usize = 4096;
const AVG_MASK: u64 = (1_u64 << 14) - 1;
const MAX_CHUNK: usize = 65_536;
const MAX_PARALLEL_CAS_WORKERS: usize = 8;
const MAX_WORKSPACE_RS_FILES: usize = 4096;
const ESTIMATED_LOCAL_RUSTC_MS: u32 = 50;
const ESTIMATED_LAN_PEER_RTT_MS: u32 = 2;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

const fn make_gear_table() -> [u64; 256] {
    let mut table = [0_u64; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut z = (i as u64).wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        table[i] = z ^ (z >> 31);
        i += 1;
    }
    table
}

const GEAR_TABLE: [u64; 256] = make_gear_table();

fn xdg_cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("mantle");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache").join("mantle");
    }
    PathBuf::from("/tmp/mantle-cache")
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating directory {}: {err}", parent.display())))?;
    }
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.file_name().map(OsString::from).unwrap_or_else(|| OsString::from("artifact"));
    tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    fs::write(&tmp, bytes).map_err(|err| RunError::Internal(format!("writing temp file {}: {err}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        RunError::Internal(format!("renaming {} -> {}: {err}", tmp.display(), path.display()))
    })
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, RunError> {
    let meta =
        fs::metadata(path).map_err(|err| RunError::Build(format!("reading metadata for {}: {err}", path.display())))?;
    let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    if meta.len() > max_bytes {
        return Err(RunError::Build(format!(
            "file {} ({} bytes) exceeds MAX_CAS_OBJECT_BYTES ({MAX_CAS_OBJECT_BYTES})",
            path.display(),
            meta.len()
        )));
    }
    fs::read(path).map_err(|err| RunError::Build(format!("reading file {}: {err}", path.display())))
}

fn normalize_hex_key_64(raw: &str) -> String {
    if validate_hex_digest_64(raw.as_bytes()) {
        raw.to_string()
    } else {
        blake3::hash(raw.as_bytes()).to_hex().to_string()
    }
}

// ---------------------------------------------------------------------------
// Engine 1: FastCDC Content-Defined Chunking Delta Sync over Aspen LAN QUIC
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CdcChunk {
    pub(crate) offset: usize,
    pub(crate) len: usize,
    pub(crate) blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CdcManifestChunk {
    blake3: String,
    len: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CdcManifestRecord {
    schema: String,
    base_key: String,
    file_blake3: String,
    total_bytes: usize,
    chunks: Vec<CdcManifestChunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CdcSyncSummary {
    pub(crate) status: &'static str,
    pub(crate) mode: &'static str,
    pub(crate) total_chunks: usize,
    pub(crate) matched_chunks: usize,
    pub(crate) transferred_chunks: usize,
    pub(crate) total_bytes: usize,
    pub(crate) transferred_bytes: usize,
    pub(crate) savings_pct: f64,
    pub(crate) peer: String,
    pub(crate) elapsed_ms: f64,
}

/// Pure-Rust Gear-hash FastCDC chunker producing BLAKE3-addressed variable-length chunks
/// bounded in `[MIN_CHUNK, MAX_CHUNK]` (~16 KiB average after `MIN_CHUNK`).
pub(crate) fn cdc_chunk_bytes(data: &[u8]) -> Vec<CdcChunk> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity((data.len() / 16_384).max(1));
    let mut offset = 0usize;
    while offset < data.len() {
        let remaining = data.len() - offset;
        let chunk_len = if remaining <= MIN_CHUNK {
            remaining
        } else {
            let max_end = remaining.min(MAX_CHUNK);
            let slice = &data[offset..offset + max_end];
            let mut fp: u64 = 0;
            let mut pos = MIN_CHUNK;
            while pos < max_end {
                fp = (fp << 1).wrapping_add(GEAR_TABLE[slice[pos] as usize]);
                pos += 1;
                if (fp & AVG_MASK) == 0 {
                    break;
                }
            }
            pos
        };
        let digest = blake3::hash(&data[offset..offset + chunk_len]).to_hex().to_string();
        chunks.push(CdcChunk {
            offset,
            len: chunk_len,
            blake3: digest,
        });
        offset += chunk_len;
    }
    chunks
}

fn cdc_manifest_local_path(key_hex: &str) -> PathBuf {
    xdg_cache_root().join("cdc-manifests").join(format!("{key_hex}.json"))
}

fn load_prior_cdc_manifest(key_hex: &str, session: &RankedCasSession) -> Option<(Option<String>, CdcManifestRecord)> {
    let local_path = cdc_manifest_local_path(key_hex);
    if let Ok(raw) = fs::read(&local_path)
        && let Ok(record) = serde_json::from_slice::<CdcManifestRecord>(&raw)
    {
        return Some((None, record));
    }
    if let Some((peer, raw)) = session.get_keyed_json(CasKeyedNamespace::CdcManifest, key_hex)
        && let Ok(record) = serde_json::from_slice::<CdcManifestRecord>(&raw)
    {
        let _ = atomic_write_bytes(&local_path, &raw);
        return Some((Some(peer), record));
    }
    None
}

fn push_and_verify_cdc_chunks(
    session: &RankedCasSession,
    data: &[u8],
    chunks: &[&CdcChunk],
) -> Result<(String, usize), RunError> {
    if chunks.is_empty() {
        return Ok(("none".to_string(), 0));
    }
    let next_idx = AtomicUsize::new(0);
    let transferred_bytes = AtomicUsize::new(0);
    let first_peer: Mutex<Option<String>> = Mutex::new(None);
    let first_error: Mutex<Option<RunError>> = Mutex::new(None);
    let worker_count = chunks.len().min(MAX_PARALLEL_CAS_WORKERS).max(1);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if first_error.lock().is_ok_and(|g| g.is_some()) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= chunks.len() {
                        break;
                    }
                    let chunk = chunks[idx];
                    let slice = &data[chunk.offset..chunk.offset + chunk.len];
                    let obj_id = match CasObjectId::parse(&chunk.blake3) {
                        Ok(id) => id,
                        Err(err) => {
                            if let Ok(mut g) = first_error.lock()
                                && g.is_none()
                            {
                                *g = Some(RunError::Build(err.to_string()));
                            }
                            break;
                        }
                    };
                    let peer = match session.push_object(&obj_id, slice) {
                        Ok(p) => p,
                        Err(err) => {
                            if let Ok(mut g) = first_error.lock()
                                && g.is_none()
                            {
                                *g = Some(err);
                            }
                            break;
                        }
                    };
                    match session.fetch_object(&obj_id) {
                        Ok((_fetch_peer, fetched)) => {
                            let actual = blake3::hash(&fetched).to_hex().to_string();
                            if actual != chunk.blake3 || fetched.len() != chunk.len {
                                if let Ok(mut g) = first_error.lock()
                                    && g.is_none()
                                {
                                    *g = Some(RunError::Build(format!(
                                        "cdc-sync verification mismatch for chunk {}: actual={actual} len={}",
                                        chunk.blake3,
                                        fetched.len()
                                    )));
                                }
                                break;
                            }
                        }
                        Err(err) => {
                            if let Ok(mut g) = first_error.lock()
                                && g.is_none()
                            {
                                *g = Some(err);
                            }
                            break;
                        }
                    }
                    transferred_bytes.fetch_add(chunk.len, Ordering::Relaxed);
                    if let Ok(mut g) = first_peer.lock()
                        && g.is_none()
                    {
                        *g = Some(peer);
                    }
                }
            });
        }
    });

    if let Some(err) = first_error.into_inner().ok().flatten() {
        return Err(err);
    }
    let peer = first_peer.into_inner().ok().flatten().unwrap_or_else(|| "aspen".to_string());
    Ok((peer, transferred_bytes.load(Ordering::Relaxed)))
}

fn fetch_missing_cdc_chunks(
    session: &RankedCasSession,
    missing_hashes: &[String],
) -> Result<(String, HashMap<String, Vec<u8>>, usize), RunError> {
    if missing_hashes.is_empty() {
        return Ok(("local".to_string(), HashMap::new(), 0));
    }
    let next_idx = AtomicUsize::new(0);
    let transferred_bytes = AtomicUsize::new(0);
    let fetched_map: Mutex<HashMap<String, Vec<u8>>> = Mutex::new(HashMap::with_capacity(missing_hashes.len()));
    let first_peer: Mutex<Option<String>> = Mutex::new(None);
    let first_error: Mutex<Option<RunError>> = Mutex::new(None);
    let worker_count = missing_hashes.len().min(MAX_PARALLEL_CAS_WORKERS).max(1);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if first_error.lock().is_ok_and(|g| g.is_some()) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= missing_hashes.len() {
                        break;
                    }
                    let expected_hash = &missing_hashes[idx];
                    let obj_id = match CasObjectId::parse(expected_hash) {
                        Ok(id) => id,
                        Err(err) => {
                            if let Ok(mut g) = first_error.lock()
                                && g.is_none()
                            {
                                *g = Some(RunError::Build(err.to_string()));
                            }
                            break;
                        }
                    };
                    match session.fetch_object(&obj_id) {
                        Ok((peer, bytes)) => {
                            let actual = blake3::hash(&bytes).to_hex().to_string();
                            if actual != *expected_hash {
                                if let Ok(mut g) = first_error.lock()
                                    && g.is_none()
                                {
                                    *g = Some(RunError::Build(format!(
                                        "cdc-hydrate BLAKE3 mismatch for chunk {expected_hash}: actual={actual}"
                                    )));
                                }
                                break;
                            }
                            transferred_bytes.fetch_add(bytes.len(), Ordering::Relaxed);
                            if let Ok(mut g) = first_peer.lock()
                                && g.is_none()
                            {
                                *g = Some(peer);
                            }
                            if let Ok(mut map) = fetched_map.lock() {
                                map.insert(expected_hash.clone(), bytes);
                            }
                        }
                        Err(err) => {
                            if let Ok(mut g) = first_error.lock()
                                && g.is_none()
                            {
                                *g = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Some(err) = first_error.into_inner().ok().flatten() {
        return Err(err);
    }
    let peer = first_peer.into_inner().ok().flatten().unwrap_or_else(|| "aspen".to_string());
    let map = fetched_map.into_inner().unwrap_or_default();
    Ok((peer, map, transferred_bytes.load(Ordering::Relaxed)))
}

/// FastCDC delta-sync a local file to pooled Ed25519 Aspen LAN QUIC CAS, transferring ONLY
/// chunks absent from the prior manifest for `base_key`, publishing the updated manifest to
/// `CasKeyedNamespace::CdcManifest` + local cache, and verifying every pushed chunk.
pub(crate) fn run_cdc_delta_sync(
    file_path: &Path,
    base_key: &str,
    peers: &Path,
    host: &str,
    existing_session: Option<&RankedCasSession>,
) -> Result<CdcSyncSummary, RunError> {
    let started = Instant::now();
    let data = read_bounded_file(file_path)?;
    let total_bytes = data.len();
    let file_blake3 = blake3::hash(&data).to_hex().to_string();
    let chunks = cdc_chunk_bytes(&data);
    let total_chunks = chunks.len();

    let key_hex = normalize_hex_key_64(base_key);
    let owned_session = if existing_session.is_none() {
        Some(RankedCasSession::open(peers, host, Some("rust-cache"))?)
    } else {
        None
    };
    let session = existing_session
        .or(owned_session.as_ref())
        .ok_or_else(|| RunError::Build("cdc-sync: no Aspen CAS session available".to_string()))?;

    let prior = load_prior_cdc_manifest(&key_hex, session);
    let known_hashes: HashSet<String> = prior
        .as_ref()
        .map(|(_, rec)| rec.chunks.iter().map(|c| c.blake3.clone()).collect())
        .unwrap_or_default();

    let matched_chunks = chunks.iter().filter(|c| known_hashes.contains(&c.blake3)).count();
    let plan = plan_cdc_delta_transfer(total_chunks, matched_chunks);

    let mut seen_upload: HashSet<&str> = HashSet::with_capacity(plan.missing_chunks);
    let mut to_push: Vec<&CdcChunk> = Vec::with_capacity(plan.missing_chunks);
    for chunk in &chunks {
        if !known_hashes.contains(&chunk.blake3) && seen_upload.insert(chunk.blake3.as_str()) {
            to_push.push(chunk);
        }
    }

    let (mut peer, transferred_bytes) = push_and_verify_cdc_chunks(session, &data, &to_push)?;
    let transferred_chunks = to_push.len();

    let manifest_unchanged = prior
        .as_ref()
        .is_some_and(|(_, rec)| rec.file_blake3 == file_blake3 && rec.total_bytes == total_bytes);
    if !manifest_unchanged {
        let manifest = CdcManifestRecord {
            schema: "mantle.cdc-manifest.v1".to_string(),
            base_key: base_key.to_string(),
            file_blake3,
            total_bytes,
            chunks: chunks
                .iter()
                .map(|c| CdcManifestChunk {
                    blake3: c.blake3.clone(),
                    len: c.len,
                })
                .collect(),
        };
        let encoded = serde_json::to_vec(&manifest)
            .map_err(|err| RunError::Internal(format!("serializing CDC manifest: {err}")))?;
        atomic_write_bytes(&cdc_manifest_local_path(&key_hex), &encoded)?;
        if let Some(manifest_peer) = session.put_keyed_json(CasKeyedNamespace::CdcManifest, &key_hex, &encoded)
            && peer == "none"
        {
            peer = manifest_peer;
        }
    }
    if peer == "none"
        && let Some((Some(prior_peer), _)) = prior
    {
        peer = prior_peer;
    }

    let savings_pct = if total_bytes == 0 {
        0.0
    } else {
        ((total_bytes.saturating_sub(transferred_bytes)) as f64 / total_bytes as f64) * 100.0
    };
    let mode = if plan.use_delta { "delta" } else { "full" };

    Ok(CdcSyncSummary {
        status: "ok",
        mode,
        total_chunks,
        matched_chunks,
        transferred_chunks,
        total_bytes,
        transferred_bytes,
        savings_pct,
        peer,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Reconstruct `out_path` from a FastCDC manifest by reusing all matching chunks already
/// present in `out_path` locally and fetching ONLY missing chunks over pooled Aspen LAN QUIC,
/// followed by full-file BLAKE3 verification and atomic write.
pub(crate) fn run_cdc_delta_hydrate(
    base_key: &str,
    out_path: &Path,
    peers: &Path,
    host: &str,
    existing_session: Option<&RankedCasSession>,
) -> Result<CdcSyncSummary, RunError> {
    let started = Instant::now();
    let key_hex = normalize_hex_key_64(base_key);
    let owned_session = if existing_session.is_none() {
        Some(RankedCasSession::open(peers, host, Some("rust-cache"))?)
    } else {
        None
    };
    let session = existing_session
        .or(owned_session.as_ref())
        .ok_or_else(|| RunError::Build("cdc-hydrate: no Aspen CAS session available".to_string()))?;

    let local_path = cdc_manifest_local_path(&key_hex);
    let (manifest_peer, manifest) = if let Some((peer, raw)) =
        session.get_keyed_json(CasKeyedNamespace::CdcManifest, &key_hex)
        && let Ok(rec) = serde_json::from_slice::<CdcManifestRecord>(&raw)
    {
        let _ = atomic_write_bytes(&local_path, &raw);
        (Some(peer), rec)
    } else if let Ok(raw) = fs::read(&local_path)
        && let Ok(rec) = serde_json::from_slice::<CdcManifestRecord>(&raw)
    {
        (None, rec)
    } else {
        return Err(RunError::Build(format!("cdc-hydrate: manifest not found for key '{base_key}'")));
    };

    let mut local_chunks: HashMap<String, Vec<u8>> = HashMap::new();
    if out_path.is_file()
        && let Ok(existing) = read_bounded_file(out_path)
    {
        for chunk in cdc_chunk_bytes(&existing) {
            local_chunks
                .entry(chunk.blake3)
                .or_insert_with(|| existing[chunk.offset..chunk.offset + chunk.len].to_vec());
        }
    }

    let total_chunks = manifest.chunks.len();
    let matched_chunks = manifest.chunks.iter().filter(|c| local_chunks.contains_key(&c.blake3)).count();
    let plan = plan_cdc_delta_transfer(total_chunks, matched_chunks);

    let mut missing_unique: Vec<String> = Vec::with_capacity(plan.missing_chunks);
    let mut seen_missing: HashSet<&str> = HashSet::with_capacity(plan.missing_chunks);
    for chunk in &manifest.chunks {
        if !local_chunks.contains_key(&chunk.blake3) && seen_missing.insert(chunk.blake3.as_str()) {
            missing_unique.push(chunk.blake3.clone());
        }
    }

    let (fetch_peer, fetched_chunks, transferred_bytes) = fetch_missing_cdc_chunks(session, &missing_unique)?;
    let transferred_chunks = missing_unique.len();

    let mut reconstructed = Vec::with_capacity(manifest.total_bytes);
    for chunk in &manifest.chunks {
        let bytes = local_chunks
            .get(&chunk.blake3)
            .or_else(|| fetched_chunks.get(&chunk.blake3))
            .ok_or_else(|| RunError::Build(format!("cdc-hydrate: missing chunk {}", chunk.blake3)))?;
        if bytes.len() != chunk.len {
            return Err(RunError::Build(format!(
                "cdc-hydrate: chunk {} length mismatch (expected {}, got {})",
                chunk.blake3,
                chunk.len,
                bytes.len()
            )));
        }
        reconstructed.extend_from_slice(bytes);
    }

    let actual_file_blake3 = blake3::hash(&reconstructed).to_hex().to_string();
    if actual_file_blake3 != manifest.file_blake3 || reconstructed.len() != manifest.total_bytes {
        return Err(RunError::Build(format!(
            "cdc-hydrate: full-file BLAKE3 verification failed (expected {}, actual {})",
            manifest.file_blake3, actual_file_blake3
        )));
    }

    atomic_write_bytes(out_path, &reconstructed)?;

    let total_bytes = manifest.total_bytes;
    let savings_pct = if total_bytes == 0 {
        0.0
    } else {
        ((total_bytes.saturating_sub(transferred_bytes)) as f64 / total_bytes as f64) * 100.0
    };
    let mode = if plan.use_delta {
        "delta-hydrate"
    } else {
        "full-hydrate"
    };
    let peer = if transferred_chunks > 0 {
        fetch_peer
    } else {
        manifest_peer.unwrap_or_else(|| "local".to_string())
    };

    Ok(CdcSyncSummary {
        status: "ok",
        mode,
        total_chunks,
        matched_chunks,
        transferred_chunks,
        total_bytes,
        transferred_bytes,
        savings_pct,
        peer,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// Engine 2: Pooled-QUIC `.rmeta`-Pipelined & ABI-Cutoff Workspace Executor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FleetBuildSummary {
    pub(crate) status: &'static str,
    pub(crate) crates_total: usize,
    pub(crate) crates_compiled: usize,
    pub(crate) crates_hydrated_aspen: usize,
    pub(crate) crates_hydrated_local: usize,
    pub(crate) crates_skipped_abi_cutoff: usize,
    pub(crate) rmeta_pipelined: usize,
    pub(crate) inline_quic_eligible: usize,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Clone)]
struct WorkspaceCrateDep {
    extern_name: String,
    dep_idx: usize,
}

#[derive(Debug, Clone)]
struct WorkspaceCrate {
    pkg_name: String,
    crate_name: String,
    edition: String,
    dir: PathBuf,
    entry_rs: PathBuf,
    is_lib: bool,
    deps: Vec<WorkspaceCrateDep>,
    has_downstream: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CrateAbiSidecar {
    schema: String,
    crate_name: String,
    interface_hi: u128,
    interface_lo: u128,
    artifact_hi: u128,
    artifact_lo: u128,
    interface_blake3: String,
    artifact_blake3: String,
    rlib_blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FleetCrateManifest {
    schema: String,
    action_key: String,
    crate_name: String,
    artifact_blake3: String,
    bytes: usize,
    #[serde(default)]
    rmeta_blake3: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RmetaManifestRecord {
    schema: String,
    action_key: String,
    crate_name: String,
    rmeta_blake3: String,
    bytes: usize,
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &line[..idx];
        }
    }
    line
}

fn parse_quoted_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(inner.to_string());
    }
    if let Some(inner) = trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.to_string());
    }
    None
}

fn extract_inline_table_string(table_raw: &str, key: &str) -> Option<String> {
    let inner = table_raw.trim().strip_prefix('{')?.strip_suffix('}')?;
    for part in inner.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim() == key {
            return parse_quoted_str(v);
        }
    }
    None
}

fn inline_table_has_workspace_true(table_raw: &str) -> bool {
    let Some(inner) = table_raw.trim().strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return false;
    };
    for part in inner.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim() == "workspace" && v.trim() == "true" {
            return true;
        }
    }
    false
}

fn parse_string_array_items(raw: &str, out: &mut Vec<String>) {
    let mut in_double = false;
    let mut in_single = false;
    let mut cur = String::new();
    for ch in raw.chars() {
        if in_double {
            if ch == '"' {
                in_double = false;
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        }
    }
}

struct ParsedWorkspaceRoot {
    members: Vec<String>,
    workspace_edition: String,
    workspace_dep_paths: HashMap<String, String>,
}

fn parse_root_workspace_toml(workspace_dir: &Path) -> Result<ParsedWorkspaceRoot, RunError> {
    let cargo_toml = workspace_dir.join("Cargo.toml");
    let text = fs::read_to_string(&cargo_toml)
        .map_err(|err| RunError::Build(format!("reading {}: {err}", cargo_toml.display())))?;

    let mut section = String::new();
    let mut members = Vec::new();
    let mut in_members_array = false;
    let mut workspace_edition = "2021".to_string();
    let mut workspace_dep_paths = HashMap::new();

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if in_members_array {
            parse_string_array_items(line, &mut members);
            if line.contains(']') {
                in_members_array = false;
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match section.as_str() {
            "workspace" if key == "members" => {
                parse_string_array_items(val, &mut members);
                if val.contains('[') && !val.contains(']') {
                    in_members_array = true;
                }
            }
            "workspace.package" if key == "edition" => {
                if let Some(ed) = parse_quoted_str(val) {
                    workspace_edition = ed;
                }
            }
            "workspace.dependencies" => {
                if let Some(path) = extract_inline_table_string(val, "path") {
                    workspace_dep_paths.insert(key.to_string(), path);
                }
            }
            _ => {}
        }
    }

    if members.is_empty() {
        return Err(RunError::Build(format!("no [workspace] members found in {}", cargo_toml.display())));
    }

    let mut expanded = Vec::with_capacity(members.len());
    for entry in members {
        if let Some(prefix) = entry.strip_suffix("/*") {
            let parent = workspace_dir.join(prefix);
            if let Ok(rd) = fs::read_dir(&parent) {
                let mut kids: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
                kids.sort();
                for kid in kids {
                    if kid.join("Cargo.toml").is_file()
                        && let Ok(rel) = kid.strip_prefix(workspace_dir)
                    {
                        expanded.push(rel.to_string_lossy().into_owned());
                    }
                }
            }
        } else {
            expanded.push(entry);
        }
    }

    Ok(ParsedWorkspaceRoot {
        members: expanded,
        workspace_edition,
        workspace_dep_paths,
    })
}

struct RawMemberDep {
    dep_key: String,
    package_override: Option<String>,
    rel_path: Option<String>,
    is_workspace: bool,
}

struct RawMemberManifest {
    pkg_name: String,
    crate_name: String,
    edition: String,
    dir: PathBuf,
    canon_dir: PathBuf,
    entry_rs: PathBuf,
    is_lib: bool,
    raw_deps: Vec<RawMemberDep>,
}

fn parse_member_cargo_toml(member_dir: &Path, workspace_edition: &str) -> Result<RawMemberManifest, RunError> {
    let cargo_toml = member_dir.join("Cargo.toml");
    let text = fs::read_to_string(&cargo_toml)
        .map_err(|err| RunError::Build(format!("reading {}: {err}", cargo_toml.display())))?;

    let mut section = String::new();
    let mut pkg_name: Option<String> = None;
    let mut edition: Option<String> = None;
    let mut lib_name: Option<String> = None;
    let mut lib_path: Option<String> = None;
    let mut deps_map: BTreeMap<String, RawMemberDep> = BTreeMap::new();

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();

        if section == "package" {
            if key == "name" {
                pkg_name = parse_quoted_str(val);
            } else if key == "edition" {
                edition = parse_quoted_str(val);
            } else if key == "edition.workspace" && val == "true" {
                edition = Some(workspace_edition.to_string());
            }
        } else if section == "lib" {
            if key == "name" {
                lib_name = parse_quoted_str(val);
            } else if key == "path" {
                lib_path = parse_quoted_str(val);
            }
        } else if section == "dependencies" {
            if let Some((dep_key, sub_key)) = key.split_once('.') {
                let entry = deps_map.entry(dep_key.trim().to_string()).or_insert_with(|| RawMemberDep {
                    dep_key: dep_key.trim().to_string(),
                    package_override: None,
                    rel_path: None,
                    is_workspace: false,
                });
                match sub_key.trim() {
                    "path" => entry.rel_path = parse_quoted_str(val),
                    "package" => entry.package_override = parse_quoted_str(val),
                    "workspace" if val == "true" => entry.is_workspace = true,
                    _ => {}
                }
            } else if val.starts_with('{') {
                let rel_path = extract_inline_table_string(val, "path");
                let package_override = extract_inline_table_string(val, "package");
                let is_workspace = inline_table_has_workspace_true(val);
                deps_map.insert(key.to_string(), RawMemberDep {
                    dep_key: key.to_string(),
                    package_override,
                    rel_path,
                    is_workspace,
                });
            }
        } else if let Some(dep_key) = section.strip_prefix("dependencies.") {
            let entry = deps_map.entry(dep_key.trim().to_string()).or_insert_with(|| RawMemberDep {
                dep_key: dep_key.trim().to_string(),
                package_override: None,
                rel_path: None,
                is_workspace: false,
            });
            match key {
                "path" => entry.rel_path = parse_quoted_str(val),
                "package" => entry.package_override = parse_quoted_str(val),
                "workspace" if val == "true" => entry.is_workspace = true,
                _ => {}
            }
        }
    }

    let pkg_name =
        pkg_name.ok_or_else(|| RunError::Build(format!("missing [package] name in {}", cargo_toml.display())))?;
    let crate_name = lib_name.unwrap_or_else(|| pkg_name.clone()).replace('-', "_");
    let edition = edition.unwrap_or_else(|| workspace_edition.to_string());
    let canon_dir = fs::canonicalize(member_dir).unwrap_or_else(|_| member_dir.to_path_buf());

    let explicit_lib = lib_path.map(|p| member_dir.join(p));
    let default_lib = member_dir.join("src").join("lib.rs");
    let default_bin = member_dir.join("src").join("main.rs");
    let (entry_rs, is_lib) = if let Some(p) = explicit_lib {
        (p, true)
    } else if default_lib.is_file() {
        (default_lib, true)
    } else if default_bin.is_file() {
        (default_bin, false)
    } else {
        return Err(RunError::Build(format!(
            "crate '{}' in {} has neither src/lib.rs nor src/main.rs",
            pkg_name,
            member_dir.display()
        )));
    };

    Ok(RawMemberManifest {
        pkg_name,
        crate_name,
        edition,
        dir: member_dir.to_path_buf(),
        canon_dir,
        entry_rs,
        is_lib,
        raw_deps: deps_map.into_values().collect(),
    })
}

fn load_workspace_dag(workspace_dir: &Path) -> Result<(Vec<WorkspaceCrate>, Vec<Vec<usize>>), RunError> {
    let root = parse_root_workspace_toml(workspace_dir)?;
    let mut raw_members = Vec::with_capacity(root.members.len());
    let mut dir_to_idx: HashMap<PathBuf, usize> = HashMap::new();
    let mut pkg_to_idx: HashMap<String, usize> = HashMap::new();

    for rel in &root.members {
        let member_dir = workspace_dir.join(rel);
        let parsed = parse_member_cargo_toml(&member_dir, &root.workspace_edition)?;
        let idx = raw_members.len();
        dir_to_idx.insert(parsed.canon_dir.clone(), idx);
        pkg_to_idx.insert(parsed.pkg_name.clone(), idx);
        raw_members.push(parsed);
    }

    let n = raw_members.len();
    let mut crates = Vec::with_capacity(n);
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];

    for (idx, member) in raw_members.iter().enumerate() {
        let mut resolved_deps = Vec::new();
        let mut seen_dep_idx = BTreeSet::new();
        for dep in &member.raw_deps {
            let mut target_idx: Option<usize> = None;
            if let Some(ref rel_path) = dep.rel_path {
                let dep_dir = member.dir.join(rel_path);
                let canon = fs::canonicalize(&dep_dir).unwrap_or(dep_dir);
                target_idx = dir_to_idx.get(&canon).copied();
            }
            if target_idx.is_none()
                && dep.is_workspace
                && let Some(ws_rel) = root.workspace_dep_paths.get(&dep.dep_key)
            {
                let dep_dir = workspace_dir.join(ws_rel);
                let canon = fs::canonicalize(&dep_dir).unwrap_or(dep_dir);
                target_idx = dir_to_idx.get(&canon).copied();
            }
            if target_idx.is_none() {
                let lookup_pkg = dep.package_override.as_deref().unwrap_or(dep.dep_key.as_str());
                target_idx = pkg_to_idx.get(lookup_pkg).copied();
            }
            if let Some(dep_idx) = target_idx
                && dep_idx != idx
                && seen_dep_idx.insert(dep_idx)
            {
                resolved_deps.push(WorkspaceCrateDep {
                    extern_name: dep.dep_key.replace('-', "_"),
                    dep_idx,
                });
                dependents[dep_idx].push(idx);
                in_degree[idx] += 1;
            }
        }
        resolved_deps.sort_by(|a, b| a.extern_name.cmp(&b.extern_name));
        crates.push(WorkspaceCrate {
            pkg_name: member.pkg_name.clone(),
            crate_name: member.crate_name.clone(),
            edition: member.edition.clone(),
            dir: member.dir.clone(),
            entry_rs: member.entry_rs.clone(),
            is_lib: member.is_lib,
            deps: resolved_deps,
            has_downstream: false,
        });
    }

    for (idx, deps_on_me) in dependents.iter().enumerate() {
        crates[idx].has_downstream = !deps_on_me.is_empty();
    }

    let mut levels: Vec<Vec<usize>> = Vec::new();
    let mut visited = 0usize;
    let mut ready: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    ready.sort_by(|&a, &b| crates[a].crate_name.cmp(&crates[b].crate_name));

    while !ready.is_empty() {
        let level = std::mem::take(&mut ready);
        visited += level.len();
        let mut next_ready = Vec::new();
        for &node in &level {
            for &child in &dependents[node] {
                in_degree[child] -= 1;
                if in_degree[child] == 0 {
                    next_ready.push(child);
                }
            }
        }
        next_ready.sort_by(|&a, &b| crates[a].crate_name.cmp(&crates[b].crate_name));
        levels.push(level);
        ready = next_ready;
    }

    if visited != n {
        return Err(RunError::Build(format!("workspace dependency cycle detected in {}", workspace_dir.display())));
    }

    Ok((crates, levels))
}

fn resolve_executable_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return fs::canonicalize(p).ok().or_else(|| p.is_file().then(|| p.to_path_buf()));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return fs::canonicalize(&candidate).ok().or(Some(candidate));
        }
    }
    None
}

fn cached_rustc_version(rustc_bin: &str) -> Vec<u8> {
    type VersionCacheKey = (String, u64, u64, u32);
    static RUSTC_VV_CACHE: OnceLock<Mutex<HashMap<VersionCacheKey, Vec<u8>>>> = OnceLock::new();

    let resolved = resolve_executable_in_path(rustc_bin);
    let cache_key = if let Some(ref canon) = resolved
        && let Ok(meta) = fs::metadata(canon)
    {
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        (
            canon.to_string_lossy().into_owned(),
            meta.len(),
            modified.map_or(0, |d| d.as_secs()),
            modified.map_or(0, |d| d.subsec_nanos()),
        )
    } else {
        (rustc_bin.to_string(), 0, 0, 0)
    };

    let map = RUSTC_VV_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return cached.clone();
    }

    let mut key_hasher = blake3::Hasher::new();
    key_hasher.update(cache_key.0.as_bytes());
    key_hasher.update(&cache_key.1.to_le_bytes());
    key_hasher.update(&cache_key.2.to_le_bytes());
    key_hasher.update(&cache_key.3.to_le_bytes());
    let disk_path = xdg_cache_root().join("fleet-build").join(format!("vv-{}.txt", key_hasher.finalize().to_hex()));

    if cache_key.1 > 0
        && let Ok(disk_bytes) = fs::read(&disk_path)
        && !disk_bytes.is_empty()
    {
        if let Ok(mut guard) = map.lock() {
            guard.insert(cache_key, disk_bytes.clone());
        }
        return disk_bytes;
    }

    let fresh = Command::new(rustc_bin).arg("-vV").output().map(|o| o.stdout).unwrap_or_default();
    if !fresh.is_empty() {
        if cache_key.1 > 0 {
            let _ = atomic_write_bytes(&disk_path, &fresh);
        }
        if let Ok(mut guard) = map.lock() {
            guard.insert(cache_key, fresh.clone());
        }
    }
    fresh
}

fn collect_rs_files_sorted(root: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 12 || out.len() >= MAX_WORKSPACE_RS_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if out.len() >= MAX_WORKSPACE_RS_FILES {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(name, ".git" | "target" | ".mantle" | "node_modules") {
            continue;
        }
        if path.is_dir() {
            collect_rs_files_sorted(&path, out, depth + 1);
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

fn read_crate_combined_sources(krate: &WorkspaceCrate) -> Result<Vec<u8>, RunError> {
    let src_dir = krate.entry_rs.parent().unwrap_or(&krate.dir);
    let mut rs_files = Vec::new();
    collect_rs_files_sorted(src_dir, &mut rs_files, 0);
    if rs_files.is_empty() {
        rs_files.push(krate.entry_rs.clone());
    }
    let mut combined = Vec::new();
    for path in rs_files {
        let rel = path.strip_prefix(&krate.dir).unwrap_or(&path).to_string_lossy();
        combined.extend_from_slice(b"\n// mantle-src: ");
        combined.extend_from_slice(rel.as_bytes());
        combined.push(b'\n');
        let bytes = read_bounded_file(&path)?;
        combined.extend_from_slice(&bytes);
    }
    Ok(combined)
}

fn crate_output_path(out_dir: &Path, krate: &WorkspaceCrate) -> PathBuf {
    if krate.is_lib {
        out_dir.join(format!("lib{}.rlib", krate.crate_name))
    } else {
        out_dir.join(&krate.crate_name)
    }
}

fn crate_abi_sidecar_path(out_dir: &Path, krate: &WorkspaceCrate) -> PathBuf {
    out_dir.join(".mantle-abi").join(format!("{}.json", krate.crate_name))
}

struct CrateBuildOutcome {
    crate_idx: usize,
    interface_blake3: String,
    compiled: bool,
    hydrated_aspen: bool,
    hydrated_local: bool,
    skipped_abi_cutoff: bool,
    rmeta_pipelined: bool,
    inline_quic_eligible: bool,
}

#[allow(clippy::too_many_arguments)]
fn build_single_workspace_crate(
    crate_idx: usize,
    crates: &[WorkspaceCrate],
    dep_interfaces: &[Option<String>],
    rustc_bin: &str,
    rustc_version_hash: &str,
    session_ref: Option<&RankedCasSession>,
    skip_local_cache: bool,
    abi_cutoff: bool,
    pipelined: bool,
    out_dir: &Path,
) -> Result<CrateBuildOutcome, RunError> {
    let krate = &crates[crate_idx];
    let combined_sources = read_crate_combined_sources(krate)?;

    let mut flags_salt = format!(
        "v1|rustc={rustc_version_hash}|crate={}|pkg={}|ed={}|lib={}|opt=3",
        krate.crate_name, krate.pkg_name, krate.edition, krate.is_lib
    );
    for dep in &krate.deps {
        let dep_iface = dep_interfaces[dep.dep_idx]
            .as_deref()
            .ok_or_else(|| RunError::Internal(format!("missing interface digest for dep {}", dep.extern_name)))?;
        flags_salt.push('|');
        flags_salt.push_str(&dep.extern_name);
        flags_salt.push('=');
        flags_salt.push_str(dep_iface);
    }

    let (current_digest, interface_blake3, artifact_blake3) =
        compute_rust_abi_cutoff_digest(&combined_sources, &flags_salt);

    let route = decide_inline_quic_exec(
        session_ref.is_some(),
        combined_sources.len(),
        ESTIMATED_LOCAL_RUSTC_MS,
        ESTIMATED_LAN_PEER_RTT_MS,
        true,
    );
    let inline_quic_eligible = route == RemoteExecDecision::InlineQuicRemoteExec;

    let out_path = crate_output_path(out_dir, krate);
    let abi_sidecar_path = crate_abi_sidecar_path(out_dir, krate);

    if abi_cutoff && out_path.is_file() {
        let prior_sidecar = fs::read(&abi_sidecar_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<CrateAbiSidecar>(&raw).ok());
        let has_prior = prior_sidecar.is_some();
        let prior_digest = prior_sidecar.as_ref().map_or(
            AbiCutoffDigest {
                interface_hi: 0,
                interface_lo: 0,
                artifact_hi: 0,
                artifact_lo: 0,
            },
            |sc| AbiCutoffDigest {
                interface_hi: sc.interface_hi,
                interface_lo: sc.interface_lo,
                artifact_hi: sc.artifact_hi,
                artifact_lo: sc.artifact_lo,
            },
        );
        let cutoff_action = decide_abi_early_cutoff(has_prior, prior_digest, current_digest, true, false);
        let own_artifact_unchanged = has_prior
            && prior_digest.artifact_hi == current_digest.artifact_hi
            && prior_digest.artifact_lo == current_digest.artifact_lo;
        if cutoff_action == AbiCutoffAction::SkipDownstreamRebuilds && own_artifact_unchanged {
            return Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3,
                compiled: false,
                hydrated_aspen: false,
                hydrated_local: false,
                skipped_abi_cutoff: true,
                rmeta_pipelined: false,
                inline_quic_eligible,
            });
        }
    }

    let mut action_hasher = blake3::Hasher::new();
    action_hasher.update(b"mantle.fleet-workspace-crate.v1\0");
    action_hasher.update(artifact_blake3.as_bytes());
    action_hasher.update(&[0]);
    action_hasher.update(interface_blake3.as_bytes());
    let action_key = action_hasher.finalize().to_hex().to_string();

    let cache_dir = xdg_cache_root().join("fleet-build");
    let local_meta_path = cache_dir.join(format!("{action_key}.meta.json"));
    let local_bin_path = cache_dir.join(format!("{action_key}.rlib"));

    let mut local_hit = false;
    let mut local_blake3_ok = false;
    let mut local_bytes: Option<Vec<u8>> = None;
    let local_meta = fs::read(&local_meta_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<FleetCrateManifest>(&raw).ok());

    if !skip_local_cache
        && let Some(ref meta) = local_meta
        && let Ok(bytes) = fs::read(&local_bin_path)
    {
        local_hit = true;
        local_blake3_ok = blake3::hash(&bytes).to_hex().as_str() == meta.artifact_blake3;
        if local_blake3_ok {
            local_bytes = Some(bytes);
        }
    }

    let mut aspen_hit = false;
    let mut aspen_blake3_ok = false;
    let mut aspen_bytes: Option<Vec<u8>> = None;
    let mut aspen_meta: Option<FleetCrateManifest> = None;

    if !(local_hit && local_blake3_ok)
        && let Some(session) = session_ref
    {
        let meta_candidate = local_meta.clone().or_else(|| {
            session
                .get_keyed_json(CasKeyedNamespace::RustcCache, &action_key)
                .and_then(|(_peer, raw_meta)| serde_json::from_slice::<FleetCrateManifest>(&raw_meta).ok())
        });
        if let Some(meta) = meta_candidate
            && let Ok(obj_id) = CasObjectId::parse(&meta.artifact_blake3)
            && let Ok((_obj_peer, bytes)) = session.fetch_object(&obj_id)
        {
            aspen_hit = true;
            aspen_blake3_ok = blake3::hash(&bytes).to_hex().as_str() == meta.artifact_blake3;
            if aspen_blake3_ok {
                aspen_bytes = Some(bytes);
                aspen_meta = Some(meta);
            }
        }
    }

    let save_abi_sidecar = |rlib_blake3: &str, publish_aspen: bool| {
        let sidecar = CrateAbiSidecar {
            schema: "mantle.crate-abi-cutoff.v1".to_string(),
            crate_name: krate.crate_name.clone(),
            interface_hi: current_digest.interface_hi,
            interface_lo: current_digest.interface_lo,
            artifact_hi: current_digest.artifact_hi,
            artifact_lo: current_digest.artifact_lo,
            interface_blake3: interface_blake3.clone(),
            artifact_blake3: artifact_blake3.clone(),
            rlib_blake3: rlib_blake3.to_string(),
        };
        if let Ok(encoded) = serde_json::to_vec(&sidecar) {
            let _ = atomic_write_bytes(&abi_sidecar_path, &encoded);
            if publish_aspen && let Some(session) = session_ref {
                let _ = session.put_keyed_json(CasKeyedNamespace::AbiMeta, &action_key, &encoded);
            }
        }
    };

    match decide_rustc_fleet_action(local_hit, local_blake3_ok, aspen_hit, aspen_blake3_ok) {
        RustcFleetAction::RestoreFromLocal => {
            let bytes = local_bytes.unwrap_or_default();
            let rlib_blake3 = local_meta
                .as_ref()
                .map(|m| m.artifact_blake3.clone())
                .unwrap_or_else(|| blake3::hash(&bytes).to_hex().to_string());
            atomic_write_bytes(&out_path, &bytes)?;
            save_abi_sidecar(&rlib_blake3, false);
            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3,
                compiled: false,
                hydrated_aspen: false,
                hydrated_local: true,
                skipped_abi_cutoff: false,
                rmeta_pipelined: false,
                inline_quic_eligible,
            })
        }
        RustcFleetAction::RestoreFromAspenAndSaveLocal => {
            let bytes = aspen_bytes.unwrap_or_default();
            let meta =
                aspen_meta.ok_or_else(|| RunError::Internal("aspen manifest missing on verified hit".to_string()))?;
            let rmeta_pipelined = if pipelined && krate.has_downstream && meta.rmeta_blake3.is_some() {
                decide_rmeta_pipeline_action(true, true, true) == RmetaPipelineAction::UnblockDownstreamNow
            } else {
                false
            };
            if !skip_local_cache {
                let _ = atomic_write_bytes(&local_bin_path, &bytes);
            }
            if local_meta.is_none()
                && let Ok(encoded) = serde_json::to_vec(&meta)
            {
                let _ = atomic_write_bytes(&local_meta_path, &encoded);
            }
            atomic_write_bytes(&out_path, &bytes)?;
            save_abi_sidecar(&meta.artifact_blake3, false);
            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3,
                compiled: false,
                hydrated_aspen: true,
                hydrated_local: false,
                skipped_abi_cutoff: false,
                rmeta_pipelined,
                inline_quic_eligible,
            })
        }
        RustcFleetAction::CompileLocallyAndPublish => {
            let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_rlib = out_dir.join(format!(".{}.compile.{}.{seq}.rlib", krate.crate_name, std::process::id()));
            let tmp_rmeta = out_dir.join(format!(".{}.compile.{}.{seq}.rmeta", krate.crate_name, std::process::id()));

            let mut cmd = Command::new(rustc_bin);
            cmd.arg("--crate-type")
                .arg(if krate.is_lib { "rlib" } else { "bin" })
                .arg("--crate-name")
                .arg(&krate.crate_name)
                .arg("--edition")
                .arg(&krate.edition)
                .arg("-C")
                .arg("opt-level=3")
                .arg("-L")
                .arg(format!("dependency={}", out_dir.display()));

            for dep in &krate.deps {
                let dep_rlib = crate_output_path(out_dir, &crates[dep.dep_idx]);
                cmd.arg("--extern").arg(format!("{}={}", dep.extern_name, dep_rlib.display()));
            }

            let emit_rmeta = pipelined && krate.is_lib && krate.has_downstream;
            if emit_rmeta {
                cmd.arg(format!("--emit=metadata={},link={}", tmp_rmeta.display(), tmp_rlib.display()));
            } else {
                cmd.arg("-o").arg(&tmp_rlib);
            }
            cmd.arg(&krate.entry_rs);

            let output = cmd
                .output()
                .map_err(|err| RunError::Internal(format!("spawning {rustc_bin} for {}: {err}", krate.crate_name)))?;
            if !output.status.success() {
                let _ = fs::remove_file(&tmp_rlib);
                let _ = fs::remove_file(&tmp_rmeta);
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(RunError::Build(format!(
                    "rustc failed for crate '{}': {}",
                    krate.crate_name,
                    stderr.trim()
                )));
            }

            let mut rmeta_blake3_published: Option<String> = None;
            let mut rmeta_pipelined = false;
            if emit_rmeta {
                let rmeta_bytes = fs::read(&tmp_rmeta).unwrap_or_default();
                let _ = fs::remove_file(&tmp_rmeta);
                let rmeta_hash = blake3::hash(&rmeta_bytes).to_hex().to_string();
                let rmeta_ok = !rmeta_bytes.is_empty() && validate_hex_digest_64(rmeta_hash.as_bytes());
                match decide_rmeta_pipeline_action(true, rmeta_ok, krate.has_downstream) {
                    RmetaPipelineAction::UnblockDownstreamNow => {
                        rmeta_pipelined = true;
                        rmeta_blake3_published = Some(rmeta_hash.clone());
                        if let Some(session) = session_ref
                            && rmeta_bytes.len() <= MAX_CAS_OBJECT_BYTES
                            && let Ok(rmeta_obj_id) = CasObjectId::parse(&rmeta_hash)
                            && session.push_object(&rmeta_obj_id, &rmeta_bytes).is_ok()
                        {
                            let rmeta_rec = RmetaManifestRecord {
                                schema: "mantle.rmeta-manifest.v1".to_string(),
                                action_key: action_key.clone(),
                                crate_name: krate.crate_name.clone(),
                                rmeta_blake3: rmeta_hash,
                                bytes: rmeta_bytes.len(),
                            };
                            if let Ok(encoded) = serde_json::to_vec(&rmeta_rec) {
                                let _ = session.put_keyed_json(CasKeyedNamespace::Rmeta, &action_key, &encoded);
                            }
                        }
                    }
                    RmetaPipelineAction::FailClosed => {
                        let _ = fs::remove_file(&tmp_rlib);
                        return Err(RunError::Build(format!(
                            "rmeta pipeline fail-closed for crate '{}': invalid metadata artifact",
                            krate.crate_name
                        )));
                    }
                    RmetaPipelineAction::WaitForMetadata => {}
                }
            }

            let rlib_bytes = read_bounded_file(&tmp_rlib)?;
            let rlib_blake3 = blake3::hash(&rlib_bytes).to_hex().to_string();
            fs::rename(&tmp_rlib, &out_path).map_err(|err| {
                let _ = fs::remove_file(&tmp_rlib);
                RunError::Internal(format!("moving compiled {} -> {}: {err}", tmp_rlib.display(), out_path.display()))
            })?;

            let manifest = FleetCrateManifest {
                schema: "mantle.fleet-crate-manifest.v1".to_string(),
                action_key: action_key.clone(),
                crate_name: krate.crate_name.clone(),
                artifact_blake3: rlib_blake3.clone(),
                bytes: rlib_bytes.len(),
                rmeta_blake3: rmeta_blake3_published,
            };
            if let Ok(encoded) = serde_json::to_vec(&manifest) {
                let _ = atomic_write_bytes(&local_meta_path, &encoded);
                if !skip_local_cache {
                    let _ = atomic_write_bytes(&local_bin_path, &rlib_bytes);
                }
                if let Some(session) = session_ref
                    && rlib_bytes.len() <= MAX_CAS_OBJECT_BYTES
                    && let Ok(obj_id) = CasObjectId::parse(&rlib_blake3)
                    && session.push_object(&obj_id, &rlib_bytes).is_ok()
                {
                    let _ = session.put_keyed_json(CasKeyedNamespace::RustcCache, &action_key, &encoded);
                }
            }

            save_abi_sidecar(&rlib_blake3, true);

            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3,
                compiled: true,
                hydrated_aspen: false,
                hydrated_local: false,
                skipped_abi_cutoff: false,
                rmeta_pipelined,
                inline_quic_eligible,
            })
        }
    }
}

/// Native pure-Rust multi-crate workspace builder with parallel DAG level execution,
/// Verus-verified ABI early-cutoff skipping, `.rmeta`-first pipelining, and pooled
/// Ed25519 Aspen LAN QUIC hydration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_fleet_workspace_build(
    workspace_dir: &Path,
    rustc_bin: &str,
    peers: Option<&Path>,
    host: Option<&str>,
    existing_session: Option<&RankedCasSession>,
    skip_local_cache: bool,
    abi_cutoff: bool,
    pipelined: bool,
    out_dir: &Path,
) -> Result<FleetBuildSummary, RunError> {
    let started = Instant::now();
    fs::create_dir_all(out_dir)
        .map_err(|err| RunError::Internal(format!("creating out_dir {}: {err}", out_dir.display())))?;

    let (crates, levels) = load_workspace_dag(workspace_dir)?;
    let rustc_vv = cached_rustc_version(rustc_bin);
    let rustc_version_hash = blake3::hash(&rustc_vv).to_hex().to_string();

    let owned_session = if existing_session.is_none()
        && let (Some(p), Some(h)) = (peers, host)
    {
        RankedCasSession::open(p, h, Some("rust-cache")).ok()
    } else {
        None
    };
    let session_ref = existing_session.or(owned_session.as_ref());

    let mut dep_interfaces: Vec<Option<String>> = vec![None; crates.len()];
    let mut crates_compiled = 0usize;
    let mut crates_hydrated_aspen = 0usize;
    let mut crates_hydrated_local = 0usize;
    let mut crates_skipped_abi_cutoff = 0usize;
    let mut rmeta_pipelined = 0usize;
    let mut inline_quic_eligible = 0usize;

    for level in &levels {
        let level_results: Vec<Result<CrateBuildOutcome, RunError>> = if level.len() == 1 {
            vec![build_single_workspace_crate(
                level[0],
                &crates,
                &dep_interfaces,
                rustc_bin,
                &rustc_version_hash,
                session_ref,
                skip_local_cache,
                abi_cutoff,
                pipelined,
                out_dir,
            )]
        } else {
            let crates_ref = &crates;
            let interfaces_ref = &dep_interfaces;
            let version_hash_ref = rustc_version_hash.as_str();
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(level.len());
                for &crate_idx in level {
                    handles.push(scope.spawn(move || {
                        build_single_workspace_crate(
                            crate_idx,
                            crates_ref,
                            interfaces_ref,
                            rustc_bin,
                            version_hash_ref,
                            session_ref,
                            skip_local_cache,
                            abi_cutoff,
                            pipelined,
                            out_dir,
                        )
                    }));
                }
                let mut collected = Vec::with_capacity(handles.len());
                for handle in handles {
                    match handle.join() {
                        Ok(res) => collected.push(res),
                        Err(_) => {
                            collected.push(Err(RunError::Internal("workspace crate build worker panicked".to_string())))
                        }
                    }
                }
                collected
            })
        };

        for outcome_res in level_results {
            let outcome = outcome_res?;
            dep_interfaces[outcome.crate_idx] = Some(outcome.interface_blake3);
            if outcome.compiled {
                crates_compiled += 1;
            }
            if outcome.hydrated_aspen {
                crates_hydrated_aspen += 1;
            }
            if outcome.hydrated_local {
                crates_hydrated_local += 1;
            }
            if outcome.skipped_abi_cutoff {
                crates_skipped_abi_cutoff += 1;
            }
            if outcome.rmeta_pipelined {
                rmeta_pipelined += 1;
            }
            if outcome.inline_quic_eligible {
                inline_quic_eligible += 1;
            }
        }
    }

    Ok(FleetBuildSummary {
        status: "ok",
        crates_total: crates.len(),
        crates_compiled,
        crates_hydrated_aspen,
        crates_hydrated_local,
        crates_skipped_abi_cutoff,
        rmeta_pipelined,
        inline_quic_eligible,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}
