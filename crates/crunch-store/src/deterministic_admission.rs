#![forbid(unsafe_code)]
//! Compile-time-sealed deterministic store admission narrow waist.
//!
//! Enforces at the Rust type system boundary that unverified filesystem trees
//! and unscrubbed or host-leaking binary artifacts cannot be sealed into
//! `/mantle/store` through `StoreHandle`:
//! - [`seal_verified_canonical_tree`] accepts ONLY `&VerifiedCanonicalTree`, making it a compile
//!   error to pass a raw directory path or unadmitted file entries.
//! - [`seal_verified_pure_artifact`] consumes a linear [`VerifiedPureArtifact`] by value, making it
//!   a compile error to commit raw unscrubbed or host-leaking ELF64, Mach-O 64-bit, PE/COFF,
//!   GNU/BSD `ar`/`.rlib`, or WASM bytes.
//! - [`scrub_and_seal_binary_artifact`] provides the fail-closed end-to-end reference monitor:
//!   validates the store name and prefix, scrubs and scans for host-path leaks to mint
//!   [`VerifiedPureArtifact`], seals atomically into [`StoreHandle`], and verifies persisted
//!   readback digests before minting [`VerifiedSealedStoreArtifact`].
//!
//! # Compile-Time Unforgeability & Narrow-Waist Proofs
//!
//! 1. Direct struct-literal forgery of [`VerifiedSealedStoreTree`] is rejected:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreTree;
//! let _forged = VerifiedSealedStoreTree {
//!     logical_store_path: String::new(),
//!     _sealed: (),
//! };
//! ```
//!
//! 2. Direct struct-literal forgery of [`VerifiedSealedStoreArtifact`] is rejected:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreArtifact;
//! let _forged = VerifiedSealedStoreArtifact {
//!     logical_store_path: String::new(),
//!     _sealed: (),
//! };
//! ```
//!
//! 3. `Default` construction of [`VerifiedSealedStoreTree`] is rejected:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreTree;
//! let _forged = VerifiedSealedStoreTree::default();
//! ```
//!
//! 4. `Default` construction of [`VerifiedSealedStoreArtifact`] is rejected:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreArtifact;
//! let _forged = VerifiedSealedStoreArtifact::default();
//! ```
//!
//! 5. Linear ownership: `Clone` is not implemented on [`VerifiedSealedStoreTree`]:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreTree;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedSealedStoreTree>();
//! ```
//!
//! 6. Linear ownership: `Clone` is not implemented on [`VerifiedSealedStoreArtifact`]:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreArtifact;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedSealedStoreArtifact>();
//! ```
//!
//! 7. Linear ownership: `Copy` is not implemented on either sealed witness:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreTree;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedSealedStoreTree>();
//! ```
//!
//! 8. `serde::Deserialize` forgery is rejected on [`VerifiedSealedStoreArtifact`]:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreArtifact;
//! fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
//! require_deserialize::<VerifiedSealedStoreArtifact>();
//! ```
//!
//! 9. No raw `pub fn new` constructor exists on either sealed witness:
//! ```compile_fail
//! use crunch_store::deterministic_admission::VerifiedSealedStoreArtifact;
//! let _forged = VerifiedSealedStoreArtifact::new();
//! ```
//!
//! 10. Narrow waist: raw `&std::path::Path` cannot bypass [`VerifiedCanonicalTree`]:
//! ```compile_fail
//! use std::path::Path;
//! use crunch_store::StoreHandle;
//! use crunch_store::deterministic_admission::seal_verified_canonical_tree;
//! async fn bypass(store: &StoreHandle, raw_dir: &Path) {
//!     let _ = seal_verified_canonical_tree(store, "raw-dir", raw_dir).await;
//! }
//! ```
//!
//! 11. Narrow waist: raw `&[u8]` cannot bypass [`VerifiedPureArtifact`]:
//! ```compile_fail
//! use crunch_store::StoreHandle;
//! use crunch_store::deterministic_admission::seal_verified_pure_artifact;
//! async fn bypass(store: &StoreHandle, raw_elf: &[u8]) {
//!     let _ = seal_verified_pure_artifact(store, "raw-elf", raw_elf).await;
//! }
//! ```

use data_encoding::HEXLOWER;
use mantle_build_contract::binary_purity::BinaryFormat;
use mantle_build_contract::binary_purity::BinaryPurityError;
use mantle_build_contract::binary_purity::VerifiedPureArtifact;
use mantle_build_contract::binary_purity::scrub_and_verify_binary;
use mantle_platform::canonical_tree::CANONICAL_TREE_DOMAIN;
use mantle_platform::canonical_tree::CanonicalTreeError;
use mantle_platform::canonical_tree::VerifiedCanonicalTree;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::B3Digest;
use snix_castore::Node;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

use crate::Error;
use crate::StoreHandle;
use crate::calculate_nar_digests;
use crate::derive_nix_fixed_nar_store_path;
use crate::normalize_store_root;
use crate::validate_nix_store_name;

const READBACK_CHUNK_BYTES: usize = 64 * 1024;

/// Fail-closed error returned by the compile-time-sealed store admission waist.
#[derive(Debug, thiserror::Error)]
pub enum DeterministicAdmissionError {
    #[error("invalid store name '{name}': {reason}")]
    InvalidStoreName { name: String, reason: String },

    #[error("invalid store directory '{store_dir}': {reason}")]
    InvalidStoreDir { store_dir: String, reason: String },

    #[error("canonical tree admission rejected: {0}")]
    CanonicalTree(#[from] CanonicalTreeError),

    #[error("binary purity admission rejected: {0}")]
    BinaryPurity(#[from] BinaryPurityError),

    #[error("admission witness invariant violated: {0}")]
    WitnessInvariantViolation(String),

    #[error("store admission conflict for '{store_path}': {reason}")]
    StoreConflict { store_path: String, reason: String },

    #[error("post-seal readback verification failed for '{store_path}': {reason}")]
    ReadbackVerificationFailed { store_path: String, reason: String },

    #[error("store backend error: {0}")]
    Store(#[from] Error),
}

/// Linear, non-forgeable witness attesting that a [`VerifiedCanonicalTree`] was
/// atomically sealed into [`StoreHandle`] and verified on readback.
///
/// All fields are private and `Clone`, `Copy`, `Default`, `Deserialize`, and
/// any `pub fn new` constructor are intentionally omitted.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedSealedStoreTree {
    logical_store_path: String,
    store_path: StorePath<String>,
    tree_domain: &'static str,
    canonical_tree_sha256: [u8; 32],
    canonical_tree_sha256_hex: String,
    blob_blake3: [u8; 32],
    blob_blake3_hex: String,
    nar_sha256: [u8; 32],
    nar_sha256_hex: String,
    nar_blake3: [u8; 32],
    nar_blake3_hex: String,
    nar_size: u64,
    entry_count: usize,
    already_present: bool,
    _sealed: (),
}

impl VerifiedSealedStoreTree {
    /// Logical store path (e.g. `/mantle/store/<hash>-<name>`).
    #[must_use]
    pub fn logical_store_path(&self) -> &str {
        &self.logical_store_path
    }

    /// Parsed store path (`<32-nixbase32>-<name>`).
    #[must_use]
    pub fn store_path(&self) -> &StorePath<String> {
        &self.store_path
    }

    /// Domain separation tag verified on the sealed canonical tree.
    #[must_use]
    pub const fn tree_domain(&self) -> &'static str {
        self.tree_domain
    }

    /// Deterministic 32-byte FIPS 180-4 SHA-256 digest of the canonical tree bytes.
    #[must_use]
    pub const fn canonical_tree_sha256(&self) -> &[u8; 32] {
        &self.canonical_tree_sha256
    }

    /// Lowercase 64-character hex encoding of [`Self::canonical_tree_sha256`].
    #[must_use]
    pub fn canonical_tree_sha256_hex(&self) -> &str {
        &self.canonical_tree_sha256_hex
    }

    /// 32-byte BLAKE3 digest of the persisted castore blob.
    #[must_use]
    pub const fn blob_blake3(&self) -> &[u8; 32] {
        &self.blob_blake3
    }

    /// Lowercase 64-character hex encoding of [`Self::blob_blake3`].
    #[must_use]
    pub fn blob_blake3_hex(&self) -> &str {
        &self.blob_blake3_hex
    }

    /// 32-byte SHA-256 digest of the canonical NAR committed in `PathInfo`.
    #[must_use]
    pub const fn nar_sha256(&self) -> &[u8; 32] {
        &self.nar_sha256
    }

    /// Lowercase 64-character hex encoding of [`Self::nar_sha256`].
    #[must_use]
    pub fn nar_sha256_hex(&self) -> &str {
        &self.nar_sha256_hex
    }

    /// 32-byte BLAKE3 digest of the canonical NAR committed in `PathInfo`.
    #[must_use]
    pub const fn nar_blake3(&self) -> &[u8; 32] {
        &self.nar_blake3
    }

    /// Lowercase 64-character hex encoding of [`Self::nar_blake3`].
    #[must_use]
    pub fn nar_blake3_hex(&self) -> &str {
        &self.nar_blake3_hex
    }

    /// Serialized canonical NAR byte length.
    #[must_use]
    pub const fn nar_size(&self) -> u64 {
        self.nar_size
    }

    /// Number of canonical entries covered by this sealed tree.
    #[must_use]
    pub const fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// Whether an identical `PathInfo` was already present in the store.
    #[must_use]
    pub const fn already_present(&self) -> bool {
        self.already_present
    }
}

/// Linear, non-forgeable witness attesting that a [`VerifiedPureArtifact`] was
/// atomically sealed into [`StoreHandle`] and verified bit-for-bit on readback.
///
/// All fields are private and `Clone`, `Copy`, `Default`, `Deserialize`, and
/// any `pub fn new` constructor are intentionally omitted.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedSealedStoreArtifact {
    logical_store_path: String,
    store_path: StorePath<String>,
    format: BinaryFormat,
    artifact_blake3: [u8; 32],
    artifact_blake3_hex: String,
    artifact_byte_len: usize,
    scrub_actions_applied: usize,
    executable: bool,
    nar_sha256: [u8; 32],
    nar_sha256_hex: String,
    nar_blake3: [u8; 32],
    nar_blake3_hex: String,
    nar_size: u64,
    already_present: bool,
    _sealed: (),
}

impl VerifiedSealedStoreArtifact {
    /// Logical store path (e.g. `/mantle/store/<hash>-<name>`).
    #[must_use]
    pub fn logical_store_path(&self) -> &str {
        &self.logical_store_path
    }

    /// Parsed store path (`<32-nixbase32>-<name>`).
    #[must_use]
    pub fn store_path(&self) -> &StorePath<String> {
        &self.store_path
    }

    /// Verified binary format of the sealed artifact.
    #[must_use]
    pub const fn format(&self) -> BinaryFormat {
        self.format
    }

    /// 32-byte BLAKE3 digest of the verified pure artifact bytes.
    #[must_use]
    pub const fn artifact_blake3(&self) -> &[u8; 32] {
        &self.artifact_blake3
    }

    /// Lowercase 64-character hex encoding of [`Self::artifact_blake3`].
    #[must_use]
    pub fn artifact_blake3_hex(&self) -> &str {
        &self.artifact_blake3_hex
    }

    /// Exact byte length of the verified pure artifact.
    #[must_use]
    pub const fn artifact_byte_len(&self) -> usize {
        self.artifact_byte_len
    }

    /// Number of deterministic metadata scrub rewrites applied prior to sealing.
    #[must_use]
    pub const fn scrub_actions_applied(&self) -> usize {
        self.scrub_actions_applied
    }

    /// Deterministic executable bit recorded in the sealed castore file node.
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.executable
    }

    /// 32-byte SHA-256 digest of the canonical NAR committed in `PathInfo`.
    #[must_use]
    pub const fn nar_sha256(&self) -> &[u8; 32] {
        &self.nar_sha256
    }

    /// Lowercase 64-character hex encoding of [`Self::nar_sha256`].
    #[must_use]
    pub fn nar_sha256_hex(&self) -> &str {
        &self.nar_sha256_hex
    }

    /// 32-byte BLAKE3 digest of the canonical NAR committed in `PathInfo`.
    #[must_use]
    pub const fn nar_blake3(&self) -> &[u8; 32] {
        &self.nar_blake3
    }

    /// Lowercase 64-character hex encoding of [`Self::nar_blake3`].
    #[must_use]
    pub fn nar_blake3_hex(&self) -> &str {
        &self.nar_blake3_hex
    }

    /// Serialized canonical NAR byte length.
    #[must_use]
    pub const fn nar_size(&self) -> u64 {
        self.nar_size
    }

    /// Whether an identical `PathInfo` was already present in the store.
    #[must_use]
    pub const fn already_present(&self) -> bool {
        self.already_present
    }
}

/// Commit a [`VerifiedCanonicalTree`] atomically into [`StoreHandle`].
///
/// Raw unverified directories cannot be passed to this function: callers must
/// first pass cross-OS portability, case-collision, Windows reserved-name, and
/// NFD Unicode admission to mint `&VerifiedCanonicalTree`.
pub async fn seal_verified_canonical_tree(
    store: &StoreHandle,
    name: &str,
    tree: &VerifiedCanonicalTree,
) -> Result<VerifiedSealedStoreTree, DeterministicAdmissionError> {
    preflight_store_target(store, name)?;

    if tree.domain() != CANONICAL_TREE_DOMAIN {
        return Err(DeterministicAdmissionError::WitnessInvariantViolation(format!(
            "unexpected canonical tree domain '{}', expected '{CANONICAL_TREE_DOMAIN}'",
            tree.domain()
        )));
    }
    let canonical_bytes = tree.canonical_bytes();
    if canonical_bytes.is_empty() || tree.entry_count() == 0 {
        return Err(DeterministicAdmissionError::WitnessInvariantViolation(
            "verified canonical tree must contain non-empty canonical bytes and entries".to_string(),
        ));
    }
    let recomputed_sha256: [u8; 32] = Sha256::digest(canonical_bytes).into();
    if recomputed_sha256 != *tree.digest() {
        return Err(DeterministicAdmissionError::WitnessInvariantViolation(
            "verified canonical tree SHA-256 digest does not match canonical bytes".to_string(),
        ));
    }

    let expected_blake3 = *blake3::hash(canonical_bytes).as_bytes();
    let sealed =
        seal_verified_blob_atomic(store, name, canonical_bytes, expected_blake3, Some(recomputed_sha256), false)
            .await?;

    Ok(VerifiedSealedStoreTree {
        logical_store_path: sealed.logical_store_path,
        store_path: sealed.store_path,
        tree_domain: tree.domain(),
        canonical_tree_sha256: *tree.digest(),
        canonical_tree_sha256_hex: tree.digest_hex().to_string(),
        blob_blake3: expected_blake3,
        blob_blake3_hex: HEXLOWER.encode(&expected_blake3),
        nar_sha256: sealed.nar_sha256,
        nar_sha256_hex: HEXLOWER.encode(&sealed.nar_sha256),
        nar_blake3: sealed.nar_blake3,
        nar_blake3_hex: HEXLOWER.encode(&sealed.nar_blake3),
        nar_size: sealed.nar_size,
        entry_count: tree.entry_count(),
        already_present: sealed.already_present,
        _sealed: (),
    })
}

/// Consume a linear [`VerifiedPureArtifact`] witness and commit its scrubbed,
/// leak-free bytes atomically into [`StoreHandle`].
///
/// Raw unscrubbed or host-leaking ELF64, Mach-O 64-bit, PE/COFF, `ar`/`.rlib`,
/// and WASM byte slices cannot be passed here.
pub async fn seal_verified_pure_artifact(
    store: &StoreHandle,
    name: &str,
    artifact: VerifiedPureArtifact,
) -> Result<VerifiedSealedStoreArtifact, DeterministicAdmissionError> {
    preflight_store_target(store, name)?;

    let format = artifact.format();
    let expected_blake3 = *artifact.blake3_digest();
    let byte_len = artifact.byte_len();
    let scrub_actions_applied = artifact.scrub_actions_applied();
    let scrubbed_bytes = artifact.into_bytes();

    if scrubbed_bytes.is_empty() || scrubbed_bytes.len() != byte_len {
        return Err(DeterministicAdmissionError::WitnessInvariantViolation(format!(
            "verified pure artifact length invariant failed: witness={byte_len}, payload={}",
            scrubbed_bytes.len()
        )));
    }
    let recomputed_blake3 = *blake3::hash(&scrubbed_bytes).as_bytes();
    if recomputed_blake3 != expected_blake3 {
        return Err(DeterministicAdmissionError::WitnessInvariantViolation(
            "verified pure artifact BLAKE3 digest does not match scrubbed payload".to_string(),
        ));
    }

    let executable = format_is_executable(format);
    let sealed = seal_verified_blob_atomic(store, name, &scrubbed_bytes, expected_blake3, None, executable).await?;

    Ok(VerifiedSealedStoreArtifact {
        logical_store_path: sealed.logical_store_path,
        store_path: sealed.store_path,
        format,
        artifact_blake3: expected_blake3,
        artifact_blake3_hex: HEXLOWER.encode(&expected_blake3),
        artifact_byte_len: byte_len,
        scrub_actions_applied,
        executable,
        nar_sha256: sealed.nar_sha256,
        nar_sha256_hex: HEXLOWER.encode(&sealed.nar_sha256),
        nar_blake3: sealed.nar_blake3,
        nar_blake3_hex: HEXLOWER.encode(&sealed.nar_blake3),
        nar_size: sealed.nar_size,
        already_present: sealed.already_present,
        _sealed: (),
    })
}

/// Fail-closed end-to-end binary admission reference monitor:
/// 1. Validates store target name & prefix before any I/O.
/// 2. Deterministically scrubs non-deterministic metadata across ELF64, Mach-O 64-bit, PE/COFF,
///    GNU/BSD `ar`/`.rlib`, and WASM.
/// 3. Scans for embedded host-path leaks and rejects fail-closed BEFORE a single byte is persisted
///    to [`StoreHandle`].
/// 4. Mints linear [`VerifiedPureArtifact`], seals atomically into [`StoreHandle`], and verifies
///    persisted readback digests match.
pub async fn scrub_and_seal_binary_artifact(
    store: &StoreHandle,
    name: &str,
    raw_bytes: &[u8],
) -> Result<VerifiedSealedStoreArtifact, DeterministicAdmissionError> {
    preflight_store_target(store, name)?;
    let verified_artifact = scrub_and_verify_binary(raw_bytes)?;
    seal_verified_pure_artifact(store, name, verified_artifact).await
}

struct SealedBlobCommit {
    logical_store_path: String,
    store_path: StorePath<String>,
    nar_sha256: [u8; 32],
    nar_blake3: [u8; 32],
    nar_size: u64,
    already_present: bool,
}

fn preflight_store_target(store: &StoreHandle, name: &str) -> Result<(), DeterministicAdmissionError> {
    validate_nix_store_name(name).map_err(|err| DeterministicAdmissionError::InvalidStoreName {
        name: name.to_string(),
        reason: err.to_string(),
    })?;
    let store_dir = store.store_dir();
    let normalized = normalize_store_root(store_dir).map_err(|err| DeterministicAdmissionError::InvalidStoreDir {
        store_dir: store_dir.to_string(),
        reason: err.to_string(),
    })?;
    if normalized != store_dir {
        return Err(DeterministicAdmissionError::InvalidStoreDir {
            store_dir: store_dir.to_string(),
            reason: format!(
                "store directory must be canonical without surrounding whitespace/slash (expected '{normalized}')"
            ),
        });
    }
    Ok(())
}

const fn format_is_executable(format: BinaryFormat) -> bool {
    match format {
        BinaryFormat::Elf64 | BinaryFormat::MachO64 | BinaryFormat::PeCoff => true,
        BinaryFormat::ArArchive | BinaryFormat::Wasm => false,
    }
}

async fn seal_verified_blob_atomic(
    store: &StoreHandle,
    name: &str,
    bytes: &[u8],
    expected_blake3: [u8; 32],
    expected_sha256: Option<[u8; 32]>,
    executable: bool,
) -> Result<SealedBlobCommit, DeterministicAdmissionError> {
    let byte_len = u64::try_from(bytes.len()).map_err(|_| {
        DeterministicAdmissionError::WitnessInvariantViolation("payload length exceeds u64".to_string())
    })?;
    let expected_b3 = B3Digest::from(&expected_blake3);
    let blob_service = store.blob_service();
    let directory_service = store.directory_service();

    let blob_already_present = blob_service
        .has(&expected_b3)
        .await
        .map_err(|err| Error::BlobService(format!("checking blob {expected_b3}: {err}")))?;
    if !blob_already_present {
        let mut writer = blob_service.open_write().await;
        writer
            .write_all(bytes)
            .await
            .map_err(|err| Error::BlobService(format!("writing verified blob {expected_b3}: {err}")))?;
        let written_digest = writer
            .close()
            .await
            .map_err(|err| Error::BlobService(format!("closing verified blob {expected_b3}: {err}")))?;
        if written_digest != expected_b3 {
            return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
                store_path: name.to_string(),
                reason: format!("blob writer digest mismatch: expected {expected_b3}, got {written_digest}"),
            });
        }
    }

    let node = Node::File {
        digest: expected_b3,
        size: byte_len,
        executable,
    };

    let summary = calculate_nar_digests(&node, blob_service.clone(), directory_service).await?;
    let ca = CAHash::Nar(NixHash::Sha256(summary.nar_sha256));
    let store_path = derive_nix_fixed_nar_store_path(name, &summary.nar_sha256, store.store_dir())?;
    let logical_store_path = store_path.to_absolute_path_with_prefix(store.store_dir());

    let candidate = PathInfo {
        store_path: store_path.clone(),
        node: node.clone(),
        references: Vec::new(),
        nar_size: summary.nar_size,
        nar_sha256: summary.nar_sha256,
        signatures: Vec::new(),
        deriver: None,
        ca: Some(ca.clone()),
    };

    let existing =
        store.pathinfo_service().get(*store_path.digest()).await.map_err(|err| {
            Error::PathInfoService(format!("probing existing PathInfo for {logical_store_path}: {err}"))
        })?;

    let already_present = if let Some(existing_pi) = existing {
        if !pathinfo_matches_sealed(&existing_pi, &candidate) {
            return Err(DeterministicAdmissionError::StoreConflict {
                store_path: logical_store_path,
                reason: "existing PathInfo disagrees with verified sealed content".to_string(),
            });
        }
        true
    } else {
        store.put_path_infos_batch(vec![candidate.clone()]).await?;
        false
    };

    verify_persisted_readback(
        store,
        &logical_store_path,
        &candidate,
        &expected_b3,
        byte_len,
        expected_blake3,
        expected_sha256,
    )
    .await?;

    Ok(SealedBlobCommit {
        logical_store_path,
        store_path,
        nar_sha256: summary.nar_sha256,
        nar_blake3: summary.nar_blake3,
        nar_size: summary.nar_size,
        already_present,
    })
}

fn pathinfo_matches_sealed(existing: &PathInfo, expected: &PathInfo) -> bool {
    existing.store_path == expected.store_path
        && existing.node == expected.node
        && existing.references == expected.references
        && existing.nar_size == expected.nar_size
        && existing.nar_sha256 == expected.nar_sha256
        && existing.deriver == expected.deriver
        && existing.ca == expected.ca
}

async fn verify_persisted_readback(
    store: &StoreHandle,
    logical_store_path: &str,
    expected_pi: &PathInfo,
    expected_b3: &B3Digest,
    expected_len: u64,
    expected_blake3: [u8; 32],
    expected_sha256: Option<[u8; 32]>,
) -> Result<(), DeterministicAdmissionError> {
    let persisted_pi = store
        .pathinfo_service()
        .get(*expected_pi.store_path.digest())
        .await
        .map_err(|err| Error::PathInfoService(format!("reading back sealed PathInfo for {logical_store_path}: {err}")))?
        .ok_or_else(|| DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: "sealed PathInfo missing immediately after commit".to_string(),
        })?;

    if !pathinfo_matches_sealed(&persisted_pi, expected_pi) {
        return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: "persisted PathInfo metadata diverged from sealed candidate".to_string(),
        });
    }

    let complete = store.castore_has_complete_content(&persisted_pi.node).await?;
    if !complete {
        return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: "persisted castore node failed completeness verification".to_string(),
        });
    }

    let mut reader = store
        .blob_service()
        .open_read(expected_b3)
        .await
        .map_err(|err| Error::BlobService(format!("opening sealed blob {expected_b3}: {err}")))?
        .ok_or_else(|| DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: format!("sealed blob {expected_b3} missing on readback"),
        })?;

    let mut b3_hasher = blake3::Hasher::new();
    let mut sha256_hasher = Sha256::new();
    let mut read_total: u64 = 0;
    let mut chunk = vec![0u8; READBACK_CHUNK_BYTES];

    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|err| Error::BlobService(format!("reading back sealed blob {expected_b3}: {err}")))?;
        if n == 0 {
            break;
        }
        let slice = chunk.get(..n).ok_or_else(|| DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: "read chunk length exceeded readback buffer".to_string(),
        })?;
        b3_hasher.update(slice);
        if expected_sha256.is_some() {
            sha256_hasher.update(slice);
        }
        let added = u64::try_from(n).map_err(|_| DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: "read chunk size exceeded u64".to_string(),
        })?;
        read_total =
            read_total
                .checked_add(added)
                .ok_or_else(|| DeterministicAdmissionError::ReadbackVerificationFailed {
                    store_path: logical_store_path.to_string(),
                    reason: "readback byte counter overflow".to_string(),
                })?;
    }

    if read_total != expected_len {
        return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: format!("persisted blob size mismatch: expected {expected_len}, read {read_total}"),
        });
    }

    let actual_blake3 = *b3_hasher.finalize().as_bytes();
    if actual_blake3 != expected_blake3 {
        return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
            store_path: logical_store_path.to_string(),
            reason: format!(
                "persisted blob BLAKE3 mismatch: expected {}, read {}",
                HEXLOWER.encode(&expected_blake3),
                HEXLOWER.encode(&actual_blake3),
            ),
        });
    }

    if let Some(expected_sha) = expected_sha256 {
        let actual_sha: [u8; 32] = sha256_hasher.finalize().into();
        if actual_sha != expected_sha {
            return Err(DeterministicAdmissionError::ReadbackVerificationFailed {
                store_path: logical_store_path.to_string(),
                reason: format!(
                    "persisted blob SHA-256 mismatch: expected {}, read {}",
                    HEXLOWER.encode(&expected_sha),
                    HEXLOWER.encode(&actual_sha),
                ),
            });
        }
    }

    Ok(())
}
