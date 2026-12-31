#![forbid(unsafe_code)]

//! Pure-Rust ELF64 little-endian (`x86_64` & `aarch64`) relocator and sealed
//! `VerifiedRelocatableElf` witness.
//!
//! Rewrites `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, and absolute store `DT_NEEDED`
//! references without invoking any external ELF patching or inspection binary:
//!
//! - `--mode origin`: rewrites `/nix/store/<entry>/...` and `/mantle/store/<entry>/...` into
//!   `$ORIGIN/<rel-up>/<entry>/...` (including `PT_INTERP` for Linux 7.3 eBPF `binfmt_misc`
//!   `$ORIGIN` execution).
//! - `--mode prefix --dest-store /mantle/store`: rewrites `/nix/store/` into `<dest-store>/`.
//!
//! When a rewritten `PT_INTERP` or `.dynstr` entry exceeds its original slot, a
//! page-aligned read-only `PT_LOAD` (`PF_R`) segment is appended, the program
//! header table is relocated into it (`PT_PHDR` updated), and `DT_STRTAB` /
//! `DT_STRSZ` / `DT_RUNPATH` / `DT_RPATH` / `PT_INTERP` plus matching section
//! headers are updated without disturbing `.init`, `.text`, `.rodata`, `.data`,
//! `.bss`, or existing `.dynstr` string offsets.

use std::collections::BTreeSet;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

pub use crunch_store::Elf64TargetArch;
use serde::Serialize;

use crate::errors::RunError;

/// JSON receipt schema for `mantle elf make-relocatable --json`.
pub const ELF_RELOCATE_RECEIPT_SCHEMA_V1: &str = "mantle.elf-relocate-receipt.v1";

/// Maximum allowed `..` directory hops in `$ORIGIN` relative-up relocation.
pub const MAX_REL_UP_DEPTH: usize = 64;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELFDATA2MSB: u8 = 2;
const ET_REL: u16 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_386: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ElfClass {
    Elf32,
    Elf64,
}

impl ElfClass {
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

    const fn sym_size(self) -> usize {
        match self {
            Self::Elf32 => ELF32_SYM_SIZE,
            Self::Elf64 => ELF64_SYM_SIZE,
        }
    }

    const fn addr_size(self) -> usize {
        match self {
            Self::Elf32 => 4,
            Self::Elf64 => 8,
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

    fn check_addr(self, val: u64, what: &str) -> Result<u64, RunError> {
        if self == Self::Elf32 && val > u64::from(u32::MAX) {
            return Err(RunError::Internal(format!("ELF32 {what} ({val:#x}) exceeds 32-bit range")));
        }
        Ok(val)
    }

    fn write_ehdr_ph(self, bytes: &mut [u8], phoff: u64, phnum: u16) -> Result<(), RunError> {
        match self {
            Self::Elf32 => {
                let phoff32 =
                    u32::try_from(phoff).map_err(|_| RunError::Internal("ELF32 e_phoff exceeds u32".to_string()))?;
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

/// Number of leading ELF header bytes required to inspect magic, endianness,
/// and `e_type` (`offset 16..18`).
pub(crate) const ELF_SNIFF_HEADER_BYTES: usize = 18;

/// Number of leading ELF header bytes required to inspect `EI_CLASS`, `EI_DATA`,
/// `e_type`, and `e_machine` (`offset 18..20`).
pub(crate) const ELF_ARCH_SNIFF_BYTES: usize = 20;

/// Returns `true` when `header` is a valid ELF executable/shared object (`ET_EXEC`/`ET_DYN`)
/// targeting a foreign architecture (e.g. `EM_ARM`, `EM_RISCV`, `EM_LOONGARCH`, or big-endian
/// ELF) rather than a host-relocatable little-endian `x86_64`/`aarch64`/`i386` binary.
///
/// Truncated headers or invalid `EI_CLASS`/`EI_DATA` return `false` so corrupt images still
/// fail closed in downstream relocation/verification.
pub(crate) fn is_foreign_arch_elf_header(header: &[u8]) -> bool {
    if header.len() < ELF_ARCH_SNIFF_BYTES || header[..ELF_MAGIC.len()] != ELF_MAGIC {
        return false;
    }
    let class = header[4];
    if class != ELFCLASS32 && class != ELFCLASS64 {
        return false;
    }
    let data = header[5];
    let (e_type, e_machine) = match data {
        ELFDATA2LSB => (u16::from_le_bytes([header[16], header[17]]), u16::from_le_bytes([header[18], header[19]])),
        ELFDATA2MSB => (u16::from_be_bytes([header[16], header[17]]), u16::from_be_bytes([header[18], header[19]])),
        _ => return false,
    };
    if e_type != ET_EXEC && e_type != ET_DYN {
        return false;
    }
    let is_host_supported = data == ELFDATA2LSB
        && matches!((class, e_machine), (ELFCLASS64, EM_X86_64 | EM_AARCH64) | (ELFCLASS32, EM_386));
    !is_host_supported
}

/// Returns `true` when `header` starts with `\x7fELF` and is NOT a relocatable
/// object file (`ET_REL`, such as `crt1.o`, `Mcrt1.o`, or `libasan_preinit.o`).
///
/// Truncated or malformed `\x7fELF` files still return `true` so downstream
/// `relocate_elf64_bytes` / `verify_relocatable_elf64` fail closed instead of
/// silently skipping corrupt images.
pub(crate) fn is_elf_relocatable_target_header(header: &[u8]) -> bool {
    if header.len() < ELF_MAGIC.len() || header[..ELF_MAGIC.len()] != ELF_MAGIC {
        return false;
    }
    if header.len() >= ELF_SNIFF_HEADER_BYTES {
        let e_type = match header[5] {
            ELFDATA2LSB => Some(u16::from_le_bytes([header[16], header[17]])),
            ELFDATA2MSB => Some(u16::from_be_bytes([header[16], header[17]])),
            _ => None,
        };
        if e_type == Some(ET_REL) {
            return false;
        }
    }
    true
}

const ELF32_EHDR_SIZE: usize = 52;
const ELF32_PHDR_SIZE: usize = 32;
const ELF32_SHDR_SIZE: usize = 40;
const ELF32_DYN_SIZE: usize = 8;
const ELF32_SYM_SIZE: usize = 16;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_DYN_SIZE: usize = 16;
const ELF64_SYM_SIZE: usize = 24;

const MAX_PROGRAMS: usize = 4_096;
const MAX_SECTIONS: usize = 65_535;
const MAX_DYNAMIC_ENTRIES: usize = 8_192;
const MAX_DYNSYM_ENTRIES: usize = 1_000_000;
const MAX_VERSION_ENTRIES: usize = 65_536;
const MAX_DYNSTR_BYTES: usize = 64 * 1024 * 1024;
const MAX_INTERP_BYTES: usize = 4_096;
/// Bounded `.bss` zero-materialization ceiling when an appended `PT_LOAD` segment
/// is required (128 MiB: accommodates large BPF ringbuffers such as `scx_rlfifo`'s
/// ~64 MiB `.bss` while remaining strictly bounded against multi-GB DoS).
const MAX_BSS_MATERIALIZE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PRESERVED_LOAD_ALIGN: u64 = 2 * 1024 * 1024;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_R: u32 = 4;

const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOBITS: u32 = 8;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERDEF: u32 = 0x6fff_fffd;
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_SONAME: u64 = 14;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;
const DT_GNU_HASH: u64 = 0x6fff_fef5;
const DT_CONFIG: u64 = 0x6fff_fefa;
const DT_DEPAUDIT: u64 = 0x6fff_fefb;
const DT_AUDIT: u64 = 0x6fff_fefc;
const DT_VERDEF: u64 = 0x6fff_fffc;
const DT_VERDEFNUM: u64 = 0x6fff_fffd;
const DT_VERNEED: u64 = 0x6fff_fffe;
const DT_VERNEEDNUM: u64 = 0x6fff_ffff;
const DT_AUXILIARY: u64 = 0x7fff_fffd;
const DT_FILTER: u64 = 0x7fff_ffff;

const NIX_STORE_PREFIX: &str = "/nix/store";
const STORE_HASH_CHARS: usize = 32;

/// Nixpkgs content-addressed dummy placeholder hash (32 `'e'` characters,
/// forbidden in valid nixbase32 hashes).
pub const NIXPKGS_CA_PLACEHOLDER_HASH: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// Context for handling Nixpkgs 32-`e` CA dummy placeholder segments
/// (`eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-<pkg_suffix>`) in `DT_RUNPATH`/`DT_RPATH`
/// during prefix or `$ORIGIN` graduation.
#[derive(Clone, Copy, Debug)]
pub struct RunpathPlaceholderContext<'a> {
    /// Source store root (e.g. `/nix/store` or a staged test store) used to
    /// verify the placeholder entry does NOT exist on disk.
    pub source_store: Option<&'a Path>,
    /// Current graduated entry's store basename (`<32-char-hash>-<pkg_suffix>`),
    /// when preserved in the destination store.
    pub self_entry_basename: Option<&'a str>,
    /// Current graduated entry's package suffix (substring after
    /// `<32-char-hash>-`).
    pub self_package_suffix: Option<&'a str>,
    /// Concrete directory on disk for the current entry (source or staging
    /// directory) used to verify `<self_entry>/<subpath>` exists before
    /// rewriting to the self directory.
    pub self_entry_dir: Option<&'a Path>,
}

/// Returns `true` iff `entry_name` starts with the exact 32-`e` Nixpkgs CA
/// dummy placeholder hash (`eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-<non-empty>`).
pub fn is_nixpkgs_ca_placeholder_entry(entry_name: &str) -> bool {
    entry_name
        .strip_prefix(NIXPKGS_CA_PLACEHOLDER_HASH)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains('/'))
}

/// Parses `<entry_basename>[/<subpath>]` when `<entry_basename>` is a strict
/// 32-`e` Nixpkgs CA placeholder (`eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-<pkg_suffix>`).
/// Returns `(pkg_suffix, optional_clean_subpath)`.
pub fn parse_nixpkgs_ca_placeholder_rest(entry_and_rest: &str) -> Option<(&str, Option<&str>)> {
    let (entry_basename, raw_subpath) = match entry_and_rest.split_once('/') {
        Some((base, sub)) => (base, Some(sub)),
        None => (entry_and_rest, None),
    };
    let pkg_suffix = entry_basename.strip_prefix(NIXPKGS_CA_PLACEHOLDER_HASH)?.strip_prefix('-')?;
    if pkg_suffix.is_empty()
        || pkg_suffix == "."
        || pkg_suffix == ".."
        || pkg_suffix.contains("..")
        || pkg_suffix.contains('\\')
        || pkg_suffix.contains('\0')
    {
        return None;
    }
    let clean_subpath = raw_subpath.map(|s| s.trim_end_matches('/')).filter(|s| !s.is_empty());
    Some((pkg_suffix, clean_subpath))
}

const fn min_page_align(arch: Elf64TargetArch) -> u64 {
    match arch {
        Elf64TargetArch::X86_64 => 0x1000,
        Elf64TargetArch::Aarch64 => 0x1_0000,
    }
}

/// Relocation strategy for `mantle elf make-relocatable`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelocateMode {
    /// Rewrite `/nix/store/<entry>/...` and `/mantle/store/<entry>/...` to
    /// `$ORIGIN/<rel-up>/<entry>/...` in `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`,
    /// and absolute store `DT_NEEDED` entries.
    Origin {
        /// Optional explicit count of `..` segments from the binary's parent
        /// directory up to the store root. When `None`, derived from the binary's
        /// path relative to `--dir` or `/nix/store`/`/mantle/store`, defaulting
        /// to `2` (`../..` for `<store>/<entry>/bin/<exe>`).
        origin_up_depth: Option<usize>,
    },
    /// Rewrite `/nix/store/` prefixes to `<dest_store>/` in `PT_INTERP`,
    /// `DT_RUNPATH`, `DT_RPATH`, and absolute store `DT_NEEDED` entries.
    Prefix { dest_store: String },
}

impl RelocateMode {
    /// Canonical mode name for receipt output.
    pub const fn mode_name(&self) -> &'static str {
        match self {
            Self::Origin { .. } => "origin",
            Self::Prefix { .. } => "prefix",
        }
    }

    /// Destination store prefix if running in prefix mode.
    pub fn dest_store(&self) -> Option<&str> {
        match self {
            Self::Origin { .. } => None,
            Self::Prefix { dest_store } => Some(dest_store.as_str()),
        }
    }
}

/// Sealed compile-time witness proving an ELF64 little-endian (`x86_64` or
/// `aarch64`) binary has been re-parsed and contains zero `/nix/store/`
/// references in `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, or `DT_NEEDED`.
///
/// External callers cannot forge, default-construct, deserialize, or clone this
/// witness; it is constructible exclusively by [`verify_relocatable_elf64`] and
/// [`verify_relocatable_elf64_file`].
///
/// ```compile_fail
/// use mantle::elf_relocate::{Elf64TargetArch, VerifiedRelocatableElf};
/// let _forged = VerifiedRelocatableElf {
///     arch: Elf64TargetArch::X86_64,
///     interp: None,
///     runpath: None,
///     rpath: None,
///     needed: Vec::new(),
///     blake3_hex: String::new(),
/// };
/// ```
///
/// ```compile_fail
/// use mantle::elf_relocate::VerifiedRelocatableElf;
/// fn forge_clone(w: &VerifiedRelocatableElf) -> VerifiedRelocatableElf {
///     w.clone()
/// }
/// ```
///
/// ```compile_fail
/// use mantle::elf_relocate::VerifiedRelocatableElf;
/// let _forged: VerifiedRelocatableElf = Default::default();
/// ```
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedRelocatableElf {
    arch: Elf64TargetArch,
    interp: Option<String>,
    runpath: Option<String>,
    rpath: Option<String>,
    needed: Vec<String>,
    blake3_hex: crunch_store::Blake3Hex,
}

impl VerifiedRelocatableElf {
    /// Verified little-endian ELF64 architecture (`x86_64` or `aarch64`).
    pub const fn arch(&self) -> Elf64TargetArch {
        self.arch
    }

    /// Verified `PT_INTERP` string, if present.
    pub fn interp(&self) -> Option<&str> {
        self.interp.as_deref()
    }

    /// Verified `DT_RUNPATH` string, if present.
    pub fn runpath(&self) -> Option<&str> {
        self.runpath.as_deref()
    }

    /// Verified `DT_RPATH` string, if present.
    pub fn rpath(&self) -> Option<&str> {
        self.rpath.as_deref()
    }

    /// Verified `DT_NEEDED` entries.
    pub fn needed(&self) -> &[String] {
        &self.needed
    }

    /// BLAKE3 hex digest of the verified ELF64 image bytes.
    pub fn blake3_hex(&self) -> &str {
        &self.blake3_hex
    }
}

/// Per-file relocation report inside `mantle.elf-relocate-receipt.v1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ElfRelocateFileReport {
    pub path: PathBuf,
    pub arch: Elf64TargetArch,
    pub changed: bool,
    pub segment_appended: bool,
    pub orig_interp: Option<String>,
    pub new_interp: Option<String>,
    pub orig_runpath: Option<String>,
    pub new_runpath: Option<String>,
    pub orig_rpath: Option<String>,
    pub new_rpath: Option<String>,
    pub needed_rewritten: usize,
    pub verified_blake3: String,
}

/// Top-level JSON receipt (`mantle.elf-relocate-receipt.v1`) for single-binary
/// or store-entry directory relocation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ElfRelocateReceipt {
    pub schema: String,
    pub mode: String,
    pub dest_store: Option<String>,
    pub target: PathBuf,
    pub processed_files: usize,
    pub relocated_files: usize,
    pub skipped_non_elf: usize,
    pub entries: Vec<ElfRelocateFileReport>,
}

/// Re-parses an ELF64 little-endian (`x86_64` or `aarch64`) image from scratch
/// and mints a sealed [`VerifiedRelocatableElf`] witness.
///
/// Fails closed if:
/// - the image is not valid ELF64 little-endian `EM_X86_64` or `EM_AARCH64`,
/// - any `PT_LOAD` segment violates alignment or file bounds,
/// - `PT_DYNAMIC` / `DT_STRTAB` or section headers are malformed or disagree on forbidden store
///   references, or
/// - any `/nix/store/` reference remains in `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, or `DT_NEEDED`.
pub fn verify_relocatable_elf64(elf_bytes: &[u8]) -> Result<VerifiedRelocatableElf, RunError> {
    let (elf_class, arch) = validate_elf64_le_supported_arch(elf_bytes)?;
    let phdrs = parse_program_headers(elf_bytes, elf_class)?;
    validate_load_segments(elf_bytes, &phdrs, arch)?;

    let interp = extract_interp_from_phdrs(elf_bytes, &phdrs, elf_class)?;
    let dyn_phdr = extract_dynamic_from_phdrs(elf_bytes, &phdrs, elf_class)?;
    let dyn_shdr = extract_dynamic_from_sections(elf_bytes, elf_class)?;

    if let Some(ref val) = interp {
        reject_nix_store_ref("PT_INTERP", val)?;
    }
    check_dynamic_strings_clean(&dyn_phdr)?;
    if let Some(ref shdr_dyn) = dyn_shdr {
        check_dynamic_strings_clean(shdr_dyn)?;
    }

    let blake3_hex = crunch_store::Blake3Hex::from_bytes(blake3::hash(elf_bytes).as_bytes());

    Ok(VerifiedRelocatableElf {
        arch,
        interp,
        runpath: dyn_phdr.runpath,
        rpath: dyn_phdr.rpath,
        needed: dyn_phdr.needed,
        blake3_hex,
    })
}

/// Reads an ELF64 binary from disk and mints a sealed [`VerifiedRelocatableElf`]
/// witness via [`verify_relocatable_elf64`].
pub fn verify_relocatable_elf64_file(path: &Path) -> Result<VerifiedRelocatableElf, RunError> {
    let bytes = fs::read(path).map_err(|err| {
        RunError::Internal(format!("failed to read ELF binary {} for verification: {err}", path.display()))
    })?;
    verify_relocatable_elf64(&bytes)
}

/// Relocates an in-memory ELF64 little-endian image according to `mode`,
/// re-verifies the output with [`verify_relocatable_elf64`], and returns the
/// relocated bytes, structured file report, and sealed witness.
pub fn relocate_elf64_bytes(
    elf_bytes: &[u8],
    logical_path: &Path,
    mode: &RelocateMode,
) -> Result<(Vec<u8>, ElfRelocateFileReport, VerifiedRelocatableElf), RunError> {
    relocate_elf64_bytes_with_context(elf_bytes, logical_path, mode, None)
}

/// Relocates an in-memory ELF64 little-endian image according to `mode` and
/// optional [`RunpathPlaceholderContext`] for Nixpkgs 32-`e` CA dummy
/// `DT_RUNPATH`/`DT_RPATH` placeholders.
pub fn relocate_elf64_bytes_with_context(
    elf_bytes: &[u8],
    logical_path: &Path,
    mode: &RelocateMode,
    placeholder_ctx: Option<&RunpathPlaceholderContext<'_>>,
) -> Result<(Vec<u8>, ElfRelocateFileReport, VerifiedRelocatableElf), RunError> {
    let normalized_dest = validate_mode(mode)?;
    let (elf_class, arch) = validate_elf64_le_supported_arch(elf_bytes)?;
    let origin_up = resolve_origin_up_depth(logical_path, placeholder_ctx.and_then(|c| c.self_entry_dir), mode);
    if origin_up > MAX_REL_UP_DEPTH {
        return Err(RunError::Build(format!(
            "$ORIGIN relative-up depth {origin_up} exceeds maximum bound {MAX_REL_UP_DEPTH}"
        )));
    }

    let phdrs = parse_program_headers(elf_bytes, elf_class)?;
    validate_load_segments(elf_bytes, &phdrs, arch)?;
    let _ = extract_dynamic_from_sections(elf_bytes, elf_class)?;
    let (orig_phoff_u64, _, _) = elf_class.read_ehdr_ph_fields(elf_bytes);
    let orig_phoff = usize::try_from(orig_phoff_u64).map_err(|_| RunError::Internal("e_phoff overflow".to_string()))?;

    let orig_interp_entry = find_interp_phdr(&phdrs)?;
    let orig_interp = match orig_interp_entry {
        Some((idx, ph)) => Some((idx, ph, read_interp_string(elf_bytes, &ph, elf_class)?)),
        None => None,
    };

    let dyn_info = parse_dynamic_layout(elf_bytes, &phdrs, elf_class)?;

    let new_interp = orig_interp
        .as_ref()
        .map(|(_, _, old)| rewrite_single_path(old, mode, origin_up, normalized_dest.as_deref()));

    let orig_runpath = dyn_info.as_ref().and_then(|d| d.runpath.as_ref().map(|e| e.value.clone()));
    let new_runpath = orig_runpath
        .as_ref()
        .map(|old| rewrite_colon_list(old, mode, origin_up, normalized_dest.as_deref(), placeholder_ctx));

    let orig_rpath = dyn_info.as_ref().and_then(|d| d.rpath.as_ref().map(|e| e.value.clone()));
    let new_rpath = orig_rpath
        .as_ref()
        .map(|old| rewrite_colon_list(old, mode, origin_up, normalized_dest.as_deref(), placeholder_ctx));

    let mut needed_updates: Vec<(usize, String)> = Vec::new();
    if let Some(ref d) = dyn_info {
        for entry in &d.needed {
            let rewritten = rewrite_single_path(&entry.value, mode, origin_up, normalized_dest.as_deref());
            if rewritten != entry.value {
                needed_updates.push((entry.entry_idx, rewritten));
            }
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
        let witness = verify_relocatable_elf64(elf_bytes)?;
        let report = ElfRelocateFileReport {
            path: logical_path.to_path_buf(),
            arch,
            changed: false,
            segment_appended: false,
            orig_interp: orig_interp.map(|(_, _, s)| s),
            new_interp,
            orig_runpath,
            new_runpath,
            orig_rpath,
            new_rpath,
            needed_rewritten: 0,
            verified_blake3: witness.blake3_hex().to_string(),
        };
        return Ok((elf_bytes.to_vec(), report, witness));
    }

    let mut out = elf_bytes.to_vec();
    let mut segment_appended = false;

    let interp_fits_in_place = match (&orig_interp, &new_interp) {
        (Some((_, ph, _)), Some(new)) if interp_changed => (new.len() + 1) as u64 <= ph.p_filesz,
        _ => true,
    };

    if interp_changed && interp_fits_in_place && !dynstr_changed {
        let (interp_ph_idx, orig_ph, _) = orig_interp
            .as_ref()
            .ok_or_else(|| RunError::Internal("missing PT_INTERP while applying in-place rewrite".to_string()))?;
        let new_s = new_interp
            .as_ref()
            .ok_or_else(|| RunError::Internal("missing rewritten PT_INTERP string".to_string()))?;
        let new_len = new_s
            .len()
            .checked_add(1)
            .ok_or_else(|| RunError::Internal("PT_INTERP length overflow".to_string()))?;
        let off = usize::try_from(orig_ph.p_offset)
            .map_err(|_| RunError::Internal("PT_INTERP offset overflow".to_string()))?;
        let orig_sz = usize::try_from(orig_ph.p_filesz)
            .map_err(|_| RunError::Internal("PT_INTERP filesz overflow".to_string()))?;
        let interp_end =
            off.checked_add(orig_sz).ok_or_else(|| RunError::Internal("PT_INTERP end overflow".to_string()))?;
        if interp_end > out.len() || new_s.len() > orig_sz {
            return Err(RunError::Internal("PT_INTERP in-place rewrite exceeds file bounds".to_string()));
        }
        let phdr_size = elf_class.phdr_size();
        let ehdr_size = elf_class.ehdr_size();
        let ph_table_end = orig_phoff
            .checked_add(phdrs.len().saturating_mul(phdr_size))
            .ok_or_else(|| RunError::Internal("program header table end overflow".to_string()))?;
        if off < ehdr_size || (off < ph_table_end && orig_phoff < interp_end) {
            return Err(RunError::Internal("PT_INTERP overlaps ELF header or program header table".to_string()));
        }
        let ph_base = orig_phoff
            .checked_add(
                interp_ph_idx
                    .checked_mul(phdr_size)
                    .ok_or_else(|| RunError::Internal("PT_INTERP phdr index overflow".to_string()))?,
            )
            .ok_or_else(|| RunError::Internal("PT_INTERP phdr offset overflow".to_string()))?;
        let ph_entry_end = ph_base
            .checked_add(phdr_size)
            .ok_or_else(|| RunError::Internal("PT_INTERP phdr end overflow".to_string()))?;
        if ph_entry_end > out.len() {
            return Err(RunError::Internal("PT_INTERP program header out of bounds".to_string()));
        }
        out[off..off + new_s.len()].copy_from_slice(new_s.as_bytes());
        for byte in &mut out[off + new_s.len()..interp_end] {
            *byte = 0;
        }
        match elf_class {
            ElfClass::Elf32 => {
                let new_len32 = u32::try_from(new_len)
                    .map_err(|_| RunError::Internal("ELF32 PT_INTERP length exceeds u32".to_string()))?;
                write_u32_le(&mut out, ph_base + 16, new_len32);
                write_u32_le(&mut out, ph_base + 20, new_len32);
            }
            ElfClass::Elf64 => {
                write_u64_le(&mut out, ph_base + 32, new_len as u64);
                write_u64_le(&mut out, ph_base + 40, new_len as u64);
            }
        }
        patch_interp_section_header(
            &mut out,
            elf_class,
            orig_ph.p_offset,
            orig_ph.p_vaddr,
            orig_ph.p_offset,
            new_len as u64,
        )?;
    } else {
        segment_appended = true;
        let plan = AppendedRelocationPlan {
            elf_class,
            arch,
            orig_phdrs: &phdrs,
            orig_interp: orig_interp.as_ref().map(|(i, p, _)| (*i, *p)),
            new_interp: if interp_changed { new_interp.as_deref() } else { None },
            dyn_info: dyn_info.as_ref(),
            new_runpath: if runpath_changed { new_runpath.as_deref() } else { None },
            new_rpath: if rpath_changed { new_rpath.as_deref() } else { None },
            needed_updates: &needed_updates,
        };
        apply_appended_load_relocation(&mut out, &plan)?;
    }

    let witness = verify_relocatable_elf64(&out)?;
    let report = ElfRelocateFileReport {
        path: logical_path.to_path_buf(),
        arch,
        changed: true,
        segment_appended,
        orig_interp: orig_interp.map(|(_, _, s)| s),
        new_interp,
        orig_runpath,
        new_runpath,
        orig_rpath,
        new_rpath,
        needed_rewritten: needed_updates.len(),
        verified_blake3: witness.blake3_hex().to_string(),
    };

    Ok((out, report, witness))
}

/// Relocates a single ELF64 file on disk (in place or to `out_path`),
/// atomically preserving file permissions, and returns the report plus sealed
/// [`VerifiedRelocatableElf`] witness.
pub fn relocate_elf64_file(
    input_path: &Path,
    out_path: Option<&Path>,
    mode: &RelocateMode,
) -> Result<(ElfRelocateFileReport, VerifiedRelocatableElf), RunError> {
    relocate_elf64_file_with_context(input_path, out_path, mode, None)
}

/// Relocates a single ELF64 file on disk with optional [`RunpathPlaceholderContext`].
pub fn relocate_elf64_file_with_context(
    input_path: &Path,
    out_path: Option<&Path>,
    mode: &RelocateMode,
    placeholder_ctx: Option<&RunpathPlaceholderContext<'_>>,
) -> Result<(ElfRelocateFileReport, VerifiedRelocatableElf), RunError> {
    let orig_bytes = fs::read(input_path)
        .map_err(|err| RunError::Internal(format!("failed to read ELF binary {}: {err}", input_path.display())))?;
    let dest_path = out_path.unwrap_or(input_path);
    let (new_bytes, mut report, _mem_witness) =
        relocate_elf64_bytes_with_context(&orig_bytes, input_path, mode, placeholder_ctx)?;
    report.path = dest_path.to_path_buf();

    if report.changed || out_path.is_some() {
        let perms = fs::metadata(input_path)
            .map_err(|err| RunError::Internal(format!("failed to stat ELF binary {}: {err}", input_path.display())))?
            .permissions();
        atomic_write_preserving_permissions(dest_path, &new_bytes, perms)?;
    }

    let disk_witness = verify_relocatable_elf64_file(dest_path)?;
    report.verified_blake3 = disk_witness.blake3_hex().to_string();
    Ok((report, disk_witness))
}

/// Recursively relocates every ELF64 binary inside a store-entry directory
/// (`--dir <store-entry-dir>`), computing the exact `<rel-up>` depth for each
/// binary relative to `<store-entry-dir>` (treating `<store-entry-dir>` as
/// `<store-root>/<entry>`). Non-ELF files and symlinks are skipped safely.
pub fn relocate_store_entry_dir(store_entry_dir: &Path, mode: &RelocateMode) -> Result<ElfRelocateReceipt, RunError> {
    validate_mode(mode)?;
    if !store_entry_dir.is_dir() {
        return Err(RunError::Internal(format!(
            "relocate --dir target {} is not a directory",
            store_entry_dir.display()
        )));
    }

    let mut files = Vec::new();
    collect_regular_files_deterministic(store_entry_dir, &mut files)?;

    let entry_basename = store_entry_dir.file_name().and_then(|n| n.to_str());
    let entry_pkg_suffix = entry_basename.and_then(extract_store_package_suffix);
    let placeholder_ctx = entry_pkg_suffix.map(|pkg_suffix| RunpathPlaceholderContext {
        source_store: store_entry_dir.parent(),
        self_entry_basename: entry_basename,
        self_package_suffix: Some(pkg_suffix),
        self_entry_dir: Some(store_entry_dir),
    });

    let mut entries = Vec::new();
    let mut processed_files: usize = 0;
    let mut relocated_files: usize = 0;
    let mut skipped_non_elf: usize = 0;

    for file_path in files {
        if !sniff_elf_magic(&file_path)? {
            skipped_non_elf += 1;
            continue;
        }
        processed_files += 1;
        let per_file_mode = match mode {
            RelocateMode::Origin { origin_up_depth } => {
                let depth =
                    origin_up_depth.unwrap_or_else(|| compute_depth_inside_store_entry(store_entry_dir, &file_path));
                RelocateMode::Origin {
                    origin_up_depth: Some(depth),
                }
            }
            RelocateMode::Prefix { dest_store } => RelocateMode::Prefix {
                dest_store: dest_store.clone(),
            },
        };
        let (report, _witness) =
            relocate_elf64_file_with_context(&file_path, None, &per_file_mode, placeholder_ctx.as_ref())?;
        if report.changed {
            relocated_files += 1;
        }
        entries.push(report);
    }

    Ok(ElfRelocateReceipt {
        schema: ELF_RELOCATE_RECEIPT_SCHEMA_V1.to_string(),
        mode: mode.mode_name().to_string(),
        dest_store: mode.dest_store().map(str::to_string),
        target: store_entry_dir.to_path_buf(),
        processed_files,
        relocated_files,
        skipped_non_elf,
        entries,
    })
}

/// Unified entry point for `mantle elf make-relocatable` supporting either a
/// single ELF binary (`path`) or a store-entry directory (`dir`).
pub fn relocate_cli_target(
    path: Option<&Path>,
    dir: Option<&Path>,
    out_path: Option<&Path>,
    mode: &RelocateMode,
) -> Result<ElfRelocateReceipt, RunError> {
    match (path, dir) {
        (Some(file_path), None) => {
            let (report, _witness) = relocate_elf64_file(file_path, out_path, mode)?;
            let relocated_files = usize::from(report.changed);
            Ok(ElfRelocateReceipt {
                schema: ELF_RELOCATE_RECEIPT_SCHEMA_V1.to_string(),
                mode: mode.mode_name().to_string(),
                dest_store: mode.dest_store().map(str::to_string),
                target: out_path.unwrap_or(file_path).to_path_buf(),
                processed_files: 1,
                relocated_files,
                skipped_non_elf: 0,
                entries: vec![report],
            })
        }
        (None, Some(dir_path)) => {
            if out_path.is_some() {
                return Err(RunError::Build(
                    "--out cannot be combined with --dir (store-entry directory relocation operates in place)"
                        .to_string(),
                ));
            }
            relocate_store_entry_dir(dir_path, mode)
        }
        (Some(_), Some(_)) => Err(RunError::Build(
            "provide either a positional ELF <PATH> or --dir <STORE_ENTRY_DIR>, not both".to_string(),
        )),
        (None, None) => Err(RunError::Build(
            "make-relocatable requires either a positional ELF <PATH> or --dir <STORE_ENTRY_DIR>".to_string(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Internal ELF64 parser & rewriter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Elf64Phdr {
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

struct DynStrEntry {
    entry_idx: usize,
    str_off: usize,
    value: String,
}

struct DynamicLayout {
    dyn_off: usize,
    dyn_size: usize,
    strtab_off: usize,
    strtab_size: usize,
    strtab_entry_idx: usize,
    strsz_entry_idx: usize,
    runpath: Option<DynStrEntry>,
    rpath: Option<DynStrEntry>,
    needed: Vec<DynStrEntry>,
    other_str_offsets: Vec<usize>,
    symtab_vaddr: Option<u64>,
    syment_size: Option<usize>,
    hash_vaddr: Option<u64>,
    gnu_hash_vaddr: Option<u64>,
    verneed_vaddr: Option<u64>,
    verneed_num: Option<usize>,
    verdef_vaddr: Option<u64>,
    verdef_num: Option<usize>,
}

struct AppendedRelocationPlan<'a> {
    elf_class: ElfClass,
    arch: Elf64TargetArch,
    orig_phdrs: &'a [Elf64Phdr],
    orig_interp: Option<(usize, Elf64Phdr)>,
    new_interp: Option<&'a str>,
    dyn_info: Option<&'a DynamicLayout>,
    new_runpath: Option<&'a str>,
    new_rpath: Option<&'a str>,
    needed_updates: &'a [(usize, String)],
}

fn apply_appended_load_relocation(out: &mut Vec<u8>, plan: &AppendedRelocationPlan<'_>) -> Result<(), RunError> {
    let AppendedRelocationPlan {
        elf_class,
        arch,
        orig_phdrs,
        orig_interp,
        new_interp,
        dyn_info,
        new_runpath,
        new_rpath,
        needed_updates,
    } = *plan;
    let phdr_size = elf_class.phdr_size();
    let seg_align = min_page_align(arch);
    let new_phnum = orig_phdrs
        .len()
        .checked_add(1)
        .ok_or_else(|| RunError::Internal("program header count overflow".to_string()))?;
    if new_phnum > MAX_PROGRAMS || new_phnum > usize::from(u16::MAX) {
        return Err(RunError::Internal(format!("program header count {new_phnum} exceeds ELF64 limit")));
    }

    let mut max_vaddr_end: Option<u64> = None;
    for ph in orig_phdrs {
        if ph.p_type == PT_LOAD {
            let end = ph
                .p_vaddr
                .checked_add(ph.p_memsz)
                .ok_or_else(|| RunError::Internal("ELF64 PT_LOAD virtual address span overflow".to_string()))?;
            max_vaddr_end = Some(max_vaddr_end.map_or(end, |cur| cur.max(end)));
        }
    }
    let max_vaddr_end =
        max_vaddr_end.ok_or_else(|| RunError::Internal("ELF64 binary has no PT_LOAD segments".to_string()))?;

    // On Linux < 6.7 `fs/binfmt_elf.c`, appending a new file-backed PT_LOAD at a higher
    // virtual address advances `elf_bss` past any earlier `.bss` segment (`p_memsz > p_filesz`),
    // skipping anonymous `set_brk` mapping and `padzero` for the earlier `.bss`. Zero-materialize
    // every `.bss` PT_LOAD into a congruent zero-extended tail copy (`p_filesz = p_memsz`) before
    // placing the appended read-only PT_LOAD so every kernel version maps `.bss` cleanly via
    // `elf_map` without shifting unrelated segments or the section header table.
    let mut tail_cursor = out.len() as u64;
    let mut total_bss_gap: u64 = 0;
    let mut bss_relocs: Vec<(usize, Elf64Phdr, u64, u64)> = Vec::new();
    for (idx, ph) in orig_phdrs.iter().enumerate() {
        if ph.p_type == PT_LOAD && ph.p_memsz > ph.p_filesz {
            let bss_gap = ph.p_memsz - ph.p_filesz;
            total_bss_gap = total_bss_gap
                .checked_add(bss_gap)
                .ok_or_else(|| RunError::Internal("ELF64 PT_LOAD .bss size overflow".to_string()))?;
            if total_bss_gap > MAX_BSS_MATERIALIZE_BYTES {
                return Err(RunError::Internal(format!(
                    "ELF64 PT_LOAD .bss zero-materialization ({total_bss_gap} bytes) exceeds limit {MAX_BSS_MATERIALIZE_BYTES}"
                )));
            }
            let mat_align = if ph.p_align > 1 && ph.p_align <= MAX_PRESERVED_LOAD_ALIGN {
                ph.p_align.max(seg_align)
            } else {
                seg_align
            };
            let page_base = align_up_u64(tail_cursor, mat_align)?;
            let new_bss_off = page_base
                .checked_add(ph.p_vaddr % mat_align)
                .ok_or_else(|| RunError::Internal("relocated .bss segment file offset overflow".to_string()))?;
            tail_cursor = new_bss_off
                .checked_add(ph.p_memsz)
                .ok_or_else(|| RunError::Internal("relocated .bss segment end offset overflow".to_string()))?;
            bss_relocs.push((idx, *ph, new_bss_off, mat_align));
        }
    }

    let new_seg_off = align_up_u64(tail_cursor, seg_align)?;
    let new_seg_vaddr = align_up_u64(max_vaddr_end, seg_align)?;

    let phdr_table_size = (new_phnum as u64)
        .checked_mul(phdr_size as u64)
        .ok_or_else(|| RunError::Internal("program header table size overflow".to_string()))?;
    let mut cursor = align_up_u64(phdr_table_size, 16)?;

    let interp_placement = if let Some(s) = new_interp {
        let mut bytes = Vec::with_capacity(s.len() + 1);
        bytes.extend_from_slice(s.as_bytes());
        bytes.push(0);
        if bytes.len() > MAX_INTERP_BYTES {
            return Err(RunError::Internal(format!(
                "rewritten PT_INTERP exceeds maximum size ({} > {MAX_INTERP_BYTES})",
                bytes.len()
            )));
        }
        let rel = cursor;
        let next_cursor = cursor
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| RunError::Internal("appended segment cursor overflow".to_string()))?;
        cursor = align_up_u64(next_cursor, 16)?;
        Some((rel, bytes))
    } else {
        None
    };

    let mut new_runpath_off: Option<u64> = None;
    let mut new_rpath_off: Option<u64> = None;
    let mut new_needed_offs: Vec<(usize, u64)> = Vec::with_capacity(needed_updates.len());
    let mut dynstr_scrub_ranges: Vec<(usize, usize)> = Vec::new();

    let dynstr_placement = if new_runpath.is_some() || new_rpath.is_some() || !needed_updates.is_empty() {
        let d =
            dyn_info.ok_or_else(|| RunError::Internal("missing PT_DYNAMIC layout for .dynstr rewrite".to_string()))?;
        let orig_end = d
            .strtab_off
            .checked_add(d.strtab_size)
            .ok_or_else(|| RunError::Internal("DT_STRTAB end overflow".to_string()))?;
        if orig_end > out.len() {
            return Err(RunError::Internal("DT_STRTAB out of file bounds".to_string()));
        }
        dynstr_scrub_ranges = compute_safe_dynstr_scrub_ranges(
            out,
            elf_class,
            orig_phdrs,
            d,
            new_runpath.is_some(),
            new_rpath.is_some(),
            needed_updates,
        );
        let mut new_dynstr = out[d.strtab_off..orig_end].to_vec();
        for &(s, e) in &dynstr_scrub_ranges {
            new_dynstr[s..e].fill(0);
        }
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
            return Err(RunError::Internal(format!(
                "expanded .dynstr exceeds limit ({} > {MAX_DYNSTR_BYTES})",
                new_dynstr.len()
            )));
        }
        let rel = cursor;
        let next_cursor = cursor
            .checked_add(new_dynstr.len() as u64)
            .ok_or_else(|| RunError::Internal("appended segment .dynstr cursor overflow".to_string()))?;
        cursor = align_up_u64(next_cursor, 16)?;
        Some((rel, new_dynstr))
    } else {
        None
    };

    let new_seg_size = cursor;
    let total_len_u64 = elf_class.check_addr(
        new_seg_off
            .checked_add(new_seg_size)
            .ok_or_else(|| RunError::Internal("relocated ELF file size overflow".to_string()))?,
        "file size",
    )?;
    let total_len = usize::try_from(total_len_u64)
        .map_err(|_| RunError::Internal("relocated ELF file size exceeds addressable memory".to_string()))?;
    elf_class.check_addr(
        new_seg_vaddr
            .checked_add(new_seg_size)
            .ok_or_else(|| RunError::Internal("relocated ELF virtual address span overflow".to_string()))?,
        "virtual address span",
    )?;

    let mut updated_phdrs: Vec<Elf64Phdr> = orig_phdrs.to_vec();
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
            .ok_or_else(|| RunError::Internal("relocated PT_INTERP file offset overflow".to_string()))?;
        let interp_vaddr = new_seg_vaddr
            .checked_add(*interp_rel)
            .ok_or_else(|| RunError::Internal("relocated PT_INTERP virtual address overflow".to_string()))?;
        let interp_len = interp_bytes.len() as u64;
        let ph = &mut updated_phdrs[interp_idx];
        ph.p_offset = interp_off;
        ph.p_vaddr = interp_vaddr;
        ph.p_paddr = interp_vaddr;
        ph.p_filesz = interp_len;
        ph.p_memsz = interp_len;
        ph.p_align = 1;
        patch_interp_section_header(out, elf_class, orig_interp_ph.p_offset, interp_vaddr, interp_off, interp_len)?;
    }

    // Scrub replaced dead string bytes in-place BEFORE `.bss` zero-materialization copies any
    // segment bytes to the tail, so zero stale `/nix/store/...` strings survive anywhere in
    // either the old slots or relocated copies.
    if let (Some((_, orig_interp_ph)), Some(_)) = (orig_interp, &interp_placement) {
        scrub_dead_interp_in_place(out, elf_class, orig_phdrs, dyn_info, &orig_interp_ph);
    }
    if let Some(d) = dyn_info
        && !dynstr_scrub_ranges.is_empty()
    {
        scrub_dead_dynstr_in_place(out, elf_class, orig_phdrs, d, &dynstr_scrub_ranges);
    }

    out.resize(total_len, 0);

    let mut effective_dyn_off = dyn_info.map(|d| d.dyn_off);
    for &(bss_ph_idx, orig_bss_ph, new_bss_off, mat_align) in &bss_relocs {
        let src_off = usize::try_from(orig_bss_ph.p_offset)
            .map_err(|_| RunError::Internal("PT_LOAD .bss source offset overflow".to_string()))?;
        let src_len = usize::try_from(orig_bss_ph.p_filesz)
            .map_err(|_| RunError::Internal("PT_LOAD .bss source size overflow".to_string()))?;
        let dst_off = usize::try_from(new_bss_off)
            .map_err(|_| RunError::Internal("PT_LOAD .bss destination offset overflow".to_string()))?;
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
            .ok_or_else(|| RunError::Internal("PT_LOAD .bss vaddr span overflow".to_string()))?;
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
                        .ok_or_else(|| RunError::Internal("relocated phdr offset overflow".to_string()))?;
                    ph.p_offset = shifted_off;
                    if ph.p_type == PT_DYNAMIC {
                        effective_dyn_off = Some(
                            usize::try_from(shifted_off)
                                .map_err(|_| RunError::Internal("relocated PT_DYNAMIC offset overflow".to_string()))?,
                        );
                    }
                }
            }
        }
        patch_relocated_bss_section_headers(out, elf_class, &orig_bss_ph, new_bss_off)?;
    }

    updated_phdrs.push(Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: new_seg_off,
        p_vaddr: new_seg_vaddr,
        p_paddr: new_seg_vaddr,
        p_filesz: new_seg_size,
        p_memsz: new_seg_size,
        p_align: seg_align,
    });

    let seg_off_usize =
        usize::try_from(new_seg_off).map_err(|_| RunError::Internal("segment offset overflow".to_string()))?;
    for (idx, ph) in updated_phdrs.iter().enumerate() {
        write_phdr(out, elf_class, seg_off_usize + idx * phdr_size, ph)?;
    }

    if let Some((interp_rel, interp_bytes)) = &interp_placement {
        let interp_rel_usize = usize::try_from(*interp_rel)
            .map_err(|_| RunError::Internal("interp relative offset overflow".to_string()))?;
        let dst = seg_off_usize
            .checked_add(interp_rel_usize)
            .ok_or_else(|| RunError::Internal("interp write offset overflow".to_string()))?;
        out[dst..dst + interp_bytes.len()].copy_from_slice(interp_bytes);
    }

    if let (Some(d), Some((dynstr_rel, new_dynstr))) = (dyn_info, &dynstr_placement) {
        let dynstr_off = new_seg_off
            .checked_add(*dynstr_rel)
            .ok_or_else(|| RunError::Internal("relocated .dynstr file offset overflow".to_string()))?;
        let dynstr_vaddr = new_seg_vaddr
            .checked_add(*dynstr_rel)
            .ok_or_else(|| RunError::Internal("relocated .dynstr virtual address overflow".to_string()))?;
        let dst = usize::try_from(dynstr_off).map_err(|_| RunError::Internal("dynstr offset overflow".to_string()))?;
        out[dst..dst + new_dynstr.len()].copy_from_slice(new_dynstr);

        let target_dyn_off = effective_dyn_off.unwrap_or(d.dyn_off);
        write_dyn_val(out, elf_class, target_dyn_off, d.strtab_entry_idx, dynstr_vaddr)?;
        write_dyn_val(out, elf_class, target_dyn_off, d.strsz_entry_idx, new_dynstr.len() as u64)?;
        if let (Some(entry), Some(off)) = (&d.runpath, new_runpath_off) {
            write_dyn_val(out, elf_class, target_dyn_off, entry.entry_idx, off)?;
        }
        if let (Some(entry), Some(off)) = (&d.rpath, new_rpath_off) {
            write_dyn_val(out, elf_class, target_dyn_off, entry.entry_idx, off)?;
        }
        for (entry_idx, off) in &new_needed_offs {
            write_dyn_val(out, elf_class, target_dyn_off, *entry_idx, *off)?;
        }
        patch_dynstr_section_header(out, elf_class, dynstr_vaddr, dynstr_off, new_dynstr.len() as u64)?;
    }

    // Patch ELF header e_phoff and e_phnum.
    let new_phnum_u16 =
        u16::try_from(new_phnum).map_err(|_| RunError::Internal("new e_phnum exceeds u16".to_string()))?;
    elf_class.write_ehdr_ph(out, new_seg_off, new_phnum_u16)?;

    Ok(())
}

fn validate_mode(mode: &RelocateMode) -> Result<Option<String>, RunError> {
    match mode {
        RelocateMode::Origin { origin_up_depth } => {
            if let Some(depth) = origin_up_depth
                && *depth > MAX_REL_UP_DEPTH
            {
                return Err(RunError::Build(format!(
                    "--origin-up depth {depth} exceeds maximum bound {MAX_REL_UP_DEPTH}"
                )));
            }
            Ok(None)
        }
        RelocateMode::Prefix { dest_store } => {
            let trimmed = dest_store.trim_end_matches('/');
            if trimmed.is_empty() || !trimmed.starts_with('/') {
                return Err(RunError::Build(format!(
                    "--dest-store must be an absolute store path (got {dest_store:?})"
                )));
            }
            if is_forbidden_nix_store_path(trimmed) {
                return Err(RunError::Build(format!("--dest-store must not target /nix/store (got {dest_store:?})")));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

fn resolve_origin_up_depth(binary_path: &Path, store_entry_dir: Option<&Path>, mode: &RelocateMode) -> usize {
    if let RelocateMode::Origin {
        origin_up_depth: Some(explicit),
    } = mode
    {
        return *explicit;
    }
    if let Some(entry_dir) = store_entry_dir {
        return compute_depth_inside_store_entry(entry_dir, binary_path);
    }
    let path_str = binary_path.to_string_lossy();
    for prefix in ["/nix/store/", "/mantle/store/"] {
        if let Some(rest) = path_str.strip_prefix(prefix) {
            let rel = Path::new(rest);
            if let Some(parent) = rel.parent() {
                let depth = parent.components().filter(|c| matches!(c, Component::Normal(_))).count();
                if depth > 0 {
                    return depth;
                }
            }
        }
    }
    // Standard `<store>/<entry>/bin/<exe>` layout has depth 2 (`../..`).
    2
}

fn compute_depth_inside_store_entry(store_entry_dir: &Path, file_path: &Path) -> usize {
    if let Ok(rel) = file_path.strip_prefix(store_entry_dir)
        && let Some(parent) = rel.parent()
    {
        let inside = parent.components().filter(|c| matches!(c, Component::Normal(_))).count();
        return 1 + inside;
    }
    2
}

fn rewrite_single_path(
    value: &str,
    mode: &RelocateMode,
    origin_up_depth: usize,
    normalized_dest: Option<&str>,
) -> String {
    match mode {
        RelocateMode::Origin { .. } => {
            for prefix in ["/nix/store/", "/mantle/store/"] {
                if let Some(rest) = value.strip_prefix(prefix) {
                    if origin_up_depth == 0 {
                        return format!("$ORIGIN/{rest}");
                    }
                    let ups = "../".repeat(origin_up_depth);
                    return format!("$ORIGIN/{ups}{rest}");
                }
            }
            value.to_string()
        }
        RelocateMode::Prefix { .. } => {
            if let (Some(dest), Some(rest)) = (normalized_dest, value.strip_prefix("/nix/store/")) {
                return format!("{dest}/{rest}");
            }
            if let Some(dest) = normalized_dest
                && value == NIX_STORE_PREFIX
            {
                return dest.to_string();
            }
            value.to_string()
        }
    }
}

fn rewrite_colon_list(
    value: &str,
    mode: &RelocateMode,
    origin_up_depth: usize,
    normalized_dest: Option<&str>,
    placeholder_ctx: Option<&RunpathPlaceholderContext<'_>>,
) -> String {
    if value.is_empty() {
        return String::new();
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in value.split(':') {
        if part.is_empty() {
            continue;
        }
        let Some(rewritten) = rewrite_runpath_segment(part, mode, origin_up_depth, normalized_dest, placeholder_ctx)
        else {
            continue;
        };
        if seen.insert(rewritten.clone()) {
            out.push(rewritten);
        }
    }
    out.join(":")
}

fn rewrite_runpath_segment(
    part: &str,
    mode: &RelocateMode,
    origin_up_depth: usize,
    normalized_dest: Option<&str>,
    placeholder_ctx: Option<&RunpathPlaceholderContext<'_>>,
) -> Option<String> {
    if let Some(ctx) = placeholder_ctx {
        let source_store_str = ctx.source_store.and_then(|p| p.to_str()).map(|s| s.trim_end_matches('/'));
        if let Some((matched_store, pkg_suffix, clean_subpath)) =
            split_placeholder_segment(part, normalized_dest, source_store_str)
            && !placeholder_exists_in_source_store(matched_store, ctx.source_store, pkg_suffix)
        {
            return resolve_or_drop_placeholder(mode, origin_up_depth, normalized_dest, ctx, pkg_suffix, clean_subpath);
        }
        if is_dead_self_subpath_segment(part, ctx, normalized_dest, source_store_str) {
            return None;
        }
    }
    Some(rewrite_single_path(part, mode, origin_up_depth, normalized_dest))
}

fn is_dead_self_subpath_segment(
    part: &str,
    ctx: &RunpathPlaceholderContext<'_>,
    normalized_dest: Option<&str>,
    source_store: Option<&str>,
) -> bool {
    let Some(self_dir) = ctx.self_entry_dir else {
        return false;
    };
    let self_basename = ctx.self_entry_basename.or_else(|| {
        let name = self_dir.file_name()?.to_str()?;
        let suffix = extract_store_package_suffix(name)?;
        (ctx.self_package_suffix == Some(suffix)).then_some(name)
    });
    let Some(self_basename) = self_basename else {
        return false;
    };
    let Some(subpath) = split_self_entry_subpath(part, self_basename, normalized_dest, source_store) else {
        return false;
    };
    if !is_safe_relative_subpath(subpath) {
        return false;
    }
    // Fail-closed: drop ONLY when the current entry's own subdirectory does NOT exist on disk
    // in the source store entry (never follow symlinks, never drop external store dependencies).
    fs::symlink_metadata(self_dir.join(subpath)).is_err()
}

fn split_self_entry_subpath<'a>(
    part: &'a str,
    self_basename: &str,
    normalized_dest: Option<&str>,
    source_store: Option<&str>,
) -> Option<&'a str> {
    let candidates = [
        Some(NIX_STORE_PREFIX),
        Some("/mantle/store"),
        normalized_dest.filter(|s| !s.is_empty()),
        source_store.filter(|s| !s.is_empty()),
    ];
    for prefix in candidates.into_iter().flatten() {
        let Some(rest) = part.strip_prefix(prefix).and_then(|s| s.strip_prefix('/')) else {
            continue;
        };
        let Some(raw_subpath) = rest.strip_prefix(self_basename).and_then(|s| s.strip_prefix('/')) else {
            continue;
        };
        let clean_subpath = raw_subpath.trim_end_matches('/');
        if !clean_subpath.is_empty() {
            return Some(clean_subpath);
        }
    }
    None
}

fn split_placeholder_segment<'a>(
    part: &'a str,
    normalized_dest: Option<&str>,
    source_store: Option<&str>,
) -> Option<(&'a str, &'a str, Option<&'a str>)> {
    let candidates = [
        Some("/nix/store"),
        Some("/mantle/store"),
        normalized_dest.filter(|s| !s.is_empty()),
        source_store.filter(|s| !s.is_empty()),
    ];
    for prefix in candidates.into_iter().flatten() {
        let Some(rest) = part.strip_prefix(prefix).and_then(|s| s.strip_prefix('/')) else {
            continue;
        };
        if let Some((pkg_suffix, clean_subpath)) = parse_nixpkgs_ca_placeholder_rest(rest) {
            let matched = &part[..prefix.len()];
            return Some((matched, pkg_suffix, clean_subpath));
        }
    }
    None
}

fn placeholder_exists_in_source_store(matched_store: &str, source_store: Option<&Path>, pkg_suffix: &str) -> bool {
    let placeholder_entry = format!("{NIXPKGS_CA_PLACEHOLDER_HASH}-{pkg_suffix}");
    if fs::symlink_metadata(Path::new(matched_store).join(&placeholder_entry)).is_ok() {
        return true;
    }
    if let Some(src) = source_store
        && fs::symlink_metadata(src.join(&placeholder_entry)).is_ok()
    {
        return true;
    }
    if matched_store != NIX_STORE_PREFIX
        && fs::symlink_metadata(Path::new(NIX_STORE_PREFIX).join(&placeholder_entry)).is_ok()
    {
        return true;
    }
    false
}

fn resolve_or_drop_placeholder(
    mode: &RelocateMode,
    origin_up_depth: usize,
    normalized_dest: Option<&str>,
    ctx: &RunpathPlaceholderContext<'_>,
    pkg_suffix: &str,
    clean_subpath: Option<&str>,
) -> Option<String> {
    if let Some(sub) = clean_subpath
        && !is_safe_relative_subpath(sub)
    {
        return None;
    }
    if ctx.self_package_suffix != Some(pkg_suffix) {
        return None;
    }
    if !self_target_dir_exists(ctx, normalized_dest, clean_subpath) {
        return None;
    }
    match mode {
        RelocateMode::Prefix { .. } => {
            if let (Some(dest), Some(self_base)) = (normalized_dest, ctx.self_entry_basename) {
                Some(match clean_subpath {
                    Some(sub) => format!("{dest}/{self_base}/{sub}"),
                    None => format!("{dest}/{self_base}"),
                })
            } else {
                Some(format_origin_self_path(origin_up_depth.saturating_sub(1), clean_subpath))
            }
        }
        RelocateMode::Origin { .. } => Some(format_origin_self_path(origin_up_depth.saturating_sub(1), clean_subpath)),
    }
}

fn is_safe_relative_subpath(sub: &str) -> bool {
    if sub.is_empty() || sub.starts_with('/') || sub.contains('\0') || sub.contains('\\') {
        return false;
    }
    sub.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn self_target_dir_exists(
    ctx: &RunpathPlaceholderContext<'_>,
    normalized_dest: Option<&str>,
    clean_subpath: Option<&str>,
) -> bool {
    let candidate = if let Some(self_dir) = ctx.self_entry_dir {
        match clean_subpath {
            Some(sub) => self_dir.join(sub),
            None => self_dir.to_path_buf(),
        }
    } else if let (Some(dest), Some(self_base)) = (normalized_dest, ctx.self_entry_basename) {
        let base = Path::new(dest).join(self_base);
        match clean_subpath {
            Some(sub) => base.join(sub),
            None => base,
        }
    } else {
        return false;
    };
    fs::metadata(&candidate).map(|m| m.is_dir()).unwrap_or(false)
}

fn format_origin_self_path(self_up_depth: usize, clean_subpath: Option<&str>) -> String {
    if self_up_depth == 0 {
        return match clean_subpath {
            Some(sub) => format!("$ORIGIN/{sub}"),
            None => "$ORIGIN".to_string(),
        };
    }
    match clean_subpath {
        Some(sub) => format!("$ORIGIN/{}{sub}", "../".repeat(self_up_depth)),
        None => {
            let mut out = String::from("$ORIGIN");
            for _ in 0..self_up_depth {
                out.push_str("/..");
            }
            out
        }
    }
}

fn extract_store_package_suffix(entry_name: &str) -> Option<&str> {
    let (hash_part, suffix) = entry_name.split_once('-')?;
    if hash_part.len() != STORE_HASH_CHARS
        || !hash_part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || suffix.is_empty()
    {
        return None;
    }
    Some(suffix)
}

fn normalize_posix_path(raw: &str) -> String {
    let is_abs = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if is_abs {
                    let _ = parts.pop();
                } else if let Some(&last) = parts.last()
                    && last != ".."
                    && !last.starts_with('$')
                {
                    let _ = parts.pop();
                } else {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn is_forbidden_nix_store_path(raw: &str) -> bool {
    if raw.contains(NIX_STORE_PREFIX) {
        return true;
    }
    let norm = normalize_posix_path(raw);
    norm == NIX_STORE_PREFIX
        || norm.starts_with("/nix/store/")
        || norm.contains("/nix/store/")
        || norm.ends_with("/nix/store")
}

fn reject_nix_store_ref(field: &str, value: &str) -> Result<(), RunError> {
    if is_forbidden_nix_store_path(value) {
        return Err(RunError::Internal(format!(
            "ELF64 relocation verification failed: forbidden /nix/store/ reference remains in {field}: {value}"
        )));
    }
    Ok(())
}

fn reject_nix_store_colon_list(field: &str, value: &str) -> Result<(), RunError> {
    if value.contains(NIX_STORE_PREFIX) {
        return Err(RunError::Internal(format!(
            "ELF64 relocation verification failed: forbidden /nix/store/ reference remains in {field}: {value}"
        )));
    }
    for part in value.split(':') {
        if is_forbidden_nix_store_path(part) {
            return Err(RunError::Internal(format!(
                "ELF64 relocation verification failed: forbidden /nix/store/ reference remains in {field}: {value}"
            )));
        }
    }
    Ok(())
}

fn check_dynamic_strings_clean(dyn_strings: &DynamicStrings) -> Result<(), RunError> {
    let source = dyn_strings.source_table;
    if let Some(ref rp) = dyn_strings.runpath {
        reject_nix_store_colon_list(&format!("{source} DT_RUNPATH"), rp)?;
    }
    if let Some(ref rp) = dyn_strings.rpath {
        reject_nix_store_colon_list(&format!("{source} DT_RPATH"), rp)?;
    }
    for needed in &dyn_strings.needed {
        reject_nix_store_ref(&format!("{source} DT_NEEDED"), needed)?;
    }
    Ok(())
}

fn validate_elf64_le_supported_arch(bytes: &[u8]) -> Result<(ElfClass, Elf64TargetArch), RunError> {
    if bytes.len() < ELF32_EHDR_SIZE {
        return Err(RunError::Internal("ELF image truncated before 52-byte ELF header".to_string()));
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err(RunError::Internal("not an ELF binary (invalid magic)".to_string()));
    }
    let elf_class = match bytes[4] {
        ELFCLASS32 => ElfClass::Elf32,
        ELFCLASS64 => ElfClass::Elf64,
        other => {
            return Err(RunError::Internal(format!(
                "unsupported ELF class {other} (expected ELFCLASS32=1 or ELFCLASS64=2)"
            )));
        }
    };
    if bytes.len() < elf_class.ehdr_size() {
        return Err(RunError::Internal(format!("ELF image truncated before {}-byte header", elf_class.ehdr_size())));
    }
    if bytes[5] != ELFDATA2LSB {
        return Err(RunError::Internal(format!("unsupported ELF endianness {} (expected little-endian)", bytes[5])));
    }
    let e_type = read_u16_le(bytes, 16);
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(RunError::Internal(format!(
            "unsupported ELF object type {e_type} (expected ET_EXEC=2 or ET_DYN=3)"
        )));
    }
    let e_machine = read_u16_le(bytes, 18);
    match (elf_class, e_machine) {
        (ElfClass::Elf64, EM_X86_64) => Ok((ElfClass::Elf64, Elf64TargetArch::X86_64)),
        (ElfClass::Elf64, EM_AARCH64) => Ok((ElfClass::Elf64, Elf64TargetArch::Aarch64)),
        (ElfClass::Elf32, EM_386) => Ok((ElfClass::Elf32, Elf64TargetArch::X86_64)),
        (ElfClass::Elf64, other) => Err(RunError::Internal(format!(
            "unsupported ELF64 machine architecture {other} (expected EM_X86_64=62 or EM_AARCH64=183)"
        ))),
        (ElfClass::Elf32, other) => {
            Err(RunError::Internal(format!("unsupported ELF32 machine architecture {other} (expected EM_386=3)")))
        }
    }
}

fn validate_load_segments(elf_bytes: &[u8], phdrs: &[Elf64Phdr], arch: Elf64TargetArch) -> Result<(), RunError> {
    let page_align = min_page_align(arch);
    let mut load_count: usize = 0;
    // (vaddr, vaddr_end, offset, filesz, p_align)
    let mut load_spans: Vec<(u64, u64, u64, u64, u64)> = Vec::new();

    for ph in phdrs {
        if ph.p_type != PT_LOAD {
            continue;
        }
        load_count += 1;
        if ph.p_filesz > ph.p_memsz {
            return Err(RunError::Internal(format!(
                "ELF64 PT_LOAD p_filesz ({}) > p_memsz ({})",
                ph.p_filesz, ph.p_memsz
            )));
        }
        let file_end = ph
            .p_offset
            .checked_add(ph.p_filesz)
            .ok_or_else(|| RunError::Internal("ELF64 PT_LOAD file span overflow".to_string()))?;
        if file_end > elf_bytes.len() as u64 {
            return Err(RunError::Internal(format!(
                "ELF64 PT_LOAD exceeds file size ({file_end} > {})",
                elf_bytes.len()
            )));
        }
        let vaddr_end = ph
            .p_vaddr
            .checked_add(ph.p_memsz)
            .ok_or_else(|| RunError::Internal("ELF64 PT_LOAD virtual address span overflow".to_string()))?;
        if ph.p_align > 1 {
            if !ph.p_align.is_power_of_two() {
                return Err(RunError::Internal(format!(
                    "ELF64 PT_LOAD has non-power-of-two p_align ({:#x})",
                    ph.p_align
                )));
            }
            if (ph.p_vaddr % ph.p_align) != (ph.p_offset % ph.p_align) {
                return Err(RunError::Internal(format!(
                    "ELF64 PT_LOAD violates p_vaddr % p_align == p_offset % p_align (vaddr={:#x}, offset={:#x}, align={:#x})",
                    ph.p_vaddr, ph.p_offset, ph.p_align
                )));
            }
            if (ph.p_vaddr % 0x1000) != (ph.p_offset % 0x1000) {
                return Err(RunError::Internal(format!(
                    "ELF64 PT_LOAD violates 4KiB page congruence (vaddr={:#x}, offset={:#x})",
                    ph.p_vaddr, ph.p_offset
                )));
            }
        } else if (ph.p_vaddr % page_align) != (ph.p_offset % page_align) {
            return Err(RunError::Internal(format!(
                "ELF64 PT_LOAD violates page congruence (vaddr={:#x}, offset={:#x}, page_align={:#x})",
                ph.p_vaddr, ph.p_offset, page_align
            )));
        }
        if ph.p_memsz > 0 {
            let _ = align_up_u64(vaddr_end, 0x1000)?;
            load_spans.push((ph.p_vaddr, vaddr_end, ph.p_offset, ph.p_filesz, ph.p_align));
        }
    }

    if load_count == 0 {
        return Err(RunError::Internal("ELF64 binary has no PT_LOAD segments".to_string()));
    }

    load_spans.sort_unstable_by_key(|&(start, end, _, _, _)| (start, end));
    for pair in load_spans.windows(2) {
        let (a_start, a_end, a_off, a_filesz, a_align) = pair[0];
        let (b_start, b_end, b_off, b_filesz, b_align) = pair[1];
        if b_start < a_end {
            return Err(RunError::Internal(format!(
                "ELF64 PT_LOAD segments overlap in virtual address space ([{a_start:#x}, {a_end:#x}) vs [{b_start:#x}, {b_end:#x}))"
            )));
        }
        let check_page = if arch == Elf64TargetArch::Aarch64
            && (a_align <= 1 || a_align >= page_align)
            && (b_align <= 1 || b_align >= page_align)
        {
            page_align
        } else {
            0x1000
        };
        let a_pend = align_up_u64(a_end, check_page)?;
        let b_pstart = b_start - (b_start % check_page);
        if b_pstart < a_pend {
            let a_slide = a_start.wrapping_sub(a_off);
            let b_slide = b_start.wrapping_sub(b_off);
            let a_has_bss = a_end - a_start != a_filesz;
            let b_has_bss = b_end - b_start != b_filesz;
            if a_slide != b_slide || a_has_bss || b_has_bss {
                return Err(RunError::Internal(format!(
                    "ELF64 PT_LOAD segments conflict on shared virtual page ([{a_start:#x}, {a_end:#x}) vs [{b_start:#x}, {b_end:#x}))"
                )));
            }
        }
    }

    Ok(())
}

fn parse_program_headers(bytes: &[u8], elf_class: ElfClass) -> Result<Vec<Elf64Phdr>, RunError> {
    let ehdr_size = elf_class.ehdr_size();
    let phdr_size = elf_class.phdr_size();
    let (phoff_u64, phentsize, phnum) = elf_class.read_ehdr_ph_fields(bytes);
    if phoff_u64 != 0 && phoff_u64 < ehdr_size as u64 {
        return Err(RunError::Internal(format!("ELF program header table offset {phoff_u64} overlaps ELF header")));
    }
    let phoff = usize::try_from(phoff_u64).map_err(|_| RunError::Internal("ELF e_phoff overflow".to_string()))?;
    if phnum == 0 {
        if phoff != 0 {
            return Err(RunError::Internal(format!("ELF header has non-zero e_phoff ({phoff}) with e_phnum == 0")));
        }
        return Ok(Vec::new());
    }
    if phoff == 0 {
        return Err(RunError::Internal(format!("ELF header has e_phnum == {phnum} with e_phoff == 0")));
    }
    if phentsize != phdr_size || phnum > MAX_PROGRAMS {
        return Err(RunError::Internal(format!(
            "invalid ELF program header table (phentsize={phentsize}, phnum={phnum})"
        )));
    }
    let ph_end = phoff
        .checked_add(phnum.saturating_mul(phdr_size))
        .ok_or_else(|| RunError::Internal("program header table overflow".to_string()))?;
    if ph_end > bytes.len() {
        return Err(RunError::Internal("ELF program header table truncated".to_string()));
    }
    let mut phdrs = Vec::with_capacity(phnum);
    for idx in 0..phnum {
        let base = phoff + idx * phdr_size;
        let ph = match elf_class {
            ElfClass::Elf32 => Elf64Phdr {
                p_type: read_u32_le(bytes, base),
                p_offset: u64::from(read_u32_le(bytes, base + 4)),
                p_vaddr: u64::from(read_u32_le(bytes, base + 8)),
                p_paddr: u64::from(read_u32_le(bytes, base + 12)),
                p_filesz: u64::from(read_u32_le(bytes, base + 16)),
                p_memsz: u64::from(read_u32_le(bytes, base + 20)),
                p_flags: read_u32_le(bytes, base + 24),
                p_align: u64::from(read_u32_le(bytes, base + 28)),
            },
            ElfClass::Elf64 => Elf64Phdr {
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

fn write_phdr(bytes: &mut [u8], elf_class: ElfClass, base: usize, ph: &Elf64Phdr) -> Result<(), RunError> {
    match elf_class {
        ElfClass::Elf32 => {
            write_u32_le(bytes, base, ph.p_type);
            write_u32_le(
                bytes,
                base + 4,
                u32::try_from(ph.p_offset).map_err(|_| RunError::Internal("ELF32 p_offset exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 8,
                u32::try_from(ph.p_vaddr).map_err(|_| RunError::Internal("ELF32 p_vaddr exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 12,
                u32::try_from(ph.p_paddr).map_err(|_| RunError::Internal("ELF32 p_paddr exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 16,
                u32::try_from(ph.p_filesz).map_err(|_| RunError::Internal("ELF32 p_filesz exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 20,
                u32::try_from(ph.p_memsz).map_err(|_| RunError::Internal("ELF32 p_memsz exceeds u32".to_string()))?,
            );
            write_u32_le(bytes, base + 24, ph.p_flags);
            write_u32_le(
                bytes,
                base + 28,
                u32::try_from(ph.p_align).map_err(|_| RunError::Internal("ELF32 p_align exceeds u32".to_string()))?,
            );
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

fn find_interp_phdr(phdrs: &[Elf64Phdr]) -> Result<Option<(usize, Elf64Phdr)>, RunError> {
    let mut found: Option<(usize, Elf64Phdr)> = None;
    for (idx, ph) in phdrs.iter().enumerate() {
        if ph.p_type == PT_INTERP {
            if found.is_some() {
                return Err(RunError::Internal("ELF binary contains duplicate PT_INTERP program headers".to_string()));
            }
            found = Some((idx, *ph));
        }
    }
    Ok(found)
}

fn read_interp_string(bytes: &[u8], ph: &Elf64Phdr, elf_class: ElfClass) -> Result<String, RunError> {
    let off = usize::try_from(ph.p_offset).map_err(|_| RunError::Internal("PT_INTERP offset overflow".to_string()))?;
    let sz = usize::try_from(ph.p_filesz).map_err(|_| RunError::Internal("PT_INTERP size overflow".to_string()))?;
    if sz == 0 || sz > MAX_INTERP_BYTES {
        return Err(RunError::Internal(format!("invalid PT_INTERP length {sz}")));
    }
    let end = off.checked_add(sz).ok_or_else(|| RunError::Internal("PT_INTERP span overflow".to_string()))?;
    if end > bytes.len() {
        return Err(RunError::Internal("PT_INTERP truncated".to_string()));
    }
    if off < elf_class.ehdr_size() {
        return Err(RunError::Internal("PT_INTERP overlaps ELF header".to_string()));
    }
    let (phoff_u64, _, phnum) = elf_class.read_ehdr_ph_fields(bytes);
    let phoff = usize::try_from(phoff_u64).unwrap_or(usize::MAX);
    if phoff != 0 && phnum != 0 {
        let ph_end = phoff
            .checked_add(phnum.saturating_mul(elf_class.phdr_size()))
            .ok_or_else(|| RunError::Internal("program header table overflow".to_string()))?;
        if off < ph_end && phoff < end {
            return Err(RunError::Internal("PT_INTERP overlaps ELF program header table".to_string()));
        }
    }
    let raw = &bytes[off..end];
    let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8(raw[..nul_pos].to_vec())
        .map_err(|_| RunError::Internal("PT_INTERP contains non-UTF-8 bytes".to_string()))
}

fn extract_interp_from_phdrs(
    bytes: &[u8],
    phdrs: &[Elf64Phdr],
    elf_class: ElfClass,
) -> Result<Option<String>, RunError> {
    match find_interp_phdr(phdrs)? {
        Some((_, ph)) => read_interp_string(bytes, &ph, elf_class).map(Some),
        None => Ok(None),
    }
}

fn map_vaddr_range_to_offset(phdrs: &[Elf64Phdr], vaddr: u64, len: u64) -> Option<usize> {
    let req_end = vaddr.checked_add(len)?;
    let mut matched: Option<usize> = None;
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
    other_str_offsets: Vec<usize>,
    symtab_vaddr: Option<u64>,
    syment_size: Option<usize>,
    hash_vaddr: Option<u64>,
    gnu_hash_vaddr: Option<u64>,
    verneed_vaddr: Option<u64>,
    verneed_num: Option<usize>,
    verdef_vaddr: Option<u64>,
    verdef_num: Option<usize>,
    non_null_entries: usize,
}

fn scan_dynamic_table(
    dyn_slice: &[u8],
    elf_class: ElfClass,
    source_table: &'static str,
) -> Result<RawDynamicEntries, RunError> {
    let mut strtab: Option<(usize, u64)> = None;
    let mut strsz: Option<(usize, usize)> = None;
    let mut runpath: Option<(usize, usize)> = None;
    let mut rpath: Option<(usize, usize)> = None;
    let mut needed: Vec<(usize, usize)> = Vec::new();
    let mut other_str_offsets: Vec<usize> = Vec::new();
    let mut symtab_vaddr: Option<u64> = None;
    let mut syment_size: Option<usize> = None;
    let mut hash_vaddr: Option<u64> = None;
    let mut gnu_hash_vaddr: Option<u64> = None;
    let mut verneed_vaddr: Option<u64> = None;
    let mut verneed_num: Option<usize> = None;
    let mut verdef_vaddr: Option<u64> = None;
    let mut verdef_num: Option<usize> = None;
    let mut non_null_entries: usize = 0;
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
            return Err(RunError::Internal(format!(
                "ELF64 {source_table} reached {MAX_DYNAMIC_ENTRIES} entries without DT_NULL terminator"
            )));
        }
        match tag {
            DT_STRTAB => {
                if strtab.is_some() {
                    return Err(RunError::Internal(format!("ELF64 {source_table} contains duplicate DT_STRTAB")));
                }
                strtab = Some((idx, val));
            }
            DT_STRSZ => {
                if strsz.is_some() {
                    return Err(RunError::Internal(format!("ELF64 {source_table} contains duplicate DT_STRSZ")));
                }
                let sz = usize::try_from(val)
                    .map_err(|_| RunError::Internal(format!("{source_table} DT_STRSZ overflow")))?;
                strsz = Some((idx, sz));
            }
            DT_RUNPATH => {
                if runpath.is_some() {
                    return Err(RunError::Internal(format!("ELF64 {source_table} contains duplicate DT_RUNPATH")));
                }
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal(format!("{source_table} DT_RUNPATH offset overflow")))?;
                runpath = Some((idx, off));
            }
            DT_RPATH => {
                if rpath.is_some() {
                    return Err(RunError::Internal(format!("ELF64 {source_table} contains duplicate DT_RPATH")));
                }
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal(format!("{source_table} DT_RPATH offset overflow")))?;
                rpath = Some((idx, off));
            }
            DT_NEEDED => {
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal(format!("{source_table} DT_NEEDED offset overflow")))?;
                needed.push((idx, off));
            }
            DT_SONAME | DT_AUXILIARY | DT_FILTER | DT_CONFIG | DT_DEPAUDIT | DT_AUDIT => {
                if let Ok(off) = usize::try_from(val) {
                    other_str_offsets.push(off);
                }
            }
            DT_SYMTAB => symtab_vaddr = Some(val),
            DT_SYMENT => syment_size = usize::try_from(val).ok(),
            DT_HASH => hash_vaddr = Some(val),
            DT_GNU_HASH => gnu_hash_vaddr = Some(val),
            DT_VERNEED => verneed_vaddr = Some(val),
            DT_VERNEEDNUM => verneed_num = usize::try_from(val).ok(),
            DT_VERDEF => verdef_vaddr = Some(val),
            DT_VERDEFNUM => verdef_num = usize::try_from(val).ok(),
            _ => {}
        }
    }

    if !saw_dt_null {
        return Err(RunError::Internal(format!("ELF64 {source_table} missing DT_NULL terminator")));
    }

    Ok(RawDynamicEntries {
        strtab,
        strsz,
        runpath,
        rpath,
        needed,
        other_str_offsets,
        symtab_vaddr,
        syment_size,
        hash_vaddr,
        gnu_hash_vaddr,
        verneed_vaddr,
        verneed_num,
        verdef_vaddr,
        verdef_num,
        non_null_entries,
    })
}

fn require_strtab_pair(
    raw: &RawDynamicEntries,
    source_table: &'static str,
) -> Result<Option<((usize, u64), (usize, usize))>, RunError> {
    let has_string_ref = raw.runpath.is_some() || raw.rpath.is_some() || !raw.needed.is_empty();
    match (raw.strtab, raw.strsz) {
        (Some(st), Some(sz)) => Ok(Some((st, sz))),
        (None, None) if !has_string_ref && raw.non_null_entries == 0 => Ok(None),
        (Some(_), None) => {
            Err(RunError::Internal(format!("ELF64 {source_table} specifies DT_STRTAB without DT_STRSZ")))
        }
        (None, Some(_)) => {
            Err(RunError::Internal(format!("ELF64 {source_table} specifies DT_STRSZ without DT_STRTAB")))
        }
        (None, None) => Err(RunError::Internal(format!(
            "ELF64 {source_table} contains dynamic entries without DT_STRTAB and DT_STRSZ"
        ))),
    }
}

fn parse_dynamic_layout(
    bytes: &[u8],
    phdrs: &[Elf64Phdr],
    elf_class: ElfClass,
) -> Result<Option<DynamicLayout>, RunError> {
    let mut dyn_ph: Option<Elf64Phdr> = None;
    for ph in phdrs {
        if ph.p_type == PT_DYNAMIC {
            if dyn_ph.is_some() {
                return Err(RunError::Internal("ELF binary contains duplicate PT_DYNAMIC program headers".to_string()));
            }
            dyn_ph = Some(*ph);
        }
    }
    let Some(dyn_ph) = dyn_ph else {
        return Ok(None);
    };
    let dyn_off =
        usize::try_from(dyn_ph.p_offset).map_err(|_| RunError::Internal("PT_DYNAMIC offset overflow".to_string()))?;
    let dyn_size =
        usize::try_from(dyn_ph.p_filesz).map_err(|_| RunError::Internal("PT_DYNAMIC size overflow".to_string()))?;
    let dyn_end = dyn_off
        .checked_add(dyn_size)
        .ok_or_else(|| RunError::Internal("PT_DYNAMIC span overflow".to_string()))?;
    if dyn_end > bytes.len() {
        return Err(RunError::Internal("PT_DYNAMIC truncated".to_string()));
    }
    if dyn_ph.p_filesz == 0 {
        return Err(RunError::Internal("ELF PT_DYNAMIC has zero p_filesz (missing DT_NULL)".to_string()));
    }
    let mapped_dyn_off = map_vaddr_range_to_offset(phdrs, dyn_ph.p_vaddr, dyn_ph.p_filesz).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF PT_DYNAMIC range [{:#x}, +{:#x}) does not map inside a single PT_LOAD",
            dyn_ph.p_vaddr, dyn_ph.p_filesz
        ))
    })?;
    if mapped_dyn_off != dyn_off {
        return Err(RunError::Internal(format!(
            "ELF PT_DYNAMIC file offset ({dyn_off:#x}) disagrees with PT_LOAD vaddr mapping ({mapped_dyn_off:#x})"
        )));
    }

    let dyn_slice = &bytes[dyn_off..dyn_end];
    let raw = scan_dynamic_table(dyn_slice, elf_class, "PT_DYNAMIC")?;
    let Some(((strtab_entry_idx, vaddr), (strsz_entry_idx, strtab_size))) = require_strtab_pair(&raw, "PT_DYNAMIC")?
    else {
        return Ok(None);
    };

    if strtab_size > MAX_DYNSTR_BYTES {
        return Err(RunError::Internal(format!("DT_STRSZ ({strtab_size}) exceeds limit {MAX_DYNSTR_BYTES}")));
    }

    let strtab_off = map_vaddr_range_to_offset(phdrs, vaddr, strtab_size as u64).ok_or_else(|| {
        RunError::Internal(format!(
            "unable to map DT_STRTAB range [{vaddr:#x}, +{strtab_size:#x}) through a single PT_LOAD"
        ))
    })?;
    let strtab_end = strtab_off
        .checked_add(strtab_size)
        .ok_or_else(|| RunError::Internal("DT_STRTAB end overflow".to_string()))?;
    if strtab_end > bytes.len() {
        return Err(RunError::Internal("DT_STRTAB truncated".to_string()));
    }
    let strtab = &bytes[strtab_off..strtab_end];

    let runpath = match raw.runpath {
        Some((entry_idx, str_off)) => Some(DynStrEntry {
            entry_idx,
            str_off,
            value: read_c_string(strtab, str_off)?,
        }),
        None => None,
    };
    let rpath = match raw.rpath {
        Some((entry_idx, str_off)) => Some(DynStrEntry {
            entry_idx,
            str_off,
            value: read_c_string(strtab, str_off)?,
        }),
        None => None,
    };
    let mut needed = Vec::with_capacity(raw.needed.len());
    for (entry_idx, str_off) in raw.needed {
        needed.push(DynStrEntry {
            entry_idx,
            str_off,
            value: read_c_string(strtab, str_off)?,
        });
    }

    Ok(Some(DynamicLayout {
        dyn_off,
        dyn_size,
        strtab_off,
        strtab_size,
        strtab_entry_idx,
        strsz_entry_idx,
        runpath,
        rpath,
        needed,
        other_str_offsets: raw.other_str_offsets,
        symtab_vaddr: raw.symtab_vaddr,
        syment_size: raw.syment_size,
        hash_vaddr: raw.hash_vaddr,
        gnu_hash_vaddr: raw.gnu_hash_vaddr,
        verneed_vaddr: raw.verneed_vaddr,
        verneed_num: raw.verneed_num,
        verdef_vaddr: raw.verdef_vaddr,
        verdef_num: raw.verdef_num,
    }))
}

fn extract_dynamic_from_phdrs(
    bytes: &[u8],
    phdrs: &[Elf64Phdr],
    elf_class: ElfClass,
) -> Result<DynamicStrings, RunError> {
    let Some(layout) = parse_dynamic_layout(bytes, phdrs, elf_class)? else {
        return Ok(DynamicStrings {
            source_table: "PT_DYNAMIC",
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        });
    };
    let _ = layout.dyn_size;
    Ok(DynamicStrings {
        source_table: "PT_DYNAMIC",
        needed: layout.needed.into_iter().map(|e| e.value).collect(),
        runpath: layout.runpath.map(|e| e.value),
        rpath: layout.rpath.map(|e| e.value),
    })
}

fn read_shdr_entsize(bytes: &[u8], elf_class: ElfClass, base: usize) -> u64 {
    match elf_class {
        ElfClass::Elf32 => u64::from(read_u32_le(bytes, base + 36)),
        ElfClass::Elf64 => read_u64_le(bytes, base + 56),
    }
}

fn spans_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn is_safe_in_place_scrub_span(
    bytes: &[u8],
    elf_class: ElfClass,
    orig_phdrs: &[Elf64Phdr],
    dyn_info: Option<&DynamicLayout>,
    start: usize,
    end: usize,
) -> bool {
    if start >= end || end > bytes.len() {
        return false;
    }
    if start < elf_class.ehdr_size() {
        return false;
    }
    let (phoff_u64, phentsize, phnum) = elf_class.read_ehdr_ph_fields(bytes);
    if phoff_u64 != 0 && phnum != 0 {
        let Ok(phoff) = usize::try_from(phoff_u64) else {
            return false;
        };
        let Some(ph_end) = phoff.checked_add(phnum.saturating_mul(phentsize.max(elf_class.phdr_size()))) else {
            return false;
        };
        if spans_overlap(start, end, phoff, ph_end) {
            return false;
        }
    }
    let _ = orig_phdrs;
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    if shoff_u64 != 0 && shnum != 0 {
        let Ok(shoff) = usize::try_from(shoff_u64) else {
            return false;
        };
        let Some(sh_end) = shoff.checked_add(shnum.saturating_mul(shentsize.max(elf_class.shdr_size()))) else {
            return false;
        };
        if spans_overlap(start, end, shoff, sh_end) {
            return false;
        }
    }
    if let Some(d) = dyn_info {
        let Some(dyn_end) = d.dyn_off.checked_add(d.dyn_size) else {
            return false;
        };
        if spans_overlap(start, end, d.dyn_off, dyn_end) {
            return false;
        }
    }
    true
}

fn scrub_dead_interp_in_place(
    out: &mut [u8],
    elf_class: ElfClass,
    orig_phdrs: &[Elf64Phdr],
    dyn_info: Option<&DynamicLayout>,
    orig_interp_ph: &Elf64Phdr,
) {
    let Ok(off) = usize::try_from(orig_interp_ph.p_offset) else {
        return;
    };
    let Ok(sz) = usize::try_from(orig_interp_ph.p_filesz) else {
        return;
    };
    let Some(end) = off.checked_add(sz) else {
        return;
    };
    if end > out.len() {
        return;
    }
    let raw = &out[off..end];
    let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let scrub_end = off + nul_pos;
    if scrub_end <= off {
        return;
    }
    if let Some(d) = dyn_info
        && let Some(strtab_end) = d.strtab_off.checked_add(d.strtab_size)
        && spans_overlap(off, scrub_end, d.strtab_off, strtab_end)
    {
        return;
    }
    if is_safe_in_place_scrub_span(out, elf_class, orig_phdrs, dyn_info, off, scrub_end) {
        out[off..scrub_end].fill(0);
    }
}

fn scrub_dead_dynstr_in_place(
    out: &mut [u8],
    elf_class: ElfClass,
    orig_phdrs: &[Elf64Phdr],
    d: &DynamicLayout,
    scrub_ranges: &[(usize, usize)],
) {
    for &(rel_start, rel_end) in scrub_ranges {
        let Some(file_start) = d.strtab_off.checked_add(rel_start) else {
            continue;
        };
        let Some(file_end) = d.strtab_off.checked_add(rel_end) else {
            continue;
        };
        if is_safe_in_place_scrub_span(out, elf_class, orig_phdrs, Some(d), file_start, file_end) {
            out[file_start..file_end].fill(0);
        }
    }
}

fn compute_safe_dynstr_scrub_ranges(
    bytes: &[u8],
    elf_class: ElfClass,
    phdrs: &[Elf64Phdr],
    d: &DynamicLayout,
    runpath_replaced: bool,
    rpath_replaced: bool,
    needed_updates: &[(usize, String)],
) -> Vec<(usize, usize)> {
    let Some(orig_end) = d.strtab_off.checked_add(d.strtab_size) else {
        return Vec::new();
    };
    let Some(orig_dynstr) = bytes.get(d.strtab_off..orig_end) else {
        return Vec::new();
    };
    let Some(live) =
        collect_live_dynstr_offsets(bytes, elf_class, phdrs, d, runpath_replaced, rpath_replaced, needed_updates)
    else {
        return Vec::new();
    };

    let mut dead_entries: Vec<(usize, usize)> = Vec::new();
    if runpath_replaced && let Some(ref entry) = d.runpath {
        dead_entries.push((entry.str_off, entry.value.len()));
    }
    if rpath_replaced && let Some(ref entry) = d.rpath {
        dead_entries.push((entry.str_off, entry.value.len()));
    }
    let rewritten_needed: BTreeSet<usize> = needed_updates.iter().map(|(idx, _)| *idx).collect();
    for entry in &d.needed {
        if rewritten_needed.contains(&entry.entry_idx) {
            dead_entries.push((entry.str_off, entry.value.len()));
        }
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (str_off, str_len) in dead_entries {
        if str_len == 0 || str_off == 0 {
            continue;
        }
        let Some(str_end) = str_off.checked_add(str_len) else {
            continue;
        };
        if str_end >= orig_dynstr.len() {
            continue;
        }
        // Only scrub strings bounded immediately before and after by NUL bytes so we never
        // truncate an earlier string that tail-merges this slice as a suffix.
        if orig_dynstr[str_off - 1] != 0 || orig_dynstr[str_end] != 0 {
            continue;
        }
        // If any live `.dynsym` / `DT_*` / `.gnu.version_*` entry points to a tail-merged suffix
        // inside `[str_off..str_end)`, stop scrubbing right before that earliest live offset.
        let scrub_end = live.range(str_off..str_end).next().copied().unwrap_or(str_end);
        if scrub_end > str_off {
            ranges.push((str_off, scrub_end));
        }
    }
    ranges
}

fn collect_live_dynstr_offsets(
    bytes: &[u8],
    elf_class: ElfClass,
    phdrs: &[Elf64Phdr],
    d: &DynamicLayout,
    runpath_replaced: bool,
    rpath_replaced: bool,
    needed_updates: &[(usize, String)],
) -> Option<BTreeSet<usize>> {
    let mut live: BTreeSet<usize> = BTreeSet::new();
    live.insert(0);
    for &off in &d.other_str_offsets {
        live.insert(off);
    }
    if !runpath_replaced && let Some(ref entry) = d.runpath {
        live.insert(entry.str_off);
    }
    if !rpath_replaced && let Some(ref entry) = d.rpath {
        live.insert(entry.str_off);
    }
    let rewritten_needed: BTreeSet<usize> = needed_updates.iter().map(|(idx, _)| *idx).collect();
    for entry in &d.needed {
        if !rewritten_needed.contains(&entry.entry_idx) {
            live.insert(entry.str_off);
        }
    }

    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    if shnum > 0 {
        let shoff = usize::try_from(shoff_u64).ok()?;
        if shoff < ehdr_size || shentsize != shdr_size || shnum > MAX_SECTIONS {
            return None;
        }
        let sh_end = shoff.checked_add(shnum.checked_mul(shdr_size)?)?;
        if sh_end > bytes.len() {
            return None;
        }

        let mut dynstr_sh_idx: Option<usize> = None;
        for idx in 0..shnum {
            let base = shoff + idx * shdr_size;
            let (sh_type, _, _, _, sh_link) = read_shdr_fields(bytes, elf_class, base);
            if sh_type == SHT_DYNAMIC {
                dynstr_sh_idx = Some(usize::try_from(sh_link).ok()?);
                break;
            }
        }
        let dynstr_idx = dynstr_sh_idx?;
        if dynstr_idx >= shnum {
            return None;
        }
        let str_base = shoff + dynstr_idx * shdr_size;
        let (str_type, _, str_off, str_size, _) = read_shdr_fields(bytes, elf_class, str_base);
        if str_type != SHT_STRTAB || str_off != d.strtab_off as u64 || str_size != d.strtab_size as u64 {
            return None;
        }

        for idx in 0..shnum {
            let base = shoff + idx * shdr_size;
            let (sh_type, _, sh_offset_u64, sh_size_u64, sh_link) = read_shdr_fields(bytes, elf_class, base);
            if usize::try_from(sh_link).ok() != Some(dynstr_idx) {
                continue;
            }
            match sh_type {
                SHT_DYNAMIC => {}
                SHT_DYNSYM | SHT_SYMTAB => {
                    let sh_off = usize::try_from(sh_offset_u64).ok()?;
                    let sh_size = usize::try_from(sh_size_u64).ok()?;
                    let entsize = usize::try_from(read_shdr_entsize(bytes, elf_class, base)).ok()?;
                    if entsize < elf_class.sym_size() {
                        return None;
                    }
                    let end = sh_off.checked_add(sh_size)?;
                    if end > bytes.len() {
                        return None;
                    }
                    let count = sh_size / entsize;
                    if count > MAX_DYNSYM_ENTRIES {
                        return None;
                    }
                    for i in 0..count {
                        let sym_off = sh_off + i * entsize;
                        live.insert(usize::try_from(read_u32_le(bytes, sym_off)).ok()?);
                    }
                }
                SHT_GNU_VERNEED => {
                    let sh_off = usize::try_from(sh_offset_u64).ok()?;
                    let sh_size = usize::try_from(sh_size_u64).ok()?;
                    let end = sh_off.checked_add(sh_size)?;
                    let slice = bytes.get(sh_off..end)?;
                    collect_verneed_str_offsets(slice, None, &mut live)?;
                }
                SHT_GNU_VERDEF => {
                    let sh_off = usize::try_from(sh_offset_u64).ok()?;
                    let sh_size = usize::try_from(sh_size_u64).ok()?;
                    let end = sh_off.checked_add(sh_size)?;
                    let slice = bytes.get(sh_off..end)?;
                    collect_verdef_str_offsets(slice, None, &mut live)?;
                }
                _ => {
                    // Unknown section type referencing `.dynstr`: fail safe by skipping scrub.
                    return None;
                }
            }
        }
        return Some(live);
    }

    // Section headers stripped (`e_shnum == 0`): derive `.dynsym` / version table references
    // from `PT_DYNAMIC` + `PT_LOAD` mappings.
    if let Some(symtab_vaddr) = d.symtab_vaddr {
        let syment = d.syment_size.unwrap_or_else(|| elf_class.sym_size());
        if syment < elf_class.sym_size() {
            return None;
        }
        let sym_count = determine_dynsym_count_from_hashes(bytes, elf_class, phdrs, d)?;
        if sym_count > MAX_DYNSYM_ENTRIES {
            return None;
        }
        let total_sym_bytes = sym_count.checked_mul(syment)?;
        let sym_off = map_vaddr_range_to_offset(phdrs, symtab_vaddr, total_sym_bytes as u64)?;
        let sym_end = sym_off.checked_add(total_sym_bytes)?;
        if sym_end > bytes.len() {
            return None;
        }
        for i in 0..sym_count {
            live.insert(usize::try_from(read_u32_le(bytes, sym_off + i * syment)).ok()?);
        }
    }
    if let Some(verneed_vaddr) = d.verneed_vaddr {
        let count = d.verneed_num?;
        let slice = slice_vaddr_to_load_end(bytes, phdrs, verneed_vaddr)?;
        collect_verneed_str_offsets(slice, Some(count), &mut live)?;
    }
    if let Some(verdef_vaddr) = d.verdef_vaddr {
        let count = d.verdef_num?;
        let slice = slice_vaddr_to_load_end(bytes, phdrs, verdef_vaddr)?;
        collect_verdef_str_offsets(slice, Some(count), &mut live)?;
    }
    Some(live)
}

fn slice_vaddr_to_load_end<'a>(bytes: &'a [u8], phdrs: &[Elf64Phdr], vaddr: u64) -> Option<&'a [u8]> {
    for ph in phdrs {
        if ph.p_type != PT_LOAD {
            continue;
        }
        let seg_vaddr_end = ph.p_vaddr.checked_add(ph.p_filesz)?;
        if vaddr >= ph.p_vaddr && vaddr < seg_vaddr_end {
            let delta = vaddr - ph.p_vaddr;
            let file_start = usize::try_from(ph.p_offset.checked_add(delta)?).ok()?;
            let file_end = usize::try_from(ph.p_offset.checked_add(ph.p_filesz)?).ok()?;
            return bytes.get(file_start..file_end);
        }
    }
    None
}

fn determine_dynsym_count_from_hashes(
    bytes: &[u8],
    elf_class: ElfClass,
    phdrs: &[Elf64Phdr],
    d: &DynamicLayout,
) -> Option<usize> {
    if let Some(hash_vaddr) = d.hash_vaddr
        && let Some(off) = map_vaddr_range_to_offset(phdrs, hash_vaddr, 8)
        && off.checked_add(8).is_some_and(|e| e <= bytes.len())
    {
        return usize::try_from(read_u32_le(bytes, off + 4)).ok();
    }
    if let Some(gnu_vaddr) = d.gnu_hash_vaddr {
        let slice = slice_vaddr_to_load_end(bytes, phdrs, gnu_vaddr)?;
        if slice.len() < 16 {
            return None;
        }
        let nbuckets = usize::try_from(read_u32_le(slice, 0)).ok()?;
        let symoffset = usize::try_from(read_u32_le(slice, 4)).ok()?;
        let bloom_size = usize::try_from(read_u32_le(slice, 8)).ok()?;
        let bloom_bytes = bloom_size.checked_mul(elf_class.addr_size())?;
        let buckets_off = 16usize.checked_add(bloom_bytes)?;
        let buckets_bytes = nbuckets.checked_mul(4)?;
        let chains_off = buckets_off.checked_add(buckets_bytes)?;
        if chains_off > slice.len() {
            return None;
        }
        let mut max_sym = 0usize;
        for i in 0..nbuckets {
            let bucket = usize::try_from(read_u32_le(slice, buckets_off + i * 4)).ok()?;
            if bucket > max_sym {
                max_sym = bucket;
            }
        }
        if max_sym < symoffset {
            return Some(symoffset);
        }
        let mut chain_idx = max_sym - symoffset;
        for _ in 0..MAX_DYNSYM_ENTRIES {
            let off = chains_off.checked_add(chain_idx.checked_mul(4)?)?;
            if off.checked_add(4)? > slice.len() {
                return None;
            }
            let entry = read_u32_le(slice, off);
            if (entry & 1) != 0 {
                return symoffset.checked_add(chain_idx)?.checked_add(1);
            }
            chain_idx = chain_idx.checked_add(1)?;
        }
        return None;
    }
    None
}

fn collect_verneed_str_offsets(slice: &[u8], expected_count: Option<usize>, live: &mut BTreeSet<usize>) -> Option<()> {
    if slice.is_empty() {
        return Some(());
    }
    let limit = expected_count.unwrap_or(MAX_VERSION_ENTRIES).min(MAX_VERSION_ENTRIES);
    let mut off = 0usize;
    for seen in 0..limit {
        if off.checked_add(16)? > slice.len() {
            return None;
        }
        let vn_cnt = usize::from(read_u16_le(slice, off + 2));
        let vn_file = usize::try_from(read_u32_le(slice, off + 4)).ok()?;
        let vn_aux = usize::try_from(read_u32_le(slice, off + 8)).ok()?;
        let vn_next = usize::try_from(read_u32_le(slice, off + 12)).ok()?;
        live.insert(vn_file);

        if vn_cnt > 0 {
            let mut aux_off = off.checked_add(vn_aux)?;
            for aux_idx in 0..vn_cnt.min(MAX_VERSION_ENTRIES) {
                if aux_off.checked_add(16)? > slice.len() {
                    return None;
                }
                let vna_name = usize::try_from(read_u32_le(slice, aux_off + 8)).ok()?;
                let vna_next = usize::try_from(read_u32_le(slice, aux_off + 12)).ok()?;
                live.insert(vna_name);
                if aux_idx + 1 == vn_cnt {
                    break;
                }
                if vna_next == 0 {
                    return None;
                }
                aux_off = aux_off.checked_add(vna_next)?;
            }
        }
        if vn_next == 0 {
            if let Some(exp) = expected_count
                && seen + 1 < exp
            {
                return None;
            }
            return Some(());
        }
        off = off.checked_add(vn_next)?;
    }
    if expected_count.is_some() { Some(()) } else { None }
}

fn collect_verdef_str_offsets(slice: &[u8], expected_count: Option<usize>, live: &mut BTreeSet<usize>) -> Option<()> {
    if slice.is_empty() {
        return Some(());
    }
    let limit = expected_count.unwrap_or(MAX_VERSION_ENTRIES).min(MAX_VERSION_ENTRIES);
    let mut off = 0usize;
    for seen in 0..limit {
        if off.checked_add(20)? > slice.len() {
            return None;
        }
        let vd_cnt = usize::from(read_u16_le(slice, off + 6));
        let vd_aux = usize::try_from(read_u32_le(slice, off + 12)).ok()?;
        let vd_next = usize::try_from(read_u32_le(slice, off + 16)).ok()?;

        if vd_cnt > 0 {
            let mut aux_off = off.checked_add(vd_aux)?;
            for aux_idx in 0..vd_cnt.min(MAX_VERSION_ENTRIES) {
                if aux_off.checked_add(8)? > slice.len() {
                    return None;
                }
                let vda_name = usize::try_from(read_u32_le(slice, aux_off)).ok()?;
                let vda_next = usize::try_from(read_u32_le(slice, aux_off + 4)).ok()?;
                live.insert(vda_name);
                if aux_idx + 1 == vd_cnt {
                    break;
                }
                if vda_next == 0 {
                    return None;
                }
                aux_off = aux_off.checked_add(vda_next)?;
            }
        }
        if vd_next == 0 {
            if let Some(exp) = expected_count
                && seen + 1 < exp
            {
                return None;
            }
            return Some(());
        }
        off = off.checked_add(vd_next)?;
    }
    if expected_count.is_some() { Some(()) } else { None }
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

fn write_shdr_offset(bytes: &mut [u8], elf_class: ElfClass, base: usize, new_off: u64) -> Result<(), RunError> {
    match elf_class {
        ElfClass::Elf32 => {
            let off32 =
                u32::try_from(new_off).map_err(|_| RunError::Internal("ELF32 sh_offset exceeds u32".to_string()))?;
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
) -> Result<(), RunError> {
    match elf_class {
        ElfClass::Elf32 => {
            write_u32_le(
                bytes,
                base + 12,
                u32::try_from(new_vaddr).map_err(|_| RunError::Internal("ELF32 sh_addr exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 16,
                u32::try_from(new_off).map_err(|_| RunError::Internal("ELF32 sh_offset exceeds u32".to_string()))?,
            );
            write_u32_le(
                bytes,
                base + 20,
                u32::try_from(new_size).map_err(|_| RunError::Internal("ELF32 sh_size exceeds u32".to_string()))?,
            );
        }
        ElfClass::Elf64 => {
            write_u64_le(bytes, base + 16, new_vaddr);
            write_u64_le(bytes, base + 24, new_off);
            write_u64_le(bytes, base + 32, new_size);
        }
    }
    Ok(())
}

fn extract_dynamic_from_sections(bytes: &[u8], elf_class: ElfClass) -> Result<Option<DynamicStrings>, RunError> {
    let ehdr_size = elf_class.ehdr_size();
    let shdr_size = elf_class.shdr_size();
    let (shoff_u64, shentsize, shnum) = elf_class.read_ehdr_sh_fields(bytes);
    if shoff_u64 != 0 && shoff_u64 < ehdr_size as u64 {
        return Err(RunError::Internal(format!("ELF section header table offset {shoff_u64} overlaps ELF header")));
    }
    let shoff = usize::try_from(shoff_u64).map_err(|_| RunError::Internal("ELF e_shoff overflow".to_string()))?;
    if shoff == 0 && shnum == 0 {
        return Ok(None);
    }
    if shnum == 0 {
        return Err(RunError::Internal(format!("ELF header has non-zero e_shoff ({shoff}) with e_shnum == 0")));
    }
    if shoff < ehdr_size {
        return Err(RunError::Internal(format!("ELF section header table offset {shoff} overlaps ELF header")));
    }
    if shentsize != shdr_size || shnum > MAX_SECTIONS {
        return Err(RunError::Internal("invalid ELF section header table".to_string()));
    }
    let sh_end = shoff
        .checked_add(shnum.saturating_mul(shdr_size))
        .ok_or_else(|| RunError::Internal("section header table overflow".to_string()))?;
    if sh_end > bytes.len() {
        return Err(RunError::Internal("ELF section header table truncated".to_string()));
    }

    let mut dyn_sec: Option<(usize, usize, usize)> = None;
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, _sh_addr, sh_offset, sh_size, sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == SHT_DYNAMIC {
            if dyn_sec.is_some() {
                return Err(RunError::Internal("ELF binary contains duplicate SHT_DYNAMIC sections".to_string()));
            }
            let off = usize::try_from(sh_offset)
                .map_err(|_| RunError::Internal("SHT_DYNAMIC sh_offset overflow".to_string()))?;
            let sz =
                usize::try_from(sh_size).map_err(|_| RunError::Internal("SHT_DYNAMIC sh_size overflow".to_string()))?;
            let link =
                usize::try_from(sh_link).map_err(|_| RunError::Internal("SHT_DYNAMIC sh_link overflow".to_string()))?;
            dyn_sec = Some((off, sz, link));
        }
    }

    let Some((dyn_off, dyn_sz, strtab_idx)) = dyn_sec else {
        return Ok(None);
    };
    if strtab_idx >= shnum {
        return Err(RunError::Internal("SHT_DYNAMIC sh_link out of range".to_string()));
    }
    let str_base = shoff + strtab_idx * shdr_size;
    let (str_type, _str_addr, str_offset_u64, str_size_u64, _str_link) = read_shdr_fields(bytes, elf_class, str_base);
    if str_type != SHT_STRTAB {
        return Err(RunError::Internal("SHT_DYNAMIC sh_link does not reference SHT_STRTAB".to_string()));
    }
    let str_off =
        usize::try_from(str_offset_u64).map_err(|_| RunError::Internal(".dynstr sh_offset overflow".to_string()))?;
    let str_sz =
        usize::try_from(str_size_u64).map_err(|_| RunError::Internal(".dynstr sh_size overflow".to_string()))?;
    if str_sz > MAX_DYNSTR_BYTES {
        return Err(RunError::Internal(format!(".dynstr section size ({str_sz}) exceeds limit {MAX_DYNSTR_BYTES}")));
    }

    let dyn_end = dyn_off
        .checked_add(dyn_sz)
        .ok_or_else(|| RunError::Internal("SHT_DYNAMIC span overflow".to_string()))?;
    let str_end = str_off
        .checked_add(str_sz)
        .ok_or_else(|| RunError::Internal(".dynstr section span overflow".to_string()))?;
    if dyn_end > bytes.len() || str_end > bytes.len() {
        return Err(RunError::Internal("SHT_DYNAMIC or .dynstr section truncated".to_string()));
    }

    let dyn_slice = &bytes[dyn_off..dyn_end];
    let strtab = &bytes[str_off..str_end];
    let raw = scan_dynamic_table(dyn_slice, elf_class, "SHT_DYNAMIC")?;
    if require_strtab_pair(&raw, "SHT_DYNAMIC")?.is_none() {
        return Ok(Some(DynamicStrings {
            source_table: "SHT_DYNAMIC",
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        }));
    }

    let runpath = match raw.runpath {
        Some((_, off)) => Some(read_c_string(strtab, off)?),
        None => None,
    };
    let rpath = match raw.rpath {
        Some((_, off)) => Some(read_c_string(strtab, off)?),
        None => None,
    };
    let mut needed = Vec::with_capacity(raw.needed.len());
    for (_, off) in raw.needed {
        needed.push(read_c_string(strtab, off)?);
    }

    Ok(Some(DynamicStrings {
        source_table: "SHT_DYNAMIC",
        needed,
        runpath,
        rpath,
    }))
}

fn patch_relocated_bss_section_headers(
    bytes: &mut [u8],
    elf_class: ElfClass,
    orig_ph: &Elf64Phdr,
    new_off: u64,
) -> Result<(), RunError> {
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
    let orig_vaddr_file_end = orig_ph
        .p_vaddr
        .checked_add(orig_ph.p_filesz)
        .ok_or_else(|| RunError::Internal("PT_LOAD file vaddr span overflow".to_string()))?;
    let orig_vaddr_mem_end = orig_ph
        .p_vaddr
        .checked_add(orig_ph.p_memsz)
        .ok_or_else(|| RunError::Internal("PT_LOAD mem vaddr span overflow".to_string()))?;
    for idx in 0..shnum {
        let base = shoff + idx * shdr_size;
        let (sh_type, sh_addr, sh_offset, sh_size, _sh_link) = read_shdr_fields(bytes, elf_class, base);
        if sh_type == 0 {
            continue;
        }
        if sh_addr < orig_ph.p_vaddr {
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
            let shifted = new_off
                .checked_add(delta)
                .ok_or_else(|| RunError::Internal("relocated section header offset overflow".to_string()))?;
            write_shdr_offset(bytes, elf_class, base, shifted)?;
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
) -> Result<(), RunError> {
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
            write_shdr_addr_off_size(bytes, elf_class, base, new_vaddr, new_off, new_size)?;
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
) -> Result<(), RunError> {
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
                    write_shdr_addr_off_size(bytes, elf_class, str_base, new_vaddr, new_off, new_size)?;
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
) -> Result<(), RunError> {
    let base = dyn_off + entry_idx * elf_class.dyn_size();
    match elf_class {
        ElfClass::Elf32 => {
            let val32 = u32::try_from(val)
                .map_err(|_| RunError::Internal("ELF32 dynamic entry value exceeds u32".to_string()))?;
            write_u32_le(bytes, base + 4, val32);
        }
        ElfClass::Elf64 => {
            write_u64_le(bytes, base + 8, val);
        }
    }
    Ok(())
}

fn sniff_elf_magic(path: &Path) -> Result<bool, RunError> {
    use std::io::Read;
    let mut file =
        fs::File::open(path).map_err(|err| RunError::Internal(format!("failed to open {}: {err}", path.display())))?;
    let mut header = [0u8; ELF_SNIFF_HEADER_BYTES];
    let n = file
        .read(&mut header)
        .map_err(|err| RunError::Internal(format!("failed to read magic from {}: {err}", path.display())))?;
    Ok(is_elf_relocatable_target_header(&header[..n]))
}

fn collect_regular_files_deterministic(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), RunError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| RunError::Internal(format!("failed to read directory {}: {err}", dir.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| RunError::Internal(format!("failed to list entry in {}: {err}", dir.display())))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| RunError::Internal(format!("failed to lstat {}: {err}", path.display())))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_regular_files_deterministic(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn atomic_write_preserving_permissions(dest: &Path, bytes: &[u8], perms: fs::Permissions) -> Result<(), RunError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "elf".to_string());
    let tmp_name = format!(".{file_name}.mantle-relocate-{}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, bytes).map_err(|err| {
        RunError::Internal(format!("failed to write relocated ELF temp file {}: {err}", tmp_path.display()))
    })?;
    if let Err(err) = fs::set_permissions(&tmp_path, perms) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!("failed to restore permissions on {}: {err}", tmp_path.display())));
    }
    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RunError::Internal(format!(
            "failed to atomically replace {} with relocated ELF: {err}",
            dest.display()
        )));
    }
    Ok(())
}

fn align_up_u64(val: u64, align: u64) -> Result<u64, RunError> {
    let rem = val % align;
    if rem == 0 {
        Ok(val)
    } else {
        val.checked_add(align - rem).ok_or_else(|| RunError::Internal("ELF alignment overflow".to_string()))
    }
}

fn read_c_string(table: &[u8], offset: usize) -> Result<String, RunError> {
    if offset >= table.len() {
        return Err(RunError::Internal("ELF string table offset out of bounds".to_string()));
    }
    let rest = &table[offset..];
    let nul = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| RunError::Internal("unterminated ELF string table entry".to_string()))?;
    String::from_utf8(rest[..nul].to_vec())
        .map_err(|_| RunError::Internal("non-UTF-8 string in ELF string table".to_string()))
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

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Builds a minimal valid ELF64 little-endian binary in memory with
    /// `PT_PHDR`, `PT_LOAD`, `PT_INTERP`, `PT_DYNAMIC`, and matching section
    /// headers (`.interp`, `.dynstr`, `.dynamic`).
    fn build_synthetic_elf64(
        e_machine: u16,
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

        let mut cursor = align_up_u64(phoff + ph_size, 16).expect("align");
        let interp_span = interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u64;
            cursor = align_up_u64(start + len, 16).expect("align");
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up_u64(dynstr_off + dynstr_len, 16).expect("align");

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
        cursor = align_up_u64(dyn_off + dyn_len, 16).expect("align");

        let load_size = cursor;
        let shoff = align_up_u64(load_size, 8).expect("align");
        let shnum: u16 = 4; // NULL, .interp, .dynstr, .dynamic
        let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        // ELF64 header
        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = 1; // EV_CURRENT
        write_u16_le(&mut img, 16, 3); // ET_DYN
        write_u16_le(&mut img, 18, e_machine);
        write_u32_le(&mut img, 20, 1); // EV_CURRENT
        write_u64_le(&mut img, 32, phoff);
        write_u64_le(&mut img, 40, shoff);
        write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
        write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
        write_u16_le(&mut img, 56, ph_count);
        write_u16_le(&mut img, 58, ELF64_SHDR_SIZE as u16);
        write_u16_le(&mut img, 60, shnum);
        write_u16_le(&mut img, 62, 0);

        let page_align = if e_machine == EM_AARCH64 { 0x1_0000 } else { 0x1000 };
        let mut ph_idx = 0usize;
        write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_PHDR,
            p_flags: PF_R,
            p_offset: phoff,
            p_vaddr: phoff,
            p_paddr: phoff,
            p_filesz: ph_size,
            p_memsz: ph_size,
            p_align: 8,
        })
        .expect("write PT_PHDR");
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &Elf64Phdr {
                p_type: PT_INTERP,
                p_flags: PF_R,
                p_offset: ioff,
                p_vaddr: ioff,
                p_paddr: ioff,
                p_filesz: ilen,
                p_memsz: ilen,
                p_align: 1,
            })
            .expect("write PT_INTERP");
            ph_idx += 1;
        }

        write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: load_size,
            p_memsz: load_size,
            p_align: page_align,
        })
        .expect("write PT_LOAD");
        ph_idx += 1;

        write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_DYNAMIC,
            p_flags: PF_R,
            p_offset: dyn_off,
            p_vaddr: dyn_off,
            p_paddr: dyn_off,
            p_filesz: dyn_len,
            p_memsz: dyn_len,
            p_align: 8,
        })
        .expect("write PT_DYNAMIC");

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
            write_u64_le(&mut img, base, *tag);
            write_u64_le(&mut img, base + 8, *val);
        }

        // Section 1: .interp
        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF64_SHDR_SIZE;
            write_u32_le(&mut img, s1 + 4, 1); // SHT_PROGBITS
            write_u64_le(&mut img, s1 + 16, ioff);
            write_u64_le(&mut img, s1 + 24, ioff);
            write_u64_le(&mut img, s1 + 32, ilen);
        }
        // Section 2: .dynstr
        let s2 = (shoff as usize) + 2 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u64_le(&mut img, s2 + 16, dynstr_off);
        write_u64_le(&mut img, s2 + 24, dynstr_off);
        write_u64_le(&mut img, s2 + 32, dynstr_len);
        // Section 3: .dynamic (sh_link = 2)
        let s3 = (shoff as usize) + 3 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u64_le(&mut img, s3 + 16, dyn_off);
        write_u64_le(&mut img, s3 + 24, dyn_off);
        write_u64_le(&mut img, s3 + 32, dyn_len);
        write_u32_le(&mut img, s3 + 40, 2);
        write_u64_le(&mut img, s3 + 56, ELF64_DYN_SIZE as u64);

        img
    }

    #[test]
    fn origin_mode_relocates_x86_64_and_aarch64_longer_strings_and_mints_witness() {
        for (machine, expected_arch, ld_name) in [
            (EM_X86_64, Elf64TargetArch::X86_64, "ld-linux-x86-64.so.2"),
            (EM_AARCH64, Elf64TargetArch::Aarch64, "ld-linux-aarch64.so.1"),
        ] {
            let orig_interp = format!("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/{ld_name}");
            let orig_runpath = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib:/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib";
            let img = build_synthetic_elf64(machine, Some(&orig_interp), Some(orig_runpath), None, &[
                "libc.so.6",
                "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1",
            ]);

            // Unrelocated image MUST fail closed on verify_relocatable_elf64.
            assert!(verify_relocatable_elf64(&img).is_err());

            let logical = PathBuf::from("/nix/store/cccc3333cccc3333cccc3333cccc3333-tool-1.0/bin/tool");
            let (relocated, report, witness) =
                relocate_elf64_bytes(&img, &logical, &RelocateMode::Origin { origin_up_depth: None })
                    .expect("origin relocation should succeed");

            assert!(report.changed);
            assert!(report.segment_appended);
            assert_eq!(report.needed_rewritten, 1);
            assert_eq!(witness.arch(), expected_arch);
            assert_eq!(
                witness.interp(),
                Some(format!("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/{ld_name}").as_str())
            );
            assert_eq!(
                witness.runpath(),
                Some(
                    "$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib:$ORIGIN/../../bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib"
                )
            );
            assert_eq!(witness.needed(), &[
                "libc.so.6".to_string(),
                "$ORIGIN/../../bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1".to_string(),
            ]);

            // Idempotent: second relocation produces no changes.
            let (relocated_again, report2, witness2) =
                relocate_elf64_bytes(&relocated, &logical, &RelocateMode::Origin { origin_up_depth: None })
                    .expect("second origin pass should be idempotent");
            assert!(!report2.changed);
            assert_eq!(relocated_again, relocated);
            assert_eq!(witness2.blake3_hex(), witness.blake3_hex());
        }
    }

    #[test]
    fn prefix_mode_rewrites_nix_store_to_mantle_store_and_fails_closed_on_leaks() {
        let img = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
            Some("/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-extra/lib"),
            &["libc.so.6"],
        );

        let mode = RelocateMode::Prefix {
            dest_store: "/mantle/store".to_string(),
        };
        let (_out, report, witness) =
            relocate_elf64_bytes(&img, Path::new("/tmp/bin"), &mode).expect("prefix relocation should succeed");

        assert!(report.changed);
        assert!(report.segment_appended);
        assert_eq!(
            witness.interp(),
            Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2")
        );
        assert_eq!(witness.runpath(), Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"));
        assert_eq!(witness.rpath(), Some("/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-extra/lib"));

        // Reject --dest-store /nix/store fail-closed.
        let bad_mode = RelocateMode::Prefix {
            dest_store: "/nix/store".to_string(),
        };
        assert!(relocate_elf64_bytes(&img, Path::new("/tmp/bin"), &bad_mode).is_err());

        // Reject residual /nix/store/ in any of the 4 fields.
        for leaked in [
            build_synthetic_elf64(EM_X86_64, Some("/nix/store/x/ld.so"), None, None, &[]),
            build_synthetic_elf64(EM_X86_64, None, Some("/nix/store/x/lib"), None, &[]),
            build_synthetic_elf64(EM_X86_64, None, None, Some("/nix/store/x/lib"), &[]),
            build_synthetic_elf64(EM_X86_64, None, None, None, &["/nix/store/x/libfoo.so"]),
        ] {
            assert!(verify_relocatable_elf64(&leaked).is_err());
        }
    }

    #[test]
    fn real_compiled_elf64_prefix_relocated_with_longer_interp_and_runpath_executes_on_linux() {
        let temp = tempfile::tempdir().expect("tempdir");
        let c_src = temp.path().join("hello.c");
        let bin_path = temp.path().join("hello");
        fs::write(&c_src, "#include <stdio.h>\nint main(void) { puts(\"mantle-reloc-ok\"); return 0; }\n")
            .expect("write C source");

        let cc_status = Command::new("cc").args(["-O2", "-o"]).arg(&bin_path).arg(&c_src).status().expect("invoke cc");
        assert!(cc_status.success(), "cc compilation failed");

        let orig_bytes = fs::read(&bin_path).expect("read compiled binary");
        let orig_phdrs = parse_program_headers(&orig_bytes, ElfClass::Elf64).expect("parse phdrs");
        let Some(orig_interp) = extract_interp_from_phdrs(&orig_bytes, &orig_phdrs, ElfClass::Elf64).expect("interp")
        else {
            panic!("compiled dynamically linked binary had no PT_INTERP");
        };

        // Only run live prefix execution if this host uses /nix/store glibc interpreter.
        if let Some(rest) = orig_interp.strip_prefix("/nix/store/") {
            let entry_name = rest.split('/').next().expect("glibc store entry");
            let fake_store = temp.path().join("mantle-live-longer-store-prefix");
            fs::create_dir_all(&fake_store).expect("create fake store");

            // Symlink every /nix/store entry referenced by orig_interp and orig RUNPATH into fake_store.
            let mut entries_to_link = BTreeSet::new();
            entries_to_link.insert(entry_name.to_string());
            let orig_dyn = extract_dynamic_from_phdrs(&orig_bytes, &orig_phdrs, ElfClass::Elf64).expect("dyn");
            if let Some(rp) = orig_dyn.runpath.or(orig_dyn.rpath) {
                for dir in rp.split(':') {
                    if let Some(r) = dir.strip_prefix("/nix/store/")
                        && let Some(e) = r.split('/').next()
                    {
                        entries_to_link.insert(e.to_string());
                    }
                }
            }
            for e in entries_to_link {
                let target = Path::new("/nix/store").join(&e);
                let link = fake_store.join(&e);
                if target.exists() && !link.exists() {
                    std::os::unix::fs::symlink(&target, &link).expect("symlink store entry");
                }
            }

            let mode = RelocateMode::Prefix {
                dest_store: fake_store.to_string_lossy().into_owned(),
            };
            let (report, witness) = relocate_elf64_file(&bin_path, None, &mode).expect("relocate compiled binary");
            assert!(report.changed);
            assert!(report.segment_appended);
            assert!(witness.interp().expect("rewritten interp").starts_with(fake_store.to_string_lossy().as_ref()));

            // Execute the relocated ELF64 binary directly on Linux!
            let output = Command::new(&bin_path).output().expect("execute relocated ELF64 binary");
            assert!(
                output.status.success(),
                "relocated ELF64 binary failed to execute: status={:?}, stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "mantle-reloc-ok");
        }
    }

    #[test]
    fn relocate_store_entry_dir_computes_exact_depth_and_skips_non_elf() {
        let temp = tempfile::tempdir().expect("tempdir");
        let entry_dir = temp.path().join("cccc3333cccc3333cccc3333cccc3333-pkg-1.0");
        let bin_dir = entry_dir.join("bin");
        let nested_dir = entry_dir.join("libexec").join("sub");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&nested_dir).expect("mkdir nested");

        let img = build_synthetic_elf64(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib"),
            None,
            &["libc.so.6"],
        );
        fs::write(bin_dir.join("app"), &img).expect("write app");
        fs::write(nested_dir.join("helper"), &img).expect("write helper");
        fs::write(bin_dir.join("README.txt"), b"plain text file\n").expect("write readme");

        let receipt = relocate_store_entry_dir(&entry_dir, &RelocateMode::Origin { origin_up_depth: None })
            .expect("relocate dir");

        assert_eq!(receipt.schema, ELF_RELOCATE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.processed_files, 2);
        assert_eq!(receipt.relocated_files, 2);
        assert_eq!(receipt.skipped_non_elf, 1);

        let app_w = verify_relocatable_elf64_file(&bin_dir.join("app")).expect("verify app");
        assert_eq!(
            app_w.interp(),
            Some("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2")
        );

        let helper_w = verify_relocatable_elf64_file(&nested_dir.join("helper")).expect("verify helper");
        assert_eq!(
            helper_w.interp(),
            Some("$ORIGIN/../../../aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld-linux-x86-64.so.2")
        );
    }

    #[test]
    fn elf_target_header_skips_et_rel_but_keeps_exec_dyn_and_truncated() {
        assert!(!is_elf_relocatable_target_header(b"#!/bin/sh\n"));
        assert!(!is_elf_relocatable_target_header(b"\x7fEL"));

        let mut et_rel_le = [0u8; ELF_SNIFF_HEADER_BYTES];
        et_rel_le[..4].copy_from_slice(&ELF_MAGIC);
        et_rel_le[4] = ELFCLASS64;
        et_rel_le[5] = ELFDATA2LSB;
        et_rel_le[16..18].copy_from_slice(&ET_REL.to_le_bytes());
        assert!(!is_elf_relocatable_target_header(&et_rel_le));

        let mut et_rel_be = et_rel_le;
        et_rel_be[5] = ELFDATA2MSB;
        et_rel_be[16..18].copy_from_slice(&ET_REL.to_be_bytes());
        assert!(!is_elf_relocatable_target_header(&et_rel_be));

        let mut et_exec = et_rel_le;
        et_exec[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        assert!(is_elf_relocatable_target_header(&et_exec));

        let mut et_dyn = et_rel_le;
        et_dyn[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        assert!(is_elf_relocatable_target_header(&et_dyn));

        // Truncated or corrupt ELF magic must still return true so relocation fails closed.
        assert!(is_elf_relocatable_target_header(b"\x7fELF\x02\x01"));
        let mut et_core = et_rel_le;
        et_core[16..18].copy_from_slice(&4u16.to_le_bytes());
        assert!(is_elf_relocatable_target_header(&et_core));
    }

    fn build_synthetic_elf64_with_bss(
        e_machine: u16,
        interp: Option<&str>,
        runpath: Option<&str>,
        needed: &[&str],
        bss_gap: u64,
    ) -> Vec<u8> {
        let mut img = build_synthetic_elf64(e_machine, interp, runpath, None, needed);
        let phoff = read_u64_le(&img, 32) as usize;
        let phnum = read_u16_le(&img, 56) as usize;
        let mut patched = false;
        for idx in 0..phnum {
            let base = phoff + idx * ELF64_PHDR_SIZE;
            if read_u32_le(&img, base) == PT_LOAD {
                let filesz = read_u64_le(&img, base + 32);
                write_u64_le(&mut img, base + 40, filesz + bss_gap);
                patched = true;
                break;
            }
        }
        assert!(patched, "synthetic ELF64 must contain a PT_LOAD header");
        img
    }

    #[test]
    fn bss_zero_materialization_admits_65_mib_and_fails_closed_above_cap() {
        let sixty_five_mib: u64 = 65 * 1024 * 1024;
        let elf_65m = build_synthetic_elf64_with_bss(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
            &["libc.so.6"],
            sixty_five_mib,
        );
        let mode = RelocateMode::Prefix {
            dest_store: "/mantle/store".to_string(),
        };
        let (relocated, report, witness) = relocate_elf64_bytes(&elf_65m, Path::new("/tmp/scx_rlfifo"), &mode)
            .expect("65 MiB .bss ELF must relocate cleanly within 128 MiB cap");
        assert!(report.changed);
        assert!(report.segment_appended);
        assert_eq!(
            witness.interp(),
            Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2")
        );
        assert_eq!(witness.runpath(), Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"));
        assert!(relocated.len() as u64 >= sixty_five_mib);

        // Over-limit .bss (> MAX_BSS_MATERIALIZE_BYTES) must still fail closed before allocating.
        let over_cap = MAX_BSS_MATERIALIZE_BYTES + 4096;
        let elf_over_cap = build_synthetic_elf64_with_bss(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
            &["libc.so.6"],
            over_cap,
        );
        let err = relocate_elf64_bytes(&elf_over_cap, Path::new("/tmp/huge_bss"), &mode)
            .expect_err("over-cap .bss must fail closed");
        assert!(
            err.to_string().contains("exceeds limit"),
            "expected .bss zero-materialization limit error, got: {err}"
        );

        // In-place same/shorter PT_INTERP rewrite with unchanged .dynstr must NOT append or
        // materialize .bss even when .bss exceeds MAX_BSS_MATERIALIZE_BYTES.
        let elf_inplace = build_synthetic_elf64_with_bss(
            EM_X86_64,
            Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            None,
            &["libc.so.6"],
            over_cap,
        );
        let shorter_mode = RelocateMode::Prefix {
            dest_store: "/m/s".to_string(),
        };
        let (_out_inplace, inplace_report, inplace_witness) =
            relocate_elf64_bytes(&elf_inplace, Path::new("/tmp/inplace_bss"), &shorter_mode)
                .expect("in-place shorter PT_INTERP rewrite must not materialize .bss");
        assert!(inplace_report.changed);
        assert!(!inplace_report.segment_appended);
        assert_eq!(
            inplace_witness.interp(),
            Some("/m/s/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2")
        );
    }

    #[test]
    fn dead_self_runpath_subpath_dropped_while_existing_self_and_external_preserved() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_nix = temp.path().join("nix-store");
        let self_base = "s2v6mkcgb2phqpmb5xq04hpwjf27v7zh-radicle-node-1.10.3";
        let external_base = "dddd4444dddd4444dddd4444dddd4444-missing-ext-1.0";
        let glibc_base = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";

        let self_dir = fake_nix.join(self_base);
        fs::create_dir_all(self_dir.join("bin")).expect("mkdir bin");
        fs::create_dir_all(self_dir.join("existing-lib")).expect("mkdir existing-lib");

        let ctx = RunpathPlaceholderContext {
            source_store: Some(&fake_nix),
            self_entry_basename: Some(self_base),
            self_package_suffix: Some("radicle-node-1.10.3"),
            self_entry_dir: Some(&self_dir),
        };
        let runpath = format!(
            "/nix/store/{self_base}/lib:/nix/store/{self_base}/existing-lib:/nix/store/{self_base}/lib/../../etc:/nix/store/{glibc_base}/lib:/nix/store/{external_base}/lib"
        );
        let elf = build_synthetic_elf64(EM_X86_64, None, Some(&runpath), None, &["libc.so.6"]);
        let mode = RelocateMode::Prefix {
            dest_store: "/mantle/store".to_string(),
        };
        let (_out, _report, witness) =
            relocate_elf64_bytes_with_context(&elf, &self_dir.join("bin/git-remote-rad"), &mode, Some(&ctx))
                .expect("relocation should succeed");

        assert_eq!(
            witness.runpath(),
            Some(
                format!(
                    "/mantle/store/{self_base}/existing-lib:/mantle/store/{self_base}/lib/../../etc:/mantle/store/{glibc_base}/lib:/mantle/store/{external_base}/lib"
                )
                .as_str()
            ),
            "only dead non-existent safe self-subpath must be dropped; existing self, traversal, and external segments must remain"
        );
    }

    fn build_synthetic_elf32(e_machine: u16, interp: Option<&str>, runpath: Option<&str>, needed: &[&str]) -> Vec<u8> {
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
        let phoff: u64 = ELF32_EHDR_SIZE as u64;
        let ph_size: u64 = u64::from(ph_count) * ELF32_PHDR_SIZE as u64;

        let mut cursor = align_up_u64(phoff + ph_size, 16).expect("align");
        let interp_span = interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u64;
            cursor = align_up_u64(start + len, 16).expect("align");
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up_u64(dynstr_off + dynstr_len, 16).expect("align");

        let mut dyn_entries: Vec<(u32, u32)> = Vec::new();
        for off in needed_offs {
            dyn_entries.push((DT_NEEDED as u32, off));
        }
        if let Some(off) = runpath_off {
            dyn_entries.push((DT_RUNPATH as u32, off));
        }
        dyn_entries.push((DT_STRTAB as u32, dynstr_off as u32));
        dyn_entries.push((DT_STRSZ as u32, dynstr_len as u32));
        dyn_entries.push((DT_NULL as u32, 0));

        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF32_DYN_SIZE) as u64;
        cursor = align_up_u64(dyn_off + dyn_len, 16).expect("align");

        let load_size = cursor;
        let shoff = align_up_u64(load_size, 4).expect("align");
        let shnum: u16 = 4; // NULL, .interp, .dynstr, .dynamic
        let total_size = (shoff as usize) + usize::from(shnum) * ELF32_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS32;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, ET_DYN);
        write_u16_le(&mut img, 18, e_machine);
        write_u32_le(&mut img, 20, 1);
        write_u32_le(&mut img, 28, phoff as u32);
        write_u32_le(&mut img, 32, shoff as u32);
        write_u16_le(&mut img, 40, ELF32_EHDR_SIZE as u16);
        write_u16_le(&mut img, 42, ELF32_PHDR_SIZE as u16);
        write_u16_le(&mut img, 44, ph_count);
        write_u16_le(&mut img, 46, ELF32_SHDR_SIZE as u16);
        write_u16_le(&mut img, 48, shnum);
        write_u16_le(&mut img, 50, 0);

        let mut ph_idx = 0usize;
        write_phdr(&mut img, ElfClass::Elf32, (phoff as usize) + ph_idx * ELF32_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_PHDR,
            p_flags: PF_R,
            p_offset: phoff,
            p_vaddr: phoff,
            p_paddr: phoff,
            p_filesz: ph_size,
            p_memsz: ph_size,
            p_align: 4,
        })
        .expect("write PT_PHDR");
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_phdr(&mut img, ElfClass::Elf32, (phoff as usize) + ph_idx * ELF32_PHDR_SIZE, &Elf64Phdr {
                p_type: PT_INTERP,
                p_flags: PF_R,
                p_offset: ioff,
                p_vaddr: ioff,
                p_paddr: ioff,
                p_filesz: ilen,
                p_memsz: ilen,
                p_align: 1,
            })
            .expect("write PT_INTERP");
            ph_idx += 1;
        }

        write_phdr(&mut img, ElfClass::Elf32, (phoff as usize) + ph_idx * ELF32_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: load_size,
            p_memsz: load_size,
            p_align: 0x1000,
        })
        .expect("write PT_LOAD");
        ph_idx += 1;

        write_phdr(&mut img, ElfClass::Elf32, (phoff as usize) + ph_idx * ELF32_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_DYNAMIC,
            p_flags: PF_R,
            p_offset: dyn_off,
            p_vaddr: dyn_off,
            p_paddr: dyn_off,
            p_filesz: dyn_len,
            p_memsz: dyn_len,
            p_align: 4,
        })
        .expect("write PT_DYNAMIC");

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF32_DYN_SIZE;
            write_u32_le(&mut img, base, *tag);
            write_u32_le(&mut img, base + 4, *val);
        }

        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF32_SHDR_SIZE;
            write_u32_le(&mut img, s1 + 4, SHT_PROGBITS);
            write_u32_le(&mut img, s1 + 12, ioff as u32);
            write_u32_le(&mut img, s1 + 16, ioff as u32);
            write_u32_le(&mut img, s1 + 20, ilen as u32);
        }
        let s2 = (shoff as usize) + 2 * ELF32_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u32_le(&mut img, s2 + 12, dynstr_off as u32);
        write_u32_le(&mut img, s2 + 16, dynstr_off as u32);
        write_u32_le(&mut img, s2 + 20, dynstr_len as u32);

        let s3 = (shoff as usize) + 3 * ELF32_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u32_le(&mut img, s3 + 12, dyn_off as u32);
        write_u32_le(&mut img, s3 + 16, dyn_off as u32);
        write_u32_le(&mut img, s3 + 20, dyn_len as u32);
        write_u32_le(&mut img, s3 + 24, 2); // sh_link -> .dynstr

        img
    }

    #[test]
    fn relocate_elf32_i386_runpath_and_interp_prefix_and_origin() {
        let glibc_lib = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib";
        let mesa_lib = "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/lib";
        let runpath = format!("{glibc_lib}:{mesa_lib}");
        let interp = format!("{glibc_lib}/ld-linux.so.2");

        // 1. ELF32 shared library (e.g. 32-bit Mesa libEGL_mesa.so) prefix relocation
        let lib_elf32 = build_synthetic_elf32(EM_386, None, Some(&runpath), &["libc.so.6"]);
        let prefix_mode = RelocateMode::Prefix {
            dest_store: "/mantle/store".to_string(),
        };
        let (relocated_lib, report_lib, witness_lib) = relocate_elf64_bytes(
            &lib_elf32,
            Path::new("/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/lib/libEGL_mesa.so.0"),
            &prefix_mode,
        )
        .expect("ELF32 shared library prefix relocation must succeed");
        assert!(report_lib.changed);
        assert!(report_lib.segment_appended);
        assert_eq!(witness_lib.arch(), Elf64TargetArch::X86_64);
        assert_eq!(
            witness_lib.runpath(),
            Some(
                "/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib:/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/lib"
            )
        );
        // Re-verify relocated ELF32 from scratch (checks both PT_DYNAMIC and SHT_DYNAMIC).
        let re_verified = verify_relocatable_elf64(&relocated_lib).expect("re-verify ELF32");
        assert_eq!(re_verified.runpath(), witness_lib.runpath());

        // 2. ELF32 executable with PT_INTERP + DT_RUNPATH
        let exe_elf32 = build_synthetic_elf32(EM_386, Some(&interp), Some(&runpath), &["libc.so.6"]);
        let (relocated_exe, _report_exe, witness_exe) = relocate_elf64_bytes(
            &exe_elf32,
            Path::new("/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/bin/glxinfo32"),
            &prefix_mode,
        )
        .expect("ELF32 executable relocation must succeed");
        assert_eq!(
            witness_exe.interp(),
            Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib/ld-linux.so.2")
        );
        verify_relocatable_elf64(&relocated_exe).expect("re-verify ELF32 executable");

        // 3. Fail-closed on unsupported ELF32 machine (e.g. EM_ARM=40)
        let arm32 = build_synthetic_elf32(40, None, Some(&runpath), &["libc.so.6"]);
        let err = relocate_elf64_bytes(&arm32, Path::new("/nix/store/x/lib/libfoo.so"), &prefix_mode)
            .expect_err("unsupported ELF32 machine must fail closed");
        assert!(err.to_string().contains("unsupported ELF32 machine"), "unexpected error: {err}");
    }

    fn contains_raw_nix_store(bytes: &[u8]) -> bool {
        bytes.windows(b"/nix/store/".len()).any(|w| w == b"/nix/store/")
    }

    #[test]
    fn appended_relocation_scrubs_dead_interp_runpath_rpath_needed_in_elf64_and_elf32() {
        let interp64 = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2";
        let runpath64 = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib:/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib";
        let rpath64 = "/nix/store/cccc3333cccc3333cccc3333cccc3333-extra-1.0/lib";
        let abs_needed = "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1";

        for machine in [EM_X86_64, EM_AARCH64] {
            let img = build_synthetic_elf64(machine, Some(interp64), Some(runpath64), Some(rpath64), &[
                "libc.so.6",
                abs_needed,
                "libm.so.6",
            ]);
            assert!(contains_raw_nix_store(&img));

            for mode in [
                RelocateMode::Prefix {
                    dest_store: "/mantle/store".to_string(),
                },
                RelocateMode::Origin {
                    origin_up_depth: Some(2),
                },
            ] {
                let (relocated, report, witness) = relocate_elf64_bytes(
                    &img,
                    Path::new("/nix/store/dddd4444dddd4444dddd4444dddd4444-app-1.0/bin/app"),
                    &mode,
                )
                .expect("relocation must succeed");
                assert!(report.changed);
                assert!(report.segment_appended);
                assert!(
                    !contains_raw_nix_store(&relocated),
                    "relocated ELF64 ({machine}, {mode:?}) must contain ZERO raw /nix/store/ byte occurrences"
                );
                assert_eq!(witness.needed()[0], "libc.so.6");
                assert_eq!(witness.needed()[2], "libm.so.6");
                let re_verified = verify_relocatable_elf64(&relocated).expect("re-verify ELF64");
                assert_eq!(re_verified.interp(), witness.interp());
                assert_eq!(re_verified.runpath(), witness.runpath());
                assert_eq!(re_verified.rpath(), witness.rpath());
            }
        }

        // ELF32 (i386) with both PT_INTERP and DT_RUNPATH.
        let interp32 = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib/ld-linux.so.2";
        let runpath32 = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib:/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/lib";
        let img32 = build_synthetic_elf32(EM_386, Some(interp32), Some(runpath32), &["libc.so.6"]);
        assert!(contains_raw_nix_store(&img32));

        let (relocated32, report32, witness32) = relocate_elf64_bytes(
            &img32,
            Path::new("/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-mesa-26.2.6/bin/glxinfo32"),
            &RelocateMode::Prefix {
                dest_store: "/mantle/store".to_string(),
            },
        )
        .expect("ELF32 relocation must succeed");
        assert!(report32.changed);
        assert!(report32.segment_appended);
        assert!(
            !contains_raw_nix_store(&relocated32),
            "relocated ELF32 must contain ZERO raw /nix/store/ byte occurrences"
        );
        assert_eq!(
            witness32.interp(),
            Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.44/lib/ld-linux.so.2")
        );
        assert_eq!(witness32.needed(), &["libc.so.6".to_string()]);
    }

    #[test]
    fn dynstr_scrubbing_preserves_tail_merged_dynsym_suffix_and_neighboring_strings() {
        // Construct an ELF64 with `.dynsym` where a live symbol `"lib"` is tail-merged onto the
        // tail of `DT_RUNPATH = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"`,
        // surrounded by neighboring live strings `"libc.so.6"` and `"libm.so.6"`.
        let mut dynstr: Vec<u8> = vec![0];
        let libc_off = dynstr.len() as u64;
        dynstr.extend_from_slice(b"libc.so.6\0");
        let runpath_str = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib";
        let runpath_off = dynstr.len() as u64;
        dynstr.extend_from_slice(runpath_str.as_bytes());
        dynstr.push(0);
        // Tail-merged `"lib\0"` at the end of `runpath_str`!
        let tail_sym_off = (runpath_off as usize + runpath_str.len() - 3) as u32;
        let libm_off = dynstr.len() as u64;
        dynstr.extend_from_slice(b"libm.so.6\0");

        let ph_count: u16 = 3;
        let phoff: u64 = 64;
        let ph_size: u64 = u64::from(ph_count) * ELF64_PHDR_SIZE as u64;
        let mut cursor = align_up_u64(phoff + ph_size, 16).expect("align");

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up_u64(dynstr_off + dynstr_len, 16).expect("align");

        // `.dynsym` with 2 Elf64_Sym entries: null sym + live symbol `"lib"` at `tail_sym_off`.
        let dynsym_off = cursor;
        let dynsym_len = (2 * ELF64_SYM_SIZE) as u64;
        cursor = align_up_u64(dynsym_off + dynsym_len, 16).expect("align");

        let dyn_entries: Vec<(u64, u64)> = vec![
            (DT_NEEDED, libc_off),
            (DT_NEEDED, libm_off),
            (DT_RUNPATH, runpath_off),
            (DT_STRTAB, dynstr_off),
            (DT_STRSZ, dynstr_len),
            (DT_SYMTAB, dynsym_off),
            (DT_SYMENT, ELF64_SYM_SIZE as u64),
            (DT_NULL, 0),
        ];
        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF64_DYN_SIZE) as u64;
        cursor = align_up_u64(dyn_off + dyn_len, 16).expect("align");

        let load_size = cursor;
        let shoff = align_up_u64(load_size, 8).expect("align");
        let shnum: u16 = 5; // NULL, .dynsym, .dynstr, .dynamic, unused
        let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, ET_DYN);
        write_u16_le(&mut img, 18, EM_X86_64);
        write_u32_le(&mut img, 20, 1);
        write_u64_le(&mut img, 32, phoff);
        write_u64_le(&mut img, 40, shoff);
        write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
        write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
        write_u16_le(&mut img, 56, ph_count);
        write_u16_le(&mut img, 58, ELF64_SHDR_SIZE as u16);
        write_u16_le(&mut img, 60, shnum);

        write_phdr(&mut img, ElfClass::Elf64, phoff as usize, &Elf64Phdr {
            p_type: PT_PHDR,
            p_flags: PF_R,
            p_offset: phoff,
            p_vaddr: phoff,
            p_paddr: phoff,
            p_filesz: ph_size,
            p_memsz: ph_size,
            p_align: 8,
        })
        .expect("PT_PHDR");
        write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + ELF64_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R,
            p_offset: 0,
            p_vaddr: 0,
            p_paddr: 0,
            p_filesz: load_size,
            p_memsz: load_size,
            p_align: 0x1000,
        })
        .expect("PT_LOAD");
        write_phdr(&mut img, ElfClass::Elf64, (phoff as usize) + 2 * ELF64_PHDR_SIZE, &Elf64Phdr {
            p_type: PT_DYNAMIC,
            p_flags: PF_R,
            p_offset: dyn_off,
            p_vaddr: dyn_off,
            p_paddr: dyn_off,
            p_filesz: dyn_len,
            p_memsz: dyn_len,
            p_align: 8,
        })
        .expect("PT_DYNAMIC");

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        // Write symbol #1 `st_name = tail_sym_off`.
        write_u32_le(&mut img, (dynsym_off as usize) + ELF64_SYM_SIZE, tail_sym_off);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
            write_u64_le(&mut img, base, *tag);
            write_u64_le(&mut img, base + 8, *val);
        }

        // Section 1: .dynsym (sh_link = 2 -> .dynstr)
        let s1 = (shoff as usize) + ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s1 + 4, SHT_DYNSYM);
        write_u64_le(&mut img, s1 + 16, dynsym_off);
        write_u64_le(&mut img, s1 + 24, dynsym_off);
        write_u64_le(&mut img, s1 + 32, dynsym_len);
        write_u32_le(&mut img, s1 + 40, 2);
        write_u64_le(&mut img, s1 + 56, ELF64_SYM_SIZE as u64);

        // Section 2: .dynstr
        let s2 = (shoff as usize) + 2 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u64_le(&mut img, s2 + 16, dynstr_off);
        write_u64_le(&mut img, s2 + 24, dynstr_off);
        write_u64_le(&mut img, s2 + 32, dynstr_len);

        // Section 3: .dynamic (sh_link = 2 -> .dynstr)
        let s3 = (shoff as usize) + 3 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u64_le(&mut img, s3 + 16, dyn_off);
        write_u64_le(&mut img, s3 + 24, dyn_off);
        write_u64_le(&mut img, s3 + 32, dyn_len);
        write_u32_le(&mut img, s3 + 40, 2);
        write_u64_le(&mut img, s3 + 56, ELF64_DYN_SIZE as u64);

        let (relocated, report, witness) =
            relocate_elf64_bytes(&img, Path::new("/tmp/libtail.so"), &RelocateMode::Prefix {
                dest_store: "/mantle/store".to_string(),
            })
            .expect("tail-merged dynsym ELF64 must relocate cleanly");
        assert!(report.changed);
        assert!(report.segment_appended);
        assert!(!contains_raw_nix_store(&relocated), "dead /nix/store/ prefix must be zeroed");
        assert_eq!(witness.needed(), &["libc.so.6".to_string(), "libm.so.6".to_string()]);
        assert_eq!(witness.runpath(), Some("/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"));

        // Verify the tail-merged `.dynsym` symbol `"lib"` is STILL 100% intact in the new `.dynstr`!
        let phdrs = parse_program_headers(&relocated, ElfClass::Elf64).expect("parse relocated phdrs");
        let layout = parse_dynamic_layout(&relocated, &phdrs, ElfClass::Elf64)
            .expect("parse relocated dyn")
            .expect("dyn layout");
        let new_dynstr = &relocated[layout.strtab_off..layout.strtab_off + layout.strtab_size];
        assert_eq!(read_c_string(new_dynstr, tail_sym_off as usize).expect("read tail symbol"), "lib");
        assert_eq!(read_c_string(new_dynstr, libc_off as usize).expect("read libc"), "libc.so.6");
        assert_eq!(read_c_string(new_dynstr, libm_off as usize).expect("read libm"), "libm.so.6");
    }
}
