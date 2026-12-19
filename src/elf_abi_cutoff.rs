//! ELF64 `.dynsym` ABI-Level Early Cutoff (Frontier Pillar #3).
//!
//! Extracts the canonical dynamic ABI surface (`DT_SONAME` + exported `SHT_DYNSYM`
//! symbols) from ELF64 little-endian shared libraries and computes a domain-separated,
//! length-prefixed BLAKE3 digest (`mantle.elf-abi.v1`) that is invariant to internal
//! code offsets (`st_value`), non-exported `STB_LOCAL` symbols, debug sections, and
//! comments. Downstream rebuilds can be skipped whenever `abi_identical` is `true`
//! even when the raw shared-object bytes changed.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Domain separation tag for canonical ELF64 ABI surface digests.
pub const ELF_ABI_DIGEST_DOMAIN: &str = "mantle.elf-abi.v1";

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELF64_EHDR_SIZE: usize = 64;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_SYM_SIZE: usize = 24;
const ELF64_DYN_SIZE: usize = 16;

const SHT_DYNAMIC: u32 = 6;
const SHT_NOBITS: u32 = 8;
const SHT_DYNSYM: u32 = 11;

const DT_NULL: u64 = 0;
const DT_SONAME: u64 = 14;

const SHN_UNDEF: u16 = 0;

const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;

const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const STT_TLS: u8 = 6;
const STT_GNU_IFUNC: u8 = 10;

const MAX_SECTIONS: usize = 65_535;
const MAX_SYMBOLS: usize = 2_097_152;
const MAX_DYNAMIC_ENTRIES: usize = 16_384;

/// A single exported dynamic symbol from an ELF64 `.dynsym` table.
///
/// Intentionally omits `st_value` (internal code/data address offset) so that
/// internal implementation edits that preserve the ABI produce an identical
/// symbol descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct ExportedElfSymbol {
    pub name: String,
    pub sym_type: String,
    pub binding: String,
    pub size: u64,
}

/// Canonical dynamic ABI surface extracted from an ELF64 little-endian binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ElfAbiSurface {
    pub elf_path: PathBuf,
    pub soname: Option<String>,
    pub exported_symbols: Vec<ExportedElfSymbol>,
    pub abi_digest: String,
    pub raw_file_blake3: String,
}

/// Structured comparison between two ELF64 ABI surfaces for early-cutoff decisions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ElfAbiDiffReport {
    pub old_soname: Option<String>,
    pub new_soname: Option<String>,
    pub old_abi_digest: String,
    pub new_abi_digest: String,
    pub raw_bytes_changed: bool,
    pub abi_identical: bool,
    pub can_skip_downstream_rebuild: bool,
    pub added_symbols: Vec<String>,
    pub removed_symbols: Vec<String>,
    pub changed_symbols: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct Elf64SectionHeader {
    sh_type: u32,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_entsize: u64,
}

/// Read `elf_path` from disk and extract its canonical ELF64 `.dynsym` ABI surface.
pub fn extract_elf64_abi_surface(elf_path: &Path) -> Result<ElfAbiSurface, RunError> {
    let bytes = fs::read(elf_path).map_err(|err| {
        RunError::Internal(format!(
            "failed to read ELF64 file {}: {err}",
            elf_path.display()
        ))
    })?;
    extract_elf64_abi_surface_bytes(&bytes, elf_path)
}

/// Parse an ELF64 little-endian byte slice and extract its canonical `.dynsym` ABI surface.
pub fn extract_elf64_abi_surface_bytes(
    elf_bytes: &[u8],
    elf_path: &Path,
) -> Result<ElfAbiSurface, RunError> {
    validate_elf64_header(elf_bytes, elf_path)?;
    let sections = parse_section_headers(elf_bytes, elf_path)?;

    let soname = extract_soname(elf_bytes, &sections, elf_path)?;
    let mut exported_symbols = extract_exported_dynsym(elf_bytes, &sections, elf_path)?;
    exported_symbols.sort();
    exported_symbols.dedup();

    let abi_digest = compute_abi_digest(soname.as_deref(), &exported_symbols);
    let raw_file_blake3 = format!("blake3:{}", blake3::hash(elf_bytes).to_hex());

    Ok(ElfAbiSurface {
        elf_path: elf_path.to_path_buf(),
        soname,
        exported_symbols,
        abi_digest,
        raw_file_blake3,
    })
}

/// Extract ABI surfaces for `old_elf` and `new_elf` and compute an early-cutoff diff report.
pub fn diff_elf64_abi(old_elf: &Path, new_elf: &Path) -> Result<ElfAbiDiffReport, RunError> {
    let old_surface = extract_elf64_abi_surface(old_elf)?;
    let new_surface = extract_elf64_abi_surface(new_elf)?;
    Ok(diff_elf64_abi_surfaces(&old_surface, &new_surface))
}

/// Compare two previously extracted [`ElfAbiSurface`] values for downstream early cutoff.
#[must_use]
pub fn diff_elf64_abi_surfaces(old: &ElfAbiSurface, new: &ElfAbiSurface) -> ElfAbiDiffReport {
    let raw_bytes_changed = old.raw_file_blake3 != new.raw_file_blake3;
    let abi_identical = old.abi_digest == new.abi_digest;
    let can_skip_downstream_rebuild = abi_identical;

    let mut old_by_name: BTreeMap<&str, Vec<&ExportedElfSymbol>> = BTreeMap::new();
    for sym in &old.exported_symbols {
        old_by_name.entry(sym.name.as_str()).or_default().push(sym);
    }

    let mut new_by_name: BTreeMap<&str, Vec<&ExportedElfSymbol>> = BTreeMap::new();
    for sym in &new.exported_symbols {
        new_by_name.entry(sym.name.as_str()).or_default().push(sym);
    }

    let mut added_symbols = Vec::new();
    let mut removed_symbols = Vec::new();
    let mut changed_symbols = Vec::new();

    for (name, old_syms) in &old_by_name {
        match new_by_name.get(name) {
            None => removed_symbols.push((*name).to_owned()),
            Some(new_syms) if new_syms != old_syms => changed_symbols.push((*name).to_owned()),
            Some(_) => {}
        }
    }

    for name in new_by_name.keys() {
        if !old_by_name.contains_key(name) {
            added_symbols.push((*name).to_owned());
        }
    }

    ElfAbiDiffReport {
        old_soname: old.soname.clone(),
        new_soname: new.soname.clone(),
        old_abi_digest: old.abi_digest.clone(),
        new_abi_digest: new.abi_digest.clone(),
        raw_bytes_changed,
        abi_identical,
        can_skip_downstream_rebuild,
        added_symbols,
        removed_symbols,
        changed_symbols,
    }
}

fn validate_elf64_header(elf_bytes: &[u8], elf_path: &Path) -> Result<(), RunError> {
    if elf_bytes.len() < ELF64_EHDR_SIZE {
        return Err(RunError::Internal(format!(
            "ELF64 file {} is truncated ({} bytes < {ELF64_EHDR_SIZE})",
            elf_path.display(),
            elf_bytes.len()
        )));
    }
    if elf_bytes[0..4] != ELF_MAGIC {
        return Err(RunError::Internal(format!(
            "file {} is not an ELF binary (invalid magic)",
            elf_path.display()
        )));
    }
    if elf_bytes[4] != ELFCLASS64 {
        return Err(RunError::Internal(format!(
            "ELF file {} is not ELF64 (class={})",
            elf_path.display(),
            elf_bytes[4]
        )));
    }
    if elf_bytes[5] != ELFDATA2LSB {
        return Err(RunError::Internal(format!(
            "ELF64 file {} is not little-endian (data={})",
            elf_path.display(),
            elf_bytes[5]
        )));
    }
    Ok(())
}

fn parse_section_headers(
    elf_bytes: &[u8],
    elf_path: &Path,
) -> Result<Vec<Elf64SectionHeader>, RunError> {
    let e_shoff = read_u64_le(elf_bytes, 40, elf_path)?;
    let e_shentsize = usize::from(read_u16_le(elf_bytes, 58, elf_path)?);
    let raw_shnum = usize::from(read_u16_le(elf_bytes, 60, elf_path)?);

    if e_shoff == 0 {
        return Ok(Vec::new());
    }
    if e_shentsize < ELF64_SHDR_SIZE {
        return Err(RunError::Internal(format!(
            "ELF64 file {} has invalid e_shentsize={e_shentsize}",
            elf_path.display()
        )));
    }

    let shoff = usize::try_from(e_shoff).map_err(|_| {
        RunError::Internal(format!(
            "ELF64 file {} has out-of-range e_shoff={e_shoff}",
            elf_path.display()
        ))
    })?;

    let shnum = if raw_shnum == 0 {
        // Extended section numbering: section 0's sh_size stores the real count.
        let sh0_end = shoff.checked_add(e_shentsize).ok_or_else(|| {
            RunError::Internal(format!(
                "ELF64 file {} section header 0 offset overflow",
                elf_path.display()
            ))
        })?;
        if sh0_end > elf_bytes.len() {
            return Err(RunError::Internal(format!(
                "ELF64 file {} section header 0 out of bounds",
                elf_path.display()
            )));
        }
        let ext_num = read_u64_le(elf_bytes, shoff + 32, elf_path)?;
        usize::try_from(ext_num).map_err(|_| {
            RunError::Internal(format!(
                "ELF64 file {} has out-of-range extended shnum={ext_num}",
                elf_path.display()
            ))
        })?
    } else {
        raw_shnum
    };

    if shnum > MAX_SECTIONS {
        return Err(RunError::Internal(format!(
            "ELF64 file {} exceeds max section count ({shnum} > {MAX_SECTIONS})",
            elf_path.display()
        )));
    }

    let total_bytes = shnum.checked_mul(e_shentsize).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} section table size overflow",
            elf_path.display()
        ))
    })?;
    let table_end = shoff.checked_add(total_bytes).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} section table end overflow",
            elf_path.display()
        ))
    })?;
    if table_end > elf_bytes.len() {
        return Err(RunError::Internal(format!(
            "ELF64 file {} section header table extends past EOF ({table_end} > {})",
            elf_path.display(),
            elf_bytes.len()
        )));
    }

    let mut sections = Vec::with_capacity(shnum);
    for idx in 0..shnum {
        let base = shoff + idx * e_shentsize;
        sections.push(Elf64SectionHeader {
            sh_type: read_u32_le(elf_bytes, base + 4, elf_path)?,
            sh_offset: read_u64_le(elf_bytes, base + 24, elf_path)?,
            sh_size: read_u64_le(elf_bytes, base + 32, elf_path)?,
            sh_link: read_u32_le(elf_bytes, base + 40, elf_path)?,
            sh_entsize: read_u64_le(elf_bytes, base + 56, elf_path)?,
        });
    }

    Ok(sections)
}

fn section_slice<'a>(
    elf_bytes: &'a [u8],
    shdr: &Elf64SectionHeader,
    elf_path: &Path,
) -> Result<&'a [u8], RunError> {
    if shdr.sh_type == SHT_NOBITS {
        return Ok(&[]);
    }
    let start = usize::try_from(shdr.sh_offset).map_err(|_| {
        RunError::Internal(format!(
            "ELF64 file {} section offset overflow",
            elf_path.display()
        ))
    })?;
    let len = usize::try_from(shdr.sh_size).map_err(|_| {
        RunError::Internal(format!(
            "ELF64 file {} section size overflow",
            elf_path.display()
        ))
    })?;
    let end = start.checked_add(len).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} section range overflow",
            elf_path.display()
        ))
    })?;
    elf_bytes.get(start..end).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} section [{start}..{end}] out of bounds (len={})",
            elf_path.display(),
            elf_bytes.len()
        ))
    })
}

fn extract_soname(
    elf_bytes: &[u8],
    sections: &[Elf64SectionHeader],
    elf_path: &Path,
) -> Result<Option<String>, RunError> {
    let Some(dyn_shdr) = sections.iter().find(|sh| sh.sh_type == SHT_DYNAMIC) else {
        return Ok(None);
    };
    let strtab_idx = dyn_shdr.sh_link as usize;
    let Some(strtab_shdr) = sections.get(strtab_idx) else {
        return Ok(None);
    };

    let dyn_bytes = section_slice(elf_bytes, dyn_shdr, elf_path)?;
    let strtab_bytes = section_slice(elf_bytes, strtab_shdr, elf_path)?;

    let entsize = if dyn_shdr.sh_entsize == 0 {
        ELF64_DYN_SIZE
    } else {
        usize::try_from(dyn_shdr.sh_entsize).map_err(|_| {
            RunError::Internal(format!(
                "ELF64 file {} invalid dynamic entsize",
                elf_path.display()
            ))
        })?
    };
    if entsize < ELF64_DYN_SIZE {
        return Err(RunError::Internal(format!(
            "ELF64 file {} dynamic entsize too small ({entsize})",
            elf_path.display()
        )));
    }

    let entry_count = (dyn_bytes.len() / entsize).min(MAX_DYNAMIC_ENTRIES);
    for idx in 0..entry_count {
        let base = idx * entsize;
        let d_tag = read_u64_le(dyn_bytes, base, elf_path)?;
        if d_tag == DT_NULL {
            break;
        }
        if d_tag == DT_SONAME {
            let d_val = read_u64_le(dyn_bytes, base + 8, elf_path)?;
            let offset = usize::try_from(d_val).map_err(|_| {
                RunError::Internal(format!(
                    "ELF64 file {} DT_SONAME offset overflow",
                    elf_path.display()
                ))
            })?;
            let name = read_c_string(strtab_bytes, offset, elf_path)?;
            if !name.is_empty() {
                return Ok(Some(name));
            }
        }
    }

    Ok(None)
}

fn extract_exported_dynsym(
    elf_bytes: &[u8],
    sections: &[Elf64SectionHeader],
    elf_path: &Path,
) -> Result<Vec<ExportedElfSymbol>, RunError> {
    let Some(dynsym_shdr) = sections.iter().find(|sh| sh.sh_type == SHT_DYNSYM) else {
        return Ok(Vec::new());
    };
    let strtab_idx = dynsym_shdr.sh_link as usize;
    let strtab_shdr = sections.get(strtab_idx).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} SHT_DYNSYM sh_link={strtab_idx} out of range",
            elf_path.display()
        ))
    })?;

    let dynsym_bytes = section_slice(elf_bytes, dynsym_shdr, elf_path)?;
    let dynstr_bytes = section_slice(elf_bytes, strtab_shdr, elf_path)?;

    let entsize = if dynsym_shdr.sh_entsize == 0 {
        ELF64_SYM_SIZE
    } else {
        usize::try_from(dynsym_shdr.sh_entsize).map_err(|_| {
            RunError::Internal(format!(
                "ELF64 file {} invalid dynsym entsize",
                elf_path.display()
            ))
        })?
    };
    if entsize < ELF64_SYM_SIZE {
        return Err(RunError::Internal(format!(
            "ELF64 file {} dynsym entsize too small ({entsize})",
            elf_path.display()
        )));
    }

    let sym_count = dynsym_bytes.len() / entsize;
    if sym_count > MAX_SYMBOLS {
        return Err(RunError::Internal(format!(
            "ELF64 file {} exceeds max dynamic symbol count ({sym_count} > {MAX_SYMBOLS})",
            elf_path.display()
        )));
    }

    let mut symbols = Vec::new();
    for idx in 0..sym_count {
        let base = idx * entsize;
        let st_name = read_u32_le(dynsym_bytes, base, elf_path)? as usize;
        let st_info = dynsym_bytes[base + 4];
        let st_shndx = read_u16_le(dynsym_bytes, base + 6, elf_path)?;
        // Intentionally ignore st_value (base + 8..base + 16) for ABI early cutoff.
        let st_size = read_u64_le(dynsym_bytes, base + 16, elf_path)?;

        if st_shndx == SHN_UNDEF {
            continue;
        }

        let bind = st_info >> 4;
        let binding = match bind {
            STB_GLOBAL => "GLOBAL",
            STB_WEAK => "WEAK",
            _ => continue,
        };

        let name = read_c_string(dynstr_bytes, st_name, elf_path)?;
        if name.is_empty() {
            continue;
        }

        let raw_type = st_info & 0x0f;
        let sym_type = match raw_type {
            STT_FUNC => "FUNC",
            STT_OBJECT => "OBJECT",
            STT_TLS => "TLS",
            STT_GNU_IFUNC => "IFUNC",
            _ => "OTHER",
        };

        // Only data symbols (OBJECT/TLS) expose st_size as part of the dynamic ABI
        // (e.g. R_X86_64_COPY relocations). Function code length (FUNC/IFUNC) is an
        // internal implementation detail and must not cause false ABI invalidations.
        let abi_size = if matches!(raw_type, STT_FUNC | STT_GNU_IFUNC) {
            0
        } else {
            st_size
        };

        symbols.push(ExportedElfSymbol {
            name,
            sym_type: sym_type.to_owned(),
            binding: binding.to_owned(),
            size: abi_size,
        });
    }

    Ok(symbols)
}

fn compute_abi_digest(soname: Option<&str>, sorted_symbols: &[ExportedElfSymbol]) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, ELF_ABI_DIGEST_DOMAIN);

    feed_str(&mut hasher, "soname");
    match soname {
        None => {
            hasher.update(&[0u8]);
        }
        Some(value) => {
            hasher.update(&[1u8]);
            feed_str(&mut hasher, value);
        }
    }

    feed_str(&mut hasher, "exported_symbols");
    let count = u64::try_from(sorted_symbols.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());

    for sym in sorted_symbols {
        feed_str(&mut hasher, &sym.name);
        feed_str(&mut hasher, &sym.sym_type);
        feed_str(&mut hasher, &sym.binding);
        hasher.update(&sym.size.to_le_bytes());
    }

    format!("blake3:{}", hasher.finalize().to_hex())
}

fn feed_str(hasher: &mut blake3::Hasher, value: &str) {
    let bytes = value.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn read_c_string(strtab: &[u8], offset: usize, elf_path: &Path) -> Result<String, RunError> {
    let tail = strtab.get(offset..).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} string table offset {offset} out of bounds (len={})",
            elf_path.display(),
            strtab.len()
        ))
    })?;
    let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    Ok(String::from_utf8_lossy(&tail[..nul_pos]).into_owned())
}

fn read_u16_le(bytes: &[u8], offset: usize, elf_path: &Path) -> Result<u16, RunError> {
    let slice = bytes.get(offset..offset + 2).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} truncated u16 at offset {offset}",
            elf_path.display()
        ))
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize, elf_path: &Path) -> Result<u32, RunError> {
    let slice = bytes.get(offset..offset + 4).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} truncated u32 at offset {offset}",
            elf_path.display()
        ))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize, elf_path: &Path) -> Result<u64, RunError> {
    let slice = bytes.get(offset..offset + 8).ok_or_else(|| {
        RunError::Internal(format!(
            "ELF64 file {} truncated u64 at offset {offset}",
            elf_path.display()
        ))
    })?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SynthSym<'a> {
        name: &'a str,
        bind: u8,
        sym_type: u8,
        shndx: u16,
        value: u64,
        size: u64,
    }

    fn build_synthetic_elf64_so(
        soname: Option<&str>,
        text_bytes: &[u8],
        comment_bytes: &[u8],
        symbols: &[SynthSym<'_>],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; ELF64_EHDR_SIZE];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[52..54].copy_from_slice(&(ELF64_EHDR_SIZE as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&(ELF64_SHDR_SIZE as u16).to_le_bytes());

        // Section 1: .text (SHT_PROGBITS = 1)
        let text_off = buf.len();
        buf.extend_from_slice(text_bytes);
        let text_size = text_bytes.len();

        // Section 2: .dynstr (SHT_STRTAB = 3)
        let dynstr_off = buf.len();
        let mut dynstr = vec![0u8]; // index 0 is empty string
        let soname_idx = soname.map(|s| {
            let idx = dynstr.len();
            dynstr.extend_from_slice(s.as_bytes());
            dynstr.push(0);
            idx as u64
        });
        let mut sym_name_offsets = Vec::with_capacity(symbols.len());
        for sym in symbols {
            let idx = dynstr.len();
            dynstr.extend_from_slice(sym.name.as_bytes());
            dynstr.push(0);
            sym_name_offsets.push(idx as u32);
        }
        buf.extend_from_slice(&dynstr);
        let dynstr_size = dynstr.len();

        // Align to 8 bytes for .dynsym
        while buf.len() % 8 != 0 {
            buf.push(0);
        }

        // Section 3: .dynsym (SHT_DYNSYM = 11, sh_link = 2)
        let dynsym_off = buf.len();
        // Null symbol at index 0
        buf.extend_from_slice(&[0u8; ELF64_SYM_SIZE]);
        for (sym, &name_off) in symbols.iter().zip(sym_name_offsets.iter()) {
            let mut entry = [0u8; ELF64_SYM_SIZE];
            entry[0..4].copy_from_slice(&name_off.to_le_bytes());
            entry[4] = (sym.bind << 4) | (sym.sym_type & 0x0f);
            entry[5] = 0; // STV_DEFAULT
            entry[6..8].copy_from_slice(&sym.shndx.to_le_bytes());
            entry[8..16].copy_from_slice(&sym.value.to_le_bytes());
            entry[16..24].copy_from_slice(&sym.size.to_le_bytes());
            buf.extend_from_slice(&entry);
        }
        let dynsym_size = buf.len() - dynsym_off;

        // Section 4: .dynamic (SHT_DYNAMIC = 6, sh_link = 2)
        let dynamic_off = buf.len();
        if let Some(idx) = soname_idx {
            buf.extend_from_slice(&DT_SONAME.to_le_bytes());
            buf.extend_from_slice(&idx.to_le_bytes());
        }
        buf.extend_from_slice(&DT_NULL.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        let dynamic_size = buf.len() - dynamic_off;

        // Section 5: .comment (SHT_PROGBITS = 1)
        let comment_off = buf.len();
        buf.extend_from_slice(comment_bytes);
        let comment_size = comment_bytes.len();

        while buf.len() % 8 != 0 {
            buf.push(0);
        }

        // Section Header Table (6 sections: NULL, .text, .dynstr, .dynsym, .dynamic, .comment)
        let shoff = buf.len() as u64;
        let shnum: u16 = 6;
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[60..62].copy_from_slice(&shnum.to_le_bytes());

        let push_shdr = |out: &mut Vec<u8>,
                         sh_type: u32,
                         sh_offset: usize,
                         sh_size: usize,
                         sh_link: u32,
                         sh_entsize: usize| {
            let mut sh = [0u8; ELF64_SHDR_SIZE];
            sh[4..8].copy_from_slice(&sh_type.to_le_bytes());
            sh[24..32].copy_from_slice(&(sh_offset as u64).to_le_bytes());
            sh[32..40].copy_from_slice(&(sh_size as u64).to_le_bytes());
            sh[40..44].copy_from_slice(&sh_link.to_le_bytes());
            sh[56..64].copy_from_slice(&(sh_entsize as u64).to_le_bytes());
            out.extend_from_slice(&sh);
        };

        push_shdr(&mut buf, 0, 0, 0, 0, 0); // 0: SHT_NULL
        push_shdr(&mut buf, 1, text_off, text_size, 0, 0); // 1: .text
        push_shdr(&mut buf, 3, dynstr_off, dynstr_size, 0, 0); // 2: .dynstr
        push_shdr(&mut buf, SHT_DYNSYM, dynsym_off, dynsym_size, 2, ELF64_SYM_SIZE); // 3: .dynsym
        push_shdr(&mut buf, SHT_DYNAMIC, dynamic_off, dynamic_size, 2, ELF64_DYN_SIZE); // 4: .dynamic
        push_shdr(&mut buf, 1, comment_off, comment_size, 0, 0); // 5: .comment

        buf
    }

    fn find_system_libc_path() -> Option<PathBuf> {
        let maps = fs::read_to_string("/proc/self/maps").ok()?;
        for line in maps.lines() {
            if let Some(path_str) = line.split_whitespace().last()
                && path_str.starts_with('/')
                && (path_str.contains("/libc.so.6") || path_str.contains("/libc-"))
            {
                let p = PathBuf::from(path_str);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }

    #[test]
    fn real_system_shared_library_extracts_deterministic_abi_surface() {
        let libc_path = find_system_libc_path()
            .expect("expected mapped system libc.so.6 in /proc/self/maps on Linux");

        let surface_a = extract_elf64_abi_surface(&libc_path).expect("extract libc ABI surface");
        let surface_b = extract_elf64_abi_surface(&libc_path).expect("re-extract libc ABI surface");

        assert_eq!(surface_a, surface_b);
        assert!(
            surface_a.exported_symbols.len() >= 200,
            "expected hundreds of real exported symbols in {}, got {}",
            libc_path.display(),
            surface_a.exported_symbols.len()
        );
        assert!(surface_a.abi_digest.starts_with("blake3:"));
        assert_eq!(surface_a.abi_digest.len(), "blake3:".len() + 64);
        assert!(surface_a.raw_file_blake3.starts_with("blake3:"));
        assert!(
            surface_a.exported_symbols.iter().any(|s| s.name == "malloc"),
            "expected malloc in libc exported symbols"
        );
        assert!(
            surface_a.soname.as_deref().is_some_and(|s| s.contains("libc.so")),
            "expected libc soname, got {:?}",
            surface_a.soname
        );

        let diff = diff_elf64_abi(&libc_path, &libc_path).expect("self-diff libc");
        assert!(!diff.raw_bytes_changed);
        assert!(diff.abi_identical);
        assert!(diff.can_skip_downstream_rebuild);
        assert!(diff.added_symbols.is_empty());
        assert!(diff.removed_symbols.is_empty());
        assert!(diff.changed_symbols.is_empty());
    }

    #[test]
    fn internal_code_and_offset_changes_preserve_abi_and_allow_early_cutoff() {
        let so_v1 = build_synthetic_elf64_so(
            Some("libmantle_demo.so.1"),
            &[0x90, 0x90, 0xc3, 0x90],
            b"GCC: (Mantle) 14.2.0 build-1",
            &[
                SynthSym {
                    name: "internal_helper",
                    bind: 0, // STB_LOCAL (must be ignored)
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1000,
                    size: 16,
                },
                SynthSym {
                    name: "imported_printf",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: SHN_UNDEF, // undefined import (must be ignored)
                    value: 0,
                    size: 0,
                },
                SynthSym {
                    name: "foo",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1100,
                    size: 48,
                },
                SynthSym {
                    name: "bar",
                    bind: STB_WEAK,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x2000,
                    size: 8,
                },
            ],
        );

        // Rebuild with different machine code bytes, shifted st_value offsets,
        // different STB_LOCAL helper, and different .comment section, but identical exported ABI.
        let so_v2 = build_synthetic_elf64_so(
            Some("libmantle_demo.so.1"),
            &[0x48, 0x89, 0xe5, 0x5d, 0xc3, 0x0f, 0x1f, 0x00],
            b"GCC: (Mantle) 14.2.0 build-2-with-different-comments",
            &[
                SynthSym {
                    name: "internal_helper_renamed",
                    bind: 0, // STB_LOCAL
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1040,
                    size: 64,
                },
                SynthSym {
                    name: "bar",
                    bind: STB_WEAK,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x4500, // shifted offset!
                    size: 8,
                },
                SynthSym {
                    name: "foo",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x3300, // shifted offset!
                    size: 48,
                },
            ],
        );

        let surface_v1 =
            extract_elf64_abi_surface_bytes(&so_v1, Path::new("v1/libmantle_demo.so.1"))
                .expect("extract v1");
        let surface_v2 =
            extract_elf64_abi_surface_bytes(&so_v2, Path::new("v2/libmantle_demo.so.1"))
                .expect("extract v2");

        assert_eq!(surface_v1.exported_symbols.len(), 2);
        assert_eq!(surface_v1.exported_symbols[0].name, "bar");
        assert_eq!(surface_v1.exported_symbols[1].name, "foo");

        let report = diff_elf64_abi_surfaces(&surface_v1, &surface_v2);
        assert!(report.raw_bytes_changed);
        assert!(report.abi_identical);
        assert!(report.can_skip_downstream_rebuild);
        assert!(report.added_symbols.is_empty());
        assert!(report.removed_symbols.is_empty());
        assert!(report.changed_symbols.is_empty());
    }

    #[test]
    fn removing_or_mutating_exported_symbol_invalidates_early_cutoff() {
        let base_so = build_synthetic_elf64_so(
            Some("libmantle_demo.so.1"),
            &[0x90, 0xc3],
            b"v1",
            &[
                SynthSym {
                    name: "foo",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1000,
                    size: 32,
                },
                SynthSym {
                    name: "bar",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1040,
                    size: 16,
                },
            ],
        );

        // Remove `bar`, change `foo` from FUNC -> OBJECT, and add `baz`.
        let broken_so = build_synthetic_elf64_so(
            Some("libmantle_demo.so.1"),
            &[0x90, 0xc3],
            b"v2",
            &[
                SynthSym {
                    name: "foo",
                    bind: STB_GLOBAL,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x1000,
                    size: 32,
                },
                SynthSym {
                    name: "baz",
                    bind: STB_GLOBAL,
                    sym_type: STT_TLS,
                    shndx: 1,
                    value: 0x1080,
                    size: 8,
                },
            ],
        );

        let old_surface =
            extract_elf64_abi_surface_bytes(&base_so, Path::new("base.so")).expect("base");
        let new_surface =
            extract_elf64_abi_surface_bytes(&broken_so, Path::new("broken.so")).expect("broken");

        let report = diff_elf64_abi_surfaces(&old_surface, &new_surface);
        assert!(report.raw_bytes_changed);
        assert!(!report.abi_identical);
        assert!(!report.can_skip_downstream_rebuild);
        assert_eq!(report.removed_symbols, vec!["bar".to_owned()]);
        assert_eq!(report.changed_symbols, vec!["foo".to_owned()]);
        assert_eq!(report.added_symbols, vec!["baz".to_owned()]);
    }

    #[test]
    fn rejects_non_elf_or_truncated_inputs() {
        let err = extract_elf64_abi_surface_bytes(b"not an elf", Path::new("bad.bin"))
            .expect_err("truncated input must fail");
        assert!(err.message().contains("truncated"));

        let mut bad_magic = vec![0u8; 64];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        let err = extract_elf64_abi_surface_bytes(&bad_magic, Path::new("bad.bin"))
            .expect_err("bad magic must fail");
        assert!(err.message().contains("invalid magic"));
    }

    #[test]
    fn func_code_size_change_preserves_abi_but_object_size_change_invalidates() {
        let base = build_synthetic_elf64_so(
            Some("libcore.so.1"),
            &[0x90, 0xc3],
            b"v1",
            &[
                SynthSym {
                    name: "core_fn",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1000,
                    size: 16,
                },
                SynthSym {
                    name: "core_table",
                    bind: STB_GLOBAL,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x2000,
                    size: 64,
                },
            ],
        );
        let longer_fn = build_synthetic_elf64_so(
            Some("libcore.so.1"),
            &[0x90, 0x90, 0x90, 0xc3],
            b"v2",
            &[
                SynthSym {
                    name: "core_fn",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1040,
                    size: 128,
                },
                SynthSym {
                    name: "core_table",
                    bind: STB_GLOBAL,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x2000,
                    size: 64,
                },
            ],
        );
        let bigger_obj = build_synthetic_elf64_so(
            Some("libcore.so.1"),
            &[0x90, 0xc3],
            b"v3",
            &[
                SynthSym {
                    name: "core_fn",
                    bind: STB_GLOBAL,
                    sym_type: STT_FUNC,
                    shndx: 1,
                    value: 0x1000,
                    size: 16,
                },
                SynthSym {
                    name: "core_table",
                    bind: STB_GLOBAL,
                    sym_type: STT_OBJECT,
                    shndx: 1,
                    value: 0x2000,
                    size: 128,
                },
            ],
        );

        let s_base = extract_elf64_abi_surface_bytes(&base, Path::new("libcore.so")).expect("base");
        let s_longer_fn =
            extract_elf64_abi_surface_bytes(&longer_fn, Path::new("libcore.so")).expect("longer_fn");
        let s_bigger_obj =
            extract_elf64_abi_surface_bytes(&bigger_obj, Path::new("libcore.so")).expect("bigger_obj");

        let fn_diff = diff_elf64_abi_surfaces(&s_base, &s_longer_fn);
        assert!(fn_diff.raw_bytes_changed);
        assert!(fn_diff.abi_identical);
        assert!(fn_diff.can_skip_downstream_rebuild);

        let obj_diff = diff_elf64_abi_surfaces(&s_base, &s_bigger_obj);
        assert!(!obj_diff.abi_identical);
        assert!(!obj_diff.can_skip_downstream_rebuild);
        assert_eq!(obj_diff.changed_symbols, vec!["core_table".to_owned()]);
    }
}
