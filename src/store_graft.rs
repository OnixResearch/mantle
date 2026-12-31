//! ABI-safe surgical closure grafting (`src/store_graft.rs`) with zero fixed-length constraints.
//!
//! Unlike Nix's `replaceDependency` (which requires identical store-path byte lengths),
//! Mantle grafts an immutable store entry against arbitrary-length `old_store_path ->
//! new_store_path` replacements using a pure-Rust ELF64/ELF32 rewriter:
//!
//! 1. Stages into a private temporary directory under `<dest-store>/.tmp-graft-...` with automatic
//!    rollback on any failure (never mutating `source_path`).
//! 2. Rewrites ELF64 (`x86_64`, `aarch64`) and ELF32 (`i386`) `PT_INTERP`, `DT_RUNPATH`,
//!    `DT_RPATH`, and absolute `DT_NEEDED` entries of ANY valid length by appending a page-aligned
//!    read-only `PT_LOAD` (`PF_R`) segment (zero-materializing `.bss` segments for Linux `< 6.7`
//!    `binfmt_elf.c` safety) whenever rewritten strings exceed original slots.
//! 3. Retargets symlinks pointing into replaced store paths while rejecting unsafe `..` escapes.
//! 4. Rewrites clean UTF-8 text files (zero NUL bytes) with path-boundary-aware replacement.
//! 5. Verifies EVERY ELF `DT_NEEDED` shared library (and rewritten `PT_INTERP`) resolves inside the
//!    grafted entry, replacement targets, or closure store paths with matching ELF ABI
//!    class/machine — failing closed and rolling back if any SONAME or interpreter is missing.
//! 6. Computes a deterministic BLAKE3 content-addressed output basename
//!    `<blake3-32>-<name>-grafted`, enforces read-only permissions (`0555`/`0444`), publishes
//!    atomically via `renameat2(RENAME_NOREPLACE)`, and emits a deterministic JSON [`GraftReceipt`]
//!    (`mantle.store-graft-receipt.v1`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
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
use crunch_store::validate_nix_store_name;
use data_encoding::HEXLOWER;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;

use crate::elf_relocate::ELF_ARCH_SNIFF_BYTES;
use crate::elf_relocate::ELF_SNIFF_HEADER_BYTES;
use crate::elf_relocate::is_elf_relocatable_target_header;
use crate::elf_relocate::is_foreign_arch_elf_header;
use crate::errors::RunError;
use crate::linux_rename::CowCloneOutcome;
use crate::linux_rename::clone_file_cow;
use crate::linux_rename::rename_path_no_replace;

/// Canonical JSON receipt schema for surgical store-entry grafting.
pub const STORE_GRAFT_RECEIPT_SCHEMA_V1: &str = "mantle.store-graft-receipt.v1";

const NIX_STORE_PREFIX: &str = "/nix/store";
const NIX_STORE_SLASH: &str = "/nix/store/";
const STORE_HASH_CHARS: usize = 32;
const MAX_STORE_PREFIX_BYTES: usize = 512;
const MAX_WALK_DEPTH: usize = 64;
const MAX_ENTRY_NODES: usize = 250_000;
const MAX_TEXT_REWRITE_BYTES: u64 = 16 * 1024 * 1024;
const MODE_STAGING_DIR: u32 = 0o700;
const MODE_STAGING_EXEC_FILE: u32 = 0o755;
const MODE_FINAL_DIR: u32 = 0o555;
const MODE_FINAL_EXEC_FILE: u32 = 0o555;
const MODE_FINAL_PLAIN_FILE: u32 = 0o444;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_386: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

const ELF32_EHDR_SIZE: usize = 52;
const ELF32_PHDR_SIZE: usize = 32;
const ELF32_SHDR_SIZE: usize = 40;
const ELF32_DYN_SIZE: usize = 8;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_DYN_SIZE: usize = 16;

const MAX_PROGRAMS: usize = 4_096;
const MAX_SECTIONS: usize = 65_535;
const MAX_DYNAMIC_ENTRIES: usize = 8_192;
const MAX_DYNSTR_BYTES: usize = 64 * 1024 * 1024;
const MAX_INTERP_BYTES: usize = 4_096;
const MAX_BSS_MATERIALIZE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PRESERVED_LOAD_ALIGN: u64 = 2 * 1024 * 1024;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_R: u32 = 4;

const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOBITS: u32 = 8;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;

static GRAFT_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Request parameters for [`graft_store_entry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GraftStoreEntryRequest {
    /// Existing source store entry path (`<store>/<32-char-hash>-<name>`).
    pub source_path: PathBuf,
    /// Destination store directory (e.g. `/mantle/store`; never `/nix/store`).
    pub dest_store: PathBuf,
    /// Map of `old_store_path -> new_store_path` of ANY valid length.
    pub replacements: BTreeMap<String, String>,
    /// Additional closure store entry paths allowed when resolving ELF `DT_NEEDED` libraries.
    ///
    /// Replacement targets and the grafted entry itself are always allowed automatically.
    /// When empty, any non-replaced store directory already listed in the ELF's rewritten
    /// `DT_RUNPATH`/`DT_RPATH` is also permitted if present on disk.
    pub closure_store_paths: BTreeSet<PathBuf>,
}

/// Per-ELF binary graft and ABI-verification report inside [`GraftReceipt`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GraftedElfReport {
    pub rel_path: String,
    pub elf_class: String,
    pub arch: String,
    pub changed: bool,
    pub segment_appended: bool,
    pub orig_interp: Option<String>,
    pub new_interp: Option<String>,
    pub orig_runpath: Option<String>,
    pub new_runpath: Option<String>,
    pub orig_rpath: Option<String>,
    pub new_rpath: Option<String>,
    pub needed: Vec<String>,
    pub resolved_needed: BTreeMap<String, PathBuf>,
    pub blake3_hex: String,
}

/// Deterministic JSON receipt (`mantle.store-graft-receipt.v1`) emitted by [`graft_store_entry`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GraftReceipt {
    pub schema: String,
    pub source_path: PathBuf,
    pub dest_store: PathBuf,
    pub dest_path: PathBuf,
    pub package_name: String,
    pub output_entry_name: String,
    pub replacements: BTreeMap<String, String>,
    pub nar_size: u64,
    pub nar_blake3: String,
    pub nar_sha256: String,
    pub elf_files_processed: usize,
    pub elf_files_grafted: usize,
    pub elf_segments_appended: usize,
    pub text_files_rewritten: usize,
    pub symlinks_retargeted: usize,
    pub symlinks_preserved: usize,
    pub files_copied_untouched: usize,
    pub read_only_enforced: bool,
    pub elf_reports: Vec<GraftedElfReport>,
}

impl GraftReceipt {
    /// Serializes this receipt as deterministic pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String, StoreGraftError> {
        serde_json::to_string_pretty(self).map_err(|err| StoreGraftError::SerializationFailed(err.to_string()))
    }
}

/// Outcome of grafting a single in-memory ELF64/ELF32 image via [`graft_elf_bytes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GraftedElfImage {
    pub bytes: Vec<u8>,
    pub elf_class: &'static str,
    pub arch: &'static str,
    pub machine: u16,
    pub is_elf64: bool,
    pub changed: bool,
    pub segment_appended: bool,
    pub orig_interp: Option<String>,
    pub new_interp: Option<String>,
    pub orig_runpath: Option<String>,
    pub new_runpath: Option<String>,
    pub orig_rpath: Option<String>,
    pub new_rpath: Option<String>,
    pub needed: Vec<String>,
    pub blake3_hex: String,
}

/// Fail-closed error returned by [`graft_store_entry`] and [`graft_elf_bytes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreGraftError {
    /// Caller supplied an empty replacement map.
    EmptyReplacements,
    /// One or more replacement entries are malformed, non-absolute, or target a missing path.
    InvalidReplacement {
        old_path: String,
        new_path: String,
        detail: String,
    },
    /// Destination store prefix is invalid or targets `/nix/store`.
    InvalidDestStore(String),
    /// Source store path is missing, contains traversal, or has an unsupported file type.
    InvalidSourcePath(String),
    /// Source basename does not match `<32-char-hash>-<name>`.
    InvalidStoreEntryName(String),
    /// Symlink escapes the store entry root via `..` or contains invalid traversal/control bytes.
    UnsafeSymlink { path: String, target: String },
    /// Directory nesting, node count, or special file violated safety limits.
    InvalidTreeStructure(String),
    /// Destination store entry already exists (strict immutability refuses overwrite).
    DestinationExists { path: PathBuf },
    /// ELF64/ELF32 parsing, rewriting, or post-graft verification failed.
    ElfGraftFailed { path: String, detail: String },
    /// Rewritten `PT_INTERP` dynamic loader does not exist or is invalid.
    MissingInterpreter { elf_path: String, interp: String },
    /// Required ELF `DT_NEEDED` shared library could not be resolved in the grafted closure.
    MissingSharedLibrary {
        elf_path: String,
        needed: String,
        searched_dirs: Vec<String>,
    },
    /// Resolved `DT_NEEDED` shared library or `PT_INTERP` has an incompatible ELF
    /// class/architecture.
    AbiMismatch {
        elf_path: String,
        needed: String,
        library_path: PathBuf,
        detail: String,
    },
    /// Canonical NAR hashing failed.
    NarHashFailed(String),
    /// JSON receipt serialization failed.
    SerializationFailed(String),
    /// Filesystem I/O failure.
    Io { path: String, detail: String },
}

impl fmt::Display for StoreGraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyReplacements => write!(f, "graft replacements map must not be empty"),
            Self::InvalidReplacement {
                old_path,
                new_path,
                detail,
            } => write!(f, "invalid graft replacement '{old_path}' -> '{new_path}': {detail}"),
            Self::InvalidDestStore(msg) => write!(f, "invalid dest_store: {msg}"),
            Self::InvalidSourcePath(msg) => write!(f, "invalid source store path: {msg}"),
            Self::InvalidStoreEntryName(msg) => write!(f, "invalid store entry basename: {msg}"),
            Self::UnsafeSymlink { path, target } => {
                write!(f, "unsafe symlink rejected at {path} -> {target}")
            }
            Self::InvalidTreeStructure(msg) => write!(f, "invalid store entry tree: {msg}"),
            Self::DestinationExists { path } => write!(
                f,
                "refusing to overwrite existing grafted store entry '{}' (strict immutability)",
                path.display()
            ),
            Self::ElfGraftFailed { path, detail } => {
                write!(f, "ELF graft failed for {path}: {detail}")
            }
            Self::MissingInterpreter { elf_path, interp } => {
                write!(f, "grafted ELF '{elf_path}' references missing PT_INTERP '{interp}'")
            }
            Self::MissingSharedLibrary {
                elf_path,
                needed,
                searched_dirs,
            } => write!(
                f,
                "grafted ELF '{elf_path}' missing required DT_NEEDED library '{needed}' (searched: [{}])",
                searched_dirs.join(", ")
            ),
            Self::AbiMismatch {
                elf_path,
                needed,
                library_path,
                detail,
            } => write!(
                f,
                "ABI mismatch for ELF '{elf_path}' dependency '{needed}' at '{}': {detail}",
                library_path.display()
            ),
            Self::NarHashFailed(msg) => write!(f, "canonical NAR hashing failed: {msg}"),
            Self::SerializationFailed(msg) => write!(f, "graft receipt serialization failed: {msg}"),
            Self::Io { path, detail } => write!(f, "filesystem error at {path}: {detail}"),
        }
    }
}

impl std::error::Error for StoreGraftError {}

impl From<StoreGraftError> for RunError {
    fn from(err: StoreGraftError) -> Self {
        Self::Build(err.to_string())
    }
}

/// Surgically grafts a store entry against arbitrary-length store path replacements,
/// verifying ABI-safe ELF `DT_NEEDED` resolution before atomic read-only publication.
pub fn graft_store_entry(req: &GraftStoreEntryRequest) -> Result<GraftReceipt, StoreGraftError> {
    let normalized_dest = validate_dest_store(&req.dest_store)?;
    let cleaned_source = strip_trailing_slashes(&req.source_path);
    let source_meta = validate_source_path(&cleaned_source)?;
    let (_source_basename, package_name) = parse_source_store_basename(&cleaned_source)?;
    let normalized_replacements = validate_replacements(&req.replacements, true)?;
    let normalized_closure = normalize_closure_paths(&req.closure_store_paths)?;

    let dest_store_path = PathBuf::from(&normalized_dest);
    fs::create_dir_all(&dest_store_path).map_err(|err| StoreGraftError::Io {
        path: normalized_dest.clone(),
        detail: err.to_string(),
    })?;

    let mut stage = StageDirGuard::create(&dest_store_path)?;
    let ordered_rules = build_ordered_rules(&normalized_replacements);

    let ctx = GraftWalkContext {
        source_entry_path: &cleaned_source,
        normalized_dest: &normalized_dest,
        ordered_rules: &ordered_rules,
    };
    let mut stats = GraftStageStats::default();

    let (staged_payload_path, is_dir_entry) = if source_meta.is_dir() {
        graft_dir_tree(&cleaned_source, stage.path(), Path::new(""), 0, &ctx, &mut stats)?;
        (stage.path().to_path_buf(), true)
    } else {
        let staged_file = stage.path().join("entry");
        graft_regular_file(&cleaned_source, &staged_file, "entry", &source_meta, &ctx, &mut stats)?;
        (staged_file, false)
    };

    // Fail-closed verification of EVERY ELF binary's PT_INTERP and DT_NEEDED dependencies
    // after the full staged tree is materialized (so intra-entry $ORIGIN libraries exist).
    let elf_reports = verify_all_staged_elfs(
        &staged_payload_path,
        is_dir_entry,
        &normalized_dest,
        &normalized_replacements,
        &normalized_closure,
        &stats.staged_elfs,
    )?;

    let nar = observe_nar_blake3_and_sha256(&staged_payload_path)?;
    let blake3_hex = HEXLOWER.encode(&nar.blake3);
    let sha256_hex = HEXLOWER.encode(&nar.sha256);
    let blake3_32 = &blake3_hex[..STORE_HASH_CHARS];
    let output_entry_name = format!("{blake3_32}-{package_name}-grafted");
    validate_nix_store_name(&format!("{package_name}-grafted"))
        .map_err(|err| StoreGraftError::InvalidStoreEntryName(err.to_string()))?;

    let final_dest_path = dest_store_path.join(&output_entry_name);
    ensure_destination_absent(&final_dest_path)?;

    if is_dir_entry {
        enforce_read_only_tree_bottom_up(&staged_payload_path)?;
        publish_no_replace(&staged_payload_path, &final_dest_path)?;
        stage.mark_committed();
    } else {
        let final_mode = if is_metadata_executable(&source_meta) {
            MODE_FINAL_EXEC_FILE
        } else {
            MODE_FINAL_PLAIN_FILE
        };
        ensure_file_mode_if_different(&staged_payload_path, final_mode)?;
        publish_no_replace(&staged_payload_path, &final_dest_path)?;
        // Leave stage uncommitted so Drop removes the now-empty `.tmp-graft-*` wrapper dir.
    }
    fsync_directory(&dest_store_path)?;

    Ok(GraftReceipt {
        schema: STORE_GRAFT_RECEIPT_SCHEMA_V1.to_string(),
        source_path: cleaned_source,
        dest_store: dest_store_path,
        dest_path: final_dest_path,
        package_name,
        output_entry_name,
        replacements: normalized_replacements,
        nar_size: nar.nar_size,
        nar_blake3: blake3_hex,
        nar_sha256: sha256_hex,
        elf_files_processed: stats.elf_files_processed,
        elf_files_grafted: stats.elf_files_grafted,
        elf_segments_appended: stats.elf_segments_appended,
        text_files_rewritten: stats.text_files_rewritten,
        symlinks_retargeted: stats.symlinks_retargeted,
        symlinks_preserved: stats.symlinks_preserved,
        files_copied_untouched: stats.files_copied_untouched,
        read_only_enforced: true,
        elf_reports,
    })
}

/// Pure-Rust in-memory ELF64/ELF32 variable-length path grafter.
///
/// Rewrites `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, and absolute `DT_NEEDED` references
/// matching `replacements` (of ANY valid length), appends a page-aligned read-only
/// `PT_LOAD` segment when rewritten strings exceed original slots, and re-parses the
/// output from scratch to verify structural integrity and zero residual old store paths.
pub fn graft_elf_bytes(
    elf_bytes: &[u8],
    replacements: &BTreeMap<String, String>,
) -> Result<GraftedElfImage, StoreGraftError> {
    let normalized = validate_replacements(replacements, false)?;
    let ordered = build_ordered_rules(&normalized);
    graft_elf_bytes_inner(elf_bytes, "<memory>", &ordered)
}

// ---------------------------------------------------------------------------
// Staging guard & directory walk
// ---------------------------------------------------------------------------

struct StageDirGuard {
    path: PathBuf,
    committed: bool,
}

impl StageDirGuard {
    fn create(dest_store: &Path) -> Result<Self, StoreGraftError> {
        let seq = GRAFT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let stage_path = dest_store.join(format!(".tmp-graft-{pid}-{seq}"));
        create_private_dir(&stage_path)?;
        Ok(Self {
            path: stage_path,
            committed: false,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn mark_committed(&mut self) {
        self.committed = true;
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if !self.committed && fs::symlink_metadata(&self.path).is_ok() {
            make_dirs_writable_best_effort(&self.path, 0);
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct GraftWalkContext<'a> {
    source_entry_path: &'a Path,
    normalized_dest: &'a str,
    ordered_rules: &'a [(String, String)],
}

struct StagedElfPending {
    rel_path: String,
    elf_class: &'static str,
    arch: &'static str,
    machine: u16,
    is_elf64: bool,
    changed: bool,
    segment_appended: bool,
    orig_interp: Option<String>,
    new_interp: Option<String>,
    orig_runpath: Option<String>,
    new_runpath: Option<String>,
    orig_rpath: Option<String>,
    new_rpath: Option<String>,
    needed: Vec<String>,
    blake3_hex: String,
}

#[derive(Default)]
struct GraftStageStats {
    node_count: usize,
    elf_files_processed: usize,
    elf_files_grafted: usize,
    elf_segments_appended: usize,
    text_files_rewritten: usize,
    symlinks_retargeted: usize,
    symlinks_preserved: usize,
    files_copied_untouched: usize,
    staged_elfs: Vec<StagedElfPending>,
}

fn graft_dir_tree(
    src_dir: &Path,
    dst_dir: &Path,
    rel_dir: &Path,
    depth: usize,
    ctx: &GraftWalkContext<'_>,
    stats: &mut GraftStageStats,
) -> Result<(), StoreGraftError> {
    if depth > MAX_WALK_DEPTH {
        return Err(StoreGraftError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at {}",
            src_dir.display()
        )));
    }
    let mut names = Vec::new();
    let entries = fs::read_dir(src_dir).map_err(|err| StoreGraftError::Io {
        path: src_dir.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| StoreGraftError::Io {
            path: src_dir.display().to_string(),
            detail: err.to_string(),
        })?;
        names.push(entry.file_name());
    }
    names.sort();

    for name in names {
        stats.node_count = stats.node_count.saturating_add(1);
        if stats.node_count > MAX_ENTRY_NODES {
            return Err(StoreGraftError::InvalidTreeStructure(format!(
                "store entry exceeded maximum node limit ({MAX_ENTRY_NODES})"
            )));
        }
        let src_child = src_dir.join(&name);
        let dst_child = dst_dir.join(&name);
        let rel_child = rel_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child).map_err(|err| StoreGraftError::Io {
            path: src_child.display().to_string(),
            detail: err.to_string(),
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            let raw_target = fs::read_link(&src_child).map_err(|err| StoreGraftError::Io {
                path: src_child.display().to_string(),
                detail: err.to_string(),
            })?;
            let (final_target, was_retargeted) = retarget_symlink(
                ctx.source_entry_path,
                &rel_child,
                &raw_target,
                ctx.normalized_dest,
                ctx.ordered_rules,
            )?;
            create_symlink(&final_target, &dst_child)?;
            if was_retargeted {
                stats.symlinks_retargeted = stats.symlinks_retargeted.saturating_add(1);
            } else {
                stats.symlinks_preserved = stats.symlinks_preserved.saturating_add(1);
            }
        } else if ft.is_dir() {
            fs::create_dir(&dst_child).map_err(|err| StoreGraftError::Io {
                path: dst_child.display().to_string(),
                detail: err.to_string(),
            })?;
            set_path_mode(&dst_child, MODE_STAGING_EXEC_FILE)?;
            graft_dir_tree(&src_child, &dst_child, &rel_child, depth.saturating_add(1), ctx, stats)?;
        } else if ft.is_file() {
            let rel_posix = path_to_posix_string(&rel_child)?;
            graft_regular_file(&src_child, &dst_child, &rel_posix, &meta, ctx, stats)?;
        } else {
            return Err(StoreGraftError::InvalidTreeStructure(format!(
                "unsupported special file at '{}'",
                src_child.display()
            )));
        }
    }
    Ok(())
}

fn graft_regular_file(
    src: &Path,
    dst: &Path,
    rel_posix: &str,
    src_meta: &fs::Metadata,
    ctx: &GraftWalkContext<'_>,
    stats: &mut GraftStageStats,
) -> Result<(), StoreGraftError> {
    let is_exec = is_metadata_executable(src_meta);
    let final_mode = if is_exec {
        MODE_FINAL_EXEC_FILE
    } else {
        MODE_FINAL_PLAIN_FILE
    };

    if sniff_is_elf_target(src)? {
        if is_clean_passthrough_elf(src, rel_posix, ctx.ordered_rules)? {
            stage_untouched_file(src, dst, final_mode)?;
            stats.files_copied_untouched = stats.files_copied_untouched.saturating_add(1);
            return Ok(());
        }
        stats.elf_files_processed = stats.elf_files_processed.saturating_add(1);
        let src_bytes = fs::read(src).map_err(|err| StoreGraftError::Io {
            path: src.display().to_string(),
            detail: err.to_string(),
        })?;
        let grafted = graft_elf_bytes_inner(&src_bytes, rel_posix, ctx.ordered_rules)?;
        if grafted.changed {
            stats.elf_files_grafted = stats.elf_files_grafted.saturating_add(1);
            if grafted.segment_appended {
                stats.elf_segments_appended = stats.elf_segments_appended.saturating_add(1);
            }
            write_new_file_with_mode(dst, &grafted.bytes, final_mode)?;
        } else {
            stage_untouched_file(src, dst, final_mode)?;
            stats.files_copied_untouched = stats.files_copied_untouched.saturating_add(1);
        }
        stats.staged_elfs.push(StagedElfPending {
            rel_path: rel_posix.to_string(),
            elf_class: grafted.elf_class,
            arch: grafted.arch,
            machine: grafted.machine,
            is_elf64: grafted.is_elf64,
            changed: grafted.changed,
            segment_appended: grafted.segment_appended,
            orig_interp: grafted.orig_interp,
            new_interp: grafted.new_interp,
            orig_runpath: grafted.orig_runpath,
            new_runpath: grafted.new_runpath,
            orig_rpath: grafted.orig_rpath,
            new_rpath: grafted.new_rpath,
            needed: grafted.needed,
            blake3_hex: grafted.blake3_hex,
        });
        return Ok(());
    }

    if let Some(rewritten) = maybe_rewrite_utf8_text_file(src, src_meta.len(), ctx.ordered_rules)? {
        write_new_file_with_mode(dst, rewritten.as_bytes(), final_mode)?;
        stats.text_files_rewritten = stats.text_files_rewritten.saturating_add(1);
    } else {
        stage_untouched_file(src, dst, final_mode)?;
        stats.files_copied_untouched = stats.files_copied_untouched.saturating_add(1);
    }

    Ok(())
}

fn stage_untouched_file(src: &Path, dst: &Path, final_mode: u32) -> Result<(), StoreGraftError> {
    let outcome = clone_file_cow(src, dst).map_err(|err| StoreGraftError::Io {
        path: dst.display().to_string(),
        detail: err.to_string(),
    })?;
    match outcome {
        CowCloneOutcome::Reflinked | CowCloneOutcome::Copied => {
            ensure_file_mode_if_different(dst, final_mode)?;
        }
        CowCloneOutcome::Hardlinked => {
            // Hardlinked files already carry canonical 0444/0555 read-only permissions;
            // never chmod through a hardlink to source.
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Path-boundary-aware replacement helpers
// ---------------------------------------------------------------------------

fn build_ordered_rules(replacements: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut rules: Vec<(String, String)> = replacements.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // Longest old_path first so nested/longer store paths match before shorter prefixes.
    rules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    rules
}

fn is_store_name_continuation_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

fn rewrite_single_store_path(value: &str, ordered_rules: &[(String, String)]) -> String {
    for (old, new) in ordered_rules {
        if value == old {
            return new.clone();
        }
        if let Some(rest) = value.strip_prefix(old.as_str())
            && rest.starts_with('/')
        {
            return format!("{new}{rest}");
        }
    }
    value.to_string()
}

fn rewrite_colon_store_list(value: &str, ordered_rules: &[(String, String)]) -> String {
    if value.is_empty() {
        return String::new();
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in value.split(':') {
        if part.is_empty() {
            continue;
        }
        let rewritten = rewrite_single_store_path(part, ordered_rules);
        if seen.insert(rewritten.clone()) {
            out.push(rewritten);
        }
    }
    out.join(":")
}

fn rewrite_utf8_text(text: &str, ordered_rules: &[(String, String)]) -> Option<String> {
    let bytes = text.as_bytes();
    if !ordered_rules.iter().any(|(old, _)| text.contains(old.as_str())) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut changed = false;

    while i < bytes.len() {
        if bytes[i] == b'/' {
            let mut matched: Option<(&str, &str)> = None;
            for (old, new) in ordered_rules {
                let end = i.saturating_add(old.len());
                if end <= bytes.len() && &bytes[i..end] == old.as_bytes() {
                    let boundary_ok = bytes.get(end).is_none_or(|&next| !is_store_name_continuation_byte(next));
                    if boundary_ok {
                        matched = Some((old.as_str(), new.as_str()));
                        break;
                    }
                }
            }
            if let Some((old, new)) = matched {
                out.push_str(new);
                i += old.len();
                changed = true;
                continue;
            }
        }
        let ch = text[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }

    if changed { Some(out) } else { None }
}

fn maybe_rewrite_utf8_text_file(
    src: &Path,
    file_size: u64,
    ordered_rules: &[(String, String)],
) -> Result<Option<String>, StoreGraftError> {
    if file_size > MAX_TEXT_REWRITE_BYTES || file_size == 0 {
        return Ok(None);
    }
    let bytes = fs::read(src).map_err(|err| StoreGraftError::Io {
        path: src.display().to_string(),
        detail: err.to_string(),
    })?;
    if bytes.contains(&0u8) {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    Ok(rewrite_utf8_text(text, ordered_rules))
}

fn path_matches_replaced_old(value: &str, ordered_rules: &[(String, String)]) -> Option<String> {
    for (old, _) in ordered_rules {
        if value == old {
            return Some(old.clone());
        }
        if let Some(rest) = value.strip_prefix(old.as_str())
            && rest.starts_with('/')
        {
            return Some(old.clone());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Symlink validation & retargeting
// ---------------------------------------------------------------------------

fn retarget_symlink(
    source_entry_path: &Path,
    rel_link_path: &Path,
    raw_target: &Path,
    normalized_dest: &str,
    ordered_rules: &[(String, String)],
) -> Result<(PathBuf, bool), StoreGraftError> {
    let target_display = raw_target.to_string_lossy().into_owned();
    let reject = || StoreGraftError::UnsafeSymlink {
        path: rel_link_path.display().to_string(),
        target: target_display.clone(),
    };
    if has_empty_nul_or_control_bytes(raw_target) {
        return Err(reject());
    }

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
        let rewritten = rewrite_single_store_path(target_utf8, ordered_rules);
        if rewritten != target_utf8 {
            return Ok((PathBuf::from(rewritten), true));
        }
        // Admit non-replaced absolute targets pointing inside the destination/source store
        // or safe canonical system targets.
        let source_store = source_entry_path.parent().and_then(|p| p.to_str()).map(|s| s.trim_end_matches('/'));
        let is_store_target = is_under_prefix(target_utf8, normalized_dest)
            || is_under_prefix(target_utf8, "/mantle/store")
            || is_under_prefix(target_utf8, NIX_STORE_PREFIX)
            || source_store.is_some_and(|src| is_under_prefix(target_utf8, src));
        let is_safe_system = target_utf8 == "/dev/null"
            || target_utf8.starts_with("/etc/")
            || matches!(
                target_utf8,
                "/usr/bin" | "/usr/sbin" | "/usr/lib" | "/usr/lib32" | "/usr/lib64" | "/usr/libexec" | "/proc/mounts"
            );
        if is_store_target || is_safe_system {
            return Ok((raw_target.to_path_buf(), false));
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

    // Relative symlink escapes the entry: admit ONLY if lexical normalization resolves to a
    // replaced store path (which we rewrite to the new canonical absolute target).
    let Some(target_utf8) = raw_target.to_str() else {
        return Err(reject());
    };
    if target_utf8.contains('\\') {
        return Err(reject());
    }
    if let Some(norm) = lexically_normalize_relative_escape(source_entry_path, rel_link_path, target_utf8) {
        let rewritten = rewrite_single_store_path(&norm, ordered_rules);
        if rewritten != norm {
            return Ok((PathBuf::from(rewritten), true));
        }
    }
    Err(reject())
}

fn is_under_prefix(path: &str, prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix != "/"
        && (path == prefix || path.strip_prefix(prefix).is_some_and(|r| r.starts_with('/') && r.len() > 1))
}

fn has_empty_nul_or_control_bytes(path: &Path) -> bool {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(not(unix))]
    let lossy = path.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = lossy.as_bytes();
    bytes.is_empty() || bytes.iter().any(|&b| b < 0x20 || b == 0x7f)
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

fn lexically_normalize_relative_escape(
    source_entry_path: &Path,
    rel_link_path: &Path,
    rel_target: &str,
) -> Option<String> {
    if !source_entry_path.is_absolute() {
        return None;
    }
    let mut stack: Vec<String> = Vec::new();
    for comp in source_entry_path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => stack.push(seg.to_str()?.to_string()),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    if let Some(parent) = rel_link_path.parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => stack.push(seg.to_str()?.to_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
    }
    let mut seen_normal = false;
    for seg in rel_target.split('/') {
        match seg {
            "" | "." => return None,
            ".." => {
                if seen_normal {
                    return None;
                }
                stack.pop()?;
            }
            other => {
                seen_normal = true;
                stack.push(other.to_string());
            }
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(format!("/{}", stack.join("/")))
}

// ---------------------------------------------------------------------------
// Fail-closed DT_NEEDED & PT_INTERP ABI verification
// ---------------------------------------------------------------------------

fn verify_all_staged_elfs(
    staged_root: &Path,
    is_dir_entry: bool,
    normalized_dest: &str,
    replacements: &BTreeMap<String, String>,
    closure_store_paths: &BTreeSet<PathBuf>,
    staged_elfs: &[StagedElfPending],
) -> Result<Vec<GraftedElfReport>, StoreGraftError> {
    let ordered_rules = build_ordered_rules(replacements);
    let replacement_targets: BTreeSet<PathBuf> = replacements.values().map(PathBuf::from).collect();
    let mut reports = Vec::with_capacity(staged_elfs.len());

    for elf in staged_elfs {
        // 1. Verify rewritten PT_INTERP exists and matches ELF class/machine if replaced.
        if let Some(ref interp) = elf.new_interp {
            let interp_changed = elf.orig_interp.as_deref() != Some(interp.as_str());
            let interp_in_replacement = replacement_targets.iter().any(|root| Path::new(interp).starts_with(root));
            if interp_changed || interp_in_replacement {
                let interp_path = Path::new(interp);
                verify_resolved_elf_dependency(&elf.rel_path, interp, interp_path, elf.is_elf64, elf.machine, true)?;
            }
        }

        // 2. Build search directories for DT_NEEDED resolution.
        let search_dirs = build_elf_search_dirs(
            staged_root,
            is_dir_entry,
            &elf.rel_path,
            normalized_dest,
            elf.new_runpath.as_deref(),
            elf.new_rpath.as_deref(),
            &replacement_targets,
            closure_store_paths,
        );

        // 3. Verify EVERY DT_NEEDED entry resolves cleanly inside allowed grafted/closure paths.
        let mut resolved_needed = BTreeMap::new();
        for needed in &elf.needed {
            let resolved_path = resolve_single_needed(
                elf,
                needed,
                staged_root,
                &search_dirs,
                &ordered_rules,
                &replacement_targets,
                closure_store_paths,
            )?;
            verify_resolved_elf_dependency(&elf.rel_path, needed, &resolved_path, elf.is_elf64, elf.machine, false)?;
            resolved_needed.insert(needed.clone(), resolved_path);
        }

        reports.push(GraftedElfReport {
            rel_path: elf.rel_path.clone(),
            elf_class: elf.elf_class.to_string(),
            arch: elf.arch.to_string(),
            changed: elf.changed,
            segment_appended: elf.segment_appended,
            orig_interp: elf.orig_interp.clone(),
            new_interp: elf.new_interp.clone(),
            orig_runpath: elf.orig_runpath.clone(),
            new_runpath: elf.new_runpath.clone(),
            orig_rpath: elf.orig_rpath.clone(),
            new_rpath: elf.new_rpath.clone(),
            needed: elf.needed.clone(),
            resolved_needed,
            blake3_hex: elf.blake3_hex.clone(),
        });
    }

    Ok(reports)
}

#[allow(clippy::too_many_arguments)]
fn build_elf_search_dirs(
    staged_root: &Path,
    is_dir_entry: bool,
    rel_path: &str,
    normalized_dest: &str,
    runpath: Option<&str>,
    rpath: Option<&str>,
    replacement_targets: &BTreeSet<PathBuf>,
    closure_store_paths: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            dirs.push(p);
        }
    };

    // Per ELF dynamic linker semantics, DT_RUNPATH overrides DT_RPATH when present.
    let active_list = runpath.filter(|s| !s.is_empty()).or_else(|| rpath.filter(|s| !s.is_empty()));

    if let Some(colon_list) = active_list {
        for raw_seg in colon_list.split(':') {
            if raw_seg.is_empty() {
                continue;
            }
            if let Some(expanded) = expand_origin_segment(raw_seg, staged_root, is_dir_entry, rel_path, normalized_dest)
            {
                push_unique(expanded);
            } else if raw_seg.starts_with('/') {
                push_unique(PathBuf::from(raw_seg));
            }
        }
    } else {
        // Shared objects without DT_RUNPATH/DT_RPATH resolve against staged self + replacement + closure
        // lib dirs.
        if is_dir_entry {
            push_unique(staged_root.join("lib"));
            push_unique(staged_root.join("lib64"));
        }
        for root in replacement_targets.iter().chain(closure_store_paths.iter()) {
            push_unique(root.join("lib"));
            push_unique(root.join("lib64"));
        }
    }

    dirs
}

fn expand_origin_segment(
    seg: &str,
    staged_root: &Path,
    is_dir_entry: bool,
    rel_path: &str,
    normalized_dest: &str,
) -> Option<PathBuf> {
    let rest = if seg == "$ORIGIN" || seg == "${ORIGIN}" {
        ""
    } else if let Some(r) = seg.strip_prefix("$ORIGIN/") {
        r
    } else if let Some(r) = seg.strip_prefix("${ORIGIN}/") {
        r
    } else {
        return None;
    };

    let rel_parent_parts: Vec<&str> = if is_dir_entry {
        Path::new(rel_path)
            .parent()
            .map(|p| {
                p.components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => s.to_str(),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Walk segments relative to `<entry>/<rel_parent>` where `<entry>` sits at depth 1 inside
    // `<dest_store>`.
    let mut stack: Vec<String> = Vec::new();
    stack.push("<self>".to_string());
    for part in rel_parent_parts {
        stack.push(part.to_string());
    }

    let mut escaped_to_store = false;
    for comp in rest.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if stack.is_empty() {
                    return None;
                }
                let popped = stack.pop()?;
                if popped == "<self>" {
                    escaped_to_store = true;
                }
            }
            other => {
                stack.push(other.to_string());
            }
        }
    }

    if escaped_to_store {
        let mut path = PathBuf::from(normalized_dest);
        for part in stack {
            path.push(part);
        }
        Some(path)
    } else {
        let mut path = staged_root.to_path_buf();
        for part in stack.into_iter().skip(1) {
            path.push(part);
        }
        Some(path)
    }
}

fn resolve_single_needed(
    elf: &StagedElfPending,
    needed: &str,
    staged_root: &Path,
    search_dirs: &[PathBuf],
    ordered_rules: &[(String, String)],
    replacement_targets: &BTreeSet<PathBuf>,
    closure_store_paths: &BTreeSet<PathBuf>,
) -> Result<PathBuf, StoreGraftError> {
    let is_allowed_location = |candidate: &Path| -> bool {
        let cand_str = candidate.to_string_lossy();
        if path_matches_replaced_old(&cand_str, ordered_rules).is_some() {
            return false;
        }
        if candidate.starts_with(staged_root) {
            return true;
        }
        if replacement_targets.iter().any(|root| candidate.starts_with(root)) {
            return true;
        }
        if closure_store_paths.is_empty() {
            // When no explicit closure list was supplied, any non-replaced directory
            // in the binary's own rewritten RUNPATH/RPATH is admitted.
            true
        } else {
            closure_store_paths.iter().any(|root| candidate.starts_with(root))
        }
    };

    if needed.starts_with('/') {
        let abs = PathBuf::from(needed);
        if is_allowed_location(&abs) && abs.is_file() {
            return Ok(abs);
        }
        return Err(StoreGraftError::MissingSharedLibrary {
            elf_path: elf.rel_path.clone(),
            needed: needed.to_string(),
            searched_dirs: vec![needed.to_string()],
        });
    }

    let mut searched = Vec::with_capacity(search_dirs.len());
    for dir in search_dirs {
        searched.push(dir.display().to_string());
        if !is_allowed_location(dir) {
            continue;
        }
        let candidate = dir.join(needed);
        if is_allowed_location(&candidate) && candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(StoreGraftError::MissingSharedLibrary {
        elf_path: elf.rel_path.clone(),
        needed: needed.to_string(),
        searched_dirs: searched,
    })
}

fn verify_resolved_elf_dependency(
    elf_path: &str,
    needed_name: &str,
    lib_path: &Path,
    expected_is_elf64: bool,
    expected_machine: u16,
    is_interp: bool,
) -> Result<(), StoreGraftError> {
    let meta = match fs::metadata(lib_path) {
        Ok(m) if m.is_file() && m.len() > 0 => m,
        _ => {
            return if is_interp {
                Err(StoreGraftError::MissingInterpreter {
                    elf_path: elf_path.to_string(),
                    interp: needed_name.to_string(),
                })
            } else {
                Err(StoreGraftError::MissingSharedLibrary {
                    elf_path: elf_path.to_string(),
                    needed: needed_name.to_string(),
                    searched_dirs: vec![lib_path.display().to_string()],
                })
            };
        }
    };
    let _ = meta;

    let mut file = fs::File::open(lib_path).map_err(|err| StoreGraftError::Io {
        path: lib_path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut header = [0u8; ELF_ARCH_SNIFF_BYTES];
    let n = file.read(&mut header).map_err(|err| StoreGraftError::Io {
        path: lib_path.display().to_string(),
        detail: err.to_string(),
    })?;
    if n >= ELF_MAGIC.len() && header[..ELF_MAGIC.len()] == ELF_MAGIC {
        if n < ELF_ARCH_SNIFF_BYTES {
            return Err(StoreGraftError::AbiMismatch {
                elf_path: elf_path.to_string(),
                needed: needed_name.to_string(),
                library_path: lib_path.to_path_buf(),
                detail: "truncated ELF header in dependency".to_string(),
            });
        }
        let dep_is_elf64 = match header[4] {
            ELFCLASS64 => true,
            ELFCLASS32 => false,
            other => {
                return Err(StoreGraftError::AbiMismatch {
                    elf_path: elf_path.to_string(),
                    needed: needed_name.to_string(),
                    library_path: lib_path.to_path_buf(),
                    detail: format!("unsupported ELF class {other}"),
                });
            }
        };
        if dep_is_elf64 != expected_is_elf64 {
            return Err(StoreGraftError::AbiMismatch {
                elf_path: elf_path.to_string(),
                needed: needed_name.to_string(),
                library_path: lib_path.to_path_buf(),
                detail: format!(
                    "ELF class mismatch (expected {}, found {})",
                    if expected_is_elf64 { "ELF64" } else { "ELF32" },
                    if dep_is_elf64 { "ELF64" } else { "ELF32" }
                ),
            });
        }
        if header[5] != ELFDATA2LSB {
            return Err(StoreGraftError::AbiMismatch {
                elf_path: elf_path.to_string(),
                needed: needed_name.to_string(),
                library_path: lib_path.to_path_buf(),
                detail: "dependency is not little-endian ELF".to_string(),
            });
        }
        let dep_type = u16::from_le_bytes([header[16], header[17]]);
        if dep_type != ET_DYN && !is_interp {
            return Err(StoreGraftError::AbiMismatch {
                elf_path: elf_path.to_string(),
                needed: needed_name.to_string(),
                library_path: lib_path.to_path_buf(),
                detail: format!("shared library has e_type={dep_type} (expected ET_DYN=3)"),
            });
        }
        let dep_machine = u16::from_le_bytes([header[18], header[19]]);
        if dep_machine != expected_machine {
            return Err(StoreGraftError::AbiMismatch {
                elf_path: elf_path.to_string(),
                needed: needed_name.to_string(),
                library_path: lib_path.to_path_buf(),
                detail: format!("e_machine mismatch (expected {expected_machine}, found {dep_machine})"),
            });
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Pure-Rust ELF64 & ELF32 variable-length rewriter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ElfClass {
    Elf32,
    Elf64,
}

impl ElfClass {
    const fn label(self) -> &'static str {
        match self {
            Self::Elf32 => "ELF32",
            Self::Elf64 => "ELF64",
        }
    }

    const fn ehdr_size(self) -> usize {
        match self {
            Self::Elf32 => ELF32_EHDR_SIZE,
            Self::Elf64 => ELF64_EHDR_SIZE,
        }
    }

    const fn phdr_size(self) -> usize {
        match self {
            Self::Elf32 => ELF32_PHDR_SIZE,
            Self::Elf64 => ELF64_PHDR_SIZE,
        }
    }

    const fn shdr_size(self) -> usize {
        match self {
            Self::Elf32 => ELF32_SHDR_SIZE,
            Self::Elf64 => ELF64_SHDR_SIZE,
        }
    }

    const fn dyn_size(self) -> usize {
        match self {
            Self::Elf32 => ELF32_DYN_SIZE,
            Self::Elf64 => ELF64_DYN_SIZE,
        }
    }

    const fn phdr_align(self) -> u64 {
        match self {
            Self::Elf32 => 4,
            Self::Elf64 => 8,
        }
    }

    fn read_ehdr_ph_fields(self, bytes: &[u8]) -> (u64, usize, usize) {
        match self {
            Self::Elf32 => (
                u64::from(read_u32_le(bytes, 28)),
                usize::from(read_u16_le(bytes, 42)),
                usize::from(read_u16_le(bytes, 44)),
            ),
            Self::Elf64 => {
                (read_u64_le(bytes, 32), usize::from(read_u16_le(bytes, 54)), usize::from(read_u16_le(bytes, 56)))
            }
        }
    }

    fn read_ehdr_sh_fields(self, bytes: &[u8]) -> (u64, usize, usize) {
        match self {
            Self::Elf32 => (
                u64::from(read_u32_le(bytes, 32)),
                usize::from(read_u16_le(bytes, 46)),
                usize::from(read_u16_le(bytes, 48)),
            ),
            Self::Elf64 => {
                (read_u64_le(bytes, 40), usize::from(read_u16_le(bytes, 58)), usize::from(read_u16_le(bytes, 60)))
            }
        }
    }

    fn check_addr(self, val: u64, what: &str, path: &str) -> Result<u64, StoreGraftError> {
        if self == Self::Elf32 && val > u64::from(u32::MAX) {
            return Err(StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: format!("ELF32 {what} ({val:#x}) exceeds 32-bit address space"),
            });
        }
        Ok(val)
    }

    fn write_ehdr_ph(self, bytes: &mut [u8], phoff: u64, phnum: u16, path: &str) -> Result<(), StoreGraftError> {
        match self {
            Self::Elf32 => {
                let phoff32 = u32::try_from(phoff).map_err(|_| StoreGraftError::ElfGraftFailed {
                    path: path.to_string(),
                    detail: "ELF32 e_phoff exceeds u32".to_string(),
                })?;
                write_u32_le(bytes, 28, phoff32);
                write_u16_le(bytes, 44, phnum);
            }
            Self::Elf64 => {
                write_u64_le(bytes, 32, phoff);
                write_u16_le(bytes, 56, phnum);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct ElfPhdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

#[derive(Clone, Debug)]
struct DynamicStrings {
    source_table: &'static str,
    needed: Vec<String>,
    runpath: Option<String>,
    rpath: Option<String>,
}

struct DynamicLayout {
    dyn_off: usize,
    strtab_off: usize,
    strtab_size: usize,
    strtab_entry_idx: usize,
    strsz_entry_idx: usize,
    runpath: Option<(usize, String)>,
    rpath: Option<(usize, String)>,
    needed: Vec<(usize, String)>,
}

struct GraftSegmentPlan<'a> {
    path: &'a str,
    elf_class: ElfClass,
    page_align: u64,
    orig_phdrs: &'a [ElfPhdr],
    orig_interp: Option<(usize, ElfPhdr)>,
    new_interp: Option<&'a str>,
    dyn_info: Option<&'a DynamicLayout>,
    new_runpath: Option<&'a str>,
    new_rpath: Option<&'a str>,
    needed_updates: &'a [(usize, String)],
}

fn graft_elf_bytes_inner(
    elf_bytes: &[u8],
    path: &str,
    ordered_rules: &[(String, String)],
) -> Result<GraftedElfImage, StoreGraftError> {
    let (elf_class, machine, arch_label, page_align) = parse_elf_identity(elf_bytes, path)?;
    let phdrs = parse_program_headers(elf_bytes, elf_class, path)?;
    validate_load_segments(elf_bytes, &phdrs, page_align, path)?;
    let _ = extract_dynamic_from_sections(elf_bytes, elf_class, path)?;

    let (orig_phoff_u64, _, _) = elf_class.read_ehdr_ph_fields(elf_bytes);
    let orig_phoff = usize::try_from(orig_phoff_u64).map_err(|_| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "e_phoff overflow".to_string(),
    })?;

    let orig_interp = match find_interp_phdr(&phdrs, path)? {
        Some((idx, ph)) => Some((idx, ph, read_interp_string(elf_bytes, &ph, elf_class, path)?)),
        None => None,
    };

    let dyn_info = parse_dynamic_layout(elf_bytes, &phdrs, elf_class, path)?;

    let new_interp = orig_interp.as_ref().map(|(_, _, old)| rewrite_single_store_path(old, ordered_rules));
    let orig_runpath = dyn_info.as_ref().and_then(|d| d.runpath.as_ref().map(|(_, s)| s.clone()));
    let new_runpath = orig_runpath.as_ref().map(|old| rewrite_colon_store_list(old, ordered_rules));
    let orig_rpath = dyn_info.as_ref().and_then(|d| d.rpath.as_ref().map(|(_, s)| s.clone()));
    let new_rpath = orig_rpath.as_ref().map(|old| rewrite_colon_store_list(old, ordered_rules));

    let mut needed_updates: Vec<(usize, String)> = Vec::new();
    let mut final_needed: Vec<String> = Vec::new();
    if let Some(ref d) = dyn_info {
        for (entry_idx, old_needed) in &d.needed {
            let rewritten = rewrite_single_store_path(old_needed, ordered_rules);
            if rewritten != *old_needed {
                needed_updates.push((*entry_idx, rewritten.clone()));
            }
            final_needed.push(rewritten);
        }
    }

    let interp_changed = match (&orig_interp, &new_interp) {
        (Some((_, _, old)), Some(new)) => old != new,
        _ => false,
    };
    let runpath_changed = orig_runpath != new_runpath;
    let rpath_changed = orig_rpath != new_rpath;
    let dynstr_changed = runpath_changed || rpath_changed || !needed_updates.is_empty();

    if !interp_changed && !dynstr_changed {
        verify_grafted_elf_structure(elf_bytes, path, ordered_rules)?;
        let blake3_hex = blake3::hash(elf_bytes).to_hex().to_string();
        return Ok(GraftedElfImage {
            bytes: elf_bytes.to_vec(),
            elf_class: elf_class.label(),
            arch: arch_label,
            machine,
            is_elf64: elf_class == ElfClass::Elf64,
            changed: false,
            segment_appended: false,
            orig_interp: orig_interp.map(|(_, _, s)| s),
            new_interp,
            orig_runpath,
            new_runpath,
            orig_rpath,
            new_rpath,
            needed: final_needed,
            blake3_hex,
        });
    }

    let mut out = elf_bytes.to_vec();
    let mut segment_appended = false;

    let interp_fits_in_place = match (&orig_interp, &new_interp) {
        (Some((_, ph, _)), Some(new)) if interp_changed => (new.len() + 1) as u64 <= ph.p_filesz,
        _ => true,
    };

    if interp_changed && interp_fits_in_place && !dynstr_changed {
        let (interp_ph_idx, orig_ph, _) = orig_interp.as_ref().ok_or_else(|| StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "missing PT_INTERP for in-place graft".to_string(),
        })?;
        let new_s = new_interp.as_ref().ok_or_else(|| StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "missing rewritten PT_INTERP string".to_string(),
        })?;
        patch_interp_in_place(&mut out, elf_class, orig_phoff, phdrs.len(), *interp_ph_idx, orig_ph, new_s, path)?;
    } else {
        segment_appended = true;
        let plan = GraftSegmentPlan {
            path,
            elf_class,
            page_align,
            orig_phdrs: &phdrs,
            orig_interp: orig_interp.as_ref().map(|(i, p, _)| (*i, *p)),
            new_interp: if interp_changed { new_interp.as_deref() } else { None },
            dyn_info: dyn_info.as_ref(),
            new_runpath: if runpath_changed { new_runpath.as_deref() } else { None },
            new_rpath: if rpath_changed { new_rpath.as_deref() } else { None },
            needed_updates: &needed_updates,
        };
        apply_appended_graft_segment(&mut out, &plan)?;
    }

    let verified = verify_grafted_elf_structure(&out, path, ordered_rules)?;
    let blake3_hex = blake3::hash(&out).to_hex().to_string();
    Ok(GraftedElfImage {
        bytes: out,
        elf_class: elf_class.label(),
        arch: arch_label,
        machine,
        is_elf64: elf_class == ElfClass::Elf64,
        changed: true,
        segment_appended,
        orig_interp: orig_interp.map(|(_, _, s)| s),
        new_interp: verified.interp,
        orig_runpath,
        new_runpath: verified.runpath,
        orig_rpath,
        new_rpath: verified.rpath,
        needed: verified.needed,
        blake3_hex,
    })
}

struct VerifiedGraftedElf {
    interp: Option<String>,
    runpath: Option<String>,
    rpath: Option<String>,
    needed: Vec<String>,
}

fn verify_grafted_elf_structure(
    elf_bytes: &[u8],
    path: &str,
    ordered_rules: &[(String, String)],
) -> Result<VerifiedGraftedElf, StoreGraftError> {
    let (elf_class, _machine, _arch, page_align) = parse_elf_identity(elf_bytes, path)?;
    let phdrs = parse_program_headers(elf_bytes, elf_class, path)?;
    validate_load_segments(elf_bytes, &phdrs, page_align, path)?;

    let interp = match find_interp_phdr(&phdrs, path)? {
        Some((_, ph)) => Some(read_interp_string(elf_bytes, &ph, elf_class, path)?),
        None => None,
    };
    let dyn_phdr = extract_dynamic_from_phdrs(elf_bytes, &phdrs, elf_class, path)?;
    let dyn_shdr = extract_dynamic_from_sections(elf_bytes, elf_class, path)?;

    if let Some(ref val) = interp
        && let Some(old) = path_matches_replaced_old(val, ordered_rules)
    {
        return Err(StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: format!("residual replaced store path '{old}' remains in PT_INTERP '{val}'"),
        });
    }
    check_dynamic_strings_clean(&dyn_phdr, path, ordered_rules)?;
    if let Some(ref shdr_dyn) = dyn_shdr {
        check_dynamic_strings_clean(shdr_dyn, path, ordered_rules)?;
    }

    Ok(VerifiedGraftedElf {
        interp,
        runpath: dyn_phdr.runpath,
        rpath: dyn_phdr.rpath,
        needed: dyn_phdr.needed,
    })
}

fn check_dynamic_strings_clean(
    dyn_strings: &DynamicStrings,
    path: &str,
    ordered_rules: &[(String, String)],
) -> Result<(), StoreGraftError> {
    let src = dyn_strings.source_table;
    if let Some(ref rp) = dyn_strings.runpath {
        for part in rp.split(':') {
            if let Some(old) = path_matches_replaced_old(part, ordered_rules) {
                return Err(StoreGraftError::ElfGraftFailed {
                    path: path.to_string(),
                    detail: format!("residual replaced store path '{old}' remains in {src} DT_RUNPATH '{rp}'"),
                });
            }
        }
    }
    if let Some(ref rp) = dyn_strings.rpath {
        for part in rp.split(':') {
            if let Some(old) = path_matches_replaced_old(part, ordered_rules) {
                return Err(StoreGraftError::ElfGraftFailed {
                    path: path.to_string(),
                    detail: format!("residual replaced store path '{old}' remains in {src} DT_RPATH '{rp}'"),
                });
            }
        }
    }
    for needed in &dyn_strings.needed {
        if let Some(old) = path_matches_replaced_old(needed, ordered_rules) {
            return Err(StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: format!("residual replaced store path '{old}' remains in {src} DT_NEEDED '{needed}'"),
            });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn patch_interp_in_place(
    out: &mut [u8],
    elf_class: ElfClass,
    orig_phoff: usize,
    phnum: usize,
    interp_ph_idx: usize,
    orig_ph: &ElfPhdr,
    new_s: &str,
    path: &str,
) -> Result<(), StoreGraftError> {
    let new_len = new_s.len().checked_add(1).ok_or_else(|| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "PT_INTERP length overflow".to_string(),
    })?;
    let off = usize::try_from(orig_ph.p_offset).map_err(|_| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "PT_INTERP offset overflow".to_string(),
    })?;
    let orig_sz = usize::try_from(orig_ph.p_filesz).map_err(|_| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "PT_INTERP size overflow".to_string(),
    })?;
    let interp_end = off.checked_add(orig_sz).ok_or_else(|| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "PT_INTERP end overflow".to_string(),
    })?;
    if interp_end > out.len() || new_s.len() > orig_sz {
        return Err(StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "PT_INTERP in-place rewrite exceeds file bounds".to_string(),
        });
    }
    let phdr_size = elf_class.phdr_size();
    let ph_table_end =
        orig_phoff
            .checked_add(phnum.saturating_mul(phdr_size))
            .ok_or_else(|| StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: "program header table end overflow".to_string(),
            })?;
    if off < elf_class.ehdr_size() || (off < ph_table_end && orig_phoff < interp_end) {
        return Err(StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "PT_INTERP overlaps ELF header or program header table".to_string(),
        });
    }
    let ph_base = orig_phoff
        .checked_add(interp_ph_idx.checked_mul(phdr_size).ok_or_else(|| StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "PT_INTERP phdr index overflow".to_string(),
        })?)
        .ok_or_else(|| StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "PT_INTERP phdr offset overflow".to_string(),
        })?;
    if ph_base.saturating_add(phdr_size) > out.len() {
        return Err(StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "PT_INTERP program header out of bounds".to_string(),
        });
    }
    out[off..off + new_s.len()].copy_from_slice(new_s.as_bytes());
    for byte in &mut out[off + new_s.len()..interp_end] {
        *byte = 0;
    }
    match elf_class {
        ElfClass::Elf32 => {
            let new_len32 = u32::try_from(new_len).map_err(|_| StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: "ELF32 PT_INTERP length exceeds u32".to_string(),
            })?;
            write_u32_le(out, ph_base + 16, new_len32);
            write_u32_le(out, ph_base + 20, new_len32);
        }
        ElfClass::Elf64 => {
            write_u64_le(out, ph_base + 32, new_len as u64);
            write_u64_le(out, ph_base + 40, new_len as u64);
        }
    }
    patch_interp_section_header(
        out,
        elf_class,
        orig_ph.p_offset,
        orig_ph.p_vaddr,
        orig_ph.p_offset,
        new_len as u64,
        path,
    )
}

fn apply_appended_graft_segment(out: &mut Vec<u8>, plan: &GraftSegmentPlan<'_>) -> Result<(), StoreGraftError> {
    let GraftSegmentPlan {
        path,
        elf_class,
        page_align,
        orig_phdrs,
        orig_interp,
        new_interp,
        dyn_info,
        new_runpath,
        new_rpath,
        needed_updates,
    } = *plan;
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };

    let phdr_size = elf_class.phdr_size();
    let new_phnum = orig_phdrs.len().checked_add(1).ok_or_else(|| err("program header count overflow".to_string()))?;
    if new_phnum > MAX_PROGRAMS || new_phnum > usize::from(u16::MAX) {
        return Err(err(format!("program header count {new_phnum} exceeds ELF limit")));
    }

    let mut max_vaddr_end: Option<u64> = None;
    for ph in orig_phdrs {
        if ph.p_type == PT_LOAD {
            let end =
                ph.p_vaddr.checked_add(ph.p_memsz).ok_or_else(|| err("PT_LOAD vaddr span overflow".to_string()))?;
            max_vaddr_end = Some(max_vaddr_end.map_or(end, |cur| cur.max(end)));
        }
    }
    let max_vaddr_end = max_vaddr_end.ok_or_else(|| err("ELF binary has no PT_LOAD segments".to_string()))?;

    // Zero-materialize any earlier `.bss` segment (`p_memsz > p_filesz`) so Linux < 6.7
    // `binfmt_elf.c` still maps `.bss` cleanly when a higher file-backed PT_LOAD is appended.
    let mut tail_cursor = out.len() as u64;
    let mut total_bss_gap: u64 = 0;
    let mut bss_relocs: Vec<(usize, ElfPhdr, u64, u64)> = Vec::new();
    for (idx, ph) in orig_phdrs.iter().enumerate() {
        if ph.p_type == PT_LOAD && ph.p_memsz > ph.p_filesz {
            let bss_gap = ph.p_memsz - ph.p_filesz;
            total_bss_gap =
                total_bss_gap.checked_add(bss_gap).ok_or_else(|| err("PT_LOAD .bss size overflow".to_string()))?;
            if total_bss_gap > MAX_BSS_MATERIALIZE_BYTES {
                return Err(err(format!(
                    "PT_LOAD .bss zero-materialization ({total_bss_gap} bytes) exceeds limit {MAX_BSS_MATERIALIZE_BYTES}"
                )));
            }
            let mat_align = if ph.p_align > 1 && ph.p_align <= MAX_PRESERVED_LOAD_ALIGN {
                ph.p_align.max(page_align)
            } else {
                page_align
            };
            let page_base = align_up_u64(tail_cursor, mat_align, path)?;
            let new_bss_off = page_base
                .checked_add(ph.p_vaddr % mat_align)
                .ok_or_else(|| err("relocated .bss offset overflow".to_string()))?;
            tail_cursor =
                new_bss_off.checked_add(ph.p_memsz).ok_or_else(|| err("relocated .bss end overflow".to_string()))?;
            bss_relocs.push((idx, *ph, new_bss_off, mat_align));
        }
    }

    let new_seg_off = align_up_u64(tail_cursor, page_align, path)?;
    let new_seg_vaddr = align_up_u64(max_vaddr_end, page_align, path)?;

    let phdr_table_size = (new_phnum as u64)
        .checked_mul(phdr_size as u64)
        .ok_or_else(|| err("program header table size overflow".to_string()))?;
    let mut cursor = align_up_u64(phdr_table_size, 16, path)?;

    let interp_placement = if let Some(s) = new_interp {
        let mut bytes = Vec::with_capacity(s.len() + 1);
        bytes.extend_from_slice(s.as_bytes());
        bytes.push(0);
        if bytes.len() > MAX_INTERP_BYTES {
            return Err(err(format!(
                "rewritten PT_INTERP exceeds maximum size ({} > {MAX_INTERP_BYTES})",
                bytes.len()
            )));
        }
        let rel = cursor;
        cursor = align_up_u64(
            cursor
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| err("appended segment cursor overflow".to_string()))?,
            16,
            path,
        )?;
        Some((rel, bytes))
    } else {
        None
    };

    let mut new_runpath_off: Option<u64> = None;
    let mut new_rpath_off: Option<u64> = None;
    let mut new_needed_offs: Vec<(usize, u64)> = Vec::with_capacity(needed_updates.len());

    let dynstr_placement = if new_runpath.is_some() || new_rpath.is_some() || !needed_updates.is_empty() {
        let d = dyn_info.ok_or_else(|| err("missing PT_DYNAMIC layout for .dynstr graft".to_string()))?;
        let orig_end =
            d.strtab_off.checked_add(d.strtab_size).ok_or_else(|| err("DT_STRTAB end overflow".to_string()))?;
        if orig_end > out.len() {
            return Err(err("DT_STRTAB out of file bounds".to_string()));
        }
        let mut new_dynstr = out[d.strtab_off..orig_end].to_vec();
        if let Some(rp) = new_runpath {
            let off = new_dynstr.len() as u64;
            new_dynstr.extend_from_slice(rp.as_bytes());
            new_dynstr.push(0);
            new_runpath_off = Some(off);
        }
        if let Some(rp) = new_rpath {
            let off = new_dynstr.len() as u64;
            new_dynstr.extend_from_slice(rp.as_bytes());
            new_dynstr.push(0);
            new_rpath_off = Some(off);
        }
        for (entry_idx, needed_str) in needed_updates {
            let off = new_dynstr.len() as u64;
            new_dynstr.extend_from_slice(needed_str.as_bytes());
            new_dynstr.push(0);
            new_needed_offs.push((*entry_idx, off));
        }
        if new_dynstr.len() > MAX_DYNSTR_BYTES {
            return Err(err(format!("expanded .dynstr exceeds limit ({} > {MAX_DYNSTR_BYTES})", new_dynstr.len())));
        }
        let rel = cursor;
        cursor = align_up_u64(
            cursor
                .checked_add(new_dynstr.len() as u64)
                .ok_or_else(|| err("appended .dynstr cursor overflow".to_string()))?,
            16,
            path,
        )?;
        Some((rel, new_dynstr))
    } else {
        None
    };

    let new_seg_size = cursor;
    let total_len_u64 = elf_class.check_addr(
        new_seg_off
            .checked_add(new_seg_size)
            .ok_or_else(|| err("grafted ELF file size overflow".to_string()))?,
        "file size",
        path,
    )?;
    let total_len = usize::try_from(total_len_u64).map_err(|_| err("grafted ELF size exceeds usize".to_string()))?;
    elf_class.check_addr(
        new_seg_vaddr
            .checked_add(new_seg_size)
            .ok_or_else(|| err("grafted ELF vaddr span overflow".to_string()))?,
        "virtual address span",
        path,
    )?;

    let mut updated_phdrs: Vec<ElfPhdr> = orig_phdrs.to_vec();
    for ph in &mut updated_phdrs {
        if ph.p_type == PT_PHDR {
            ph.p_offset = new_seg_off;
            ph.p_vaddr = new_seg_vaddr;
            ph.p_paddr = new_seg_vaddr;
            ph.p_filesz = phdr_table_size;
            ph.p_memsz = phdr_table_size;
            ph.p_align = elf_class.phdr_align();
        }
    }

    if let (Some((interp_idx, orig_interp_ph)), Some((interp_rel, interp_bytes))) = (orig_interp, &interp_placement) {
        let interp_off = new_seg_off
            .checked_add(*interp_rel)
            .ok_or_else(|| err("grafted PT_INTERP file offset overflow".to_string()))?;
        let interp_vaddr = new_seg_vaddr
            .checked_add(*interp_rel)
            .ok_or_else(|| err("grafted PT_INTERP vaddr overflow".to_string()))?;
        let interp_len = interp_bytes.len() as u64;
        let ph = &mut updated_phdrs[interp_idx];
        ph.p_offset = interp_off;
        ph.p_vaddr = interp_vaddr;
        ph.p_paddr = interp_vaddr;
        ph.p_filesz = interp_len;
        ph.p_memsz = interp_len;
        ph.p_align = 1;
        patch_interp_section_header(
            out,
            elf_class,
            orig_interp_ph.p_offset,
            interp_vaddr,
            interp_off,
            interp_len,
            path,
        )?;
    }

    out.resize(total_len, 0);

    let mut effective_dyn_off = dyn_info.map(|d| d.dyn_off);
    for &(bss_ph_idx, orig_bss_ph, new_bss_off, mat_align) in &bss_relocs {
        let src_off = usize::try_from(orig_bss_ph.p_offset)
            .map_err(|_| err("PT_LOAD .bss source offset overflow".to_string()))?;
        let src_len =
            usize::try_from(orig_bss_ph.p_filesz).map_err(|_| err("PT_LOAD .bss source size overflow".to_string()))?;
        let dst_off = usize::try_from(new_bss_off).map_err(|_| err("PT_LOAD .bss dest offset overflow".to_string()))?;
        if src_len > 0 {
            out.copy_within(src_off..src_off + src_len, dst_off);
        }
        let seg_ph = &mut updated_phdrs[bss_ph_idx];
        seg_ph.p_offset = new_bss_off;
        seg_ph.p_filesz = orig_bss_ph.p_memsz;
        if orig_bss_ph.p_align > MAX_PRESERVED_LOAD_ALIGN {
            seg_ph.p_align = mat_align;
        }
        let orig_vaddr_file_end = orig_bss_ph
            .p_vaddr
            .checked_add(orig_bss_ph.p_filesz)
            .ok_or_else(|| err("PT_LOAD .bss vaddr span overflow".to_string()))?;
        for (idx, ph) in updated_phdrs.iter_mut().enumerate() {
            if idx == bss_ph_idx || ph.p_type == PT_LOAD || ph.p_type == PT_PHDR {
                continue;
            }
            if ph.p_type == PT_INTERP && interp_placement.is_some() {
                continue;
            }
            if ph.p_filesz > 0
                && ph.p_vaddr >= orig_bss_ph.p_vaddr
                && let Some(ph_vaddr_end) = ph.p_vaddr.checked_add(ph.p_filesz)
                && ph_vaddr_end <= orig_vaddr_file_end
            {
                let delta = ph.p_vaddr - orig_bss_ph.p_vaddr;
                if let Some(expected_off) = orig_bss_ph.p_offset.checked_add(delta)
                    && ph.p_offset == expected_off
                {
                    let shifted_off = new_bss_off
                        .checked_add(delta)
                        .ok_or_else(|| err("relocated phdr offset overflow".to_string()))?;
                    ph.p_offset = shifted_off;
                    if ph.p_type == PT_DYNAMIC {
                        effective_dyn_off = Some(
                            usize::try_from(shifted_off)
                                .map_err(|_| err("relocated PT_DYNAMIC offset overflow".to_string()))?,
                        );
                    }
                }
            }
        }
        patch_relocated_bss_section_headers(out, elf_class, &orig_bss_ph, new_bss_off, path)?;
    }

    updated_phdrs.push(ElfPhdr {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: new_seg_off,
        p_vaddr: new_seg_vaddr,
        p_paddr: new_seg_vaddr,
        p_filesz: new_seg_size,
        p_memsz: new_seg_size,
        p_align: page_align,
    });

    let seg_off_usize = usize::try_from(new_seg_off).map_err(|_| err("segment offset overflow".to_string()))?;
    for (idx, ph) in updated_phdrs.iter().enumerate() {
        write_phdr(out, elf_class, seg_off_usize + idx * phdr_size, ph, path)?;
    }

    if let Some((interp_rel, interp_bytes)) = &interp_placement {
        let interp_rel_usize = usize::try_from(*interp_rel).map_err(|_| err("interp rel overflow".to_string()))?;
        let dst = seg_off_usize
            .checked_add(interp_rel_usize)
            .ok_or_else(|| err("interp write offset overflow".to_string()))?;
        out[dst..dst + interp_bytes.len()].copy_from_slice(interp_bytes);
    }

    if let (Some(d), Some((dynstr_rel, new_dynstr))) = (dyn_info, &dynstr_placement) {
        let dynstr_off = new_seg_off
            .checked_add(*dynstr_rel)
            .ok_or_else(|| err("grafted .dynstr offset overflow".to_string()))?;
        let dynstr_vaddr = new_seg_vaddr
            .checked_add(*dynstr_rel)
            .ok_or_else(|| err("grafted .dynstr vaddr overflow".to_string()))?;
        let dst = usize::try_from(dynstr_off).map_err(|_| err("dynstr offset overflow".to_string()))?;
        out[dst..dst + new_dynstr.len()].copy_from_slice(new_dynstr);

        let target_dyn_off = effective_dyn_off.unwrap_or(d.dyn_off);
        write_dyn_val(out, elf_class, target_dyn_off, d.strtab_entry_idx, dynstr_vaddr, path)?;
        write_dyn_val(out, elf_class, target_dyn_off, d.strsz_entry_idx, new_dynstr.len() as u64, path)?;
        if let (Some((idx, _)), Some(off)) = (&d.runpath, new_runpath_off) {
            write_dyn_val(out, elf_class, target_dyn_off, *idx, off, path)?;
        }
        if let (Some((idx, _)), Some(off)) = (&d.rpath, new_rpath_off) {
            write_dyn_val(out, elf_class, target_dyn_off, *idx, off, path)?;
        }
        for (entry_idx, off) in &new_needed_offs {
            write_dyn_val(out, elf_class, target_dyn_off, *entry_idx, *off, path)?;
        }
        patch_dynstr_section_header(out, elf_class, dynstr_vaddr, dynstr_off, new_dynstr.len() as u64, path)?;
    }

    let new_phnum_u16 = u16::try_from(new_phnum).map_err(|_| err("new e_phnum exceeds u16".to_string()))?;
    elf_class.write_ehdr_ph(out, new_seg_off, new_phnum_u16, path)?;
    Ok(())
}

fn parse_elf_identity(bytes: &[u8], path: &str) -> Result<(ElfClass, u16, &'static str, u64), StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    if bytes.len() < ELF32_EHDR_SIZE {
        return Err(err("ELF image truncated before 52-byte header".to_string()));
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err(err("not an ELF binary (invalid magic)".to_string()));
    }
    let elf_class = match bytes[4] {
        ELFCLASS32 => ElfClass::Elf32,
        ELFCLASS64 => ElfClass::Elf64,
        other => {
            return Err(err(format!("unsupported ELF class {other} (expected ELFCLASS32=1 or ELFCLASS64=2)")));
        }
    };
    if bytes.len() < elf_class.ehdr_size() {
        return Err(err(format!("ELF image truncated before {}-byte header", elf_class.ehdr_size())));
    }
    if bytes[5] != ELFDATA2LSB {
        return Err(err(format!("unsupported ELF endianness {} (expected little-endian)", bytes[5])));
    }
    let e_type = read_u16_le(bytes, 16);
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(err(format!("unsupported ELF object type {e_type} (expected ET_EXEC=2 or ET_DYN=3)")));
    }
    let e_machine = read_u16_le(bytes, 18);
    match (elf_class, e_machine) {
        (ElfClass::Elf64, EM_X86_64) => Ok((ElfClass::Elf64, EM_X86_64, "x86_64", 0x1000)),
        (ElfClass::Elf64, EM_AARCH64) => Ok((ElfClass::Elf64, EM_AARCH64, "aarch64", 0x1_0000)),
        (ElfClass::Elf32, EM_386) => Ok((ElfClass::Elf32, EM_386, "i386", 0x1000)),
        (_, other) => Err(err(format!("unsupported ELF machine architecture {other}"))),
    }
}

fn parse_program_headers(bytes: &[u8], elf_class: ElfClass, path: &str) -> Result<Vec<ElfPhdr>, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let ehdr_size = elf_class.ehdr_size();
    let phdr_size = elf_class.phdr_size();
    let (phoff_u64, phentsize, phnum) = elf_class.read_ehdr_ph_fields(bytes);
    if phoff_u64 != 0 && phoff_u64 < ehdr_size as u64 {
        return Err(err(format!("ELF e_phoff {phoff_u64} overlaps ELF header")));
    }
    let phoff = usize::try_from(phoff_u64).map_err(|_| err("e_phoff overflow".to_string()))?;
    if phnum == 0 {
        if phoff != 0 {
            return Err(err("non-zero e_phoff with e_phnum == 0".to_string()));
        }
        return Ok(Vec::new());
    }
    if phoff == 0 || phentsize != phdr_size || phnum > MAX_PROGRAMS {
        return Err(err(format!(
            "invalid ELF program header table (phoff={phoff}, phentsize={phentsize}, phnum={phnum})"
        )));
    }
    let ph_end = phoff
        .checked_add(phnum.saturating_mul(phdr_size))
        .ok_or_else(|| err("program header table overflow".to_string()))?;
    if ph_end > bytes.len() {
        return Err(err("ELF program header table truncated".to_string()));
    }
    let mut phdrs = Vec::with_capacity(phnum);
    for idx in 0..phnum {
        let base = phoff + idx * phdr_size;
        let ph = match elf_class {
            ElfClass::Elf32 => ElfPhdr {
                p_type: read_u32_le(bytes, base),
                p_offset: u64::from(read_u32_le(bytes, base + 4)),
                p_vaddr: u64::from(read_u32_le(bytes, base + 8)),
                p_paddr: u64::from(read_u32_le(bytes, base + 12)),
                p_filesz: u64::from(read_u32_le(bytes, base + 16)),
                p_memsz: u64::from(read_u32_le(bytes, base + 20)),
                p_flags: read_u32_le(bytes, base + 24),
                p_align: u64::from(read_u32_le(bytes, base + 28)),
            },
            ElfClass::Elf64 => ElfPhdr {
                p_type: read_u32_le(bytes, base),
                p_flags: read_u32_le(bytes, base + 4),
                p_offset: read_u64_le(bytes, base + 8),
                p_vaddr: read_u64_le(bytes, base + 16),
                p_paddr: read_u64_le(bytes, base + 24),
                p_filesz: read_u64_le(bytes, base + 32),
                p_memsz: read_u64_le(bytes, base + 40),
                p_align: read_u64_le(bytes, base + 48),
            },
        };
        phdrs.push(ph);
    }
    Ok(phdrs)
}

fn validate_load_segments(
    elf_bytes: &[u8],
    phdrs: &[ElfPhdr],
    page_align: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let mut load_count = 0usize;
    let mut load_spans: Vec<(u64, u64, u64, u64, u64)> = Vec::new();
    for ph in phdrs {
        if ph.p_type != PT_LOAD {
            continue;
        }
        load_count += 1;
        if ph.p_filesz > ph.p_memsz {
            return Err(err(format!("PT_LOAD p_filesz ({}) > p_memsz ({})", ph.p_filesz, ph.p_memsz)));
        }
        let file_end =
            ph.p_offset.checked_add(ph.p_filesz).ok_or_else(|| err("PT_LOAD file span overflow".to_string()))?;
        if file_end > elf_bytes.len() as u64 {
            return Err(err(format!("PT_LOAD exceeds file size ({file_end} > {})", elf_bytes.len())));
        }
        let vaddr_end =
            ph.p_vaddr.checked_add(ph.p_memsz).ok_or_else(|| err("PT_LOAD vaddr span overflow".to_string()))?;
        if ph.p_align > 1 {
            if !ph.p_align.is_power_of_two() {
                return Err(err(format!("PT_LOAD non-power-of-two p_align ({:#x})", ph.p_align)));
            }
            if (ph.p_vaddr % ph.p_align) != (ph.p_offset % ph.p_align)
                || (ph.p_vaddr % 0x1000) != (ph.p_offset % 0x1000)
            {
                return Err(err(format!(
                    "PT_LOAD violates page congruence (vaddr={:#x}, offset={:#x}, align={:#x})",
                    ph.p_vaddr, ph.p_offset, ph.p_align
                )));
            }
        } else if (ph.p_vaddr % page_align) != (ph.p_offset % page_align) {
            return Err(err(format!(
                "PT_LOAD violates page congruence (vaddr={:#x}, offset={:#x}, page_align={:#x})",
                ph.p_vaddr, ph.p_offset, page_align
            )));
        }
        if ph.p_memsz > 0 {
            let _ = align_up_u64(vaddr_end, 0x1000, path)?;
            load_spans.push((ph.p_vaddr, vaddr_end, ph.p_offset, ph.p_filesz, ph.p_align));
        }
    }
    if load_count == 0 {
        return Err(err("ELF binary has no PT_LOAD segments".to_string()));
    }
    load_spans.sort_unstable_by_key(|&(start, end, _, _, _)| (start, end));
    for pair in load_spans.windows(2) {
        let (a_start, a_end, a_off, a_filesz, a_align) = pair[0];
        let (b_start, b_end, b_off, b_filesz, b_align) = pair[1];
        if b_start < a_end {
            return Err(err(format!(
                "PT_LOAD segments overlap in virtual address space ([{a_start:#x}, {a_end:#x}) vs [{b_start:#x}, {b_end:#x}))"
            )));
        }
        let check_page = if page_align > 0x1000
            && (a_align <= 1 || a_align >= page_align)
            && (b_align <= 1 || b_align >= page_align)
        {
            page_align
        } else {
            0x1000
        };
        let a_pend = align_up_u64(a_end, check_page, path)?;
        let b_pstart = b_start - (b_start % check_page);
        if b_pstart < a_pend {
            let a_slide = a_start.wrapping_sub(a_off);
            let b_slide = b_start.wrapping_sub(b_off);
            let a_has_bss = a_end - a_start != a_filesz;
            let b_has_bss = b_end - b_start != b_filesz;
            if a_slide != b_slide || a_has_bss || b_has_bss {
                return Err(err(format!(
                    "PT_LOAD segments conflict on shared virtual page ([{a_start:#x}, {a_end:#x}) vs [{b_start:#x}, {b_end:#x}))"
                )));
            }
        }
    }
    Ok(())
}

fn find_interp_phdr(phdrs: &[ElfPhdr], path: &str) -> Result<Option<(usize, ElfPhdr)>, StoreGraftError> {
    let mut found = None;
    for (idx, ph) in phdrs.iter().enumerate() {
        if ph.p_type == PT_INTERP {
            if found.is_some() {
                return Err(StoreGraftError::ElfGraftFailed {
                    path: path.to_string(),
                    detail: "duplicate PT_INTERP program headers".to_string(),
                });
            }
            found = Some((idx, *ph));
        }
    }
    Ok(found)
}

fn read_interp_string(bytes: &[u8], ph: &ElfPhdr, elf_class: ElfClass, path: &str) -> Result<String, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let off = usize::try_from(ph.p_offset).map_err(|_| err("PT_INTERP offset overflow".to_string()))?;
    let sz = usize::try_from(ph.p_filesz).map_err(|_| err("PT_INTERP size overflow".to_string()))?;
    if sz == 0 || sz > MAX_INTERP_BYTES {
        return Err(err(format!("invalid PT_INTERP length {sz}")));
    }
    let end = off.checked_add(sz).ok_or_else(|| err("PT_INTERP end overflow".to_string()))?;
    if end > bytes.len() || off < elf_class.ehdr_size() {
        return Err(err("PT_INTERP out of bounds".to_string()));
    }
    let raw = &bytes[off..end];
    let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8(raw[..nul].to_vec()).map_err(|_| err("PT_INTERP contains non-UTF-8 bytes".to_string()))
}

fn map_vaddr_range_to_offset(phdrs: &[ElfPhdr], vaddr: u64, len: u64) -> Option<usize> {
    let req_end = vaddr.checked_add(len)?;
    let mut matched = None;
    for ph in phdrs {
        if ph.p_type != PT_LOAD {
            continue;
        }
        let seg_file_end = ph.p_vaddr.checked_add(ph.p_filesz)?;
        let fits = if len == 0 {
            vaddr >= ph.p_vaddr && vaddr < seg_file_end
        } else {
            vaddr >= ph.p_vaddr && req_end <= seg_file_end
        };
        if fits {
            let delta = vaddr - ph.p_vaddr;
            let file_off = ph.p_offset.checked_add(delta)?;
            let file_end = file_off.checked_add(len)?;
            let _ = usize::try_from(file_end).ok()?;
            let off_usize = usize::try_from(file_off).ok()?;
            if matched.is_some() {
                return None;
            }
            matched = Some(off_usize);
        }
    }
    matched
}

struct RawDynamicEntries {
    strtab: Option<(usize, u64)>,
    strsz: Option<(usize, usize)>,
    runpath: Option<(usize, usize)>,
    rpath: Option<(usize, usize)>,
    needed: Vec<(usize, usize)>,
    non_null_entries: usize,
}

fn scan_dynamic_table(
    dyn_slice: &[u8],
    elf_class: ElfClass,
    source_table: &'static str,
    path: &str,
) -> Result<RawDynamicEntries, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let mut strtab = None;
    let mut strsz = None;
    let mut runpath = None;
    let mut rpath = None;
    let mut needed = Vec::new();
    let mut non_null_entries = 0usize;
    let mut saw_dt_null = false;

    for (idx, chunk) in dyn_slice.chunks_exact(elf_class.dyn_size()).enumerate() {
        let (tag, val) = match elf_class {
            ElfClass::Elf32 => (u64::from(read_u32_le(chunk, 0)), u64::from(read_u32_le(chunk, 4))),
            ElfClass::Elf64 => (read_u64_le(chunk, 0), read_u64_le(chunk, 8)),
        };
        if tag == DT_NULL {
            saw_dt_null = true;
            break;
        }
        non_null_entries += 1;
        if non_null_entries >= MAX_DYNAMIC_ENTRIES {
            return Err(err(format!("{source_table} reached {MAX_DYNAMIC_ENTRIES} entries without DT_NULL")));
        }
        match tag {
            DT_STRTAB => {
                if strtab.is_some() {
                    return Err(err(format!("{source_table} duplicate DT_STRTAB")));
                }
                strtab = Some((idx, val));
            }
            DT_STRSZ => {
                if strsz.is_some() {
                    return Err(err(format!("{source_table} duplicate DT_STRSZ")));
                }
                let sz = usize::try_from(val).map_err(|_| err(format!("{source_table} DT_STRSZ overflow")))?;
                strsz = Some((idx, sz));
            }
            DT_RUNPATH => {
                if runpath.is_some() {
                    return Err(err(format!("{source_table} duplicate DT_RUNPATH")));
                }
                let off = usize::try_from(val).map_err(|_| err(format!("{source_table} DT_RUNPATH overflow")))?;
                runpath = Some((idx, off));
            }
            DT_RPATH => {
                if rpath.is_some() {
                    return Err(err(format!("{source_table} duplicate DT_RPATH")));
                }
                let off = usize::try_from(val).map_err(|_| err(format!("{source_table} DT_RPATH overflow")))?;
                rpath = Some((idx, off));
            }
            DT_NEEDED => {
                let off = usize::try_from(val).map_err(|_| err(format!("{source_table} DT_NEEDED overflow")))?;
                needed.push((idx, off));
            }
            _ => {}
        }
    }

    if !saw_dt_null {
        return Err(err(format!("{source_table} missing DT_NULL terminator")));
    }

    Ok(RawDynamicEntries {
        strtab,
        strsz,
        runpath,
        rpath,
        needed,
        non_null_entries,
    })
}

fn require_strtab_pair(
    raw: &RawDynamicEntries,
    source_table: &'static str,
    path: &str,
) -> Result<Option<((usize, u64), (usize, usize))>, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let has_string_ref = raw.runpath.is_some() || raw.rpath.is_some() || !raw.needed.is_empty();
    match (raw.strtab, raw.strsz) {
        (Some(st), Some(sz)) => Ok(Some((st, sz))),
        (None, None) if !has_string_ref && raw.non_null_entries == 0 => Ok(None),
        _ => Err(err(format!("{source_table} missing matching DT_STRTAB/DT_STRSZ pair"))),
    }
}

fn parse_dynamic_layout(
    bytes: &[u8],
    phdrs: &[ElfPhdr],
    elf_class: ElfClass,
    path: &str,
) -> Result<Option<DynamicLayout>, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let mut dyn_ph = None;
    for ph in phdrs {
        if ph.p_type == PT_DYNAMIC {
            if dyn_ph.is_some() {
                return Err(err("duplicate PT_DYNAMIC program headers".to_string()));
            }
            dyn_ph = Some(*ph);
        }
    }
    let Some(dyn_ph) = dyn_ph else {
        return Ok(None);
    };
    let dyn_off = usize::try_from(dyn_ph.p_offset).map_err(|_| err("PT_DYNAMIC offset overflow".to_string()))?;
    let dyn_size = usize::try_from(dyn_ph.p_filesz).map_err(|_| err("PT_DYNAMIC size overflow".to_string()))?;
    let dyn_end = dyn_off.checked_add(dyn_size).ok_or_else(|| err("PT_DYNAMIC span overflow".to_string()))?;
    if dyn_end > bytes.len() || dyn_ph.p_filesz == 0 {
        return Err(err("PT_DYNAMIC truncated or empty".to_string()));
    }
    let mapped_dyn_off = map_vaddr_range_to_offset(phdrs, dyn_ph.p_vaddr, dyn_ph.p_filesz)
        .ok_or_else(|| err("PT_DYNAMIC does not map inside a single PT_LOAD".to_string()))?;
    if mapped_dyn_off != dyn_off {
        return Err(err("PT_DYNAMIC offset disagrees with PT_LOAD vaddr mapping".to_string()));
    }

    let raw = scan_dynamic_table(&bytes[dyn_off..dyn_end], elf_class, "PT_DYNAMIC", path)?;
    let Some(((strtab_entry_idx, vaddr), (strsz_entry_idx, strtab_size))) =
        require_strtab_pair(&raw, "PT_DYNAMIC", path)?
    else {
        return Ok(None);
    };
    if strtab_size > MAX_DYNSTR_BYTES {
        return Err(err(format!("DT_STRSZ ({strtab_size}) exceeds limit {MAX_DYNSTR_BYTES}")));
    }
    let strtab_off = map_vaddr_range_to_offset(phdrs, vaddr, strtab_size as u64)
        .ok_or_else(|| err("unable to map DT_STRTAB through a single PT_LOAD".to_string()))?;
    let strtab_end = strtab_off.checked_add(strtab_size).ok_or_else(|| err("DT_STRTAB end overflow".to_string()))?;
    if strtab_end > bytes.len() {
        return Err(err("DT_STRTAB truncated".to_string()));
    }
    let strtab = &bytes[strtab_off..strtab_end];

    let runpath = match raw.runpath {
        Some((idx, off)) => Some((idx, read_c_string(strtab, off, path)?)),
        None => None,
    };
    let rpath = match raw.rpath {
        Some((idx, off)) => Some((idx, read_c_string(strtab, off, path)?)),
        None => None,
    };
    let mut needed = Vec::with_capacity(raw.needed.len());
    for (idx, off) in raw.needed {
        needed.push((idx, read_c_string(strtab, off, path)?));
    }

    Ok(Some(DynamicLayout {
        dyn_off,
        strtab_off,
        strtab_size,
        strtab_entry_idx,
        strsz_entry_idx,
        runpath,
        rpath,
        needed,
    }))
}

fn extract_dynamic_from_phdrs(
    bytes: &[u8],
    phdrs: &[ElfPhdr],
    elf_class: ElfClass,
    path: &str,
) -> Result<DynamicStrings, StoreGraftError> {
    let Some(layout) = parse_dynamic_layout(bytes, phdrs, elf_class, path)? else {
        return Ok(DynamicStrings {
            source_table: "PT_DYNAMIC",
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        });
    };
    Ok(DynamicStrings {
        source_table: "PT_DYNAMIC",
        needed: layout.needed.into_iter().map(|(_, s)| s).collect(),
        runpath: layout.runpath.map(|(_, s)| s),
        rpath: layout.rpath.map(|(_, s)| s),
    })
}

fn extract_dynamic_from_sections(
    bytes: &[u8],
    elf_class: ElfClass,
    path: &str,
) -> Result<Option<DynamicStrings>, StoreGraftError> {
    let err = |detail: String| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail,
    };
    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    if shoff_u64 == 0 && shnum == 0 {
        return Ok(None);
    }
    if shnum == 0 || shoff_u64 < ehdr_size as u64 || shentsize != shdr_size || shnum > MAX_SECTIONS {
        return Err(err("invalid ELF section header table".to_string()));
    }
    let shoff = usize::try_from(shoff_u64).map_err(|_| err("e_shoff overflow".to_string()))?;
    let sh_end = shoff
        .checked_add(shnum.saturating_mul(shdr_size))
        .ok_or_else(|| err("section header table overflow".to_string()))?;
    if sh_end > bytes.len() {
        return Err(err("ELF section header table truncated".to_string()));
    }

    let mut dyn_sec = None;
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, _sh_addr, sh_offset, sh_size, sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == SHT_DYNAMIC {
            if dyn_sec.is_some() {
                return Err(err("duplicate SHT_DYNAMIC sections".to_string()));
            }
            let off = usize::try_from(sh_offset).map_err(|_| err("SHT_DYNAMIC offset overflow".to_string()))?;
            let sz = usize::try_from(sh_size).map_err(|_| err("SHT_DYNAMIC size overflow".to_string()))?;
            let link = usize::try_from(sh_link).map_err(|_| err("SHT_DYNAMIC link overflow".to_string()))?;
            dyn_sec = Some((off, sz, link));
        }
    }
    let Some((dyn_off, dyn_sz, strtab_idx)) = dyn_sec else {
        return Ok(None);
    };
    if strtab_idx >= shnum {
        return Err(err("SHT_DYNAMIC sh_link out of range".to_string()));
    }
    let str_base = shoff + strtab_idx * shdr_size;
    let (str_type, _str_addr, str_offset_u64, str_size_u64, _str_link) = read_shdr_fields(bytes, elf_class, str_base);
    if str_type != SHT_STRTAB {
        return Err(err("SHT_DYNAMIC sh_link does not reference SHT_STRTAB".to_string()));
    }
    let str_off = usize::try_from(str_offset_u64).map_err(|_| err(".dynstr offset overflow".to_string()))?;
    let str_sz = usize::try_from(str_size_u64).map_err(|_| err(".dynstr size overflow".to_string()))?;
    if str_sz > MAX_DYNSTR_BYTES {
        return Err(err(format!(".dynstr section size ({str_sz}) exceeds limit")));
    }
    let dyn_end = dyn_off.checked_add(dyn_sz).ok_or_else(|| err("SHT_DYNAMIC span overflow".to_string()))?;
    let str_end = str_off.checked_add(str_sz).ok_or_else(|| err(".dynstr span overflow".to_string()))?;
    if dyn_end > bytes.len() || str_end > bytes.len() {
        return Err(err("SHT_DYNAMIC or .dynstr section truncated".to_string()));
    }
    let raw = scan_dynamic_table(&bytes[dyn_off..dyn_end], elf_class, "SHT_DYNAMIC", path)?;
    if require_strtab_pair(&raw, "SHT_DYNAMIC", path)?.is_none() {
        return Ok(Some(DynamicStrings {
            source_table: "SHT_DYNAMIC",
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        }));
    }
    let strtab = &bytes[str_off..str_end];
    let runpath = match raw.runpath {
        Some((_, off)) => Some(read_c_string(strtab, off, path)?),
        None => None,
    };
    let rpath = match raw.rpath {
        Some((_, off)) => Some(read_c_string(strtab, off, path)?),
        None => None,
    };
    let mut needed = Vec::with_capacity(raw.needed.len());
    for (_, off) in raw.needed {
        needed.push(read_c_string(strtab, off, path)?);
    }
    Ok(Some(DynamicStrings {
        source_table: "SHT_DYNAMIC",
        needed,
        runpath,
        rpath,
    }))
}

fn write_phdr(
    bytes: &mut [u8],
    elf_class: ElfClass,
    base: usize,
    ph: &ElfPhdr,
    path: &str,
) -> Result<(), StoreGraftError> {
    let err = |field: &str| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: format!("ELF32 {field} exceeds u32"),
    };
    match elf_class {
        ElfClass::Elf32 => {
            write_u32_le(bytes, base, ph.p_type);
            write_u32_le(bytes, base + 4, u32::try_from(ph.p_offset).map_err(|_| err("p_offset"))?);
            write_u32_le(bytes, base + 8, u32::try_from(ph.p_vaddr).map_err(|_| err("p_vaddr"))?);
            write_u32_le(bytes, base + 12, u32::try_from(ph.p_paddr).map_err(|_| err("p_paddr"))?);
            write_u32_le(bytes, base + 16, u32::try_from(ph.p_filesz).map_err(|_| err("p_filesz"))?);
            write_u32_le(bytes, base + 20, u32::try_from(ph.p_memsz).map_err(|_| err("p_memsz"))?);
            write_u32_le(bytes, base + 24, ph.p_flags);
            write_u32_le(bytes, base + 28, u32::try_from(ph.p_align).map_err(|_| err("p_align"))?);
        }
        ElfClass::Elf64 => {
            write_u32_le(bytes, base, ph.p_type);
            write_u32_le(bytes, base + 4, ph.p_flags);
            write_u64_le(bytes, base + 8, ph.p_offset);
            write_u64_le(bytes, base + 16, ph.p_vaddr);
            write_u64_le(bytes, base + 24, ph.p_paddr);
            write_u64_le(bytes, base + 32, ph.p_filesz);
            write_u64_le(bytes, base + 40, ph.p_memsz);
            write_u64_le(bytes, base + 48, ph.p_align);
        }
    }
    Ok(())
}

fn read_shdr_fields(bytes: &[u8], elf_class: ElfClass, base: usize) -> (u32, u64, u64, u64, u32) {
    match elf_class {
        ElfClass::Elf32 => (
            read_u32_le(bytes, base + 4),
            u64::from(read_u32_le(bytes, base + 12)),
            u64::from(read_u32_le(bytes, base + 16)),
            u64::from(read_u32_le(bytes, base + 20)),
            read_u32_le(bytes, base + 24),
        ),
        ElfClass::Elf64 => (
            read_u32_le(bytes, base + 4),
            read_u64_le(bytes, base + 16),
            read_u64_le(bytes, base + 24),
            read_u64_le(bytes, base + 32),
            read_u32_le(bytes, base + 40),
        ),
    }
}

fn write_shdr_offset(
    bytes: &mut [u8],
    elf_class: ElfClass,
    base: usize,
    new_off: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    match elf_class {
        ElfClass::Elf32 => {
            let off32 = u32::try_from(new_off).map_err(|_| StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: "ELF32 sh_offset exceeds u32".to_string(),
            })?;
            write_u32_le(bytes, base + 16, off32);
        }
        ElfClass::Elf64 => {
            write_u64_le(bytes, base + 24, new_off);
        }
    }
    Ok(())
}

fn write_shdr_addr_off_size(
    bytes: &mut [u8],
    elf_class: ElfClass,
    base: usize,
    new_vaddr: u64,
    new_off: u64,
    new_size: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let err = |field: &str| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: format!("ELF32 {field} exceeds u32"),
    };
    match elf_class {
        ElfClass::Elf32 => {
            write_u32_le(bytes, base + 12, u32::try_from(new_vaddr).map_err(|_| err("sh_addr"))?);
            write_u32_le(bytes, base + 16, u32::try_from(new_off).map_err(|_| err("sh_offset"))?);
            write_u32_le(bytes, base + 20, u32::try_from(new_size).map_err(|_| err("sh_size"))?);
        }
        ElfClass::Elf64 => {
            write_u64_le(bytes, base + 16, new_vaddr);
            write_u64_le(bytes, base + 24, new_off);
            write_u64_le(bytes, base + 32, new_size);
        }
    }
    Ok(())
}

fn patch_relocated_bss_section_headers(
    bytes: &mut [u8],
    elf_class: ElfClass,
    orig_ph: &ElfPhdr,
    new_off: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    let shoff = usize::try_from(shoff_u64).unwrap_or(usize::MAX);
    if shoff == 0 || shnum == 0 || shoff < ehdr_size || shentsize != shdr_size || shnum > MAX_SECTIONS {
        return Ok(());
    }
    let Some(sh_end) = shoff.checked_add(shnum.saturating_mul(shdr_size)) else {
        return Ok(());
    };
    if sh_end > bytes.len() {
        return Ok(());
    }
    let orig_vaddr_file_end = orig_ph.p_vaddr.saturating_add(orig_ph.p_filesz);
    let orig_vaddr_mem_end = orig_ph.p_vaddr.saturating_add(orig_ph.p_memsz);
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, sh_addr, sh_offset, sh_size, _sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == 0 || sh_addr < orig_ph.p_vaddr {
            continue;
        }
        let delta = sh_addr - orig_ph.p_vaddr;
        let Some(expected_off) = orig_ph.p_offset.checked_add(delta) else {
            continue;
        };
        if sh_offset != expected_off {
            continue;
        }
        let in_segment = if sh_type == SHT_NOBITS {
            sh_addr <= orig_vaddr_mem_end
        } else {
            sh_size > 0 && sh_addr.checked_add(sh_size).is_some_and(|sec_end| sec_end <= orig_vaddr_file_end)
        };
        if in_segment {
            let shifted = new_off.checked_add(delta).ok_or_else(|| StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: "relocated section header offset overflow".to_string(),
            })?;
            write_shdr_offset(bytes, elf_class, base, shifted, path)?;
        }
    }
    Ok(())
}

fn patch_interp_section_header(
    bytes: &mut [u8],
    elf_class: ElfClass,
    orig_interp_off: u64,
    new_vaddr: u64,
    new_off: u64,
    new_size: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    let shoff = usize::try_from(shoff_u64).unwrap_or(usize::MAX);
    if shoff == 0 || shnum == 0 || shoff < ehdr_size || shentsize != shdr_size || shnum > MAX_SECTIONS {
        return Ok(());
    }
    let Some(sh_end) = shoff.checked_add(shnum.saturating_mul(shdr_size)) else {
        return Ok(());
    };
    if sh_end > bytes.len() {
        return Ok(());
    }
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, _sh_addr, sec_off, sec_size, _sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == SHT_PROGBITS && sec_size > 0 && sec_off == orig_interp_off && orig_interp_off != 0 {
            write_shdr_addr_off_size(bytes, elf_class, base, new_vaddr, new_off, new_size, path)?;
            break;
        }
    }
    Ok(())
}

fn patch_dynstr_section_header(
    bytes: &mut [u8],
    elf_class: ElfClass,
    new_vaddr: u64,
    new_off: u64,
    new_size: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    let shoff = usize::try_from(shoff_u64).unwrap_or(usize::MAX);
    if shoff == 0 || shnum == 0 || shoff < ehdr_size || shentsize != shdr_size || shnum > MAX_SECTIONS {
        return Ok(());
    }
    let Some(sh_end) = shoff.checked_add(shnum.saturating_mul(shdr_size)) else {
        return Ok(());
    };
    if sh_end > bytes.len() {
        return Ok(());
    }
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, _sh_addr, _sh_off, _sh_size, sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == SHT_DYNAMIC {
            let link = usize::try_from(sh_link).unwrap_or(usize::MAX);
            if link < shnum {
                let str_base = shoff + link * shdr_size;
                if read_u32_le(bytes, str_base + 4) == SHT_STRTAB {
                    write_shdr_addr_off_size(bytes, elf_class, str_base, new_vaddr, new_off, new_size, path)?;
                }
            }
            break;
        }
    }
    Ok(())
}

fn write_dyn_val(
    bytes: &mut [u8],
    elf_class: ElfClass,
    dyn_off: usize,
    entry_idx: usize,
    val: u64,
    path: &str,
) -> Result<(), StoreGraftError> {
    let base = dyn_off + entry_idx * elf_class.dyn_size();
    match elf_class {
        ElfClass::Elf32 => {
            let val32 = u32::try_from(val).map_err(|_| StoreGraftError::ElfGraftFailed {
                path: path.to_string(),
                detail: "ELF32 dynamic value exceeds u32".to_string(),
            })?;
            write_u32_le(bytes, base + 4, val32);
        }
        ElfClass::Elf64 => {
            write_u64_le(bytes, base + 8, val);
        }
    }
    Ok(())
}

fn align_up_u64(val: u64, align: u64, path: &str) -> Result<u64, StoreGraftError> {
    let rem = val % align;
    if rem == 0 {
        Ok(val)
    } else {
        val.checked_add(align - rem).ok_or_else(|| StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "ELF alignment overflow".to_string(),
        })
    }
}

fn read_c_string(table: &[u8], offset: usize, path: &str) -> Result<String, StoreGraftError> {
    if offset >= table.len() {
        return Err(StoreGraftError::ElfGraftFailed {
            path: path.to_string(),
            detail: "ELF string table offset out of bounds".to_string(),
        });
    }
    let rest = &table[offset..];
    let nul = rest.iter().position(|&b| b == 0).ok_or_else(|| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "unterminated ELF string table entry".to_string(),
    })?;
    String::from_utf8(rest[..nul].to_vec()).map_err(|_| StoreGraftError::ElfGraftFailed {
        path: path.to_string(),
        detail: "non-UTF-8 string in ELF string table".to_string(),
    })
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn write_u16_le(bytes: &mut [u8], offset: usize, val: u16) {
    bytes[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(bytes: &mut [u8], offset: usize, val: u32) {
    bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(bytes: &mut [u8], offset: usize, val: u64) {
    bytes[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

// ---------------------------------------------------------------------------
// Input validation, ELF sniffing, NAR observation, permissions & publication
// ---------------------------------------------------------------------------

fn validate_dest_store(dest_store: &Path) -> Result<String, StoreGraftError> {
    let raw = dest_store
        .to_str()
        .ok_or_else(|| StoreGraftError::InvalidDestStore("destination store path must be valid UTF-8".to_string()))?;
    if raw.len() < 2 || raw.len() > MAX_STORE_PREFIX_BYTES {
        return Err(StoreGraftError::InvalidDestStore(format!("destination store path length out of bounds: {raw:?}")));
    }
    if !raw.starts_with('/') || raw.contains("//") || raw.contains("..") {
        return Err(StoreGraftError::InvalidDestStore(format!(
            "destination store must be a clean absolute path: {raw:?}"
        )));
    }
    for comp in dest_store.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err(StoreGraftError::InvalidDestStore(format!(
                "destination store must not contain '.' or '..': {raw:?}"
            )));
        }
    }
    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Err(StoreGraftError::InvalidDestStore("destination store cannot be '/'".to_string()));
    }
    if normalized == NIX_STORE_PREFIX || normalized.starts_with(NIX_STORE_SLASH) || normalized == "/nix" {
        return Err(StoreGraftError::InvalidDestStore(format!(
            "destination store must not target /nix/store (got {raw:?})"
        )));
    }
    Ok(normalized.to_string())
}

fn validate_replacements(
    replacements: &BTreeMap<String, String>,
    require_target_exists: bool,
) -> Result<BTreeMap<String, String>, StoreGraftError> {
    if replacements.is_empty() {
        return Err(StoreGraftError::EmptyReplacements);
    }
    let mut normalized = BTreeMap::new();
    for (raw_old, raw_new) in replacements {
        let old = validate_single_replacement_path(raw_old, raw_old, raw_new, "old")?;
        let new = validate_single_replacement_path(raw_new, raw_old, raw_new, "new")?;
        if old == new {
            return Err(StoreGraftError::InvalidReplacement {
                old_path: raw_old.clone(),
                new_path: raw_new.clone(),
                detail: "old and new store paths must differ".to_string(),
            });
        }
        if require_target_exists && fs::symlink_metadata(&new).is_err() {
            return Err(StoreGraftError::InvalidReplacement {
                old_path: old,
                new_path: new,
                detail: "replacement target store path does not exist on disk".to_string(),
            });
        }
        if normalized.insert(old.clone(), new.clone()).is_some() {
            return Err(StoreGraftError::InvalidReplacement {
                old_path: old,
                new_path: new,
                detail: "duplicate normalized old store path".to_string(),
            });
        }
    }
    Ok(normalized)
}

fn validate_single_replacement_path(
    candidate: &str,
    raw_old: &str,
    raw_new: &str,
    role: &str,
) -> Result<String, StoreGraftError> {
    let err = |detail: &str| StoreGraftError::InvalidReplacement {
        old_path: raw_old.to_string(),
        new_path: raw_new.to_string(),
        detail: format!("{role} path {detail}"),
    };
    if candidate.is_empty() || !candidate.starts_with('/') {
        return Err(err("must be a non-empty absolute path"));
    }
    if candidate.contains('\0') || candidate.contains("//") || candidate.contains("..") {
        return Err(err("must not contain NUL, '//', or '..'"));
    }
    if candidate.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(err("contains control characters"));
    }
    let trimmed = candidate.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return Err(err("cannot be '/'"));
    }
    Ok(trimmed.to_string())
}

fn normalize_closure_paths(paths: &BTreeSet<PathBuf>) -> Result<BTreeSet<PathBuf>, StoreGraftError> {
    let mut out = BTreeSet::new();
    for p in paths {
        let s = p.to_str().ok_or_else(|| {
            StoreGraftError::InvalidSourcePath(format!("closure store path '{}' is not valid UTF-8", p.display()))
        })?;
        let trimmed = s.trim_end_matches('/');
        if !trimmed.starts_with('/') || trimmed.contains("..") || trimmed == "/" {
            return Err(StoreGraftError::InvalidSourcePath(format!("invalid closure store path '{}'", p.display())));
        }
        out.insert(PathBuf::from(trimmed));
    }
    Ok(out)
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

fn validate_source_path(source_path: &Path) -> Result<fs::Metadata, StoreGraftError> {
    if source_path.as_os_str().is_empty() {
        return Err(StoreGraftError::InvalidSourcePath("source path must not be empty".to_string()));
    }
    for comp in source_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(StoreGraftError::InvalidSourcePath(format!(
                "source path must not contain '..': {}",
                source_path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(source_path)
        .map_err(|err| StoreGraftError::InvalidSourcePath(format!("cannot stat '{}': {err}", source_path.display())))?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(StoreGraftError::InvalidSourcePath(format!(
            "source path '{}' must be a directory or regular file",
            source_path.display()
        )));
    }
    Ok(meta)
}

fn parse_source_store_basename(source_path: &Path) -> Result<(String, String), StoreGraftError> {
    let basename = source_path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        StoreGraftError::InvalidStoreEntryName(format!(
            "source path '{}' has no valid UTF-8 basename",
            source_path.display()
        ))
    })?;
    let Some((hash_part, name_part)) = basename.split_once('-') else {
        return Err(StoreGraftError::InvalidStoreEntryName(format!(
            "source store basename '{basename}' must match <32-char-hash>-<name>"
        )));
    };
    if hash_part.len() != STORE_HASH_CHARS || !hash_part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(StoreGraftError::InvalidStoreEntryName(format!(
            "source store basename '{basename}' must start with a 32-char lowercase alphanumeric hash"
        )));
    }
    validate_nix_store_name(name_part).map_err(|err| StoreGraftError::InvalidStoreEntryName(err.to_string()))?;
    Ok((basename.to_string(), name_part.to_string()))
}

fn sniff_is_elf_target(path: &Path) -> Result<bool, StoreGraftError> {
    let mut file = fs::File::open(path).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut header = [0u8; ELF_SNIFF_HEADER_BYTES];
    let n = file.read(&mut header).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(is_elf_relocatable_target_header(&header[..n]))
}

fn is_clean_passthrough_elf(
    path: &Path,
    rel_posix: &str,
    ordered_rules: &[(String, String)],
) -> Result<bool, StoreGraftError> {
    let is_firmware = rel_posix.starts_with("lib/firmware/");
    let is_foreign = if is_firmware {
        false
    } else {
        let mut file = fs::File::open(path).map_err(|err| StoreGraftError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        let mut header = [0u8; ELF_ARCH_SNIFF_BYTES];
        let n = file.read(&mut header).map_err(|err| StoreGraftError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        is_foreign_arch_elf_header(&header[..n])
    };
    if !is_firmware && !is_foreign {
        return Ok(false);
    }
    let bytes = fs::read(path).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    for (old, _) in ordered_rules {
        if bytes.windows(old.len()).any(|w| w == old.as_bytes()) {
            return Err(StoreGraftError::ElfGraftFailed {
                path: rel_posix.to_string(),
                detail: format!("firmware/foreign-arch ELF unexpectedly contains replaced store path '{old}'"),
            });
        }
    }
    Ok(true)
}

struct ObservedNarDigests {
    nar_size: u64,
    blake3: [u8; 32],
    sha256: [u8; 32],
}

fn observe_nar_blake3_and_sha256(path: &Path) -> Result<ObservedNarDigests, StoreGraftError> {
    let blake3_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Blake3, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| StoreGraftError::NarHashFailed(err.to_string()))?;
    let sha256_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| StoreGraftError::NarHashFailed(err.to_string()))?;
    let NixHash::Blake3(blake3) = blake3_obs.digest else {
        return Err(StoreGraftError::NarHashFailed("expected BLAKE3 NAR digest".to_string()));
    };
    let NixHash::Sha256(sha256) = sha256_obs.digest else {
        return Err(StoreGraftError::NarHashFailed("expected SHA-256 NAR digest".to_string()));
    };
    assert_eq!(blake3_obs.nar_size, sha256_obs.nar_size);
    Ok(ObservedNarDigests {
        nar_size: blake3_obs.nar_size,
        blake3,
        sha256,
    })
}

fn ensure_destination_absent(dest_path: &Path) -> Result<(), StoreGraftError> {
    match fs::symlink_metadata(dest_path) {
        Ok(_) => Err(StoreGraftError::DestinationExists {
            path: dest_path.to_path_buf(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreGraftError::Io {
            path: dest_path.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

fn enforce_read_only_tree_bottom_up(root: &Path) -> Result<(), StoreGraftError> {
    enforce_read_only_inner(root, 0)
}

fn enforce_read_only_inner(dir: &Path, depth: usize) -> Result<(), StoreGraftError> {
    if depth > MAX_WALK_DEPTH {
        return Err(StoreGraftError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) during read-only lock"
        )));
    }
    let mut children = Vec::new();
    for entry_res in fs::read_dir(dir).map_err(|err| StoreGraftError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })? {
        let entry = entry_res.map_err(|err| StoreGraftError::Io {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        children.push(entry.path());
    }
    children.sort();

    for child in children {
        let meta = fs::symlink_metadata(&child).map_err(|err| StoreGraftError::Io {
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
            if file_mode_bits(&meta) != mode {
                set_path_mode(&child, mode)?;
            }
        }
    }
    set_path_mode(dir, MODE_FINAL_DIR)?;
    Ok(())
}

fn make_dirs_writable_best_effort(path: &Path, depth: usize) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_dir() {
        let _ = set_path_mode(path, MODE_STAGING_DIR);
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_dirs_writable_best_effort(&entry.path(), depth.saturating_add(1));
            }
        }
    }
}

fn publish_no_replace(staged_path: &Path, final_dest_path: &Path) -> Result<(), StoreGraftError> {
    match rename_path_no_replace(staged_path, final_dest_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(StoreGraftError::DestinationExists {
            path: final_dest_path.to_path_buf(),
        }),
        Err(err) => Err(StoreGraftError::Io {
            path: final_dest_path.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

fn fsync_directory(dir: &Path) -> Result<(), StoreGraftError> {
    let handle = fs::File::open(dir).map_err(|err| StoreGraftError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    handle.sync_all().map_err(|err| StoreGraftError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(())
}

fn write_new_file_with_mode(dst: &Path, bytes: &[u8], mode: u32) -> Result<(), StoreGraftError> {
    let mut file =
        fs::OpenOptions::new().write(true).create_new(true).open(dst).map_err(|err| StoreGraftError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        })?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(dst);
        return Err(StoreGraftError::Io {
            path: dst.display().to_string(),
            detail: err.to_string(),
        });
    }
    drop(file);
    set_path_mode(dst, mode)?;
    Ok(())
}

fn ensure_file_mode_if_different(path: &Path, target_mode: u32) -> Result<(), StoreGraftError> {
    let meta = fs::symlink_metadata(path).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    if file_mode_bits(&meta) != target_mode {
        set_path_mode(path, target_mode)?;
    }
    Ok(())
}

fn path_to_posix_string(rel_path: &Path) -> Result<String, StoreGraftError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    StoreGraftError::InvalidTreeStructure(format!("non-UTF-8 component in {}", rel_path.display()))
                })?;
                parts.push(text);
            }
            _ => {
                return Err(StoreGraftError::InvalidTreeStructure(format!(
                    "non-normalized relative path {}",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(StoreGraftError::InvalidTreeStructure("empty relative path".to_string()));
    }
    Ok(parts.join("/"))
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
fn set_path_mode(path: &Path, mode: u32) -> Result<(), StoreGraftError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn set_path_mode(_path: &Path, _mode: u32) -> Result<(), StoreGraftError> {
    Ok(())
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), StoreGraftError> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(MODE_STAGING_DIR).create(path).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> Result<(), StoreGraftError> {
    fs::create_dir(path).map_err(|err| StoreGraftError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) -> Result<(), StoreGraftError> {
    std::os::unix::fs::symlink(target, link_path).map_err(|err| StoreGraftError::Io {
        path: link_path.display().to_string(),
        detail: err.to_string(),
    })
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, link_path: &Path) -> Result<(), StoreGraftError> {
    Err(StoreGraftError::Io {
        path: link_path.display().to_string(),
        detail: "symlink creation requires Unix".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_elf64(
        e_machine: u16,
        e_type: u16,
        interp: Option<&str>,
        runpath: Option<&str>,
        rpath: Option<&str>,
        needed: &[&str],
    ) -> Vec<u8> {
        let mut dynstr: Vec<u8> = vec![0];
        let mut needed_offs = Vec::new();
        for n in needed {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(n.as_bytes());
            dynstr.push(0);
            needed_offs.push(off);
        }
        let runpath_off = runpath.map(|rp| {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });
        let rpath_off = rpath.map(|rp| {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });

        let ph_count: u16 = if interp.is_some() { 4 } else { 3 };
        let phoff: u64 = 64;
        let ph_size: u64 = u64::from(ph_count) * ELF64_PHDR_SIZE as u64;

        let mut cursor = align_up_u64(phoff + ph_size, 16, "test").expect("align");
        let interp_span = interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u64;
            cursor = align_up_u64(start + len, 16, "test").expect("align");
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up_u64(dynstr_off + dynstr_len, 16, "test").expect("align");

        let mut dyn_entries: Vec<(u64, u64)> = Vec::new();
        for off in needed_offs {
            dyn_entries.push((DT_NEEDED, off));
        }
        if let Some(off) = runpath_off {
            dyn_entries.push((DT_RUNPATH, off));
        }
        if let Some(off) = rpath_off {
            dyn_entries.push((DT_RPATH, off));
        }
        dyn_entries.push((DT_STRTAB, dynstr_off));
        dyn_entries.push((DT_STRSZ, dynstr_len));
        dyn_entries.push((DT_NULL, 0));

        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF64_DYN_SIZE) as u64;
        cursor = align_up_u64(dyn_off + dyn_len, 16, "test").expect("align");

        let load_size = cursor;
        let shoff = align_up_u64(load_size, 8, "test").expect("align");
        let shnum: u16 = 4;
        let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, e_type);
        write_u16_le(&mut img, 18, e_machine);
        write_u32_le(&mut img, 20, 1);
        write_u64_le(&mut img, 32, phoff);
        write_u64_le(&mut img, 40, shoff);
        write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
        write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
        write_u16_le(&mut img, 56, ph_count);
        write_u16_le(&mut img, 58, ELF64_SHDR_SIZE as u16);
        write_u16_le(&mut img, 60, shnum);

        let page_align = if e_machine == EM_AARCH64 { 0x1_0000 } else { 0x1000 };
        let mut ph_idx = 0usize;
        write_phdr(
            &mut img,
            ElfClass::Elf64,
            (phoff as usize) + ph_idx * ELF64_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_PHDR,
                p_flags: PF_R,
                p_offset: phoff,
                p_vaddr: phoff,
                p_paddr: phoff,
                p_filesz: ph_size,
                p_memsz: ph_size,
                p_align: 8,
            },
            "test",
        )
        .expect("PT_PHDR");
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(
                &mut img,
                ElfClass::Elf64,
                (phoff as usize) + ph_idx * ELF64_PHDR_SIZE,
                &ElfPhdr {
                    p_type: PT_INTERP,
                    p_flags: PF_R,
                    p_offset: ioff,
                    p_vaddr: ioff,
                    p_paddr: ioff,
                    p_filesz: ilen,
                    p_memsz: ilen,
                    p_align: 1,
                },
                "test",
            )
            .expect("PT_INTERP");
            ph_idx += 1;
        }

        write_phdr(
            &mut img,
            ElfClass::Elf64,
            (phoff as usize) + ph_idx * ELF64_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_LOAD,
                p_flags: PF_R,
                p_offset: 0,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: load_size,
                p_memsz: load_size,
                p_align: page_align,
            },
            "test",
        )
        .expect("PT_LOAD");
        ph_idx += 1;

        write_phdr(
            &mut img,
            ElfClass::Elf64,
            (phoff as usize) + ph_idx * ELF64_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_DYNAMIC,
                p_flags: PF_R,
                p_offset: dyn_off,
                p_vaddr: dyn_off,
                p_paddr: dyn_off,
                p_filesz: dyn_len,
                p_memsz: dyn_len,
                p_align: 8,
            },
            "test",
        )
        .expect("PT_DYNAMIC");

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
            write_u64_le(&mut img, base, *tag);
            write_u64_le(&mut img, base + 8, *val);
        }

        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF64_SHDR_SIZE;
            write_u32_le(&mut img, s1 + 4, SHT_PROGBITS);
            write_u64_le(&mut img, s1 + 16, ioff);
            write_u64_le(&mut img, s1 + 24, ioff);
            write_u64_le(&mut img, s1 + 32, ilen);
        }
        let s2 = (shoff as usize) + 2 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u64_le(&mut img, s2 + 16, dynstr_off);
        write_u64_le(&mut img, s2 + 24, dynstr_off);
        write_u64_le(&mut img, s2 + 32, dynstr_len);

        let s3 = (shoff as usize) + 3 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u64_le(&mut img, s3 + 16, dyn_off);
        write_u64_le(&mut img, s3 + 24, dyn_off);
        write_u64_le(&mut img, s3 + 32, dyn_len);
        write_u32_le(&mut img, s3 + 40, 2);
        write_u64_le(&mut img, s3 + 56, ELF64_DYN_SIZE as u64);

        img
    }

    fn build_synthetic_elf32(e_type: u16, interp: Option<&str>, runpath: Option<&str>, needed: &[&str]) -> Vec<u8> {
        let mut dynstr: Vec<u8> = vec![0];
        let mut needed_offs = Vec::new();
        for n in needed {
            let off = dynstr.len() as u32;
            dynstr.extend_from_slice(n.as_bytes());
            dynstr.push(0);
            needed_offs.push(off);
        }
        let runpath_off = runpath.map(|rp| {
            let off = dynstr.len() as u32;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });

        let ph_count: u16 = if interp.is_some() { 4 } else { 3 };
        let phoff: u32 = ELF32_EHDR_SIZE as u32;
        let ph_size: u32 = u32::from(ph_count) * ELF32_PHDR_SIZE as u32;

        let mut cursor = align_up_u64(u64::from(phoff + ph_size), 16, "test").expect("align") as u32;
        let interp_span = interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u32;
            cursor = align_up_u64(u64::from(start + len), 16, "test").expect("align") as u32;
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u32;
        cursor = align_up_u64(u64::from(dynstr_off + dynstr_len), 16, "test").expect("align") as u32;

        let mut dyn_entries: Vec<(u32, u32)> = Vec::new();
        for off in needed_offs {
            dyn_entries.push((DT_NEEDED as u32, off));
        }
        if let Some(off) = runpath_off {
            dyn_entries.push((DT_RUNPATH as u32, off));
        }
        dyn_entries.push((DT_STRTAB as u32, dynstr_off));
        dyn_entries.push((DT_STRSZ as u32, dynstr_len));
        dyn_entries.push((DT_NULL as u32, 0));

        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF32_DYN_SIZE) as u32;
        cursor = align_up_u64(u64::from(dyn_off + dyn_len), 16, "test").expect("align") as u32;

        let load_size = cursor;
        let shoff = align_up_u64(u64::from(load_size), 4, "test").expect("align") as u32;
        let shnum: u16 = 4;
        let total_size = (shoff as usize) + usize::from(shnum) * ELF32_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS32;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, e_type);
        write_u16_le(&mut img, 18, EM_386);
        write_u32_le(&mut img, 20, 1);
        write_u32_le(&mut img, 28, phoff);
        write_u32_le(&mut img, 32, shoff);
        write_u16_le(&mut img, 40, ELF32_EHDR_SIZE as u16);
        write_u16_le(&mut img, 42, ELF32_PHDR_SIZE as u16);
        write_u16_le(&mut img, 44, ph_count);
        write_u16_le(&mut img, 46, ELF32_SHDR_SIZE as u16);
        write_u16_le(&mut img, 48, shnum);

        let mut ph_idx = 0usize;
        write_phdr(
            &mut img,
            ElfClass::Elf32,
            (phoff as usize) + ph_idx * ELF32_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_PHDR,
                p_flags: PF_R,
                p_offset: u64::from(phoff),
                p_vaddr: u64::from(phoff),
                p_paddr: u64::from(phoff),
                p_filesz: u64::from(ph_size),
                p_memsz: u64::from(ph_size),
                p_align: 4,
            },
            "test",
        )
        .expect("PT_PHDR");
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(
                &mut img,
                ElfClass::Elf32,
                (phoff as usize) + ph_idx * ELF32_PHDR_SIZE,
                &ElfPhdr {
                    p_type: PT_INTERP,
                    p_flags: PF_R,
                    p_offset: u64::from(ioff),
                    p_vaddr: u64::from(ioff),
                    p_paddr: u64::from(ioff),
                    p_filesz: u64::from(ilen),
                    p_memsz: u64::from(ilen),
                    p_align: 1,
                },
                "test",
            )
            .expect("PT_INTERP");
            ph_idx += 1;
        }

        write_phdr(
            &mut img,
            ElfClass::Elf32,
            (phoff as usize) + ph_idx * ELF32_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_LOAD,
                p_flags: PF_R,
                p_offset: 0,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: u64::from(load_size),
                p_memsz: u64::from(load_size),
                p_align: 0x1000,
            },
            "test",
        )
        .expect("PT_LOAD");
        ph_idx += 1;

        write_phdr(
            &mut img,
            ElfClass::Elf32,
            (phoff as usize) + ph_idx * ELF32_PHDR_SIZE,
            &ElfPhdr {
                p_type: PT_DYNAMIC,
                p_flags: PF_R,
                p_offset: u64::from(dyn_off),
                p_vaddr: u64::from(dyn_off),
                p_paddr: u64::from(dyn_off),
                p_filesz: u64::from(dyn_len),
                p_memsz: u64::from(dyn_len),
                p_align: 4,
            },
            "test",
        )
        .expect("PT_DYNAMIC");

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF32_DYN_SIZE;
            write_u32_le(&mut img, base, *tag);
            write_u32_le(&mut img, base + 4, *val);
        }

        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF32_SHDR_SIZE;
            write_u32_le(&mut img, s1 + 4, SHT_PROGBITS);
            write_u32_le(&mut img, s1 + 12, ioff);
            write_u32_le(&mut img, s1 + 16, ioff);
            write_u32_le(&mut img, s1 + 20, ilen);
        }
        let s2 = (shoff as usize) + 2 * ELF32_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u32_le(&mut img, s2 + 12, dynstr_off);
        write_u32_le(&mut img, s2 + 16, dynstr_off);
        write_u32_le(&mut img, s2 + 20, dynstr_len);

        let s3 = (shoff as usize) + 3 * ELF32_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u32_le(&mut img, s3 + 12, dyn_off);
        write_u32_le(&mut img, s3 + 16, dyn_off);
        write_u32_le(&mut img, s3 + 20, dyn_len);
        write_u32_le(&mut img, s3 + 24, 2);
        write_u32_le(&mut img, s3 + 36, ELF32_DYN_SIZE as u32);

        img
    }

    #[test]
    fn grafts_variable_length_longer_and_shorter_paths_in_elf64_and_elf32() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        // Old paths (short) vs new paths (much longer for CVE fix + shorter for glibc).
        let old_ssl = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-ssl-3.0");
        let new_ssl = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.0.15-cve-2026-9999-hardened-patch");
        let old_glibc = store.join("cccc3333cccc3333cccc3333cccc3333-glibc-2.39-unpatched-long-name");
        let new_glibc = store.join("dddd4444dddd4444dddd4444dddd4444-glibc-2.40");

        // Populate replacement targets with valid ABI-matching shared libs & loader.
        fs::create_dir_all(new_ssl.join("lib")).expect("mkdir new_ssl");
        fs::create_dir_all(new_glibc.join("lib")).expect("mkdir new_glibc");
        fs::create_dir_all(new_glibc.join("lib32")).expect("mkdir new_glibc lib32");

        let libssl64 = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        let libc64 = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        let ld64 = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        let libc32 = build_synthetic_elf32(ET_DYN, None, None, &[]);
        let ld32 = build_synthetic_elf32(ET_DYN, None, None, &[]);

        fs::write(new_ssl.join("lib/libssl.so.3"), &libssl64).expect("write libssl64");
        fs::write(new_glibc.join("lib/libc.so.6"), &libc64).expect("write libc64");
        fs::write(new_glibc.join("lib/ld-linux-x86-64.so.2"), &ld64).expect("write ld64");
        fs::write(new_glibc.join("lib32/libc.so.6"), &libc32).expect("write libc32");
        fs::write(new_glibc.join("lib32/ld-linux.so.2"), &ld32).expect("write ld32");

        // Build source store entry with ELF64 + ELF32 + symlink + UTF-8 script + pkg-config.
        let src_entry = store.join("eeee5555eeee5555eeee5555eeee5555-myapp-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(src_entry.join("lib")).expect("mkdir lib");
        fs::create_dir_all(src_entry.join("lib/pkgconfig")).expect("mkdir pkgconfig");

        let elf64_bin = build_synthetic_elf64(
            EM_X86_64,
            ET_DYN,
            Some(&format!("{}/lib/ld-linux-x86-64.so.2", old_glibc.display())),
            Some(&format!("{}/lib:{}/lib:$ORIGIN/../lib", old_ssl.display(), old_glibc.display())),
            None,
            &["libssl.so.3", "libc.so.6", "liblocal.so.1"],
        );
        let elf32_bin = build_synthetic_elf32(
            ET_DYN,
            Some(&format!("{}/lib32/ld-linux.so.2", old_glibc.display())),
            Some(&format!("{}/lib32", old_glibc.display())),
            &["libc.so.6"],
        );
        let local_so = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);

        fs::write(src_entry.join("bin/myapp"), &elf64_bin).expect("write elf64");
        set_path_mode(&src_entry.join("bin/myapp"), 0o755).expect("chmod");
        fs::write(src_entry.join("bin/myapp32"), &elf32_bin).expect("write elf32");
        set_path_mode(&src_entry.join("bin/myapp32"), 0o755).expect("chmod");
        fs::write(src_entry.join("lib/liblocal.so.1"), &local_so).expect("write local so");

        create_symlink(&old_ssl.join("lib/libssl.so.3"), &src_entry.join("lib/linked-ssl.so")).expect("symlink abs");
        create_symlink(Path::new("liblocal.so.1"), &src_entry.join("lib/liblocal.so")).expect("symlink rel");

        let pc_content = format!(
            "prefix={}\nLibs: -L{}/lib -lssl\n# untouched-sibling={}-dev/include\n",
            old_ssl.display(),
            old_ssl.display(),
            old_ssl.display()
        );
        fs::write(src_entry.join("lib/pkgconfig/myapp.pc"), &pc_content).expect("write pc");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_ssl.display().to_string(), new_ssl.display().to_string());
        replacements.insert(old_glibc.display().to_string(), new_glibc.display().to_string());

        let dest_store = tmp.path().join("dest-store");
        let req = GraftStoreEntryRequest {
            source_path: src_entry.clone(),
            dest_store: dest_store.clone(),
            replacements,
            closure_store_paths: BTreeSet::new(),
        };

        let receipt = graft_store_entry(&req).expect("graft_store_entry must succeed");
        assert_eq!(receipt.schema, STORE_GRAFT_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.package_name, "myapp-1.0");
        assert!(receipt.output_entry_name.ends_with("-myapp-1.0-grafted"));
        assert_eq!(receipt.output_entry_name.len(), 32 + 1 + "myapp-1.0-grafted".len());
        assert_eq!(&receipt.output_entry_name[..32], &receipt.nar_blake3[..32]);
        assert_eq!(receipt.elf_files_processed, 3);
        assert_eq!(receipt.elf_files_grafted, 2);
        assert_eq!(receipt.elf_segments_appended, 2);
        assert_eq!(receipt.text_files_rewritten, 1);
        assert_eq!(receipt.symlinks_retargeted, 1);
        assert_eq!(receipt.symlinks_preserved, 1);
        assert!(receipt.read_only_enforced);

        // Verify symlink retargeting & preservation.
        assert_eq!(
            fs::read_link(receipt.dest_path.join("lib/linked-ssl.so")).expect("read_link"),
            new_ssl.join("lib/libssl.so.3")
        );
        assert_eq!(
            fs::read_link(receipt.dest_path.join("lib/liblocal.so")).expect("read_link"),
            PathBuf::from("liblocal.so.1")
        );

        // Verify boundary-safe UTF-8 text rewrite (did NOT corrupt `-dev` suffix!).
        let rewritten_pc = fs::read_to_string(receipt.dest_path.join("lib/pkgconfig/myapp.pc")).expect("read pc");
        assert!(rewritten_pc.contains(&format!("prefix={}\n", new_ssl.display())));
        assert!(rewritten_pc.contains(&format!("-L{}/lib", new_ssl.display())));
        assert!(rewritten_pc.contains(&format!("# untouched-sibling={}-dev/include", old_ssl.display())));

        // Verify ELF64 & ELF32 reports and resolved DT_NEEDED entries.
        let r64 = receipt.elf_reports.iter().find(|r| r.rel_path == "bin/myapp").expect("r64");
        assert_eq!(r64.elf_class, "ELF64");
        assert_eq!(r64.arch, "x86_64");
        assert_eq!(
            r64.new_interp.as_deref(),
            Some(format!("{}/lib/ld-linux-x86-64.so.2", new_glibc.display()).as_str())
        );
        assert_eq!(r64.resolved_needed.get("libssl.so.3"), Some(&new_ssl.join("lib/libssl.so.3")));
        assert_eq!(r64.resolved_needed.get("libc.so.6"), Some(&new_glibc.join("lib/libc.so.6")));
        assert!(r64.resolved_needed.contains_key("liblocal.so.1"));

        let r32 = receipt.elf_reports.iter().find(|r| r.rel_path == "bin/myapp32").expect("r32");
        assert_eq!(r32.elf_class, "ELF32");
        assert_eq!(r32.arch, "i386");
        assert_eq!(r32.resolved_needed.get("libc.so.6"), Some(&new_glibc.join("lib32/libc.so.6")));

        // Verify JSON determinism and read-only final permissions.
        let json = receipt.to_json_pretty().expect("json");
        assert!(json.contains(STORE_GRAFT_RECEIPT_SCHEMA_V1));
        #[cfg(unix)]
        {
            let dir_mode = file_mode_bits(&fs::symlink_metadata(&receipt.dest_path).expect("stat"));
            let bin_mode = file_mode_bits(&fs::symlink_metadata(receipt.dest_path.join("bin/myapp")).expect("stat"));
            let pc_mode =
                file_mode_bits(&fs::symlink_metadata(receipt.dest_path.join("lib/pkgconfig/myapp.pc")).expect("stat"));
            assert_eq!(dir_mode, 0o555);
            assert_eq!(bin_mode, 0o555);
            assert_eq!(pc_mode, 0o444);
        }

        // Cleanup read-only dest_store before tempdir drop.
        make_dirs_writable_best_effort(&receipt.dest_path, 0);
    }

    #[test]
    fn fails_closed_and_rolls_back_when_dt_needed_soname_is_missing_from_replacement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        let old_ssl = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-openssl-1.1");
        let new_ssl = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.0-abi-break");
        fs::create_dir_all(new_ssl.join("lib")).expect("mkdir new_ssl");
        // ABI break: replacement only ships libssl.so.3, NOT libssl.so.1.1!
        let libssl3 = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        fs::write(new_ssl.join("lib/libssl.so.3"), &libssl3).expect("write libssl3");

        let src_entry = store.join("cccc3333cccc3333cccc3333cccc3333-tlsapp-2.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        let app_elf =
            build_synthetic_elf64(EM_X86_64, ET_DYN, None, Some(&format!("{}/lib", old_ssl.display())), None, &[
                "libssl.so.1.1",
            ]);
        fs::write(src_entry.join("bin/tlsapp"), &app_elf).expect("write app");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_ssl.display().to_string(), new_ssl.display().to_string());

        let dest_store = tmp.path().join("dest-store");
        let req = GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_store.clone(),
            replacements,
            closure_store_paths: BTreeSet::new(),
        };

        let err = graft_store_entry(&req).expect_err("must fail closed on missing DT_NEEDED soname");
        assert!(
            matches!(err, StoreGraftError::MissingSharedLibrary { ref needed, .. } if needed == "libssl.so.1.1"),
            "unexpected error: {err:?}"
        );
        // Atomic rollback: dest_store must contain zero published entries or lingering temp dirs.
        let entries: Vec<_> = fs::read_dir(&dest_store).expect("read_dir").collect();
        assert!(entries.is_empty(), "staging rollback must leave dest_store empty");
    }

    #[test]
    fn fails_closed_on_elf_abi_arch_mismatch_in_replacement_library() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        let old_lib = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-libz-1.2");
        let new_lib = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-libz-1.3-wrong-arch");
        fs::create_dir_all(new_lib.join("lib")).expect("mkdir new_lib");
        // Put an aarch64 shared library where an x86_64 binary expects libz.so.1!
        let aarch64_lib = build_synthetic_elf64(EM_AARCH64, ET_DYN, None, None, None, &[]);
        fs::write(new_lib.join("lib/libz.so.1"), &aarch64_lib).expect("write aarch64 lib");

        let src_entry = store.join("cccc3333cccc3333cccc3333cccc3333-gzip-1.13");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        let app_elf =
            build_synthetic_elf64(EM_X86_64, ET_DYN, None, Some(&format!("{}/lib", old_lib.display())), None, &[
                "libz.so.1",
            ]);
        fs::write(src_entry.join("bin/gzip"), &app_elf).expect("write gzip");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_lib.display().to_string(), new_lib.display().to_string());

        let dest_store = tmp.path().join("dest-store");
        let req = GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_store.clone(),
            replacements,
            closure_store_paths: BTreeSet::new(),
        };

        let err = graft_store_entry(&req).expect_err("must reject cross-arch library");
        assert!(matches!(err, StoreGraftError::AbiMismatch { .. }), "unexpected error: {err:?}");
        assert_eq!(fs::read_dir(&dest_store).expect("read_dir").count(), 0);
    }

    #[test]
    fn rejects_unsafe_escaping_symlink_and_rolls_back() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let new_dep = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-dep-2.0");
        fs::create_dir_all(&new_dep).expect("mkdir dep");

        let src_entry = store.join("cccc3333cccc3333cccc3333cccc3333-badlink-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
        create_symlink(Path::new("../../../../etc/shadow"), &src_entry.join("bin/leak")).expect("symlink");

        let mut replacements = BTreeMap::new();
        replacements.insert(
            store.join("aaaa1111aaaa1111aaaa1111aaaa1111-dep-1.0").display().to_string(),
            new_dep.display().to_string(),
        );

        let dest_store = tmp.path().join("dest-store");
        let req = GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_store.clone(),
            replacements,
            closure_store_paths: BTreeSet::new(),
        };

        let err = graft_store_entry(&req).expect_err("must reject escaping symlink");
        assert!(matches!(err, StoreGraftError::UnsafeSymlink { .. }), "unexpected error: {err:?}");
        assert_eq!(fs::read_dir(&dest_store).expect("read_dir").count(), 0);
    }

    #[test]
    fn deterministic_blake3_output_path_and_strict_immutability() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let old_dep = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-cfg-1.0");
        let new_dep = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-cfg-2.0-longer");
        fs::create_dir_all(&new_dep).expect("mkdir new_dep");

        let src_entry = store.join("cccc3333cccc3333cccc3333cccc3333-service-1.0");
        fs::create_dir_all(src_entry.join("etc")).expect("mkdir etc");
        fs::write(src_entry.join("etc/service.conf"), format!("root={}\n", old_dep.display())).expect("write");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_dep.display().to_string(), new_dep.display().to_string());

        let dest_a = tmp.path().join("dest-a");
        let dest_b = tmp.path().join("dest-b");
        let r1 = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry.clone(),
            dest_store: dest_a.clone(),
            replacements: replacements.clone(),
            closure_store_paths: BTreeSet::new(),
        })
        .expect("first graft");
        let r2 = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry.clone(),
            dest_store: dest_b.clone(),
            replacements: replacements.clone(),
            closure_store_paths: BTreeSet::new(),
        })
        .expect("second graft");

        assert_eq!(r1.output_entry_name, r2.output_entry_name);
        assert_eq!(r1.nar_blake3, r2.nar_blake3);
        assert_eq!(r1.nar_sha256, r2.nar_sha256);

        // Second graft into the SAME dest_store must fail closed (DestinationExists).
        let dup_err = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_a,
            replacements,
            closure_store_paths: BTreeSet::new(),
        })
        .expect_err("duplicate graft into same dest must fail");
        assert!(matches!(dup_err, StoreGraftError::DestinationExists { .. }));

        make_dirs_writable_best_effort(&r1.dest_path, 0);
        make_dirs_writable_best_effort(&r2.dest_path, 0);
    }

    #[test]
    fn in_memory_elf_graft_handles_aarch64_and_dt_rpath_longer_replacement() {
        let old_p = "/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-z-1";
        let new_p = "/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3.1-security-hardened-rebuild";
        let elf = build_synthetic_elf64(
            EM_AARCH64,
            ET_EXEC,
            Some(&format!("{old_p}/lib/ld-linux-aarch64.so.1")),
            None,
            Some(&format!("{old_p}/lib")),
            &[&format!("{old_p}/lib/libz.so.1")],
        );
        let mut repl = BTreeMap::new();
        repl.insert(old_p.to_string(), new_p.to_string());

        let grafted = graft_elf_bytes(&elf, &repl).expect("graft aarch64");
        assert!(grafted.changed);
        assert!(grafted.segment_appended);
        assert_eq!(grafted.arch, "aarch64");
        assert_eq!(grafted.new_interp.as_deref(), Some(format!("{new_p}/lib/ld-linux-aarch64.so.1").as_str()));
        assert_eq!(grafted.new_rpath.as_deref(), Some(format!("{new_p}/lib").as_str()));
        assert_eq!(grafted.needed, vec![format!("{new_p}/lib/libz.so.1")]);
    }

    #[test]
    fn in_place_shorter_pt_interp_graft_avoids_appending_segment() {
        let old_p = "/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.39-very-long-name";
        let new_p = "/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-glibc-2.40";
        let elf = build_synthetic_elf64(
            EM_X86_64,
            ET_DYN,
            Some(&format!("{old_p}/lib/ld-linux-x86-64.so.2")),
            None,
            None,
            &[],
        );
        let mut repl = BTreeMap::new();
        repl.insert(old_p.to_string(), new_p.to_string());

        let grafted = graft_elf_bytes(&elf, &repl).expect("in-place interp graft");
        assert!(grafted.changed);
        assert!(!grafted.segment_appended, "shorter PT_INTERP without dynstr changes should patch in place");
        assert_eq!(grafted.new_interp.as_deref(), Some(format!("{new_p}/lib/ld-linux-x86-64.so.2").as_str()));
    }

    #[test]
    fn fails_closed_when_rewritten_pt_interp_is_missing_and_rolls_back() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let old_glibc = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.39");
        let new_glibc = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-glibc-2.40-no-loader");
        fs::create_dir_all(new_glibc.join("lib")).expect("mkdir");
        let libc64 = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        fs::write(new_glibc.join("lib/libc.so.6"), &libc64).expect("write libc");

        let src_entry = store.join("cccc3333cccc3333cccc3333cccc3333-hello-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir");
        let app = build_synthetic_elf64(
            EM_X86_64,
            ET_DYN,
            Some(&format!("{}/lib/ld-linux-x86-64.so.2", old_glibc.display())),
            Some(&format!("{}/lib", old_glibc.display())),
            None,
            &["libc.so.6"],
        );
        fs::write(src_entry.join("bin/hello"), &app).expect("write app");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_glibc.display().to_string(), new_glibc.display().to_string());

        let dest_store = tmp.path().join("dest-store");
        let err = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_store.clone(),
            replacements,
            closure_store_paths: BTreeSet::new(),
        })
        .expect_err("missing rewritten PT_INTERP must fail closed");
        assert!(matches!(err, StoreGraftError::MissingInterpreter { .. }), "unexpected error: {err:?}");
        assert_eq!(fs::read_dir(&dest_store).expect("read_dir").count(), 0);
    }

    #[test]
    fn enforces_explicit_closure_store_paths_and_rejects_unlisted_dependency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let old_ssl = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-ssl-1.0");
        let new_ssl = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-ssl-1.0.1-cve-fix");
        let glibc = store.join("cccc3333cccc3333cccc3333cccc3333-glibc-2.40");
        let unrelated = store.join("dddd4444dddd4444dddd4444dddd4444-unrelated-1.0");

        fs::create_dir_all(new_ssl.join("lib")).expect("mkdir");
        fs::create_dir_all(glibc.join("lib")).expect("mkdir");
        fs::create_dir_all(&unrelated).expect("mkdir");
        let stub_so = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        fs::write(new_ssl.join("lib/libssl.so.3"), &stub_so).expect("write");
        fs::write(glibc.join("lib/libc.so.6"), &stub_so).expect("write");

        let src_entry = store.join("eeee5555eeee5555eeee5555eeee5555-client-1.0");
        fs::create_dir_all(src_entry.join("bin")).expect("mkdir");
        let app = build_synthetic_elf64(
            EM_X86_64,
            ET_DYN,
            None,
            Some(&format!("{}/lib:{}/lib", old_ssl.display(), glibc.display())),
            None,
            &["libssl.so.3", "libc.so.6"],
        );
        fs::write(src_entry.join("bin/client"), &app).expect("write");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_ssl.display().to_string(), new_ssl.display().to_string());

        // 1. Explicit closure missing glibc must reject libc.so.6.
        let dest_fail = tmp.path().join("dest-fail");
        let mut incomplete_closure = BTreeSet::new();
        incomplete_closure.insert(unrelated);
        let err = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry.clone(),
            dest_store: dest_fail.clone(),
            replacements: replacements.clone(),
            closure_store_paths: incomplete_closure,
        })
        .expect_err("unlisted closure dependency must fail closed");
        assert!(
            matches!(err, StoreGraftError::MissingSharedLibrary { ref needed, .. } if needed == "libc.so.6"),
            "unexpected error: {err:?}"
        );
        assert_eq!(fs::read_dir(&dest_fail).expect("read_dir").count(), 0);

        // 2. Explicit closure containing glibc must succeed.
        let dest_ok = tmp.path().join("dest-ok");
        let mut full_closure = BTreeSet::new();
        full_closure.insert(glibc);
        let receipt = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_entry,
            dest_store: dest_ok,
            replacements,
            closure_store_paths: full_closure,
        })
        .expect("complete closure must succeed");
        assert_eq!(receipt.elf_files_grafted, 1);
        make_dirs_writable_best_effort(&receipt.dest_path, 0);
    }

    #[test]
    fn grafts_single_file_store_entry_and_enforces_read_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let old_dep = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-dep-1");
        let new_dep = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-dep-2-much-longer-name");
        fs::create_dir_all(new_dep.join("lib")).expect("mkdir");
        let lib_so = build_synthetic_elf64(EM_X86_64, ET_DYN, None, None, None, &[]);
        fs::write(new_dep.join("lib/libdep.so.1"), &lib_so).expect("write");

        let src_file = store.join("cccc3333cccc3333cccc3333cccc3333-solo-tool");
        let bin = build_synthetic_elf64(EM_X86_64, ET_DYN, None, Some(&format!("{}/lib", old_dep.display())), None, &[
            "libdep.so.1",
        ]);
        fs::write(&src_file, &bin).expect("write solo");
        set_path_mode(&src_file, 0o755).expect("chmod");

        let mut replacements = BTreeMap::new();
        replacements.insert(old_dep.display().to_string(), new_dep.display().to_string());

        let dest_store = tmp.path().join("dest-single");
        let receipt = graft_store_entry(&GraftStoreEntryRequest {
            source_path: src_file,
            dest_store,
            replacements,
            closure_store_paths: BTreeSet::new(),
        })
        .expect("single-file graft");
        assert!(receipt.dest_path.is_file());
        assert!(receipt.output_entry_name.ends_with("-solo-tool-grafted"));
        assert_eq!(receipt.elf_files_grafted, 1);
        #[cfg(unix)]
        assert_eq!(file_mode_bits(&fs::symlink_metadata(&receipt.dest_path).expect("stat")), 0o555);
    }
}
