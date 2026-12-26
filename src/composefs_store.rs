//! Pure-Rust deterministic EROFS / `composefs` image manifest, 4 KiB-block Linux `fs-verity`
//! Merkle tree engine (SHA-256 & BLAKE3 with `O(log N)` page inclusion proofs), and `O(1)`
//! zero-materialization kernel mount planner backed by Aspen CAS
//! (`/var/lib/kiln-mantle/cas/objects`).
//!
//! Every regular file in a `/mantle/store` closure is indexed deterministically, ingested into
//! `<cas_dir>/objects/<b3[0..2]>/<b3>` via O(1) zero-copy hardlink when on the same
//! filesystem (falling back to atomic copy across mount boundaries), and bound to both
//! its BLAKE3 content digest and its Linux `fs/verity` 4 KiB Merkle tree root.
//!
//! Verification produces a sealed, unforgeable [`VerifiedComposefsImage`] witness that
//! cannot be constructed, cloned, copied, defaulted, or deserialized outside
//! [`build_composefs_closure_image`], [`emit_composefs_manifest`], and
//! [`verify_composefs_manifest`].

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crunch_store::Blake3Hex;
use crunch_store::store_prefix::CanonicalStorePrefix;
use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use sha2::Digest;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::errors::RunError;

/// Canonical JSON schema version for composefs/EROFS manifests.
pub const COMPOSEFS_MANIFEST_SCHEMA: &str = "mantle.composefs-image.v1";

/// Canonical JSON schema version for deterministic EROFS superblock descriptors.
pub const COMPOSEFS_SUPERBLOCK_SCHEMA: &str = "mantle.composefs-erofs-superblock.v1";

/// Canonical JSON schema version for O(1) zero-materialization composefs mount plans.
pub const COMPOSEFS_MOUNT_PLAN_SCHEMA: &str = "mantle.composefs-mount-plan.v1";

/// Linux `fs/verity` Merkle tree block size in bytes (4 KiB, `log_blocksize = 12`).
pub const FSVERITY_BLOCK_SIZE_BYTES: usize = 4096;

/// Digest width in bytes for 256-bit `fs-verity` algorithms (SHA-256 and BLAKE3).
pub const FSVERITY_DIGEST_BYTES: usize = 32;

/// SHA-256 digest width in bytes (`FS_VERITY_HASH_ALG_SHA256`).
pub const FSVERITY_SHA256_DIGEST_BYTES: usize = FSVERITY_DIGEST_BYTES;

/// Number of 32-byte child digests per 4 KiB Merkle tree block (`4096 / 32 = 128`).
pub const FSVERITY_HASHES_PER_BLOCK: usize = FSVERITY_BLOCK_SIZE_BYTES / FSVERITY_SHA256_DIGEST_BYTES;

/// Byte offset of the Linux EROFS v1 on-disk superblock (`EROFS_SUPER_OFFSET`).
pub const EROFS_SUPER_OFFSET_BYTES: usize = 1024;

/// Linux EROFS v1 superblock magic (`0xE0F5_E1E2`, little-endian).
pub const EROFS_SUPER_MAGIC_V1: u32 = 0xE0F5_E1E2;

/// Fixed size of Linux `struct erofs_super_block` in bytes.
pub const EROFS_SUPER_BLOCK_BYTES: usize = 128;

/// Linux `fsverity_descriptor` wire size in bytes.
const FSVERITY_DESCRIPTOR_SIZE_BYTES: usize = 256;

/// Linux `fsverity_descriptor` format version (`1`).
const FSVERITY_DESCRIPTOR_VERSION: u8 = 1;

/// Linux `FS_VERITY_HASH_ALG_SHA256` algorithm identifier (`1`).
const FSVERITY_HASH_ALG_SHA256: u8 = 1;

/// Mantle domain-separated `fs-verity` BLAKE3 algorithm identifier (`3`).
const FSVERITY_HASH_ALG_BLAKE3: u8 = 3;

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

/// Domain separation prefix for `plan_blake3` in [`ComposefsMountPlan`].
const MOUNT_PLAN_HASH_DOMAIN: &[u8] = b"mantle.composefs-mount-plan.v1\0";

/// Magic header starting block 1 of the deterministic composefs/EROFS metadata payload.
const COMPOSEFS_METACOPY_MAGIC: &[u8; 8] = b"MNTLCFS1";

/// Monotonic counter for atomic temporary file suffixes.
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Hash algorithm supported by Mantle's 4 KiB-block `fs-verity` Merkle tree engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsverityHashAlgorithm {
    /// Linux kernel standard `FS_VERITY_HASH_ALG_SHA256` (4 KiB blocks, zero salt).
    Sha256,
    /// Mantle native BLAKE3 4 KiB Merkle tree mode (4 KiB blocks, zero salt).
    Blake3,
}

impl FsverityHashAlgorithm {
    /// Stable lowercase identifier for this `fs-verity` hash mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Blake3 => "blake3",
        }
    }

    const fn descriptor_alg_id(self) -> u8 {
        match self {
            Self::Sha256 => FSVERITY_HASH_ALG_SHA256,
            Self::Blake3 => FSVERITY_HASH_ALG_BLAKE3,
        }
    }

    fn hash_block_4k(self, block: &[u8; FSVERITY_BLOCK_SIZE_BYTES]) -> [u8; FSVERITY_DIGEST_BYTES] {
        match self {
            Self::Sha256 => sha256_block_4k(block),
            Self::Blake3 => *blake3::hash(block).as_bytes(),
        }
    }

    fn hash_descriptor(self, descriptor: &[u8; FSVERITY_DESCRIPTOR_SIZE_BYTES]) -> [u8; FSVERITY_DIGEST_BYTES] {
        match self {
            Self::Sha256 => {
                let digest = Sha256::digest(descriptor);
                let mut out = [0u8; FSVERITY_DIGEST_BYTES];
                out.copy_from_slice(&digest);
                out
            }
            Self::Blake3 => *blake3::hash(descriptor).as_bytes(),
        }
    }
}

/// Complete deterministic 4 KiB-block `fs-verity` Merkle tree for a regular file.
///
/// `levels[0]` holds the 4 KiB data page leaf digests; each subsequent level groups up to
/// [`FSVERITY_HASHES_PER_BLOCK`] (`128`) child digests into zero-padded 4 KiB blocks until
/// the final level contains the single root digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleVerityTree {
    /// Hash algorithm used for 4 KiB page leaves, internal blocks, and descriptor measurement.
    pub algorithm: FsverityHashAlgorithm,
    /// Fixed Merkle tree block size in bytes (`4096`).
    pub block_size_bytes: usize,
    /// Exact logical file size in bytes.
    pub data_size_bytes: u64,
    /// Number of 4 KiB data pages (`ceil(data_size_bytes / 4096)`, `0` for empty files).
    pub page_count: u64,
    /// Bottom-up Merkle tree levels (`levels[0]` = leaf page digests; empty for 0-byte files).
    pub levels: Vec<Vec<[u8; FSVERITY_DIGEST_BYTES]>>,
    /// 32-byte Merkle tree root digest (`[0u8; 32]` for empty files).
    pub root_digest: [u8; FSVERITY_DIGEST_BYTES],
    /// 32-byte `fsverity_descriptor` measurement digest binding `(version, alg, blocksize, size,
    /// root)`.
    pub descriptor_digest: [u8; FSVERITY_DIGEST_BYTES],
}

impl MerkleVerityTree {
    /// Lowercase 64-hex encoding of [`Self::root_digest`].
    #[must_use]
    pub fn root_hex(&self) -> String {
        HEXLOWER.encode(&self.root_digest)
    }

    /// Lowercase 64-hex encoding of [`Self::descriptor_digest`].
    #[must_use]
    pub fn descriptor_hex(&self) -> String {
        HEXLOWER.encode(&self.descriptor_digest)
    }

    /// Slice of 4 KiB leaf page digests (`levels[0]`, empty for 0-byte files).
    #[must_use]
    pub fn leaf_digests(&self) -> &[[u8; FSVERITY_DIGEST_BYTES]] {
        self.levels.first().map_or(&[], Vec::as_slice)
    }

    /// Number of levels in the Merkle tree (`0` for empty files, `1` for `<= 4 KiB`).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.levels.len()
    }

    /// Generate an `O(log N)` Merkle inclusion proof for 4 KiB data page `page_index`.
    pub fn proof_for_page(&self, page_index: u64) -> Result<FsverityPageProof, RunError> {
        if self.page_count == 0 || self.levels.is_empty() {
            return Err(RunError::Build(
                "composefs: cannot construct fs-verity page proof for an empty file".to_string(),
            ));
        }
        if page_index >= self.page_count {
            return Err(RunError::Build(format!(
                "composefs: fs-verity page_index {page_index} out of bounds for page_count {}",
                self.page_count
            )));
        }

        let step_count = self.levels.len().saturating_sub(1);
        let mut steps = Vec::with_capacity(step_count);
        let mut current_idx = usize::try_from(page_index)
            .map_err(|_| RunError::Build("composefs: fs-verity page_index exceeds addressable usize".to_string()))?;

        for level_nodes in self.levels.iter().take(step_count) {
            let group_index = current_idx / FSVERITY_HASHES_PER_BLOCK;
            let slot_in_block = current_idx % FSVERITY_HASHES_PER_BLOCK;
            let group_start = group_index
                .checked_mul(FSVERITY_HASHES_PER_BLOCK)
                .ok_or_else(|| RunError::Build("composefs: fs-verity Merkle group start index overflow".to_string()))?;
            let group_end = group_start
                .checked_add(FSVERITY_HASHES_PER_BLOCK)
                .map_or(level_nodes.len(), |end| end.min(level_nodes.len()));

            let group_slice = level_nodes.get(group_start..group_end).ok_or_else(|| {
                RunError::Build("composefs: fs-verity Merkle tree level slice out of bounds".to_string())
            })?;
            if slot_in_block >= group_slice.len() {
                return Err(RunError::Build(
                    "composefs: fs-verity Merkle slot index exceeds block group length".to_string(),
                ));
            }

            let prefix_siblings = group_slice[..slot_in_block].to_vec();
            let suffix_siblings = group_slice[slot_in_block.saturating_add(1)..].to_vec();

            steps.push(FsverityProofStep {
                slot_in_block,
                prefix_siblings,
                suffix_siblings,
            });
            current_idx = group_index;
        }

        Ok(FsverityPageProof {
            algorithm: self.algorithm,
            block_size_bytes: self.block_size_bytes,
            data_size_bytes: self.data_size_bytes,
            page_count: self.page_count,
            page_index,
            steps,
            descriptor_digest: self.descriptor_digest,
        })
    }
}

/// Single parent-block sibling step in an `O(log_128 N)` `fs-verity` Merkle inclusion proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsverityProofStep {
    /// Slot index (`0..128`) occupied by the proved digest inside its 4 KiB parent block.
    pub slot_in_block: usize,
    /// Sibling digests occupying slots `0..slot_in_block`.
    pub prefix_siblings: Vec<[u8; FSVERITY_DIGEST_BYTES]>,
    /// Sibling digests occupying slots `(slot_in_block + 1)..group_len`.
    pub suffix_siblings: Vec<[u8; FSVERITY_DIGEST_BYTES]>,
}

/// Self-contained `O(log N)` Merkle inclusion proof binding a single 4 KiB data page (or leaf
/// digest) to a file's `fs-verity` Merkle root and descriptor digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsverityPageProof {
    /// Hash algorithm (`Sha256` or `Blake3`).
    pub algorithm: FsverityHashAlgorithm,
    /// Fixed 4 KiB block size (`4096`).
    pub block_size_bytes: usize,
    /// Logical file byte length covered by the Merkle tree.
    pub data_size_bytes: u64,
    /// Total 4 KiB data pages in the file.
    pub page_count: u64,
    /// Zero-based 4 KiB page index proven by this inclusion path.
    pub page_index: u64,
    /// Bottom-up sibling steps from leaf level up to the single root block.
    pub steps: Vec<FsverityProofStep>,
    /// Expected 32-byte `fsverity_descriptor` measurement digest.
    pub descriptor_digest: [u8; FSVERITY_DIGEST_BYTES],
}

/// Filesystem node kind recorded in a [`ComposefsManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ComposefsEntryKind {
    File,
    Dir,
    Symlink,
}

fn serialize_optional_blake3_or_empty<S: Serializer>(
    value: &Option<Blake3Hex>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(value.as_deref().unwrap_or(""))
}

fn deserialize_optional_blake3_or_empty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Blake3Hex>, D::Error> {
    let raw = String::deserialize(deserializer)?;
    if raw.is_empty() {
        Ok(None)
    } else {
        Blake3Hex::parse_owned(raw).map(Some).map_err(serde::de::Error::custom)
    }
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
    /// Lowercase 64-hex BLAKE3 digest (`File` content or `Symlink` target; `None` / `""` for
    /// `Dir`).
    #[serde(
        serialize_with = "serialize_optional_blake3_or_empty",
        deserialize_with = "deserialize_optional_blake3_or_empty"
    )]
    pub blake3: Option<Blake3Hex>,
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

/// Deterministic EROFS v1 / `composefs` superblock descriptor sealing the zero-materialization
/// metadata image and its 4 KiB `fs-verity` Merkle roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErofsSuperblockDescriptor {
    /// Fixed schema identifier: [`COMPOSEFS_SUPERBLOCK_SCHEMA`].
    pub schema: String,
    /// Canonical store prefix bound to this closure image (e.g. `"/mantle/store"`).
    pub store_prefix: String,
    /// Logical image identifier matching [`ComposefsManifest::image_name`].
    pub image_name: String,
    /// Linux EROFS v1 on-disk superblock magic (`0xE0F5_E1E2`).
    pub erofs_magic: u32,
    /// Log2 block size (`12` => 4096-byte blocks).
    pub blkszbits: u8,
    /// Total inodes in the EROFS metadata image (`1` root dir + entries).
    pub inode_count: u64,
    /// Total 4 KiB blocks in the serialized composefs/EROFS superblock image.
    pub block_count: u64,
    /// Exact byte length of the 4 KiB-aligned deterministic superblock image.
    pub image_size_bytes: u64,
    /// Number of unique deduplicated CAS blobs referenced by regular files.
    pub unique_cas_blob_count: u64,
    /// Number of regular files deduplicated onto already-indexed CAS objects.
    pub deduplicated_file_count: u64,
    /// Lowercase 64-hex BLAKE3 digest of the deterministic binary superblock image.
    pub superblock_image_blake3: String,
    /// Lowercase 64-hex Linux `fs-verity` SHA-256 4 KiB Merkle root of the superblock image.
    pub superblock_fsverity_sha256: String,
    /// Lowercase 64-hex Linux `FS_IOC_MEASURE_VERITY` SHA-256 descriptor digest of the superblock
    /// image.
    pub superblock_fsverity_descriptor_sha256: String,
    /// Lowercase 64-hex `fs-verity` BLAKE3 4 KiB Merkle root of the superblock image.
    pub superblock_fsverity_blake3: String,
}

/// Canonical `O(1)` zero-materialization Linux `composefs` / `overlay` kernel mount plan
/// generated exclusively from a sealed [`VerifiedComposefsImage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposefsMountPlan {
    /// Fixed schema identifier: [`COMPOSEFS_MOUNT_PLAN_SCHEMA`].
    pub schema: String,
    /// Primary kernel filesystem type (`"composefs"`).
    pub filesystem_type: String,
    /// Kernel overlay backing driver (`"overlay"`).
    pub overlay_driver: String,
    /// Canonical store prefix exposed by this generation (e.g. `"/mantle/store"`).
    pub store_prefix: String,
    /// Logical image identifier from [`VerifiedComposefsImage`].
    pub image_name: String,
    /// Path to the verified deterministic `.composefs.erofs` superblock image.
    pub superblock_image_path: PathBuf,
    /// Target read-only mountpoint path.
    pub mountpoint: PathBuf,
    /// Aspen CAS base directory bound via `basedir=<cas_dir>`.
    pub cas_basedir: PathBuf,
    /// Lowercase 64-hex Linux `fs-verity` SHA-256 Merkle root bound via `digest=<fsverity_root>`.
    pub fsverity_root_digest: String,
    /// Lowercase 64-hex `FS_IOC_MEASURE_VERITY` SHA-256 descriptor digest of the superblock image.
    pub fsverity_descriptor_digest: String,
    /// Lowercase 64-hex sealing BLAKE3 digest of the verified manifest.
    pub manifest_blake3: String,
    /// Canonical ordered kernel mount options (`basedir=...`, `digest=...`, `verity=require`, `ro`,
    /// `nosuid`, `nodev`).
    pub mount_options: Vec<String>,
    /// Comma-joined Linux `mount(2)` option string.
    pub mount_options_string: String,
    /// Number of regular files exposed via O(1) CAS redirection.
    pub indexed_file_count: u64,
    /// Number of unique deduplicated CAS blobs backing this mount.
    pub unique_cas_blob_count: u64,
    /// Guaranteed zero file extractions required for generation activation (`0`).
    pub extracted_file_count: u64,
    /// Guaranteed zero bytes copied during O(1) generation activation (`0`).
    pub copied_bytes: u64,
    /// Lowercase 64-hex BLAKE3 digest sealing this canonical mount plan.
    pub plan_blake3: String,
}

/// Sealed compile-time witness proving a [`ComposefsManifest`], its deterministic EROFS
/// superblock descriptor, and every referenced CAS object passed fail-closed BLAKE3 and
/// Linux `fs-verity` SHA-256 Merkle verification.
///
/// This type intentionally has private fields, no `pub fn new`, no `Default`, no `Clone`,
/// no `Copy`, and no `Deserialize`. It can only be constructed by
/// [`build_composefs_closure_image`], [`emit_composefs_manifest`], or
/// [`verify_composefs_manifest`].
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
/// Copying a verified witness permit is rejected at compile time:
///
/// ```compile_fail
/// use mantle::composefs_store::VerifiedComposefsImage;
///
/// fn assert_copy<T: Copy>() {}
/// assert_copy::<VerifiedComposefsImage>();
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
///
/// Deserializing a verified witness from untrusted bytes is rejected at compile time:
///
/// ```compile_fail
/// use mantle::composefs_store::VerifiedComposefsImage;
///
/// fn assert_deserialize<'de, T: serde::Deserialize<'de>>() {}
/// assert_deserialize::<VerifiedComposefsImage>();
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedComposefsImage {
    manifest: ComposefsManifest,
    manifest_path: PathBuf,
    erofs_spec: ErofsStagingSpec,
    superblock_descriptor: ErofsSuperblockDescriptor,
    superblock_image_path: PathBuf,
    store_prefix: String,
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

    /// Return the deterministic [`ErofsSuperblockDescriptor`] bound to this verified image.
    #[must_use]
    pub fn superblock_descriptor(&self) -> &ErofsSuperblockDescriptor {
        &self.superblock_descriptor
    }

    /// Return the path to the deterministic `.composefs.erofs` superblock image.
    #[must_use]
    pub fn superblock_image_path(&self) -> &Path {
        &self.superblock_image_path
    }

    /// Return the canonical store prefix sealed into this verified image (e.g. `"/mantle/store"`).
    #[must_use]
    pub fn store_prefix(&self) -> &str {
        &self.store_prefix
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

    /// Return the count of unique deduplicated CAS blobs referenced by this image.
    #[must_use]
    pub fn unique_cas_blob_count(&self) -> u64 {
        self.superblock_descriptor.unique_cas_blob_count
    }

    /// Return the count of regular files deduplicated onto already-indexed CAS objects.
    #[must_use]
    pub fn deduplicated_file_count(&self) -> u64 {
        self.superblock_descriptor.deduplicated_file_count
    }
}

/// Compute the complete deterministic 4 KiB-block `fs-verity` Merkle tree for `bytes`
/// using `algorithm` (`Sha256` or `Blake3`).
///
/// - An empty file (`bytes.is_empty()`) produces `page_count = 0`, empty `levels`, and `root_digest
///   = [0u8; 32]`.
/// - Otherwise, `bytes` is split into 4096-byte pages (zero-padding the final partial page to 4096
///   bytes), each page is hashed into `levels[0]`, and each parent level packs up to 128 child
///   32-byte digests into zero-padded 4096-byte blocks until a single 32-byte root digest remains.
#[must_use]
pub fn compute_fsverity_merkle_tree(bytes: &[u8], algorithm: FsverityHashAlgorithm) -> MerkleVerityTree {
    let data_size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if bytes.is_empty() {
        let root_digest = [0u8; FSVERITY_DIGEST_BYTES];
        let descriptor_digest = compute_fsverity_descriptor_digest_from_root(algorithm, 0, &root_digest);
        return MerkleVerityTree {
            algorithm,
            block_size_bytes: FSVERITY_BLOCK_SIZE_BYTES,
            data_size_bytes: 0,
            page_count: 0,
            levels: Vec::new(),
            root_digest,
            descriptor_digest,
        };
    }

    let mut current_level = hash_data_blocks_4k_with_alg(bytes, algorithm);
    let page_count = u64::try_from(current_level.len()).unwrap_or(u64::MAX);
    let mut levels: Vec<Vec<[u8; FSVERITY_DIGEST_BYTES]>> = Vec::with_capacity(4);
    levels.push(current_level.clone());

    for _level in 0..MAX_MERKLE_LEVELS {
        if current_level.len() <= 1 {
            break;
        }
        current_level = hash_digest_level_4k_with_alg(&current_level, algorithm);
        levels.push(current_level.clone());
    }

    let root_digest = current_level.into_iter().next().unwrap_or([0u8; FSVERITY_DIGEST_BYTES]);
    let descriptor_digest = compute_fsverity_descriptor_digest_from_root(algorithm, data_size_bytes, &root_digest);

    MerkleVerityTree {
        algorithm,
        block_size_bytes: FSVERITY_BLOCK_SIZE_BYTES,
        data_size_bytes,
        page_count,
        levels,
        root_digest,
        descriptor_digest,
    }
}

/// Verify an `O(log N)` `fs-verity` Merkle inclusion proof for a pre-hashed 4 KiB leaf digest
/// against `expected_root`. Fails closed on any shape, index, sibling, root, or descriptor
/// mismatch.
pub fn verify_fsverity_leaf_proof(
    leaf_digest: &[u8; FSVERITY_DIGEST_BYTES],
    proof: &FsverityPageProof,
    expected_root: &[u8; FSVERITY_DIGEST_BYTES],
) -> Result<(), RunError> {
    if proof.block_size_bytes != FSVERITY_BLOCK_SIZE_BYTES {
        return Err(RunError::Build(format!(
            "composefs: invalid fs-verity proof block_size_bytes {}, expected {FSVERITY_BLOCK_SIZE_BYTES}",
            proof.block_size_bytes
        )));
    }
    if proof.data_size_bytes == 0 || proof.page_count == 0 {
        return Err(RunError::Build("composefs: fs-verity leaf proof cannot verify an empty file".to_string()));
    }

    let block_size_u64 = u64::try_from(FSVERITY_BLOCK_SIZE_BYTES).unwrap_or(4096);
    let expected_page_count = proof.data_size_bytes.div_ceil(block_size_u64);
    if proof.page_count != expected_page_count {
        return Err(RunError::Build(format!(
            "composefs: fs-verity proof page_count {} disagrees with data_size_bytes {} (expected {expected_page_count})",
            proof.page_count, proof.data_size_bytes
        )));
    }
    if proof.page_index >= proof.page_count {
        return Err(RunError::Build(format!(
            "composefs: fs-verity proof page_index {} out of bounds for page_count {}",
            proof.page_index, proof.page_count
        )));
    }

    let expected_steps = expected_merkle_proof_step_count(proof.page_count)?;
    if proof.steps.len() != expected_steps {
        return Err(RunError::Build(format!(
            "composefs: fs-verity proof step count {} does not match expected tree depth {expected_steps}",
            proof.steps.len()
        )));
    }

    let fanout_u64 = u64::try_from(FSVERITY_HASHES_PER_BLOCK).unwrap_or(128);
    let mut level_node_count = proof.page_count;
    let mut current_idx = proof.page_index;
    let mut current_digest = *leaf_digest;

    for (step_idx, step) in proof.steps.iter().enumerate() {
        let expected_slot_u64 = current_idx % fanout_u64;
        let expected_slot = usize::try_from(expected_slot_u64)
            .map_err(|_| RunError::Build("composefs: fs-verity proof slot overflow".to_string()))?;
        if step.slot_in_block != expected_slot {
            return Err(RunError::Build(format!(
                "composefs: fs-verity proof step {step_idx} slot {} does not match expected slot {expected_slot}",
                step.slot_in_block
            )));
        }

        let group_start = (current_idx / fanout_u64)
            .checked_mul(fanout_u64)
            .ok_or_else(|| RunError::Build("composefs: fs-verity proof group_start overflow".to_string()))?;
        let remaining_in_level = level_node_count
            .checked_sub(group_start)
            .ok_or_else(|| RunError::Build("composefs: fs-verity proof group_start exceeds level width".to_string()))?;
        let expected_group_len = usize::try_from(remaining_in_level.min(fanout_u64))
            .map_err(|_| RunError::Build("composefs: fs-verity proof group length overflow".to_string()))?;

        if step.prefix_siblings.len() != expected_slot {
            return Err(RunError::Build(format!(
                "composefs: fs-verity proof step {step_idx} prefix_siblings len {} != slot {expected_slot}",
                step.prefix_siblings.len()
            )));
        }
        let actual_group_len = step
            .prefix_siblings
            .len()
            .checked_add(1)
            .and_then(|n| n.checked_add(step.suffix_siblings.len()))
            .ok_or_else(|| RunError::Build("composefs: fs-verity proof group size overflow".to_string()))?;
        if actual_group_len != expected_group_len {
            return Err(RunError::Build(format!(
                "composefs: fs-verity proof step {step_idx} block arity {actual_group_len} != expected {expected_group_len}",
            )));
        }

        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        for (idx, sibling) in step.prefix_siblings.iter().enumerate() {
            let start = idx.saturating_mul(FSVERITY_DIGEST_BYTES);
            let end = start.saturating_add(FSVERITY_DIGEST_BYTES);
            block[start..end].copy_from_slice(sibling);
        }
        let self_start = expected_slot.saturating_mul(FSVERITY_DIGEST_BYTES);
        let self_end = self_start.saturating_add(FSVERITY_DIGEST_BYTES);
        block[self_start..self_end].copy_from_slice(&current_digest);
        for (offset, sibling) in step.suffix_siblings.iter().enumerate() {
            let slot = expected_slot.saturating_add(1).saturating_add(offset);
            let start = slot.saturating_mul(FSVERITY_DIGEST_BYTES);
            let end = start.saturating_add(FSVERITY_DIGEST_BYTES);
            block[start..end].copy_from_slice(sibling);
        }

        current_digest = proof.algorithm.hash_block_4k(&block);
        current_idx /= fanout_u64;
        level_node_count = level_node_count.div_ceil(fanout_u64);
    }

    if level_node_count != 1 || current_idx != 0 {
        return Err(RunError::Build("composefs: fs-verity proof did not converge to a single root node".to_string()));
    }

    if !bool::from(current_digest.ct_eq(expected_root)) {
        return Err(RunError::Build(format!(
            "composefs: fs-verity Merkle proof root mismatch ({}) for page {}: expected '{}', computed '{}'",
            proof.algorithm.as_str(),
            proof.page_index,
            HEXLOWER.encode(expected_root),
            HEXLOWER.encode(&current_digest),
        )));
    }

    let expected_descriptor =
        compute_fsverity_descriptor_digest_from_root(proof.algorithm, proof.data_size_bytes, &current_digest);
    if !bool::from(proof.descriptor_digest.ct_eq(&expected_descriptor)) {
        return Err(RunError::Build(format!(
            "composefs: fs-verity descriptor digest mismatch ({}) for page {}: proof has '{}', expected '{}'",
            proof.algorithm.as_str(),
            proof.page_index,
            HEXLOWER.encode(&proof.descriptor_digest),
            HEXLOWER.encode(&expected_descriptor),
        )));
    }

    Ok(())
}

/// Verify a raw 4 KiB page slice `page_bytes` against an `O(log N)` `fs-verity` Merkle inclusion
/// proof and `expected_root`. Any 1-bit flip or page length mismatch fails closed.
pub fn verify_fsverity_page_proof(
    page_bytes: &[u8],
    proof: &FsverityPageProof,
    expected_root: &[u8; FSVERITY_DIGEST_BYTES],
) -> Result<(), RunError> {
    if proof.block_size_bytes != FSVERITY_BLOCK_SIZE_BYTES {
        return Err(RunError::Build(format!(
            "composefs: invalid fs-verity page proof block_size_bytes {}, expected {FSVERITY_BLOCK_SIZE_BYTES}",
            proof.block_size_bytes
        )));
    }
    if proof.data_size_bytes == 0 || proof.page_count == 0 {
        return Err(RunError::Build("composefs: fs-verity page proof cannot verify an empty file".to_string()));
    }
    if proof.page_index >= proof.page_count {
        return Err(RunError::Build(format!(
            "composefs: fs-verity page_index {} out of bounds for page_count {}",
            proof.page_index, proof.page_count
        )));
    }

    let block_size_u64 = u64::try_from(FSVERITY_BLOCK_SIZE_BYTES).unwrap_or(4096);
    let byte_offset = proof
        .page_index
        .checked_mul(block_size_u64)
        .ok_or_else(|| RunError::Build("composefs: fs-verity page byte offset overflow".to_string()))?;
    if byte_offset >= proof.data_size_bytes {
        return Err(RunError::Build(format!(
            "composefs: fs-verity page offset {byte_offset} exceeds data_size_bytes {}",
            proof.data_size_bytes
        )));
    }
    let remaining = proof
        .data_size_bytes
        .checked_sub(byte_offset)
        .ok_or_else(|| RunError::Build("composefs: fs-verity remaining page byte underflow".to_string()))?;
    let expected_page_len = usize::try_from(remaining.min(block_size_u64))
        .map_err(|_| RunError::Build("composefs: fs-verity expected page length overflow".to_string()))?;
    if page_bytes.len() != expected_page_len {
        return Err(RunError::Build(format!(
            "composefs: fs-verity page {} length mismatch: got {} bytes, expected {expected_page_len}",
            proof.page_index,
            page_bytes.len()
        )));
    }

    let mut padded_block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
    padded_block[..page_bytes.len()].copy_from_slice(page_bytes);
    let leaf_digest = proof.algorithm.hash_block_4k(&padded_block);
    verify_fsverity_leaf_proof(&leaf_digest, proof, expected_root)
}

/// Verify a single 4 KiB page slice + `fs-verity` SHA-256 inclusion proof for entry `rel_path`
/// inside a sealed [`VerifiedComposefsImage`].
pub fn verify_entry_page_against_image(
    verified: &VerifiedComposefsImage,
    rel_path: &str,
    page_bytes: &[u8],
    proof: &FsverityPageProof,
) -> Result<(), RunError> {
    validate_rel_path(rel_path)?;
    if proof.algorithm != FsverityHashAlgorithm::Sha256 {
        return Err(RunError::Build(format!(
            "composefs: entry '{rel_path}' verification requires sha256 fs-verity proof, got '{}'",
            proof.algorithm.as_str()
        )));
    }

    let idx = verified
        .manifest
        .entries
        .binary_search_by(|entry| entry.rel_path.as_str().cmp(rel_path))
        .map_err(|_| RunError::Build(format!("composefs: entry '{rel_path}' not found in verified manifest")))?;
    let entry = &verified.manifest.entries[idx];
    if entry.kind != ComposefsEntryKind::File {
        return Err(RunError::Build(format!(
            "composefs: entry '{rel_path}' is not a regular file and has no fs-verity tree"
        )));
    }
    if proof.data_size_bytes != entry.size {
        return Err(RunError::Build(format!(
            "composefs: proof data_size_bytes {} disagrees with manifest size {} for '{rel_path}'",
            proof.data_size_bytes, entry.size
        )));
    }

    let expected_root = decode_hex_digest_256(&entry.fsverity_sha256, "entry fsverity_sha256")?;
    verify_fsverity_page_proof(page_bytes, proof, &expected_root)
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

    let mut current_level = hash_data_blocks_4k_with_alg(bytes, FsverityHashAlgorithm::Sha256);

    for _level in 0..MAX_MERKLE_LEVELS {
        if current_level.len() <= 1 {
            break;
        }
        current_level = hash_digest_level_4k_with_alg(&current_level, FsverityHashAlgorithm::Sha256);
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
    compute_fsverity_descriptor_digest_from_root(FsverityHashAlgorithm::Sha256, data_size_u64, &root_hash)
}

/// Walk a `/mantle/store` closure directory in deterministic sorted order, enforce fail-closed
/// canonical store-prefix, path-traversal, and symlink-escape guards, index every regular file
/// into `<cas_dir>/objects/<b3[0..2]>/<b3>` with zero-copy hardlink deduplication, compute 4 KiB
/// `fs-verity` Merkle roots, serialize the deterministic composefs manifest, EROFS staging spec,
/// and 4 KiB-aligned binary EROFS/composefs superblock image + descriptor, and return a sealed
/// [`VerifiedComposefsImage`].
pub fn build_composefs_closure_image(
    closure_dir: &Path,
    store_prefix: &str,
    cas_dir: &Path,
    out_manifest_path: &Path,
) -> Result<VerifiedComposefsImage, RunError> {
    let canonical_prefix = validate_canonical_store_prefix(store_prefix)?;
    validate_no_parent_traversal(closure_dir, "closure_dir")?;
    validate_no_parent_traversal(cas_dir, "cas_dir")?;
    validate_no_parent_traversal(out_manifest_path, "out_manifest_path")?;

    let source_meta = fs::symlink_metadata(closure_dir).map_err(|err| {
        RunError::Internal(format!("composefs: failed to inspect closure_dir '{}': {err}", closure_dir.display()))
    })?;
    if !source_meta.is_dir() {
        return Err(RunError::Build(format!(
            "composefs: closure_dir '{}' must be a real directory (not a symlink or file)",
            closure_dir.display()
        )));
    }

    let objects_dir = cas_dir.join("objects");
    fs::create_dir_all(&objects_dir).map_err(|err| {
        RunError::Internal(format!("composefs: failed to create CAS objects dir '{}': {err}", objects_dir.display()))
    })?;

    let image_name = derive_image_name(closure_dir);
    let cas_root = cas_dir.to_string_lossy().into_owned();
    let collected = collect_sorted_entries(closure_dir, cas_dir, canonical_prefix.root())?;

    let (erofs_spec, erofs_image_blake3) = build_erofs_spec(&image_name, &cas_root, &collected)?;
    let (superblock_bytes, superblock_descriptor) =
        build_erofs_superblock_image(&image_name, canonical_prefix.root(), &collected)?;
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

    let superblock_image_path = erofs_superblock_image_sibling_path(out_manifest_path);
    write_file_atomic(&superblock_image_path, &superblock_bytes)?;

    let superblock_desc_path = erofs_superblock_descriptor_sibling_path(out_manifest_path);
    let superblock_desc_json = serialize_pretty_json(&superblock_descriptor, "composefs EROFS superblock descriptor")?;
    write_file_atomic(&superblock_desc_path, superblock_desc_json.as_bytes())?;

    Ok(VerifiedComposefsImage {
        manifest,
        manifest_path: out_manifest_path.to_path_buf(),
        erofs_spec,
        superblock_descriptor,
        superblock_image_path,
        store_prefix: canonical_prefix.root().to_string(),
        _seal: (),
    })
}

/// Walk `source_dir` in deterministic sorted order, ingest every regular file into
/// `<cas_dir>/objects/<b3[0..2]>/<b3>` via O(1) zero-copy hardlink (or atomic copy
/// fallback across filesystems), write canonical `composefs-manifest.json` at
/// `out_manifest_path` plus sibling deterministic EROFS spec/superblock artifacts, and return
/// a sealed [`VerifiedComposefsImage`] bound to the canonical `/mantle/store` prefix.
pub fn emit_composefs_manifest(
    source_dir: &Path,
    cas_dir: &Path,
    out_manifest_path: &Path,
) -> Result<VerifiedComposefsImage, RunError> {
    build_composefs_closure_image(source_dir, MANTLE_STORE_ROOT, cas_dir, out_manifest_path)
}

/// Re-read and fail-closed verify `manifest_path`, any sibling deterministic EROFS superblock
/// image, and every referenced CAS object in `cas_dir` against both its BLAKE3 digest and Linux
/// `fs-verity` SHA-256 4 KiB Merkle root.
///
/// Fails closed on any schema mismatch, unsorted/duplicate/unsafe path, symlink escape, manifest
/// hash mismatch, superblock image tampering, missing CAS object, size mismatch, BLAKE3 mismatch,
/// or `fs-verity` Merkle root mismatch.
pub fn verify_composefs_manifest(manifest_path: &Path, cas_dir: &Path) -> Result<VerifiedComposefsImage, RunError> {
    validate_no_parent_traversal(manifest_path, "manifest_path")?;
    validate_no_parent_traversal(cas_dir, "cas_dir")?;

    let raw = fs::read_to_string(manifest_path).map_err(|err| {
        RunError::Internal(format!("composefs: failed to read manifest '{}': {err}", manifest_path.display()))
    })?;

    let manifest: ComposefsManifest = serde_json::from_str(&raw).map_err(|err| {
        RunError::Build(format!("composefs: failed to parse manifest '{}': {err}", manifest_path.display()))
    })?;

    validate_manifest_header(&manifest)?;

    let superblock_desc_path = erofs_superblock_descriptor_sibling_path(manifest_path);
    let store_prefix = if superblock_desc_path.is_file() {
        let desc_raw = fs::read_to_string(&superblock_desc_path).map_err(|err| {
            RunError::Build(format!(
                "composefs: failed to read EROFS superblock descriptor '{}': {err}",
                superblock_desc_path.display()
            ))
        })?;
        let parsed_desc: ErofsSuperblockDescriptor = serde_json::from_str(&desc_raw).map_err(|err| {
            RunError::Build(format!(
                "composefs: failed to parse EROFS superblock descriptor '{}': {err}",
                superblock_desc_path.display()
            ))
        })?;
        validate_canonical_store_prefix(&parsed_desc.store_prefix)?.root().to_string()
    } else {
        MANTLE_STORE_ROOT.to_string()
    };

    validate_and_verify_entries(&manifest.entries, cas_dir, &store_prefix)?;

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

    let (expected_superblock_bytes, superblock_descriptor) =
        build_erofs_superblock_image(&manifest.image_name, &store_prefix, &manifest.entries)?;
    let superblock_image_path = erofs_superblock_image_sibling_path(manifest_path);

    if superblock_desc_path.is_file() {
        let desc_raw = fs::read_to_string(&superblock_desc_path).map_err(|err| {
            RunError::Build(format!(
                "composefs: failed to read EROFS superblock descriptor '{}': {err}",
                superblock_desc_path.display()
            ))
        })?;
        let disk_desc: ErofsSuperblockDescriptor = serde_json::from_str(&desc_raw).map_err(|err| {
            RunError::Build(format!(
                "composefs: failed to parse EROFS superblock descriptor '{}': {err}",
                superblock_desc_path.display()
            ))
        })?;
        if disk_desc != superblock_descriptor {
            return Err(RunError::Build(format!(
                "composefs: EROFS superblock descriptor '{}' does not match verified manifest",
                superblock_desc_path.display()
            )));
        }
    }

    if superblock_image_path.is_file() {
        verify_superblock_bytes_against_descriptor(
            &superblock_image_path,
            &superblock_descriptor,
            Some(&expected_superblock_bytes),
        )?;
    }

    Ok(VerifiedComposefsImage {
        manifest,
        manifest_path: manifest_path.to_path_buf(),
        erofs_spec,
        superblock_descriptor,
        superblock_image_path,
        store_prefix,
        _seal: (),
    })
}

/// Fail-closed verification of the on-disk `.composefs.erofs` superblock image referenced by a
/// [`VerifiedComposefsImage`] witness (magic, block alignment, BLAKE3, SHA-256 `fs-verity` root,
/// and BLAKE3 `fs-verity` root).
pub fn verify_composefs_superblock_image(verified: &VerifiedComposefsImage) -> Result<(), RunError> {
    verify_superblock_bytes_against_descriptor(&verified.superblock_image_path, &verified.superblock_descriptor, None)
}

/// Emit a canonical, zero-extraction `O(1)` Linux kernel `composefs` / `overlay` mount plan
/// sealed by `verified`.
///
/// Strictly `O(1)`: performs zero per-file iteration, zero file copies, and zero extractions
/// regardless of closure size (`extracted_file_count = 0`, `copied_bytes = 0`).
pub fn build_o1_mount_plan(
    verified: &VerifiedComposefsImage,
    cas_dir: &Path,
    mountpoint: &Path,
) -> Result<ComposefsMountPlan, RunError> {
    let cas_dir_str = validate_mount_option_path(cas_dir, "cas_dir", false)?;
    let _mountpoint_str = validate_mount_option_path(mountpoint, "mountpoint", true)?;

    if !verified.manifest.fsverity_enabled {
        return Err(RunError::Build("composefs: mount plan requires fsverity_enabled=true".to_string()));
    }

    let fsverity_root = &verified.superblock_descriptor.superblock_fsverity_sha256;
    let fsverity_descriptor = &verified.superblock_descriptor.superblock_fsverity_descriptor_sha256;
    validate_hex_256(fsverity_root, "superblock_fsverity_sha256")?;
    validate_hex_256(fsverity_descriptor, "superblock_fsverity_descriptor_sha256")?;

    let mount_options = vec![
        format!("basedir={cas_dir_str}"),
        format!("digest={fsverity_root}"),
        "verity=require".to_string(),
        "ro".to_string(),
        "nosuid".to_string(),
        "nodev".to_string(),
    ];
    let mount_options_string = mount_options.join(",");

    let filesystem_type = "composefs".to_string();
    let overlay_driver = "overlay".to_string();
    let indexed_file_count = verified.erofs_spec.file_count;
    let unique_cas_blob_count = verified.superblock_descriptor.unique_cas_blob_count;
    let extracted_file_count: u64 = 0;
    let copied_bytes: u64 = 0;

    #[derive(Serialize)]
    struct MountPlanDigestInput<'a> {
        schema: &'a str,
        filesystem_type: &'a str,
        overlay_driver: &'a str,
        store_prefix: &'a str,
        image_name: &'a str,
        superblock_image_path: &'a Path,
        mountpoint: &'a Path,
        cas_basedir: &'a Path,
        fsverity_root_digest: &'a str,
        fsverity_descriptor_digest: &'a str,
        manifest_blake3: &'a str,
        mount_options: &'a [String],
        indexed_file_count: u64,
        unique_cas_blob_count: u64,
        extracted_file_count: u64,
        copied_bytes: u64,
    }

    let digest_input = MountPlanDigestInput {
        schema: COMPOSEFS_MOUNT_PLAN_SCHEMA,
        filesystem_type: &filesystem_type,
        overlay_driver: &overlay_driver,
        store_prefix: &verified.store_prefix,
        image_name: &verified.manifest.image_name,
        superblock_image_path: &verified.superblock_image_path,
        mountpoint,
        cas_basedir: cas_dir,
        fsverity_root_digest: fsverity_root,
        fsverity_descriptor_digest: fsverity_descriptor,
        manifest_blake3: &verified.manifest.manifest_blake3,
        mount_options: &mount_options,
        indexed_file_count,
        unique_cas_blob_count,
        extracted_file_count,
        copied_bytes,
    };
    let canonical = serde_json::to_vec(&digest_input)
        .map_err(|err| RunError::Internal(format!("composefs: failed to encode mount plan digest input: {err}")))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(MOUNT_PLAN_HASH_DOMAIN);
    hasher.update(&canonical);
    let plan_blake3 = hasher.finalize().to_hex().to_string();

    Ok(ComposefsMountPlan {
        schema: COMPOSEFS_MOUNT_PLAN_SCHEMA.to_string(),
        filesystem_type,
        overlay_driver,
        store_prefix: verified.store_prefix.clone(),
        image_name: verified.manifest.image_name.clone(),
        superblock_image_path: verified.superblock_image_path.clone(),
        mountpoint: mountpoint.to_path_buf(),
        cas_basedir: cas_dir.to_path_buf(),
        fsverity_root_digest: fsverity_root.clone(),
        fsverity_descriptor_digest: fsverity_descriptor.clone(),
        manifest_blake3: verified.manifest.manifest_blake3.clone(),
        mount_options,
        mount_options_string,
        indexed_file_count,
        unique_cas_blob_count,
        extracted_file_count,
        copied_bytes,
        plan_blake3,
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
                validate_symlink_target_within_closure(&entry.rel_path, target, &verified.store_prefix)?;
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

fn compute_fsverity_descriptor_digest_from_root(
    algorithm: FsverityHashAlgorithm,
    data_size_bytes: u64,
    root_hash: &[u8; FSVERITY_DIGEST_BYTES],
) -> [u8; FSVERITY_DIGEST_BYTES] {
    let mut descriptor = [0u8; FSVERITY_DESCRIPTOR_SIZE_BYTES];
    descriptor[0] = FSVERITY_DESCRIPTOR_VERSION;
    descriptor[1] = algorithm.descriptor_alg_id();
    descriptor[2] = FSVERITY_LOG_BLOCKSIZE_4K;
    descriptor[3] = 0; // salt_size = 0
    // bytes 4..8: __reserved_0x04 = 0
    descriptor[8..16].copy_from_slice(&data_size_bytes.to_le_bytes());
    descriptor[16..48].copy_from_slice(root_hash);
    // bytes 48..256: remaining root_hash[32..64], salt[32], __reserved[144] are all zero.
    algorithm.hash_descriptor(&descriptor)
}

fn expected_merkle_proof_step_count(page_count: u64) -> Result<usize, RunError> {
    if page_count == 0 {
        return Err(RunError::Build("composefs: page_count must be positive".to_string()));
    }
    let fanout_u64 = u64::try_from(FSVERITY_HASHES_PER_BLOCK).unwrap_or(128);
    let mut nodes = page_count;
    let mut steps: usize = 0;
    for _level in 0..MAX_MERKLE_LEVELS {
        if nodes <= 1 {
            return Ok(steps);
        }
        nodes = nodes.div_ceil(fanout_u64);
        steps = steps.saturating_add(1);
    }
    Err(RunError::Build(format!(
        "composefs: fs-verity tree depth exceeded maximum bound ({MAX_MERKLE_LEVELS})"
    )))
}

fn hash_data_blocks_4k_with_alg(bytes: &[u8], algorithm: FsverityHashAlgorithm) -> Vec<[u8; FSVERITY_DIGEST_BYTES]> {
    let block_count = bytes.len().div_ceil(FSVERITY_BLOCK_SIZE_BYTES);
    let mut hashes = Vec::with_capacity(block_count);

    for chunk in bytes.chunks(FSVERITY_BLOCK_SIZE_BYTES) {
        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        block[..chunk.len()].copy_from_slice(chunk);
        hashes.push(algorithm.hash_block_4k(&block));
    }

    hashes
}

fn hash_digest_level_4k_with_alg(
    child_hashes: &[[u8; FSVERITY_DIGEST_BYTES]],
    algorithm: FsverityHashAlgorithm,
) -> Vec<[u8; FSVERITY_DIGEST_BYTES]> {
    let parent_count = child_hashes.len().div_ceil(FSVERITY_HASHES_PER_BLOCK);
    let mut parent_hashes = Vec::with_capacity(parent_count);

    for group in child_hashes.chunks(FSVERITY_HASHES_PER_BLOCK) {
        let mut block = [0u8; FSVERITY_BLOCK_SIZE_BYTES];
        for (idx, digest) in group.iter().enumerate() {
            let start = idx.saturating_mul(FSVERITY_DIGEST_BYTES);
            let end = start.saturating_add(FSVERITY_DIGEST_BYTES);
            block[start..end].copy_from_slice(digest);
        }
        parent_hashes.push(algorithm.hash_block_4k(&block));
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

fn collect_sorted_entries(
    source_dir: &Path,
    cas_dir: &Path,
    store_prefix: &str,
) -> Result<Vec<ComposefsEntry>, RunError> {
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
    let mut verified_cas_digests: BTreeSet<String> = BTreeSet::new();
    for (rel_path, abs_path) in raw_paths {
        let entry = build_entry_and_ingest_cas(&rel_path, &abs_path, cas_dir, store_prefix, &mut verified_cas_digests)?;
        entries.push(entry);
    }

    Ok(entries)
}

fn build_entry_and_ingest_cas(
    rel_path: &str,
    abs_path: &Path,
    cas_dir: &Path,
    store_prefix: &str,
    verified_cas_digests: &mut BTreeSet<String>,
) -> Result<ComposefsEntry, RunError> {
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
            blake3: None,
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
        validate_symlink_target_within_closure(rel_path, target_str, store_prefix)?;
        let target_bytes = target_str.as_bytes();
        let target_b3 = Blake3Hex::from_bytes(blake3::hash(target_bytes).as_bytes());
        let target_size = u64::try_from(target_bytes.len())
            .map_err(|_| RunError::Build("composefs: symlink target length overflow".to_string()))?;
        return Ok(ComposefsEntry {
            rel_path: rel_path.to_string(),
            kind: ComposefsEntryKind::Symlink,
            mode,
            size: target_size,
            blake3: Some(target_b3),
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
    let blake3_hex = Blake3Hex::from_bytes(blake3::hash(&bytes).as_bytes());
    let fsverity_root = compute_fsverity_sha256_merkle_root(&bytes);
    let fsverity_hex = HEXLOWER.encode(&fsverity_root);
    let cas_object_rel = canonical_cas_object_rel(&blake3_hex)?;

    if !verified_cas_digests.contains(blake3_hex.as_str()) {
        ingest_cas_object_zero_copy(abs_path, &bytes, &blake3_hex, cas_dir, &cas_object_rel)?;
        verified_cas_digests.insert(blake3_hex.as_str().to_string());
    }

    Ok(ComposefsEntry {
        rel_path: rel_path.to_string(),
        kind: ComposefsEntryKind::File,
        mode,
        size,
        blake3: Some(blake3_hex),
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

fn validate_and_verify_entries(entries: &[ComposefsEntry], cas_dir: &Path, store_prefix: &str) -> Result<(), RunError> {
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

        verify_single_entry(entry, cas_dir, store_prefix)?;
    }

    Ok(())
}

fn verify_single_entry(entry: &ComposefsEntry, cas_dir: &Path, store_prefix: &str) -> Result<(), RunError> {
    match entry.kind {
        ComposefsEntryKind::Dir => {
            if entry.size != 0 || entry.blake3.is_some() || !entry.fsverity_sha256.is_empty() {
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
            validate_symlink_target_within_closure(&entry.rel_path, target, store_prefix)?;
            let expected_blake3 = entry.blake3.as_ref().ok_or_else(|| {
                RunError::Build(format!("composefs: symlink entry '{}' missing blake3 digest", entry.rel_path))
            })?;
            let actual_size = u64::try_from(target.len())
                .map_err(|_| RunError::Build("composefs: symlink target length overflow".to_string()))?;
            if actual_size != entry.size {
                return Err(RunError::Build(format!(
                    "composefs: symlink '{}' size mismatch: manifest {}, target {}",
                    entry.rel_path, entry.size, actual_size
                )));
            }
            let actual_b3 = blake3::hash(target.as_bytes()).to_hex().to_string();
            if actual_b3 != *expected_blake3 {
                return Err(RunError::Build(format!(
                    "composefs: symlink '{}' blake3 mismatch: expected '{}', got '{}'",
                    entry.rel_path, expected_blake3, actual_b3
                )));
            }
            Ok(())
        }
        ComposefsEntryKind::File => verify_file_entry(entry, cas_dir),
    }
}

fn verify_file_entry(entry: &ComposefsEntry, cas_dir: &Path) -> Result<(), RunError> {
    let expected_blake3 = entry
        .blake3
        .as_ref()
        .ok_or_else(|| RunError::Build(format!("composefs: file entry '{}' missing blake3 digest", entry.rel_path)))?;
    validate_hex_256(&entry.fsverity_sha256, "entry fsverity_sha256")?;

    let expected_cas_rel = canonical_cas_object_rel(expected_blake3)?;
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
    if actual_blake3 != *expected_blake3 {
        return Err(RunError::Build(format!(
            "composefs: tampered CAS object for '{}': blake3 expected '{}', actual '{}'",
            entry.rel_path, expected_blake3, actual_blake3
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

fn build_erofs_superblock_image(
    image_name: &str,
    store_prefix: &str,
    entries: &[ComposefsEntry],
) -> Result<(Vec<u8>, ErofsSuperblockDescriptor), RunError> {
    let entry_count =
        u64::try_from(entries.len()).map_err(|_| RunError::Build("composefs: entry count overflow".to_string()))?;
    let inode_count = entry_count
        .checked_add(1)
        .ok_or_else(|| RunError::Build("composefs: inode count overflow".to_string()))?;

    let mut unique_blobs: BTreeSet<&str> = BTreeSet::new();
    let mut regular_file_count: u64 = 0;
    for entry in entries {
        if entry.kind == ComposefsEntryKind::File {
            regular_file_count = regular_file_count
                .checked_add(1)
                .ok_or_else(|| RunError::Build("composefs: regular file count overflow".to_string()))?;
            if let Some(blake3) = &entry.blake3 {
                unique_blobs.insert(blake3.as_str());
            }
        }
    }
    let unique_cas_blob_count = u64::try_from(unique_blobs.len())
        .map_err(|_| RunError::Build("composefs: unique blob count overflow".to_string()))?;
    let deduplicated_file_count = regular_file_count.saturating_sub(unique_cas_blob_count);

    // Block 0 (4096 bytes): 1024-byte zero boot region + 128-byte Linux EROFS v1 superblock + zero pad.
    let estimated_capacity = FSVERITY_BLOCK_SIZE_BYTES.saturating_add(entries.len().saturating_mul(256));
    let mut image = Vec::with_capacity(estimated_capacity);
    image.resize(FSVERITY_BLOCK_SIZE_BYTES, 0u8);

    // Block 1+: deterministic sorted composefs metadata + overlay redirect + fs-verity digest table.
    image.extend_from_slice(COMPOSEFS_METACOPY_MAGIC);
    push_len_prefixed_str(&mut image, store_prefix)?;
    push_len_prefixed_str(&mut image, image_name)?;
    image.extend_from_slice(&entry_count.to_le_bytes());

    for entry in entries {
        let kind_tag: u8 = match entry.kind {
            ComposefsEntryKind::Dir => 0,
            ComposefsEntryKind::File => 1,
            ComposefsEntryKind::Symlink => 2,
        };
        image.push(kind_tag);
        image.extend_from_slice(&entry.mode.to_le_bytes());
        image.extend_from_slice(&entry.size.to_le_bytes());
        push_len_prefixed_str(&mut image, &entry.rel_path)?;
        push_len_prefixed_str(&mut image, entry.blake3.as_deref().unwrap_or(""))?;
        push_len_prefixed_str(&mut image, &entry.fsverity_sha256)?;
        push_len_prefixed_str(&mut image, &entry.cas_object_rel)?;
        push_len_prefixed_str(&mut image, entry.symlink_target.as_deref().unwrap_or(""))?;
    }

    // Pad image to exact 4 KiB block boundary.
    let rem = image.len() % FSVERITY_BLOCK_SIZE_BYTES;
    if rem != 0 {
        let pad = FSVERITY_BLOCK_SIZE_BYTES.saturating_sub(rem);
        image.resize(image.len().saturating_add(pad), 0u8);
    }

    let block_count = u64::try_from(image.len() / FSVERITY_BLOCK_SIZE_BYTES)
        .map_err(|_| RunError::Build("composefs: EROFS block count overflow".to_string()))?;
    let blocks_u32 = u32::try_from(block_count)
        .map_err(|_| RunError::Build("composefs: EROFS block count exceeds u32".to_string()))?;
    let image_size_bytes = u64::try_from(image.len())
        .map_err(|_| RunError::Build("composefs: EROFS image byte size overflow".to_string()))?;

    // Populate Linux EROFS v1 superblock at byte offset 1024..1152.
    let sb_end = EROFS_SUPER_OFFSET_BYTES.saturating_add(EROFS_SUPER_BLOCK_BYTES);
    let sb = &mut image[EROFS_SUPER_OFFSET_BYTES..sb_end];
    sb[0..4].copy_from_slice(&EROFS_SUPER_MAGIC_V1.to_le_bytes());
    // sb[4..8]: deterministic checksum backfilled below
    // sb[8..12]: feature_compat = 0
    sb[12] = FSVERITY_LOG_BLOCKSIZE_4K;
    sb[13] = 0; // sb_extslots = 0
    sb[14..16].copy_from_slice(&1u16.to_le_bytes()); // root_nid = 1
    sb[16..24].copy_from_slice(&inode_count.to_le_bytes()); // inos
    sb[24..32].copy_from_slice(&0u64.to_le_bytes()); // build_time = 0 (-T 0)
    sb[32..36].copy_from_slice(&0u32.to_le_bytes()); // build_time_nsec = 0
    sb[36..40].copy_from_slice(&blocks_u32.to_le_bytes()); // blocks
    sb[40..44].copy_from_slice(&1u32.to_le_bytes()); // meta_blkaddr = 1
    sb[44..48].copy_from_slice(&1u32.to_le_bytes()); // xattr_blkaddr = 1
    // sb[48..64]: uuid = all-zero (-U clear)
    let vol_bytes = image_name.as_bytes();
    let vol_copy_len = vol_bytes.len().min(16);
    sb[64..64 + vol_copy_len].copy_from_slice(&vol_bytes[..vol_copy_len]);
    sb[80..84].copy_from_slice(&1u32.to_le_bytes()); // feature_incompat: composefs redirect/verity

    let checksum_start = EROFS_SUPER_OFFSET_BYTES.saturating_add(8);
    let sb_hash = blake3::hash(&image[checksum_start..]);
    image[EROFS_SUPER_OFFSET_BYTES + 4..EROFS_SUPER_OFFSET_BYTES + 8].copy_from_slice(&sb_hash.as_bytes()[0..4]);

    let superblock_image_blake3 = blake3::hash(&image).to_hex().to_string();
    let sha256_tree = compute_fsverity_merkle_tree(&image, FsverityHashAlgorithm::Sha256);
    let blake3_tree = compute_fsverity_merkle_tree(&image, FsverityHashAlgorithm::Blake3);

    let descriptor = ErofsSuperblockDescriptor {
        schema: COMPOSEFS_SUPERBLOCK_SCHEMA.to_string(),
        store_prefix: store_prefix.to_string(),
        image_name: image_name.to_string(),
        erofs_magic: EROFS_SUPER_MAGIC_V1,
        blkszbits: FSVERITY_LOG_BLOCKSIZE_4K,
        inode_count,
        block_count,
        image_size_bytes,
        unique_cas_blob_count,
        deduplicated_file_count,
        superblock_image_blake3,
        superblock_fsverity_sha256: sha256_tree.root_hex(),
        superblock_fsverity_descriptor_sha256: sha256_tree.descriptor_hex(),
        superblock_fsverity_blake3: blake3_tree.root_hex(),
    };

    Ok((image, descriptor))
}

fn verify_superblock_bytes_against_descriptor(
    superblock_image_path: &Path,
    descriptor: &ErofsSuperblockDescriptor,
    expected_bytes: Option<&[u8]>,
) -> Result<(), RunError> {
    if !superblock_image_path.is_file() {
        return Err(RunError::Build(format!(
            "composefs: missing EROFS superblock image '{}'",
            superblock_image_path.display()
        )));
    }

    let bytes = fs::read(superblock_image_path).map_err(|err| {
        RunError::Build(format!(
            "composefs: failed to read EROFS superblock image '{}': {err}",
            superblock_image_path.display()
        ))
    })?;

    let actual_size = u64::try_from(bytes.len())
        .map_err(|_| RunError::Build("composefs: superblock image length overflow".to_string()))?;
    if actual_size != descriptor.image_size_bytes || bytes.len() < FSVERITY_BLOCK_SIZE_BYTES {
        return Err(RunError::Build(format!(
            "composefs: EROFS superblock image '{}' size mismatch: expected {}, actual {actual_size}",
            superblock_image_path.display(),
            descriptor.image_size_bytes
        )));
    }
    if bytes.len() % FSVERITY_BLOCK_SIZE_BYTES != 0 {
        return Err(RunError::Build(format!(
            "composefs: EROFS superblock image '{}' is not 4 KiB aligned",
            superblock_image_path.display()
        )));
    }

    let magic_bytes: [u8; 4] = bytes[EROFS_SUPER_OFFSET_BYTES..EROFS_SUPER_OFFSET_BYTES + 4]
        .try_into()
        .map_err(|_| RunError::Build("composefs: truncated EROFS magic field".to_string()))?;
    let actual_magic = u32::from_le_bytes(magic_bytes);
    if actual_magic != EROFS_SUPER_MAGIC_V1 {
        return Err(RunError::Build(format!(
            "composefs: invalid EROFS superblock magic 0x{actual_magic:08x}, expected 0x{EROFS_SUPER_MAGIC_V1:08x}"
        )));
    }

    let actual_blake3 = blake3::hash(&bytes).to_hex().to_string();
    if actual_blake3 != descriptor.superblock_image_blake3 {
        return Err(RunError::Build(format!(
            "composefs: tampered EROFS superblock image '{}': blake3 expected '{}', actual '{actual_blake3}'",
            superblock_image_path.display(),
            descriptor.superblock_image_blake3
        )));
    }

    let actual_sha256_tree = compute_fsverity_merkle_tree(&bytes, FsverityHashAlgorithm::Sha256);
    if actual_sha256_tree.root_hex() != descriptor.superblock_fsverity_sha256 {
        return Err(RunError::Build(format!(
            "composefs: EROFS superblock fs-verity SHA-256 mismatch: expected '{}', actual '{}'",
            descriptor.superblock_fsverity_sha256,
            actual_sha256_tree.root_hex()
        )));
    }

    let actual_blake3_tree = compute_fsverity_merkle_tree(&bytes, FsverityHashAlgorithm::Blake3);
    if actual_blake3_tree.root_hex() != descriptor.superblock_fsverity_blake3 {
        return Err(RunError::Build(format!(
            "composefs: EROFS superblock fs-verity BLAKE3 mismatch: expected '{}', actual '{}'",
            descriptor.superblock_fsverity_blake3,
            actual_blake3_tree.root_hex()
        )));
    }

    if let Some(expected) = expected_bytes
        && bytes.as_slice() != expected
    {
        return Err(RunError::Build(format!(
            "composefs: EROFS superblock image '{}' bytes diverged from canonical deterministic layout",
            superblock_image_path.display()
        )));
    }

    Ok(())
}

fn push_len_prefixed_str(out: &mut Vec<u8>, value: &str) -> Result<(), RunError> {
    let bytes = value.as_bytes();
    let len_u32 = u32::try_from(bytes.len())
        .map_err(|_| RunError::Build("composefs: metadata string exceeds u32 length".to_string()))?;
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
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

fn validate_canonical_store_prefix(store_prefix: &str) -> Result<CanonicalStorePrefix, RunError> {
    CanonicalStorePrefix::from_root(store_prefix).ok_or_else(|| {
        RunError::Build(format!(
            "composefs: non-canonical store prefix '{store_prefix}' (expected '{MANTLE_STORE_ROOT}')"
        ))
    })
}

fn validate_no_parent_traversal(path: &Path, label: &str) -> Result<(), RunError> {
    if path.as_os_str().is_empty() {
        return Err(RunError::Build(format!("composefs: {label} path must not be empty")));
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(RunError::Build(format!(
                "composefs: forbidden path traversal '..' in {label} '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_mount_option_path(path: &Path, label: &str, require_absolute: bool) -> Result<String, RunError> {
    validate_no_parent_traversal(path, label)?;
    if require_absolute && !path.is_absolute() {
        return Err(RunError::Build(format!("composefs: {label} '{}' must be an absolute path", path.display())));
    }
    let rendered = path
        .to_str()
        .ok_or_else(|| RunError::Build(format!("composefs: {label} '{}' is not valid UTF-8", path.display())))?;
    if rendered.is_empty()
        || rendered.contains(',')
        || rendered.contains('\0')
        || rendered.contains('\n')
        || rendered.contains('\r')
    {
        return Err(RunError::Build(format!("composefs: unsafe mount option characters in {label} '{rendered}'")));
    }
    Ok(rendered.to_string())
}

fn validate_symlink_target_within_closure(rel_path: &str, target: &str, store_prefix: &str) -> Result<(), RunError> {
    if target.is_empty() || target.contains('\0') || target.contains('\\') || target.contains("//") {
        return Err(RunError::Build(format!("composefs: unsafe symlink target '{target}' at '{rel_path}'")));
    }

    if target.starts_with('/') {
        let prefix_with_slash = format!("{store_prefix}/");
        let Some(remainder) = target.strip_prefix(&prefix_with_slash) else {
            return Err(RunError::Build(format!(
                "composefs: symlink escape at '{rel_path}': absolute target '{target}' is outside canonical store prefix '{store_prefix}'"
            )));
        };
        validate_rel_path(remainder).map_err(|_| {
            RunError::Build(format!(
                "composefs: symlink escape at '{rel_path}': absolute target '{target}' contains forbidden traversal"
            ))
        })?;
        return Ok(());
    }

    let mut stack: Vec<&str> = match rel_path.rsplit_once('/') {
        Some((parent, _)) => parent.split('/').collect(),
        None => Vec::new(),
    };

    for segment in target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if stack.pop().is_none() {
                return Err(RunError::Build(format!(
                    "composefs: symlink escape at '{rel_path}': relative target '{target}' traverses above closure root"
                )));
            }
        } else {
            stack.push(segment);
        }
    }

    Ok(())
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

fn decode_hex_digest_256(digest: &str, field_name: &str) -> Result<[u8; FSVERITY_DIGEST_BYTES], RunError> {
    validate_hex_256(digest, field_name)?;
    let decoded = HEXLOWER
        .decode(digest.as_bytes())
        .map_err(|err| RunError::Build(format!("composefs: failed to decode {field_name} '{digest}': {err}")))?;
    let mut out = [0u8; FSVERITY_DIGEST_BYTES];
    if decoded.len() != FSVERITY_DIGEST_BYTES {
        return Err(RunError::Build(format!(
            "composefs: decoded {field_name} has {} bytes, expected {FSVERITY_DIGEST_BYTES}",
            decoded.len()
        )));
    }
    out.copy_from_slice(&decoded);
    Ok(out)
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

fn manifest_stem(manifest_path: &Path) -> &str {
    manifest_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("composefs-manifest")
}

fn sibling_with_suffix(manifest_path: &Path, suffix: &str) -> PathBuf {
    let name = format!("{}{suffix}", manifest_stem(manifest_path));
    match manifest_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

fn erofs_spec_sibling_path(manifest_path: &Path) -> PathBuf {
    sibling_with_suffix(manifest_path, ".erofs-spec.json")
}

fn erofs_superblock_image_sibling_path(manifest_path: &Path) -> PathBuf {
    sibling_with_suffix(manifest_path, ".composefs.erofs")
}

fn erofs_superblock_descriptor_sibling_path(manifest_path: &Path) -> PathBuf {
    sibling_with_suffix(manifest_path, ".erofs-superblock.json")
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
    use std::path::Path;

    use crunch_store::store_prefix::MANTLE_STORE_ROOT;
    use data_encoding::HEXLOWER;
    use sha2::Digest;
    use sha2::Sha256;
    use tempfile::TempDir;

    use super::COMPOSEFS_MANIFEST_SCHEMA;
    use super::COMPOSEFS_MOUNT_PLAN_SCHEMA;
    use super::COMPOSEFS_SUPERBLOCK_SCHEMA;
    use super::ComposefsEntryKind;
    use super::ComposefsManifest;
    use super::EROFS_SUPER_MAGIC_V1;
    use super::EROFS_SUPER_OFFSET_BYTES;
    use super::FSVERITY_BLOCK_SIZE_BYTES;
    use super::FsverityHashAlgorithm;
    use super::build_composefs_closure_image;
    use super::build_o1_mount_plan;
    use super::compute_fsverity_merkle_tree;
    use super::compute_fsverity_sha256_descriptor_digest;
    use super::compute_fsverity_sha256_merkle_root;
    use super::emit_composefs_manifest;
    use super::materialize_erofs_staging_tree;
    use super::verify_composefs_manifest;
    use super::verify_composefs_superblock_image;
    use super::verify_entry_page_against_image;
    use super::verify_fsverity_leaf_proof;
    use super::verify_fsverity_page_proof;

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
    fn merkle_verity_tree_sha256_and_blake3_page_proofs_verify_and_reject_one_bit_flip() {
        // 1 MiB + 137 B = 257 pages => 3 Merkle levels (257 leaves -> 3 internal -> 1 root).
        let mut payload = vec![0u8; (256 * FSVERITY_BLOCK_SIZE_BYTES) + 137];
        for (idx, byte) in payload.iter_mut().enumerate() {
            *byte = u8::try_from((idx.wrapping_mul(31).wrapping_add(7)) % 256).expect("mod 256 fits u8");
        }

        for alg in [FsverityHashAlgorithm::Sha256, FsverityHashAlgorithm::Blake3] {
            let tree = compute_fsverity_merkle_tree(&payload, alg);
            assert_eq!(tree.page_count, 257);
            assert_eq!(tree.depth(), 3);
            assert_eq!(tree.leaf_digests().len(), 257);
            if alg == FsverityHashAlgorithm::Sha256 {
                assert_eq!(tree.root_digest, compute_fsverity_sha256_merkle_root(&payload));
                assert_eq!(tree.descriptor_digest, compute_fsverity_sha256_descriptor_digest(&payload));
            }

            // Spot-check first, middle, boundary, and final partial page.
            for page_idx in [0u64, 1, 127, 128, 255, 256] {
                let proof = tree.proof_for_page(page_idx).expect("generate page proof");
                assert_eq!(proof.steps.len(), 2);

                let start = usize::try_from(page_idx).expect("fits usize") * FSVERITY_BLOCK_SIZE_BYTES;
                let end = (start + FSVERITY_BLOCK_SIZE_BYTES).min(payload.len());
                let page_slice = &payload[start..end];

                verify_fsverity_page_proof(page_slice, &proof, &tree.root_digest).expect("valid page proof");
                let leaf = tree.leaf_digests()[usize::try_from(page_idx).expect("fits usize")];
                verify_fsverity_leaf_proof(&leaf, &proof, &tree.root_digest).expect("valid leaf proof");

                // 1-bit flip in page payload must fail closed.
                let mut flipped_page = page_slice.to_vec();
                flipped_page[0] ^= 0x01;
                let err = verify_fsverity_page_proof(&flipped_page, &proof, &tree.root_digest)
                    .expect_err("1-bit page flip must fail closed");
                assert!(err.message().contains("root mismatch"), "unexpected error: {}", err.message());

                // 1-bit flip in leaf digest must fail closed.
                let mut flipped_leaf = leaf;
                flipped_leaf[31] ^= 0x80;
                let err_leaf = verify_fsverity_leaf_proof(&flipped_leaf, &proof, &tree.root_digest)
                    .expect_err("1-bit leaf flip must fail closed");
                assert!(err_leaf.message().contains("root mismatch"), "unexpected error: {}", err_leaf.message());
            }
        }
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
        assert_eq!(verified_a.superblock_descriptor(), verified_b.superblock_descriptor());
        assert_eq!(verified_a.verified_file_count(), 2);

        let raw_a = fs::read_to_string(&out_a).expect("read out_a");
        let raw_b = fs::read_to_string(&out_b).expect("read out_b");
        assert_eq!(raw_a, raw_b);

        let sb_a = fs::read(verified_a.superblock_image_path()).expect("read superblock a");
        let sb_b = fs::read(verified_b.superblock_image_path()).expect("read superblock b");
        assert_eq!(sb_a, sb_b);
        let magic = u32::from_le_bytes(
            sb_a[EROFS_SUPER_OFFSET_BYTES..EROFS_SUPER_OFFSET_BYTES + 4].try_into().expect("4-byte magic"),
        );
        assert_eq!(magic, EROFS_SUPER_MAGIC_V1);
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
        assert_eq!(verified.unique_cas_blob_count(), 2);
        assert_eq!(verified.deduplicated_file_count(), 1);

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
    fn closure_builder_rejects_non_canonical_prefix_traversal_and_symlink_escapes() {
        let tmp = TempDir::new().expect("create tempdir");
        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("composefs-manifest.json");

        // 1. Non-canonical store prefix rejected fail-closed.
        let clean_src = tmp.path().join("clean-closure");
        fs::create_dir_all(&clean_src).expect("mkdir clean");
        fs::write(clean_src.join("ok.txt"), b"ok").expect("write ok");
        for bad_prefix in ["/tmp/store", "mantle/store", "/mantle/store/", "/mantle/../etc", ""] {
            let err = build_composefs_closure_image(&clean_src, bad_prefix, &cas_dir, &manifest_path)
                .expect_err("non-canonical prefix must fail closed");
            assert!(
                err.message().contains("non-canonical store prefix"),
                "unexpected error for '{bad_prefix}': {}",
                err.message()
            );
        }

        // 2. Traversal `..` in closure_dir path rejected fail-closed.
        let traversal_src = clean_src.join("../clean-closure");
        let err_trav = build_composefs_closure_image(&traversal_src, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
            .expect_err("traversal in closure_dir must fail closed");
        assert!(err_trav.message().contains("forbidden path traversal"), "unexpected: {}", err_trav.message());

        // 3. Relative symlink escaping closure root rejected fail-closed.
        #[cfg(unix)]
        {
            let rel_escape = tmp.path().join("rel-escape-closure");
            fs::create_dir_all(rel_escape.join("bin")).expect("mkdir bin");
            std::os::unix::fs::symlink("../../etc/passwd", rel_escape.join("bin/evil")).expect("symlink");
            let err = build_composefs_closure_image(&rel_escape, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
                .expect_err("relative symlink escape must fail closed");
            assert!(err.message().contains("symlink escape"), "unexpected: {}", err.message());

            // 4. Absolute symlink outside /mantle/store rejected fail-closed.
            let abs_escape = tmp.path().join("abs-escape-closure");
            fs::create_dir_all(&abs_escape).expect("mkdir abs");
            std::os::unix::fs::symlink("/etc/shadow", abs_escape.join("shadow")).expect("symlink");
            let err2 = build_composefs_closure_image(&abs_escape, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
                .expect_err("absolute symlink escape must fail closed");
            assert!(err2.message().contains("symlink escape"), "unexpected: {}", err2.message());

            // 5. Absolute symlink staying inside /mantle/store is permitted.
            let abs_ok = tmp.path().join("abs-ok-closure");
            fs::create_dir_all(abs_ok.join("bin")).expect("mkdir abs_ok");
            std::os::unix::fs::symlink(
                "/mantle/store/00000000000000000000000000000000-dep/bin/tool",
                abs_ok.join("bin/tool"),
            )
            .expect("symlink");
            let verified = build_composefs_closure_image(&abs_ok, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
                .expect("in-store absolute symlink must succeed");
            assert_eq!(verified.store_prefix(), MANTLE_STORE_ROOT);
        }
    }

    #[test]
    fn o1_mount_plan_binds_verity_root_and_rejects_unsafe_mount_paths() {
        let tmp = TempDir::new().expect("create tempdir");
        let src = tmp.path().join("closure");
        fs::create_dir_all(src.join("bin")).expect("mkdir bin");
        let bin_bytes = vec![0xABu8; 10_000];
        fs::write(src.join("bin/app"), &bin_bytes).expect("write app");

        let cas_dir = tmp.path().join("cas");
        let manifest_path = tmp.path().join("composefs-manifest.json");
        let verified = build_composefs_closure_image(&src, MANTLE_STORE_ROOT, &cas_dir, &manifest_path)
            .expect("build closure image");

        assert_eq!(verified.superblock_descriptor().schema, COMPOSEFS_SUPERBLOCK_SCHEMA);
        verify_composefs_superblock_image(&verified).expect("verify superblock image");

        let mountpoint = Path::new("/run/mantle/generations/current");
        let plan = build_o1_mount_plan(&verified, &cas_dir, mountpoint).expect("build mount plan");

        assert_eq!(plan.schema, COMPOSEFS_MOUNT_PLAN_SCHEMA);
        assert_eq!(plan.filesystem_type, "composefs");
        assert_eq!(plan.overlay_driver, "overlay");
        assert_eq!(plan.store_prefix, MANTLE_STORE_ROOT);
        assert_eq!(plan.extracted_file_count, 0);
        assert_eq!(plan.copied_bytes, 0);
        assert_eq!(plan.indexed_file_count, 1);
        assert_eq!(plan.unique_cas_blob_count, 1);
        assert_eq!(plan.fsverity_root_digest, verified.superblock_descriptor().superblock_fsverity_sha256);
        assert!(plan.mount_options_string.contains(&format!("basedir={}", cas_dir.display())));
        assert!(plan.mount_options_string.contains(&format!("digest={}", plan.fsverity_root_digest)));
        assert!(plan.mount_options_string.ends_with(",verity=require,ro,nosuid,nodev"));

        // Verify entry page proof against the sealed VerifiedComposefsImage.
        let tree = compute_fsverity_merkle_tree(&bin_bytes, FsverityHashAlgorithm::Sha256);
        let proof = tree.proof_for_page(2).expect("proof page 2");
        verify_entry_page_against_image(&verified, "bin/app", &bin_bytes[8192..], &proof)
            .expect("entry page proof verifies");

        // Reject relative mountpoint and comma injection in cas_dir.
        assert!(build_o1_mount_plan(&verified, &cas_dir, Path::new("relative/mnt")).is_err());
        assert!(build_o1_mount_plan(&verified, Path::new("/tmp/cas,rw"), mountpoint).is_err());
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
        assert_eq!(emitted.superblock_descriptor(), verified.superblock_descriptor());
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
