#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` RUNPATH/RPATH- and build-ID-invariant semantic
//! canonical identity hasher for ELF64 little-endian dynamic objects (such as
//! Rust proc-macro shared libraries `libserde_derive-*.so`).
//!
//! Linkers embed store- or workspace-specific `DT_RUNPATH` / `DT_RPATH` paths
//! inside `.dynstr` and non-deterministic `NT_GNU_BUILD_ID` descriptors inside
//! `SHT_NOTE` sections. Changing the length of `DT_RUNPATH` changes `.dynstr`
//! `sh_size`, shifts subsequent `.dynstr` string offsets (`DT_SONAME`,
//! `.dynsym` `st_name`, `.gnu.version_r` `vn_file`/`vna_name`), shifts
//! `e_shoff`, and can interact with linker `SHF_STRINGS` suffix tail-merging.
//!
//! Rather than masking raw byte spans in place, this module hashes the
//! **semantic** ELF64-LE structure:
//! - Semantic ELF header fields (`e_type`, `e_machine`, `e_version`, `e_flags`, and non-zero
//!   `e_entry`, excluding layout offsets such as `e_shoff`),
//! - Canonical dynamic table entries from `PT_DYNAMIC` (or `SHT_DYNAMIC`), resolving every
//!   `DT_NEEDED`, `DT_SONAME`, `DT_AUXILIARY`, and `DT_FILTER` NUL-terminated string independently
//!   from `.dynstr` while omitting `DT_RUNPATH` / `DT_RPATH` according to [`ElfDylibIdPolicy`],
//! - Semantic `.dynsym` / `.symtab` symbol records with resolved string names instead of raw
//!   `st_name` offsets,
//! - Semantic `.gnu.version_r` / `.gnu.version_d` entries with resolved string names,
//! - Canonical sorted code/data/relocation/init/version/note sections with 4-byte and 8-byte
//!   `SHT_NOTE` `NT_GNU_BUILD_ID` stripping and optional `.comment` stripping.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. Any truncated, malformed, or non-ELF input falls back cleanly
//! to [`ElfDylibIdentityKind::RawFallback`] without ever panicking.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

/// Standard 4-byte ELF magic (`\x7fELF`).
pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// Fixed byte width of an ELF64 file header (`Elf64_Ehdr`).
pub const ELF64_EHDR_BYTES: usize = 64;

/// Fixed byte width of an ELF64 program header (`Elf64_Phdr`).
pub const ELF64_PHDR_BYTES: usize = 56;

/// Fixed byte width of an ELF64 section header (`Elf64_Shdr`).
pub const ELF64_SHDR_BYTES: usize = 64;

/// Fixed byte width of an ELF64 dynamic table entry (`Elf64_Dyn`).
pub const ELF64_DYN_BYTES: usize = 16;

/// Fixed byte width of an ELF64 symbol table entry (`Elf64_Sym`).
pub const ELF64_SYM_BYTES: usize = 24;

/// Fixed byte width of an ELF note header (`Elf64_Nhdr`).
pub const ELF_NHDR_BYTES: usize = 12;

/// Maximum section headers accepted during ELF64-LE inspection (including
/// extended section counts stored in `shdr[0].sh_size`).
pub const MAX_ELF_SECTIONS: usize = 65_536;

/// Maximum program headers accepted during ELF64-LE inspection.
pub const MAX_ELF_PHDRS: usize = 1_024;

/// Maximum `Elf64_Dyn` entries inspected per dynamic table.
pub const MAX_DYNAMIC_ENTRIES: usize = 16_384;

/// Maximum `Elf64_Sym` entries inspected per symbol table section.
pub const MAX_ELF_SYMS_PER_SECTION: usize = 1_048_576;

/// Maximum note records inspected per `SHT_NOTE` section.
pub const MAX_ELF_NOTES_PER_SECTION: usize = 64;

/// Maximum version definition/requirement records inspected per version section.
pub const MAX_ELF_VERSION_RECORDS: usize = 16_384;

/// Maximum relocation entries inspected per `SHT_RELA` / `SHT_REL` section.
pub const MAX_ELF_RELOCS_PER_SECTION: usize = 1_048_576;

const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_VERSION_CURRENT: u8 = 1;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const R_X86_64_RELATIVE: u32 = 8;
const R_AARCH64_RELATIVE: u32 = 1027;
const ELF64_RELA_BYTES: usize = 24;
const ELF64_REL_BYTES: usize = 16;

const SHF_ALLOC: u64 = 0x2;
const SHN_UNDEF: u16 = 0;
const SHN_LORESERVE: u16 = 0xff00;
const SHN_ABS: u16 = 0xfff1;
const SHN_COMMON: u16 = 0xfff2;
const SHN_XINDEX: u16 = 0xffff;
const PN_XNUM: usize = 0xffff;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const SHT_NULL: u32 = 0;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_RELA: u32 = 4;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;
const SHT_REL: u32 = 9;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERDEF: u32 = 0x6fff_fffc;
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;

const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_PLTGOT: i64 = 3;
const DT_HASH: i64 = 4;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_RELA: i64 = 7;
const DT_STRSZ: i64 = 10;
const DT_INIT: i64 = 12;
const DT_FINI: i64 = 13;
const DT_SONAME: i64 = 14;
const DT_RPATH: i64 = 15;
const DT_REL: i64 = 17;
const DT_DEBUG: i64 = 21;
const DT_JMPREL: i64 = 23;
const DT_INIT_ARRAY: i64 = 25;
const DT_FINI_ARRAY: i64 = 26;
const DT_RUNPATH: i64 = 29;
const DT_PREINIT_ARRAY: i64 = 32;
const DT_SYMTAB_SHNDX: i64 = 34;
const DT_RELR: i64 = 36;
const DT_GNU_HASH: i64 = 0x6fff_fef5;
const DT_VERSYM: i64 = 0x6fff_fff0;
const DT_VERDEF: i64 = 0x6fff_fffc;
const DT_VERNEED: i64 = 0x6fff_fffe;
const DT_AUXILIARY: i64 = 0x7fff_fffd;
const DT_FILTER: i64 = 0x7fff_ffff;

const NT_GNU_BUILD_ID: u32 = 3;
const GNU_NOTE_NAME: &[u8] = b"GNU\0";
const COMMENT_SECTION_NAME: &[u8] = b".comment";
const DYNSTR_SECTION_NAME: &[u8] = b".dynstr";
const STRTAB_SECTION_NAME: &[u8] = b".strtab";
const SHSTRTAB_SECTION_NAME: &[u8] = b".shstrtab";
const RELRO_PADDING_SECTION_NAME: &[u8] = b".relro_padding";
const GOT_PLT_SECTION_NAME: &[u8] = b".got.plt";
const DEBUG_SECTION_PREFIX: &[u8] = b".debug_";

const ELF_DYLIB_CANONICAL_DOMAIN: &[u8] = b"mantle.procmacro.elf64-le.semantic.v3\0";
const TAG_EHDR: u8 = 0x10;
const TAG_DYNAMIC_SECTION: u8 = 0x20;
const TAG_DYNAMIC_STR: u8 = 0x21;
const TAG_DYNAMIC_VAL: u8 = 0x22;
const TAG_DYNAMIC_SEC_REL: u8 = 0x23;
const TAG_SYMTAB_SECTION: u8 = 0x30;
const TAG_SYMBOL: u8 = 0x31;
const TAG_RAW_SECTION: u8 = 0x40;
const TAG_NOTE_SECTION: u8 = 0x41;
const TAG_NOTE_RECORD: u8 = 0x42;
const TAG_VERNEED_SECTION: u8 = 0x43;
const TAG_VERDEF_SECTION: u8 = 0x44;
const TAG_RELOC_SECTION: u8 = 0x45;
const TAG_GOT_PLT_SECTION: u8 = 0x46;

/// Policy controlling which non-semantic metadata spans are stripped while
/// computing a canonical ELF64-LE dynamic-object identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfDylibIdPolicy {
    /// Strip `DT_RUNPATH` entries from canonical hashing.
    pub strip_runpath: bool,
    /// Strip `DT_RPATH` entries from canonical hashing.
    pub strip_rpath: bool,
    /// Strip `NT_GNU_BUILD_ID` descriptor records in `SHT_NOTE` sections.
    pub strip_gnu_build_id: bool,
    /// Strip `.comment` section payload when present.
    pub strip_comment: bool,
}

impl Default for ElfDylibIdPolicy {
    fn default() -> Self {
        Self {
            strip_runpath: true,
            strip_rpath: true,
            strip_gnu_build_id: true,
            strip_comment: false,
        }
    }
}

/// Classification of the identity computed by [`compute_elf_dylib_id`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElfDylibIdentityKind {
    /// Valid ELF64 little-endian object hashed semantically with configured
    /// non-semantic metadata omitted.
    Elf64LeCanonical,
    /// Non-ELF, truncated, or structurally invalid input; holds the verbatim
    /// BLAKE3 hex digest of the raw input bytes.
    RawFallback(String),
}

/// Canonical identity and masking telemetry for an ELF64-LE dynamic object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfDylibIdentity {
    pub kind: ElfDylibIdentityKind,
    pub digest_hex: String,
    pub masked_runpath_bytes: usize,
    pub masked_rpath_bytes: usize,
    pub masked_build_id_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct ProgramHeader {
    p_type: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
}

#[derive(Debug, Clone, Copy)]
struct SectionHeader {
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_size: u64,
    file_start: usize,
    file_end: usize,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
}

#[derive(Debug, Clone, Copy)]
enum CanonicalDynEntry<'a> {
    String(i64, &'a [u8]),
    Value(i64, u64),
    SectionRelative(i64, &'a [u8], u64),
}

#[derive(Debug, Clone, Copy)]
enum CanonicalAddr<'a> {
    SectionRelative(&'a [u8], u64),
    Raw(u64),
}

#[derive(Debug, Clone, Copy)]
enum CanonicalAddend<'a> {
    SectionRelative(&'a [u8], u64),
    Raw(i64),
}

#[derive(Debug, Clone, Copy)]
struct CanonicalReloc<'a> {
    target: CanonicalAddr<'a>,
    r_type: u32,
    sym_name: Option<&'a [u8]>,
    addend: CanonicalAddend<'a>,
}

#[derive(Debug, Clone, Copy)]
struct NoteRecord<'a> {
    name: &'a [u8],
    note_type: u32,
    desc: &'a [u8],
}

#[derive(Debug, Clone)]
enum CanonicalSectionPayload<'a> {
    Raw(&'a [u8]),
    Notes(Vec<NoteRecord<'a>>),
    Verneed(Vec<CanonicalVerneed<'a>>),
    Verdef(Vec<CanonicalVerdef<'a>>),
    Relocs(Vec<CanonicalReloc<'a>>),
    GotPlt(Vec<CanonicalAddr<'a>>),
}

#[derive(Debug, Clone)]
struct CanonicalSection<'a> {
    name: &'a [u8],
    sh_type: u32,
    sh_flags: u64,
    sh_size: u64,
    payload: CanonicalSectionPayload<'a>,
}

#[derive(Debug, Clone)]
struct CanonicalVerneed<'a> {
    version: u16,
    file: &'a [u8],
    aux: Vec<CanonicalVernaux<'a>>,
}

#[derive(Debug, Clone)]
struct CanonicalVernaux<'a> {
    hash: u32,
    flags: u16,
    other: u16,
    name: &'a [u8],
}

#[derive(Debug, Clone)]
struct CanonicalVerdef<'a> {
    version: u16,
    flags: u16,
    ndx: u16,
    hash: u32,
    names: Vec<&'a [u8]>,
}

/// Compute the canonical ELF64-LE dynamic-object identity using the default
/// [`ElfDylibIdPolicy`] (strips `DT_RUNPATH`, `DT_RPATH`, and GNU build-ID).
#[must_use]
pub fn compute_elf_dylib_id(bytes: &[u8]) -> ElfDylibIdentity {
    compute_elf_dylib_id_with_policy(bytes, &ElfDylibIdPolicy::default())
}

/// Compute the canonical ELF64-LE dynamic-object identity under an explicit
/// [`ElfDylibIdPolicy`].
///
/// Any non-ELF, truncated, overflowing, or structurally malformed input falls
/// back cleanly to [`ElfDylibIdentityKind::RawFallback`] containing the raw
/// BLAKE3 hex digest.
#[must_use]
pub fn compute_elf_dylib_id_with_policy(bytes: &[u8], policy: &ElfDylibIdPolicy) -> ElfDylibIdentity {
    match try_compute_elf64_le_canonical(bytes, policy) {
        Some(identity) => identity,
        None => raw_fallback(bytes),
    }
}

fn raw_fallback(bytes: &[u8]) -> ElfDylibIdentity {
    let raw_hex = blake3::hash(bytes).to_hex().to_string();
    ElfDylibIdentity {
        kind: ElfDylibIdentityKind::RawFallback(raw_hex.clone()),
        digest_hex: raw_hex,
        masked_runpath_bytes: 0,
        masked_rpath_bytes: 0,
        masked_build_id_bytes: 0,
    }
}

fn try_compute_elf64_le_canonical(bytes: &[u8], policy: &ElfDylibIdPolicy) -> Option<ElfDylibIdentity> {
    if bytes.len() < ELF64_EHDR_BYTES {
        return None;
    }
    if bytes.get(0..4)? != ELF_MAGIC
        || *bytes.get(4)? != ELF_CLASS_64
        || *bytes.get(5)? != ELF_DATA_LSB
        || *bytes.get(6)? != ELF_VERSION_CURRENT
    {
        return None;
    }

    let e_ehsize = usize::from(read_u16_le(bytes, 52)?);
    if e_ehsize != ELF64_EHDR_BYTES {
        return None;
    }

    let ei_osabi = *bytes.get(7)?;
    let ei_abiversion = *bytes.get(8)?;
    let e_type = read_u16_le(bytes, 16)?;
    let e_machine = read_u16_le(bytes, 18)?;
    let e_version = read_u32_le(bytes, 20)?;
    let e_entry = read_u64_le(bytes, 24)?;
    let e_phoff = usize::try_from(read_u64_le(bytes, 32)?).ok()?;
    let e_shoff = usize::try_from(read_u64_le(bytes, 40)?).ok()?;
    let e_flags = read_u32_le(bytes, 48)?;
    let e_phentsize = usize::from(read_u16_le(bytes, 54)?);
    let e_phnum_raw = usize::from(read_u16_le(bytes, 56)?);
    let e_shentsize = usize::from(read_u16_le(bytes, 58)?);
    let e_shnum_raw = usize::from(read_u16_le(bytes, 60)?);
    let e_shstrndx_raw = usize::from(read_u16_le(bytes, 62)?);

    if e_shoff < ELF64_EHDR_BYTES || e_shentsize != ELF64_SHDR_BYTES {
        return None;
    }
    if e_shoff.checked_add(ELF64_SHDR_BYTES)? > bytes.len() {
        return None;
    }

    let shdr0 = parse_section_header(bytes, e_shoff, 0)?;

    let e_shnum = if e_shnum_raw == 0 {
        if shdr0.sh_type != SHT_NULL {
            return None;
        }
        usize::try_from(shdr0.sh_size).ok()?
    } else {
        e_shnum_raw
    };
    if e_shnum == 0 || e_shnum > MAX_ELF_SECTIONS {
        return None;
    }

    let e_shstrndx = if e_shstrndx_raw == usize::from(SHN_XINDEX) {
        if shdr0.sh_type != SHT_NULL {
            return None;
        }
        usize::try_from(shdr0.sh_link).ok()?
    } else {
        e_shstrndx_raw
    };
    if e_shstrndx >= e_shnum {
        return None;
    }

    let sh_table_bytes = e_shnum.checked_mul(ELF64_SHDR_BYTES)?;
    let sh_table_end = e_shoff.checked_add(sh_table_bytes)?;
    if sh_table_end > bytes.len() {
        return None;
    }

    let mut sections = Vec::with_capacity(e_shnum);
    sections.push(shdr0);
    for section_index in 1..e_shnum {
        sections.push(parse_section_header(bytes, e_shoff, section_index)?);
    }

    let phdrs = parse_program_headers(bytes, e_phoff, e_phentsize, e_phnum_raw, shdr0)?;

    let shstrtab = if e_shstrndx != 0 {
        let sec = sections.get(e_shstrndx)?;
        if sec.sh_type != SHT_STRTAB {
            return None;
        }
        Some(bytes.get(sec.file_start..sec.file_end)?)
    } else {
        None
    };

    // Resolve all section names eagerly so corrupt sh_name triggers RawFallback.
    let mut section_names: Vec<&[u8]> = Vec::with_capacity(sections.len());
    for (idx, sec) in sections.iter().enumerate() {
        if idx == 0 && sec.sh_type == SHT_NULL {
            section_names.push(b"");
        } else {
            section_names.push(resolve_section_name(shstrtab, sec.sh_name)?);
        }
    }

    let mut masked_runpath_bytes = 0usize;
    let mut masked_rpath_bytes = 0usize;
    let mut masked_build_id_bytes = 0usize;

    let dynamic_entries = collect_canonical_dynamic_entries(
        bytes,
        &phdrs,
        &sections,
        &section_names,
        policy,
        &mut masked_runpath_bytes,
        &mut masked_rpath_bytes,
    )?;

    // Track string-table section indices already represented semantically.
    let mut skipped_strtab_indices = BTreeSet::new();
    if e_shstrndx != 0 {
        skipped_strtab_indices.insert(e_shstrndx);
    }
    for sec in &sections {
        if matches!(sec.sh_type, SHT_DYNAMIC | SHT_SYMTAB | SHT_DYNSYM)
            && let Ok(link_idx) = usize::try_from(sec.sh_link)
            && let Some(linked) = sections.get(link_idx)
            && linked.sh_type == SHT_STRTAB
        {
            skipped_strtab_indices.insert(link_idx);
        }
    }

    // Collect symbol tables sorted canonically by (section_name, sh_type, sh_flags).
    let mut symtab_indices: Vec<usize> = sections
        .iter()
        .enumerate()
        .filter(|(_, sec)| matches!(sec.sh_type, SHT_DYNSYM | SHT_SYMTAB))
        .map(|(idx, _)| idx)
        .collect();
    symtab_indices.sort_by(|&a, &b| {
        let sa = &sections[a];
        let sb = &sections[b];
        (section_names[a], sa.sh_type, sa.sh_flags).cmp(&(section_names[b], sb.sh_type, sb.sh_flags))
    });

    // Collect remaining canonical sections.
    let mut canonical_sections: Vec<CanonicalSection<'_>> = Vec::new();
    for (idx, sec) in sections.iter().enumerate() {
        let name = section_names[idx];
        match sec.sh_type {
            SHT_NULL | SHT_DYNAMIC | SHT_SYMTAB | SHT_DYNSYM => continue,
            SHT_STRTAB
                if skipped_strtab_indices.contains(&idx)
                    || matches!(name, DYNSTR_SECTION_NAME | STRTAB_SECTION_NAME | SHSTRTAB_SECTION_NAME) =>
            {
                continue;
            }
            SHT_NOTE => {
                let data = bytes.get(sec.file_start..sec.file_end)?;
                let notes = parse_note_records(data, sec.sh_addralign)?;
                let mut retained = Vec::with_capacity(notes.len());
                for note in notes {
                    if policy.strip_gnu_build_id
                        && note.note_type == NT_GNU_BUILD_ID
                        && note.name == GNU_NOTE_NAME
                        && !note.desc.is_empty()
                    {
                        masked_build_id_bytes = masked_build_id_bytes.checked_add(note.desc.len())?;
                    } else {
                        retained.push(note);
                    }
                }
                if retained.is_empty() {
                    continue;
                }
                canonical_sections.push(CanonicalSection {
                    name,
                    sh_type: sec.sh_type,
                    sh_flags: sec.sh_flags,
                    sh_size: retained.len() as u64,
                    payload: CanonicalSectionPayload::Notes(retained),
                });
            }
            SHT_GNU_VERNEED => {
                let verneed = parse_verneed_section(bytes, &sections, *sec)?;
                canonical_sections.push(CanonicalSection {
                    name,
                    sh_type: sec.sh_type,
                    sh_flags: sec.sh_flags,
                    sh_size: verneed.len() as u64,
                    payload: CanonicalSectionPayload::Verneed(verneed),
                });
            }
            SHT_GNU_VERDEF => {
                let verdef = parse_verdef_section(bytes, &sections, *sec)?;
                canonical_sections.push(CanonicalSection {
                    name,
                    sh_type: sec.sh_type,
                    sh_flags: sec.sh_flags,
                    sh_size: verdef.len() as u64,
                    payload: CanonicalSectionPayload::Verdef(verdef),
                });
            }
            SHT_RELA | SHT_REL => {
                let relocs = parse_reloc_section(bytes, &sections, &section_names, *sec, e_machine)?;
                canonical_sections.push(CanonicalSection {
                    name,
                    sh_type: sec.sh_type,
                    sh_flags: sec.sh_flags,
                    sh_size: relocs.len() as u64,
                    payload: CanonicalSectionPayload::Relocs(relocs),
                });
            }
            SHT_NOBITS if name == RELRO_PADDING_SECTION_NAME => {
                // Linker page-alignment padding shrinks/grows whenever earlier
                // sections (such as `.dynstr` `DT_RUNPATH`) change size.
                continue;
            }
            _ => {
                if policy.strip_comment && name == COMMENT_SECTION_NAME {
                    continue;
                }
                if (sec.sh_flags & SHF_ALLOC) == 0 && name.starts_with(DEBUG_SECTION_PREFIX) {
                    // Non-loadable DWARF debug sections embed raw link-time code
                    // vaddrs that shift whenever `.dynstr` changes size.
                    continue;
                }
                if name == GOT_PLT_SECTION_NAME && sec.sh_type != SHT_NOBITS {
                    let data = bytes.get(sec.file_start..sec.file_end)?;
                    if let Some(entries) = parse_got_plt_section(data, &sections, &section_names) {
                        canonical_sections.push(CanonicalSection {
                            name,
                            sh_type: sec.sh_type,
                            sh_flags: sec.sh_flags,
                            sh_size: entries.len() as u64,
                            payload: CanonicalSectionPayload::GotPlt(entries),
                        });
                        continue;
                    }
                }
                let raw_data = if sec.sh_type == SHT_NOBITS {
                    &[][..]
                } else {
                    bytes.get(sec.file_start..sec.file_end)?
                };
                canonical_sections.push(CanonicalSection {
                    name,
                    sh_type: sec.sh_type,
                    sh_flags: sec.sh_flags,
                    sh_size: sec.sh_size,
                    payload: CanonicalSectionPayload::Raw(raw_data),
                });
            }
        }
    }

    canonical_sections
        .sort_by(|a, b| (a.name, a.sh_type, a.sh_flags, a.sh_size).cmp(&(b.name, b.sh_type, b.sh_flags, b.sh_size)));

    let mut hasher = blake3::Hasher::new();
    hasher.update(ELF_DYLIB_CANONICAL_DOMAIN);

    // 1. Semantic ELF header fields (deliberately excluding e_shoff / e_phoff / e_shnum / e_shstrndx).
    hasher.update(&[TAG_EHDR, ei_osabi, ei_abiversion]);
    hasher.update(&e_type.to_le_bytes());
    hasher.update(&e_machine.to_le_bytes());
    hasher.update(&e_version.to_le_bytes());
    hasher.update(&e_flags.to_le_bytes());
    if e_entry != 0 {
        if let Some((sec_name, rel_off)) = resolve_vaddr_to_section_offset(e_entry, &sections, &section_names) {
            hasher.update(&[2u8]);
            hash_len_prefixed(&mut hasher, sec_name);
            hasher.update(&rel_off.to_le_bytes());
        } else {
            hasher.update(&[1u8]);
            hasher.update(&e_entry.to_le_bytes());
        }
    } else {
        hasher.update(&[0u8]);
    }

    // 2. Semantic dynamic table entries.
    hasher.update(&[TAG_DYNAMIC_SECTION]);
    hasher.update(&(dynamic_entries.len() as u64).to_le_bytes());
    for entry in &dynamic_entries {
        match *entry {
            CanonicalDynEntry::String(tag, value) => {
                hasher.update(&[TAG_DYNAMIC_STR]);
                hasher.update(&tag.to_le_bytes());
                hash_len_prefixed(&mut hasher, value);
            }
            CanonicalDynEntry::Value(tag, value) => {
                hasher.update(&[TAG_DYNAMIC_VAL]);
                hasher.update(&tag.to_le_bytes());
                hasher.update(&value.to_le_bytes());
            }
            CanonicalDynEntry::SectionRelative(tag, sec_name, rel_off) => {
                hasher.update(&[TAG_DYNAMIC_SEC_REL]);
                hasher.update(&tag.to_le_bytes());
                hash_len_prefixed(&mut hasher, sec_name);
                hasher.update(&rel_off.to_le_bytes());
            }
        }
    }

    // 3. Semantic symbol tables (.dynsym / .symtab).
    hasher.update(&(symtab_indices.len() as u64).to_le_bytes());
    for &symtab_idx in &symtab_indices {
        hash_semantic_symtab(&mut hasher, bytes, &sections, &section_names, symtab_idx)?;
    }

    // 4. Canonical sorted remaining sections.
    hasher.update(&(canonical_sections.len() as u64).to_le_bytes());
    for sec in &canonical_sections {
        match &sec.payload {
            CanonicalSectionPayload::Raw(raw) => {
                hasher.update(&[TAG_RAW_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&sec.sh_size.to_le_bytes());
                hash_len_prefixed(&mut hasher, raw);
            }
            CanonicalSectionPayload::Notes(notes) => {
                hasher.update(&[TAG_NOTE_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&(notes.len() as u64).to_le_bytes());
                for note in notes {
                    hasher.update(&[TAG_NOTE_RECORD]);
                    hash_len_prefixed(&mut hasher, note.name);
                    hasher.update(&note.note_type.to_le_bytes());
                    hash_len_prefixed(&mut hasher, note.desc);
                }
            }
            CanonicalSectionPayload::Verneed(entries) => {
                hasher.update(&[TAG_VERNEED_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&(entries.len() as u64).to_le_bytes());
                for vn in entries {
                    hasher.update(&vn.version.to_le_bytes());
                    hash_len_prefixed(&mut hasher, vn.file);
                    hasher.update(&(vn.aux.len() as u64).to_le_bytes());
                    for aux in &vn.aux {
                        hasher.update(&aux.hash.to_le_bytes());
                        hasher.update(&aux.flags.to_le_bytes());
                        hasher.update(&aux.other.to_le_bytes());
                        hash_len_prefixed(&mut hasher, aux.name);
                    }
                }
            }
            CanonicalSectionPayload::Verdef(entries) => {
                hasher.update(&[TAG_VERDEF_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&(entries.len() as u64).to_le_bytes());
                for vd in entries {
                    hasher.update(&vd.version.to_le_bytes());
                    hasher.update(&vd.flags.to_le_bytes());
                    hasher.update(&vd.ndx.to_le_bytes());
                    hasher.update(&vd.hash.to_le_bytes());
                    hasher.update(&(vd.names.len() as u64).to_le_bytes());
                    for name in &vd.names {
                        hash_len_prefixed(&mut hasher, name);
                    }
                }
            }
            CanonicalSectionPayload::Relocs(relocs) => {
                hasher.update(&[TAG_RELOC_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&(relocs.len() as u64).to_le_bytes());
                for reloc in relocs {
                    hash_canonical_addr(&mut hasher, reloc.target);
                    hasher.update(&reloc.r_type.to_le_bytes());
                    match reloc.sym_name {
                        Some(name) => {
                            hasher.update(&[1u8]);
                            hash_len_prefixed(&mut hasher, name);
                        }
                        None => {
                            hasher.update(&[0u8]);
                        }
                    }
                    hash_canonical_addend(&mut hasher, reloc.addend);
                }
            }
            CanonicalSectionPayload::GotPlt(entries) => {
                hasher.update(&[TAG_GOT_PLT_SECTION]);
                hash_len_prefixed(&mut hasher, sec.name);
                hasher.update(&sec.sh_type.to_le_bytes());
                hasher.update(&sec.sh_flags.to_le_bytes());
                hasher.update(&(entries.len() as u64).to_le_bytes());
                for entry in entries {
                    hash_canonical_addr(&mut hasher, *entry);
                }
            }
        }
    }

    let digest_hex = hasher.finalize().to_hex().to_string();
    Some(ElfDylibIdentity {
        kind: ElfDylibIdentityKind::Elf64LeCanonical,
        digest_hex,
        masked_runpath_bytes,
        masked_rpath_bytes,
        masked_build_id_bytes,
    })
}

fn parse_program_headers(
    bytes: &[u8],
    e_phoff: usize,
    e_phentsize: usize,
    e_phnum_raw: usize,
    shdr0: SectionHeader,
) -> Option<Vec<ProgramHeader>> {
    if e_phoff == 0 || e_phnum_raw == 0 {
        return Some(Vec::new());
    }
    if e_phoff < ELF64_EHDR_BYTES || e_phentsize != ELF64_PHDR_BYTES {
        return None;
    }
    let phnum = if e_phnum_raw == PN_XNUM {
        if shdr0.sh_type != SHT_NULL {
            return None;
        }
        usize::try_from(shdr0.sh_info).ok()?
    } else {
        e_phnum_raw
    };
    if phnum > MAX_ELF_PHDRS {
        return None;
    }
    let ph_table_bytes = phnum.checked_mul(ELF64_PHDR_BYTES)?;
    let ph_table_end = e_phoff.checked_add(ph_table_bytes)?;
    if ph_table_end > bytes.len() {
        return None;
    }

    let mut phdrs = Vec::with_capacity(phnum);
    for idx in 0..phnum {
        let off = e_phoff.checked_add(idx.checked_mul(ELF64_PHDR_BYTES)?)?;
        let p_type = read_u32_le(bytes, off)?;
        let p_offset = read_u64_le(bytes, off.checked_add(8)?)?;
        let p_vaddr = read_u64_le(bytes, off.checked_add(16)?)?;
        let p_filesz = read_u64_le(bytes, off.checked_add(32)?)?;
        if p_filesz > 0 && matches!(p_type, PT_LOAD | PT_DYNAMIC) {
            let start = usize::try_from(p_offset).ok()?;
            let size = usize::try_from(p_filesz).ok()?;
            if start.checked_add(size)? > bytes.len() {
                return None;
            }
        }
        phdrs.push(ProgramHeader {
            p_type,
            p_offset,
            p_vaddr,
            p_filesz,
        });
    }
    Some(phdrs)
}

fn parse_section_header(bytes: &[u8], shoff: usize, index: usize) -> Option<SectionHeader> {
    let hdr_offset = shoff.checked_add(index.checked_mul(ELF64_SHDR_BYTES)?)?;
    let sh_name = read_u32_le(bytes, hdr_offset)?;
    let sh_type = read_u32_le(bytes, hdr_offset.checked_add(4)?)?;
    let sh_flags = read_u64_le(bytes, hdr_offset.checked_add(8)?)?;
    let sh_addr = read_u64_le(bytes, hdr_offset.checked_add(16)?)?;
    let sh_offset = read_u64_le(bytes, hdr_offset.checked_add(24)?)?;
    let sh_size = read_u64_le(bytes, hdr_offset.checked_add(32)?)?;
    let sh_link = read_u32_le(bytes, hdr_offset.checked_add(40)?)?;
    let sh_info = read_u32_le(bytes, hdr_offset.checked_add(44)?)?;
    let sh_addralign = read_u64_le(bytes, hdr_offset.checked_add(48)?)?;
    let sh_entsize = read_u64_le(bytes, hdr_offset.checked_add(56)?)?;

    let (file_start, file_end) = if sh_type == SHT_NULL || sh_type == SHT_NOBITS {
        (0usize, 0usize)
    } else {
        let start = usize::try_from(sh_offset).ok()?;
        let size = usize::try_from(sh_size).ok()?;
        let end = start.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        (start, end)
    };

    Some(SectionHeader {
        sh_name,
        sh_type,
        sh_flags,
        sh_addr,
        sh_size,
        file_start,
        file_end,
        sh_link,
        sh_info,
        sh_addralign,
        sh_entsize,
    })
}

fn resolve_section_name(shstrtab: Option<&[u8]>, sh_name: u32) -> Option<&[u8]> {
    let Some(strtab) = shstrtab else {
        return Some(b"");
    };
    if sh_name == 0 {
        return Some(b"");
    }
    read_c_string(strtab, usize::try_from(sh_name).ok()?)
}

struct DynamicParseContext<'a, 'b> {
    dynstr: Option<&'a [u8]>,
    sections: &'b [SectionHeader],
    section_names: &'b [&'a [u8]],
    policy: &'b ElfDylibIdPolicy,
}

fn collect_canonical_dynamic_entries<'a>(
    bytes: &'a [u8],
    phdrs: &[ProgramHeader],
    sections: &[SectionHeader],
    section_names: &[&'a [u8]],
    policy: &ElfDylibIdPolicy,
    masked_runpath_bytes: &mut usize,
    masked_rpath_bytes: &mut usize,
) -> Option<Vec<CanonicalDynEntry<'a>>> {
    let mut entries = Vec::new();

    if let Some(pt_dyn) = phdrs.iter().find(|ph| ph.p_type == PT_DYNAMIC && ph.p_filesz > 0) {
        let dyn_start = usize::try_from(pt_dyn.p_offset).ok()?;
        let dyn_len = usize::try_from(pt_dyn.p_filesz).ok()?;
        let dyn_end = dyn_start.checked_add(dyn_len)?;
        let dyn_slice = bytes.get(dyn_start..dyn_end)?;
        let dynstr = resolve_dynstr_for_pt_dynamic(bytes, phdrs, sections, dyn_slice, dyn_start)?;
        let ctx = DynamicParseContext {
            dynstr,
            sections,
            section_names,
            policy,
        };
        parse_dynamic_table(dyn_slice, &ctx, masked_runpath_bytes, masked_rpath_bytes, &mut entries)?;
        return Some(entries);
    }

    for sec in sections {
        if sec.sh_type != SHT_DYNAMIC {
            continue;
        }
        if sec.sh_entsize != 0 && sec.sh_entsize != ELF64_DYN_BYTES as u64 {
            return None;
        }
        let dyn_slice = bytes.get(sec.file_start..sec.file_end)?;
        let dynstr_sec = sections.get(usize::try_from(sec.sh_link).ok()?)?;
        if dynstr_sec.sh_type != SHT_STRTAB {
            return None;
        }
        let dynstr = bytes.get(dynstr_sec.file_start..dynstr_sec.file_end)?;
        let ctx = DynamicParseContext {
            dynstr: Some(dynstr),
            sections,
            section_names,
            policy,
        };
        parse_dynamic_table(dyn_slice, &ctx, masked_runpath_bytes, masked_rpath_bytes, &mut entries)?;
    }

    Some(entries)
}

fn resolve_dynstr_for_pt_dynamic<'a>(
    bytes: &'a [u8],
    phdrs: &[ProgramHeader],
    sections: &[SectionHeader],
    dyn_slice: &[u8],
    dyn_file_start: usize,
) -> Option<Option<&'a [u8]>> {
    if !dyn_slice.len().is_multiple_of(ELF64_DYN_BYTES) {
        return None;
    }
    let entry_count = dyn_slice.len() / ELF64_DYN_BYTES;
    if entry_count > MAX_DYNAMIC_ENTRIES {
        return None;
    }

    let mut dt_strtab: Option<u64> = None;
    let mut dt_strsz: Option<u64> = None;
    for idx in 0..entry_count {
        let off = idx.checked_mul(ELF64_DYN_BYTES)?;
        let tag = read_i64_le(dyn_slice, off)?;
        let val = read_u64_le(dyn_slice, off.checked_add(8)?)?;
        if tag == DT_NULL {
            break;
        }
        if tag == DT_STRTAB {
            dt_strtab = Some(val);
        } else if tag == DT_STRSZ {
            dt_strsz = Some(val);
        }
    }

    if let (Some(vaddr), Some(strsz)) = (dt_strtab, dt_strsz)
        && let Some(file_slice) = map_vaddr_slice(bytes, phdrs, vaddr, strsz)
    {
        return Some(Some(file_slice));
    }

    // Fallback to matching SHT_DYNAMIC -> sh_link (.dynstr).
    let matching_dyn = sections
        .iter()
        .find(|sec| sec.sh_type == SHT_DYNAMIC && sec.file_start == dyn_file_start)
        .or_else(|| sections.iter().find(|sec| sec.sh_type == SHT_DYNAMIC));
    if let Some(dyn_sec) = matching_dyn {
        let dynstr_sec = sections.get(usize::try_from(dyn_sec.sh_link).ok()?)?;
        if dynstr_sec.sh_type != SHT_STRTAB {
            return None;
        }
        return Some(Some(bytes.get(dynstr_sec.file_start..dynstr_sec.file_end)?));
    }

    Some(None)
}

fn map_vaddr_slice<'a>(bytes: &'a [u8], phdrs: &[ProgramHeader], vaddr: u64, size: u64) -> Option<&'a [u8]> {
    for ph in phdrs {
        if ph.p_type != PT_LOAD || ph.p_filesz == 0 {
            continue;
        }
        let Some(rel) = vaddr.checked_sub(ph.p_vaddr) else {
            continue;
        };
        let Some(rel_end) = rel.checked_add(size) else {
            continue;
        };
        if rel_end <= ph.p_filesz {
            let file_start = usize::try_from(ph.p_offset.checked_add(rel)?).ok()?;
            let file_len = usize::try_from(size).ok()?;
            let file_end = file_start.checked_add(file_len)?;
            return bytes.get(file_start..file_end);
        }
    }
    None
}

fn parse_dynamic_table<'a>(
    dyn_slice: &[u8],
    ctx: &DynamicParseContext<'a, '_>,
    masked_runpath_bytes: &mut usize,
    masked_rpath_bytes: &mut usize,
    out: &mut Vec<CanonicalDynEntry<'a>>,
) -> Option<()> {
    if !dyn_slice.len().is_multiple_of(ELF64_DYN_BYTES) {
        return None;
    }
    let entry_count = dyn_slice.len() / ELF64_DYN_BYTES;
    if entry_count > MAX_DYNAMIC_ENTRIES {
        return None;
    }

    for entry_index in 0..entry_count {
        let entry_offset = entry_index.checked_mul(ELF64_DYN_BYTES)?;
        let d_tag = read_i64_le(dyn_slice, entry_offset)?;
        let d_val = read_u64_le(dyn_slice, entry_offset.checked_add(8)?)?;

        if d_tag == DT_NULL {
            break;
        }

        match d_tag {
            DT_RUNPATH => {
                let strtab = ctx.dynstr?;
                let val_str = resolve_dyn_c_string(strtab, d_val)?;
                if ctx.policy.strip_runpath {
                    *masked_runpath_bytes = masked_runpath_bytes.checked_add(val_str.len())?;
                } else {
                    out.push(CanonicalDynEntry::String(d_tag, val_str));
                }
            }
            DT_RPATH => {
                let strtab = ctx.dynstr?;
                let val_str = resolve_dyn_c_string(strtab, d_val)?;
                if ctx.policy.strip_rpath {
                    *masked_rpath_bytes = masked_rpath_bytes.checked_add(val_str.len())?;
                } else {
                    out.push(CanonicalDynEntry::String(d_tag, val_str));
                }
            }
            DT_NEEDED | DT_SONAME | DT_AUXILIARY | DT_FILTER => {
                let strtab = ctx.dynstr?;
                let val_str = resolve_dyn_c_string(strtab, d_val)?;
                out.push(CanonicalDynEntry::String(d_tag, val_str));
            }
            DT_INIT | DT_FINI => {
                if let Some((sec_name, rel_off)) =
                    resolve_vaddr_to_section_offset(d_val, ctx.sections, ctx.section_names)
                {
                    out.push(CanonicalDynEntry::SectionRelative(d_tag, sec_name, rel_off));
                } else {
                    out.push(CanonicalDynEntry::Value(d_tag, d_val));
                }
            }
            // Skip raw layout addresses and `.dynstr` size that vary whenever
            // `DT_RUNPATH` length shifts section offsets/sizes.
            DT_STRTAB | DT_STRSZ | DT_SYMTAB | DT_HASH | DT_GNU_HASH | DT_PLTGOT | DT_RELA | DT_REL | DT_JMPREL
            | DT_INIT_ARRAY | DT_FINI_ARRAY | DT_PREINIT_ARRAY | DT_SYMTAB_SHNDX | DT_RELR | DT_VERSYM | DT_VERDEF
            | DT_VERNEED | DT_DEBUG => {}
            _ => {
                out.push(CanonicalDynEntry::Value(d_tag, d_val));
            }
        }
    }

    Some(())
}

fn resolve_dyn_c_string(dynstr: &[u8], d_val: u64) -> Option<&[u8]> {
    let offset = usize::try_from(d_val).ok()?;
    if offset == 0 && dynstr.first() == Some(&0) {
        return Some(b"");
    }
    read_c_string(dynstr, offset)
}

fn hash_semantic_symtab(
    hasher: &mut blake3::Hasher,
    bytes: &[u8],
    sections: &[SectionHeader],
    section_names: &[&[u8]],
    symtab_idx: usize,
) -> Option<()> {
    let sec = sections.get(symtab_idx)?;
    let sec_bytes = bytes.get(sec.file_start..sec.file_end)?;
    if !sec_bytes.len().is_multiple_of(ELF64_SYM_BYTES) {
        return None;
    }
    if sec.sh_entsize != 0 && sec.sh_entsize != ELF64_SYM_BYTES as u64 {
        return None;
    }
    let sym_count = sec_bytes.len() / ELF64_SYM_BYTES;
    if sym_count > MAX_ELF_SYMS_PER_SECTION {
        return None;
    }

    let strtab_sec = sections.get(usize::try_from(sec.sh_link).ok()?)?;
    if strtab_sec.sh_type != SHT_STRTAB {
        return None;
    }
    let strtab = bytes.get(strtab_sec.file_start..strtab_sec.file_end)?;

    hasher.update(&[TAG_SYMTAB_SECTION]);
    hash_len_prefixed(hasher, section_names[symtab_idx]);
    hasher.update(&sec.sh_type.to_le_bytes());
    hasher.update(&sec.sh_flags.to_le_bytes());
    hasher.update(&(sym_count as u64).to_le_bytes());

    for sym_idx in 0..sym_count {
        let off = sym_idx.checked_mul(ELF64_SYM_BYTES)?;
        let st_name = read_u32_le(sec_bytes, off)?;
        let st_info = *sec_bytes.get(off.checked_add(4)?)?;
        let st_other = *sec_bytes.get(off.checked_add(5)?)?;
        let st_shndx = read_u16_le(sec_bytes, off.checked_add(6)?)?;
        let st_size = read_u64_le(sec_bytes, off.checked_add(16)?)?;

        let sym_name = if st_name == 0 {
            b""
        } else {
            read_c_string(strtab, usize::try_from(st_name).ok()?)?
        };

        hasher.update(&[TAG_SYMBOL]);
        hash_len_prefixed(hasher, sym_name);
        hasher.update(&[st_info, st_other]);

        match st_shndx {
            SHN_UNDEF => {
                hasher.update(&[0u8]);
            }
            SHN_ABS => {
                hasher.update(&[1u8]);
            }
            SHN_COMMON => {
                hasher.update(&[2u8]);
            }
            SHN_XINDEX => {
                hasher.update(&[3u8]);
            }
            reserved if reserved >= SHN_LORESERVE => {
                hasher.update(&[4u8]);
                hasher.update(&reserved.to_le_bytes());
            }
            target_idx => {
                let idx_usize = usize::from(target_idx);
                let target_sec = sections.get(idx_usize)?;
                hasher.update(&[5u8]);
                hash_len_prefixed(hasher, section_names[idx_usize]);
                hasher.update(&target_sec.sh_type.to_le_bytes());
            }
        }
        hasher.update(&st_size.to_le_bytes());
    }

    Some(())
}

fn parse_note_records(data: &[u8], sh_addralign: u64) -> Option<Vec<NoteRecord<'_>>> {
    let alignments: [usize; 2] = match sh_addralign {
        0 | 1 | 4 => [4, 8],
        8 => [8, 4],
        _ => return None,
    };

    for align in alignments {
        if let Some(records) = parse_note_records_with_align(data, align) {
            return Some(records);
        }
    }
    None
}

fn parse_note_records_with_align(data: &[u8], note_align: usize) -> Option<Vec<NoteRecord<'_>>> {
    let mut records = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        if records.len() >= MAX_ELF_NOTES_PER_SECTION {
            return None;
        }
        let namesz = usize::try_from(read_u32_le(data, offset)?).ok()?;
        let descsz = usize::try_from(read_u32_le(data, offset.checked_add(4)?)?).ok()?;
        let note_type = read_u32_le(data, offset.checked_add(8)?)?;

        let name_start = offset.checked_add(ELF_NHDR_BYTES)?;
        let name_end = name_start.checked_add(namesz)?;
        let name = data.get(name_start..name_end)?;

        let desc_start = align_up(name_end, note_align)?;
        let desc_end = desc_start.checked_add(descsz)?;
        let desc = data.get(desc_start..desc_end)?;

        records.push(NoteRecord { name, note_type, desc });

        if desc_end == data.len() {
            break;
        }
        let next_offset = align_up(desc_end, note_align)?;
        if next_offset > data.len() {
            return None;
        }
        offset = next_offset;
    }
    Some(records)
}

fn parse_verneed_section<'a>(
    bytes: &'a [u8],
    sections: &[SectionHeader],
    sec: SectionHeader,
) -> Option<Vec<CanonicalVerneed<'a>>> {
    let data = bytes.get(sec.file_start..sec.file_end)?;
    if data.is_empty() {
        return Some(Vec::new());
    }
    let strtab_sec = sections.get(usize::try_from(sec.sh_link).ok()?)?;
    if strtab_sec.sh_type != SHT_STRTAB {
        return None;
    }
    let strtab = bytes.get(strtab_sec.file_start..strtab_sec.file_end)?;

    let mut out = Vec::new();
    let mut vn_off = 0usize;
    let mut total_records = 0usize;
    loop {
        if total_records >= MAX_ELF_VERSION_RECORDS {
            return None;
        }
        total_records = total_records.checked_add(1)?;

        let version = read_u16_le(data, vn_off)?;
        let cnt = usize::from(read_u16_le(data, vn_off.checked_add(2)?)?);
        let file_off = usize::try_from(read_u32_le(data, vn_off.checked_add(4)?)?).ok()?;
        let aux_rel = usize::try_from(read_u32_le(data, vn_off.checked_add(8)?)?).ok()?;
        let next_rel = usize::try_from(read_u32_le(data, vn_off.checked_add(12)?)?).ok()?;

        let file = read_c_string(strtab, file_off)?;
        let mut aux_list = Vec::with_capacity(cnt);
        let mut aux_off = vn_off.checked_add(aux_rel)?;
        for aux_idx in 0..cnt {
            if total_records >= MAX_ELF_VERSION_RECORDS {
                return None;
            }
            total_records = total_records.checked_add(1)?;

            let hash = read_u32_le(data, aux_off)?;
            let flags = read_u16_le(data, aux_off.checked_add(4)?)?;
            let other = read_u16_le(data, aux_off.checked_add(6)?)?;
            let name_off = usize::try_from(read_u32_le(data, aux_off.checked_add(8)?)?).ok()?;
            let aux_next = usize::try_from(read_u32_le(data, aux_off.checked_add(12)?)?).ok()?;
            let name = read_c_string(strtab, name_off)?;
            aux_list.push(CanonicalVernaux {
                hash,
                flags,
                other,
                name,
            });
            if aux_idx + 1 < cnt {
                if aux_next == 0 {
                    return None;
                }
                aux_off = aux_off.checked_add(aux_next)?;
            }
        }
        out.push(CanonicalVerneed {
            version,
            file,
            aux: aux_list,
        });

        if next_rel == 0 {
            break;
        }
        vn_off = vn_off.checked_add(next_rel)?;
    }

    Some(out)
}

fn parse_verdef_section<'a>(
    bytes: &'a [u8],
    sections: &[SectionHeader],
    sec: SectionHeader,
) -> Option<Vec<CanonicalVerdef<'a>>> {
    let data = bytes.get(sec.file_start..sec.file_end)?;
    if data.is_empty() {
        return Some(Vec::new());
    }
    let strtab_sec = sections.get(usize::try_from(sec.sh_link).ok()?)?;
    if strtab_sec.sh_type != SHT_STRTAB {
        return None;
    }
    let strtab = bytes.get(strtab_sec.file_start..strtab_sec.file_end)?;

    let mut out = Vec::new();
    let mut vd_off = 0usize;
    let mut total_records = 0usize;
    loop {
        if total_records >= MAX_ELF_VERSION_RECORDS {
            return None;
        }
        total_records = total_records.checked_add(1)?;

        let version = read_u16_le(data, vd_off)?;
        let flags = read_u16_le(data, vd_off.checked_add(2)?)?;
        let ndx = read_u16_le(data, vd_off.checked_add(4)?)?;
        let cnt = usize::from(read_u16_le(data, vd_off.checked_add(6)?)?);
        let hash = read_u32_le(data, vd_off.checked_add(8)?)?;
        let aux_rel = usize::try_from(read_u32_le(data, vd_off.checked_add(12)?)?).ok()?;
        let next_rel = usize::try_from(read_u32_le(data, vd_off.checked_add(16)?)?).ok()?;

        let mut names = Vec::with_capacity(cnt);
        let mut aux_off = vd_off.checked_add(aux_rel)?;
        for aux_idx in 0..cnt {
            if total_records >= MAX_ELF_VERSION_RECORDS {
                return None;
            }
            total_records = total_records.checked_add(1)?;

            let name_off = usize::try_from(read_u32_le(data, aux_off)?).ok()?;
            let aux_next = usize::try_from(read_u32_le(data, aux_off.checked_add(4)?)?).ok()?;
            names.push(read_c_string(strtab, name_off)?);
            if aux_idx + 1 < cnt {
                if aux_next == 0 {
                    return None;
                }
                aux_off = aux_off.checked_add(aux_next)?;
            }
        }
        out.push(CanonicalVerdef {
            version,
            flags,
            ndx,
            hash,
            names,
        });

        if next_rel == 0 {
            break;
        }
        vd_off = vd_off.checked_add(next_rel)?;
    }

    Some(out)
}

fn resolve_vaddr_to_section_offset<'a>(
    vaddr: u64,
    sections: &[SectionHeader],
    section_names: &[&'a [u8]],
) -> Option<(&'a [u8], u64)> {
    // Primary pass: strict half-open `[sh_addr, sh_addr + sh_size)` match on
    // allocated non-empty sections.
    for (idx, sec) in sections.iter().enumerate() {
        if sec.sh_type == SHT_NULL || (sec.sh_flags & SHF_ALLOC) == 0 || sec.sh_size == 0 {
            continue;
        }
        if let Some(end) = sec.sh_addr.checked_add(sec.sh_size)
            && vaddr >= sec.sh_addr
            && vaddr < end
        {
            return Some((section_names[idx], vaddr - sec.sh_addr));
        }
    }
    // Secondary pass: exact end-of-section pointer (`vaddr == sh_addr + sh_size`),
    // used by e.g. end-sentinel relative addends.
    for (idx, sec) in sections.iter().enumerate() {
        if sec.sh_type == SHT_NULL || (sec.sh_flags & SHF_ALLOC) == 0 || sec.sh_size == 0 {
            continue;
        }
        if let Some(end) = sec.sh_addr.checked_add(sec.sh_size)
            && vaddr == end
        {
            return Some((section_names[idx], sec.sh_size));
        }
    }
    None
}

fn resolve_reloc_symbol_name<'a>(
    bytes: &'a [u8],
    sections: &[SectionHeader],
    symtab_idx: u32,
    sym_idx: u32,
) -> Option<Option<&'a [u8]>> {
    if sym_idx == 0 {
        return Some(None);
    }
    let symtab_sec = sections.get(usize::try_from(symtab_idx).ok()?)?;
    if !matches!(symtab_sec.sh_type, SHT_DYNSYM | SHT_SYMTAB) {
        return None;
    }
    let symtab_bytes = bytes.get(symtab_sec.file_start..symtab_sec.file_end)?;
    let sym_off = usize::try_from(sym_idx).ok()?.checked_mul(ELF64_SYM_BYTES)?;
    if sym_off.checked_add(ELF64_SYM_BYTES)? > symtab_bytes.len() {
        return None;
    }
    let st_name = read_u32_le(symtab_bytes, sym_off)?;
    if st_name == 0 {
        return Some(Some(b""));
    }
    let strtab_sec = sections.get(usize::try_from(symtab_sec.sh_link).ok()?)?;
    if strtab_sec.sh_type != SHT_STRTAB {
        return None;
    }
    let strtab = bytes.get(strtab_sec.file_start..strtab_sec.file_end)?;
    let name = read_c_string(strtab, usize::try_from(st_name).ok()?)?;
    Some(Some(name))
}

fn is_relative_reloc_type(e_machine: u16, r_type: u32) -> bool {
    (e_machine == EM_X86_64 && r_type == R_X86_64_RELATIVE) || (e_machine == EM_AARCH64 && r_type == R_AARCH64_RELATIVE)
}

fn parse_reloc_section<'a>(
    bytes: &'a [u8],
    sections: &[SectionHeader],
    section_names: &[&'a [u8]],
    sec: SectionHeader,
    e_machine: u16,
) -> Option<Vec<CanonicalReloc<'a>>> {
    let data = bytes.get(sec.file_start..sec.file_end)?;
    let entry_size = match sec.sh_type {
        SHT_RELA => ELF64_RELA_BYTES,
        SHT_REL => ELF64_REL_BYTES,
        _ => return None,
    };
    if !data.len().is_multiple_of(entry_size) {
        return None;
    }
    if sec.sh_entsize != 0 && sec.sh_entsize != entry_size as u64 {
        return None;
    }
    let count = data.len() / entry_size;
    if count > MAX_ELF_RELOCS_PER_SECTION {
        return None;
    }

    let mut relocs = Vec::with_capacity(count);
    for idx in 0..count {
        let off = idx.checked_mul(entry_size)?;
        let r_offset = read_u64_le(data, off)?;
        let r_info = read_u64_le(data, off.checked_add(8)?)?;
        let r_sym = u32::try_from(r_info >> 32).ok()?;
        let r_type = (r_info & 0xffff_ffff) as u32;
        let sym_name = resolve_reloc_symbol_name(bytes, sections, sec.sh_link, r_sym)?;

        let target = match resolve_vaddr_to_section_offset(r_offset, sections, section_names) {
            Some((sec_name, rel_off)) => CanonicalAddr::SectionRelative(sec_name, rel_off),
            None => CanonicalAddr::Raw(r_offset),
        };

        let addend = if sec.sh_type == SHT_RELA {
            let r_addend = read_i64_le(data, off.checked_add(16)?)?;
            if r_sym == 0
                && is_relative_reloc_type(e_machine, r_type)
                && let Ok(addend_u64) = u64::try_from(r_addend)
                && let Some((sec_name, rel_off)) = resolve_vaddr_to_section_offset(addend_u64, sections, section_names)
            {
                CanonicalAddend::SectionRelative(sec_name, rel_off)
            } else {
                CanonicalAddend::Raw(r_addend)
            }
        } else {
            CanonicalAddend::Raw(0)
        };

        relocs.push(CanonicalReloc {
            target,
            r_type,
            sym_name,
            addend,
        });
    }
    Some(relocs)
}

fn parse_got_plt_section<'a>(
    data: &[u8],
    sections: &[SectionHeader],
    section_names: &[&'a [u8]],
) -> Option<Vec<CanonicalAddr<'a>>> {
    if !data.len().is_multiple_of(8) {
        return None;
    }
    let count = data.len() / 8;
    let mut entries = Vec::with_capacity(count);
    for idx in 0..count {
        let word = read_u64_le(data, idx.checked_mul(8)?)?;
        if word != 0
            && let Some((sec_name, rel_off)) = resolve_vaddr_to_section_offset(word, sections, section_names)
        {
            entries.push(CanonicalAddr::SectionRelative(sec_name, rel_off));
        } else {
            entries.push(CanonicalAddr::Raw(word));
        }
    }
    Some(entries)
}

fn hash_canonical_addr(hasher: &mut blake3::Hasher, addr: CanonicalAddr<'_>) {
    match addr {
        CanonicalAddr::SectionRelative(sec_name, rel_off) => {
            hasher.update(&[1u8]);
            hash_len_prefixed(hasher, sec_name);
            hasher.update(&rel_off.to_le_bytes());
        }
        CanonicalAddr::Raw(raw) => {
            hasher.update(&[0u8]);
            hasher.update(&raw.to_le_bytes());
        }
    }
}

fn hash_canonical_addend(hasher: &mut blake3::Hasher, addend: CanonicalAddend<'_>) {
    match addend {
        CanonicalAddend::SectionRelative(sec_name, rel_off) => {
            hasher.update(&[1u8]);
            hash_len_prefixed(hasher, sec_name);
            hasher.update(&rel_off.to_le_bytes());
        }
        CanonicalAddend::Raw(raw) => {
            hasher.update(&[0u8]);
            hasher.update(&raw.to_le_bytes());
        }
    }
}

fn hash_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn read_c_string(strtab: &[u8], offset: usize) -> Option<&[u8]> {
    let tail = strtab.get(offset..)?;
    let nul_pos = tail.iter().position(|&b| b == 0)?;
    tail.get(..nul_pos)
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    if align <= 1 {
        return Some(value);
    }
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_i64_le(bytes: &[u8], offset: usize) -> Option<i64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    const SHT_PROGBITS: u32 = 1;
    const DT_FLAGS: i64 = 30;
    const NT_GNU_PROPERTY_TYPE_0: u32 = 5;

    struct SyntheticElfSpec<'a> {
        needed: &'a [u8],
        soname: &'a [u8],
        runpath: &'a [u8],
        rpath: &'a [u8],
        exported_sym: &'a [u8],
        text: &'a [u8],
        build_id: &'a [u8],
        comment: &'a [u8],
        tail_merge_needed_into_runpath: bool,
        use_pt_dynamic: bool,
        use_extended_shnum: bool,
        note_align: u64,
        extra_note_desc: Option<&'a [u8]>,
    }

    impl<'a> Default for SyntheticElfSpec<'a> {
        fn default() -> Self {
            Self {
                needed: b"libc.so.6",
                soname: b"libdemo_pm.so",
                runpath: b"/mantle/store/short/lib",
                rpath: b"/mantle/store/rpath-a/lib",
                exported_sym: b"__rustc_proc_macro_decls_demo",
                text: b"\x55\x48\x89\xe5\xc3",
                build_id: &[0x11; 20],
                comment: b"rustc 1.96.0\0",
                tail_merge_needed_into_runpath: false,
                use_pt_dynamic: false,
                use_extended_shnum: false,
                note_align: 4,
                extra_note_desc: None,
            }
        }
    }

    fn push_phdr(buf: &mut Vec<u8>, p_type: u32, p_flags: u32, p_offset: u64, p_vaddr: u64, p_filesz: u64) {
        buf.extend_from_slice(&p_type.to_le_bytes());
        buf.extend_from_slice(&p_flags.to_le_bytes());
        buf.extend_from_slice(&p_offset.to_le_bytes());
        buf.extend_from_slice(&p_vaddr.to_le_bytes());
        buf.extend_from_slice(&p_vaddr.to_le_bytes()); // p_paddr
        buf.extend_from_slice(&p_filesz.to_le_bytes());
        buf.extend_from_slice(&p_filesz.to_le_bytes()); // p_memsz
        buf.extend_from_slice(&8u64.to_le_bytes()); // p_align
    }

    fn push_shdr(
        buf: &mut Vec<u8>,
        sh_name: u32,
        sh_type: u32,
        sh_flags: u64,
        sh_offset: u64,
        sh_size: u64,
        sh_link: u32,
        sh_info: u32,
        sh_addralign: u64,
        sh_entsize: u64,
    ) {
        buf.extend_from_slice(&sh_name.to_le_bytes());
        buf.extend_from_slice(&sh_type.to_le_bytes());
        buf.extend_from_slice(&sh_flags.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
        buf.extend_from_slice(&sh_offset.to_le_bytes());
        buf.extend_from_slice(&sh_size.to_le_bytes());
        buf.extend_from_slice(&sh_link.to_le_bytes());
        buf.extend_from_slice(&sh_info.to_le_bytes());
        buf.extend_from_slice(&sh_addralign.to_le_bytes());
        buf.extend_from_slice(&sh_entsize.to_le_bytes());
    }

    fn push_sym(
        buf: &mut Vec<u8>,
        st_name: u32,
        st_info: u8,
        st_other: u8,
        st_shndx: u16,
        st_value: u64,
        st_size: u64,
    ) {
        buf.extend_from_slice(&st_name.to_le_bytes());
        buf.push(st_info);
        buf.push(st_other);
        buf.extend_from_slice(&st_shndx.to_le_bytes());
        buf.extend_from_slice(&st_value.to_le_bytes());
        buf.extend_from_slice(&st_size.to_le_bytes());
    }

    fn append_note(buf: &mut Vec<u8>, name: &[u8], note_type: u32, desc: &[u8], align: usize) {
        buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(desc.len() as u32).to_le_bytes());
        buf.extend_from_slice(&note_type.to_le_bytes());
        buf.extend_from_slice(name);
        while !buf.len().is_multiple_of(align) {
            buf.push(0);
        }
        buf.extend_from_slice(desc);
        while !buf.len().is_multiple_of(align) {
            buf.push(0);
        }
    }

    fn build_synthetic_elf(spec: &SyntheticElfSpec<'_>) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let name_shstrtab = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");
        let name_dynstr = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".dynstr\0");
        let name_dynamic = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".dynamic\0");
        let name_dynsym = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".dynsym\0");
        let name_text = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".text\0");
        let name_note = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".note.gnu.build-id\0");
        let name_comment = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".comment\0");

        // Build unpadded .dynstr so differing DT_RUNPATH lengths genuinely shift
        // every subsequent offset (DT_SONAME, .dynsym st_name) AND e_shoff!
        let mut dynstr = vec![0u8];
        let off_runpath = dynstr.len() as u64;
        dynstr.extend_from_slice(spec.runpath);
        dynstr.push(0);

        let off_needed = if spec.tail_merge_needed_into_runpath {
            assert!(spec.runpath.ends_with(spec.needed), "runpath must end with needed for tail-merge test");
            off_runpath + (spec.runpath.len() - spec.needed.len()) as u64
        } else {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(spec.needed);
            dynstr.push(0);
            off
        };

        let off_rpath = dynstr.len() as u64;
        dynstr.extend_from_slice(spec.rpath);
        dynstr.push(0);

        let off_soname = dynstr.len() as u64;
        dynstr.extend_from_slice(spec.soname);
        dynstr.push(0);

        let off_sym = dynstr.len() as u32;
        dynstr.extend_from_slice(spec.exported_sym);
        dynstr.push(0);

        let mut dynsym = Vec::new();
        push_sym(&mut dynsym, 0, 0, 0, SHN_UNDEF, 0, 0);
        push_sym(&mut dynsym, off_sym, 0x12, 0, 5, 0x1000, spec.text.len() as u64);

        let align = spec.note_align.max(4) as usize;
        let mut note = Vec::new();
        append_note(&mut note, GNU_NOTE_NAME, NT_GNU_BUILD_ID, spec.build_id, align);
        if let Some(extra) = spec.extra_note_desc {
            append_note(&mut note, GNU_NOTE_NAME, NT_GNU_PROPERTY_TYPE_0, extra, align);
        }

        let phdr_count = if spec.use_pt_dynamic { 2usize } else { 0usize };
        let phoff = if phdr_count > 0 { ELF64_EHDR_BYTES as u64 } else { 0 };
        let mut buf = vec![0u8; ELF64_EHDR_BYTES + phdr_count * ELF64_PHDR_BYTES];

        let shstrtab_off = buf.len() as u64;
        buf.extend_from_slice(&shstrtab);
        let dynstr_off = buf.len() as u64;
        buf.extend_from_slice(&dynstr);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }

        let mut dynamic = Vec::new();
        let dyn_pairs: Vec<(i64, u64)> = vec![
            (DT_NEEDED, off_needed),
            (DT_SONAME, off_soname),
            (DT_RPATH, off_rpath),
            (DT_RUNPATH, off_runpath),
            (DT_STRTAB, dynstr_off),
            (DT_STRSZ, dynstr.len() as u64),
            (DT_FLAGS, 0x8), // DF_BIND_NOW
            (DT_NULL, 0),
        ];
        for (tag, val) in dyn_pairs {
            dynamic.extend_from_slice(&tag.to_le_bytes());
            dynamic.extend_from_slice(&val.to_le_bytes());
        }

        let dynamic_off = buf.len() as u64;
        buf.extend_from_slice(&dynamic);
        let dynsym_off = buf.len() as u64;
        buf.extend_from_slice(&dynsym);
        let text_off = buf.len() as u64;
        buf.extend_from_slice(spec.text);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
        let note_off = buf.len() as u64;
        buf.extend_from_slice(&note);
        let comment_off = buf.len() as u64;
        buf.extend_from_slice(spec.comment);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }

        let load_filesz = buf.len() as u64;
        let shoff = buf.len() as u64;
        let total_sections = 8u64;
        let shstrndx = 1u32;

        // 0: SHT_NULL (carries extended sh_size / sh_link when requested)
        push_shdr(
            &mut buf,
            0,
            SHT_NULL,
            0,
            0,
            if spec.use_extended_shnum { total_sections } else { 0 },
            if spec.use_extended_shnum { shstrndx } else { 0 },
            0,
            0,
            0,
        );
        // 1: .shstrtab
        push_shdr(&mut buf, name_shstrtab, SHT_STRTAB, 0, shstrtab_off, shstrtab.len() as u64, 0, 0, 1, 0);
        // 2: .dynstr
        push_shdr(&mut buf, name_dynstr, SHT_STRTAB, 2, dynstr_off, dynstr.len() as u64, 0, 0, 1, 0);
        // 3: .dynamic (sh_link = 2 -> .dynstr)
        push_shdr(
            &mut buf,
            name_dynamic,
            SHT_DYNAMIC,
            3,
            dynamic_off,
            dynamic.len() as u64,
            2,
            0,
            8,
            ELF64_DYN_BYTES as u64,
        );
        // 4: .dynsym (sh_link = 2 -> .dynstr)
        push_shdr(
            &mut buf,
            name_dynsym,
            SHT_DYNSYM,
            2,
            dynsym_off,
            dynsym.len() as u64,
            2,
            1,
            8,
            ELF64_SYM_BYTES as u64,
        );
        // 5: .text
        push_shdr(&mut buf, name_text, SHT_PROGBITS, 6, text_off, spec.text.len() as u64, 0, 0, 16, 0);
        // 6: .note.gnu.build-id
        push_shdr(&mut buf, name_note, SHT_NOTE, 2, note_off, note.len() as u64, 0, 0, spec.note_align, 0);
        // 7: .comment
        push_shdr(&mut buf, name_comment, SHT_PROGBITS, 0x30, comment_off, spec.comment.len() as u64, 0, 0, 1, 0);

        // Fill program headers when enabled
        if spec.use_pt_dynamic {
            let mut ph_buf = Vec::with_capacity(phdr_count * ELF64_PHDR_BYTES);
            push_phdr(&mut ph_buf, PT_LOAD, 5, 0, 0, load_filesz);
            push_phdr(&mut ph_buf, PT_DYNAMIC, 6, dynamic_off, dynamic_off, dynamic.len() as u64);
            buf[ELF64_EHDR_BYTES..ELF64_EHDR_BYTES + ph_buf.len()].copy_from_slice(&ph_buf);
        }

        // Fill Elf64_Ehdr
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELF_CLASS_64;
        buf[5] = ELF_DATA_LSB;
        buf[6] = ELF_VERSION_CURRENT;
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[32..40].copy_from_slice(&phoff.to_le_bytes());
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes());
        buf[54..56].copy_from_slice(&(if phdr_count > 0 { ELF64_PHDR_BYTES as u16 } else { 0 }).to_le_bytes());
        buf[56..58].copy_from_slice(&(phdr_count as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&(ELF64_SHDR_BYTES as u16).to_le_bytes());
        buf[60..62].copy_from_slice(
            &(if spec.use_extended_shnum {
                0u16
            } else {
                total_sections as u16
            })
            .to_le_bytes(),
        );
        buf[62..64].copy_from_slice(
            &(if spec.use_extended_shnum {
                SHN_XINDEX
            } else {
                shstrndx as u16
            })
            .to_le_bytes(),
        );
        buf
    }

    #[test]
    fn unpadded_differing_length_runpath_shifts_offsets_yet_hashes_identically() {
        let short_runpath = b"/mantle/store/short/lib";
        let long_runpath = b"/mantle/store/much-longer-store-hash-prefix-0123456789abcdef/lib";
        let a = build_synthetic_elf(&SyntheticElfSpec {
            runpath: short_runpath,
            rpath: b"/rpath/a",
            build_id: &[0x11; 20],
            use_pt_dynamic: true,
            ..SyntheticElfSpec::default()
        });
        let b = build_synthetic_elf(&SyntheticElfSpec {
            runpath: long_runpath,
            rpath: b"/rpath/much-longer-rpath-value/lib",
            build_id: &[0x22; 16], // different length build-id too!
            use_pt_dynamic: true,
            ..SyntheticElfSpec::default()
        });

        assert_ne!(a.len(), b.len(), "unpadded runpaths must genuinely shift binary size and e_shoff");
        let id_a = compute_elf_dylib_id(&a);
        let id_b = compute_elf_dylib_id(&b);

        assert_eq!(id_a.kind, ElfDylibIdentityKind::Elf64LeCanonical);
        assert_eq!(id_b.kind, ElfDylibIdentityKind::Elf64LeCanonical);
        assert_eq!(id_a.digest_hex, id_b.digest_hex);
        assert_eq!(id_a.masked_runpath_bytes, short_runpath.len());
        assert_eq!(id_b.masked_runpath_bytes, long_runpath.len());
        assert_eq!(id_a.masked_build_id_bytes, 20);
        assert_eq!(id_b.masked_build_id_bytes, 16);
    }

    #[test]
    fn dynstr_suffix_tail_merging_preserves_needed_sensitivity_and_runpath_invariance() {
        let a = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libfoo.so",
            runpath: b"/mantle/store/x/libfoo.so",
            tail_merge_needed_into_runpath: true,
            use_pt_dynamic: true,
            ..SyntheticElfSpec::default()
        });
        let diff_runpath_prefix = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libfoo.so",
            runpath: b"/mantle/store/longer-prefix-9999/libfoo.so",
            tail_merge_needed_into_runpath: true,
            use_pt_dynamic: true,
            ..SyntheticElfSpec::default()
        });
        let diff_needed = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libbar.so",
            runpath: b"/mantle/store/x/libbar.so",
            tail_merge_needed_into_runpath: true,
            use_pt_dynamic: true,
            ..SyntheticElfSpec::default()
        });

        let id_a = compute_elf_dylib_id(&a);
        let id_prefix = compute_elf_dylib_id(&diff_runpath_prefix);
        let id_needed = compute_elf_dylib_id(&diff_needed);

        assert_eq!(id_a.kind, ElfDylibIdentityKind::Elf64LeCanonical);
        assert_eq!(id_a.digest_hex, id_prefix.digest_hex);
        assert_ne!(id_a.digest_hex, id_needed.digest_hex);
    }

    #[test]
    fn supports_extended_shnum_shstrndx_and_8byte_merged_notes() {
        let a = build_synthetic_elf(&SyntheticElfSpec {
            runpath: b"/mantle/store/a/lib",
            build_id: &[0xaa; 20],
            use_extended_shnum: true,
            note_align: 8,
            extra_note_desc: Some(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]),
            ..SyntheticElfSpec::default()
        });
        let b = build_synthetic_elf(&SyntheticElfSpec {
            runpath: b"/mantle/store/much-longer-b/lib",
            build_id: &[0xbb; 20],
            use_extended_shnum: false,
            note_align: 8,
            extra_note_desc: Some(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]),
            ..SyntheticElfSpec::default()
        });
        let diff_extra_note = build_synthetic_elf(&SyntheticElfSpec {
            runpath: b"/mantle/store/a/lib",
            build_id: &[0xaa; 20],
            use_extended_shnum: true,
            note_align: 8,
            extra_note_desc: Some(&[0xff, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]),
            ..SyntheticElfSpec::default()
        });

        let id_a = compute_elf_dylib_id(&a);
        let id_b = compute_elf_dylib_id(&b);
        let id_diff = compute_elf_dylib_id(&diff_extra_note);

        assert_eq!(id_a.kind, ElfDylibIdentityKind::Elf64LeCanonical);
        assert_eq!(id_a.digest_hex, id_b.digest_hex);
        assert_eq!(id_a.masked_build_id_bytes, 20);
        assert_ne!(id_a.digest_hex, id_diff.digest_hex);
    }

    #[test]
    fn text_needed_soname_symbol_and_policy_toggles_are_sensitive() {
        let base = build_synthetic_elf(&SyntheticElfSpec::default());
        let diff_text = build_synthetic_elf(&SyntheticElfSpec {
            text: b"\x55\x48\x89\xe5\x90",
            ..SyntheticElfSpec::default()
        });
        let diff_needed = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libm.so.6",
            ..SyntheticElfSpec::default()
        });
        let diff_soname = build_synthetic_elf(&SyntheticElfSpec {
            soname: b"libother_pm.so",
            ..SyntheticElfSpec::default()
        });
        let diff_symbol = build_synthetic_elf(&SyntheticElfSpec {
            exported_sym: b"__rustc_proc_macro_decls_other",
            ..SyntheticElfSpec::default()
        });
        let diff_build_id = build_synthetic_elf(&SyntheticElfSpec {
            build_id: &[0x99; 20],
            ..SyntheticElfSpec::default()
        });
        let diff_comment = build_synthetic_elf(&SyntheticElfSpec {
            comment: b"rustc 1.97.0\0",
            ..SyntheticElfSpec::default()
        });

        let id_base = compute_elf_dylib_id(&base);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_text).digest_hex);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_needed).digest_hex);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_soname).digest_hex);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_symbol).digest_hex);

        let keep_build_id = ElfDylibIdPolicy {
            strip_gnu_build_id: false,
            ..ElfDylibIdPolicy::default()
        };
        let id_keep_a = compute_elf_dylib_id_with_policy(&base, &keep_build_id);
        let id_keep_b = compute_elf_dylib_id_with_policy(&diff_build_id, &keep_build_id);
        assert_eq!(id_keep_a.masked_build_id_bytes, 0);
        assert_ne!(id_keep_a.digest_hex, id_keep_b.digest_hex);

        let strip_comment = ElfDylibIdPolicy {
            strip_comment: true,
            ..ElfDylibIdPolicy::default()
        };
        assert_eq!(
            compute_elf_dylib_id_with_policy(&base, &strip_comment).digest_hex,
            compute_elf_dylib_id_with_policy(&diff_comment, &strip_comment).digest_hex,
        );
    }

    #[test]
    fn malformed_and_truncated_inputs_fall_back_gracefully() {
        let valid = build_synthetic_elf(&SyntheticElfSpec::default());

        let mut bad_shoff = valid.clone();
        bad_shoff[40..48].copy_from_slice(&u64::MAX.to_le_bytes());

        let mut elf32 = valid.clone();
        elf32[4] = 1;

        let cases: &[&[u8]] = &[
            b"",
            b"\x7fELF",
            b"definitely not an elf binary",
            &valid[..32],
            &valid[..valid.len() - 7],
            &bad_shoff,
            &elf32,
        ];

        for case in cases {
            let expected = blake3::hash(case).to_hex().to_string();
            let id = compute_elf_dylib_id(case);
            assert_eq!(id.kind, ElfDylibIdentityKind::RawFallback(expected.clone()));
            assert_eq!(id.digest_hex, expected);
            assert_eq!(id.masked_runpath_bytes, 0);
            assert_eq!(id.masked_rpath_bytes, 0);
            assert_eq!(id.masked_build_id_bytes, 0);
        }
    }
}
