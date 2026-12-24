//! ELF64 Shrinkwrap planning, `storeld` immutable symbol offset indexing,
//! constant-memory O(1) ELF64 provenance stamping, and hermetic OCI
//! `security.capability` PAX xattr tar emission.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::{self};
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Section name for pre-resolved immutable `storeld` symbol offset tables.
pub const STORELD_SECTION_NAME: &str = ".note.mantle.storeld";

/// Schema identifier for serialized `StoreldTable` records.
pub const STORELD_SCHEMA_V1: &str = "mantle.storeld.v1";

/// Section name for constant-memory stamped Mantle provenance notes.
pub const PROVENANCE_NOTE_SECTION: &str = ".note.mantle.provenance";

/// PAX extended header key for Linux file capabilities (`security.capability`).
pub const PAX_XATTR_SECURITY_CAPABILITY: &str = "SCHILY.xattr.security.capability";

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_DYN_SIZE: usize = 16;
const ELF64_SYM_SIZE: usize = 24;

const MAX_SECTIONS: usize = 65_535;
const MAX_PROGRAMS: usize = 4_096;
const MAX_DYNAMIC_ENTRIES: usize = 8_192;
const MAX_SYMBOLS: usize = 2_097_152;
const MAX_SHSTRTAB_BYTES: usize = 16 * 1024 * 1024;
const MAX_NOTE_BYTES: usize = 16 * 1024 * 1024;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;
const SHT_DYNSYM: u32 = 11;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;

const SHN_UNDEF: u16 = 0;
const SHN_XINDEX: u16 = 0xffff;

const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;

const MANTLE_NOTE_OWNER: &[u8] = b"MANTLE\0";
const MANTLE_PROVENANCE_NOTE_TYPE: u32 = 0x4d41_4e54; // "MANT"
const MANTLE_STORELD_NOTE_TYPE: u32 = 0x5354_4c44; // "STLD"

const VFS_CAP_REVISION_2: u32 = 0x0200_0000;
const VFS_CAP_FLAGS_EFFECTIVE: u32 = 0x0000_0001;

/// A single `DT_NEEDED` shared library resolved to an immutable store path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShrinkwrapEntry {
    pub original_needed: String,
    pub resolved_store_path: String,
}

/// Result of planning a Shrinkwrap pass on an ELF64 binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShrinkwrapPlan {
    pub elf_path: PathBuf,
    pub runpath_dirs: Vec<String>,
    pub resolved_needed: Vec<ShrinkwrapEntry>,
    pub unresolved_needed: Vec<String>,
    pub eliminated_runpath_probes: usize,
}

/// Pre-resolved symbol offsets for one immutable `DT_NEEDED` store library.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoreldLibraryEntry {
    pub store_path: String,
    pub store_hash: String,
    pub symbols: BTreeMap<String, u64>,
}

/// Pre-resolved immutable symbol offset index (`storeld`) for an ELF64 binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoreldTable {
    pub schema: String,
    pub libraries: Vec<StoreldLibraryEntry>,
    pub symbol_count: usize,
}

/// Report produced by constant-memory O(1) ELF64 provenance stamping.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ElfStampReport {
    pub elf_path: PathBuf,
    pub section_name: String,
    pub payload_bytes: usize,
    pub note_offset: u64,
    pub new_shoff: u64,
    pub section_count: u16,
    pub file_size_before: u64,
    pub file_size_after: u64,
}

/// Linux file capabilities for hermetic OCI `security.capability` PAX xattrs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LinuxCapability {
    CapNetBindService,
    CapNetRaw,
    CapNetAdmin,
    CapSysAdmin,
    CapSysPtrace,
    CapDacOverride,
    Custom(u32),
}

impl LinuxCapability {
    /// Returns the Linux kernel capability bit number (`include/uapi/linux/capability.h`).
    pub const fn cap_bit(self) -> u32 {
        match self {
            Self::CapDacOverride => 1,
            Self::CapNetBindService => 10,
            Self::CapNetAdmin => 12,
            Self::CapNetRaw => 13,
            Self::CapSysPtrace => 19,
            Self::CapSysAdmin => 21,
            Self::Custom(bit) => bit,
        }
    }
}

/// Plans a Shrinkwrap pass for an in-memory ELF64 binary by parsing `DT_NEEDED`
/// and `DT_RUNPATH`/`DT_RPATH`, resolving each `.so` against existing files in
/// `RUNPATH` directories under `search_store_prefix`, and computing the exact
/// number of eliminated failed `RUNPATH` directory probes.
pub fn plan_shrinkwrap_elf64(
    elf_bytes: &[u8],
    elf_path: &Path,
    search_store_prefix: &str,
) -> Result<ShrinkwrapPlan, RunError> {
    validate_elf64_le_header(elf_bytes)?;
    let dynamic = parse_dynamic_strings(elf_bytes)?;

    let raw_runpath = dynamic.runpath.or(dynamic.rpath).unwrap_or_default();
    let origin_dir = elf_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();

    let runpath_dirs: Vec<String> = raw_runpath
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(|entry| expand_origin(entry, &origin_dir))
        .collect();

    let normalized_prefix = normalize_store_prefix(search_store_prefix);

    let mut resolved_needed = Vec::new();
    let mut unresolved_needed = Vec::new();
    let mut eliminated_runpath_probes: usize = 0;

    for needed in dynamic.needed {
        if needed.starts_with('/') {
            let candidate = Path::new(&needed);
            if path_under_prefix(&needed, &normalized_prefix) && candidate.exists() {
                resolved_needed.push(ShrinkwrapEntry {
                    original_needed: needed.clone(),
                    resolved_store_path: needed,
                });
            } else {
                unresolved_needed.push(needed);
            }
            continue;
        }

        let mut matched: Option<(String, usize)> = None;
        for (dir_idx, dir) in runpath_dirs.iter().enumerate() {
            if !path_under_prefix(dir, &normalized_prefix) {
                continue;
            }
            let candidate = Path::new(dir).join(&needed);
            if candidate.exists() {
                matched = Some((candidate.to_string_lossy().into_owned(), dir_idx));
                break;
            }
        }

        if let Some((resolved_store_path, failed_probes)) = matched {
            eliminated_runpath_probes = eliminated_runpath_probes.saturating_add(failed_probes);
            resolved_needed.push(ShrinkwrapEntry {
                original_needed: needed,
                resolved_store_path,
            });
        } else {
            unresolved_needed.push(needed);
        }
    }

    Ok(ShrinkwrapPlan {
        elf_path: elf_path.to_path_buf(),
        runpath_dirs,
        resolved_needed,
        unresolved_needed,
        eliminated_runpath_probes,
    })
}

/// Reads an ELF64 file from disk and computes its Shrinkwrap plan.
pub fn inspect_and_plan_shrinkwrap_file(elf_path: &Path, store_prefix: &str) -> Result<ShrinkwrapPlan, RunError> {
    let bytes = fs::read(elf_path)
        .map_err(|err| RunError::Internal(format!("failed to read ELF binary {}: {err}", elf_path.display())))?;
    plan_shrinkwrap_elf64(&bytes, elf_path, store_prefix)
}

/// Builds a `storeld` pre-resolved immutable symbol offset index for an ELF64 binary.
///
/// Parses undefined `STT_FUNC` and `STT_OBJECT` symbols from `.dynsym` of `elf_path`
/// and resolves their exact `st_value` offsets inside the resolved immutable `DT_NEEDED`
/// shared libraries on disk in `DT_NEEDED` order.
pub fn build_storeld_table_for_elf64(elf_path: &Path, store_prefix: &str) -> Result<StoreldTable, RunError> {
    let elf_bytes = fs::read(elf_path)
        .map_err(|err| RunError::Internal(format!("failed to read ELF binary {}: {err}", elf_path.display())))?;
    let plan = plan_shrinkwrap_elf64(&elf_bytes, elf_path, store_prefix)?;
    let mut pending_undefs = parse_undefined_dynsyms(&elf_bytes)?;

    let mut libraries = Vec::with_capacity(plan.resolved_needed.len());
    let mut total_symbols: usize = 0;

    for entry in &plan.resolved_needed {
        let lib_bytes = fs::read(&entry.resolved_store_path).map_err(|err| {
            RunError::Internal(format!("failed to read DT_NEEDED library {}: {err}", entry.resolved_store_path))
        })?;
        let exports = parse_defined_dynsyms(&lib_bytes)?;

        let mut matched_symbols = BTreeMap::new();
        let mut resolved_now = Vec::new();

        for sym_name in &pending_undefs {
            if let Some(&st_value) = exports.get(sym_name) {
                matched_symbols.insert(sym_name.clone(), st_value);
                resolved_now.push(sym_name.clone());
            }
        }
        for sym_name in resolved_now {
            pending_undefs.remove(&sym_name);
        }

        total_symbols = total_symbols.saturating_add(matched_symbols.len());
        libraries.push(StoreldLibraryEntry {
            store_hash: extract_store_hash(&entry.resolved_store_path, store_prefix),
            store_path: entry.resolved_store_path.clone(),
            symbols: matched_symbols,
        });
    }

    Ok(StoreldTable {
        schema: STORELD_SCHEMA_V1.to_string(),
        libraries,
        symbol_count: total_symbols,
    })
}

/// Extracts all defined global/weak exported function (`STT_FUNC`) symbol offsets from an
/// immutable ELF64 shared library image, skipping toolchain CRT boilerplate symbols.
pub fn extract_exported_func_symbols_elf64(lib_bytes: &[u8]) -> Result<BTreeMap<String, u64>, RunError> {
    parse_defined_func_dynsyms(lib_bytes)
}

/// Builds a `storeld` pre-resolved immutable function symbol offset index directly from one or
/// more immutable ELF64 shared libraries (`.so`), preserving library order so earlier libraries
/// win on symbol interposition.
pub fn build_storeld_table_for_libraries(lib_paths: &[PathBuf], store_prefix: &str) -> Result<StoreldTable, RunError> {
    let mut seen_symbols: BTreeSet<String> = BTreeSet::new();
    let mut libraries = Vec::with_capacity(lib_paths.len());
    let mut total_symbols: usize = 0;

    for lib_path in lib_paths {
        let lib_bytes = fs::read(lib_path).map_err(|err| {
            RunError::Internal(format!("failed to read storeld library {}: {err}", lib_path.display()))
        })?;
        let all_funcs = parse_defined_func_dynsyms(&lib_bytes)?;
        let mut owned_symbols = BTreeMap::new();
        for (name, st_value) in all_funcs {
            if seen_symbols.insert(name.clone()) {
                owned_symbols.insert(name, st_value);
            }
        }
        let store_path = lib_path.to_string_lossy().into_owned();
        total_symbols = total_symbols.saturating_add(owned_symbols.len());
        libraries.push(StoreldLibraryEntry {
            store_hash: extract_store_hash(&store_path, store_prefix),
            store_path,
            symbols: owned_symbols,
        });
    }

    Ok(StoreldTable {
        schema: STORELD_SCHEMA_V1.to_string(),
        libraries,
        symbol_count: total_symbols,
    })
}

/// Stamps an ELF64 binary with a `.note.mantle.provenance` `SHT_NOTE` section in
/// strictly constant O(1) memory relative to total binary size.
///
/// Never reads the full binary into memory: reads only the 64-byte ELF64 header,
/// the section header table, and `.shstrtab`, then appends the note payload, updated
/// `.shstrtab`, and updated section header table at EOF and patches `e_shoff`/`e_shnum`.
pub fn stamp_elf_provenance_constant_memory(
    elf_path: &Path,
    provenance_json: &[u8],
) -> Result<ElfStampReport, RunError> {
    stamp_elf_note_constant_memory(elf_path, PROVENANCE_NOTE_SECTION, MANTLE_PROVENANCE_NOTE_TYPE, provenance_json)
}

/// Stamps an ELF64 binary with a `.note.mantle.storeld` read-only `SHT_NOTE` section in
/// strictly constant O(1) memory relative to total binary size.
pub fn stamp_elf_storeld_note_constant_memory(
    elf_path: &Path,
    storeld_json: &[u8],
) -> Result<ElfStampReport, RunError> {
    stamp_elf_note_constant_memory(elf_path, STORELD_SECTION_NAME, MANTLE_STORELD_NOTE_TYPE, storeld_json)
}

fn stamp_elf_note_constant_memory(
    elf_path: &Path,
    section_name: &str,
    note_type: u32,
    payload: &[u8],
) -> Result<ElfStampReport, RunError> {
    if payload.len() > MAX_NOTE_BYTES {
        return Err(RunError::Internal(format!(
            "note payload for {section_name} exceeds maximum size ({} > {MAX_NOTE_BYTES})",
            payload.len()
        )));
    }

    let mut file = OpenOptions::new().read(true).write(true).open(elf_path).map_err(|err| {
        RunError::Internal(format!("failed to open ELF binary {} for stamping: {err}", elf_path.display()))
    })?;

    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    file.seek(SeekFrom::Start(0)).and_then(|_| file.read_exact(&mut ehdr)).map_err(|err| {
        RunError::Internal(format!("failed to read 64-byte ELF header of {}: {err}", elf_path.display()))
    })?;
    validate_elf64_le_header(&ehdr)?;

    let e_shoff = read_u64_le(&ehdr, 40);
    let e_shentsize = read_u16_le(&ehdr, 58);
    let e_shnum = read_u16_le(&ehdr, 60);
    let e_shstrndx = read_u16_le(&ehdr, 62);

    if usize::from(e_shentsize) != ELF64_SHDR_SIZE || e_shoff == 0 || e_shnum == 0 {
        return Err(RunError::Internal(format!("ELF binary {} has no valid section header table", elf_path.display())));
    }
    if e_shstrndx == SHN_XINDEX || e_shstrndx >= e_shnum {
        return Err(RunError::Internal(format!(
            "ELF binary {} has unsupported e_shstrndx={e_shstrndx} (e_shnum={e_shnum})",
            elf_path.display()
        )));
    }

    let shdr_table_len = usize::from(e_shnum)
        .checked_mul(ELF64_SHDR_SIZE)
        .ok_or_else(|| RunError::Internal("section header table size overflow".to_string()))?;
    let mut shdr_bytes = vec![0u8; shdr_table_len];
    file.seek(SeekFrom::Start(e_shoff)).and_then(|_| file.read_exact(&mut shdr_bytes)).map_err(|err| {
        RunError::Internal(format!("failed to read section header table of {}: {err}", elf_path.display()))
    })?;

    let shstr_base = usize::from(e_shstrndx) * ELF64_SHDR_SIZE;
    let shstr_off = read_u64_le(&shdr_bytes, shstr_base + 24);
    let shstr_size_u64 = read_u64_le(&shdr_bytes, shstr_base + 32);
    let shstr_size = usize::try_from(shstr_size_u64)
        .map_err(|_| RunError::Internal(".shstrtab size exceeds addressable range".to_string()))?;
    if shstr_size > MAX_SHSTRTAB_BYTES {
        return Err(RunError::Internal(format!(".shstrtab size {shstr_size} exceeds limit {MAX_SHSTRTAB_BYTES}")));
    }

    let mut shstrtab = vec![0u8; shstr_size];
    file.seek(SeekFrom::Start(shstr_off))
        .and_then(|_| file.read_exact(&mut shstrtab))
        .map_err(|err| RunError::Internal(format!("failed to read .shstrtab of {}: {err}", elf_path.display())))?;

    let existing_idx = find_section_index_by_name(&shdr_bytes, &shstrtab, section_name);
    let note_payload = encode_mantle_note(note_type, payload)?;

    let file_size_before = file
        .seek(SeekFrom::End(0))
        .map_err(|err| RunError::Internal(format!("failed to seek to EOF of {}: {err}", elf_path.display())))?;

    let note_offset = align_file_eof(&mut file, file_size_before, 8)?;
    file.write_all(&note_payload).map_err(|err| {
        RunError::Internal(format!("failed to write {section_name} note to {}: {err}", elf_path.display()))
    })?;
    let mut cursor = note_offset
        .checked_add(u64::try_from(note_payload.len()).unwrap_or(u64::MAX))
        .ok_or_else(|| RunError::Internal("ELF file offset overflow".to_string()))?;

    let new_shnum = if let Some(idx) = existing_idx {
        let base = idx * ELF64_SHDR_SIZE;
        write_u32_le(&mut shdr_bytes, base + 4, SHT_NOTE);
        write_u64_le(&mut shdr_bytes, base + 8, 0);
        write_u64_le(&mut shdr_bytes, base + 16, 0);
        write_u64_le(&mut shdr_bytes, base + 24, note_offset);
        write_u64_le(&mut shdr_bytes, base + 32, u64::try_from(note_payload.len()).unwrap_or(u64::MAX));
        write_u64_le(&mut shdr_bytes, base + 48, 4);
        e_shnum
    } else {
        if e_shnum >= u16::MAX - 1 {
            return Err(RunError::Internal("ELF binary already has maximum number of section headers".to_string()));
        }
        let name_offset = u32::try_from(shstrtab.len())
            .map_err(|_| RunError::Internal(".shstrtab name offset overflow".to_string()))?;
        shstrtab.extend_from_slice(section_name.as_bytes());
        shstrtab.push(0);

        let new_shstr_off = align_file_eof(&mut file, cursor, 8)?;
        file.write_all(&shstrtab).map_err(|err| {
            RunError::Internal(format!("failed to write updated .shstrtab to {}: {err}", elf_path.display()))
        })?;
        cursor = new_shstr_off
            .checked_add(u64::try_from(shstrtab.len()).unwrap_or(u64::MAX))
            .ok_or_else(|| RunError::Internal("ELF file offset overflow".to_string()))?;

        // Update .shstrtab section header to point to the extended string table.
        write_u64_le(&mut shdr_bytes, shstr_base + 24, new_shstr_off);
        write_u64_le(&mut shdr_bytes, shstr_base + 32, u64::try_from(shstrtab.len()).unwrap_or(u64::MAX));

        let mut note_shdr = [0u8; ELF64_SHDR_SIZE];
        write_u32_le(&mut note_shdr, 0, name_offset);
        write_u32_le(&mut note_shdr, 4, SHT_NOTE);
        write_u64_le(&mut note_shdr, 8, 0); // sh_flags (non-SHF_ALLOC)
        write_u64_le(&mut note_shdr, 16, 0); // sh_addr
        write_u64_le(&mut note_shdr, 24, note_offset);
        write_u64_le(&mut note_shdr, 32, u64::try_from(note_payload.len()).unwrap_or(u64::MAX));
        write_u32_le(&mut note_shdr, 40, 0); // sh_link
        write_u32_le(&mut note_shdr, 44, 0); // sh_info
        write_u64_le(&mut note_shdr, 48, 4); // sh_addralign
        write_u64_le(&mut note_shdr, 56, 0); // sh_entsize
        shdr_bytes.extend_from_slice(&note_shdr);

        e_shnum + 1
    };

    let new_shoff = align_file_eof(&mut file, cursor, 8)?;
    file.write_all(&shdr_bytes).map_err(|err| {
        RunError::Internal(format!("failed to write updated section header table to {}: {err}", elf_path.display()))
    })?;
    let file_size_after = new_shoff
        .checked_add(u64::try_from(shdr_bytes.len()).unwrap_or(u64::MAX))
        .ok_or_else(|| RunError::Internal("ELF file size overflow".to_string()))?;

    write_u64_le(&mut ehdr, 40, new_shoff);
    write_u16_le(&mut ehdr, 60, new_shnum);
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&ehdr))
        .and_then(|_| file.flush())
        .map_err(|err| RunError::Internal(format!("failed to update ELF header of {}: {err}", elf_path.display())))?;

    Ok(ElfStampReport {
        elf_path: elf_path.to_path_buf(),
        section_name: section_name.to_string(),
        payload_bytes: payload.len(),
        note_offset,
        new_shoff,
        section_count: new_shnum,
        file_size_before,
        file_size_after,
    })
}

/// Reads the `.note.mantle.provenance` payload from an ELF64 binary in constant
/// O(1) memory relative to total binary size using targeted `seek`/`read_exact`.
pub fn read_elf_provenance_constant_memory(elf_path: &Path) -> Result<Option<Vec<u8>>, RunError> {
    read_elf_note_constant_memory(elf_path, PROVENANCE_NOTE_SECTION, MANTLE_PROVENANCE_NOTE_TYPE)
}

/// Reads the `.note.mantle.storeld` payload from an ELF64 binary in constant
/// O(1) memory relative to total binary size using targeted `seek`/`read_exact`.
pub fn read_elf_storeld_note_constant_memory(elf_path: &Path) -> Result<Option<Vec<u8>>, RunError> {
    read_elf_note_constant_memory(elf_path, STORELD_SECTION_NAME, MANTLE_STORELD_NOTE_TYPE)
}

fn read_elf_note_constant_memory(
    elf_path: &Path,
    section_name: &str,
    expected_note_type: u32,
) -> Result<Option<Vec<u8>>, RunError> {
    let mut file = File::open(elf_path)
        .map_err(|err| RunError::Internal(format!("failed to open ELF binary {}: {err}", elf_path.display())))?;

    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    file.read_exact(&mut ehdr)
        .map_err(|err| RunError::Internal(format!("failed to read ELF header of {}: {err}", elf_path.display())))?;
    validate_elf64_le_header(&ehdr)?;

    let e_shoff = read_u64_le(&ehdr, 40);
    let e_shentsize = read_u16_le(&ehdr, 58);
    let e_shnum = read_u16_le(&ehdr, 60);
    let e_shstrndx = read_u16_le(&ehdr, 62);

    if e_shoff == 0 || e_shnum == 0 || usize::from(e_shentsize) != ELF64_SHDR_SIZE {
        return Ok(None);
    }
    if e_shstrndx == SHN_XINDEX || e_shstrndx >= e_shnum {
        return Ok(None);
    }

    let shdr_table_len = usize::from(e_shnum) * ELF64_SHDR_SIZE;
    let mut shdr_bytes = vec![0u8; shdr_table_len];
    file.seek(SeekFrom::Start(e_shoff)).and_then(|_| file.read_exact(&mut shdr_bytes)).map_err(|err| {
        RunError::Internal(format!("failed to read section headers of {}: {err}", elf_path.display()))
    })?;

    let shstr_base = usize::from(e_shstrndx) * ELF64_SHDR_SIZE;
    let shstr_off = read_u64_le(&shdr_bytes, shstr_base + 24);
    let shstr_size = usize::try_from(read_u64_le(&shdr_bytes, shstr_base + 32))
        .map_err(|_| RunError::Internal(".shstrtab size overflow".to_string()))?;
    if shstr_size > MAX_SHSTRTAB_BYTES {
        return Err(RunError::Internal(format!(".shstrtab size {shstr_size} exceeds limit {MAX_SHSTRTAB_BYTES}")));
    }

    let mut shstrtab = vec![0u8; shstr_size];
    file.seek(SeekFrom::Start(shstr_off))
        .and_then(|_| file.read_exact(&mut shstrtab))
        .map_err(|err| RunError::Internal(format!("failed to read .shstrtab of {}: {err}", elf_path.display())))?;

    let Some(idx) = find_section_index_by_name(&shdr_bytes, &shstrtab, section_name) else {
        return Ok(None);
    };

    let base = idx * ELF64_SHDR_SIZE;
    let sh_type = read_u32_le(&shdr_bytes, base + 4);
    if sh_type != SHT_NOTE {
        return Err(RunError::Internal(format!(
            "section {section_name} has unexpected type {sh_type} (expected SHT_NOTE)"
        )));
    }
    let note_off = read_u64_le(&shdr_bytes, base + 24);
    let note_size = usize::try_from(read_u64_le(&shdr_bytes, base + 32))
        .map_err(|_| RunError::Internal("ELF note size overflow".to_string()))?;
    if note_size > MAX_NOTE_BYTES {
        return Err(RunError::Internal(format!("ELF note size {note_size} exceeds limit {MAX_NOTE_BYTES}")));
    }

    let mut note_buf = vec![0u8; note_size];
    file.seek(SeekFrom::Start(note_off)).and_then(|_| file.read_exact(&mut note_buf)).map_err(|err| {
        RunError::Internal(format!("failed to read {section_name} note from {}: {err}", elf_path.display()))
    })?;

    decode_mantle_note(&note_buf, expected_note_type).map(Some)
}

/// Encodes Linux file capabilities into the exact 20-byte little-endian kernel
/// `struct vfs_cap_data` (`VFS_CAP_REVISION_2`) layout used by `security.capability`.
pub fn encode_vfs_cap_v2(caps: &[LinuxCapability], effective: bool) -> [u8; 20] {
    let magic_etc = VFS_CAP_REVISION_2 | if effective { VFS_CAP_FLAGS_EFFECTIVE } else { 0 };
    let mut permitted_lo: u32 = 0;
    let mut permitted_hi: u32 = 0;

    for &cap in caps {
        let bit = cap.cap_bit();
        if bit < 32 {
            permitted_lo |= 1u32 << bit;
        } else if bit < 64 {
            permitted_hi |= 1u32 << (bit - 32);
        }
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&magic_etc.to_le_bytes());
    out[4..8].copy_from_slice(&permitted_lo.to_le_bytes());
    // out[8..12] = inheritable_lo (0)
    out[12..16].copy_from_slice(&permitted_hi.to_le_bytes());
    // out[16..20] = inheritable_hi (0)
    out
}

/// Appends a regular file into an OCI/tar stream with a hermetic PAX extended header
/// carrying `SCHILY.xattr.security.capability` (zero `sudo setcap` required).
pub fn append_file_with_linux_caps_to_tar<W: Write>(
    builder: &mut tar::Builder<W>,
    tar_path: &str,
    data: &[u8],
    mode: u32,
    caps: &[LinuxCapability],
) -> Result<(), RunError> {
    if !caps.is_empty() {
        let cap_xattr = encode_vfs_cap_v2(caps, true);
        builder.append_pax_extensions([(PAX_XATTR_SECURITY_CAPABILITY, &cap_xattr[..])]).map_err(|err| {
            RunError::Internal(format!("failed to append PAX security.capability header for {tar_path}: {err}"))
        })?;
    }

    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(mode);
    header.set_size(u64::try_from(data.len()).unwrap_or(u64::MAX));
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();

    builder
        .append_data(&mut header, tar_path, data)
        .map_err(|err| RunError::Internal(format!("failed to append tar file entry {tar_path}: {err}")))
}

// ---------------------------------------------------------------------------
// Internal ELF64 helpers
// ---------------------------------------------------------------------------

struct DynamicStrings {
    needed: Vec<String>,
    runpath: Option<String>,
    rpath: Option<String>,
}

#[derive(Clone, Copy)]
struct Elf64Section {
    sh_type: u32,
    sh_offset: usize,
    sh_size: usize,
    sh_link: usize,
    sh_entsize: usize,
}

fn validate_elf64_le_header(bytes: &[u8]) -> Result<(), RunError> {
    if bytes.len() < ELF64_EHDR_SIZE {
        return Err(RunError::Internal("ELF image truncated before 64-byte header".to_string()));
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err(RunError::Internal("not an ELF binary (invalid magic)".to_string()));
    }
    if bytes[4] != ELFCLASS64 {
        return Err(RunError::Internal(format!("unsupported ELF class {} (expected ELFCLASS64)", bytes[4])));
    }
    if bytes[5] != ELFDATA2LSB {
        return Err(RunError::Internal(format!("unsupported ELF endianness {} (expected little-endian)", bytes[5])));
    }
    Ok(())
}

fn parse_sections(bytes: &[u8]) -> Result<Vec<Elf64Section>, RunError> {
    let shoff = usize::try_from(read_u64_le(bytes, 40)).unwrap_or(usize::MAX);
    let shentsize = usize::from(read_u16_le(bytes, 58));
    let shnum = usize::from(read_u16_le(bytes, 60));

    if shoff == 0 || shnum == 0 {
        return Ok(Vec::new());
    }
    if shentsize != ELF64_SHDR_SIZE || shnum > MAX_SECTIONS {
        return Err(RunError::Internal("invalid ELF64 section header table".to_string()));
    }
    let table_end = shoff
        .checked_add(shnum.saturating_mul(ELF64_SHDR_SIZE))
        .ok_or_else(|| RunError::Internal("section header table overflow".to_string()))?;
    if table_end > bytes.len() {
        return Err(RunError::Internal("section header table truncated".to_string()));
    }

    let mut sections = Vec::with_capacity(shnum);
    for idx in 0..shnum {
        let base = shoff + idx * ELF64_SHDR_SIZE;
        let sh_type = read_u32_le(bytes, base + 4);
        let sh_offset = usize::try_from(read_u64_le(bytes, base + 24)).unwrap_or(usize::MAX);
        let sh_size = usize::try_from(read_u64_le(bytes, base + 32)).unwrap_or(usize::MAX);
        let sh_link = usize::try_from(read_u32_le(bytes, base + 40)).unwrap_or(usize::MAX);
        let sh_entsize = usize::try_from(read_u64_le(bytes, base + 56)).unwrap_or(usize::MAX);

        if sh_type != SHT_NOBITS {
            let end = sh_offset
                .checked_add(sh_size)
                .ok_or_else(|| RunError::Internal("ELF section span overflow".to_string()))?;
            if end > bytes.len() {
                return Err(RunError::Internal("ELF section truncated".to_string()));
            }
        }
        sections.push(Elf64Section {
            sh_type,
            sh_offset,
            sh_size,
            sh_link,
            sh_entsize,
        });
    }
    Ok(sections)
}

fn parse_dynamic_strings(bytes: &[u8]) -> Result<DynamicStrings, RunError> {
    let sections = parse_sections(bytes)?;
    if let Some(dyn_sec) = sections.iter().find(|s| s.sh_type == SHT_DYNAMIC) {
        let strtab_sec = sections
            .get(dyn_sec.sh_link)
            .ok_or_else(|| RunError::Internal("SHT_DYNAMIC sh_link out of range".to_string()))?;
        if strtab_sec.sh_type != SHT_STRTAB {
            return Err(RunError::Internal("SHT_DYNAMIC sh_link does not reference SHT_STRTAB".to_string()));
        }
        let dyn_slice = &bytes[dyn_sec.sh_offset..dyn_sec.sh_offset + dyn_sec.sh_size];
        let strtab_slice = &bytes[strtab_sec.sh_offset..strtab_sec.sh_offset + strtab_sec.sh_size];
        return decode_dynamic_entries(dyn_slice, strtab_slice);
    }

    // Fallback to PT_DYNAMIC + PT_LOAD vaddr-to-offset mapping for section-stripped binaries.
    parse_dynamic_via_program_headers(bytes)
}

fn parse_dynamic_via_program_headers(bytes: &[u8]) -> Result<DynamicStrings, RunError> {
    let phoff = usize::try_from(read_u64_le(bytes, 32)).unwrap_or(usize::MAX);
    let phentsize = usize::from(read_u16_le(bytes, 54));
    let phnum = usize::from(read_u16_le(bytes, 56));
    if phoff == 0 || phnum == 0 || phentsize != ELF64_PHDR_SIZE || phnum > MAX_PROGRAMS {
        return Ok(DynamicStrings {
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        });
    }
    let ph_end = phoff
        .checked_add(phnum.saturating_mul(ELF64_PHDR_SIZE))
        .ok_or_else(|| RunError::Internal("program header table overflow".to_string()))?;
    if ph_end > bytes.len() {
        return Err(RunError::Internal("program header table truncated".to_string()));
    }

    let mut loads: Vec<(u64, u64, u64)> = Vec::new();
    let mut dyn_span: Option<(usize, usize)> = None;

    for idx in 0..phnum {
        let base = phoff + idx * ELF64_PHDR_SIZE;
        let p_type = read_u32_le(bytes, base);
        let p_offset = read_u64_le(bytes, base + 8);
        let p_vaddr = read_u64_le(bytes, base + 16);
        let p_filesz = read_u64_le(bytes, base + 32);
        if p_type == PT_LOAD {
            loads.push((p_vaddr, p_offset, p_filesz));
        } else if p_type == PT_DYNAMIC {
            let off = usize::try_from(p_offset).unwrap_or(usize::MAX);
            let sz = usize::try_from(p_filesz).unwrap_or(usize::MAX);
            if off.checked_add(sz).is_some_and(|e| e <= bytes.len()) {
                dyn_span = Some((off, sz));
            }
        }
    }

    let Some((dyn_off, dyn_sz)) = dyn_span else {
        return Ok(DynamicStrings {
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        });
    };

    let dyn_slice = &bytes[dyn_off..dyn_off + dyn_sz];
    let mut strtab_vaddr: Option<u64> = None;
    let mut strtab_sz: Option<usize> = None;
    for chunk in dyn_slice.chunks_exact(ELF64_DYN_SIZE).take(MAX_DYNAMIC_ENTRIES) {
        let tag = read_u64_le(chunk, 0);
        let val = read_u64_le(chunk, 8);
        if tag == DT_NULL {
            break;
        }
        if tag == DT_STRTAB {
            strtab_vaddr = Some(val);
        } else if tag == DT_STRSZ {
            strtab_sz = usize::try_from(val).ok();
        }
    }

    let (Some(vaddr), Some(sz)) = (strtab_vaddr, strtab_sz) else {
        return Ok(DynamicStrings {
            needed: Vec::new(),
            runpath: None,
            rpath: None,
        });
    };

    let strtab_off = loads
        .iter()
        .find_map(|&(seg_vaddr, seg_off, seg_filesz)| {
            if vaddr >= seg_vaddr && vaddr < seg_vaddr.saturating_add(seg_filesz) {
                let delta = vaddr - seg_vaddr;
                usize::try_from(seg_off.saturating_add(delta)).ok()
            } else {
                None
            }
        })
        .ok_or_else(|| RunError::Internal("unable to map DT_STRTAB virtual address".to_string()))?;

    let strtab_end = strtab_off
        .checked_add(sz)
        .ok_or_else(|| RunError::Internal("DT_STRTAB span overflow".to_string()))?;
    if strtab_end > bytes.len() {
        return Err(RunError::Internal("DT_STRTAB truncated".to_string()));
    }

    decode_dynamic_entries(dyn_slice, &bytes[strtab_off..strtab_end])
}

fn decode_dynamic_entries(dyn_slice: &[u8], strtab: &[u8]) -> Result<DynamicStrings, RunError> {
    let mut needed = Vec::new();
    let mut runpath = None;
    let mut rpath = None;

    for chunk in dyn_slice.chunks_exact(ELF64_DYN_SIZE).take(MAX_DYNAMIC_ENTRIES) {
        let tag = read_u64_le(chunk, 0);
        let val = read_u64_le(chunk, 8);
        if tag == DT_NULL {
            break;
        }
        match tag {
            DT_NEEDED => {
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal("DT_NEEDED string offset overflow".to_string()))?;
                needed.push(read_c_string(strtab, off)?);
            }
            DT_RUNPATH => {
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal("DT_RUNPATH string offset overflow".to_string()))?;
                runpath = Some(read_c_string(strtab, off)?);
            }
            DT_RPATH => {
                let off = usize::try_from(val)
                    .map_err(|_| RunError::Internal("DT_RPATH string offset overflow".to_string()))?;
                rpath = Some(read_c_string(strtab, off)?);
            }
            _ => {}
        }
    }

    Ok(DynamicStrings { needed, runpath, rpath })
}

fn parse_undefined_dynsyms(bytes: &[u8]) -> Result<BTreeSet<String>, RunError> {
    let sections = parse_sections(bytes)?;
    let Some(dynsym) = sections.iter().find(|s| s.sh_type == SHT_DYNSYM) else {
        return Ok(BTreeSet::new());
    };
    let strtab_sec = sections
        .get(dynsym.sh_link)
        .ok_or_else(|| RunError::Internal("SHT_DYNSYM sh_link out of range".to_string()))?;
    let entsize = if dynsym.sh_entsize == 0 {
        ELF64_SYM_SIZE
    } else {
        dynsym.sh_entsize
    };
    if entsize < ELF64_SYM_SIZE {
        return Err(RunError::Internal("invalid SHT_DYNSYM entsize".to_string()));
    }

    let sym_slice = &bytes[dynsym.sh_offset..dynsym.sh_offset + dynsym.sh_size];
    let strtab = &bytes[strtab_sec.sh_offset..strtab_sec.sh_offset + strtab_sec.sh_size];
    let mut undefs = BTreeSet::new();

    for sym in sym_slice.chunks_exact(entsize).take(MAX_SYMBOLS) {
        let st_name = usize::try_from(read_u32_le(sym, 0)).unwrap_or(usize::MAX);
        let st_info = sym[4];
        let st_type = st_info & 0x0f;
        let st_shndx = read_u16_le(sym, 6);

        if st_shndx == SHN_UNDEF && (st_type == STT_FUNC || st_type == STT_OBJECT) && st_name != 0 {
            let name = read_c_string(strtab, st_name)?;
            if !name.is_empty() {
                undefs.insert(name);
            }
        }
    }
    Ok(undefs)
}

fn parse_defined_dynsyms(bytes: &[u8]) -> Result<BTreeMap<String, u64>, RunError> {
    validate_elf64_le_header(bytes)?;
    let sections = parse_sections(bytes)?;
    let Some(dynsym) = sections.iter().find(|s| s.sh_type == SHT_DYNSYM) else {
        return Ok(BTreeMap::new());
    };
    let strtab_sec = sections
        .get(dynsym.sh_link)
        .ok_or_else(|| RunError::Internal("library SHT_DYNSYM sh_link out of range".to_string()))?;
    let entsize = if dynsym.sh_entsize == 0 {
        ELF64_SYM_SIZE
    } else {
        dynsym.sh_entsize
    };
    if entsize < ELF64_SYM_SIZE {
        return Err(RunError::Internal("invalid library SHT_DYNSYM entsize".to_string()));
    }

    let sym_slice = &bytes[dynsym.sh_offset..dynsym.sh_offset + dynsym.sh_size];
    let strtab = &bytes[strtab_sec.sh_offset..strtab_sec.sh_offset + strtab_sec.sh_size];
    let mut exports: BTreeMap<String, (u8, u64)> = BTreeMap::new();

    for sym in sym_slice.chunks_exact(entsize).take(MAX_SYMBOLS) {
        let st_name = usize::try_from(read_u32_le(sym, 0)).unwrap_or(usize::MAX);
        let st_info = sym[4];
        let st_bind = st_info >> 4;
        let st_shndx = read_u16_le(sym, 6);
        let st_value = read_u64_le(sym, 8);

        if st_shndx != SHN_UNDEF && (st_bind == STB_GLOBAL || st_bind == STB_WEAK) && st_name != 0 {
            let name = read_c_string(strtab, st_name)?;
            if !name.is_empty() {
                match exports.get(&name) {
                    Some(&(existing_bind, _)) if existing_bind == STB_GLOBAL => {}
                    _ => {
                        exports.insert(name, (st_bind, st_value));
                    }
                }
            }
        }
    }

    Ok(exports.into_iter().map(|(k, (_, v))| (k, v)).collect())
}

fn is_crt_reserved_symbol(name: &str) -> bool {
    matches!(
        name,
        "_init"
            | "_fini"
            | "_start"
            | "__libc_start_main"
            | "__cxa_finalize"
            | "__gmon_start__"
            | "_ITM_registerTMCloneTable"
            | "_ITM_deregisterTMCloneTable"
            | "register_tm_clones"
            | "deregister_tm_clones"
            | "__do_global_dtors_aux"
            | "frame_dummy"
    )
}

fn is_valid_c_symbol_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_defined_func_dynsyms(bytes: &[u8]) -> Result<BTreeMap<String, u64>, RunError> {
    validate_elf64_le_header(bytes)?;
    let sections = parse_sections(bytes)?;
    let Some(dynsym) = sections.iter().find(|s| s.sh_type == SHT_DYNSYM) else {
        return Ok(BTreeMap::new());
    };
    let strtab_sec = sections
        .get(dynsym.sh_link)
        .ok_or_else(|| RunError::Internal("library SHT_DYNSYM sh_link out of range".to_string()))?;
    let entsize = if dynsym.sh_entsize == 0 {
        ELF64_SYM_SIZE
    } else {
        dynsym.sh_entsize
    };
    if entsize < ELF64_SYM_SIZE {
        return Err(RunError::Internal("invalid library SHT_DYNSYM entsize".to_string()));
    }

    let sym_slice = &bytes[dynsym.sh_offset..dynsym.sh_offset + dynsym.sh_size];
    let strtab = &bytes[strtab_sec.sh_offset..strtab_sec.sh_offset + strtab_sec.sh_size];
    let mut exports: BTreeMap<String, (u8, u64)> = BTreeMap::new();

    for sym in sym_slice.chunks_exact(entsize).take(MAX_SYMBOLS) {
        let st_name = usize::try_from(read_u32_le(sym, 0)).unwrap_or(usize::MAX);
        let st_info = sym[4];
        let st_bind = st_info >> 4;
        let st_type = st_info & 0x0f;
        let st_shndx = read_u16_le(sym, 6);
        let st_value = read_u64_le(sym, 8);

        if st_shndx != SHN_UNDEF
            && st_type == STT_FUNC
            && st_value != 0
            && (st_bind == STB_GLOBAL || st_bind == STB_WEAK)
            && st_name != 0
        {
            let name = read_c_string(strtab, st_name)?;
            if is_valid_c_symbol_name(&name) && !is_crt_reserved_symbol(&name) {
                match exports.get(&name) {
                    Some(&(existing_bind, _)) if existing_bind == STB_GLOBAL => {}
                    _ => {
                        exports.insert(name, (st_bind, st_value));
                    }
                }
            }
        }
    }

    Ok(exports.into_iter().map(|(k, (_, v))| (k, v)).collect())
}

fn find_section_index_by_name(shdr_bytes: &[u8], shstrtab: &[u8], target_name: &str) -> Option<usize> {
    let shnum = shdr_bytes.len() / ELF64_SHDR_SIZE;
    for idx in 0..shnum {
        let base = idx * ELF64_SHDR_SIZE;
        let name_off = usize::try_from(read_u32_le(shdr_bytes, base)).ok()?;
        if let Ok(name) = read_c_string(shstrtab, name_off)
            && name == target_name
        {
            return Some(idx);
        }
    }
    None
}

fn encode_mantle_note(note_type: u32, payload: &[u8]) -> Result<Vec<u8>, RunError> {
    let namesz = u32::try_from(MANTLE_NOTE_OWNER.len())
        .map_err(|_| RunError::Internal("note owner name length overflow".to_string()))?;
    let descsz =
        u32::try_from(payload.len()).map_err(|_| RunError::Internal("note payload length overflow".to_string()))?;

    let padded_name_len = align_up_usize(MANTLE_NOTE_OWNER.len(), 4);
    let padded_desc_len = align_up_usize(payload.len(), 4);

    let mut out = Vec::with_capacity(12 + padded_name_len + padded_desc_len);
    out.extend_from_slice(&namesz.to_le_bytes());
    out.extend_from_slice(&descsz.to_le_bytes());
    out.extend_from_slice(&note_type.to_le_bytes());
    out.extend_from_slice(MANTLE_NOTE_OWNER);
    out.resize(12 + padded_name_len, 0);
    out.extend_from_slice(payload);
    out.resize(12 + padded_name_len + padded_desc_len, 0);
    Ok(out)
}

fn decode_mantle_note(note_bytes: &[u8], expected_note_type: u32) -> Result<Vec<u8>, RunError> {
    if note_bytes.len() < 12 {
        return Err(RunError::Internal("ELF note header truncated".to_string()));
    }
    let namesz = usize::try_from(read_u32_le(note_bytes, 0)).unwrap_or(usize::MAX);
    let descsz = usize::try_from(read_u32_le(note_bytes, 4)).unwrap_or(usize::MAX);
    let note_type = read_u32_le(note_bytes, 8);

    if note_type != expected_note_type {
        return Err(RunError::Internal(format!(
            "unexpected ELF note type {note_type:#x} (expected {expected_note_type:#x})"
        )));
    }
    let padded_name = align_up_usize(namesz, 4);
    let name_end = 12usize
        .checked_add(namesz)
        .ok_or_else(|| RunError::Internal("ELF note name span overflow".to_string()))?;
    let desc_start = 12usize
        .checked_add(padded_name)
        .ok_or_else(|| RunError::Internal("ELF note descriptor offset overflow".to_string()))?;
    let desc_end = desc_start
        .checked_add(descsz)
        .ok_or_else(|| RunError::Internal("ELF note descriptor span overflow".to_string()))?;

    if name_end > note_bytes.len() || desc_end > note_bytes.len() {
        return Err(RunError::Internal("ELF provenance note payload truncated".to_string()));
    }
    if &note_bytes[12..name_end] != MANTLE_NOTE_OWNER {
        return Err(RunError::Internal("unexpected ELF provenance note owner".to_string()));
    }

    Ok(note_bytes[desc_start..desc_end].to_vec())
}

fn align_file_eof(file: &mut File, current_pos: u64, align: u64) -> Result<u64, RunError> {
    let rem = current_pos % align;
    if rem == 0 {
        return Ok(current_pos);
    }
    let pad = usize::try_from(align - rem).unwrap_or(0);
    let zeros = [0u8; 8];
    file.write_all(&zeros[..pad])
        .map_err(|err| RunError::Internal(format!("failed to write ELF alignment padding: {err}")))?;
    current_pos
        .checked_add(u64::try_from(pad).unwrap_or(0))
        .ok_or_else(|| RunError::Internal("ELF aligned offset overflow".to_string()))
}

const fn align_up_usize(val: usize, align: usize) -> usize {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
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

fn normalize_store_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("{trimmed}/")
    }
}

fn path_under_prefix(path: &str, normalized_prefix: &str) -> bool {
    path.starts_with(normalized_prefix) || path == normalized_prefix.trim_end_matches('/')
}

fn expand_origin(entry: &str, origin_dir: &str) -> String {
    if origin_dir.is_empty() {
        return entry.to_string();
    }
    entry.replace("${ORIGIN}", origin_dir).replace("$ORIGIN", origin_dir)
}

fn extract_store_hash(store_path: &str, store_prefix: &str) -> String {
    let normalized = normalize_store_prefix(store_prefix);
    if let Some(rest) = store_path.strip_prefix(&normalized)
        && let Some(component) = rest.split('/').next()
        && let Some((hash, _)) = component.split_once('-')
        && !hash.is_empty()
    {
        return hash.to_string();
    }
    blake3::hash(store_path.as_bytes()).to_hex().to_string()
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
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::*;

    fn find_real_nix_elf_binary() -> PathBuf {
        // Prefer `jq` in `/nix/store` (fast, tiny, multi-RUNPATH ELF64 binary).
        if let Ok(output) = Command::new("which").arg("jq").output()
            && output.status.success()
        {
            let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Ok(canon) = fs::canonicalize(raw)
                && canon.to_string_lossy().starts_with("/nix/store/")
            {
                return canon;
            }
        }
        let onix = PathBuf::from("/home/brittonr/.local/bin/onix");
        if onix.exists() {
            return onix;
        }
        std::env::current_exe().expect("current test executable")
    }

    #[test]
    fn shrinkwrap_and_storeld_resolve_real_elf64_binary() {
        let elf_path = find_real_nix_elf_binary();
        let plan =
            inspect_and_plan_shrinkwrap_file(&elf_path, "/nix/store").expect("plan shrinkwrap on real ELF64 binary");

        assert_eq!(plan.elf_path, elf_path);
        assert!(!plan.runpath_dirs.is_empty(), "expected RUNPATH dirs in {}", elf_path.display());
        assert!(!plan.resolved_needed.is_empty(), "expected resolved DT_NEEDED entries in {}", elf_path.display());
        for entry in &plan.resolved_needed {
            assert!(
                entry.resolved_store_path.starts_with("/nix/store/"),
                "resolved path {} should be in /nix/store",
                entry.resolved_store_path
            );
            assert!(
                Path::new(&entry.resolved_store_path).exists(),
                "resolved library {} must exist on disk",
                entry.resolved_store_path
            );
        }

        let table =
            build_storeld_table_for_elf64(&elf_path, "/nix/store").expect("build storeld table on real ELF64 binary");
        assert_eq!(table.schema, STORELD_SCHEMA_V1);
        assert_eq!(table.libraries.len(), plan.resolved_needed.len());
        assert!(table.symbol_count > 0, "expected non-zero pre-resolved symbol offsets for {}", elf_path.display());
        assert!(
            table.libraries.iter().any(|lib| !lib.symbols.is_empty() && !lib.store_hash.is_empty()),
            "expected at least one library with resolved symbol offsets and store hash"
        );
    }

    #[test]
    fn constant_memory_elf_provenance_stamp_roundtrips_and_binary_still_executes() {
        let src_elf = find_real_nix_elf_binary();
        let temp = tempfile::tempdir().expect("tempdir");
        let dst_elf = temp.path().join("stamped-elf");
        fs::copy(&src_elf, &dst_elf).expect("copy ELF binary");
        let mut perms = fs::metadata(&dst_elf).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst_elf, perms).expect("chmod +x");

        // Unstamped copy has no provenance note yet.
        assert_eq!(read_elf_provenance_constant_memory(&dst_elf).expect("read unstamped"), None);

        let payload =
            br#"{"schema":"mantle.provenance.v1","drv_hash":"blake3:deadbeef","sandbox_profile":"blake3:cafebabe"}"#;
        let report = stamp_elf_provenance_constant_memory(&dst_elf, payload).expect("stamp provenance");
        assert_eq!(report.section_name, PROVENANCE_NOTE_SECTION);
        assert_eq!(report.payload_bytes, payload.len());
        assert!(report.file_size_after > report.file_size_before);

        let read_back = read_elf_provenance_constant_memory(&dst_elf)
            .expect("read stamped")
            .expect("provenance payload present");
        assert_eq!(read_back, payload);

        // Re-stamping updates in place without duplicating the section header.
        let payload_v2 = br#"{"schema":"mantle.provenance.v1","rev":2}"#;
        let report_v2 = stamp_elf_provenance_constant_memory(&dst_elf, payload_v2).expect("restamp provenance");
        assert_eq!(report_v2.section_count, report.section_count);
        let read_back_v2 = read_elf_provenance_constant_memory(&dst_elf)
            .expect("read restamped")
            .expect("restamped payload present");
        assert_eq!(read_back_v2, payload_v2);

        // Verify the stamped ELF64 binary STILL executes cleanly on Linux!
        let output = Command::new(&dst_elf).arg("--version").output().expect("execute stamped ELF binary");
        assert!(
            output.status.success(),
            "stamped binary failed to execute: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn encode_vfs_cap_v2_matches_linux_kernel_cap_net_bind_service_layout() {
        let raw = encode_vfs_cap_v2(&[LinuxCapability::CapNetBindService], true);
        assert_eq!(raw.len(), 20);
        // VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE = 0x0200_0001
        assert_eq!(&raw[0..4], &0x0200_0001u32.to_le_bytes());
        // CAP_NET_BIND_SERVICE = bit 10 => 1 << 10 = 0x0000_0400
        assert_eq!(&raw[4..8], &(1u32 << 10).to_le_bytes());
        assert_eq!(&raw[8..12], &0u32.to_le_bytes());
        assert_eq!(&raw[12..16], &0u32.to_le_bytes());
        assert_eq!(&raw[16..20], &0u32.to_le_bytes());

        // Non-effective high capability (bit 35 -> permitted_hi bit 3)
        let hi = encode_vfs_cap_v2(&[LinuxCapability::Custom(35)], false);
        assert_eq!(&hi[0..4], &0x0200_0000u32.to_le_bytes());
        assert_eq!(&hi[4..8], &0u32.to_le_bytes());
        assert_eq!(&hi[12..16], &(1u32 << 3).to_le_bytes());
    }

    #[test]
    fn oci_tar_emitter_writes_hermetic_security_capability_pax_xattr() {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            append_file_with_linux_caps_to_tar(&mut builder, "bin/mantle-httpd", b"#!/bin/sh\necho ok\n", 0o755, &[
                LinuxCapability::CapNetBindService,
            ])
            .expect("append file with linux caps");
            builder.finish().expect("finish tar");
        }

        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut found = false;
        for entry_res in archive.entries().expect("tar entries") {
            let mut entry = entry_res.expect("tar entry");
            if entry.path().expect("entry path") == Path::new("bin/mantle-httpd") {
                found = true;
                let mut xattr_bytes: Option<Vec<u8>> = None;
                if let Some(exts) = entry.pax_extensions().expect("pax extensions") {
                    for ext in exts {
                        let ext = ext.expect("pax extension");
                        if ext.key().expect("pax key") == PAX_XATTR_SECURITY_CAPABILITY {
                            xattr_bytes = Some(ext.value_bytes().to_vec());
                        }
                    }
                }
                let expected = encode_vfs_cap_v2(&[LinuxCapability::CapNetBindService], true);
                assert_eq!(
                    xattr_bytes.as_deref(),
                    Some(&expected[..]),
                    "expected exact 20-byte VFS_CAP_REVISION_2 CAP_NET_BIND_SERVICE PAX xattr"
                );
            }
        }
        assert!(found, "expected bin/mantle-httpd entry in OCI tar archive");
    }
}
