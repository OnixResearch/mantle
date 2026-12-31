//! Pure-Rust parallel recursive transitive closure graduation engine
//! (`mantle store graduate-closure`) and sealed linear
//! [`VerifiedClosureGraduation`] witness.
//!
//! Turns one or more `/nix/store/<32>-<name>` (or `/mantle/store/<32>-<name>`)
//! root store paths into a complete, immutable, prefix-relocated, optionally
//! TPM2/Ed25519 provenance-stamped and BPF-LSM-allowlisted `--dest-store`
//! (default `/mantle/store`) closure in a single deterministic pure-Rust pass
//! without invoking `patchelf`, `readelf`, `ldd`, `nix`, or any subprocess:
//!
//! 1. **Bounded deterministic transitive closure discovery:** walks symlinks, ELF64 `PT_INTERP` /
//!    `DT_RUNPATH` / `DT_RPATH` / `DT_NEEDED`, UTF-8 `#!` scripts, and
//!    `lib/systemd/**/*.{service,socket,timer,target,path}` unit files across all reachable store
//!    entries, rejecting any `..` symlink escape fail-closed and producing a cycle-safe topological
//!    ordering.
//! 2. **Parallel immutable relocation:** relocates every entry missing from `--dest-store` across a
//!    bounded [`std::thread::scope`] worker pool using
//!    [`crate::store_relocate::relocate_store_entry_immutable`], skipping entries already present
//!    in `--dest-store` without ever mutating them in place.
//! 3. **Post-relocation RUNPATH completeness verification:** re-verifies every ELF64 binary across
//!    the entire graduated closure via [`crate::elf_relocate::verify_relocatable_elf64_file`] (zero
//!    `/nix/store/` references remain) and asserts that every relocated `PT_INTERP` file,
//!    `DT_RUNPATH` / `DT_RPATH` directory, and absolute `DT_NEEDED` file exists inside
//!    `--dest-store`.
//! 4. **TPM2/Ed25519 `MANTLEPROV01` digest verification & atomic BPF-LSM allowlist emission:**
//!    cryptographically verifies every `MANTLEPROV01` trailer across newly graduated and existing
//!    ELFs via [`crate::elf_provenance::verify_elf_provenance`], enforces the hard `16,384` BPF map
//!    entry ceiling ([`MAX_BPF_LSM_ALLOWLIST_DIGESTS`]), and atomically writes sorted unique
//!    lowercase 64-hex digests (`0644`).
//! 5. **Linear witness sealing:** mints [`VerifiedClosureGraduation`] only after every invariant
//!    holds.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use crunch_store::is_canonical_blake3_hex;
use crunch_store::validate_nix_store_name;
use data_encoding::HEXLOWER;
use ed25519_dalek::VerifyingKey;
use serde::Serialize;

use crate::elf_provenance::ELF64_HEADER_SIZE_BYTES;
pub use crate::elf_provenance::HwAttestationKind;
use crate::elf_provenance::TRAILER_MAGIC;
use crate::elf_provenance::TRAILER_SIZE_BYTES;
use crate::elf_provenance::decode_elf_note_section;
use crate::elf_provenance::verify_elf_provenance;
use crate::elf_relocate::RelocateMode;
use crate::elf_relocate::is_nixpkgs_ca_placeholder_entry;
use crate::elf_relocate::relocate_elf64_bytes;
use crate::elf_relocate::verify_relocatable_elf64_file;
use crate::errors::RunError;
pub use crate::store_relocate::DEFAULT_DEST_STORE;
use crate::store_relocate::MAX_TEXT_REWRITE_BYTES;
pub use crate::store_relocate::RelocateProvenanceOptions;
pub use crate::store_relocate::RelocateStoreEntryReceipt;
use crate::store_relocate::RelocateStoreEntryRequest;
pub use crate::store_relocate::SigningKey;
pub use crate::store_relocate::StoreRelocateError;
use crate::store_relocate::contains_concrete_nix_store_ref;
use crate::store_relocate::file_contains_nix_store_bytes;
use crate::store_relocate::is_clean_passthrough_elf;
use crate::store_relocate::is_valid_store_to_store_symlink;
use crate::store_relocate::read_clean_utf8_text_file;
use crate::store_relocate::relocate_store_entry_immutable;
use crate::store_relocate::resolve_safe_store_symlink;

/// Canonical JSON receipt schema for `mantle store graduate-closure --json`.
pub const CLOSURE_GRADUATE_RECEIPT_SCHEMA_V1: &str = "mantle.store-graduate-closure-receipt.v1";

/// Hard BPF-LSM map ceiling for unique `MANTLEPROV01` ELF code BLAKE3 digests.
pub const MAX_BPF_LSM_ALLOWLIST_DIGESTS: usize = 16_384;

/// Default maximum number of store entries permitted in a single closure graduation.
pub const DEFAULT_MAX_CLOSURE_ENTRIES: usize = 16_384;

/// Hard upper bound on closure entries allowed by `--max-entries`.
pub const MAX_CLOSURE_ENTRIES_HARD: usize = 65_536;

/// Hard upper bound on parallel relocation worker threads.
pub const MAX_WORKER_THREADS: usize = 64;

const NIX_STORE_PREFIX: &str = "/nix/store";
const NIX_STORE_SLASH: &str = "/nix/store/";
const MANTLE_STORE_PREFIX: &str = "/mantle/store";
const MANTLE_STORE_SLASH: &str = "/mantle/store/";
const PROBE_DEST_STORE: &str = "/__mantle_closure_graduate_probe__";
const PROBE_DEST_SLASH: &str = "/__mantle_closure_graduate_probe__/";
const CLOSURE_DIGEST_DOMAIN_V1: &[u8] = b"mantle.closure-graduation.v1\0";
const ELF64_PHDR_BYTES: usize = 56;
const ET_EXEC: u16 = 2;
const PT_INTERP: u32 = 3;
const STORE_HASH_CHARS: usize = 32;
const MAX_STORE_PREFIX_BYTES: usize = 512;
const MAX_WALK_DEPTH: usize = 64;
const MAX_ENTRY_NODES: usize = 250_000;
const MAX_TEXT_SCAN_BYTES: u64 = MAX_TEXT_REWRITE_BYTES;
const ALLOWLIST_FILE_MODE: u32 = 0o644;

static ALLOWLIST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns a bounded default concurrency level for parallel closure relocation.
pub fn default_worker_jobs() -> usize {
    std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(4).clamp(1, 32)
}

/// Request parameters for [`graduate_closure`].
pub struct GraduateClosureRequest<'a> {
    /// One or more concrete root store paths (e.g. `/nix/store/<32>-<name>` or
    /// `/mantle/store/<32>-<name>`).
    pub root_paths: &'a [PathBuf],
    /// Destination store prefix (default `/mantle/store`; never `/nix/store`).
    pub dest_store: &'a Path,
    /// Optional additional source store directories searched when resolving
    /// transitive references (parent directories of `root_paths` are always
    /// searched automatically).
    pub extra_source_stores: &'a [PathBuf],
    /// Optional TPM2 / Apple m1n1 / software-ephemeral provenance stamping
    /// options passed to [`relocate_store_entry_immutable`].
    pub provenance: Option<RelocateProvenanceOptions<'a>>,
    /// Optional output file for sorted unique 64-hex `MANTLEPROV01` digests
    /// written atomically (`0644`).
    pub allowlist_out: Option<&'a Path>,
    /// Maximum number of transitive store entries permitted (`1..=MAX_CLOSURE_ENTRIES_HARD`).
    pub max_entries: usize,
    /// Maximum number of worker threads in the bounded `std::thread::scope` pool
    /// (`1..=MAX_WORKER_THREADS`).
    pub max_jobs: usize,
    /// Maximum unique `MANTLEPROV01` digests permitted in the BPF-LSM allowlist
    /// (`1..=MAX_BPF_LSM_ALLOWLIST_DIGESTS`).
    pub max_allowlist_digests: usize,
}

/// Additional post-graduation verification options for [`graduate_closure_with_options`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GraduateClosureOptions {
    /// When `true`, audits every graduated output entry after relocation (ELF headers,
    /// ELF raw `/nix/store/` bytes, symlinks, and clean UTF-8 text files) and fails closed
    /// with [`ClosureGraduateError::ResidualSourceRefs`] listing every offending path if any
    /// `/nix/store/` reference survives.
    pub verify_zero_source_refs: bool,
}

/// Classification of a surviving `/nix/store/` reference detected by the post-graduation
/// zero-source-ref verification gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRefViolationKind {
    /// Active ELF `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, or `DT_NEEDED` header reference.
    ElfHeader,
    /// Raw `/nix/store/` byte sequence remaining inside an ELF binary image.
    ElfRawBytes,
    /// Symlink whose target still references `/nix/store`.
    SymlinkTarget,
    /// Clean UTF-8 text file containing a surviving `/nix/store/<32-char>-<name>` reference.
    Utf8TextFile,
}

/// Structured record for a single offending path detected by the post-graduation
/// zero-source-ref verification gate.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct SourceRefViolation {
    pub path: PathBuf,
    pub kind: SourceRefViolationKind,
    pub detail: String,
}

/// One discovered store entry in [`DiscoveredClosureGraph`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ClosureGraphNode {
    /// Store entry basename (`<32-char-hash>-<name>`).
    pub entry_name: String,
    /// Concrete path inspected during discovery (in `dest_store` if already
    /// present, otherwise in its resolved source store).
    pub source_path: PathBuf,
    /// Whether `<dest_store>/<entry_name>` already existed before graduation.
    pub already_in_dest: bool,
    /// Direct in-closure dependency entry basenames (sorted, deduplicated).
    pub dependencies: Vec<String>,
}

/// Deterministic cycle-safe transitive closure graph produced by
/// [`discover_transitive_closure`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiscoveredClosureGraph {
    /// Root store entry basenames (sorted, deduplicated).
    pub root_entries: Vec<String>,
    /// All discovered entry basenames in deterministic dependency-first
    /// topological order.
    pub topological_entries: Vec<String>,
    /// Number of cycle edges deterministically broken while computing
    /// `topological_entries`.
    pub cycles_broken: usize,
    /// Map of every discovered store entry basename to its graph metadata.
    pub nodes: BTreeMap<String, ClosureGraphNode>,
    /// Any store entry basenames referenced by closure files that were not
    /// present on disk in any configured store directory.
    pub unresolved_references: BTreeMap<String, Vec<String>>,
}

/// Deterministic record for one newly graduated store entry inside
/// [`VerifiedClosureGraduation`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GraduatedEntryRecord {
    /// Store entry basename (`<32-char-hash>-<name>`).
    pub entry_name: String,
    /// Immutable relocation receipt returned by [`relocate_store_entry_immutable`].
    pub receipt: RelocateStoreEntryReceipt,
}

/// Fail-closed error returned by [`discover_transitive_closure`],
/// [`graduate_closure`], and [`write_bpf_lsm_allowlist_atomic`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClosureGraduateError {
    /// Caller supplied zero root store paths.
    EmptyRootPaths,
    /// Destination store prefix is invalid or targets `/nix/store`.
    InvalidDestStore(String),
    /// A root store path is missing, contains `..`, or is a symlink/special file.
    InvalidRootPath(String),
    /// A store entry basename does not match `<32-char-hash>-<name>`.
    InvalidStoreEntryName(String),
    /// A configured bound (`max_entries`, `max_jobs`, or `max_allowlist_digests`)
    /// is zero or exceeds its hard ceiling.
    InvalidLimit(String),
    /// Symlink escapes its store entry root via `..` or contains unsafe bytes.
    UnsafeSymlink { path: String, target: String },
    /// Directory walk depth, node count, or file type violated safety bounds.
    InvalidTreeStructure(String),
    /// Transitive closure size exceeded the configured `max_entries` bound.
    MaxEntriesExceeded { limit: usize },
    /// Pure-Rust ELF64 inspection or post-relocation verification failed.
    ElfInspectionFailed { path: String, detail: String },
    /// Immutable relocation of a closure entry failed.
    RelocationFailed {
        entry_name: String,
        source: StoreRelocateError,
    },
    /// A relocated ELF binary's `PT_INTERP` path does not exist inside `dest_store`.
    MissingInterpDependency { elf_path: PathBuf, interp: String },
    /// A relocated ELF binary's `DT_RUNPATH`/`DT_RPATH` directory does not exist inside
    /// `dest_store`.
    MissingRunpathDependency { elf_path: PathBuf, runpath_dir: String },
    /// A relocated ELF binary's absolute `DT_NEEDED` file does not exist inside `dest_store`.
    MissingNeededDependency { elf_path: PathBuf, needed: String },
    /// Cryptographic `MANTLEPROV01` provenance verification failed on an ELF in the closure.
    ProvenanceVerificationFailed { path: PathBuf, detail: String },
    /// Unique `MANTLEPROV01` digest count exceeded the BPF-LSM map ceiling.
    AllowlistLimitExceeded { count: usize, limit: usize },
    /// A digest submitted for BPF-LSM allowlist output was not 64 lowercase hex chars.
    InvalidAllowlistDigest(String),
    /// Post-graduation zero-source-ref audit found surviving `/nix/store/` references.
    ResidualSourceRefs { violations: Vec<SourceRefViolation> },
    /// Filesystem I/O failure.
    Io { path: String, detail: String },
}

impl fmt::Display for ClosureGraduateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRootPaths => write!(f, "graduate-closure requires at least one root store path"),
            Self::InvalidDestStore(msg) => write!(f, "invalid dest_store: {msg}"),
            Self::InvalidRootPath(msg) => write!(f, "invalid root store path: {msg}"),
            Self::InvalidStoreEntryName(msg) => write!(f, "invalid store entry basename: {msg}"),
            Self::InvalidLimit(msg) => write!(f, "invalid closure graduation bound: {msg}"),
            Self::UnsafeSymlink { path, target } => {
                write!(f, "unsafe symlink rejected at {path} -> {target}")
            }
            Self::InvalidTreeStructure(msg) => write!(f, "invalid store entry tree: {msg}"),
            Self::MaxEntriesExceeded { limit } => {
                write!(f, "transitive closure exceeded maximum entries bound ({limit})")
            }
            Self::ElfInspectionFailed { path, detail } => {
                write!(f, "ELF64 inspection/verification failed for {path}: {detail}")
            }
            Self::RelocationFailed { entry_name, source } => {
                write!(f, "immutable relocation failed for closure entry '{entry_name}': {source}")
            }
            Self::MissingInterpDependency { elf_path, interp } => write!(
                f,
                "RUNPATH completeness failed: ELF '{}' references missing PT_INTERP '{}'",
                elf_path.display(),
                interp
            ),
            Self::MissingRunpathDependency { elf_path, runpath_dir } => write!(
                f,
                "RUNPATH completeness failed: ELF '{}' references missing RUNPATH/RPATH directory '{}'",
                elf_path.display(),
                runpath_dir
            ),
            Self::MissingNeededDependency { elf_path, needed } => write!(
                f,
                "RUNPATH completeness failed: ELF '{}' references missing absolute DT_NEEDED '{}'",
                elf_path.display(),
                needed
            ),
            Self::ProvenanceVerificationFailed { path, detail } => {
                write!(f, "MANTLEPROV01 provenance verification failed for '{}': {detail}", path.display())
            }
            Self::AllowlistLimitExceeded { count, limit } => {
                write!(f, "BPF-LSM allowlist digest count ({count}) exceeds hard map ceiling ({limit})")
            }
            Self::InvalidAllowlistDigest(digest) => {
                write!(f, "invalid BPF-LSM allowlist digest '{digest}': expected 64 lowercase hexadecimal chars")
            }
            Self::ResidualSourceRefs { violations } => {
                write!(
                    f,
                    "post-graduation zero-source-ref verification failed: {} surviving /nix/store/ reference(s):",
                    violations.len()
                )?;
                for violation in violations {
                    write!(f, " [{} ({:?}): {}]", violation.path.display(), violation.kind, violation.detail)?;
                }
                Ok(())
            }
            Self::Io { path, detail } => write!(f, "filesystem error at {path}: {detail}"),
        }
    }
}

impl std::error::Error for ClosureGraduateError {}

impl From<ClosureGraduateError> for RunError {
    fn from(err: ClosureGraduateError) -> Self {
        Self::Build(err.to_string())
    }
}

/// Non-forgeable linear witness proving an entire transitive store closure has
/// been discovered within bounds, immutably graduated into `--dest-store`
/// without mutating existing entries, verified free of `/nix/store/` ELF
/// references with complete `PT_INTERP` / `DT_RUNPATH` / `DT_RPATH` resolution,
/// and (when configured) stamped and emitted to an atomic BPF-LSM allowlist
/// within the `16,384`-digest map ceiling.
///
/// External callers cannot struct-construct, clone, copy, default-construct,
/// or deserialize this witness; it is constructible exclusively inside
/// `src/closure_graduate.rs` by [`graduate_closure`].
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use mantle::closure_graduate::VerifiedClosureGraduation;
///
/// let _forged = VerifiedClosureGraduation {
///     schema: String::from("mantle.store-graduate-closure-receipt.v1"),
///     root_paths: vec![PathBuf::from("/nix/store/0000000000000000000000000000000a-forged")],
///     dest_store: PathBuf::from("/mantle/store"),
///     topological_entries: Vec::new(),
///     graduated_entries: Vec::new(),
///     skipped_existing_entries: Vec::new(),
///     total_entries: 0,
///     graduated_count: 0,
///     skipped_existing_count: 0,
///     cycles_broken: 0,
///     elf_files_verified: 0,
///     runpath_dirs_verified: 0,
///     interp_paths_verified: 0,
///     reflinked_files: 0,
///     hardlinked_files: 0,
///     copied_files: 0,
///     cow_bytes_saved: 0,
///     stamped_elf_digests: Vec::new(),
///     allowlist_out: None,
///     hw_attestation_kind: None,
///     signer_pubkey_hex: None,
///     closure_blake3_hex: String::new(),
/// };
/// ```
///
/// ```compile_fail
/// use mantle::closure_graduate::VerifiedClosureGraduation;
///
/// fn duplicate_witness(w: &VerifiedClosureGraduation) -> VerifiedClosureGraduation {
///     w.clone()
/// }
/// ```
///
/// ```compile_fail
/// use mantle::closure_graduate::VerifiedClosureGraduation;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedClosureGraduation>();
/// ```
///
/// ```compile_fail
/// use mantle::closure_graduate::VerifiedClosureGraduation;
///
/// let _forged: VerifiedClosureGraduation = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedClosureGraduation {
    schema: String,
    root_paths: Vec<PathBuf>,
    dest_store: PathBuf,
    topological_entries: Vec<String>,
    graduated_entries: Vec<GraduatedEntryRecord>,
    skipped_existing_entries: Vec<String>,
    total_entries: usize,
    graduated_count: usize,
    skipped_existing_count: usize,
    cycles_broken: usize,
    elf_files_verified: usize,
    runpath_dirs_verified: usize,
    interp_paths_verified: usize,
    reflinked_files: u64,
    hardlinked_files: u64,
    copied_files: u64,
    cow_bytes_saved: u64,
    stamped_elf_digests: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowlist_out: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hw_attestation_kind: Option<HwAttestationKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signer_pubkey_hex: Option<String>,
    closure_blake3_hex: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    zero_source_refs_verified: bool,
    #[serde(skip)]
    _sealed: (),
}

impl VerifiedClosureGraduation {
    /// Canonical JSON receipt schema version (`mantle.store-graduate-closure-receipt.v1`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Normalized root store paths submitted to [`graduate_closure`].
    pub fn root_paths(&self) -> &[PathBuf] {
        &self.root_paths
    }

    /// Verified destination store root (never `/nix/store`).
    pub fn dest_store(&self) -> &Path {
        &self.dest_store
    }

    /// All closure store entry basenames in deterministic dependency-first
    /// topological order.
    pub fn topological_entries(&self) -> &[String] {
        &self.topological_entries
    }

    /// Newly graduated store entries (sorted deterministically by entry name).
    pub fn graduated_entries(&self) -> &[GraduatedEntryRecord] {
        &self.graduated_entries
    }

    /// Store entry basenames that already existed in `dest_store` and were
    /// skipped without in-place mutation (sorted deterministically).
    pub fn skipped_existing_entries(&self) -> &[String] {
        &self.skipped_existing_entries
    }

    /// Total number of store entries in the graduated closure.
    pub const fn total_entries(&self) -> usize {
        self.total_entries
    }

    /// Count of entries newly relocated into `dest_store`.
    pub const fn graduated_count(&self) -> usize {
        self.graduated_count
    }

    /// Count of entries skipped because they already existed in `dest_store`.
    pub const fn skipped_existing_count(&self) -> usize {
        self.skipped_existing_count
    }

    /// Count of cycle edges deterministically broken during topological sorting.
    pub const fn cycles_broken(&self) -> usize {
        self.cycles_broken
    }

    /// Count of ELF64 binaries verified free of `/nix/store/` references across the closure.
    pub const fn elf_files_verified(&self) -> usize {
        self.elf_files_verified
    }

    /// Count of relocated `DT_RUNPATH`/`DT_RPATH` store directories verified present.
    pub const fn runpath_dirs_verified(&self) -> usize {
        self.runpath_dirs_verified
    }

    /// Count of relocated `PT_INTERP` paths verified present inside `dest_store`.
    pub const fn interp_paths_verified(&self) -> usize {
        self.interp_paths_verified
    }

    /// Total untouched files materialized via kernel `FICLONE` CoW reflinks across newly graduated
    /// entries.
    pub const fn reflinked_files(&self) -> u64 {
        self.reflinked_files
    }

    /// Total untouched read-only files materialized via zero-copy hardlinks across newly graduated
    /// entries.
    pub const fn hardlinked_files(&self) -> u64 {
        self.hardlinked_files
    }

    /// Total files freshly allocated (rewritten ELFs, scripts, systemd units, or byte-copy
    /// fallbacks) across newly graduated entries.
    pub const fn copied_files(&self) -> u64 {
        self.copied_files
    }

    /// Total bytes of disk writes avoided via CoW reflinks and zero-copy hardlinks across newly
    /// graduated entries.
    pub const fn cow_bytes_saved(&self) -> u64 {
        self.cow_bytes_saved
    }

    /// Sorted unique lowercase 64-hex `MANTLEPROV01` code BLAKE3 digests
    /// verified across all graduated and existing ELFs in the closure.
    pub fn stamped_elf_digests(&self) -> &[String] {
        &self.stamped_elf_digests
    }

    /// Optional BPF-LSM allowlist file written atomically (`0644`).
    pub fn allowlist_out(&self) -> Option<&Path> {
        self.allowlist_out.as_deref()
    }

    /// Hardware attestation root-of-trust kind used during stamping, if enabled.
    pub const fn hw_attestation_kind(&self) -> Option<HwAttestationKind> {
        self.hw_attestation_kind
    }

    /// Lowercase 64-hex Ed25519 verifying key used for stamping, if enabled.
    pub fn signer_pubkey_hex(&self) -> Option<&str> {
        self.signer_pubkey_hex.as_deref()
    }

    /// Deterministic BLAKE3 digest binding the verified closure graph and
    /// verified ELF digests.
    pub fn closure_blake3_hex(&self) -> &str {
        &self.closure_blake3_hex
    }

    /// Whether the strict post-graduation zero-source-ref verification gate ran and passed.
    pub const fn zero_source_refs_verified(&self) -> bool {
        self.zero_source_refs_verified
    }
}

/// Discovers the bounded deterministic transitive closure reachable from
/// `root_paths` by scanning symlinks, ELF64 `PT_INTERP` / `DT_RUNPATH` /
/// `DT_RPATH` / `DT_NEEDED`, UTF-8 `#!` scripts, and
/// `lib/systemd/**/*.{service,socket,timer,target,path}` unit files.
pub fn discover_transitive_closure(
    root_paths: &[PathBuf],
    dest_store: &Path,
    extra_source_stores: &[PathBuf],
    max_entries: usize,
) -> Result<DiscoveredClosureGraph, ClosureGraduateError> {
    if root_paths.is_empty() {
        return Err(ClosureGraduateError::EmptyRootPaths);
    }
    if max_entries == 0 || max_entries > MAX_CLOSURE_ENTRIES_HARD {
        return Err(ClosureGraduateError::InvalidLimit(format!(
            "max_entries ({max_entries}) must be within 1..={MAX_CLOSURE_ENTRIES_HARD}"
        )));
    }
    let normalized_dest = validate_dest_store(dest_store)?;
    let dest_store_path = PathBuf::from(&normalized_dest);

    let (roots, search_stores) = prepare_roots_and_search_stores(root_paths, &dest_store_path, extra_source_stores)?;
    let scan_prefixes = build_scan_prefixes(&normalized_dest, &search_stores);

    let mut nodes: BTreeMap<String, ClosureGraphNode> = BTreeMap::new();
    let mut unresolved_references: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut root_entries: Vec<String> = Vec::with_capacity(roots.len());

    for (entry_name, concrete_root) in roots {
        let dest_candidate = dest_store_path.join(&entry_name);
        let already_in_dest = path_exists_lstat(&dest_candidate)?;
        let inspect_path = if already_in_dest { dest_candidate } else { concrete_root };
        if !nodes.contains_key(&entry_name) {
            if nodes.len() >= max_entries {
                return Err(ClosureGraduateError::MaxEntriesExceeded { limit: max_entries });
            }
            nodes.insert(entry_name.clone(), ClosureGraphNode {
                entry_name: entry_name.clone(),
                source_path: inspect_path,
                already_in_dest,
                dependencies: Vec::new(),
            });
            queue.push_back(entry_name.clone());
        }
        root_entries.push(entry_name);
    }
    root_entries.sort();
    root_entries.dedup();

    let mut popped_count: usize = 0;
    while let Some(current_name) = queue.pop_front() {
        popped_count = popped_count.saturating_add(1);
        assert!(popped_count <= max_entries, "BFS queue visits bounded by max_entries");

        let inspect_path = nodes.get(&current_name).map(|n| n.source_path.clone()).ok_or_else(|| {
            ClosureGraduateError::InvalidTreeStructure(format!("missing graph node '{current_name}'"))
        })?;

        let referenced = scan_entry_for_store_references(&inspect_path, &scan_prefixes, &normalized_dest)?;
        let mut in_closure_deps: BTreeSet<String> = BTreeSet::new();
        let mut missing_deps: BTreeSet<String> = BTreeSet::new();

        for dep_name in referenced {
            if dep_name == current_name {
                continue;
            }
            if nodes.contains_key(&dep_name) {
                in_closure_deps.insert(dep_name);
                continue;
            }
            if let Some((dep_path, dep_in_dest)) =
                resolve_dependency_on_disk(&dep_name, &dest_store_path, &search_stores)?
            {
                if nodes.len() >= max_entries {
                    return Err(ClosureGraduateError::MaxEntriesExceeded { limit: max_entries });
                }
                nodes.insert(dep_name.clone(), ClosureGraphNode {
                    entry_name: dep_name.clone(),
                    source_path: dep_path,
                    already_in_dest: dep_in_dest,
                    dependencies: Vec::new(),
                });
                queue.push_back(dep_name.clone());
                in_closure_deps.insert(dep_name);
            } else if !is_nixpkgs_ca_placeholder_entry(&dep_name) {
                missing_deps.insert(dep_name);
            }
        }

        if let Some(node) = nodes.get_mut(&current_name) {
            node.dependencies = in_closure_deps.into_iter().collect();
        }
        if !missing_deps.is_empty() {
            unresolved_references.insert(current_name, missing_deps.into_iter().collect());
        }
    }

    let (topological_entries, cycles_broken) = compute_cycle_safe_topological_order(&nodes);
    assert_eq!(topological_entries.len(), nodes.len());

    Ok(DiscoveredClosureGraph {
        root_entries,
        topological_entries,
        cycles_broken,
        nodes,
        unresolved_references,
    })
}

/// Runs the complete parallel recursive transitive closure graduation pipeline
/// and mints a sealed linear [`VerifiedClosureGraduation`] witness iff every
/// discovery, immutable relocation, RUNPATH completeness, provenance, and
/// BPF-LSM allowlist invariant succeeds.
pub fn graduate_closure(
    request: &GraduateClosureRequest<'_>,
) -> Result<VerifiedClosureGraduation, ClosureGraduateError> {
    graduate_closure_with_options(request, GraduateClosureOptions::default())
}

/// Runs the complete parallel recursive transitive closure graduation pipeline
/// with explicit [`GraduateClosureOptions`] (such as `verify_zero_source_refs`).
pub fn graduate_closure_with_options(
    request: &GraduateClosureRequest<'_>,
    options: GraduateClosureOptions,
) -> Result<VerifiedClosureGraduation, ClosureGraduateError> {
    validate_request_bounds(request)?;
    let normalized_dest = validate_dest_store(request.dest_store)?;
    let dest_store_path = PathBuf::from(&normalized_dest);

    let normalized_roots: Vec<PathBuf> = request.root_paths.iter().map(|p| strip_trailing_slashes(p)).collect();
    let graph = discover_transitive_closure(
        &normalized_roots,
        &dest_store_path,
        request.extra_source_stores,
        request.max_entries,
    )?;

    fs::create_dir_all(&dest_store_path).map_err(|err| ClosureGraduateError::Io {
        path: normalized_dest.clone(),
        detail: err.to_string(),
    })?;

    let mut skipped_existing_entries: Vec<String> = Vec::new();
    let mut work_items: Vec<ClosureGraphNode> = Vec::new();

    for entry_name in &graph.topological_entries {
        let node = graph
            .nodes
            .get(entry_name)
            .ok_or_else(|| ClosureGraduateError::InvalidTreeStructure(format!("missing node '{entry_name}'")))?;
        let dest_entry = dest_store_path.join(entry_name);
        if node.already_in_dest || path_exists_lstat(&dest_entry)? {
            skipped_existing_entries.push(entry_name.clone());
        } else {
            work_items.push(node.clone());
        }
    }
    skipped_existing_entries.sort();

    let graduated_entries =
        relocate_entries_in_parallel(&work_items, &dest_store_path, request.provenance.as_ref(), request.max_jobs)?;
    let newly_graduated_set: BTreeSet<String> = graduated_entries.iter().map(|rec| rec.entry_name.clone()).collect();

    let mut source_store_roots: Vec<PathBuf> = Vec::new();
    for root_str in &normalized_roots {
        if let Some(parent) = Path::new(root_str).parent()
            && parent != dest_store_path
            && !source_store_roots.iter().any(|p| p == parent)
        {
            source_store_roots.push(parent.to_path_buf());
        }
    }
    for extra in request.extra_source_stores {
        if *extra != dest_store_path && !source_store_roots.iter().any(|p| p == extra) {
            source_store_roots.push(extra.clone());
        }
    }
    let nix_store = PathBuf::from(NIX_STORE_PREFIX);
    if dest_store_path != nix_store && !source_store_roots.iter().any(|p| p == &nix_store) {
        source_store_roots.push(nix_store);
    }

    let expected_signer_vk = request.provenance.as_ref().map(|prov| prov.signing_key.verifying_key());
    let verification = verify_closure_post_graduation(
        &graph.topological_entries,
        &newly_graduated_set,
        &dest_store_path,
        &normalized_dest,
        &source_store_roots,
        expected_signer_vk.as_ref(),
        request.provenance.is_some(),
    )?;

    if options.verify_zero_source_refs {
        verify_closure_zero_source_refs(&graph.topological_entries, &dest_store_path)?;
    }

    if verification.stamped_digests.len() > request.max_allowlist_digests {
        return Err(ClosureGraduateError::AllowlistLimitExceeded {
            count: verification.stamped_digests.len(),
            limit: request.max_allowlist_digests,
        });
    }

    if let Some(out_path) = request.allowlist_out {
        let written =
            write_bpf_lsm_allowlist_atomic(out_path, &verification.stamped_digests, request.max_allowlist_digests)?;
        assert_eq!(written, verification.stamped_digests.len());
    }

    let stamped_elf_digests: Vec<String> = verification.stamped_digests.into_iter().collect();
    let closure_blake3_hex =
        compute_closure_digest(&graph.topological_entries, &verification.verified_elf_digests, &stamped_elf_digests);

    let total_entries = graph.topological_entries.len();
    let graduated_count = graduated_entries.len();
    let skipped_existing_count = skipped_existing_entries.len();
    assert_eq!(graduated_count.saturating_add(skipped_existing_count), total_entries);

    let mut reflinked_files: u64 = 0;
    let mut hardlinked_files: u64 = 0;
    let mut copied_files: u64 = 0;
    let mut cow_bytes_saved: u64 = 0;
    for rec in &graduated_entries {
        reflinked_files = reflinked_files.saturating_add(rec.receipt.reflinked_files);
        hardlinked_files = hardlinked_files.saturating_add(rec.receipt.hardlinked_files);
        copied_files = copied_files.saturating_add(rec.receipt.copied_files);
        cow_bytes_saved = cow_bytes_saved.saturating_add(rec.receipt.cow_bytes_saved);
    }

    Ok(VerifiedClosureGraduation {
        schema: CLOSURE_GRADUATE_RECEIPT_SCHEMA_V1.to_string(),
        root_paths: normalized_roots,
        dest_store: dest_store_path,
        topological_entries: graph.topological_entries,
        graduated_entries,
        skipped_existing_entries,
        total_entries,
        graduated_count,
        skipped_existing_count,
        cycles_broken: graph.cycles_broken,
        elf_files_verified: verification.elf_files_verified,
        runpath_dirs_verified: verification.runpath_dirs_verified,
        interp_paths_verified: verification.interp_paths_verified,
        reflinked_files,
        hardlinked_files,
        copied_files,
        cow_bytes_saved,
        stamped_elf_digests,
        allowlist_out: request.allowlist_out.map(Path::to_path_buf),
        hw_attestation_kind: request.provenance.as_ref().map(|p| p.hw_attestation_kind),
        signer_pubkey_hex: expected_signer_vk.map(|vk| HEXLOWER.encode(vk.as_bytes())),
        closure_blake3_hex,
        zero_source_refs_verified: options.verify_zero_source_refs,
        _sealed: (),
    })
}

/// Audits every graduated output entry under `dest_store_path` for surviving `/nix/store/`
/// references across ELF headers, raw ELF image bytes, symlink targets, and clean UTF-8 text
/// files. Fails closed with [`ClosureGraduateError::ResidualSourceRefs`] listing every offending
/// path deterministically if any reference survives.
pub fn verify_closure_zero_source_refs(
    entry_names: &[String],
    dest_store_path: &Path,
) -> Result<(), ClosureGraduateError> {
    let mut sorted_entries: Vec<&String> = entry_names.iter().collect();
    sorted_entries.sort();
    sorted_entries.dedup();

    let mut violations: Vec<SourceRefViolation> = Vec::new();
    for entry_name in sorted_entries {
        let entry_root = dest_store_path.join(entry_name);
        audit_entry_zero_source_refs(&entry_root, &mut violations)?;
    }

    violations.sort();
    if !violations.is_empty() {
        return Err(ClosureGraduateError::ResidualSourceRefs { violations });
    }
    Ok(())
}

/// Validates and atomically writes sorted unique lowercase 64-hex `MANTLEPROV01`
/// digests (`0644`) to `out_path`, enforcing `max_digests <= MAX_BPF_LSM_ALLOWLIST_DIGESTS`.
pub fn write_bpf_lsm_allowlist_atomic(
    out_path: &Path,
    digests: &BTreeSet<String>,
    max_digests: usize,
) -> Result<usize, ClosureGraduateError> {
    if max_digests == 0 || max_digests > MAX_BPF_LSM_ALLOWLIST_DIGESTS {
        return Err(ClosureGraduateError::InvalidLimit(format!(
            "max_allowlist_digests ({max_digests}) must be within 1..={MAX_BPF_LSM_ALLOWLIST_DIGESTS}"
        )));
    }
    if digests.len() > max_digests {
        return Err(ClosureGraduateError::AllowlistLimitExceeded {
            count: digests.len(),
            limit: max_digests,
        });
    }
    for digest in digests {
        if !is_canonical_blake3_hex(digest) {
            return Err(ClosureGraduateError::InvalidAllowlistDigest(digest.clone()));
        }
    }

    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| ClosureGraduateError::Io {
        path: parent.display().to_string(),
        detail: err.to_string(),
    })?;

    let mut payload = String::with_capacity(digests.len().saturating_mul(65));
    for digest in digests {
        payload.push_str(digest);
        payload.push('\n');
    }

    let seq = ALLOWLIST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".tmp-mantle-allowlist-{}-{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        set_path_mode(&tmp_path, ALLOWLIST_FILE_MODE)?;
        fs::rename(&tmp_path, out_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ClosureGraduateError::Io {
            path: out_path.display().to_string(),
            detail: err.to_string(),
        });
    }

    fsync_directory(parent)?;
    Ok(digests.len())
}

// ---------------------------------------------------------------------------
// Validation & discovery helpers
// ---------------------------------------------------------------------------

fn validate_request_bounds(request: &GraduateClosureRequest<'_>) -> Result<(), ClosureGraduateError> {
    if request.root_paths.is_empty() {
        return Err(ClosureGraduateError::EmptyRootPaths);
    }
    if request.max_entries == 0 || request.max_entries > MAX_CLOSURE_ENTRIES_HARD {
        return Err(ClosureGraduateError::InvalidLimit(format!(
            "max_entries ({}) must be within 1..={MAX_CLOSURE_ENTRIES_HARD}",
            request.max_entries
        )));
    }
    if request.max_jobs == 0 || request.max_jobs > MAX_WORKER_THREADS {
        return Err(ClosureGraduateError::InvalidLimit(format!(
            "max_jobs ({}) must be within 1..={MAX_WORKER_THREADS}",
            request.max_jobs
        )));
    }
    if request.max_allowlist_digests == 0 || request.max_allowlist_digests > MAX_BPF_LSM_ALLOWLIST_DIGESTS {
        return Err(ClosureGraduateError::InvalidLimit(format!(
            "max_allowlist_digests ({}) must be within 1..={MAX_BPF_LSM_ALLOWLIST_DIGESTS}",
            request.max_allowlist_digests
        )));
    }
    Ok(())
}

fn validate_dest_store(dest_store: &Path) -> Result<String, ClosureGraduateError> {
    let raw = dest_store.to_str().ok_or_else(|| {
        ClosureGraduateError::InvalidDestStore("destination store path must be valid UTF-8".to_string())
    })?;
    if raw.len() < 2 || raw.len() > MAX_STORE_PREFIX_BYTES {
        return Err(ClosureGraduateError::InvalidDestStore(format!(
            "destination store path length out of bounds: {raw:?}"
        )));
    }
    if !raw.starts_with('/') {
        return Err(ClosureGraduateError::InvalidDestStore(format!(
            "destination store must be an absolute path: {raw:?}"
        )));
    }
    if raw.contains("//") || raw.contains("..") {
        return Err(ClosureGraduateError::InvalidDestStore(format!(
            "destination store must not contain '//' or '..': {raw:?}"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'@' | b'+'))
    {
        return Err(ClosureGraduateError::InvalidDestStore(format!(
            "destination store contains unsafe characters: {raw:?}"
        )));
    }
    for comp in dest_store.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err(ClosureGraduateError::InvalidDestStore(format!(
                "destination store must not contain '.' or '..': {raw:?}"
            )));
        }
    }
    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return Err(ClosureGraduateError::InvalidDestStore("destination store cannot be '/'".to_string()));
    }
    if normalized == NIX_STORE_PREFIX || normalized.starts_with(NIX_STORE_SLASH) || normalized == "/nix" {
        return Err(ClosureGraduateError::InvalidDestStore(format!(
            "destination store must not target /nix/store (got {raw:?})"
        )));
    }
    assert!(normalized.starts_with('/'));
    assert!(!normalized.ends_with('/'));
    Ok(normalized.to_string())
}

type PreparedRootsAndStores = (Vec<(String, PathBuf)>, Vec<PathBuf>);

fn prepare_roots_and_search_stores(
    root_paths: &[PathBuf],
    dest_store_path: &Path,
    extra_source_stores: &[PathBuf],
) -> Result<PreparedRootsAndStores, ClosureGraduateError> {
    let mut roots: Vec<(String, PathBuf)> = Vec::with_capacity(root_paths.len());
    let mut search_stores: Vec<PathBuf> = Vec::new();
    let mut seen_stores: BTreeSet<PathBuf> = BTreeSet::new();

    for extra in extra_source_stores {
        let cleaned = strip_trailing_slashes(extra);
        if seen_stores.insert(cleaned.clone()) {
            search_stores.push(cleaned);
        }
    }

    let mut uses_real_mantle_store = dest_store_path == Path::new(MANTLE_STORE_PREFIX);
    for raw_root in root_paths {
        let cleaned = strip_trailing_slashes(raw_root);
        validate_concrete_store_entry_path(&cleaned)?;
        let entry_name = parse_store_entry_basename(&cleaned)?;
        if let Some(parent) = cleaned.parent() {
            let parent_cleaned = strip_trailing_slashes(parent);
            if parent_cleaned == Path::new(MANTLE_STORE_PREFIX) {
                uses_real_mantle_store = true;
            }
            if !parent_cleaned.as_os_str().is_empty() && seen_stores.insert(parent_cleaned.clone()) {
                search_stores.push(parent_cleaned);
            }
        }
        roots.push((entry_name, cleaned));
    }

    if uses_real_mantle_store {
        let nix_path = PathBuf::from(NIX_STORE_PREFIX);
        if seen_stores.insert(nix_path.clone()) {
            search_stores.push(nix_path);
        }
    }

    roots.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((roots, search_stores))
}

fn build_scan_prefixes(normalized_dest: &str, search_stores: &[PathBuf]) -> Vec<String> {
    let mut prefixes: BTreeSet<String> = BTreeSet::new();
    prefixes.insert(NIX_STORE_SLASH.to_string());
    prefixes.insert(MANTLE_STORE_SLASH.to_string());
    prefixes.insert(PROBE_DEST_SLASH.to_string());
    prefixes.insert(format!("{normalized_dest}/"));
    for store in search_stores {
        if let Some(s) = store.to_str() {
            let trimmed = s.trim_end_matches('/');
            if !trimmed.is_empty() && trimmed != "/" {
                prefixes.insert(format!("{trimmed}/"));
            }
        }
    }
    prefixes.into_iter().collect()
}

fn validate_concrete_store_entry_path(path: &Path) -> Result<fs::Metadata, ClosureGraduateError> {
    if path.as_os_str().is_empty() {
        return Err(ClosureGraduateError::InvalidRootPath("root store path must not be empty".to_string()));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ClosureGraduateError::InvalidRootPath(format!(
                "root store path must not contain '..' traversal: {}",
                path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|err| ClosureGraduateError::InvalidRootPath(format!("cannot stat '{}': {err}", path.display())))?;
    if meta.file_type().is_symlink() {
        if !is_valid_store_to_store_symlink(path) {
            return Err(ClosureGraduateError::InvalidRootPath(format!(
                "root store path '{}' must not be a raw symlink; pass the concrete store entry path",
                path.display()
            )));
        }
    } else if !meta.is_dir() && !meta.is_file() {
        return Err(ClosureGraduateError::InvalidRootPath(format!(
            "root store path '{}' must be a directory or regular file",
            path.display()
        )));
    }
    Ok(meta)
}

fn parse_store_entry_basename(path: &Path) -> Result<String, ClosureGraduateError> {
    let basename = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        ClosureGraduateError::InvalidStoreEntryName(format!("path '{}' has no valid UTF-8 basename", path.display()))
    })?;
    if is_valid_store_entry_name(basename) {
        Ok(basename.to_string())
    } else {
        Err(ClosureGraduateError::InvalidStoreEntryName(format!(
            "store entry basename '{basename}' must match <32-char-lowercase-alnum>-<valid-nix-name>"
        )))
    }
}

fn is_valid_store_entry_name(basename: &str) -> bool {
    let Some((hash_part, name_part)) = basename.split_once('-') else {
        return false;
    };
    if hash_part.len() != STORE_HASH_CHARS {
        return false;
    }
    if !hash_part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return false;
    }
    validate_nix_store_name(name_part).is_ok()
}

fn resolve_dependency_on_disk(
    entry_name: &str,
    dest_store: &Path,
    search_stores: &[PathBuf],
) -> Result<Option<(PathBuf, bool)>, ClosureGraduateError> {
    let dest_candidate = dest_store.join(entry_name);
    if path_exists_lstat(&dest_candidate)? {
        let meta = fs::symlink_metadata(&dest_candidate).map_err(|err| ClosureGraduateError::Io {
            path: dest_candidate.display().to_string(),
            detail: err.to_string(),
        })?;
        if meta.is_dir() || meta.is_file() || meta.file_type().is_symlink() {
            return Ok(Some((dest_candidate, true)));
        }
    }

    for store_dir in search_stores {
        let candidate = store_dir.join(entry_name);
        if path_exists_lstat(&candidate)? {
            let meta = fs::symlink_metadata(&candidate).map_err(|err| ClosureGraduateError::Io {
                path: candidate.display().to_string(),
                detail: err.to_string(),
            })?;
            if meta.is_dir() || meta.is_file() || meta.file_type().is_symlink() {
                return Ok(Some((candidate, false)));
            }
        }
    }

    Ok(None)
}

fn scan_entry_for_store_references(
    entry_path: &Path,
    scan_prefixes: &[String],
    normalized_dest: &str,
) -> Result<BTreeSet<String>, ClosureGraduateError> {
    let meta = fs::symlink_metadata(entry_path).map_err(|err| ClosureGraduateError::Io {
        path: entry_path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut refs: BTreeSet<String> = BTreeSet::new();

    if meta.file_type().is_symlink() {
        let raw_target = fs::read_link(entry_path).map_err(|err| ClosureGraduateError::Io {
            path: entry_path.display().to_string(),
            detail: err.to_string(),
        })?;
        if let Some(target_str) = raw_target.to_str() {
            extract_store_entries_from_text(target_str, scan_prefixes, &mut refs);
        }
        return Ok(refs);
    }
    if meta.is_file() {
        scan_regular_file_for_references(entry_path, None, scan_prefixes, &mut refs)?;
        return Ok(refs);
    }
    if !meta.is_dir() {
        return Err(ClosureGraduateError::InvalidTreeStructure(format!(
            "unsupported store entry node type at '{}'",
            entry_path.display()
        )));
    }

    let mut node_count: usize = 0;
    let mut stack: Vec<(PathBuf, PathBuf, usize)> = vec![(entry_path.to_path_buf(), PathBuf::new(), 0)];

    while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
        if depth > MAX_WALK_DEPTH {
            return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at '{}'",
                abs_dir.display()
            )));
        }
        let child_names = read_sorted_dir_names(&abs_dir)?;
        let mut subdirs: Vec<(PathBuf, PathBuf, usize)> = Vec::new();

        for name in child_names {
            node_count = node_count.saturating_add(1);
            if node_count > MAX_ENTRY_NODES {
                return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                    "store entry '{}' exceeded maximum node limit ({MAX_ENTRY_NODES})",
                    entry_path.display()
                )));
            }
            let abs_child = abs_dir.join(&name);
            let rel_child = rel_dir.join(&name);
            let child_meta = fs::symlink_metadata(&abs_child).map_err(|err| ClosureGraduateError::Io {
                path: abs_child.display().to_string(),
                detail: err.to_string(),
            })?;
            let ft = child_meta.file_type();
            if ft.is_symlink() {
                let raw_target = fs::read_link(&abs_child).map_err(|err| ClosureGraduateError::Io {
                    path: abs_child.display().to_string(),
                    detail: err.to_string(),
                })?;
                let resolved_target = validate_symlink_safety(entry_path, &rel_child, &raw_target, normalized_dest)?;
                if let Some(target_str) = raw_target.to_str() {
                    extract_store_entries_from_text(target_str, scan_prefixes, &mut refs);
                }
                if let Some(resolved_str) = resolved_target.to_str() {
                    extract_store_entries_from_text(resolved_str, scan_prefixes, &mut refs);
                    let dest_prefix = [normalized_dest.to_string()];
                    extract_store_entries_from_text(resolved_str, &dest_prefix, &mut refs);
                }
            } else if ft.is_dir() {
                subdirs.push((abs_child, rel_child, depth.saturating_add(1)));
            } else if ft.is_file() {
                let rel_posix = path_to_posix_string(&rel_child)?;
                scan_regular_file_for_references(&abs_child, Some(&rel_posix), scan_prefixes, &mut refs)?;
            } else {
                return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                    "unsupported special file at '{}'",
                    abs_child.display()
                )));
            }
        }

        // Push subdirectories in reverse order so popping visits them lexicographically.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(refs)
}

fn scan_regular_file_for_references(
    file_path: &Path,
    rel_posix: Option<&str>,
    scan_prefixes: &[String],
    refs: &mut BTreeSet<String>,
) -> Result<(), ClosureGraduateError> {
    if has_elf_magic(file_path)? {
        let passthrough = is_clean_passthrough_elf(file_path, rel_posix).map_err(|err| {
            ClosureGraduateError::ElfInspectionFailed {
                path: file_path.display().to_string(),
                detail: err.to_string(),
            }
        })?;
        if passthrough {
            return Ok(());
        }
        scan_elf64_references(file_path, scan_prefixes, refs)?;
        return Ok(());
    }

    scan_utf8_text_file_for_references(file_path, scan_prefixes, refs)?;
    Ok(())
}

fn scan_elf64_references(
    elf_path: &Path,
    scan_prefixes: &[String],
    refs: &mut BTreeSet<String>,
) -> Result<(), ClosureGraduateError> {
    let bytes = fs::read(elf_path).map_err(|err| ClosureGraduateError::Io {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;
    let probe_mode = RelocateMode::Prefix {
        dest_store: PROBE_DEST_STORE.to_string(),
    };
    let (_relocated, report, witness) = relocate_elf64_bytes(&bytes, elf_path, &probe_mode).map_err(|err| {
        ClosureGraduateError::ElfInspectionFailed {
            path: elf_path.display().to_string(),
            detail: err.to_string(),
        }
    })?;

    if let Some(ref interp) = report.orig_interp {
        extract_store_entries_from_elf_value(interp, scan_prefixes, refs);
    }
    if let Some(ref runpath) = report.orig_runpath {
        for segment in runpath.split(':') {
            extract_store_entries_from_elf_value(segment, scan_prefixes, refs);
        }
    }
    if let Some(ref rpath) = report.orig_rpath {
        for segment in rpath.split(':') {
            extract_store_entries_from_elf_value(segment, scan_prefixes, refs);
        }
    }
    for needed in witness.needed() {
        extract_store_entries_from_elf_value(needed, scan_prefixes, refs);
    }
    Ok(())
}

fn extract_store_entries_from_elf_value(value: &str, scan_prefixes: &[String], refs: &mut BTreeSet<String>) {
    extract_store_entries_from_text(value, scan_prefixes, refs);
    if let Some(rest) = value.strip_prefix("$ORIGIN/") {
        let mut trimmed = rest;
        while let Some(next) = trimmed.strip_prefix("../") {
            trimmed = next;
        }
        if let Some(entry_name) = parse_leading_store_entry(trimmed) {
            refs.insert(entry_name);
        }
    }
}

fn scan_utf8_text_file_for_references(
    path: &Path,
    scan_prefixes: &[String],
    refs: &mut BTreeSet<String>,
) -> Result<(), ClosureGraduateError> {
    let meta = fs::symlink_metadata(path).map_err(|err| ClosureGraduateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let Some(text) =
        read_clean_utf8_text_file(path, meta.len(), MAX_TEXT_SCAN_BYTES).map_err(|err| ClosureGraduateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?
    else {
        return Ok(());
    };
    extract_store_entries_from_text(&text, scan_prefixes, refs);
    Ok(())
}

fn extract_store_entries_from_text(text: &str, scan_prefixes: &[String], refs: &mut BTreeSet<String>) {
    for prefix in scan_prefixes {
        let mut cursor = text;
        while let Some(pos) = cursor.find(prefix.as_str()) {
            let after_prefix_idx = pos.saturating_add(prefix.len());
            let after_prefix = match cursor.get(after_prefix_idx..) {
                Some(slice) => slice,
                None => break,
            };
            if let Some(entry_name) = parse_leading_store_entry(after_prefix) {
                refs.insert(entry_name);
            }
            cursor = after_prefix;
        }
    }
}

fn parse_leading_store_entry(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    if bytes.len() <= STORE_HASH_CHARS + 1 {
        return None;
    }
    if !bytes[..STORE_HASH_CHARS].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return None;
    }
    if bytes[STORE_HASH_CHARS] != b'-' {
        return None;
    }
    let name_start = STORE_HASH_CHARS + 1;
    let mut name_end = name_start;
    while name_end < bytes.len() {
        let b = bytes[name_end];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=') {
            name_end = name_end.saturating_add(1);
        } else {
            break;
        }
    }
    if name_end == name_start {
        return None;
    }
    let name_part = input.get(name_start..name_end)?;
    if validate_nix_store_name(name_part).is_err() {
        return None;
    }
    input.get(..name_end).map(str::to_string)
}

fn validate_symlink_safety(
    entry_path: &Path,
    rel_link_path: &Path,
    raw_target: &Path,
    normalized_dest: &str,
) -> Result<PathBuf, ClosureGraduateError> {
    resolve_safe_store_symlink(entry_path, rel_link_path, raw_target, normalized_dest)
        .map(|(resolved, _)| resolved)
        .map_err(|err| match err {
            StoreRelocateError::UnsafeSymlink { path, target } => ClosureGraduateError::UnsafeSymlink { path, target },
            other => ClosureGraduateError::UnsafeSymlink {
                path: rel_link_path.display().to_string(),
                target: format!("{} ({other})", raw_target.display()),
            },
        })
}

fn compute_cycle_safe_topological_order(nodes: &BTreeMap<String, ClosureGraphNode>) -> (Vec<String>, usize) {
    let mut remaining_deps: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (name, node) in nodes {
        let mut count: usize = 0;
        for dep in &node.dependencies {
            if nodes.contains_key(dep) && dep != name {
                count = count.saturating_add(1);
                dependents.entry(dep.clone()).or_default().push(name.clone());
            }
        }
        remaining_deps.insert(name.clone(), count);
    }

    let mut ready: BTreeSet<String> =
        remaining_deps.iter().filter(|&(_, &deg)| deg == 0).map(|(name, _)| name.clone()).collect();
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let mut order: Vec<String> = Vec::with_capacity(nodes.len());
    let mut cycles_broken: usize = 0;

    let max_steps = nodes.len().saturating_mul(2).saturating_add(1);
    for _ in 0..max_steps {
        if order.len() == nodes.len() {
            break;
        }
        let next = if let Some(ready_node) = ready.pop_first() {
            ready_node
        } else {
            // Deterministically break the cycle by picking the lexicographically
            // smallest un-emitted entry.
            let Some(fallback) = nodes.keys().find(|k| !emitted.contains(*k)).cloned() else {
                break;
            };
            cycles_broken = cycles_broken.saturating_add(1);
            fallback
        };

        if !emitted.insert(next.clone()) {
            continue;
        }
        order.push(next.clone());

        if let Some(parents) = dependents.get(&next) {
            for parent in parents {
                if emitted.contains(parent) {
                    continue;
                }
                if let Some(deg) = remaining_deps.get_mut(parent) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(parent.clone());
                    }
                }
            }
        }
    }

    assert_eq!(order.len(), nodes.len(), "topological sort must emit every closure node");
    (order, cycles_broken)
}

// ---------------------------------------------------------------------------
// Parallel immutable relocation pool
// ---------------------------------------------------------------------------

fn relocate_entries_in_parallel(
    work_items: &[ClosureGraphNode],
    dest_store_path: &Path,
    provenance: Option<&RelocateProvenanceOptions<'_>>,
    max_jobs: usize,
) -> Result<Vec<GraduatedEntryRecord>, ClosureGraduateError> {
    if work_items.is_empty() {
        return Ok(Vec::new());
    }

    let worker_count = max_jobs.min(work_items.len()).clamp(1, MAX_WORKER_THREADS);
    let next_idx = AtomicUsize::new(0);
    let abort_flag = AtomicBool::new(false);

    let per_worker_results: Vec<Vec<(String, Result<RelocateStoreEntryReceipt, StoreRelocateError>)>> =
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let next_idx_ref = &next_idx;
                let abort_ref = &abort_flag;
                handles.push(scope.spawn(move || {
                    let mut local_out = Vec::new();
                    loop {
                        if abort_ref.load(Ordering::Acquire) {
                            break;
                        }
                        let idx = next_idx_ref.fetch_add(1, Ordering::AcqRel);
                        let Some(item) = work_items.get(idx) else {
                            break;
                        };
                        let prov_req = provenance.map(|p| RelocateProvenanceOptions {
                            hw_attestation_kind: p.hw_attestation_kind,
                            hw_attestation_digest: p.hw_attestation_digest,
                            signing_key: p.signing_key,
                        });
                        let res = relocate_store_entry_immutable(&RelocateStoreEntryRequest {
                            source_path: &item.source_path,
                            dest_store: dest_store_path,
                            preserve_basename: true,
                            provenance: prov_req,
                        });
                        if res.is_err() {
                            abort_ref.store(true, Ordering::Release);
                        }
                        local_out.push((item.entry_name.clone(), res));
                    }
                    local_out
                }));
            }

            let mut collected = Vec::with_capacity(worker_count);
            for handle in handles {
                match handle.join() {
                    Ok(batch) => collected.push(batch),
                    Err(_) => {
                        abort_flag.store(true, Ordering::Release);
                    }
                }
            }
            collected
        });

    let mut flat: Vec<(String, Result<RelocateStoreEntryReceipt, StoreRelocateError>)> =
        per_worker_results.into_iter().flatten().collect();
    flat.sort_by(|a, b| a.0.cmp(&b.0));

    let mut records: Vec<GraduatedEntryRecord> = Vec::with_capacity(flat.len());
    for (entry_name, res) in flat {
        match res {
            Ok(receipt) => records.push(GraduatedEntryRecord { entry_name, receipt }),
            Err(source) => {
                return Err(ClosureGraduateError::RelocationFailed { entry_name, source });
            }
        }
    }

    assert_eq!(records.len(), work_items.len(), "every queued entry must have a deterministic receipt");
    Ok(records)
}

// ---------------------------------------------------------------------------
// Post-relocation RUNPATH completeness & MANTLEPROV01 digest verification
// ---------------------------------------------------------------------------

struct PostGraduationVerification {
    elf_files_verified: usize,
    runpath_dirs_verified: usize,
    interp_paths_verified: usize,
    stamped_digests: BTreeSet<String>,
    verified_elf_digests: BTreeMap<PathBuf, String>,
}

fn verify_closure_post_graduation(
    topological_entries: &[String],
    newly_graduated: &BTreeSet<String>,
    dest_store_path: &Path,
    normalized_dest: &str,
    source_store_roots: &[PathBuf],
    expected_signer_vk: Option<&VerifyingKey>,
    stamping_enabled: bool,
) -> Result<PostGraduationVerification, ClosureGraduateError> {
    let dest_slash = format!("{normalized_dest}/");
    let mut sorted_entries: Vec<&String> = topological_entries.iter().collect();
    sorted_entries.sort();

    let mut elf_files_verified: usize = 0;
    let mut runpath_dirs_verified: usize = 0;
    let mut interp_paths_verified: usize = 0;
    let mut stamped_digests: BTreeSet<String> = BTreeSet::new();
    let mut verified_elf_digests: BTreeMap<PathBuf, String> = BTreeMap::new();

    for entry_name in sorted_entries {
        let entry_root = dest_store_path.join(entry_name);
        let is_newly_graduated = newly_graduated.contains(entry_name);
        let regular_files = collect_sorted_entry_files(&entry_root)?;

        for (abs_file, rel_posix) in regular_files {
            if !has_elf_magic(&abs_file)? {
                continue;
            }
            let passthrough = is_clean_passthrough_elf(&abs_file, rel_posix.as_deref()).map_err(|err| {
                ClosureGraduateError::ElfInspectionFailed {
                    path: abs_file.display().to_string(),
                    detail: err.to_string(),
                }
            })?;
            if passthrough {
                continue;
            }
            let witness =
                verify_relocatable_elf64_file(&abs_file).map_err(|err| ClosureGraduateError::ElfInspectionFailed {
                    path: abs_file.display().to_string(),
                    detail: err.to_string(),
                })?;
            elf_files_verified = elf_files_verified.saturating_add(1);

            if let Some(interp) = witness.interp() {
                verify_interp_present(&abs_file, interp, dest_store_path, &dest_slash)?;
                if interp.starts_with(&dest_slash) || interp.starts_with("$ORIGIN/") {
                    interp_paths_verified = interp_paths_verified.saturating_add(1);
                }
            }

            if let Some(runpath) = witness.runpath() {
                let checked =
                    verify_runpath_list_present(&abs_file, runpath, dest_store_path, &dest_slash, source_store_roots)?;
                runpath_dirs_verified = runpath_dirs_verified.saturating_add(checked);
            }
            if let Some(rpath) = witness.rpath() {
                let checked =
                    verify_runpath_list_present(&abs_file, rpath, dest_store_path, &dest_slash, source_store_roots)?;
                runpath_dirs_verified = runpath_dirs_verified.saturating_add(checked);
            }

            for needed in witness.needed() {
                if needed.starts_with(&dest_slash) {
                    verify_dest_file_exists(&abs_file, needed, dest_store_path, false)?;
                }
            }

            let rel_key = abs_file.strip_prefix(dest_store_path).unwrap_or(&abs_file).to_path_buf();
            verified_elf_digests.insert(rel_key, witness.blake3_hex().to_string());

            if let Some(code_digest) = extract_and_verify_provenance_digest(
                &abs_file,
                rel_posix.as_deref(),
                is_newly_graduated && stamping_enabled,
                expected_signer_vk,
            )? {
                stamped_digests.insert(code_digest);
            }
        }
    }

    Ok(PostGraduationVerification {
        elf_files_verified,
        runpath_dirs_verified,
        interp_paths_verified,
        stamped_digests,
        verified_elf_digests,
    })
}

fn verify_interp_present(
    elf_path: &Path,
    interp: &str,
    dest_store_path: &Path,
    dest_slash: &str,
) -> Result<(), ClosureGraduateError> {
    if interp.starts_with(dest_slash) {
        return verify_dest_file_exists(elf_path, interp, dest_store_path, true);
    }
    if let Some(resolved) = resolve_origin_path(elf_path, interp, dest_store_path) {
        let resolved_str = resolved.to_string_lossy().into_owned();
        return verify_dest_file_exists(elf_path, &resolved_str, dest_store_path, true);
    }
    Ok(())
}

fn verify_dest_file_exists(
    elf_path: &Path,
    target_str: &str,
    dest_store_path: &Path,
    is_interp: bool,
) -> Result<(), ClosureGraduateError> {
    let target = Path::new(target_str);
    if target.components().any(|c| matches!(c, Component::ParentDir)) || !target.starts_with(dest_store_path) {
        return Err(if is_interp {
            ClosureGraduateError::MissingInterpDependency {
                elf_path: elf_path.to_path_buf(),
                interp: target_str.to_string(),
            }
        } else {
            ClosureGraduateError::MissingNeededDependency {
                elf_path: elf_path.to_path_buf(),
                needed: target_str.to_string(),
            }
        });
    }
    match fs::metadata(target) {
        Ok(meta) if meta.is_file() => Ok(()),
        _ => Err(if is_interp {
            ClosureGraduateError::MissingInterpDependency {
                elf_path: elf_path.to_path_buf(),
                interp: target_str.to_string(),
            }
        } else {
            ClosureGraduateError::MissingNeededDependency {
                elf_path: elf_path.to_path_buf(),
                needed: target_str.to_string(),
            }
        }),
    }
}

fn verify_runpath_list_present(
    elf_path: &Path,
    colon_list: &str,
    dest_store_path: &Path,
    dest_slash: &str,
    source_store_roots: &[PathBuf],
) -> Result<usize, ClosureGraduateError> {
    let mut verified_count: usize = 0;
    for raw_dir in colon_list.split(':') {
        if raw_dir.is_empty() {
            continue;
        }
        let is_origin = raw_dir.starts_with("$ORIGIN");
        let candidate: Option<PathBuf> = if raw_dir.starts_with(dest_slash) {
            let path = PathBuf::from(raw_dir);
            if path.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(ClosureGraduateError::MissingRunpathDependency {
                    elf_path: elf_path.to_path_buf(),
                    runpath_dir: raw_dir.to_string(),
                });
            }
            Some(path)
        } else if is_origin {
            resolve_origin_path(elf_path, raw_dir, dest_store_path)
        } else {
            None
        };

        if let Some(dir_path) = candidate {
            let is_valid_dir =
                dir_path.starts_with(dest_store_path) && fs::metadata(&dir_path).map(|m| m.is_dir()).unwrap_or(false);
            if !is_valid_dir {
                if is_preexisting_absent_runpath_dir(
                    elf_path,
                    &dir_path,
                    is_origin,
                    dest_store_path,
                    source_store_roots,
                ) {
                    continue;
                }
                return Err(ClosureGraduateError::MissingRunpathDependency {
                    elf_path: elf_path.to_path_buf(),
                    runpath_dir: raw_dir.to_string(),
                });
            }
            verified_count = verified_count.saturating_add(1);
        }
    }
    Ok(verified_count)
}

/// Returns `true` ONLY when a missing RUNPATH directory inside `dest_store_path` is a
/// pre-existing absent subdirectory from upstream Nixpkgs (for example `fontconfig-bin/lib`,
/// `$ORIGIN/libixion`, `$ORIGIN/../shiboken6/`, or `$ORIGIN/../../lib`), verified against the
/// original source store:
/// - For absolute `<dest_store>/<target_entry>/<subpath>` paths, `<dest_store>/<target_entry>` MUST
///   exist in `dest_store_path`, `<source_store>/<target_entry>` MUST exist in a source store, AND
///   `<source_store>/<target_entry>/<subpath>` MUST NOT exist as a directory there.
/// - For `$ORIGIN/...` paths, the ELF's own `<source_store>/<elf_entry>` MUST exist in a source
///   store AND the equivalent resolved directory MUST NOT exist as a directory in that source store
///   either.
fn is_preexisting_absent_runpath_dir(
    elf_path: &Path,
    dest_dir_path: &Path,
    is_origin: bool,
    dest_store_path: &Path,
    source_store_roots: &[PathBuf],
) -> bool {
    let Ok(rel_from_dest) = dest_dir_path.strip_prefix(dest_store_path) else {
        return false;
    };
    let mut comps = rel_from_dest.components();
    let Some(Component::Normal(first_comp)) = comps.next() else {
        return false;
    };
    if !is_origin {
        // For absolute `<dest_store>/<entry>/<subpath>` paths, ONLY exempt the well-known Nixpkgs
        // split-output artifact where a `-bin` output (e.g. `fontconfig-2.18.3-bin`) is listed as
        // `<entry>/lib` in `DT_RUNPATH` even though `<entry>` has no `lib/` directory in the
        // source store either. Never exempt 32-`e` CA placeholders or arbitrary missing subdirs.
        let Some(entry_str) = first_comp.to_str() else {
            return false;
        };
        if is_nixpkgs_ca_placeholder_entry(entry_str) || !entry_str.ends_with("-bin") {
            return false;
        }
        let rest: PathBuf = comps.collect();
        if rest != Path::new("lib") {
            return false;
        }
        if !dest_store_path.join(first_comp).exists() {
            return false;
        }
        return source_store_roots.iter().any(|src_store| {
            src_store.join(first_comp).exists()
                && !fs::metadata(src_store.join(rel_from_dest)).map(|m| m.is_dir()).unwrap_or(false)
        });
    }

    // For `$ORIGIN/...`, check relative to the ELF's own entry in the source store.
    let Ok(elf_rel) = elf_path.strip_prefix(dest_store_path) else {
        return false;
    };
    let Some(Component::Normal(elf_entry)) = elf_rel.components().next() else {
        return false;
    };
    source_store_roots.iter().any(|src_store| {
        src_store.join(elf_entry).exists()
            && !fs::metadata(src_store.join(rel_from_dest)).map(|m| m.is_dir()).unwrap_or(false)
    })
}

fn resolve_origin_path(elf_path: &Path, value: &str, dest_store_path: &Path) -> Option<PathBuf> {
    let suffix = if value == "$ORIGIN" {
        ""
    } else {
        value.strip_prefix("$ORIGIN/")?
    };
    let mut cur = elf_path.parent()?.to_path_buf();
    for comp in Path::new(suffix).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => cur.push(seg),
            Component::ParentDir => {
                if !cur.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if cur.starts_with(dest_store_path) {
        Some(cur)
    } else {
        None
    }
}

fn extract_and_verify_provenance_digest(
    elf_path: &Path,
    rel_posix: Option<&str>,
    require_stamped_if_executable: bool,
    expected_signer_vk: Option<&VerifyingKey>,
) -> Result<Option<String>, ClosureGraduateError> {
    let bytes = fs::read(elf_path).map_err(|err| ClosureGraduateError::Io {
        path: elf_path.display().to_string(),
        detail: err.to_string(),
    })?;

    let min_len = ELF64_HEADER_SIZE_BYTES.saturating_add(TRAILER_SIZE_BYTES);
    let has_trailer_magic = bytes.len() >= min_len
        && bytes.get(
            bytes.len().saturating_sub(TRAILER_SIZE_BYTES)
                ..bytes.len().saturating_sub(TRAILER_SIZE_BYTES).saturating_add(12),
        ) == Some(&TRAILER_MAGIC[..]);

    if !has_trailer_magic {
        if require_stamped_if_executable && is_executable_elf64_candidate(&bytes, rel_posix) {
            return Err(ClosureGraduateError::ProvenanceVerificationFailed {
                path: elf_path.to_path_buf(),
                detail: "executable ELF64 missing expected MANTLEPROV01 provenance trailer".to_string(),
            });
        }
        return Ok(None);
    }

    let trailer_start = bytes.len().saturating_sub(TRAILER_SIZE_BYTES);
    let payload_len_bytes = read_u32_le(&bytes, trailer_start.saturating_add(12)).ok_or_else(|| {
        ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: "truncated MANTLEPROV01 trailer payload_len".to_string(),
        }
    })? as usize;

    let note_start = trailer_start.checked_sub(payload_len_bytes).ok_or_else(|| {
        ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: format!("MANTLEPROV01 payload_len ({payload_len_bytes}) out of bounds"),
        }
    })?;
    let note_slice =
        bytes
            .get(note_start..trailer_start)
            .ok_or_else(|| ClosureGraduateError::ProvenanceVerificationFailed {
                path: elf_path.to_path_buf(),
                detail: "MANTLEPROV01 note slice out of bounds".to_string(),
            })?;

    let decoded_note =
        decode_elf_note_section(note_slice).map_err(|err| ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: err.to_string(),
        })?;

    let trusted_key = if require_stamped_if_executable {
        match expected_signer_vk {
            Some(vk) => *vk,
            None => parse_verifying_key_hex(&decoded_note.signer_pubkey_hex, elf_path)?,
        }
    } else {
        parse_verifying_key_hex(&decoded_note.signer_pubkey_hex, elf_path)?
    };

    let verified = verify_elf_provenance(&bytes, &[trusted_key]).map_err(|err| {
        ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: err.to_string(),
        }
    })?;

    let code_digest = verified.note().blake3_code_digest.clone();
    if !is_canonical_blake3_hex(&code_digest) {
        return Err(ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: format!("invalid blake3_code_digest '{code_digest}'"),
        });
    }
    Ok(Some(code_digest))
}

fn parse_verifying_key_hex(pubkey_hex: &str, elf_path: &Path) -> Result<VerifyingKey, ClosureGraduateError> {
    if !is_canonical_blake3_hex(pubkey_hex) {
        return Err(ClosureGraduateError::ProvenanceVerificationFailed {
            path: elf_path.to_path_buf(),
            detail: "invalid signer_pubkey_hex in MANTLEPROV01 note".to_string(),
        });
    }
    let decoded =
        HEXLOWER
            .decode(pubkey_hex.as_bytes())
            .map_err(|err| ClosureGraduateError::ProvenanceVerificationFailed {
                path: elf_path.to_path_buf(),
                detail: format!("decoding signer_pubkey_hex: {err}"),
            })?;
    let arr: [u8; 32] = decoded.try_into().map_err(|_| ClosureGraduateError::ProvenanceVerificationFailed {
        path: elf_path.to_path_buf(),
        detail: "signer_pubkey_hex did not decode to 32 bytes".to_string(),
    })?;
    VerifyingKey::from_bytes(&arr).map_err(|err| ClosureGraduateError::ProvenanceVerificationFailed {
        path: elf_path.to_path_buf(),
        detail: format!("invalid Ed25519 verifying key: {err}"),
    })
}

fn is_executable_elf64_candidate(elf_bytes: &[u8], rel_posix: Option<&str>) -> bool {
    if elf_bytes.get(4).copied() != Some(2) || elf_bytes.len() < ELF64_HEADER_SIZE_BYTES {
        return false;
    }
    if read_u16_le(elf_bytes, 16) == Some(ET_EXEC) {
        return true;
    }
    if elf64_has_pt_interp(elf_bytes) {
        return true;
    }
    let Some(rel) = rel_posix else {
        return true;
    };
    let in_exec_dir = rel.starts_with("bin/")
        || rel.starts_with("sbin/")
        || rel.starts_with("libexec/")
        || rel.starts_with("usr/bin/")
        || rel.starts_with("usr/sbin/")
        || rel.starts_with("usr/libexec/");
    let is_shared_lib = rel.ends_with(".so") || rel.contains(".so.");
    in_exec_dir && !is_shared_lib
}

fn elf64_has_pt_interp(elf_bytes: &[u8]) -> bool {
    let Some(phoff_u64) = read_u64_le(elf_bytes, 32) else {
        return false;
    };
    let Ok(phoff) = usize::try_from(phoff_u64) else {
        return false;
    };
    let Some(phentsize) = read_u16_le(elf_bytes, 54).map(usize::from) else {
        return false;
    };
    let Some(phnum) = read_u16_le(elf_bytes, 56).map(usize::from) else {
        return false;
    };
    if phnum == 0 || phentsize < ELF64_PHDR_BYTES {
        return false;
    }
    for idx in 0..phnum {
        let Some(off) = idx.checked_mul(phentsize).and_then(|d| phoff.checked_add(d)) else {
            return false;
        };
        if read_u32_le(elf_bytes, off) == Some(PT_INTERP) {
            return true;
        }
    }
    false
}

fn compute_closure_digest(
    topological_entries: &[String],
    verified_elf_digests: &BTreeMap<PathBuf, String>,
    stamped_digests: &[String],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CLOSURE_DIGEST_DOMAIN_V1);
    for entry in topological_entries {
        hasher.update(b"entry:");
        hasher.update(entry.as_bytes());
        hasher.update(b"\n");
    }
    for (rel_path, digest) in verified_elf_digests {
        hasher.update(b"elf:");
        hasher.update(rel_path.to_string_lossy().as_bytes());
        hasher.update(b"=");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    for digest in stamped_digests {
        hasher.update(b"prov:");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

// ---------------------------------------------------------------------------
// Post-graduation zero-source-ref verification gate
// ---------------------------------------------------------------------------

fn audit_entry_zero_source_refs(
    entry_root: &Path,
    violations: &mut Vec<SourceRefViolation>,
) -> Result<(), ClosureGraduateError> {
    let meta = fs::symlink_metadata(entry_root).map_err(|err| ClosureGraduateError::Io {
        path: entry_root.display().to_string(),
        detail: err.to_string(),
    })?;
    if meta.file_type().is_symlink() {
        return audit_symlink_zero_source_refs(entry_root, violations);
    }
    if meta.is_file() {
        return audit_regular_file_zero_source_refs(entry_root, None, violations);
    }
    if !meta.is_dir() {
        return Err(ClosureGraduateError::InvalidTreeStructure(format!(
            "graduated entry '{}' is neither directory, symlink, nor regular file",
            entry_root.display()
        )));
    }

    let mut node_count: usize = 0;
    let mut stack: Vec<(PathBuf, PathBuf, usize)> = vec![(entry_root.to_path_buf(), PathBuf::new(), 0)];

    while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
        if depth > MAX_WALK_DEPTH {
            return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) during zero-source-ref audit at '{}'",
                abs_dir.display()
            )));
        }
        let child_names = read_sorted_dir_names(&abs_dir)?;
        let mut subdirs: Vec<(PathBuf, PathBuf, usize)> = Vec::new();
        for name in child_names {
            node_count = node_count.saturating_add(1);
            if node_count > MAX_ENTRY_NODES {
                return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                    "graduated entry '{}' exceeded maximum node limit ({MAX_ENTRY_NODES}) during zero-source-ref audit",
                    entry_root.display()
                )));
            }
            let abs_child = abs_dir.join(&name);
            let rel_child = rel_dir.join(&name);
            let child_meta = fs::symlink_metadata(&abs_child).map_err(|err| ClosureGraduateError::Io {
                path: abs_child.display().to_string(),
                detail: err.to_string(),
            })?;
            let ft = child_meta.file_type();
            if ft.is_symlink() {
                audit_symlink_zero_source_refs(&abs_child, violations)?;
            } else if ft.is_dir() {
                subdirs.push((abs_child, rel_child, depth.saturating_add(1)));
            } else if ft.is_file() {
                let rel_posix = path_to_posix_string(&rel_child)?;
                audit_regular_file_zero_source_refs(&abs_child, Some(&rel_posix), violations)?;
            } else {
                return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                    "unsupported special file during zero-source-ref audit at '{}'",
                    abs_child.display()
                )));
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(())
}

fn audit_symlink_zero_source_refs(
    link_path: &Path,
    violations: &mut Vec<SourceRefViolation>,
) -> Result<(), ClosureGraduateError> {
    let target = fs::read_link(link_path).map_err(|err| ClosureGraduateError::Io {
        path: link_path.display().to_string(),
        detail: err.to_string(),
    })?;
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str());
    #[cfg(not(unix))]
    let lossy = target.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = lossy.as_bytes();

    if bytes == NIX_STORE_PREFIX.as_bytes()
        || bytes.ends_with(NIX_STORE_PREFIX.as_bytes())
        || bytes.windows(NIX_STORE_SLASH.len()).any(|w| w == NIX_STORE_SLASH.as_bytes())
    {
        violations.push(SourceRefViolation {
            path: link_path.to_path_buf(),
            kind: SourceRefViolationKind::SymlinkTarget,
            detail: format!("symlink target '{}' references /nix/store", target.display()),
        });
    }
    Ok(())
}

fn audit_regular_file_zero_source_refs(
    file_path: &Path,
    rel_posix: Option<&str>,
    violations: &mut Vec<SourceRefViolation>,
) -> Result<(), ClosureGraduateError> {
    if has_elf_magic(file_path)? {
        match is_clean_passthrough_elf(file_path, rel_posix) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(StoreRelocateError::ElfRelocationFailed { detail, .. }) => {
                violations.push(SourceRefViolation {
                    path: file_path.to_path_buf(),
                    kind: SourceRefViolationKind::ElfRawBytes,
                    detail,
                });
                return Ok(());
            }
            Err(err) => {
                return Err(ClosureGraduateError::Io {
                    path: file_path.display().to_string(),
                    detail: err.to_string(),
                });
            }
        }

        if let Err(err) = verify_relocatable_elf64_file(file_path) {
            violations.push(SourceRefViolation {
                path: file_path.to_path_buf(),
                kind: SourceRefViolationKind::ElfHeader,
                detail: err.to_string(),
            });
        }
        let has_raw_nix_store = file_contains_nix_store_bytes(file_path).map_err(|err| ClosureGraduateError::Io {
            path: file_path.display().to_string(),
            detail: err.to_string(),
        })?;
        if has_raw_nix_store {
            violations.push(SourceRefViolation {
                path: file_path.to_path_buf(),
                kind: SourceRefViolationKind::ElfRawBytes,
                detail: "raw /nix/store/ byte sequence remains in ELF binary".to_string(),
            });
        }
        return Ok(());
    }

    let meta = fs::symlink_metadata(file_path).map_err(|err| ClosureGraduateError::Io {
        path: file_path.display().to_string(),
        detail: err.to_string(),
    })?;
    if let Some(text) = read_clean_utf8_text_file(file_path, meta.len(), MAX_TEXT_SCAN_BYTES).map_err(|err| {
        ClosureGraduateError::Io {
            path: file_path.display().to_string(),
            detail: err.to_string(),
        }
    })? && contains_concrete_nix_store_ref(&text)
    {
        violations.push(SourceRefViolation {
            path: file_path.to_path_buf(),
            kind: SourceRefViolationKind::Utf8TextFile,
            detail: "UTF-8 text file contains surviving /nix/store/<32-char>- reference".to_string(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Low-level filesystem & byte helpers
// ---------------------------------------------------------------------------

fn collect_sorted_entry_files(entry_root: &Path) -> Result<Vec<(PathBuf, Option<String>)>, ClosureGraduateError> {
    let meta = fs::symlink_metadata(entry_root).map_err(|err| ClosureGraduateError::Io {
        path: entry_root.display().to_string(),
        detail: err.to_string(),
    })?;
    if meta.file_type().is_symlink() {
        return Ok(Vec::new());
    }
    if meta.is_file() {
        return Ok(vec![(entry_root.to_path_buf(), None)]);
    }
    if !meta.is_dir() {
        return Err(ClosureGraduateError::InvalidTreeStructure(format!(
            "graduated entry '{}' is neither directory nor regular file",
            entry_root.display()
        )));
    }

    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut stack: Vec<(PathBuf, PathBuf, usize)> = vec![(entry_root.to_path_buf(), PathBuf::new(), 0)];

    while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
        if depth > MAX_WALK_DEPTH {
            return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at '{}'",
                abs_dir.display()
            )));
        }
        let child_names = read_sorted_dir_names(&abs_dir)?;
        let mut subdirs: Vec<(PathBuf, PathBuf, usize)> = Vec::new();
        for name in child_names {
            let abs_child = abs_dir.join(&name);
            let rel_child = rel_dir.join(&name);
            let child_meta = fs::symlink_metadata(&abs_child).map_err(|err| ClosureGraduateError::Io {
                path: abs_child.display().to_string(),
                detail: err.to_string(),
            })?;
            if child_meta.file_type().is_symlink() {
                continue;
            }
            if child_meta.is_dir() {
                subdirs.push((abs_child, rel_child, depth.saturating_add(1)));
            } else if child_meta.is_file() {
                let rel_posix = path_to_posix_string(&rel_child)?;
                out.push((abs_child, Some(rel_posix)));
                if out.len() > MAX_ENTRY_NODES {
                    return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                        "graduated entry '{}' exceeded maximum file limit ({MAX_ENTRY_NODES})",
                        entry_root.display()
                    )));
                }
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn read_sorted_dir_names(dir: &Path) -> Result<Vec<std::ffi::OsString>, ClosureGraduateError> {
    let mut names = Vec::new();
    let entries = fs::read_dir(dir).map_err(|err| ClosureGraduateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| ClosureGraduateError::Io {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        names.push(entry.file_name());
    }
    names.sort();
    Ok(names)
}

fn path_exists_lstat(path: &Path) -> Result<bool, ClosureGraduateError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ClosureGraduateError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        }),
    }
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

fn has_elf_magic(path: &Path) -> Result<bool, ClosureGraduateError> {
    let mut file = fs::File::open(path).map_err(|err| ClosureGraduateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut header = [0u8; crate::elf_relocate::ELF_SNIFF_HEADER_BYTES];
    let n = file.read(&mut header).map_err(|err| ClosureGraduateError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(crate::elf_relocate::is_elf_relocatable_target_header(&header[..n]))
}

fn path_to_posix_string(rel_path: &Path) -> Result<String, ClosureGraduateError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    ClosureGraduateError::InvalidTreeStructure(format!(
                        "non-UTF-8 component in '{}'",
                        rel_path.display()
                    ))
                })?;
                parts.push(text);
            }
            _ => {
                return Err(ClosureGraduateError::InvalidTreeStructure(format!(
                    "non-normalized relative path '{}'",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(ClosureGraduateError::InvalidTreeStructure("empty relative path".to_string()));
    }
    Ok(parts.join("/"))
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let arr: [u8; 2] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(arr))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let arr: [u8; 4] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let arr: [u8; 8] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(arr))
}

fn fsync_directory(dir: &Path) -> Result<(), ClosureGraduateError> {
    let handle = fs::File::open(dir).map_err(|err| ClosureGraduateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    handle.sync_all().map_err(|err| ClosureGraduateError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })?;
    Ok(())
}

#[cfg(unix)]
fn set_path_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_path_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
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
        write_u16_le(&mut img, 52, ELF64_HEADER_SIZE_BYTES as u16);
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

    fn unlock_writable_recursive(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            let _ = set_path_mode(path, 0o755);
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    unlock_writable_recursive(&entry.path());
                }
            }
        } else {
            let _ = set_path_mode(path, 0o644);
        }
    }

    #[test]
    fn discover_closure_handles_cycles_deterministically() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let entry_a = "aaaa1111aaaa1111aaaa1111aaaa1111-cycle-a-1.0";
        let entry_b = "bbbb2222bbbb2222bbbb2222bbbb2222-cycle-b-1.0";
        fs::create_dir_all(fake_nix.join(entry_a).join("bin")).expect("mkdir a");
        fs::create_dir_all(fake_nix.join(entry_b).join("bin")).expect("mkdir b");

        fs::write(fake_nix.join(entry_a).join("bin/run-a"), format!("#!/nix/store/{entry_b}/bin/run-b\n"))
            .expect("write a");
        fs::write(fake_nix.join(entry_b).join("bin/run-b"), format!("#!/nix/store/{entry_a}/bin/run-a\n"))
            .expect("write b");

        let graph =
            discover_transitive_closure(&[fake_nix.join(entry_a)], &dest_store, &[], DEFAULT_MAX_CLOSURE_ENTRIES)
                .expect("cycle-safe discovery must succeed");

        assert_eq!(graph.topological_entries.len(), 2);
        assert_eq!(graph.cycles_broken, 1);
        assert_eq!(graph.topological_entries, vec![entry_a.to_string(), entry_b.to_string()]);
    }

    #[test]
    fn allowlist_writer_enforces_hard_bpf_ceiling_and_writes_0644_sorted_digests() {
        let temp = tempfile::tempdir().expect("tempdir");
        let out_file = temp.path().join("trusted-digests.txt");

        let mut too_many: BTreeSet<String> = BTreeSet::new();
        for idx in 0..=MAX_BPF_LSM_ALLOWLIST_DIGESTS {
            too_many.insert(format!("{idx:064x}"));
        }
        let err = write_bpf_lsm_allowlist_atomic(&out_file, &too_many, MAX_BPF_LSM_ALLOWLIST_DIGESTS)
            .expect_err("16,385 digests must fail closed");
        assert_eq!(err, ClosureGraduateError::AllowlistLimitExceeded {
            count: MAX_BPF_LSM_ALLOWLIST_DIGESTS + 1,
            limit: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        });
        assert!(!out_file.exists(), "allowlist file must not be created on cap failure");

        let mut valid: BTreeSet<String> = BTreeSet::new();
        valid.insert("b".repeat(64));
        valid.insert("a".repeat(64));
        let count = write_bpf_lsm_allowlist_atomic(&out_file, &valid, MAX_BPF_LSM_ALLOWLIST_DIGESTS)
            .expect("valid allowlist must write atomically");
        assert_eq!(count, 2);

        let content = fs::read_to_string(&out_file).expect("read allowlist");
        assert_eq!(content, format!("{}\n{}\n", "a".repeat(64), "b".repeat(64)));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out_file).expect("stat allowlist").permissions().mode() & 0o777;
            assert_eq!(mode, 0o644);
        }
    }

    #[test]
    fn graduate_closure_rejects_nix_store_dest_and_max_entries_overflow() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let entry_a = "aaaa1111aaaa1111aaaa1111aaaa1111-app-1.0";
        let entry_b = "bbbb2222bbbb2222bbbb2222bbbb2222-dep-1.0";
        fs::create_dir_all(fake_nix.join(entry_a).join("bin")).expect("mkdir a");
        fs::create_dir_all(fake_nix.join(entry_b).join("bin")).expect("mkdir b");
        fs::write(fake_nix.join(entry_a).join("bin/wrapper"), format!("#!/nix/store/{entry_b}/bin/helper\n"))
            .expect("write wrapper");
        fs::write(fake_nix.join(entry_b).join("bin/helper"), "#!/bin/sh\necho ok\n").expect("write helper");

        let root_vec = vec![fake_nix.join(entry_a)];
        let nix_err = graduate_closure(&GraduateClosureRequest {
            root_paths: &root_vec,
            dest_store: Path::new("/nix/store"),
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 16,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("targeting /nix/store must fail closed");
        assert!(matches!(nix_err, ClosureGraduateError::InvalidDestStore(_)));

        let bound_err = graduate_closure(&GraduateClosureRequest {
            root_paths: &root_vec,
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 1,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("exceeding max_entries must fail closed");
        assert_eq!(bound_err, ClosureGraduateError::MaxEntriesExceeded { limit: 1 });
    }

    #[test]
    fn graduate_closure_end_to_end_and_missing_runpath_fails_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let allowlist = temp.path().join("trusted-digests.txt");

        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
        let openssl = "bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.6.3";
        let app = "cccc3333cccc3333cccc3333cccc3333-app-1.0";

        fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
        let ld_elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"), &ld_elf).expect("write ld");

        fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app");
        let app_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib:/nix/store/{openssl}/lib")),
            &["libc.so.6", "libcrypto.so.3"],
        );
        fs::write(fake_nix.join(app).join("bin/app"), &app_elf).expect("write app");
        let _ = set_path_mode(&fake_nix.join(app).join("bin/app"), 0o755);

        let key = SigningKey::from_bytes(&[0x42u8; 32]);
        let roots = vec![fake_nix.join(app)];

        // Negative: openssl-3.6.3 is missing -> RUNPATH completeness fails closed.
        let missing_err = graduate_closure(&GraduateClosureRequest {
            root_paths: &roots,
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: Some(RelocateProvenanceOptions {
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: None,
                signing_key: &key,
            }),
            allowlist_out: Some(&allowlist),
            max_entries: 128,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("missing openssl-3.6.3 RUNPATH dir must fail closed");
        assert!(matches!(missing_err, ClosureGraduateError::MissingRunpathDependency { .. }));
        assert!(!allowlist.exists(), "allowlist must not be emitted on RUNPATH failure");

        // Now materialize openssl-3.6.3 and re-run: app & glibc are skipped without mutation,
        // openssl is graduated, RUNPATH completeness passes, and allowlist is written.
        fs::create_dir_all(fake_nix.join(openssl).join("lib")).expect("mkdir openssl");
        let ssl_so = build_synthetic_elf64(EM_X86_64, None, Some(&format!("/nix/store/{glibc}/lib")), &["libc.so.6"]);
        fs::write(fake_nix.join(openssl).join("lib/libcrypto.so.3"), &ssl_so).expect("write libcrypto");

        let witness = graduate_closure(&GraduateClosureRequest {
            root_paths: &roots,
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: Some(RelocateProvenanceOptions {
                hw_attestation_kind: HwAttestationKind::Tpm2,
                hw_attestation_digest: None,
                signing_key: &key,
            }),
            allowlist_out: Some(&allowlist),
            max_entries: 128,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect("closure graduation must succeed once openssl-3.6.3 exists");

        assert_eq!(witness.total_entries(), 3);
        assert_eq!(witness.graduated_count(), 1);
        assert_eq!(witness.skipped_existing_count(), 2);
        assert_eq!(witness.elf_files_verified(), 3);
        assert_eq!(witness.interp_paths_verified(), 1);
        assert_eq!(witness.runpath_dirs_verified(), 3);
        assert_eq!(witness.stamped_elf_digests().len(), 1);
        assert!(allowlist.is_file());

        unlock_writable_recursive(&dest_store);
    }

    #[test]
    fn graduate_closure_rewrites_self_32e_ca_placeholder_and_drops_foreign_placeholder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
        let libidn2 = "bbbb2222bbbb2222bbbb2222bbbb2222-libidn2-2.3.8";
        let curl = "cccc3333cccc3333cccc3333cccc3333-curl-8.12.0";
        let e32 = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

        fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
        let ld_elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"), &ld_elf).expect("write ld");

        // Synthetic libidn2-2.3.8/lib/libidn2.so.0.4.0 embedding:
        // 1) self-matching 32-e CA placeholder pointing to existing `lib/` -> rewritten to real graduated
        //    dir
        // 2) self-matching 32-e CA placeholder pointing to non-existent `missing-sub/` -> dropped
        // 3) foreign non-existent 32-e CA placeholder -> dropped
        // 4) real glibc dependency -> rewritten to dest_store/glibc/lib and verified
        fs::create_dir_all(fake_nix.join(libidn2).join("lib")).expect("mkdir libidn2");
        let libidn2_runpath = format!(
            "/nix/store/{e32}-libidn2-2.3.8/lib:/nix/store/{e32}-libidn2-2.3.8/missing-sub:/nix/store/{e32}-foreign-pkg-1.0/lib:/nix/store/{glibc}/lib"
        );
        let libidn2_so = build_synthetic_elf64(EM_X86_64, None, Some(&libidn2_runpath), &["libc.so.6"]);
        fs::write(fake_nix.join(libidn2).join("lib/libidn2.so.0.4.0"), &libidn2_so).expect("write libidn2");

        // Synthetic curl-8.12.0/bin/curl depending on libidn2 + glibc, plus a foreign 32-e placeholder.
        fs::create_dir_all(fake_nix.join(curl).join("bin")).expect("mkdir curl");
        let curl_runpath =
            format!("/nix/store/{libidn2}/lib:/nix/store/{glibc}/lib:/nix/store/{e32}-build-only-0.1/lib");
        let curl_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&curl_runpath),
            &["libidn2.so.0", "libc.so.6"],
        );
        fs::write(fake_nix.join(curl).join("bin/curl"), &curl_elf).expect("write curl");
        let _ = set_path_mode(&fake_nix.join(curl).join("bin/curl"), 0o755);

        let roots = vec![fake_nix.join(curl)];
        let witness = graduate_closure(&GraduateClosureRequest {
            root_paths: &roots,
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect("libidn2 + curl closure with 32-e CA placeholders must graduate cleanly");

        assert_eq!(witness.total_entries(), 3);
        assert_eq!(witness.graduated_count(), 3);
        assert_eq!(witness.elf_files_verified(), 3);
        // libidn2 has 2 verified dirs (self lib + glibc lib); curl has 2 verified dirs (libidn2 lib + glibc
        // lib).
        assert_eq!(witness.runpath_dirs_verified(), 4);

        let dest_str = dest_store.display().to_string();
        let libidn2_witness = verify_relocatable_elf64_file(&dest_store.join(libidn2).join("lib/libidn2.so.0.4.0"))
            .expect("graduated libidn2 must verify with 0 /nix/store refs");
        assert_eq!(
            libidn2_witness.runpath(),
            Some(format!("{dest_str}/{libidn2}/lib:{dest_str}/{glibc}/lib").as_str())
        );

        let curl_witness = verify_relocatable_elf64_file(&dest_store.join(curl).join("bin/curl"))
            .expect("graduated curl must verify with 0 /nix/store refs");
        assert_eq!(curl_witness.runpath(), Some(format!("{dest_str}/{libidn2}/lib:{dest_str}/{glibc}/lib").as_str()));

        unlock_writable_recursive(&dest_store);
    }

    #[test]
    fn graduate_closure_still_fails_closed_on_real_and_near_miss_missing_runpath() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let libidn2 = "bbbb2222bbbb2222bbbb2222bbbb2222-libidn2-2.3.8";
        // 31 'e's + '0' is NOT a 32-e CA placeholder and MUST still fail closed!
        let near_miss = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0-libidn2-2.3.8";
        let real_missing = "dddd4444dddd4444dddd4444dddd4444-missing-real-dep-1.0";

        fs::create_dir_all(fake_nix.join(libidn2).join("lib")).expect("mkdir libidn2");
        let bad_near_miss =
            build_synthetic_elf64(EM_X86_64, None, Some(&format!("/nix/store/{near_miss}/lib")), &["libc.so.6"]);
        fs::write(fake_nix.join(libidn2).join("lib/libidn2.so.0.4.0"), &bad_near_miss).expect("write near-miss elf");

        let err_near = graduate_closure(&GraduateClosureRequest {
            root_paths: &[fake_nix.join(libidn2)],
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 1,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("31-e near-miss missing RUNPATH must fail closed");
        assert!(matches!(err_near, ClosureGraduateError::MissingRunpathDependency { .. }));

        // Also verify a regular non-32-e missing directory fails closed even alongside a valid 32-e
        // placeholder.
        let dest_store_2 = temp.path().join("mantle-store-2");
        let bad_real = build_synthetic_elf64(
            EM_X86_64,
            None,
            Some(&format!(
                "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-libidn2-2.3.8/lib:/nix/store/{real_missing}/lib"
            )),
            &["libc.so.6"],
        );
        fs::write(fake_nix.join(libidn2).join("lib/libidn2.so.0.4.0"), &bad_real).expect("write real-missing elf");

        let err_real = graduate_closure(&GraduateClosureRequest {
            root_paths: &[fake_nix.join(libidn2)],
            dest_store: &dest_store_2,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 1,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("real missing RUNPATH dependency must fail closed");
        assert!(matches!(err_real, ClosureGraduateError::MissingRunpathDependency { .. }));

        unlock_writable_recursive(&dest_store);
        unlock_writable_recursive(&dest_store_2);
    }

    #[test]
    fn graduate_closure_existing_32e_entry_with_missing_subdir_fails_closed_and_traversal_rejected_and_non_preserve_keeps_self()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let e32 = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

        // Case 1: An actual 32-e store entry EXISTS on disk in source_store, so a missing
        // subdirectory inside it MUST fail closed with MissingRunpathDependency (never dropped).
        let existing_e32_dep = format!("{e32}-real-e32-dep-1.0");
        fs::create_dir_all(fake_nix.join(&existing_e32_dep).join("lib")).expect("mkdir existing e32 dep");
        let app = "aaaa1111aaaa1111aaaa1111aaaa1111-app-e32-1.0";
        fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app");
        let app_elf =
            build_synthetic_elf64(EM_X86_64, None, Some(&format!("/nix/store/{existing_e32_dep}/missing-subdir")), &[
                "libc.so.6",
            ]);
        fs::write(fake_nix.join(app).join("bin/app"), &app_elf).expect("write app");

        let dest_store_1 = temp.path().join("mantle-store-1");
        let err = graduate_closure(&GraduateClosureRequest {
            root_paths: &[fake_nix.join(app)],
            dest_store: &dest_store_1,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 1,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("existing 32-e entry with missing RUNPATH subdir must fail closed");
        assert!(matches!(err, ClosureGraduateError::MissingRunpathDependency { .. }));
        unlock_writable_recursive(&dest_store_1);

        // Case 2: `..` traversal in a 32-e placeholder subpath MUST be rejected (never rewritten to
        // self or probing outside the store entry), while valid self-matching subpath succeeds.
        let libidn2 = "bbbb2222bbbb2222bbbb2222bbbb2222-libidn2-2.3.8";
        fs::create_dir_all(fake_nix.join(libidn2).join("lib")).expect("mkdir libidn2");
        let traversal_rp = format!(
            "/nix/store/{e32}-libidn2-2.3.8/lib:/nix/store/{e32}-libidn2-2.3.8/lib/../../etc:/nix/store/{e32}-libidn2-2.3.8/../escape"
        );
        let lib_elf = build_synthetic_elf64(EM_X86_64, None, Some(&traversal_rp), &["libc.so.6"]);
        fs::write(fake_nix.join(libidn2).join("lib/libidn2.so.0.4.0"), &lib_elf).expect("write libidn2");

        let dest_store_2 = temp.path().join("mantle-store-2");
        let witness = graduate_closure(&GraduateClosureRequest {
            root_paths: &[fake_nix.join(libidn2)],
            dest_store: &dest_store_2,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 1,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect("libidn2 with traversal placeholder must reject traversal segments and graduate cleanly");
        assert_eq!(witness.runpath_dirs_verified(), 1);
        let lib_w = verify_relocatable_elf64_file(&dest_store_2.join(libidn2).join("lib/libidn2.so.0.4.0"))
            .expect("verify libidn2");
        assert_eq!(
            lib_w.runpath(),
            Some(format!("{}/{libidn2}/lib", dest_store_2.display()).as_str()),
            "traversal placeholder segments must never be rewritten into RUNPATH"
        );
        unlock_writable_recursive(&dest_store_2);

        // Case 3: `relocate_store_entry_immutable` with `preserve_basename: false` MUST preserve
        // self-matching 32-e CA `lib/` RUNPATH via `$ORIGIN/../lib` instead of dropping it.
        let dest_store_3 = temp.path().join("mantle-store-3");
        let receipt =
            crate::store_relocate::relocate_store_entry_immutable(&crate::store_relocate::RelocateStoreEntryRequest {
                source_path: &fake_nix.join(libidn2),
                dest_store: &dest_store_3,
                preserve_basename: false,
                provenance: None,
            })
            .expect("relocate_store_entry_immutable preserve_basename=false must succeed");
        let np_w = verify_relocatable_elf64_file(&receipt.dest_path.join("lib/libidn2.so.0.4.0"))
            .expect("verify non-preserve libidn2");
        assert_eq!(
            np_w.runpath(),
            Some("$ORIGIN/../lib"),
            "preserve_basename=false must preserve self-matching 32-e CA lib dir via $ORIGIN"
        );
        unlock_writable_recursive(&dest_store_3);
    }

    #[test]
    fn graduate_closure_admits_canonical_etc_symlinks_and_rejects_other_escapes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let systemd = "aaaa1111aaaa1111aaaa1111aaaa1111-systemd-256";
        let systemd_dir = fake_nix.join(systemd);
        fs::create_dir_all(systemd_dir.join("lib/environment.d")).expect("mkdir env.d");
        fs::create_dir_all(systemd_dir.join("share/ca")).expect("mkdir share/ca");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // (a) Relative Nixpkgs systemd symlink -> canonical `/etc/environment`
            symlink("../../../../../etc/environment", systemd_dir.join("lib/environment.d/99-environment.conf"))
                .expect("symlink env.conf");
            // (b) Absolute canonical `/etc/ssl/certs/ca-bundle.crt`
            symlink("/etc/ssl/certs/ca-bundle.crt", systemd_dir.join("share/ca/ca-bundle.crt"))
                .expect("symlink ca-bundle");
        }

        let witness = graduate_closure(&GraduateClosureRequest {
            root_paths: &[systemd_dir],
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect("canonical /etc symlinks must graduate cleanly");

        assert_eq!(witness.total_entries(), 1);
        assert_eq!(witness.graduated_count(), 1);
        let grad_entry = dest_store.join(systemd);
        assert_eq!(
            fs::read_link(grad_entry.join("lib/environment.d/99-environment.conf")).expect("read env.conf"),
            PathBuf::from("/etc/environment")
        );
        assert_eq!(
            fs::read_link(grad_entry.join("share/ca/ca-bundle.crt")).expect("read ca-bundle"),
            PathBuf::from("/etc/ssl/certs/ca-bundle.crt")
        );
        unlock_writable_recursive(&dest_store);

        // (c) Negative cases MUST fail closed with `UnsafeSymlink` during discovery/graduation.
        let forbidden_targets = [
            "../../../tmp/evil",
            "../../../../../root/.ssh/id_ed25519",
            "../../../../../etc/../tmp/pwn",
            "../../../../../var/lib/secret",
            "/etc",
            "/etc/",
        ];
        #[cfg(unix)]
        for (idx, bad_target) in forbidden_targets.iter().enumerate() {
            let pkg = format!("bbbb2222bbbb2222bbbb2222bbbb22{idx:02x}-bad-sym-1.0");
            let pkg_dir = fake_nix.join(&pkg);
            let bad_dest = temp.path().join(format!("mantle-bad-{idx}"));
            fs::create_dir_all(pkg_dir.join("lib/environment.d")).expect("mkdir bad env.d");
            std::os::unix::fs::symlink(bad_target, pkg_dir.join("lib/environment.d/bad.conf"))
                .expect("symlink bad target");

            let err = graduate_closure(&GraduateClosureRequest {
                root_paths: &[pkg_dir],
                dest_store: &bad_dest,
                extra_source_stores: &[],
                provenance: None,
                allowlist_out: None,
                max_entries: 128,
                max_jobs: 1,
                max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
            })
            .expect_err(&format!("unsafe symlink {bad_target:?} must fail closed"));
            assert!(
                matches!(err, ClosureGraduateError::UnsafeSymlink { .. }),
                "expected UnsafeSymlink for {bad_target:?}, got: {err:?}"
            );
        }
    }

    #[test]
    fn graduate_closure_drops_dead_self_lib_preserves_existing_self_lib_and_rejects_missing_external() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
        let radicle = "s2v6mkcgb2phqpmb5xq04hpwjf27v7zh-radicle-node-1.10.3";
        let with_lib = "683np6siz4wz99941qislhwx8950xcxn-vulkan-tools-1.4.363.0";

        fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
        let ld_elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"), &ld_elf).expect("write ld");

        // (a) Bin-only package (`radicle-node`): has NO `$out/lib`, only `bin/git-remote-rad`
        // embedding `-Wl,-rpath,$out/lib` + glibc/lib. Dead self `$out/lib` must be dropped cleanly.
        fs::create_dir_all(fake_nix.join(radicle).join("bin")).expect("mkdir radicle bin");
        let rad_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{radicle}/lib:/nix/store/{glibc}/lib")),
            &["libc.so.6"],
        );
        fs::write(fake_nix.join(radicle).join("bin/git-remote-rad"), &rad_elf).expect("write git-remote-rad");

        // (b) Package where `$out/lib` DOES exist: self `$out/lib` must be preserved & rewritten.
        fs::create_dir_all(fake_nix.join(with_lib).join("bin")).expect("mkdir with_lib bin");
        fs::create_dir_all(fake_nix.join(with_lib).join("lib")).expect("mkdir with_lib lib");
        let vk_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{with_lib}/lib:/nix/store/{glibc}/lib")),
            &["libc.so.6"],
        );
        fs::write(fake_nix.join(with_lib).join("bin/vkcube"), &vk_elf).expect("write vkcube");

        let roots = vec![fake_nix.join(radicle), fake_nix.join(with_lib)];
        let witness = graduate_closure(&GraduateClosureRequest {
            root_paths: &roots,
            dest_store: &dest_store,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 2,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect("dead self-lib must be dropped and existing self-lib preserved");

        assert_eq!(witness.total_entries(), 3);
        assert_eq!(witness.graduated_count(), 3);
        let dest_str = dest_store.display().to_string();

        let rad_w = verify_relocatable_elf64_file(&dest_store.join(radicle).join("bin/git-remote-rad"))
            .expect("graduated radicle-node must verify with 0 /nix/store refs");
        assert_eq!(
            rad_w.runpath(),
            Some(format!("{dest_str}/{glibc}/lib").as_str()),
            "dead non-existent self $out/lib must be dropped"
        );

        let vk_w = verify_relocatable_elf64_file(&dest_store.join(with_lib).join("bin/vkcube"))
            .expect("graduated vulkan-tools must verify with 0 /nix/store refs");
        assert_eq!(
            vk_w.runpath(),
            Some(format!("{dest_str}/{with_lib}/lib:{dest_str}/{glibc}/lib").as_str()),
            "existing self $out/lib must be preserved and rewritten"
        );
        unlock_writable_recursive(&dest_store);

        // (c) Missing EXTERNAL dependency MUST still fail closed with `MissingRunpathDependency`!
        let ext_missing = "dddd4444dddd4444dddd4444dddd4444-missing-ext-1.0";
        let broken_pkg = "eeee5555eeee5555eeee5555eeee5555-broken-ext-1.0";
        fs::create_dir_all(fake_nix.join(broken_pkg).join("bin")).expect("mkdir broken_pkg");
        let broken_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{broken_pkg}/lib:/nix/store/{ext_missing}/lib:/nix/store/{glibc}/lib")),
            &["libc.so.6"],
        );
        fs::write(fake_nix.join(broken_pkg).join("bin/app"), &broken_elf).expect("write broken_pkg app");

        let dest_store_fail = temp.path().join("mantle-store-fail");
        let err = graduate_closure(&GraduateClosureRequest {
            root_paths: &[fake_nix.join(broken_pkg)],
            dest_store: &dest_store_fail,
            extra_source_stores: &[],
            provenance: None,
            allowlist_out: None,
            max_entries: 128,
            max_jobs: 1,
            max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
        })
        .expect_err("missing external RUNPATH dependency must still fail closed");
        assert!(matches!(err, ClosureGraduateError::MissingRunpathDependency { .. }));
        unlock_writable_recursive(&dest_store_fail);
    }

    #[test]
    fn graduate_closure_verify_zero_source_refs_passes_on_clean_graduated_closure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");

        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
        let helper = "bbbb2222bbbb2222bbbb2222bbbb2222-pc-dep-1.0";
        let app = "cccc3333cccc3333cccc3333cccc3333-zero-leak-app-1.0";

        fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
        let ld_elf = build_synthetic_elf64(EM_X86_64, None, None, &[]);
        fs::write(fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"), &ld_elf).expect("write ld");

        // Helper dependency discovered ONLY via app's `.pc` file!
        fs::create_dir_all(fake_nix.join(helper).join("lib")).expect("mkdir helper");
        fs::write(fake_nix.join(helper).join("lib/libhelper.a"), b"!<arch>\n\x00binary").expect("write libhelper.a");

        fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app bin");
        fs::create_dir_all(fake_nix.join(app).join("lib/pkgconfig")).expect("mkdir pc");
        fs::create_dir_all(fake_nix.join(app).join("share/applications")).expect("mkdir desktop");
        fs::create_dir_all(fake_nix.join(app).join("share/docs")).expect("mkdir docs");

        let app_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
        );
        fs::write(fake_nix.join(app).join("bin/app"), &app_elf).expect("write app");
        let _ = set_path_mode(&fake_nix.join(app).join("bin/app"), 0o755);

        fs::write(
            fake_nix.join(app).join("lib/pkgconfig/app.pc"),
            format!("prefix=/nix/store/{app}\nLibs: -L/nix/store/{helper}/lib -lhelper\n"),
        )
        .expect("write pc");
        fs::write(
            fake_nix.join(app).join("share/applications/app.desktop"),
            format!("[Desktop Entry]\nExec=/nix/store/{app}/bin/app\n"),
        )
        .expect("write desktop");
        // Prose-only /nix/store/ mention without 32-char hash + binary blob with NUL bytes must pass.
        fs::write(fake_nix.join(app).join("share/docs/README.txt"), "Built from /nix/store/ sources.\n")
            .expect("write readme");
        let mut blob_bytes = format!("\x00\x01/nix/store/{glibc}/lib/raw\x00").into_bytes();
        blob_bytes.push(0xff);
        fs::write(fake_nix.join(app).join("share/docs/blob.bin"), &blob_bytes).expect("write blob");

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2"),
            fake_nix.join(app).join("bin/ld-link"),
        )
        .expect("symlink");

        let roots = vec![fake_nix.join(app)];
        let witness = graduate_closure_with_options(
            &GraduateClosureRequest {
                root_paths: &roots,
                dest_store: &dest_store,
                extra_source_stores: &[],
                provenance: None,
                allowlist_out: None,
                max_entries: 128,
                max_jobs: 2,
                max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
            },
            GraduateClosureOptions {
                verify_zero_source_refs: true,
            },
        )
        .expect("clean closure must pass verify_zero_source_refs gate");

        assert!(witness.zero_source_refs_verified());
        assert_eq!(witness.total_entries(), 3, "app + glibc + pc-dep must all be discovered and graduated");
        assert_eq!(witness.graduated_count(), 3);
        unlock_writable_recursive(&dest_store);
    }

    #[test]
    fn graduate_closure_verify_zero_source_refs_fails_closed_on_every_leak_class() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let dest_store = temp.path().join("mantle-store");
        let allowlist_out = temp.path().join("allowlist.txt");

        let leaked_entry = "dddd4444dddd4444dddd4444dddd4444-leaked-pkg-1.0";
        let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";

        // Pre-populate a "previously graduated" entry inside dest_store with 3 surviving leaks:
        // 1) ELF binary with clean headers (no /nix/store/ in PT_INTERP/RUNPATH) but raw `/nix/store/`
        //    trailing/dead bytes inside the ELF image (`ElfRawBytes`).
        // 2) UTF-8 `.pc` text file containing `/nix/store/<32-char>-...` (`Utf8TextFile`).
        // 3) Symlink pointing directly into `/nix/store/...` (`SymlinkTarget`).
        let dest_pkg = dest_store.join(leaked_entry);
        fs::create_dir_all(dest_pkg.join("bin")).expect("mkdir bin");
        fs::create_dir_all(dest_pkg.join("lib/pkgconfig")).expect("mkdir pc");
        fs::create_dir_all(fake_nix.join(leaked_entry)).expect("mkdir fake_nix placeholder");

        let mut raw_leaked_elf = build_synthetic_elf64(EM_X86_64, None, None, &["libc.so.6"]);
        raw_leaked_elf.extend_from_slice(format!("\0/nix/store/{glibc}/lib/ld-linux-x86-64.so.2\0").as_bytes());
        let elf_path = dest_pkg.join("bin/leaky-elf");
        fs::write(&elf_path, &raw_leaked_elf).expect("write leaky elf");

        let pc_path = dest_pkg.join("lib/pkgconfig/leaky.pc");
        fs::write(&pc_path, format!("prefix=/nix/store/{glibc}\n")).expect("write leaky pc");

        let sym_path = dest_pkg.join("bin/leaky-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(format!("/nix/store/{glibc}/lib/libc.so.6"), &sym_path).expect("symlink leaky");

        // Running `graduate_closure_with_options(..., verify_zero_source_refs: true)` skips the
        // pre-existing dest_store entry during relocation, then MUST fail closed at the zero-ref gate
        // BEFORE writing allowlist_out!
        let err = graduate_closure_with_options(
            &GraduateClosureRequest {
                root_paths: &[dest_pkg.clone()],
                dest_store: &dest_store,
                extra_source_stores: &[],
                provenance: None,
                allowlist_out: Some(&allowlist_out),
                max_entries: 128,
                max_jobs: 1,
                max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
            },
            GraduateClosureOptions {
                verify_zero_source_refs: true,
            },
        )
        .expect_err("surviving /nix/store/ references must fail closed");

        assert!(!allowlist_out.exists(), "allowlist must NOT be emitted when zero-source-ref gate fails");
        match err {
            ClosureGraduateError::ResidualSourceRefs { violations } => {
                assert!(
                    violations.iter().any(|v| v.path == elf_path && v.kind == SourceRefViolationKind::ElfRawBytes),
                    "expected ElfRawBytes violation for {}, got {violations:?}",
                    elf_path.display()
                );
                assert!(
                    violations.iter().any(|v| v.path == pc_path && v.kind == SourceRefViolationKind::Utf8TextFile),
                    "expected Utf8TextFile violation for {}, got {violations:?}",
                    pc_path.display()
                );
                #[cfg(unix)]
                assert!(
                    violations.iter().any(|v| v.path == sym_path && v.kind == SourceRefViolationKind::SymlinkTarget),
                    "expected SymlinkTarget violation for {}, got {violations:?}",
                    sym_path.display()
                );
            }
            other => panic!("expected ResidualSourceRefs, got: {other:?}"),
        }

        // Also test direct `verify_closure_zero_source_refs` catches `ElfHeader` violations!
        let header_entry = "eeee5555eeee5555eeee5555eeee5555-hdr-leak-1.0";
        let hdr_dir = dest_store.join(header_entry);
        fs::create_dir_all(hdr_dir.join("bin")).expect("mkdir hdr bin");
        let hdr_elf_path = hdr_dir.join("bin/hdr-leak");
        let hdr_elf = build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
        );
        fs::write(&hdr_elf_path, &hdr_elf).expect("write hdr-leak elf");

        let hdr_err = verify_closure_zero_source_refs(&[header_entry.to_string()], &dest_store)
            .expect_err("unrelocated ELF headers must fail verify_closure_zero_source_refs");
        match hdr_err {
            ClosureGraduateError::ResidualSourceRefs { violations } => {
                assert!(
                    violations.iter().any(|v| v.path == hdr_elf_path && v.kind == SourceRefViolationKind::ElfHeader),
                    "expected ElfHeader violation, got {violations:?}"
                );
                assert!(
                    violations.iter().any(|v| v.path == hdr_elf_path && v.kind == SourceRefViolationKind::ElfRawBytes),
                    "expected ElfRawBytes violation, got {violations:?}"
                );
            }
            other => panic!("expected ResidualSourceRefs, got: {other:?}"),
        }
    }
}
