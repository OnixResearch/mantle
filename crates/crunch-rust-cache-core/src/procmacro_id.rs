#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` RUNPATH/RPATH- and build-ID-invariant canonical
//! identity hasher for ELF64 little-endian dynamic objects (such as Rust
//! proc-macro shared libraries `libserde_derive-*.so`).
//!
//! Linkers embed store- or workspace-specific `DT_RUNPATH` / `DT_RPATH` paths
//! inside `.dynstr` and non-deterministic `NT_GNU_BUILD_ID` descriptors inside
//! `SHT_NOTE` sections. Those bytes do not change the runtime behavior of a
//! proc-macro plugin once loaded, yet they defeat content-addressed cache keys
//! across machines or store prefixes.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It strictly validates the ELF64-LE file header, section header
//! table, `SHT_DYNAMIC` / `.dynstr` linkage, and `SHT_NOTE` records using
//! checked arithmetic and bounded loops. Any truncated, malformed, or non-ELF
//! input falls back cleanly to [`ElfDylibIdentityKind::RawFallback`] without
//! ever panicking.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

/// Standard 4-byte ELF magic (`\x7fELF`).
pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// Fixed byte width of an ELF64 file header (`Elf64_Ehdr`).
pub const ELF64_EHDR_BYTES: usize = 64;

/// Fixed byte width of an ELF64 section header (`Elf64_Shdr`).
pub const ELF64_SHDR_BYTES: usize = 64;

/// Fixed byte width of an ELF64 dynamic table entry (`Elf64_Dyn`).
pub const ELF64_DYN_BYTES: usize = 16;

/// Fixed byte width of an ELF note header (`Elf64_Nhdr`).
pub const ELF_NHDR_BYTES: usize = 12;

/// Maximum section headers accepted during ELF64-LE inspection.
pub const MAX_ELF_SECTIONS: usize = 65_535;

/// Maximum `Elf64_Dyn` entries inspected per `SHT_DYNAMIC` section.
pub const MAX_DYNAMIC_ENTRIES: usize = 16_384;

/// Maximum note records inspected per `SHT_NOTE` section.
pub const MAX_ELF_NOTES_PER_SECTION: usize = 64;

const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_VERSION_CURRENT: u8 = 1;

const SHT_NULL: u32 = 0;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;

const DT_NULL: i64 = 0;
const DT_RPATH: i64 = 15;
const DT_RUNPATH: i64 = 29;

const NT_GNU_BUILD_ID: u32 = 3;
const GNU_NOTE_NAME: &[u8] = b"GNU\0";
const COMMENT_SECTION_NAME: &[u8] = b".comment";

const ELF_DYLIB_CANONICAL_DOMAIN: &[u8] = b"mantle.procmacro.elf64-le.v1\0";
const FRAME_TAG_LITERAL: u8 = 0x01;
const FRAME_TAG_MASKED: u8 = 0x02;

/// Policy controlling which non-semantic metadata spans are masked while
/// computing a canonical ELF64-LE dynamic-object identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfDylibIdPolicy {
    /// Mask NUL-terminated `DT_RUNPATH` string spans in `.dynstr`.
    pub strip_runpath: bool,
    /// Mask NUL-terminated `DT_RPATH` string spans in `.dynstr`.
    pub strip_rpath: bool,
    /// Mask `NT_GNU_BUILD_ID` descriptor bytes in `SHT_NOTE` sections.
    pub strip_gnu_build_id: bool,
    /// Mask `.comment` section payload bytes when present.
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
    /// Valid ELF64 little-endian object hashed canonically with configured
    /// metadata spans replaced by fixed sentinel tags.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum MaskKind {
    Runpath = 1,
    Rpath = 2,
    GnuBuildId = 3,
    Comment = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MaskedSpan {
    start: usize,
    end: usize,
    kind: MaskKind,
}

#[derive(Debug, Clone, Copy)]
struct SectionHeader {
    sh_name: u32,
    sh_type: u32,
    file_start: usize,
    file_end: usize,
    sh_link: u32,
    sh_addralign: u64,
    sh_entsize: u64,
}

/// Compute the canonical ELF64-LE dynamic-object identity using the default
/// [`ElfDylibIdPolicy`] (masks `DT_RUNPATH`, `DT_RPATH`, and GNU build-ID).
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

    let e_shoff = usize::try_from(read_u64_le(bytes, 40)?).ok()?;
    let e_shentsize = usize::from(read_u16_le(bytes, 58)?);
    let e_shnum = usize::from(read_u16_le(bytes, 60)?);
    let e_shstrndx = usize::from(read_u16_le(bytes, 62)?);

    if e_shoff < ELF64_EHDR_BYTES || e_shentsize != ELF64_SHDR_BYTES {
        return None;
    }
    if e_shnum == 0 || e_shnum > MAX_ELF_SECTIONS {
        return None;
    }
    if e_shstrndx >= e_shnum {
        return None;
    }

    let sh_table_bytes = e_shnum.checked_mul(ELF64_SHDR_BYTES)?;
    let sh_table_end = e_shoff.checked_add(sh_table_bytes)?;
    if sh_table_end > bytes.len() {
        return None;
    }

    let mut sections = Vec::with_capacity(e_shnum);
    for section_index in 0..e_shnum {
        let shdr = parse_section_header(bytes, e_shoff, section_index)?;
        sections.push(shdr);
    }

    let shstrtab = if e_shstrndx != 0 {
        let sec = sections.get(e_shstrndx)?;
        if sec.sh_type != SHT_STRTAB {
            return None;
        }
        Some(bytes.get(sec.file_start..sec.file_end)?)
    } else {
        None
    };

    let mut spans = Vec::new();
    for section in &sections {
        if section.sh_type == SHT_DYNAMIC && (policy.strip_runpath || policy.strip_rpath) {
            collect_dynamic_path_spans(bytes, &sections, *section, policy, &mut spans)?;
        }
        if section.sh_type == SHT_NOTE && policy.strip_gnu_build_id {
            collect_gnu_build_id_spans(bytes, *section, &mut spans)?;
        }
        if policy.strip_comment
            && section.sh_type != SHT_NULL
            && section.sh_type != SHT_NOBITS
            && section.file_start < section.file_end
            && let Some(strtab) = shstrtab
            && read_c_string(strtab, section.sh_name as usize) == Some(COMMENT_SECTION_NAME)
        {
            spans.push(MaskedSpan {
                start: section.file_start,
                end: section.file_end,
                kind: MaskKind::Comment,
            });
        }
    }

    let normalized_spans = normalize_disjoint_spans(spans)?;

    let mut masked_runpath_bytes = 0usize;
    let mut masked_rpath_bytes = 0usize;
    let mut masked_build_id_bytes = 0usize;
    for span in &normalized_spans {
        let len = span.end.checked_sub(span.start)?;
        match span.kind {
            MaskKind::Runpath => masked_runpath_bytes = masked_runpath_bytes.checked_add(len)?,
            MaskKind::Rpath => masked_rpath_bytes = masked_rpath_bytes.checked_add(len)?,
            MaskKind::GnuBuildId => masked_build_id_bytes = masked_build_id_bytes.checked_add(len)?,
            MaskKind::Comment => {}
        }
    }

    let digest_hex = hash_canonical_elf(bytes, &normalized_spans);
    Some(ElfDylibIdentity {
        kind: ElfDylibIdentityKind::Elf64LeCanonical,
        digest_hex,
        masked_runpath_bytes,
        masked_rpath_bytes,
        masked_build_id_bytes,
    })
}

fn parse_section_header(bytes: &[u8], shoff: usize, index: usize) -> Option<SectionHeader> {
    let hdr_offset = shoff.checked_add(index.checked_mul(ELF64_SHDR_BYTES)?)?;
    let sh_name = read_u32_le(bytes, hdr_offset)?;
    let sh_type = read_u32_le(bytes, hdr_offset.checked_add(4)?)?;
    let sh_offset = read_u64_le(bytes, hdr_offset.checked_add(24)?)?;
    let sh_size = read_u64_le(bytes, hdr_offset.checked_add(32)?)?;
    let sh_link = read_u32_le(bytes, hdr_offset.checked_add(40)?)?;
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
        file_start,
        file_end,
        sh_link,
        sh_addralign,
        sh_entsize,
    })
}

fn collect_dynamic_path_spans(
    bytes: &[u8],
    sections: &[SectionHeader],
    dynamic_sec: SectionHeader,
    policy: &ElfDylibIdPolicy,
    spans: &mut Vec<MaskedSpan>,
) -> Option<()> {
    let sec_len = dynamic_sec.file_end.checked_sub(dynamic_sec.file_start)?;
    if !sec_len.is_multiple_of(ELF64_DYN_BYTES) {
        return None;
    }
    if dynamic_sec.sh_entsize != 0 && dynamic_sec.sh_entsize != ELF64_DYN_BYTES as u64 {
        return None;
    }

    let dynstr_sec = sections.get(usize::try_from(dynamic_sec.sh_link).ok()?)?;
    if dynstr_sec.sh_type != SHT_STRTAB {
        return None;
    }
    let dynstr = bytes.get(dynstr_sec.file_start..dynstr_sec.file_end)?;

    let entry_count = sec_len / ELF64_DYN_BYTES;
    if entry_count > MAX_DYNAMIC_ENTRIES {
        return None;
    }

    for entry_index in 0..entry_count {
        let entry_offset = dynamic_sec.file_start.checked_add(entry_index.checked_mul(ELF64_DYN_BYTES)?)?;
        let d_tag = read_i64_le(bytes, entry_offset)?;
        let d_val = read_u64_le(bytes, entry_offset.checked_add(8)?)?;

        if d_tag == DT_NULL {
            break;
        }

        let mask_kind = match d_tag {
            DT_RUNPATH if policy.strip_runpath => MaskKind::Runpath,
            DT_RPATH if policy.strip_rpath => MaskKind::Rpath,
            _ => continue,
        };

        let str_offset = usize::try_from(d_val).ok()?;
        if str_offset == 0 && dynstr.first() == Some(&0) {
            continue;
        }

        let (rel_start, rel_end) = find_nul_padded_string_span(dynstr, str_offset)?;
        let file_start = dynstr_sec.file_start.checked_add(rel_start)?;
        let file_end = dynstr_sec.file_start.checked_add(rel_end)?;
        spans.push(MaskedSpan {
            start: file_start,
            end: file_end,
            kind: mask_kind,
        });
    }

    Some(())
}

/// Locate a NUL-terminated string in `.dynstr` at `start`, extending across
/// any contiguous trailing NUL padding bytes before the next non-NUL string
/// entry or the end of `.dynstr`.
///
/// Absorbing trailing NUL padding ensures that two builds placing different
/// path lengths inside the same padded `.dynstr` slot hash to the exact same
/// canonical identity.
fn find_nul_padded_string_span(strtab: &[u8], start: usize) -> Option<(usize, usize)> {
    if start >= strtab.len() {
        return None;
    }
    let tail = strtab.get(start..)?;
    let nul_rel = tail.iter().position(|&b| b == 0)?;
    let mut end = start.checked_add(nul_rel)?.checked_add(1)?;
    while let Some(&0) = strtab.get(end) {
        end = end.checked_add(1)?;
    }
    Some((start, end))
}

fn collect_gnu_build_id_spans(bytes: &[u8], note_sec: SectionHeader, spans: &mut Vec<MaskedSpan>) -> Option<()> {
    let data = bytes.get(note_sec.file_start..note_sec.file_end)?;
    let note_align = match note_sec.sh_addralign {
        0 | 1 | 4 => 4usize,
        8 => 8usize,
        _ => return None,
    };

    let mut offset = 0usize;
    let mut note_count = 0usize;
    while offset < data.len() {
        if note_count >= MAX_ELF_NOTES_PER_SECTION {
            return None;
        }
        note_count = note_count.checked_add(1)?;

        let namesz = usize::try_from(read_u32_le(data, offset)?).ok()?;
        let descsz = usize::try_from(read_u32_le(data, offset.checked_add(4)?)?).ok()?;
        let note_type = read_u32_le(data, offset.checked_add(8)?)?;

        let name_start = offset.checked_add(ELF_NHDR_BYTES)?;
        let name_end = name_start.checked_add(namesz)?;
        let name = data.get(name_start..name_end)?;

        let desc_start = align_up(name_end, note_align)?;
        let desc_end = desc_start.checked_add(descsz)?;
        if desc_end > data.len() {
            return None;
        }

        if note_type == NT_GNU_BUILD_ID && name == GNU_NOTE_NAME && descsz > 0 {
            let file_start = note_sec.file_start.checked_add(desc_start)?;
            let file_end = note_sec.file_start.checked_add(desc_end)?;
            spans.push(MaskedSpan {
                start: file_start,
                end: file_end,
                kind: MaskKind::GnuBuildId,
            });
        }

        offset = align_up(desc_end, note_align)?;
        if offset > data.len() {
            return None;
        }
    }

    Some(())
}

fn normalize_disjoint_spans(mut spans: Vec<MaskedSpan>) -> Option<Vec<MaskedSpan>> {
    spans.sort_by_key(|s| (s.start, s.end, s.kind));
    let mut out: Vec<MaskedSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.start >= span.end {
            continue;
        }
        if let Some(prev) = out.last() {
            if prev.start == span.start && prev.end == span.end {
                // Identical span referenced twice (e.g. duplicated dynamic tag): keep deterministic first.
                continue;
            }
            if prev.end > span.start {
                // Overlapping non-identical spans indicate malformed ELF metadata.
                return None;
            }
        }
        out.push(span);
    }
    Some(out)
}

fn hash_canonical_elf(bytes: &[u8], spans: &[MaskedSpan]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ELF_DYLIB_CANONICAL_DOMAIN);

    let mut cursor = 0usize;
    for span in spans {
        if cursor < span.start
            && let Some(chunk) = bytes.get(cursor..span.start)
        {
            hash_literal_chunk(&mut hasher, chunk);
        }
        hasher.update(&[FRAME_TAG_MASKED, span.kind as u8]);
        cursor = span.end;
    }
    if cursor < bytes.len()
        && let Some(tail) = bytes.get(cursor..)
    {
        hash_literal_chunk(&mut hasher, tail);
    }

    hasher.finalize().to_hex().to_string()
}

fn hash_literal_chunk(hasher: &mut blake3::Hasher, chunk: &[u8]) {
    hasher.update(&[FRAME_TAG_LITERAL]);
    hasher.update(&(chunk.len() as u64).to_le_bytes());
    hasher.update(chunk);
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

    struct SyntheticElfSpec<'a> {
        needed: &'a [u8],
        runpath: &'a [u8],
        runpath_slot_len: usize,
        rpath: &'a [u8],
        rpath_slot_len: usize,
        text: &'a [u8],
        build_id: &'a [u8],
        comment: &'a [u8],
    }

    fn push_shdr(
        buf: &mut Vec<u8>,
        sh_name: u32,
        sh_type: u32,
        sh_offset: u64,
        sh_size: u64,
        sh_link: u32,
        sh_addralign: u64,
        sh_entsize: u64,
    ) {
        buf.extend_from_slice(&sh_name.to_le_bytes());
        buf.extend_from_slice(&sh_type.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // sh_flags
        buf.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
        buf.extend_from_slice(&sh_offset.to_le_bytes());
        buf.extend_from_slice(&sh_size.to_le_bytes());
        buf.extend_from_slice(&sh_link.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // sh_info
        buf.extend_from_slice(&sh_addralign.to_le_bytes());
        buf.extend_from_slice(&sh_entsize.to_le_bytes());
    }

    fn build_synthetic_elf(spec: &SyntheticElfSpec<'_>) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let name_shstrtab = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");
        let name_dynstr = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".dynstr\0");
        let name_dynamic = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".dynamic\0");
        let name_text = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".text\0");
        let name_note = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".note.gnu.build-id\0");
        let name_comment = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".comment\0");

        let mut dynstr = vec![0u8];
        let off_needed = dynstr.len() as u64;
        dynstr.extend_from_slice(spec.needed);
        dynstr.push(0);

        let off_runpath = dynstr.len() as u64;
        assert!(spec.runpath.len() < spec.runpath_slot_len);
        dynstr.extend_from_slice(spec.runpath);
        dynstr.resize(off_runpath as usize + spec.runpath_slot_len, 0);

        let off_rpath = dynstr.len() as u64;
        assert!(spec.rpath.len() < spec.rpath_slot_len);
        dynstr.extend_from_slice(spec.rpath);
        dynstr.resize(off_rpath as usize + spec.rpath_slot_len, 0);

        let mut dynamic = Vec::new();
        for (tag, val) in [
            (1i64, off_needed), // DT_NEEDED
            (DT_RPATH, off_rpath),
            (DT_RUNPATH, off_runpath),
            (DT_NULL, 0u64),
        ] {
            dynamic.extend_from_slice(&tag.to_le_bytes());
            dynamic.extend_from_slice(&val.to_le_bytes());
        }

        let mut note = Vec::new();
        note.extend_from_slice(&(GNU_NOTE_NAME.len() as u32).to_le_bytes());
        note.extend_from_slice(&(spec.build_id.len() as u32).to_le_bytes());
        note.extend_from_slice(&NT_GNU_BUILD_ID.to_le_bytes());
        note.extend_from_slice(GNU_NOTE_NAME);
        note.extend_from_slice(spec.build_id);
        while !note.len().is_multiple_of(4) {
            note.push(0);
        }

        let mut buf = vec![0u8; ELF64_EHDR_BYTES];
        let shstrtab_off = buf.len() as u64;
        buf.extend_from_slice(&shstrtab);
        let dynstr_off = buf.len() as u64;
        buf.extend_from_slice(&dynstr);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
        let dynamic_off = buf.len() as u64;
        buf.extend_from_slice(&dynamic);
        let text_off = buf.len() as u64;
        buf.extend_from_slice(spec.text);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
        let note_off = buf.len() as u64;
        buf.extend_from_slice(&note);
        let comment_off = buf.len() as u64;
        buf.extend_from_slice(spec.comment);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }

        let shoff = buf.len() as u64;
        // 0: SHT_NULL
        push_shdr(&mut buf, 0, SHT_NULL, 0, 0, 0, 0, 0);
        // 1: .shstrtab
        push_shdr(&mut buf, name_shstrtab, SHT_STRTAB, shstrtab_off, shstrtab.len() as u64, 0, 1, 0);
        // 2: .dynstr
        push_shdr(&mut buf, name_dynstr, SHT_STRTAB, dynstr_off, dynstr.len() as u64, 0, 1, 0);
        // 3: .dynamic (sh_link = 2 -> .dynstr)
        push_shdr(&mut buf, name_dynamic, SHT_DYNAMIC, dynamic_off, dynamic.len() as u64, 2, 8, ELF64_DYN_BYTES as u64);
        // 4: .text
        push_shdr(&mut buf, name_text, 1, text_off, spec.text.len() as u64, 0, 16, 0);
        // 5: .note.gnu.build-id
        push_shdr(&mut buf, name_note, SHT_NOTE, note_off, note.len() as u64, 0, 4, 0);
        // 6: .comment
        push_shdr(&mut buf, name_comment, 1, comment_off, spec.comment.len() as u64, 0, 1, 0);

        // Fill Elf64_Ehdr
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELF_CLASS_64;
        buf[5] = ELF_DATA_LSB;
        buf[6] = ELF_VERSION_CURRENT;
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&(ELF64_SHDR_BYTES as u16).to_le_bytes());
        buf[60..62].copy_from_slice(&7u16.to_le_bytes()); // e_shnum
        buf[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx = .shstrtab
        buf
    }

    #[test]
    fn masks_runpath_rpath_and_build_id_with_different_lengths_and_padding() {
        let a = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa1111aaaa1111-serde/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath-a/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x11; 20],
            comment: b"rustc 1.96.0\0",
        });
        let b = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/bbbb/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath-bbbbbbbbbbbb/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x22; 20],
            comment: b"rustc 1.96.0\0",
        });

        let id_a = compute_elf_dylib_id(&a);
        let id_b = compute_elf_dylib_id(&b);

        assert_eq!(id_a.kind, ElfDylibIdentityKind::Elf64LeCanonical);
        assert_eq!(id_a, id_b);
        assert_eq!(id_a.masked_runpath_bytes, 64);
        assert_eq!(id_a.masked_rpath_bytes, 48);
        assert_eq!(id_a.masked_build_id_bytes, 20);
    }

    #[test]
    fn text_and_needed_and_optional_build_id_policy_are_sensitive() {
        let base = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x11; 20],
            comment: b"rustc-a\0",
        });
        let diff_text = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\x90",
            build_id: &[0x11; 20],
            comment: b"rustc-a\0",
        });
        let diff_needed = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libm.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x11; 20],
            comment: b"rustc-a\0",
        });
        let diff_build_id = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x99; 20],
            comment: b"rustc-a\0",
        });
        let diff_comment = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 64,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 48,
            text: b"\x55\x48\x89\xe5\xc3",
            build_id: &[0x11; 20],
            comment: b"rustc-b\0",
        });

        let id_base = compute_elf_dylib_id(&base);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_text).digest_hex);
        assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&diff_needed).digest_hex);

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
        let valid = build_synthetic_elf(&SyntheticElfSpec {
            needed: b"libc.so.6",
            runpath: b"/mantle/store/aaaa/lib",
            runpath_slot_len: 40,
            rpath: b"/mantle/store/rpath/lib",
            rpath_slot_len: 32,
            text: b"\xc3",
            build_id: &[0xaa; 16],
            comment: b"rustc\0",
        });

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
