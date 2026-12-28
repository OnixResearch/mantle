//! Pure-Rust, memory-safe Mach-O 64-bit (`aarch64-darwin` / `x86_64-darwin`)
//! store-path relocator and Apple Silicon ad-hoc `LC_CODE_SIGNATURE` generator.
//!
//! Rewrites `/nix/store/<hash>-<pkg>/...` and `/mantle/store/<hash>-<pkg>/...`
//! references inside `LC_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`, `LC_REEXPORT_DYLIB`,
//! `LC_ID_DYLIB`, and `LC_RPATH` load commands to `@loader_path/...` or
//! `@rpath/...` in place without invoking external `install_name_tool` or
//! `codesign` subprocesses.
//!
//! Safety and fail-closed guarantees:
//! - Preserves 8-byte Mach-O 64-bit load-command alignment.
//! - Verifies `32 + sizeofcmds <= first_section_offset` before writing and fails closed with
//!   [`MachORelocateError::InsufficientHeaderPadding`] rather than corrupting sections or segment
//!   payloads.
//! - Zero-fills freed trailing load-command padding so stale `/nix/store/` or `/mantle/store/`
//!   strings never linger in the header region.
//! - Synthesizes a big-endian Apple Silicon ad-hoc `CS_SuperBlob` (`0xfade0cc0`) +
//!   `CS_CodeDirectory` (`0xfade0c02`, version `0x20400`, `CS_ADHOC = 0x2`, 4 KiB `pageSize = 12`
//!   SHA-256 page hashes), updates `LC_CODE_SIGNATURE` (`dataoff`, `datasize`) and `__LINKEDIT`
//!   (`filesize`, `vmsize`), and self-verifies every 4 KiB page hash.

use std::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::canonical_tree::sha256_bytes;

/// Mach-O 64-bit little-endian magic (`MH_MAGIC_64`).
pub const MH_MAGIC_64: u32 = 0xFEED_FACF;
/// Mach-O CPU type for `x86_64` (`CPU_TYPE_X86 | CPU_ARCH_ABI64`).
pub const CPU_TYPE_X86_64: u32 = 0x0100_0007;
/// Mach-O CPU type for `arm64` (`CPU_TYPE_ARM | CPU_ARCH_ABI64`).
pub const CPU_TYPE_ARM64: u32 = 0x0100_000C;

/// Mach-O file type: demand-paged executable (`MH_EXECUTE`).
pub const MH_EXECUTE: u32 = 0x0000_0002;
/// Mach-O file type: dynamically bound shared library (`MH_DYLIB`).
pub const MH_DYLIB: u32 = 0x0000_0006;
/// Mach-O file type: dynamically bound bundle (`MH_BUNDLE`).
pub const MH_BUNDLE: u32 = 0x0000_0008;

/// Load command: `LC_LOAD_DYLIB`.
pub const LC_LOAD_DYLIB: u32 = 0x0000_000C;
/// Load command: `LC_ID_DYLIB`.
pub const LC_ID_DYLIB: u32 = 0x0000_000D;
/// Load command: `LC_LOAD_WEAK_DYLIB` (`0x18 | LC_REQ_DYLD`).
pub const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
/// Load command: `LC_SEGMENT_64`.
pub const LC_SEGMENT_64: u32 = 0x0000_0019;
/// Load command: `LC_RPATH` (`0x1C | LC_REQ_DYLD`).
pub const LC_RPATH: u32 = 0x8000_001C;
/// Load command: `LC_CODE_SIGNATURE`.
pub const LC_CODE_SIGNATURE: u32 = 0x0000_001D;
/// Load command: `LC_REEXPORT_DYLIB` (`0x1F | LC_REQ_DYLD`).
pub const LC_REEXPORT_DYLIB: u32 = 0x8000_001F;

/// Code-signature SuperBlob magic (`CSMAGIC_EMBEDDED_SIGNATURE`).
pub const CS_MAGIC_EMBEDDED_SIGNATURE: u32 = 0xFADE_0CC0;
/// Code-signature CodeDirectory magic (`CSMAGIC_CODEDIRECTORY`).
pub const CS_MAGIC_CODEDIRECTORY: u32 = 0xFADE_0C02;
/// Code-signature SuperBlob slot index type for the primary CodeDirectory.
pub const CSSLOT_CODEDIRECTORY: u32 = 0;
/// Code-signature CodeDirectory version supporting `execSeg` fields (`CS_SUPPORTSEXECSEG`).
pub const CS_CODEDIRECTORY_VERSION: u32 = 0x0002_0400;
/// Code-signature ad-hoc flag (`CS_ADHOC`).
pub const CS_ADHOC: u32 = 0x0000_0002;
/// Code-signature SHA-256 hash type (`CS_HASHTYPE_SHA256`).
pub const CS_HASHTYPE_SHA256: u8 = 2;
/// Code-signature SHA-256 digest length in bytes.
pub const CS_SHA256_HASH_SIZE: u8 = 32;
/// Code-signature page size shift (`log2(4096) = 12`).
pub const CS_PAGE_SIZE_SHIFT_4K: u8 = 12;
/// Code-signature page size in bytes (4 KiB).
pub const CS_PAGE_SIZE_4K: usize = 1 << CS_PAGE_SIZE_SHIFT_4K;
/// Code-signature executable segment flag for main executables (`CS_EXECSEG_MAIN_BINARY`).
pub const CS_EXECSEG_MAIN_BINARY: u64 = 0x0000_0001;

const MACH_HEADER_64_SIZE: usize = 32;
const LOAD_COMMAND_HEADER_SIZE: usize = 8;
const DYLIB_COMMAND_FIXED_SIZE: usize = 24;
const RPATH_COMMAND_FIXED_SIZE: usize = 12;
const SEGMENT_64_FIXED_SIZE: usize = 72;
const SECTION_64_SIZE: usize = 80;
const LINKEDIT_DATA_COMMAND_SIZE: usize = 16;

const SUPERBLOB_HEADER_SIZE: usize = 12;
const BLOB_INDEX_SIZE: usize = 8;
const SUPERBLOB_ONE_SLOT_PREFIX_SIZE: usize = SUPERBLOB_HEADER_SIZE + BLOB_INDEX_SIZE;
const CODEDIRECTORY_HEADER_SIZE: usize = 88;

const MAX_LOAD_COMMANDS: u32 = 4_096;
const MAX_SECTIONS_PER_SEGMENT: u32 = 4_096;
const MAX_IDENTIFIER_BYTES: usize = 4_096;

const SECTION_TYPE_MASK: u32 = 0x0000_00FF;
const S_ZEROFILL: u32 = 0x01;
const S_GB_ZEROFILL: u32 = 0x0C;
const S_THREAD_LOCAL_ZEROFILL: u32 = 0x12;

const NIX_STORE_PREFIX: &str = "/nix/store";
const MANTLE_STORE_PREFIX: &str = "/mantle/store";

/// Supported 64-bit little-endian Mach-O architectures.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MachO64Arch {
    Arm64Darwin,
    X86_64Darwin,
}

impl MachO64Arch {
    /// Mach-O `cputype` constant for this architecture.
    #[must_use]
    pub const fn cputype(self) -> u32 {
        match self {
            Self::Arm64Darwin => CPU_TYPE_ARM64,
            Self::X86_64Darwin => CPU_TYPE_X86_64,
        }
    }

    /// Virtual memory page alignment for `__LINKEDIT` `vmsize` on this architecture.
    #[must_use]
    pub const fn segment_page_size(self) -> u64 {
        match self {
            Self::Arm64Darwin => 0x4000,
            Self::X86_64Darwin => 0x1000,
        }
    }

    /// Canonical architecture identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arm64Darwin => "aarch64-darwin",
            Self::X86_64Darwin => "x86_64-darwin",
        }
    }
}

/// Path-bearing Mach-O load command kind rewritten by [`relocate_macho64`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum MachOPathCommandKind {
    LoadDylib,
    LoadWeakDylib,
    ReexportDylib,
    IdDylib,
    Rpath,
}

impl MachOPathCommandKind {
    /// Raw Mach-O load command ID.
    #[must_use]
    pub const fn cmd_id(self) -> u32 {
        match self {
            Self::LoadDylib => LC_LOAD_DYLIB,
            Self::LoadWeakDylib => LC_LOAD_WEAK_DYLIB,
            Self::ReexportDylib => LC_REEXPORT_DYLIB,
            Self::IdDylib => LC_ID_DYLIB,
            Self::Rpath => LC_RPATH,
        }
    }

    /// Human-readable Mach-O load command constant name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LoadDylib => "LC_LOAD_DYLIB",
            Self::LoadWeakDylib => "LC_LOAD_WEAK_DYLIB",
            Self::ReexportDylib => "LC_REEXPORT_DYLIB",
            Self::IdDylib => "LC_ID_DYLIB",
            Self::Rpath => "LC_RPATH",
        }
    }

    const fn from_cmd_id(cmd: u32) -> Option<Self> {
        match cmd {
            LC_LOAD_DYLIB => Some(Self::LoadDylib),
            LC_LOAD_WEAK_DYLIB => Some(Self::LoadWeakDylib),
            LC_REEXPORT_DYLIB => Some(Self::ReexportDylib),
            LC_ID_DYLIB => Some(Self::IdDylib),
            LC_RPATH => Some(Self::Rpath),
            _ => None,
        }
    }
}

/// Relocation policy for rewriting `/nix/store/<entry>/...` and
/// `/mantle/store/<entry>/...` install names and `LC_RPATH` entries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MachORelocateMode {
    /// Rewrite `<store>/<entry>/<rest>` to
    /// `@loader_path/<../ * up_depth>/<entry>/<rest>`, preserving `<entry>` for
    /// sibling packages under a shared relocatable store root.
    LoaderPathStoreRelative { up_depth: usize },
    /// Strip `<store>/<entry>/` and rewrite `<store>/<entry>/<rest>` to
    /// `@loader_path/<../ * up_depth>/<rest>` (for bundled or minified closures
    /// where `bin/` and `lib/` share a parent, e.g. `up_depth = 1` rewrites to
    /// `@loader_path/../lib/libfoo.dylib`).
    LoaderPathPackageRelative { up_depth: usize },
    /// Rewrite dylib install names (`LC_LOAD_DYLIB`, `LC_LOAD_WEAK_DYLIB`,
    /// `LC_REEXPORT_DYLIB`, `LC_ID_DYLIB`) to `@rpath/<file_name>` and rewrite
    /// store `LC_RPATH` commands to `@loader_path/<../ * rpath_up_depth>/<rest>`.
    RpathBasename { rpath_up_depth: usize },
    /// Rewrite dylib install names to `@rpath/<rest>` (stripping `<store>/<entry>/`)
    /// and store `LC_RPATH` commands to `@loader_path/<../ * rpath_up_depth>/<rest>`.
    RpathPackageRelative { rpath_up_depth: usize },
    /// Rewrite dylib install names to `@rpath/<entry>/<rest>` and store `LC_RPATH`
    /// commands to `@loader_path/<../ * rpath_up_depth>/<entry>/<rest>`.
    RpathStoreRelative { rpath_up_depth: usize },
}

/// Configuration for [`relocate_macho64`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachORelocateOptions {
    pub mode: MachORelocateMode,
    pub code_sign_identifier: String,
}

/// One path-bearing load command rewritten during relocation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachORewrittenCommand {
    pub kind: MachOPathCommandKind,
    pub original: String,
    pub rewritten: String,
}

/// Parsed Mach-O `LC_CODE_SIGNATURE` SuperBlob and CodeDirectory metadata.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParsedCodeSignature {
    pub data_offset: u32,
    pub data_size: u32,
    pub version: u32,
    pub flags: u32,
    pub code_limit: u64,
    pub hash_size: u8,
    pub hash_type: u8,
    pub page_size_shift: u8,
    pub exec_seg_base: u64,
    pub exec_seg_limit: u64,
    pub exec_seg_flags: u64,
    pub identifier: String,
    pub code_slot_hashes: Vec<[u8; 32]>,
    pub cd_hash_sha256: [u8; 32],
}

/// Compact summary of the synthesized ad-hoc `LC_CODE_SIGNATURE`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodeSignatureSummary {
    pub data_offset: u32,
    pub data_size: u32,
    pub code_limit: u64,
    pub page_size_shift: u8,
    pub code_slot_count: u32,
    pub flags: u32,
    pub identifier: String,
    pub cd_hash_sha256: [u8; 32],
}

/// Structural inspection result produced by [`inspect_macho64`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachO64Inspection {
    pub arch: MachO64Arch,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub header_limit: u64,
    pub path_commands: Vec<(MachOPathCommandKind, String)>,
    pub linkedit_fileoff: Option<u64>,
    pub linkedit_filesize: Option<u64>,
    pub linkedit_vmsize: Option<u64>,
    pub code_signature: Option<ParsedCodeSignature>,
}

/// Report returned by [`relocate_macho64`] after rewriting and self-verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachORelocateReport {
    pub arch: MachO64Arch,
    pub filetype: u32,
    pub ncmds: u32,
    pub sizeofcmds: u32,
    pub header_limit: u64,
    pub rewrites: Vec<MachORewrittenCommand>,
    pub code_signature: CodeSignatureSummary,
}

/// Fail-closed error returned by Mach-O 64-bit parsing, relocation, and signing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachORelocateError {
    Truncated { context: &'static str },
    InvalidMagic(u32),
    UnsupportedArchitecture(u32),
    MalformedLoadCommand { index: u32, reason: String },
    InsufficientHeaderPadding { required: u64, available: u64 },
    MissingTextSegment,
    MissingLinkeditSegment,
    InvalidLinkeditLayout(String),
    InvalidCodeSignature(String),
    InvalidIdentifier(String),
    StorePathCannotBeRelocated { original: String, reason: String },
    ForbiddenStoreReferenceRemaining { kind: MachOPathCommandKind, value: String },
    PageHashMismatch { page_index: u32 },
    NumericOverflow(&'static str),
}

impl fmt::Display for MachORelocateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { context } => write!(f, "truncated Mach-O 64-bit binary while reading {context}"),
            Self::InvalidMagic(magic) => {
                write!(f, "invalid Mach-O 64-bit little-endian magic 0x{magic:08x} (expected 0x{MH_MAGIC_64:08x})")
            }
            Self::UnsupportedArchitecture(cpu) => {
                write!(f, "unsupported Mach-O 64-bit cputype 0x{cpu:08x}")
            }
            Self::MalformedLoadCommand { index, reason } => {
                write!(f, "malformed Mach-O load command #{index}: {reason}")
            }
            Self::InsufficientHeaderPadding { required, available } => write!(
                f,
                "insufficient Mach-O header padding: load commands require {required} bytes but first section begins at offset {available}"
            ),
            Self::MissingTextSegment => write!(f, "Mach-O binary is missing a __TEXT LC_SEGMENT_64"),
            Self::MissingLinkeditSegment => {
                write!(f, "Mach-O binary is missing a __LINKEDIT LC_SEGMENT_64 required for LC_CODE_SIGNATURE")
            }
            Self::InvalidLinkeditLayout(reason) => write!(f, "invalid __LINKEDIT layout: {reason}"),
            Self::InvalidCodeSignature(reason) => write!(f, "invalid LC_CODE_SIGNATURE blob: {reason}"),
            Self::InvalidIdentifier(reason) => write!(f, "invalid code-sign identifier: {reason}"),
            Self::StorePathCannotBeRelocated { original, reason } => {
                write!(f, "cannot relocate store path {original:?}: {reason}")
            }
            Self::ForbiddenStoreReferenceRemaining { kind, value } => {
                write!(f, "relocation verification failed: store reference remains in {}: {}", kind.as_str(), value)
            }
            Self::PageHashMismatch { page_index } => {
                write!(f, "CodeDirectory SHA-256 mismatch at 4 KiB page #{page_index}")
            }
            Self::NumericOverflow(context) => write!(f, "numeric overflow while computing {context}"),
        }
    }
}

impl std::error::Error for MachORelocateError {}

#[derive(Clone, Debug)]
struct Segment64Info {
    cmd_index: usize,
    segname: String,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
}

#[derive(Clone, Debug)]
struct CodeSigCommandInfo {
    cmd_index: usize,
    dataoff: u32,
    datasize: u32,
}

#[derive(Clone, Debug)]
struct ParsedLoadCommand {
    cmd: u32,
    raw: Vec<u8>,
}

struct ParsedMachO64 {
    arch: MachO64Arch,
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    header_limit: u64,
    commands: Vec<ParsedLoadCommand>,
    path_commands: Vec<(MachOPathCommandKind, String)>,
    segments: Vec<Segment64Info>,
    text_seg_index: Option<usize>,
    linkedit_seg_index: Option<usize>,
    code_sig_cmd: Option<CodeSigCommandInfo>,
}

/// Inspects a 64-bit little-endian Mach-O binary, validating its header, load
/// commands, segment bounds, and any embedded `LC_CODE_SIGNATURE`.
pub fn inspect_macho64(bytes: &[u8]) -> Result<MachO64Inspection, MachORelocateError> {
    let parsed = parse_macho64(bytes)?;
    let linkedit = parsed.linkedit_seg_index.map(|idx| &parsed.segments[idx]);
    let code_signature = match &parsed.code_sig_cmd {
        Some(sig_cmd) => Some(parse_code_signature_blob(bytes, sig_cmd.dataoff, sig_cmd.datasize)?),
        None => None,
    };

    Ok(MachO64Inspection {
        arch: parsed.arch,
        filetype: parsed.filetype,
        ncmds: parsed.ncmds,
        sizeofcmds: parsed.sizeofcmds,
        header_limit: parsed.header_limit,
        path_commands: parsed.path_commands,
        linkedit_fileoff: linkedit.map(|seg| seg.fileoff),
        linkedit_filesize: linkedit.map(|seg| seg.filesize),
        linkedit_vmsize: linkedit.map(|seg| seg.vmsize),
        code_signature,
    })
}

/// Relocates `/nix/store/...` and `/mantle/store/...` load-command paths in a
/// 64-bit little-endian Mach-O binary and synthesizes a valid Apple Silicon
/// ad-hoc `LC_CODE_SIGNATURE` with 4 KiB SHA-256 CodeDirectory page hashes.
pub fn relocate_macho64(
    bytes: &[u8],
    options: &MachORelocateOptions,
) -> Result<(Vec<u8>, MachORelocateReport), MachORelocateError> {
    validate_identifier(&options.code_sign_identifier)?;
    let parsed = parse_macho64(bytes)?;

    let text_seg = parsed
        .text_seg_index
        .map(|idx| &parsed.segments[idx])
        .ok_or(MachORelocateError::MissingTextSegment)?;
    let linkedit_seg = parsed
        .linkedit_seg_index
        .map(|idx| &parsed.segments[idx])
        .ok_or(MachORelocateError::MissingLinkeditSegment)?;

    let file_len_u64 = u64::try_from(bytes.len()).map_err(|_| MachORelocateError::NumericOverflow("file length"))?;
    let linkedit_end = linkedit_seg
        .fileoff
        .checked_add(linkedit_seg.filesize)
        .ok_or(MachORelocateError::NumericOverflow("__LINKEDIT end"))?;
    if linkedit_end != file_len_u64 {
        return Err(MachORelocateError::InvalidLinkeditLayout(format!(
            "__LINKEDIT must terminate at EOF (linkedit_end={linkedit_end}, file_len={file_len_u64})"
        )));
    }
    for seg in &parsed.segments {
        if seg.cmd_index == linkedit_seg.cmd_index || seg.filesize == 0 {
            continue;
        }
        let seg_end =
            seg.fileoff.checked_add(seg.filesize).ok_or(MachORelocateError::NumericOverflow("segment end"))?;
        if seg_end > linkedit_seg.fileoff {
            return Err(MachORelocateError::InvalidLinkeditLayout(format!(
                "segment {} (end={seg_end}) overlaps or follows __LINKEDIT (fileoff={})",
                seg.segname, linkedit_seg.fileoff
            )));
        }
    }

    let code_payload_len = match &parsed.code_sig_cmd {
        Some(sig_cmd) => {
            let sig_off = u64::from(sig_cmd.dataoff);
            let sig_end = sig_off
                .checked_add(u64::from(sig_cmd.datasize))
                .ok_or(MachORelocateError::NumericOverflow("existing LC_CODE_SIGNATURE end"))?;
            if sig_off < linkedit_seg.fileoff || sig_end > linkedit_end {
                return Err(MachORelocateError::InvalidLinkeditLayout(format!(
                    "existing LC_CODE_SIGNATURE [{sig_off}..{sig_end}) is outside __LINKEDIT [{}..{linkedit_end})",
                    linkedit_seg.fileoff
                )));
            }
            let sig_end_usize =
                usize::try_from(sig_end).map_err(|_| MachORelocateError::NumericOverflow("existing signature end"))?;
            if bytes[sig_end_usize..].iter().any(|&b| b != 0) {
                return Err(MachORelocateError::InvalidLinkeditLayout(
                    "non-zero payload follows existing LC_CODE_SIGNATURE in __LINKEDIT".to_string(),
                ));
            }
            usize::try_from(sig_off).map_err(|_| MachORelocateError::NumericOverflow("existing signature offset"))?
        }
        None => bytes.len(),
    };

    let mut new_commands = Vec::with_capacity(parsed.commands.len() + 1);
    let mut rewrites = Vec::new();
    for cmd in &parsed.commands {
        if let Some(kind) = MachOPathCommandKind::from_cmd_id(cmd.cmd) {
            let (str_offset, current_path) = parse_path_command_string(kind, &cmd.raw)?;
            if is_relocatable_store_path(&current_path) {
                let rewritten = rewrite_store_path(&current_path, kind, &options.mode)?;
                let rebuilt = rebuild_path_command(&cmd.raw, str_offset, &rewritten)?;
                rewrites.push(MachORewrittenCommand {
                    kind,
                    original: current_path,
                    rewritten,
                });
                new_commands.push(rebuilt);
            } else {
                new_commands.push(cmd.raw.clone());
            }
        } else {
            new_commands.push(cmd.raw.clone());
        }
    }

    let code_sig_cmd_index = match &parsed.code_sig_cmd {
        Some(sig_cmd) => sig_cmd.cmd_index,
        None => {
            let idx = new_commands.len();
            let mut placeholder = vec![0u8; LINKEDIT_DATA_COMMAND_SIZE];
            write_u32_le(&mut placeholder, 0, LC_CODE_SIGNATURE);
            write_u32_le(&mut placeholder, 4, LINKEDIT_DATA_COMMAND_SIZE as u32);
            new_commands.push(placeholder);
            idx
        }
    };

    let new_ncmds = u32::try_from(new_commands.len()).map_err(|_| MachORelocateError::NumericOverflow("new ncmds"))?;
    let new_sizeofcmds_usize = new_commands
        .iter()
        .try_fold(0usize, |acc, cmd| acc.checked_add(cmd.len()))
        .ok_or(MachORelocateError::NumericOverflow("new sizeofcmds"))?;
    let new_sizeofcmds =
        u32::try_from(new_sizeofcmds_usize).map_err(|_| MachORelocateError::NumericOverflow("new sizeofcmds u32"))?;

    let required_header_bytes = (MACH_HEADER_64_SIZE as u64)
        .checked_add(u64::from(new_sizeofcmds))
        .ok_or(MachORelocateError::NumericOverflow("header end"))?;
    if required_header_bytes > parsed.header_limit {
        return Err(MachORelocateError::InsufficientHeaderPadding {
            required: required_header_bytes,
            available: parsed.header_limit,
        });
    }

    let code_payload_u64 =
        u64::try_from(code_payload_len).map_err(|_| MachORelocateError::NumericOverflow("code payload length"))?;
    let sig_dataoff_u64 = align_up_u64(code_payload_u64, 16)?;
    let sig_dataoff =
        u32::try_from(sig_dataoff_u64).map_err(|_| MachORelocateError::NumericOverflow("LC_CODE_SIGNATURE dataoff"))?;
    let sig_dataoff_usize = usize::try_from(sig_dataoff_u64)
        .map_err(|_| MachORelocateError::NumericOverflow("LC_CODE_SIGNATURE dataoff usize"))?;

    let n_code_slots_u64 = sig_dataoff_u64.div_ceil(CS_PAGE_SIZE_4K as u64);
    let n_code_slots =
        u32::try_from(n_code_slots_u64).map_err(|_| MachORelocateError::NumericOverflow("nCodeSlots"))?;

    let sig_datasize_usize = adhoc_superblob_byte_len(options.code_sign_identifier.len(), n_code_slots)?;
    let sig_datasize = u32::try_from(sig_datasize_usize)
        .map_err(|_| MachORelocateError::NumericOverflow("LC_CODE_SIGNATURE datasize"))?;

    // Update LC_CODE_SIGNATURE dataoff and datasize.
    write_u32_le(&mut new_commands[code_sig_cmd_index], 8, sig_dataoff);
    write_u32_le(&mut new_commands[code_sig_cmd_index], 12, sig_datasize);

    // Update __LINKEDIT filesize and page-aligned vmsize.
    let new_file_end = sig_dataoff_u64
        .checked_add(u64::from(sig_datasize))
        .ok_or(MachORelocateError::NumericOverflow("signed binary size"))?;
    let new_linkedit_filesize = new_file_end
        .checked_sub(linkedit_seg.fileoff)
        .ok_or(MachORelocateError::NumericOverflow("__LINKEDIT filesize"))?;
    let new_linkedit_vmsize = align_up_u64(new_linkedit_filesize, parsed.arch.segment_page_size())?;
    write_u64_le(&mut new_commands[linkedit_seg.cmd_index], 32, new_linkedit_vmsize);
    write_u64_le(&mut new_commands[linkedit_seg.cmd_index], 48, new_linkedit_filesize);

    // Assemble pre-signature image so page 0 hashes include updated header,
    // rewritten load commands, LC_CODE_SIGNATURE, and __LINKEDIT fields.
    let total_output_len = sig_dataoff_usize
        .checked_add(sig_datasize_usize)
        .ok_or(MachORelocateError::NumericOverflow("output buffer capacity"))?;
    let mut out = Vec::with_capacity(total_output_len);
    out.extend_from_slice(&bytes[..code_payload_len]);
    out.resize(sig_dataoff_usize, 0);

    // Patch mach_header_64 ncmds and sizeofcmds.
    write_u32_le(&mut out, 16, new_ncmds);
    write_u32_le(&mut out, 20, new_sizeofcmds);

    // Zero-fill previous + new load-command region to erase stale store paths.
    let old_sizeofcmds_usize =
        usize::try_from(parsed.sizeofcmds).map_err(|_| MachORelocateError::NumericOverflow("old sizeofcmds usize"))?;
    let clear_end = MACH_HEADER_64_SIZE
        .checked_add(old_sizeofcmds_usize.max(new_sizeofcmds_usize))
        .ok_or(MachORelocateError::NumericOverflow("header clear bound"))?;
    if clear_end > sig_dataoff_usize {
        return Err(MachORelocateError::InsufficientHeaderPadding {
            required: u64::try_from(clear_end).unwrap_or(u64::MAX),
            available: u64::try_from(sig_dataoff_usize).unwrap_or(u64::MAX),
        });
    }
    out[MACH_HEADER_64_SIZE..clear_end].fill(0);

    let mut cursor = MACH_HEADER_64_SIZE;
    for cmd_bytes in &new_commands {
        let next = cursor
            .checked_add(cmd_bytes.len())
            .ok_or(MachORelocateError::NumericOverflow("load command cursor"))?;
        out[cursor..next].copy_from_slice(cmd_bytes);
        cursor = next;
    }

    // Compute 4 KiB SHA-256 code page hashes over out[0..sig_dataoff].
    let exec_seg_flags = if parsed.filetype == MH_EXECUTE {
        CS_EXECSEG_MAIN_BINARY
    } else {
        0
    };
    let (superblob, cd_hash_sha256) = build_adhoc_superblob(AdhocSignatureInput {
        image_prefix: &out[..sig_dataoff_usize],
        code_limit: sig_dataoff,
        identifier: &options.code_sign_identifier,
        exec_seg_base: text_seg.fileoff,
        exec_seg_limit: text_seg.filesize,
        exec_seg_flags,
    })?;
    debug_assert_eq!(superblob.len(), sig_datasize_usize);

    out.extend_from_slice(&superblob);

    // Fail-closed self-verification of both path cleanliness and every 4 KiB page hash.
    let verified = verify_relocatable_macho64(&out)?;
    let verified_sig = verified.code_signature.ok_or_else(|| {
        MachORelocateError::InvalidCodeSignature("verified output unexpectedly lacks LC_CODE_SIGNATURE".to_string())
    })?;
    debug_assert_eq!(verified_sig.cd_hash_sha256, cd_hash_sha256);

    let report = MachORelocateReport {
        arch: parsed.arch,
        filetype: parsed.filetype,
        ncmds: new_ncmds,
        sizeofcmds: new_sizeofcmds,
        header_limit: parsed.header_limit,
        rewrites,
        code_signature: CodeSignatureSummary {
            data_offset: sig_dataoff,
            data_size: sig_datasize,
            code_limit: sig_dataoff_u64,
            page_size_shift: CS_PAGE_SIZE_SHIFT_4K,
            code_slot_count: n_code_slots,
            flags: CS_ADHOC,
            identifier: options.code_sign_identifier.clone(),
            cd_hash_sha256,
        },
    };
    Ok((out, report))
}

/// Verifies that a 64-bit Mach-O binary contains a valid Apple Silicon ad-hoc
/// `LC_CODE_SIGNATURE` whose every 4 KiB SHA-256 CodeDirectory page hash matches
/// the binary's bytes up to `code_limit`.
pub fn verify_macho64_adhoc_signature(bytes: &[u8]) -> Result<ParsedCodeSignature, MachORelocateError> {
    let parsed = parse_macho64(bytes)?;
    let linkedit = parsed
        .linkedit_seg_index
        .map(|idx| &parsed.segments[idx])
        .ok_or(MachORelocateError::MissingLinkeditSegment)?;
    let sig_cmd = parsed.code_sig_cmd.as_ref().ok_or_else(|| {
        MachORelocateError::InvalidCodeSignature(
            "binary does not contain an LC_CODE_SIGNATURE load command".to_string(),
        )
    })?;

    let sig_off = u64::from(sig_cmd.dataoff);
    let sig_end = sig_off
        .checked_add(u64::from(sig_cmd.datasize))
        .ok_or(MachORelocateError::NumericOverflow("signature end"))?;
    let linkedit_end = linkedit
        .fileoff
        .checked_add(linkedit.filesize)
        .ok_or(MachORelocateError::NumericOverflow("__LINKEDIT end"))?;
    if sig_off < linkedit.fileoff || sig_end > linkedit_end {
        return Err(MachORelocateError::InvalidCodeSignature(
            "LC_CODE_SIGNATURE falls outside __LINKEDIT segment bounds".to_string(),
        ));
    }

    let sig = parse_code_signature_blob(bytes, sig_cmd.dataoff, sig_cmd.datasize)?;
    if (sig.flags & CS_ADHOC) == 0 {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "CodeDirectory flags 0x{:08x} do not set CS_ADHOC (0x{CS_ADHOC:08x})",
            sig.flags
        )));
    }
    if sig.hash_type != CS_HASHTYPE_SHA256 || sig.hash_size != CS_SHA256_HASH_SIZE {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "expected SHA-256 (type={CS_HASHTYPE_SHA256}, size={CS_SHA256_HASH_SIZE}), got type={} size={}",
            sig.hash_type, sig.hash_size
        )));
    }
    if sig.page_size_shift != CS_PAGE_SIZE_SHIFT_4K {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "expected 4 KiB pageSize shift {CS_PAGE_SIZE_SHIFT_4K}, got {}",
            sig.page_size_shift
        )));
    }
    if sig.code_limit != sig_off {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "CodeDirectory codeLimit ({}) does not match LC_CODE_SIGNATURE dataoff ({sig_off})",
            sig.code_limit
        )));
    }

    let code_limit_usize =
        usize::try_from(sig.code_limit).map_err(|_| MachORelocateError::NumericOverflow("code_limit usize"))?;
    if code_limit_usize > bytes.len() {
        return Err(MachORelocateError::Truncated {
            context: "signed image prefix",
        });
    }
    let expected_slots = code_limit_usize.div_ceil(CS_PAGE_SIZE_4K);
    if sig.code_slot_hashes.len() != expected_slots {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "CodeDirectory has {} code slots, expected {expected_slots} for codeLimit {code_limit_usize}",
            sig.code_slot_hashes.len()
        )));
    }

    for (page_idx, (chunk, expected_hash)) in
        bytes[..code_limit_usize].chunks(CS_PAGE_SIZE_4K).zip(sig.code_slot_hashes.iter()).enumerate()
    {
        let actual = sha256(chunk);
        if actual != *expected_hash {
            let page_index = u32::try_from(page_idx).map_err(|_| MachORelocateError::NumericOverflow("page index"))?;
            return Err(MachORelocateError::PageHashMismatch { page_index });
        }
    }

    Ok(sig)
}

/// Verifies that a 64-bit Mach-O binary has zero `/nix/store/` or
/// `/mantle/store/` references remaining in any dylib or `LC_RPATH` load command
/// AND carries a valid ad-hoc `LC_CODE_SIGNATURE` whose SHA-256 page hashes all
/// verify.
pub fn verify_relocatable_macho64(bytes: &[u8]) -> Result<MachO64Inspection, MachORelocateError> {
    let inspection = inspect_macho64(bytes)?;
    for (kind, value) in &inspection.path_commands {
        if contains_forbidden_store_ref(value) {
            return Err(MachORelocateError::ForbiddenStoreReferenceRemaining {
                kind: *kind,
                value: value.clone(),
            });
        }
    }
    let verified_sig = verify_macho64_adhoc_signature(bytes)?;
    Ok(MachO64Inspection {
        code_signature: Some(verified_sig),
        ..inspection
    })
}

fn parse_macho64(bytes: &[u8]) -> Result<ParsedMachO64, MachORelocateError> {
    if bytes.len() < MACH_HEADER_64_SIZE {
        return Err(MachORelocateError::Truncated {
            context: "mach_header_64",
        });
    }
    let magic = read_u32_le(bytes, 0)?;
    if magic != MH_MAGIC_64 {
        return Err(MachORelocateError::InvalidMagic(magic));
    }
    let cputype = read_u32_le(bytes, 4)?;
    let arch = match cputype {
        CPU_TYPE_ARM64 => MachO64Arch::Arm64Darwin,
        CPU_TYPE_X86_64 => MachO64Arch::X86_64Darwin,
        other => return Err(MachORelocateError::UnsupportedArchitecture(other)),
    };
    let filetype = read_u32_le(bytes, 12)?;
    let ncmds = read_u32_le(bytes, 16)?;
    let sizeofcmds = read_u32_le(bytes, 20)?;

    if ncmds > MAX_LOAD_COMMANDS {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: ncmds,
            reason: format!("ncmds {ncmds} exceeds safety bound {MAX_LOAD_COMMANDS}"),
        });
    }
    let sizeofcmds_usize =
        usize::try_from(sizeofcmds).map_err(|_| MachORelocateError::NumericOverflow("sizeofcmds"))?;
    let cmds_end = MACH_HEADER_64_SIZE
        .checked_add(sizeofcmds_usize)
        .ok_or(MachORelocateError::NumericOverflow("load commands end"))?;
    if cmds_end > bytes.len() {
        return Err(MachORelocateError::Truncated {
            context: "load commands table",
        });
    }

    let file_len_u64 = u64::try_from(bytes.len()).map_err(|_| MachORelocateError::NumericOverflow("file length"))?;
    let mut header_limit = file_len_u64;
    let mut commands = Vec::with_capacity(ncmds as usize);
    let mut path_commands = Vec::new();
    let mut segments = Vec::new();
    let mut text_seg_index = None;
    let mut linkedit_seg_index = None;
    let mut code_sig_cmd = None;

    let mut cursor = MACH_HEADER_64_SIZE;
    for cmd_idx in 0..ncmds {
        if cursor.checked_add(LOAD_COMMAND_HEADER_SIZE).is_none_or(|end| end > cmds_end) {
            return Err(MachORelocateError::MalformedLoadCommand {
                index: cmd_idx,
                reason: "load command header exceeds sizeofcmds".to_string(),
            });
        }
        let cmd = read_u32_le(bytes, cursor)?;
        let cmdsize = read_u32_le(bytes, cursor + 4)?;
        let cmdsize_usize = usize::try_from(cmdsize).map_err(|_| MachORelocateError::NumericOverflow("cmdsize"))?;
        if cmdsize_usize < LOAD_COMMAND_HEADER_SIZE || !cmdsize_usize.is_multiple_of(8) {
            return Err(MachORelocateError::MalformedLoadCommand {
                index: cmd_idx,
                reason: format!("cmdsize {cmdsize} must be >= 8 and 8-byte aligned"),
            });
        }
        let next = cursor
            .checked_add(cmdsize_usize)
            .ok_or(MachORelocateError::NumericOverflow("load command offset"))?;
        if next > cmds_end {
            return Err(MachORelocateError::MalformedLoadCommand {
                index: cmd_idx,
                reason: format!("cmdsize {cmdsize} extends past sizeofcmds ({cmds_end})"),
            });
        }

        let raw = bytes[cursor..next].to_vec();
        let command_vec_index = commands.len();

        if let Some(kind) = MachOPathCommandKind::from_cmd_id(cmd) {
            let (_, path) = parse_path_command_string(kind, &raw)?;
            path_commands.push((kind, path));
        } else if cmd == LC_SEGMENT_64 {
            let seg = parse_segment_64(cmd_idx, command_vec_index, &raw, file_len_u64, &mut header_limit)?;
            let seg_idx = segments.len();
            if seg.segname == "__TEXT" {
                if text_seg_index.is_some() {
                    return Err(MachORelocateError::MalformedLoadCommand {
                        index: cmd_idx,
                        reason: "duplicate __TEXT LC_SEGMENT_64".to_string(),
                    });
                }
                text_seg_index = Some(seg_idx);
            } else if seg.segname == "__LINKEDIT" {
                if linkedit_seg_index.is_some() {
                    return Err(MachORelocateError::MalformedLoadCommand {
                        index: cmd_idx,
                        reason: "duplicate __LINKEDIT LC_SEGMENT_64".to_string(),
                    });
                }
                linkedit_seg_index = Some(seg_idx);
            }
            segments.push(seg);
        } else if cmd == LC_CODE_SIGNATURE {
            if cmdsize_usize != LINKEDIT_DATA_COMMAND_SIZE {
                return Err(MachORelocateError::MalformedLoadCommand {
                    index: cmd_idx,
                    reason: format!("LC_CODE_SIGNATURE cmdsize must be {LINKEDIT_DATA_COMMAND_SIZE}, got {cmdsize}"),
                });
            }
            if code_sig_cmd.is_some() {
                return Err(MachORelocateError::MalformedLoadCommand {
                    index: cmd_idx,
                    reason: "duplicate LC_CODE_SIGNATURE".to_string(),
                });
            }
            let dataoff = read_u32_le(&raw, 8)?;
            let datasize = read_u32_le(&raw, 12)?;
            let sig_end = u64::from(dataoff)
                .checked_add(u64::from(datasize))
                .ok_or(MachORelocateError::NumericOverflow("LC_CODE_SIGNATURE end"))?;
            if sig_end > file_len_u64 {
                return Err(MachORelocateError::Truncated {
                    context: "LC_CODE_SIGNATURE payload",
                });
            }
            code_sig_cmd = Some(CodeSigCommandInfo {
                cmd_index: command_vec_index,
                dataoff,
                datasize,
            });
        }

        commands.push(ParsedLoadCommand { cmd, raw });
        cursor = next;
    }

    if cursor != cmds_end {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: ncmds,
            reason: format!("load commands consumed {cursor} bytes, expected {cmds_end}"),
        });
    }

    let cmds_end_u64 = u64::try_from(cmds_end).map_err(|_| MachORelocateError::NumericOverflow("cmds_end"))?;
    if cmds_end_u64 > header_limit {
        return Err(MachORelocateError::InsufficientHeaderPadding {
            required: cmds_end_u64,
            available: header_limit,
        });
    }

    Ok(ParsedMachO64 {
        arch,
        filetype,
        ncmds,
        sizeofcmds,
        header_limit,
        commands,
        path_commands,
        segments,
        text_seg_index,
        linkedit_seg_index,
        code_sig_cmd,
    })
}

fn parse_segment_64(
    cmd_idx: u32,
    command_vec_index: usize,
    raw: &[u8],
    file_len_u64: u64,
    header_limit: &mut u64,
) -> Result<Segment64Info, MachORelocateError> {
    if raw.len() < SEGMENT_64_FIXED_SIZE {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: cmd_idx,
            reason: format!("LC_SEGMENT_64 shorter than {SEGMENT_64_FIXED_SIZE} bytes"),
        });
    }
    let segname = parse_fixed_cstr(&raw[8..24])
        .map_err(|reason| MachORelocateError::MalformedLoadCommand { index: cmd_idx, reason })?;
    let vmsize = read_u64_le(raw, 32)?;
    let fileoff = read_u64_le(raw, 40)?;
    let filesize = read_u64_le(raw, 48)?;
    let nsects = read_u32_le(raw, 64)?;
    if nsects > MAX_SECTIONS_PER_SEGMENT {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: cmd_idx,
            reason: format!("segment {segname} nsects {nsects} exceeds bound {MAX_SECTIONS_PER_SEGMENT}"),
        });
    }
    let expected_len = SEGMENT_64_FIXED_SIZE
        .checked_add((nsects as usize).saturating_mul(SECTION_64_SIZE))
        .ok_or(MachORelocateError::NumericOverflow("segment_command_64 size"))?;
    if raw.len() != expected_len {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: cmd_idx,
            reason: format!(
                "LC_SEGMENT_64 {segname} cmdsize {} does not match nsects={nsects} (expected {expected_len})",
                raw.len()
            ),
        });
    }

    if filesize > 0 {
        let seg_end = fileoff.checked_add(filesize).ok_or(MachORelocateError::NumericOverflow("segment file range"))?;
        if seg_end > file_len_u64 {
            return Err(MachORelocateError::Truncated {
                context: "LC_SEGMENT_64 file payload",
            });
        }
    }

    if segname != "__PAGEZERO" && fileoff > 0 {
        *header_limit = (*header_limit).min(fileoff);
    }
    if segname == "__TEXT" && fileoff == 0 && filesize > 0 {
        *header_limit = (*header_limit).min(filesize);
    }

    for sect_idx in 0..(nsects as usize) {
        let sec_start = SEGMENT_64_FIXED_SIZE + sect_idx * SECTION_64_SIZE;
        let sec_size = read_u64_le(raw, sec_start + 40)?;
        let sec_offset = u64::from(read_u32_le(raw, sec_start + 48)?);
        let sec_flags = read_u32_le(raw, sec_start + 64)?;
        let sec_type = sec_flags & SECTION_TYPE_MASK;
        let is_zerofill = matches!(sec_type, S_ZEROFILL | S_GB_ZEROFILL | S_THREAD_LOCAL_ZEROFILL);

        if !is_zerofill && sec_offset > 0 {
            let sec_end = sec_offset
                .checked_add(sec_size)
                .ok_or(MachORelocateError::NumericOverflow("section_64 file range"))?;
            if sec_end > file_len_u64 {
                return Err(MachORelocateError::Truncated {
                    context: "section_64 file payload",
                });
            }
            *header_limit = (*header_limit).min(sec_offset);
        }
    }

    Ok(Segment64Info {
        cmd_index: command_vec_index,
        segname,
        vmsize,
        fileoff,
        filesize,
    })
}

fn parse_path_command_string(kind: MachOPathCommandKind, raw: &[u8]) -> Result<(usize, String), MachORelocateError> {
    let min_fixed = match kind {
        MachOPathCommandKind::Rpath => RPATH_COMMAND_FIXED_SIZE,
        MachOPathCommandKind::LoadDylib
        | MachOPathCommandKind::LoadWeakDylib
        | MachOPathCommandKind::ReexportDylib
        | MachOPathCommandKind::IdDylib => DYLIB_COMMAND_FIXED_SIZE,
    };
    if raw.len() < min_fixed {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: 0,
            reason: format!("{} shorter than {min_fixed} bytes", kind.as_str()),
        });
    }
    let str_offset =
        usize::try_from(read_u32_le(raw, 8)?).map_err(|_| MachORelocateError::NumericOverflow("lc_str offset"))?;
    if str_offset < min_fixed || str_offset >= raw.len() {
        return Err(MachORelocateError::MalformedLoadCommand {
            index: 0,
            reason: format!("{} string offset {str_offset} out of bounds for cmdsize {}", kind.as_str(), raw.len()),
        });
    }
    let tail = &raw[str_offset..];
    let nul_pos = tail.iter().position(|&b| b == 0).ok_or_else(|| MachORelocateError::MalformedLoadCommand {
        index: 0,
        reason: format!("{} string is missing NUL terminator", kind.as_str()),
    })?;
    let path = std::str::from_utf8(&tail[..nul_pos]).map_err(|err| MachORelocateError::MalformedLoadCommand {
        index: 0,
        reason: format!("{} string is not valid UTF-8: {err}", kind.as_str()),
    })?;
    Ok((str_offset, path.to_string()))
}

fn rebuild_path_command(original: &[u8], str_offset: usize, new_path: &str) -> Result<Vec<u8>, MachORelocateError> {
    if new_path.contains('\0') {
        return Err(MachORelocateError::StorePathCannotBeRelocated {
            original: new_path.to_string(),
            reason: "rewritten path must not contain NUL bytes".to_string(),
        });
    }
    let needed = str_offset
        .checked_add(new_path.len())
        .and_then(|n| n.checked_add(1))
        .ok_or(MachORelocateError::NumericOverflow("rewritten load command size"))?;
    let aligned = align_up_usize(needed, 8)?;
    let aligned_u32 =
        u32::try_from(aligned).map_err(|_| MachORelocateError::NumericOverflow("rewritten cmdsize u32"))?;

    let mut out = vec![0u8; aligned];
    out[..str_offset].copy_from_slice(&original[..str_offset]);
    write_u32_le(&mut out, 4, aligned_u32);
    out[str_offset..str_offset + new_path.len()].copy_from_slice(new_path.as_bytes());
    out[str_offset + new_path.len()] = 0;
    Ok(out)
}

fn is_relocatable_store_path(value: &str) -> bool {
    value.starts_with("/nix/store/") || value.starts_with("/mantle/store/")
}

fn contains_forbidden_store_ref(value: &str) -> bool {
    value == NIX_STORE_PREFIX
        || value == MANTLE_STORE_PREFIX
        || value.starts_with("/nix/store/")
        || value.starts_with("/mantle/store/")
        || value.contains("/nix/store/")
        || value.contains("/mantle/store/")
}

fn split_store_entry_and_rest(original: &str) -> Result<(&str, Option<&str>), MachORelocateError> {
    let after_store = original
        .strip_prefix("/nix/store/")
        .or_else(|| original.strip_prefix("/mantle/store/"))
        .ok_or_else(|| MachORelocateError::StorePathCannotBeRelocated {
            original: original.to_string(),
            reason: "path does not begin with /nix/store/ or /mantle/store/".to_string(),
        })?;
    let (entry, rest) = match after_store.split_once('/') {
        Some((entry, rest)) => {
            let trimmed_rest = rest.trim_start_matches('/');
            (entry, (!trimmed_rest.is_empty()).then_some(trimmed_rest))
        }
        None => (after_store, None),
    };
    if entry.is_empty() || entry == "." || entry == ".." {
        return Err(MachORelocateError::StorePathCannotBeRelocated {
            original: original.to_string(),
            reason: "store entry segment is empty or invalid".to_string(),
        });
    }
    Ok((entry, rest))
}

fn format_loader_path(up_depth: usize, suffix: &str) -> String {
    let bounded_depth = up_depth.min(64);
    if bounded_depth == 0 {
        format!("@loader_path/{suffix}")
    } else {
        let ups = "../".repeat(bounded_depth);
        format!("@loader_path/{ups}{suffix}")
    }
}

fn rewrite_store_path(
    original: &str,
    kind: MachOPathCommandKind,
    mode: &MachORelocateMode,
) -> Result<String, MachORelocateError> {
    let (entry, rest_opt) = split_store_entry_and_rest(original)?;
    match mode {
        MachORelocateMode::LoaderPathStoreRelative { up_depth } => {
            let suffix = match rest_opt {
                Some(rest) => format!("{entry}/{rest}"),
                None => entry.to_string(),
            };
            Ok(format_loader_path(*up_depth, &suffix))
        }
        MachORelocateMode::LoaderPathPackageRelative { up_depth } => {
            let rest = rest_opt.ok_or_else(|| MachORelocateError::StorePathCannotBeRelocated {
                original: original.to_string(),
                reason: "package-relative relocation requires a subpath inside the store entry".to_string(),
            })?;
            Ok(format_loader_path(*up_depth, rest))
        }
        MachORelocateMode::RpathBasename { rpath_up_depth } => match kind {
            MachOPathCommandKind::Rpath => {
                let rest = rest_opt.ok_or_else(|| MachORelocateError::StorePathCannotBeRelocated {
                    original: original.to_string(),
                    reason: "LC_RPATH relocation requires a subpath inside the store entry".to_string(),
                })?;
                Ok(format_loader_path(*rpath_up_depth, rest))
            }
            MachOPathCommandKind::LoadDylib
            | MachOPathCommandKind::LoadWeakDylib
            | MachOPathCommandKind::ReexportDylib
            | MachOPathCommandKind::IdDylib => {
                let rest = rest_opt.ok_or_else(|| MachORelocateError::StorePathCannotBeRelocated {
                    original: original.to_string(),
                    reason: "dylib install name must include a library filename".to_string(),
                })?;
                let basename = rest.rsplit('/').next().filter(|s| !s.is_empty()).ok_or_else(|| {
                    MachORelocateError::StorePathCannotBeRelocated {
                        original: original.to_string(),
                        reason: "dylib install name has no non-empty filename".to_string(),
                    }
                })?;
                Ok(format!("@rpath/{basename}"))
            }
        },
        MachORelocateMode::RpathPackageRelative { rpath_up_depth } => {
            let rest = rest_opt.ok_or_else(|| MachORelocateError::StorePathCannotBeRelocated {
                original: original.to_string(),
                reason: "package-relative @rpath relocation requires a subpath inside the store entry".to_string(),
            })?;
            match kind {
                MachOPathCommandKind::Rpath => Ok(format_loader_path(*rpath_up_depth, rest)),
                MachOPathCommandKind::LoadDylib
                | MachOPathCommandKind::LoadWeakDylib
                | MachOPathCommandKind::ReexportDylib
                | MachOPathCommandKind::IdDylib => Ok(format!("@rpath/{rest}")),
            }
        }
        MachORelocateMode::RpathStoreRelative { rpath_up_depth } => {
            let suffix = match rest_opt {
                Some(rest) => format!("{entry}/{rest}"),
                None => entry.to_string(),
            };
            match kind {
                MachOPathCommandKind::Rpath => Ok(format_loader_path(*rpath_up_depth, &suffix)),
                MachOPathCommandKind::LoadDylib
                | MachOPathCommandKind::LoadWeakDylib
                | MachOPathCommandKind::ReexportDylib
                | MachOPathCommandKind::IdDylib => Ok(format!("@rpath/{suffix}")),
            }
        }
    }
}

struct AdhocSignatureInput<'a> {
    image_prefix: &'a [u8],
    code_limit: u32,
    identifier: &'a str,
    exec_seg_base: u64,
    exec_seg_limit: u64,
    exec_seg_flags: u64,
}

fn adhoc_superblob_byte_len(identifier_len: usize, n_code_slots: u32) -> Result<usize, MachORelocateError> {
    let ident_len = identifier_len.checked_add(1).ok_or(MachORelocateError::NumericOverflow("identifier length"))?;
    let hash_offset = CODEDIRECTORY_HEADER_SIZE
        .checked_add(ident_len)
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory hashOffset"))?;
    let hashes_bytes = (n_code_slots as usize)
        .checked_mul(usize::from(CS_SHA256_HASH_SIZE))
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory hashes size"))?;
    let cd_len = hash_offset
        .checked_add(hashes_bytes)
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory length"))?;
    SUPERBLOB_ONE_SLOT_PREFIX_SIZE
        .checked_add(cd_len)
        .ok_or(MachORelocateError::NumericOverflow("SuperBlob length"))
}

fn build_adhoc_superblob(input: AdhocSignatureInput<'_>) -> Result<(Vec<u8>, [u8; 32]), MachORelocateError> {
    let code_limit_usize =
        usize::try_from(input.code_limit).map_err(|_| MachORelocateError::NumericOverflow("codeLimit"))?;
    debug_assert_eq!(input.image_prefix.len(), code_limit_usize);

    let n_code_slots_usize = code_limit_usize.div_ceil(CS_PAGE_SIZE_4K);
    let n_code_slots =
        u32::try_from(n_code_slots_usize).map_err(|_| MachORelocateError::NumericOverflow("nCodeSlots"))?;

    let ident_offset = CODEDIRECTORY_HEADER_SIZE as u32;
    let hash_offset_usize = CODEDIRECTORY_HEADER_SIZE
        .checked_add(input.identifier.len())
        .and_then(|n| n.checked_add(1))
        .ok_or(MachORelocateError::NumericOverflow("hashOffset"))?;
    let hash_offset =
        u32::try_from(hash_offset_usize).map_err(|_| MachORelocateError::NumericOverflow("hashOffset u32"))?;

    let cd_len_usize = hash_offset_usize
        .checked_add(n_code_slots_usize.saturating_mul(usize::from(CS_SHA256_HASH_SIZE)))
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory length"))?;
    let cd_len =
        u32::try_from(cd_len_usize).map_err(|_| MachORelocateError::NumericOverflow("CodeDirectory length u32"))?;

    let superblob_len_usize = SUPERBLOB_ONE_SLOT_PREFIX_SIZE
        .checked_add(cd_len_usize)
        .ok_or(MachORelocateError::NumericOverflow("SuperBlob length"))?;
    let superblob_len =
        u32::try_from(superblob_len_usize).map_err(|_| MachORelocateError::NumericOverflow("SuperBlob length u32"))?;

    let mut cd = Vec::with_capacity(cd_len_usize);
    cd.extend_from_slice(&CS_MAGIC_CODEDIRECTORY.to_be_bytes()); // 0..4 magic
    cd.extend_from_slice(&cd_len.to_be_bytes()); // 4..8 length
    cd.extend_from_slice(&CS_CODEDIRECTORY_VERSION.to_be_bytes()); // 8..12 version (0x20400)
    cd.extend_from_slice(&CS_ADHOC.to_be_bytes()); // 12..16 flags (CS_ADHOC)
    cd.extend_from_slice(&hash_offset.to_be_bytes()); // 16..20 hashOffset
    cd.extend_from_slice(&ident_offset.to_be_bytes()); // 20..24 identOffset
    cd.extend_from_slice(&0u32.to_be_bytes()); // 24..28 nSpecialSlots
    cd.extend_from_slice(&n_code_slots.to_be_bytes()); // 28..32 nCodeSlots
    cd.extend_from_slice(&input.code_limit.to_be_bytes()); // 32..36 codeLimit
    cd.push(CS_SHA256_HASH_SIZE); // 36 hashSize (32)
    cd.push(CS_HASHTYPE_SHA256); // 37 hashType (2 = SHA-256)
    cd.push(0); // 38 platform
    cd.push(CS_PAGE_SIZE_SHIFT_4K); // 39 pageSize (12 = 4 KiB)
    cd.extend_from_slice(&0u32.to_be_bytes()); // 40..44 spare2
    cd.extend_from_slice(&0u32.to_be_bytes()); // 44..48 scatterOffset
    cd.extend_from_slice(&0u32.to_be_bytes()); // 48..52 teamOffset
    cd.extend_from_slice(&0u32.to_be_bytes()); // 52..56 spare3
    cd.extend_from_slice(&0u64.to_be_bytes()); // 56..64 codeLimit64 (0 when codeLimit fits u32)
    cd.extend_from_slice(&input.exec_seg_base.to_be_bytes()); // 64..72 execSegBase
    cd.extend_from_slice(&input.exec_seg_limit.to_be_bytes()); // 72..80 execSegLimit
    cd.extend_from_slice(&input.exec_seg_flags.to_be_bytes()); // 80..88 execSegFlags
    debug_assert_eq!(cd.len(), CODEDIRECTORY_HEADER_SIZE);

    cd.extend_from_slice(input.identifier.as_bytes());
    cd.push(0);
    debug_assert_eq!(cd.len(), hash_offset_usize);

    for page in input.image_prefix.chunks(CS_PAGE_SIZE_4K) {
        cd.extend_from_slice(&sha256(page));
    }
    debug_assert_eq!(cd.len(), cd_len_usize);

    let cd_hash_sha256 = sha256(&cd);

    let mut superblob = Vec::with_capacity(superblob_len_usize);
    superblob.extend_from_slice(&CS_MAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    superblob.extend_from_slice(&superblob_len.to_be_bytes());
    superblob.extend_from_slice(&1u32.to_be_bytes());
    superblob.extend_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
    superblob.extend_from_slice(&(SUPERBLOB_ONE_SLOT_PREFIX_SIZE as u32).to_be_bytes());
    superblob.extend_from_slice(&cd);
    debug_assert_eq!(superblob.len(), superblob_len_usize);

    Ok((superblob, cd_hash_sha256))
}

fn parse_code_signature_blob(
    bytes: &[u8],
    data_offset: u32,
    data_size: u32,
) -> Result<ParsedCodeSignature, MachORelocateError> {
    let start = usize::try_from(data_offset).map_err(|_| MachORelocateError::NumericOverflow("data_offset"))?;
    let size = usize::try_from(data_size).map_err(|_| MachORelocateError::NumericOverflow("data_size"))?;
    let end = start.checked_add(size).ok_or(MachORelocateError::NumericOverflow("code signature slice end"))?;
    if end > bytes.len() || size < SUPERBLOB_HEADER_SIZE {
        return Err(MachORelocateError::InvalidCodeSignature("LC_CODE_SIGNATURE slice is truncated".to_string()));
    }
    let sb = &bytes[start..end];
    let sb_magic = read_u32_be(sb, 0)?;
    if sb_magic != CS_MAGIC_EMBEDDED_SIGNATURE {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "unexpected SuperBlob magic 0x{sb_magic:08x} (expected 0x{CS_MAGIC_EMBEDDED_SIGNATURE:08x})"
        )));
    }
    let sb_length =
        usize::try_from(read_u32_be(sb, 4)?).map_err(|_| MachORelocateError::NumericOverflow("SuperBlob length"))?;
    if sb_length < SUPERBLOB_HEADER_SIZE || sb_length > sb.len() {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "SuperBlob length {sb_length} out of bounds for datasize {}",
            sb.len()
        )));
    }
    let count = read_u32_be(sb, 8)?;
    let index_table_end = SUPERBLOB_HEADER_SIZE
        .checked_add((count as usize).saturating_mul(BLOB_INDEX_SIZE))
        .ok_or(MachORelocateError::NumericOverflow("SuperBlob index table"))?;
    if index_table_end > sb_length {
        return Err(MachORelocateError::InvalidCodeSignature(
            "SuperBlob blob index table exceeds SuperBlob length".to_string(),
        ));
    }

    let mut cd_offset = None;
    for i in 0..(count as usize) {
        let entry_off = SUPERBLOB_HEADER_SIZE + i * BLOB_INDEX_SIZE;
        let slot_type = read_u32_be(sb, entry_off)?;
        let blob_off = read_u32_be(sb, entry_off + 4)?;
        if slot_type == CSSLOT_CODEDIRECTORY {
            cd_offset = Some(
                usize::try_from(blob_off).map_err(|_| MachORelocateError::NumericOverflow("CodeDirectory offset"))?,
            );
            break;
        }
    }
    let cd_start = cd_offset.ok_or_else(|| {
        MachORelocateError::InvalidCodeSignature("SuperBlob does not contain CSSLOT_CODEDIRECTORY".to_string())
    })?;
    if cd_start.checked_add(44).is_none_or(|min_end| min_end > sb_length) {
        return Err(MachORelocateError::InvalidCodeSignature(
            "CodeDirectory header exceeds SuperBlob bounds".to_string(),
        ));
    }
    let cd_magic = read_u32_be(sb, cd_start)?;
    if cd_magic != CS_MAGIC_CODEDIRECTORY {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "unexpected CodeDirectory magic 0x{cd_magic:08x} (expected 0x{CS_MAGIC_CODEDIRECTORY:08x})"
        )));
    }
    let cd_length = usize::try_from(read_u32_be(sb, cd_start + 4)?)
        .map_err(|_| MachORelocateError::NumericOverflow("CodeDirectory length"))?;
    let cd_end = cd_start.checked_add(cd_length).ok_or(MachORelocateError::NumericOverflow("CodeDirectory end"))?;
    if cd_length < 44 || cd_end > sb_length {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "CodeDirectory length {cd_length} out of bounds for SuperBlob length {sb_length}"
        )));
    }
    let cd = &sb[cd_start..cd_end];

    let version = read_u32_be(cd, 8)?;
    let flags = read_u32_be(cd, 12)?;
    let hash_offset =
        usize::try_from(read_u32_be(cd, 16)?).map_err(|_| MachORelocateError::NumericOverflow("hashOffset"))?;
    let ident_offset =
        usize::try_from(read_u32_be(cd, 20)?).map_err(|_| MachORelocateError::NumericOverflow("identOffset"))?;
    let n_code_slots =
        usize::try_from(read_u32_be(cd, 28)?).map_err(|_| MachORelocateError::NumericOverflow("nCodeSlots"))?;
    let code_limit_32 = read_u32_be(cd, 32)?;
    let hash_size = cd[36];
    let hash_type = cd[37];
    let page_size_shift = cd[39];

    let code_limit = if version >= 0x0002_0300 && cd.len() >= 64 {
        let limit_64 = read_u64_be(cd, 56)?;
        if limit_64 != 0 {
            limit_64
        } else {
            u64::from(code_limit_32)
        }
    } else {
        u64::from(code_limit_32)
    };

    let (exec_seg_base, exec_seg_limit, exec_seg_flags) = if version >= CS_CODEDIRECTORY_VERSION && cd.len() >= 88 {
        (read_u64_be(cd, 64)?, read_u64_be(cd, 72)?, read_u64_be(cd, 80)?)
    } else {
        (0, 0, 0)
    };

    if ident_offset >= cd.len() {
        return Err(MachORelocateError::InvalidCodeSignature("CodeDirectory identOffset out of bounds".to_string()));
    }
    let ident_tail = &cd[ident_offset..];
    let ident_nul = ident_tail.iter().position(|&b| b == 0).ok_or_else(|| {
        MachORelocateError::InvalidCodeSignature("CodeDirectory identifier is not NUL-terminated".to_string())
    })?;
    let identifier = std::str::from_utf8(&ident_tail[..ident_nul])
        .map_err(|err| MachORelocateError::InvalidCodeSignature(format!("CodeDirectory identifier non-UTF-8: {err}")))?
        .to_string();

    if hash_size != CS_SHA256_HASH_SIZE {
        return Err(MachORelocateError::InvalidCodeSignature(format!(
            "unsupported CodeDirectory hashSize {hash_size} (expected {CS_SHA256_HASH_SIZE})"
        )));
    }
    let hashes_total = n_code_slots
        .checked_mul(usize::from(hash_size))
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory slot table size"))?;
    let hashes_end = hash_offset
        .checked_add(hashes_total)
        .ok_or(MachORelocateError::NumericOverflow("CodeDirectory slot table end"))?;
    if hashes_end > cd.len() {
        return Err(MachORelocateError::InvalidCodeSignature(
            "CodeDirectory code hash slots exceed CodeDirectory length".to_string(),
        ));
    }

    let mut code_slot_hashes = Vec::with_capacity(n_code_slots);
    for slot in 0..n_code_slots {
        let slot_off = hash_offset + slot * 32;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&cd[slot_off..slot_off + 32]);
        code_slot_hashes.push(digest);
    }

    let cd_hash_sha256 = sha256(cd);

    Ok(ParsedCodeSignature {
        data_offset,
        data_size,
        version,
        flags,
        code_limit,
        hash_size,
        hash_type,
        page_size_shift,
        exec_seg_base,
        exec_seg_limit,
        exec_seg_flags,
        identifier,
        code_slot_hashes,
        cd_hash_sha256,
    })
}

fn validate_identifier(identifier: &str) -> Result<(), MachORelocateError> {
    if identifier.is_empty() {
        return Err(MachORelocateError::InvalidIdentifier("identifier must not be empty".to_string()));
    }
    if identifier.len() > MAX_IDENTIFIER_BYTES {
        return Err(MachORelocateError::InvalidIdentifier(format!(
            "identifier length {} exceeds max {MAX_IDENTIFIER_BYTES}",
            identifier.len()
        )));
    }
    if identifier.contains('\0') {
        return Err(MachORelocateError::InvalidIdentifier("identifier must not contain NUL bytes".to_string()));
    }
    Ok(())
}

fn parse_fixed_cstr(raw: &[u8]) -> Result<String, String> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    std::str::from_utf8(&raw[..end])
        .map(str::to_string)
        .map_err(|err| format!("segment name is not valid UTF-8: {err}"))
}

fn align_up_usize(value: usize, align: usize) -> Result<usize, MachORelocateError> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    value.checked_add(mask).map(|v| v & !mask).ok_or(MachORelocateError::NumericOverflow("alignment"))
}

fn align_up_u64(value: u64, align: u64) -> Result<u64, MachORelocateError> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    value
        .checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(MachORelocateError::NumericOverflow("alignment u64"))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, MachORelocateError> {
    let end = offset.checked_add(4).ok_or(MachORelocateError::NumericOverflow("read_u32_le offset"))?;
    let slice = bytes.get(offset..end).ok_or(MachORelocateError::Truncated {
        context: "u32 little-endian field",
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, MachORelocateError> {
    let end = offset.checked_add(8).ok_or(MachORelocateError::NumericOverflow("read_u64_le offset"))?;
    let slice = bytes.get(offset..end).ok_or(MachORelocateError::Truncated {
        context: "u64 little-endian field",
    })?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Result<u32, MachORelocateError> {
    let end = offset.checked_add(4).ok_or(MachORelocateError::NumericOverflow("read_u32_be offset"))?;
    let slice = bytes.get(offset..end).ok_or(MachORelocateError::Truncated {
        context: "u32 big-endian field",
    })?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_be(bytes: &[u8], offset: usize) -> Result<u64, MachORelocateError> {
    let end = offset.checked_add(8).ok_or(MachORelocateError::NumericOverflow("read_u64_be offset"))?;
    let slice = bytes.get(offset..end).ok_or(MachORelocateError::Truncated {
        context: "u64 big-endian field",
    })?;
    Ok(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn write_u32_le(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// Computes the FIPS 180-4 SHA-256 digest of `data` using `mantle-platform`'s
/// pure-Rust, memory-safe SHA-256 implementation.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    sha256_bytes(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_digest(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    fn make_dylib_cmd(cmd: u32, path: &str) -> Vec<u8> {
        let needed = DYLIB_COMMAND_FIXED_SIZE + path.len() + 1;
        let aligned = (needed + 7) & !7;
        let mut buf = vec![0u8; aligned];
        write_u32_le(&mut buf, 0, cmd);
        write_u32_le(&mut buf, 4, aligned as u32);
        write_u32_le(&mut buf, 8, DYLIB_COMMAND_FIXED_SIZE as u32);
        write_u32_le(&mut buf, 12, 2); // timestamp
        write_u32_le(&mut buf, 16, 0x0001_0000); // current_version 1.0.0
        write_u32_le(&mut buf, 20, 0x0001_0000); // compat_version 1.0.0
        buf[DYLIB_COMMAND_FIXED_SIZE..DYLIB_COMMAND_FIXED_SIZE + path.len()].copy_from_slice(path.as_bytes());
        buf
    }

    fn make_rpath_cmd(path: &str) -> Vec<u8> {
        let needed = RPATH_COMMAND_FIXED_SIZE + path.len() + 1;
        let aligned = (needed + 7) & !7;
        let mut buf = vec![0u8; aligned];
        write_u32_le(&mut buf, 0, LC_RPATH);
        write_u32_le(&mut buf, 4, aligned as u32);
        write_u32_le(&mut buf, 8, RPATH_COMMAND_FIXED_SIZE as u32);
        buf[RPATH_COMMAND_FIXED_SIZE..RPATH_COMMAND_FIXED_SIZE + path.len()].copy_from_slice(path.as_bytes());
        buf
    }

    fn make_segment_64_cmd(
        segname: &str,
        vmaddr: u64,
        vmsize: u64,
        fileoff: u64,
        filesize: u64,
        sections: &[(&str, u64, u64, u32)],
    ) -> Vec<u8> {
        let cmdsize = SEGMENT_64_FIXED_SIZE + sections.len() * SECTION_64_SIZE;
        let mut buf = vec![0u8; cmdsize];
        write_u32_le(&mut buf, 0, LC_SEGMENT_64);
        write_u32_le(&mut buf, 4, cmdsize as u32);
        let seg_bytes = segname.as_bytes();
        buf[8..8 + seg_bytes.len()].copy_from_slice(seg_bytes);
        write_u64_le(&mut buf, 24, vmaddr);
        write_u64_le(&mut buf, 32, vmsize);
        write_u64_le(&mut buf, 40, fileoff);
        write_u64_le(&mut buf, 48, filesize);
        write_u32_le(&mut buf, 56, 5); // maxprot
        write_u32_le(&mut buf, 60, 5); // initprot
        write_u32_le(&mut buf, 64, sections.len() as u32);
        for (idx, &(sectname, addr, size, offset)) in sections.iter().enumerate() {
            let off = SEGMENT_64_FIXED_SIZE + idx * SECTION_64_SIZE;
            buf[off..off + sectname.len()].copy_from_slice(sectname.as_bytes());
            buf[off + 16..off + 16 + seg_bytes.len()].copy_from_slice(seg_bytes);
            write_u64_le(&mut buf, off + 32, addr);
            write_u64_le(&mut buf, off + 40, size);
            write_u32_le(&mut buf, off + 48, offset);
            write_u32_le(&mut buf, off + 52, 2); // align 2^2
            write_u32_le(&mut buf, off + 64, 0x8000_0400); // S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS
        }
        buf
    }

    struct SyntheticMachOSpec<'a> {
        arch: MachO64Arch,
        filetype: u32,
        text_section_offset: u32,
        text_segment_size: u64,
        linkedit_payload: &'a [u8],
        path_commands: Vec<Vec<u8>>,
    }

    fn build_synthetic_macho64(spec: SyntheticMachOSpec<'_>) -> Vec<u8> {
        let mut cmds = Vec::new();
        cmds.push(make_segment_64_cmd("__PAGEZERO", 0, 0x1_0000_0000, 0, 0, &[]));
        let text_sect_size = spec.text_segment_size - u64::from(spec.text_section_offset);
        cmds.push(make_segment_64_cmd("__TEXT", 0x1_0000_0000, spec.text_segment_size, 0, spec.text_segment_size, &[
            (
                "__text",
                0x1_0000_0000 + u64::from(spec.text_section_offset),
                text_sect_size,
                spec.text_section_offset,
            ),
        ]));
        let linkedit_off = spec.text_segment_size;
        let linkedit_filesize = spec.linkedit_payload.len() as u64;
        let linkedit_vmsize = align_up_u64(linkedit_filesize.max(1), spec.arch.segment_page_size()).unwrap();
        cmds.push(make_segment_64_cmd(
            "__LINKEDIT",
            0x1_0000_0000 + spec.text_segment_size,
            linkedit_vmsize,
            linkedit_off,
            linkedit_filesize,
            &[],
        ));
        cmds.extend(spec.path_commands);

        let ncmds = cmds.len() as u32;
        let sizeofcmds: u32 = cmds.iter().map(|c| c.len() as u32).sum();
        assert!(
            MACH_HEADER_64_SIZE + (sizeofcmds as usize) <= (spec.text_section_offset as usize),
            "synthetic fixture header exceeds text_section_offset"
        );

        let total_len = (linkedit_off + linkedit_filesize) as usize;
        let mut buf = vec![0u8; total_len];
        write_u32_le(&mut buf, 0, MH_MAGIC_64);
        write_u32_le(&mut buf, 4, spec.arch.cputype());
        write_u32_le(&mut buf, 8, 0); // cpusubtype
        write_u32_le(&mut buf, 12, spec.filetype);
        write_u32_le(&mut buf, 16, ncmds);
        write_u32_le(&mut buf, 20, sizeofcmds);
        write_u32_le(&mut buf, 24, 0x0020_0085); // MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL | MH_PIE

        let mut cursor = MACH_HEADER_64_SIZE;
        for cmd in &cmds {
            buf[cursor..cursor + cmd.len()].copy_from_slice(cmd);
            cursor += cmd.len();
        }

        // Fill __text with deterministic arm64-like machine instruction words spanning multiple 4 KiB
        // pages.
        let text_start = spec.text_section_offset as usize;
        let text_end = spec.text_segment_size as usize;
        for (i, word_slot) in buf[text_start..text_end].chunks_exact_mut(4).enumerate() {
            let insn = 0xD503_201Fu32.wrapping_add((i as u32).wrapping_mul(0x0001_0001));
            word_slot.copy_from_slice(&insn.to_le_bytes());
        }

        // Copy __LINKEDIT payload.
        let le_start = linkedit_off as usize;
        buf[le_start..le_start + spec.linkedit_payload.len()].copy_from_slice(spec.linkedit_payload);
        buf
    }

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        assert_eq!(hex_digest(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex_digest(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex_digest(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            hex_digest(&sha256(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn relocate_arm64_macho64_rewrites_all_store_cmds_and_verifies_every_4k_page_hash() {
        let original = build_synthetic_macho64(SyntheticMachOSpec {
            arch: MachO64Arch::Arm64Darwin,
            filetype: MH_EXECUTE,
            text_section_offset: 0x1000,
            text_segment_size: 0x4000,      // 16 KiB = 4 code pages
            linkedit_payload: &[0xAB; 517], // non-16-byte-aligned payload -> partial 5th code page!
            path_commands: vec![
                make_dylib_cmd(LC_ID_DYLIB, "/nix/store/0123456789abcdef0123456789abcdef-app-1.0/lib/libapp.dylib"),
                make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.2/lib/libfoo.dylib"),
                make_dylib_cmd(
                    LC_LOAD_WEAK_DYLIB,
                    "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-opt-2.0/lib/libopt.dylib",
                ),
                make_dylib_cmd(
                    LC_REEXPORT_DYLIB,
                    "/nix/store/cccccccccccccccccccccccccccccccc-reexp-3.0/lib/libreexp.dylib",
                ),
                make_dylib_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"),
                make_rpath_cmd("/mantle/store/dddddddddddddddddddddddddddddddd-deps-1.0/lib"),
            ],
        });

        let original_text = original[0x1000..0x4000].to_vec();
        let original_linkedit = original[0x4000..0x4000 + 517].to_vec();

        let (relocated, report) = relocate_macho64(&original, &MachORelocateOptions {
            mode: MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
            code_sign_identifier: "dev.mantle.test.arm64-app".to_string(),
        })
        .expect("arm64 Mach-O64 relocation and ad-hoc code signing must succeed");

        // Verify __text and existing __LINKEDIT payload bytes are completely untouched.
        assert_eq!(&relocated[0x1000..0x4000], original_text.as_slice());
        assert_eq!(&relocated[0x4000..0x4000 + 517], original_linkedit.as_slice());

        // Verify report metadata and all 5 rewritten load commands (preserving libSystem.B.dylib).
        assert_eq!(report.arch, MachO64Arch::Arm64Darwin);
        assert_eq!(report.filetype, MH_EXECUTE);
        assert_eq!(report.rewrites.len(), 5);
        assert_eq!(report.rewrites[0], MachORewrittenCommand {
            kind: MachOPathCommandKind::IdDylib,
            original: "/nix/store/0123456789abcdef0123456789abcdef-app-1.0/lib/libapp.dylib".to_string(),
            rewritten: "@loader_path/../lib/libapp.dylib".to_string(),
        });
        assert_eq!(report.rewrites[1], MachORewrittenCommand {
            kind: MachOPathCommandKind::LoadDylib,
            original: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.2/lib/libfoo.dylib".to_string(),
            rewritten: "@loader_path/../lib/libfoo.dylib".to_string(),
        });
        assert_eq!(report.rewrites[2], MachORewrittenCommand {
            kind: MachOPathCommandKind::LoadWeakDylib,
            original: "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-opt-2.0/lib/libopt.dylib".to_string(),
            rewritten: "@loader_path/../lib/libopt.dylib".to_string(),
        });
        assert_eq!(report.rewrites[3], MachORewrittenCommand {
            kind: MachOPathCommandKind::ReexportDylib,
            original: "/nix/store/cccccccccccccccccccccccccccccccc-reexp-3.0/lib/libreexp.dylib".to_string(),
            rewritten: "@loader_path/../lib/libreexp.dylib".to_string(),
        });
        assert_eq!(report.rewrites[4], MachORewrittenCommand {
            kind: MachOPathCommandKind::Rpath,
            original: "/mantle/store/dddddddddddddddddddddddddddddddd-deps-1.0/lib".to_string(),
            rewritten: "@loader_path/../lib".to_string(),
        });

        // Verify zero stale /nix/store/ or /mantle/store/ strings linger in header padding.
        let header_slice = &relocated[..0x1000];
        assert!(
            !header_slice.windows(b"/nix/store/".len()).any(|w| w == b"/nix/store/"),
            "stale /nix/store/ bytes must be scrubbed from header padding"
        );
        assert!(
            !header_slice.windows(b"/mantle/store/".len()).any(|w| w == b"/mantle/store/"),
            "stale /mantle/store/ bytes must be scrubbed from header padding"
        );

        // Independently re-parse the relocated Mach-O binary and inspect every load command.
        let inspected = inspect_macho64(&relocated).expect("relocated Mach-O must re-parse cleanly");
        assert_eq!(inspected.path_commands, vec![
            (MachOPathCommandKind::IdDylib, "@loader_path/../lib/libapp.dylib".to_string()),
            (MachOPathCommandKind::LoadDylib, "@loader_path/../lib/libfoo.dylib".to_string()),
            (MachOPathCommandKind::LoadWeakDylib, "@loader_path/../lib/libopt.dylib".to_string()),
            (MachOPathCommandKind::ReexportDylib, "@loader_path/../lib/libreexp.dylib".to_string()),
            (MachOPathCommandKind::LoadDylib, "/usr/lib/libSystem.B.dylib".to_string()),
            (MachOPathCommandKind::Rpath, "@loader_path/../lib".to_string()),
        ]);

        // Verify __LINKEDIT filesize/vmsize and LC_CODE_SIGNATURE offsets & raw SuperBlob fields.
        let sig = inspected.code_signature.expect("LC_CODE_SIGNATURE must be present");
        let expected_sig_off = align_up_u64(0x4000 + 517, 16).unwrap() as u32;
        assert_eq!(sig.data_offset, expected_sig_off);
        assert_eq!(sig.data_offset % 16, 0);
        assert_eq!(sig.version, CS_CODEDIRECTORY_VERSION);
        assert_eq!(sig.flags, CS_ADHOC);
        assert_eq!(sig.hash_type, CS_HASHTYPE_SHA256);
        assert_eq!(sig.hash_size, CS_SHA256_HASH_SIZE);
        assert_eq!(sig.page_size_shift, CS_PAGE_SIZE_SHIFT_4K);
        assert_eq!(sig.code_limit, u64::from(expected_sig_off));
        assert_eq!(sig.exec_seg_base, 0);
        assert_eq!(sig.exec_seg_limit, 0x4000);
        assert_eq!(sig.exec_seg_flags, CS_EXECSEG_MAIN_BINARY);
        assert_eq!(sig.identifier, "dev.mantle.test.arm64-app");

        let linkedit_off = inspected.linkedit_fileoff.unwrap();
        let linkedit_filesize = inspected.linkedit_filesize.unwrap();
        let linkedit_vmsize = inspected.linkedit_vmsize.unwrap();
        assert_eq!(linkedit_off, 0x4000);
        assert_eq!(linkedit_off + linkedit_filesize, u64::from(sig.data_offset) + u64::from(sig.data_size));
        assert_eq!(linkedit_off + linkedit_filesize, relocated.len() as u64);
        assert_eq!(linkedit_vmsize % MachO64Arch::Arm64Darwin.segment_page_size(), 0);
        assert!(linkedit_vmsize >= linkedit_filesize);

        // Explicitly check raw SuperBlob and CodeDirectory big-endian magics.
        let sb_off = sig.data_offset as usize;
        assert_eq!(read_u32_be(&relocated, sb_off).unwrap(), CS_MAGIC_EMBEDDED_SIGNATURE);
        assert_eq!(read_u32_be(&relocated, sb_off + 8).unwrap(), 1);
        assert_eq!(read_u32_be(&relocated, sb_off + 20).unwrap(), CS_MAGIC_CODEDIRECTORY);

        // Independently recompute and verify EVERY 4 KiB SHA-256 CodeDirectory page hash
        // (including page 0 headers and the partial 5th page covering __LINKEDIT).
        let expected_pages = (sig.data_offset as usize).div_ceil(CS_PAGE_SIZE_4K);
        assert_eq!(expected_pages, 5);
        assert_eq!(sig.code_slot_hashes.len(), expected_pages);
        for page_idx in 0..expected_pages {
            let start = page_idx * CS_PAGE_SIZE_4K;
            let end = ((page_idx + 1) * CS_PAGE_SIZE_4K).min(sig.data_offset as usize);
            assert_eq!(
                sig.code_slot_hashes[page_idx],
                sha256(&relocated[start..end]),
                "SHA-256 mismatch at 4 KiB page #{page_idx}"
            );
        }

        // Flip 1 byte in page 0 and page 2 to confirm tamper detection fails closed.
        let mut tampered_page_0 = relocated.clone();
        tampered_page_0[28] ^= 0x01;
        assert_eq!(
            verify_macho64_adhoc_signature(&tampered_page_0).unwrap_err(),
            MachORelocateError::PageHashMismatch { page_index: 0 }
        );

        let mut tampered_page_2 = relocated.clone();
        tampered_page_2[2 * CS_PAGE_SIZE_4K + 123] ^= 0x80;
        assert_eq!(
            verify_macho64_adhoc_signature(&tampered_page_2).unwrap_err(),
            MachORelocateError::PageHashMismatch { page_index: 2 }
        );

        // Re-running relocation on an already-signed binary replaces the existing
        // LC_CODE_SIGNATURE cleanly without duplicating it or growing payload bytes.
        let (resigned, second_report) = relocate_macho64(&relocated, &MachORelocateOptions {
            mode: MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
            code_sign_identifier: "dev.mantle.test.arm64-app".to_string(),
        })
        .expect("re-signing an already-relocated Mach-O must be idempotent");
        assert!(second_report.rewrites.is_empty());
        assert_eq!(resigned, relocated);
    }

    #[test]
    fn relocate_supports_rpath_and_store_relative_modes_on_x86_64() {
        let original = build_synthetic_macho64(SyntheticMachOSpec {
            arch: MachO64Arch::X86_64Darwin,
            filetype: MH_DYLIB,
            text_section_offset: 0x1000,
            text_segment_size: 0x2000,
            linkedit_payload: &[0x11; 64],
            path_commands: vec![
                make_dylib_cmd(
                    LC_LOAD_DYLIB,
                    "/nix/store/11111111111111111111111111111111-zstd-1.5/lib/libzstd.1.dylib",
                ),
                make_rpath_cmd("/nix/store/11111111111111111111111111111111-zstd-1.5/lib"),
            ],
        });

        let (rpath_bin, _) = relocate_macho64(&original, &MachORelocateOptions {
            mode: MachORelocateMode::RpathBasename { rpath_up_depth: 1 },
            code_sign_identifier: "libzstd-consumer".to_string(),
        })
        .expect("@rpath relocation must succeed");
        let rpath_info = verify_relocatable_macho64(&rpath_bin).unwrap();
        assert_eq!(rpath_info.path_commands, vec![
            (MachOPathCommandKind::LoadDylib, "@rpath/libzstd.1.dylib".to_string()),
            (MachOPathCommandKind::Rpath, "@loader_path/../lib".to_string()),
        ]);
        // MH_DYLIB must not set CS_EXECSEG_MAIN_BINARY.
        assert_eq!(rpath_info.code_signature.unwrap().exec_seg_flags, 0);

        let (store_rel_bin, _) = relocate_macho64(&original, &MachORelocateOptions {
            mode: MachORelocateMode::LoaderPathStoreRelative { up_depth: 2 },
            code_sign_identifier: "libzstd-consumer".to_string(),
        })
        .expect("store-relative @loader_path relocation must succeed");
        let store_rel_info = verify_relocatable_macho64(&store_rel_bin).unwrap();
        assert_eq!(store_rel_info.path_commands, vec![
            (
                MachOPathCommandKind::LoadDylib,
                "@loader_path/../../11111111111111111111111111111111-zstd-1.5/lib/libzstd.1.dylib".to_string()
            ),
            (
                MachOPathCommandKind::Rpath,
                "@loader_path/../../11111111111111111111111111111111-zstd-1.5/lib".to_string()
            ),
        ]);
    }

    #[test]
    fn relocate_fails_closed_when_header_padding_is_insufficient() {
        // Pack __text immediately after the existing load commands with ZERO spare padding,
        // so adding a 16-byte LC_CODE_SIGNATURE or expanding a path MUST fail closed.
        let dylib_cmd = make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/a-b/lib/x.dylib");
        let tight_header_end = MACH_HEADER_64_SIZE
            + SEGMENT_64_FIXED_SIZE // __PAGEZERO
            + (SEGMENT_64_FIXED_SIZE + SECTION_64_SIZE) // __TEXT + __text
            + SEGMENT_64_FIXED_SIZE // __LINKEDIT
            + dylib_cmd.len();

        let tight = build_synthetic_macho64(SyntheticMachOSpec {
            arch: MachO64Arch::Arm64Darwin,
            filetype: MH_EXECUTE,
            text_section_offset: tight_header_end as u32,
            text_segment_size: 0x4000,
            linkedit_payload: &[0x22; 32],
            path_commands: vec![dylib_cmd],
        });

        let err = relocate_macho64(&tight, &MachORelocateOptions {
            mode: MachORelocateMode::LoaderPathStoreRelative { up_depth: 4 },
            code_sign_identifier: "tight-header-app".to_string(),
        })
        .expect_err("tightly packed header must fail closed instead of corrupting __text");

        match err {
            MachORelocateError::InsufficientHeaderPadding { required, available } => {
                assert_eq!(available, tight_header_end as u64);
                assert!(required > available);
            }
            other => panic!("expected InsufficientHeaderPadding, got {other:?}"),
        }
    }
}
