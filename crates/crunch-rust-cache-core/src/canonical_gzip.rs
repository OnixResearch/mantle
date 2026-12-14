#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic RFC-1952 Gzip header
//! canonicalizer for Mantle reproducible builds.
//!
//! Standard `gzip` outputs embed non-deterministic host metadata inside the
//! RFC-1952 member header (`MTIME`, original filename `FNAME`, `FCOMMENT`,
//! `FEXTRA`, `FHCRC`, `FTEXT`, compression-level hint `XFL`, and host `OS`
//! byte) even when the DEFLATE payload and CRC-32/ISIZE trailer are identical.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O and zero decompression: it strictly validates the RFC-1952
//! header (including verifying `FHCRC` against the lower 16 bits of IEEE
//! CRC-32 over the preceding header bytes), strips all optional header fields,
//! normalizes the 10-byte fixed header to
//! `[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03]`, and copies the exact
//! DEFLATE payload and 8-byte CRC-32/ISIZE trailer verbatim.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::canonical_zip::ieee_crc32;

/// Schema identifier for canonical JSON RFC-1952 Gzip canonicalization reports.
pub const GZIP_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.gzip-canonicalize.v1";

/// RFC-1952 Gzip magic bytes (`ID1`, `ID2`).
pub const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Fixed byte width of the RFC-1952 Gzip header.
pub const GZIP_HEADER_BYTES: usize = 10;

/// Fixed byte width of the RFC-1952 Gzip trailer (CRC-32 + ISIZE).
pub const GZIP_TRAILER_BYTES: usize = 8;

/// Minimum RFC-1952 stream size for header + trailer (`10 + 8`).
pub const GZIP_MIN_HEADER_AND_TRAILER_BYTES: usize = GZIP_HEADER_BYTES + GZIP_TRAILER_BYTES;

/// Minimum byte length of a valid RFC-1951 DEFLATE block (2 bytes for an empty
/// final fixed-Huffman block `0x03 0x00`).
pub const GZIP_MIN_DEFLATE_BODY_BYTES: usize = 2;

const GZIP_METHOD_DEFLATE: u8 = 8;
const GZIP_FLAG_FHCRC: u8 = 0x02;
const GZIP_FLAG_FEXTRA: u8 = 0x04;
const GZIP_FLAG_FNAME: u8 = 0x08;
const GZIP_FLAG_FCOMMENT: u8 = 0x10;
const GZIP_FLAG_RESERVED_MASK: u8 = 0xE0;

const CANONICAL_GZIP_OS_UNIX: u8 = 0x03;
const CANONICAL_GZIP_HEADER: [u8; GZIP_HEADER_BYTES] = [
    0x1f,
    0x8b,
    GZIP_METHOD_DEFLATE,
    0x00,
    0x00,
    0x00,
    0x00,
    0x00,
    0x00,
    CANONICAL_GZIP_OS_UNIX,
];

/// Canonical JSON report emitted by [`canonicalize_gzip_stream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GzipCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub mtime_cleared: bool,
    pub xfl_normalized: bool,
    pub os_normalized: bool,
    pub extra_stripped: bool,
    pub fname_stripped: bool,
    pub fcomment_stripped: bool,
    pub fhcrc_stripped: bool,
}

/// Fail-closed validation or canonicalization error for RFC-1952 Gzip streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GzipCanonicalizeError {
    InvalidStreamLength { byte_len: usize },
    InvalidMagic,
    UnsupportedCompressionMethod { method: u8 },
    ReservedFlagsSet { flags: u8 },
    TruncatedHeader { field: &'static str, offset: usize },
    UnterminatedHeaderField { field: &'static str, offset: usize },
    InvalidHeaderCrc16 { expected: u16, actual: u16 },
    TruncatedTrailer { remaining_bytes: usize },
    EmptyDeflatePayload { deflate_bytes: usize },
}

impl GzipCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidStreamLength { .. } => "gzip-canonicalize-invalid-stream-length",
            Self::InvalidMagic => "gzip-canonicalize-invalid-magic",
            Self::UnsupportedCompressionMethod { .. } => "gzip-canonicalize-unsupported-method",
            Self::ReservedFlagsSet { .. } => "gzip-canonicalize-reserved-flags-set",
            Self::TruncatedHeader { .. } => "gzip-canonicalize-truncated-header",
            Self::UnterminatedHeaderField { .. } => "gzip-canonicalize-unterminated-header-field",
            Self::InvalidHeaderCrc16 { .. } => "gzip-canonicalize-invalid-header-crc16",
            Self::TruncatedTrailer { .. } => "gzip-canonicalize-truncated-trailer",
            Self::EmptyDeflatePayload { .. } => "gzip-canonicalize-empty-deflate-payload",
        }
    }
}

impl fmt::Display for GzipCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStreamLength { byte_len } => {
                write!(f, "{}:bytes={byte_len}", self.code())
            }
            Self::InvalidMagic => f.write_str(self.code()),
            Self::UnsupportedCompressionMethod { method } => {
                write!(f, "{}:method={method}", self.code())
            }
            Self::ReservedFlagsSet { flags } => {
                write!(f, "{}:flags=0x{flags:02x}", self.code())
            }
            Self::TruncatedHeader { field, offset } | Self::UnterminatedHeaderField { field, offset } => {
                write!(f, "{}:field={field}:offset={offset}", self.code())
            }
            Self::InvalidHeaderCrc16 { expected, actual } => {
                write!(f, "{}:expected=0x{expected:04x}:actual=0x{actual:04x}", self.code())
            }
            Self::TruncatedTrailer { remaining_bytes } => {
                write!(f, "{}:remaining={remaining_bytes}", self.code())
            }
            Self::EmptyDeflatePayload { deflate_bytes } => {
                write!(f, "{}:deflate_bytes={deflate_bytes}", self.code())
            }
        }
    }
}

impl core::error::Error for GzipCanonicalizeError {}

/// Returns `true` when `bytes` begins with a 10-byte RFC-1952 Gzip header
/// (`0x1f 0x8b`, `CM == 8`).
#[must_use]
pub fn has_gzip_header(bytes: &[u8]) -> bool {
    bytes.len() >= GZIP_HEADER_BYTES
        && bytes[0] == GZIP_MAGIC[0]
        && bytes[1] == GZIP_MAGIC[1]
        && bytes[2] == GZIP_METHOD_DEFLATE
}

/// Strictly validate and canonicalize an RFC-1952 Gzip stream without
/// decompressing or recompressing the DEFLATE payload.
///
/// Guarantees:
/// - **Fail-closed validation**: rejects streams shorter than 18 bytes, bad magic (`0x1f 0x8b`),
///   non-DEFLATE compression methods (`CM != 8`), reserved `FLG` bits (`FLG & 0xE0 != 0`),
///   truncated or unterminated optional header fields (`FEXTRA`, `FNAME`, `FCOMMENT`, `FHCRC`),
///   `FHCRC` CRC-16 mismatches, truncated 8-byte trailers, and empty DEFLATE bodies (`< 2` bytes).
/// - **Deterministic header normalization**: rewrites the RFC-1952 header to the canonical 10-byte
///   form `[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03]` (`MTIME = 0`, `XFL = 0`, `OS = 3`
///   Unix, all optional/volatile `FLG` bits cleared) and copies the exact DEFLATE stream and 8-byte
///   CRC-32/ISIZE trailer verbatim.
/// - **Strict idempotence**: running `canonicalize_gzip_stream` a second time ALWAYS returns
///   `changed == false`, all normalization/strip flags `false`, and byte-identical output.
pub fn canonicalize_gzip_stream(input: &[u8]) -> Result<(Vec<u8>, GzipCanonicalizeReport), GzipCanonicalizeError> {
    let input_blake3 = blake3::hash(input).to_hex().to_string();

    if input.len() < GZIP_MIN_HEADER_AND_TRAILER_BYTES {
        return Err(GzipCanonicalizeError::InvalidStreamLength { byte_len: input.len() });
    }
    if input[0] != GZIP_MAGIC[0] || input[1] != GZIP_MAGIC[1] {
        return Err(GzipCanonicalizeError::InvalidMagic);
    }
    let method = input[2];
    if method != GZIP_METHOD_DEFLATE {
        return Err(GzipCanonicalizeError::UnsupportedCompressionMethod { method });
    }
    let flags = input[3];
    if (flags & GZIP_FLAG_RESERVED_MASK) != 0 {
        return Err(GzipCanonicalizeError::ReservedFlagsSet { flags });
    }

    let mtime_cleared = input[4..8] != [0, 0, 0, 0];
    let xfl_normalized = input[8] != 0x00;
    let os_normalized = input[9] != CANONICAL_GZIP_OS_UNIX;

    let mut cursor = GZIP_HEADER_BYTES;
    let extra_stripped = (flags & GZIP_FLAG_FEXTRA) != 0;
    if extra_stripped {
        cursor = skip_fextra(input, cursor)?;
    }

    let fname_stripped = (flags & GZIP_FLAG_FNAME) != 0;
    if fname_stripped {
        cursor = skip_nul_terminated(input, cursor, "FNAME")?;
    }

    let fcomment_stripped = (flags & GZIP_FLAG_FCOMMENT) != 0;
    if fcomment_stripped {
        cursor = skip_nul_terminated(input, cursor, "FCOMMENT")?;
    }

    let fhcrc_stripped = (flags & GZIP_FLAG_FHCRC) != 0;
    if fhcrc_stripped {
        cursor = verify_and_skip_fhcrc(input, cursor)?;
    }

    let remaining = input.len().saturating_sub(cursor);
    if remaining < GZIP_TRAILER_BYTES {
        return Err(GzipCanonicalizeError::TruncatedTrailer {
            remaining_bytes: remaining,
        });
    }
    let deflate_bytes = remaining.saturating_sub(GZIP_TRAILER_BYTES);
    if deflate_bytes < GZIP_MIN_DEFLATE_BODY_BYTES {
        return Err(GzipCanonicalizeError::EmptyDeflatePayload { deflate_bytes });
    }

    let body_and_trailer = &input[cursor..];
    let mut output = Vec::with_capacity(GZIP_HEADER_BYTES.saturating_add(body_and_trailer.len()));
    output.extend_from_slice(&CANONICAL_GZIP_HEADER);
    output.extend_from_slice(body_and_trailer);

    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != input;

    assert_eq!(changed, output.as_slice() != input);
    assert!(output.len() >= GZIP_MIN_HEADER_AND_TRAILER_BYTES.saturating_add(GZIP_MIN_DEFLATE_BODY_BYTES));
    assert_eq!(&output[..GZIP_HEADER_BYTES], &CANONICAL_GZIP_HEADER);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert!(!mtime_cleared);
        assert!(!xfl_normalized);
        assert!(!os_normalized);
        assert!(!extra_stripped);
        assert!(!fname_stripped);
        assert!(!fcomment_stripped);
        assert!(!fhcrc_stripped);
    }

    Ok((output, GzipCanonicalizeReport {
        schema: GZIP_CANONICALIZE_SCHEMA_V1.to_string(),
        input_blake3,
        output_blake3,
        changed,
        mtime_cleared,
        xfl_normalized,
        os_normalized,
        extra_stripped,
        fname_stripped,
        fcomment_stripped,
        fhcrc_stripped,
    }))
}

fn skip_fextra(input: &[u8], offset: usize) -> Result<usize, GzipCanonicalizeError> {
    let xlen_end =
        offset
            .checked_add(2)
            .filter(|&end| end <= input.len())
            .ok_or(GzipCanonicalizeError::TruncatedHeader {
                field: "FEXTRA",
                offset,
            })?;
    let xlen = usize::from(u16::from_le_bytes([input[offset], input[offset + 1]]));
    xlen_end
        .checked_add(xlen)
        .filter(|&end| end <= input.len())
        .ok_or(GzipCanonicalizeError::TruncatedHeader {
            field: "FEXTRA",
            offset,
        })
}

fn skip_nul_terminated(input: &[u8], offset: usize, field: &'static str) -> Result<usize, GzipCanonicalizeError> {
    let Some(rel) = input[offset..].iter().position(|&byte| byte == 0) else {
        return Err(GzipCanonicalizeError::UnterminatedHeaderField { field, offset });
    };
    offset
        .checked_add(rel)
        .and_then(|pos| pos.checked_add(1))
        .ok_or(GzipCanonicalizeError::TruncatedHeader { field, offset })
}

fn verify_and_skip_fhcrc(input: &[u8], offset: usize) -> Result<usize, GzipCanonicalizeError> {
    let crc_end = offset
        .checked_add(2)
        .filter(|&end| end <= input.len())
        .ok_or(GzipCanonicalizeError::TruncatedHeader { field: "FHCRC", offset })?;
    let actual = u16::from_le_bytes([input[offset], input[offset + 1]]);
    let expected = (ieee_crc32(&input[..offset]) & 0xFFFF) as u16;
    if actual != expected {
        return Err(GzipCanonicalizeError::InvalidHeaderCrc16 { expected, actual });
    }
    Ok(crc_end)
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    // Valid RFC-1951 DEFLATE stream for b"hello world\n"
    const DEFLATE_HELLO_WORLD: &[u8] = &[
        0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0x02, 0x00,
    ];

    fn make_raw_gzip(
        mtime: u32,
        xfl: u8,
        os: u8,
        ftext: bool,
        extra: Option<&[u8]>,
        fname: Option<&[u8]>,
        fcomment: Option<&[u8]>,
        with_fhcrc: bool,
        deflate_body: &[u8],
        plain: &[u8],
    ) -> Vec<u8> {
        let mut flg = 0u8;
        if ftext {
            flg |= 0x01;
        }
        if with_fhcrc {
            flg |= GZIP_FLAG_FHCRC;
        }
        if extra.is_some() {
            flg |= GZIP_FLAG_FEXTRA;
        }
        if fname.is_some() {
            flg |= GZIP_FLAG_FNAME;
        }
        if fcomment.is_some() {
            flg |= GZIP_FLAG_FCOMMENT;
        }

        let mut out = Vec::new();
        out.extend_from_slice(&GZIP_MAGIC);
        out.push(GZIP_METHOD_DEFLATE);
        out.push(flg);
        out.extend_from_slice(&mtime.to_le_bytes());
        out.push(xfl);
        out.push(os);

        if let Some(ext) = extra {
            out.extend_from_slice(&(ext.len() as u16).to_le_bytes());
            out.extend_from_slice(ext);
        }
        if let Some(name) = fname {
            out.extend_from_slice(name);
            out.push(0);
        }
        if let Some(comment) = fcomment {
            out.extend_from_slice(comment);
            out.push(0);
        }
        if with_fhcrc {
            let crc16 = (ieee_crc32(&out) & 0xFFFF) as u16;
            out.extend_from_slice(&crc16.to_le_bytes());
        }

        out.extend_from_slice(deflate_body);
        out.extend_from_slice(&ieee_crc32(plain).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn canonicalizes_all_rfc1952_header_metadata_to_identical_bytes_and_is_strictly_idempotent() {
        let gz_a = make_raw_gzip(
            1_700_000_111,
            2,
            0, // FAT/Windows
            true,
            Some(b"AB\x02\x00hi"),
            Some(b"builder-a-artifact.tar"),
            Some(b"built on node a"),
            true,
            DEFLATE_HELLO_WORLD,
            b"hello world\n",
        );
        let gz_b = make_raw_gzip(
            1_850_000_999,
            4,
            7, // macOS
            false,
            None,
            Some(b"builder-b-different-name.tar"),
            None,
            false,
            DEFLATE_HELLO_WORLD,
            b"hello world\n",
        );

        assert!(has_gzip_header(&gz_a));
        assert!(has_gzip_header(&gz_b));
        assert_ne!(gz_a, gz_b);

        let (canon_a, report_a) = canonicalize_gzip_stream(&gz_a).expect("canonicalize gz_a");
        let (canon_b, report_b) = canonicalize_gzip_stream(&gz_b).expect("canonicalize gz_b");

        assert_eq!(report_a.schema, GZIP_CANONICALIZE_SCHEMA_V1);
        assert!(report_a.changed);
        assert!(report_a.mtime_cleared);
        assert!(report_a.xfl_normalized);
        assert!(report_a.os_normalized);
        assert!(report_a.extra_stripped);
        assert!(report_a.fname_stripped);
        assert!(report_a.fcomment_stripped);
        assert!(report_a.fhcrc_stripped);

        assert!(report_b.changed);
        assert!(report_b.mtime_cleared);
        assert!(report_b.xfl_normalized);
        assert!(report_b.os_normalized);
        assert!(!report_b.extra_stripped);
        assert!(report_b.fname_stripped);
        assert!(!report_b.fcomment_stripped);
        assert!(!report_b.fhcrc_stripped);

        assert_eq!(canon_a, canon_b);
        assert_eq!(report_a.output_blake3, report_b.output_blake3);
        assert_eq!(&canon_a[..GZIP_HEADER_BYTES], &CANONICAL_GZIP_HEADER);

        // Strict idempotence on pass 2.
        let (pass2, report2) = canonicalize_gzip_stream(&canon_a).expect("pass 2");
        assert_eq!(pass2, canon_a);
        assert!(!report2.changed);
        assert!(!report2.mtime_cleared);
        assert!(!report2.xfl_normalized);
        assert!(!report2.os_normalized);
        assert!(!report2.extra_stripped);
        assert!(!report2.fname_stripped);
        assert!(!report2.fcomment_stripped);
        assert!(!report2.fhcrc_stripped);
        assert_eq!(report2.input_blake3, report2.output_blake3);
    }

    #[test]
    fn fails_closed_on_invalid_magic_method_reserved_flags_bad_fhcrc_and_truncation() {
        // 1. Too short (< 18 bytes).
        assert!(matches!(
            canonicalize_gzip_stream(&[0x1f, 0x8b, 0x08]),
            Err(GzipCanonicalizeError::InvalidStreamLength { byte_len: 3 })
        ));
        assert!(!has_gzip_header(&[0x1f, 0x8b, 0x08]));

        // 2. Bad magic.
        let mut bad_magic =
            make_raw_gzip(0, 0, 3, false, None, None, None, false, DEFLATE_HELLO_WORLD, b"hello world\n");
        bad_magic[0] = 0x00;
        assert!(matches!(canonicalize_gzip_stream(&bad_magic), Err(GzipCanonicalizeError::InvalidMagic)));

        // 3. Unsupported compression method.
        let mut bad_method =
            make_raw_gzip(0, 0, 3, false, None, None, None, false, DEFLATE_HELLO_WORLD, b"hello world\n");
        bad_method[2] = 9;
        assert!(matches!(
            canonicalize_gzip_stream(&bad_method),
            Err(GzipCanonicalizeError::UnsupportedCompressionMethod { method: 9 })
        ));

        // 4. Reserved FLG bits set.
        let mut reserved =
            make_raw_gzip(0, 0, 3, false, None, None, None, false, DEFLATE_HELLO_WORLD, b"hello world\n");
        reserved[3] = 0x20;
        assert!(matches!(
            canonicalize_gzip_stream(&reserved),
            Err(GzipCanonicalizeError::ReservedFlagsSet { flags: 0x20 })
        ));

        // 5. Bad FHCRC.
        let mut bad_fhcrc =
            make_raw_gzip(1234, 0, 3, false, None, Some(b"f.bin"), None, true, DEFLATE_HELLO_WORLD, b"hello world\n");
        // Header is 10 + 6 (fname + NUL) = 16 bytes; FHCRC is at bytes 16..18.
        bad_fhcrc[16] ^= 0xFF;
        assert!(matches!(
            canonicalize_gzip_stream(&bad_fhcrc),
            Err(GzipCanonicalizeError::InvalidHeaderCrc16 { .. })
        ));

        // 6. Unterminated FNAME.
        let mut unterminated = vec![0x1f, 0x8b, 0x08, GZIP_FLAG_FNAME, 0, 0, 0, 0, 0, 3];
        unterminated.extend_from_slice(b"no-nul-terminator-anywhere");
        assert!(matches!(
            canonicalize_gzip_stream(&unterminated),
            Err(GzipCanonicalizeError::UnterminatedHeaderField {
                field: "FNAME",
                offset: 10,
            })
        ));

        // 7. Truncated FEXTRA.
        let mut trunc_extra = vec![0x1f, 0x8b, 0x08, GZIP_FLAG_FEXTRA, 0, 0, 0, 0, 0, 3];
        trunc_extra.extend_from_slice(&100u16.to_le_bytes());
        trunc_extra.extend_from_slice(&[0u8; 10]);
        assert!(matches!(
            canonicalize_gzip_stream(&trunc_extra),
            Err(GzipCanonicalizeError::TruncatedHeader {
                field: "FEXTRA",
                offset: 10,
            })
        ));

        // 8. Empty DEFLATE payload (< 2 bytes between header and 8-byte trailer).
        let empty_body = make_raw_gzip(0, 0, 3, false, None, None, None, false, &[0x00], b"");
        assert!(matches!(
            canonicalize_gzip_stream(&empty_body),
            Err(GzipCanonicalizeError::EmptyDeflatePayload { deflate_bytes: 1 })
        ));
    }
}
