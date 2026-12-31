//! Pure-Rust immutable store-entry relocator (`mantle store relocate` /
//! `mantle store relocate-closure`).
//!
//! Converts an existing `/nix/store/<32>-<name>` (or un-relocated `/mantle/store/<32>-<name>`)
//! store entry into a brand-new, immutable, content-addressed `<dest-store>/<new-hash>-<name>`
//! entry without ever mutating the source store entry in place:
//!
//! 1. Stages into a private temporary directory under `<dest-store>/.tmp-relocate-...`
//!    (automatically rolled back on any failure without ever touching source permissions).
//! 2. Deterministically walks the source tree in a single pass, retargeting symlinks pointing to
//!    `/nix/store/<x>` -> `<dest-store>/<x>`, preserving safe relative symlinks, and failing closed
//!    on any `..` escape outside the entry root.
//! 3. Inspects each regular file BEFORE materializing:
//!    - ELF64 binaries needing prefix relocation via [`crate::elf_relocate::relocate_elf64_bytes`]
//!      or scheduled for `--stamp-hw-kind` provenance stamping are staged into freshly allocated
//!      inodes (never hardlinked!), verifying zero `/nix/store/` references remain in `PT_INTERP`,
//!      `DT_RUNPATH`, `DT_RPATH`, or `DT_NEEDED`.
//!    - Any clean UTF-8 text file (zero NUL bytes, `<= MAX_TEXT_REWRITE_BYTES`, including `#!`
//!      scripts, systemd units, D-Bus `.service`/`.conf`, `.pc`, `.cmake`, `.desktop`, gschemas,
//!      and Python `_sysconfigdata`) containing `/nix/store/<32-char>-<name>` is staged as freshly
//!      rewritten bytes (never hardlinked!).
//!    - Every untouched file (binary blobs, files with NUL/invalid UTF-8, prose without concrete
//!      store paths, unmodified unstamped ELFs, static assets) is materialized zero-copy via
//!      `FICLONE` reflink -> canonical read-only hardlink fallback -> byte copy, never writing or
//!      `chmod`ing through a hardlink.
//! 4. Computes the deterministic 32-char nixbase32 fixed-output NAR store path via
//!    [`crunch_nar::observe_path`] and [`crunch_store::derive_nix_fixed_nar_store_path`] (or
//!    preserves the source basename when `--preserve-basename` is requested).
//! 5. Fails closed if the destination path already exists (strict immutability — never overwrites
//!    an existing store entry in place!).
//! 6. Optionally stamps every executable ELF64 binary with signed `.note.mantle.provenance` +
//!    `MANTLEPROV01` EOF trailer via [`crate::elf_provenance::stamp_elf_provenance`] bound to the
//!    final destination store path.
//! 7. Enforces read-only permissions (`0555` for directories/executables, `0444` for non-executable
//!    files) bottom-up (skipping already-canonical hardlinked files) and atomically publishes via
//!    Linux `renameat2(RENAME_NOREPLACE)`.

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

use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use crunch_nar::observe_path;
use crunch_store::MAX_INGEST_NAR_BYTES;
use crunch_store::derive_nix_fixed_nar_store_path;
use crunch_store::validate_nix_store_name;
use data_encoding::HEXLOWER;
pub use ed25519_dalek::SigningKey;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Serialize;

pub use crate::elf_provenance::HwAttestationKind;
use crate::elf_provenance::StampProvenanceRequest;
use crate::elf_provenance::parse_elf64_arch;
use crate::elf_provenance::stamp_elf_provenance;
use crate::elf_provenance::verify_elf_provenance;
use crate::elf_relocate::RelocateMode;
use crate::elf_relocate::RunpathPlaceholderContext;
use crate::elf_relocate::relocate_elf64_bytes_with_context;
use crate::elf_relocate::verify_relocatable_elf64;
use crate::elf_relocate::verify_relocatable_elf64_file;
use crate::errors::RunError;
use crate::linux_rename::CowCloneOutcome;
use crate::linux_rename::clone_file_cow;
use crate::linux_rename::rename_path_no_replace;

/// Canonical JSON receipt schema for `mantle store relocate --json`.
pub const STORE_RELOCATE_RECEIPT_SCHEMA_V1: &str = "mantle.store-relocate-receipt.v1";

/// Default destination store root for immutable store-entry relocation.
pub const DEFAULT_DEST_STORE: &str = "/mantle/store";

const NIX_STORE_PREFIX: &str = "/nix/store";
const NIX_STORE_SLASH: &str = "/nix/store/";
const ELF64_MIN_HEADER_BYTES: usize = 64;
const ELF64_PHDR_BYTES: usize = 56;
const ET_EXEC: u16 = 2;
const PT_INTERP: u32 = 3;
const STORE_HASH_CHARS: usize = 32;
const MAX_STORE_PREFIX_BYTES: usize = 512;
const MAX_WALK_DEPTH: usize = 64;
const MAX_ENTRY_NODES: usize = 250_000;
pub(crate) const MAX_TEXT_REWRITE_BYTES: u64 = 16 * 1024 * 1024;
const BINARY_SNIFF_PREFIX_BYTES: usize = 4096;
const MIN_CONCRETE_NIX_STORE_REF_BYTES: u64 = (NIX_STORE_SLASH.len() + STORE_HASH_CHARS + 2) as u64;
const MODE_STAGING_DIR: u32 = 0o700;
const MODE_STAGING_EXEC_FILE: u32 = 0o755;
const MODE_STAGING_PLAIN_FILE: u32 = 0o644;
const MODE_FINAL_DIR: u32 = 0o555;
const MODE_FINAL_EXEC_FILE: u32 = 0o555;
const MODE_FINAL_PLAIN_FILE: u32 = 0o444;

static RELOCATE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Optional provenance stamping configuration for [`relocate_store_entry_immutable`].
pub struct RelocateProvenanceOptions<'a> {
    /// Hardware root-of-trust attestation kind (`tpm2`, `apple_m1n1`, `software_ephemeral`).
    pub hw_attestation_kind: HwAttestationKind,
    /// Optional explicit 64-char lowercase hex BLAKE3 hardware attestation digest.
    /// Defaults to `blake3(final_dest_path)` when `None`.
    pub hw_attestation_digest: Option<&'a str>,
    /// Ed25519 signing key used to sign `.note.mantle.provenance` + `MANTLEPROV01` trailer.
    pub signing_key: &'a SigningKey,
}

/// Request parameters for [`relocate_store_entry_immutable`].
pub struct RelocateStoreEntryRequest<'a> {
    /// Existing source store path (`<store>/<32>-<name>`, e.g. `/nix/store/<32>-<name>`).
    pub source_path: &'a Path,
    /// Destination store prefix (default `/mantle/store`; never `/nix/store`).
    pub dest_store: &'a Path,
    /// Preserve source `<32>-<name>` basename ONLY when the destination does not yet exist.
    /// When `false` (default), derives a deterministic new 32-char nixbase32 hash from the
    /// relocated NAR content.
    pub preserve_basename: bool,
    /// Optional provenance stamping configuration for executable ELF64 binaries.
    pub provenance: Option<RelocateProvenanceOptions<'a>>,
}

/// Structured JSON receipt emitted by [`relocate_store_entry_immutable`] and
/// `mantle store relocate --json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RelocateStoreEntryReceipt {
    pub schema: String,
    pub source_path: PathBuf,
    pub dest_store: PathBuf,
    pub dest_path: PathBuf,
    pub package_name: String,
    pub preserved_basename: bool,
    pub nar_size: u64,
    pub nar_sha256: String,
    pub nar_blake3: String,
    pub elf_files_processed: usize,
    pub elf_files_relocated: usize,
    pub elf_executables_stamped: usize,
    pub scripts_rewritten: usize,
    pub systemd_units_rewritten: usize,
    pub text_files_rewritten: usize,
    pub symlinks_retargeted: usize,
    pub symlinks_preserved: usize,
    pub non_elf_files_copied: usize,
    pub reflinked_files: u64,
    pub hardlinked_files: u64,
    pub copied_files: u64,
    pub cow_bytes_saved: u64,
    pub read_only_enforced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopted: Option<crunch_store::AdoptPathEntry>,
}

/// Fail-closed error returned by [`relocate_store_entry_immutable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreRelocateError {
    /// Destination store prefix is invalid or targets `/nix/store`.
    InvalidDestStore(String),
    /// Source store path is missing, contains traversal, or is a root symlink/special file.
    InvalidSourcePath(String),
    /// Source basename is not a valid `<32>-<name>` store entry name.
    InvalidStoreEntryName(String),
    /// Hardware attestation kind or digest or signing key is invalid.
    InvalidProvenanceInput(String),
    /// Symlink escapes the store entry root via `..` or contains invalid traversal.
    UnsafeSymlink { path: String, target: String },
    /// Directory nesting or node count exceeded bounded safety limits.
    InvalidTreeStructure(String),
    /// Destination store entry already exists (strict immutability refuses overwrite).
    DestinationExists { path: PathBuf },
    /// Pure-Rust ELF64 prefix relocation or post-relocation verification failed.
    ElfRelocationFailed { path: String, detail: String },
    /// Pure-Rust `MANTLEPROV01` provenance stamping or verification failed.
    ProvenanceFailed { path: String, detail: String },
    /// Canonical NAR observation or store path derivation failed.
    NarHashFailed(String),
    /// Filesystem I/O failure.
    Io { path: String, detail: String },
}

impl fmt::Display for StoreRelocateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDestStore(msg) => write!(f, "invalid dest_store: {msg}"),
            Self::InvalidSourcePath(msg) => write!(f, "invalid source store path: {msg}"),
            Self::InvalidStoreEntryName(msg) => write!(f, "invalid store entry basename: {msg}"),
            Self::InvalidProvenanceInput(msg) => write!(f, "invalid provenance configuration: {msg}"),
            Self::UnsafeSymlink { path, target } => {
                write!(f, "unsafe symlink rejected at {path} -> {target}")
            }
            Self::InvalidTreeStructure(msg) => write!(f, "invalid store entry tree: {msg}"),
            Self::DestinationExists { path } => write!(
                f,
                "refusing to overwrite existing store entry '{}' (strict immutability: in-place mutation is forbidden)",
                path.display()
            ),
            Self::ElfRelocationFailed { path, detail } => {
                write!(f, "ELF64 prefix relocation failed for {path}: {detail}")
            }
            Self::ProvenanceFailed { path, detail } => {
                write!(f, "ELF64 provenance stamping failed for {path}: {detail}")
            }
            Self::NarHashFailed(msg) => write!(f, "canonical NAR hashing failed: {msg}"),
            Self::Io { path, detail } => write!(f, "filesystem error at {path}: {detail}"),
        }
    }
}

impl std::error::Error for StoreRelocateError {}

impl From<StoreRelocateError> for RunError {
    fn from(err: StoreRelocateError) -> Self {
        Self::Build(err.to_string())
    }
}

/// Parses a CLI `--stamp-hw-kind` string into [`HwAttestationKind`].
pub fn parse_hw_attestation_kind(raw: &str) -> Result<HwAttestationKind, StoreRelocateError> {
    match raw {
        "tpm2" => Ok(HwAttestationKind::Tpm2),
        "apple_m1n1" => Ok(HwAttestationKind::AppleM1n1),
        "software_ephemeral" => Ok(HwAttestationKind::SoftwareEphemeral),
        other => Err(StoreRelocateError::InvalidProvenanceInput(format!(
            "unsupported --stamp-hw-kind '{other}' (expected tpm2, apple_m1n1, or software_ephemeral)"
        ))),
    }
}

/// Loads a 32-byte raw or 64-hex Ed25519 signing key file, or derives a deterministic
/// ephemeral signing key from `store_entry_hint` when `signing_key_file` is `None`.
pub fn load_or_derive_signing_key(
    signing_key_file: Option<&Path>,
    store_entry_hint: &str,
) -> Result<SigningKey, StoreRelocateError> {
    let Some(key_path) = signing_key_file else {
        let seed = *blake3::hash(format!("mantle-ephemeral-provenance-key:{store_entry_hint}").as_bytes()).as_bytes();
        return Ok(SigningKey::from_bytes(&seed));
    };
    let raw = fs::read(key_path).map_err(|err| StoreRelocateError::Io {
        path: key_path.display().to_string(),
        detail: err.to_string(),
    })?;
    if raw.len() == 32 {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&raw);
        return Ok(SigningKey::from_bytes(&arr));
    }
    let trimmed = std::str::from_utf8(&raw)
        .map_err(|err| StoreRelocateError::InvalidProvenanceInput(format!("signing key UTF-8 error: {err}")))?
        .trim();
    if trimmed.len() != 64 {
        return Err(StoreRelocateError::InvalidProvenanceInput(
            "signing key file must be 32 raw bytes or 64 hex chars".to_string(),
        ));
    }
    let decoded = HEXLOWER
        .decode(trimmed.to_ascii_lowercase().as_bytes())
        .map_err(|err| StoreRelocateError::InvalidProvenanceInput(format!("signing key hex decode failed: {err}")))?;
    let arr: [u8; 32] = decoded.try_into().map_err(|_| {
        StoreRelocateError::InvalidProvenanceInput("signing key hex did not decode to 32 bytes".to_string())
    })?;
    Ok(SigningKey::from_bytes(&arr))
}

/// Immutably relocates an existing store entry (`source_path`) into a brand-new
/// read-only (`0555`/`0444`) entry under `dest_store`, never modifying `source_path`.
pub fn relocate_store_entry_immutable(
    request: &RelocateStoreEntryRequest<'_>,
) -> Result<RelocateStoreEntryReceipt, StoreRelocateError> {
    let normalized_dest = validate_dest_store(request.dest_store)?;
    let cleaned_source = strip_trailing_slashes(request.source_path);
    let source_meta = validate_source_path(&cleaned_source)?;
    let (source_basename, package_name) = parse_source_store_basename(&cleaned_source)?;

    if let Some(prov) = request.provenance.as_ref()
        && let Some(digest) = prov.hw_attestation_digest
    {
        validate_hex64(digest)?;
    }

    let dest_store_path = PathBuf::from(&normalized_dest);
    fs::create_dir_all(&dest_store_path).map_err(|err| StoreRelocateError::Io {
        path: normalized_dest.clone(),
        detail: err.to_string(),
    })?;

    if request.preserve_basename {
        let precheck_dest = dest_store_path.join(&source_basename);
        ensure_destination_absent(&precheck_dest)?;
    }

    let mut stage = StageDirGuard::create(&dest_store_path)?;

    if source_meta.is_dir() {
        relocate_directory_entry(
            &cleaned_source,
            &source_basename,
            &package_name,
            &normalized_dest,
            &dest_store_path,
            &mut stage,
            request,
        )
    } else if source_meta.file_type().is_symlink() {
        relocate_symlink_entry(
            &cleaned_source,
            &source_basename,
            &package_name,
            &normalized_dest,
            &dest_store_path,
            &mut stage,
            request,
        )
    } else {
        relocate_single_file_entry(
            &cleaned_source,
            &source_basename,
            &package_name,
            &normalized_dest,
            &dest_store_path,
            &mut stage,
            request,
        )
    }
}

fn relocate_directory_entry(
    cleaned_source: &Path,
    source_basename: &str,
    package_name: &str,
    normalized_dest: &str,
    dest_store_path: &Path,
    stage: &mut StageDirGuard,
    request: &RelocateStoreEntryRequest<'_>,
) -> Result<RelocateStoreEntryReceipt, StoreRelocateError> {
    let prefix_mode = RelocateMode::Prefix {
        dest_store: normalized_dest.to_string(),
    };
    let replacement_prefix = format!("{normalized_dest}/");
    let placeholder_ctx = RunpathPlaceholderContext {
        source_store: cleaned_source.parent(),
        self_entry_basename: request.preserve_basename.then_some(source_basename),
        self_package_suffix: Some(package_name),
        self_entry_dir: Some(cleaned_source),
    };
    let stage_ctx = StageFileContext {
        source_entry_path: cleaned_source,
        normalized_dest,
        prefix_mode: &prefix_mode,
        placeholder_ctx,
        replacement_prefix: &replacement_prefix,
        stamping_enabled: request.provenance.is_some(),
    };
    let mut stats = StageStats::default();
    stage_dir_tree_with_cow(cleaned_source, stage.path(), Path::new(""), 0, &stage_ctx, &mut stats)?;

    let initial_nar = observe_nar_sha256_and_blake3(stage.path())?;
    let final_entry_name = resolve_final_entry_name(
        request.preserve_basename,
        source_basename,
        package_name,
        &initial_nar.sha256,
        normalized_dest,
    )?;
    let final_dest_path = dest_store_path.join(&final_entry_name);
    ensure_destination_absent(&final_dest_path)?;

    let final_entry_prefix = format!("{normalized_dest}/{final_entry_name}");
    let elf_executables_stamped = if let Some(prov) = request.provenance.as_ref() {
        stamp_pending_staged_executables(&stats.pending_stamp_targets, &final_entry_prefix, prov)?
    } else {
        0
    };

    let final_nar = if elf_executables_stamped > 0 {
        observe_nar_sha256_and_blake3(stage.path())?
    } else {
        initial_nar
    };

    enforce_read_only_tree_bottom_up(stage.path())?;
    publish_no_replace(stage.path(), &final_dest_path)?;
    stage.mark_committed();
    fsync_directory(dest_store_path)?;

    assert!(final_dest_path.is_dir(), "published relocated store entry must exist");
    Ok(RelocateStoreEntryReceipt {
        schema: STORE_RELOCATE_RECEIPT_SCHEMA_V1.to_string(),
        source_path: cleaned_source.to_path_buf(),
        dest_store: dest_store_path.to_path_buf(),
        dest_path: final_dest_path,
        package_name: package_name.to_string(),
        preserved_basename: request.preserve_basename,
        nar_size: final_nar.nar_size,
        nar_sha256: NixHash::Sha256(final_nar.sha256).to_sri_string(),
        nar_blake3: HEXLOWER.encode(&final_nar.blake3),
        elf_files_processed: stats.elf_files_processed,
        elf_files_relocated: stats.elf_files_relocated,
        elf_executables_stamped,
        scripts_rewritten: stats.scripts_rewritten,
        systemd_units_rewritten: stats.systemd_units_rewritten,
        text_files_rewritten: stats.text_files_rewritten,
        symlinks_retargeted: stats.symlinks_retargeted,
        symlinks_preserved: stats.symlinks_preserved,
        non_elf_files_copied: stats.non_elf_files_copied,
        reflinked_files: stats.reflinked_files,
        hardlinked_files: stats.hardlinked_files,
        copied_files: stats.copied_files,
        cow_bytes_saved: stats.cow_bytes_saved,
        read_only_enforced: true,
        adopted: None,
    })
}

fn relocate_single_file_entry(
    cleaned_source: &Path,
    source_basename: &str,
    package_name: &str,
    normalized_dest: &str,
    dest_store_path: &Path,
    stage: &mut StageDirGuard,
    request: &RelocateStoreEntryRequest<'_>,
) -> Result<RelocateStoreEntryReceipt, StoreRelocateError> {
    let staged_file = stage.path().join("entry");
    let src_meta = fs::symlink_metadata(cleaned_source).map_err(|err| StoreRelocateError::Io {
        path: cleaned_source.display().to_string(),
        detail: err.to_string(),
    })?;
    let is_exec = is_metadata_executable(&src_meta);
    let prefix_mode = RelocateMode::Prefix {
        dest_store: normalized_dest.to_string(),
    };
    let replacement_prefix = format!("{normalized_dest}/");
    let placeholder_ctx = RunpathPlaceholderContext {
        source_store: cleaned_source.parent(),
        self_entry_basename: request.preserve_basename.then_some(source_basename),
        self_package_suffix: Some(package_name),
        self_entry_dir: None,
    };
    let stage_ctx = StageFileContext {
        source_entry_path: cleaned_source,
        normalized_dest,
        prefix_mode: &prefix_mode,
        placeholder_ctx,
        replacement_prefix: &replacement_prefix,
        stamping_enabled: request.provenance.is_some(),
    };
    let mut stats = StageStats::default();
    stage_regular_file_with_cow(cleaned_source, &staged_file, None, &src_meta, &stage_ctx, &mut stats)?;

    let initial_nar = observe_nar_sha256_and_blake3(&staged_file)?;
    let final_entry_name = resolve_final_entry_name(
        request.preserve_basename,
        source_basename,
        package_name,
        &initial_nar.sha256,
        normalized_dest,
    )?;
    let final_dest_path = dest_store_path.join(&final_entry_name);
    ensure_destination_absent(&final_dest_path)?;

    let elf_executables_stamped = if let Some(prov) = request.provenance.as_ref()
        && !stats.pending_stamp_targets.is_empty()
    {
        let final_abs = format!("{normalized_dest}/{final_entry_name}");
        stamp_single_elf_in_place(&staged_file, &final_abs, prov)?;
        1
    } else {
        0
    };

    let final_nar = if elf_executables_stamped > 0 {
        observe_nar_sha256_and_blake3(&staged_file)?
    } else {
        initial_nar
    };

    let final_mode = if is_exec {
        MODE_FINAL_EXEC_FILE
    } else {
        MODE_FINAL_PLAIN_FILE
    };
    // Only chmod when mode differs (never chmod a hardlinked canonical read-only file).
    ensure_file_mode_if_different(&staged_file, final_mode)?;
    publish_no_replace(&staged_file, &final_dest_path)?;
    // Leave StageDirGuard uncommitted so Drop removes the now-empty `.tmp-relocate-*` wrapper dir.
    fsync_directory(dest_store_path)?;

    assert!(final_dest_path.is_file(), "published relocated single-file store entry must exist");
    Ok(RelocateStoreEntryReceipt {
        schema: STORE_RELOCATE_RECEIPT_SCHEMA_V1.to_string(),
        source_path: cleaned_source.to_path_buf(),
        dest_store: dest_store_path.to_path_buf(),
        dest_path: final_dest_path,
        package_name: package_name.to_string(),
        preserved_basename: request.preserve_basename,
        nar_size: final_nar.nar_size,
        nar_sha256: NixHash::Sha256(final_nar.sha256).to_sri_string(),
        nar_blake3: HEXLOWER.encode(&final_nar.blake3),
        elf_files_processed: stats.elf_files_processed,
        elf_files_relocated: stats.elf_files_relocated,
        elf_executables_stamped,
        scripts_rewritten: stats.scripts_rewritten,
        systemd_units_rewritten: 0,
        text_files_rewritten: stats.text_files_rewritten,
        symlinks_retargeted: 0,
        symlinks_preserved: 0,
        non_elf_files_copied: stats.non_elf_files_copied,
        reflinked_files: stats.reflinked_files,
        hardlinked_files: stats.hardlinked_files,
        copied_files: stats.copied_files,
        cow_bytes_saved: stats.cow_bytes_saved,
        read_only_enforced: true,
        adopted: None,
    })
}

fn relocate_symlink_entry(
    cleaned_source: &Path,
    source_basename: &str,
    package_name: &str,
    normalized_dest: &str,
    dest_store_path: &Path,
    stage: &mut StageDirGuard,
    request: &RelocateStoreEntryRequest<'_>,
) -> Result<RelocateStoreEntryReceipt, StoreRelocateError> {
    let raw_target = fs::read_link(cleaned_source).map_err(|err| StoreRelocateError::Io {
        path: cleaned_source.display().to_string(),
        detail: err.to_string(),
    })?;
    let source_store_str = cleaned_source
        .parent()
        .and_then(|p| p.to_str())
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty() && *s != "/");
    let raw_target_str = raw_target.to_str().ok_or_else(|| {
        StoreRelocateError::InvalidSourcePath(format!(
            "top-level symlink store entry '{}' has non-UTF-8 target",
            cleaned_source.display()
        ))
    })?;
    let canonical_target = validate_canonical_sibling_store_target(raw_target_str, normalized_dest, source_store_str)
        .ok_or_else(|| StoreRelocateError::UnsafeSymlink {
        path: source_basename.to_string(),
        target: raw_target_str.to_string(),
    })?;
    let was_retargeted = canonical_target != raw_target_str;

    let staged_link = stage.path().join("entry");
    create_symlink(Path::new(&canonical_target), &staged_link)?;

    let final_nar = observe_nar_sha256_and_blake3(&staged_link)?;
    let final_entry_name = resolve_final_entry_name(
        request.preserve_basename,
        source_basename,
        package_name,
        &final_nar.sha256,
        normalized_dest,
    )?;
    let final_dest_path = dest_store_path.join(&final_entry_name);
    ensure_destination_absent(&final_dest_path)?;
    publish_no_replace(&staged_link, &final_dest_path)?;
    fsync_directory(dest_store_path)?;

    Ok(RelocateStoreEntryReceipt {
        schema: STORE_RELOCATE_RECEIPT_SCHEMA_V1.to_string(),
        source_path: cleaned_source.to_path_buf(),
        dest_store: dest_store_path.to_path_buf(),
        dest_path: final_dest_path,
        package_name: package_name.to_string(),
        preserved_basename: request.preserve_basename,
        nar_size: final_nar.nar_size,
        nar_sha256: NixHash::Sha256(final_nar.sha256).to_sri_string(),
        nar_blake3: HEXLOWER.encode(&final_nar.blake3),
        elf_files_processed: 0,
        elf_files_relocated: 0,
        elf_executables_stamped: 0,
        scripts_rewritten: 0,
        systemd_units_rewritten: 0,
        text_files_rewritten: 0,
        symlinks_retargeted: usize::from(was_retargeted),
        symlinks_preserved: usize::from(!was_retargeted),
        non_elf_files_copied: 0,
        reflinked_files: 0,
        hardlinked_files: 0,
        copied_files: 0,
        cow_bytes_saved: 0,
        read_only_enforced: true,
        adopted: None,
    })
}

// ---------------------------------------------------------------------------
// Staging guard, validation, copying, symlink retargeting, text rewriting
// ---------------------------------------------------------------------------

pub(crate) struct StageDirGuard {
    path: PathBuf,
    committed: bool,
}

impl StageDirGuard {
    fn create(dest_store: &Path) -> Result<Self, StoreRelocateError> {
        let seq = RELOCATE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let stage_path = dest_store.join(format!(".tmp-relocate-{pid}-{seq}"));
        create_private_dir(&stage_path)?;
        Ok(Self::from_existing(stage_path))
    }

    pub(crate) fn from_existing(path: PathBuf) -> Self {
        Self { path, committed: false }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn mark_committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if !self.committed && fs::symlink_metadata(&self.path).is_ok() {
            make_tree_writable_best_effort(&self.path, 0);
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct StageFileContext<'a> {
    source_entry_path: &'a Path,
    normalized_dest: &'a str,
    prefix_mode: &'a RelocateMode,
    placeholder_ctx: RunpathPlaceholderContext<'a>,
    replacement_prefix: &'a str,
    stamping_enabled: bool,
}

#[derive(Default)]
struct StageStats {
    node_count: usize,
    elf_files_processed: usize,
    elf_files_relocated: usize,
    scripts_rewritten: usize,
    systemd_units_rewritten: usize,
    text_files_rewritten: usize,
    symlinks_retargeted: usize,
    symlinks_preserved: usize,
    non_elf_files_copied: usize,
    reflinked_files: u64,
    hardlinked_files: u64,
    copied_files: u64,
    cow_bytes_saved: u64,
    pending_stamp_targets: Vec<(String, PathBuf)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileHeaderKind {
    Elf,
    Shebang,
    Other,
}

struct ObservedNarDigests {
    nar_size: u64,
    sha256: [u8; 32],
    blake3: [u8; 32],
}

fn validate_dest_store(dest_store: &Path) -> Result<String, StoreRelocateError> {
    let raw = dest_store.to_str().ok_or_else(|| {
        StoreRelocateError::InvalidDestStore("destination store path must be valid UTF-8".to_string())
    })?;
    if raw.len() < 2 || raw.len() > MAX_STORE_PREFIX_BYTES {
        return Err(StoreRelocateError::InvalidDestStore(format!(
            "destination store path length out of bounds: {raw:?}"
        )));
    }
    if !raw.starts_with('/') {
        return Err(StoreRelocateError::InvalidDestStore(format!(
            "destination store must be an absolute path: {raw:?}"
        )));
    }
    if raw.contains("//") || raw.contains("..") {
        return Err(StoreRelocateError::InvalidDestStore(format!(
            "destination store must not contain '//' or '..': {raw:?}"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'@' | b'+'))
    {
        return Err(StoreRelocateError::InvalidDestStore(format!(
            "destination store contains unsafe characters: {raw:?}"
        )));
    }
    for comp in dest_store.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err(StoreRelocateError::InvalidDestStore(format!(
                "destination store must not contain '.' or '..': {raw:?}"
            )));
        }
    }
    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Err(StoreRelocateError::InvalidDestStore("destination store cannot be '/'".to_string()));
    }
    if normalized == NIX_STORE_PREFIX || normalized.starts_with(NIX_STORE_SLASH) || normalized == "/nix" {
        return Err(StoreRelocateError::InvalidDestStore(format!(
            "destination store must not target /nix/store (got {raw:?})"
        )));
    }
    assert!(normalized.starts_with('/'));
    assert!(!normalized.ends_with('/'));
    Ok(normalized.to_string())
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        path.to_path_buf()
    } else {
        PathBuf::from(trimmed)
    }
}

fn validate_source_path(source_path: &Path) -> Result<fs::Metadata, StoreRelocateError> {
    if source_path.as_os_str().is_empty() {
        return Err(StoreRelocateError::InvalidSourcePath("source path must not be empty".to_string()));
    }
    for comp in source_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(StoreRelocateError::InvalidSourcePath(format!(
                "source path must not contain '..' traversal: {}",
                source_path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(source_path).map_err(|err| {
        StoreRelocateError::InvalidSourcePath(format!("cannot stat '{}': {err}", source_path.display()))
    })?;
    if meta.file_type().is_symlink() {
        if !is_valid_store_to_store_symlink(source_path) {
            return Err(StoreRelocateError::InvalidSourcePath(format!(
                "source path '{}' must not be a raw symlink; pass the concrete store entry path",
                source_path.display()
            )));
        }
    } else if !meta.is_dir() && !meta.is_file() {
        return Err(StoreRelocateError::InvalidSourcePath(format!(
            "source path '{}' must be a directory or regular file",
            source_path.display()
        )));
    }
    Ok(meta)
}

fn parse_source_store_basename(source_path: &Path) -> Result<(String, String), StoreRelocateError> {
    let basename = source_path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
        StoreRelocateError::InvalidStoreEntryName(format!(
            "source path '{}' has no valid UTF-8 basename",
            source_path.display()
        ))
    })?;
    let Some((hash_part, name_part)) = basename.split_once('-') else {
        return Err(StoreRelocateError::InvalidStoreEntryName(format!(
            "source store basename '{basename}' must match <32-char-hash>-<name>"
        )));
    };
    if hash_part.len() != STORE_HASH_CHARS || !hash_part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(StoreRelocateError::InvalidStoreEntryName(format!(
            "source store basename '{basename}' must start with a 32-char lowercase alphanumeric store hash"
        )));
    }
    validate_nix_store_name(name_part).map_err(|err| StoreRelocateError::InvalidStoreEntryName(err.to_string()))?;
    assert_eq!(hash_part.len(), STORE_HASH_CHARS);
    assert!(!name_part.is_empty());
    Ok((basename.to_string(), name_part.to_string()))
}

fn validate_hex64(value: &str) -> Result<(), StoreRelocateError> {
    if value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(StoreRelocateError::InvalidProvenanceInput(
            "hw_attestation_digest must be 64 lowercase hexadecimal characters".to_string(),
        ))
    }
}

fn ensure_destination_absent(dest_path: &Path) -> Result<(), StoreRelocateError> {
    match fs::symlink_metadata(dest_path) {
        Ok(_) => Err(StoreRelocateError::DestinationExists {
            path: dest_path.to_path_buf(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreRelocateError::Io {
            path: dest_path.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

fn resolve_final_entry_name(
    preserve_basename: bool,
    source_basename: &str,
    package_name: &str,
    nar_sha256: &[u8; 32],
    normalized_dest: &str,
) -> Result<String, StoreRelocateError> {
    if preserve_basename {
        return Ok(source_basename.to_string());
    }
    let derived = derive_nix_fixed_nar_store_path(package_name, nar_sha256, normalized_dest)
        .map_err(|err| StoreRelocateError::NarHashFailed(err.to_string()))?;
    let entry_name = derived.to_string();
    assert!(entry_name.len() > STORE_HASH_CHARS + 1);
    Ok(entry_name)
}

fn stage_dir_tree_with_cow(
    src_dir: &Path,
    dst_dir: &Path,
    rel_dir: &Path,
    depth: usize,
    ctx: &StageFileContext<'_>,
    stats: &mut StageStats,
) -> Result<(), StoreRelocateError> {
    if depth > MAX_WALK_DEPTH {
        return Err(StoreRelocateError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at {}",
            src_dir.display()
        )));
    }
    let mut names = Vec::new();
    let entries = fs::read_dir(src_dir).map_err(|err| StoreRelocateError::Io {
        path: src_dir.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| StoreRelocateError::Io {
            path: src_dir.display().to_string(),
            detail: err.to_string(),
        })?;
        names.push(entry.file_name());
    }
    names.sort();

    for name in names {
        stats.node_count = stats.node_count.saturating_add(1);
        if stats.node_count > MAX_ENTRY_NODES {
            return Err(StoreRelocateError::InvalidTreeStructure(format!(
                "store entry exceeded maximum node limit ({MAX_ENTRY_NODES})"
            )));
        }
        let src_child = src_dir.join(&name);
        let dst_child = dst_dir.join(&name);
        let rel_child = rel_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child).map_err(|err| StoreRelocateError::Io {
            path: src_child.display().to_string(),
            detail: err.to_string(),
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            let raw_target = fs::read_link(&src_child).map_err(|err| StoreRelocateError::Io {
                path: src_child.display().to_string(),
                detail: err.to_string(),
            })?;
            let (final_target, was_retargeted) =
                resolve_safe_store_symlink(ctx.source_entry_path, &rel_child, &raw_target, ctx.normalized_dest)?;
            create_symlink(&final_target, &dst_child)?;
            if was_retargeted {
                stats.symlinks_retargeted = stats.symlinks_retargeted.saturating_add(1);
            } else {
                stats.symlinks_preserved = stats.symlinks_preserved.saturating_add(1);
            }
        } else if file_type.is_dir() {
            fs::create_dir(&dst_child).map_err(|err| StoreRelocateError::Io {
                path: dst_child.display().to_string(),
                detail: err.to_string(),
            })?;
            set_path_mode(&dst_child, MODE_STAGING_EXEC_FILE)?;
            stage_dir_tree_with_cow(&src_child, &dst_child, &rel_child, depth.saturating_add(1), ctx, stats)?;
        } else if file_type.is_file() {
            let rel_posix = path_to_posix_string(&rel_child)?;
            stage_regular_file_with_cow(&src_child, &dst_child, Some(&rel_posix), &meta, ctx, stats)?;
        } else {
            return Err(StoreRelocateError::InvalidTreeStructure(format!(
                "unsupported special file at '{}'",
                src_child.display()
            )));
        }
    }
    Ok(())
}

/// Inspects a regular source file BEFORE materialization:
/// - Files needing ELF64 prefix relocation, provenance stamping, or `#!` / systemd unit rewriting
///   are staged into freshly allocated inodes (never hardlinked!).
/// - Every untouched file (including unmodified unstamped ELFs, headers, locales, data blobs,
///   static assets) is zero-copy cloned via [`clone_file_cow`] (`Reflinked` -> `Hardlinked` ->
///   `Copied`), never mutating or `chmod`ing through a hardlink to source.
fn stage_regular_file_with_cow(
    src: &Path,
    dst: &Path,
    rel_posix: Option<&str>,
    src_meta: &fs::Metadata,
    ctx: &StageFileContext<'_>,
    stats: &mut StageStats,
) -> Result<(), StoreRelocateError> {
    let file_size = src_meta.len();
    let is_exec = is_metadata_executable(src_meta);
    let final_mode = if is_exec {
        MODE_FINAL_EXEC_FILE
    } else {
        MODE_FINAL_PLAIN_FILE
    };
    let writable_mode = if is_exec {
        MODE_STAGING_EXEC_FILE
    } else {
        MODE_STAGING_PLAIN_FILE
    };

    match sniff_file_header(src)? {
        FileHeaderKind::Elf => {
            if is_clean_passthrough_elf(src, rel_posix)? {
                stats.non_elf_files_copied = stats.non_elf_files_copied.saturating_add(1);
                stage_untouched_file_cow(src, dst, file_size, final_mode, stats)?;
                return Ok(());
            }
            stats.elf_files_processed = stats.elf_files_processed.saturating_add(1);
            let src_bytes = fs::read(src).map_err(|err| StoreRelocateError::Io {
                path: src.display().to_string(),
                detail: err.to_string(),
            })?;
            let (relocated_bytes, report, _witness) =
                relocate_elf64_bytes_with_context(&src_bytes, src, ctx.prefix_mode, Some(&ctx.placeholder_ctx))
                    .map_err(|err| StoreRelocateError::ElfRelocationFailed {
                        path: src.display().to_string(),
                        detail: err.to_string(),
                    })?;

            let will_be_stamped = if !ctx.stamping_enabled {
                false
            } else if let Some(rel) = rel_posix {
                is_executable_elf64(&relocated_bytes, rel)?
            } else {
                true
            };

            if report.changed {
                stats.elf_files_relocated = stats.elf_files_relocated.saturating_add(1);
                let stage_mode = if will_be_stamped { writable_mode } else { final_mode };
                write_new_file_with_mode(dst, &relocated_bytes, stage_mode)?;
                let _disk_witness =
                    verify_relocatable_elf64_file(dst).map_err(|err| StoreRelocateError::ElfRelocationFailed {
                        path: dst.display().to_string(),
                        detail: err.to_string(),
                    })?;
                stats.copied_files = stats.copied_files.saturating_add(1);
                if will_be_stamped {
                    stats.pending_stamp_targets.push((rel_posix.unwrap_or_default().to_string(), dst.to_path_buf()));
                }
            } else if will_be_stamped {
                // Unmodified ELF that WILL be provenance-stamped: NEVER hardlink to source!
                write_new_file_with_mode(dst, &src_bytes, writable_mode)?;
                stats.copied_files = stats.copied_files.saturating_add(1);
                stats.pending_stamp_targets.push((rel_posix.unwrap_or_default().to_string(), dst.to_path_buf()));
            } else {
                stage_untouched_file_cow(src, dst, file_size, final_mode, stats)?;
            }
        }
        header_kind => {
            stats.non_elf_files_copied = stats.non_elf_files_copied.saturating_add(1);
            if let Some(rewritten) = prepare_utf8_text_rewrite(src, file_size, ctx.replacement_prefix)? {
                write_new_file_with_mode(dst, rewritten.as_bytes(), final_mode)?;
                if rel_posix.is_some_and(is_systemd_unit_rel_path) {
                    stats.systemd_units_rewritten = stats.systemd_units_rewritten.saturating_add(1);
                } else if header_kind == FileHeaderKind::Shebang {
                    stats.scripts_rewritten = stats.scripts_rewritten.saturating_add(1);
                } else {
                    stats.text_files_rewritten = stats.text_files_rewritten.saturating_add(1);
                }
                stats.copied_files = stats.copied_files.saturating_add(1);
            } else {
                stage_untouched_file_cow(src, dst, file_size, final_mode, stats)?;
            }
        }
    }

    Ok(())
}

fn stage_untouched_file_cow(
    src: &Path,
    dst: &Path,
    file_size: u64,
    final_mode: u32,
    stats: &mut StageStats,
) -> Result<(), StoreRelocateError> {
    let outcome = clone_file_cow(src, dst).map_err(|err| StoreRelocateError::Io {
        path: dst.display().to_string(),
        detail: err.to_string(),
    })?;
    match outcome {
        CowCloneOutcome::Reflinked => {
            stats.reflinked_files = stats.reflinked_files.saturating_add(1);
            stats.cow_bytes_saved = stats.cow_bytes_saved.saturating_add(file_size);
            ensure_file_mode_if_different(dst, final_mode)?;
        }
        CowCloneOutcome::Hardlinked => {
            // SAFETY INVARIANT: `clone_file_cow` only returns `Hardlinked` when `src` already
            // carries canonical read-only mode (`0444` or `0555`). Never `chmod` or write through
            // a hardlink to source.
            stats.hardlinked_files = stats.hardlinked_files.saturating_add(1);
            stats.cow_bytes_saved = stats.cow_bytes_saved.saturating_add(file_size);
        }
        CowCloneOutcome::Copied => {
            stats.copied_files = stats.copied_files.saturating_add(1);
            ensure_file_mode_if_different(dst, final_mode)?;
        }
    }
    Ok(())
}

const READONLY_ETC_PREFIX: &str = "/etc/";
const FORBIDDEN_SYMLINK_ESCAPE_PREFIXES: &[&str] = &[
    "/nix/store",
    "/mantle/store",
    "/tmp",
    "/root",
    "/home",
    "/var",
    "/proc",
    "/dev",
];

fn has_empty_nul_or_control_bytes(path: &Path) -> bool {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let lossy = path.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = lossy.as_bytes();
    bytes.is_empty() || bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
}

/// Validates and (when required) retargets a symlink inside `source_entry_path` without ever
/// dereferencing or following it on disk.
///
/// Admits ONLY:
/// 1. Safe relative symlinks contained strictly within the store entry (preserved verbatim).
/// 2. Valid absolute store symlinks under `/nix/store`, `/mantle/store`, `<source_store>`, or
///    `<dest_store>` with zero `..` traversal (retargeting `/nix/store/...` and
///    `<source_store>/...` to `<normalized_dest>/...`).
/// 3. Symlinks (absolute or escaping relative) whose lexically normalized target lands strictly
///    inside the read-only system-config prefix `/etc/` (`/etc/<clean-subpath>`), materialized as
///    the canonical absolute symlink `/etc/<clean-subpath>`.
///
/// All other escaping or malformed symlinks fail closed with [`StoreRelocateError::UnsafeSymlink`].
pub(crate) fn resolve_safe_store_symlink(
    source_entry_path: &Path,
    rel_link_path: &Path,
    raw_target: &Path,
    normalized_dest: &str,
) -> Result<(PathBuf, bool), StoreRelocateError> {
    let target_display = raw_target.to_string_lossy().into_owned();
    let reject = || StoreRelocateError::UnsafeSymlink {
        path: rel_link_path.display().to_string(),
        target: target_display.clone(),
    };
    if has_empty_nul_or_control_bytes(raw_target) {
        return Err(reject());
    }

    let source_store_str = source_entry_path
        .parent()
        .and_then(|p| p.to_str())
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty() && *s != "/" && *s != "/etc");

    if raw_target.is_absolute() {
        let Some(target_utf8) = raw_target.to_str() else {
            return Err(reject());
        };
        if target_utf8.contains('\\')
            || raw_target.components().any(|comp| matches!(comp, Component::ParentDir))
            || target_utf8[1..].split('/').any(|seg| seg == "..")
        {
            return Err(reject());
        }
        if let Some(rest) = target_utf8.strip_prefix(NIX_STORE_SLASH) {
            if !rest.is_empty() {
                return Ok((PathBuf::from(format!("{normalized_dest}/{rest}")), true));
            }
            return Err(reject());
        }
        if target_utf8 == NIX_STORE_PREFIX {
            return Ok((PathBuf::from(normalized_dest), true));
        }
        if target_utf8 == normalized_dest
            || target_utf8
                .strip_prefix(normalized_dest)
                .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
        {
            return Ok((raw_target.to_path_buf(), false));
        }
        if target_utf8 == "/mantle/store"
            || target_utf8.strip_prefix("/mantle/store/").is_some_and(|rest| !rest.is_empty())
        {
            return Ok((raw_target.to_path_buf(), false));
        }
        if let Some(src_store) = source_store_str
            && let Some(rest) = target_utf8.strip_prefix(src_store).and_then(|s| s.strip_prefix('/'))
            && !rest.is_empty()
        {
            if src_store != normalized_dest {
                return Ok((PathBuf::from(format!("{normalized_dest}/{rest}")), true));
            }
            return Ok((raw_target.to_path_buf(), false));
        }
        if target_utf8 == "/dev/null" {
            // Standard systemd unit mask target (e.g. zfs-user `etc/systemd/system/zfs-import.service ->
            // /dev/null`). Strictly exact `/dev/null` only; every other `/dev/*` path remains
            // forbidden.
            return Ok((PathBuf::from("/dev/null"), false));
        }
        if matches!(
            target_utf8,
            "/usr/bin" | "/usr/sbin" | "/usr/lib" | "/usr/lib32" | "/usr/lib64" | "/usr/libexec" | "/proc/mounts"
        ) {
            // Standard Nixpkgs `buildFHSEnv` usr-merge and `etc/mtab -> /proc/mounts` rootfs
            // symlinks. Strictly limited to those 7 canonical Linux FHS targets.
            return Ok((PathBuf::from(target_utf8), false));
        }
        if let Some(canonical_etc) =
            validate_canonical_readonly_etc_target(target_utf8, normalized_dest, source_store_str)
        {
            return Ok((PathBuf::from(canonical_etc), false));
        }
        return Err(reject());
    }

    let rel_parent_depth = rel_link_path
        .parent()
        .map(|parent| parent.components().filter(|c| matches!(c, Component::Normal(_))).count())
        .unwrap_or(0);
    if validate_relative_symlink_no_escape(rel_parent_depth, raw_target) {
        return Ok((raw_target.to_path_buf(), false));
    }

    // Relative symlink escapes the store entry: admit ONLY if lexical normalization lands
    // cleanly inside either:
    //   1. A valid sibling store entry `<store>/<32-char-hash>-<pkg>[/<clean-subpath>]` (e.g.
    //      `lib/libdevmapper.so -> ../../3pdar6fk...-lvm2-2.03.41-lib/lib/libdevmapper.so.1.02` or
    //      `bin/ld.so -> ../../pqyiidz5...-glibc-2.44-57/lib/ld-linux-x86-64.so.2`), materialized as
    //      canonical `<normalized_dest>/<entry>[/<clean-subpath>]`; OR
    //   2. Strict `/etc/<clean-subpath>`, materialized as canonical absolute `/etc/...`.
    let Some(target_utf8) = raw_target.to_str() else {
        return Err(reject());
    };
    if target_utf8.contains('\\') {
        return Err(reject());
    }
    if let Some(canonical_store) = resolve_escaping_relative_to_canonical_store_entry(
        source_entry_path,
        rel_link_path,
        target_utf8,
        normalized_dest,
        source_store_str,
    ) {
        return Ok((PathBuf::from(canonical_store), true));
    }
    if let Some(canonical_etc) = resolve_escaping_relative_to_canonical_etc(
        source_entry_path,
        rel_link_path,
        target_utf8,
        normalized_dest,
        source_store_str,
    ) {
        return Ok((PathBuf::from(canonical_etc), true));
    }
    Err(reject())
}

fn resolve_escaping_relative_to_canonical_store_entry(
    source_entry_path: &Path,
    rel_link_path: &Path,
    rel_target: &str,
    normalized_dest: &str,
    source_store_str: Option<&str>,
) -> Option<String> {
    let mut rel_parent_components: Vec<&str> = Vec::new();
    if let Some(parent) = rel_link_path.parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => rel_parent_components.push(seg.to_str()?),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
    }

    if source_entry_path.is_absolute() {
        let mut actual_base: Vec<&str> = Vec::new();
        let mut valid_base = true;
        for comp in source_entry_path.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    if let Some(s) = seg.to_str() {
                        actual_base.push(s);
                    } else {
                        valid_base = false;
                        break;
                    }
                }
                Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                    valid_base = false;
                    break;
                }
            }
        }
        if valid_base {
            actual_base.extend_from_slice(&rel_parent_components);
            if let Some(norm) = lexically_normalize_relative_escape(&actual_base, rel_target)
                && let Some(canonical) =
                    validate_canonical_sibling_store_target(&norm, normalized_dest, source_store_str)
            {
                return Some(canonical);
            }
        }
    }

    if !matches!(source_store_str, Some("/nix/store" | "/mantle/store"))
        && let Some(entry_basename) = source_entry_path.file_name().and_then(|n| n.to_str())
    {
        let mut canonical_nix_base: Vec<&str> = vec!["nix", "store", entry_basename];
        canonical_nix_base.extend_from_slice(&rel_parent_components);
        if let Some(norm) = lexically_normalize_relative_escape(&canonical_nix_base, rel_target)
            && let Some(canonical) = validate_canonical_sibling_store_target(&norm, normalized_dest, source_store_str)
        {
            return Some(canonical);
        }
    }

    None
}

fn validate_canonical_sibling_store_target(
    candidate: &str,
    normalized_dest: &str,
    source_store: Option<&str>,
) -> Option<String> {
    if candidate.is_empty() || candidate.contains('\\') || candidate.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let prefixes = [
        Some(NIX_STORE_PREFIX),
        Some("/mantle/store"),
        source_store,
        Some(normalized_dest),
    ];
    for prefix in prefixes.into_iter().flatten() {
        let Some(rest) = candidate.strip_prefix(prefix).and_then(|s| s.strip_prefix('/')) else {
            continue;
        };
        if rest.is_empty() {
            return None;
        }
        let mut parts = rest.split('/');
        let entry_name = parts.next()?;
        parse_source_store_basename(Path::new(entry_name)).ok()?;
        let sub_parts: Vec<&str> = parts.collect();
        if !sub_parts.iter().all(|seg| !seg.is_empty() && *seg != "." && *seg != "..") {
            return None;
        }
        return if sub_parts.is_empty() {
            Some(format!("{normalized_dest}/{entry_name}"))
        } else {
            Some(format!("{normalized_dest}/{entry_name}/{}", sub_parts.join("/")))
        };
    }
    None
}

fn resolve_escaping_relative_to_canonical_etc(
    source_entry_path: &Path,
    rel_link_path: &Path,
    rel_target: &str,
    normalized_dest: &str,
    source_store_str: Option<&str>,
) -> Option<String> {
    let mut rel_parent_components: Vec<&str> = Vec::new();
    if let Some(parent) = rel_link_path.parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => rel_parent_components.push(seg.to_str()?),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
    }

    // 1. Lexically normalize `<source_store>/<entry>/<rel_parent>/<target>`.
    if source_entry_path.is_absolute() {
        let mut actual_base: Vec<&str> = Vec::new();
        let mut valid_base = true;
        for comp in source_entry_path.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    if let Some(s) = seg.to_str() {
                        actual_base.push(s);
                    } else {
                        valid_base = false;
                        break;
                    }
                }
                Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                    valid_base = false;
                    break;
                }
            }
        }
        if valid_base {
            actual_base.extend_from_slice(&rel_parent_components);
            if let Some(norm) = lexically_normalize_relative_escape(&actual_base, rel_target)
                && let Some(canonical_etc) =
                    validate_canonical_readonly_etc_target(&norm, normalized_dest, source_store_str)
            {
                return Some(canonical_etc);
            }
        }
    }

    // 2. When graduating from a staged/chroot mirror store (not `/nix/store` or `/mantle/store`),
    // Nixpkgs packages still encode relative depth for canonical `/nix/store/<entry>/<rel_parent>`.
    if !matches!(source_store_str, Some("/nix/store" | "/mantle/store"))
        && let Some(entry_basename) = source_entry_path.file_name().and_then(|n| n.to_str())
    {
        let mut canonical_nix_base: Vec<&str> = vec!["nix", "store", entry_basename];
        canonical_nix_base.extend_from_slice(&rel_parent_components);
        if let Some(norm) = lexically_normalize_relative_escape(&canonical_nix_base, rel_target)
            && let Some(canonical_etc) =
                validate_canonical_readonly_etc_target(&norm, normalized_dest, source_store_str)
        {
            return Some(canonical_etc);
        }
    }

    None
}

fn lexically_normalize_relative_escape(base_components: &[&str], rel_target: &str) -> Option<String> {
    let mut stack: Vec<&str> = base_components.to_vec();
    let mut seen_normal = false;
    for seg in rel_target.split('/') {
        match seg {
            "" | "." => return None,
            ".." => {
                if seen_normal {
                    return None;
                }
                // Reject excessive `..` traversal above `/`.
                stack.pop()?;
            }
            other => {
                seen_normal = true;
                stack.push(other);
            }
        }
    }
    if stack.is_empty() {
        return None;
    }
    let mut out = String::new();
    for seg in stack {
        out.push('/');
        out.push_str(seg);
    }
    Some(out)
}

fn validate_canonical_readonly_etc_target(
    candidate: &str,
    normalized_dest: &str,
    source_store: Option<&str>,
) -> Option<String> {
    if candidate.is_empty() || candidate.contains('\\') || candidate.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    for forbidden in FORBIDDEN_SYMLINK_ESCAPE_PREFIXES {
        if candidate == *forbidden || candidate.strip_prefix(forbidden).is_some_and(|rest| rest.starts_with('/')) {
            return None;
        }
    }
    if candidate == normalized_dest || candidate.strip_prefix(normalized_dest).is_some_and(|rest| rest.starts_with('/'))
    {
        return None;
    }
    if let Some(src_store) = source_store
        && (candidate == src_store || candidate.strip_prefix(src_store).is_some_and(|rest| rest.starts_with('/')))
    {
        return None;
    }
    let rest = candidate.strip_prefix(READONLY_ETC_PREFIX)?;
    if rest.is_empty() {
        return None;
    }
    if !rest.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..") {
        return None;
    }
    Some(format!("{READONLY_ETC_PREFIX}{rest}"))
}

fn validate_relative_symlink_no_escape(rel_parent_depth: usize, target: &Path) -> bool {
    let Ok(mut depth) = isize::try_from(rel_parent_depth) else {
        return false;
    };
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => {
                let Some(next) = depth.checked_add(1) else {
                    return false;
                };
                depth = next;
            }
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

pub(crate) fn is_non_host_firmware_elf_path(rel_posix: &str) -> bool {
    rel_posix.starts_with("lib/firmware/")
}

/// Returns `Ok(true)` when `path` is a hardware firmware ELF under `lib/firmware/` or a
/// genuine foreign-architecture prebuilt ELF (e.g. `EM_ARM`, `EM_RISCV`, `EM_LOONGARCH`
/// inside multi-arch npm/wheel packages) that contains zero `/nix/store/` references and can
/// therefore be preserved verbatim without host relocation.
///
/// Fails closed with [`StoreRelocateError::ElfRelocationFailed`] if any `/nix/store/` byte
/// sequence is present in the blob.
pub(crate) fn is_clean_passthrough_elf(path: &Path, rel_posix: Option<&str>) -> Result<bool, StoreRelocateError> {
    let is_firmware = rel_posix.is_some_and(is_non_host_firmware_elf_path);
    let is_foreign = if is_firmware {
        false
    } else {
        let mut file = fs::File::open(path).map_err(|err| StoreRelocateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        let mut header = [0u8; crate::elf_relocate::ELF_ARCH_SNIFF_BYTES];
        let n = file.read(&mut header).map_err(|err| StoreRelocateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        crate::elf_relocate::is_foreign_arch_elf_header(&header[..n])
    };
    if !is_firmware && !is_foreign {
        return Ok(false);
    }
    if file_contains_nix_store_bytes(path)? {
        let kind = if is_firmware {
            "firmware ELF blob under lib/firmware/"
        } else {
            "foreign-architecture ELF binary"
        };
        return Err(StoreRelocateError::ElfRelocationFailed {
            path: path.display().to_string(),
            detail: format!("{kind} unexpectedly contains /nix/store/ reference"),
        });
    }
    Ok(true)
}

pub(crate) fn file_contains_nix_store_bytes(path: &Path) -> Result<bool, StoreRelocateError> {
    const NEEDLE: &[u8] = b"/nix/store/";
    const CHUNK_BYTES: usize = 64 * 1024;
    let mut file = fs::File::open(path).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut buf = vec![0u8; CHUNK_BYTES + NEEDLE.len()];
    let mut carry: usize = 0;
    loop {
        let read_n = file.read(&mut buf[carry..carry + CHUNK_BYTES]).map_err(|err| StoreRelocateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        if read_n == 0 {
            return Ok(false);
        }
        let total = carry + read_n;
        if buf[..total].windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            return Ok(true);
        }
        let overlap = (NEEDLE.len() - 1).min(total);
        buf.copy_within(total - overlap..total, 0);
        carry = overlap;
    }
}

/// Returns `true` when `path` is a top-level symlink NAR store entry whose target is a valid
/// canonical sibling store path (e.g. `gcc-wrapper-16.2.0-man -> /nix/store/...-gcc-16.2.0-man`).
pub(crate) fn is_valid_store_to_store_symlink(path: &Path) -> bool {
    let source_store_str = path
        .parent()
        .and_then(|p| p.to_str())
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty() && *s != "/");
    fs::read_link(path)
        .ok()
        .and_then(|t| t.to_str().map(str::to_string))
        .is_some_and(|t| validate_canonical_sibling_store_target(&t, NIX_STORE_PREFIX, source_store_str).is_some())
}

/// Returns `true` for systemd unit/drop-in files (`lib/systemd/`, `example/systemd/`,
/// `etc/systemd/`, `share/systemd/`) and D-Bus activation `.service` files (`share/dbus-1/`)
/// whose `/nix/store/` references must be rewritten during store relocation and scanned during
/// transitive closure discovery.
pub(crate) fn is_systemd_unit_rel_path(rel_posix: &str) -> bool {
    let ext = Path::new(rel_posix).extension().and_then(|e| e.to_str());
    if rel_posix.starts_with("lib/systemd/")
        || rel_posix.starts_with("example/systemd/")
        || rel_posix.starts_with("etc/systemd/")
        || rel_posix.starts_with("share/systemd/")
    {
        return matches!(
            ext,
            Some(
                "service" | "socket" | "timer" | "target" | "path" | "mount" | "automount" | "swap" | "slice" | "conf"
            )
        );
    }
    if rel_posix.starts_with("share/dbus-1/") {
        return matches!(ext, Some("service" | "conf"));
    }
    false
}

/// Returns `true` when `after_slash` begins with `<32-char-lowercase-alnum>-<valid-nix-name-char>`,
/// matching concrete Nix store references (`/nix/store/<32-char>-<name>`) while leaving prose
/// mentions of bare `/nix/store/` untouched.
pub(crate) fn starts_with_concrete_store_entry(after_slash: &str) -> bool {
    let bytes = after_slash.as_bytes();
    if bytes.len() <= STORE_HASH_CHARS + 1 {
        return false;
    }
    if !bytes[..STORE_HASH_CHARS].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return false;
    }
    if bytes[STORE_HASH_CHARS] != b'-' {
        return false;
    }
    let first_name_byte = bytes[STORE_HASH_CHARS + 1];
    first_name_byte.is_ascii_alphanumeric() || matches!(first_name_byte, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

/// Returns `true` when `text` contains at least one concrete `/nix/store/<32-char>-<name>` path.
pub(crate) fn contains_concrete_nix_store_ref(text: &str) -> bool {
    let mut cursor = text;
    while let Some(pos) = cursor.find(NIX_STORE_SLASH) {
        let after_idx = pos.saturating_add(NIX_STORE_SLASH.len());
        let Some(after) = cursor.get(after_idx..) else {
            break;
        };
        if starts_with_concrete_store_entry(after) {
            return true;
        }
        cursor = after;
    }
    false
}

/// Rewrites every concrete `/nix/store/<32-char>-<name>` prefix in `text` to
/// `<replacement_prefix><32-char>-<name>`. Returns `None` without allocating if no concrete
/// store path is present.
fn rewrite_concrete_nix_store_refs(text: &str, replacement_prefix: &str) -> Option<String> {
    let mut out: Option<String> = None;
    let mut copy_from: usize = 0;
    let mut search_from: usize = 0;

    while let Some(rel_pos) = text[search_from..].find(NIX_STORE_SLASH) {
        let match_start = search_from + rel_pos;
        let after_slash = match_start + NIX_STORE_SLASH.len();
        if starts_with_concrete_store_entry(&text[after_slash..]) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 64));
            buf.push_str(&text[copy_from..match_start]);
            buf.push_str(replacement_prefix);
            copy_from = after_slash;
        }
        search_from = after_slash;
    }

    if let Some(mut buf) = out {
        buf.push_str(&text[copy_from..]);
        Some(buf)
    } else {
        None
    }
}

/// Reads a bounded clean UTF-8 text file (`<= max_bytes`, zero NUL bytes, valid UTF-8).
/// Sniffs the first 4 KiB prefix first so binary files fail fast without multi-MiB allocations.
pub(crate) fn read_clean_utf8_text_file(
    src: &Path,
    file_size: u64,
    max_bytes: u64,
) -> Result<Option<String>, StoreRelocateError> {
    if file_size == 0 || file_size > max_bytes {
        return Ok(None);
    }
    let mut file = fs::File::open(src).map_err(|err| StoreRelocateError::Io {
        path: src.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut prefix = [0u8; BINARY_SNIFF_PREFIX_BYTES];
    let prefix_n = file.read(&mut prefix).map_err(|err| StoreRelocateError::Io {
        path: src.display().to_string(),
        detail: err.to_string(),
    })?;
    if prefix_n == 0 {
        return Ok(None);
    }
    let head = &prefix[..prefix_n];
    if head.contains(&0u8) {
        return Ok(None);
    }
    if let Err(err) = std::str::from_utf8(head)
        && err.error_len().is_some()
    {
        return Ok(None);
    }

    let capacity = usize::try_from(file_size).unwrap_or(prefix_n).min(max_bytes as usize);
    let mut bytes = Vec::with_capacity(capacity.max(prefix_n));
    bytes.extend_from_slice(head);

    let remaining_cap = max_bytes.saturating_sub(prefix_n as u64).saturating_add(1);
    file.take(remaining_cap).read_to_end(&mut bytes).map_err(|err| StoreRelocateError::Io {
        path: src.display().to_string(),
        detail: err.to_string(),
    })?;
    if bytes.len() as u64 > max_bytes || bytes.contains(&0u8) {
        return Ok(None);
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Some(text)),
        Err(_) => Ok(None),
    }
}

/// Inspects a regular non-ELF source file BEFORE copying and returns rewritten UTF-8 text ONLY if
/// the file is clean UTF-8 text (zero NUL bytes, `<= MAX_TEXT_REWRITE_BYTES`) containing at least
/// one concrete `/nix/store/<32-char>-<name>` store path. Returns `Ok(None)` when the file needs
/// zero modification (binary, NUL, invalid UTF-8, oversized, or absent store paths) so the caller
/// can zero-copy clone it.
fn prepare_utf8_text_rewrite(
    src: &Path,
    file_size: u64,
    replacement_prefix: &str,
) -> Result<Option<String>, StoreRelocateError> {
    if file_size < MIN_CONCRETE_NIX_STORE_REF_BYTES || file_size > MAX_TEXT_REWRITE_BYTES {
        return Ok(None);
    }
    let Some(text) = read_clean_utf8_text_file(src, file_size, MAX_TEXT_REWRITE_BYTES)? else {
        return Ok(None);
    };
    Ok(rewrite_concrete_nix_store_refs(&text, replacement_prefix))
}

fn observe_nar_sha256_and_blake3(path: &Path) -> Result<ObservedNarDigests, StoreRelocateError> {
    let sha256_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| StoreRelocateError::NarHashFailed(err.to_string()))?;
    let blake3_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Blake3, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| StoreRelocateError::NarHashFailed(err.to_string()))?;
    let NixHash::Sha256(sha256) = sha256_obs.digest else {
        return Err(StoreRelocateError::NarHashFailed("expected SHA-256 NAR digest".to_string()));
    };
    let NixHash::Blake3(blake3) = blake3_obs.digest else {
        return Err(StoreRelocateError::NarHashFailed("expected BLAKE3 NAR digest".to_string()));
    };
    assert_eq!(sha256_obs.nar_size, blake3_obs.nar_size);
    Ok(ObservedNarDigests {
        nar_size: sha256_obs.nar_size,
        sha256,
        blake3,
    })
}

fn stamp_pending_staged_executables(
    pending_targets: &[(String, PathBuf)],
    final_entry_prefix: &str,
    prov: &RelocateProvenanceOptions<'_>,
) -> Result<usize, StoreRelocateError> {
    let mut stamped_count = 0usize;
    for (rel_posix, abs_path) in pending_targets {
        let final_bin_store_path = format!("{final_entry_prefix}/{rel_posix}");
        stamp_single_elf_in_place(abs_path, &final_bin_store_path, prov)?;
        stamped_count = stamped_count.saturating_add(1);
    }
    Ok(stamped_count)
}

fn stamp_single_elf_in_place(
    elf_path: &Path,
    final_store_path: &str,
    prov: &RelocateProvenanceOptions<'_>,
) -> Result<(), StoreRelocateError> {
    let bytes = fs::read(elf_path).map_err(|err| StoreRelocateError::Io {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;
    parse_elf64_arch(&bytes).map_err(|err| StoreRelocateError::ProvenanceFailed {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;
    let default_digest;
    let hw_digest = match prov.hw_attestation_digest {
        Some(explicit) => explicit,
        None => {
            default_digest = blake3::hash(final_store_path.as_bytes()).to_hex().to_string();
            &default_digest
        }
    };
    let req = StampProvenanceRequest {
        signing_key: prov.signing_key,
        hw_attestation_kind: prov.hw_attestation_kind,
        hw_attestation_digest: hw_digest,
        store_path: final_store_path,
        origin_relocatable: false,
    };
    let (stamped, _witness) =
        stamp_elf_provenance(&bytes, &req).map_err(|err| StoreRelocateError::ProvenanceFailed {
            path: elf_path.display().to_string(),
            detail: err.to_string(),
        })?;
    write_file_preserving_perms(elf_path, &stamped)?;

    let verifying_key = prov.signing_key.verifying_key();
    verify_elf_provenance(&stamped, &[verifying_key]).map_err(|err| StoreRelocateError::ProvenanceFailed {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;
    verify_relocatable_elf64(&stamped).map_err(|err| StoreRelocateError::ElfRelocationFailed {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;
    let _disk_witness =
        verify_relocatable_elf64_file(elf_path).map_err(|err| StoreRelocateError::ElfRelocationFailed {
            path: elf_path.display().to_string(),
            detail: err.to_string(),
        })?;
    Ok(())
}

fn is_executable_elf64(elf_bytes: &[u8], rel_posix: &str) -> Result<bool, StoreRelocateError> {
    // MANTLEPROV01 provenance trailers and BPF LSM origin attestation apply to ELF64 executables;
    // ELF32 compat binaries (e.g. 32-bit multilib Mesa) are relocated without ELF64 stamping.
    if elf_bytes.get(4).copied() != Some(2) {
        return Ok(false);
    }
    if elf_bytes.len() < ELF64_MIN_HEADER_BYTES {
        return Err(StoreRelocateError::ProvenanceFailed {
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

fn elf64_has_pt_interp(elf_bytes: &[u8]) -> Result<bool, StoreRelocateError> {
    let e_phoff = usize::try_from(read_u64_le(elf_bytes, 32)?).map_err(|_| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "e_phoff overflow".to_string(),
    })?;
    let e_phentsize = usize::from(read_u16_le(elf_bytes, 54)?);
    let e_phnum = usize::from(read_u16_le(elf_bytes, 56)?);
    if e_phnum == 0 {
        return Ok(false);
    }
    if e_phentsize < ELF64_PHDR_BYTES {
        return Err(StoreRelocateError::ProvenanceFailed {
            path: "<elf64>".to_string(),
            detail: format!("invalid e_phentsize {e_phentsize}"),
        });
    }
    for idx in 0..e_phnum {
        let entry_offset =
            idx.checked_mul(e_phentsize).and_then(|delta| e_phoff.checked_add(delta)).ok_or_else(|| {
                StoreRelocateError::ProvenanceFailed {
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

fn enforce_read_only_tree_bottom_up(root: &Path) -> Result<(), StoreRelocateError> {
    enforce_read_only_inner(root, 0)
}

fn enforce_read_only_inner(dir: &Path, depth: usize) -> Result<(), StoreRelocateError> {
    if depth > MAX_WALK_DEPTH {
        return Err(StoreRelocateError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) during read-only lock at {}",
            dir.display()
        )));
    }
    let mut children = Vec::new();
    let entries = fs::read_dir(dir).map_err(|err| StoreRelocateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| StoreRelocateError::Io {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        children.push(entry.path());
    }
    children.sort();

    for child in children {
        let meta = fs::symlink_metadata(&child).map_err(|err| StoreRelocateError::Io {
            path: child.display().to_string(),
            detail: err.to_string(),
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            enforce_read_only_inner(&child, depth.saturating_add(1))?;
        } else if ft.is_file() {
            let mode = if is_metadata_executable(&meta) {
                MODE_FINAL_EXEC_FILE
            } else {
                MODE_FINAL_PLAIN_FILE
            };
            // Never chmod already-canonical read-only files (critical for hardlinked files!).
            if file_mode_bits(&meta) != mode {
                set_path_mode(&child, mode)?;
            }
        }
    }

    set_path_mode(dir, MODE_FINAL_DIR)?;
    Ok(())
}

fn make_tree_writable_best_effort(path: &Path, depth: usize) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    // Only unlock directories (never regular files!) so rolling back a staging directory
    // containing hardlinked canonical read-only files never mutates source permissions.
    if meta.file_type().is_dir() {
        let _ = set_path_mode(path, MODE_STAGING_DIR);
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable_best_effort(&entry.path(), depth.saturating_add(1));
            }
        }
    }
}

fn publish_no_replace(staged_path: &Path, final_dest_path: &Path) -> Result<(), StoreRelocateError> {
    match rename_path_no_replace(staged_path, final_dest_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(StoreRelocateError::DestinationExists {
            path: final_dest_path.to_path_buf(),
        }),
        Err(err) => Err(StoreRelocateError::Io {
            path: final_dest_path.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

fn fsync_directory(dir: &Path) -> Result<(), StoreRelocateError> {
    let handle = fs::File::open(dir).map_err(|err| StoreRelocateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    handle.sync_all().map_err(|err| StoreRelocateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(())
}

fn write_new_file_with_mode(dst: &Path, bytes: &[u8], mode: u32) -> Result<(), StoreRelocateError> {
    let mut file =
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)
            .map_err(|err| StoreRelocateError::Io {
                path: dst.display().to_string(),
                detail: err.to_string(),
            })?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(dst);
        return Err(StoreRelocateError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        });
    }
    drop(file);
    set_path_mode(dst, mode)?;
    Ok(())
}

fn ensure_file_mode_if_different(path: &Path, target_mode: u32) -> Result<(), StoreRelocateError> {
    let meta = fs::symlink_metadata(path).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    if file_mode_bits(&meta) != target_mode {
        set_path_mode(path, target_mode)?;
    }
    Ok(())
}

fn write_file_preserving_perms(path: &Path, bytes: &[u8]) -> Result<(), StoreRelocateError> {
    let perms = fs::metadata(path)
        .map_err(|err| StoreRelocateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?
        .permissions();
    let parent = path.parent().ok_or_else(|| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: "file has no parent directory".to_string(),
    })?;
    let seq = RELOCATE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".relocate-write-{}-{seq}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&tmp_path, perms)?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StoreRelocateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        });
    }
    Ok(())
}

fn sniff_file_header(path: &Path) -> Result<FileHeaderKind, StoreRelocateError> {
    let mut file = fs::File::open(path).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut header = [0u8; crate::elf_relocate::ELF_SNIFF_HEADER_BYTES];
    let n = file.read(&mut header).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    if crate::elf_relocate::is_elf_relocatable_target_header(&header[..n]) {
        Ok(FileHeaderKind::Elf)
    } else if n >= 2 && header[0] == b'#' && header[1] == b'!' {
        Ok(FileHeaderKind::Shebang)
    } else {
        Ok(FileHeaderKind::Other)
    }
}

fn path_to_posix_string(rel_path: &Path) -> Result<String, StoreRelocateError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    StoreRelocateError::InvalidTreeStructure(format!("non-UTF-8 component in {}", rel_path.display()))
                })?;
                parts.push(text);
            }
            _ => {
                return Err(StoreRelocateError::InvalidTreeStructure(format!(
                    "non-normalized relative path {}",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(StoreRelocateError::InvalidTreeStructure("empty relative path".to_string()));
    }
    Ok(parts.join("/"))
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, StoreRelocateError> {
    let end = offset.checked_add(2).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "u16 offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u16 field".to_string(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u16 slice".to_string(),
    })?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, StoreRelocateError> {
    let end = offset.checked_add(4).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "u32 offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u32 field".to_string(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u32 slice".to_string(),
    })?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, StoreRelocateError> {
    let end = offset.checked_add(8).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "u64 offset overflow".to_string(),
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "truncated ELF64 u64 field".to_string(),
    })?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| StoreRelocateError::ProvenanceFailed {
        path: "<elf64>".to_string(),
        detail: "invalid ELF64 u64 slice".to_string(),
    })?;
    Ok(u64::from_le_bytes(arr))
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), StoreRelocateError> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(MODE_STAGING_DIR).create(path).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> Result<(), StoreRelocateError> {
    fs::create_dir(path).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) -> Result<(), StoreRelocateError> {
    std::os::unix::fs::symlink(target, link_path).map_err(|err| StoreRelocateError::Io {
        path: link_path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, link_path: &Path) -> Result<(), StoreRelocateError> {
    Err(StoreRelocateError::Io {
        path: link_path.display().to_string(),
        detail: "symlink creation requires Unix".to_string(),
    })
}

#[cfg(unix)]
fn is_metadata_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn is_metadata_executable(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn file_mode_bits(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode_bits(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn set_path_mode(path: &Path, mode: u32) -> Result<(), StoreRelocateError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|err| StoreRelocateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn set_path_mode(_path: &Path, _mode: u32) -> Result<(), StoreRelocateError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const ET_DYN: u16 = 3;
    const EM_X86_64: u16 = 62;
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

        let mut ph_idx = 0usize;
        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_PHDR, PF_R, phoff, ph_size, 8);
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_INTERP, PF_R, ioff, ilen, 1);
            ph_idx += 1;
        }

        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_LOAD, PF_R, 0, load_size, 0x1000);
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

    #[derive(Debug, Eq, PartialEq)]
    enum SnapshotNode {
        Dir { mode: u32, ino: u64 },
        File { mode: u32, ino: u64, bytes: Vec<u8> },
        Symlink { target: PathBuf },
    }

    #[cfg(unix)]
    fn file_ino(meta: &fs::Metadata) -> u64 {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }

    #[cfg(not(unix))]
    fn file_ino(_meta: &fs::Metadata) -> u64 {
        0
    }

    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, SnapshotNode> {
        let mut out = BTreeMap::new();
        snapshot_tree_inner(root, root, &mut out);
        out
    }

    fn snapshot_tree_inner(root: &Path, current: &Path, out: &mut BTreeMap<PathBuf, SnapshotNode>) {
        let meta = fs::symlink_metadata(current).expect("lstat snapshot node");
        let rel = current.strip_prefix(root).expect("strip_prefix").to_path_buf();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0;
        let ino = file_ino(&meta);

        if meta.file_type().is_symlink() {
            let target = fs::read_link(current).expect("read_link");
            out.insert(rel, SnapshotNode::Symlink { target });
        } else if meta.file_type().is_dir() {
            out.insert(rel, SnapshotNode::Dir { mode, ino });
            let mut entries: Vec<_> =
                fs::read_dir(current).expect("read_dir").map(|e| e.expect("dir entry").path()).collect();
            entries.sort();
            for entry in entries {
                snapshot_tree_inner(root, &entry, out);
            }
        } else {
            let bytes = fs::read(current).expect("read file");
            out.insert(rel, SnapshotNode::File { mode, ino, bytes });
        }
    }

    fn cleanup_readonly_dir(path: &Path) {
        make_tree_writable_best_effort(path, 0);
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn immutable_relocate_leaves_readonly_source_untouched_and_rewrites_elf_scripts_symlinks_systemd() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("0000000000000000000000000000000a-demo-svc-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_entry.join("lib/systemd/system")).expect("mkdir systemd");
        fs::create_dir_all(src_entry.join("share")).expect("mkdir share");

        // 1. ELF64 binary with /nix/store/ PT_INTERP, DT_RUNPATH, DT_NEEDED
        let elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
            &[
                "libc.so.6",
                "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1",
            ],
        );
        fs::write(src_entry.join("bin/demo-daemon"), &elf).expect("write elf");
        set_path_mode(&src_entry.join("bin/demo-daemon"), 0o755).expect("chmod elf");

        // 2. #! text script referencing /nix/store/
        let script = "#!/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\nexec /nix/store/dddd4444dddd4444dddd4444dddd4444-coreutils/bin/env demo\n";
        fs::write(src_entry.join("bin/run-demo"), script).expect("write script");
        set_path_mode(&src_entry.join("bin/run-demo"), 0o755).expect("chmod script");

        // 3. systemd unit files under lib/systemd/system/
        let unit = "[Unit]\nDescription=Demo\n[Service]\nExecStart=/nix/store/0000000000000000000000000000000a-demo-svc-1.0/bin/demo-daemon\n";
        fs::write(src_entry.join("lib/systemd/system/demo.service"), unit).expect("write service");
        let timer =
            "[Timer]\nUnit=/nix/store/0000000000000000000000000000000a-demo-svc-1.0/lib/systemd/system/demo.service\n";
        fs::write(src_entry.join("lib/systemd/system/demo.timer"), timer).expect("write timer");

        // 4. Binary non-ELF file containing /nix/store/ bytes + NUL bytes (MUST NOT be corrupted!)
        let binary_blob = b"\x00\x01\x02/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/bin/raw\x00\xff";
        fs::write(src_entry.join("share/data.bin"), binary_blob).expect("write binary blob");

        // 5. Plain UTF-8 text file containing a concrete /nix/store/<32>-<name> ref (MUST be rewritten!)
        let plain_note = "recorded build input: /nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40\n";
        fs::write(src_entry.join("share/README.txt"), plain_note).expect("write readme");

        // 5b. Plain UTF-8 prose mentioning bare /nix/store/ without a concrete store entry (MUST stay
        // untouched!)
        let prose_note = "Nix installs store paths under /nix/store/ by default.\n";
        fs::write(src_entry.join("share/PROSE.txt"), prose_note).expect("write prose");

        // 6. Symlinks: one pointing to /nix/store/<x> and one safe relative symlink
        create_symlink(
            Path::new("/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash"),
            &src_entry.join("bin/sh-link"),
        )
        .expect("symlink /nix/store");
        create_symlink(Path::new("../share/README.txt"), &src_entry.join("bin/readme-link")).expect("relative symlink");

        // Lock source entry to authentic read-only 0555/0444 permissions before relocation!
        enforce_read_only_tree_bottom_up(&src_entry).expect("lock source read-only");
        let source_before = snapshot_tree(&src_entry);

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        })
        .expect("immutable relocate should succeed");

        // Verify source entry is BYTE-FOR-BYTE untouched!
        let source_after = snapshot_tree(&src_entry);
        assert_eq!(source_before, source_after, "source store entry MUST remain byte-for-byte untouched");

        let dest_prefix = dest_store.to_str().expect("utf8 dest_store");
        assert_eq!(receipt.schema, STORE_RELOCATE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.package_name, "demo-svc-1.0");
        assert!(!receipt.preserved_basename);
        assert_eq!(receipt.elf_files_processed, 1);
        assert_eq!(receipt.elf_files_relocated, 1);
        assert_eq!(receipt.elf_executables_stamped, 0);
        assert_eq!(receipt.scripts_rewritten, 1);
        assert_eq!(receipt.systemd_units_rewritten, 2);
        assert_eq!(receipt.text_files_rewritten, 1);
        assert_eq!(receipt.symlinks_retargeted, 1);
        assert_eq!(receipt.symlinks_preserved, 1);
        assert!(receipt.read_only_enforced);

        let dest_entry = &receipt.dest_path;
        let dest_basename = dest_entry.file_name().and_then(|s| s.to_str()).expect("dest basename");
        let (dest_hash, dest_name) = dest_basename.split_once('-').expect("hash-name");
        assert_eq!(dest_hash.len(), 32);
        assert_eq!(dest_name, "demo-svc-1.0");
        assert_ne!(dest_basename, "0000000000000000000000000000000a-demo-svc-1.0");
        // Verify strict nixbase32 hash
        assert!(nix_compat::nixbase32::decode(dest_hash.as_bytes()).is_ok());

        // Verify ELF64 relocated with zero /nix/store/ references
        let witness = verify_relocatable_elf64_file(&dest_entry.join("bin/demo-daemon")).expect("verify elf");
        assert_eq!(
            witness.interp(),
            Some(
                format!("{dest_prefix}/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2").as_str()
            )
        );
        assert_eq!(
            witness.runpath(),
            Some(format!("{dest_prefix}/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib").as_str())
        );
        assert!(
            witness
                .needed()
                .contains(&format!("{dest_prefix}/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1"))
        );

        // Verify #! script rewritten
        let new_script = fs::read_to_string(dest_entry.join("bin/run-demo")).expect("read script");
        assert!(
            new_script.starts_with(&format!("#!{dest_prefix}/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\n"))
        );
        assert!(!new_script.contains("/nix/store/"));

        // Verify systemd units rewritten
        let new_unit = fs::read_to_string(dest_entry.join("lib/systemd/system/demo.service")).expect("read unit");
        assert!(new_unit.contains(&format!(
            "ExecStart={dest_prefix}/0000000000000000000000000000000a-demo-svc-1.0/bin/demo-daemon"
        )));
        assert!(!new_unit.contains("/nix/store/"));
        let new_timer = fs::read_to_string(dest_entry.join("lib/systemd/system/demo.timer")).expect("read timer");
        assert!(!new_timer.contains("/nix/store/"));

        // Verify symlinks retargeted / preserved
        assert_eq!(
            fs::read_link(dest_entry.join("bin/sh-link")).expect("read sh-link"),
            PathBuf::from(format!("{dest_prefix}/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash"))
        );
        assert_eq!(
            fs::read_link(dest_entry.join("bin/readme-link")).expect("read readme-link"),
            PathBuf::from("../share/README.txt")
        );

        // Verify binary blob & bare prose untouched, while concrete UTF-8 text ref is rewritten!
        assert_eq!(fs::read(dest_entry.join("share/data.bin")).expect("read bin"), binary_blob);
        assert_eq!(fs::read_to_string(dest_entry.join("share/PROSE.txt")).expect("read prose"), prose_note);
        assert_eq!(
            fs::read_to_string(dest_entry.join("share/README.txt")).expect("read txt"),
            format!("recorded build input: {dest_prefix}/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40\n")
        );

        // Verify read-only 0555/0444 permissions on destination
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::symlink_metadata(dest_entry).unwrap().permissions().mode() & 0o777, 0o555);
            assert_eq!(fs::symlink_metadata(dest_entry.join("bin")).unwrap().permissions().mode() & 0o777, 0o555);
            assert_eq!(
                fs::symlink_metadata(dest_entry.join("bin/demo-daemon")).unwrap().permissions().mode() & 0o777,
                0o555
            );
            assert_eq!(
                fs::symlink_metadata(dest_entry.join("bin/run-demo")).unwrap().permissions().mode() & 0o777,
                0o555
            );
            assert_eq!(
                fs::symlink_metadata(dest_entry.join("lib/systemd/system/demo.service"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o444
            );
            assert_eq!(
                fs::symlink_metadata(dest_entry.join("share/data.bin")).unwrap().permissions().mode() & 0o777,
                0o444
            );
        }

        // Verify NAR hash matches post-chmod published directory byte-for-byte
        let observed = observe_nar_sha256_and_blake3(dest_entry).expect("observe published nar");
        assert_eq!(receipt.nar_size, observed.nar_size);
        assert_eq!(receipt.nar_sha256, NixHash::Sha256(observed.sha256).to_sri_string());
        assert_eq!(receipt.nar_blake3, HEXLOWER.encode(&observed.blake3));

        // Re-running against already-existing destination MUST FAIL CLOSED!
        let second = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        });
        assert!(
            matches!(second, Err(StoreRelocateError::DestinationExists { ref path }) if path == dest_entry),
            "re-running against existing destination must fail closed, got {second:?}"
        );

        // Verify zero `.tmp-relocate-*` staging leftovers remain after both success and fail-closed!
        let tmp_leftovers: Vec<_> = fs::read_dir(&dest_store)
            .expect("read dest_store")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-relocate-"))
            .collect();
        assert!(tmp_leftovers.is_empty(), "leftover temp staging dirs: {tmp_leftovers:?}");

        cleanup_readonly_dir(&src_entry);
        cleanup_readonly_dir(dest_entry);
    }

    #[test]
    fn preserve_basename_succeeds_once_and_fails_closed_when_destination_exists() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let basename = "0000000000000000000000000000000b-tool-2.0";
        let src_entry = fake_nix.join(basename);
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir");
        fs::write(src_entry.join("bin/tool"), "#!/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-bash/bin/bash\necho ok\n")
            .expect("write");
        set_path_mode(&src_entry.join("bin/tool"), 0o755).expect("chmod");

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect("preserve-basename should succeed when destination is absent");
        assert_eq!(receipt.dest_path, dest_store.join(basename));
        assert!(receipt.preserved_basename);

        let err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect_err("second preserve-basename run must fail closed");
        assert!(matches!(err, StoreRelocateError::DestinationExists { .. }));

        cleanup_readonly_dir(&receipt.dest_path);
    }

    #[test]
    fn rejects_symlink_parent_dir_escape_and_leaves_no_artifacts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("0000000000000000000000000000000c-escape-pkg");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir");
        create_symlink(Path::new("../../etc/passwd"), &src_entry.join("bin/bad-link")).expect("create escape symlink");

        let err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        })
        .expect_err("symlink escaping entry root must fail closed");
        assert!(matches!(err, StoreRelocateError::UnsafeSymlink { .. }));

        let entries: Vec<_> = fs::read_dir(&dest_store).expect("read dest_store").flatten().collect();
        assert!(entries.is_empty(), "dest_store must remain completely clean after rejection: {entries:?}");
    }

    #[test]
    fn optional_provenance_stamping_binds_final_store_path_and_verifies() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("0000000000000000000000000000000d-prov-svc");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir");
        let elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib"),
            &["libc.so.6"],
        );
        fs::write(src_entry.join("bin/svc"), &elf).expect("write elf");
        set_path_mode(&src_entry.join("bin/svc"), 0o755).expect("chmod");

        let signing_key = SigningKey::from_bytes(&[0x5au8; 32]);
        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: Some(RelocateProvenanceOptions {
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: None,
                signing_key: &signing_key,
            }),
        })
        .expect("relocate with provenance should succeed");

        assert_eq!(receipt.elf_executables_stamped, 1);
        let stamped_bin = receipt.dest_path.join("bin/svc");
        let stamped_bytes = fs::read(&stamped_bin).expect("read stamped bin");
        let verified = verify_elf_provenance(&stamped_bytes, &[signing_key.verifying_key()])
            .expect("provenance must cryptographically verify");
        assert_eq!(verified.note().hw_attestation_kind, HwAttestationKind::Tpm2);
        assert_eq!(verified.note().store_path, stamped_bin.to_string_lossy());
        assert!(!verified.note().origin_relocatable);

        // Source binary remains untouched and unstamped.
        assert_eq!(fs::read(src_entry.join("bin/svc")).expect("read source"), elf);
        cleanup_readonly_dir(&receipt.dest_path);
    }

    #[test]
    fn relocates_unrelocated_entry_already_inside_dest_store_to_new_hash_without_mutating_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dest_store = temp.path().join("mantle-store");
        let old_basename = "0000000000000000000000000000000f-systemd-live";
        let src_entry = dest_store.join(old_basename);
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_entry.join("lib/systemd/system")).expect("mkdir systemd");

        let elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib"),
            &["libc.so.6"],
        );
        fs::write(src_entry.join("bin/pid1-helper"), &elf).expect("write elf");
        set_path_mode(&src_entry.join("bin/pid1-helper"), 0o755).expect("chmod elf");
        fs::write(
            src_entry.join("lib/systemd/system/pid1.service"),
            "[Service]\nExecStart=/nix/store/0000000000000000000000000000000f-systemd-live/bin/pid1-helper\n",
        )
        .expect("write service");
        enforce_read_only_tree_bottom_up(&src_entry).expect("lock source readonly");
        let src_before = snapshot_tree(&src_entry);

        // --preserve-basename against the same store MUST fail closed (refuses in-place overwrite).
        let preserve_err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect_err("preserve-basename in same store must fail closed");
        assert!(matches!(preserve_err, StoreRelocateError::DestinationExists { .. }));

        // Default content-addressed mode creates a brand-new immutable hash in the same dest_store!
        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        })
        .expect("immutable relocation within same dest_store should create new hash");
        assert_ne!(receipt.dest_path, src_entry);
        assert!(receipt.dest_path.starts_with(&dest_store));
        assert_eq!(src_before, snapshot_tree(&src_entry), "live source entry must stay untouched");

        cleanup_readonly_dir(&src_entry);
        cleanup_readonly_dir(&receipt.dest_path);
    }

    #[test]
    fn relocates_single_file_shebang_script_and_enforces_readonly_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        fs::create_dir_all(&fake_nix).expect("mkdir nix-store");
        let src_file = fake_nix.join("00000000000000000000000000000010-helper.sh");
        let orig = "#!/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-bash/bin/bash\necho ok\n";
        fs::write(&src_file, orig).expect("write script");
        set_path_mode(&src_file, 0o555).expect("chmod readonly exec");

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_file,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        })
        .expect("single-file relocate should succeed");
        assert_eq!(receipt.scripts_rewritten, 1);
        assert_eq!(fs::read_to_string(&src_file).expect("read src"), orig);
        let rewritten = fs::read_to_string(&receipt.dest_path).expect("read dest");
        assert!(!rewritten.contains("/nix/store/"));
        assert!(rewritten.contains(dest_store.to_str().expect("utf8")));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::symlink_metadata(&receipt.dest_path).unwrap().permissions().mode() & 0o777, 0o555);
        }

        let _ = set_path_mode(&src_file, 0o644);
        let _ = set_path_mode(&receipt.dest_path, 0o644);
    }

    #[test]
    fn rejects_dest_store_targeting_nix_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src_entry = temp.path().join("0000000000000000000000000000000e-demo");
        fs::create_dir_all(&src_entry).expect("mkdir");
        let err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: Path::new("/nix/store"),
            preserve_basename: false,
            provenance: None,
        })
        .expect_err("/nix/store dest must be rejected");
        assert!(matches!(err, StoreRelocateError::InvalidDestStore(_)));
    }

    #[test]
    fn cow_relocate_zero_copies_large_untouched_files_and_freshly_allocates_mutated_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("00000000000000000000000000000011-cow-demo-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_entry.join("lib/systemd/system")).expect("mkdir systemd");
        fs::create_dir_all(src_entry.join("share")).expect("mkdir share");

        // 1. Untouched 2 MiB binary asset -> zero-copy (Reflinked or Hardlinked).
        let large_blob = vec![0x5Au8; 2 * 1024 * 1024];
        fs::write(src_entry.join("share/large-asset.bin"), &large_blob).expect("write 2mb blob");

        // 2. Unmodified unstamped ELF64 shared library (zero /nix/store/ refs) -> zero-copy.
        let clean_elf = build_synthetic_elf64(EM_X86_64, None, None, &["libc.so.6"]);
        fs::write(src_entry.join("lib/libclean.so"), &clean_elf).expect("write clean elf");

        // 3. Untouched #! script without /nix/store/ -> zero-copy.
        fs::write(src_entry.join("bin/clean-script.sh"), "#!/bin/sh\necho untouched\n").expect("write clean script");
        set_path_mode(&src_entry.join("bin/clean-script.sh"), 0o755).expect("chmod clean script");

        // 4. Modified ELF64 binary with /nix/store/ PT_INTERP & DT_RUNPATH -> freshly allocated.
        let dirty_elf = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
            &["libc.so.6"],
        );
        fs::write(src_entry.join("bin/app"), &dirty_elf).expect("write dirty elf");
        set_path_mode(&src_entry.join("bin/app"), 0o755).expect("chmod dirty elf");

        // 5. Modified #! script referencing /nix/store/ -> freshly allocated.
        fs::write(
            src_entry.join("bin/wrapper.sh"),
            "#!/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\nexec /nix/store/00000000000000000000000000000011-cow-demo-1.0/bin/app\n",
        )
        .expect("write wrapper");
        set_path_mode(&src_entry.join("bin/wrapper.sh"), 0o755).expect("chmod wrapper");

        // 6. Modified systemd unit referencing /nix/store/ -> freshly allocated.
        fs::write(
            src_entry.join("lib/systemd/system/app.service"),
            "[Service]\nExecStart=/nix/store/00000000000000000000000000000011-cow-demo-1.0/bin/app\n",
        )
        .expect("write service");

        // Lock source entry to authentic canonical read-only store modes (0555/0444).
        enforce_read_only_tree_bottom_up(&src_entry).expect("lock source read-only");
        let source_before = snapshot_tree(&src_entry);

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: None,
        })
        .expect("cow relocate must succeed");

        // Source store entry (every file's bytes, permissions, AND inode) is 100% untouched!
        assert_eq!(source_before, snapshot_tree(&src_entry));

        assert_eq!(receipt.elf_files_processed, 2);
        assert_eq!(receipt.elf_files_relocated, 1);
        assert_eq!(receipt.scripts_rewritten, 1);
        assert_eq!(receipt.systemd_units_rewritten, 1);
        assert_eq!(
            receipt.reflinked_files + receipt.hardlinked_files,
            3,
            "large blob + clean ELF + clean script must be zero-copy CoW cloned"
        );
        assert_eq!(
            receipt.copied_files, 3,
            "only mutated ELF + wrapper script + systemd unit should be freshly allocated"
        );
        assert!(
            receipt.cow_bytes_saved >= 2 * 1024 * 1024,
            "expected >= 2 MiB saved via CoW, got {}",
            receipt.cow_bytes_saved
        );

        // Mutated files MUST have strictly different inodes from source!
        #[cfg(unix)]
        for rel in ["bin/app", "bin/wrapper.sh", "lib/systemd/system/app.service"] {
            let src_ino = file_ino(&fs::symlink_metadata(src_entry.join(rel)).expect("lstat src"));
            let dst_ino = file_ino(&fs::symlink_metadata(receipt.dest_path.join(rel)).expect("lstat dst"));
            assert_ne!(src_ino, dst_ino, "mutated file {rel} must be freshly allocated (distinct inode)");
        }

        // Verify untouched 2 MiB asset matches byte-for-byte.
        assert_eq!(fs::read(receipt.dest_path.join("share/large-asset.bin")).expect("read dst blob"), large_blob);

        cleanup_readonly_dir(&src_entry);
        cleanup_readonly_dir(&receipt.dest_path);
    }

    #[test]
    fn cow_relocate_with_provenance_stamping_never_hardlinks_stamped_unmodified_elf() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("00000000000000000000000000000012-cow-stamp-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_entry.join("share")).expect("mkdir share");

        // Executable ELF already free of /nix/store/ refs (prefix relocate does NOT modify it,
        // but --stamp-hw-kind WILL stamp it -> MUST NOT be hardlinked!).
        let clean_exec_elf = build_synthetic_elf64(EM_X86_64, None, None, &["libc.so.6"]);
        fs::write(src_entry.join("bin/already-clean"), &clean_exec_elf).expect("write exec elf");
        set_path_mode(&src_entry.join("bin/already-clean"), 0o755).expect("chmod exec elf");

        // 2 MiB untouched data blob -> zero-copy CoW cloned.
        let large_blob = vec![0x3Cu8; 2 * 1024 * 1024];
        fs::write(src_entry.join("share/blob.bin"), &large_blob).expect("write 2mb blob");

        enforce_read_only_tree_bottom_up(&src_entry).expect("lock source read-only");
        let source_before = snapshot_tree(&src_entry);

        let signing_key = SigningKey::from_bytes(&[0x6bu8; 32]);
        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: false,
            provenance: Some(RelocateProvenanceOptions {
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: None,
                signing_key: &signing_key,
            }),
        })
        .expect("cow relocate with stamping must succeed");

        assert_eq!(source_before, snapshot_tree(&src_entry), "source must stay 100% untouched and unstamped");
        assert_eq!(receipt.elf_files_processed, 1);
        assert_eq!(receipt.elf_files_relocated, 0);
        assert_eq!(receipt.elf_executables_stamped, 1);
        assert_eq!(receipt.copied_files, 1);
        assert_eq!(receipt.reflinked_files + receipt.hardlinked_files, 1);
        assert!(receipt.cow_bytes_saved >= 2 * 1024 * 1024);

        #[cfg(unix)]
        {
            let src_ino = file_ino(&fs::symlink_metadata(src_entry.join("bin/already-clean")).expect("lstat src"));
            let dst_ino =
                file_ino(&fs::symlink_metadata(receipt.dest_path.join("bin/already-clean")).expect("lstat dst"));
            assert_ne!(src_ino, dst_ino, "stamped unmodified ELF must have distinct inode from source");
        }

        let stamped_bytes = fs::read(receipt.dest_path.join("bin/already-clean")).expect("read stamped");
        verify_elf_provenance(&stamped_bytes, &[signing_key.verifying_key()]).expect("provenance must verify");

        cleanup_readonly_dir(&src_entry);
        cleanup_readonly_dir(&receipt.dest_path);
    }

    #[test]
    fn admits_canonical_etc_symlinks_and_rejects_all_other_escapes_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let src_entry = fake_nix.join("0000000000000000000000000000001e-systemd-256");
        fs::create_dir_all(src_entry.join("lib/environment.d")).expect("mkdir env.d");
        fs::create_dir_all(src_entry.join("share/ca")).expect("mkdir share/ca");

        // (a) Relative Nixpkgs systemd symlink `lib/environment.d/99-environment.conf ->
        // ../../../../../etc/environment`
        create_symlink(
            Path::new("../../../../../etc/environment"),
            &src_entry.join("lib/environment.d/99-environment.conf"),
        )
        .expect("create relative etc symlink");
        // (b) Canonical absolute `/etc/ssl/certs/ca-bundle.crt` symlink
        create_symlink(Path::new("/etc/ssl/certs/ca-bundle.crt"), &src_entry.join("share/ca/ca-bundle.crt"))
            .expect("create absolute etc symlink");

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect("canonical /etc symlinks must relocate cleanly");

        assert_eq!(receipt.symlinks_retargeted, 1);
        assert_eq!(receipt.symlinks_preserved, 1);
        assert_eq!(
            fs::read_link(receipt.dest_path.join("lib/environment.d/99-environment.conf")).expect("read env.conf"),
            PathBuf::from("/etc/environment")
        );
        assert_eq!(
            fs::read_link(receipt.dest_path.join("share/ca/ca-bundle.crt")).expect("read ca-bundle"),
            PathBuf::from("/etc/ssl/certs/ca-bundle.crt")
        );
        cleanup_readonly_dir(&receipt.dest_path);

        // (c) All non-/etc escapes, traversal tricks, bare `/etc` / `/etc/`, and excessive traversal
        // MUST fail closed with `UnsafeSymlink` and leave no destination artifacts!
        let rejected_targets = [
            "../../../tmp/evil",
            "../../../../../root/.ssh/id_ed25519",
            "../../../../../etc/../tmp/pwn",
            "../../../../../var/lib/secret",
            "../../../../../../../../etc/environment",
            "/etc",
            "/etc/",
            "/etc/./environment",
            "/etc/../tmp/pwn",
            "/tmp/evil",
            "/root/.ssh/id_ed25519",
            "/var/lib/secret",
            "/proc/self/environ",
            "/dev/mem",
            "/dev/sda",
            "/dev/null/extra",
        ];
        for (idx, bad_target) in rejected_targets.iter().enumerate() {
            let bad_entry = fake_nix.join(format!("000000000000000000000000000001{idx:02x}-bad-sym"));
            let bad_dest = temp.path().join(format!("bad-dest-{idx}"));
            fs::create_dir_all(bad_entry.join("lib/environment.d")).expect("mkdir bad env.d");
            create_symlink(Path::new(bad_target), &bad_entry.join("lib/environment.d/bad.conf"))
                .expect("create bad symlink");

            let err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
                source_path: &bad_entry,
                dest_store: &bad_dest,
                preserve_basename: true,
                provenance: None,
            })
            .expect_err(&format!("unsafe symlink target {bad_target:?} must fail closed"));
            assert!(
                matches!(err, StoreRelocateError::UnsafeSymlink { .. }),
                "expected UnsafeSymlink for {bad_target:?}, got: {err:?}"
            );
            let remaining: Vec<_> = fs::read_dir(&bad_dest).expect("read bad_dest").flatten().collect();
            assert!(remaining.is_empty(), "dest must remain clean after rejecting {bad_target:?}");
        }

        // Also verify direct resolver rejects excessive traversal above root on canonical `/nix/store`
        // (6 `..` from depth 5 `/nix/store/<entry>/lib/environment.d`).
        let nix_entry = Path::new("/nix/store/0000000000000000000000000000001e-systemd-256");
        let ok_res = resolve_safe_store_symlink(
            nix_entry,
            Path::new("lib/environment.d/99-environment.conf"),
            Path::new("../../../../../etc/environment"),
            "/mantle/store",
        )
        .expect("exact depth 5 -> /etc/environment must be admitted");
        assert_eq!(ok_res, (PathBuf::from("/etc/environment"), true));

        let ok_devnull = resolve_safe_store_symlink(
            nix_entry,
            Path::new("etc/systemd/system/zfs-import.service"),
            Path::new("/dev/null"),
            "/mantle/store",
        )
        .expect("exact /dev/null systemd mask symlink must be admitted");
        assert_eq!(ok_devnull, (PathBuf::from("/dev/null"), false));

        let too_deep = resolve_safe_store_symlink(
            nix_entry,
            Path::new("lib/environment.d/99-environment.conf"),
            Path::new("../../../../../../etc/environment"),
            "/mantle/store",
        )
        .expect_err("excessive traversal above / must fail closed");
        assert!(matches!(too_deep, StoreRelocateError::UnsafeSymlink { .. }));

        let ctrl_err = resolve_safe_store_symlink(
            nix_entry,
            Path::new("lib/environment.d/99-environment.conf"),
            Path::new("/etc/env\nironment"),
            "/mantle/store",
        )
        .expect_err("control characters in symlink target must fail closed");
        assert!(matches!(ctrl_err, StoreRelocateError::UnsafeSymlink { .. }));
    }

    #[test]
    fn sibling_store_relative_symlinks_and_firmware_elf_blobs_are_handled_fail_closed() {
        let nix_entry = Path::new("/nix/store/6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-262");

        // Positive: sibling store entry relative symlinks canonicalize to
        // `<dest_store>/<sibling>/<subpath>`.
        let ok_lvm = resolve_safe_store_symlink(
            nix_entry,
            Path::new("lib/libdevmapper.so"),
            Path::new("../../3pdar6fkzj8gx57g9x7xq41nsad8ab8p-lvm2-2.03.41-lib/lib/libdevmapper.so.1.02"),
            "/mantle/store",
        )
        .expect("valid sibling store relative symlink must canonicalize");
        assert_eq!(
            ok_lvm,
            (
                PathBuf::from(
                    "/mantle/store/3pdar6fkzj8gx57g9x7xq41nsad8ab8p-lvm2-2.03.41-lib/lib/libdevmapper.so.1.02"
                ),
                true
            )
        );

        let ok_glibc = resolve_safe_store_symlink(
            nix_entry,
            Path::new("bin/ld.so"),
            Path::new("../../pqyiidz5mi73wv5f91d48s9plcqyj5bz-glibc-2.44-57/lib/ld-linux-x86-64.so.2"),
            "/mantle/store",
        )
        .expect("valid glibc sibling relative symlink must canonicalize");
        assert_eq!(
            ok_glibc,
            (
                PathBuf::from("/mantle/store/pqyiidz5mi73wv5f91d48s9plcqyj5bz-glibc-2.44-57/lib/ld-linux-x86-64.so.2"),
                true
            )
        );

        // Negative: invalid sibling store name (non-32-char hash) must fail closed.
        let bad_sibling = resolve_safe_store_symlink(
            nix_entry,
            Path::new("lib/bad.so"),
            Path::new("../../not-a-store-hash/lib/bad.so"),
            "/mantle/store",
        )
        .expect_err("non-store sibling path must fail closed");
        assert!(matches!(bad_sibling, StoreRelocateError::UnsafeSymlink { .. }));

        // Firmware ELF32 blob under `lib/firmware/`: clean passes untouched, `/nix/store/` fails closed.
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let fw_entry = fake_nix.join("gazv1aykmk2ailmryxggzd4zf8bin3ly-linux-firmware-20261019");
        fs::create_dir_all(fw_entry.join("lib/firmware/ath10k")).expect("mkdir firmware");
        let mut clean_fw = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
        clean_fw.extend_from_slice(&[0u8; 64]);
        fs::write(fw_entry.join("lib/firmware/ath10k/wlanmdsp.mbn"), &clean_fw).expect("write clean fw");

        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &fw_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect("clean non-host firmware ELF32 blob must relocate cleanly");
        assert!(receipt.dest_path.join("lib/firmware/ath10k/wlanmdsp.mbn").is_file());
        cleanup_readonly_dir(&receipt.dest_path);

        let bad_fw_entry = fake_nix.join("gazv1aykmk2ailmryxggzd4zf8bin3lz-bad-firmware-1.0");
        let bad_dest = temp.path().join("bad-fw-dest");
        fs::create_dir_all(bad_fw_entry.join("lib/firmware/ath10k")).expect("mkdir bad fw");
        let mut dirty_fw = vec![0x7f, b'E', b'L', b'F', 1, 1, 1, 0];
        dirty_fw.extend_from_slice(b"/nix/store/00000000000000000000000000000000-leak");
        fs::write(bad_fw_entry.join("lib/firmware/ath10k/dirty.mbn"), &dirty_fw).expect("write dirty fw");

        let err = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &bad_fw_entry,
            dest_store: &bad_dest,
            preserve_basename: true,
            provenance: None,
        })
        .expect_err("firmware blob containing /nix/store/ must fail closed");
        assert!(matches!(err, StoreRelocateError::ElfRelocationFailed { .. }));

        // FHS usr-merge symlinks (`buildFHSEnv`) allowed strictly for canonical `/usr/*` roots.
        let (fhs_target, fhs_changed) = resolve_safe_store_symlink(
            Path::new("/nix/store/6iwas20829bbhaglhnqr7mk9i98q8wv0-cables-0.10.6-fhsenv-rootfs"),
            Path::new("bin"),
            Path::new("/usr/bin"),
            "/mantle/store",
        )
        .expect("canonical /usr/bin FHS symlink must be preserved");
        assert_eq!(fhs_target, PathBuf::from("/usr/bin"));
        assert!(!fhs_changed);

        let (mtab_target, mtab_changed) = resolve_safe_store_symlink(
            Path::new("/nix/store/6iwas20829bbhaglhnqr7mk9i98q8wv0-cables-0.10.6-fhsenv-rootfs"),
            Path::new("etc/mtab"),
            Path::new("/proc/mounts"),
            "/mantle/store",
        )
        .expect("canonical /proc/mounts mtab symlink must be preserved");
        assert_eq!(mtab_target, PathBuf::from("/proc/mounts"));
        assert!(!mtab_changed);

        let bad_usr = resolve_safe_store_symlink(
            Path::new("/nix/store/6iwas20829bbhaglhnqr7mk9i98q8wv0-cables-0.10.6-fhsenv-rootfs"),
            Path::new("bin"),
            Path::new("/usr/bin/sh"),
            "/mantle/store",
        )
        .expect_err("non-root /usr/* symlink must still fail closed");
        assert!(matches!(bad_usr, StoreRelocateError::UnsafeSymlink { .. }));

        // Foreign-architecture clean ELF (EM_ARM=40) passes through; with `/nix/store/` fails closed.
        let foreign_entry = fake_nix.join("lgg9i25h4cc7cyqrcmy7131w6jfkxk9h-koffi-arm-0.7.0");
        let foreign_dest = temp.path().join("foreign-dest");
        fs::create_dir_all(foreign_entry.join("lib")).expect("mkdir foreign");
        let mut arm_elf = vec![0u8; 64];
        arm_elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        arm_elf[4] = 1; // ELFCLASS32
        arm_elf[5] = 1; // ELFDATA2LSB
        arm_elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        arm_elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        fs::write(foreign_entry.join("lib/koffi.node"), &arm_elf).expect("write arm elf");
        let f_receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &foreign_entry,
            dest_store: &foreign_dest,
            preserve_basename: true,
            provenance: None,
        })
        .expect("clean foreign-arch EM_ARM ELF must pass through");
        assert!(f_receipt.dest_path.join("lib/koffi.node").is_file());
        cleanup_readonly_dir(&f_receipt.dest_path);

        // Top-level store-to-store symlink entry (e.g. `gcc-wrapper-16.2.0-man -> gcc-16.2.0-man`).
        let sym_entry = fake_nix.join("6j71j4f4knh1kl65y1y0gq8378addngh-gcc-wrapper-16.2.0-man");
        let sym_dest = temp.path().join("sym-dest");
        std::os::unix::fs::symlink("/nix/store/vvsb7b3ra3z82ayay5wlp7wn10ggj98w-gcc-16.2.0-man", &sym_entry)
            .expect("symlink top-level store entry");
        let sym_receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &sym_entry,
            dest_store: &sym_dest,
            preserve_basename: true,
            provenance: None,
        })
        .expect("store-to-store top-level symlink entry must relocate cleanly");
        assert_eq!(sym_receipt.symlinks_retargeted, 1);
        assert_eq!(
            fs::read_link(&sym_receipt.dest_path).expect("read relocated link"),
            sym_dest.join("vvsb7b3ra3z82ayay5wlp7wn10ggj98w-gcc-16.2.0-man")
        );

        // Systemd units under `example/systemd/`, `etc/systemd/`, and D-Bus `share/dbus-1/`
        // must have `/nix/store/` references rewritten to `<dest_store>/`.
        let unit_entry = fake_nix.join("6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-units-262");
        let unit_dest = temp.path().join("unit-dest");
        fs::create_dir_all(unit_entry.join("example/systemd/system")).expect("mkdir example systemd");
        fs::create_dir_all(unit_entry.join("etc/systemd/user")).expect("mkdir etc systemd");
        fs::create_dir_all(unit_entry.join("share/dbus-1/system-services")).expect("mkdir dbus");
        fs::write(
            unit_entry.join("example/systemd/system/systemd-journald.service"),
            "[Service]\nExecStart=/nix/store/6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-262/lib/systemd/systemd-journald\n",
        )
        .expect("write journald unit");
        fs::write(
            unit_entry.join("etc/systemd/user/demo.timer"),
            "[Timer]\nUnit=/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-demo/bin/demo\n",
        )
        .expect("write user timer");
        fs::write(
            unit_entry.join("share/dbus-1/system-services/org.freedesktop.PolicyKit1.service"),
            "[D-BUS Service]\nExec=/nix/store/4wlkigblynk0szrhxyvqbr8w2fiyk1ii-polkit-127/lib/polkit-1/polkitd\n",
        )
        .expect("write dbus service");
        fs::write(
            unit_entry.join("share/dbus-1/system.conf"),
            "<busconfig>\n  <servicehelper>/nix/store/f88s1f2rgbz6nnkdry1hy25q0kaidiz1-dbus-1.16.2/libexec/dbus-daemon-launch-helper</servicehelper>\n</busconfig>\n",
        )
        .expect("write dbus system.conf");

        let unit_receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &unit_entry,
            dest_store: &unit_dest,
            preserve_basename: true,
            provenance: None,
        })
        .expect("systemd/dbus unit entry must relocate cleanly");
        assert_eq!(unit_receipt.systemd_units_rewritten, 4);
        let dest_prefix = unit_dest.to_string_lossy();
        let journald_txt =
            fs::read_to_string(unit_receipt.dest_path.join("example/systemd/system/systemd-journald.service"))
                .expect("read journald unit");
        assert!(
            journald_txt.contains(&format!("ExecStart={dest_prefix}/6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-262"))
        );
        assert!(!journald_txt.contains("/nix/store/"));
        let dbus_txt = fs::read_to_string(
            unit_receipt.dest_path.join("share/dbus-1/system-services/org.freedesktop.PolicyKit1.service"),
        )
        .expect("read dbus service");
        assert!(dbus_txt.contains(&format!("Exec={dest_prefix}/4wlkigblynk0szrhxyvqbr8w2fiyk1ii-polkit-127")));
        assert!(!dbus_txt.contains("/nix/store/"));
        let dbus_conf_txt =
            fs::read_to_string(unit_receipt.dest_path.join("share/dbus-1/system.conf")).expect("read dbus system.conf");
        assert!(dbus_conf_txt.contains(&format!(
            "<servicehelper>{dest_prefix}/f88s1f2rgbz6nnkdry1hy25q0kaidiz1-dbus-1.16.2/libexec/dbus-daemon-launch-helper</servicehelper>"
        )));
        assert!(!dbus_conf_txt.contains("/nix/store/"));
        cleanup_readonly_dir(&unit_receipt.dest_path);
    }

    #[test]
    fn universal_utf8_text_rewriting_covers_pc_cmake_desktop_gschemas_sysconfigdata_and_skips_binary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let entry_name = "7m4k9p2q8r5s1v3w6x0y2z4b8c1d5f7g-multi-text-1.0";
        let src_entry = fake_nix.join(entry_name);

        for sub in [
            "lib/pkgconfig",
            "lib/cmake/Demo",
            "share/applications",
            "share/glib-2.0/schemas",
            "lib/python3.12",
            "share/docs",
            "share/blobs",
        ] {
            fs::create_dir_all(src_entry.join(sub)).expect("mkdir");
        }

        let dep_hash = "aaaa1111aaaa1111aaaa1111aaaa1111-dep-2.0";
        let py_hash = "bbbb2222bbbb2222bbbb2222bbbb2222-python3-3.12.9";

        // 1. pkg-config .pc file
        fs::write(
            src_entry.join("lib/pkgconfig/demo.pc"),
            format!("prefix=/nix/store/{entry_name}\nLibs: -L/nix/store/{dep_hash}/lib -ldep\n"),
        )
        .expect("write .pc");
        // 2. CMake config file
        fs::write(
            src_entry.join("lib/cmake/Demo/DemoConfig.cmake"),
            format!("set(DEMO_DEP_DIR \"/nix/store/{dep_hash}\")\n"),
        )
        .expect("write .cmake");
        // 3. Freedesktop .desktop file
        fs::write(
            src_entry.join("share/applications/demo.desktop"),
            format!(
                "[Desktop Entry]\nExec=/nix/store/{entry_name}/bin/demo %U\nIcon=/nix/store/{dep_hash}/share/icon.svg\n"
            ),
        )
        .expect("write .desktop");
        // 4. GSettings XML schema
        fs::write(
            src_entry.join("share/glib-2.0/schemas/org.demo.gschema.xml"),
            format!("<schemalist><schema><key name=\"helper\" type=\"s\"><default>'/nix/store/{dep_hash}/bin/helper'</default></key></schema></schemalist>\n"),
        )
        .expect("write gschema");
        // 5. Python _sysconfigdata
        fs::write(
            src_entry.join("lib/python3.12/_sysconfigdata__linux_x86_64-linux-gnu.py"),
            format!("build_time_vars = {{'BINDIR': '/nix/store/{py_hash}/bin', 'INCLUDEDIR': '/nix/store/{dep_hash}/include'}}\n"),
        )
        .expect("write _sysconfigdata");
        // 6. Prose file mentioning bare /nix/store/ without 32-char hash -> zero-copy untouched!
        let prose = "Documentation: Nix builds into /nix/store/ and links dependencies.\n";
        fs::write(src_entry.join("share/docs/README.md"), prose).expect("write prose");
        // 7. Binary file with NUL bytes containing a concrete /nix/store/<32>- path -> untouched!
        let nul_bin = format!("\x00ELF_NOT\x00/nix/store/{dep_hash}/lib/libfoo.so\x00").into_bytes();
        fs::write(src_entry.join("share/blobs/nul.dat"), &nul_bin).expect("write nul bin");
        // 8. Invalid UTF-8 file (zero NUL bytes, bad 0xff byte) containing concrete store path ->
        //    untouched!
        let mut bad_utf8 = format!("/nix/store/{dep_hash}/bin/tool").into_bytes();
        bad_utf8.push(0xff);
        bad_utf8.push(0xfe);
        fs::write(src_entry.join("share/blobs/latin1.dat"), &bad_utf8).expect("write invalid utf8");

        enforce_read_only_tree_bottom_up(&src_entry).expect("lock source readonly");
        let receipt = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
            source_path: &src_entry,
            dest_store: &dest_store,
            preserve_basename: true,
            provenance: None,
        })
        .expect("universal text relocate must succeed");

        assert_eq!(receipt.text_files_rewritten, 5);
        assert_eq!(receipt.scripts_rewritten, 0);
        assert_eq!(receipt.systemd_units_rewritten, 0);
        assert_eq!(
            receipt.reflinked_files + receipt.hardlinked_files,
            3,
            "prose-only README.md + nul.dat + latin1.dat must take zero-copy CoW fast path"
        );
        assert_eq!(receipt.copied_files, 5);

        let dest_prefix = dest_store.to_string_lossy();
        for rel in [
            "lib/pkgconfig/demo.pc",
            "lib/cmake/Demo/DemoConfig.cmake",
            "share/applications/demo.desktop",
            "share/glib-2.0/schemas/org.demo.gschema.xml",
            "lib/python3.12/_sysconfigdata__linux_x86_64-linux-gnu.py",
        ] {
            let content = fs::read_to_string(receipt.dest_path.join(rel)).expect("read rewritten text");
            assert!(!content.contains("/nix/store/"), "{rel} must contain zero /nix/store/ refs: {content}");
            assert!(content.contains(dest_prefix.as_ref()), "{rel} must reference dest_store: {content}");
        }

        // Untouched files must match byte-for-byte!
        assert_eq!(fs::read_to_string(receipt.dest_path.join("share/docs/README.md")).expect("read prose"), prose);
        assert_eq!(fs::read(receipt.dest_path.join("share/blobs/nul.dat")).expect("read nul.dat"), nul_bin);
        assert_eq!(fs::read(receipt.dest_path.join("share/blobs/latin1.dat")).expect("read latin1.dat"), bad_utf8);

        cleanup_readonly_dir(&src_entry);
        cleanup_readonly_dir(&receipt.dest_path);
    }
}
