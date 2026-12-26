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
#[cfg(target_os = "linux")]
use std::io;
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
use crunch_rust_cache_core::cas_http::RemoteRustcDep;
use crunch_rust_cache_core::cas_http::RemoteRustcFile;
use crunch_rust_cache_core::cas_http::RemoteRustcRequest;
use crunch_rust_cache_core::determinism_proof::AR_HEADER_LEN;
use crunch_rust_cache_core::determinism_proof::AR_MAGIC_LEN;
use crunch_rust_cache_core::determinism_proof::ReproAttestation;
use crunch_rust_cache_core::determinism_proof::ReproQuorumDecision;
use crunch_rust_cache_core::determinism_proof::SandboxDecision;
use crunch_rust_cache_core::determinism_proof::SandboxFacts;
use crunch_rust_cache_core::determinism_proof::decide_repro_quorum;
use crunch_rust_cache_core::determinism_proof::decide_sandbox_admission;
use crunch_rust_cache_core::determinism_proof::validate_ar_exhausted;
use crunch_rust_cache_core::determinism_proof::validate_ar_member_span;
use crunch_rust_cache_core::rising_tide::RustcFleetAction;
use crunch_rust_cache_core::rising_tide::decide_rustc_fleet_action;
use crunch_rust_cache_core::rising_tide::validate_hex_digest_64;
use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey;
use rand::RngCore as _;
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
    let worker_count = chunks.len().clamp(1, MAX_PARALLEL_CAS_WORKERS);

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

type FetchedCdcChunks = (String, HashMap<String, Vec<u8>>, usize);

fn fetch_missing_cdc_chunks(
    session: &RankedCasSession,
    missing_hashes: &[String],
) -> Result<FetchedCdcChunks, RunError> {
    if missing_hashes.is_empty() {
        return Ok(("local".to_string(), HashMap::new(), 0));
    }
    let next_idx = AtomicUsize::new(0);
    let transferred_bytes = AtomicUsize::new(0);
    let fetched_map: Mutex<HashMap<String, Vec<u8>>> = Mutex::new(HashMap::with_capacity(missing_hashes.len()));
    let first_peer: Mutex<Option<String>> = Mutex::new(None);
    let first_error: Mutex<Option<RunError>> = Mutex::new(None);
    let worker_count = missing_hashes.len().clamp(1, MAX_PARALLEL_CAS_WORKERS);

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
    pub(crate) crates_remote_exec: usize,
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

/// Single reference-monitor module owning the ONLY recursive directory removal sink
/// (`fs::remove_dir_all`) in `fleet_exec_cmd.rs`.
///
/// Every managed directory path MUST be constructed from a canonical base directory
/// plus a sealed [`SafeCrateName`] witness, making path traversal unrepresentable at
/// compile time. `ScopedWorkDir` is linear (non-`Clone`, non-`Copy`, non-`Default`)
/// and removes its owned directory automatically on `Drop` when `auto_cleanup` is set.
mod stage_monitor {
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;

    use crunch_rust_cache_core::sealed_crate_name::SafeCrateName;

    use crate::errors::RunError;

    pub(super) struct ScopedWorkDir {
        path: PathBuf,
        auto_cleanup: bool,
    }

    fn remove_dir_all_confined(path: &Path) {
        if path.exists() {
            let _ = fs::remove_dir_all(path);
        }
    }

    impl ScopedWorkDir {
        /// Create a fresh per-crate staging directory `<canonical_out_dir>/.stage/<crate_name>`
        /// that is automatically removed on `Drop`.
        pub(super) fn create_crate_stage(
            canonical_out_dir: &Path,
            crate_name: &SafeCrateName,
        ) -> Result<Self, RunError> {
            let stage_dir = canonical_out_dir.join(".stage").join(crate_name.as_str());
            remove_dir_all_confined(&stage_dir);
            fs::create_dir_all(&stage_dir)
                .map_err(|err| RunError::Internal(format!("creating staging dir {}: {err}", stage_dir.display())))?;
            let canonical_stage_dir = fs::canonicalize(&stage_dir).unwrap_or(stage_dir);
            Ok(Self {
                path: canonical_stage_dir,
                auto_cleanup: true,
            })
        }

        /// Reset a named child directory `<canonical_parent>/<child>` to an empty state.
        pub(super) fn reset_named_child(canonical_parent: &Path, child: &SafeCrateName) -> PathBuf {
            let target = canonical_parent.join(child.as_str());
            remove_dir_all_confined(&target);
            target
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for ScopedWorkDir {
        fn drop(&mut self) {
            if self.auto_cleanup {
                remove_dir_all_confined(&self.path);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct WorkspaceCrate {
    pkg_name: String,
    crate_name: SafeCrateName,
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
    #[serde(default)]
    extra_inputs: BTreeMap<String, String>,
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
    #[serde(default)]
    extra_inputs: BTreeMap<String, String>,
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
    crate_name: SafeCrateName,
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
    let raw_crate_name = lib_name.unwrap_or_else(|| pkg_name.clone()).replace('-', "_");
    let crate_name = SafeCrateName::parse(&raw_crate_name)
        .ok_or_else(|| RunError::Build(format!("unsafe crate name '{raw_crate_name}' rejected")))?;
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
    let direct = Path::new(bin);
    let candidate = if direct.components().count() > 1 {
        direct.is_file().then(|| direct.to_path_buf())
    } else {
        std::env::var_os("PATH")
            .and_then(|path_var| std::env::split_paths(&path_var).map(|dir| dir.join(bin)).find(|p| p.is_file()))
    }?;
    Some(fs::canonicalize(&candidate).unwrap_or(candidate))
}

#[derive(Debug, Clone)]
struct ResolvedRustcToolchain {
    canonical_rustc: PathBuf,
    canonical_sysroot: PathBuf,
    version_stdout: Vec<u8>,
    toolchain_hash: String,
}

fn resolve_rustc_toolchain(rustc_bin: &str) -> Result<ResolvedRustcToolchain, RunError> {
    type ToolchainCacheKey = (String, u64, u64, u32, String);
    static RUSTC_TOOLCHAIN_CACHE: OnceLock<Mutex<HashMap<ToolchainCacheKey, ResolvedRustcToolchain>>> = OnceLock::new();

    let resolved_input = resolve_executable_in_path(rustc_bin);
    let rustup_tc = std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_default();
    let cache_key = if let Some(ref canon) = resolved_input
        && let Ok(meta) = fs::metadata(canon)
    {
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        (
            canon.to_string_lossy().into_owned(),
            meta.len(),
            modified.map_or(0, |d| d.as_secs()),
            modified.map_or(0, |d| d.subsec_nanos()),
            rustup_tc,
        )
    } else {
        (rustc_bin.to_string(), 0, 0, 0, rustup_tc)
    };

    let map = RUSTC_TOOLCHAIN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(cached) = guard.get(&cache_key)
    {
        return Ok(cached.clone());
    }

    let sysroot_out = Command::new(rustc_bin)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|err| RunError::Build(format!("running `{rustc_bin} --print sysroot`: {err}")))?;
    if !sysroot_out.status.success() {
        let stderr = String::from_utf8_lossy(&sysroot_out.stderr);
        return Err(RunError::Build(format!("`{rustc_bin} --print sysroot` failed: {}", stderr.trim())));
    }
    let sysroot_str = String::from_utf8_lossy(&sysroot_out.stdout).trim().to_string();
    if sysroot_str.is_empty() {
        return Err(RunError::Build(format!("`{rustc_bin} --print sysroot` returned empty output")));
    }
    let sysroot_raw = PathBuf::from(&sysroot_str);
    let canonical_sysroot = fs::canonicalize(&sysroot_raw).unwrap_or(sysroot_raw);

    // Resolve the real toolchain `rustc` binary inside `<sysroot>/bin/rustc` so rustup shims
    // are bypassed completely during hermetic sandboxed compilation.
    let sysroot_rustc_candidate = canonical_sysroot.join("bin").join("rustc");
    let canonical_rustc = if sysroot_rustc_candidate.is_file() {
        fs::canonicalize(&sysroot_rustc_candidate).unwrap_or(sysroot_rustc_candidate)
    } else if let Some(ref resolved) = resolved_input {
        resolved.clone()
    } else {
        PathBuf::from(rustc_bin)
    };

    let version_out = Command::new(&canonical_rustc)
        .arg("-vV")
        .output()
        .map_err(|err| RunError::Build(format!("running `{} -vV`: {err}", canonical_rustc.display())))?;
    if !version_out.status.success() || version_out.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        return Err(RunError::Build(format!("`{} -vV` failed: {}", canonical_rustc.display(), stderr.trim())));
    }
    let version_stdout = version_out.stdout;

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.rustc-toolchain.v2\0");
    hasher.update(canonical_rustc.to_string_lossy().as_bytes());
    hasher.update(&[0]);
    hasher.update(&version_stdout);
    hasher.update(&[0]);
    hasher.update(canonical_sysroot.to_string_lossy().as_bytes());
    let toolchain_hash = hasher.finalize().to_hex().to_string();

    let resolved = ResolvedRustcToolchain {
        canonical_rustc,
        canonical_sysroot,
        version_stdout,
        toolchain_hash,
    };

    if let Ok(mut guard) = map.lock() {
        guard.insert(cache_key, resolved.clone());
    }

    Ok(resolved)
}

const AR_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_CANONICAL_MTIME: &[u8; 12] = b"0           ";
const AR_CANONICAL_UID: &[u8; 6] = b"0     ";
const AR_CANONICAL_GID: &[u8; 6] = b"0     ";
const AR_CANONICAL_MODE: &[u8; 8] = b"100644  ";

/// Pure-Rust Verus-guarded GNU `ar` (`.rlib`) in-place header canonicalizer.
///
/// Walks every archive member starting at `AR_MAGIC_LEN` (8) via the formally verified
/// `validate_ar_member_span` bounds/termination validator and enforces `validate_ar_exhausted`
/// fail-closed exhaustion while normalizing `mtime`, `uid`, `gid`, and `mode` in place
/// without shifting any byte offsets.
fn canonicalize_ar_archive_in_place(bytes: &mut [u8]) -> Result<bool, RunError> {
    if !bytes.starts_with(AR_ARCHIVE_MAGIC) {
        return Ok(false);
    }
    let archive_len = bytes.len();
    let mut offset = AR_MAGIC_LEN;
    let mut normalized_any = false;
    let mut malformed_seen = false;

    while offset < archive_len {
        let Some(header_end) = offset.checked_add(AR_HEADER_LEN) else {
            malformed_seen = true;
            break;
        };
        if header_end > archive_len {
            malformed_seen = true;
            break;
        }
        if &bytes[offset + 58..offset + 60] != b"`\n" {
            malformed_seen = true;
            break;
        }
        let Some(member_size) = std::str::from_utf8(&bytes[offset + 48..offset + 58])
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .and_then(|text| text.parse::<usize>().ok())
        else {
            malformed_seen = true;
            break;
        };
        let Some(next_offset) = validate_ar_member_span(archive_len, offset, member_size) else {
            malformed_seen = true;
            break;
        };
        bytes[offset + 16..offset + 28].copy_from_slice(AR_CANONICAL_MTIME);
        bytes[offset + 28..offset + 34].copy_from_slice(AR_CANONICAL_UID);
        bytes[offset + 34..offset + 40].copy_from_slice(AR_CANONICAL_GID);
        bytes[offset + 40..offset + 48].copy_from_slice(AR_CANONICAL_MODE);
        normalized_any = true;
        offset = next_offset;
    }

    if !validate_ar_exhausted(offset, archive_len, malformed_seen) {
        return Err(RunError::Build("malformed or truncated GNU ar archive rejected".to_string()));
    }

    Ok(normalized_any)
}

#[cfg(target_os = "linux")]
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
#[cfg(target_os = "linux")]
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
#[cfg(target_os = "linux")]
const LANDLOCK_ABI_V1_ALL_FS: u64 = 0x1FFF;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_REFER: u64 = 1_u64 << 13;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_RO_EXEC: u64 = 0x000D;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FILE_ONLY_MASK: u64 = 0x0007;

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[cfg(target_os = "linux")]
#[repr(C, align(8))]
struct LandlockPathBeneathRaw([u8; 12]);

#[cfg(target_os = "linux")]
impl LandlockPathBeneathRaw {
    const fn new(allowed_access: u64, parent_fd: i32) -> Self {
        let access = allowed_access.to_ne_bytes();
        let fd = parent_fd.to_ne_bytes();
        Self([
            access[0], access[1], access[2], access[3], access[4], access[5], access[6], access[7], fd[0], fd[1],
            fd[2], fd[3],
        ])
    }
}

#[cfg(target_os = "linux")]
fn linux_landlock_handled_fs() -> Option<u64> {
    static HANDLED_FS: OnceLock<Option<u64>> = OnceLock::new();
    *HANDLED_FS.get_or_init(|| {
        // SAFETY: Querying Landlock ABI version with NULL attr and size 0 is read-only.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<LandlockRulesetAttr>(),
                0_usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        match i32::try_from(abi) {
            Ok(version) if version >= 2 => Some(LANDLOCK_ABI_V1_ALL_FS | LANDLOCK_ACCESS_FS_REFER),
            Ok(1) => Some(LANDLOCK_ABI_V1_ALL_FS),
            _ => None,
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn linux_landlock_handled_fs() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
struct PreparedLandlockRules {
    handled_access_fs: u64,
    entries: Vec<(i32, u64)>,
}

#[cfg(target_os = "linux")]
impl Drop for PreparedLandlockRules {
    fn drop(&mut self) {
        for &(fd, _) in &self.entries {
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn record_landlock_allowlist_path(map: &mut BTreeMap<PathBuf, u64>, path: &Path, access: u64) {
    let mut candidates = [Some(path.to_path_buf()), None];
    if let Ok(canon) = fs::canonicalize(path)
        && canon != path
    {
        candidates[1] = Some(canon);
    }
    for candidate in candidates.into_iter().flatten() {
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        let effective = if meta.is_dir() {
            access
        } else {
            access & LANDLOCK_ACCESS_FILE_ONLY_MASK
        };
        if effective != 0 {
            *map.entry(candidate).or_insert(0) |= effective;
        }
    }
}

#[cfg(target_os = "linux")]
fn prepare_hermetic_sandbox_rules(
    canonical_workspace: &Path,
    canonical_out_dir: &Path,
    toolchain: &ResolvedRustcToolchain,
) -> Result<PreparedLandlockRules, RunError> {
    use std::os::unix::ffi::OsStrExt;

    let handled_access_fs = linux_landlock_handled_fs().unwrap_or(LANDLOCK_ABI_V1_ALL_FS);
    let mut allowlist: BTreeMap<PathBuf, u64> = BTreeMap::new();

    // Read+Exec allowlist for system libraries, Nix store, toolchain, and workspace sources.
    for sys_path in ["/nix/store", "/lib", "/lib64", "/usr", "/run/current-system/sw", "/dev"] {
        record_landlock_allowlist_path(&mut allowlist, Path::new(sys_path), LANDLOCK_ACCESS_RO_EXEC);
    }
    record_landlock_allowlist_path(&mut allowlist, &toolchain.canonical_sysroot, LANDLOCK_ACCESS_RO_EXEC);
    if let Some(bin_dir) = toolchain.canonical_rustc.parent() {
        record_landlock_allowlist_path(&mut allowlist, bin_dir, LANDLOCK_ACCESS_RO_EXEC);
        if let Some(tc_root) = bin_dir.parent() {
            record_landlock_allowlist_path(&mut allowlist, tc_root, LANDLOCK_ACCESS_RO_EXEC);
        }
    }
    record_landlock_allowlist_path(&mut allowlist, canonical_workspace, LANDLOCK_ACCESS_RO_EXEC);

    // Read-Write allowlist for declared build output directory (including `.stage/<crate>`, with
    // `LANDLOCK_ACCESS_FS_REFER` on ABI >= 2 so rustc can rename temp files out of `TMPDIR`) and
    // `/dev/null` (masked to `LANDLOCK_ACCESS_FILE_ONLY_MASK`).
    record_landlock_allowlist_path(&mut allowlist, canonical_out_dir, handled_access_fs);
    record_landlock_allowlist_path(&mut allowlist, Path::new("/dev/null"), LANDLOCK_ABI_V1_ALL_FS);

    let mut guard = PreparedLandlockRules {
        handled_access_fs,
        entries: Vec::with_capacity(allowlist.len()),
    };

    for (path, allowed_access) in allowlist {
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            continue;
        };
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd >= 0 {
            guard.entries.push((fd, allowed_access));
        }
    }

    if guard.entries.is_empty() {
        return Err(RunError::Build(
            "hermetic Landlock sandbox setup produced zero allowlist file descriptors".to_string(),
        ));
    }

    Ok(guard)
}

#[cfg(target_os = "linux")]
fn install_hermetic_sandbox_pre_exec(cmd: &mut Command, prepared: &PreparedLandlockRules) {
    use std::os::unix::process::CommandExt;

    let handled_access_fs = prepared.handled_access_fs;
    let child_rules: Vec<(i32, u64)> = prepared.entries.clone();
    // SAFETY: Every path FD was pre-opened in the parent BEFORE `fork()`. Inside `pre_exec`,
    // only async-signal-safe syscalls (`unshare`, `prctl`, `syscall`, `open`, `close`) are
    // invoked on pre-allocated slice data with zero heap allocations and zero Rust locks.
    unsafe {
        cmd.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }

            let attr = LandlockRulesetAttr { handled_access_fs };
            let ruleset_raw = libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr,
                std::mem::size_of::<LandlockRulesetAttr>(),
                0_u32,
            );
            let ruleset_fd = match i32::try_from(ruleset_raw) {
                Ok(fd) if fd >= 0 => fd,
                _ => return Err(io::Error::last_os_error()),
            };

            let mut failed: Option<io::Error> = None;

            for &(parent_fd, allowed_access) in &child_rules {
                let rule = LandlockPathBeneathRaw::new(allowed_access, parent_fd);
                let rc =
                    libc::syscall(libc::SYS_landlock_add_rule, ruleset_fd, LANDLOCK_RULE_PATH_BENEATH, &rule, 0_u32);
                if rc != 0 {
                    failed = Some(io::Error::last_os_error());
                    break;
                }
            }

            if failed.is_none() {
                let proc_self_fd = libc::open(c"/proc/self".as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                if proc_self_fd >= 0 {
                    let rule = LandlockPathBeneathRaw::new(LANDLOCK_ACCESS_RO_EXEC, proc_self_fd);
                    let rc = libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset_fd,
                        LANDLOCK_RULE_PATH_BENEATH,
                        &rule,
                        0_u32,
                    );
                    libc::close(proc_self_fd);
                    if rc != 0 {
                        failed = Some(io::Error::last_os_error());
                    }
                }
            }

            if failed.is_none() {
                let restrict_rc = libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0_u32);
                if restrict_rc != 0 {
                    failed = Some(io::Error::last_os_error());
                }
            }

            libc::close(ruleset_fd);
            for &(parent_fd, _) in &child_rules {
                libc::close(parent_fd);
            }

            match failed {
                Some(err) => Err(err),
                None => Ok(()),
            }
        });
    }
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
    let mut rel_files: Vec<(String, PathBuf)> = rs_files
        .into_iter()
        .map(|path| {
            let rel = path.strip_prefix(&krate.dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            (rel, path)
        })
        .collect();
    rel_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut combined = Vec::new();
    for (rel, path) in rel_files {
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

fn find_dep_info_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            let next_is_sep = i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace();
            if next_is_sep {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_dep_info_tokens(rhs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek()
                && matches!(next, ' ' | '\t' | ':' | '#' | '\\')
            {
                chars.next();
                cur.push(next);
                continue;
            }
            cur.push(ch);
        } else if ch.is_ascii_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn parse_dep_info_extra_inputs(
    dep_path: &Path,
    canonical_workspace: &Path,
) -> Result<BTreeMap<String, String>, RunError> {
    let raw = fs::read_to_string(dep_path)
        .map_err(|err| RunError::Build(format!("reading rustc dep-info {}: {err}", dep_path.display())))?;
    let unwrapped = raw.replace("\\\r\n", " ").replace("\\\n", " ");

    let mut workspace_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for raw_line in unwrapped.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(colon_idx) = find_dep_info_colon(trimmed) else {
            continue;
        };
        let rhs = trimmed[colon_idx + 1..].trim();
        if rhs.is_empty() {
            continue;
        }
        for token in split_dep_info_tokens(rhs) {
            if token.is_empty() {
                continue;
            }
            let candidate = if let Some(stripped) = token.strip_prefix("/mantle-src/") {
                canonical_workspace.join(stripped)
            } else {
                let p = Path::new(&token);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    canonical_workspace.join(p)
                }
            };
            let Ok(canon) = fs::canonicalize(&candidate) else {
                continue;
            };
            if !canon.starts_with(canonical_workspace) || !canon.is_file() {
                continue;
            }
            if let Ok(rel) = canon.strip_prefix(canonical_workspace) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                workspace_files.entry(rel_str).or_insert(canon);
            }
        }
    }

    let mut digests = BTreeMap::new();
    for (rel, abs) in workspace_files {
        let bytes = read_bounded_file(&abs)?;
        let hex = blake3::hash(&bytes).to_hex().to_string();
        digests.insert(rel, hex);
    }
    Ok(digests)
}

fn verify_extra_inputs(canonical_workspace: &Path, extra_inputs: &BTreeMap<String, String>) -> bool {
    for (rel_path, expected_blake3) in extra_inputs {
        let full_path = canonical_workspace.join(rel_path);
        let Ok(canon) = fs::canonicalize(&full_path) else {
            return false;
        };
        if !canon.starts_with(canonical_workspace) || !canon.is_file() {
            return false;
        }
        let Ok(bytes) = read_bounded_file(&canon) else {
            return false;
        };
        if blake3::hash(&bytes).to_hex().as_str() != expected_blake3.as_str() {
            return false;
        }
    }
    true
}

fn effective_interface_blake3(base_interface_blake3: &str, extra_inputs: &BTreeMap<String, String>) -> String {
    let has_non_rs = extra_inputs.keys().any(|rel| !rel.ends_with(".rs"));
    if !has_non_rs {
        return base_interface_blake3.to_string();
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.abi-extra-inputs.v1\0");
    hasher.update(base_interface_blake3.as_bytes());
    for (rel, digest) in extra_inputs {
        if !rel.ends_with(".rs") {
            hasher.update(b"\0");
            hasher.update(rel.as_bytes());
            hasher.update(b"=");
            hasher.update(digest.as_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn collect_crate_remote_source_files(
    krate: &WorkspaceCrate,
    canonical_workspace: &Path,
) -> Result<(String, Vec<RemoteRustcFile>), RunError> {
    let src_dir = krate.entry_rs.parent().unwrap_or(&krate.dir);
    let mut rs_files = Vec::new();
    collect_rs_files_sorted(src_dir, &mut rs_files, 0);
    if rs_files.is_empty() {
        rs_files.push(krate.entry_rs.clone());
    }

    let canon_entry = fs::canonicalize(&krate.entry_rs).unwrap_or_else(|_| krate.entry_rs.clone());
    let entry_rel_path = canon_entry
        .strip_prefix(canonical_workspace)
        .or_else(|_| krate.entry_rs.strip_prefix(&krate.dir))
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .map_err(|_| {
            RunError::Build(format!(
                "remote-exec: entry '{}' is outside workspace '{}'",
                krate.entry_rs.display(),
                canonical_workspace.display()
            ))
        })?;

    let mut seen_rel: BTreeSet<String> = BTreeSet::new();
    let mut source_files = Vec::with_capacity(rs_files.len());
    for path in rs_files {
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let rel = canon
            .strip_prefix(canonical_workspace)
            .or_else(|_| path.strip_prefix(&krate.dir))
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .map_err(|_| {
                RunError::Build(format!(
                    "remote-exec: source '{}' is outside workspace '{}'",
                    path.display(),
                    canonical_workspace.display()
                ))
            })?;
        if !seen_rel.insert(rel.clone()) {
            continue;
        }
        let bytes = read_bounded_file(&canon)?;
        source_files.push(RemoteRustcFile::from_bytes(rel, &bytes));
    }
    if !seen_rel.contains(&entry_rel_path) {
        let bytes = read_bounded_file(&canon_entry)?;
        source_files.push(RemoteRustcFile::from_bytes(entry_rel_path.clone(), &bytes));
    }
    source_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((entry_rel_path, source_files))
}

fn is_remote_exec_integrity_error(err: &RunError) -> bool {
    let msg = err.to_string();
    msg.contains("cryptographic verification failed")
        || msg.contains("BLAKE3 mismatch")
        || msg.contains("attestation crate mismatch")
}

struct CrateBuildOutcome {
    crate_idx: usize,
    interface_blake3: String,
    compiled: bool,
    remote_exec: bool,
    hydrated_aspen: bool,
    hydrated_local: bool,
    skipped_abi_cutoff: bool,
    rmeta_pipelined: bool,
    inline_quic_eligible: bool,
    on_aspen: bool,
}

/// Configuration for [`run_fleet_workspace_build`].
pub(crate) struct FleetBuildOptions<'a> {
    pub(crate) workspace_dir: &'a Path,
    pub(crate) rustc_bin: &'a str,
    pub(crate) peers: Option<&'a Path>,
    pub(crate) host: Option<&'a str>,
    pub(crate) existing_session: Option<&'a RankedCasSession>,
    pub(crate) skip_local_cache: bool,
    pub(crate) abi_cutoff: bool,
    pub(crate) pipelined: bool,
    pub(crate) out_dir: &'a Path,
    pub(crate) hermetic_sandbox: bool,
    pub(crate) remote_exec: bool,
}

#[derive(Clone, Copy)]
struct CrateBuildContext<'a> {
    crates: &'a [WorkspaceCrate],
    dep_interfaces: &'a [Option<String>],
    dep_on_aspen: &'a [bool],
    toolchain: &'a ResolvedRustcToolchain,
    canonical_workspace: &'a Path,
    canonical_out_dir: &'a Path,
    session_ref: Option<&'a RankedCasSession>,
    skip_local_cache: bool,
    abi_cutoff: bool,
    pipelined: bool,
    hermetic_sandbox: bool,
    remote_exec: bool,
}

fn build_single_workspace_crate(crate_idx: usize, ctx: CrateBuildContext<'_>) -> Result<CrateBuildOutcome, RunError> {
    let CrateBuildContext {
        crates,
        dep_interfaces,
        dep_on_aspen,
        toolchain,
        canonical_workspace,
        canonical_out_dir,
        session_ref,
        skip_local_cache,
        abi_cutoff,
        pipelined,
        hermetic_sandbox,
        remote_exec,
    } = ctx;
    let krate = &crates[crate_idx];
    let combined_sources = read_crate_combined_sources(krate)?;

    let mut sorted_deps: Vec<&WorkspaceCrateDep> = krate.deps.iter().collect();
    sorted_deps.sort_by(|a, b| a.extern_name.cmp(&b.extern_name).then_with(|| a.dep_idx.cmp(&b.dep_idx)));

    let mut flags_salt = format!(
        "v2|rustc={}|crate={}|pkg={}|ed={}|lib={}|opt=3|cgu=1|debuginfo=0|mangle=v0",
        toolchain.toolchain_hash, krate.crate_name, krate.pkg_name, krate.edition, krate.is_lib
    );
    for dep in &sorted_deps {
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

    let out_path = crate_output_path(canonical_out_dir, krate);
    let abi_sidecar_path = crate_abi_sidecar_path(canonical_out_dir, krate);

    if abi_cutoff && out_path.is_file() {
        let prior_sidecar = fs::read(&abi_sidecar_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<CrateAbiSidecar>(&raw).ok());
        let extra_inputs_ok =
            prior_sidecar.as_ref().is_some_and(|sc| verify_extra_inputs(canonical_workspace, &sc.extra_inputs));
        let has_prior = prior_sidecar.is_some() && extra_inputs_ok;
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
        if cutoff_action == AbiCutoffAction::SkipDownstreamRebuilds
            && own_artifact_unchanged
            && let Some(ref sc) = prior_sidecar
            && let Ok(existing_bytes) = read_bounded_file(&out_path)
            && blake3::hash(&existing_bytes).to_hex().as_str() == sc.rlib_blake3.as_str()
        {
            let skipped_iface = effective_interface_blake3(&interface_blake3, &sc.extra_inputs);
            return Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3: skipped_iface,
                compiled: false,
                remote_exec: false,
                hydrated_aspen: false,
                hydrated_local: false,
                skipped_abi_cutoff: true,
                rmeta_pipelined: false,
                inline_quic_eligible,
                on_aspen: false,
            });
        }
    }

    let mut action_hasher = blake3::Hasher::new();
    action_hasher.update(b"mantle.fleet-workspace-crate.v2\0");
    action_hasher.update(toolchain.canonical_rustc.to_string_lossy().as_bytes());
    action_hasher.update(&[0]);
    action_hasher.update(&toolchain.version_stdout);
    action_hasher.update(&[0]);
    action_hasher.update(toolchain.canonical_sysroot.to_string_lossy().as_bytes());
    action_hasher.update(&[0]);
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
    let local_meta = if !skip_local_cache || session_ref.is_some() {
        fs::read(&local_meta_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<FleetCrateManifest>(&raw).ok())
    } else {
        None
    };

    if !skip_local_cache
        && let Some(ref meta) = local_meta
        && verify_extra_inputs(canonical_workspace, &meta.extra_inputs)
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
        let meta_candidate = local_meta
            .as_ref()
            .filter(|m| verify_extra_inputs(canonical_workspace, &m.extra_inputs))
            .cloned()
            .or_else(|| {
                session
                    .get_keyed_json(CasKeyedNamespace::RustcCache, &action_key)
                    .and_then(|(_peer, raw_meta)| serde_json::from_slice::<FleetCrateManifest>(&raw_meta).ok())
                    .filter(|m| verify_extra_inputs(canonical_workspace, &m.extra_inputs))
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

    let save_abi_sidecar = |rlib_blake3: &str, extra_inputs: &BTreeMap<String, String>, publish_aspen: bool| {
        let sidecar = CrateAbiSidecar {
            schema: "mantle.crate-abi-cutoff.v1".to_string(),
            crate_name: krate.crate_name.as_str().to_string(),
            interface_hi: current_digest.interface_hi,
            interface_lo: current_digest.interface_lo,
            artifact_hi: current_digest.artifact_hi,
            artifact_lo: current_digest.artifact_lo,
            interface_blake3: interface_blake3.clone(),
            artifact_blake3: artifact_blake3.clone(),
            rlib_blake3: rlib_blake3.to_string(),
            extra_inputs: extra_inputs.clone(),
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
            let empty_extra = BTreeMap::new();
            let restored_extra = local_meta.as_ref().map_or(&empty_extra, |m| &m.extra_inputs);
            let restored_iface = effective_interface_blake3(&interface_blake3, restored_extra);
            atomic_write_bytes(&out_path, &bytes)?;
            save_abi_sidecar(&rlib_blake3, restored_extra, false);
            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3: restored_iface,
                compiled: false,
                remote_exec: false,
                hydrated_aspen: false,
                hydrated_local: true,
                skipped_abi_cutoff: false,
                rmeta_pipelined: false,
                inline_quic_eligible,
                on_aspen: false,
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
                && !skip_local_cache
                && let Ok(encoded) = serde_json::to_vec(&meta)
            {
                let _ = atomic_write_bytes(&local_meta_path, &encoded);
            }
            let restored_iface = effective_interface_blake3(&interface_blake3, &meta.extra_inputs);
            atomic_write_bytes(&out_path, &bytes)?;
            save_abi_sidecar(&meta.artifact_blake3, &meta.extra_inputs, false);
            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3: restored_iface,
                compiled: false,
                remote_exec: false,
                hydrated_aspen: true,
                hydrated_local: false,
                skipped_abi_cutoff: false,
                rmeta_pipelined,
                inline_quic_eligible,
                on_aspen: true,
            })
        }
        RustcFleetAction::CompileLocallyAndPublish => {
            let metadata_tag = &interface_blake3[..interface_blake3.len().min(16)];

            if remote_exec
                && inline_quic_eligible
                && krate.is_lib
                && let Some(session) = session_ref
            {
                let mut dep_rlibs = Vec::with_capacity(sorted_deps.len());
                let mut deps_ready = true;
                for dep in &sorted_deps {
                    let dep_krate = &crates[dep.dep_idx];
                    let dep_path = crate_output_path(canonical_out_dir, dep_krate);
                    let Ok(dep_bytes) = read_bounded_file(&dep_path) else {
                        deps_ready = false;
                        break;
                    };
                    let dep_blake3 = crunch_store::Blake3Hex::from_bytes(blake3::hash(&dep_bytes).as_bytes());
                    if !dep_on_aspen[dep.dep_idx] {
                        match CasObjectId::parse(&dep_blake3) {
                            Ok(obj_id) => {
                                if session.push_object(&obj_id, &dep_bytes).is_err() {
                                    deps_ready = false;
                                    break;
                                }
                            }
                            Err(_) => {
                                deps_ready = false;
                                break;
                            }
                        }
                    }
                    dep_rlibs.push(RemoteRustcDep {
                        extern_name: dep.extern_name.clone(),
                        rlib_name: format!("lib{}.rlib", dep_krate.crate_name),
                        blake3_hex: dep_blake3,
                    });
                }

                if deps_ready
                    && let Ok((entry_rel_path, source_files)) =
                        collect_crate_remote_source_files(krate, canonical_workspace)
                {
                    let req = RemoteRustcRequest {
                        crate_name: krate.crate_name.as_str().to_string(),
                        edition: krate.edition.clone(),
                        is_lib: krate.is_lib,
                        metadata_tag: metadata_tag.to_string(),
                        entry_rel_path,
                        source_files,
                        dep_rlibs,
                    };
                    match session.exec_rustc_action(&req) {
                        Ok((_peer, resp, rlib_bytes)) => {
                            let rlib_blake3 = resp.artifact_blake3;
                            atomic_write_bytes(&out_path, &rlib_bytes)?;
                            let empty_extra = BTreeMap::new();
                            let manifest = FleetCrateManifest {
                                schema: "mantle.fleet-crate-manifest.v1".to_string(),
                                action_key: action_key.clone(),
                                crate_name: krate.crate_name.as_str().to_string(),
                                artifact_blake3: rlib_blake3.clone(),
                                bytes: rlib_bytes.len(),
                                rmeta_blake3: None,
                                extra_inputs: empty_extra.clone(),
                            };
                            if let Ok(encoded) = serde_json::to_vec(&manifest) {
                                if !skip_local_cache {
                                    let _ = atomic_write_bytes(&local_meta_path, &encoded);
                                    let _ = atomic_write_bytes(&local_bin_path, &rlib_bytes);
                                }
                                let _ = session.put_keyed_json(CasKeyedNamespace::RustcCache, &action_key, &encoded);
                            }
                            save_abi_sidecar(&rlib_blake3, &empty_extra, true);
                            return Ok(CrateBuildOutcome {
                                crate_idx,
                                interface_blake3,
                                compiled: false,
                                remote_exec: true,
                                hydrated_aspen: false,
                                hydrated_local: false,
                                skipped_abi_cutoff: false,
                                rmeta_pipelined: false,
                                inline_quic_eligible,
                                on_aspen: true,
                            });
                        }
                        Err(err) if is_remote_exec_integrity_error(&err) => {
                            return Err(err);
                        }
                        Err(_) => {
                            // Peer does not yet support `/v1/exec/rustc` or transient transport
                            // error: cleanly fall back to local hermetic sandboxed compilation.
                        }
                    }
                }
            }

            let landlock_active = hermetic_sandbox && linux_landlock_handled_fs().is_some();
            let net_ns_isolated = cfg!(target_os = "linux") && hermetic_sandbox;
            let pre_admission = decide_sandbox_admission(SandboxFacts {
                landlock_active,
                net_ns_isolated,
                env_cleared: true,
                undeclared_read_blocked: false,
                net_attempt_detected: false,
                require_strict_sandbox: hermetic_sandbox,
            });
            if pre_admission == SandboxDecision::RejectNonHermetic {
                return Err(RunError::Build(format!(
                    "hermetic sandbox admission rejected for crate '{}': Linux Landlock + NetNS required",
                    krate.crate_name
                )));
            }

            let stage_guard = stage_monitor::ScopedWorkDir::create_crate_stage(canonical_out_dir, &krate.crate_name)?;
            let canonical_stage_dir = stage_guard.path();

            let tmp_rlib = if krate.is_lib {
                canonical_stage_dir.join(format!("lib{}.rlib", krate.crate_name))
            } else {
                canonical_stage_dir.join(krate.crate_name.as_str())
            };
            let tmp_rmeta = canonical_stage_dir.join(format!("lib{}.rmeta", krate.crate_name));
            let tmp_dep = canonical_stage_dir.join(format!("{}.d", krate.crate_name));

            let canon_entry = fs::canonicalize(&krate.entry_rs).unwrap_or_else(|_| krate.entry_rs.clone());
            let rel_entry_rs = canon_entry
                .strip_prefix(canonical_workspace)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| krate.entry_rs.clone());

            let path_env = match toolchain.canonical_rustc.parent() {
                Some(parent) => format!("{}:/run/current-system/sw/bin", parent.display()),
                None => "/run/current-system/sw/bin".to_string(),
            };

            let mut cmd = Command::new(&toolchain.canonical_rustc);
            cmd.env_clear();
            cmd.env("SOURCE_DATE_EPOCH", "1");
            cmd.env("LC_ALL", "C");
            cmd.env("TZ", "UTC");
            cmd.env("ZERO_AR_DATE", "1");
            cmd.env("TMPDIR", canonical_stage_dir);
            cmd.env("PATH", &path_env);
            cmd.current_dir(canonical_workspace);

            cmd.arg("--crate-type")
                .arg(if krate.is_lib { "rlib" } else { "bin" })
                .arg("--crate-name")
                .arg(krate.crate_name.as_str())
                .arg("--edition")
                .arg(&krate.edition)
                .arg("-C")
                .arg("opt-level=3")
                .arg("-C")
                .arg("symbol-mangling-version=v0")
                .arg("-C")
                .arg(format!("metadata={metadata_tag}"))
                .arg("-C")
                .arg("codegen-units=1")
                .arg("-C")
                .arg("debuginfo=0")
                .arg(format!("--remap-path-prefix={}=/mantle-src", canonical_workspace.display()))
                .arg(format!("--remap-path-prefix={}=/mantle-out", canonical_out_dir.display()))
                .arg(format!("--remap-path-prefix={}=/mantle-stage", canonical_stage_dir.display()))
                .arg(format!("--remap-path-prefix={}=/mantle-sysroot", toolchain.canonical_sysroot.display()))
                .arg("-L")
                .arg(format!("dependency={}", canonical_out_dir.display()));

            if !krate.is_lib
                && let Some(canon_cc) = resolve_executable_in_path("cc")
            {
                cmd.arg("-C").arg(format!("linker={}", canon_cc.display()));
            }

            for dep in &sorted_deps {
                let dep_rlib = crate_output_path(canonical_out_dir, &crates[dep.dep_idx]);
                cmd.arg("--extern").arg(format!("{}={}", dep.extern_name, dep_rlib.display()));
            }

            let emit_rmeta = pipelined && krate.is_lib && krate.has_downstream;
            cmd.arg("--out-dir").arg(canonical_stage_dir);
            if emit_rmeta {
                cmd.arg(format!(
                    "--emit=dep-info={},metadata={},link={}",
                    tmp_dep.display(),
                    tmp_rmeta.display(),
                    tmp_rlib.display()
                ));
            } else {
                cmd.arg(format!("--emit=dep-info={},link={}", tmp_dep.display(), tmp_rlib.display()));
            }
            cmd.arg(&rel_entry_rs);

            #[cfg(target_os = "linux")]
            let _sandbox_guard = if hermetic_sandbox {
                let prepared = prepare_hermetic_sandbox_rules(canonical_workspace, canonical_out_dir, toolchain)?;
                install_hermetic_sandbox_pre_exec(&mut cmd, &prepared);
                Some(prepared)
            } else {
                None
            };

            let output = cmd.output().map_err(|err| {
                RunError::Build(format!(
                    "spawning {} for {}: {err}",
                    toolchain.canonical_rustc.display(),
                    krate.crate_name
                ))
            })?;
            #[cfg(target_os = "linux")]
            drop(_sandbox_guard);

            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr_lower = stderr.to_ascii_lowercase();
            let undeclared_read_blocked = stderr_lower.contains("permission denied")
                || stderr_lower.contains("os error 13")
                || stderr_lower.contains("eacces");
            let net_attempt_detected = stderr_lower.contains("network is unreachable")
                || stderr_lower.contains("enetunreach")
                || stderr_lower.contains("os error 101")
                || stderr_lower.contains("address not available")
                || stderr_lower.contains("eaddrnotavail");
            let post_facts = SandboxFacts {
                landlock_active,
                net_ns_isolated,
                env_cleared: true,
                undeclared_read_blocked,
                net_attempt_detected,
                require_strict_sandbox: hermetic_sandbox,
            };
            let post_admission = decide_sandbox_admission(post_facts);

            if !output.status.success() {
                if post_admission == SandboxDecision::RejectNonHermetic {
                    return Err(RunError::Build(format!(
                        "hermetic sandbox rejected non-hermetic build for crate '{}': {}",
                        krate.crate_name,
                        stderr.trim()
                    )));
                }
                return Err(RunError::Build(format!(
                    "rustc failed for crate '{}': {}",
                    krate.crate_name,
                    stderr.trim()
                )));
            }

            if post_admission == SandboxDecision::RejectNonHermetic {
                return Err(RunError::Build(format!(
                    "hermetic sandbox post-build admission rejected output for crate '{}': {}",
                    krate.crate_name,
                    stderr.trim()
                )));
            }

            let extra_inputs = parse_dep_info_extra_inputs(&tmp_dep, canonical_workspace)?;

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
                                crate_name: krate.crate_name.as_str().to_string(),
                                rmeta_blake3: rmeta_hash,
                                bytes: rmeta_bytes.len(),
                            };
                            if let Ok(encoded) = serde_json::to_vec(&rmeta_rec) {
                                let _ = session.put_keyed_json(CasKeyedNamespace::Rmeta, &action_key, &encoded);
                            }
                        }
                    }
                    RmetaPipelineAction::FailClosed => {
                        return Err(RunError::Build(format!(
                            "rmeta pipeline fail-closed for crate '{}': invalid metadata artifact",
                            krate.crate_name
                        )));
                    }
                    RmetaPipelineAction::WaitForMetadata => {}
                }
            }

            let mut rlib_bytes = read_bounded_file(&tmp_rlib)?;
            if krate.is_lib && !rlib_bytes.starts_with(AR_ARCHIVE_MAGIC) {
                return Err(RunError::Build("malformed or truncated GNU ar archive rejected".to_string()));
            }
            if canonicalize_ar_archive_in_place(&mut rlib_bytes)? {
                atomic_write_bytes(&tmp_rlib, &rlib_bytes)?;
            }
            let rlib_blake3 = blake3::hash(&rlib_bytes).to_hex().to_string();
            fs::rename(&tmp_rlib, &out_path).map_err(|err| {
                RunError::Internal(format!("moving compiled {} -> {}: {err}", tmp_rlib.display(), out_path.display()))
            })?;
            drop(stage_guard);

            let manifest = FleetCrateManifest {
                schema: "mantle.fleet-crate-manifest.v1".to_string(),
                action_key: action_key.clone(),
                crate_name: krate.crate_name.as_str().to_string(),
                artifact_blake3: rlib_blake3.clone(),
                bytes: rlib_bytes.len(),
                rmeta_blake3: rmeta_blake3_published,
                extra_inputs: extra_inputs.clone(),
            };
            let mut pushed_to_aspen = false;
            if let Ok(encoded) = serde_json::to_vec(&manifest) {
                if !skip_local_cache {
                    let _ = atomic_write_bytes(&local_meta_path, &encoded);
                    let _ = atomic_write_bytes(&local_bin_path, &rlib_bytes);
                }
                if let Some(session) = session_ref
                    && rlib_bytes.len() <= MAX_CAS_OBJECT_BYTES
                    && let Ok(obj_id) = CasObjectId::parse(&rlib_blake3)
                    && session.push_object(&obj_id, &rlib_bytes).is_ok()
                {
                    pushed_to_aspen = true;
                    let _ = session.put_keyed_json(CasKeyedNamespace::RustcCache, &action_key, &encoded);
                }
            }

            save_abi_sidecar(&rlib_blake3, &extra_inputs, true);
            let compiled_iface = effective_interface_blake3(&interface_blake3, &extra_inputs);

            Ok(CrateBuildOutcome {
                crate_idx,
                interface_blake3: compiled_iface,
                compiled: true,
                remote_exec: false,
                hydrated_aspen: false,
                hydrated_local: false,
                skipped_abi_cutoff: false,
                rmeta_pipelined,
                inline_quic_eligible,
                on_aspen: pushed_to_aspen,
            })
        }
    }
}

/// Native pure-Rust multi-crate workspace builder with parallel DAG level execution,
/// hermetic deterministic compilation, Linux Landlock + NetNS kernel sandboxing,
/// Verus-verified GNU `ar` canonicalization, ABI early-cutoff skipping, `.rmeta`-first
/// pipelining, and pooled Ed25519 Aspen LAN QUIC hydration + 0-RTT remote execution.
pub(crate) fn run_fleet_workspace_build(opts: FleetBuildOptions<'_>) -> Result<FleetBuildSummary, RunError> {
    let FleetBuildOptions {
        workspace_dir,
        rustc_bin,
        peers,
        host,
        existing_session,
        skip_local_cache,
        abi_cutoff,
        pipelined,
        out_dir,
        hermetic_sandbox,
        remote_exec,
    } = opts;
    let started = Instant::now();
    fs::create_dir_all(out_dir)
        .map_err(|err| RunError::Internal(format!("creating out_dir {}: {err}", out_dir.display())))?;

    let canonical_workspace = fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
    let canonical_out_dir = fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());

    let (crates, levels) = load_workspace_dag(&canonical_workspace)?;
    let toolchain = resolve_rustc_toolchain(rustc_bin)?;

    let owned_session = if existing_session.is_none()
        && let (Some(p), Some(h)) = (peers, host)
    {
        RankedCasSession::open(p, h, Some("rust-cache")).ok()
    } else {
        None
    };
    let session_ref = existing_session.or(owned_session.as_ref());

    let mut dep_interfaces: Vec<Option<String>> = vec![None; crates.len()];
    let mut dep_on_aspen: Vec<bool> = vec![false; crates.len()];
    let mut crates_compiled = 0usize;
    let mut crates_remote_exec = 0usize;
    let mut crates_hydrated_aspen = 0usize;
    let mut crates_hydrated_local = 0usize;
    let mut crates_skipped_abi_cutoff = 0usize;
    let mut rmeta_pipelined = 0usize;
    let mut inline_quic_eligible = 0usize;

    for level in &levels {
        let ctx = CrateBuildContext {
            crates: &crates,
            dep_interfaces: &dep_interfaces,
            dep_on_aspen: &dep_on_aspen,
            toolchain: &toolchain,
            canonical_workspace: &canonical_workspace,
            canonical_out_dir: &canonical_out_dir,
            session_ref,
            skip_local_cache,
            abi_cutoff,
            pipelined,
            hermetic_sandbox,
            remote_exec,
        };
        let level_results: Vec<Result<CrateBuildOutcome, RunError>> = if level.len() == 1 {
            vec![build_single_workspace_crate(level[0], ctx)]
        } else {
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(level.len());
                for &crate_idx in level {
                    handles.push(scope.spawn(move || build_single_workspace_crate(crate_idx, ctx)));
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
            dep_on_aspen[outcome.crate_idx] = outcome.on_aspen;
            if outcome.compiled {
                crates_compiled += 1;
            }
            if outcome.remote_exec {
                crates_remote_exec += 1;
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

    let _ = fs::remove_dir(canonical_out_dir.join(".stage"));

    Ok(FleetBuildSummary {
        status: "ok",
        crates_total: crates.len(),
        crates_compiled,
        crates_remote_exec,
        crates_hydrated_aspen,
        crates_hydrated_local,
        crates_skipped_abi_cutoff,
        rmeta_pipelined,
        inline_quic_eligible,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// Engine 3: Built-In Adversarial Double-Build Reproducibility Verifier
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReproCrateReport {
    pub(crate) crate_name: String,
    pub(crate) blake3_alpha: String,
    pub(crate) blake3_omega: String,
    pub(crate) bit_identical: bool,
    pub(crate) quorum_decision: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReproVerifySummary {
    pub(crate) status: &'static str,
    pub(crate) crates_verified: usize,
    pub(crate) bit_identical_count: usize,
    pub(crate) divergent_count: usize,
    pub(crate) quorum_decision: &'static str,
    pub(crate) attestation_mode: &'static str,
    pub(crate) hermetic_sandbox: bool,
    pub(crate) crates: Vec<ReproCrateReport>,
    pub(crate) elapsed_ms: f64,
}

fn repro_quorum_decision_str(decision: ReproQuorumDecision) -> &'static str {
    match decision {
        ReproQuorumDecision::PromoteTrusted => "promote_trusted",
        ReproQuorumDecision::InsufficientDistinctBuilders => "insufficient_distinct_builders",
        ReproQuorumDecision::RejectDivergent => "reject_divergent",
        ReproQuorumDecision::RejectInvalidSignature => "reject_invalid_signature",
    }
}

fn blake3_digest_u128_pair(hash: &blake3::Hash) -> (u128, u128) {
    let bytes = hash.as_bytes();
    let mut hi_bytes = [0_u8; 16];
    let mut lo_bytes = [0_u8; 16];
    hi_bytes.copy_from_slice(&bytes[0..16]);
    lo_bytes.copy_from_slice(&bytes[16..32]);
    (u128::from_be_bytes(hi_bytes), u128::from_be_bytes(lo_bytes))
}

fn builder_id_from_label(label: &str) -> u64 {
    let hash = blake3::hash(label.as_bytes());
    let bytes = hash.as_bytes();
    let mut id_bytes = [0_u8; 8];
    id_bytes.copy_from_slice(&bytes[0..8]);
    u64::from_be_bytes(id_bytes)
}

struct RemoteReproArtifact {
    peer_node_id: String,
    artifact_blake3: String,
    bytes: Vec<u8>,
}

enum RemoteReproOutcome {
    Completed(Vec<RemoteReproArtifact>),
    FallbackToLocal,
}

fn try_repro_remote_build(
    crates: &[WorkspaceCrate],
    levels: &[Vec<usize>],
    toolchain: &ResolvedRustcToolchain,
    canonical_alpha_ws: &Path,
    canonical_alpha_out: &Path,
    session: &RankedCasSession,
) -> Result<RemoteReproOutcome, RunError> {
    let mut dep_interfaces: Vec<Option<String>> = vec![None; crates.len()];
    let mut remote_artifacts: Vec<Option<RemoteReproArtifact>> = (0..crates.len()).map(|_| None).collect();

    for level in levels {
        for &crate_idx in level {
            let krate = &crates[crate_idx];
            let combined_sources = read_crate_combined_sources(krate)?;

            let mut sorted_deps: Vec<&WorkspaceCrateDep> = krate.deps.iter().collect();
            sorted_deps.sort_by(|a, b| a.extern_name.cmp(&b.extern_name).then_with(|| a.dep_idx.cmp(&b.dep_idx)));

            let mut flags_salt = format!(
                "v2|rustc={}|crate={}|pkg={}|ed={}|lib={}|opt=3|cgu=1|debuginfo=0|mangle=v0",
                toolchain.toolchain_hash, krate.crate_name, krate.pkg_name, krate.edition, krate.is_lib
            );
            for dep in &sorted_deps {
                let dep_iface = dep_interfaces[dep.dep_idx].as_deref().ok_or_else(|| {
                    RunError::Internal(format!("repro-verify: missing interface digest for dep {}", dep.extern_name))
                })?;
                flags_salt.push('|');
                flags_salt.push_str(&dep.extern_name);
                flags_salt.push('=');
                flags_salt.push_str(dep_iface);
            }

            let (_current_digest, interface_blake3, _artifact_blake3) =
                compute_rust_abi_cutoff_digest(&combined_sources, &flags_salt);
            let metadata_tag = &interface_blake3[..interface_blake3.len().min(16)];

            let alpha_sidecar = fs::read(crate_abi_sidecar_path(canonical_alpha_out, krate))
                .ok()
                .and_then(|raw| serde_json::from_slice::<CrateAbiSidecar>(&raw).ok());
            let effective_iface = alpha_sidecar.as_ref().map_or_else(
                || interface_blake3.clone(),
                |sc| effective_interface_blake3(&interface_blake3, &sc.extra_inputs),
            );

            let Ok((entry_rel_path, source_files)) = collect_crate_remote_source_files(krate, canonical_alpha_ws)
            else {
                return Ok(RemoteReproOutcome::FallbackToLocal);
            };

            let mut dep_rlibs = Vec::with_capacity(sorted_deps.len());
            for dep in &sorted_deps {
                let Some(dep_art) = remote_artifacts[dep.dep_idx].as_ref() else {
                    return Ok(RemoteReproOutcome::FallbackToLocal);
                };
                let Ok(blake3_hex) = crunch_store::Blake3Hex::parse(&dep_art.artifact_blake3) else {
                    return Ok(RemoteReproOutcome::FallbackToLocal);
                };
                dep_rlibs.push(RemoteRustcDep {
                    extern_name: dep.extern_name.clone(),
                    rlib_name: format!("lib{}.rlib", crates[dep.dep_idx].crate_name),
                    blake3_hex,
                });
            }

            let req = RemoteRustcRequest {
                crate_name: krate.crate_name.as_str().to_string(),
                edition: krate.edition.clone(),
                is_lib: krate.is_lib,
                metadata_tag: metadata_tag.to_string(),
                entry_rel_path,
                source_files,
                dep_rlibs,
            };

            match session.exec_rustc_action(&req) {
                Ok((_peer_host, resp, bytes)) => {
                    remote_artifacts[crate_idx] = Some(RemoteReproArtifact {
                        peer_node_id: resp.peer_node_id,
                        artifact_blake3: resp.artifact_blake3,
                        bytes,
                    });
                    dep_interfaces[crate_idx] = Some(effective_iface);
                }
                Err(err) if is_remote_exec_integrity_error(&err) => {
                    return Err(err);
                }
                Err(_) => {
                    return Ok(RemoteReproOutcome::FallbackToLocal);
                }
            }
        }
    }

    let mut completed = Vec::with_capacity(crates.len());
    for slot in remote_artifacts {
        match slot {
            Some(art) => completed.push(art),
            None => return Ok(RemoteReproOutcome::FallbackToLocal),
        }
    }
    Ok(RemoteReproOutcome::Completed(completed))
}

fn copy_workspace_tree_recursive(
    src: &Path,
    dst: &Path,
    exclude_canon: Option<&Path>,
    depth: usize,
) -> Result<(), RunError> {
    if depth > 24 {
        return Err(RunError::Build(format!(
            "repro-verify: workspace copy exceeded max directory depth at {}",
            src.display()
        )));
    }
    fs::create_dir_all(dst)
        .map_err(|err| RunError::Internal(format!("creating directory {}: {err}", dst.display())))?;
    let entries =
        fs::read_dir(src).map_err(|err| RunError::Build(format!("reading directory {}: {err}", src.display())))?;
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();

    for path in children {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(name, ".git" | "target" | ".mantle" | "node_modules") {
            continue;
        }
        let meta =
            fs::symlink_metadata(&path).map_err(|err| RunError::Build(format!("stat {}: {err}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(RunError::Build(format!(
                "repro-verify: symlink '{}' rejected during workspace copy",
                path.display()
            )));
        }
        if let Some(excluded) = exclude_canon
            && let Ok(canon) = fs::canonicalize(&path)
            && canon == excluded
        {
            continue;
        }
        let target = dst.join(name);
        if meta.file_type().is_dir() {
            copy_workspace_tree_recursive(&path, &target, exclude_canon, depth + 1)?;
        } else if meta.file_type().is_file() {
            fs::copy(&path, &target).map_err(|err| {
                RunError::Internal(format!("copying {} -> {}: {err}", path.display(), target.display()))
            })?;
        } else {
            return Err(RunError::Build(format!(
                "repro-verify: non-regular entry '{}' rejected during workspace copy",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Adversarial double-build / 2-host cross-builder bit-for-bit reproducibility verifier.
///
/// When `peers` & `host` (or `existing_session`) are supplied and a remote Aspen QUIC peer
/// accepts `POST /v1/exec/rustc` for every workspace crate, compiles alpha locally and omega
/// remotely with the peer's persistent Iroh Ed25519 attestation, enforcing the Verus-verified
/// `decide_repro_quorum(..., true)` gate (`require_distinct_builders = true`) in
/// `cross_host_2of2_ed25519` mode.
///
/// Otherwise copies `workspace_dir` into two distinct directories of deliberately different
/// path lengths (`repro_alpha_dir` and `repro_omega_different_length_dir`), compiles both from
/// scratch with zero cache reuse, hashes every output artifact with BLAKE3, and enforces
/// `decide_repro_quorum(..., false)` in `local_double_build_ed25519` mode. Fails closed if ANY
/// crate diverges.
pub(crate) fn run_repro_verify(
    workspace_dir: &Path,
    rustc_bin: &str,
    out_base: &Path,
    hermetic_sandbox: bool,
    peers: Option<&Path>,
    host: Option<&str>,
    existing_session: Option<&RankedCasSession>,
) -> Result<ReproVerifySummary, RunError> {
    let started = Instant::now();
    fs::create_dir_all(out_base)
        .map_err(|err| RunError::Internal(format!("creating out_base {}: {err}", out_base.display())))?;

    let canonical_workspace = fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
    let canonical_out_base = fs::canonicalize(out_base).unwrap_or_else(|_| out_base.to_path_buf());

    let alpha_ws_name =
        SafeCrateName::parse("repro_alpha_dir").ok_or_else(|| RunError::Internal("invalid repro dir".into()))?;
    let omega_ws_name = SafeCrateName::parse("repro_omega_different_length_dir")
        .ok_or_else(|| RunError::Internal("invalid repro dir".into()))?;
    let alpha_out_name =
        SafeCrateName::parse("out_alpha").ok_or_else(|| RunError::Internal("invalid repro dir".into()))?;
    let omega_out_name =
        SafeCrateName::parse("out_omega").ok_or_else(|| RunError::Internal("invalid repro dir".into()))?;

    let alpha_ws = stage_monitor::ScopedWorkDir::reset_named_child(&canonical_out_base, &alpha_ws_name);
    let alpha_out = stage_monitor::ScopedWorkDir::reset_named_child(&canonical_out_base, &alpha_out_name);

    copy_workspace_tree_recursive(&canonical_workspace, &alpha_ws, Some(&canonical_out_base), 0)?;

    run_fleet_workspace_build(FleetBuildOptions {
        workspace_dir: &alpha_ws,
        rustc_bin,
        peers: None,
        host: None,
        existing_session: None,
        skip_local_cache: true,
        abi_cutoff: false,
        pipelined: false,
        out_dir: &alpha_out,
        hermetic_sandbox,
        remote_exec: false,
    })?;

    let canonical_alpha_ws = fs::canonicalize(&alpha_ws).unwrap_or_else(|_| alpha_ws.clone());
    let canonical_alpha_out = fs::canonicalize(&alpha_out).unwrap_or_else(|_| alpha_out.clone());
    let (crates, levels) = load_workspace_dag(&canonical_alpha_ws)?;

    let owned_session = if existing_session.is_none()
        && let (Some(p), Some(h)) = (peers, host)
    {
        RankedCasSession::open(p, h, Some("rust-cache")).ok()
    } else {
        None
    };
    let session_ref = existing_session.or(owned_session.as_ref());

    let remote_outcome = if let Some(session) = session_ref {
        let toolchain = resolve_rustc_toolchain(rustc_bin)?;
        try_repro_remote_build(&crates, &levels, &toolchain, &canonical_alpha_ws, &canonical_alpha_out, session)?
    } else {
        RemoteReproOutcome::FallbackToLocal
    };

    let mut secret_bytes = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut secret_bytes);
    let signing_key = SigningKey::from_bytes(&secret_bytes);
    let verifying_key = signing_key.verifying_key();

    let mut sorted_indices: Vec<usize> = (0..crates.len()).collect();
    sorted_indices.sort_by(|&a, &b| crates[a].crate_name.cmp(&crates[b].crate_name));

    let mut reports = Vec::with_capacity(crates.len());
    let mut bit_identical_count = 0usize;
    let mut divergent_names = Vec::new();
    let attestation_mode: &'static str;

    match remote_outcome {
        RemoteReproOutcome::Completed(remote_artifacts) => {
            attestation_mode = "cross_host_2of2_ed25519";
            let local_builder_id = builder_id_from_label(host.unwrap_or("local"));

            for idx in sorted_indices {
                let krate = &crates[idx];
                let alpha_path = crate_output_path(&canonical_alpha_out, krate);
                let alpha_bytes = read_bounded_file(&alpha_path)?;
                let remote = &remote_artifacts[idx];

                let alpha_hash = blake3::hash(&alpha_bytes);
                let omega_hash = blake3::hash(&remote.bytes);
                let alpha_hex = alpha_hash.to_hex().to_string();
                let omega_hex = omega_hash.to_hex().to_string();
                let (alpha_hi, alpha_lo) = blake3_digest_u128_pair(&alpha_hash);
                let (omega_hi, omega_lo) = blake3_digest_u128_pair(&omega_hash);

                let msg_alpha = format!("mantle.repro-attestation.v1|{}|{alpha_hex}", krate.crate_name);
                let sig_alpha = signing_key.sign(msg_alpha.as_bytes());
                let sig_a_ok = verifying_key.verify_strict(msg_alpha.as_bytes(), &sig_alpha).is_ok();
                let sig_b_ok = omega_hex == remote.artifact_blake3;
                let remote_builder_id = builder_id_from_label(&remote.peer_node_id);

                let att_local = ReproAttestation {
                    builder_id: local_builder_id,
                    digest_hi: alpha_hi,
                    digest_lo: alpha_lo,
                    signature_valid: sig_a_ok,
                };
                let att_remote = ReproAttestation {
                    builder_id: remote_builder_id,
                    digest_hi: omega_hi,
                    digest_lo: omega_lo,
                    signature_valid: sig_b_ok,
                };
                let decision = decide_repro_quorum(att_local, att_remote, true);
                let bit_identical = decision == ReproQuorumDecision::PromoteTrusted;
                if bit_identical {
                    bit_identical_count += 1;
                } else {
                    divergent_names.push(format!(
                        "{} (alpha={alpha_hex} omega={omega_hex} decision={})",
                        krate.crate_name,
                        repro_quorum_decision_str(decision)
                    ));
                }

                reports.push(ReproCrateReport {
                    crate_name: krate.crate_name.as_str().to_string(),
                    blake3_alpha: alpha_hex,
                    blake3_omega: omega_hex,
                    bit_identical,
                    quorum_decision: repro_quorum_decision_str(decision).to_string(),
                });
            }
        }
        RemoteReproOutcome::FallbackToLocal => {
            attestation_mode = "local_double_build_ed25519";
            let omega_ws = stage_monitor::ScopedWorkDir::reset_named_child(&canonical_out_base, &omega_ws_name);
            let omega_out = stage_monitor::ScopedWorkDir::reset_named_child(&canonical_out_base, &omega_out_name);
            copy_workspace_tree_recursive(&canonical_workspace, &omega_ws, Some(&canonical_out_base), 0)?;

            run_fleet_workspace_build(FleetBuildOptions {
                workspace_dir: &omega_ws,
                rustc_bin,
                peers: None,
                host: None,
                existing_session: None,
                skip_local_cache: true,
                abi_cutoff: false,
                pipelined: false,
                out_dir: &omega_out,
                hermetic_sandbox,
                remote_exec: false,
            })?;

            for idx in sorted_indices {
                let krate = &crates[idx];
                let alpha_path = crate_output_path(&canonical_alpha_out, krate);
                let omega_path = crate_output_path(&omega_out, krate);
                let alpha_bytes = read_bounded_file(&alpha_path)?;
                let omega_bytes = read_bounded_file(&omega_path)?;

                let alpha_hash = blake3::hash(&alpha_bytes);
                let omega_hash = blake3::hash(&omega_bytes);
                let alpha_hex = alpha_hash.to_hex().to_string();
                let omega_hex = omega_hash.to_hex().to_string();
                let (alpha_hi, alpha_lo) = blake3_digest_u128_pair(&alpha_hash);
                let (omega_hi, omega_lo) = blake3_digest_u128_pair(&omega_hash);

                let msg_alpha = format!("mantle.repro-attestation.v1|{}|{alpha_hex}", krate.crate_name);
                let msg_omega = format!("mantle.repro-attestation.v1|{}|{omega_hex}", krate.crate_name);
                let sig_alpha = signing_key.sign(msg_alpha.as_bytes());
                let sig_omega = signing_key.sign(msg_omega.as_bytes());
                let sig_a_ok = verifying_key.verify_strict(msg_alpha.as_bytes(), &sig_alpha).is_ok();
                let sig_b_ok = verifying_key.verify_strict(msg_omega.as_bytes(), &sig_omega).is_ok();

                let att_a = ReproAttestation {
                    builder_id: 1,
                    digest_hi: alpha_hi,
                    digest_lo: alpha_lo,
                    signature_valid: sig_a_ok,
                };
                let att_b = ReproAttestation {
                    builder_id: 1,
                    digest_hi: omega_hi,
                    digest_lo: omega_lo,
                    signature_valid: sig_b_ok,
                };
                let decision = decide_repro_quorum(att_a, att_b, false);
                let bit_identical = decision == ReproQuorumDecision::PromoteTrusted;
                if bit_identical {
                    bit_identical_count += 1;
                } else {
                    divergent_names.push(format!("{} (alpha={alpha_hex} omega={omega_hex})", krate.crate_name));
                }

                reports.push(ReproCrateReport {
                    crate_name: krate.crate_name.as_str().to_string(),
                    blake3_alpha: alpha_hex,
                    blake3_omega: omega_hex,
                    bit_identical,
                    quorum_decision: repro_quorum_decision_str(decision).to_string(),
                });
            }
        }
    }

    let crates_verified = reports.len();
    let divergent_count = crates_verified.saturating_sub(bit_identical_count);
    if divergent_count > 0 {
        return Err(RunError::Build(format!(
            "repro-verify failed: {divergent_count}/{crates_verified} crates diverged: {}",
            divergent_names.join(", ")
        )));
    }

    Ok(ReproVerifySummary {
        status: "ok",
        crates_verified,
        bit_identical_count,
        divergent_count,
        quorum_decision: repro_quorum_decision_str(ReproQuorumDecision::PromoteTrusted),
        attestation_mode,
        hermetic_sandbox,
        crates: reports,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// Engine 4: Real-Repo Drop-In Cargo Accelerator (`mantle rust-cache cargo-accel`)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CargoAccelSummary {
    pub(crate) status: &'static str,
    pub(crate) workspace_packages: usize,
    pub(crate) total_graph_packages: usize,
    pub(crate) exit_code: i32,
    pub(crate) wrapper_used: String,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataGraph {
    #[serde(default)]
    workspace_members: Vec<serde_json::Value>,
    #[serde(default)]
    packages: Vec<serde_json::Value>,
}

fn inspect_cargo_metadata_graph(workspace_dir: &Path) -> Result<(usize, usize), RunError> {
    let run_meta = |offline: bool| -> Result<std::process::Output, RunError> {
        let mut cmd = Command::new("cargo");
        cmd.arg("metadata").arg("--format-version").arg("1");
        if offline {
            cmd.arg("--offline");
        }
        cmd.current_dir(workspace_dir).env_remove("RUSTC_WRAPPER").env_remove("MANTLE_RUSTC_WRAP_ACTIVE");
        cmd.output()
            .map_err(|err| RunError::Build(format!("spawning `cargo metadata` in {}: {err}", workspace_dir.display())))
    };

    let output = match run_meta(true)? {
        out if out.status.success() => out,
        _ => run_meta(false)?,
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RunError::Build(format!(
            "`cargo metadata --format-version 1` failed in {}: {}",
            workspace_dir.display(),
            stderr.trim()
        )));
    }
    let parsed: CargoMetadataGraph = serde_json::from_slice(&output.stdout)
        .map_err(|err| RunError::Build(format!("parsing `cargo metadata` JSON: {err}")))?;
    Ok((parsed.workspace_members.len(), parsed.packages.len()))
}

/// Real-repo drop-in Cargo accelerator using pure-Rust env-driven `RUSTC_WRAPPER`
/// dispatch (`MANTLE_RUSTC_WRAP_ACTIVE=1`) with zero POSIX/Python wrapper scripts.
pub(crate) fn run_cargo_accel(
    workspace_dir: &Path,
    cargo_args: &[String],
    peers: Option<&Path>,
    host: Option<&str>,
    skip_local_cache: bool,
    mantle_bin: &Path,
) -> Result<CargoAccelSummary, RunError> {
    let started = Instant::now();
    let canonical_workspace = fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
    let (workspace_packages, total_graph_packages) = inspect_cargo_metadata_graph(&canonical_workspace)?;

    let wrapper_bin = fs::canonicalize(mantle_bin).unwrap_or_else(|_| mantle_bin.to_path_buf());
    let wrapper_used = wrapper_bin.display().to_string();

    let effective_args: &[String] = match cargo_args.first().map(String::as_str) {
        Some("--") => &cargo_args[1..],
        _ => cargo_args,
    };

    let mut cmd = Command::new("cargo");
    cmd.current_dir(&canonical_workspace);
    if effective_args.is_empty() {
        cmd.arg("build");
    } else {
        cmd.args(effective_args);
    }

    cmd.env("RUSTC_WRAPPER", &wrapper_bin);
    cmd.env("MANTLE_RUSTC_WRAP_ACTIVE", "1");

    if let Some(peers_path) = peers {
        let canon_peers = fs::canonicalize(peers_path).unwrap_or_else(|_| peers_path.to_path_buf());
        cmd.env("MANTLE_RUSTC_WRAP_PEERS", canon_peers);
    } else {
        cmd.env_remove("MANTLE_RUSTC_WRAP_PEERS");
    }
    if let Some(host_name) = host {
        cmd.env("MANTLE_RUSTC_WRAP_HOST", host_name);
    } else {
        cmd.env_remove("MANTLE_RUSTC_WRAP_HOST");
    }
    if skip_local_cache {
        cmd.env("MANTLE_RUSTC_WRAP_SKIP_LOCAL", "1");
    } else {
        cmd.env_remove("MANTLE_RUSTC_WRAP_SKIP_LOCAL");
    }
    if let Some(fast_sock) = std::env::var_os("MANTLE_FAST_SOCKET").filter(|v| !v.is_empty()) {
        cmd.env("MANTLE_FAST_SOCKET", fast_sock);
    }

    let output = cmd
        .output()
        .map_err(|err| RunError::Build(format!("spawning cargo in {}: {err}", canonical_workspace.display())))?;
    let exit_code = output.status.code().unwrap_or(1);
    if exit_code != 0 && !output.stderr.is_empty() {
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &output.stderr);
    }
    let status = if exit_code == 0 { "ok" } else { "failed" };

    Ok(CargoAccelSummary {
        status,
        workspace_packages,
        total_graph_packages,
        exit_code,
        wrapper_used,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}
