#![forbid(unsafe_code)]

//! BLAKE3-native internal digest layer with lazy, single-pass SHA-256 boundary translation.
//!
//! Mantle speaks pure BLAKE3 (`[u8; 32]`) across all internal store, evaluation, and CAS hot
//! paths. External Nix `.narinfo` and OCI manifest boundaries still require SHA-256 digests; this
//! module computes SHA-256 **at most once**, lazily, via a single-pass 128 KiB streaming read that
//! feeds both `blake3::Hasher` and `sha2::Sha256` simultaneously, and persists the bidirectional
//! `blake3 <-> sha256` translation table with a fail-closed BLAKE3 integrity checksum.

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::errors::RunError;

/// Canonical schema version for persisted [`DigestTranslationIndex`] files.
pub const DIGEST_TRANSLATION_INDEX_SCHEMA_V1: &str = "mantle.b3-sha256-bridge-index.v1";

/// Domain separation context for the BLAKE3 integrity checksum over persisted index payloads.
const INDEX_INTEGRITY_CONTEXT: &str = "mantle.blake3_sha256_bridge.index.v1";

/// Streaming I/O buffer size used by [`dual_hash_file_single_pass`] (128 KiB).
pub const SINGLE_PASS_BUFFER_BYTES: usize = 128 * 1024;

/// Fixed 32-byte digest length shared by BLAKE3 and SHA-256.
const DIGEST_LEN_BYTES: usize = 32;

/// Expected lowercase hex length for a 32-byte digest.
const DIGEST_HEX_LEN: usize = 64;

/// Monotonic nonce for atomic sibling temporary filenames during [`DigestTranslationIndex::save`].
static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Paired BLAKE3 + SHA-256 content digests and exact byte length for a single blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DualDigest {
    /// Internal Mantle content digest (32-byte BLAKE3).
    pub blake3: [u8; 32],
    /// External compatibility digest (32-byte SHA-256, computed lazily at boundaries).
    pub sha256: [u8; 32],
    /// Exact blob size in bytes.
    pub size_bytes: u64,
}

impl DualDigest {
    /// Lowercase 64-character hexadecimal encoding of the BLAKE3 digest.
    pub fn blake3_hex(&self) -> String {
        HEXLOWER.encode(&self.blake3)
    }

    /// Lowercase 64-character hexadecimal encoding of the SHA-256 digest.
    pub fn sha256_hex(&self) -> String {
        HEXLOWER.encode(&self.sha256)
    }

    /// Subresource Integrity (SRI) string for the SHA-256 digest (`sha256-<base64>`).
    pub fn sha256_sri(&self) -> String {
        format!("sha256-{}", BASE64.encode(&self.sha256))
    }

    /// Canonical Nix base32 encoding (52 characters) of the SHA-256 digest.
    pub fn sha256_nixbase32(&self) -> String {
        nix_compat::nixbase32::encode(&self.sha256)
    }

    /// Nix `.narinfo` `NarHash` header line (`NarHash: sha256:<nixbase32>`).
    pub fn nix_nar_hash_line(&self) -> String {
        format!("NarHash: sha256:{}", self.sha256_nixbase32())
    }

    /// OCI content descriptor digest string (`sha256:<lowercase-hex>`).
    pub fn oci_digest(&self) -> String {
        format!("sha256:{}", self.sha256_hex())
    }
}

/// Telemetry counters for [`DigestTranslationIndex`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeStats {
    /// Number of SHA-256 boundary translations served directly from memory with zero disk I/O.
    pub cache_hits: u64,
    /// Number of cold lookups that required a single-pass dual-hash computation (or missed).
    pub cache_misses: u64,
    /// Number of distinct `blake3 <-> sha256` pairs stored in the index.
    pub entries: usize,
    /// Cumulative blob bytes spared from redundant SHA-256 re-hashing via cache hits.
    pub bytes_saved_from_sha256: u64,
}

/// Live throughput comparison between BLAKE3 and SHA-256 over the same in-memory buffer.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Blake3VsSha256Report {
    /// Size of the benchmarked input buffer in bytes.
    pub size_bytes: usize,
    /// Elapsed wall time for `blake3::hash` in milliseconds.
    pub blake3_ms: f64,
    /// Elapsed wall time for `sha2::Sha256::digest` in milliseconds.
    pub sha256_ms: f64,
    /// Measured BLAKE3 throughput in MiB/s.
    pub blake3_mibs: f64,
    /// Measured SHA-256 throughput in MiB/s.
    pub sha256_mibs: f64,
    /// Ratio `sha256_ms / blake3_ms` (`> 1.0` means BLAKE3 is faster).
    pub blake3_vs_sha256_speedup: f64,
}

/// Stream a file from disk **once** using a 128 KiB buffer, updating both `blake3::Hasher` and
/// `sha2::Sha256` simultaneously.
///
/// Guarantees a blob is never read twice when crossing an external SHA-256 boundary.
pub fn dual_hash_file_single_pass(path: &Path) -> Result<DualDigest, RunError> {
    let mut file = File::open(path).map_err(|err| {
        RunError::Internal(format!("failed to open blob '{}' for dual hashing: {err}", path.display()))
    })?;

    let mut blake3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256::new();
    let mut buf = vec![0_u8; SINGLE_PASS_BUFFER_BYTES];
    let mut size_bytes: u64 = 0;

    loop {
        let bytes_read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "failed to read blob '{}' during single-pass dual hashing: {err}",
                    path.display()
                )));
            }
        };

        let chunk = &buf[..bytes_read];
        blake3_hasher.update(chunk);
        sha256_hasher.update(chunk);
        size_bytes = size_bytes.checked_add(bytes_read as u64).ok_or_else(|| {
            RunError::Internal(format!("blob '{}' exceeded u64 byte length during dual hashing", path.display()))
        })?;
    }

    let blake3: [u8; 32] = *blake3_hasher.finalize().as_bytes();
    let sha256: [u8; 32] = sha256_hasher.finalize().into();

    Ok(DualDigest {
        blake3,
        sha256,
        size_bytes,
    })
}

/// Measure live BLAKE3 vs SHA-256 hashing throughput over the exact same in-memory buffer.
pub fn benchmark_blake3_vs_sha256(size_bytes: usize) -> Blake3VsSha256Report {
    let mut buffer = vec![0_u8; size_bytes];
    // Fill with a deterministic non-constant pattern using a 4 KiB tile so buffer setup stays fast.
    let tile_len = size_bytes.min(4096);
    for (idx, slot) in buffer[..tile_len].iter_mut().enumerate() {
        *slot = (idx.wrapping_mul(31).wrapping_add(17) ^ (idx >> 8)) as u8;
    }
    let mut filled = tile_len;
    while filled < size_bytes {
        let copy_len = filled.min(size_bytes - filled);
        buffer.copy_within(0..copy_len, filled);
        filled += copy_len;
    }

    let b3_start = Instant::now();
    let b3_digest = crate::blake3_fast::fast_hash_bytes(std::hint::black_box(&buffer));
    let _ = std::hint::black_box(b3_digest);
    let b3_secs = b3_start.elapsed().as_secs_f64();

    let sha_start = Instant::now();
    let sha_digest = Sha256::digest(std::hint::black_box(&buffer));
    let _ = std::hint::black_box(sha_digest);
    let sha_secs = sha_start.elapsed().as_secs_f64();

    let blake3_ms = b3_secs * 1_000.0;
    let sha256_ms = sha_secs * 1_000.0;
    let mibs = (size_bytes as f64) / (1024.0 * 1024.0);
    let blake3_mibs = if b3_secs > 0.0 { mibs / b3_secs } else { 0.0 };
    let sha256_mibs = if sha_secs > 0.0 { mibs / sha_secs } else { 0.0 };
    let blake3_vs_sha256_speedup = if b3_secs > 0.0 { sha_secs / b3_secs } else { 0.0 };

    Blake3VsSha256Report {
        size_bytes,
        blake3_ms,
        sha256_ms,
        blake3_mibs,
        sha256_mibs,
        blake3_vs_sha256_speedup,
    }
}

/// On-disk entry serialized inside [`PersistedIndexFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedEntry {
    blake3_hex: String,
    sha256_hex: String,
    size_bytes: u64,
}

/// Integrity-protected on-disk representation of [`DigestTranslationIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedIndexFile {
    schema: String,
    entries: Vec<PersistedEntry>,
    integrity_blake3_hex: String,
}

/// Bidirectional persistent `blake3 <-> sha256` boundary translation index.
///
/// Backed by an atomic, BLAKE3-checksummed JSON file so any tampering or partial write fails
/// closed on load.
#[derive(Debug, Clone)]
pub struct DigestTranslationIndex {
    path: PathBuf,
    b3_to_sha256: BTreeMap<[u8; 32], ([u8; 32], u64)>,
    sha256_to_b3: BTreeMap<[u8; 32], [u8; 32]>,
    cache_hits: u64,
    cache_misses: u64,
    bytes_saved_from_sha256: u64,
}

impl DigestTranslationIndex {
    /// Load an existing integrity-checked translation index from `path`, or initialize an empty
    /// index if `path` does not yet exist.
    ///
    /// Fails closed with [`RunError::Build`] if the persisted file is malformed, uses an unknown
    /// schema, contains conflicting mappings, or fails BLAKE3 integrity verification.
    pub fn load_or_new(path: impl AsRef<Path>) -> Result<Self, RunError> {
        let path = path.as_ref().to_path_buf();
        let raw_bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::empty(path));
            }
            Err(err) => {
                return Err(RunError::Internal(format!(
                    "failed to read digest translation index '{}': {err}",
                    path.display()
                )));
            }
        };

        let persisted: PersistedIndexFile = serde_json::from_slice(&raw_bytes).map_err(|err| {
            RunError::Build(format!(
                "corrupt digest translation index '{}': invalid JSON envelope: {err}",
                path.display()
            ))
        })?;

        if persisted.schema != DIGEST_TRANSLATION_INDEX_SCHEMA_V1 {
            return Err(RunError::Build(format!(
                "corrupt digest translation index '{}': unsupported schema '{}' (expected '{}')",
                path.display(),
                persisted.schema,
                DIGEST_TRANSLATION_INDEX_SCHEMA_V1
            )));
        }

        let expected_integrity = decode_digest_hex(&persisted.integrity_blake3_hex, "integrity_blake3_hex", &path)?;

        let mut b3_to_sha256 = BTreeMap::new();
        let mut sha256_to_b3 = BTreeMap::new();
        let mut decoded_entries = Vec::with_capacity(persisted.entries.len());
        let mut prev_b3: Option<[u8; 32]> = None;

        for entry in &persisted.entries {
            let blake3 = decode_digest_hex(&entry.blake3_hex, "blake3_hex", &path)?;
            let sha256 = decode_digest_hex(&entry.sha256_hex, "sha256_hex", &path)?;

            if let Some(previous) = prev_b3
                && blake3 <= previous
            {
                return Err(RunError::Build(format!(
                    "corrupt digest translation index '{}': entries are unsorted or duplicated",
                    path.display()
                )));
            }
            prev_b3 = Some(blake3);

            if b3_to_sha256.insert(blake3, (sha256, entry.size_bytes)).is_some() {
                return Err(RunError::Build(format!(
                    "corrupt digest translation index '{}': duplicate blake3 key {}",
                    path.display(),
                    entry.blake3_hex
                )));
            }
            if sha256_to_b3.insert(sha256, blake3).is_some() {
                return Err(RunError::Build(format!(
                    "corrupt digest translation index '{}': duplicate sha256 key {}",
                    path.display(),
                    entry.sha256_hex
                )));
            }

            decoded_entries.push(DualDigest {
                blake3,
                sha256,
                size_bytes: entry.size_bytes,
            });
        }

        let actual_integrity = compute_index_integrity(&persisted.schema, &decoded_entries);
        if !bool::from(actual_integrity.ct_eq(&expected_integrity)) {
            return Err(RunError::Build(format!(
                "tampered or corrupt digest translation index '{}': integrity BLAKE3 mismatch (expected {}, computed {})",
                path.display(),
                HEXLOWER.encode(&expected_integrity),
                HEXLOWER.encode(&actual_integrity)
            )));
        }

        Ok(Self {
            path,
            b3_to_sha256,
            sha256_to_b3,
            cache_hits: 0,
            cache_misses: 0,
            bytes_saved_from_sha256: 0,
        })
    }

    /// Create an empty index bound to `path` without touching disk.
    fn empty(path: PathBuf) -> Self {
        Self {
            path,
            b3_to_sha256: BTreeMap::new(),
            sha256_to_b3: BTreeMap::new(),
            cache_hits: 0,
            cache_misses: 0,
            bytes_saved_from_sha256: 0,
        }
    }

    /// Persistence file path backing this index.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of stored `blake3 <-> sha256` translation pairs.
    pub fn len(&self) -> usize {
        self.b3_to_sha256.len()
    }

    /// Returns `true` when no translation entries are cached.
    pub fn is_empty(&self) -> bool {
        self.b3_to_sha256.is_empty()
    }

    /// Snapshot current hit/miss and byte-savings statistics.
    pub fn stats(&self) -> BridgeStats {
        BridgeStats {
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
            entries: self.b3_to_sha256.len(),
            bytes_saved_from_sha256: self.bytes_saved_from_sha256,
        }
    }

    /// Zero-I/O lookup from an internal BLAKE3 digest to its cached SHA-256 digest.
    pub fn get_sha256(&mut self, b3: &[u8; 32]) -> Option<[u8; 32]> {
        if let Some(&(sha256, size_bytes)) = self.b3_to_sha256.get(b3) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            self.bytes_saved_from_sha256 = self.bytes_saved_from_sha256.saturating_add(size_bytes);
            Some(sha256)
        } else {
            self.cache_misses = self.cache_misses.saturating_add(1);
            None
        }
    }

    /// Zero-I/O reverse lookup from an external SHA-256 digest to its internal BLAKE3 digest.
    pub fn get_blake3(&self, sha256: &[u8; 32]) -> Option<[u8; 32]> {
        self.sha256_to_b3.get(sha256).copied()
    }

    /// Read-only lookup of a cached [`DualDigest`] by BLAKE3 digest without mutating counters.
    pub fn get_dual(&self, b3: &[u8; 32]) -> Option<DualDigest> {
        self.b3_to_sha256.get(b3).map(|&(sha256, size_bytes)| DualDigest {
            blake3: *b3,
            sha256,
            size_bytes,
        })
    }

    /// Resolve the SHA-256 digest for `expected_b3`, serving immediately from memory on a cache
    /// hit (zero disk I/O) or streaming `blob_path` once via [`dual_hash_file_single_pass`] on a
    /// cache miss.
    ///
    /// Fails closed with [`RunError::Build`] if the blob's actual BLAKE3 digest does not equal
    /// `expected_b3` or if a conflicting bidirectional mapping already exists.
    pub fn get_or_compute_sha256(&mut self, expected_b3: &[u8; 32], blob_path: &Path) -> Result<DualDigest, RunError> {
        if let Some(&(sha256, size_bytes)) = self.b3_to_sha256.get(expected_b3) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            self.bytes_saved_from_sha256 = self.bytes_saved_from_sha256.saturating_add(size_bytes);
            return Ok(DualDigest {
                blake3: *expected_b3,
                sha256,
                size_bytes,
            });
        }

        self.cache_misses = self.cache_misses.saturating_add(1);
        let actual = dual_hash_file_single_pass(blob_path)?;

        if !bool::from(actual.blake3.ct_eq(expected_b3)) {
            return Err(RunError::Build(format!(
                "BLAKE3 digest mismatch while translating '{}': expected {}, actual {}",
                blob_path.display(),
                HEXLOWER.encode(expected_b3),
                actual.blake3_hex()
            )));
        }

        if let Some(&existing_b3) = self.sha256_to_b3.get(&actual.sha256)
            && existing_b3 != actual.blake3
        {
            return Err(RunError::Build(format!(
                "conflicting SHA-256 mapping for {}: already bound to blake3 {}, refused {}",
                actual.sha256_hex(),
                HEXLOWER.encode(&existing_b3),
                actual.blake3_hex()
            )));
        }

        self.b3_to_sha256.insert(actual.blake3, (actual.sha256, actual.size_bytes));
        self.sha256_to_b3.insert(actual.sha256, actual.blake3);

        Ok(actual)
    }

    /// Atomically persist the translation index to disk via a sibling temporary file + `fs::rename`
    /// with a BLAKE3 integrity checksum covering the entire payload.
    pub fn save(&self) -> Result<(), RunError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                RunError::Internal(format!(
                    "failed to create parent directory '{}' for digest translation index: {err}",
                    parent.display()
                ))
            })?;
        }

        let mut digests = Vec::with_capacity(self.b3_to_sha256.len());
        let mut entries = Vec::with_capacity(self.b3_to_sha256.len());
        for (&blake3, &(sha256, size_bytes)) in &self.b3_to_sha256 {
            let dual = DualDigest {
                blake3,
                sha256,
                size_bytes,
            };
            entries.push(PersistedEntry {
                blake3_hex: dual.blake3_hex(),
                sha256_hex: dual.sha256_hex(),
                size_bytes,
            });
            digests.push(dual);
        }

        let integrity = compute_index_integrity(DIGEST_TRANSLATION_INDEX_SCHEMA_V1, &digests);
        let file_payload = PersistedIndexFile {
            schema: DIGEST_TRANSLATION_INDEX_SCHEMA_V1.to_owned(),
            entries,
            integrity_blake3_hex: HEXLOWER.encode(&integrity),
        };

        let encoded = serde_json::to_vec(&file_payload).map_err(|err| {
            RunError::Internal(format!("failed to serialize digest translation index '{}': {err}", self.path.display()))
        })?;

        let tmp_path = sibling_temp_path(&self.path);
        let write_result = (|| -> io::Result<()> {
            let mut tmp_file = File::create(&tmp_path)?;
            tmp_file.write_all(&encoded)?;
            tmp_file.sync_all()?;
            drop(tmp_file);
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(RunError::Internal(format!(
                "failed to atomically persist digest translation index '{}': {err}",
                self.path.display()
            )));
        }

        Ok(())
    }
}

/// Compute the domain-separated BLAKE3 integrity digest over the schema and ordered entries.
fn compute_index_integrity(schema: &str, entries: &[DualDigest]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(INDEX_INTEGRITY_CONTEXT);
    hasher.update(&(schema.len() as u64).to_le_bytes());
    hasher.update(schema.as_bytes());
    hasher.update(&(entries.len() as u64).to_le_bytes());
    for entry in entries {
        hasher.update(&entry.blake3);
        hasher.update(&entry.sha256);
        hasher.update(&entry.size_bytes.to_le_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// Decode a strict 64-character lowercase hex string into a 32-byte digest.
fn decode_digest_hex(raw: &str, field_name: &str, path: &Path) -> Result<[u8; 32], RunError> {
    if raw.len() != DIGEST_HEX_LEN {
        return Err(RunError::Build(format!(
            "corrupt digest translation index '{}': field '{field_name}' has length {} (expected {DIGEST_HEX_LEN})",
            path.display(),
            raw.len()
        )));
    }
    let decoded = HEXLOWER.decode(raw.as_bytes()).map_err(|err| {
        RunError::Build(format!(
            "corrupt digest translation index '{}': field '{field_name}' is not valid lowercase hex: {err}",
            path.display()
        ))
    })?;
    decoded.try_into().map_err(|_| {
        RunError::Build(format!(
            "corrupt digest translation index '{}': field '{field_name}' did not decode to {DIGEST_LEN_BYTES} bytes",
            path.display()
        ))
    })
}

/// Construct a unique sibling temporary path in the same directory as `target` for atomic rename.
fn sibling_temp_path(target: &Path) -> PathBuf {
    let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target.file_name().and_then(|name| name.to_str()).unwrap_or("digest-index");
    let tmp_name = format!(".{file_name}.{pid}.{nonce}.tmp");
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_hash_file_single_pass_matches_independent_blake3_and_sha256() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Span multiple 128 KiB streaming chunks plus a non-aligned tail.
        let payload_len = SINGLE_PASS_BUFFER_BYTES * 3 + 1337;
        let payload: Vec<u8> =
            (0..payload_len).map(|i| (i.wrapping_mul(73).wrapping_add(19) ^ (i >> 6)) as u8).collect();
        let blob_path = dir.path().join("multi-chunk.bin");
        fs::write(&blob_path, &payload).expect("write blob");

        let dual = dual_hash_file_single_pass(&blob_path).expect("single-pass dual hash");
        let expected_b3: [u8; 32] = *blake3::hash(&payload).as_bytes();
        let expected_sha256: [u8; 32] = Sha256::digest(&payload).into();

        assert_eq!(dual.blake3, expected_b3);
        assert_eq!(dual.sha256, expected_sha256);
        assert_eq!(dual.size_bytes, payload.len() as u64);
        assert_eq!(dual.blake3_hex(), HEXLOWER.encode(&expected_b3));
        assert_eq!(dual.sha256_hex(), HEXLOWER.encode(&expected_sha256));
        assert_eq!(dual.sha256_sri(), format!("sha256-{}", BASE64.encode(&expected_sha256)));
        assert_eq!(
            dual.nix_nar_hash_line(),
            format!("NarHash: sha256:{}", nix_compat::nixbase32::encode(&expected_sha256))
        );
        assert_eq!(dual.oci_digest(), format!("sha256:{}", HEXLOWER.encode(&expected_sha256)));

        // Also verify empty (0-byte) blob edge case.
        let empty_path = dir.path().join("empty.bin");
        fs::write(&empty_path, b"").expect("write empty blob");
        let empty_dual = dual_hash_file_single_pass(&empty_path).expect("hash empty blob");
        assert_eq!(empty_dual.blake3, *blake3::hash(b"").as_bytes());
        assert_eq!(empty_dual.sha256, <[u8; 32]>::from(Sha256::digest(b"")));
        assert_eq!(empty_dual.size_bytes, 0);
    }

    #[test]
    fn cold_miss_then_warm_hit_works_without_disk_io() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("bridge-index.json");
        let blob_path = dir.path().join("artifact.nar");
        let payload = vec![0x5a_u8; 256 * 1024 + 42];
        fs::write(&blob_path, &payload).expect("write blob");

        let expected_b3: [u8; 32] = *blake3::hash(&payload).as_bytes();
        let expected_sha256: [u8; 32] = Sha256::digest(&payload).into();

        let mut index = DigestTranslationIndex::load_or_new(&index_path).expect("init empty index");
        assert!(index.is_empty());

        // Cold path: cache miss, computes both digests in a single pass.
        let first = index.get_or_compute_sha256(&expected_b3, &blob_path).expect("cold dual hash");
        assert_eq!(first.blake3, expected_b3);
        assert_eq!(first.sha256, expected_sha256);
        assert_eq!(first.size_bytes, payload.len() as u64);
        assert_eq!(
            index.stats(),
            BridgeStats {
                cache_hits: 0,
                cache_misses: 1,
                entries: 1,
                bytes_saved_from_sha256: 0,
            }
        );

        // Delete the blob file on disk to prove the warm lookup performs zero file I/O.
        fs::remove_file(&blob_path).expect("remove blob");
        assert!(!blob_path.exists());

        let second = index.get_or_compute_sha256(&expected_b3, &blob_path).expect("warm cache hit must not touch disk");
        assert_eq!(second, first);
        assert_eq!(
            index.stats(),
            BridgeStats {
                cache_hits: 1,
                cache_misses: 1,
                entries: 1,
                bytes_saved_from_sha256: payload.len() as u64,
            }
        );

        // Direct O(1) bidirectional lookups also succeed with zero disk I/O.
        assert_eq!(index.get_sha256(&expected_b3), Some(expected_sha256));
        assert_eq!(index.get_blake3(&expected_sha256), Some(expected_b3));
        assert_eq!(
            index.stats(),
            BridgeStats {
                cache_hits: 2,
                cache_misses: 1,
                entries: 1,
                bytes_saved_from_sha256: (payload.len() as u64) * 2,
            }
        );
    }

    #[test]
    fn persist_reload_and_reject_one_byte_tampering_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("nested").join("digest-bridge.json");

        let mut index = DigestTranslationIndex::load_or_new(&index_path).expect("new index");
        let mut expected = Vec::new();
        for i in 0_u8..4 {
            let blob_path = dir.path().join(format!("blob-{i}.bin"));
            let data = vec![i.wrapping_mul(37).wrapping_add(11); (i as usize + 1) * 1024];
            fs::write(&blob_path, &data).expect("write blob");
            let b3 = *blake3::hash(&data).as_bytes();
            let dual = index.get_or_compute_sha256(&b3, &blob_path).expect("compute dual");
            expected.push(dual);
            fs::remove_file(&blob_path).expect("remove blob");
        }

        index.save().expect("atomic save");
        assert!(index_path.exists());

        // Reload into a fresh index and verify every bidirectional mapping survives without blobs.
        let mut reloaded = DigestTranslationIndex::load_or_new(&index_path).expect("reload index");
        assert_eq!(reloaded.len(), expected.len());
        for dual in &expected {
            assert_eq!(reloaded.get_sha256(&dual.blake3), Some(dual.sha256));
            assert_eq!(reloaded.get_blake3(&dual.sha256), Some(dual.blake3));
            let missing_blob = dir.path().join("does-not-exist.bin");
            let hit = reloaded
                .get_or_compute_sha256(&dual.blake3, &missing_blob)
                .expect("reloaded warm hit without disk I/O");
            assert_eq!(hit, *dual);
        }

        // Tamper 1 byte inside the persisted index file (both in payload data and integrity hex)
        // and confirm load_or_new rejects every tampered variant fail-closed.
        let original_bytes = fs::read(&index_path).expect("read persisted index");
        let original_text = String::from_utf8(original_bytes.clone()).expect("valid utf8 json");

        // 1. Flip a hex digit inside the first entry's sha256_hex (stays valid lowercase hex!).
        let sha_key = "\"sha256_hex\":\"";
        let sha_pos = original_text.find(sha_key).expect("sha256_hex field") + sha_key.len();
        let mut tampered_hex = original_bytes.clone();
        tampered_hex[sha_pos] = if tampered_hex[sha_pos] == b'0' { b'1' } else { b'0' };
        let tampered_hex_path = dir.path().join("tampered-hex.json");
        fs::write(&tampered_hex_path, &tampered_hex).expect("write tampered hex file");
        let err =
            DigestTranslationIndex::load_or_new(&tampered_hex_path).expect_err("tampered sha256_hex must fail closed");
        assert!(matches!(err, RunError::Build(_)), "expected RunError::Build, got {err:?}");

        // 2. Flip a digit in the integrity_blake3_hex checksum itself (stays valid lowercase hex!).
        let integrity_key = "\"integrity_blake3_hex\":\"";
        let integrity_pos = original_text.find(integrity_key).expect("integrity field") + integrity_key.len();
        let mut tampered_checksum = original_bytes.clone();
        tampered_checksum[integrity_pos] = if tampered_checksum[integrity_pos] == b'a' {
            b'b'
        } else {
            b'a'
        };
        let tampered_checksum_path = dir.path().join("tampered-checksum.json");
        fs::write(&tampered_checksum_path, &tampered_checksum).expect("write tampered checksum");
        let err = DigestTranslationIndex::load_or_new(&tampered_checksum_path)
            .expect_err("tampered integrity checksum must fail closed");
        assert!(matches!(err, RunError::Build(_)), "expected RunError::Build, got {err:?}");

        // 3. Flip a digit in size_bytes (remains valid JSON integer!).
        let size_key = "\"size_bytes\":";
        let size_pos = original_text.find(size_key).expect("size_bytes field") + size_key.len();
        let mut tampered_size = original_bytes;
        tampered_size[size_pos] = if tampered_size[size_pos] == b'1' { b'2' } else { b'1' };
        let tampered_size_path = dir.path().join("tampered-size.json");
        fs::write(&tampered_size_path, &tampered_size).expect("write tampered size");
        let err =
            DigestTranslationIndex::load_or_new(&tampered_size_path).expect_err("tampered size_bytes must fail closed");
        assert!(matches!(err, RunError::Build(_)), "expected RunError::Build, got {err:?}");
    }

    #[test]
    fn mismatched_expected_blake3_fails_closed_with_build_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("index.json");
        let blob_path = dir.path().join("corrupt.bin");
        fs::write(&blob_path, b"actual on-disk content").expect("write blob");

        let wrong_expected_b3 = *blake3::hash(b"different expected content").as_bytes();
        let mut index = DigestTranslationIndex::load_or_new(&index_path).expect("init index");

        let err = index
            .get_or_compute_sha256(&wrong_expected_b3, &blob_path)
            .expect_err("mismatched BLAKE3 must fail closed");
        assert!(matches!(err, RunError::Build(_)), "expected RunError::Build, got {err:?}");
        assert!(err.message().contains("BLAKE3 digest mismatch"), "unexpected error message: {}", err.message());
        // Must not pollute the translation maps on mismatch.
        assert!(index.is_empty());
        assert_eq!(index.get_dual(&wrong_expected_b3), None);
    }

    #[test]
    fn benchmark_blake3_vs_sha256_reports_valid_live_throughput() {
        let size_bytes = 2 * 1024 * 1024;
        let report = benchmark_blake3_vs_sha256(size_bytes);
        assert_eq!(report.size_bytes, size_bytes);
        assert!(report.blake3_ms > 0.0 && report.blake3_ms.is_finite());
        assert!(report.sha256_ms > 0.0 && report.sha256_ms.is_finite());
        assert!(report.blake3_mibs > 0.0 && report.blake3_mibs.is_finite());
        assert!(report.sha256_mibs > 0.0 && report.sha256_mibs.is_finite());
        assert!(report.blake3_vs_sha256_speedup > 0.0 && report.blake3_vs_sha256_speedup.is_finite());

        // Zero-byte benchmark must never produce NaN or Inf.
        let zero_report = benchmark_blake3_vs_sha256(0);
        assert_eq!(zero_report.size_bytes, 0);
        assert!(zero_report.blake3_mibs.is_finite());
        assert!(zero_report.sha256_mibs.is_finite());
        assert!(zero_report.blake3_vs_sha256_speedup.is_finite());
    }
}
