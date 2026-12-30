//! Pure-Rust 60-second universal on-ramp adoption engine (`mantle adopt`).
//!
//! Adopts existing Linux ELF64 binaries, Nix store entry directories, OCI image
//! layer directories, or Cargo target binaries into a content-addressed
//! `/mantle/store/<blake3-32>-<name>` (or custom non-`/nix/store` destination
//! store) without invoking `patchelf`, `readelf`, `nix`, or any subprocess:
//!
//! 1. Copies the source artifact deterministically into a private staging directory inside
//!    `--dest-store` (automatically rolled back on any error).
//! 2. Relocates every ELF64 binary in place strictly via pure-Rust
//!    [`crate::elf_relocate::relocate_elf64_file`] in `$ORIGIN` mode (`RelocateMode::Origin`),
//!    eliminating every `/nix/store/` reference from `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, and
//!    `DT_NEEDED`.
//! 3. Computes the deterministic BLAKE3 tree digest to derive the canonical `<blake3-32>-<name>`
//!    store entry path.
//! 4. Provenance-stamps every executable ELF64 binary strictly via pure-Rust
//!    [`crate::elf_provenance::stamp_elf_provenance`] (`MANTLEPROV01` EOF trailer +
//!    `.note.mantle.provenance` Ed25519 signature bound to the final store path).
//! 5. Re-verifies every ELF64 file with BOTH [`crate::elf_relocate::verify_relocatable_elf64`]
//!    (zero `/nix/store/` references remain) and [`crate::elf_provenance::verify_elf_provenance`]
//!    (for every executable ELF64), atomically publishes the entry, and mints a sealed,
//!    non-forgeable [`VerifiedAdoptionReceipt`] witness.

#![forbid(unsafe_code)]

use std::fmt;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub use ed25519_dalek::SigningKey;
pub use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

pub use crate::elf_provenance::HwAttestationKind;
use crate::elf_provenance::ProvenanceError;
use crate::elf_provenance::StampProvenanceRequest;
use crate::elf_provenance::parse_elf64_arch;
use crate::elf_provenance::stamp_elf_provenance;
use crate::elf_provenance::verify_elf_provenance;
pub use crate::elf_relocate::Elf64TargetArch;
use crate::elf_relocate::RelocateMode;
use crate::elf_relocate::RunpathPlaceholderContext;
use crate::elf_relocate::relocate_elf64_file_with_context;
use crate::elf_relocate::verify_relocatable_elf64;
use crate::elf_relocate::verify_relocatable_elf64_file;
use crate::errors::RunError;
use crate::store_relocate::StageDirGuard;

/// Canonical JSON receipt schema for `mantle adopt --json`.
pub const ADOPTION_RECEIPT_SCHEMA_V1: &str = "mantle.universal-adopt-receipt.v1";

/// Default Mantle content-addressed destination store root.
pub const DEFAULT_DEST_STORE: &str = "/mantle/store";

const NIX_STORE_PREFIX: &str = "/nix/store";
const TREE_DIGEST_DOMAIN_V1: &[u8] = b"mantle.adopt-tree.v1\0";
const ELF64_MIN_HEADER_BYTES: usize = 64;
const ELF64_PHDR_BYTES: usize = 56;
const ET_EXEC: u16 = 2;
const PT_INTERP: u32 = 3;
const MAX_WALK_DEPTH: usize = 64;
const MAX_ENTRY_FILES: usize = 100_000;
const MAX_PACKAGE_NAME_LEN: usize = 128;
const MAX_STORE_PREFIX_LEN: usize = 512;
const STORE_HASH_PREFIX_CHARS: usize = 32;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Input ecosystem artifact class accepted by [`adopt_artifact`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdoptSourceKind {
    /// A standalone Linux ELF64 executable binary.
    ElfBinary,
    /// An existing `/nix/store/<hash>-<name>` or store-entry directory tree.
    NixStoreDir,
    /// An unpacked OCI image layer root directory (skips `.wh.*` whiteouts).
    OciLayerDir,
    /// A compiled binary from a Rust/Cargo target output directory.
    CargoTargetBinary,
}

impl AdoptSourceKind {
    /// Canonical kebab-case identifier emitted in receipts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ElfBinary => "elf-binary",
            Self::NixStoreDir => "nix-store-dir",
            Self::OciLayerDir => "oci-layer-dir",
            Self::CargoTargetBinary => "cargo-target-binary",
        }
    }

    const fn expects_single_file(self) -> bool {
        matches!(self, Self::ElfBinary | Self::CargoTargetBinary)
    }
}

impl fmt::Display for AdoptSourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured input request for [`adopt_artifact`].
pub struct AdoptRequest<'a> {
    /// Artifact source kind (`ElfBinary`, `NixStoreDir`, `OciLayerDir`, or `CargoTargetBinary`).
    pub source_kind: AdoptSourceKind,
    /// Path to the existing file or directory being adopted.
    pub source_path: &'a Path,
    /// Optional explicit package name for `<blake3-32>-<name>`; inferred from `source_path` if
    /// `None`.
    pub package_name: Option<&'a str>,
    /// Destination store prefix (typically `/mantle/store`; never `/nix/store`).
    pub dest_store: &'a Path,
    /// Ed25519 signing key used to stamp `MANTLEPROV01` executable provenance.
    pub signing_key: &'a SigningKey,
    /// Hardware root-of-trust attestation kind bound into stamped executables.
    pub hw_attestation_kind: HwAttestationKind,
    /// Lowercase 64-hex BLAKE3 digest of the host hardware attestation report.
    pub hw_attestation_digest: &'a str,
}

/// Per-ELF verification summary embedded in [`VerifiedAdoptionReceipt`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AdoptedElfRecord {
    /// Relative POSIX path inside the adopted store entry (e.g. `bin/tool`).
    pub rel_path: String,
    /// Verified little-endian ELF64 target architecture.
    pub arch: Elf64TargetArch,
    /// Whether `$ORIGIN` relocation modified the binary.
    pub relocated: bool,
    /// Whether this binary is an executable stamped with `MANTLEPROV01`.
    pub provenance_stamped: bool,
    /// Verified `PT_INTERP`, if present (guaranteed free of `/nix/store/`).
    pub interp: Option<String>,
    /// Verified `DT_RUNPATH`, if present (guaranteed free of `/nix/store/`).
    pub runpath: Option<String>,
    /// Verified BLAKE3 hex digest of the final binary on disk.
    pub final_blake3_hex: String,
}

/// Sealed, non-forgeable witness proving an artifact was adopted into a
/// non-`/nix/store` Mantle store entry with pure-Rust `$ORIGIN` relocation,
/// `MANTLEPROV01` executable provenance stamping, and zero remaining `/nix/store/`
/// ELF references.
///
/// External callers cannot struct-construct, clone, copy, default-construct, or
/// deserialize this witness; it is minted exclusively by [`adopt_artifact`] and
/// [`verify_adopted_store_entry`].
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use mantle::adopt::{AdoptSourceKind, VerifiedAdoptionReceipt};
///
/// let _forged = VerifiedAdoptionReceipt {
///     schema: "mantle.universal-adopt-receipt.v1".to_string(),
///     source_kind: AdoptSourceKind::ElfBinary,
///     package_name: "forged".to_string(),
///     dest_store: PathBuf::from("/mantle/store"),
///     store_entry_path: PathBuf::from("/mantle/store/00000000000000000000000000000000-forged"),
///     content_blake3_hex: "0".repeat(64),
///     sealed_blake3_hex: "0".repeat(64),
///     elf_files_verified: 1,
///     elf_files_relocated: 1,
///     elf_executables_stamped: 1,
///     non_elf_files: 0,
///     nix_store_elf_refs_remaining: 0,
///     patchelf_invocations: 0,
///     readelf_invocations: 0,
///     origin_relocatable: true,
///     artifacts: Vec::new(),
///     _seal: (),
/// };
/// ```
///
/// ```compile_fail
/// use mantle::adopt::VerifiedAdoptionReceipt;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedAdoptionReceipt>();
/// ```
///
/// ```compile_fail
/// use mantle::adopt::VerifiedAdoptionReceipt;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedAdoptionReceipt>();
/// ```
///
/// ```compile_fail
/// use mantle::adopt::VerifiedAdoptionReceipt;
/// use serde::Deserialize;
///
/// fn assert_deserialize<'de, T: Deserialize<'de>>() {}
/// assert_deserialize::<VerifiedAdoptionReceipt>();
/// ```
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedAdoptionReceipt {
    schema: String,
    source_kind: AdoptSourceKind,
    package_name: String,
    dest_store: PathBuf,
    store_entry_path: PathBuf,
    content_blake3_hex: String,
    sealed_blake3_hex: String,
    elf_files_verified: usize,
    elf_files_relocated: usize,
    elf_executables_stamped: usize,
    non_elf_files: usize,
    nix_store_elf_refs_remaining: usize,
    patchelf_invocations: usize,
    readelf_invocations: usize,
    origin_relocatable: bool,
    artifacts: Vec<AdoptedElfRecord>,
    #[serde(skip)]
    _seal: (),
}

impl VerifiedAdoptionReceipt {
    /// Canonical receipt schema tag (`"mantle.universal-adopt-receipt.v1"`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Source ecosystem kind that was adopted.
    pub const fn source_kind(&self) -> AdoptSourceKind {
        self.source_kind
    }

    /// Sanitized adopted package name.
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Destination store prefix root (never `/nix/store`).
    pub fn dest_store(&self) -> &Path {
        &self.dest_store
    }

    /// Final content-addressed store entry path (`<dest_store>/<blake3-32>-<name>`).
    pub fn store_entry_path(&self) -> &Path {
        &self.store_entry_path
    }

    /// Deterministic BLAKE3 digest of the relocated tree prior to provenance stamping.
    pub fn content_blake3_hex(&self) -> &str {
        &self.content_blake3_hex
    }

    /// Deterministic BLAKE3 digest of the final stamped store entry tree.
    pub fn sealed_blake3_hex(&self) -> &str {
        &self.sealed_blake3_hex
    }

    /// Total verified ELF64 binaries and shared objects inside the entry.
    pub const fn elf_files_verified(&self) -> usize {
        self.elf_files_verified
    }

    /// Number of ELF64 files rewritten by pure-Rust `$ORIGIN` relocation.
    pub const fn elf_files_relocated(&self) -> usize {
        self.elf_files_relocated
    }

    /// Number of executable ELF64 files stamped with `MANTLEPROV01` provenance.
    pub const fn elf_executables_stamped(&self) -> usize {
        self.elf_executables_stamped
    }

    /// Number of non-ELF data/asset files preserved inside the entry.
    pub const fn non_elf_files(&self) -> usize {
        self.non_elf_files
    }

    /// Residual `/nix/store/` ELF references (invariantly `0` on a sealed witness).
    pub const fn nix_store_elf_refs_remaining(&self) -> usize {
        self.nix_store_elf_refs_remaining
    }

    /// External `patchelf` invocations performed (invariantly `0`).
    pub const fn patchelf_invocations(&self) -> usize {
        self.patchelf_invocations
    }

    /// External `readelf` invocations performed (invariantly `0`).
    pub const fn readelf_invocations(&self) -> usize {
        self.readelf_invocations
    }

    /// Whether every ELF64 binary was relocated in `$ORIGIN` mode (invariantly `true`).
    pub const fn origin_relocatable(&self) -> bool {
        self.origin_relocatable
    }

    /// Per-ELF verification records in deterministic relative-path order.
    pub fn artifacts(&self) -> &[AdoptedElfRecord] {
        &self.artifacts
    }

    /// Serializes this sealed witness to deterministic pretty-printed JSON.
    pub fn to_json_summary(&self) -> Result<String, AdoptionError> {
        serde_json::to_string_pretty(self).map_err(|err| AdoptionError::Serialization(err.to_string()))
    }
}

/// Fail-closed error returned by [`adopt_artifact`] and [`verify_adopted_store_entry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdoptionError {
    /// Destination store prefix is non-absolute, traverses `..`, or targets `/nix/store`.
    InvalidDestStore(String),
    /// Source path does not exist, contains traversal, or mismatches `AdoptSourceKind`.
    InvalidSourcePath(String),
    /// Package name is empty, too long, or contains unsafe path characters.
    InvalidPackageName(String),
    /// Hardware attestation digest is not 64 lowercase hexadecimal characters.
    InvalidHardwareDigest,
    /// Encountered a forbidden or escaping symlink inside the source artifact.
    UnsafeSymlink { path: String, target: String },
    /// Directory traversal exceeded safety bounds or contained zero files.
    InvalidTreeStructure(String),
    /// Expected a valid little-endian ELF64 binary (`x86_64` or `aarch64`), found corrupt/non-ELF
    /// input.
    CorruptElf { path: String, detail: String },
    /// Pure-Rust ELF64 `$ORIGIN` relocation or post-relocation verification failed.
    RelocationFailed { path: String, detail: String },
    /// Pure-Rust `MANTLEPROV01` provenance stamping or verification failed.
    ProvenanceFailed { path: String, detail: String },
    /// Existing destination store entry differs from newly sealed content digest.
    DestinationConflict { path: String },
    /// Filesystem I/O failure during staging or atomic publication.
    Io { path: String, detail: String },
    /// JSON serialization failure.
    Serialization(String),
}

impl fmt::Display for AdoptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDestStore(msg) => write!(f, "invalid adoption dest_store: {msg}"),
            Self::InvalidSourcePath(msg) => write!(f, "invalid adoption source_path: {msg}"),
            Self::InvalidPackageName(msg) => write!(f, "invalid adoption package_name: {msg}"),
            Self::InvalidHardwareDigest => {
                write!(f, "hw_attestation_digest must be 64 lowercase hexadecimal characters")
            }
            Self::UnsafeSymlink { path, target } => {
                write!(f, "unsafe symlink in adoption source {path} -> {target}")
            }
            Self::InvalidTreeStructure(msg) => write!(f, "invalid adoption tree: {msg}"),
            Self::CorruptElf { path, detail } => write!(f, "corrupt or unsupported ELF64 at {path}: {detail}"),
            Self::RelocationFailed { path, detail } => {
                write!(f, "pure-Rust ELF64 $ORIGIN relocation failed at {path}: {detail}")
            }
            Self::ProvenanceFailed { path, detail } => {
                write!(f, "pure-Rust ELF64 MANTLEPROV01 provenance failed at {path}: {detail}")
            }
            Self::DestinationConflict { path } => {
                write!(f, "existing store entry at {path} failed integrity match against sealed content")
            }
            Self::Io { path, detail } => write!(f, "filesystem error at {path}: {detail}"),
            Self::Serialization(msg) => write!(f, "adoption receipt JSON serialization failed: {msg}"),
        }
    }
}

impl std::error::Error for AdoptionError {}

impl From<AdoptionError> for RunError {
    fn from(err: AdoptionError) -> Self {
        Self::Build(err.to_string())
    }
}

/// Adopts an existing ELF binary, Nix store directory, OCI layer directory, or
/// Cargo target binary into `<dest_store>/<blake3-32>-<name>` using strictly
/// pure-Rust `$ORIGIN` relocation and `MANTLEPROV01` provenance stamping.
pub fn adopt_artifact(request: &AdoptRequest<'_>) -> Result<VerifiedAdoptionReceipt, AdoptionError> {
    let normalized_dest = validate_dest_store(request.dest_store)?;
    validate_source_path(request.source_path, request.source_kind)?;
    validate_hex64(request.hw_attestation_digest)?;

    let package_name = resolve_package_name(request.source_path, request.package_name)?;
    let dest_store_path = PathBuf::from(&normalized_dest);
    fs::create_dir_all(&dest_store_path).map_err(|err| AdoptionError::Io {
        path: normalized_dest.clone(),
        detail: err.to_string(),
    })?;

    let mut stage = create_adopt_stage_dir(&dest_store_path)?;
    stage_source_into_dir(request.source_kind, request.source_path, &package_name, stage.path())?;

    let staged_files = collect_sorted_regular_files(stage.path())?;
    if staged_files.is_empty() {
        return Err(AdoptionError::InvalidTreeStructure(
            "staged adoption entry contains zero regular files".to_string(),
        ));
    }

    let source_pkg_suffix = request
        .source_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(strip_store_hash_prefix)
        .filter(|s| !s.is_empty())
        .unwrap_or(&package_name);
    let relocated_flags = relocate_staged_elfs(
        stage.path(),
        &staged_files,
        request.source_kind,
        request.source_path.parent(),
        source_pkg_suffix,
    )?;
    let content_blake3_hex = compute_tree_blake3(stage.path(), &staged_files)?;
    let hash_prefix = content_blake3_hex
        .get(..STORE_HASH_PREFIX_CHARS)
        .ok_or_else(|| AdoptionError::InvalidTreeStructure("BLAKE3 digest shorter than 32 hex chars".to_string()))?;
    let entry_dir_name = format!("{hash_prefix}-{package_name}");
    let final_entry_path = dest_store_path.join(&entry_dir_name);
    let final_entry_prefix = format!("{normalized_dest}/{entry_dir_name}");

    let (artifacts, elf_executables_stamped, non_elf_files) =
        stamp_and_verify_staged_elfs(stage.path(), &staged_files, &relocated_flags, &final_entry_prefix, request)?;

    let sealed_blake3_hex = compute_tree_blake3(stage.path(), &staged_files)?;
    let elf_files_relocated = artifacts.iter().filter(|rec| rec.relocated).count();
    let elf_files_verified = artifacts.len();

    publish_staged_entry(&mut stage, &final_entry_path, &sealed_blake3_hex, &[request.signing_key.verifying_key()])?;

    Ok(VerifiedAdoptionReceipt {
        schema: ADOPTION_RECEIPT_SCHEMA_V1.to_string(),
        source_kind: request.source_kind,
        package_name,
        dest_store: dest_store_path,
        store_entry_path: final_entry_path,
        content_blake3_hex,
        sealed_blake3_hex,
        elf_files_verified,
        elf_files_relocated,
        elf_executables_stamped,
        non_elf_files,
        nix_store_elf_refs_remaining: 0,
        patchelf_invocations: 0,
        readelf_invocations: 0,
        origin_relocatable: true,
        artifacts,
        _seal: (),
    })
}

/// Independently re-verifies an already adopted store entry on disk against
/// `trusted_signers`, confirming zero `/nix/store/` ELF references remain and
/// every executable ELF64 carries a valid `MANTLEPROV01` signature bound to its
/// store path.
pub fn verify_adopted_store_entry(
    entry_dir: &Path,
    trusted_signers: &[VerifyingKey],
) -> Result<VerifiedAdoptionReceipt, AdoptionError> {
    if trusted_signers.is_empty() {
        return Err(AdoptionError::ProvenanceFailed {
            path: entry_dir.display().to_string(),
            detail: ProvenanceError::NoTrustedSigners.to_string(),
        });
    }
    let parent = entry_dir.parent().ok_or_else(|| {
        AdoptionError::InvalidDestStore(format!("store entry {} has no parent store directory", entry_dir.display()))
    })?;
    let normalized_dest = validate_dest_store(parent)?;
    if !entry_dir.is_dir() {
        return Err(AdoptionError::InvalidSourcePath(format!(
            "adopted store entry {} is not a directory",
            entry_dir.display()
        )));
    }
    let entry_name = entry_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AdoptionError::InvalidPackageName("adopted store entry name is not valid UTF-8".to_string()))?;
    let package_name = parse_store_entry_package_name(entry_name)?;

    let files = collect_sorted_regular_files(entry_dir)?;
    if files.is_empty() {
        return Err(AdoptionError::InvalidTreeStructure(format!(
            "adopted store entry {} contains zero files",
            entry_dir.display()
        )));
    }

    let entry_prefix = format!("{normalized_dest}/{entry_name}");
    let mut artifacts = Vec::new();
    let mut elf_executables_stamped: usize = 0;
    let mut non_elf_files: usize = 0;

    for rel_path in &files {
        let abs_path = entry_dir.join(rel_path);
        if !has_elf_magic(&abs_path)? {
            non_elf_files = non_elf_files.saturating_add(1);
            continue;
        }
        let bytes = fs::read(&abs_path).map_err(|err| AdoptionError::Io {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let reloc_witness = verify_relocatable_elf64(&bytes).map_err(|err| AdoptionError::RelocationFailed {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let rel_posix = path_to_posix_string(rel_path)?;
        let is_executable = is_executable_elf64(&bytes, &rel_posix, AdoptSourceKind::NixStoreDir)?;
        if is_executable {
            let prov_witness =
                verify_elf_provenance(&bytes, trusted_signers).map_err(|err| AdoptionError::ProvenanceFailed {
                    path: abs_path.display().to_string(),
                    detail: err.to_string(),
                })?;
            let expected_store_path = format!("{entry_prefix}/{rel_posix}");
            if prov_witness.note().store_path != expected_store_path {
                return Err(AdoptionError::ProvenanceFailed {
                    path: abs_path.display().to_string(),
                    detail: format!(
                        "provenance store_path mismatch: expected {expected_store_path}, got {}",
                        prov_witness.note().store_path
                    ),
                });
            }
            if !prov_witness.note().origin_relocatable {
                return Err(AdoptionError::ProvenanceFailed {
                    path: abs_path.display().to_string(),
                    detail: "provenance note marks origin_relocatable=false".to_string(),
                });
            }
            elf_executables_stamped = elf_executables_stamped.saturating_add(1);
        }
        artifacts.push(AdoptedElfRecord {
            rel_path: rel_posix,
            arch: reloc_witness.arch(),
            relocated: false,
            provenance_stamped: is_executable,
            interp: reloc_witness.interp().map(str::to_string),
            runpath: reloc_witness.runpath().map(str::to_string),
            final_blake3_hex: reloc_witness.blake3_hex().to_string(),
        });
    }

    let sealed_blake3_hex = compute_tree_blake3(entry_dir, &files)?;
    let elf_files_verified = artifacts.len();

    Ok(VerifiedAdoptionReceipt {
        schema: ADOPTION_RECEIPT_SCHEMA_V1.to_string(),
        source_kind: AdoptSourceKind::NixStoreDir,
        package_name,
        dest_store: PathBuf::from(normalized_dest),
        store_entry_path: entry_dir.to_path_buf(),
        content_blake3_hex: sealed_blake3_hex.clone(),
        sealed_blake3_hex,
        elf_files_verified,
        elf_files_relocated: 0,
        elf_executables_stamped,
        non_elf_files,
        nix_store_elf_refs_remaining: 0,
        patchelf_invocations: 0,
        readelf_invocations: 0,
        origin_relocatable: true,
        artifacts,
        _seal: (),
    })
}

// ---------------------------------------------------------------------------
// Internal staging, relocation, stamping, and fail-closed validation helpers
// ---------------------------------------------------------------------------

fn create_adopt_stage_dir(dest_store: &Path) -> Result<StageDirGuard, AdoptionError> {
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let stage_path = dest_store.join(format!(".adopt-stage-{pid}-{seq}"));
    fs::create_dir(&stage_path).map_err(|err| AdoptionError::Io {
        path: stage_path.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(StageDirGuard::from_existing(stage_path))
}

fn validate_dest_store(dest_store: &Path) -> Result<String, AdoptionError> {
    let raw = dest_store
        .to_str()
        .ok_or_else(|| AdoptionError::InvalidDestStore("destination store path must be valid UTF-8".to_string()))?;
    if raw.len() < 2 || raw.len() > MAX_STORE_PREFIX_LEN {
        return Err(AdoptionError::InvalidDestStore(format!("destination store path length out of bounds: {raw:?}")));
    }
    if !raw.starts_with('/') {
        return Err(AdoptionError::InvalidDestStore(format!("destination store must be an absolute path: {raw:?}")));
    }
    if raw.contains("//") || raw.contains("..") {
        return Err(AdoptionError::InvalidDestStore(format!(
            "destination store must not contain '//' or '..': {raw:?}"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'@' | b'+'))
    {
        return Err(AdoptionError::InvalidDestStore(format!("destination store contains unsafe characters: {raw:?}")));
    }
    for comp in dest_store.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err(AdoptionError::InvalidDestStore(format!(
                "destination store must not contain '.' or '..': {raw:?}"
            )));
        }
    }
    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Err(AdoptionError::InvalidDestStore("destination store cannot be '/'".to_string()));
    }
    if normalized == NIX_STORE_PREFIX || normalized.starts_with("/nix/store/") || normalized == "/nix" {
        return Err(AdoptionError::InvalidDestStore(format!(
            "destination store must not target /nix/store (got {raw:?})"
        )));
    }
    Ok(normalized.to_string())
}

fn validate_source_path(source_path: &Path, kind: AdoptSourceKind) -> Result<(), AdoptionError> {
    if source_path.as_os_str().is_empty() {
        return Err(AdoptionError::InvalidSourcePath("source_path must not be empty".to_string()));
    }
    for comp in source_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(AdoptionError::InvalidSourcePath(format!(
                "source_path must not contain '..' traversal: {}",
                source_path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(source_path).map_err(|err| {
        AdoptionError::InvalidSourcePath(format!("cannot stat source {}: {err}", source_path.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(AdoptionError::InvalidSourcePath(format!(
            "source_path {} must not be a raw symlink; pass the resolved file or directory",
            source_path.display()
        )));
    }
    if kind.expects_single_file() {
        if !meta.is_file() {
            return Err(AdoptionError::InvalidSourcePath(format!(
                "source kind {kind} requires a regular file, got {}",
                source_path.display()
            )));
        }
    } else if !meta.is_dir() {
        return Err(AdoptionError::InvalidSourcePath(format!(
            "source kind {kind} requires a directory, got {}",
            source_path.display()
        )));
    }
    Ok(())
}

fn validate_hex64(value: &str) -> Result<(), AdoptionError> {
    let valid = value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if valid {
        Ok(())
    } else {
        Err(AdoptionError::InvalidHardwareDigest)
    }
}

fn resolve_package_name(source_path: &Path, explicit: Option<&str>) -> Result<String, AdoptionError> {
    let raw = match explicit {
        Some(name) => name.to_string(),
        None => {
            let file_name = source_path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
                AdoptionError::InvalidPackageName(format!(
                    "cannot infer package name from source path {}",
                    source_path.display()
                ))
            })?;
            strip_store_hash_prefix(file_name).to_string()
        }
    };
    validate_package_name(&raw)?;
    Ok(raw)
}

fn strip_store_hash_prefix(name: &str) -> &str {
    if let Some((prefix, rest)) = name.split_once('-')
        && prefix.len() == STORE_HASH_PREFIX_CHARS
        && !rest.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return rest;
    }
    name
}

fn validate_package_name(name: &str) -> Result<(), AdoptionError> {
    if name.is_empty()
        || name.len() > MAX_PACKAGE_NAME_LEN
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(AdoptionError::InvalidPackageName(format!("invalid package name {name:?}")));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')) {
        return Err(AdoptionError::InvalidPackageName(format!("package name {name:?} contains disallowed characters")));
    }
    Ok(())
}

fn parse_store_entry_package_name(entry_name: &str) -> Result<String, AdoptionError> {
    let Some((prefix, rest)) = entry_name.split_once('-') else {
        return Err(AdoptionError::InvalidPackageName(format!(
            "store entry {entry_name:?} does not match <blake3-32>-<name>"
        )));
    };
    if prefix.len() != STORE_HASH_PREFIX_CHARS || !prefix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(AdoptionError::InvalidPackageName(format!(
            "store entry {entry_name:?} does not start with 32 lowercase hex BLAKE3 prefix"
        )));
    }
    validate_package_name(rest)?;
    Ok(rest.to_string())
}

fn stage_source_into_dir(
    kind: AdoptSourceKind,
    source_path: &Path,
    package_name: &str,
    stage_dir: &Path,
) -> Result<(), AdoptionError> {
    if kind.expects_single_file() {
        let bytes = fs::read(source_path).map_err(|err| AdoptionError::Io {
            path: source_path.display().to_string(),
            detail: err.to_string(),
        })?;
        parse_elf64_arch(&bytes).map_err(|err| AdoptionError::CorruptElf {
            path: source_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let bin_name = source_path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|name| validate_package_name(name).is_ok())
            .unwrap_or(package_name);
        let bin_dir = stage_dir.join("bin");
        fs::create_dir_all(&bin_dir).map_err(|err| AdoptionError::Io {
            path: bin_dir.display().to_string(),
            detail: err.to_string(),
        })?;
        let dest_file = bin_dir.join(bin_name);
        copy_file_writable(source_path, &dest_file)?;
        Ok(())
    } else {
        let skip_oci_whiteouts = matches!(kind, AdoptSourceKind::OciLayerDir);
        let mut copied_count: usize = 0;
        copy_dir_tree_deterministic(source_path, source_path, stage_dir, 0, skip_oci_whiteouts, &mut copied_count)
    }
}

fn copy_dir_tree_deterministic(
    root_source: &Path,
    current_source: &Path,
    current_dest: &Path,
    depth: usize,
    skip_oci_whiteouts: bool,
    copied_count: &mut usize,
) -> Result<(), AdoptionError> {
    if depth > MAX_WALK_DEPTH {
        return Err(AdoptionError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at {}",
            current_source.display()
        )));
    }
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(current_source).map_err(|err| AdoptionError::Io {
        path: current_source.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| AdoptionError::Io {
            path: current_source.display().to_string(),
            detail: err.to_string(),
        })?;
        entries.push(entry.file_name());
    }
    entries.sort();

    for name in entries {
        let Some(name_str) = name.to_str() else {
            return Err(AdoptionError::InvalidTreeStructure(format!(
                "non-UTF-8 entry under {}",
                current_source.display()
            )));
        };
        if skip_oci_whiteouts && name_str.starts_with(".wh.") {
            continue;
        }
        let src_child = current_source.join(&name);
        let dst_child = current_dest.join(&name);
        let meta = fs::symlink_metadata(&src_child).map_err(|err| AdoptionError::Io {
            path: src_child.display().to_string(),
            detail: err.to_string(),
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            let link_target = fs::read_link(&src_child).map_err(|err| AdoptionError::Io {
                path: src_child.display().to_string(),
                detail: err.to_string(),
            })?;
            materialize_safe_internal_symlink(root_source, &src_child, &link_target, &dst_child, copied_count)?;
        } else if file_type.is_dir() {
            fs::create_dir_all(&dst_child).map_err(|err| AdoptionError::Io {
                path: dst_child.display().to_string(),
                detail: err.to_string(),
            })?;
            copy_dir_tree_deterministic(
                root_source,
                &src_child,
                &dst_child,
                depth.saturating_add(1),
                skip_oci_whiteouts,
                copied_count,
            )?;
        } else if file_type.is_file() {
            *copied_count = copied_count.saturating_add(1);
            if *copied_count > MAX_ENTRY_FILES {
                return Err(AdoptionError::InvalidTreeStructure(format!(
                    "source entry exceeds maximum file limit ({MAX_ENTRY_FILES})"
                )));
            }
            copy_file_writable(&src_child, &dst_child)?;
        } else {
            return Err(AdoptionError::InvalidTreeStructure(format!(
                "unsupported special file at {}",
                src_child.display()
            )));
        }
    }
    Ok(())
}

fn materialize_safe_internal_symlink(
    root_source: &Path,
    src_link: &Path,
    link_target: &Path,
    dst_path: &Path,
    copied_count: &mut usize,
) -> Result<(), AdoptionError> {
    let target_str = link_target.to_string_lossy().into_owned();
    if link_target.is_absolute() || target_str.contains(NIX_STORE_PREFIX) {
        return Err(AdoptionError::UnsafeSymlink {
            path: src_link.display().to_string(),
            target: target_str,
        });
    }
    let canonical_root = fs::canonicalize(root_source).map_err(|err| AdoptionError::Io {
        path: root_source.display().to_string(),
        detail: err.to_string(),
    })?;
    let canonical_target = fs::canonicalize(src_link).map_err(|_| AdoptionError::UnsafeSymlink {
        path: src_link.display().to_string(),
        target: target_str.clone(),
    })?;
    if !canonical_target.starts_with(&canonical_root) || !canonical_target.is_file() {
        return Err(AdoptionError::UnsafeSymlink {
            path: src_link.display().to_string(),
            target: target_str,
        });
    }
    *copied_count = copied_count.saturating_add(1);
    if *copied_count > MAX_ENTRY_FILES {
        return Err(AdoptionError::InvalidTreeStructure(format!(
            "source entry exceeds maximum file limit ({MAX_ENTRY_FILES})"
        )));
    }
    copy_file_writable(&canonical_target, dst_path)
}

fn copy_file_writable(src: &Path, dst: &Path) -> Result<(), AdoptionError> {
    fs::copy(src, dst).map_err(|err| AdoptionError::Io {
        path: dst.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut perms = fs::metadata(dst)
        .map_err(|err| AdoptionError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        })?
        .permissions();
    #[cfg(unix)]
    if perms.readonly() {
        use std::os::unix::fs::PermissionsExt as _;
        perms.set_mode(perms.mode() | 0o200);
        fs::set_permissions(dst, perms).map_err(|err| AdoptionError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        })?;
    }
    #[cfg(not(unix))]
    if perms.readonly() {
        perms.set_readonly(false);
        fs::set_permissions(dst, perms).map_err(|err| AdoptionError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        })?;
    }
    Ok(())
}

fn collect_sorted_regular_files(root: &Path) -> Result<Vec<PathBuf>, AdoptionError> {
    let mut rel_files = Vec::new();
    collect_regular_files_inner(root, root, 0, &mut rel_files)?;
    rel_files.sort();
    Ok(rel_files)
}

fn collect_regular_files_inner(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), AdoptionError> {
    if depth > MAX_WALK_DEPTH {
        return Err(AdoptionError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at {}",
            dir.display()
        )));
    }
    let mut names = Vec::new();
    let entries = fs::read_dir(dir).map_err(|err| AdoptionError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| AdoptionError::Io {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        names.push(entry.file_name());
    }
    names.sort();

    for name in names {
        let child = dir.join(&name);
        let meta = fs::symlink_metadata(&child).map_err(|err| AdoptionError::Io {
            path: child.display().to_string(),
            detail: err.to_string(),
        })?;
        if meta.file_type().is_dir() {
            collect_regular_files_inner(root, &child, depth.saturating_add(1), out)?;
        } else if meta.file_type().is_file() {
            let rel = child
                .strip_prefix(root)
                .map_err(|err| AdoptionError::InvalidTreeStructure(err.to_string()))?
                .to_path_buf();
            out.push(rel);
            if out.len() > MAX_ENTRY_FILES {
                return Err(AdoptionError::InvalidTreeStructure(format!(
                    "entry exceeds maximum file count ({MAX_ENTRY_FILES})"
                )));
            }
        }
    }
    Ok(())
}

fn relocate_staged_elfs(
    stage_dir: &Path,
    staged_files: &[PathBuf],
    source_kind: AdoptSourceKind,
    source_store: Option<&Path>,
    self_package_suffix: &str,
) -> Result<Vec<bool>, AdoptionError> {
    let placeholder_ctx = RunpathPlaceholderContext {
        source_store,
        self_entry_basename: None,
        self_package_suffix: Some(self_package_suffix),
        self_entry_dir: Some(stage_dir),
    };
    let mut relocated_flags = Vec::with_capacity(staged_files.len());
    for rel_path in staged_files {
        let abs_path = stage_dir.join(rel_path);
        if !has_elf_magic(&abs_path)? {
            if source_kind.expects_single_file() {
                return Err(AdoptionError::CorruptElf {
                    path: abs_path.display().to_string(),
                    detail: "single-binary adoption source is not an ELF64 file".to_string(),
                });
            }
            relocated_flags.push(false);
            continue;
        }
        let raw = fs::read(&abs_path).map_err(|err| AdoptionError::Io {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        parse_elf64_arch(&raw).map_err(|err| AdoptionError::CorruptElf {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let depth = compute_origin_up_depth(rel_path);
        let mode = RelocateMode::Origin {
            origin_up_depth: Some(depth),
        };
        let (report, _witness) = relocate_elf64_file_with_context(&abs_path, None, &mode, Some(&placeholder_ctx))
            .map_err(|err| AdoptionError::RelocationFailed {
                path: abs_path.display().to_string(),
                detail: err.to_string(),
            })?;
        relocated_flags.push(report.changed);
    }
    Ok(relocated_flags)
}

fn stamp_and_verify_staged_elfs(
    stage_dir: &Path,
    staged_files: &[PathBuf],
    relocated_flags: &[bool],
    final_entry_prefix: &str,
    request: &AdoptRequest<'_>,
) -> Result<(Vec<AdoptedElfRecord>, usize, usize), AdoptionError> {
    let verifying_key = request.signing_key.verifying_key();
    let mut artifacts = Vec::new();
    let mut elf_executables_stamped: usize = 0;
    let mut non_elf_files: usize = 0;

    for (idx, rel_path) in staged_files.iter().enumerate() {
        let abs_path = stage_dir.join(rel_path);
        if !has_elf_magic(&abs_path)? {
            non_elf_files = non_elf_files.saturating_add(1);
            continue;
        }
        let rel_posix = path_to_posix_string(rel_path)?;
        let bytes = fs::read(&abs_path).map_err(|err| AdoptionError::Io {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let is_executable = is_executable_elf64(&bytes, &rel_posix, request.source_kind)?;
        let final_bytes = if is_executable {
            let final_bin_store_path = format!("{final_entry_prefix}/{rel_posix}");
            let stamp_req = StampProvenanceRequest {
                signing_key: request.signing_key,
                hw_attestation_kind: request.hw_attestation_kind,
                hw_attestation_digest: request.hw_attestation_digest,
                store_path: &final_bin_store_path,
                origin_relocatable: true,
            };
            let (stamped, _stamped_witness) =
                stamp_elf_provenance(&bytes, &stamp_req).map_err(|err| AdoptionError::ProvenanceFailed {
                    path: abs_path.display().to_string(),
                    detail: err.to_string(),
                })?;
            write_file_preserving_perms(&abs_path, &stamped)?;
            verify_elf_provenance(&stamped, &[verifying_key]).map_err(|err| AdoptionError::ProvenanceFailed {
                path: abs_path.display().to_string(),
                detail: err.to_string(),
            })?;
            elf_executables_stamped = elf_executables_stamped.saturating_add(1);
            stamped
        } else {
            bytes
        };

        let reloc_witness = verify_relocatable_elf64(&final_bytes).map_err(|err| AdoptionError::RelocationFailed {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let disk_witness = verify_relocatable_elf64_file(&abs_path).map_err(|err| AdoptionError::RelocationFailed {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        if disk_witness.blake3_hex() != reloc_witness.blake3_hex() {
            return Err(AdoptionError::RelocationFailed {
                path: abs_path.display().to_string(),
                detail: "on-disk ELF64 digest diverged after write".to_string(),
            });
        }

        artifacts.push(AdoptedElfRecord {
            rel_path: rel_posix,
            arch: disk_witness.arch(),
            relocated: relocated_flags.get(idx).copied().unwrap_or(false),
            provenance_stamped: is_executable,
            interp: disk_witness.interp().map(str::to_string),
            runpath: disk_witness.runpath().map(str::to_string),
            final_blake3_hex: disk_witness.blake3_hex().to_string(),
        });
    }

    Ok((artifacts, elf_executables_stamped, non_elf_files))
}

fn publish_staged_entry(
    stage: &mut StageDirGuard,
    final_entry_path: &Path,
    expected_sealed_blake3: &str,
    trusted_signers: &[VerifyingKey],
) -> Result<(), AdoptionError> {
    if final_entry_path.exists() {
        let existing = verify_adopted_store_entry(final_entry_path, trusted_signers).map_err(|_| {
            AdoptionError::DestinationConflict {
                path: final_entry_path.display().to_string(),
            }
        })?;
        if existing.sealed_blake3_hex() != expected_sealed_blake3 {
            return Err(AdoptionError::DestinationConflict {
                path: final_entry_path.display().to_string(),
            });
        }
        return Ok(());
    }
    fs::rename(stage.path(), final_entry_path).map_err(|err| AdoptionError::Io {
        path: final_entry_path.display().to_string(),
        detail: err.to_string(),
    })?;
    stage.mark_committed();
    Ok(())
}

fn compute_origin_up_depth(rel_path: &Path) -> usize {
    let inside_parent = rel_path
        .parent()
        .map(|parent| parent.components().filter(|c| matches!(c, Component::Normal(_))).count())
        .unwrap_or(0);
    inside_parent.saturating_add(1)
}

fn has_elf_magic(path: &Path) -> Result<bool, AdoptionError> {
    let mut file = fs::File::open(path).map_err(|err| AdoptionError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut header = [0u8; crate::elf_relocate::ELF_SNIFF_HEADER_BYTES];
    let bytes_read = file.read(&mut header).map_err(|err| AdoptionError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(crate::elf_relocate::is_elf_relocatable_target_header(&header[..bytes_read]))
}

fn is_executable_elf64(elf_bytes: &[u8], rel_posix: &str, source_kind: AdoptSourceKind) -> Result<bool, AdoptionError> {
    if source_kind.expects_single_file() {
        return Ok(true);
    }
    if elf_bytes.len() < ELF64_MIN_HEADER_BYTES {
        return Err(AdoptionError::CorruptElf {
            path: rel_posix.to_string(),
            detail: "ELF64 image shorter than 64-byte header".to_string(),
        });
    }
    let e_type = read_u16_le(elf_bytes, 16)?;
    if e_type == ET_EXEC {
        return Ok(true);
    }
    if elf64_has_pt_interp(elf_bytes)? {
        return Ok(true);
    }
    let in_exec_dir = rel_posix.starts_with("bin/")
        || rel_posix.starts_with("sbin/")
        || rel_posix.starts_with("libexec/")
        || rel_posix.starts_with("usr/bin/")
        || rel_posix.starts_with("usr/sbin/")
        || rel_posix.starts_with("usr/libexec/");
    let is_shared_lib_name = rel_posix.ends_with(".so") || rel_posix.contains(".so.");
    Ok(in_exec_dir && !is_shared_lib_name)
}

fn elf64_has_pt_interp(elf_bytes: &[u8]) -> Result<bool, AdoptionError> {
    let e_phoff = usize::try_from(read_u64_le(elf_bytes, 32)?).map_err(|_| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "e_phoff overflow".to_string(),
    })?;
    let e_phentsize = usize::from(read_u16_le(elf_bytes, 54)?);
    let e_phnum = usize::from(read_u16_le(elf_bytes, 56)?);
    if e_phnum == 0 {
        return Ok(false);
    }
    if e_phentsize < ELF64_PHDR_BYTES {
        return Err(AdoptionError::CorruptElf {
            path: "<elf64>".to_string(),
            detail: format!("invalid e_phentsize {e_phentsize}"),
        });
    }
    for idx in 0..e_phnum {
        let entry_offset =
            idx.checked_mul(e_phentsize).and_then(|delta| e_phoff.checked_add(delta)).ok_or_else(|| {
                AdoptionError::CorruptElf {
                    path: "<elf64>".to_string(),
                    detail: "program header offset overflow".to_string(),
                }
            })?;
        let p_type = read_u32_le(elf_bytes, entry_offset)?;
        if p_type == PT_INTERP {
            return Ok(true);
        }
    }
    Ok(false)
}

fn compute_tree_blake3(root: &Path, sorted_rel_files: &[PathBuf]) -> Result<String, AdoptionError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(TREE_DIGEST_DOMAIN_V1);
    for rel_path in sorted_rel_files {
        let rel_posix = path_to_posix_string(rel_path)?;
        let abs_path = root.join(rel_path);
        let bytes = fs::read(&abs_path).map_err(|err| AdoptionError::Io {
            path: abs_path.display().to_string(),
            detail: err.to_string(),
        })?;
        hasher.update(rel_posix.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn path_to_posix_string(rel_path: &Path) -> Result<String, AdoptionError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    AdoptionError::InvalidTreeStructure(format!("non-UTF-8 path component in {}", rel_path.display()))
                })?;
                parts.push(text);
            }
            _ => {
                return Err(AdoptionError::InvalidTreeStructure(format!(
                    "non-normalized relative path {}",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(AdoptionError::InvalidTreeStructure("empty relative file path".to_string()));
    }
    Ok(parts.join("/"))
}

fn write_file_preserving_perms(path: &Path, bytes: &[u8]) -> Result<(), AdoptionError> {
    let perms = fs::metadata(path)
        .map_err(|err| AdoptionError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?
        .permissions();
    let parent = path.parent().ok_or_else(|| AdoptionError::Io {
        path: path.display().to_string(),
        detail: "file path has no parent directory".to_string(),
    })?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".adopt-stamp-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&tmp_path, perms)?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AdoptionError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        });
    }
    Ok(())
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, AdoptionError> {
    let end = offset.checked_add(2).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "u16 read offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u16 field".to_string(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u16 slice".to_string(),
    })?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, AdoptionError> {
    let end = offset.checked_add(4).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "u32 read offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u32 field".to_string(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u32 slice".to_string(),
    })?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, AdoptionError> {
    let end = offset.checked_add(8).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "u64 read offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u64 field".to_string(),
    })?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| AdoptionError::CorruptElf {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u64 slice".to_string(),
    })?;
    Ok(u64::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf_provenance::TRAILER_MAGIC;
    use crate::elf_provenance::TRAILER_SIZE_BYTES;

    const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const ET_DYN: u16 = 3;
    const EM_X86_64: u16 = 62;
    const EM_AARCH64: u16 = 183;
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const PT_PHDR: u32 = 6;
    const PF_R: u32 = 4;
    const SHT_STRTAB: u32 = 3;
    const SHT_DYNAMIC: u32 = 6;
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    const DT_STRTAB: u64 = 5;
    const DT_STRSZ: u64 = 10;
    const DT_RUNPATH: u64 = 29;
    const ELF64_SHDR_BYTES: usize = 64;
    const ELF64_DYN_BYTES: usize = 16;

    fn align_up(val: u64, align: u64) -> u64 {
        let rem = val % align;
        if rem == 0 { val } else { val + (align - rem) }
    }

    fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn write_phdr(buf: &mut [u8], off: usize, p_type: u32, p_flags: u32, p_offset: u64, p_size: u64, p_align: u64) {
        write_u32_le(buf, off, p_type);
        write_u32_le(buf, off + 4, p_flags);
        write_u64_le(buf, off + 8, p_offset);
        write_u64_le(buf, off + 16, p_offset);
        write_u64_le(buf, off + 24, p_offset);
        write_u64_le(buf, off + 32, p_size);
        write_u64_le(buf, off + 40, p_size);
        write_u64_le(buf, off + 48, p_align);
    }

    /// Synthesizes a minimal valid little-endian ELF64 image with `PT_PHDR`,
    /// optional `PT_INTERP`, `PT_LOAD`, `PT_DYNAMIC`, and matching sections.
    fn build_synthetic_elf64(e_machine: u16, interp: Option<&str>, runpath: Option<&str>, needed: &[&str]) -> Vec<u8> {
        let mut dynstr: Vec<u8> = vec![0];
        let mut needed_offs = Vec::new();
        for item in needed {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(item.as_bytes());
            dynstr.push(0);
            needed_offs.push(off);
        }
        let runpath_off = runpath.map(|rp| {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });

        let ph_count: u16 = if interp.is_some() { 4 } else { 3 };
        let phoff: u64 = 64;
        let ph_size: u64 = u64::from(ph_count) * ELF64_PHDR_BYTES as u64;
        let mut cursor = align_up(phoff + ph_size, 16);

        let interp_span = interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u64;
            cursor = align_up(start + len, 16);
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up(dynstr_off + dynstr_len, 16);

        let mut dyn_entries = Vec::new();
        for off in needed_offs {
            dyn_entries.push((DT_NEEDED, off));
        }
        if let Some(off) = runpath_off {
            dyn_entries.push((DT_RUNPATH, off));
        }
        dyn_entries.push((DT_STRTAB, dynstr_off));
        dyn_entries.push((DT_STRSZ, dynstr_len));
        dyn_entries.push((DT_NULL, 0));

        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF64_DYN_BYTES) as u64;
        cursor = align_up(dyn_off + dyn_len, 16);

        let load_size = cursor;
        let shoff = align_up(load_size, 8);
        let shnum: u16 = 4;
        let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_BYTES;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, ET_DYN);
        write_u16_le(&mut img, 18, e_machine);
        write_u32_le(&mut img, 20, 1);
        write_u64_le(&mut img, 32, phoff);
        write_u64_le(&mut img, 40, shoff);
        write_u16_le(&mut img, 52, ELF64_MIN_HEADER_BYTES as u16);
        write_u16_le(&mut img, 54, ELF64_PHDR_BYTES as u16);
        write_u16_le(&mut img, 56, ph_count);
        write_u16_le(&mut img, 58, ELF64_SHDR_BYTES as u16);
        write_u16_le(&mut img, 60, shnum);

        let page_align = if e_machine == EM_AARCH64 { 0x1_0000 } else { 0x1000 };
        let mut ph_idx = 0usize;
        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_PHDR, PF_R, phoff, ph_size, 8);
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_INTERP, PF_R, ioff, ilen, 1);
            ph_idx += 1;
        }

        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_LOAD, PF_R, 0, load_size, page_align);
        ph_idx += 1;

        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_DYNAMIC, PF_R, dyn_off, dyn_len, 8);

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF64_DYN_BYTES;
            write_u64_le(&mut img, base, *tag);
            write_u64_le(&mut img, base + 8, *val);
        }

        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF64_SHDR_BYTES;
            write_u32_le(&mut img, s1 + 4, 1);
            write_u64_le(&mut img, s1 + 16, ioff);
            write_u64_le(&mut img, s1 + 24, ioff);
            write_u64_le(&mut img, s1 + 32, ilen);
        }
        let s2 = (shoff as usize) + 2 * ELF64_SHDR_BYTES;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u64_le(&mut img, s2 + 16, dynstr_off);
        write_u64_le(&mut img, s2 + 24, dynstr_off);
        write_u64_le(&mut img, s2 + 32, dynstr_len);

        let s3 = (shoff as usize) + 3 * ELF64_SHDR_BYTES;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u64_le(&mut img, s3 + 16, dyn_off);
        write_u64_le(&mut img, s3 + 24, dyn_off);
        write_u64_le(&mut img, s3 + 32, dyn_len);
        write_u32_le(&mut img, s3 + 40, 2);
        write_u64_le(&mut img, s3 + 56, ELF64_DYN_BYTES as u64);

        img
    }

    fn test_signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn test_hw_digest(tag: &[u8]) -> String {
        blake3::hash(tag).to_hex().to_string()
    }

    #[test]
    fn adopt_single_elf_binary_origin_relocates_and_stamps_provenance_x86_64_and_aarch64() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0x41);
        let hw_digest = test_hw_digest(b"leap7-tpm2-pcr0");

        for (machine, expected_arch, ld_name, pkg_name) in [
            (EM_X86_64, Elf64TargetArch::X86_64, "ld-linux-x86-64.so.2", "ripgrep-x86"),
            (EM_AARCH64, Elf64TargetArch::Aarch64, "ld-linux-aarch64.so.1", "ripgrep-arm"),
        ] {
            let src_bin = temp.path().join(pkg_name);
            let elf = build_synthetic_elf64(
                machine,
                Some(&format!("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/{ld_name}")),
                Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
                &[
                    "libc.so.6",
                    "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-pcre2/lib/libpcre2.so.0",
                ],
            );
            fs::write(&src_bin, &elf).expect("write source ELF64");

            let receipt = adopt_artifact(&AdoptRequest {
                source_kind: AdoptSourceKind::ElfBinary,
                source_path: &src_bin,
                package_name: Some(pkg_name),
                dest_store: &dest_store,
                signing_key: &key,
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: &hw_digest,
            })
            .expect("adopt single ELF binary");

            assert_eq!(receipt.schema(), ADOPTION_RECEIPT_SCHEMA_V1);
            assert_eq!(receipt.source_kind(), AdoptSourceKind::ElfBinary);
            assert_eq!(receipt.package_name(), pkg_name);
            assert_eq!(receipt.elf_files_verified(), 1);
            assert_eq!(receipt.elf_files_relocated(), 1);
            assert_eq!(receipt.elf_executables_stamped(), 1);
            assert_eq!(receipt.non_elf_files(), 0);
            assert_eq!(receipt.nix_store_elf_refs_remaining(), 0);
            assert_eq!(receipt.patchelf_invocations(), 0);
            assert_eq!(receipt.readelf_invocations(), 0);
            assert!(receipt.origin_relocatable());

            let adopted_bin = receipt.store_entry_path().join("bin").join(pkg_name);
            let adopted_bytes = fs::read(&adopted_bin).expect("read adopted bin");
            assert_eq!(
                &adopted_bytes[adopted_bytes.len() - TRAILER_SIZE_BYTES..adopted_bytes.len() - TRAILER_SIZE_BYTES + 12],
                TRAILER_MAGIC
            );

            let reloc_w = verify_relocatable_elf64(&adopted_bytes).expect("verify zero /nix/store");
            assert_eq!(reloc_w.arch(), expected_arch);
            assert_eq!(
                reloc_w.interp(),
                Some(format!("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/{ld_name}").as_str())
            );
            assert_eq!(reloc_w.runpath(), Some("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"));

            let prov_w = verify_elf_provenance(&adopted_bytes, &[key.verifying_key()]).expect("verify provenance");
            assert!(prov_w.note().origin_relocatable);
            assert_eq!(prov_w.note().store_path, adopted_bin.to_string_lossy());

            let json = receipt.to_json_summary().expect("JSON summary");
            assert!(json.contains(ADOPTION_RECEIPT_SCHEMA_V1));
            assert!(json.contains("\"patchelf_invocations\": 0"));
        }
    }

    #[test]
    fn adopt_nix_store_dir_relocates_bins_and_libs_and_stamps_executables() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_dir = temp.path().join("cccc3333cccc3333cccc3333cccc3333-jq-1.8");
        fs::create_dir_all(src_dir.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_dir.join("lib")).expect("mkdir lib");
        fs::create_dir_all(src_dir.join("share/doc")).expect("mkdir share");

        let exe = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/cccc3333cccc3333cccc3333cccc3333-jq-1.8/lib"),
            &["libjq.so.1"],
        );
        let shared_lib =
            build_synthetic_elf64(EM_X86_64, None, Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib"), &[
                "libc.so.6",
            ]);
        fs::write(src_dir.join("bin/jq"), &exe).expect("write jq");
        fs::write(src_dir.join("lib/libjq.so.1"), &shared_lib).expect("write libjq");
        fs::write(src_dir.join("share/doc/README.txt"), b"jq documentation\n").expect("write readme");

        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0x52);
        let hw_digest = test_hw_digest(b"leap7-nix-dir");

        let receipt = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::NixStoreDir,
            source_path: &src_dir,
            package_name: None,
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::AppleM1n1,
            hw_attestation_digest: &hw_digest,
        })
        .expect("adopt NixStoreDir");

        assert_eq!(receipt.package_name(), "jq-1.8");
        assert_eq!(receipt.elf_files_verified(), 2);
        assert_eq!(receipt.elf_files_relocated(), 2);
        assert_eq!(receipt.elf_executables_stamped(), 1);
        assert_eq!(receipt.non_elf_files(), 1);
        assert_eq!(receipt.nix_store_elf_refs_remaining(), 0);

        let jq_bytes = fs::read(receipt.store_entry_path().join("bin/jq")).expect("read jq");
        assert!(verify_elf_provenance(&jq_bytes, &[key.verifying_key()]).is_ok());

        let lib_w = verify_relocatable_elf64_file(&receipt.store_entry_path().join("lib/libjq.so.1"))
            .expect("verify relocated libjq");
        assert_eq!(lib_w.runpath(), Some("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib"));
        assert!(receipt.store_entry_path().join("share/doc/README.txt").is_file());
    }

    #[test]
    fn adopt_oci_layer_dir_skips_whiteouts_and_computes_nested_origin_depth() {
        let temp = tempfile::tempdir().expect("tempdir");
        let oci_layer = temp.path().join("oci-layer");
        fs::create_dir_all(oci_layer.join("usr/bin")).expect("mkdir usr/bin");
        fs::write(oci_layer.join("usr/bin/.wh.deprecated"), b"").expect("write whiteout");

        let exe = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-musl/lib/ld-musl-x86_64.so.1"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-musl/lib"),
            &["libc.so"],
        );
        fs::write(oci_layer.join("usr/bin/server"), &exe).expect("write server");

        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0x63);
        let hw_digest = test_hw_digest(b"leap7-oci");

        let receipt = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::OciLayerDir,
            source_path: &oci_layer,
            package_name: Some("oci-server"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        })
        .expect("adopt OCI layer");

        assert!(!receipt.store_entry_path().join("usr/bin/.wh.deprecated").exists());
        assert_eq!(receipt.elf_files_verified(), 1);
        assert_eq!(receipt.elf_executables_stamped(), 1);
        let server_w = verify_relocatable_elf64_file(&receipt.store_entry_path().join("usr/bin/server"))
            .expect("verify OCI server");
        assert_eq!(
            server_w.interp(),
            Some("$ORIGIN/../../../aaaa1111aaaa1111aaaa1111aaaa1111-musl/lib/ld-musl-x86_64.so.1")
        );
    }

    #[test]
    fn adopt_cargo_target_binary_is_idempotent_and_rejects_conflicting_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cargo_bin = temp.path().join("my-service");
        let elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/dddd4444dddd4444dddd4444dddd4444-glibc/lib/ld-linux-x86-64.so.2"),
            None,
            &["libc.so.6"],
        );
        fs::write(&cargo_bin, &elf).expect("write cargo binary");

        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0x74);
        let hw_digest = test_hw_digest(b"leap7-cargo");

        let req = AdoptRequest {
            source_kind: AdoptSourceKind::CargoTargetBinary,
            source_path: &cargo_bin,
            package_name: Some("my-service"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::SoftwareEphemeral,
            hw_attestation_digest: &hw_digest,
        };

        let first = adopt_artifact(&req).expect("first cargo adoption");
        let second = adopt_artifact(&req).expect("idempotent second cargo adoption");
        assert_eq!(first.store_entry_path(), second.store_entry_path());
        assert_eq!(first.sealed_blake3_hex(), second.sealed_blake3_hex());

        // Tamper with the existing destination entry; re-adoption must fail closed.
        let adopted_bin = first.store_entry_path().join("bin/my-service");
        let mut bytes = fs::read(&adopted_bin).expect("read adopted bin");
        bytes[64] ^= 0xff;
        fs::write(&adopted_bin, &bytes).expect("tamper adopted bin");

        let conflict = adopt_artifact(&req);
        assert!(matches!(conflict, Err(AdoptionError::DestinationConflict { .. })));
    }

    #[test]
    fn reject_nix_store_destination_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_bin = temp.path().join("tool");
        let elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(&src_bin, &elf).expect("write elf");
        let key = test_signing_key(0x85);
        let hw_digest = test_hw_digest(b"leap7-forbid-nix");

        for forbidden_dest in ["/nix/store", "/nix/store/sub", "/nix", "/"] {
            let res = adopt_artifact(&AdoptRequest {
                source_kind: AdoptSourceKind::ElfBinary,
                source_path: &src_bin,
                package_name: Some("tool"),
                dest_store: Path::new(forbidden_dest),
                signing_key: &key,
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: &hw_digest,
            });
            assert!(
                matches!(res, Err(AdoptionError::InvalidDestStore(_))),
                "expected InvalidDestStore for {forbidden_dest:?}, got {res:?}"
            );
        }
    }

    #[test]
    fn reject_invalid_paths_package_names_and_digests_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_bin = temp.path().join("tool");
        let elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(&src_bin, &elf).expect("write elf");
        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0x96);
        let hw_digest = test_hw_digest(b"leap7-invalid");

        // Relative dest_store rejected.
        let rel_dest = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::ElfBinary,
            source_path: &src_bin,
            package_name: Some("tool"),
            dest_store: Path::new("relative/mantle/store"),
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        });
        assert!(matches!(rel_dest, Err(AdoptionError::InvalidDestStore(_))));

        // Path traversal in source_path rejected.
        let trav_src = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::ElfBinary,
            source_path: &temp.path().join("sub/../tool"),
            package_name: Some("tool"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        });
        assert!(matches!(trav_src, Err(AdoptionError::InvalidSourcePath(_))));

        // Unsafe package name rejected.
        for bad_pkg in ["", "../escape", "a/b", ".hidden", "has space"] {
            let res = adopt_artifact(&AdoptRequest {
                source_kind: AdoptSourceKind::ElfBinary,
                source_path: &src_bin,
                package_name: Some(bad_pkg),
                dest_store: &dest_store,
                signing_key: &key,
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: &hw_digest,
            });
            assert!(
                matches!(res, Err(AdoptionError::InvalidPackageName(_))),
                "expected InvalidPackageName for {bad_pkg:?}, got {res:?}"
            );
        }

        // Invalid hardware digest rejected.
        let bad_digest = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::ElfBinary,
            source_path: &src_bin,
            package_name: Some("tool"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: "not-64-hex",
        });
        assert!(matches!(bad_digest, Err(AdoptionError::InvalidHardwareDigest)));
    }

    #[test]
    fn reject_corrupt_elf_and_clean_up_staging_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0xa7);
        let hw_digest = test_hw_digest(b"leap7-corrupt");

        // Case 1: Plain text passed as ElfBinary.
        let not_elf = temp.path().join("script");
        fs::write(&not_elf, b"#!/usr/bin/env nu\nprint hi\n").expect("write text");
        let res1 = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::ElfBinary,
            source_path: &not_elf,
            package_name: Some("script"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        });
        assert!(matches!(res1, Err(AdoptionError::CorruptElf { .. })));

        // Case 2: Truncated ELF inside a directory fails closed and leaves zero staging dirs.
        let bad_dir = temp.path().join("bad-dir");
        fs::create_dir_all(bad_dir.join("bin")).expect("mkdir bad-dir");
        fs::write(bad_dir.join("bin/broken"), b"\x7fELF\x02\x01truncated").expect("write broken elf");
        let res2 = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::NixStoreDir,
            source_path: &bad_dir,
            package_name: Some("broken-pkg"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        });
        assert!(matches!(res2, Err(AdoptionError::CorruptElf { .. })));

        let leftover_entries: Vec<_> =
            fs::read_dir(&dest_store).expect("read dest_store").filter_map(Result::ok).collect();
        assert!(leftover_entries.is_empty(), "staging directory leaked after failed adoption: {leftover_entries:?}");
    }

    #[test]
    fn verify_adopted_store_entry_accepts_intact_and_rejects_tampered_or_untrusted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_bin = temp.path().join("probe");
        let elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/eeee5555eeee5555eeee5555eeee5555-glibc/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/eeee5555eeee5555eeee5555eeee5555-glibc/lib"),
            &["libc.so.6"],
        );
        fs::write(&src_bin, &elf).expect("write probe");

        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0xb8);
        let untrusted_key = test_signing_key(0xc9);
        let hw_digest = test_hw_digest(b"leap7-verify");

        let receipt = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::ElfBinary,
            source_path: &src_bin,
            package_name: Some("probe"),
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        })
        .expect("adopt probe");

        let reverified =
            verify_adopted_store_entry(receipt.store_entry_path(), &[key.verifying_key()]).expect("reverify intact");
        assert_eq!(reverified.sealed_blake3_hex(), receipt.sealed_blake3_hex());
        assert_eq!(reverified.elf_executables_stamped(), 1);

        // Untrusted signer must fail closed.
        let untrusted = verify_adopted_store_entry(receipt.store_entry_path(), &[untrusted_key.verifying_key()]);
        assert!(matches!(untrusted, Err(AdoptionError::ProvenanceFailed { .. })));

        // Single-byte code tamper must fail closed.
        let bin_path = receipt.store_entry_path().join("bin/probe");
        let mut mutated = fs::read(&bin_path).expect("read probe");
        mutated[70] ^= 0x01;
        fs::write(&bin_path, &mut mutated).expect("write mutated");
        let tampered = verify_adopted_store_entry(receipt.store_entry_path(), &[key.verifying_key()]);
        assert!(matches!(tampered, Err(AdoptionError::ProvenanceFailed { .. })));
    }

    #[test]
    fn adopt_origin_rewrites_self_32e_ca_placeholder_and_drops_foreign_placeholder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let src_entry = fake_nix.join("bbbb2222bbbb2222bbbb2222bbbb2222-libidn2-2.3.8");
        fs::create_dir_all(src_entry.join("lib")).expect("mkdir lib");

        let e32 = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
        let runpath =
            format!("/nix/store/{e32}-libidn2-2.3.8/lib:/nix/store/{e32}-foreign-1.0/lib:/nix/store/{glibc}/lib");
        let elf = build_synthetic_elf64(EM_X86_64, None, Some(&runpath), &["libc.so.6"]);
        fs::write(src_entry.join("lib/libidn2.so.0.4.0"), &elf).expect("write libidn2");

        let dest_store = temp.path().join("mantle-store");
        let key = test_signing_key(0xd4);
        let hw_digest = test_hw_digest(b"leap7-ca-placeholder");

        let receipt = adopt_artifact(&AdoptRequest {
            source_kind: AdoptSourceKind::NixStoreDir,
            source_path: &src_entry,
            package_name: None,
            dest_store: &dest_store,
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
        })
        .expect("adopt libidn2 with 32-e CA placeholders must succeed");

        assert_eq!(receipt.nix_store_elf_refs_remaining(), 0);
        let lib_w = verify_relocatable_elf64_file(&receipt.store_entry_path().join("lib/libidn2.so.0.4.0"))
            .expect("adopted libidn2 must verify");
        assert_eq!(lib_w.runpath(), Some(format!("$ORIGIN/../lib:$ORIGIN/../../{glibc}/lib").as_str()));
    }
}
