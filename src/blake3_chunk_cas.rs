//! Upgrade #7: Chunk-granularity `.cas/` deduplication reusing 16 KiB BLAKE3 leaf digests.
//!
//! Large build artifacts (binaries, archives, model weights, rootfs images) frequently share
//! over 90% of their 16 KiB slices across incremental revisions. [`ChunkedCasStore`] splits files
//! into fixed [`CAS_CHUNK_BYTES`] (16 KiB — identical to Bao chunk groups) slices in a single
//! streaming pass, computes both each chunk's BLAKE3 digest and the full-file BLAKE3 root
//! digest simultaneously, deduplicates chunks on disk under `chunks/<first2>/<next2>/<hex>`,
//! and records an atomic JSON [`ChunkedArtifactRecipe`] under `recipes/<root_hex>.json`.
//!
//! Reconstruction via [`ChunkedCasStore::get_file`] is strictly fail-closed: every chunk's
//! BLAKE3 digest AND the reconstructed file's overall BLAKE3 root digest are verified against
//! the recipe before the sibling temporary file is atomically renamed onto `dest`. Any missing
//! or tampered chunk aborts without creating or modifying `dest`.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Chunk granularity in bytes (16 KiB — identical to Bao chunk groups).
pub const CAS_CHUNK_BYTES: usize = 16 * 1024;

/// Canonical length of a lowercase hexadecimal BLAKE3-256 digest.
const BLAKE3_HEX_LEN: usize = 64;

/// Monotonic counter for unique sibling temporary filenames during atomic writes.
static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Persistent recipe describing how to reconstruct an artifact from deduplicated 16 KiB chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkedArtifactRecipe {
    /// Lowercase 64-hex BLAKE3 digest of the complete reconstructed file.
    pub root_blake3: String,
    /// Exact total byte length of the reconstructed file.
    pub total_bytes: u64,
    /// Chunk size in bytes used to split the artifact (normally [`CAS_CHUNK_BYTES`]).
    pub chunk_size: usize,
    /// Ordered list of lowercase 64-hex BLAKE3 digests for each chunk.
    pub chunk_hashes: Vec<String>,
}

/// Result summary returned by [`ChunkedCasStore::put_file`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkedPutReport {
    /// Lowercase 64-hex BLAKE3 digest of the stored file.
    pub root_blake3: String,
    /// Total logical bytes read from the source file.
    pub total_bytes: u64,
    /// Total number of chunks in the recipe.
    pub total_chunks: usize,
    /// Number of new unique chunks physically written to disk during this put.
    pub new_chunks_written: usize,
    /// Number of chunks already present on disk with the expected size and reused without rewrite.
    pub reused_chunks: usize,
    /// Physical bytes written for newly stored chunks during this put.
    pub new_physical_bytes: u64,
    /// Logical bytes avoided on disk by reusing existing chunks during this put.
    pub dedup_saved_bytes: u64,
}

/// Aggregate storage and deduplication statistics for a [`ChunkedCasStore`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkedCasStats {
    /// Number of recipes stored under `recipes/`.
    pub recipe_count: usize,
    /// Number of unique chunk files stored under `chunks/`.
    pub unique_chunks: usize,
    /// Sum of `total_bytes` across all stored recipes.
    pub logical_bytes: u64,
    /// Sum of physical file sizes across all unique chunk files on disk.
    pub physical_chunk_bytes: u64,
    /// `logical_bytes / physical_chunk_bytes` (`1.0` when both are zero).
    pub dedup_ratio: f64,
}

/// Content-addressed chunk store with 16 KiB BLAKE3 deduplication and fail-closed verification.
#[derive(Debug, Clone)]
pub struct ChunkedCasStore {
    root: PathBuf,
}

impl ChunkedCasStore {
    /// Create a [`ChunkedCasStore`] rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Return the store root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the `chunks/` directory under this store root.
    #[must_use]
    pub fn chunks_dir(&self) -> PathBuf {
        self.root.join("chunks")
    }

    /// Return the `recipes/` directory under this store root.
    #[must_use]
    pub fn recipes_dir(&self) -> PathBuf {
        self.root.join("recipes")
    }

    /// Resolve the canonical sharded path `chunks/<first2>/<next2>/<hex>` for a validated hex digest.
    pub fn chunk_path(&self, chunk_hex: &str) -> Result<PathBuf, RunError> {
        validate_blake3_hex(chunk_hex, "chunk digest")?;
        Ok(self
            .chunks_dir()
            .join(&chunk_hex[0..2])
            .join(&chunk_hex[2..4])
            .join(chunk_hex))
    }

    /// Resolve the canonical path `recipes/<root_hex>.json` for a validated hex digest.
    pub fn recipe_path(&self, root_hex: &str) -> Result<PathBuf, RunError> {
        validate_blake3_hex(root_hex, "root digest")?;
        Ok(self.recipes_dir().join(format!("{root_hex}.json")))
    }

    /// Return whether a chunk file currently exists at its canonical sharded path.
    pub fn has_chunk(&self, chunk_hex: &str) -> Result<bool, RunError> {
        Ok(self.chunk_path(chunk_hex)?.is_file())
    }

    /// Read and validate a stored [`ChunkedArtifactRecipe`] by root BLAKE3 hex digest.
    pub fn read_recipe(&self, root_hex: &str) -> Result<ChunkedArtifactRecipe, RunError> {
        validate_blake3_hex(root_hex, "root digest")?;
        let path = self.recipe_path(root_hex)?;
        let raw = fs::read_to_string(&path).map_err(|err| {
            RunError::Build(format!(
                "failed to read chunked CAS recipe {}: {err}",
                path.display()
            ))
        })?;
        let recipe: ChunkedArtifactRecipe = serde_json::from_str(&raw).map_err(|err| {
            RunError::Build(format!(
                "corrupt chunked CAS recipe {}: {err}",
                path.display()
            ))
        })?;
        validate_recipe_invariants(&recipe, Some(root_hex), &path)?;
        Ok(recipe)
    }

    /// Remove a stored recipe by root BLAKE3 hex digest. Returns `true` if the recipe existed.
    pub fn delete_recipe(&self, root_hex: &str) -> Result<bool, RunError> {
        let path = self.recipe_path(root_hex)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(RunError::Internal(format!(
                "failed to delete chunked CAS recipe {}: {err}",
                path.display()
            ))),
        }
    }

    /// Ingest `src` into the store in a single streaming pass over [`CAS_CHUNK_BYTES`] slices.
    ///
    /// Each 16 KiB slice is hashed with BLAKE3 while updating the full-file root hasher.
    /// Existing chunks that already match their expected byte length are reused without disk writes;
    /// new chunks and the final recipe JSON are written atomically via sibling temp + rename.
    pub fn put_file(&self, src: &Path) -> Result<ChunkedPutReport, RunError> {
        let mut reader = File::open(src).map_err(|err| {
            RunError::Internal(format!(
                "failed to open source file {} for chunked CAS put: {err}",
                src.display()
            ))
        })?;

        let mut root_hasher = blake3::Hasher::new();
        let mut chunk_hashes = Vec::new();
        let mut buf = vec![0u8; CAS_CHUNK_BYTES];

        let mut total_bytes: u64 = 0;
        let mut new_chunks_written: usize = 0;
        let mut reused_chunks: usize = 0;
        let mut new_physical_bytes: u64 = 0;
        let mut dedup_saved_bytes: u64 = 0;

        loop {
            let filled = read_full_chunk(&mut reader, &mut buf).map_err(|err| {
                RunError::Internal(format!(
                    "failed to read source file {} during chunked CAS put: {err}",
                    src.display()
                ))
            })?;
            if filled == 0 {
                break;
            }

            let slice = &buf[..filled];
            root_hasher.update(slice);

            let chunk_hex = blake3::hash(slice).to_hex().to_string();
            let chunk_path = self.chunk_path(&chunk_hex)?;
            let slice_len_u64 = u64::try_from(filled).map_err(|err| {
                RunError::Internal(format!("chunk size overflow converting {filled}: {err}"))
            })?;

            total_bytes = total_bytes.checked_add(slice_len_u64).ok_or_else(|| {
                RunError::Internal("source file byte length overflowed u64".to_owned())
            })?;

            if chunk_exists_with_expected_size(&chunk_path, slice_len_u64) {
                reused_chunks = reused_chunks.saturating_add(1);
                dedup_saved_bytes = dedup_saved_bytes.saturating_add(slice_len_u64);
            } else {
                write_bytes_atomic(&chunk_path, slice)?;
                new_chunks_written = new_chunks_written.saturating_add(1);
                new_physical_bytes = new_physical_bytes.saturating_add(slice_len_u64);
            }

            chunk_hashes.push(chunk_hex);
        }

        let root_blake3 = root_hasher.finalize().to_hex().to_string();
        let total_chunks = chunk_hashes.len();
        let recipe = ChunkedArtifactRecipe {
            root_blake3: root_blake3.clone(),
            total_bytes,
            chunk_size: CAS_CHUNK_BYTES,
            chunk_hashes,
        };

        let recipe_bytes = serde_json::to_vec_pretty(&recipe).map_err(|err| {
            RunError::Internal(format!(
                "failed to serialize chunked CAS recipe for {root_blake3}: {err}"
            ))
        })?;
        let recipe_path = self.recipe_path(&root_blake3)?;
        write_bytes_atomic(&recipe_path, &recipe_bytes)?;

        Ok(ChunkedPutReport {
            root_blake3,
            total_bytes,
            total_chunks,
            new_chunks_written,
            reused_chunks,
            new_physical_bytes,
            dedup_saved_bytes,
        })
    }

    /// Reconstruct the artifact identified by `root_hex` into `dest`.
    ///
    /// Streams every chunk into a sibling temporary file, verifies **every individual chunk's**
    /// BLAKE3 digest AND the reconstructed file's **overall BLAKE3 root digest** (plus exact byte
    /// length), and only then atomically renames the temporary file to `dest`. If any chunk is
    /// missing or tampered, the temporary file is removed and `dest` is never created or modified.
    pub fn get_file(&self, root_hex: &str, dest: &Path) -> Result<u64, RunError> {
        let recipe = self.read_recipe(root_hex)?;

        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                RunError::Internal(format!(
                    "failed to create destination directory {}: {err}",
                    parent.display()
                ))
            })?;
        }

        let tmp_path = sibling_temp_path(dest);
        let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
        let mut out_file = File::create(&tmp_path).map_err(|err| {
            RunError::Internal(format!(
                "failed to create temporary reconstruction file {}: {err}",
                tmp_path.display()
            ))
        })?;

        let mut root_hasher = blake3::Hasher::new();
        let mut written_bytes: u64 = 0;
        let chunk_count = recipe.chunk_hashes.len();

        for (index, expected_chunk_hex) in recipe.chunk_hashes.iter().enumerate() {
            let chunk_path = self.chunk_path(expected_chunk_hex)?;
            let chunk_bytes = fs::read(&chunk_path).map_err(|err| {
                RunError::Build(format!(
                    "missing or unreadable CAS chunk #{index} ({expected_chunk_hex}) for {root_hex}: {err}"
                ))
            })?;

            let expected_len = expected_chunk_len(&recipe, index, chunk_count)?;
            if chunk_bytes.len() != expected_len {
                return Err(RunError::Build(format!(
                    "CAS chunk #{index} ({expected_chunk_hex}) size mismatch for {root_hex}: expected {expected_len} bytes, got {} bytes",
                    chunk_bytes.len()
                )));
            }

            let actual_chunk_hex = blake3::hash(&chunk_bytes).to_hex().to_string();
            if actual_chunk_hex != *expected_chunk_hex {
                return Err(RunError::Build(format!(
                    "CAS chunk #{index} integrity failure for {root_hex}: expected BLAKE3 {expected_chunk_hex}, got {actual_chunk_hex}"
                )));
            }

            root_hasher.update(&chunk_bytes);
            out_file.write_all(&chunk_bytes).map_err(|err| {
                RunError::Internal(format!(
                    "failed to write reconstructed chunk #{index} to {}: {err}",
                    tmp_path.display()
                ))
            })?;

            let len_u64 = u64::try_from(chunk_bytes.len()).map_err(|err| {
                RunError::Internal(format!("chunk byte length conversion failed: {err}"))
            })?;
            written_bytes = written_bytes.checked_add(len_u64).ok_or_else(|| {
                RunError::Internal("reconstructed file length overflowed u64".to_owned())
            })?;
        }

        if written_bytes != recipe.total_bytes {
            return Err(RunError::Build(format!(
                "reconstructed byte count mismatch for {root_hex}: expected {}, got {written_bytes}",
                recipe.total_bytes
            )));
        }

        let actual_root_hex = root_hasher.finalize().to_hex().to_string();
        if actual_root_hex != root_hex {
            return Err(RunError::Build(format!(
                "reconstructed artifact root BLAKE3 mismatch: expected {root_hex}, got {actual_root_hex}"
            )));
        }

        out_file.flush().map_err(|err| {
            RunError::Internal(format!(
                "failed to flush reconstructed file {}: {err}",
                tmp_path.display()
            ))
        })?;
        drop(out_file);

        fs::rename(&tmp_path, dest).map_err(|err| {
            RunError::Internal(format!(
                "failed to atomically move reconstructed file {} -> {}: {err}",
                tmp_path.display(),
                dest.display()
            ))
        })?;
        tmp_guard.disarm();

        Ok(written_bytes)
    }

    /// Compute aggregate recipe count, unique chunk count, logical/physical bytes, and dedup ratio.
    pub fn stats(&self) -> Result<ChunkedCasStats, RunError> {
        let recipes = self.load_all_recipes()?;
        let recipe_count = recipes.len();
        let mut logical_bytes: u64 = 0;
        for recipe in &recipes {
            logical_bytes = logical_bytes.saturating_add(recipe.total_bytes);
        }

        let mut unique_chunks: usize = 0;
        let mut physical_chunk_bytes: u64 = 0;
        for chunk_path in collect_chunk_files(&self.chunks_dir())? {
            let meta = fs::metadata(&chunk_path).map_err(|err| {
                RunError::Internal(format!(
                    "failed to stat CAS chunk {}: {err}",
                    chunk_path.display()
                ))
            })?;
            unique_chunks = unique_chunks.saturating_add(1);
            physical_chunk_bytes = physical_chunk_bytes.saturating_add(meta.len());
        }

        let dedup_ratio = if physical_chunk_bytes > 0 {
            logical_bytes as f64 / physical_chunk_bytes as f64
        } else if logical_bytes == 0 {
            1.0
        } else {
            0.0
        };

        Ok(ChunkedCasStats {
            recipe_count,
            unique_chunks,
            logical_bytes,
            physical_chunk_bytes,
            dedup_ratio,
        })
    }

    /// Delete orphan chunks in `chunks/` that are not referenced by any recipe in `recipes/`.
    ///
    /// Fails closed if any recipe file cannot be read or parsed so that live chunks are never
    /// mistakenly garbage-collected. Returns the number of unreferenced chunk files removed.
    pub fn gc_unreferenced(&self) -> Result<usize, RunError> {
        let recipes = self.load_all_recipes()?;
        let mut referenced = HashSet::new();
        for recipe in recipes {
            for hash in recipe.chunk_hashes {
                referenced.insert(hash);
            }
        }

        let mut removed: usize = 0;
        for chunk_path in collect_chunk_files(&self.chunks_dir())? {
            let Some(file_name) = chunk_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !referenced.contains(file_name) {
                match fs::remove_file(&chunk_path) {
                    Ok(()) => {
                        removed = removed.saturating_add(1);
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(RunError::Internal(format!(
                            "failed to remove unreferenced CAS chunk {}: {err}",
                            chunk_path.display()
                        )));
                    }
                }
            }
        }

        prune_empty_chunk_dirs(&self.chunks_dir());
        Ok(removed)
    }

    /// Load and validate every recipe currently stored in `recipes/`.
    fn load_all_recipes(&self) -> Result<Vec<ChunkedArtifactRecipe>, RunError> {
        let recipes_dir = self.recipes_dir();
        if !recipes_dir.exists() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&recipes_dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to list chunked CAS recipes directory {}: {err}",
                recipes_dir.display()
            ))
        })?;

        let mut recipes = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                RunError::Internal(format!(
                    "failed to read recipe directory entry in {}: {err}",
                    recipes_dir.display()
                ))
            })?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if is_temp_file_name(name) {
                continue;
            }
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            if !path.is_file() {
                continue;
            }
            let raw = fs::read_to_string(&path).map_err(|err| {
                RunError::Build(format!(
                    "failed to read chunked CAS recipe {}: {err}",
                    path.display()
                ))
            })?;
            let recipe: ChunkedArtifactRecipe = serde_json::from_str(&raw).map_err(|err| {
                RunError::Build(format!(
                    "corrupt chunked CAS recipe {}: {err}",
                    path.display()
                ))
            })?;
            validate_recipe_invariants(&recipe, Some(stem), &path)?;
            recipes.push(recipe);
        }

        Ok(recipes)
    }
}

/// Guard that removes a temporary file on drop unless disarmed after atomic rename.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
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

/// Validate that `hex` is a canonical 64-character lowercase hexadecimal BLAKE3 digest.
fn validate_blake3_hex(hex: &str, label: &str) -> Result<(), RunError> {
    if hex.len() != BLAKE3_HEX_LEN
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(RunError::Build(format!(
            "invalid {label}: expected {BLAKE3_HEX_LEN} lowercase hex characters, got {hex:?}"
        )));
    }
    Ok(())
}

/// Validate internal structural invariants of a [`ChunkedArtifactRecipe`].
fn validate_recipe_invariants(
    recipe: &ChunkedArtifactRecipe,
    expected_root_hex: Option<&str>,
    path: &Path,
) -> Result<(), RunError> {
    validate_blake3_hex(&recipe.root_blake3, "recipe root_blake3")?;
    if let Some(expected) = expected_root_hex
        && recipe.root_blake3 != expected
    {
        return Err(RunError::Build(format!(
            "recipe {} root_blake3 mismatch: filename expects {expected}, body has {}",
            path.display(),
            recipe.root_blake3
        )));
    }
    if recipe.chunk_size == 0 {
        return Err(RunError::Build(format!(
            "recipe {} has invalid chunk_size 0",
            path.display()
        )));
    }
    let chunk_size_u64 = u64::try_from(recipe.chunk_size).map_err(|err| {
        RunError::Build(format!(
            "recipe {} chunk_size conversion failed: {err}",
            path.display()
        ))
    })?;
    let expected_chunks_u64 = if recipe.total_bytes == 0 {
        0
    } else {
        recipe.total_bytes.div_ceil(chunk_size_u64)
    };
    let actual_chunks_u64 = u64::try_from(recipe.chunk_hashes.len()).map_err(|err| {
        RunError::Build(format!(
            "recipe {} chunk count conversion failed: {err}",
            path.display()
        ))
    })?;
    if actual_chunks_u64 != expected_chunks_u64 {
        return Err(RunError::Build(format!(
            "recipe {} chunk count mismatch: total_bytes={} and chunk_size={} imply {expected_chunks_u64} chunks, got {actual_chunks_u64}",
            path.display(),
            recipe.total_bytes,
            recipe.chunk_size
        )));
    }
    for (idx, chunk_hex) in recipe.chunk_hashes.iter().enumerate() {
        validate_blake3_hex(chunk_hex, &format!("recipe chunk_hashes[{idx}]"))?;
    }
    Ok(())
}

/// Compute the exact expected byte length of chunk `index` within `recipe`.
fn expected_chunk_len(
    recipe: &ChunkedArtifactRecipe,
    index: usize,
    chunk_count: usize,
) -> Result<usize, RunError> {
    if chunk_count == 0 || index >= chunk_count {
        return Err(RunError::Build(format!(
            "chunk index {index} out of bounds for chunk count {chunk_count}"
        )));
    }
    if index + 1 < chunk_count {
        return Ok(recipe.chunk_size);
    }
    let chunk_size_u64 = u64::try_from(recipe.chunk_size).map_err(|err| {
        RunError::Build(format!("chunk_size conversion overflow: {err}"))
    })?;
    let rem = recipe.total_bytes % chunk_size_u64;
    if rem == 0 {
        Ok(recipe.chunk_size)
    } else {
        usize::try_from(rem).map_err(|err| {
            RunError::Build(format!("final chunk length conversion overflow: {err}"))
        })
    }
}

/// Fill `buf` up to `buf.len()` bytes unless EOF is reached earlier.
fn read_full_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// Check whether `path` is an existing regular file with exact byte size `expected_size`.
fn chunk_exists_with_expected_size(path: &Path, expected_size: u64) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == expected_size)
}

/// Construct a unique sibling temporary path in the same directory as `target`.
fn sibling_temp_path(target: &Path) -> PathBuf {
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("chunk");
    let tmp_name = format!(".{base_name}.tmp.{pid}.{seq}");
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Identify temporary staging files created by atomic writes.
fn is_temp_file_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(".tmp.")
}

/// Atomically write `bytes` to `target` via a sibling temporary file and rename.
fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!(
                "failed to create CAS parent directory {}: {err}",
                parent.display()
            ))
        })?;
    }

    let tmp_path = sibling_temp_path(target);
    let mut guard = TempFileGuard::new(tmp_path.clone());
    let mut file = File::create(&tmp_path).map_err(|err| {
        RunError::Internal(format!(
            "failed to create CAS temp file {}: {err}",
            tmp_path.display()
        ))
    })?;
    file.write_all(bytes).map_err(|err| {
        RunError::Internal(format!(
            "failed to write CAS temp file {}: {err}",
            tmp_path.display()
        ))
    })?;
    file.flush().map_err(|err| {
        RunError::Internal(format!(
            "failed to flush CAS temp file {}: {err}",
            tmp_path.display()
        ))
    })?;
    drop(file);

    fs::rename(&tmp_path, target).map_err(|err| {
        RunError::Internal(format!(
            "failed to atomically rename CAS temp file {} -> {}: {err}",
            tmp_path.display(),
            target.display()
        ))
    })?;
    guard.disarm();
    Ok(())
}

/// Recursively collect all non-temporary chunk files under `chunks_dir`.
fn collect_chunk_files(chunks_dir: &Path) -> Result<Vec<PathBuf>, RunError> {
    if !chunks_dir.exists() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    let mut stack = vec![chunks_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|err| {
            RunError::Internal(format!(
                "failed to traverse CAS chunks directory {}: {err}",
                dir.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                RunError::Internal(format!(
                    "failed to read CAS chunks entry in {}: {err}",
                    dir.display()
                ))
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|err| {
                RunError::Internal(format!(
                    "failed to inspect CAS entry {}: {err}",
                    path.display()
                ))
            })?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !is_temp_file_name(name) {
                    files.push(path);
                }
            }
        }
    }

    Ok(files)
}

/// Best-effort pruning of empty two-level fanout directories under `chunks_dir` after GC.
fn prune_empty_chunk_dirs(chunks_dir: &Path) {
    let Ok(level1_entries) = fs::read_dir(chunks_dir) else {
        return;
    };
    for level1 in level1_entries.flatten() {
        let l1_path = level1.path();
        if !l1_path.is_dir() {
            continue;
        }
        if let Ok(level2_entries) = fs::read_dir(&l1_path) {
            for level2 in level2_entries.flatten() {
                let l2_path = level2.path();
                if l2_path.is_dir() {
                    let _ = fs::remove_dir(&l2_path);
                }
            }
        }
        let _ = fs::remove_dir(&l1_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Deterministically synthesize a pseudo-random byte buffer of `len` bytes.
    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
        for chunk in out.chunks_mut(8) {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let bytes = state.to_le_bytes();
            let copy_len = chunk.len();
            chunk.copy_from_slice(&bytes[..copy_len]);
        }
        out
    }

    #[test]
    fn ten_revisions_4mib_dedup_and_exact_reconstruction() -> Result<(), RunError> {
        let tmp = TempDir::new().expect("tempdir");
        let store = ChunkedCasStore::new(tmp.path().join("cas"));

        let file_size = 4 * 1024 * 1024; // 4 MiB = 256 chunks of 16 KiB
        let expected_chunks = file_size / CAS_CHUNK_BYTES;
        assert_eq!(expected_chunks, 256);

        let base = deterministic_bytes(file_size, 0xA11C_E001);
        let mut revisions: Vec<(String, Vec<u8>)> = Vec::with_capacity(10);

        for rev in 0usize..10 {
            let mut data = base.clone();
            // Mutate a distinct 16 KiB slice for each revision (rev 0 stores base; rev 1..9 mutate distinct slices).
            if rev > 0 {
                let slice_idx = rev * 25; // 25, 50, ..., 225 (all < 256)
                let start = slice_idx * CAS_CHUNK_BYTES;
                let end = start + CAS_CHUNK_BYTES;
                let replacement = deterministic_bytes(CAS_CHUNK_BYTES, 0xBEEF_0000 + rev as u64);
                data[start..end].copy_from_slice(&replacement);
            }

            let src_path = tmp.path().join(format!("artifact_rev_{rev}.bin"));
            fs::write(&src_path, &data).expect("write revision source");

            let report = store.put_file(&src_path)?;
            assert_eq!(report.total_bytes, file_size as u64);
            assert_eq!(report.total_chunks, expected_chunks);
            if rev == 0 {
                assert_eq!(report.new_chunks_written, expected_chunks);
                assert_eq!(report.reused_chunks, 0);
                assert_eq!(report.new_physical_bytes, file_size as u64);
                assert_eq!(report.dedup_saved_bytes, 0);
            } else {
                assert_eq!(report.new_chunks_written, 1);
                assert_eq!(report.reused_chunks, expected_chunks - 1);
                assert_eq!(report.new_physical_bytes, CAS_CHUNK_BYTES as u64);
                assert_eq!(
                    report.dedup_saved_bytes,
                    ((expected_chunks - 1) * CAS_CHUNK_BYTES) as u64
                );
            }

            revisions.push((report.root_blake3, data));
        }

        let stats = store.stats()?;
        assert_eq!(stats.recipe_count, 10);
        assert_eq!(stats.unique_chunks, expected_chunks + 9);
        assert_eq!(stats.logical_bytes, 10 * file_size as u64);
        assert_eq!(
            stats.physical_chunk_bytes,
            ((expected_chunks + 9) * CAS_CHUNK_BYTES) as u64
        );
        // Physical storage must be < 1.15x a single 4 MiB file, and dedup_ratio >= 8.0.
        let physical_vs_single = stats.physical_chunk_bytes as f64 / file_size as f64;
        assert!(
            physical_vs_single < 1.15,
            "expected physical_chunk_bytes < 1.15x single file, got {physical_vs_single:.4}x"
        );
        assert!(
            stats.dedup_ratio >= 8.0,
            "expected dedup_ratio >= 8.0, got {:.4}",
            stats.dedup_ratio
        );

        // Reconstruct every single revision and assert byte-for-byte identity.
        for (rev, (root_hex, expected_bytes)) in revisions.iter().enumerate() {
            let dest_path = tmp.path().join(format!("reconstructed_rev_{rev}.bin"));
            let written = store.get_file(root_hex, &dest_path)?;
            assert_eq!(written, file_size as u64);
            let actual_bytes = fs::read(&dest_path).expect("read reconstructed artifact");
            assert_eq!(
                actual_bytes, *expected_bytes,
                "revision {rev} reconstruction diverged"
            );
        }

        Ok(())
    }

    #[test]
    fn corrupt_chunk_is_rejected_fail_closed_without_writing_dest() -> Result<(), RunError> {
        let tmp = TempDir::new().expect("tempdir");
        let store = ChunkedCasStore::new(tmp.path().join("cas"));

        let data = deterministic_bytes(CAS_CHUNK_BYTES * 4, 0xCAFE_BABE);
        let src_path = tmp.path().join("payload.bin");
        fs::write(&src_path, &data).expect("write payload");

        let report = store.put_file(&src_path)?;
        let recipe = store.read_recipe(&report.root_blake3)?;
        assert_eq!(recipe.chunk_hashes.len(), 4);

        // Corrupt exactly 1 byte inside chunk #2 in chunks/<first2>/<next2>/<hex>.
        let victim_hex = &recipe.chunk_hashes[2];
        let victim_path = store.chunk_path(victim_hex)?;
        let mut corrupted = fs::read(&victim_path).expect("read stored chunk");
        corrupted[512] ^= 0x01;
        fs::write(&victim_path, &corrupted).expect("write corrupted chunk");

        let out_dir = tmp.path().join("out");
        let dest_path = out_dir.join("restored.bin");
        let err = store
            .get_file(&report.root_blake3, &dest_path)
            .expect_err("corrupted chunk must fail closed");
        assert!(
            matches!(err, RunError::Build(_)),
            "expected RunError::Build, got {err:?}"
        );
        assert!(
            err.message().contains("integrity failure"),
            "unexpected error message: {}",
            err.message()
        );
        assert!(
            !dest_path.exists(),
            "dest must not exist after fail-closed integrity rejection"
        );

        // Ensure no leftover staging temp files remain in destination directory.
        let leftover: Vec<_> = fs::read_dir(&out_dir)
            .expect("list out_dir")
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftover.is_empty(),
            "temp staging file leaked on error: {leftover:?}"
        );

        // Also test missing chunk rejection.
        fs::remove_file(&victim_path).expect("delete chunk");
        let err_missing = store
            .get_file(&report.root_blake3, &dest_path)
            .expect_err("missing chunk must fail closed");
        assert!(matches!(err_missing, RunError::Build(_)));
        assert!(!dest_path.exists());

        Ok(())
    }

    #[test]
    fn gc_unreferenced_cleans_only_orphan_chunks_preserving_shared() -> Result<(), RunError> {
        let tmp = TempDir::new().expect("tempdir");
        let store = ChunkedCasStore::new(tmp.path().join("cas"));

        let file_size = CAS_CHUNK_BYTES * 8; // 128 KiB = 8 chunks
        let rev_a = deterministic_bytes(file_size, 0x1111_2222);
        let mut rev_b = rev_a.clone();
        // Modify chunk #3 so rev_a and rev_b share 7 chunks and each has 1 unique chunk.
        let replacement = deterministic_bytes(CAS_CHUNK_BYTES, 0x3333_4444);
        rev_b[3 * CAS_CHUNK_BYTES..4 * CAS_CHUNK_BYTES].copy_from_slice(&replacement);

        let src_a = tmp.path().join("rev_a.bin");
        let src_b = tmp.path().join("rev_b.bin");
        fs::write(&src_a, &rev_a).expect("write rev_a");
        fs::write(&src_b, &rev_b).expect("write rev_b");

        let report_a = store.put_file(&src_a)?;
        let report_b = store.put_file(&src_b)?;
        let recipe_a = store.read_recipe(&report_a.root_blake3)?;
        let recipe_b = store.read_recipe(&report_b.root_blake3)?;

        let orphan_chunk_hex = recipe_a.chunk_hashes[3].clone();
        let shared_chunk_hex = recipe_a.chunk_hashes[0].clone();
        let rev_b_unique_hex = recipe_b.chunk_hashes[3].clone();
        assert_ne!(orphan_chunk_hex, rev_b_unique_hex);

        let before = store.stats()?;
        assert_eq!(before.recipe_count, 2);
        assert_eq!(before.unique_chunks, 9);

        // Delete recipe A and run GC.
        assert!(store.delete_recipe(&report_a.root_blake3)?);
        let removed = store.gc_unreferenced()?;
        assert_eq!(removed, 1, "GC must remove ONLY rev_a's 1 unreferenced chunk");

        assert!(!store.has_chunk(&orphan_chunk_hex)?);
        assert!(store.has_chunk(&shared_chunk_hex)?);
        assert!(store.has_chunk(&rev_b_unique_hex)?);

        let after = store.stats()?;
        assert_eq!(after.recipe_count, 1);
        assert_eq!(after.unique_chunks, 8);

        // Remaining recipe B must still reconstruct cleanly byte-for-byte.
        let out_b = tmp.path().join("restored_b.bin");
        let written = store.get_file(&report_b.root_blake3, &out_b)?;
        assert_eq!(written, file_size as u64);
        assert_eq!(fs::read(&out_b).expect("read restored_b"), rev_b);

        // Deleting recipe B and running GC again must clean up all 8 remaining chunks.
        assert!(store.delete_recipe(&report_b.root_blake3)?);
        assert_eq!(store.gc_unreferenced()?, 8);
        let final_stats = store.stats()?;
        assert_eq!(final_stats.recipe_count, 0);
        assert_eq!(final_stats.unique_chunks, 0);
        assert_eq!(final_stats.physical_chunk_bytes, 0);

        Ok(())
    }

    #[test]
    fn empty_file_and_unaligned_tail_roundtrip_and_heal_truncated_chunk() -> Result<(), RunError> {
        let tmp = TempDir::new().expect("tempdir");
        let store = ChunkedCasStore::new(tmp.path().join("cas"));

        // 1. Empty file roundtrip.
        let empty_src = tmp.path().join("empty.bin");
        fs::write(&empty_src, b"").expect("write empty");
        let empty_rep = store.put_file(&empty_src)?;
        assert_eq!(empty_rep.total_bytes, 0);
        assert_eq!(empty_rep.total_chunks, 0);
        let empty_dst = tmp.path().join("empty_out.bin");
        assert_eq!(store.get_file(&empty_rep.root_blake3, &empty_dst)?, 0);
        assert_eq!(fs::read(&empty_dst).expect("read empty_out"), b"");

        // 2. Unaligned tail (2 full chunks + 137 bytes).
        let unaligned_len = CAS_CHUNK_BYTES * 2 + 137;
        let payload = deterministic_bytes(unaligned_len, 0xDEAD_BEEF);
        let src = tmp.path().join("unaligned.bin");
        fs::write(&src, &payload).expect("write unaligned");
        let rep1 = store.put_file(&src)?;
        assert_eq!(rep1.total_chunks, 3);
        assert_eq!(rep1.new_chunks_written, 3);
        assert_eq!(rep1.reused_chunks, 0);

        // Idempotent re-put reuses all 3 chunks.
        let rep2 = store.put_file(&src)?;
        assert_eq!(rep2.new_chunks_written, 0);
        assert_eq!(rep2.reused_chunks, 3);
        assert_eq!(rep2.dedup_saved_bytes, unaligned_len as u64);

        // Truncate chunk #2 on disk; re-putting must detect wrong size and heal it!
        let recipe = store.read_recipe(&rep1.root_blake3)?;
        let tail_chunk_path = store.chunk_path(&recipe.chunk_hashes[2])?;
        fs::write(&tail_chunk_path, b"short").expect("truncate tail chunk");

        let rep3 = store.put_file(&src)?;
        assert_eq!(rep3.new_chunks_written, 1);
        assert_eq!(rep3.reused_chunks, 2);

        let dst = tmp.path().join("unaligned_out.bin");
        assert_eq!(
            store.get_file(&rep3.root_blake3, &dst)?,
            unaligned_len as u64
        );
        assert_eq!(fs::read(&dst).expect("read unaligned_out"), payload);

        Ok(())
    }
}
