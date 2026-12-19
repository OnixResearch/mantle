#![forbid(unsafe_code)]

//! Accelerated BLAKE3 hashing helpers using AVX-512 SIMD, zero-copy `mmap`,
//! and multi-core `rayon` parallelism.

use std::fs::{self, File};
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Minimum regular-file size (64 KiB) to prefer `mmap`-backed hashing over an
/// in-memory read.
pub const MMAP_THRESHOLD_BYTES: u64 = 64 * 1024;

/// Minimum regular-file size (1 MiB) to fan out `mmap` hashing across the
/// `rayon` thread pool.
pub const RAYON_THRESHOLD_BYTES: u64 = 1024 * 1024;

/// Minimum in-memory slice length (256 KiB) to dispatch to `update_rayon`.
pub const BYTES_RAYON_THRESHOLD_BYTES: usize = 256 * 1024;

const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
const MS_PER_SEC: f64 = 1000.0;

/// Selected execution strategy for hashing a file path with BLAKE3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HashStrategy {
    /// Small regular file read directly into memory and hashed single-threaded.
    StackSmall,
    /// Medium regular file hashed zero-copy via `Hasher::update_mmap`.
    MmapSingle,
    /// Large regular file hashed zero-copy in parallel via `Hasher::update_mmap_rayon`.
    MmapRayon,
    /// Non-regular file or `mmap`-ineligible path hashed via streaming `update_reader`.
    StreamingFallback,
}

/// Comparative throughput report across serial read, single-threaded `mmap`,
/// and multi-core `mmap`+`rayon` BLAKE3 hashing on the same file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blake3BenchReport {
    pub size_bytes: usize,
    pub serial_read_ms: f64,
    pub mmap_single_ms: f64,
    pub mmap_rayon_ms: f64,
    pub serial_mibs: f64,
    pub mmap_single_mibs: f64,
    pub mmap_rayon_mibs: f64,
    pub speedup_rayon_vs_serial: f64,
    pub digests_match: bool,
}

/// Choose the preferred hashing strategy from file metadata.
pub fn select_file_strategy(metadata: &fs::Metadata) -> HashStrategy {
    if !metadata.is_file() {
        return HashStrategy::StreamingFallback;
    }
    let len = metadata.len();
    if len < MMAP_THRESHOLD_BYTES {
        HashStrategy::StackSmall
    } else if len < RAYON_THRESHOLD_BYTES {
        HashStrategy::MmapSingle
    } else {
        HashStrategy::MmapRayon
    }
}

/// Hash a file at `path` and return both the BLAKE3 digest and the actual
/// strategy executed (including fallback to streaming if `mmap` fails on
/// special files).
pub fn fast_hash_file_with_strategy(path: &Path) -> Result<(blake3::Hash, HashStrategy), RunError> {
    let metadata = fs::metadata(path)
        .map_err(|err| RunError::Internal(format!("failed to stat {}: {err}", path.display())))?;

    match select_file_strategy(&metadata) {
        HashStrategy::StackSmall => {
            let bytes = fs::read(path).map_err(|err| {
                RunError::Internal(format!("failed to read {}: {err}", path.display()))
            })?;
            Ok((blake3::hash(&bytes), HashStrategy::StackSmall))
        }
        HashStrategy::MmapSingle => {
            let mut hasher = blake3::Hasher::new();
            if hasher.update_mmap(path).is_ok() {
                Ok((hasher.finalize(), HashStrategy::MmapSingle))
            } else {
                let hash = hash_file_streaming(path)?;
                Ok((hash, HashStrategy::StreamingFallback))
            }
        }
        HashStrategy::MmapRayon => {
            let mut hasher = blake3::Hasher::new();
            if hasher.update_mmap_rayon(path).is_ok() {
                Ok((hasher.finalize(), HashStrategy::MmapRayon))
            } else {
                let hash = hash_file_streaming(path)?;
                Ok((hash, HashStrategy::StreamingFallback))
            }
        }
        HashStrategy::StreamingFallback => {
            let hash = hash_file_streaming(path)?;
            Ok((hash, HashStrategy::StreamingFallback))
        }
    }
}

fn hash_file_streaming(path: &Path) -> Result<blake3::Hash, RunError> {
    let file = File::open(path)
        .map_err(|err| RunError::Internal(format!("failed to open {}: {err}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file).map_err(|err| {
        RunError::Internal(format!("failed to stream-hash {}: {err}", path.display()))
    })?;
    Ok(hasher.finalize())
}

/// Hash a file using size-adaptive BLAKE3 (`fs::read`, `update_mmap`, or
/// `update_mmap_rayon`, with graceful streaming fallback).
pub fn fast_hash_file(path: &Path) -> Result<blake3::Hash, RunError> {
    fast_hash_file_with_strategy(path).map(|(hash, _)| hash)
}

/// Hash a file and format the digest with the canonical `blake3:<hex>` prefix.
pub fn fast_hash_file_tagged(path: &Path) -> Result<String, RunError> {
    let hash = fast_hash_file(path)?;
    Ok(format!("blake3:{}", hash.to_hex()))
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileStatStamp {
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
}

#[cfg(unix)]
fn stat_stamp(meta: &fs::Metadata) -> Option<FileStatStamp> {
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() {
        return None;
    }
    Some(FileStatStamp {
        ino: meta.ino(),
        len: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
    })
}

#[cfg(not(unix))]
fn stat_stamp(_meta: &fs::Metadata) -> Option<FileStatStamp> {
    None
}

/// Stat-validated in-process BLAKE3 cache for build artifacts and source files.
///
/// Reuses the cached BLAKE3 digest when `(ino, len, mtime_sec, mtime_nsec)` is
/// unchanged; any content edit, truncation, or `touch` (`mtime` update) misses
/// the stat stamp and performs a full content BLAKE3 re-hash via [`fast_hash_file`].
pub fn fast_hash_file_stat_cached_tagged(path: &Path) -> Result<String, RunError> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{OnceLock, RwLock};

    const MAX_ENTRIES: usize = 32_768;
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatStamp, String)>>> = OnceLock::new();

    let meta = fs::metadata(path)
        .map_err(|err| RunError::Internal(format!("failed to stat {}: {err}", path.display())))?;
    let Some(stamp) = stat_stamp(&meta) else {
        return fast_hash_file_tagged(path);
    };

    let lock = CACHE.get_or_init(|| RwLock::new(HashMap::with_capacity(1024)));
    if let Ok(guard) = lock.read()
        && let Some((cached_stamp, cached_tag)) = guard.get(path)
        && *cached_stamp == stamp
    {
        return Ok(cached_tag.clone());
    }

    let tag = fast_hash_file_tagged(path)?;
    if let Ok(mut guard) = lock.write() {
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (stamp, tag.clone()));
    }
    Ok(tag)
}

/// Hash an in-memory byte slice, using `rayon` parallelism once the slice
/// reaches `BYTES_RAYON_THRESHOLD_BYTES` (256 KiB).
pub fn fast_hash_bytes(bytes: &[u8]) -> blake3::Hash {
    if bytes.len() >= BYTES_RAYON_THRESHOLD_BYTES {
        let mut hasher = blake3::Hasher::new();
        hasher.update_rayon(bytes);
        hasher.finalize()
    } else {
        blake3::hash(bytes)
    }
}

fn throughput_mibs(size_bytes: usize, repeats: usize, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    let total_mib = (size_bytes as f64 * repeats as f64) / BYTES_PER_MIB;
    total_mib / elapsed_secs
}

/// Benchmark serial `fs::read` + `blake3::hash`, single-threaded `update_mmap`,
/// and multi-core `update_mmap_rayon` against the same file, verifying that all
/// modes produce identical BLAKE3 digests.
pub fn benchmark_blake3_file_modes(
    path: &Path,
    repeats: usize,
) -> Result<Blake3BenchReport, RunError> {
    if repeats == 0 {
        return Err(RunError::Internal(
            "benchmark_blake3_file_modes requires repeats >= 1".to_string(),
        ));
    }

    let metadata = fs::metadata(path)
        .map_err(|err| RunError::Internal(format!("failed to stat {}: {err}", path.display())))?;
    let size_bytes = usize::try_from(metadata.len()).map_err(|err| {
        RunError::Internal(format!(
            "file {} length {} exceeds usize: {err}",
            path.display(),
            metadata.len()
        ))
    })?;

    let mut expected_digest: Option<blake3::Hash> = None;
    let mut digests_match = true;

    let serial_start = Instant::now();
    for _ in 0..repeats {
        let bytes = fs::read(path).map_err(|err| {
            RunError::Internal(format!("serial read failed for {}: {err}", path.display()))
        })?;
        let digest = blake3::hash(&bytes);
        match expected_digest {
            Some(ref first) if first != &digest => digests_match = false,
            None => expected_digest = Some(digest),
            _ => {}
        }
    }
    let serial_secs = serial_start.elapsed().as_secs_f64();

    let mmap_single_start = Instant::now();
    for _ in 0..repeats {
        let mut hasher = blake3::Hasher::new();
        hasher.update_mmap(path).map_err(|err| {
            RunError::Internal(format!(
                "update_mmap failed for {}: {err}",
                path.display()
            ))
        })?;
        let digest = hasher.finalize();
        if expected_digest.as_ref() != Some(&digest) {
            digests_match = false;
        }
    }
    let mmap_single_secs = mmap_single_start.elapsed().as_secs_f64();

    let mmap_rayon_start = Instant::now();
    for _ in 0..repeats {
        let mut hasher = blake3::Hasher::new();
        hasher.update_mmap_rayon(path).map_err(|err| {
            RunError::Internal(format!(
                "update_mmap_rayon failed for {}: {err}",
                path.display()
            ))
        })?;
        let digest = hasher.finalize();
        if expected_digest.as_ref() != Some(&digest) {
            digests_match = false;
        }
    }
    let mmap_rayon_secs = mmap_rayon_start.elapsed().as_secs_f64();

    let repeats_f64 = repeats as f64;
    let serial_read_ms = (serial_secs * MS_PER_SEC) / repeats_f64;
    let mmap_single_ms = (mmap_single_secs * MS_PER_SEC) / repeats_f64;
    let mmap_rayon_ms = (mmap_rayon_secs * MS_PER_SEC) / repeats_f64;

    let serial_mibs = throughput_mibs(size_bytes, repeats, serial_secs);
    let mmap_single_mibs = throughput_mibs(size_bytes, repeats, mmap_single_secs);
    let mmap_rayon_mibs = throughput_mibs(size_bytes, repeats, mmap_rayon_secs);

    let speedup_rayon_vs_serial = if mmap_rayon_ms > 0.0 {
        serial_read_ms / mmap_rayon_ms
    } else {
        0.0
    };

    Ok(Blake3BenchReport {
        size_bytes,
        serial_read_ms,
        mmap_single_ms,
        mmap_rayon_ms,
        serial_mibs,
        mmap_single_mibs,
        mmap_rayon_mibs,
        speedup_rayon_vs_serial,
        digests_match,
    })
}

struct PoisonedOnceBaoPeer {
    inner: mantle_iroh_mesh::CasBaoPeer,
    poison_chunk_start: u64,
}

impl mantle_iroh_mesh::BaoRangePeer for PoisonedOnceBaoPeer {
    fn peer_id(&self) -> &str {
        self.inner.peer_id()
    }

    fn fetch_encoded_range(
        &self,
        root_hex: &str,
        chunk_start: u64,
        chunk_len: u64,
    ) -> Result<Vec<u8>, String> {
        let mut encoded = self.inner.fetch_encoded_range(root_hex, chunk_start, chunk_len)?;
        if chunk_start <= self.poison_chunk_start
            && self.poison_chunk_start < chunk_start.saturating_add(chunk_len)
            && !encoded.is_empty()
        {
            let mid = encoded.len() / 2;
            encoded[mid] ^= 0xFF;
        }
        Ok(encoded)
    }
}

fn fill_patterned_file(path: &Path, size_bytes: usize, seed: u8) -> Result<(), RunError> {
    use std::io::Write;
    let mut tile = vec![0u8; 64 * 1024];
    for (idx, b) in tile.iter_mut().enumerate() {
        *b = ((idx.wrapping_mul(131).wrapping_add(17)) as u8) ^ seed ^ ((idx >> 8) as u8);
    }
    let mut file = File::create(path)
        .map_err(|err| RunError::Internal(format!("create {}: {err}", path.display())))?;
    let mut remaining = size_bytes;
    let mut chunk_idx = 0u64;
    while remaining > 0 {
        let n = remaining.min(tile.len());
        // Vary first 8 bytes per 64 KiB block so chunks have distinct digests.
        let tag = chunk_idx.to_le_bytes();
        let copy_tag = n.min(8);
        tile[..copy_tag].copy_from_slice(&tag[..copy_tag]);
        file.write_all(&tile[..n])
            .map_err(|err| RunError::Internal(format!("write {}: {err}", path.display())))?;
        remaining -= n;
        chunk_idx += 1;
    }
    file.flush()
        .map_err(|err| RunError::Internal(format!("flush {}: {err}", path.display())))?;
    Ok(())
}

/// Runs the live end-to-end BLAKE3 100x benchmark suite across all 7 subsystems
/// and returns a structured JSON report consumed by `blake3_100x_gauntlet.py --gate`.
pub fn run_all_blake3_benchmarks(
    size_mb: usize,
    repeats: usize,
) -> Result<serde_json::Value, RunError> {
    let size_mb = size_mb.max(1);
    let repeats = repeats.max(1);
    let tmp = tempfile::tempdir()
        .map_err(|err| RunError::Internal(format!("create temp dir: {err}")))?;
    let root = tmp.path();

    // 1. Parallel mmap + Rayon file hashing benchmark (Upgrade #1)
    let bench_file = root.join("bench_payload.bin");
    fill_patterned_file(&bench_file, size_mb * 1024 * 1024, 0x3A)?;
    let file_hash = benchmark_blake3_file_modes(&bench_file, repeats)?;

    // 2. Persistent Bao outboard CAS + random page verify + 3-peer poisoned failover (Upgrade #2)
    let bao_blob = root.join("bao_4mib.bin");
    let bao_size = 4 * 1024 * 1024usize;
    fill_patterned_file(&bao_blob, bao_size, 0x5C)?;
    let bao_store = mantle_iroh_mesh::BaoCasStore::new(root.join("bao_cas"));
    let cold_ingest = bao_store
        .ingest_file(&bao_blob)
        .map_err(|err| RunError::Internal(format!("bao ingest: {err}")))?;
    let warm_t0 = Instant::now();
    let _opened = bao_store
        .open_outboard(&cold_ingest.root_blake3_hex)
        .map_err(|err| RunError::Internal(format!("bao open: {err}")))?;
    let warm_open_us = warm_t0.elapsed().as_micros().max(1) as u64;
    let range_slice = bao_store
        .verify_byte_range(&cold_ingest.root_blake3_hex, 2 * 1024 * 1024, 4096)
        .map_err(|err| RunError::Internal(format!("bao verify_byte_range: {err}")))?;
    let peers: Vec<std::sync::Arc<dyn mantle_iroh_mesh::BaoRangePeer>> = vec![
        std::sync::Arc::new(PoisonedOnceBaoPeer {
            inner: mantle_iroh_mesh::CasBaoPeer::new("peer-poisoned", bao_store.clone()),
            poison_chunk_start: 0,
        }),
        std::sync::Arc::new(mantle_iroh_mesh::CasBaoPeer::new("peer-healthy-a", bao_store.clone())),
        std::sync::Arc::new(mantle_iroh_mesh::CasBaoPeer::new("peer-healthy-b", bao_store.clone())),
    ];
    let pull_plan = mantle_iroh_mesh::StripedPullPlan::new(
        &cold_ingest.root_blake3_hex,
        cold_ingest.blob_bytes,
    );
    let pull_dest = root.join("bao_striped_out.bin");
    let pull_report = mantle_iroh_mesh::striped_pull_verified(&pull_plan, &peers, &pull_dest)
        .map_err(|err| RunError::Internal(format!("bao striped_pull_verified: {err}")))?;
    let speedup_warm_vs_cold = (cold_ingest.elapsed_us.max(1) as f64) / (warm_open_us as f64);

    // 3. Interactive BLAKE3 Merkle-subtree sync (Upgrade #3): 16 MiB blob with 16 KiB edit
    let sync_size = 16 * 1024 * 1024usize;
    let basis_path = root.join("sync_basis.bin");
    let remote_path = root.join("sync_remote.bin");
    let synced_path = root.join("sync_out.bin");
    fill_patterned_file(&basis_path, sync_size, 0x71)?;
    fs::copy(&basis_path, &remote_path)
        .map_err(|err| RunError::Internal(format!("copy sync basis: {err}")))?;
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(&remote_path)
            .map_err(|err| RunError::Internal(format!("open sync remote: {err}")))?;
        f.seek(SeekFrom::Start(8 * 1024 * 1024))
            .map_err(|err| RunError::Internal(format!("seek sync remote: {err}")))?;
        f.write_all(&vec![0xABu8; 16 * 1024])
            .map_err(|err| RunError::Internal(format!("patch sync remote: {err}")))?;
    }
    let sync_stats = crate::blake3_merkle_sync::sync_files_via_merkle_diff(
        &basis_path,
        &remote_path,
        &synced_path,
    )?;
    let sync_verified = fast_hash_file(&remote_path)? == fast_hash_file(&synced_path)?;

    // 4. Incremental BLAKE3 Merkle-directory tree cache (Upgrade #4): 1,000 files / 50 dirs
    let dir_root = root.join("merkle_ws");
    let mut edited_file = dir_root.clone();
    for d in 0..50usize {
        let sub = dir_root.join(format!("pkg_{d:02}/src"));
        fs::create_dir_all(&sub)
            .map_err(|err| RunError::Internal(format!("mkdir {}: {err}", sub.display())))?;
        for f_idx in 0..20usize {
            let p = sub.join(format!("mod_{f_idx:02}.rs"));
            let content = format!("pub fn fn_{d}_{f_idx}() -> u64 {{ {} }}\n", d * 100 + f_idx);
            fs::write(&p, content)
                .map_err(|err| RunError::Internal(format!("write {}: {err}", p.display())))?;
            if d == 25 && f_idx == 10 {
                edited_file = p;
            }
        }
    }
    let (mut dir_cache, cold_dir_stats) = crate::blake3_merkle_dir::MerkleDirCache::build(&dir_root)?;
    let mut inc_samples_us = Vec::with_capacity(repeats);
    let mut last_inc_stats = None;
    for iter in 0..repeats {
        fs::write(
            &edited_file,
            format!("pub fn fn_25_10() -> u64 {{ {} }}\n", 999_990 + iter),
        )
        .map_err(|err| RunError::Internal(format!("edit {}: {err}", edited_file.display())))?;
        let stats = dir_cache.invalidate_paths(std::slice::from_ref(&edited_file))?;
        inc_samples_us.push(stats.elapsed_us);
        last_inc_stats = Some(stats);
    }
    inc_samples_us.sort_unstable();
    let inc_median_us = inc_samples_us[inc_samples_us.len() / 2];
    let inc_dir_stats = last_inc_stats
        .ok_or_else(|| RunError::Internal("missing incremental merkle_dir sample".to_string()))?;
    let (cold_verify_cache, _) = crate::blake3_merkle_dir::MerkleDirCache::build(&dir_root)?;
    let dir_digests_match = inc_dir_stats.root_digest == cold_verify_cache.root_digest();
    let speedup_inc_vs_cold =
        (cold_dir_stats.elapsed_us.max(1) as f64) / (inc_median_us.max(1) as f64);

    // 5. SHA-256 eviction & boundary translation index (Upgrade #5)
    let sha_bench = crate::blake3_sha256_bridge::benchmark_blake3_vs_sha256(16 * 1024 * 1024);
    let mut bridge = crate::blake3_sha256_bridge::DigestTranslationIndex::load_or_new(
        root.join("digest_bridge.json"),
    )?;
    let bao_b3 = *fast_hash_file(&bao_blob)?.as_bytes();
    let _cold_dual = bridge.get_or_compute_sha256(&bao_b3, &bao_blob)?;
    let hit_t0 = Instant::now();
    let _warm_dual = bridge.get_or_compute_sha256(&bao_b3, &bao_blob)?;
    let warm_hit_us = hit_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let bridge_stats = bridge.stats();

    // 6. Zero-alloc [u8; 32] Digest32 + KeyedMac primitives (Upgrade #6)
    let prim_report = crate::blake3_primitives::benchmark_primitives();

    // 7. 16 KiB BLAKE3 chunk-granularity CAS dedup + fail-closed tamper rejection (Upgrade #7)
    let chunk_store = crate::blake3_chunk_cas::ChunkedCasStore::new(root.join("chunk_cas"));
    let rev_size = 4 * 1024 * 1024usize;
    let rev_path = root.join("rev_bin.bin");
    fill_patterned_file(&rev_path, rev_size, 0x93)?;
    let mut last_root_hex = String::new();
    for rev in 0..10usize {
        if rev > 0 {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&rev_path)
                .map_err(|err| RunError::Internal(format!("open rev_path: {err}")))?;
            let off = (rev as u64) * 64 * 1024;
            f.seek(SeekFrom::Start(off))
                .map_err(|err| RunError::Internal(format!("seek rev_path: {err}")))?;
            f.write_all(&vec![(rev as u8).wrapping_mul(37); 16 * 1024])
                .map_err(|err| RunError::Internal(format!("patch rev_path: {err}")))?;
        }
        let put_rep = chunk_store.put_file(&rev_path)?;
        last_root_hex = put_rep.root_blake3;
    }
    let cas_stats = chunk_store.stats()?;
    // Tamper 1 chunk and verify fail-closed rejection
    let recipe = chunk_store.read_recipe(&last_root_hex)?;
    let first_chunk = chunk_store.chunk_path(&recipe.chunk_hashes[0])?;
    let mut chunk_bytes = fs::read(&first_chunk)
        .map_err(|err| RunError::Internal(format!("read chunk: {err}")))?;
    if !chunk_bytes.is_empty() {
        chunk_bytes[0] ^= 0xFF;
    }
    fs::write(&first_chunk, &chunk_bytes)
        .map_err(|err| RunError::Internal(format!("tamper chunk: {err}")))?;
    let tamper_rejected = chunk_store
        .get_file(&last_root_hex, &root.join("tampered_restore.bin"))
        .is_err();

    Ok(serde_json::json!({
        "file_hash": file_hash,
        "bao_outboard": {
            "blob_bytes": cold_ingest.blob_bytes,
            "outboard_bytes": cold_ingest.outboard_bytes,
            "overhead_pct": cold_ingest.overhead_pct,
            "cold_ingest_us": cold_ingest.elapsed_us,
            "warm_open_us": warm_open_us,
            "range_verify_us": range_slice.elapsed_us,
            "poisoned_chunks_rejected": pull_report.poisoned_chunks_rejected,
            "failover_recoveries": pull_report.failover_recoveries,
            "speedup_warm_vs_cold": speedup_warm_vs_cold,
        },
        "merkle_sync": {
            "total_bytes": sync_stats.total_bytes,
            "total_wire_bytes": sync_stats.total_wire_bytes,
            "wire_reduction_ratio": sync_stats.wire_reduction_ratio,
            "rounds": sync_stats.rounds,
            "diff_us": sync_stats.diff_us,
            "verified": sync_verified,
        },
        "merkle_dir": {
            "total_files": inc_dir_stats.total_files,
            "cold_build_us": cold_dir_stats.elapsed_us,
            "incremental_1file_us": inc_median_us,
            "files_rehashed": inc_dir_stats.files_rehashed,
            "speedup_inc_vs_cold": speedup_inc_vs_cold,
            "digests_match": dir_digests_match,
        },
        "sha256_bridge": {
            "size_bytes": sha_bench.size_bytes,
            "blake3_mibs": sha_bench.blake3_mibs,
            "sha256_mibs": sha_bench.sha256_mibs,
            "blake3_vs_sha256_speedup": sha_bench.blake3_vs_sha256_speedup,
            "warm_hit_us": warm_hit_us,
            "cache_hits": bridge_stats.cache_hits,
        },
        "primitives": {
            "digest32_bytes": prim_report.digest32_bytes,
            "string_key_approx_bytes": prim_report.string_key_approx_bytes,
            "memory_ratio": prim_report.memory_ratio,
            "keyed_mac_mibs": prim_report.keyed_mac_mibs,
        },
        "chunk_cas": {
            "revisions": 10,
            "revision_bytes": rev_size,
            "logical_bytes": cas_stats.logical_bytes,
            "physical_chunk_bytes": cas_stats.physical_chunk_bytes,
            "dedup_ratio": cas_stats.dedup_ratio,
            "tamper_rejected": tamper_rejected,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deterministic_bytes(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for i in 0..len {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407 ^ (i as u64));
            out.push((state >> 56) as u8);
        }
        out
    }

    #[test]
    fn fast_hash_file_matches_reference_across_thresholds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cases: &[(&str, usize, HashStrategy)] = &[
            ("empty.bin", 0, HashStrategy::StackSmall),
            ("one_byte.bin", 1, HashStrategy::StackSmall),
            ("four_kib.bin", 4 * 1024, HashStrategy::StackSmall),
            ("sixty_four_kib.bin", 64 * 1024, HashStrategy::MmapSingle),
            ("one_mib.bin", 1024 * 1024, HashStrategy::MmapRayon),
            ("four_mib.bin", 4 * 1024 * 1024, HashStrategy::MmapRayon),
        ];

        for &(name, size, expected_strategy) in cases {
            let data = deterministic_bytes(size);
            let path = dir.path().join(name);
            fs::write(&path, &data).expect("write test fixture");

            let expected = blake3::hash(&data);
            let (actual, strategy) =
                fast_hash_file_with_strategy(&path).expect("fast_hash_file_with_strategy");
            assert_eq!(strategy, expected_strategy, "strategy mismatch for {name}");
            assert_eq!(actual, expected, "digest mismatch for {name}");

            let direct = fast_hash_file(&path).expect("fast_hash_file");
            assert_eq!(direct, expected, "fast_hash_file mismatch for {name}");

            let tagged = fast_hash_file_tagged(&path).expect("fast_hash_file_tagged");
            assert_eq!(
                tagged,
                format!("blake3:{}", expected.to_hex()),
                "tagged digest mismatch for {name}"
            );
        }
    }

    #[test]
    fn fast_hash_bytes_matches_reference_small_and_large() {
        let sizes = [
            0usize,
            1,
            4 * 1024,
            BYTES_RAYON_THRESHOLD_BYTES - 1,
            BYTES_RAYON_THRESHOLD_BYTES,
            2 * 1024 * 1024,
        ];
        for size in sizes {
            let buf = deterministic_bytes(size);
            let expected = blake3::hash(&buf);
            let actual = fast_hash_bytes(&buf);
            assert_eq!(actual, expected, "fast_hash_bytes mismatch for size {size}");
        }
    }

    #[test]
    fn benchmark_blake3_file_modes_verifies_digests_on_16_mib() {
        let dir = tempfile::tempdir().expect("tempdir");
        let size = 16 * 1024 * 1024;
        let data = deterministic_bytes(size);
        let path = dir.path().join("bench_16mib.bin");
        fs::write(&path, &data).expect("write 16 MiB fixture");

        let report = benchmark_blake3_file_modes(&path, 2).expect("benchmark succeeds");
        assert_eq!(report.size_bytes, size);
        assert!(report.digests_match, "all three modes must match digests");
        assert!(report.serial_read_ms > 0.0);
        assert!(report.mmap_single_ms > 0.0);
        assert!(report.mmap_rayon_ms > 0.0);
        assert!(report.serial_mibs > 0.0);
        assert!(report.mmap_single_mibs > 0.0);
        assert!(report.mmap_rayon_mibs > 0.0);
        assert!(report.speedup_rayon_vs_serial > 0.0);
    }

    #[test]
    fn benchmark_rejects_zero_repeats_and_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does_not_exist.bin");
        assert!(fast_hash_file(&missing).is_err());
        assert!(benchmark_blake3_file_modes(&missing, 0).is_err());
        assert!(benchmark_blake3_file_modes(&missing, 1).is_err());
    }
}
