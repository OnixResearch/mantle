//! Pure-Rust deterministic EROFS / `composefs` image manifest & Linux `fs-verity`
//! SHA-256 4 KiB Merkle digest engine backed by Aspen CAS (`/var/lib/kiln-mantle/cas/objects`).
//!
//! Every regular file in a source closure is indexed deterministically, ingested into
//! `<cas_dir>/objects/<b3[0..2]>/<b3>` via O(1) zero-copy hardlink when on the same
//! filesystem (falling back to atomic copy across mount boundaries), and bound to both
//! its BLAKE3 content digest and its Linux `fs/verity` SHA-256 4 KiB Merkle tree root.
//!
//! Verification produces a sealed, unforgeable [`VerifiedComposefsImage`] witness that
//! cannot be constructed, cloned, copied, or defaulted outside [`emit_composefs_manifest`]
//! and [`verify_composefs_manifest`].

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::errors::RunError;

/// Canonical JSON schema version for composefs/EROFS manifests.
pub const COMPOSEFS_MANIFEST_SCHEMA: &str = "mantle.composefs-image.v1";

/// Linux `fs/verity` Merkle tree block size in bytes (4 KiB, `log_blocksize = 12`).
pub const FSVERITY_BLOCK_SIZE_BYTES: usize = 4096;

/// SHA-256 digest width in bytes (`FS_VERITY_HASH_ALG_SHA256`).
pub const FSVERITY_SHA256_DIGEST_BYTES: usize = 32;

/// Number of SHA-256 child digests per 4 KiB Merkle tree block (`4096 / 32 = 128`).
pub const FSVERITY_HASHES_PER_BLOCK: usize = FSVERITY_BLOCK_SIZE_BYTES / FSVERITY_SHA256_DIGEST_BYTES;

/// Linux `fsverity_descriptor` wire size in bytes.
const FSVERITY_DESCRIPTOR_SIZE_BYTES: usize = 256;

/// Linux `fsverity_descriptor` format version (`1`).
const FSVERITY_DESCRIPTOR_VERSION: u8 = 1;

/// Linux `FS_VERITY_HASH_ALG_SHA256` algorithm identifier (`1`).
const FSVERITY_HASH_ALG_SHA256: u8 = 1;

/// Base-2 logarithm of [`FSVERITY_BLOCK_SIZE_BYTES`] (`2^12 = 4096`).
const FSVERITY_LOG_BLOCKSIZE_4K: u8 = 12;

/// Expected lowercase hexadecimal length for 256-bit digests (BLAKE3 & SHA-256).
const HEX_DIGEST_256_LEN: usize = 64;

/// Maximum Merkle tree depth (128^16 blocks >> 2^64 bytes, guarantees bounded loop).
const MAX_MERKLE_LEVELS: usize = 16;

/// Maximum entries permitted in a single composefs manifest (guarantees bounded traversal).
const MAX_COMPOSEFS_ENTRIES: usize = 1_000_000;

/// Domain separation prefix for `manifest_blake3`.
const MANIFEST_HASH_DOMAIN: &[u8] = b"mantle.composefs-image.v1\0";

/// Domain separation prefix for `erofs_image_blake3`.
const EROFS_SPEC_HASH_DOMAIN: &[u8] = b"mantle.composefs-erofs-spec.v1\0";

/// Monotonic counter for atomic temporary file suffixes.
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Filesystem node kind recorded in a [`ComposefsManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ComposefsEntryKind {
    File,
    Dir,
    Symlink,
}

/// Deterministic entry describing a single node in a composefs/EROFS store image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposefsEntry {
    /// Normalized POSIX relative path within the image root (no leading `/`, no `..`).
    pub rel_path: String,
    /// Node kind (`File`, `Dir`, or `Symlink`).
    pub kind: ComposefsEntryKind,
    /// Unix permission bits masked to `0o7777`.
    pub mode: u32,
    /// Byte size for `File`, target length for `Symlink`, `0` for `Dir`.
    pub size: u64,
    /// Lowercase 64-hex BLAKE3 digest (`File` content or `Symlink` target; empty for `Dir`).
    pub blake3: String,
    /// Lowercase 64-hex Linux `fs-verity` SHA-256 4 KiB Merkle root (`File`; empty otherwise).
    pub fsverity_sha256: String,
    /// Relative CAS path `objects/<b3[0..2]>/<b3>` (`File`; empty otherwise).
    pub cas_object_rel: String,
    /// Symlink target string when `kind == ComposefsEntryKind::Symlink`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
}

/// Canonical manifest for a deterministic composefs + EROFS + `fs-verity` store image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposefsManifest {
    /// Fixed schema identifier: [`COMPOSEFS_MANIFEST_SCHEMA`].
    pub schema: String,
    /// Logical image identifier derived deterministically from the source root.
    pub image_name: String,
    /// Aspen CAS root directory string (e.g. `/var/lib/kiln-mantle/cas`).
    pub cas_root: String,
    /// Lexicographically sorted deterministic entry table.
    pub entries: Vec<ComposefsEntry>,
    /// Lowercase 64-hex BLAKE3 digest sealing the canonical manifest body.
    pub manifest_blake3: String,
    /// Lowercase 64-hex BLAKE3 digest sealing the deterministic EROFS staging/build spec.
    pub erofs_image_blake3: String,
    /// Whether `fs-verity` SHA-256 4 KiB Merkle digests are enabled and verified.
    pub fsverity_enabled: bool,
}

/// Deterministic `mkfs.erofs` invocation & staging specification paired with a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErofsStagingSpec {
    /// Schema identifier for the EROFS invocation specification.
    pub schema: String,
    /// Logical image name matching [`ComposefsManifest::image_name`].
    pub image_name: String,
    /// Aspen CAS root backing the zero-copy hardlinked staging tree.
    pub cas_root: String,
    /// Deterministic `mkfs.erofs` flags (`-T 0`, `--all-root`, `-zlz4hc`).
    pub mkfs_erofs_args: Vec<String>,
    /// Number of regular files bound to CAS objects.
    pub file_count: u64,
    /// Total logical bytes across regular files in the image.
    pub total_file_bytes: u64,
    /// BLAKE3 digest sealing this deterministic EROFS build specification.
    pub erofs_image_blake3: String,
}

/// Sealed compile-time witness proving a [`ComposefsManifest`] and every referenced CAS
/// object passed fail-closed BLAKE3 and Linux `fs-verity` SHA-256 Merkle verification.
///
/// This type intentionally has private fields, no `pub fn new`, no `Default`, no `Clone`,
/// no `Copy`, and no `Deserialize`. It can only be constructed by [`emit_composefs_manifest`]
/// or [`verify_composefs_manifest`].
///
/// # Unforgeability guarantees
///
/// Direct struct-literal construction is rejected at compile time:
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use mantle::composefs_store::{ComposefsManifest, ErofsStagingSpec, VerifiedComposefsImage};
///
/// let _forged = VerifiedComposefsImage {
///     manifest: ComposefsManifest {
///         schema: "mantle.composefs-image.v1".to_string(),
///         image_name: "forged".to_string(),
///         cas_root: "/var/lib/kiln-mantle/cas".to_string(),
///         entries: Vec::new(),
///         manifest_blake3: "0".repeat(64),
///         erofs_image_blake3: "0".repeat(64),
///         fsverity_enabled: true,
///     },
///     manifest_path: PathBuf::from("/tmp/forged.json"),
///     erofs_spec: ErofsStagingSpec {
///         schema: "mantle.composefs-erofs-spec.v1".to_string(),
///         image_name: "forged".to_string(),
///         cas_root: "/var/lib/kiln-mantle/cas".to_string(),
///         mkfs_erofs_args: Vec::new(),
///         file_count: 0,
///         total_file_bytes: 0,
///         erofs_image_blake3: "0".repeat(64),
///     },
///     _seal: (),
/// };
/// ```
///
/// Cloning a verified witness permit is rejected at compile time:
///
/// ```compile_fail
/// use mantle::composefs_store::VerifiedComposefsImage;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedComposefsImage>();
/// ```
///
/// Default-constructing a verified witness is rejected at compile time:
///
/// ```compile_fail
/// use mantle::composefs_store::VerifiedComposefsImage;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedComposefsImage>();
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedComposefsImage {
    manifest: ComposefsManifest,
    manifest_path: PathBuf,
    erofs_spec: ErofsStagingSpec,
    _seal: (),
}

impl VerifiedComposefsImage {
    /// Return the verified [`ComposefsManifest`].
    #[must_use]
    pub fn manifest(&self) -> &ComposefsManifest {
        &self.manifest
    }

    /// Return the path to the verified `composefs-manifest.json`.
    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Return the deterministic [`ErofsStagingSpec`] bound to this verified image.
    #[must_use]
    pub fn erofs_spec(&self) -> &ErofsStagingSpec {
        &self.erofs_spec
    }

    /// Return the sealing BLAKE3 digest of the manifest.
    #[must_use]
    pub fn manifest_blake3(&self) -> &str {
        &self.manifest.manifest_blake3
    }

    /// Return the sealing BLAKE3 digest of the deterministic EROFS build spec.
    #[must_use]
    pub fn erofs_image_blake3(&self) -> &str {
        &self.manifest.erofs_image_blake3
    }

    /// Return the verified count of regular files bound to CAS objects.
    #[must_use]
    pub fn verified_file_count(&self) -> u64 {
        self.erofs_spec.file_count
    }
}

/// Compute the Linux `fs/verity` SHA-256 4 KiB Merkle tree root hash for `bytes`.
///
/// Matches Linux kernel `Documentation/filesystems/fsverity.rst` (SHA-256, 4096-byte
/// blocks, zero salt):
/// - An empty file (`bytes.is_empty()`) has the all-zero root hash `[0u8; 32]`.
/// - Otherwise, `bytes` is split into 4096-byte blocks (zero-padding the final partial block to
///   4096 bytes), each block is hashed with SHA-256, and resulting 32-byte digests are iteratively
///   grouped into 4096-byte zero-padded blocks and hashed with SHA-256 until a single 32-byte root
///   digest remains.
#[must_use]
pub fn compute_fsverity_sha256_merkle_root(bytes: &[u8]) -> [u8; FSVERITY_SHA256_DIGEST_BYTES] {
    if bytes.is_empty() {
        return [0u8; FSVERITY_SHA256_DIGEST_BYTES];
    }

    let mut current_level: Vec<[u8; FSVERITY_SHA256_DIGEST_BYTES]> = hash_data_blocks_4k(bytes);

    for _level in 0..MAX_MERKLE_LEVELS {
        if current_level.len() <= 1 {
            break;
        }
        current_level = hash_digest_level_4k(&current_level);
    }

    current_level.into_iter().next().unwrap_or([0u8; FSVERITY_SHA256_DIGEST_BYTES])
}

/// Compute the full Linux `FS_IOC_MEASURE_VERITY` SHA-256 file measurement digest over
/// the 256-byte `fsverity_descriptor` (`version=1`, `hash_algorithm=SHA256`,
/// `log_blocksize=12`, `salt_size=0`, little-endian `data_size`, and Merkle `root_hash`).
#[must_use]
pub fn compute_fsverity_sha256_descriptor_digest(bytes: &[u8]) -> [u8; FSVERITY_SHA256_DIGEST_BYTES] {
    let root_hash = compute_fsverity_sha256_merkle_root(bytes);
    let data_size_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);

    let mut descriptor = [0u8; FSVERITY_DESCRIPTOR_SIZE_BYTES];
    descriptor[0] = FSVERITY_DESCRIPTOR_VERSION;
    descriptor[1] = FSVERITY_HASH_ALG_SHA256;
    descriptor[2] = FSVERITY_LOG_BLOCKSIZE_4K;
    descriptor[3] = 0; // salt_size = 0
    // bytes 4..8: __reserved_0x04 = 0
    descriptor[8..16].copy_from_slice(&data_size_u64.to_le_bytes());
    descriptor[16..48].copy_from_slice(&root_hash);
    // bytes 48..256: remaining root_hash[32..64], salt[32], __reserved[144] are all zero.

    let digest = Sha256::digest(descriptor);
    let mut out = [0u8; FSVERITY_SHA256_DIGEST_BYTES];
    out.copy_from_slice(&digest);
    out
}

/// Walk `source_dir` in deterministic sorted order, ingest every regular file into
/// `<cas_dir>/objects/<b3[0..2]>/<b3>` via O(1) zero-copy hardlink (or atomic copy
/// fallback across filesystems), write canonical `composefs-manifest.json` at
/// `out_manifest_path` plus a sibling deterministic EROFS invocation spec, and return
/// a sealed [`VerifiedComposefsImage`].
pub fn emit_composefs_manifest(
    source_dir: &Path,
    cas_dir: &Path,
    out_manifest_path: &Path,
) -> Result<VerifiedComposefsImage, RunError> {
    let source_meta = fs::symlink_metadata(source_dir).map_err(|err| {
        RunError::Internal(format!("composefs: failed to inspect source_dir '{}': {err}", source_dir.display()))
    })?;
    if !source_meta.is_dir() {
        return Err(RunError::Internal(format!("composefs: source_dir '{}' is not a directory", source_dir.display())));
    }

    let objects_dir = cas_dir.join("objects");
    fs::create_dir_all(&objects_dir).map_err(|err| {
        RunError::Internal(format!("composefs: failed to create CAS objects dir '{}': {err}", objects_dir.display()))
    })?;

    let image_name = derive_image_name(source_dir);
    let cas_root = cas_dir.to_string_lossy().into_owned();
    let collected = collect_sorted_entries(source_dir, cas_dir)?;

    let (erofs_spec, erofs_image_blake3) = build_erofs_spec(&image_name, &cas_root, &collected)?;
    let manifest_blake3 = compute_manifest_blake3(&image_name, &cas_root, &collected, &erofs_image_blake3, true)?;

    let manifest = ComposefsManifest {
        schema: COMPOSEFS_MANIFEST_SCHEMA.to_string(),
        image_name,
        cas_root,
        entries: collected,
        manifest_blake3,
        erofs_image_blake3,
        fsverity_enabled: true,
    };

    let manifest_json = serialize_pretty_json(&manifest, "composefs manifest")?;
    write_file_atomic(out_manifest_path, manifest_json.as_bytes())?;

    let spec_path = erofs_spec_sibling_path(out_manifest_path);
    let spec_json = serialize_pretty_json(&erofs_spec, "composefs EROFS staging spec")?;
    write_file_atomic(&spec_path, spec_json.as_bytes())?;

    Ok(VerifiedComposefsImage {
        manifest,
        manifest_path: out_manifest_path.to_path_buf(),
        erofs_spec,
        _seal: (),
    })
}

/// Re-read and fail-closed verify `manifest_path` and every referenced CAS object in
/// `cas_dir` against both its BLAKE3 digest and Linux `fs-verity` SHA-256 4 KiB Merkle root.
///
/// Fails closed on any schema mismatch, unsorted/duplicate/unsafe path, manifest hash
/// mismatch, missing CAS object, size mismatch, BLAKE3 mismatch, or `fs-verity` Merkle
/// root mismatch.
pub fn verify_composefs_manifest(manifest_path: &Path, cas_dir: &Path) -> Result<VerifiedComposefsImage, RunError> {
    let raw = fs::read_to_string(manifest_path).map_err(|err| {
        RunError::Internal(format!("composefs: failed to read manifest '{}': {err}", manifest_path.display()))
    })?;

    let manifest: ComposefsManifest = serde_json::from_str(&raw).map_err(|err| {
        RunError::Build(format!("composefs: failed to parse manifest '{}': {err}", manifest_path.display()))
    })?;

    validate_manifest_header(&manifest)?;
    validate_and_verify_entries(&manifest.entries, cas_dir)?;

    let (erofs_spec, expected_erofs_blake3) =
        build_erofs_spec(&manifest.image_name, &manifest.cas_root, &manifest.entries)?;
    if manifest.erofs_image_blake3 != expected_erofs_blake3 {
        return Err(RunError::Build(format!(
            "composefs: erofs_image_blake3 mismatch: manifest has '{}', recomputed '{}'",
            manifest.erofs_image_blake3, expected_erofs_blake3
        )));
    }

    let expected_manifest_blake3 = compute_manifest_blake3(
        &manifest.image_name,
        &manifest.cas_root,
        &manifest.entries,
        &manifest.erofs_image_blake3,
        manifest.fsverity_enabled,
    )?;
    if manifest.manifest_blake3 != expected_manifest_blake3 {
        return Err(RunError::Build(format!(
            "composefs: manifest_blake3 mismatch: manifest has '{}', recomputed '{}'",
            manifest.manifest_blake3, expected_manifest_blake3
        )));
    }

    Ok(VerifiedComposefsImage {
        manifest,
        manifest_path: manifest_path.to_path_buf(),
        erofs_spec,
        _seal: (),
    })
}

/// Materialize a deterministic EROFS staging tree from a [`VerifiedComposefsImage`] by
/// creating directories/symlinks and zero-copy hardlinking every regular file directly
/// from `cas_dir` into `staging_dir`.
pub fn materialize_erofs_staging_tree(
    verified: &VerifiedComposefsImage,
    cas_dir: &Path,
    staging_dir: &Path,
) -> Result<u64, RunError> {
    fs::create_dir_all(staging_dir).map_err(|err| {
        RunError::Internal(format!("composefs: failed to create EROFS staging dir '{}': {err}", staging_dir.display()))
    })?;

    let mut staged_files: u64 = 0;

    for entry in &verified.manifest.entries {
        validate_rel_path(&entry.rel_path)?;
        let dest = staging_dir.join(&entry.rel_path);

        match entry.kind {
            ComposefsEntryKind::Dir => {
                fs::create_dir_all(&dest).map_err(|err| {
                    RunError::Internal(format!("composefs: failed to create staged dir '{}': {err}", dest.display()))
                })?;
                apply_mode_if_supported(&dest, entry.mode)?;
            }
            ComposefsEntryKind::File => {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        RunError::Internal(format!(
                            "composefs: failed to create parent dir '{}': {err}",
                            parent.display()
                        ))
                    })?;
                }
                let cas_src = cas_dir.join(&entry.cas_object_rel);
                if dest.exists() {
                    fs::remove_file(&dest).map_err(|err| {
                        RunError::Internal(format!(
                            "composefs: failed to replace existing staged file '{}': {err}",
                            dest.display()
                        ))
                    })?;
                }
                hardlink_or_atomic_copy(&cas_src, &dest)?;
                staged_files = staged_files
                    .checked_add(1)
                    .ok_or_else(|| RunError::Internal("composefs: staged file counter overflow".to_string()))?;
            }
            ComposefsEntryKind::Symlink => {
                let target = entry.symlink_target.as_deref().ok_or_else(|| {
                    RunError::Build(format!("composefs: symlink entry '{}' missing symlink_target", entry.rel_path))
                })?;
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        RunError::Internal(format!(
                            "composefs: failed to create symlink parent '{}': {err}",
                            parent.display()
                        ))
                    })?;
                }
                create_symlink_entry(target, &dest)?;
            }
        }
    }

    Ok(staged_files)
}

fn hash_data_blocks_4k(bytes: &[u8]) -> Vec<[u8; FSVERITY_SHA256_DIGEST_BYTES]> {
    let block_count = bytes.len().div_ceil(FSVERITY_BLOCK_SIZE_BYTES);
    let mut hashes = Vec::with_capacity(block_count);

    for chunk in bytes.chunks(FSVERITY_BLOCK_SIZE_BYTES) {
        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        block[..chunk.len()].copy_from_slice(chunk);
        hashes.push(sha256_block_4k(&block));
    }

    hashes
}

fn hash_digest_level_4k(
    child_hashes: &[[u8; FSVERITY_SHA256_DIGEST_BYTES]],
) -> Vec<[u8; FSVERITY_SHA256_DIGEST_BYTES]> {
    let parent_count = child_hashes.len().div_ceil(FSVERITY_HASHES_PER_BLOCK);
    let mut parent_hashes = Vec::with_capacity(parent_count);

    for group in child_hashes.chunks(FSVERITY_HASHES_PER_BLOCK) {
        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        for (idx, digest) in group.iter().enumerate() {
            let start = idx.saturating_mul(FSVERITY_SHA256_DIGEST_BYTES);
            let end = start.saturating_add(FSVERITY_SHA256_DIGEST_BYTES);
            block[start..end].copy_from_slice(digest);
        }
        parent_hashes.push(sha256_block_4k(&block));
    }

    parent_hashes
}

fn sha256_block_4k(block: &[u8; FSVERITY_BLOCK_SIZE_BYTES]) -> [u8; FSVERITY_SHA256_DIGEST_BYTES] {
    let digest = Sha256::digest(block);
    let mut out = [0u8; FSVERITY_SHA256_DIGEST_BYTES];
    out.copy_from_slice(&digest);
    out
}

fn derive_image_name(source_dir: &Path) -> String {
    source_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map_or_else(|| "mantle-composefs-image".to_string(), ToString::to_string)
}

fn collect_sorted_entries(source_dir: &Path, cas_dir: &Path) -> Result<Vec<ComposefsEntry>, RunError> {
    let mut dir_stack: Vec<PathBuf> = vec![source_dir.to_path_buf()];
    let mut raw_paths: Vec<(String, PathBuf)> = Vec::new();

    for _step in 0..=MAX_COMPOSEFS_ENTRIES {
        let Some(current_dir) = dir_stack.pop() else {
            break;
        };

        let read_dir = fs::read_dir(&current_dir).map_err(|err| {
            RunError::Internal(format!("composefs: failed to read directory '{}': {err}", current_dir.display()))
        })?;

        let mut children: Vec<PathBuf> = Vec::new();
        for dir_entry_res in read_dir {
            let dir_entry = dir_entry_res.map_err(|err| {
                RunError::Internal(format!("composefs: failed to read entry in '{}': {err}", current_dir.display()))
            })?;
            children.push(dir_entry.path());
        }
        children.sort();

        for child in children {
            let rel_path = normalized_rel_path(source_dir, &child)?;
            validate_rel_path(&rel_path)?;

            if raw_paths.len() >= MAX_COMPOSEFS_ENTRIES {
                return Err(RunError::Build(format!(
                    "composefs: source tree exceeds maximum entry limit ({MAX_COMPOSEFS_ENTRIES})"
                )));
            }

            let meta = fs::symlink_metadata(&child)
                .map_err(|err| RunError::Internal(format!("composefs: failed to stat '{}': {err}", child.display())))?;

            if meta.file_type().is_dir() {
                dir_stack.push(child.clone());
            }
            raw_paths.push((rel_path, child));
        }
    }

    if !dir_stack.is_empty() {
        return Err(RunError::Build(format!(
            "composefs: directory traversal exceeded bound ({MAX_COMPOSEFS_ENTRIES})"
        )));
    }

    raw_paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut entries = Vec::with_capacity(raw_paths.len());
    for (rel_path, abs_path) in raw_paths {
        let entry = build_entry_and_ingest_cas(&rel_path, &abs_path, cas_dir)?;
        entries.push(entry);
    }

    Ok(entries)
}

fn build_entry_and_ingest_cas(rel_path: &str, abs_path: &Path, cas_dir: &Path) -> Result<ComposefsEntry, RunError> {
    let meta = fs::symlink_metadata(abs_path)
        .map_err(|err| RunError::Internal(format!("composefs: failed to inspect '{}': {err}", abs_path.display())))?;
    let file_type = meta.file_type();
    let mode = extract_mode(&meta);

    if file_type.is_dir() {
        return Ok(ComposefsEntry {
            rel_path: rel_path.to_string(),
            kind: ComposefsEntryKind::Dir,
            mode,
            size: 0,
            blake3: String::new(),
            fsverity_sha256: String::new(),
            cas_object_rel: String::new(),
            symlink_target: None,
        });
    }

    if file_type.is_symlink() {
        let target = fs::read_link(abs_path).map_err(|err| {
            RunError::Internal(format!("composefs: failed to read symlink '{}': {err}", abs_path.display()))
        })?;
        let target_str = target.to_str().ok_or_else(|| {
            RunError::Build(format!("composefs: symlink '{}' target is not valid UTF-8", abs_path.display()))
        })?;
        let target_bytes = target_str.as_bytes();
        let target_b3 = blake3::hash(target_bytes).to_hex().to_string();
        let target_size = u64::try_from(target_bytes.len())
            .map_err(|_| RunError::Build("composefs: symlink target length overflow".to_string()))?;
        return Ok(ComposefsEntry {
            rel_path: rel_path.to_string(),
            kind: ComposefsEntryKind::Symlink,
            mode,
            size: target_size,
            blake3: target_b3,
            fsverity_sha256: String::new(),
            cas_object_rel: String::new(),
            symlink_target: Some(target_str.to_string()),
        });
    }

    if !file_type.is_file() {
        return Err(RunError::Build(format!(
            "composefs: unsupported special filesystem node at '{}'",
            abs_path.display()
        )));
    }

    let bytes = fs::read(abs_path)
        .map_err(|err| RunError::Internal(format!("composefs: failed to read file '{}': {err}", abs_path.display())))?;
    let size =
        u64::try_from(bytes.len()).map_err(|_| RunError::Build("composefs: file length overflow".to_string()))?;
    let blake3_hex = blake3::hash(&bytes).to_hex().to_string();
    let fsverity_root = compute_fsverity_sha256_merkle_root(&bytes);
    let fsverity_hex = HEXLOWER.encode(&fsverity_root);
    let cas_object_rel = canonical_cas_object_rel(&blake3_hex)?;

    ingest_cas_object_zero_copy(abs_path, &bytes, &blake3_hex, cas_dir, &cas_object_rel)?;

    Ok(ComposefsEntry {
        rel_path: rel_path.to_string(),
        kind: ComposefsEntryKind::File,
        mode,
        size,
        blake3: blake3_hex,
        fsverity_sha256: fsverity_hex,
        cas_object_rel,
        symlink_target: None,
    })
}

fn ingest_cas_object_zero_copy(
    src_path: &Path,
    src_bytes: &[u8],
    expected_blake3: &str,
    cas_dir: &Path,
    cas_object_rel: &str,
) -> Result<(), RunError> {
    let cas_dest = cas_dir.join(cas_object_rel);
    if let Some(parent) = cas_dest.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!("composefs: failed to create CAS shard dir '{}': {err}", parent.display()))
        })?;
    }

    if cas_dest.exists() {
        verify_existing_cas_object(&cas_dest, expected_blake3)?;
        return Ok(());
    }

    match fs::hard_link(src_path, &cas_dest) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            verify_existing_cas_object(&cas_dest, expected_blake3)
        }
        Err(_) => {
            // Cross-device link or filesystem without hardlinks: fall back to atomic write.
            write_file_atomic(&cas_dest, src_bytes)
        }
    }
}

fn verify_existing_cas_object(cas_path: &Path, expected_blake3: &str) -> Result<(), RunError> {
    let existing_bytes = fs::read(cas_path).map_err(|err| {
        RunError::Internal(format!("composefs: failed to read existing CAS object '{}': {err}", cas_path.display()))
    })?;
    let actual_blake3 = blake3::hash(&existing_bytes).to_hex().to_string();
    if actual_blake3 != expected_blake3 {
        return Err(RunError::Build(format!(
            "composefs: corrupted CAS object at '{}': expected blake3 '{}', got '{}'",
            cas_path.display(),
            expected_blake3,
            actual_blake3
        )));
    }
    Ok(())
}

fn hardlink_or_atomic_copy(src: &Path, dest: &Path) -> Result<(), RunError> {
    match fs::hard_link(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            let bytes = fs::read(src).map_err(|err| {
                RunError::Internal(format!("composefs: failed to read '{}' for fallback copy: {err}", src.display()))
            })?;
            write_file_atomic(dest, &bytes)
        }
    }
}

fn validate_manifest_header(manifest: &ComposefsManifest) -> Result<(), RunError> {
    if manifest.schema != COMPOSEFS_MANIFEST_SCHEMA {
        return Err(RunError::Build(format!(
            "composefs: unsupported manifest schema '{}', expected '{}'",
            manifest.schema, COMPOSEFS_MANIFEST_SCHEMA
        )));
    }
    if manifest.image_name.trim().is_empty() {
        return Err(RunError::Build("composefs: manifest image_name must not be empty".to_string()));
    }
    if manifest.cas_root.trim().is_empty() {
        return Err(RunError::Build("composefs: manifest cas_root must not be empty".to_string()));
    }
    if !manifest.fsverity_enabled {
        return Err(RunError::Build(
            "composefs: fsverity_enabled must be true for verified composefs images".to_string(),
        ));
    }
    validate_hex_256(&manifest.manifest_blake3, "manifest_blake3")?;
    validate_hex_256(&manifest.erofs_image_blake3, "erofs_image_blake3")?;
    Ok(())
}

fn validate_and_verify_entries(entries: &[ComposefsEntry], cas_dir: &Path) -> Result<(), RunError> {
    let mut seen_paths: BTreeSet<&str> = BTreeSet::new();
    let mut prev_path: Option<&str> = None;

    for entry in entries {
        validate_rel_path(&entry.rel_path)?;
        if let Some(prev) = prev_path
            && entry.rel_path.as_str() <= prev
        {
            return Err(RunError::Build(format!(
                "composefs: manifest entries are not strictly sorted at '{}'",
                entry.rel_path
            )));
        }
        if !seen_paths.insert(entry.rel_path.as_str()) {
            return Err(RunError::Build(format!("composefs: duplicate entry rel_path '{}'", entry.rel_path)));
        }
        prev_path = Some(entry.rel_path.as_str());

        verify_single_entry(entry, cas_dir)?;
    }

    Ok(())
}

fn verify_single_entry(entry: &ComposefsEntry, cas_dir: &Path) -> Result<(), RunError> {
    match entry.kind {
        ComposefsEntryKind::Dir => {
            if entry.size != 0 || !entry.blake3.is_empty() || !entry.fsverity_sha256.is_empty() {
                return Err(RunError::Build(format!(
                    "composefs: directory entry '{}' must have zero size and empty digests",
                    entry.rel_path
                )));
            }
            if !entry.cas_object_rel.is_empty() || entry.symlink_target.is_some() {
                return Err(RunError::Build(format!(
                    "composefs: directory entry '{}' must not carry CAS or symlink fields",
                    entry.rel_path
                )));
            }
            Ok(())
        }
        ComposefsEntryKind::Symlink => {
            let target = entry.symlink_target.as_deref().ok_or_else(|| {
                RunError::Build(format!("composefs: symlink entry '{}' missing symlink_target", entry.rel_path))
            })?;
            validate_hex_256(&entry.blake3, "symlink blake3")?;
            let actual_size = u64::try_from(target.len())
                .map_err(|_| RunError::Build("composefs: symlink target length overflow".to_string()))?;
            if actual_size != entry.size {
                return Err(RunError::Build(format!(
                    "composefs: symlink '{}' size mismatch: manifest {}, target {}",
                    entry.rel_path, entry.size, actual_size
                )));
            }
            let actual_b3 = blake3::hash(target.as_bytes()).to_hex().to_string();
            if actual_b3 != entry.blake3 {
                return Err(RunError::Build(format!(
                    "composefs: symlink '{}' blake3 mismatch: expected '{}', got '{}'",
                    entry.rel_path, entry.blake3, actual_b3
                )));
            }
            Ok(())
        }
        ComposefsEntryKind::File => verify_file_entry(entry, cas_dir),
    }
}

fn verify_file_entry(entry: &ComposefsEntry, cas_dir: &Path) -> Result<(), RunError> {
    validate_hex_256(&entry.blake3, "entry blake3")?;
    validate_hex_256(&entry.fsverity_sha256, "entry fsverity_sha256")?;

    let expected_cas_rel = canonical_cas_object_rel(&entry.blake3)?;
    if entry.cas_object_rel != expected_cas_rel {
        return Err(RunError::Build(format!(
            "composefs: entry '{}' has non-canonical cas_object_rel '{}', expected '{}'",
            entry.rel_path, entry.cas_object_rel, expected_cas_rel
        )));
    }

    let cas_path = cas_dir.join(&entry.cas_object_rel);
    if !cas_path.is_file() {
        return Err(RunError::Build(format!(
            "composefs: missing CAS object '{}' for entry '{}'",
            cas_path.display(),
            entry.rel_path
        )));
    }

    let bytes = fs::read(&cas_path).map_err(|err| {
        RunError::Build(format!(
            "composefs: failed to read CAS object '{}' for entry '{}': {err}",
            cas_path.display(),
            entry.rel_path
        ))
    })?;

    let actual_size =
        u64::try_from(bytes.len()).map_err(|_| RunError::Build("composefs: CAS object length overflow".to_string()))?;
    if actual_size != entry.size {
        return Err(RunError::Build(format!(
            "composefs: CAS object size mismatch for '{}': manifest {}, actual {}",
            entry.rel_path, entry.size, actual_size
        )));
    }

    let actual_blake3 = blake3::hash(&bytes).to_hex().to_string();
    if actual_blake3 != entry.blake3 {
        return Err(RunError::Build(format!(
            "composefs: tampered CAS object for '{}': blake3 expected '{}', actual '{}'",
            entry.rel_path, entry.blake3, actual_blake3
        )));
    }

    let actual_fsverity = HEXLOWER.encode(&compute_fsverity_sha256_merkle_root(&bytes));
    if actual_fsverity != entry.fsverity_sha256 {
        return Err(RunError::Build(format!(
            "composefs: fs-verity Merkle root mismatch for '{}': expected '{}', actual '{}'",
            entry.rel_path, entry.fsverity_sha256, actual_fsverity
        )));
    }

    Ok(())
}

fn build_erofs_spec(
    image_name: &str,
    cas_root: &str,
    entries: &[ComposefsEntry],
) -> Result<(ErofsStagingSpec, String), RunError> {
    let mut file_count: u64 = 0;
    let mut total_file_bytes: u64 = 0;

    for entry in entries {
        if entry.kind == ComposefsEntryKind::File {
            file_count = file_count
                .checked_add(1)
                .ok_or_else(|| RunError::Build("composefs: file_count overflow".to_string()))?;
            total_file_bytes = total_file_bytes
                .checked_add(entry.size)
                .ok_or_else(|| RunError::Build("composefs: total_file_bytes overflow".to_string()))?;
        }
    }

    let mkfs_erofs_args = vec![
        "-T".to_string(),
        "0".to_string(),
        "--all-root".to_string(),
        "-zlz4hc".to_string(),
        "-U".to_string(),
        "clear".to_string(),
    ];

    #[derive(Serialize)]
    struct ErofsDigestInput<'a> {
        schema: &'a str,
        image_name: &'a str,
        cas_root: &'a str,
        mkfs_erofs_args: &'a [String],
        entries: &'a [ComposefsEntry],
    }

    let input = ErofsDigestInput {
        schema: "mantle.composefs-erofs-spec.v1",
        image_name,
        cas_root,
        mkfs_erofs_args: &mkfs_erofs_args,
        entries,
    };
    let canonical = serde_json::to_vec(&input)
        .map_err(|err| RunError::Internal(format!("composefs: failed to encode EROFS spec: {err}")))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(EROFS_SPEC_HASH_DOMAIN);
    hasher.update(&canonical);
    let erofs_image_blake3 = hasher.finalize().to_hex().to_string();

    let spec = ErofsStagingSpec {
        schema: "mantle.composefs-erofs-spec.v1".to_string(),
        image_name: image_name.to_string(),
        cas_root: cas_root.to_string(),
        mkfs_erofs_args,
        file_count,
        total_file_bytes,
        erofs_image_blake3: erofs_image_blake3.clone(),
    };

    Ok((spec, erofs_image_blake3))
}

fn compute_manifest_blake3(
    image_name: &str,
    cas_root: &str,
    entries: &[ComposefsEntry],
    erofs_image_blake3: &str,
    fsverity_enabled: bool,
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct ManifestDigestInput<'a> {
        schema: &'a str,
        image_name: &'a str,
        cas_root: &'a str,
        entries: &'a [ComposefsEntry],
        erofs_image_blake3: &'a str,
        fsverity_enabled: bool,
    }

    let input = ManifestDigestInput {
        schema: COMPOSEFS_MANIFEST_SCHEMA,
        image_name,
        cas_root,
        entries,
        erofs_image_blake3,
        fsverity_enabled,
    };
    let canonical = serde_json::to_vec(&input)
        .map_err(|err| RunError::Internal(format!("composefs: failed to encode manifest digest input: {err}")))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(MANIFEST_HASH_DOMAIN);
    hasher.update(&canonical);
    Ok(hasher.finalize().to_hex().to_string())
}

fn canonical_cas_object_rel(blake3_hex: &str) -> Result<String, RunError> {
    validate_hex_256(blake3_hex, "blake3 digest")?;
    let prefix = blake3_hex
        .get(0..2)
        .ok_or_else(|| RunError::Build("composefs: invalid blake3 prefix".to_string()))?;
    Ok(format!("objects/{prefix}/{blake3_hex}"))
}

fn validate_hex_256(digest: &str, field_name: &str) -> Result<(), RunError> {
    let is_valid_len = digest.len() == HEX_DIGEST_256_LEN;
    let is_lower_hex = digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !is_valid_len || !is_lower_hex {
        return Err(RunError::Build(format!(
            "composefs: invalid {field_name} '{digest}': expected 64 lowercase hex characters"
        )));
    }
    Ok(())
}

fn normalized_rel_path(root: &Path, child: &Path) -> Result<String, RunError> {
    let rel = child.strip_prefix(root).map_err(|err| {
        RunError::Internal(format!("composefs: path '{}' is not under '{}': {err}", child.display(), root.display()))
    })?;

    let mut parts: Vec<&str> = Vec::new();
    for component in rel.components() {
        let part = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| RunError::Build(format!("composefs: non-UTF-8 path component in '{}'", child.display())))?;
        parts.push(part);
    }

    Ok(parts.join("/"))
}

fn validate_rel_path(rel_path: &str) -> Result<(), RunError> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.contains("//")
    {
        return Err(RunError::Build(format!("composefs: unsafe relative path '{rel_path}'")));
    }
    for segment in rel_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(RunError::Build(format!("composefs: forbidden path traversal segment in '{rel_path}'")));
        }
    }
    Ok(())
}

fn erofs_spec_sibling_path(manifest_path: &Path) -> PathBuf {
    let file_name = manifest_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("composefs-manifest");
    let spec_name = format!("{file_name}.erofs-spec.json");
    match manifest_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(spec_name),
        _ => PathBuf::from(spec_name),
    }
}

fn serialize_pretty_json<T: Serialize>(value: &T, label: &str) -> Result<String, RunError> {
    let mut rendered = serde_json::to_string_pretty(value)
        .map_err(|err| RunError::Internal(format!("composefs: failed to serialize {label}: {err}")))?;
    rendered.push('\n');
    Ok(rendered)
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = dest.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("composefs: failed to create parent directory '{}': {err}", parent.display()))
    })?;

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = dest.file_name().and_then(|name| name.to_str()).unwrap_or("composefs");
    let tmp_path = parent.join(format!(".{base}.{pid}.{seq}.tmp"));

    let write_res = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!(
            "composefs: failed to write temp file '{}': {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!("composefs: failed to atomically publish '{}': {err}", dest.display())));
    }

    Ok(())
}

#[cfg(unix)]
fn extract_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn extract_mode(meta: &fs::Metadata) -> u32 {
    if meta.is_dir() {
        0o755
    } else if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

#[cfg(unix)]
fn apply_mode_if_supported(path: &Path, mode: u32) -> Result<(), RunError> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(mode & 0o7777);
    fs::set_permissions(path, perms).map_err(|err| {
        RunError::Internal(format!("composefs: failed to set permissions on '{}': {err}", path.display()))
    })
}

#[cfg(not(unix))]
fn apply_mode_if_supported(_path: &Path, _mode: u32) -> Result<(), RunError> {
    Ok(())
}

#[cfg(unix)]
fn create_symlink_entry(target: &str, link_path: &Path) -> Result<(), RunError> {
    if link_path.symlink_metadata().is_ok() {
        fs::remove_file(link_path).map_err(|err| {
            RunError::Internal(format!("composefs: failed to replace symlink '{}': {err}", link_path.display()))
        })?;
    }
    std::os::unix::fs::symlink(target, link_path).map_err(|err| {
        RunError::Internal(format!(
            "composefs: failed to create symlink '{}' -> '{target}': {err}",
            link_path.display()
        ))
    })
}

#[cfg(not(unix))]
fn create_symlink_entry(_target: &str, link_path: &Path) -> Result<(), RunError> {
    Err(RunError::Internal(format!(
        "composefs: symlink staging at '{}' requires Unix target",
        link_path.display()
    )))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use data_encoding::HEXLOWER;
    use sha2::Digest;
    use sha2::Sha256;
    use tempfile::TempDir;

    use super::COMPOSEFS_MANIFEST_SCHEMA;
    use super::ComposefsEntryKind;
    use super::ComposefsManifest;
    use super::FSVERITY_BLOCK_SIZE_BYTES;
    use super::compute_fsverity_sha256_descriptor_digest;
    use super::compute_fsverity_sha256_merkle_root;
    use super::emit_composefs_manifest;
    use super::materialize_erofs_staging_tree;
    use super::verify_composefs_manifest;

    fn reference_sha256_padded_block(slice: &[u8]) -> [u8; 32] {
        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        block[..slice.len()].copy_from_slice(slice);
        let digest = Sha256::digest(block);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    #[test]
    fn fsverity_merkle_root_matches_linux_spec_for_0b_4kib_12kib_1mib() {
        // 0 B: empty file Merkle root is all-zero; descriptor digest matches Linux `fsverity digest
        // /dev/null`.
        assert_eq!(compute_fsverity_sha256_merkle_root(&[]), [0u8; 32]);
        let empty_desc = HEXLOWER.encode(&compute_fsverity_sha256_descriptor_digest(&[]));
        assert_eq!(empty_desc, "3d248ca542a24fc62d1c43b916eae5016878e2533c88238480b26128a1f1af95");

        // Partial 13 B block: zero-padded to 4096 B, single SHA-256 block hash.
        let small = b"mantle-verity";
        assert_eq!(compute_fsverity_sha256_merkle_root(small), reference_sha256_padded_block(small));

        // 4 KiB (exactly 1 block): single-level tree, root == SHA256(block0).
        let buf_4k = vec![0xA5u8; 4 * 1024];
        assert_eq!(compute_fsverity_sha256_merkle_root(&buf_4k), reference_sha256_padded_block(&buf_4k));

        // 12 KiB (3 blocks): 2-level tree (3 data blocks -> 1 level-1 block of 96B + 4000B zeros).
        let mut buf_12k = vec![0u8; 12 * 1024];
        buf_12k[0..4096].fill(0x11);
        buf_12k[4096..8192].fill(0x22);
        buf_12k[8192..12288].fill(0x33);
        let mut level1_12k = Vec::with_capacity(96);
        level1_12k.extend_from_slice(&reference_sha256_padded_block(&buf_12k[0..4096]));
        level1_12k.extend_from_slice(&reference_sha256_padded_block(&buf_12k[4096..8192]));
        level1_12k.extend_from_slice(&reference_sha256_padded_block(&buf_12k[8192..12288]));
        let expected_12k = reference_sha256_padded_block(&level1_12k);
        assert_eq!(compute_fsverity_sha256_merkle_root(&buf_12k), expected_12k);

        // 1 MiB (256 blocks): 3-level tree (256 data blocks -> 2 level-1 blocks -> 1 root block).
        let mut buf_1m = vec![0u8; 1024 * 1024];
        for (block_idx, chunk) in buf_1m.chunks_exact_mut(4096).enumerate() {
            let tag = u8::try_from(block_idx % 251).expect("mod 251 fits u8");
            chunk.fill(tag);
        }
        let mut l0_bytes_a = Vec::with_capacity(4096);
        let mut l0_bytes_b = Vec::with_capacity(4096);
        for (block_idx, chunk) in buf_1m.chunks_exact(4096).enumerate() {
            let h = reference_sha256_padded_block(chunk);
            if block_idx < 128 {
                l0_bytes_a.extend_from_slice(&h);
            } else {
                l0_bytes_b.extend_from_slice(&h);
            }
        }
        assert_eq!(l0_bytes_a.len(), 4096);
        assert_eq!(l0_bytes_b.len(), 4096);
        let mut l1_bytes = Vec::with_capacity(64);
        l1_bytes.extend_from_slice(&reference_sha256_padded_block(&l0_bytes_a));
        l1_bytes.extend_from_slice(&reference_sha256_padded_block(&l0_bytes_b));
        let expected_1m = reference_sha256_padded_block(&l1_bytes);
        assert_eq!(compute_fsverity_sha256_merkle_root(&buf_1m), expected_1m);
    }

    #[test]
    fn deterministic_manifest_generation_is_byte_identical_across_runs() {
        let tmp = TempDir::new().expect("create tempdir");
        let src_a = tmp.path().join("store-closure");
        let src_b_parent = tmp.path().join("alt");
        let src_b = src_b_parent.join("store-closure");
        fs::create_dir_all(src_a.join("bin")).expect("mkdir a/bin");
        fs::create_dir_all(src_a.join("lib")).expect("mkdir a/lib");
        fs::write(src_a.join("bin/mantle"), b"ELF-binary-payload").expect("write a/bin/mantle");
        fs::write(src_a.join("lib/libdemo.so"), vec![0x5Au8; 9000]).expect("write a/lib/libdemo.so");
        #[cfg(unix)]
        std::os::unix::fs::symlink("mantle", src_a.join("bin/crunch")).expect("symlink a");

        // Populate tree B in reverse order to prove traversal/sorting determinism.
        fs::create_dir_all(src_b.join("lib")).expect("mkdir b/lib");
        fs::create_dir_all(src_b.join("bin")).expect("mkdir b/bin");
        fs::write(src_b.join("lib/libdemo.so"), vec![0x5Au8; 9000]).expect("write b/lib/libdemo.so");
        fs::write(src_b.join("bin/mantle"), b"ELF-binary-payload").expect("write b/bin/mantle");
        #[cfg(unix)]
        std::os::unix::fs::symlink("mantle", src_b.join("bin/crunch")).expect("symlink b");

        let cas_dir = tmp.path().join("cas");
        let out_a = tmp.path().join("out-a/composefs-manifest.json");
        let out_b = tmp.path().join("out-b/composefs-manifest.json");

        let verified_a = emit_composefs_manifest(&src_a, &cas_dir, &out_a).expect("emit a");
        let verified_b = emit_composefs_manifest(&src_b, &cas_dir, &out_b).expect("emit b");

        assert_eq!(verified_a.manifest().schema, COMPOSEFS_MANIFEST_SCHEMA);
        assert_eq!(verified_a.manifest(), verified_b.manifest());
        assert_eq!(verified_a.manifest_blake3(), verified_b.manifest_blake3());
        assert_eq!(verified_a.erofs_image_blake3(), verified_b.erofs_image_blake3());
        assert_eq!(verified_a.verified_file_count(), 2);

        let raw_a = fs::read_to_string(&out_a).expect("read out_a");
        let raw_b = fs::read_to_string(&out_b).expect("read out_b");
        assert_eq!(raw_a, raw_b);
    }

    #[test]
    fn zero_copy_hardlink_cas_dedup_shares_inodes_without_double_storage() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("closure");
        fs::create_dir_all(src.join("a")).expect("mkdir a");
        fs::create_dir_all(src.join("b")).expect("mkdir b");

        let dup_payload = vec![0x42u8; 8192];
        let unique_payload = b"unique-file-content".to_vec();
        let file_a = src.join("a/dup.bin");
        let file_b = src.join("b/dup-copy.bin");
        let file_u = src.join("unique.txt");
        fs::write(&file_a, &dup_payload).expect("write file_a");
        fs::write(&file_b, &dup_payload).expect("write file_b");
        fs::write(&file_u, &unique_payload).expect("write file_u");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("composefs-manifest.json");
        let verified = emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");

        let file_entries: Vec<_> =
            verified.manifest().entries.iter().filter(|entry| entry.kind == ComposefsEntryKind::File).collect();
        assert_eq!(file_entries.len(), 3);

        // The two identical files must point to the exact same CAS object path.
        assert_eq!(file_entries[0].cas_object_rel, file_entries[1].cas_object_rel);
        assert_eq!(file_entries[0].blake3, file_entries[1].blake3);
        assert_eq!(file_entries[0].fsverity_sha256, file_entries[1].fsverity_sha256);

        // Count physical CAS objects on disk: exactly 2 (not 3).
        let mut cas_object_count = 0usize;
        for shard in fs::read_dir(cas_dir.join("objects")).expect("read objects") {
            let shard_path = shard.expect("shard").path();
            for obj in fs::read_dir(shard_path).expect("read shard") {
                if obj.expect("obj").path().is_file() {
                    cas_object_count += 1;
                }
            }
        }
        assert_eq!(cas_object_count, 2);

        // Verify true O(1) hardlink zero-copy on Unix (same inode, link count >= 2).
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let cas_dup = cas_dir.join(&file_entries[0].cas_object_rel);
            let meta_src = fs::metadata(&file_a).expect("stat file_a");
            let meta_cas = fs::metadata(&cas_dup).expect("stat cas_dup");
            assert_eq!(meta_src.ino(), meta_cas.ino());
            assert!(meta_cas.nlink() >= 2);
        }
    }

    #[test]
    fn verify_composefs_manifest_succeeds_after_clean_emit() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("pkg-root");
        fs::create_dir_all(src.join("share")).expect("mkdir share");
        fs::write(src.join("share/data.bin"), vec![0x7Fu8; 20_000]).expect("write data");
        fs::write(src.join("empty"), b"").expect("write empty");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("manifest.json");

        let emitted = emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");
        let verified = verify_composefs_manifest(&manifest_path, &cas_dir).expect("verify");

        assert_eq!(emitted.manifest(), verified.manifest());
        assert_eq!(verified.verified_file_count(), 2);
    }

    #[test]
    fn verify_tampered_cas_object_fails_closed() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("pkg-root");
        fs::create_dir_all(&src).expect("mkdir");
        fs::write(src.join("payload.bin"), vec![0x33u8; 8192]).expect("write");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("manifest.json");
        let emitted = emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");

        let cas_obj = cas_dir.join(&emitted.manifest().entries[0].cas_object_rel);
        // Tamper in-place preserving exact file size (8192 bytes) to exercise hash check.
        let mut tampered = vec![0x33u8; 8192];
        tampered[4097] ^= 0xFF;
        fs::write(&cas_obj, tampered).expect("tamper cas object");

        let err =
            verify_composefs_manifest(&manifest_path, &cas_dir).expect_err("tampered CAS object must fail closed");
        assert!(err.message().contains("tampered CAS object"), "unexpected error: {}", err.message());
    }

    #[test]
    fn verify_missing_cas_object_fails_closed() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("pkg-root");
        fs::create_dir_all(&src).expect("mkdir");
        fs::write(src.join("tool.bin"), b"binary-bytes").expect("write");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("manifest.json");
        let emitted = emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");

        let cas_obj = cas_dir.join(&emitted.manifest().entries[0].cas_object_rel);
        fs::remove_file(&cas_obj).expect("delete cas object");

        let err = verify_composefs_manifest(&manifest_path, &cas_dir).expect_err("missing CAS object must fail closed");
        assert!(err.message().contains("missing CAS object"), "unexpected error: {}", err.message());
    }

    #[test]
    fn verify_tampered_manifest_metadata_or_traversal_fails_closed() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("pkg-root");
        fs::create_dir_all(&src).expect("mkdir");
        fs::write(src.join("hello.txt"), b"hello-composefs").expect("write");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("manifest.json");
        emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");

        let mut manifest: ComposefsManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).expect("read")).expect("parse");

        // Case 1: forge fsverity_sha256 without touching CAS file.
        manifest.entries[0].fsverity_sha256 = "f".repeat(64);
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).expect("encode")).expect("write forged");
        let err =
            verify_composefs_manifest(&manifest_path, &cas_dir).expect_err("forged fsverity_sha256 must fail closed");
        assert!(err.message().contains("fs-verity Merkle root mismatch"), "unexpected error: {}", err.message());

        // Case 2: inject path traversal into rel_path.
        manifest.entries[0].rel_path = "../escape.txt".to_string();
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).expect("encode")).expect("write traversal");
        let err2 = verify_composefs_manifest(&manifest_path, &cas_dir).expect_err("path traversal must fail closed");
        assert!(err2.message().contains("forbidden path traversal"), "unexpected error: {}", err2.message());
    }

    #[test]
    fn materialize_erofs_staging_tree_hardlinks_verified_cas_objects() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("closure");
        fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        fs::write(src.join("bin/app"), b"app-bytes-1234").expect("write app");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("composefs-manifest.json");
        let verified = emit_composefs_manifest(&src, &cas_dir, &manifest_path).expect("emit");

        let staging_dir = tmp.path().join("erofs-staging");
        let staged_count = materialize_erofs_staging_tree(&verified, &cas_dir, &staging_dir).expect("stage");
        assert_eq!(staged_count, 1);
        assert_eq!(fs::read(staging_dir.join("bin/app")).expect("read staged"), b"app-bytes-1234");

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let file_entry = verified
                .manifest()
                .entries
                .iter()
                .find(|entry| entry.kind == ComposefsEntryKind::File)
                .expect("file entry");
            let cas_meta = fs::metadata(cas_dir.join(&file_entry.cas_object_rel)).expect("stat cas");
            let staged_meta = fs::metadata(staging_dir.join("bin/app")).expect("stat staged");
            assert_eq!(cas_meta.ino(), staged_meta.ino());
        }
    }
}
