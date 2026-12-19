//! Persistent `.bao` outboard sidecars in local CAS, sub-millisecond random-access
//! range verification, and multi-peer striped Bao-verified parallel pulls.
//!
//! Layout under [`BaoCasStore`] root:
//! - `blobs/<blake3-hex>`: immutable content-addressed raw blob bytes.
//! - `outboards/<blake3-hex>.bao`: persistent pre-order `bao-tree` outboard sidecars
//!   (16 KiB chunk groups, [`BAO_CHUNK_LOG`] = 4, ~0.4% overhead) with an 8-byte
//!   little-endian blob-size suffix for blobs `>= 64 KiB`.
//! - `meta/stat-cache/<path-hash>.json`: lightweight source-path stat fingerprint cache
//!   enabling O(1) instant reuse when re-ingesting unchanged files whose blob and `.bao`
//!   sidecar already exist.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bao_tree::io::BaoContentItem;
use bao_tree::io::outboard::{EmptyOutboard, PreOrderMemOutboard, PreOrderOutboard};
use bao_tree::io::sync::{
    DecodeResponseIter, ReadAt, WriteAt, encode_ranges_validated, outboard,
};
use bao_tree::{BaoTree, BlockSize, ChunkNum, ChunkRanges};
use serde::{Deserialize, Serialize};

use crate::{is_canonical_blake3_hex, parse_blake3_hex};

/// Log2 of the Bao chunk-group size in 1 KiB BLAKE3 chunks (`2^4 = 16` chunks = 16 KiB).
///
/// Matches `iroh-blobs` (`IROH_BLOCK_SIZE`) and yields ~0.4% `.bao` outboard overhead
/// (64 bytes per internal Merkle node per 16 KiB chunk group).
pub const BAO_CHUNK_LOG: u8 = 4;

/// `bao-tree` [`BlockSize`] corresponding to [`BAO_CHUNK_LOG`] (16 KiB chunk groups).
pub const BAO_BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(BAO_CHUNK_LOG);

/// Number of 1 KiB BLAKE3 chunks in one Bao chunk group (`16`).
pub const BAO_CHUNKS_PER_GROUP: u64 = 1u64 << BAO_CHUNK_LOG;

/// Size of one Bao chunk group in bytes (`16_384` bytes = 16 KiB).
pub const BAO_GROUP_BYTES: u64 = 1024u64 << BAO_CHUNK_LOG;

/// Minimum blob size in bytes for persisting an on-disk `.bao` outboard sidecar (`64 KiB`).
///
/// Smaller blobs (`< 64 KiB`) are verified directly in memory without persisting a sidecar.
pub const BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES: u64 = 64 * 1024;

/// Trailing little-endian `u64` size suffix appended to persisted `.bao` sidecars.
const BAO_SIZE_SUFFIX_BYTES: u64 = 8;

/// Upper bound on in-memory outboard buffering during single-pass ingest (`4 MiB`,
/// covering blobs up to ~1 GiB in one contiguous write before streaming via `WriteAt`).
const MAX_IN_MEMORY_OUTBOARD_BYTES: u64 = 4 * 1024 * 1024;

/// Default number of 16 KiB chunk groups fetched per striped range request (`8` = 128 KiB).
const DEFAULT_CHUNK_GROUPS_PER_STRIPE: u64 = 8;

/// Default maximum concurrency for striped peer pulls.
const DEFAULT_STRIPED_PULL_CONCURRENCY: usize = 4;

/// Process-local monotonic counter for collision-free atomic temp file names.
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Receipt returned by [`BaoCasStore::ingest_file`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaoIngestReceipt {
    /// Canonical lowercase 64-hex BLAKE3 root digest of the blob.
    pub root_blake3_hex: String,
    /// Total blob size in bytes.
    pub blob_bytes: u64,
    /// Persisted `.bao` outboard sidecar size in bytes (`0` for blobs `< 64 KiB`).
    pub outboard_bytes: u64,
    /// Outboard storage overhead as a percentage of `blob_bytes` (`0.0` for empty or `< 64 KiB`).
    pub overhead_pct: f64,
    /// `true` if the blob (and `.bao` sidecar when applicable) already existed and was reused.
    pub reused_existing: bool,
    /// Wall-clock duration of the ingest call in microseconds.
    pub elapsed_us: u64,
}

/// Cryptographically Bao-verified byte slice returned by [`BaoCasStore::verify_byte_range`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VerifiedRangeSlice {
    /// Exact verified bytes for `[offset, min(offset + len, blob_bytes))`.
    pub bytes: Vec<u8>,
    /// Exact number of Merkle proof bytes read from the `.bao` outboard sidecar.
    pub proof_bytes_read: u64,
    /// Total blob size in bytes.
    pub blob_bytes: u64,
    /// Wall-clock verification duration in microseconds.
    pub elapsed_us: u64,
}

/// Peer transport abstraction for multi-peer Bao-verified striped downloads.
pub trait BaoRangePeer: Send + Sync {
    /// Stable human-readable or cryptographic identifier for this peer.
    fn peer_id(&self) -> &str;

    /// Fetch a Bao-encoded range covering 1 KiB BLAKE3 chunks
    /// `[chunk_start .. chunk_start + chunk_len)` for `root_hex`.
    fn fetch_encoded_range(
        &self,
        root_hex: &str,
        chunk_start: u64,
        chunk_len: u64,
    ) -> Result<Vec<u8>, String>;
}

/// Execution plan for [`striped_pull_verified`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StripedPullPlan {
    /// Canonical lowercase 64-hex BLAKE3 root digest of the target blob.
    pub root_blake3_hex: String,
    /// Total expected blob size in bytes.
    pub total_bytes: u64,
    /// Number of 16 KiB chunk groups requested per stripe (`>= 1`).
    pub chunk_groups_per_stripe: u64,
    /// Maximum number of concurrent worker threads pulling stripes (`>= 1`).
    pub max_concurrency: usize,
}

impl StripedPullPlan {
    /// Construct a default striped pull plan for `root_blake3_hex` and `total_bytes`.
    #[must_use]
    pub fn new(root_blake3_hex: impl Into<String>, total_bytes: u64) -> Self {
        Self {
            root_blake3_hex: root_blake3_hex.into(),
            total_bytes,
            chunk_groups_per_stripe: DEFAULT_CHUNK_GROUPS_PER_STRIPE,
            max_concurrency: DEFAULT_STRIPED_PULL_CONCURRENCY,
        }
    }

    /// Override the number of 16 KiB chunk groups fetched per stripe.
    #[must_use]
    pub fn with_chunk_groups_per_stripe(mut self, chunk_groups_per_stripe: u64) -> Self {
        self.chunk_groups_per_stripe = chunk_groups_per_stripe;
        self
    }

    /// Override the maximum concurrent worker count.
    #[must_use]
    pub fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency;
        self
    }
}

/// Outcome summary returned by [`striped_pull_verified`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StripedPullReport {
    /// Total verified bytes written atomically to the destination file.
    pub total_bytes: u64,
    /// Total number of Bao leaf chunk groups (16 KiB leaves) cryptographically verified.
    pub chunks_verified: u64,
    /// Sorted list of peer IDs that delivered at least one verified stripe.
    pub peers_used: Vec<String>,
    /// Number of poisoned/corrupt peer responses rejected on verification failure.
    pub poisoned_chunks_rejected: u64,
    /// Number of stripes recovered by failing over to a healthy peer.
    pub failover_recoveries: u64,
    /// Total wall-clock duration of the striped pull in microseconds.
    pub elapsed_us: u64,
}

/// Local content-addressed blob store with persistent `.bao` pre-order outboard sidecars.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaoCasStore {
    root: PathBuf,
}

/// O(1)-opened handle to a CAS blob and its optional persistent `.bao` outboard sidecar.
#[derive(Debug)]
pub struct OpenedBaoOutboard {
    root: blake3::Hash,
    root_hex: String,
    tree: BaoTree,
    blob_bytes: u64,
    outboard_bytes: u64,
    blob_file: File,
    outboard_file: Option<File>,
}

/// [`BaoRangePeer`] adapter backed directly by a local [`BaoCasStore`].
#[derive(Clone, Debug)]
pub struct CasBaoPeer {
    peer_id: String,
    store: BaoCasStore,
}

impl CasBaoPeer {
    /// Create a new CAS-backed [`BaoRangePeer`] with the given `peer_id`.
    #[must_use]
    pub fn new(peer_id: impl Into<String>, store: BaoCasStore) -> Self {
        Self {
            peer_id: peer_id.into(),
            store,
        }
    }
}

impl BaoRangePeer for CasBaoPeer {
    fn peer_id(&self) -> &str {
        &self.peer_id
    }

    fn fetch_encoded_range(
        &self,
        root_hex: &str,
        chunk_start: u64,
        chunk_len: u64,
    ) -> Result<Vec<u8>, String> {
        self.store.encode_chunk_range(root_hex, chunk_start, chunk_len)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SourceStatCacheEntry {
    canonical_path: String,
    blob_bytes: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    ctime_secs: i64,
    ctime_nanos: u32,
    ino: u64,
    dev: u64,
    root_blake3_hex: String,
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Reader adapter that tees every byte read into a writer in a single pass.
struct TeeReader<R, W> {
    reader: R,
    writer: W,
    bytes_copied: u64,
}

impl<R: Read, W: Write> TeeReader<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            bytes_copied: 0,
        }
    }
}

impl<R: Read, W: Write> Read for TeeReader<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(buf)?;
        if n > 0 {
            self.writer.write_all(&buf[..n])?;
            self.bytes_copied = self.bytes_copied.saturating_add(n as u64);
        }
        Ok(n)
    }
}

/// Positioned-I/O reader wrapper counting exact bytes read via [`ReadAt`].
struct CountingReadAt<R> {
    inner: R,
    bytes_read: AtomicU64,
}

impl<R> CountingReadAt<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            bytes_read: AtomicU64::new(0),
        }
    }

    fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }
}

impl<R: ReadAt> ReadAt for CountingReadAt<R> {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(pos, buf)?;
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl BaoCasStore {
    /// Construct a [`BaoCasStore`] rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Return the store root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the `blobs/` directory path.
    #[must_use]
    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    /// Return the `outboards/` directory path.
    #[must_use]
    pub fn outboards_dir(&self) -> PathBuf {
        self.root.join("outboards")
    }

    /// Return the `meta/` directory path.
    #[must_use]
    pub fn meta_dir(&self) -> PathBuf {
        self.root.join("meta")
    }

    /// Return the canonical `blobs/<hex>` path after validating `root_hex`.
    pub fn blob_path(&self, root_hex: &str) -> Result<PathBuf, String> {
        validate_root_hex(root_hex)?;
        Ok(self.blobs_dir().join(root_hex))
    }

    /// Return the canonical `outboards/<hex>.bao` path after validating `root_hex`.
    pub fn outboard_path(&self, root_hex: &str) -> Result<PathBuf, String> {
        validate_root_hex(root_hex)?;
        Ok(self.outboards_dir().join(format!("{root_hex}.bao")))
    }

    /// Ingest `src` into the CAS, computing BOTH its BLAKE3 root digest AND its
    /// `bao-tree` pre-order outboard in a **single streaming pass**.
    ///
    /// - Blobs `>= 64 KiB` persist `outboards/<hex>.bao` atomically via temp file + rename.
    /// - Blobs `< 64 KiB` store only `blobs/<hex>` and verify cleanly in memory.
    /// - Re-ingesting an unchanged source file whose blob + `.bao` already exist returns in
    ///   O(1) without re-hashing the blob (`reused_existing: true`).
    pub fn ingest_file(&self, src: &Path) -> Result<BaoIngestReceipt, String> {
        let start = Instant::now();
        self.ensure_dirs()?;

        let meta = fs::metadata(src)
            .map_err(|err| format!("failed to stat source file {}: {err}", src.display()))?;
        if !meta.is_file() {
            return Err(format!("source path is not a regular file: {}", src.display()));
        }
        let blob_bytes = meta.len();

        // O(1) fast path 1: source is already a canonical CAS blob in `blobs/<hex>`.
        if let Some(receipt) = self.try_reuse_cas_blob_path(src, blob_bytes, start)? {
            return Ok(receipt);
        }

        // O(1) fast path 2: unchanged source file matching our stat fingerprint cache
        // whose CAS blob + `.bao` sidecar are present and structurally valid.
        let canonical_src = fs::canonicalize(src).ok();
        let fingerprint = canonical_src
            .as_deref()
            .and_then(|canon| capture_stat_fingerprint(canon, &meta));
        if let Some(ref fp) = fingerprint
            && let Some(receipt) = self.try_reuse_via_stat_cache(fp, start)?
        {
            return Ok(receipt);
        }

        // Cold path: single streaming pass reading `src` once, copying to a temp blob
        // file while computing both BLAKE3 root hash and pre-order Bao outboard.
        let tree = BaoTree::new(blob_bytes, BAO_BLOCK_SIZE);
        let persist_outboard = blob_bytes >= BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES;
        let expected_outboard_payload = tree.outboard_size();
        let expected_outboard_file_bytes = if persist_outboard {
            expected_outboard_payload
                .checked_add(BAO_SIZE_SUFFIX_BYTES)
                .ok_or_else(|| "outboard file size overflow".to_owned())?
        } else {
            0
        };

        let mut tmp_blob_guard = TempFileGuard::new(unique_temp_path(&self.blobs_dir(), "blob"));
        let tmp_blob_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(tmp_blob_guard.path())
            .map_err(|err| {
                format!(
                    "failed to create temp blob {}: {err}",
                    tmp_blob_guard.path().display()
                )
            })?;

        let src_file = File::open(src)
            .map_err(|err| format!("failed to open source file {}: {err}", src.display()))?;
        let mut tee = TeeReader::new(
            BufReader::with_capacity(64 * 1024, src_file),
            BufWriter::with_capacity(64 * 1024, tmp_blob_file),
        );

        let mut tmp_bao_guard: Option<TempFileGuard> = None;
        let root_hash = if !persist_outboard {
            let mut empty = EmptyOutboard {
                tree,
                root: blake3::Hash::from([0u8; 32]),
            };
            outboard(&mut tee, tree, &mut empty)
                .map_err(|err| format!("single-pass bao hash failed for {}: {err}", src.display()))?
        } else if expected_outboard_payload <= MAX_IN_MEMORY_OUTBOARD_BYTES {
            let payload_len = usize::try_from(expected_outboard_payload)
                .map_err(|_| "outboard size exceeds addressable memory".to_owned())?;
            let mut mem_ob = PreOrderMemOutboard {
                root: blake3::Hash::from([0u8; 32]),
                tree,
                data: vec![0u8; payload_len],
            };
            let root = outboard(&mut tee, tree, &mut mem_ob).map_err(|err| {
                format!("single-pass bao outboard failed for {}: {err}", src.display())
            })?;

            let guard = TempFileGuard::new(unique_temp_path(&self.outboards_dir(), "bao"));
            let mut bao_file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(guard.path())
                .map_err(|err| {
                    format!(
                        "failed to create temp outboard {}: {err}",
                        guard.path().display()
                    )
                })?;
            bao_file
                .write_all(&mem_ob.data)
                .and_then(|()| bao_file.write_all(&blob_bytes.to_le_bytes()))
                .and_then(|()| bao_file.sync_all())
                .map_err(|err| {
                    format!(
                        "failed to persist temp outboard {}: {err}",
                        guard.path().display()
                    )
                })?;
            tmp_bao_guard = Some(guard);
            root
        } else {
            let guard = TempFileGuard::new(unique_temp_path(&self.outboards_dir(), "bao"));
            let bao_file = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(guard.path())
                .map_err(|err| {
                    format!(
                        "failed to create temp outboard {}: {err}",
                        guard.path().display()
                    )
                })?;
            bao_file
                .set_len(expected_outboard_file_bytes)
                .map_err(|err| format!("failed to pre-size temp outboard: {err}"))?;

            let mut file_ob = PreOrderOutboard {
                root: blake3::Hash::from([0u8; 32]),
                tree,
                data: bao_file,
            };
            let root = outboard(&mut tee, tree, &mut file_ob).map_err(|err| {
                format!("single-pass streaming bao outboard failed for {}: {err}", src.display())
            })?;
            file_ob
                .data
                .write_all_at(expected_outboard_payload, &blob_bytes.to_le_bytes())
                .map_err(|err| format!("failed to write outboard size suffix: {err}"))?;
            file_ob
                .data
                .sync_all()
                .map_err(|err| format!("failed to sync temp outboard: {err}"))?;
            tmp_bao_guard = Some(guard);
            root
        };

        // Ensure source did not grow or shrink concurrently during streaming ingest.
        let mut trailing_probe = [0u8; 1];
        let extra = tee
            .reader
            .read(&mut trailing_probe)
            .map_err(|err| format!("failed to verify EOF on {}: {err}", src.display()))?;
        if extra != 0 || tee.bytes_copied != blob_bytes {
            return Err(format!(
                "source file {} changed size during ingest (expected {blob_bytes} bytes, read {})",
                src.display(),
                tee.bytes_copied.saturating_add(extra as u64)
            ));
        }

        let tmp_blob_inner = tee
            .writer
            .into_inner()
            .map_err(|err| format!("failed to flush temp blob buffer: {}", err.error()))?;
        tmp_blob_inner
            .sync_all()
            .map_err(|err| format!("failed to sync temp blob: {err}"))?;
        drop(tmp_blob_inner);

        let root_hex = root_hash.to_hex().to_string();
        let final_blob_path = self.blobs_dir().join(&root_hex);
        let final_bao_path = self.outboards_dir().join(format!("{root_hex}.bao"));

        let already_valid = self.validate_existing_entry(&root_hex, blob_bytes)?;
        let reused_existing = if already_valid {
            // Blob and `.bao` sidecar already exist and validate; drop guards to remove temp files.
            true
        } else {
            fs::rename(tmp_blob_guard.path(), &final_blob_path).map_err(|err| {
                format!(
                    "failed to atomically install blob {}: {err}",
                    final_blob_path.display()
                )
            })?;
            tmp_blob_guard.disarm();

            if let Some(mut bao_guard) = tmp_bao_guard.take() {
                fs::rename(bao_guard.path(), &final_bao_path).map_err(|err| {
                    format!(
                        "failed to atomically install outboard {}: {err}",
                        final_bao_path.display()
                    )
                })?;
                bao_guard.disarm();
            }
            false
        };

        if let Some(mut fp) = fingerprint {
            fp.root_blake3_hex = root_hex.clone();
            let _ = self.write_stat_cache_entry(&fp);
        }

        Ok(BaoIngestReceipt {
            root_blake3_hex: root_hex,
            blob_bytes,
            outboard_bytes: expected_outboard_file_bytes,
            overhead_pct: compute_overhead_pct(expected_outboard_file_bytes, blob_bytes),
            reused_existing,
            elapsed_us: elapsed_micros(start),
        })
    }

    /// Open a CAS blob and its persistent `.bao` outboard sidecar in O(1) without reading
    /// or re-hashing the blob payload.
    pub fn open_outboard(&self, root_hex: &str) -> Result<OpenedBaoOutboard, String> {
        let root_bytes = parse_root_bytes(root_hex)?;
        let root = blake3::Hash::from(root_bytes);

        let blob_path = self.blobs_dir().join(root_hex);
        let blob_file = File::open(&blob_path)
            .map_err(|err| format!("failed to open CAS blob {}: {err}", blob_path.display()))?;
        let blob_bytes = blob_file
            .metadata()
            .map_err(|err| format!("failed to stat CAS blob {}: {err}", blob_path.display()))?
            .len();

        let tree = BaoTree::new(blob_bytes, BAO_BLOCK_SIZE);
        let (outboard_file, outboard_bytes) =
            if blob_bytes >= BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES {
                let bao_path = self.outboards_dir().join(format!("{root_hex}.bao"));
                let bao_file = File::open(&bao_path).map_err(|err| {
                    format!("missing or unreadable .bao outboard {}: {err}", bao_path.display())
                })?;
                let actual_size = bao_file
                    .metadata()
                    .map_err(|err| format!("failed to stat .bao outboard {}: {err}", bao_path.display()))?
                    .len();
                let expected_payload = tree.outboard_size();
                let expected_total = expected_payload
                    .checked_add(BAO_SIZE_SUFFIX_BYTES)
                    .ok_or_else(|| "outboard size overflow".to_owned())?;
                if actual_size != expected_total {
                    return Err(format!(
                        "corrupt .bao outboard {} size mismatch: expected {expected_total} bytes, found {actual_size}",
                        bao_path.display()
                    ));
                }
                let mut suffix = [0u8; 8];
                bao_file
                    .read_exact_at(expected_payload, &mut suffix)
                    .map_err(|err| {
                        format!(
                            "failed to read .bao size suffix from {}: {err}",
                            bao_path.display()
                        )
                    })?;
                let recorded_blob_bytes = u64::from_le_bytes(suffix);
                if recorded_blob_bytes != blob_bytes {
                    return Err(format!(
                        "corrupt .bao outboard {} size suffix mismatch: recorded {recorded_blob_bytes}, blob has {blob_bytes}",
                        bao_path.display()
                    ));
                }
                (Some(bao_file), actual_size)
            } else {
                (None, 0)
            };

        Ok(OpenedBaoOutboard {
            root,
            root_hex: root_hex.to_owned(),
            tree,
            blob_bytes,
            outboard_bytes,
            blob_file,
            outboard_file,
        })
    }

    /// Produce and cryptographically Bao-verify ONLY the minimal Bao slice covering
    /// `[offset, offset + len)` using the persisted `.bao` outboard, without reading or
    /// hashing untouched parts of the blob.
    ///
    /// Fails closed if either the data bytes or the `.bao` Merkle proof is tampered.
    pub fn verify_byte_range(
        &self,
        root_hex: &str,
        offset: u64,
        len: u64,
    ) -> Result<VerifiedRangeSlice, String> {
        let start = Instant::now();
        let opened = self.open_outboard(root_hex)?;
        let (mut slice, _blob_bytes_read) = opened.verify_byte_range_detailed(offset, len)?;
        slice.elapsed_us = elapsed_micros(start);
        Ok(slice)
    }

    /// Encode a validated Bao slice covering 1 KiB BLAKE3 chunks
    /// `[chunk_start .. chunk_start + chunk_len)` for peer serving.
    pub fn encode_chunk_range(
        &self,
        root_hex: &str,
        chunk_start: u64,
        chunk_len: u64,
    ) -> Result<Vec<u8>, String> {
        let opened = self.open_outboard(root_hex)?;
        opened.encode_chunk_range(chunk_start, chunk_len)
    }

    fn ensure_dirs(&self) -> Result<(), String> {
        for dir in [
            self.blobs_dir(),
            self.outboards_dir(),
            self.stat_cache_dir(),
        ] {
            fs::create_dir_all(&dir)
                .map_err(|err| format!("failed to create CAS directory {}: {err}", dir.display()))?;
        }
        Ok(())
    }

    fn stat_cache_dir(&self) -> PathBuf {
        self.meta_dir().join("stat-cache")
    }

    fn stat_cache_path(&self, canonical_path: &str) -> PathBuf {
        let key = blake3::hash(canonical_path.as_bytes()).to_hex().to_string();
        self.stat_cache_dir().join(format!("{key}.json"))
    }

    fn write_stat_cache_entry(&self, entry: &SourceStatCacheEntry) -> Result<(), String> {
        let cache_dir = self.stat_cache_dir();
        let target = self.stat_cache_path(&entry.canonical_path);
        let mut guard = TempFileGuard::new(unique_temp_path(&cache_dir, "stat"));
        let bytes = serde_json::to_vec(entry)
            .map_err(|err| format!("failed to serialize stat cache entry: {err}"))?;
        fs::write(guard.path(), &bytes)
            .map_err(|err| format!("failed to write temp stat cache: {err}"))?;
        fs::rename(guard.path(), &target)
            .map_err(|err| format!("failed to commit stat cache {}: {err}", target.display()))?;
        guard.disarm();
        Ok(())
    }

    fn try_reuse_cas_blob_path(
        &self,
        src: &Path,
        blob_bytes: u64,
        start: Instant,
    ) -> Result<Option<BaoIngestReceipt>, String> {
        let Some(name) = src.file_name().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        if !is_canonical_blake3_hex(name) {
            return Ok(None);
        }
        let expected_blob = self.blobs_dir().join(name);
        let (Ok(canon_src), Ok(canon_expected)) =
            (fs::canonicalize(src), fs::canonicalize(&expected_blob))
        else {
            return Ok(None);
        };
        if canon_src != canon_expected {
            return Ok(None);
        }
        if !self.validate_existing_entry(name, blob_bytes)? {
            return Ok(None);
        }
        let outboard_bytes = expected_persisted_outboard_bytes(blob_bytes)?;
        Ok(Some(BaoIngestReceipt {
            root_blake3_hex: name.to_owned(),
            blob_bytes,
            outboard_bytes,
            overhead_pct: compute_overhead_pct(outboard_bytes, blob_bytes),
            reused_existing: true,
            elapsed_us: elapsed_micros(start),
        }))
    }

    fn try_reuse_via_stat_cache(
        &self,
        current: &SourceStatCacheEntry,
        start: Instant,
    ) -> Result<Option<BaoIngestReceipt>, String> {
        let cache_path = self.stat_cache_path(&current.canonical_path);
        let Ok(raw) = fs::read(&cache_path) else {
            return Ok(None);
        };
        let Ok(cached) = serde_json::from_slice::<SourceStatCacheEntry>(&raw) else {
            return Ok(None);
        };
        let fingerprint_matches = cached.canonical_path == current.canonical_path
            && cached.blob_bytes == current.blob_bytes
            && cached.mtime_secs == current.mtime_secs
            && cached.mtime_nanos == current.mtime_nanos
            && cached.ctime_secs == current.ctime_secs
            && cached.ctime_nanos == current.ctime_nanos
            && cached.ino == current.ino
            && cached.dev == current.dev;
        if !fingerprint_matches {
            return Ok(None);
        }
        if !is_canonical_blake3_hex(&cached.root_blake3_hex) {
            return Ok(None);
        }
        if !self.validate_existing_entry(&cached.root_blake3_hex, current.blob_bytes)? {
            return Ok(None);
        }
        let outboard_bytes = expected_persisted_outboard_bytes(current.blob_bytes)?;
        Ok(Some(BaoIngestReceipt {
            root_blake3_hex: cached.root_blake3_hex,
            blob_bytes: current.blob_bytes,
            outboard_bytes,
            overhead_pct: compute_overhead_pct(outboard_bytes, current.blob_bytes),
            reused_existing: true,
            elapsed_us: elapsed_micros(start),
        }))
    }

    /// O(1) structural check that `blobs/<hex>` (and `outboards/<hex>.bao` when
    /// `blob_bytes >= 64 KiB`) exist with exact expected sizes and size suffix.
    fn validate_existing_entry(&self, root_hex: &str, expected_blob_bytes: u64) -> Result<bool, String> {
        let blob_path = self.blobs_dir().join(root_hex);
        let Ok(blob_meta) = fs::metadata(&blob_path) else {
            return Ok(false);
        };
        if !blob_meta.is_file() || blob_meta.len() != expected_blob_bytes {
            return Ok(false);
        }
        if expected_blob_bytes < BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES {
            return Ok(true);
        }

        let bao_path = self.outboards_dir().join(format!("{root_hex}.bao"));
        let Ok(bao_file) = File::open(&bao_path) else {
            return Ok(false);
        };
        let Ok(bao_meta) = bao_file.metadata() else {
            return Ok(false);
        };
        let tree = BaoTree::new(expected_blob_bytes, BAO_BLOCK_SIZE);
        let expected_payload = tree.outboard_size();
        let expected_total = expected_payload
            .checked_add(BAO_SIZE_SUFFIX_BYTES)
            .ok_or_else(|| "outboard size overflow".to_owned())?;
        if !bao_meta.is_file() || bao_meta.len() != expected_total {
            return Ok(false);
        }
        let mut suffix = [0u8; 8];
        if bao_file.read_exact_at(expected_payload, &mut suffix).is_err() {
            return Ok(false);
        }
        Ok(u64::from_le_bytes(suffix) == expected_blob_bytes)
    }
}

impl OpenedBaoOutboard {
    /// Return the 32-byte BLAKE3 root digest.
    #[must_use]
    pub fn root_blake3(&self) -> [u8; 32] {
        *self.root.as_bytes()
    }

    /// Return the canonical lowercase 64-hex BLAKE3 root digest.
    #[must_use]
    pub fn root_blake3_hex(&self) -> &str {
        &self.root_hex
    }

    /// Return the blob size in bytes.
    #[must_use]
    pub fn blob_bytes(&self) -> u64 {
        self.blob_bytes
    }

    /// Return the persisted `.bao` outboard size in bytes (`0` for blobs `< 64 KiB`).
    #[must_use]
    pub fn outboard_bytes(&self) -> u64 {
        self.outboard_bytes
    }

    /// Return `true` if a persisted `.bao` outboard sidecar is open for this blob.
    #[must_use]
    pub fn has_persisted_outboard(&self) -> bool {
        self.outboard_file.is_some()
    }

    /// Return the `bao-tree` geometry for this blob.
    #[must_use]
    pub fn tree(&self) -> BaoTree {
        self.tree
    }

    /// Produce and cryptographically verify `[offset, min(offset + len, blob_bytes))`
    /// using this already-opened `.bao` handle without reading untouched parts of the blob.
    pub fn verify_byte_range(&self, offset: u64, len: u64) -> Result<VerifiedRangeSlice, String> {
        let (slice, _blob_bytes_read) = self.verify_byte_range_detailed(offset, len)?;
        Ok(slice)
    }

    /// Verify a byte range and also return the exact count of blob bytes read from disk.
    pub(crate) fn verify_byte_range_detailed(
        &self,
        offset: u64,
        len: u64,
    ) -> Result<(VerifiedRangeSlice, u64), String> {
        let start = Instant::now();
        let requested_end = offset
            .checked_add(len)
            .ok_or_else(|| format!("byte range overflow: offset={offset}, len={len}"))?;
        if offset > self.blob_bytes {
            return Err(format!(
                "range offset {offset} exceeds blob size {} bytes",
                self.blob_bytes
            ));
        }
        let clamped_end = requested_end.min(self.blob_bytes);
        let expected_len_u64 = clamped_end - offset;
        let expected_len = usize::try_from(expected_len_u64)
            .map_err(|_| format!("requested range length {expected_len_u64} exceeds usize"))?;

        // Small blobs (< 64 KiB) have no persisted `.bao` sidecar: verify directly in memory.
        if self.outboard_file.is_none() {
            let blob_len = usize::try_from(self.blob_bytes)
                .map_err(|_| "small blob length exceeds usize".to_owned())?;
            let mut full_data = vec![0u8; blob_len];
            if blob_len > 0 {
                self.blob_file
                    .read_exact_at(0, &mut full_data)
                    .map_err(|err| format!("failed to read small CAS blob: {err}"))?;
            }
            let mem_ob = PreOrderMemOutboard::create(&full_data, BAO_BLOCK_SIZE);
            if mem_ob.root != self.root {
                return Err(format!(
                    "small blob BLAKE3 root mismatch: expected {}, computed {}",
                    self.root_hex,
                    mem_ob.root.to_hex()
                ));
            }
            let bytes = if expected_len == 0 {
                Vec::new()
            } else {
                let start_idx = usize::try_from(offset)
                    .map_err(|_| "range start exceeds usize".to_owned())?;
                let end_idx = usize::try_from(clamped_end)
                    .map_err(|_| "range end exceeds usize".to_owned())?;
                full_data[start_idx..end_idx].to_vec()
            };
            return Ok((
                VerifiedRangeSlice {
                    bytes,
                    proof_bytes_read: 0,
                    blob_bytes: self.blob_bytes,
                    elapsed_us: elapsed_micros(start),
                },
                self.blob_bytes,
            ));
        }

        let Some(ref bao_file) = self.outboard_file else {
            return Err("internal error: missing outboard file handle".to_owned());
        };

        if expected_len == 0 {
            // Even for zero-length reads, validate the root node in `.bao` fails closed if tampered.
            let counting_bao = CountingReadAt::new(bao_file);
            let pre_ob = PreOrderOutboard {
                root: self.root,
                tree: self.tree,
                data: counting_bao,
            };
            let counting_blob = CountingReadAt::new(&self.blob_file);
            let probe_ranges = ChunkRanges::from(ChunkNum(0)..ChunkNum(1));
            let mut probe_encoded = Vec::new();
            encode_ranges_validated(&counting_blob, &pre_ob, &probe_ranges, &mut probe_encoded)
                .map_err(|err| format!("Bao root validation failed: {err}"))?;
            return Ok((
                VerifiedRangeSlice {
                    bytes: Vec::new(),
                    proof_bytes_read: pre_ob.data.bytes_read(),
                    blob_bytes: self.blob_bytes,
                    elapsed_us: elapsed_micros(start),
                },
                counting_blob.bytes_read(),
            ));
        }

        let start_chunk = ChunkNum::full_chunks(offset);
        let end_chunk = ChunkNum::chunks(clamped_end);
        let ranges = ChunkRanges::from(start_chunk..end_chunk);

        let counting_blob = CountingReadAt::new(&self.blob_file);
        let counting_bao = CountingReadAt::new(bao_file);
        let pre_ob = PreOrderOutboard {
            root: self.root,
            tree: self.tree,
            data: counting_bao,
        };

        let mut encoded = Vec::with_capacity(expected_len.saturating_add(4096));
        encode_ranges_validated(&counting_blob, &pre_ob, &ranges, &mut encoded)
            .map_err(|err| format!("Bao range proof validation failed: {err}"))?;

        let proof_bytes_read = pre_ob.data.bytes_read();
        let blob_bytes_read = counting_blob.bytes_read();

        // Independently decode and verify the Bao slice against `self.root`.
        let mut cursor = Cursor::new(encoded.as_slice());
        let iter = DecodeResponseIter::new(self.root, self.tree, &mut cursor, &ranges);
        let mut out = Vec::with_capacity(expected_len);
        let mut next_needed = offset;

        for item_res in iter {
            let item = item_res.map_err(|err| format!("Bao slice verification failed: {err}"))?;
            if let BaoContentItem::Leaf(leaf) = item {
                let leaf_start = leaf.offset;
                let leaf_len = u64::try_from(leaf.data.len())
                    .map_err(|_| "Bao leaf length overflow".to_owned())?;
                let leaf_end = leaf_start
                    .checked_add(leaf_len)
                    .ok_or_else(|| "Bao leaf end offset overflow".to_owned())?;

                let overlap_start = leaf_start.max(offset);
                let overlap_end = leaf_end.min(clamped_end);
                if overlap_start < overlap_end {
                    if overlap_start != next_needed {
                        return Err(format!(
                            "non-contiguous Bao verified leaf at {overlap_start}: expected {next_needed}"
                        ));
                    }
                    let rel_start = usize::try_from(overlap_start - leaf_start)
                        .map_err(|_| "leaf relative start overflow".to_owned())?;
                    let rel_end = usize::try_from(overlap_end - leaf_start)
                        .map_err(|_| "leaf relative end overflow".to_owned())?;
                    out.extend_from_slice(&leaf.data[rel_start..rel_end]);
                    next_needed = overlap_end;
                }
            }
        }

        if out.len() != expected_len || next_needed != clamped_end {
            return Err(format!(
                "short Bao verified range: expected {expected_len} bytes, verified {}",
                out.len()
            ));
        }

        Ok((
            VerifiedRangeSlice {
                bytes: out,
                proof_bytes_read,
                blob_bytes: self.blob_bytes,
                elapsed_us: elapsed_micros(start),
            },
            blob_bytes_read,
        ))
    }

    /// Encode a validated Bao slice covering 1 KiB BLAKE3 chunks
    /// `[chunk_start .. chunk_start + chunk_len)`.
    pub fn encode_chunk_range(&self, chunk_start: u64, chunk_len: u64) -> Result<Vec<u8>, String> {
        if chunk_len == 0 {
            return Err("chunk_len must be >= 1".to_owned());
        }
        let chunk_end = chunk_start
            .checked_add(chunk_len)
            .ok_or_else(|| format!("chunk range overflow: start={chunk_start}, len={chunk_len}"))?;
        let ranges = ChunkRanges::from(ChunkNum(chunk_start)..ChunkNum(chunk_end));
        let mut encoded = Vec::new();

        if let Some(ref bao_file) = self.outboard_file {
            let pre_ob = PreOrderOutboard {
                root: self.root,
                tree: self.tree,
                data: bao_file,
            };
            encode_ranges_validated(&self.blob_file, &pre_ob, &ranges, &mut encoded)
                .map_err(|err| format!("failed to encode validated Bao chunk range: {err}"))?;
        } else {
            let blob_len = usize::try_from(self.blob_bytes)
                .map_err(|_| "small blob length exceeds usize".to_owned())?;
            let mut full_data = vec![0u8; blob_len];
            if blob_len > 0 {
                self.blob_file
                    .read_exact_at(0, &mut full_data)
                    .map_err(|err| format!("failed to read small CAS blob: {err}"))?;
            }
            let mem_ob = PreOrderMemOutboard::create(&full_data, BAO_BLOCK_SIZE);
            if mem_ob.root != self.root {
                return Err(format!(
                    "small blob BLAKE3 root mismatch: expected {}, computed {}",
                    self.root_hex,
                    mem_ob.root.to_hex()
                ));
            }
            encode_ranges_validated(full_data.as_slice(), &mem_ob, &ranges, &mut encoded)
                .map_err(|err| format!("failed to encode small Bao chunk range: {err}"))?;
        }
        Ok(encoded)
    }
}

#[derive(Clone, Copy, Debug)]
struct PullStripe {
    stripe_idx: usize,
    chunk_start: u64,
    chunk_len: u64,
    byte_start: u64,
    expected_bytes: u64,
}

/// Execute a parallel chunk-group striped download across `peers`, cryptographically
/// verifying EVERY incoming 16 KiB chunk group against `plan.root_blake3_hex` BEFORE
/// writing to `dest_path`.
///
/// If a peer serves a poisoned or corrupt chunk, verification fails immediately on the
/// first bad 16 KiB chunk group, marks that peer tainted across all worker threads,
/// and retries that exact range from a healthy peer. The destination file is installed
/// atomically via temp file + rename only after all stripes verify cleanly.
pub fn striped_pull_verified(
    plan: &StripedPullPlan,
    peers: &[Arc<dyn BaoRangePeer>],
    dest_path: &Path,
) -> Result<StripedPullReport, String> {
    let start = Instant::now();
    let root_bytes = parse_root_bytes(&plan.root_blake3_hex)?;
    let root_hash = blake3::Hash::from(root_bytes);

    if plan.chunk_groups_per_stripe == 0 {
        return Err("StripedPullPlan::chunk_groups_per_stripe must be >= 1".to_owned());
    }
    if plan.max_concurrency == 0 {
        return Err("StripedPullPlan::max_concurrency must be >= 1".to_owned());
    }

    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create destination parent directory {}: {err}",
                parent.display()
            )
        })?;
    }

    if plan.total_bytes == 0 {
        let empty_hash = blake3::hash(b"");
        if root_hash != empty_hash {
            return Err(format!(
                "empty blob root mismatch: expected {}, empty BLAKE3 is {}",
                plan.root_blake3_hex,
                empty_hash.to_hex()
            ));
        }
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut guard = TempFileGuard::new(unique_temp_path(parent, "pull"));
        File::create(guard.path())
            .and_then(|f| f.sync_all())
            .map_err(|err| format!("failed to create empty pull destination: {err}"))?;
        fs::rename(guard.path(), dest_path).map_err(|err| {
            format!(
                "failed to install empty destination {}: {err}",
                dest_path.display()
            )
        })?;
        guard.disarm();
        return Ok(StripedPullReport {
            total_bytes: 0,
            chunks_verified: 0,
            peers_used: Vec::new(),
            poisoned_chunks_rejected: 0,
            failover_recoveries: 0,
            elapsed_us: elapsed_micros(start),
        });
    }

    if peers.is_empty() {
        return Err("striped_pull_verified requires at least one peer".to_owned());
    }

    let tree = BaoTree::new(plan.total_bytes, BAO_BLOCK_SIZE);
    let total_chunks = ChunkNum::chunks(plan.total_bytes).0;
    let stripe_chunks = plan
        .chunk_groups_per_stripe
        .checked_mul(BAO_CHUNKS_PER_GROUP)
        .ok_or_else(|| "stripe chunk size overflow".to_owned())?;

    let mut stripes = Vec::new();
    let mut chunk_cursor = 0u64;
    let mut stripe_idx = 0usize;
    while chunk_cursor < total_chunks {
        let chunk_len = (total_chunks - chunk_cursor).min(stripe_chunks);
        let byte_start = chunk_cursor
            .checked_mul(1024)
            .ok_or_else(|| "stripe byte offset overflow".to_owned())?;
        let byte_end = chunk_cursor
            .checked_add(chunk_len)
            .and_then(|c| c.checked_mul(1024))
            .ok_or_else(|| "stripe byte end overflow".to_owned())?
            .min(plan.total_bytes);
        stripes.push(PullStripe {
            stripe_idx,
            chunk_start: chunk_cursor,
            chunk_len,
            byte_start,
            expected_bytes: byte_end - byte_start,
        });
        chunk_cursor += chunk_len;
        stripe_idx += 1;
    }

    let dest_parent = dest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp_guard = TempFileGuard::new(unique_temp_path(dest_parent, "pull"));
    let tmp_file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(tmp_guard.path())
        .map_err(|err| {
            format!(
                "failed to create temp pull file {}: {err}",
                tmp_guard.path().display()
            )
        })?;
    tmp_file
        .set_len(plan.total_bytes)
        .map_err(|err| format!("failed to pre-allocate temp pull file: {err}"))?;

    let writer = SyncPositionedWriter::new(tmp_file);
    let next_stripe = AtomicUsize::new(0);
    let tainted_peers = Mutex::new(HashSet::<usize>::new());
    let used_peers = Mutex::new(BTreeSet::<String>::new());
    let chunks_verified = AtomicU64::new(0);
    let poisoned_chunks_rejected = AtomicU64::new(0);
    let failover_recoveries = AtomicU64::new(0);
    let abort_error = Mutex::new(None::<String>);

    let worker_count = plan.max_concurrency.min(stripes.len()).max(1);
    let stripes_ref = &stripes;
    let writer_ref = &writer;
    let next_stripe_ref = &next_stripe;
    let tainted_ref = &tainted_peers;
    let used_ref = &used_peers;
    let chunks_verified_ref = &chunks_verified;
    let poisoned_ref = &poisoned_chunks_rejected;
    let failover_ref = &failover_recoveries;
    let abort_ref = &abort_error;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(move || {
                loop {
                    if has_abort(abort_ref) {
                        return;
                    }
                    let idx = next_stripe_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(&stripe) = stripes_ref.get(idx) else {
                        return;
                    };

                    let preferred = stripe.stripe_idx % peers.len();
                    let mut tried_for_stripe = HashSet::new();
                    let mut had_failover = false;

                    loop {
                        if has_abort(abort_ref) {
                            return;
                        }
                        let peer_idx = match select_healthy_peer(
                            preferred,
                            peers.len(),
                            tainted_ref,
                            &tried_for_stripe,
                        ) {
                            Some(p) => p,
                            None => {
                                set_abort(
                                    abort_ref,
                                    format!(
                                        "all peers tainted or failed while pulling chunks {}..{}",
                                        stripe.chunk_start,
                                        stripe.chunk_start + stripe.chunk_len
                                    ),
                                );
                                return;
                            }
                        };
                        tried_for_stripe.insert(peer_idx);

                        let peer = &peers[peer_idx];
                        let encoded = match peer.fetch_encoded_range(
                            &plan.root_blake3_hex,
                            stripe.chunk_start,
                            stripe.chunk_len,
                        ) {
                            Ok(bytes) => bytes,
                            Err(_fetch_err) => {
                                mark_peer_tainted(tainted_ref, peer_idx);
                                had_failover = true;
                                continue;
                            }
                        };

                        match verify_encoded_stripe(root_hash, tree, stripe, &encoded) {
                            Ok((verified_bytes, verified_leaves)) => {
                                if let Err(err) =
                                    writer_ref.write_all_at(stripe.byte_start, &verified_bytes)
                                {
                                    set_abort(
                                        abort_ref,
                                        format!(
                                            "failed to write verified stripe at offset {}: {err}",
                                            stripe.byte_start
                                        ),
                                    );
                                    return;
                                }
                                record_used_peer(used_ref, peer.peer_id());
                                chunks_verified_ref.fetch_add(verified_leaves, Ordering::Relaxed);
                                if had_failover {
                                    failover_ref.fetch_add(1, Ordering::Relaxed);
                                }
                                break;
                            }
                            Err(_corrupt_err) => {
                                // Reject immediately on the first bad 16 KiB chunk group,
                                // taint this peer globally, and retry exact range from a healthy peer.
                                mark_peer_tainted(tainted_ref, peer_idx);
                                poisoned_ref.fetch_add(1, Ordering::Relaxed);
                                had_failover = true;
                            }
                        }
                    }
                }
            });
        }
    });

    if let Some(err) = take_abort(&abort_error) {
        return Err(err);
    }

    writer
        .sync_all()
        .map_err(|err| format!("failed to sync pulled destination file: {err}"))?;
    drop(writer);

    fs::rename(tmp_guard.path(), dest_path).map_err(|err| {
        format!(
            "failed to atomically install verified pull to {}: {err}",
            dest_path.display()
        )
    })?;
    tmp_guard.disarm();

    let peers_used = used_peers
        .lock()
        .map_or_else(|poisoned| poisoned.into_inner().iter().cloned().collect(), |g| {
            g.iter().cloned().collect()
        });

    Ok(StripedPullReport {
        total_bytes: plan.total_bytes,
        chunks_verified: chunks_verified.load(Ordering::Relaxed),
        peers_used,
        poisoned_chunks_rejected: poisoned_chunks_rejected.load(Ordering::Relaxed),
        failover_recoveries: failover_recoveries.load(Ordering::Relaxed),
        elapsed_us: elapsed_micros(start),
    })
}

/// Verify an encoded Bao stripe against `root_hash` BEFORE writing any bytes to disk.
///
/// Fails closed immediately on the first corrupted parent node or 16 KiB leaf chunk group.
fn verify_encoded_stripe(
    root_hash: blake3::Hash,
    tree: BaoTree,
    stripe: PullStripe,
    encoded: &[u8],
) -> Result<(Vec<u8>, u64), String> {
    let chunk_end = stripe
        .chunk_start
        .checked_add(stripe.chunk_len)
        .ok_or_else(|| "stripe chunk end overflow".to_owned())?;
    let ranges = ChunkRanges::from(ChunkNum(stripe.chunk_start)..ChunkNum(chunk_end));

    let expected_len = usize::try_from(stripe.expected_bytes)
        .map_err(|_| "stripe expected_bytes exceeds usize".to_owned())?;
    let mut verified_buf = Vec::with_capacity(expected_len);
    let mut next_offset = stripe.byte_start;
    let mut verified_leaves = 0u64;

    let mut cursor = Cursor::new(encoded);
    let iter = DecodeResponseIter::new(root_hash, tree, &mut cursor, &ranges);
    for item_res in iter {
        let item = item_res.map_err(|err| format!("Bao chunk verification failed: {err}"))?;
        if let BaoContentItem::Leaf(leaf) = item {
            if leaf.offset != next_offset {
                return Err(format!(
                    "non-contiguous Bao leaf offset {}: expected {next_offset}",
                    leaf.offset
                ));
            }
            let leaf_len = u64::try_from(leaf.data.len())
                .map_err(|_| "leaf length overflow".to_owned())?;
            verified_buf.extend_from_slice(&leaf.data);
            next_offset = next_offset
                .checked_add(leaf_len)
                .ok_or_else(|| "leaf offset overflow".to_owned())?;
            verified_leaves = verified_leaves.saturating_add(1);
        }
    }

    if verified_buf.len() != expected_len {
        return Err(format!(
            "truncated Bao stripe: expected {expected_len} verified bytes, got {}",
            verified_buf.len()
        ));
    }
    if cursor.position() != encoded.len() as u64 {
        return Err(format!(
            "trailing unverified bytes in Bao stripe: consumed {} of {} bytes",
            cursor.position(),
            encoded.len()
        ));
    }

    Ok((verified_buf, verified_leaves))
}

struct SyncPositionedWriter {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
}

impl SyncPositionedWriter {
    fn new(file: File) -> Self {
        Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
        }
    }

    fn write_all_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(data, offset)
        }
        #[cfg(not(unix))]
        {
            let mut guard = self
                .file
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.write_all_at(offset, data)
        }
    }

    fn sync_all(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.file.sync_all()
        }
        #[cfg(not(unix))]
        {
            let guard = self
                .file
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.sync_all()
        }
    }
}

fn select_healthy_peer(
    preferred: usize,
    peer_count: usize,
    tainted: &Mutex<HashSet<usize>>,
    tried_for_stripe: &HashSet<usize>,
) -> Option<usize> {
    let guard = tainted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for step in 0..peer_count {
        let candidate = (preferred + step) % peer_count;
        if !guard.contains(&candidate) && !tried_for_stripe.contains(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn mark_peer_tainted(tainted: &Mutex<HashSet<usize>>, peer_idx: usize) {
    let mut guard = tainted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(peer_idx);
}

fn record_used_peer(used: &Mutex<BTreeSet<String>>, peer_id: &str) {
    let mut guard = used
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(peer_id.to_owned());
}

fn has_abort(abort_error: &Mutex<Option<String>>) -> bool {
    abort_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some()
}

fn set_abort(abort_error: &Mutex<Option<String>>, message: String) {
    let mut guard = abort_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(message);
    }
}

fn take_abort(abort_error: &Mutex<Option<String>>) -> Option<String> {
    abort_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn validate_root_hex(root_hex: &str) -> Result<(), String> {
    if !is_canonical_blake3_hex(root_hex) {
        return Err(format!(
            "invalid canonical BLAKE3 root digest: '{root_hex}'"
        ));
    }
    Ok(())
}

fn parse_root_bytes(root_hex: &str) -> Result<[u8; 32], String> {
    parse_blake3_hex(root_hex)
        .ok_or_else(|| format!("invalid canonical BLAKE3 root digest: '{root_hex}'"))
}

fn expected_persisted_outboard_bytes(blob_bytes: u64) -> Result<u64, String> {
    if blob_bytes < BAO_OUTBOARD_PERSIST_THRESHOLD_BYTES {
        return Ok(0);
    }
    let tree = BaoTree::new(blob_bytes, BAO_BLOCK_SIZE);
    tree.outboard_size()
        .checked_add(BAO_SIZE_SUFFIX_BYTES)
        .ok_or_else(|| "outboard size overflow".to_owned())
}

fn compute_overhead_pct(outboard_bytes: u64, blob_bytes: u64) -> f64 {
    if blob_bytes == 0 {
        0.0
    } else {
        (outboard_bytes as f64 / blob_bytes as f64) * 100.0
    }
}

fn elapsed_micros(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn unique_temp_path(dir: &Path, label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".tmp-{label}-{pid}-{seq}"))
}

#[cfg(unix)]
fn capture_stat_fingerprint(
    canonical_path: &Path,
    meta: &fs::Metadata,
) -> Option<SourceStatCacheEntry> {
    use std::os::unix::fs::MetadataExt;
    let path_str = canonical_path.to_str()?.to_owned();
    Some(SourceStatCacheEntry {
        canonical_path: path_str,
        blob_bytes: meta.len(),
        mtime_secs: meta.mtime(),
        mtime_nanos: u32::try_from(meta.mtime_nsec()).ok()?,
        ctime_secs: meta.ctime(),
        ctime_nanos: u32::try_from(meta.ctime_nsec()).ok()?,
        ino: meta.ino(),
        dev: meta.dev(),
        root_blake3_hex: String::new(),
    })
}

#[cfg(not(unix))]
fn capture_stat_fingerprint(
    _canonical_path: &Path,
    _meta: &fs::Metadata,
) -> Option<SourceStatCacheEntry> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    const FOUR_MIB: usize = 4 * 1024 * 1024;
    const TWO_MIB: u64 = 2 * 1024 * 1024;

    fn deterministic_blob(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for chunk in out.chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let bytes = state.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        out
    }

    #[test]
    fn single_pass_ingest_4mib_produces_under_1pct_outboard_and_exact_blake3_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cas_root = tmp.path().join("cas");
        let src_path = tmp.path().join("artifact-4mib.bin");

        let payload = deterministic_blob(FOUR_MIB);
        fs::write(&src_path, &payload).expect("write 4 MiB payload");
        let expected_hash = blake3::hash(&payload).to_hex().to_string();

        let store = BaoCasStore::new(&cas_root);
        let receipt = store.ingest_file(&src_path).expect("single-pass ingest 4 MiB");

        assert_eq!(receipt.root_blake3_hex, expected_hash);
        assert_eq!(receipt.blob_bytes, FOUR_MIB as u64);
        assert!(!receipt.reused_existing);
        assert!(receipt.outboard_bytes > 0);
        assert!(
            receipt.overhead_pct < 1.0,
            "expected < 1% outboard overhead, got {:.4}%",
            receipt.overhead_pct
        );
        assert!(
            receipt.overhead_pct > 0.3 && receipt.overhead_pct < 0.5,
            "expected ~0.4% outboard overhead for 16 KiB groups, got {:.4}%",
            receipt.overhead_pct
        );

        let blob_path = store.blob_path(&receipt.root_blake3_hex).expect("blob path");
        let bao_path = store
            .outboard_path(&receipt.root_blake3_hex)
            .expect("outboard path");
        assert!(blob_path.is_file());
        assert!(bao_path.is_file());
        assert_eq!(fs::metadata(&bao_path).expect("bao meta").len(), receipt.outboard_bytes);

        // Second ingest of the same unchanged file reuses existing CAS + .bao in O(1).
        let second = store
            .ingest_file(&src_path)
            .expect("second ingest reuses existing");
        assert!(second.reused_existing);
        assert_eq!(second.root_blake3_hex, receipt.root_blake3_hex);
        assert_eq!(second.outboard_bytes, receipt.outboard_bytes);
        assert!(
            second.elapsed_us < 5_000,
            "expected O(1) instant reuse < 5ms, got {} us",
            second.elapsed_us
        );

        // Small blob (< 64 KiB) skips `.bao` sidecar yet verifies cleanly.
        let small_path = tmp.path().join("small-12k.bin");
        let small_payload = deterministic_blob(12 * 1024);
        fs::write(&small_path, &small_payload).expect("write small payload");
        let small_receipt = store.ingest_file(&small_path).expect("ingest small blob");
        assert_eq!(
            small_receipt.root_blake3_hex,
            blake3::hash(&small_payload).to_hex().to_string()
        );
        assert_eq!(small_receipt.outboard_bytes, 0);
        assert!(
            !store
                .outboard_path(&small_receipt.root_blake3_hex)
                .expect("small bao path")
                .exists()
        );
        let small_slice = store
            .verify_byte_range(&small_receipt.root_blake3_hex, 2000, 3000)
            .expect("verify small blob range");
        assert_eq!(small_slice.bytes, small_payload[2000..5000]);
    }

    #[test]
    fn cached_outboard_mid_range_verify_under_5ms_minimal_reads_and_tamper_fail_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cas_root = tmp.path().join("cas");
        let src_path = tmp.path().join("blob-4mib.bin");

        let payload = deterministic_blob(FOUR_MIB);
        fs::write(&src_path, &payload).expect("write 4 MiB blob");

        let store = BaoCasStore::new(&cas_root);
        let receipt = store.ingest_file(&src_path).expect("ingest 4 MiB");

        // Open outboard in O(1) and verify 4 KiB at the exact middle offset (2 MiB).
        let open_start = Instant::now();
        let opened = store
            .open_outboard(&receipt.root_blake3_hex)
            .expect("open cached outboard");
        let open_us = elapsed_micros(open_start);
        assert!(opened.has_persisted_outboard());
        assert_eq!(opened.blob_bytes(), FOUR_MIB as u64);

        let (slice, blob_bytes_read) = opened
            .verify_byte_range_detailed(TWO_MIB, 4096)
            .expect("verify 4 KiB at 2 MiB offset");
        let total_us = open_us.saturating_add(slice.elapsed_us);
        assert_eq!(slice.bytes, payload[TWO_MIB as usize..(TWO_MIB as usize + 4096)]);
        assert_eq!(slice.blob_bytes, FOUR_MIB as u64);
        assert!(
            slice.proof_bytes_read > 0 && slice.proof_bytes_read <= 1024,
            "expected minimal O(log N) Merkle proof bytes read, got {}",
            slice.proof_bytes_read
        );
        assert!(
            blob_bytes_read <= BAO_GROUP_BYTES,
            "expected <= 16 KiB read from 4 MiB blob, got {blob_bytes_read}"
        );
        assert!(
            total_us < 5_000,
            "expected open_outboard + verify_byte_range < 5 ms, got {total_us} us"
        );

        // Also verify via top-level `store.verify_byte_range`.
        let top_slice = store
            .verify_byte_range(&receipt.root_blake3_hex, TWO_MIB, 4096)
            .expect("top-level verify_byte_range");
        assert_eq!(top_slice.bytes, slice.bytes);
        assert!(
            top_slice.elapsed_us < 5_000,
            "expected verify_byte_range < 5 ms, got {} us",
            top_slice.elapsed_us
        );

        // 1-byte tamper in blob data at offset 2 MiB + 17 MUST fail closed!
        let blob_path = store.blob_path(&receipt.root_blake3_hex).expect("blob path");
        let mut blob_bytes_copy = fs::read(&blob_path).expect("read blob");
        let orig_byte = blob_bytes_copy[TWO_MIB as usize + 17];
        blob_bytes_copy[TWO_MIB as usize + 17] ^= 0x01;
        fs::write(&blob_path, &blob_bytes_copy).expect("write tampered blob");

        let data_tamper_err = store
            .verify_byte_range(&receipt.root_blake3_hex, TWO_MIB, 4096)
            .expect_err("1-byte data tamper must fail closed");
        assert!(
            data_tamper_err.contains("mismatch") || data_tamper_err.contains("validation failed"),
            "unexpected data tamper error: {data_tamper_err}"
        );

        // Restore blob byte, then flip 1 byte in `.bao` root hash pair (offset 0) -> MUST fail closed!
        blob_bytes_copy[TWO_MIB as usize + 17] = orig_byte;
        fs::write(&blob_path, &blob_bytes_copy).expect("restore blob");
        assert!(
            store
                .verify_byte_range(&receipt.root_blake3_hex, TWO_MIB, 4096)
                .is_ok()
        );

        let bao_path = store
            .outboard_path(&receipt.root_blake3_hex)
            .expect("outboard path");
        let mut bao_bytes = fs::read(&bao_path).expect("read .bao");
        bao_bytes[0] ^= 0x80;
        fs::write(&bao_path, &bao_bytes).expect("write tampered .bao");

        let bao_tamper_err = store
            .verify_byte_range(&receipt.root_blake3_hex, TWO_MIB, 4096)
            .expect_err("1-byte .bao proof tamper must fail closed");
        assert!(
            bao_tamper_err.contains("mismatch") || bao_tamper_err.contains("validation failed"),
            "unexpected .bao tamper error: {bao_tamper_err}"
        );
    }

    struct PoisoningPeer {
        peer_id: String,
        inner: CasBaoPeer,
        poison_chunk_group: u64,
        requests_served: AtomicU64,
    }

    impl BaoRangePeer for PoisoningPeer {
        fn peer_id(&self) -> &str {
            &self.peer_id
        }

        fn fetch_encoded_range(
            &self,
            root_hex: &str,
            chunk_start: u64,
            chunk_len: u64,
        ) -> Result<Vec<u8>, String> {
            self.requests_served.fetch_add(1, Ordering::Relaxed);
            let mut encoded = self
                .inner
                .fetch_encoded_range(root_hex, chunk_start, chunk_len)?;

            // Check if the poisoned 16 KiB chunk group falls within `[chunk_start, chunk_start + chunk_len)`.
            let poison_start_chunk = self.poison_chunk_group * BAO_CHUNKS_PER_GROUP;
            let poison_end_chunk = poison_start_chunk + BAO_CHUNKS_PER_GROUP;
            let req_end = chunk_start + chunk_len;
            if poison_start_chunk >= chunk_start && poison_end_chunk <= req_end {
                // Corrupt a data byte inside chunk group `poison_chunk_group` in the encoded stream.
                // Locate the exact leaf payload offset by walking the decoded Bao stream structure.
                let opened = self.inner.store.open_outboard(root_hex)?;
                let target_byte_offset = poison_start_chunk * 1024;
                let ranges = ChunkRanges::from(ChunkNum(chunk_start)..ChunkNum(req_end));
                let mut stream_pos = 0usize;
                let mut corrupt_stream_pos = None;
                let iter = DecodeResponseIter::new(
                    blake3::Hash::from(opened.root_blake3()),
                    opened.tree(),
                    Cursor::new(encoded.as_slice()),
                    &ranges,
                );
                for item in iter {
                    match item {
                        Ok(BaoContentItem::Parent(_)) => {
                            stream_pos += 64;
                        }
                        Ok(BaoContentItem::Leaf(leaf)) => {
                            if leaf.offset == target_byte_offset {
                                corrupt_stream_pos = Some(stream_pos + 7);
                                break;
                            }
                            stream_pos += leaf.data.len();
                        }
                        Err(_) => break,
                    }
                }
                if let Some(pos) = corrupt_stream_pos {
                    encoded[pos] ^= 0xff;
                }
            }
            Ok(encoded)
        }
    }

    #[test]
    fn striped_pull_3_peers_rejects_poisoned_chunk_5_and_recovers_exact_4mib() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cas_root = tmp.path().join("seed-cas");
        let src_path = tmp.path().join("seed-4mib.bin");
        let dest_path = tmp.path().join("pulled").join("verified-4mib.bin");

        let payload = deterministic_blob(FOUR_MIB);
        fs::write(&src_path, &payload).expect("write 4 MiB seed");

        let store = BaoCasStore::new(&cas_root);
        let receipt = store.ingest_file(&src_path).expect("ingest 4 MiB seed");

        // Peer #1 poisons 16 KiB chunk group #5 (chunks 80..96, inside stripe 0 [groups 0..8]).
        let peer1 = Arc::new(PoisoningPeer {
            peer_id: "peer-1-poisoned".to_owned(),
            inner: CasBaoPeer::new("peer-1-poisoned", store.clone()),
            poison_chunk_group: 5,
            requests_served: AtomicU64::new(0),
        });
        let peer2: Arc<dyn BaoRangePeer> = Arc::new(CasBaoPeer::new("peer-2-healthy", store.clone()));
        let peer3: Arc<dyn BaoRangePeer> = Arc::new(CasBaoPeer::new("peer-3-healthy", store.clone()));

        let peers: Vec<Arc<dyn BaoRangePeer>> = vec![peer1.clone(), peer2, peer3];
        let plan = StripedPullPlan::new(&receipt.root_blake3_hex, FOUR_MIB as u64)
            .with_chunk_groups_per_stripe(8)
            .with_max_concurrency(3);

        let report = striped_pull_verified(&plan, &peers, &dest_path)
            .expect("striped pull must recover from poisoned peer-1");

        assert_eq!(report.total_bytes, FOUR_MIB as u64);
        assert_eq!(
            report.chunks_verified,
            (FOUR_MIB as u64) / BAO_GROUP_BYTES,
            "all 256 16 KiB chunk groups must be cryptographically verified"
        );
        assert!(
            report.poisoned_chunks_rejected >= 1,
            "poisoned chunk 5 from peer-1 must be rejected"
        );
        assert!(
            report.failover_recoveries >= 1,
            "poisoned stripe must fail over to a healthy peer"
        );
        assert!(report.peers_used.iter().any(|p| p == "peer-2-healthy"));
        assert!(report.peers_used.iter().any(|p| p == "peer-3-healthy"));

        let pulled = fs::read(&dest_path).expect("read verified pulled output");
        assert_eq!(pulled.len(), payload.len());
        assert_eq!(pulled, payload);
        assert_eq!(
            blake3::hash(&pulled).to_hex().to_string(),
            receipt.root_blake3_hex
        );
    }

    #[test]
    fn striped_pull_fails_closed_when_all_peers_poison_data() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cas_root = tmp.path().join("seed-cas");
        let src_path = tmp.path().join("seed-128k.bin");
        let dest_path = tmp.path().join("should-not-exist.bin");

        let payload = deterministic_blob(128 * 1024);
        fs::write(&src_path, &payload).expect("write 128 KiB seed");

        let store = BaoCasStore::new(&cas_root);
        let receipt = store.ingest_file(&src_path).expect("ingest 128 KiB seed");

        let peer1: Arc<dyn BaoRangePeer> = Arc::new(PoisoningPeer {
            peer_id: "bad-1".to_owned(),
            inner: CasBaoPeer::new("bad-1", store.clone()),
            poison_chunk_group: 5,
            requests_served: AtomicU64::new(0),
        });
        let peer2: Arc<dyn BaoRangePeer> = Arc::new(PoisoningPeer {
            peer_id: "bad-2".to_owned(),
            inner: CasBaoPeer::new("bad-2", store.clone()),
            poison_chunk_group: 5,
            requests_served: AtomicU64::new(0),
        });

        let plan = StripedPullPlan::new(&receipt.root_blake3_hex, payload.len() as u64)
            .with_chunk_groups_per_stripe(8)
            .with_max_concurrency(2);
        let err = striped_pull_verified(&plan, &[peer1, peer2], &dest_path)
            .expect_err("all-poisoned peers must fail closed");
        assert!(err.contains("all peers tainted or failed"), "unexpected error: {err}");
        assert!(
            !dest_path.exists(),
            "destination file must not exist when verification fails"
        );
    }
}
