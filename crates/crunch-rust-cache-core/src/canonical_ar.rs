#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic GNU `ar` archive canonicalizer for
//! Mantle Rust build reproducibility.
//!
//! Static libraries (`.a`) and Rust library archives (`.rlib`) frequently leak
//! non-deterministic member metadata (`mtime`, `uid`, `gid`, file `mode`) or
//! `readdir`-dependent member ordering even when object payloads are identical.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It strictly validates GNU `ar` (`!<arch>\n`) archives using
//! checked arithmetic and bounded iteration, fails closed on malformed or
//! unsupported (BSD `#1/`) archives, normalizes member headers in-place when a
//! symbol table (`/` or `/SYM64/`) is present so every member byte offset
//! remains 100% identical, and optionally sorts regular members deterministically
//! when no symbol table is present.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::repro_diff::MAX_AR_MEMBERS;

/// Schema identifier for canonical JSON GNU `ar` canonicalization reports.
pub const AR_CANONICALIZE_REPORT_SCHEMA: &str = "mantle.rust-ar-canonicalize-report.v1";

/// GNU `ar` 8-byte file magic header.
pub const AR_MAGIC: &[u8; 8] = b"!<arch>\n";

/// Fixed byte width of every GNU `ar` member header.
pub const AR_HEADER_BYTES: usize = 60;

/// Maximum GNU `ar` archive members accepted by the canonicalizer.
pub const MAX_AR_CANONICALIZE_MEMBERS: usize = MAX_AR_MEMBERS;

const AR_HEADER_TRAILER: &[u8; 2] = b"`\n";
const MAX_AR_EXTENDED_NAME_BYTES: usize = 256;
const CANONICAL_MTIME: &[u8; 12] = b"0           ";
const CANONICAL_UID: &[u8; 6] = b"0     ";
const CANONICAL_GID: &[u8; 6] = b"0     ";
const CANONICAL_REGULAR_MODE: &[u8; 8] = b"100644  ";
const CANONICAL_SPECIAL_MODE: &[u8; 8] = b"0       ";

/// Options controlling deterministic GNU `ar` archive canonicalization.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArCanonicalizeOptions {
    /// When `true` and the archive contains no GNU symbol table (`/` or
    /// `/SYM64/`), sort regular members deterministically by resolved member
    /// name (with payload bytes as deterministic tie-breaker) while keeping
    /// special members (`//`) at the front.
    ///
    /// When a symbol table (`/` or `/SYM64/`) is present, member order is
    /// ALWAYS preserved verbatim so symbol-table byte offsets remain 100%
    /// valid.
    pub sort_regular_members: bool,
}

/// Canonical JSON report emitted by [`canonicalize_ar_archive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub member_count: usize,
    pub headers_normalized: usize,
    pub members_reordered: bool,
    pub has_symbol_table: bool,
}

/// Fail-closed validation or canonicalization error for GNU `ar` archives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArCanonicalizeError {
    InvalidMagic,
    TooManyMembers {
        max: usize,
    },
    TruncatedHeader {
        member_index: usize,
        offset: usize,
    },
    InvalidHeaderAscii {
        member_index: usize,
        offset: usize,
    },
    InvalidHeaderTrailer {
        member_index: usize,
        offset: usize,
    },
    UnsupportedBsdLongName {
        member_index: usize,
    },
    InvalidMemberName {
        member_index: usize,
    },
    DuplicateSpecialMember {
        member_index: usize,
        name: &'static str,
    },
    InvalidHeaderField {
        member_index: usize,
        field: &'static str,
    },
    InvalidMemberSize {
        member_index: usize,
    },
    TruncatedPayload {
        member_index: usize,
        declared_size: usize,
        remaining_bytes: usize,
    },
    InvalidExtendedNameReference {
        member_index: usize,
    },
    InvalidPaddingByte {
        member_index: usize,
        byte: u8,
    },
    ExtendedNameTableOverflow,
}

impl ArCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidMagic => "ar-canonicalize-invalid-magic",
            Self::TooManyMembers { .. } => "ar-canonicalize-too-many-members",
            Self::TruncatedHeader { .. } => "ar-canonicalize-truncated-header",
            Self::InvalidHeaderAscii { .. } => "ar-canonicalize-invalid-header-ascii",
            Self::InvalidHeaderTrailer { .. } => "ar-canonicalize-invalid-header-trailer",
            Self::UnsupportedBsdLongName { .. } => "ar-canonicalize-unsupported-bsd-long-name",
            Self::InvalidMemberName { .. } => "ar-canonicalize-invalid-member-name",
            Self::DuplicateSpecialMember { .. } => "ar-canonicalize-duplicate-special-member",
            Self::InvalidHeaderField { .. } => "ar-canonicalize-invalid-header-field",
            Self::InvalidMemberSize { .. } => "ar-canonicalize-invalid-member-size",
            Self::TruncatedPayload { .. } => "ar-canonicalize-truncated-payload",
            Self::InvalidExtendedNameReference { .. } => "ar-canonicalize-invalid-extended-name",
            Self::InvalidPaddingByte { .. } => "ar-canonicalize-invalid-padding-byte",
            Self::ExtendedNameTableOverflow => "ar-canonicalize-extended-name-table-overflow",
        }
    }
}

impl fmt::Display for ArCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => f.write_str("ar-canonicalize-invalid-magic:missing GNU !<arch>\\n header"),
            Self::TooManyMembers { max } => {
                write!(f, "ar-canonicalize-too-many-members:exceeded maximum {max} members")
            }
            Self::TruncatedHeader { member_index, offset } => {
                write!(f, "ar-canonicalize-truncated-header:member={member_index}:offset={offset}")
            }
            Self::InvalidHeaderAscii { member_index, offset } => {
                write!(f, "ar-canonicalize-invalid-header-ascii:member={member_index}:offset={offset}")
            }
            Self::InvalidHeaderTrailer { member_index, offset } => {
                write!(f, "ar-canonicalize-invalid-header-trailer:member={member_index}:offset={offset}")
            }
            Self::UnsupportedBsdLongName { member_index } => {
                write!(f, "ar-canonicalize-unsupported-bsd-long-name:member={member_index}")
            }
            Self::InvalidMemberName { member_index } => {
                write!(f, "ar-canonicalize-invalid-member-name:member={member_index}")
            }
            Self::DuplicateSpecialMember { member_index, name } => {
                write!(f, "ar-canonicalize-duplicate-special-member:member={member_index}:name={name}")
            }
            Self::InvalidHeaderField { member_index, field } => {
                write!(f, "ar-canonicalize-invalid-header-field:member={member_index}:field={field}")
            }
            Self::InvalidMemberSize { member_index } => {
                write!(f, "ar-canonicalize-invalid-member-size:member={member_index}")
            }
            Self::TruncatedPayload {
                member_index,
                declared_size,
                remaining_bytes,
            } => write!(
                f,
                "ar-canonicalize-truncated-payload:member={member_index}:declared={declared_size}:remaining={remaining_bytes}"
            ),
            Self::InvalidExtendedNameReference { member_index } => {
                write!(f, "ar-canonicalize-invalid-extended-name:member={member_index}")
            }
            Self::InvalidPaddingByte { member_index, byte } => {
                write!(f, "ar-canonicalize-invalid-padding-byte:member={member_index}:byte=0x{byte:02x}")
            }
            Self::ExtendedNameTableOverflow => {
                f.write_str("ar-canonicalize-extended-name-table-overflow:extended name offset exceeds field width")
            }
        }
    }
}

impl core::error::Error for ArCanonicalizeError {}

/// Returns `true` when `bytes` begins with the 8-byte GNU `ar` magic header
/// (`!<arch>\n`).
#[must_use]
pub fn has_gnu_ar_magic(bytes: &[u8]) -> bool {
    bytes.len() >= AR_MAGIC.len() && &bytes[..AR_MAGIC.len()] == AR_MAGIC
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArMemberKind {
    SymbolTable32,
    SymbolTable64,
    ExtendedNameTable,
    RegularShort,
    RegularExtended,
}

impl ArMemberKind {
    const fn is_special(self) -> bool {
        matches!(self, Self::SymbolTable32 | Self::SymbolTable64 | Self::ExtendedNameTable)
    }

    const fn is_symbol_table(self) -> bool {
        matches!(self, Self::SymbolTable32 | Self::SymbolTable64)
    }
}

struct ParsedMember<'a> {
    original_index: usize,
    original_offset: usize,
    kind: ArMemberKind,
    resolved_name: String,
    raw_header: [u8; AR_HEADER_BYTES],
    payload: &'a [u8],
}

struct ParsedArchive<'a> {
    members: Vec<ParsedMember<'a>>,
    has_symbol_table: bool,
}

struct ParseState<'a> {
    has_symbol_table: bool,
    extended_names: Option<&'a [u8]>,
}

/// Strictly validate and canonicalize a GNU `ar` archive (`!<arch>\n`).
///
/// Guarantees:
/// - **Fail-closed validation**: rejects non-GNU magic, truncated headers or payloads, invalid
///   trailers, non-ASCII headers, invalid numeric fields, non-newline odd-size padding, BSD `#1/`
///   long names, invalid extended name table references, duplicate special members, and member
///   counts above [`MAX_AR_CANONICALIZE_MEMBERS`].
/// - **Symbol-table safety**: when `/` or `/SYM64/` is present, NEVER reorders members or alters
///   any member byte offset; only normalizes header `mtime` (`"0           "`), `uid` (`"0     "`),
///   `gid` (`"0     "`), and `mode` (`"100644  "` for regular members, `"0       "` for special
///   members).
/// - **Deterministic ordering**: when no symbol table is present and `options.sort_regular_members`
///   is `true`, keeps `//` at the front, sorts regular members deterministically by
///   `(resolved_name, payload, raw_name)`, and rebuilds `//` deterministically if extended names
///   are used.
/// - **Idempotence**: re-running `canonicalize_ar_archive` on its own output with the same
///   `options` ALWAYS returns `changed == false`, `headers_normalized == 0`, `members_reordered ==
///   false`, and byte-identical output.
pub fn canonicalize_ar_archive(
    bytes: &[u8],
    options: ArCanonicalizeOptions,
) -> Result<(Vec<u8>, ArCanonicalizeReport), ArCanonicalizeError> {
    let input_blake3 = blake3::hash(bytes).to_hex().to_string();
    let parsed = parse_ar_archive_strict(bytes)?;

    let (output, headers_normalized, members_reordered) = if !parsed.has_symbol_table && options.sort_regular_members {
        emit_sorted_regular_members(&parsed)?
    } else {
        let (out, normalized) = emit_in_place_order(&parsed)?;
        (out, normalized, false)
    };

    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != bytes;
    let member_count = parsed.members.len();

    assert_eq!(changed, output.as_slice() != bytes);
    if parsed.has_symbol_table {
        assert!(!members_reordered);
    }
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert_eq!(headers_normalized, 0);
        assert!(!members_reordered);
    }

    Ok((output, ArCanonicalizeReport {
        schema: AR_CANONICALIZE_REPORT_SCHEMA.to_string(),
        input_blake3,
        output_blake3,
        changed,
        member_count,
        headers_normalized,
        members_reordered,
        has_symbol_table: parsed.has_symbol_table,
    }))
}

fn parse_ar_archive_strict(bytes: &[u8]) -> Result<ParsedArchive<'_>, ArCanonicalizeError> {
    if !has_gnu_ar_magic(bytes) {
        return Err(ArCanonicalizeError::InvalidMagic);
    }

    let mut offset = AR_MAGIC.len();
    let mut members = Vec::new();
    let mut state = ParseState {
        has_symbol_table: false,
        extended_names: None,
    };

    while offset < bytes.len() {
        let member_index = members.len();
        if member_index >= MAX_AR_CANONICALIZE_MEMBERS {
            return Err(ArCanonicalizeError::TooManyMembers {
                max: MAX_AR_CANONICALIZE_MEMBERS,
            });
        }
        let (member, next_offset) = parse_ar_member_strict(bytes, offset, member_index, &mut state)?;
        assert!(next_offset > offset);
        members.push(member);
        offset = next_offset;
    }

    assert_eq!(offset, bytes.len());
    Ok(ParsedArchive {
        members,
        has_symbol_table: state.has_symbol_table,
    })
}

fn parse_ar_member_strict<'a>(
    bytes: &'a [u8],
    offset: usize,
    member_index: usize,
    state: &mut ParseState<'a>,
) -> Result<(ParsedMember<'a>, usize), ArCanonicalizeError> {
    let header_end = offset
        .checked_add(AR_HEADER_BYTES)
        .filter(|&end| end <= bytes.len())
        .ok_or(ArCanonicalizeError::TruncatedHeader { member_index, offset })?;

    let header_slice = &bytes[offset..header_end];
    if &header_slice[58..60] != AR_HEADER_TRAILER {
        return Err(ArCanonicalizeError::InvalidHeaderTrailer { member_index, offset });
    }
    if header_slice[0..58].iter().any(|&byte| !(0x20..=0x7e).contains(&byte)) {
        return Err(ArCanonicalizeError::InvalidHeaderAscii { member_index, offset });
    }

    validate_decimal_field_optional(&header_slice[16..28], member_index, "mtime")?;
    validate_decimal_field_optional(&header_slice[28..34], member_index, "uid")?;
    validate_decimal_field_optional(&header_slice[34..40], member_index, "gid")?;
    validate_octal_field_optional(&header_slice[40..48], member_index, "mode")?;
    let size_bytes = parse_member_size(&header_slice[48..58], member_index)?;

    let remaining_bytes = bytes.len().saturating_sub(header_end);
    let payload_end = header_end.checked_add(size_bytes).filter(|&end| end <= bytes.len()).ok_or(
        ArCanonicalizeError::TruncatedPayload {
            member_index,
            declared_size: size_bytes,
            remaining_bytes,
        },
    )?;
    let payload = &bytes[header_end..payload_end];

    let raw_name = trim_ascii_spaces(&header_slice[0..16]);
    let (kind, resolved_name) = classify_and_resolve_member_name(raw_name, payload, member_index, state)?;

    let next_offset = advance_past_padding(bytes, payload_end, size_bytes, member_index)?;
    let mut raw_header = [0u8; AR_HEADER_BYTES];
    raw_header.copy_from_slice(header_slice);

    Ok((
        ParsedMember {
            original_index: member_index,
            original_offset: offset,
            kind,
            resolved_name,
            raw_header,
            payload,
        },
        next_offset,
    ))
}

fn classify_and_resolve_member_name<'a>(
    raw_name: &[u8],
    payload: &'a [u8],
    member_index: usize,
    state: &mut ParseState<'a>,
) -> Result<(ArMemberKind, String), ArCanonicalizeError> {
    if raw_name.is_empty() {
        return Err(ArCanonicalizeError::InvalidMemberName { member_index });
    }
    if raw_name.starts_with(b"#1/") {
        return Err(ArCanonicalizeError::UnsupportedBsdLongName { member_index });
    }
    if raw_name == b"/" {
        if state.has_symbol_table {
            return Err(ArCanonicalizeError::DuplicateSpecialMember {
                member_index,
                name: "/",
            });
        }
        state.has_symbol_table = true;
        return Ok((ArMemberKind::SymbolTable32, "/".to_string()));
    }
    if raw_name == b"/SYM64/" {
        if state.has_symbol_table {
            return Err(ArCanonicalizeError::DuplicateSpecialMember {
                member_index,
                name: "/SYM64/",
            });
        }
        state.has_symbol_table = true;
        return Ok((ArMemberKind::SymbolTable64, "/SYM64/".to_string()));
    }
    if raw_name == b"//" {
        if state.extended_names.is_some() {
            return Err(ArCanonicalizeError::DuplicateSpecialMember {
                member_index,
                name: "//",
            });
        }
        state.extended_names = Some(payload);
        return Ok((ArMemberKind::ExtendedNameTable, "//".to_string()));
    }
    if let Some(ext_offset_bytes) = raw_name.strip_prefix(b"/") {
        if ext_offset_bytes.is_empty() || !ext_offset_bytes.iter().all(u8::is_ascii_digit) {
            return Err(ArCanonicalizeError::InvalidMemberName { member_index });
        }
        let resolved = resolve_extended_name_strict(state.extended_names, ext_offset_bytes, member_index)?;
        return Ok((ArMemberKind::RegularExtended, resolved));
    }

    let trimmed = raw_name.strip_suffix(b"/").unwrap_or(raw_name);
    if trimmed.is_empty() {
        return Err(ArCanonicalizeError::InvalidMemberName { member_index });
    }
    let resolved = core::str::from_utf8(trimmed)
        .map_err(|_| ArCanonicalizeError::InvalidMemberName { member_index })?
        .to_string();
    Ok((ArMemberKind::RegularShort, resolved))
}

fn resolve_extended_name_strict(
    extended_names: Option<&[u8]>,
    offset_bytes: &[u8],
    member_index: usize,
) -> Result<String, ArCanonicalizeError> {
    let table = extended_names.ok_or(ArCanonicalizeError::InvalidExtendedNameReference { member_index })?;
    let offset_str = core::str::from_utf8(offset_bytes)
        .map_err(|_| ArCanonicalizeError::InvalidExtendedNameReference { member_index })?;
    let start = offset_str
        .parse::<usize>()
        .map_err(|_| ArCanonicalizeError::InvalidExtendedNameReference { member_index })?;
    if start >= table.len() {
        return Err(ArCanonicalizeError::InvalidExtendedNameReference { member_index });
    }

    let limit = table.len().min(start.saturating_add(MAX_AR_EXTENDED_NAME_BYTES));
    let slice = &table[start..limit];
    let mut end = 0usize;
    let mut saw_terminator = false;
    while end < slice.len() {
        if slice[end] == b'/' || slice[end] == b'\n' || slice[end] == 0 {
            saw_terminator = true;
            break;
        }
        end = end.saturating_add(1);
    }
    if end == 0 || (!saw_terminator && start.saturating_add(end) < table.len()) {
        return Err(ArCanonicalizeError::InvalidExtendedNameReference { member_index });
    }
    let name = core::str::from_utf8(&slice[..end])
        .map_err(|_| ArCanonicalizeError::InvalidExtendedNameReference { member_index })?;
    Ok(name.to_string())
}

fn validate_decimal_field_optional(
    field_bytes: &[u8],
    member_index: usize,
    field: &'static str,
) -> Result<(), ArCanonicalizeError> {
    let trimmed = trim_ascii_spaces(field_bytes);
    if trimmed.is_empty() || trimmed.iter().all(u8::is_ascii_digit) {
        Ok(())
    } else {
        Err(ArCanonicalizeError::InvalidHeaderField { member_index, field })
    }
}

fn validate_octal_field_optional(
    field_bytes: &[u8],
    member_index: usize,
    field: &'static str,
) -> Result<(), ArCanonicalizeError> {
    let trimmed = trim_ascii_spaces(field_bytes);
    if trimmed.is_empty() || trimmed.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
        Ok(())
    } else {
        Err(ArCanonicalizeError::InvalidHeaderField { member_index, field })
    }
}

fn parse_member_size(size_bytes: &[u8], member_index: usize) -> Result<usize, ArCanonicalizeError> {
    let trimmed = trim_ascii_spaces(size_bytes);
    if trimmed.is_empty() || !trimmed.iter().all(u8::is_ascii_digit) {
        return Err(ArCanonicalizeError::InvalidMemberSize { member_index });
    }
    let size_str =
        core::str::from_utf8(trimmed).map_err(|_| ArCanonicalizeError::InvalidMemberSize { member_index })?;
    size_str.parse::<usize>().map_err(|_| ArCanonicalizeError::InvalidMemberSize { member_index })
}

fn advance_past_padding(
    bytes: &[u8],
    payload_end: usize,
    size_bytes: usize,
    member_index: usize,
) -> Result<usize, ArCanonicalizeError> {
    if size_bytes.is_multiple_of(2) {
        return Ok(payload_end);
    }
    if payload_end < bytes.len() {
        let pad_byte = bytes[payload_end];
        if pad_byte != b'\n' {
            return Err(ArCanonicalizeError::InvalidPaddingByte {
                member_index,
                byte: pad_byte,
            });
        }
        return payload_end.checked_add(1).ok_or(ArCanonicalizeError::TruncatedPayload {
            member_index,
            declared_size: size_bytes,
            remaining_bytes: 0,
        });
    }
    Ok(payload_end)
}

fn emit_in_place_order(parsed: &ParsedArchive<'_>) -> Result<(Vec<u8>, usize), ArCanonicalizeError> {
    let mut output = Vec::with_capacity(estimate_output_capacity(&parsed.members));
    output.extend_from_slice(AR_MAGIC);
    let mut headers_normalized = 0usize;

    for member in &parsed.members {
        assert_eq!(output.len(), member.original_offset);
        let canonical_header = build_canonical_header(&member.raw_header, member.kind, None, None)?;
        if canonical_header != member.raw_header {
            headers_normalized = headers_normalized.saturating_add(1);
        }
        output.extend_from_slice(&canonical_header);
        output.extend_from_slice(member.payload);
        if !member.payload.len().is_multiple_of(2) {
            output.push(b'\n');
        }
    }

    Ok((output, headers_normalized))
}

fn emit_sorted_regular_members(parsed: &ParsedArchive<'_>) -> Result<(Vec<u8>, usize, bool), ArCanonicalizeError> {
    assert!(!parsed.has_symbol_table);

    let mut special_members: Vec<&ParsedMember<'_>> = Vec::new();
    let mut regular_members: Vec<&ParsedMember<'_>> = Vec::new();
    for member in &parsed.members {
        assert!(!member.kind.is_symbol_table());
        if member.kind.is_special() {
            special_members.push(member);
        } else {
            regular_members.push(member);
        }
    }

    regular_members.sort_by(|left, right| {
        left.resolved_name
            .cmp(&right.resolved_name)
            .then_with(|| left.payload.cmp(right.payload))
            .then_with(|| left.raw_header[0..16].cmp(&right.raw_header[0..16]))
    });

    let members_reordered = special_members
        .iter()
        .chain(regular_members.iter())
        .enumerate()
        .any(|(new_index, member)| member.original_index != new_index);

    let has_extended_regular = regular_members.iter().any(|member| member.kind == ArMemberKind::RegularExtended);
    let rebuilt_extended = if has_extended_regular {
        Some(rebuild_extended_name_table(&regular_members)?)
    } else {
        None
    };

    let mut output = Vec::with_capacity(estimate_output_capacity(&parsed.members));
    output.extend_from_slice(AR_MAGIC);
    let mut headers_normalized = 0usize;

    for member in &special_members {
        if member.kind == ArMemberKind::ExtendedNameTable
            && let Some((table_bytes, _)) = &rebuilt_extended
        {
            let canonical_header =
                build_canonical_header(&member.raw_header, member.kind, None, Some(table_bytes.len()))?;
            if canonical_header != member.raw_header {
                headers_normalized = headers_normalized.saturating_add(1);
            }
            output.extend_from_slice(&canonical_header);
            output.extend_from_slice(table_bytes);
            if !table_bytes.len().is_multiple_of(2) {
                output.push(b'\n');
            }
        } else {
            let canonical_header = build_canonical_header(&member.raw_header, member.kind, None, None)?;
            if canonical_header != member.raw_header {
                headers_normalized = headers_normalized.saturating_add(1);
            }
            output.extend_from_slice(&canonical_header);
            output.extend_from_slice(member.payload);
            if !member.payload.len().is_multiple_of(2) {
                output.push(b'\n');
            }
        }
    }

    for member in &regular_members {
        let name_override = if member.kind == ArMemberKind::RegularExtended {
            let (_, offsets) = rebuilt_extended.as_ref().ok_or(ArCanonicalizeError::ExtendedNameTableOverflow)?;
            let new_offset = offsets
                .get(member.resolved_name.as_str())
                .copied()
                .ok_or(ArCanonicalizeError::ExtendedNameTableOverflow)?;
            Some(format_extended_name_field(new_offset)?)
        } else {
            None
        };
        let canonical_header = build_canonical_header(&member.raw_header, member.kind, name_override.as_ref(), None)?;
        if canonical_header != member.raw_header {
            headers_normalized = headers_normalized.saturating_add(1);
        }
        output.extend_from_slice(&canonical_header);
        output.extend_from_slice(member.payload);
        if !member.payload.len().is_multiple_of(2) {
            output.push(b'\n');
        }
    }

    Ok((output, headers_normalized, members_reordered))
}

fn rebuild_extended_name_table<'a>(
    sorted_regular_members: &[&'a ParsedMember<'a>],
) -> Result<(Vec<u8>, BTreeMap<&'a str, usize>), ArCanonicalizeError> {
    let mut table = Vec::new();
    let mut offsets = BTreeMap::new();
    for member in sorted_regular_members {
        if member.kind != ArMemberKind::RegularExtended {
            continue;
        }
        if offsets.contains_key(member.resolved_name.as_str()) {
            continue;
        }
        let start = table.len();
        offsets.insert(member.resolved_name.as_str(), start);
        table.extend_from_slice(member.resolved_name.as_bytes());
        table.extend_from_slice(b"/\n");
    }
    Ok((table, offsets))
}

fn format_extended_name_field(offset: usize) -> Result<[u8; 16], ArCanonicalizeError> {
    let text = format!("/{offset}");
    if text.len() > 16 {
        return Err(ArCanonicalizeError::ExtendedNameTableOverflow);
    }
    let mut field = [b' '; 16];
    field[..text.len()].copy_from_slice(text.as_bytes());
    Ok(field)
}

fn build_canonical_header(
    raw_header: &[u8; AR_HEADER_BYTES],
    kind: ArMemberKind,
    name_override: Option<&[u8; 16]>,
    size_override: Option<usize>,
) -> Result<[u8; AR_HEADER_BYTES], ArCanonicalizeError> {
    let mut header = *raw_header;
    if let Some(name_field) = name_override {
        header[0..16].copy_from_slice(name_field);
    }
    header[16..28].copy_from_slice(CANONICAL_MTIME);
    header[28..34].copy_from_slice(CANONICAL_UID);
    header[34..40].copy_from_slice(CANONICAL_GID);
    if kind.is_special() {
        header[40..48].copy_from_slice(CANONICAL_SPECIAL_MODE);
    } else {
        header[40..48].copy_from_slice(CANONICAL_REGULAR_MODE);
    }
    if let Some(size_bytes) = size_override {
        let size_text = format!("{size_bytes}");
        if size_text.len() > 10 {
            return Err(ArCanonicalizeError::ExtendedNameTableOverflow);
        }
        let mut size_field = [b' '; 10];
        size_field[..size_text.len()].copy_from_slice(size_text.as_bytes());
        header[48..58].copy_from_slice(&size_field);
    }
    header[58..60].copy_from_slice(AR_HEADER_TRAILER);
    Ok(header)
}

fn estimate_output_capacity(members: &[ParsedMember<'_>]) -> usize {
    let mut total = AR_MAGIC.len();
    for member in members {
        total = total.saturating_add(AR_HEADER_BYTES).saturating_add(member.payload.len());
        if !member.payload.len().is_multiple_of(2) {
            total = total.saturating_add(1);
        }
    }
    total
}

pub(crate) fn trim_ascii_spaces(mut bytes: &[u8]) -> &[u8] {
    while let Some((&b' ', rest)) = bytes.split_first() {
        bytes = rest;
    }
    while let Some((&b' ', rest)) = bytes.split_last() {
        bytes = rest;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::repro_diff::DivergenceCategory;
    use crate::repro_diff::ReproDiffOptions;
    use crate::repro_diff::classify_artifact_divergence;
    use crate::repro_diff::parse_gnu_ar_members;

    fn make_member(name: &str, mtime: &str, uid: &str, gid: &str, mode: &str, payload: &[u8]) -> Vec<u8> {
        let header = format!("{name:<16}{mtime:<12}{uid:<6}{gid:<6}{mode:<8}{:<10}`\n", payload.len());
        assert_eq!(header.len(), AR_HEADER_BYTES);
        let mut out = Vec::with_capacity(AR_HEADER_BYTES + payload.len() + 1);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(payload);
        if !payload.len().is_multiple_of(2) {
            out.push(b'\n');
        }
        out
    }

    fn make_archive(members: &[Vec<u8>]) -> Vec<u8> {
        let mut out = AR_MAGIC.to_vec();
        for member in members {
            out.extend_from_slice(member);
        }
        out
    }

    #[test]
    fn normalizes_metadata_from_timestamp_leak_to_identical_and_is_idempotent() {
        let left = make_archive(&[
            make_member("alpha.o/", "1700000100", "1000", "100", "100644", b"\x7fELF-alpha"),
            make_member("beta.o/", "1700000200", "1000", "100", "644", b"odd"),
        ]);
        let right = make_archive(&[
            make_member("alpha.o/", "1800000999", "0", "0", "100755", b"\x7fELF-alpha"),
            make_member("beta.o/", "1900000001", "501", "20", "100640", b"odd"),
        ]);

        let before = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!before.identical);
        assert_eq!(before.primary_category, DivergenceCategory::TimestampLeak);

        let (left_canon, left_report) =
            canonicalize_ar_archive(&left, ArCanonicalizeOptions::default()).expect("canonicalize left");
        let (right_canon, right_report) =
            canonicalize_ar_archive(&right, ArCanonicalizeOptions::default()).expect("canonicalize right");

        assert!(left_report.changed);
        assert_eq!(left_report.member_count, 2);
        assert_eq!(left_report.headers_normalized, 2);
        assert!(!left_report.members_reordered);
        assert!(!left_report.has_symbol_table);
        assert_eq!(left_report.schema, AR_CANONICALIZE_REPORT_SCHEMA);

        assert!(right_report.changed);
        assert_eq!(right_report.headers_normalized, 2);
        assert_eq!(left_canon, right_canon);
        assert_eq!(left_report.output_blake3, right_report.output_blake3);

        let after = classify_artifact_divergence(&left_canon, &right_canon, &ReproDiffOptions::default());
        assert!(after.identical);
        assert_eq!(after.primary_category, DivergenceCategory::Identical);

        // Idempotence: second pass must report changed == false and byte-identical output.
        let (second_pass, second_report) =
            canonicalize_ar_archive(&left_canon, ArCanonicalizeOptions::default()).expect("second pass");
        assert!(!second_report.changed);
        assert_eq!(second_report.headers_normalized, 0);
        assert!(!second_report.members_reordered);
        assert_eq!(second_pass, left_canon);
        assert_eq!(second_report.input_blake3, second_report.output_blake3);
    }

    #[test]
    fn sorts_symbol_table_free_archives_from_readdir_order_leak_to_identical() {
        let left = make_archive(&[
            make_member("a.o/", "1700000001", "1000", "1000", "100644", b"payload-a"),
            make_member("b.o/", "1700000002", "1000", "1000", "100644", b"payload-b-odd"),
            make_member("c.o/", "1700000003", "1000", "1000", "100644", b"payload-c"),
        ]);
        let right = make_archive(&[
            make_member("c.o/", "1700000003", "1000", "1000", "100644", b"payload-c"),
            make_member("a.o/", "1700000001", "1000", "1000", "100644", b"payload-a"),
            make_member("b.o/", "1700000002", "1000", "1000", "100644", b"payload-b-odd"),
        ]);

        let before = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!before.identical);
        assert_eq!(before.primary_category, DivergenceCategory::ReaddirOrderLeak);

        let opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let (left_canon, left_report) = canonicalize_ar_archive(&left, opts).expect("canon left");
        let (right_canon, right_report) = canonicalize_ar_archive(&right, opts).expect("canon right");

        assert!(!left_report.members_reordered);
        assert!(right_report.members_reordered);
        assert!(!left_report.has_symbol_table);
        assert!(!right_report.has_symbol_table);
        assert_eq!(left_canon, right_canon);

        let after = classify_artifact_divergence(&left_canon, &right_canon, &ReproDiffOptions::default());
        assert!(after.identical);
        assert_eq!(after.primary_category, DivergenceCategory::Identical);

        // Idempotent on second pass.
        let (pass2, report2) = canonicalize_ar_archive(&right_canon, opts).expect("pass 2");
        assert!(!report2.changed);
        assert!(!report2.members_reordered);
        assert_eq!(report2.headers_normalized, 0);
        assert_eq!(pass2, right_canon);
    }

    #[test]
    fn sorts_extended_long_name_members_and_rebuilds_extended_table_deterministically() {
        let ext_a = b"very_long_member_alpha_001.rcgu.o/\nvery_long_member_zeta_002.rcgu.o/\n";
        let left = make_archive(&[
            make_member("//", "", "", "", "", ext_a),
            make_member("/0", "111", "1000", "1000", "644", b"alpha-body"),
            make_member("/35", "222", "1000", "1000", "644", b"zeta-body"),
        ]);

        let ext_b = b"very_long_member_zeta_002.rcgu.o/\nvery_long_member_alpha_001.rcgu.o/\n";
        let right = make_archive(&[
            make_member("//", "999", "0", "0", "0", ext_b),
            make_member("/0", "333", "0", "0", "100644", b"zeta-body"),
            make_member("/34", "444", "0", "0", "100644", b"alpha-body"),
        ]);

        let opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let (left_canon, _) = canonicalize_ar_archive(&left, opts).expect("canon left");
        let (right_canon, right_report) = canonicalize_ar_archive(&right, opts).expect("canon right");

        assert!(right_report.members_reordered);
        assert_eq!(left_canon, right_canon);

        let members = parse_gnu_ar_members(&right_canon).expect("parse canonicalized");
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].name, "//");
        assert_eq!(members[1].name, "very_long_member_alpha_001.rcgu.o");
        assert_eq!(members[2].name, "very_long_member_zeta_002.rcgu.o");

        let (pass2, report2) = canonicalize_ar_archive(&right_canon, opts).expect("pass2");
        assert!(!report2.changed);
        assert_eq!(pass2, right_canon);
    }

    #[test]
    fn symbol_table_archive_preserves_every_member_offset_even_with_sort_enabled() {
        let symtab_payload = vec![0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x80, b'f', b'o', b'o', 0x00];
        let ext_table = b"libexample_very_long_unit_name.rcgu.o/\n";
        let m_sym = make_member("/", "1700000123", "1000", "1000", "0", &symtab_payload);
        let m_ext = make_member("//", "", "", "", "", ext_table);
        let m_zeta = make_member("zeta.o/", "1700000456", "1000", "100", "644", b"zeta-code");
        let m_alpha = make_member("/0", "1700000789", "501", "20", "100755", b"alpha-code-even!");

        let archive = make_archive(&[m_sym.clone(), m_ext.clone(), m_zeta.clone(), m_alpha.clone()]);

        // Record exact byte offsets of each member before canonicalization.
        let expected_offsets = [
            AR_MAGIC.len(),
            AR_MAGIC.len() + m_sym.len(),
            AR_MAGIC.len() + m_sym.len() + m_ext.len(),
            AR_MAGIC.len() + m_sym.len() + m_ext.len() + m_zeta.len(),
        ];

        // Even with sort_regular_members = true, symbol table MUST prevent reordering.
        let opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let (canon, report) = canonicalize_ar_archive(&archive, opts).expect("canon symtab archive");

        assert!(report.changed);
        assert!(report.has_symbol_table);
        assert!(!report.members_reordered);
        assert_eq!(report.member_count, 4);
        assert_eq!(report.headers_normalized, 4);
        assert_eq!(canon.len(), archive.len());

        // Verify every single member sits at its EXACT original byte offset with normalized metadata.
        let parsed = parse_ar_archive_strict(&canon).expect("re-parse canonicalized");
        let actual_offsets: Vec<usize> = parsed.members.iter().map(|m| m.original_offset).collect();
        assert_eq!(actual_offsets, expected_offsets);
        assert_eq!(parsed.members[0].resolved_name, "/");
        assert_eq!(parsed.members[1].resolved_name, "//");
        assert_eq!(parsed.members[2].resolved_name, "zeta.o");
        assert_eq!(parsed.members[3].resolved_name, "libexample_very_long_unit_name.rcgu.o");

        for member in &parsed.members {
            assert_eq!(&member.raw_header[16..28], CANONICAL_MTIME);
            assert_eq!(&member.raw_header[28..34], CANONICAL_UID);
            assert_eq!(&member.raw_header[34..40], CANONICAL_GID);
            if member.kind.is_special() {
                assert_eq!(&member.raw_header[40..48], CANONICAL_SPECIAL_MODE);
            } else {
                assert_eq!(&member.raw_header[40..48], CANONICAL_REGULAR_MODE);
            }
        }

        // Second pass must be strictly idempotent.
        let (pass2, report2) = canonicalize_ar_archive(&canon, opts).expect("second pass");
        assert!(!report2.changed);
        assert_eq!(report2.headers_normalized, 0);
        assert!(!report2.members_reordered);
        assert!(report2.has_symbol_table);
        assert_eq!(pass2, canon);
    }

    #[test]
    fn sym64_table_also_preserves_member_offsets_and_is_idempotent() {
        let archive = make_archive(&[
            make_member("/SYM64/", "1700000100", "1000", "1000", "0", &[0u8; 16]),
            make_member("z.o/", "1700000200", "1000", "1000", "644", b"zz"),
            make_member("a.o/", "1700000300", "1000", "1000", "644", b"aa"),
        ]);
        let (canon, report) = canonicalize_ar_archive(&archive, ArCanonicalizeOptions {
            sort_regular_members: true,
        })
        .expect("canon sym64");
        assert!(report.has_symbol_table);
        assert!(!report.members_reordered);
        assert_eq!(canon.len(), archive.len());

        let (pass2, report2) = canonicalize_ar_archive(&canon, ArCanonicalizeOptions {
            sort_regular_members: true,
        })
        .expect("pass2 sym64");
        assert!(!report2.changed);
        assert_eq!(pass2, canon);
    }

    #[test]
    fn malformed_truncated_and_bsd_archives_fail_closed() {
        // Invalid magic
        assert_eq!(
            canonicalize_ar_archive(b"not-an-archive", ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::InvalidMagic
        );

        // Truncated header
        let mut trunc_hdr = AR_MAGIC.to_vec();
        trunc_hdr.extend_from_slice(b"short-header");
        assert!(matches!(
            canonicalize_ar_archive(&trunc_hdr, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::TruncatedHeader { member_index: 0, .. }
        ));

        // Invalid trailer
        let mut bad_trailer = make_archive(&[make_member("a.o/", "0", "0", "0", "100644", b"ok")]);
        let trailer_idx = AR_MAGIC.len() + 58;
        bad_trailer[trailer_idx] = b'X';
        assert!(matches!(
            canonicalize_ar_archive(&bad_trailer, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::InvalidHeaderTrailer { member_index: 0, .. }
        ));

        // Truncated payload
        let mut trunc_payload = make_archive(&[make_member("a.o/", "0", "0", "0", "100644", b"abcdef")]);
        trunc_payload.truncate(trunc_payload.len() - 2);
        assert!(matches!(
            canonicalize_ar_archive(&trunc_payload, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::TruncatedPayload {
                member_index: 0,
                declared_size: 6,
                remaining_bytes: 4
            }
        ));

        // BSD #1/ long name rejected fail-closed
        let bsd_archive = make_archive(&[make_member(
            "#1/20",
            "0",
            "0",
            "0",
            "100644",
            b"long_bsd_name.o\0\0\0\0\0data",
        )]);
        assert_eq!(
            canonicalize_ar_archive(&bsd_archive, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::UnsupportedBsdLongName { member_index: 0 }
        );

        // Invalid padding byte after odd-sized member
        let mut bad_pad = make_archive(&[
            make_member("odd.o/", "0", "0", "0", "100644", b"123"),
            make_member("two.o/", "0", "0", "0", "100644", b"4567"),
        ]);
        let pad_offset = AR_MAGIC.len() + AR_HEADER_BYTES + 3;
        bad_pad[pad_offset] = 0x00;
        assert_eq!(
            canonicalize_ar_archive(&bad_pad, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::InvalidPaddingByte {
                member_index: 0,
                byte: 0x00
            }
        );

        // Extended name reference without // table
        let missing_ext = make_archive(&[make_member("/0", "0", "0", "0", "100644", b"data")]);
        assert_eq!(
            canonicalize_ar_archive(&missing_ext, ArCanonicalizeOptions::default()).unwrap_err(),
            ArCanonicalizeError::InvalidExtendedNameReference { member_index: 0 }
        );

        // Empty valid archive succeeds idempotently
        let (empty_out, empty_report) =
            canonicalize_ar_archive(AR_MAGIC, ArCanonicalizeOptions::default()).expect("empty archive");
        assert_eq!(empty_out, AR_MAGIC);
        assert!(!empty_report.changed);
        assert_eq!(empty_report.member_count, 0);
    }
}
