//! Cross-OS Native ABI-Level Early Cutoff for macOS Mach-O 64 (`.dylib`),
//! Windows PE32+ (`.dll`), and Linux ELF64 (`.so`).
//!
//! Extracts canonical exported ABI surfaces from native shared libraries and
//! computes domain-separated, length-prefixed BLAKE3 digests that are invariant
//! to internal implementation code changes and address/RVA layout shifts:
//! - Mach-O 64-bit: `mantle.macho-abi.v1` over `(cputype, install_name,
//!   compatibility_version, sorted deduplicated exported symbols)` from
//!   `LC_ID_DYLIB`, `LC_SYMTAB`, and `LC_DYLD_EXPORTS_TRIE` / `LC_DYLD_INFO_ONLY`.
//! - PE32+ 64-bit: `mantle.pe-abi.v1` over `(machine, dll_name, sorted
//!   deduplicated exported symbols)` from `IMAGE_EXPORT_DIRECTORY` (including
//!   named exports, ordinal-only exports, and forwarded exports).
//! - Unified OS-agnostic dispatcher (`extract_native_abi_surface` and
//!   `diff_native_abi`) delegating by magic bytes via
//!   `mantle_platform::binary_format::detect_binary_format`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use mantle_platform::binary_format::{BinaryFormat, detect_binary_format};
use serde::{Deserialize, Serialize};

use crate::elf_abi_cutoff::{ElfAbiSurface, extract_elf64_abi_surface_bytes};
use crate::errors::RunError;

/// Domain separation tag for canonical Mach-O 64-bit ABI surface digests.
pub const MACHO_ABI_DIGEST_DOMAIN: &str = "mantle.macho-abi.v1";

/// Domain separation tag for canonical PE32+ 64-bit ABI surface digests.
pub const PE_ABI_DIGEST_DOMAIN: &str = "mantle.pe-abi.v1";

// Mach-O 64-bit constants.
const MH_MAGIC_64_LE_BYTES: [u8; 4] = [0xCF, 0xFA, 0xED, 0xFE]; // 0xfeedfacf LE
const MH_CIGAM_64_BE_BYTES: [u8; 4] = [0xFE, 0xED, 0xFA, 0xCF]; // 0xcffaedfe LE / 0xfeedfacf BE
const MACHO64_HEADER_SIZE: usize = 32;
const MACHO_LOAD_CMD_HEADER_SIZE: usize = 8;
const LC_SYMTAB: u32 = 0x02;
const LC_ID_DYLIB: u32 = 0x0D;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;
const LC_SYMTAB_MIN_SIZE: usize = 24;
const LC_ID_DYLIB_MIN_SIZE: usize = 24;
const LC_LINKEDIT_DATA_MIN_SIZE: usize = 16;
const LC_DYLD_INFO_MIN_SIZE: usize = 48;
const NLIST64_SIZE: usize = 16;
const N_STAB: u8 = 0xE0;
const N_TYPE: u8 = 0x0E;
const N_EXT: u8 = 0x01;
const N_SECT: u8 = 0x0E;
const EXPORT_SYMBOL_FLAGS_REEXPORT: u64 = 0x08;
const EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER: u64 = 0x10;

// PE32+ / COFF 64-bit constants.
const DOS_HEADER_MIN_SIZE: usize = 0x40;
const DOS_MAGIC: [u8; 2] = *b"MZ";
const PE_SIGNATURE: [u8; 4] = *b"PE\0\0";
const COFF_HEADER_SIZE: usize = 20;
const PE32PLUS_OPT_MAGIC: u16 = 0x020B;
const PE32PLUS_OPT_MIN_SIZE: usize = 112;
const PE_SECTION_HEADER_SIZE: usize = 40;
const PE_EXPORT_DIRECTORY_SIZE: usize = 40;

// Hard safety caps against malformed / adversarial binaries.
const MAX_MACHO_LOAD_COMMANDS: usize = 16_384;
const MAX_PE_SECTIONS: usize = 65_535;
const MAX_SYMBOLS: usize = 2_097_152;
const MAX_TRIE_DEPTH: usize = 128;
const MAX_TRIE_VISITS: usize = 524_288;
const MAX_SYMBOL_NAME_LEN: usize = 8_192;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Endianness {
    Little,
    Big,
}

/// A single exported symbol extracted from a Mach-O 64-bit `.dylib`.
///
/// Code addresses (`n_value`, trie symbol/stub/resolver offsets) are intentionally
/// normalized to `0` so private implementation changes do not invalidate the ABI.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct ExportedMachOSymbol {
    pub name: String,
    pub flags: u64,
    pub is_reexport: bool,
    pub is_stub_and_resolver: bool,
    pub reexport_dylib_ordinal: Option<u64>,
    pub reexport_import_name: Option<String>,
}

/// Canonical exported ABI surface extracted from a Mach-O 64-bit binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachOAbiSurface {
    pub path: PathBuf,
    pub cputype: u32,
    pub filetype: u32,
    pub install_name: Option<String>,
    pub current_version: Option<u32>,
    pub compatibility_version: Option<u32>,
    pub exported_symbols: Vec<ExportedMachOSymbol>,
    pub abi_digest: String,
    pub raw_blake3: String,
}

/// A single exported symbol extracted from a PE32+ 64-bit `.dll`.
///
/// Non-forwarder function RVAs are normalized to `0` so private `.text` edits
/// do not invalidate the ABI.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct ExportedPeSymbol {
    pub ordinal: u32,
    pub name: Option<String>,
    pub forwarder: Option<String>,
}

/// Canonical exported ABI surface extracted from a PE32+ 64-bit binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeAbiSurface {
    pub path: PathBuf,
    pub machine: u16,
    pub dll_name: Option<String>,
    pub exported_symbols: Vec<ExportedPeSymbol>,
    pub abi_digest: String,
    pub raw_blake3: String,
}

/// Format-neutral exported symbol descriptor used by [`NativeAbiSurface`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NativeExportedSymbol {
    pub name: String,
    pub detail: String,
}

/// Unified OS-agnostic native ABI surface across ELF64, Mach-O 64, and PE32+.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeAbiSurface {
    pub format: BinaryFormat,
    pub soname_or_install_name: Option<String>,
    pub exported_symbols: Vec<NativeExportedSymbol>,
    pub abi_digest: String,
    pub raw_blake3: String,
}

/// Structured comparison between two native ABI surfaces for early-cutoff decisions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeAbiDiff {
    pub format: BinaryFormat,
    pub abi_identical: bool,
    pub can_skip_downstream_rebuild: bool,
    pub raw_bytes_changed: bool,
    pub added_symbols: Vec<String>,
    pub removed_symbols: Vec<String>,
    pub changed_symbols: Vec<String>,
}

// ============================================================================
// Mach-O 64-bit `.dylib` Exported ABI Extractor
// ============================================================================

/// Read `path` from disk and extract its canonical Mach-O 64-bit ABI surface.
pub fn extract_macho64_abi_surface(path: &Path) -> Result<MachOAbiSurface, RunError> {
    let bytes = read_binary_file(path, "Mach-O 64")?;
    extract_macho64_abi_surface_bytes(&bytes, path)
}

/// Parse a Mach-O 64-bit byte slice (LE or BE) and extract its canonical ABI surface.
pub fn extract_macho64_abi_surface_bytes(
    bytes: &[u8],
    path: &Path,
) -> Result<MachOAbiSurface, RunError> {
    if bytes.len() < MACHO64_HEADER_SIZE {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} is truncated ({} bytes < {MACHO64_HEADER_SIZE})",
            path.display(),
            bytes.len()
        )));
    }

    let endian = match &bytes[0..4] {
        b if b == MH_MAGIC_64_LE_BYTES => Endianness::Little,
        b if b == MH_CIGAM_64_BE_BYTES => Endianness::Big,
        _ => {
            return Err(RunError::Internal(format!(
                "file {} is not a Mach-O 64-bit binary (invalid magic)",
                path.display()
            )));
        }
    };

    let cputype = read_u32(bytes, 4, endian, path)?;
    let filetype = read_u32(bytes, 12, endian, path)?;
    let ncmds = read_u32(bytes, 16, endian, path)? as usize;
    let sizeofcmds = read_u32(bytes, 20, endian, path)? as usize;

    if ncmds > MAX_MACHO_LOAD_COMMANDS {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} exceeds max load commands ({ncmds} > {MAX_MACHO_LOAD_COMMANDS})",
            path.display()
        )));
    }

    let cmds_end = MACHO64_HEADER_SIZE.checked_add(sizeofcmds).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} sizeofcmds overflow",
            path.display()
        ))
    })?;
    if cmds_end > bytes.len() {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} load commands extend past EOF ({cmds_end} > {})",
            path.display(),
            bytes.len()
        )));
    }

    let mut install_name: Option<String> = None;
    let mut current_version: Option<u32> = None;
    let mut compatibility_version: Option<u32> = None;
    let mut symtab_symbols: Vec<ExportedMachOSymbol> = Vec::new();
    let mut trie_ranges: Vec<(usize, usize)> = Vec::new();

    let mut cursor = MACHO64_HEADER_SIZE;
    for idx in 0..ncmds {
        let header_end = cursor.checked_add(MACHO_LOAD_CMD_HEADER_SIZE).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} load command #{idx} offset overflow",
                path.display()
            ))
        })?;
        if header_end > cmds_end {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} load command #{idx} header out of bounds",
                path.display()
            )));
        }

        let cmd = read_u32(bytes, cursor, endian, path)?;
        let cmdsize = read_u32(bytes, cursor + 4, endian, path)? as usize;
        if cmdsize < MACHO_LOAD_CMD_HEADER_SIZE {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} load command #{idx} has invalid cmdsize={cmdsize}",
                path.display()
            )));
        }

        let cmd_end = cursor.checked_add(cmdsize).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} load command #{idx} end overflow",
                path.display()
            ))
        })?;
        if cmd_end > cmds_end {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} load command #{idx} extends past sizeofcmds ({cmd_end} > {cmds_end})",
                path.display()
            )));
        }

        let cmd_slice = &bytes[cursor..cmd_end];
        match cmd {
            LC_ID_DYLIB => {
                let (name, cur_ver, compat_ver) =
                    parse_macho_id_dylib(cmd_slice, endian, path)?;
                install_name = name;
                current_version = Some(cur_ver);
                compatibility_version = Some(compat_ver);
            }
            LC_SYMTAB => {
                let syms = parse_macho_symtab(bytes, cmd_slice, endian, path)?;
                symtab_symbols.extend(syms);
            }
            LC_DYLD_EXPORTS_TRIE => {
                if cmd_slice.len() < LC_LINKEDIT_DATA_MIN_SIZE {
                    return Err(RunError::Internal(format!(
                        "Mach-O 64 file {} LC_DYLD_EXPORTS_TRIE truncated",
                        path.display()
                    )));
                }
                let dataoff = read_u32(cmd_slice, 8, endian, path)? as usize;
                let datasize = read_u32(cmd_slice, 12, endian, path)? as usize;
                if datasize > 0 {
                    trie_ranges.push((dataoff, datasize));
                }
            }
            LC_DYLD_INFO_ONLY | LC_DYLD_INFO => {
                if cmd_slice.len() < LC_DYLD_INFO_MIN_SIZE {
                    return Err(RunError::Internal(format!(
                        "Mach-O 64 file {} LC_DYLD_INFO(_ONLY) truncated",
                        path.display()
                    )));
                }
                let export_off = read_u32(cmd_slice, 40, endian, path)? as usize;
                let export_size = read_u32(cmd_slice, 44, endian, path)? as usize;
                if export_size > 0 {
                    trie_ranges.push((export_off, export_size));
                }
            }
            _ => {}
        }

        cursor = cmd_end;
    }

    // Merge LC_SYMTAB and export trie symbols by name; export trie entries
    // carry richer flags (re-export / stub-and-resolver) and take precedence.
    let mut merged: BTreeMap<String, ExportedMachOSymbol> = BTreeMap::new();
    for sym in symtab_symbols {
        merged.entry(sym.name.clone()).or_insert(sym);
    }

    for (trie_off, trie_size) in trie_ranges {
        let trie_end = trie_off.checked_add(trie_size).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} export trie range overflow",
                path.display()
            ))
        })?;
        let trie_bytes = bytes.get(trie_off..trie_end).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} export trie [{trie_off}..{trie_end}] out of bounds (len={})",
                path.display(),
                bytes.len()
            ))
        })?;
        let trie_syms = parse_macho_export_trie(trie_bytes, path)?;
        for sym in trie_syms {
            merged.insert(sym.name.clone(), sym);
        }
    }

    let exported_symbols: Vec<ExportedMachOSymbol> = merged.into_values().collect();
    let abi_digest = compute_macho_abi_digest(
        cputype,
        install_name.as_deref(),
        compatibility_version,
        &exported_symbols,
    );
    let raw_blake3 = hash_raw_bytes(bytes);

    Ok(MachOAbiSurface {
        path: path.to_path_buf(),
        cputype,
        filetype,
        install_name,
        current_version,
        compatibility_version,
        exported_symbols,
        abi_digest,
        raw_blake3,
    })
}

/// Extract Mach-O 64-bit ABI surfaces for `old_path` and `new_path` and compute a diff.
pub fn diff_macho64_abi(old_path: &Path, new_path: &Path) -> Result<NativeAbiDiff, RunError> {
    let old_surface = macho_to_native_surface(&extract_macho64_abi_surface(old_path)?);
    let new_surface = macho_to_native_surface(&extract_macho64_abi_surface(new_path)?);
    Ok(diff_native_abi_surfaces(&old_surface, &new_surface))
}

fn parse_macho_id_dylib(
    cmd_slice: &[u8],
    endian: Endianness,
    path: &Path,
) -> Result<(Option<String>, u32, u32), RunError> {
    if cmd_slice.len() < LC_ID_DYLIB_MIN_SIZE {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} LC_ID_DYLIB truncated ({} < {LC_ID_DYLIB_MIN_SIZE})",
            path.display(),
            cmd_slice.len()
        )));
    }
    let name_offset = read_u32(cmd_slice, 8, endian, path)? as usize;
    let current_version = read_u32(cmd_slice, 16, endian, path)?;
    let compatibility_version = read_u32(cmd_slice, 20, endian, path)?;

    if name_offset < LC_ID_DYLIB_MIN_SIZE || name_offset >= cmd_slice.len() {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} LC_ID_DYLIB name offset {name_offset} out of bounds (cmdsize={})",
            path.display(),
            cmd_slice.len()
        )));
    }

    let name = read_c_string(cmd_slice, name_offset, path, "Mach-O 64 LC_ID_DYLIB")?;
    let install_name = if name.is_empty() { None } else { Some(name) };
    Ok((install_name, current_version, compatibility_version))
}

fn parse_macho_symtab(
    bytes: &[u8],
    cmd_slice: &[u8],
    endian: Endianness,
    path: &Path,
) -> Result<Vec<ExportedMachOSymbol>, RunError> {
    if cmd_slice.len() < LC_SYMTAB_MIN_SIZE {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} LC_SYMTAB truncated ({} < {LC_SYMTAB_MIN_SIZE})",
            path.display(),
            cmd_slice.len()
        )));
    }

    let symoff = read_u32(cmd_slice, 8, endian, path)? as usize;
    let nsyms = read_u32(cmd_slice, 12, endian, path)? as usize;
    let stroff = read_u32(cmd_slice, 16, endian, path)? as usize;
    let strsize = read_u32(cmd_slice, 20, endian, path)? as usize;

    if nsyms == 0 {
        return Ok(Vec::new());
    }
    if nsyms > MAX_SYMBOLS {
        return Err(RunError::Internal(format!(
            "Mach-O 64 file {} exceeds max symtab symbol count ({nsyms} > {MAX_SYMBOLS})",
            path.display()
        )));
    }

    let sym_bytes_len = nsyms.checked_mul(NLIST64_SIZE).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} symtab size overflow",
            path.display()
        ))
    })?;
    let sym_end = symoff.checked_add(sym_bytes_len).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} symtab end overflow",
            path.display()
        ))
    })?;
    let sym_slice = bytes.get(symoff..sym_end).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} symtab [{symoff}..{sym_end}] out of bounds (len={})",
            path.display(),
            bytes.len()
        ))
    })?;

    let str_end = stroff.checked_add(strsize).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} strtab end overflow",
            path.display()
        ))
    })?;
    let str_slice = bytes.get(stroff..str_end).ok_or_else(|| {
        RunError::Internal(format!(
            "Mach-O 64 file {} strtab [{stroff}..{str_end}] out of bounds (len={})",
            path.display(),
            bytes.len()
        ))
    })?;

    let mut symbols = Vec::new();
    for idx in 0..nsyms {
        let base = idx * NLIST64_SIZE;
        let n_strx = read_u32(sym_slice, base, endian, path)? as usize;
        let n_type = sym_slice[base + 4];
        // n_sect at base + 5, n_desc at base + 6..8, n_value at base + 8..16.
        // Intentionally normalize n_value (code/data address) to 0.
        let is_external = (n_type & N_EXT) != 0;
        let is_defined_in_section = (n_type & N_TYPE) == N_SECT;
        let is_debug_stab = (n_type & N_STAB) != 0;
        if !is_external || !is_defined_in_section || is_debug_stab {
            continue;
        }
        if n_strx == 0 {
            continue;
        }
        let name = read_c_string(str_slice, n_strx, path, "Mach-O 64 strtab")?;
        if name.is_empty() {
            continue;
        }
        symbols.push(ExportedMachOSymbol {
            name,
            flags: 0,
            is_reexport: false,
            is_stub_and_resolver: false,
            reexport_dylib_ordinal: None,
            reexport_import_name: None,
        });
    }

    Ok(symbols)
}

struct ExportTrieWalker<'a> {
    trie: &'a [u8],
    path: &'a Path,
    visits: usize,
    active_offsets: HashSet<usize>,
    out: Vec<ExportedMachOSymbol>,
}

fn parse_macho_export_trie(
    trie_bytes: &[u8],
    path: &Path,
) -> Result<Vec<ExportedMachOSymbol>, RunError> {
    if trie_bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut walker = ExportTrieWalker {
        trie: trie_bytes,
        path,
        visits: 0,
        active_offsets: HashSet::new(),
        out: Vec::new(),
    };
    let mut prefix = String::new();
    walker.walk_node(0, &mut prefix, 0)?;
    Ok(walker.out)
}

impl ExportTrieWalker<'_> {
    fn walk_node(
        &mut self,
        node_offset: usize,
        prefix: &mut String,
        depth: usize,
    ) -> Result<(), RunError> {
        if depth > MAX_TRIE_DEPTH {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} export trie exceeded max depth ({MAX_TRIE_DEPTH})",
                self.path.display()
            )));
        }
        self.visits += 1;
        if self.visits > MAX_TRIE_VISITS {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} export trie exceeded max node visits ({MAX_TRIE_VISITS})",
                self.path.display()
            )));
        }
        if node_offset >= self.trie.len() {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} export trie node offset {node_offset} out of bounds (len={})",
                self.path.display(),
                self.trie.len()
            )));
        }
        if !self.active_offsets.insert(node_offset) {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} export trie cycle detected at offset {node_offset}",
                self.path.display()
            )));
        }

        let result = self.walk_node_inner(node_offset, prefix, depth);
        self.active_offsets.remove(&node_offset);
        result
    }

    fn walk_node_inner(
        &mut self,
        node_offset: usize,
        prefix: &mut String,
        depth: usize,
    ) -> Result<(), RunError> {
        let mut cursor = node_offset;
        let terminal_size_u64 = read_uleb128(self.trie, &mut cursor, self.path)?;
        let terminal_size = usize::try_from(terminal_size_u64).map_err(|_| {
            RunError::Internal(format!(
                "Mach-O 64 file {} export trie terminal_size overflow",
                self.path.display()
            ))
        })?;

        let terminal_end = cursor.checked_add(terminal_size).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} export trie terminal range overflow",
                self.path.display()
            ))
        })?;
        if terminal_end > self.trie.len() {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} export trie terminal info [{cursor}..{terminal_end}] out of bounds",
                self.path.display()
            )));
        }

        if terminal_size > 0 {
            let term_slice = &self.trie[cursor..terminal_end];
            let mut tcur = 0usize;
            let flags = read_uleb128(term_slice, &mut tcur, self.path)?;
            let is_reexport = (flags & EXPORT_SYMBOL_FLAGS_REEXPORT) != 0;
            let is_stub_and_resolver = (flags & EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER) != 0;

            let (reexport_dylib_ordinal, reexport_import_name) = if is_reexport {
                let dylib_ord = read_uleb128(term_slice, &mut tcur, self.path)?;
                let import_name =
                    read_c_string_advance(term_slice, &mut tcur, self.path, "export trie")?;
                let opt_name = if import_name.is_empty() {
                    None
                } else {
                    Some(import_name)
                };
                (Some(dylib_ord), opt_name)
            } else if is_stub_and_resolver {
                // Consume stub_offset and resolver_offset and normalize both to 0.
                let _stub_offset = read_uleb128(term_slice, &mut tcur, self.path)?;
                let _resolver_offset = read_uleb128(term_slice, &mut tcur, self.path)?;
                (None, None)
            } else {
                // Consume symbol address offset and normalize to 0.
                let _symbol_offset = read_uleb128(term_slice, &mut tcur, self.path)?;
                (None, None)
            };

            if !prefix.is_empty() {
                self.out.push(ExportedMachOSymbol {
                    name: prefix.clone(),
                    flags,
                    is_reexport,
                    is_stub_and_resolver,
                    reexport_dylib_ordinal,
                    reexport_import_name,
                });
            }
            cursor = terminal_end;
        }

        let child_count = *self.trie.get(cursor).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} export trie truncated before child_count at offset {cursor}",
                self.path.display()
            ))
        })?;
        cursor += 1;

        for _ in 0..child_count {
            let edge = read_c_string_advance(self.trie, &mut cursor, self.path, "export trie")?;
            let child_offset_u64 = read_uleb128(self.trie, &mut cursor, self.path)?;
            let child_offset = usize::try_from(child_offset_u64).map_err(|_| {
                RunError::Internal(format!(
                    "Mach-O 64 file {} export trie child offset overflow",
                    self.path.display()
                ))
            })?;

            let prev_len = prefix.len();
            if prev_len.saturating_add(edge.len()) > MAX_SYMBOL_NAME_LEN {
                return Err(RunError::Internal(format!(
                    "Mach-O 64 file {} export trie symbol name exceeds {MAX_SYMBOL_NAME_LEN} bytes",
                    self.path.display()
                )));
            }
            prefix.push_str(&edge);
            let child_res = self.walk_node(child_offset, prefix, depth + 1);
            prefix.truncate(prev_len);
            child_res?;
        }

        Ok(())
    }
}

fn compute_macho_abi_digest(
    cputype: u32,
    install_name: Option<&str>,
    compatibility_version: Option<u32>,
    sorted_symbols: &[ExportedMachOSymbol],
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, MACHO_ABI_DIGEST_DOMAIN);

    feed_str(&mut hasher, "cputype");
    hasher.update(&cputype.to_le_bytes());

    feed_str(&mut hasher, "install_name");
    feed_opt_str(&mut hasher, install_name);

    feed_str(&mut hasher, "compatibility_version");
    match compatibility_version {
        None => {
            hasher.update(&[0u8]);
        }
        Some(v) => {
            hasher.update(&[1u8]);
            hasher.update(&v.to_le_bytes());
        }
    }

    feed_str(&mut hasher, "exported_symbols");
    let count = u64::try_from(sorted_symbols.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());

    for sym in sorted_symbols {
        feed_str(&mut hasher, &sym.name);
        hasher.update(&sym.flags.to_le_bytes());
        match sym.reexport_dylib_ordinal {
            None => {
                hasher.update(&[0u8]);
            }
            Some(ord) => {
                hasher.update(&[1u8]);
                hasher.update(&ord.to_le_bytes());
            }
        }
        feed_opt_str(&mut hasher, sym.reexport_import_name.as_deref());
    }

    format!("blake3:{}", hasher.finalize().to_hex())
}

// ============================================================================
// PE32+ / COFF 64-bit `.dll` Exported ABI Extractor
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct PeSectionHeader {
    virtual_size: u32,
    virtual_address: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
}

/// Read `path` from disk and extract its canonical PE32+ 64-bit ABI surface.
pub fn extract_pe64_abi_surface(path: &Path) -> Result<PeAbiSurface, RunError> {
    let bytes = read_binary_file(path, "PE32+")?;
    extract_pe64_abi_surface_bytes(&bytes, path)
}

/// Parse a PE32+ 64-bit byte slice and extract its canonical exported ABI surface.
pub fn extract_pe64_abi_surface_bytes(bytes: &[u8], path: &Path) -> Result<PeAbiSurface, RunError> {
    if bytes.len() < DOS_HEADER_MIN_SIZE {
        return Err(RunError::Internal(format!(
            "PE32+ file {} is truncated ({} bytes < {DOS_HEADER_MIN_SIZE})",
            path.display(),
            bytes.len()
        )));
    }
    if bytes[0..2] != DOS_MAGIC {
        return Err(RunError::Internal(format!(
            "file {} is not a PE binary (missing MZ header)",
            path.display()
        )));
    }

    let e_lfanew = read_u32_le(bytes, 0x3C, path)? as usize;
    let pe_sig_end = e_lfanew.checked_add(4).ok_or_else(|| {
        RunError::Internal(format!("PE32+ file {} e_lfanew overflow", path.display()))
    })?;
    let pe_sig = bytes.get(e_lfanew..pe_sig_end).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} e_lfanew {e_lfanew} out of bounds (len={})",
            path.display(),
            bytes.len()
        ))
    })?;
    if pe_sig != PE_SIGNATURE {
        return Err(RunError::Internal(format!(
            "file {} has invalid PE signature",
            path.display()
        )));
    }

    let coff_off = pe_sig_end;
    let opt_off = coff_off.checked_add(COFF_HEADER_SIZE).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} COFF header offset overflow",
            path.display()
        ))
    })?;
    if opt_off > bytes.len() {
        return Err(RunError::Internal(format!(
            "PE32+ file {} COFF header truncated",
            path.display()
        )));
    }

    let machine = read_u16_le(bytes, coff_off, path)?;
    let num_sections = usize::from(read_u16_le(bytes, coff_off + 2, path)?);
    let size_of_opt_header = usize::from(read_u16_le(bytes, coff_off + 16, path)?);

    if num_sections > MAX_PE_SECTIONS {
        return Err(RunError::Internal(format!(
            "PE32+ file {} exceeds max section count ({num_sections} > {MAX_PE_SECTIONS})",
            path.display()
        )));
    }
    if size_of_opt_header < PE32PLUS_OPT_MIN_SIZE {
        return Err(RunError::Internal(format!(
            "PE32+ file {} optional header too small ({size_of_opt_header} < {PE32PLUS_OPT_MIN_SIZE})",
            path.display()
        )));
    }

    let sec_table_off = opt_off.checked_add(size_of_opt_header).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} optional header size overflow",
            path.display()
        ))
    })?;
    if sec_table_off > bytes.len() {
        return Err(RunError::Internal(format!(
            "PE32+ file {} optional header extends past EOF",
            path.display()
        )));
    }

    let opt_magic = read_u16_le(bytes, opt_off, path)?;
    if opt_magic != PE32PLUS_OPT_MAGIC {
        return Err(RunError::Internal(format!(
            "PE file {} is not PE32+ (optional header magic=0x{opt_magic:04x}, expected 0x{PE32PLUS_OPT_MAGIC:04x})",
            path.display()
        )));
    }

    let num_rva_and_sizes = read_u32_le(bytes, opt_off + 108, path)?;
    let (export_dir_rva, export_dir_size) =
        if num_rva_and_sizes >= 1 && size_of_opt_header >= PE32PLUS_OPT_MIN_SIZE + 8 {
            (
                read_u32_le(bytes, opt_off + 112, path)?,
                read_u32_le(bytes, opt_off + 116, path)?,
            )
        } else {
            (0, 0)
        };

    let sections = parse_pe_sections(bytes, sec_table_off, num_sections, path)?;

    let (dll_name, mut exported_symbols) = if export_dir_rva == 0 || export_dir_size == 0 {
        (None, Vec::new())
    } else {
        parse_pe_export_directory(bytes, &sections, export_dir_rva, export_dir_size, path)?
    };

    exported_symbols.sort();
    exported_symbols.dedup();

    let abi_digest = compute_pe_abi_digest(machine, dll_name.as_deref(), &exported_symbols);
    let raw_blake3 = hash_raw_bytes(bytes);

    Ok(PeAbiSurface {
        path: path.to_path_buf(),
        machine,
        dll_name,
        exported_symbols,
        abi_digest,
        raw_blake3,
    })
}

/// Extract PE32+ ABI surfaces for `old_path` and `new_path` and compute a diff.
pub fn diff_pe64_abi(old_path: &Path, new_path: &Path) -> Result<NativeAbiDiff, RunError> {
    let old_surface = pe_to_native_surface(&extract_pe64_abi_surface(old_path)?);
    let new_surface = pe_to_native_surface(&extract_pe64_abi_surface(new_path)?);
    Ok(diff_native_abi_surfaces(&old_surface, &new_surface))
}

fn parse_pe_sections(
    bytes: &[u8],
    sec_table_off: usize,
    num_sections: usize,
    path: &Path,
) -> Result<Vec<PeSectionHeader>, RunError> {
    let table_bytes = num_sections
        .checked_mul(PE_SECTION_HEADER_SIZE)
        .ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} section table size overflow",
                path.display()
            ))
        })?;
    let table_end = sec_table_off.checked_add(table_bytes).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} section table end overflow",
            path.display()
        ))
    })?;
    if table_end > bytes.len() {
        return Err(RunError::Internal(format!(
            "PE32+ file {} section table extends past EOF ({table_end} > {})",
            path.display(),
            bytes.len()
        )));
    }

    let mut sections = Vec::with_capacity(num_sections);
    for idx in 0..num_sections {
        let base = sec_table_off + idx * PE_SECTION_HEADER_SIZE;
        sections.push(PeSectionHeader {
            virtual_size: read_u32_le(bytes, base + 8, path)?,
            virtual_address: read_u32_le(bytes, base + 12, path)?,
            size_of_raw_data: read_u32_le(bytes, base + 16, path)?,
            pointer_to_raw_data: read_u32_le(bytes, base + 20, path)?,
        });
    }
    Ok(sections)
}

fn rva_to_offset(rva: u32, sections: &[PeSectionHeader], file_len: usize) -> Option<usize> {
    for sec in sections {
        if rva < sec.virtual_address {
            continue;
        }
        let delta = rva - sec.virtual_address;
        let span = if sec.virtual_size > 0 {
            sec.virtual_size.max(sec.size_of_raw_data)
        } else {
            sec.size_of_raw_data
        };
        if delta < span && delta < sec.size_of_raw_data {
            let file_off = (sec.pointer_to_raw_data as usize).checked_add(delta as usize)?;
            if file_off < file_len {
                return Some(file_off);
            }
        }
    }
    None
}

fn parse_pe_export_directory(
    bytes: &[u8],
    sections: &[PeSectionHeader],
    export_dir_rva: u32,
    export_dir_size: u32,
    path: &Path,
) -> Result<(Option<String>, Vec<ExportedPeSymbol>), RunError> {
    let dir_off = rva_to_offset(export_dir_rva, sections, bytes.len()).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} export directory RVA 0x{export_dir_rva:08x} could not be mapped",
            path.display()
        ))
    })?;
    let dir_end = dir_off
        .checked_add(PE_EXPORT_DIRECTORY_SIZE)
        .ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} export directory offset overflow",
                path.display()
            ))
        })?;
    if dir_end > bytes.len() {
        return Err(RunError::Internal(format!(
            "PE32+ file {} IMAGE_EXPORT_DIRECTORY truncated",
            path.display()
        )));
    }

    let name_rva = read_u32_le(bytes, dir_off + 12, path)?;
    let ordinal_base = read_u32_le(bytes, dir_off + 16, path)?;
    let number_of_functions = read_u32_le(bytes, dir_off + 20, path)? as usize;
    let number_of_names = read_u32_le(bytes, dir_off + 24, path)? as usize;
    let address_of_functions_rva = read_u32_le(bytes, dir_off + 28, path)?;
    let address_of_names_rva = read_u32_le(bytes, dir_off + 32, path)?;
    let address_of_name_ordinals_rva = read_u32_le(bytes, dir_off + 36, path)?;

    if number_of_functions > MAX_SYMBOLS || number_of_names > MAX_SYMBOLS {
        return Err(RunError::Internal(format!(
            "PE32+ file {} exceeds max export count (functions={number_of_functions}, names={number_of_names})",
            path.display()
        )));
    }

    let dll_name = if name_rva != 0 {
        let name_off = rva_to_offset(name_rva, sections, bytes.len()).ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} DLL name RVA 0x{name_rva:08x} out of section bounds",
                path.display()
            ))
        })?;
        let name = read_c_string(bytes, name_off, path, "PE32+ DLL name")?;
        if name.is_empty() { None } else { Some(name) }
    } else {
        None
    };

    if number_of_functions == 0 {
        return Ok((dll_name, Vec::new()));
    }

    let funcs_off = rva_to_offset(address_of_functions_rva, sections, bytes.len()).ok_or_else(
        || {
            RunError::Internal(format!(
                "PE32+ file {} AddressOfFunctions RVA 0x{address_of_functions_rva:08x} unmapped",
                path.display()
            ))
        },
    )?;
    let funcs_bytes = number_of_functions.checked_mul(4).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} AddressOfFunctions size overflow",
            path.display()
        ))
    })?;
    let funcs_end = funcs_off.checked_add(funcs_bytes).ok_or_else(|| {
        RunError::Internal(format!(
            "PE32+ file {} AddressOfFunctions end overflow",
            path.display()
        ))
    })?;
    if funcs_end > bytes.len() {
        return Err(RunError::Internal(format!(
            "PE32+ file {} AddressOfFunctions extends past EOF",
            path.display()
        )));
    }

    let mut names_by_func_idx: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    if number_of_names > 0 {
        let names_off = rva_to_offset(address_of_names_rva, sections, bytes.len()).ok_or_else(
            || {
                RunError::Internal(format!(
                    "PE32+ file {} AddressOfNames RVA 0x{address_of_names_rva:08x} unmapped",
                    path.display()
                ))
            },
        )?;
        let ordinals_off = rva_to_offset(address_of_name_ordinals_rva, sections, bytes.len())
            .ok_or_else(|| {
                RunError::Internal(format!(
                    "PE32+ file {} AddressOfNameOrdinals RVA 0x{address_of_name_ordinals_rva:08x} unmapped",
                    path.display()
                ))
            })?;

        let names_bytes = number_of_names.checked_mul(4).ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} AddressOfNames size overflow",
                path.display()
            ))
        })?;
        let ordinals_bytes = number_of_names.checked_mul(2).ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} AddressOfNameOrdinals size overflow",
                path.display()
            ))
        })?;
        if names_off.checked_add(names_bytes).is_none_or(|e| e > bytes.len())
            || ordinals_off
                .checked_add(ordinals_bytes)
                .is_none_or(|e| e > bytes.len())
        {
            return Err(RunError::Internal(format!(
                "PE32+ file {} export name/ordinal tables extend past EOF",
                path.display()
            )));
        }

        for idx in 0..number_of_names {
            let sym_name_rva = read_u32_le(bytes, names_off + idx * 4, path)?;
            let func_idx = usize::from(read_u16_le(bytes, ordinals_off + idx * 2, path)?);
            if func_idx >= number_of_functions {
                return Err(RunError::Internal(format!(
                    "PE32+ file {} export name ordinal index {func_idx} >= NumberOfFunctions ({number_of_functions})",
                    path.display()
                )));
            }
            let sym_name_off = rva_to_offset(sym_name_rva, sections, bytes.len()).ok_or_else(
                || {
                    RunError::Internal(format!(
                        "PE32+ file {} export symbol name RVA 0x{sym_name_rva:08x} unmapped",
                        path.display()
                    ))
                },
            )?;
            let sym_name = read_c_string(bytes, sym_name_off, path, "PE32+ export name")?;
            names_by_func_idx.entry(func_idx).or_default().push(sym_name);
        }
    }

    let export_dir_rva_end = export_dir_rva.saturating_add(export_dir_size);
    let mut symbols = Vec::new();
    for func_idx in 0..number_of_functions {
        let func_rva = read_u32_le(bytes, funcs_off + func_idx * 4, path)?;
        if func_rva == 0 {
            continue;
        }
        let func_idx_u32 = u32::try_from(func_idx).map_err(|_| {
            RunError::Internal(format!(
                "PE32+ file {} function index overflow",
                path.display()
            ))
        })?;
        let ordinal = ordinal_base.checked_add(func_idx_u32).ok_or_else(|| {
            RunError::Internal(format!(
                "PE32+ file {} ordinal overflow",
                path.display()
            ))
        })?;

        // Forwarder exports point inside the export directory range; non-forwarder
        // function RVAs are normalized to 0 so private `.text` edits never invalidate ABI.
        let forwarder = if func_rva >= export_dir_rva && func_rva < export_dir_rva_end {
            let fwd_off = rva_to_offset(func_rva, sections, bytes.len()).ok_or_else(|| {
                RunError::Internal(format!(
                    "PE32+ file {} forwarder RVA 0x{func_rva:08x} unmapped",
                    path.display()
                ))
            })?;
            Some(read_c_string(bytes, fwd_off, path, "PE32+ forwarder")?)
        } else {
            None
        };

        if let Some(names) = names_by_func_idx.get(&func_idx) {
            for name in names {
                symbols.push(ExportedPeSymbol {
                    ordinal,
                    name: Some(name.clone()),
                    forwarder: forwarder.clone(),
                });
            }
        } else {
            symbols.push(ExportedPeSymbol {
                ordinal,
                name: None,
                forwarder,
            });
        }
    }

    Ok((dll_name, symbols))
}

fn compute_pe_abi_digest(
    machine: u16,
    dll_name: Option<&str>,
    sorted_symbols: &[ExportedPeSymbol],
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, PE_ABI_DIGEST_DOMAIN);

    feed_str(&mut hasher, "machine");
    hasher.update(&machine.to_le_bytes());

    feed_str(&mut hasher, "dll_name");
    feed_opt_str(&mut hasher, dll_name);

    feed_str(&mut hasher, "exported_symbols");
    let count = u64::try_from(sorted_symbols.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());

    for sym in sorted_symbols {
        hasher.update(&sym.ordinal.to_le_bytes());
        feed_opt_str(&mut hasher, sym.name.as_deref());
        feed_opt_str(&mut hasher, sym.forwarder.as_deref());
    }

    format!("blake3:{}", hasher.finalize().to_hex())
}

// ============================================================================
// Unified OS-Agnostic Native ABI Dispatcher
// ============================================================================

/// Inspect `path` by magic bytes and extract its canonical native ABI surface
/// across ELF64 (`.so`), Mach-O 64 (`.dylib`), and PE32+ (`.dll`).
pub fn extract_native_abi_surface(path: &Path) -> Result<NativeAbiSurface, RunError> {
    let bytes = read_binary_file(path, "native binary")?;
    extract_native_abi_surface_bytes(&bytes, path)
}

/// Inspect a raw binary byte slice by magic bytes and extract its canonical
/// native ABI surface across ELF64, Mach-O 64, and PE32+.
pub fn extract_native_abi_surface_bytes(
    bytes: &[u8],
    path: &Path,
) -> Result<NativeAbiSurface, RunError> {
    match detect_binary_format(bytes) {
        BinaryFormat::Elf64 => {
            let elf = extract_elf64_abi_surface_bytes(bytes, path)?;
            Ok(elf_to_native_surface(&elf))
        }
        BinaryFormat::MachO64 => {
            let macho = extract_macho64_abi_surface_bytes(bytes, path)?;
            Ok(macho_to_native_surface(&macho))
        }
        BinaryFormat::Pe64 => {
            let pe = extract_pe64_abi_surface_bytes(bytes, path)?;
            Ok(pe_to_native_surface(&pe))
        }
        other => Err(RunError::Internal(format!(
            "unsupported binary format {:?} for native ABI extraction at {}",
            other,
            path.display()
        ))),
    }
}

/// Extract native ABI surfaces for `old_path` and `new_path` and compute an
/// early-cutoff diff report across ELF64, Mach-O 64, or PE32+.
pub fn diff_native_abi(old_path: &Path, new_path: &Path) -> Result<NativeAbiDiff, RunError> {
    let old_surface = extract_native_abi_surface(old_path)?;
    let new_surface = extract_native_abi_surface(new_path)?;
    Ok(diff_native_abi_surfaces(&old_surface, &new_surface))
}

/// Compare two previously extracted [`NativeAbiSurface`] values.
#[must_use]
pub fn diff_native_abi_surfaces(old: &NativeAbiSurface, new: &NativeAbiSurface) -> NativeAbiDiff {
    let raw_bytes_changed = old.raw_blake3 != new.raw_blake3;
    let abi_identical = old.format == new.format && old.abi_digest == new.abi_digest;
    let can_skip_downstream_rebuild = abi_identical;

    let mut old_by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for sym in &old.exported_symbols {
        old_by_name
            .entry(sym.name.as_str())
            .or_default()
            .push(sym.detail.as_str());
    }

    let mut new_by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for sym in &new.exported_symbols {
        new_by_name
            .entry(sym.name.as_str())
            .or_default()
            .push(sym.detail.as_str());
    }

    let mut added_symbols = Vec::new();
    let mut removed_symbols = Vec::new();
    let mut changed_symbols = Vec::new();

    for (name, old_details) in &old_by_name {
        match new_by_name.get(name) {
            None => removed_symbols.push((*name).to_owned()),
            Some(new_details) if new_details != old_details => {
                changed_symbols.push((*name).to_owned());
            }
            Some(_) => {}
        }
    }

    for name in new_by_name.keys() {
        if !old_by_name.contains_key(name) {
            added_symbols.push((*name).to_owned());
        }
    }

    NativeAbiDiff {
        format: new.format,
        abi_identical,
        can_skip_downstream_rebuild,
        raw_bytes_changed,
        added_symbols,
        removed_symbols,
        changed_symbols,
    }
}

fn elf_to_native_surface(elf: &ElfAbiSurface) -> NativeAbiSurface {
    let exported_symbols = elf
        .exported_symbols
        .iter()
        .map(|s| NativeExportedSymbol {
            name: s.name.clone(),
            detail: format!("{}:{}:{}", s.binding, s.sym_type, s.size),
        })
        .collect();
    NativeAbiSurface {
        format: BinaryFormat::Elf64,
        soname_or_install_name: elf.soname.clone(),
        exported_symbols,
        abi_digest: elf.abi_digest.clone(),
        raw_blake3: elf.raw_file_blake3.clone(),
    }
}

fn macho_to_native_surface(macho: &MachOAbiSurface) -> NativeAbiSurface {
    let exported_symbols = macho
        .exported_symbols
        .iter()
        .map(|s| NativeExportedSymbol {
            name: s.name.clone(),
            detail: format!(
                "flags=0x{:x}:reexport={:?}:{:?}",
                s.flags, s.reexport_dylib_ordinal, s.reexport_import_name
            ),
        })
        .collect();
    NativeAbiSurface {
        format: BinaryFormat::MachO64,
        soname_or_install_name: macho.install_name.clone(),
        exported_symbols,
        abi_digest: macho.abi_digest.clone(),
        raw_blake3: macho.raw_blake3.clone(),
    }
}

fn pe_to_native_surface(pe: &PeAbiSurface) -> NativeAbiSurface {
    let exported_symbols = pe
        .exported_symbols
        .iter()
        .map(|s| {
            let name = s
                .name
                .clone()
                .unwrap_or_else(|| format!("#{}", s.ordinal));
            NativeExportedSymbol {
                name,
                detail: format!("ordinal={}:forwarder={:?}", s.ordinal, s.forwarder),
            }
        })
        .collect();
    NativeAbiSurface {
        format: BinaryFormat::Pe64,
        soname_or_install_name: pe.dll_name.clone(),
        exported_symbols,
        abi_digest: pe.abi_digest.clone(),
        raw_blake3: pe.raw_blake3.clone(),
    }
}

// ============================================================================
// Low-level Safe Binary Reading & Hashing Helpers
// ============================================================================

fn read_binary_file(path: &Path, kind: &str) -> Result<Vec<u8>, RunError> {
    fs::read(path).map_err(|err| {
        RunError::Internal(format!(
            "failed to read {kind} file {}: {err}",
            path.display()
        ))
    })
}

fn hash_raw_bytes(bytes: &[u8]) -> String {
    format!("blake3:{}", blake3::hash(bytes).to_hex())
}

fn feed_str(hasher: &mut blake3::Hasher, value: &str) {
    let bytes = value.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn feed_opt_str(hasher: &mut blake3::Hasher, value: Option<&str>) {
    match value {
        None => {
            hasher.update(&[0u8]);
        }
        Some(v) => {
            hasher.update(&[1u8]);
            feed_str(hasher, v);
        }
    }
}

fn read_u16_le(bytes: &[u8], offset: usize, path: &Path) -> Result<u16, RunError> {
    let end = offset.checked_add(2).ok_or_else(|| {
        RunError::Internal(format!("file {} u16 offset overflow", path.display()))
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        RunError::Internal(format!(
            "file {} truncated u16 at offset {offset}",
            path.display()
        ))
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize, path: &Path) -> Result<u32, RunError> {
    let end = offset.checked_add(4).ok_or_else(|| {
        RunError::Internal(format!("file {} u32 offset overflow", path.display()))
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        RunError::Internal(format!(
            "file {} truncated u32 at offset {offset}",
            path.display()
        ))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u32(bytes: &[u8], offset: usize, endian: Endianness, path: &Path) -> Result<u32, RunError> {
    let end = offset.checked_add(4).ok_or_else(|| {
        RunError::Internal(format!("file {} u32 offset overflow", path.display()))
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        RunError::Internal(format!(
            "file {} truncated u32 at offset {offset}",
            path.display()
        ))
    })?;
    let arr = [slice[0], slice[1], slice[2], slice[3]];
    Ok(match endian {
        Endianness::Little => u32::from_le_bytes(arr),
        Endianness::Big => u32::from_be_bytes(arr),
    })
}

fn read_c_string(
    bytes: &[u8],
    offset: usize,
    path: &Path,
    label: &str,
) -> Result<String, RunError> {
    let tail = bytes.get(offset..).ok_or_else(|| {
        RunError::Internal(format!(
            "{label} in {} string offset {offset} out of bounds (len={})",
            path.display(),
            bytes.len()
        ))
    })?;
    let limit = tail.len().min(MAX_SYMBOL_NAME_LEN);
    let nul_pos = tail[..limit]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(limit);
    Ok(String::from_utf8_lossy(&tail[..nul_pos]).into_owned())
}

fn read_c_string_advance(
    bytes: &[u8],
    cursor: &mut usize,
    path: &Path,
    label: &str,
) -> Result<String, RunError> {
    let tail = bytes.get(*cursor..).ok_or_else(|| {
        RunError::Internal(format!(
            "{label} in {} string offset {} out of bounds (len={})",
            path.display(),
            *cursor,
            bytes.len()
        ))
    })?;
    let Some(nul_pos) = tail.iter().position(|&b| b == 0) else {
        return Err(RunError::Internal(format!(
            "{label} in {} unterminated string at offset {}",
            path.display(),
            *cursor
        )));
    };
    if nul_pos > MAX_SYMBOL_NAME_LEN {
        return Err(RunError::Internal(format!(
            "{label} in {} string exceeds {MAX_SYMBOL_NAME_LEN} bytes",
            path.display()
        )));
    }
    let s = String::from_utf8_lossy(&tail[..nul_pos]).into_owned();
    *cursor += nul_pos + 1;
    Ok(s)
}

fn read_uleb128(bytes: &[u8], cursor: &mut usize, path: &Path) -> Result<u64, RunError> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        let byte = *bytes.get(*cursor).ok_or_else(|| {
            RunError::Internal(format!(
                "Mach-O 64 file {} truncated ULEB128 at offset {}",
                path.display(),
                *cursor
            ))
        })?;
        *cursor += 1;

        let low = u64::from(byte & 0x7F);
        if shift >= 64 || (shift == 63 && low > 1) {
            return Err(RunError::Internal(format!(
                "Mach-O 64 file {} ULEB128 overflow",
                path.display()
            )));
        }
        value |= low << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn encode_uleb128(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    struct SynthMachOSym<'a> {
        name: &'a str,
        n_type: u8,
        n_sect: u8,
        n_value: u64,
    }

    struct SynthTrieExport<'a> {
        name: &'a str,
        flags: u64,
        addr: u64,
        resolver_addr: u64,
        reexport_ordinal: u64,
        reexport_name: &'a str,
    }

    /// Build a flat 2-level Mach-O export trie (root -> one edge per export).
    fn build_synthetic_export_trie(exports: &[SynthTrieExport<'_>]) -> Vec<u8> {
        if exports.is_empty() {
            return vec![0, 0];
        }
        // First build leaf nodes to know their exact byte sizes.
        let mut leaves: Vec<Vec<u8>> = Vec::with_capacity(exports.len());
        for exp in exports {
            let mut term = Vec::new();
            encode_uleb128(exp.flags, &mut term);
            if (exp.flags & EXPORT_SYMBOL_FLAGS_REEXPORT) != 0 {
                encode_uleb128(exp.reexport_ordinal, &mut term);
                term.extend_from_slice(exp.reexport_name.as_bytes());
                term.push(0);
            } else if (exp.flags & EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER) != 0 {
                encode_uleb128(exp.addr, &mut term);
                encode_uleb128(exp.resolver_addr, &mut term);
            } else {
                encode_uleb128(exp.addr, &mut term);
            }
            let mut leaf = Vec::new();
            encode_uleb128(term.len() as u64, &mut leaf);
            leaf.extend_from_slice(&term);
            leaf.push(0); // child_count = 0
            leaves.push(leaf);
        }

        // Fixed-point compute root size so child offsets are exact.
        let mut root_size_guess = 2usize;
        let root = loop {
            let mut root_buf = Vec::new();
            root_buf.push(0); // terminal_size = 0
            root_buf.push(exports.len() as u8);
            let mut next_leaf_off = root_size_guess;
            for (exp, leaf) in exports.iter().zip(leaves.iter()) {
                root_buf.extend_from_slice(exp.name.as_bytes());
                root_buf.push(0);
                encode_uleb128(next_leaf_off as u64, &mut root_buf);
                next_leaf_off += leaf.len();
            }
            if root_buf.len() == root_size_guess {
                break root_buf;
            }
            root_size_guess = root_buf.len();
        };

        let mut trie = root;
        for leaf in leaves {
            trie.extend_from_slice(&leaf);
        }
        trie
    }

    fn build_synthetic_macho64_dylib(
        cputype: u32,
        install_name: &str,
        current_version: u32,
        compat_version: u32,
        text_bytes: &[u8],
        symtab_syms: &[SynthMachOSym<'_>],
        trie_exports: &[SynthTrieExport<'_>],
        big_endian: bool,
    ) -> Vec<u8> {
        let put_u32 = |buf: &mut Vec<u8>, v: u32| {
            if big_endian {
                buf.extend_from_slice(&v.to_be_bytes());
            } else {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        };
        let put_u16 = |buf: &mut Vec<u8>, v: u16| {
            if big_endian {
                buf.extend_from_slice(&v.to_be_bytes());
            } else {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        };
        let put_u64 = |buf: &mut Vec<u8>, v: u64| {
            if big_endian {
                buf.extend_from_slice(&v.to_be_bytes());
            } else {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        };

        // 1. LC_ID_DYLIB command.
        let mut lc_id = Vec::new();
        let name_bytes = install_name.as_bytes();
        let raw_id_size = 24 + name_bytes.len() + 1;
        let aligned_id_size = (raw_id_size + 7) & !7;
        put_u32(&mut lc_id, LC_ID_DYLIB);
        put_u32(&mut lc_id, aligned_id_size as u32);
        put_u32(&mut lc_id, 24); // name.offset
        put_u32(&mut lc_id, 0); // timestamp
        put_u32(&mut lc_id, current_version);
        put_u32(&mut lc_id, compat_version);
        lc_id.extend_from_slice(name_bytes);
        lc_id.push(0);
        lc_id.resize(aligned_id_size, 0);

        let sizeofcmds = lc_id.len() + LC_SYMTAB_MIN_SIZE + LC_LINKEDIT_DATA_MIN_SIZE;

        // Build payload regions placed right after header + load commands.
        let mut payload = Vec::new();
        let payload_base = MACHO64_HEADER_SIZE + sizeofcmds;

        // Private .text bytes.
        payload.extend_from_slice(text_bytes);
        while payload.len() % 8 != 0 {
            payload.push(0);
        }

        // String table.
        let mut strtab = vec![0u8];
        let mut str_offsets = Vec::with_capacity(symtab_syms.len());
        for sym in symtab_syms {
            let off = strtab.len() as u32;
            strtab.extend_from_slice(sym.name.as_bytes());
            strtab.push(0);
            str_offsets.push(off);
        }

        // Symbol table.
        let symoff = payload_base + payload.len();
        for (sym, &strx) in symtab_syms.iter().zip(str_offsets.iter()) {
            put_u32(&mut payload, strx);
            payload.push(sym.n_type);
            payload.push(sym.n_sect);
            put_u16(&mut payload, 0); // n_desc
            put_u64(&mut payload, sym.n_value);
        }

        let stroff = payload_base + payload.len();
        payload.extend_from_slice(&strtab);
        while payload.len() % 8 != 0 {
            payload.push(0);
        }

        // Export trie.
        let trie = build_synthetic_export_trie(trie_exports);
        let trie_off = payload_base + payload.len();
        payload.extend_from_slice(&trie);

        // LC_SYMTAB command.
        let mut lc_symtab = Vec::new();
        put_u32(&mut lc_symtab, LC_SYMTAB);
        put_u32(&mut lc_symtab, LC_SYMTAB_MIN_SIZE as u32);
        put_u32(&mut lc_symtab, symoff as u32);
        put_u32(&mut lc_symtab, symtab_syms.len() as u32);
        put_u32(&mut lc_symtab, stroff as u32);
        put_u32(&mut lc_symtab, strtab.len() as u32);

        // LC_DYLD_EXPORTS_TRIE command.
        let mut lc_trie = Vec::new();
        put_u32(&mut lc_trie, LC_DYLD_EXPORTS_TRIE);
        put_u32(&mut lc_trie, LC_LINKEDIT_DATA_MIN_SIZE as u32);
        put_u32(&mut lc_trie, trie_off as u32);
        put_u32(&mut lc_trie, trie.len() as u32);

        // Assemble mach_header_64 + load commands + payload.
        let mut buf = Vec::new();
        if big_endian {
            buf.extend_from_slice(&MH_CIGAM_64_BE_BYTES);
        } else {
            buf.extend_from_slice(&MH_MAGIC_64_LE_BYTES);
        }
        put_u32(&mut buf, cputype);
        put_u32(&mut buf, 0); // cpusubtype
        put_u32(&mut buf, 6); // MH_DYLIB
        put_u32(&mut buf, 3); // ncmds
        put_u32(&mut buf, sizeofcmds as u32);
        put_u32(&mut buf, 0); // flags
        put_u32(&mut buf, 0); // reserved

        buf.extend_from_slice(&lc_id);
        buf.extend_from_slice(&lc_symtab);
        buf.extend_from_slice(&lc_trie);
        buf.extend_from_slice(&payload);
        buf
    }

    struct SynthPeExport<'a> {
        name: Option<&'a str>,
        ordinal_offset: u32,
        func_rva: u32,
        forwarder: Option<&'a str>,
    }

    fn build_synthetic_pe64_dll(
        machine: u16,
        dll_name: &str,
        ordinal_base: u32,
        text_bytes: &[u8],
        exports: &[SynthPeExport<'_>],
    ) -> Vec<u8> {
        let pe_off: usize = 0x80;
        let opt_size: u16 = 0xF0; // 240 bytes (standard PE32+ with 16 data directories)
        let sec_table_off = pe_off + 4 + COFF_HEADER_SIZE + usize::from(opt_size);
        let headers_end = sec_table_off + 2 * PE_SECTION_HEADER_SIZE;
        let text_raw_off = (headers_end + 0x1FF) & !0x1FF;
        let text_rva: u32 = 0x1000;
        let text_raw_size = (text_bytes.len().max(1) + 0x1FF) & !0x1FF;

        let edata_raw_off = text_raw_off + text_raw_size;
        let edata_rva: u32 = 0x2000;

        // Build .edata contents.
        let num_functions = exports
            .iter()
            .map(|e| e.ordinal_offset + 1)
            .max()
            .unwrap_or(0) as usize;
        let named_exports: Vec<&SynthPeExport<'_>> =
            exports.iter().filter(|e| e.name.is_some()).collect();
        let num_names = named_exports.len();

        let funcs_rel = PE_EXPORT_DIRECTORY_SIZE;
        let names_rel = funcs_rel + num_functions * 4;
        let ordinals_rel = names_rel + num_names * 4;
        let strings_rel = ordinals_rel + num_names * 2;

        let mut edata = vec![0u8; strings_rel];

        // DLL name string.
        let dll_name_rva = edata_rva + edata.len() as u32;
        edata.extend_from_slice(dll_name.as_bytes());
        edata.push(0);

        // Write AddressOfFunctions (with forwarder strings appended inside .edata).
        for exp in exports {
            let rva = if let Some(fwd) = exp.forwarder {
                let fwd_rva = edata_rva + edata.len() as u32;
                edata.extend_from_slice(fwd.as_bytes());
                edata.push(0);
                fwd_rva
            } else {
                exp.func_rva
            };
            let pos = funcs_rel + (exp.ordinal_offset as usize) * 4;
            edata[pos..pos + 4].copy_from_slice(&rva.to_le_bytes());
        }

        // Write AddressOfNames and AddressOfNameOrdinals.
        for (idx, exp) in named_exports.iter().enumerate() {
            let name = exp.name.expect("filtered named export");
            let sym_name_rva = edata_rva + edata.len() as u32;
            edata.extend_from_slice(name.as_bytes());
            edata.push(0);

            let npos = names_rel + idx * 4;
            edata[npos..npos + 4].copy_from_slice(&sym_name_rva.to_le_bytes());

            let opos = ordinals_rel + idx * 2;
            edata[opos..opos + 2].copy_from_slice(&(exp.ordinal_offset as u16).to_le_bytes());
        }

        let edata_virtual_size = edata.len() as u32;
        let edata_raw_size = (edata.len().max(1) + 0x1FF) & !0x1FF;

        // Fill IMAGE_EXPORT_DIRECTORY at edata[0..40].
        edata[12..16].copy_from_slice(&dll_name_rva.to_le_bytes());
        edata[16..20].copy_from_slice(&ordinal_base.to_le_bytes());
        edata[20..24].copy_from_slice(&(num_functions as u32).to_le_bytes());
        edata[24..28].copy_from_slice(&(num_names as u32).to_le_bytes());
        edata[28..32].copy_from_slice(&(edata_rva + funcs_rel as u32).to_le_bytes());
        edata[32..36].copy_from_slice(&(edata_rva + names_rel as u32).to_le_bytes());
        edata[36..40].copy_from_slice(&(edata_rva + ordinals_rel as u32).to_le_bytes());

        let total_size = edata_raw_off + edata_raw_size;
        let mut buf = vec![0u8; total_size];

        // DOS header.
        buf[0..2].copy_from_slice(&DOS_MAGIC);
        buf[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());

        // PE signature + COFF header.
        buf[pe_off..pe_off + 4].copy_from_slice(&PE_SIGNATURE);
        let coff = pe_off + 4;
        buf[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
        buf[coff + 2..coff + 4].copy_from_slice(&2u16.to_le_bytes()); // 2 sections
        buf[coff + 16..coff + 18].copy_from_slice(&opt_size.to_le_bytes());
        buf[coff + 18..coff + 20].copy_from_slice(&0x2002u16.to_le_bytes()); // DLL | EXECUTABLE

        // Optional header (PE32+).
        let opt = coff + COFF_HEADER_SIZE;
        buf[opt..opt + 2].copy_from_slice(&PE32PLUS_OPT_MAGIC.to_le_bytes());
        buf[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
        // DataDirectory[0] = Export Table.
        buf[opt + 112..opt + 116].copy_from_slice(&edata_rva.to_le_bytes());
        buf[opt + 116..opt + 120].copy_from_slice(&edata_virtual_size.to_le_bytes());

        // Section 0: .text
        let s0 = sec_table_off;
        buf[s0..s0 + 5].copy_from_slice(b".text");
        buf[s0 + 8..s0 + 12].copy_from_slice(&(text_bytes.len() as u32).to_le_bytes());
        buf[s0 + 12..s0 + 16].copy_from_slice(&text_rva.to_le_bytes());
        buf[s0 + 16..s0 + 20].copy_from_slice(&(text_raw_size as u32).to_le_bytes());
        buf[s0 + 20..s0 + 24].copy_from_slice(&(text_raw_off as u32).to_le_bytes());

        // Section 1: .edata
        let s1 = sec_table_off + PE_SECTION_HEADER_SIZE;
        buf[s1..s1 + 6].copy_from_slice(b".edata");
        buf[s1 + 8..s1 + 12].copy_from_slice(&edata_virtual_size.to_le_bytes());
        buf[s1 + 12..s1 + 16].copy_from_slice(&edata_rva.to_le_bytes());
        buf[s1 + 16..s1 + 20].copy_from_slice(&(edata_raw_size as u32).to_le_bytes());
        buf[s1 + 20..s1 + 24].copy_from_slice(&(edata_raw_off as u32).to_le_bytes());

        // Copy section payloads.
        buf[text_raw_off..text_raw_off + text_bytes.len()].copy_from_slice(text_bytes);
        buf[edata_raw_off..edata_raw_off + edata.len()].copy_from_slice(&edata);

        buf
    }

    fn build_minimal_elf64_so(soname: &str, text_bytes: &[u8], func_addr: u64) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1;
        buf[16..18].copy_from_slice(&3u16.to_le_bytes());
        buf[18..20].copy_from_slice(&62u16.to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes());
        buf[58..60].copy_from_slice(&64u16.to_le_bytes());

        let text_off = buf.len();
        buf.extend_from_slice(text_bytes);

        let dynstr_off = buf.len();
        let mut dynstr = vec![0u8];
        let soname_idx = dynstr.len() as u64;
        dynstr.extend_from_slice(soname.as_bytes());
        dynstr.push(0);
        let sym_idx = dynstr.len() as u32;
        dynstr.extend_from_slice(b"compute_answer");
        dynstr.push(0);
        buf.extend_from_slice(&dynstr);
        while buf.len() % 8 != 0 {
            buf.push(0);
        }

        let dynsym_off = buf.len();
        buf.extend_from_slice(&[0u8; 24]); // null sym
        let mut sym = [0u8; 24];
        sym[0..4].copy_from_slice(&sym_idx.to_le_bytes());
        sym[4] = (1 << 4) | 2; // STB_GLOBAL | STT_FUNC
        sym[6..8].copy_from_slice(&1u16.to_le_bytes());
        sym[8..16].copy_from_slice(&func_addr.to_le_bytes());
        sym[16..24].copy_from_slice(&32u64.to_le_bytes());
        buf.extend_from_slice(&sym);
        let dynsym_size = buf.len() - dynsym_off;

        let dynamic_off = buf.len();
        buf.extend_from_slice(&14u64.to_le_bytes()); // DT_SONAME
        buf.extend_from_slice(&soname_idx.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // DT_NULL
        buf.extend_from_slice(&0u64.to_le_bytes());
        let dynamic_size = buf.len() - dynamic_off;

        while buf.len() % 8 != 0 {
            buf.push(0);
        }

        let shoff = buf.len() as u64;
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[60..62].copy_from_slice(&5u16.to_le_bytes());

        let push_shdr = |out: &mut Vec<u8>, sh_type: u32, off: usize, sz: usize, link: u32, es: usize| {
            let mut sh = [0u8; 64];
            sh[4..8].copy_from_slice(&sh_type.to_le_bytes());
            sh[24..32].copy_from_slice(&(off as u64).to_le_bytes());
            sh[32..40].copy_from_slice(&(sz as u64).to_le_bytes());
            sh[40..44].copy_from_slice(&link.to_le_bytes());
            sh[56..64].copy_from_slice(&(es as u64).to_le_bytes());
            out.extend_from_slice(&sh);
        };
        push_shdr(&mut buf, 0, 0, 0, 0, 0);
        push_shdr(&mut buf, 1, text_off, text_bytes.len(), 0, 0);
        push_shdr(&mut buf, 3, dynstr_off, dynstr.len(), 0, 0);
        push_shdr(&mut buf, 11, dynsym_off, dynsym_size, 2, 24);
        push_shdr(&mut buf, 6, dynamic_off, dynamic_size, 2, 16);
        buf
    }

    #[test]
    fn macho64_private_code_and_address_changes_preserve_abi_and_allow_early_cutoff() {
        let dir = TempDir::new().expect("tempdir");
        let v1_path = dir.path().join("libdemo_v1.dylib");
        let v2_path = dir.path().join("libdemo_v2.dylib");
        let v3_added_path = dir.path().join("libdemo_v3_added.dylib");
        let v4_compat_path = dir.path().join("libdemo_v4_compat.dylib");

        let v1 = build_synthetic_macho64_dylib(
            0x0100_000C, // CPU_TYPE_ARM64
            "@rpath/libdemo.1.dylib",
            0x0001_0000,
            0x0001_0000,
            &[0xD6, 0x5F, 0x03, 0xC0],
            &[
                SynthMachOSym {
                    name: "_private_local",
                    n_type: N_SECT, // non-external, must be ignored
                    n_sect: 1,
                    n_value: 0x1000,
                },
                SynthMachOSym {
                    name: "_debug_stab",
                    n_type: N_STAB | N_EXT | N_SECT, // stab, must be ignored
                    n_sect: 1,
                    n_value: 0x1010,
                },
                SynthMachOSym {
                    name: "_undef_import",
                    n_type: N_EXT, // N_UNDF, must be ignored
                    n_sect: 0,
                    n_value: 0,
                },
                SynthMachOSym {
                    name: "_public_api",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x2000,
                },
            ],
            &[
                SynthTrieExport {
                    name: "_public_api",
                    flags: 0,
                    addr: 0x2000,
                    resolver_addr: 0,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_fast_dispatch",
                    flags: EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER,
                    addr: 0x2100,
                    resolver_addr: 0x2200,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_reexported_sym",
                    flags: EXPORT_SYMBOL_FLAGS_REEXPORT,
                    addr: 0,
                    resolver_addr: 0,
                    reexport_ordinal: 1,
                    reexport_name: "_upstream_sym",
                },
            ],
            false,
        );

        // v2: different .text bytes, shifted n_value and trie offsets, bumped current_version,
        // same compatibility_version and exported ABI surface.
        let v2 = build_synthetic_macho64_dylib(
            0x0100_000C,
            "@rpath/libdemo.1.dylib",
            0x0001_0200, // current_version bump (informational)
            0x0001_0000, // same compatibility_version
            &[0x1F, 0x20, 0x03, 0xD5, 0xD6, 0x5F, 0x03, 0xC0],
            &[
                SynthMachOSym {
                    name: "_private_local_renamed",
                    n_type: N_SECT,
                    n_sect: 1,
                    n_value: 0x9999,
                },
                SynthMachOSym {
                    name: "_public_api",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x4500, // shifted address
                },
            ],
            &[
                SynthTrieExport {
                    name: "_public_api",
                    flags: 0,
                    addr: 0x4500,
                    resolver_addr: 0,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_fast_dispatch",
                    flags: EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER,
                    addr: 0x4600,
                    resolver_addr: 0x4700,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_reexported_sym",
                    flags: EXPORT_SYMBOL_FLAGS_REEXPORT,
                    addr: 0,
                    resolver_addr: 0,
                    reexport_ordinal: 1,
                    reexport_name: "_upstream_sym",
                },
            ],
            false,
        );

        // v3: adds a new exported symbol.
        let v3_added = build_synthetic_macho64_dylib(
            0x0100_000C,
            "@rpath/libdemo.1.dylib",
            0x0001_0200,
            0x0001_0000,
            &[0xD6, 0x5F, 0x03, 0xC0],
            &[
                SynthMachOSym {
                    name: "_public_api",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x2000,
                },
                SynthMachOSym {
                    name: "_new_v3_export",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x2400,
                },
            ],
            &[
                SynthTrieExport {
                    name: "_public_api",
                    flags: 0,
                    addr: 0x2000,
                    resolver_addr: 0,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_fast_dispatch",
                    flags: EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER,
                    addr: 0x2100,
                    resolver_addr: 0x2200,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_reexported_sym",
                    flags: EXPORT_SYMBOL_FLAGS_REEXPORT,
                    addr: 0,
                    resolver_addr: 0,
                    reexport_ordinal: 1,
                    reexport_name: "_upstream_sym",
                },
            ],
            false,
        );

        // v4: changes compatibility_version.
        let v4_compat = build_synthetic_macho64_dylib(
            0x0100_000C,
            "@rpath/libdemo.1.dylib",
            0x0002_0000,
            0x0002_0000,
            &[0xD6, 0x5F, 0x03, 0xC0],
            &[SynthMachOSym {
                name: "_public_api",
                n_type: N_EXT | N_SECT,
                n_sect: 1,
                n_value: 0x2000,
            }],
            &[
                SynthTrieExport {
                    name: "_public_api",
                    flags: 0,
                    addr: 0x2000,
                    resolver_addr: 0,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_fast_dispatch",
                    flags: EXPORT_SYMBOL_FLAGS_STUB_AND_RESOLVER,
                    addr: 0x2100,
                    resolver_addr: 0x2200,
                    reexport_ordinal: 0,
                    reexport_name: "",
                },
                SynthTrieExport {
                    name: "_reexported_sym",
                    flags: EXPORT_SYMBOL_FLAGS_REEXPORT,
                    addr: 0,
                    resolver_addr: 0,
                    reexport_ordinal: 1,
                    reexport_name: "_upstream_sym",
                },
            ],
            false,
        );

        fs::write(&v1_path, &v1).expect("write v1");
        fs::write(&v2_path, &v2).expect("write v2");
        fs::write(&v3_added_path, &v3_added).expect("write v3");
        fs::write(&v4_compat_path, &v4_compat).expect("write v4");

        let s1 = extract_macho64_abi_surface(&v1_path).expect("extract v1");
        assert_eq!(s1.install_name.as_deref(), Some("@rpath/libdemo.1.dylib"));
        assert_eq!(s1.current_version, Some(0x0001_0000));
        assert_eq!(s1.compatibility_version, Some(0x0001_0000));
        assert_eq!(s1.exported_symbols.len(), 3);
        assert!(s1.exported_symbols.iter().any(|s| s.name == "_public_api"));
        assert!(
            s1.exported_symbols
                .iter()
                .any(|s| s.name == "_fast_dispatch" && s.is_stub_and_resolver)
        );
        assert!(s1.exported_symbols.iter().any(|s| {
            s.name == "_reexported_sym"
                && s.is_reexport
                && s.reexport_dylib_ordinal == Some(1)
                && s.reexport_import_name.as_deref() == Some("_upstream_sym")
        }));

        let diff_same_abi = diff_macho64_abi(&v1_path, &v2_path).expect("diff v1 vs v2");
        assert_eq!(diff_same_abi.format, BinaryFormat::MachO64);
        assert!(diff_same_abi.raw_bytes_changed);
        assert!(diff_same_abi.abi_identical);
        assert!(diff_same_abi.can_skip_downstream_rebuild);
        assert!(diff_same_abi.added_symbols.is_empty());
        assert!(diff_same_abi.removed_symbols.is_empty());
        assert!(diff_same_abi.changed_symbols.is_empty());

        let diff_added = diff_macho64_abi(&v1_path, &v3_added_path).expect("diff v1 vs v3");
        assert!(!diff_added.abi_identical);
        assert!(!diff_added.can_skip_downstream_rebuild);
        assert_eq!(diff_added.added_symbols, vec!["_new_v3_export".to_string()]);
        assert!(diff_added.removed_symbols.is_empty());

        let diff_removed = diff_macho64_abi(&v3_added_path, &v1_path).expect("diff v3 vs v1");
        assert!(!diff_removed.abi_identical);
        assert_eq!(
            diff_removed.removed_symbols,
            vec!["_new_v3_export".to_string()]
        );

        let diff_compat = diff_macho64_abi(&v1_path, &v4_compat_path).expect("diff v1 vs v4");
        assert!(!diff_compat.abi_identical);
        assert!(!diff_compat.can_skip_downstream_rebuild);

        // Big-endian MH_CIGAM_64 also parses cleanly.
        let be_bytes = build_synthetic_macho64_dylib(
            0x0100_0012, // CPU_TYPE_POWERPC64
            "/usr/lib/libbe.dylib",
            0x0001_0000,
            0x0001_0000,
            &[0x4E, 0x80, 0x00, 0x20],
            &[SynthMachOSym {
                name: "_be_func",
                n_type: N_EXT | N_SECT,
                n_sect: 1,
                n_value: 0x1000,
            }],
            &[],
            true,
        );
        let be_surface =
            extract_macho64_abi_surface_bytes(&be_bytes, Path::new("libbe.dylib"))
                .expect("extract big-endian Mach-O 64");
        assert_eq!(be_surface.cputype, 0x0100_0012);
        assert_eq!(be_surface.install_name.as_deref(), Some("/usr/lib/libbe.dylib"));
        assert_eq!(be_surface.exported_symbols.len(), 1);
        assert_eq!(be_surface.exported_symbols[0].name, "_be_func");
    }

    #[test]
    fn pe64_private_code_and_rva_shifts_preserve_abi_while_export_changes_invalidate() {
        let dir = TempDir::new().expect("tempdir");
        let v1_path = dir.path().join("demo_v1.dll");
        let v2_path = dir.path().join("demo_v2.dll");
        let v3_added_path = dir.path().join("demo_v3_added.dll");
        let v4_fwd_changed_path = dir.path().join("demo_v4_fwd.dll");
        let v5_ord_changed_path = dir.path().join("demo_v5_ord.dll");

        let v1 = build_synthetic_pe64_dll(
            0x8664, // IMAGE_FILE_MACHINE_AMD64
            "mantle_demo.dll",
            1,
            &[0xC3, 0x90, 0x90, 0x90],
            &[
                SynthPeExport {
                    name: Some("ComputeHash"),
                    ordinal_offset: 0,
                    func_rva: 0x1000,
                    forwarder: None,
                },
                SynthPeExport {
                    name: None, // ordinal-only export (#2)
                    ordinal_offset: 1,
                    func_rva: 0x1040,
                    forwarder: None,
                },
                SynthPeExport {
                    name: Some("HeapAllocProxy"),
                    ordinal_offset: 2,
                    func_rva: 0,
                    forwarder: Some("NTDLL.RtlAllocateHeap"),
                },
            ],
        );

        // v2: different .text bytes and shifted function RVAs, identical ABI.
        let v2 = build_synthetic_pe64_dll(
            0x8664,
            "mantle_demo.dll",
            1,
            &[0x48, 0x89, 0xC8, 0xC3, 0xCC, 0xCC],
            &[
                SynthPeExport {
                    name: Some("ComputeHash"),
                    ordinal_offset: 0,
                    func_rva: 0x1120,
                    forwarder: None,
                },
                SynthPeExport {
                    name: None,
                    ordinal_offset: 1,
                    func_rva: 0x1180,
                    forwarder: None,
                },
                SynthPeExport {
                    name: Some("HeapAllocProxy"),
                    ordinal_offset: 2,
                    func_rva: 0,
                    forwarder: Some("NTDLL.RtlAllocateHeap"),
                },
            ],
        );

        // v3: adds a new export.
        let v3_added = build_synthetic_pe64_dll(
            0x8664,
            "mantle_demo.dll",
            1,
            &[0xC3],
            &[
                SynthPeExport {
                    name: Some("ComputeHash"),
                    ordinal_offset: 0,
                    func_rva: 0x1000,
                    forwarder: None,
                },
                SynthPeExport {
                    name: None,
                    ordinal_offset: 1,
                    func_rva: 0x1040,
                    forwarder: None,
                },
                SynthPeExport {
                    name: Some("HeapAllocProxy"),
                    ordinal_offset: 2,
                    func_rva: 0,
                    forwarder: Some("NTDLL.RtlAllocateHeap"),
                },
                SynthPeExport {
                    name: Some("VerifySignature"),
                    ordinal_offset: 3,
                    func_rva: 0x1080,
                    forwarder: None,
                },
            ],
        );

        // v4: changes forwarder target.
        let v4_fwd = build_synthetic_pe64_dll(
            0x8664,
            "mantle_demo.dll",
            1,
            &[0xC3],
            &[
                SynthPeExport {
                    name: Some("ComputeHash"),
                    ordinal_offset: 0,
                    func_rva: 0x1000,
                    forwarder: None,
                },
                SynthPeExport {
                    name: None,
                    ordinal_offset: 1,
                    func_rva: 0x1040,
                    forwarder: None,
                },
                SynthPeExport {
                    name: Some("HeapAllocProxy"),
                    ordinal_offset: 2,
                    func_rva: 0,
                    forwarder: Some("KERNELBASE.HeapAlloc"),
                },
            ],
        );

        // v5: changes ordinal base (shifts all ordinals).
        let v5_ord = build_synthetic_pe64_dll(
            0x8664,
            "mantle_demo.dll",
            10,
            &[0xC3],
            &[
                SynthPeExport {
                    name: Some("ComputeHash"),
                    ordinal_offset: 0,
                    func_rva: 0x1000,
                    forwarder: None,
                },
                SynthPeExport {
                    name: None,
                    ordinal_offset: 1,
                    func_rva: 0x1040,
                    forwarder: None,
                },
                SynthPeExport {
                    name: Some("HeapAllocProxy"),
                    ordinal_offset: 2,
                    func_rva: 0,
                    forwarder: Some("NTDLL.RtlAllocateHeap"),
                },
            ],
        );

        fs::write(&v1_path, &v1).expect("write v1");
        fs::write(&v2_path, &v2).expect("write v2");
        fs::write(&v3_added_path, &v3_added).expect("write v3");
        fs::write(&v4_fwd_changed_path, &v4_fwd).expect("write v4");
        fs::write(&v5_ord_changed_path, &v5_ord).expect("write v5");

        let s1 = extract_pe64_abi_surface(&v1_path).expect("extract PE v1");
        assert_eq!(s1.dll_name.as_deref(), Some("mantle_demo.dll"));
        assert_eq!(s1.machine, 0x8664);
        assert_eq!(s1.exported_symbols.len(), 3);
        assert!(
            s1.exported_symbols
                .iter()
                .any(|s| s.ordinal == 2 && s.name.is_none() && s.forwarder.is_none())
        );
        assert!(s1.exported_symbols.iter().any(|s| {
            s.name.as_deref() == Some("HeapAllocProxy")
                && s.forwarder.as_deref() == Some("NTDLL.RtlAllocateHeap")
        }));

        let diff_same = diff_pe64_abi(&v1_path, &v2_path).expect("diff PE v1 vs v2");
        assert_eq!(diff_same.format, BinaryFormat::Pe64);
        assert!(diff_same.raw_bytes_changed);
        assert!(diff_same.abi_identical);
        assert!(diff_same.can_skip_downstream_rebuild);
        assert!(diff_same.added_symbols.is_empty());
        assert!(diff_same.removed_symbols.is_empty());
        assert!(diff_same.changed_symbols.is_empty());

        let diff_added = diff_pe64_abi(&v1_path, &v3_added_path).expect("diff PE v1 vs v3");
        assert!(!diff_added.abi_identical);
        assert!(!diff_added.can_skip_downstream_rebuild);
        assert_eq!(diff_added.added_symbols, vec!["VerifySignature".to_string()]);

        let diff_fwd = diff_pe64_abi(&v1_path, &v4_fwd_changed_path).expect("diff PE v1 vs v4");
        assert!(!diff_fwd.abi_identical);
        assert_eq!(diff_fwd.changed_symbols, vec!["HeapAllocProxy".to_string()]);

        let diff_ord = diff_pe64_abi(&v1_path, &v5_ord_changed_path).expect("diff PE v1 vs v5");
        assert!(!diff_ord.abi_identical);
        assert!(
            diff_ord
                .changed_symbols
                .contains(&"ComputeHash".to_string())
        );
    }

    #[test]
    fn unified_native_abi_dispatcher_handles_elf64_macho64_pe64_and_rejects_malformed() {
        let dir = TempDir::new().expect("tempdir");

        // 1. ELF64 via unified dispatcher.
        let elf_v1 = dir.path().join("libu_v1.so");
        let elf_v2 = dir.path().join("libu_v2.so");
        fs::write(
            &elf_v1,
            build_minimal_elf64_so("libu.so.1", &[0x90, 0xC3], 0x1000),
        )
        .expect("write elf v1");
        fs::write(
            &elf_v2,
            build_minimal_elf64_so("libu.so.1", &[0x90, 0x90, 0x90, 0xC3], 0x2000),
        )
        .expect("write elf v2");

        let elf_diff = diff_native_abi(&elf_v1, &elf_v2).expect("unified diff elf");
        assert_eq!(elf_diff.format, BinaryFormat::Elf64);
        assert!(elf_diff.raw_bytes_changed);
        assert!(elf_diff.abi_identical);
        assert!(elf_diff.can_skip_downstream_rebuild);

        // 2. Mach-O 64 via unified dispatcher.
        let macho_v1 = dir.path().join("libu_v1.dylib");
        let macho_v2 = dir.path().join("libu_v2.dylib");
        fs::write(
            &macho_v1,
            build_synthetic_macho64_dylib(
                0x0100_0007,
                "@rpath/libu.dylib",
                1,
                1,
                &[0xC3],
                &[SynthMachOSym {
                    name: "_u_fn",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x1000,
                }],
                &[],
                false,
            ),
        )
        .expect("write macho v1");
        fs::write(
            &macho_v2,
            build_synthetic_macho64_dylib(
                0x0100_0007,
                "@rpath/libu.dylib",
                1,
                1,
                &[0x90, 0xC3],
                &[SynthMachOSym {
                    name: "_u_fn",
                    n_type: N_EXT | N_SECT,
                    n_sect: 1,
                    n_value: 0x3000,
                }],
                &[],
                false,
            ),
        )
        .expect("write macho v2");

        let macho_diff = diff_native_abi(&macho_v1, &macho_v2).expect("unified diff macho");
        assert_eq!(macho_diff.format, BinaryFormat::MachO64);
        assert!(macho_diff.raw_bytes_changed);
        assert!(macho_diff.abi_identical);
        assert!(macho_diff.can_skip_downstream_rebuild);

        // 3. PE32+ via unified dispatcher.
        let pe_v1 = dir.path().join("u_v1.dll");
        let pe_v2 = dir.path().join("u_v2.dll");
        fs::write(
            &pe_v1,
            build_synthetic_pe64_dll(
                0xAA64,
                "u.dll",
                1,
                &[0xC0, 0x03, 0x5F, 0xD6],
                &[SynthPeExport {
                    name: Some("u_fn"),
                    ordinal_offset: 0,
                    func_rva: 0x1000,
                    forwarder: None,
                }],
            ),
        )
        .expect("write pe v1");
        fs::write(
            &pe_v2,
            build_synthetic_pe64_dll(
                0xAA64,
                "u.dll",
                1,
                &[0x1F, 0x20, 0x03, 0xD5, 0xC0, 0x03, 0x5F, 0xD6],
                &[SynthPeExport {
                    name: Some("u_fn"),
                    ordinal_offset: 0,
                    func_rva: 0x1080,
                    forwarder: None,
                }],
            ),
        )
        .expect("write pe v2");

        let pe_diff = diff_native_abi(&pe_v1, &pe_v2).expect("unified diff pe");
        assert_eq!(pe_diff.format, BinaryFormat::Pe64);
        assert!(pe_diff.raw_bytes_changed);
        assert!(pe_diff.abi_identical);
        assert!(pe_diff.can_skip_downstream_rebuild);

        // 4. Malformed / truncated / adversarial inputs must return Err, never panic.
        let malformed_cases: &[&[u8]] = &[
            b"",
            b"not a binary",
            &MH_MAGIC_64_LE_BYTES,                                       // truncated Mach-O header
            &[0xCF, 0xFA, 0xED, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], // Mach-O sizeofcmds > EOF
            b"MZ\x00\x00",                                               // truncated DOS header
            &[b'M', b'Z', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0x7F], // PE e_lfanew past EOF
            b"#!/bin/sh\necho hi\n",                                     // unsupported script
        ];
        for (idx, payload) in malformed_cases.iter().enumerate() {
            let p = PathBuf::from(format!("malformed_{idx}.bin"));
            assert!(
                extract_native_abi_surface_bytes(payload, &p).is_err(),
                "case {idx} should fail cleanly"
            );
            assert!(
                extract_macho64_abi_surface_bytes(payload, &p).is_err(),
                "macho case {idx} should fail cleanly"
            );
            assert!(
                extract_pe64_abi_surface_bytes(payload, &p).is_err(),
                "pe case {idx} should fail cleanly"
            );
        }

        // Cyclic export trie must be rejected cleanly without infinite recursion.
        let cyclic_trie = [
            0u8, // root terminal_size = 0
            1u8, // 1 child
            b'a', 0,   // edge label "a\0"
            0u8, // child offset = 0 (self-loop!)
        ];
        assert!(
            parse_macho_export_trie(&cyclic_trie, Path::new("cyclic.dylib")).is_err(),
            "cyclic export trie must return Err"
        );
    }
}
