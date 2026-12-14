#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic 64-bit little-endian ELF
//! `.note.gnu.build-id` canonicalizer for Mantle reproducible builds.
//!
//! Linkers (`ld`, `lld`, `mold`) frequently embed non-deterministic or
//! input-path-sensitive GNU build-ID digests (`NT_GNU_BUILD_ID`, type `3`,
//! owner `"GNU\0"`) inside `SHT_NOTE` sections of executables and shared
//! objects.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It strictly validates the ELF64 LE header, section header
//! table, and every `SHT_NOTE` section using checked arithmetic and bounded
//! loops. When a single `NT_GNU_BUILD_ID` note (1..=32 bytes) is present, it
//! computes a domain-separated BLAKE3 digest over the image with ONLY that
//! descriptor span zeroed, and overwrites the descriptor in place with exact
//! same length `descsz` — zero section, offset, program-header, or virtual
//! address shifts, keeping executables and shared objects 100% executable and
//! linkable.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical JSON ELF64 LE canonicalization reports.
pub const ELF_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.elf-canonicalize.v1";

/// Standard 4-byte ELF magic (`\x7fELF`).
pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// Fixed byte width of an ELF64 file header (`Elf64_Ehdr`).
pub const ELF64_EHDR_BYTES: usize = 64;

/// Fixed byte width of an ELF64 program header (`Elf64_Phdr`).
pub const ELF64_PHDR_BYTES: usize = 56;

/// Fixed byte width of an ELF64 section header (`Elf64_Shdr`).
pub const ELF64_SHDR_BYTES: usize = 64;

/// Maximum ELF64 program headers accepted per artifact.
pub const MAX_ELF_PROGRAM_HEADERS: usize = 4_096;

/// Maximum ELF64 section headers accepted per artifact.
pub const MAX_ELF_SECTIONS: usize = 4_096;

/// Maximum ELF note records parsed within a single `SHT_NOTE` section.
pub const MAX_ELF_NOTES_PER_SECTION: usize = 64;

/// Maximum GNU build-ID descriptor byte length supported for in-place BLAKE3
/// canonicalization (BLAKE3 output width is 32 bytes; standard GNU build-IDs
/// are 16, 20, or 32 bytes).
pub const MAX_CANONICAL_BUILD_ID_BYTES: usize = 32;

const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_VERSION_CURRENT: u8 = 1;
const PN_XNUM: u16 = 0xffff;

const SHT_NULL: u32 = 0;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;

const ELF_NHDR_BYTES: usize = 12;
const NT_GNU_BUILD_ID: u32 = 3;
const GNU_NOTE_NAME: &[u8] = b"GNU\0";

const CANONICAL_ELF_BUILD_ID_DOMAIN: &[u8] = b"mantle.elf.build-id.v1\0";

/// Canonical JSON report emitted by [`canonicalize_elf64_le_build_id`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub build_id_present: bool,
    pub build_id_normalized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_build_id_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_build_id_hex: Option<String>,
    pub section_count: usize,
}

/// Fail-closed validation or canonicalization error for 64-bit little-endian
/// ELF artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfCanonicalizeError {
    TruncatedHeader { byte_len: usize },
    NotElf64Le,
    InvalidHeader { detail: &'static str },
    InvalidProgramHeaderTable { detail: &'static str },
    InvalidSectionTable { detail: &'static str },
    InvalidNoteSection { section_index: usize, detail: &'static str },
    MultipleBuildIdNotes { count: usize },
    UnsupportedBuildIdLength { byte_len: usize },
}

impl ElfCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TruncatedHeader { .. } => "elf-canonicalize-truncated-header",
            Self::NotElf64Le => "elf-canonicalize-not-elf64-le",
            Self::InvalidHeader { .. } => "elf-canonicalize-invalid-header",
            Self::InvalidProgramHeaderTable { .. } => "elf-canonicalize-invalid-program-header-table",
            Self::InvalidSectionTable { .. } => "elf-canonicalize-invalid-section-table",
            Self::InvalidNoteSection { .. } => "elf-canonicalize-invalid-note-section",
            Self::MultipleBuildIdNotes { .. } => "elf-canonicalize-multiple-build-id-notes",
            Self::UnsupportedBuildIdLength { .. } => "elf-canonicalize-unsupported-build-id-length",
        }
    }
}

impl fmt::Display for ElfCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { byte_len } => write!(f, "{}:bytes={byte_len}", self.code()),
            Self::NotElf64Le => f.write_str(self.code()),
            Self::InvalidHeader { detail }
            | Self::InvalidProgramHeaderTable { detail }
            | Self::InvalidSectionTable { detail } => write!(f, "{}:{detail}", self.code()),
            Self::InvalidNoteSection { section_index, detail } => {
                write!(f, "{}:section={section_index}:{detail}", self.code())
            }
            Self::MultipleBuildIdNotes { count } => write!(f, "{}:count={count}", self.code()),
            Self::UnsupportedBuildIdLength { byte_len } => write!(f, "{}:bytes={byte_len}", self.code()),
        }
    }
}

impl core::error::Error for ElfCanonicalizeError {}

/// Returns `true` when `bytes` begins with a 64-byte 64-bit little-endian ELF
/// header (`\x7fELF`, `EI_CLASS == 2`, `EI_DATA == 1`, `EI_VERSION == 1`).
#[must_use]
pub fn has_elf64_le_header(bytes: &[u8]) -> bool {
    bytes.len() >= ELF64_EHDR_BYTES
        && bytes[0..4] == ELF_MAGIC
        && bytes[4] == ELF_CLASS_64
        && bytes[5] == ELF_DATA_LSB
        && bytes[6] == ELF_VERSION_CURRENT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BuildIdSpan {
    section_index: usize,
    file_start: usize,
    file_end: usize,
}

#[derive(Debug, Clone, Copy)]
struct ByteRange {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy)]
struct SectionTableRange {
    start: usize,
    end: usize,
    count: usize,
}

#[derive(Debug, Clone, Copy)]
struct ValidatedElfTables {
    shdr: SectionTableRange,
    phdr: Option<ByteRange>,
}

/// Strictly validate a 64-bit little-endian ELF artifact and deterministically
/// canonicalize its `NT_GNU_BUILD_ID` note descriptor in place.
///
/// Guarantees:
/// - **Fail-closed validation**: rejects non-ELF64-LE inputs, truncated headers, invalid `e_ehsize`
///   (`!= 64`), invalid or out-of-bounds program header tables (`e_phoff`, `e_phentsize != 56`,
///   `PN_XNUM`, overlap with `Ehdr`/`Shdr`), invalid or out-of-bounds section header tables
///   (`e_shoff`, `e_shentsize != 64`, `e_shnum == 0 || e_shnum > MAX_ELF_SECTIONS`, `e_shstrndx >=
///   e_shnum`, out-of-bounds section data), unsupported `SHT_NOTE` alignments (outside `{0, 1, 4,
///   8}`), malformed or overflowing `SHT_NOTE` records, `descsz == 0 || descsz > 32`, build-ID
///   spans overlapping `Ehdr`/`Phdr`/`Shdr` or any other section, and duplicate `NT_GNU_BUILD_ID`
///   notes across any `SHT_NOTE` sections.
/// - **Exec/link-safe in-place rewrite**: overwrites ONLY the exact `descsz`-byte descriptor span
///   with the leading `descsz` bytes of a domain-separated BLAKE3 digest computed over the image
///   with that span zeroed. File size, section offsets, program headers, and virtual addresses are
///   never modified.
/// - **No-build-ID passthrough**: valid ELF64 LE artifacts without an `NT_GNU_BUILD_ID` note (such
///   as relocatable `.o` files) are returned untouched with `changed == false` and
///   `build_id_present == false`.
/// - **Strict idempotence**: invoking `canonicalize_elf64_le_build_id` a second time on its output
///   ALWAYS returns byte-identical bytes with `changed == false` and `build_id_normalized ==
///   false`.
pub fn canonicalize_elf64_le_build_id(input: &[u8]) -> Result<(Vec<u8>, ElfCanonicalizeReport), ElfCanonicalizeError> {
    let input_blake3 = blake3::hash(input).to_hex().to_string();

    if input.len() < ELF64_EHDR_BYTES {
        return Err(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() });
    }
    if !has_elf64_le_header(input) {
        return Err(ElfCanonicalizeError::NotElf64Le);
    }

    let tables = validate_elf64_headers(input)?;
    let table = tables.shdr;
    let mut build_id_span: Option<BuildIdSpan> = None;
    let mut build_id_count = 0usize;

    for section_index in 0..table.count {
        let Some((sh_type, sec_start, sec_end, sh_addralign)) = parse_section_file_span(input, table, section_index)?
        else {
            continue;
        };

        if sh_type == SHT_NOTE {
            scan_note_section(
                input,
                NoteSectionBounds {
                    section_index,
                    sec_start,
                    sec_end,
                    sh_addralign,
                    tables,
                },
                &mut build_id_span,
                &mut build_id_count,
            )?;
        }
    }

    if build_id_count > 1 {
        return Err(ElfCanonicalizeError::MultipleBuildIdNotes { count: build_id_count });
    }

    let Some(span) = build_id_span else {
        assert_eq!(build_id_count, 0);
        let output = input.to_vec();
        return Ok((output, ElfCanonicalizeReport {
            schema: ELF_CANONICALIZE_SCHEMA_V1.to_string(),
            input_blake3: input_blake3.clone(),
            output_blake3: input_blake3,
            changed: false,
            build_id_present: false,
            build_id_normalized: false,
            original_build_id_hex: None,
            canonical_build_id_hex: None,
            section_count: table.count,
        }));
    };

    check_build_id_disjoint_from_other_sections(input, table, span)?;

    assert_eq!(build_id_count, 1);
    let desc_len = span.file_end.saturating_sub(span.file_start);
    assert!(desc_len > 0 && desc_len <= MAX_CANONICAL_BUILD_ID_BYTES);

    let original_build_id_hex = HEXLOWER.encode(&input[span.file_start..span.file_end]);

    let mut output = input.to_vec();
    output[span.file_start..span.file_end].fill(0);

    let mut hasher = blake3::Hasher::new();
    hasher.update(CANONICAL_ELF_BUILD_ID_DOMAIN);
    hasher.update(&output);
    let canonical_digest = hasher.finalize();

    output[span.file_start..span.file_end].copy_from_slice(&canonical_digest.as_bytes()[..desc_len]);
    let canonical_build_id_hex = HEXLOWER.encode(&output[span.file_start..span.file_end]);
    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != input;
    let build_id_normalized = changed;

    assert_eq!(output.len(), input.len());
    assert_eq!(changed, output.as_slice() != input);
    assert_eq!(build_id_normalized, original_build_id_hex != canonical_build_id_hex);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert_eq!(original_build_id_hex, canonical_build_id_hex);
    }

    Ok((output, ElfCanonicalizeReport {
        schema: ELF_CANONICALIZE_SCHEMA_V1.to_string(),
        input_blake3,
        output_blake3,
        changed,
        build_id_present: true,
        build_id_normalized,
        original_build_id_hex: Some(original_build_id_hex),
        canonical_build_id_hex: Some(canonical_build_id_hex),
        section_count: table.count,
    }))
}

fn validate_elf64_headers(input: &[u8]) -> Result<ValidatedElfTables, ElfCanonicalizeError> {
    let e_ehsize = usize::from(
        read_u16_le(input, Some(52)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?,
    );
    if e_ehsize != ELF64_EHDR_BYTES {
        return Err(ElfCanonicalizeError::InvalidHeader {
            detail: "unexpected-ehdr-size",
        });
    }

    let shdr = validate_section_table_header(input)?;
    let phdr = validate_program_header_table(input, shdr)?;
    Ok(ValidatedElfTables { shdr, phdr })
}

fn validate_program_header_table(
    input: &[u8],
    shdr: SectionTableRange,
) -> Result<Option<ByteRange>, ElfCanonicalizeError> {
    let e_phoff =
        read_u64_le(input, Some(32)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?;
    let e_phentsize = usize::from(
        read_u16_le(input, Some(54)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?,
    );
    let e_phnum_raw =
        read_u16_le(input, Some(56)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?;

    if e_phoff == 0 && e_phnum_raw == 0 {
        return Ok(None);
    }
    if e_phoff == 0 || e_phnum_raw == 0 {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "inconsistent-program-header-table",
        });
    }
    if e_phnum_raw == PN_XNUM {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "unsupported-pn-xnum",
        });
    }
    let e_phnum = usize::from(e_phnum_raw);
    if e_phnum > MAX_ELF_PROGRAM_HEADERS {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "invalid-program-header-count",
        });
    }
    if e_phentsize != ELF64_PHDR_BYTES {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "unexpected-program-header-entry-size",
        });
    }

    let start = usize::try_from(e_phoff).map_err(|_| ElfCanonicalizeError::InvalidProgramHeaderTable {
        detail: "program-header-table-offset-overflow",
    })?;
    if start < ELF64_EHDR_BYTES {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "program-header-table-overlaps-ehdr",
        });
    }
    let table_bytes = e_phnum.checked_mul(e_phentsize).ok_or(ElfCanonicalizeError::InvalidProgramHeaderTable {
        detail: "program-header-table-size-overflow",
    })?;
    let end = start.checked_add(table_bytes).ok_or(ElfCanonicalizeError::InvalidProgramHeaderTable {
        detail: "program-header-table-end-overflow",
    })?;
    if end > input.len() {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "program-header-table-out-of-bounds",
        });
    }
    if spans_overlap(start, end, shdr.start, shdr.end) {
        return Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
            detail: "program-header-table-overlaps-section-table",
        });
    }

    Ok(Some(ByteRange { start, end }))
}

fn parse_section_file_span(
    input: &[u8],
    table: SectionTableRange,
    section_index: usize,
) -> Result<Option<(u32, usize, usize, u64)>, ElfCanonicalizeError> {
    let hdr_offset = table
        .start
        .checked_add(section_index.checked_mul(ELF64_SHDR_BYTES).ok_or(ElfCanonicalizeError::InvalidSectionTable {
            detail: "section-header-offset-overflow",
        })?)
        .ok_or(ElfCanonicalizeError::InvalidSectionTable {
            detail: "section-header-offset-overflow",
        })?;

    let sh_type = read_u32_le(input, hdr_offset.checked_add(4)).ok_or(ElfCanonicalizeError::InvalidSectionTable {
        detail: "truncated-section-header",
    })?;
    let sh_offset =
        read_u64_le(input, hdr_offset.checked_add(24)).ok_or(ElfCanonicalizeError::InvalidSectionTable {
            detail: "truncated-section-header",
        })?;
    let sh_size = read_u64_le(input, hdr_offset.checked_add(32)).ok_or(ElfCanonicalizeError::InvalidSectionTable {
        detail: "truncated-section-header",
    })?;
    let sh_addralign =
        read_u64_le(input, hdr_offset.checked_add(48)).ok_or(ElfCanonicalizeError::InvalidSectionTable {
            detail: "truncated-section-header",
        })?;

    if sh_type == SHT_NULL || sh_type == SHT_NOBITS {
        return Ok(None);
    }

    let sec_start = usize::try_from(sh_offset).map_err(|_| ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-offset-overflow",
    })?;
    let sec_size = usize::try_from(sh_size).map_err(|_| ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-size-overflow",
    })?;
    let sec_end = sec_start.checked_add(sec_size).ok_or(ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-end-overflow",
    })?;
    if sec_end > input.len() {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "section-out-of-bounds",
        });
    }

    Ok(Some((sh_type, sec_start, sec_end, sh_addralign)))
}

fn check_build_id_disjoint_from_other_sections(
    input: &[u8],
    table: SectionTableRange,
    span: BuildIdSpan,
) -> Result<(), ElfCanonicalizeError> {
    for section_index in 0..table.count {
        if section_index == span.section_index {
            continue;
        }
        let Some((_, sec_start, sec_end, _)) = parse_section_file_span(input, table, section_index)? else {
            continue;
        };
        if sec_start < sec_end && spans_overlap(span.file_start, span.file_end, sec_start, sec_end) {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index: span.section_index,
                detail: "build-id-overlaps-other-section",
            });
        }
    }
    Ok(())
}

fn validate_section_table_header(input: &[u8]) -> Result<SectionTableRange, ElfCanonicalizeError> {
    let e_shoff =
        read_u64_le(input, Some(40)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?;
    let e_shentsize = usize::from(
        read_u16_le(input, Some(58)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?,
    );
    let e_shnum = usize::from(
        read_u16_le(input, Some(60)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?,
    );
    let e_shstrndx = usize::from(
        read_u16_le(input, Some(62)).ok_or(ElfCanonicalizeError::TruncatedHeader { byte_len: input.len() })?,
    );

    if e_shoff == 0 {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "missing-section-header-table",
        });
    }
    if e_shentsize != ELF64_SHDR_BYTES {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "unexpected-section-header-entry-size",
        });
    }
    if e_shnum == 0 || e_shnum > MAX_ELF_SECTIONS {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "invalid-section-header-count",
        });
    }
    if e_shstrndx >= e_shnum {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "invalid-shstrndx",
        });
    }

    let start = usize::try_from(e_shoff).map_err(|_| ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-table-offset-overflow",
    })?;
    if start < ELF64_EHDR_BYTES {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "section-table-overlaps-ehdr",
        });
    }
    let table_bytes = e_shnum.checked_mul(e_shentsize).ok_or(ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-table-size-overflow",
    })?;
    let end = start.checked_add(table_bytes).ok_or(ElfCanonicalizeError::InvalidSectionTable {
        detail: "section-table-end-overflow",
    })?;
    if end > input.len() {
        return Err(ElfCanonicalizeError::InvalidSectionTable {
            detail: "section-table-out-of-bounds",
        });
    }

    Ok(SectionTableRange {
        start,
        end,
        count: e_shnum,
    })
}

#[derive(Debug, Clone, Copy)]
struct NoteSectionBounds {
    section_index: usize,
    sec_start: usize,
    sec_end: usize,
    sh_addralign: u64,
    tables: ValidatedElfTables,
}

fn scan_note_section(
    input: &[u8],
    bounds: NoteSectionBounds,
    build_id_span: &mut Option<BuildIdSpan>,
    build_id_count: &mut usize,
) -> Result<(), ElfCanonicalizeError> {
    let section_index = bounds.section_index;
    let sec_start = bounds.sec_start;
    let data = &input[bounds.sec_start..bounds.sec_end];
    let note_align = match bounds.sh_addralign {
        0 | 1 | 4 => 4usize,
        8 => 8usize,
        _ => {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "unsupported-note-alignment",
            });
        }
    };
    let table = bounds.tables.shdr;
    let phdr = bounds.tables.phdr;
    let mut offset = 0usize;
    let mut note_count = 0usize;

    while offset < data.len() {
        if note_count >= MAX_ELF_NOTES_PER_SECTION {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "note-count-limit-exceeded",
            });
        }

        let header_end = offset.checked_add(ELF_NHDR_BYTES).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-header-overflow",
        })?;
        if header_end > data.len() {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-header",
            });
        }

        let namesz =
            usize::try_from(read_u32_le(data, Some(offset)).ok_or(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-header",
            })?)
            .map_err(|_| ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "note-namesz-overflow",
            })?;
        let descsz = usize::try_from(read_u32_le(data, offset.checked_add(4)).ok_or(
            ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-header",
            },
        )?)
        .map_err(|_| ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-descsz-overflow",
        })?;
        let note_type = read_u32_le(data, offset.checked_add(8)).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "truncated-note-header",
        })?;

        let name_end = header_end.checked_add(namesz).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-name-overflow",
        })?;
        if name_end > data.len() {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-name",
            });
        }

        let desc_start = align_up(name_end, note_align).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-name-align-overflow",
        })?;
        let desc_end = desc_start.checked_add(descsz).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-desc-overflow",
        })?;
        if desc_end > data.len() {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-desc",
            });
        }

        let next_offset = align_up(desc_end, note_align).ok_or(ElfCanonicalizeError::InvalidNoteSection {
            section_index,
            detail: "note-desc-align-overflow",
        })?;
        if next_offset > data.len() {
            return Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "truncated-note-padding",
            });
        }

        if note_type == NT_GNU_BUILD_ID && &data[header_end..name_end] == GNU_NOTE_NAME {
            if descsz == 0 || descsz > MAX_CANONICAL_BUILD_ID_BYTES {
                return Err(ElfCanonicalizeError::UnsupportedBuildIdLength { byte_len: descsz });
            }
            let file_start = sec_start.checked_add(desc_start).ok_or(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "build-id-file-offset-overflow",
            })?;
            let file_end = sec_start.checked_add(desc_end).ok_or(ElfCanonicalizeError::InvalidNoteSection {
                section_index,
                detail: "build-id-file-end-overflow",
            })?;
            let overlaps_phdr = phdr.is_some_and(|range| spans_overlap(file_start, file_end, range.start, range.end));
            if file_start < ELF64_EHDR_BYTES
                || spans_overlap(file_start, file_end, table.start, table.end)
                || overlaps_phdr
            {
                return Err(ElfCanonicalizeError::InvalidNoteSection {
                    section_index,
                    detail: "build-id-overlaps-elf-metadata",
                });
            }

            *build_id_count = build_id_count.saturating_add(1);
            if *build_id_count > 1 {
                return Err(ElfCanonicalizeError::MultipleBuildIdNotes { count: *build_id_count });
            }
            *build_id_span = Some(BuildIdSpan {
                section_index,
                file_start,
                file_end,
            });
        }

        offset = next_offset;
        note_count = note_count.saturating_add(1);
    }

    Ok(())
}

const fn spans_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    assert!(align == 4 || align == 8);
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

fn read_u16_le(bytes: &[u8], offset: Option<usize>) -> Option<u16> {
    let start = offset?;
    let end = start.checked_add(2)?;
    let slice: [u8; 2] = bytes.get(start..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], offset: Option<usize>) -> Option<u32> {
    let start = offset?;
    let end = start.checked_add(4)?;
    let slice: [u8; 4] = bytes.get(start..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u64_le(bytes: &[u8], offset: Option<usize>) -> Option<u64> {
    let start = offset?;
    let end = start.checked_add(8)?;
    let slice: [u8; 8] = bytes.get(start..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn build_note_record(name: &[u8], desc: &[u8], note_type: u32, align: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&u32::try_from(name.len()).expect("namesz").to_le_bytes());
        out.extend_from_slice(&u32::try_from(desc.len()).expect("descsz").to_le_bytes());
        out.extend_from_slice(&note_type.to_le_bytes());
        out.extend_from_slice(name);
        while !out.len().is_multiple_of(align) {
            out.push(0);
        }
        out.extend_from_slice(desc);
        while !out.len().is_multiple_of(align) {
            out.push(0);
        }
        out
    }

    fn build_gnu_build_id_note(desc: &[u8]) -> Vec<u8> {
        build_note_record(b"GNU\0", desc, NT_GNU_BUILD_ID, 4)
    }

    struct TestSection<'a> {
        name: &'a str,
        sh_type: u32,
        sh_addralign: u64,
        data: &'a [u8],
    }

    fn build_synthetic_elf64_le(sections: &[TestSection<'_>]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for sec in sections {
            name_offsets.push(u32::try_from(shstrtab.len()).expect("name offset"));
            shstrtab.extend_from_slice(sec.name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_off = u32::try_from(shstrtab.len()).expect("shstrtab name offset");
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; ELF64_EHDR_BYTES];
        image[0..4].copy_from_slice(&ELF_MAGIC);
        image[4] = ELF_CLASS_64;
        image[5] = ELF_DATA_LSB;
        image[6] = ELF_VERSION_CURRENT;
        image[52..54].copy_from_slice(&u16::try_from(ELF64_EHDR_BYTES).expect("ehsize").to_le_bytes());

        let mut data_offsets = Vec::with_capacity(sections.len());
        for sec in sections {
            if sec.sh_type == SHT_NOBITS {
                data_offsets.push(u64::try_from(image.len()).expect("offset"));
            } else {
                data_offsets.push(u64::try_from(image.len()).expect("offset"));
                image.extend_from_slice(sec.data);
            }
        }
        let shstrtab_offset = u64::try_from(image.len()).expect("shstrtab offset");
        image.extend_from_slice(&shstrtab);
        while !image.len().is_multiple_of(8) {
            image.push(0);
        }

        let shoff = u64::try_from(image.len()).expect("shoff");
        let shnum = u16::try_from(sections.len().saturating_add(2)).expect("shnum");
        let shstrndx = u16::try_from(sections.len().saturating_add(1)).expect("shstrndx");
        image[40..48].copy_from_slice(&shoff.to_le_bytes());
        image[58..60].copy_from_slice(&u16::try_from(ELF64_SHDR_BYTES).expect("shentsize").to_le_bytes());
        image[60..62].copy_from_slice(&shnum.to_le_bytes());
        image[62..64].copy_from_slice(&shstrndx.to_le_bytes());

        // Section 0: SHT_NULL
        image.extend_from_slice(&[0u8; ELF64_SHDR_BYTES]);
        for (idx, sec) in sections.iter().enumerate() {
            let mut shdr = [0u8; ELF64_SHDR_BYTES];
            shdr[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
            shdr[4..8].copy_from_slice(&sec.sh_type.to_le_bytes());
            shdr[24..32].copy_from_slice(&data_offsets[idx].to_le_bytes());
            let size = if sec.sh_type == SHT_NOBITS {
                4096u64
            } else {
                u64::try_from(sec.data.len()).expect("sec len")
            };
            shdr[32..40].copy_from_slice(&size.to_le_bytes());
            shdr[48..56].copy_from_slice(&sec.sh_addralign.to_le_bytes());
            image.extend_from_slice(&shdr);
        }

        // Last section: .shstrtab
        let mut shstr_hdr = [0u8; ELF64_SHDR_BYTES];
        shstr_hdr[0..4].copy_from_slice(&shstrtab_name_off.to_le_bytes());
        shstr_hdr[4..8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        shstr_hdr[24..32].copy_from_slice(&shstrtab_offset.to_le_bytes());
        shstr_hdr[32..40].copy_from_slice(&u64::try_from(shstrtab.len()).expect("shstrtab len").to_le_bytes());
        shstr_hdr[48..56].copy_from_slice(&1u64.to_le_bytes());
        image.extend_from_slice(&shstr_hdr);

        image
    }

    #[test]
    fn has_elf64_le_header_validates_magic_class_data_version_and_length() {
        let valid = build_synthetic_elf64_le(&[TestSection {
            name: ".text",
            sh_type: 1,
            sh_addralign: 16,
            data: &[0x90, 0xc3],
        }]);
        assert!(has_elf64_le_header(&valid));

        // Too short (< 64 bytes)
        assert!(!has_elf64_le_header(&valid[..63]));
        assert!(!has_elf64_le_header(b"\x7fELF\x02\x01\x01\x00"));

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = 0x00;
        assert!(!has_elf64_le_header(&bad_magic));

        // ELF32 (class 1)
        let mut elf32 = valid.clone();
        elf32[4] = 1;
        assert!(!has_elf64_le_header(&elf32));

        // Big-endian (data 2)
        let mut elf_be = valid.clone();
        elf_be[5] = 2;
        assert!(!has_elf64_le_header(&elf_be));

        // Bad EI_VERSION
        let mut bad_ver = valid;
        bad_ver[6] = 2;
        assert!(!has_elf64_le_header(&bad_ver));
    }

    #[test]
    fn canonicalize_elf64_le_normalizes_different_build_ids_to_byte_identical_and_is_idempotent() {
        let abi_tag = build_note_record(b"GNU\0", &[0, 0, 0, 0, 3, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0], 1, 4);
        let prop_note =
            build_note_record(b"GNU\0", &[0x02, 0x00, 0x00, 0xc0, 0x04, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0], 5, 8);
        let bid_a = build_gnu_build_id_note(&[0x11; 20]);
        let bid_b = build_gnu_build_id_note(&[0x22; 20]);

        let elf_a = build_synthetic_elf64_le(&[
            TestSection {
                name: ".text",
                sh_type: 1,
                sh_addralign: 16,
                data: &[0x48, 0x89, 0xe5, 0xc3],
            },
            TestSection {
                name: ".note.ABI-tag",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &abi_tag,
            },
            TestSection {
                name: ".note.gnu.property",
                sh_type: SHT_NOTE,
                sh_addralign: 8,
                data: &prop_note,
            },
            TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_a,
            },
            TestSection {
                name: ".bss",
                sh_type: SHT_NOBITS,
                sh_addralign: 16,
                data: &[],
            },
        ]);
        let elf_b = build_synthetic_elf64_le(&[
            TestSection {
                name: ".text",
                sh_type: 1,
                sh_addralign: 16,
                data: &[0x48, 0x89, 0xe5, 0xc3],
            },
            TestSection {
                name: ".note.ABI-tag",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &abi_tag,
            },
            TestSection {
                name: ".note.gnu.property",
                sh_type: SHT_NOTE,
                sh_addralign: 8,
                data: &prop_note,
            },
            TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_b,
            },
            TestSection {
                name: ".bss",
                sh_type: SHT_NOBITS,
                sh_addralign: 16,
                data: &[],
            },
        ]);
        assert_ne!(elf_a, elf_b);

        let (canon_a, rep_a) = canonicalize_elf64_le_build_id(&elf_a).expect("canon elf_a");
        let (canon_b, rep_b) = canonicalize_elf64_le_build_id(&elf_b).expect("canon elf_b");

        assert_eq!(canon_a.len(), elf_a.len());
        assert_eq!(canon_a, canon_b);
        assert_eq!(rep_a.schema, ELF_CANONICALIZE_SCHEMA_V1);
        assert!(rep_a.changed);
        assert!(rep_a.build_id_present);
        assert!(rep_a.build_id_normalized);
        assert_eq!(rep_a.original_build_id_hex.as_deref(), Some("1111111111111111111111111111111111111111"));
        assert_eq!(rep_b.original_build_id_hex.as_deref(), Some("2222222222222222222222222222222222222222"));
        assert_eq!(rep_a.canonical_build_id_hex, rep_b.canonical_build_id_hex);
        assert_eq!(rep_a.canonical_build_id_hex.as_ref().map(String::len), Some(40));
        assert_eq!(rep_a.output_blake3, rep_b.output_blake3);
        assert_eq!(rep_a.section_count, 7);

        // Pass-2 strict idempotence
        let (second, rep_second) = canonicalize_elf64_le_build_id(&canon_a).expect("idempotent pass 2");
        assert_eq!(second, canon_a);
        assert!(!rep_second.changed);
        assert!(rep_second.build_id_present);
        assert!(!rep_second.build_id_normalized);
        assert_eq!(rep_second.input_blake3, rep_second.output_blake3);
        assert_eq!(rep_second.original_build_id_hex, rep_second.canonical_build_id_hex);

        // JSON serde roundtrip
        let encoded = serde_json::to_string(&rep_a).expect("serialize report");
        let decoded: ElfCanonicalizeReport = serde_json::from_str(&encoded).expect("deserialize report");
        assert_eq!(decoded, rep_a);
    }

    #[test]
    fn canonicalize_elf64_le_supports_16_and_32_byte_build_ids_and_mixed_note_sections() {
        for desc_len in [16usize, 32usize] {
            let mut combined_notes = build_note_record(b"GNU\0", &[1, 2, 3, 4], 1, 4);
            combined_notes.extend_from_slice(&build_gnu_build_id_note(&vec![0xaa; desc_len]));
            combined_notes.extend_from_slice(&build_note_record(b"MANTLE\0", &[9, 8, 7], 42, 4));

            let mut combined_notes_b = build_note_record(b"GNU\0", &[1, 2, 3, 4], 1, 4);
            combined_notes_b.extend_from_slice(&build_gnu_build_id_note(&vec![0xbb; desc_len]));
            combined_notes_b.extend_from_slice(&build_note_record(b"MANTLE\0", &[9, 8, 7], 42, 4));

            let elf_a = build_synthetic_elf64_le(&[TestSection {
                name: ".notes",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &combined_notes,
            }]);
            let elf_b = build_synthetic_elf64_le(&[TestSection {
                name: ".notes",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &combined_notes_b,
            }]);

            let (canon_a, rep_a) = canonicalize_elf64_le_build_id(&elf_a).expect("canon a");
            let (canon_b, rep_b) = canonicalize_elf64_le_build_id(&elf_b).expect("canon b");
            assert_eq!(canon_a, canon_b);
            assert_eq!(rep_a.canonical_build_id_hex, rep_b.canonical_build_id_hex);
            assert_eq!(rep_a.canonical_build_id_hex.as_ref().map(String::len), Some(desc_len * 2));
        }
    }

    #[test]
    fn canonicalize_elf64_le_passes_relocatable_object_without_build_id_untouched() {
        let obj = build_synthetic_elf64_le(&[
            TestSection {
                name: ".text",
                sh_type: 1,
                sh_addralign: 16,
                data: &[0x55, 0x48, 0x89, 0xe5, 0x5d, 0xc3],
            },
            TestSection {
                name: ".rodata",
                sh_type: 1,
                sh_addralign: 8,
                data: b"mantle-obj\0",
            },
            TestSection {
                name: ".bss",
                sh_type: SHT_NOBITS,
                sh_addralign: 16,
                data: &[],
            },
        ]);

        let (out, report) = canonicalize_elf64_le_build_id(&obj).expect("relocatable obj ok");
        assert_eq!(out, obj);
        assert!(!report.changed);
        assert!(!report.build_id_present);
        assert!(!report.build_id_normalized);
        assert_eq!(report.original_build_id_hex, None);
        assert_eq!(report.canonical_build_id_hex, None);
        assert_eq!(report.input_blake3, report.output_blake3);
        assert_eq!(report.section_count, 5);

        let encoded = serde_json::to_string(&report).expect("serialize no-bid report");
        let decoded: ElfCanonicalizeReport = serde_json::from_str(&encoded).expect("deserialize no-bid report");
        assert_eq!(decoded, report);
    }

    #[test]
    fn canonicalize_elf64_le_fails_closed_on_malformed_hostile_and_duplicate_inputs() {
        // 1. Truncated header
        assert!(matches!(
            canonicalize_elf64_le_build_id(b"\x7fELF\x02\x01\x01"),
            Err(ElfCanonicalizeError::TruncatedHeader { byte_len: 7 })
        ));

        // 2. Non-ELF / ELF32 / Big-Endian
        let base = build_synthetic_elf64_le(&[TestSection {
            name: ".text",
            sh_type: 1,
            sh_addralign: 4,
            data: &[0x90],
        }]);
        assert_eq!(canonicalize_elf64_le_build_id(&[0u8; 64]), Err(ElfCanonicalizeError::NotElf64Le));
        let mut elf32 = base.clone();
        elf32[4] = 1;
        assert_eq!(canonicalize_elf64_le_build_id(&elf32), Err(ElfCanonicalizeError::NotElf64Le));
        let mut elf_be = base.clone();
        elf_be[5] = 2;
        assert_eq!(canonicalize_elf64_le_build_id(&elf_be), Err(ElfCanonicalizeError::NotElf64Le));

        // 3. Invalid section table: e_shoff == 0, e_shentsize != 64, e_shnum == 0, e_shnum > MAX,
        //    e_shstrndx >= e_shnum, OOB section table, OOB section payload
        let mut zero_shoff = base.clone();
        zero_shoff[40..48].copy_from_slice(&0u64.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&zero_shoff),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        let mut bad_shentsize = base.clone();
        bad_shentsize[58..60].copy_from_slice(&40u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&bad_shentsize),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        let mut too_many_sections = base.clone();
        too_many_sections[60..62].copy_from_slice(&5000u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&too_many_sections),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        let mut bad_shstrndx = base.clone();
        bad_shstrndx[62..64].copy_from_slice(&99u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&bad_shstrndx),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        let mut oob_shoff = base.clone();
        oob_shoff[40..48].copy_from_slice(&999_999u64.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&oob_shoff),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        let truncated_sec_table = &base[..base.len() - 8];
        assert!(matches!(
            canonicalize_elf64_le_build_id(truncated_sec_table),
            Err(ElfCanonicalizeError::InvalidSectionTable { .. })
        ));

        // 4. Corrupt Nhdr (truncated header / truncated desc)
        let corrupt_nhdr = build_synthetic_elf64_le(&[TestSection {
            name: ".note.gnu.build-id",
            sh_type: SHT_NOTE,
            sh_addralign: 4,
            data: &[0x04, 0x00, 0x00, 0x00, 0x14],
        }]);
        assert!(matches!(
            canonicalize_elf64_le_build_id(&corrupt_nhdr),
            Err(ElfCanonicalizeError::InvalidNoteSection { .. })
        ));

        let mut truncated_desc = build_gnu_build_id_note(&[0x11; 20]);
        truncated_desc.truncate(20);
        let corrupt_desc_elf = build_synthetic_elf64_le(&[TestSection {
            name: ".note.gnu.build-id",
            sh_type: SHT_NOTE,
            sh_addralign: 4,
            data: &truncated_desc,
        }]);
        assert!(matches!(
            canonicalize_elf64_le_build_id(&corrupt_desc_elf),
            Err(ElfCanonicalizeError::InvalidNoteSection { .. })
        ));

        // 5. Unsupported build-ID lengths (0 and 33)
        let empty_bid = build_synthetic_elf64_le(&[TestSection {
            name: ".note.gnu.build-id",
            sh_type: SHT_NOTE,
            sh_addralign: 4,
            data: &build_gnu_build_id_note(&[]),
        }]);
        assert_eq!(
            canonicalize_elf64_le_build_id(&empty_bid),
            Err(ElfCanonicalizeError::UnsupportedBuildIdLength { byte_len: 0 })
        );

        let huge_bid = build_synthetic_elf64_le(&[TestSection {
            name: ".note.gnu.build-id",
            sh_type: SHT_NOTE,
            sh_addralign: 4,
            data: &build_gnu_build_id_note(&[0x55; 33]),
        }]);
        assert_eq!(
            canonicalize_elf64_le_build_id(&huge_bid),
            Err(ElfCanonicalizeError::UnsupportedBuildIdLength { byte_len: 33 })
        );

        // 6. Duplicate build-ID notes (within one section AND across two sections)
        let mut dup_one_sec = build_gnu_build_id_note(&[0x11; 20]);
        dup_one_sec.extend_from_slice(&build_gnu_build_id_note(&[0x22; 20]));
        let dup_one_elf = build_synthetic_elf64_le(&[TestSection {
            name: ".note.gnu.build-id",
            sh_type: SHT_NOTE,
            sh_addralign: 4,
            data: &dup_one_sec,
        }]);
        assert_eq!(
            canonicalize_elf64_le_build_id(&dup_one_elf),
            Err(ElfCanonicalizeError::MultipleBuildIdNotes { count: 2 })
        );

        let bid_note = build_gnu_build_id_note(&[0x33; 20]);
        let dup_two_elf = build_synthetic_elf64_le(&[
            TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_note,
            },
            TestSection {
                name: ".note.extra",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_note,
            },
        ]);
        assert_eq!(
            canonicalize_elf64_le_build_id(&dup_two_elf),
            Err(ElfCanonicalizeError::MultipleBuildIdNotes { count: 2 })
        );
    }

    #[test]
    fn canonicalize_elf64_le_rejects_bad_ehsize_phdr_overlaps_section_overlaps_and_note_align() {
        let bid_note = build_gnu_build_id_note(&[0x44; 20]);

        // 1. Invalid e_ehsize (0 and 52) MUST fail closed.
        let base = build_synthetic_elf64_le(&[
            TestSection {
                name: ".text",
                sh_type: 1,
                sh_addralign: 16,
                data: &[0x90, 0xc3, 0x90, 0xc3],
            },
            TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_note,
            },
        ]);
        for bad_ehsize in [0u16, 52u16, 128u16] {
            let mut mutated = base.clone();
            mutated[52..54].copy_from_slice(&bad_ehsize.to_le_bytes());
            assert_eq!(
                canonicalize_elf64_le_build_id(&mutated),
                Err(ElfCanonicalizeError::InvalidHeader {
                    detail: "unexpected-ehdr-size"
                })
            );
        }

        // 2. Program header table validation: inconsistent e_phoff/e_phnum, PN_XNUM, bad e_phentsize, Phdr
        //    overlapping Ehdr, OOB Phdr, Phdr overlapping Shdr.
        let mut inconsistent_phoff = base.clone();
        inconsistent_phoff[32..40].copy_from_slice(&64u64.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&inconsistent_phoff),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "inconsistent-program-header-table"
            })
        ));

        let mut pn_xnum = base.clone();
        pn_xnum[32..40].copy_from_slice(&64u64.to_le_bytes());
        pn_xnum[54..56].copy_from_slice(&56u16.to_le_bytes());
        pn_xnum[56..58].copy_from_slice(&0xffffu16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&pn_xnum),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "unsupported-pn-xnum"
            })
        ));

        let mut bad_phentsize = base.clone();
        bad_phentsize[32..40].copy_from_slice(&64u64.to_le_bytes());
        bad_phentsize[54..56].copy_from_slice(&32u16.to_le_bytes());
        bad_phentsize[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&bad_phentsize),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "unexpected-program-header-entry-size"
            })
        ));

        let mut phdr_overlaps_ehdr = base.clone();
        phdr_overlaps_ehdr[32..40].copy_from_slice(&32u64.to_le_bytes());
        phdr_overlaps_ehdr[54..56].copy_from_slice(&56u16.to_le_bytes());
        phdr_overlaps_ehdr[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&phdr_overlaps_ehdr),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "program-header-table-overlaps-ehdr"
            })
        ));

        let mut phdr_oob = base.clone();
        let phdr_oob_len = u64::try_from(phdr_oob.len()).expect("len");
        phdr_oob[32..40].copy_from_slice(&phdr_oob_len.to_le_bytes());
        phdr_oob[54..56].copy_from_slice(&56u16.to_le_bytes());
        phdr_oob[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&phdr_oob),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "program-header-table-out-of-bounds"
            })
        ));

        let shoff = u64::from_le_bytes(base[40..48].try_into().expect("shoff"));
        let mut phdr_overlaps_shdr = base.clone();
        phdr_overlaps_shdr[32..40].copy_from_slice(&shoff.to_le_bytes());
        phdr_overlaps_shdr[54..56].copy_from_slice(&56u16.to_le_bytes());
        phdr_overlaps_shdr[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            canonicalize_elf64_le_build_id(&phdr_overlaps_shdr),
            Err(ElfCanonicalizeError::InvalidProgramHeaderTable {
                detail: "program-header-table-overlaps-section-table"
            })
        ));

        // 3. Valid Phdr disjoint from build-ID succeeds; build-ID overlapping Phdr fails closed!
        let mut phdr_and_bid = build_synthetic_elf64_le(&[
            TestSection {
                name: ".phdr_pad",
                sh_type: 1,
                sh_addralign: 8,
                data: &[0u8; 56],
            },
            TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: 4,
                data: &bid_note,
            },
        ]);
        // Place Phdr at offset 64..120 (inside .phdr_pad, disjoint from .note.gnu.build-id at 120..156).
        phdr_and_bid[32..40].copy_from_slice(&64u64.to_le_bytes());
        phdr_and_bid[54..56].copy_from_slice(&56u16.to_le_bytes());
        phdr_and_bid[56..58].copy_from_slice(&1u16.to_le_bytes());
        assert!(canonicalize_elf64_le_build_id(&phdr_and_bid).is_ok());

        // Now shift Phdr to 80..136 so it overlaps the build-ID descriptor at 136-20..156 (120+16=136..156
        // -> use 100..156).
        let mut bid_overlaps_phdr = phdr_and_bid;
        bid_overlaps_phdr[32..40].copy_from_slice(&100u64.to_le_bytes());
        assert_eq!(
            canonicalize_elf64_le_build_id(&bid_overlaps_phdr),
            Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index: 2,
                detail: "build-id-overlaps-elf-metadata",
            })
        );

        // 4. Build-ID overlapping another non-note section (e.g. `.text`) MUST fail closed!
        let mut bid_overlaps_text = base.clone();
        let shoff_usize = usize::try_from(shoff).expect("shoff");
        // Section 1 is `.text`, Section 2 is `.note.gnu.build-id`. Copy section 2's sh_offset & sh_size
        // onto section 1!
        let text_hdr = shoff_usize + ELF64_SHDR_BYTES;
        let note_hdr = shoff_usize + 2 * ELF64_SHDR_BYTES;
        let note_off_and_size = bid_overlaps_text[note_hdr + 24..note_hdr + 40].to_vec();
        bid_overlaps_text[text_hdr + 24..text_hdr + 40].copy_from_slice(&note_off_and_size);
        assert_eq!(
            canonicalize_elf64_le_build_id(&bid_overlaps_text),
            Err(ElfCanonicalizeError::InvalidNoteSection {
                section_index: 2,
                detail: "build-id-overlaps-other-section",
            })
        );

        // 5. SHT_NOTE `sh_addralign` MUST be in {0, 1, 4, 8}; invalid values (2, 3, 5, 7, 16) fail closed.
        for valid_align in [0u64, 1, 4] {
            let valid_elf = build_synthetic_elf64_le(&[TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: valid_align,
                data: &bid_note,
            }]);
            assert!(canonicalize_elf64_le_build_id(&valid_elf).is_ok());
        }
        for invalid_align in [2u64, 3, 5, 7, 16, 64] {
            let invalid_elf = build_synthetic_elf64_le(&[TestSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                sh_addralign: invalid_align,
                data: &bid_note,
            }]);
            assert_eq!(
                canonicalize_elf64_le_build_id(&invalid_elf),
                Err(ElfCanonicalizeError::InvalidNoteSection {
                    section_index: 1,
                    detail: "unsupported-note-alignment",
                })
            );
        }
    }
}
