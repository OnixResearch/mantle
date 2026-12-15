#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` unified archive format detector and canonicalizer
//! for Mantle reproducible build artifacts.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It inspects unambiguous leading magic headers in strict
//! priority order (`ar` -> `zip` -> `gzip` -> POSIX `ustar` tar) and dispatches
//! to the corresponding fail-closed canonicalizer:
//! - GNU `ar` (`.a`, `.rlib`) via [`crate::canonical_ar::canonicalize_ar_archive`]
//! - ZIP / Wheel / JAR (`.zip`, `.whl`, `.jar`) via
//!   [`crate::canonical_zip::canonicalize_zip_archive`]
//! - RFC-1952 Gzip (`.gz`, `.crate`) via [`crate::canonical_gzip::canonicalize_gzip_stream`]
//! - POSIX USTAR `.tar` via [`crate::canonical_tar::canonicalize_ustar_tar`]
//!
//! Callers in automatic artifact admission pipelines can invoke
//! [`canonicalize_if_known_archive`] so non-archive outputs (ELF binaries,
//! `.rmeta`, dep-info, JSON, text) pass through untouched (`Ok(None)`) while
//! every recognized archive is deterministically normalized and every corrupt
//! or hostile archive fails closed (`Err(...)`).

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::canonical_ar::ArCanonicalizeError;
use crate::canonical_ar::ArCanonicalizeOptions;
use crate::canonical_ar::ArCanonicalizeReport;
use crate::canonical_ar::canonicalize_ar_archive;
use crate::canonical_ar::has_gnu_ar_magic;
use crate::canonical_elf::ElfCanonicalizeError;
use crate::canonical_elf::ElfCanonicalizeReport;
use crate::canonical_elf::canonicalize_elf64_le_build_id;
use crate::canonical_elf::has_elf64_le_header;
use crate::canonical_gzip::GzipCanonicalizeError;
use crate::canonical_gzip::GzipCanonicalizeReport;
use crate::canonical_gzip::canonicalize_gzip_stream;
use crate::canonical_gzip::has_gzip_header;
use crate::canonical_macho::MachOCanonicalizeError;
use crate::canonical_macho::MachOCanonicalizeReport;
use crate::canonical_macho::canonicalize_macho64_le_uuid;
use crate::canonical_macho::has_macho64_le_header;
use crate::canonical_tar::TarCanonicalizeError;
use crate::canonical_tar::TarCanonicalizeReport;
use crate::canonical_tar::USTAR_BLOCK_BYTES;
use crate::canonical_tar::canonicalize_ustar_tar;
use crate::canonical_tar::has_ustar_tar_header;
use crate::canonical_zip::ZipCanonicalizeError;
use crate::canonical_zip::ZipCanonicalizeReport;
use crate::canonical_zip::canonicalize_zip_archive;
use crate::canonical_zip::has_zip_header;

/// Schema identifier for canonical JSON unified archive canonicalization
/// reports.
pub const ARCHIVE_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.archive-canonicalize.v1";

/// Schema identifier for canonical JSON 6-format artifact canonicalization
/// reports (`ar`, `ustar-tar`, `zip`, `gzip`, `elf64-le`, and `macho64-le`).
pub const ARTIFACT_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.artifact-canonicalize.v1";

/// Maximum leading prefix bytes required to detect any supported archive format
/// unambiguously (512 bytes for POSIX USTAR offset-257 magic).
pub const ARCHIVE_DETECT_PREFIX_BYTES: usize = USTAR_BLOCK_BYTES;

/// Supported archive container formats for automatic canonicalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArchiveFormat {
    Ar,
    UstarTar,
    Zip,
    Gzip,
}

impl ArchiveFormat {
    /// Stable kebab-case identifier for diagnostics and structured logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ar => "ar",
            Self::UstarTar => "ustar-tar",
            Self::Zip => "zip",
            Self::Gzip => "gzip",
        }
    }
}

impl fmt::Display for ArchiveFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Format-specific canonicalization detail embedded in
/// [`ArchiveCanonicalizeReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ArchiveCanonicalizeDetail {
    Ar(ArCanonicalizeReport),
    UstarTar(TarCanonicalizeReport),
    Zip(ZipCanonicalizeReport),
    Gzip(GzipCanonicalizeReport),
}

/// Canonical JSON report emitted by [`canonicalize_known_archive`] and
/// [`canonicalize_if_known_archive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveCanonicalizeReport {
    pub schema: String,
    pub format: ArchiveFormat,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub detail: ArchiveCanonicalizeDetail,
}

/// Fail-closed validation or canonicalization error across all supported
/// archive formats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveCanonicalizeError {
    UnsupportedFormat,
    Ar(ArCanonicalizeError),
    Tar(TarCanonicalizeError),
    Zip(ZipCanonicalizeError),
    Gzip(GzipCanonicalizeError),
}

impl ArchiveCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "archive-canonicalize-unsupported-format",
            Self::Ar(error) => error.code(),
            Self::Tar(error) => error.code(),
            Self::Zip(error) => error.code(),
            Self::Gzip(error) => error.code(),
        }
    }
}

impl fmt::Display for ArchiveCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat => {
                f.write_str("archive-canonicalize-unsupported-format:unrecognized archive header")
            }
            Self::Ar(error) => fmt::Display::fmt(error, f),
            Self::Tar(error) => fmt::Display::fmt(error, f),
            Self::Zip(error) => fmt::Display::fmt(error, f),
            Self::Gzip(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl core::error::Error for ArchiveCanonicalizeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::UnsupportedFormat => None,
            Self::Ar(error) => Some(error),
            Self::Tar(error) => Some(error),
            Self::Zip(error) => Some(error),
            Self::Gzip(error) => Some(error),
        }
    }
}

impl From<ArCanonicalizeError> for ArchiveCanonicalizeError {
    fn from(error: ArCanonicalizeError) -> Self {
        Self::Ar(error)
    }
}

impl From<TarCanonicalizeError> for ArchiveCanonicalizeError {
    fn from(error: TarCanonicalizeError) -> Self {
        Self::Tar(error)
    }
}

impl From<ZipCanonicalizeError> for ArchiveCanonicalizeError {
    fn from(error: ZipCanonicalizeError) -> Self {
        Self::Zip(error)
    }
}

impl From<GzipCanonicalizeError> for ArchiveCanonicalizeError {
    fn from(error: GzipCanonicalizeError) -> Self {
        Self::Gzip(error)
    }
}

/// Detect the archive container format from leading magic bytes in unambiguous
/// priority order:
/// 1. GNU `ar` (`"!<arch>\n"` at offset 0)
/// 2. ZIP (`PK\x03\x04` local header or `PK\x05\x06` empty EOCD at offset 0)
/// 3. RFC-1952 Gzip (`0x1f 0x8b`, `CM == 8`, at least 10 header bytes)
/// 4. POSIX USTAR tar (`"ustar\0"` or `"ustar "` at offset 257, at least 512 bytes)
///
/// Offset-0 magics are evaluated before offset-257 USTAR magic so outer
/// `ar`/`zip`/`gzip` containers that happen to store an uncompressed USTAR
/// payload near byte 257 are never misclassified as raw tarballs.
#[must_use]
pub fn detect_archive_format(bytes: &[u8]) -> Option<ArchiveFormat> {
    if has_gnu_ar_magic(bytes) {
        Some(ArchiveFormat::Ar)
    } else if has_zip_header(bytes) {
        Some(ArchiveFormat::Zip)
    } else if has_gzip_header(bytes) {
        Some(ArchiveFormat::Gzip)
    } else if has_ustar_tar_header(bytes) {
        Some(ArchiveFormat::UstarTar)
    } else {
        None
    }
}

/// Detect and strictly canonicalize a known archive container (`ar`, `ustar`,
/// `zip`, or `gzip`).
///
/// Fails closed with [`ArchiveCanonicalizeError::UnsupportedFormat`] if
/// `input` does not begin with a recognized archive header, and fails closed
/// with the format-specific error if a recognized archive is malformed or
/// hostile.
pub fn canonicalize_known_archive(
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<(Vec<u8>, ArchiveCanonicalizeReport), ArchiveCanonicalizeError> {
    let format = detect_archive_format(input).ok_or(ArchiveCanonicalizeError::UnsupportedFormat)?;
    canonicalize_detected_archive(format, input, ar_options)
}

/// Canonicalize `input` when its leading magic matches a recognized archive
/// format (`ar`, `ustar`, `zip`, or `gzip`), or return `Ok(None)` untouched for
/// non-archive artifacts (ELF binaries, `.rmeta`, JSON, text, etc.).
///
/// Recognized archives that are malformed, truncated, encrypted, or contain
/// hostile paths ALWAYS fail closed with `Err(...)`.
pub fn canonicalize_if_known_archive(
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<Option<(Vec<u8>, ArchiveCanonicalizeReport)>, ArchiveCanonicalizeError> {
    let Some(format) = detect_archive_format(input) else {
        return Ok(None);
    };
    let result = canonicalize_detected_archive(format, input, ar_options)?;
    Ok(Some(result))
}

fn canonicalize_detected_archive(
    format: ArchiveFormat,
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<(Vec<u8>, ArchiveCanonicalizeReport), ArchiveCanonicalizeError> {
    let (canonical_bytes, input_blake3, output_blake3, changed, detail) = match format {
        ArchiveFormat::Ar => {
            let (out, report) = canonicalize_ar_archive(input, ar_options)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArchiveCanonicalizeDetail::Ar(report),
            )
        }
        ArchiveFormat::UstarTar => {
            let (out, report) = canonicalize_ustar_tar(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArchiveCanonicalizeDetail::UstarTar(report),
            )
        }
        ArchiveFormat::Zip => {
            let (out, report) = canonicalize_zip_archive(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArchiveCanonicalizeDetail::Zip(report),
            )
        }
        ArchiveFormat::Gzip => {
            let (out, report) = canonicalize_gzip_stream(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArchiveCanonicalizeDetail::Gzip(report),
            )
        }
    };

    assert_eq!(changed, canonical_bytes.as_slice() != input);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
    }

    let report = ArchiveCanonicalizeReport {
        schema: ARCHIVE_CANONICALIZE_SCHEMA_V1.to_string(),
        format,
        input_blake3,
        output_blake3,
        changed,
        detail,
    };
    assert_eq!(report.schema, ARCHIVE_CANONICALIZE_SCHEMA_V1);

    Ok((canonical_bytes, report))
}

/// Supported artifact formats for 6-format automatic canonicalization
/// (`ar`, `ustar-tar`, `zip`, `gzip`, 64-bit little-endian `elf64-le`, and
/// 64-bit little-endian `macho64-le`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactFormat {
    Ar,
    UstarTar,
    Zip,
    Gzip,
    Elf64Le,
    #[serde(rename = "macho64-le")]
    MachO64Le,
}

impl ArtifactFormat {
    /// Stable kebab-case identifier for diagnostics and structured logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ar => "ar",
            Self::UstarTar => "ustar-tar",
            Self::Zip => "zip",
            Self::Gzip => "gzip",
            Self::Elf64Le => "elf64-le",
            Self::MachO64Le => "macho64-le",
        }
    }
}

impl fmt::Display for ArtifactFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Format-specific canonicalization detail embedded in
/// [`ArtifactCanonicalizeReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ArtifactCanonicalizeDetail {
    Ar(ArCanonicalizeReport),
    UstarTar(TarCanonicalizeReport),
    Zip(ZipCanonicalizeReport),
    Gzip(GzipCanonicalizeReport),
    Elf64Le(ElfCanonicalizeReport),
    #[serde(rename = "macho64-le")]
    MachO64Le(MachOCanonicalizeReport),
}

/// Canonical JSON report emitted by [`canonicalize_known_artifact`] and
/// [`canonicalize_if_known_artifact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCanonicalizeReport {
    pub schema: String,
    pub format: ArtifactFormat,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub detail: ArtifactCanonicalizeDetail,
}

/// Fail-closed validation or canonicalization error across all 6 supported
/// artifact formats (`ar`, `ustar-tar`, `zip`, `gzip`, `elf64-le`,
/// `macho64-le`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactCanonicalizeError {
    UnsupportedFormat,
    Ar(ArCanonicalizeError),
    Tar(TarCanonicalizeError),
    Zip(ZipCanonicalizeError),
    Gzip(GzipCanonicalizeError),
    Elf(ElfCanonicalizeError),
    MachO(MachOCanonicalizeError),
}

impl ArtifactCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "artifact-canonicalize-unsupported-format",
            Self::Ar(error) => error.code(),
            Self::Tar(error) => error.code(),
            Self::Zip(error) => error.code(),
            Self::Gzip(error) => error.code(),
            Self::Elf(error) => error.code(),
            Self::MachO(error) => error.code(),
        }
    }
}

impl fmt::Display for ArtifactCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat => {
                f.write_str("artifact-canonicalize-unsupported-format:unrecognized artifact header")
            }
            Self::Ar(error) => fmt::Display::fmt(error, f),
            Self::Tar(error) => fmt::Display::fmt(error, f),
            Self::Zip(error) => fmt::Display::fmt(error, f),
            Self::Gzip(error) => fmt::Display::fmt(error, f),
            Self::Elf(error) => fmt::Display::fmt(error, f),
            Self::MachO(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl core::error::Error for ArtifactCanonicalizeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::UnsupportedFormat => None,
            Self::Ar(error) => Some(error),
            Self::Tar(error) => Some(error),
            Self::Zip(error) => Some(error),
            Self::Gzip(error) => Some(error),
            Self::Elf(error) => Some(error),
            Self::MachO(error) => Some(error),
        }
    }
}

impl From<ArCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: ArCanonicalizeError) -> Self {
        Self::Ar(error)
    }
}

impl From<TarCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: TarCanonicalizeError) -> Self {
        Self::Tar(error)
    }
}

impl From<ZipCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: ZipCanonicalizeError) -> Self {
        Self::Zip(error)
    }
}

impl From<GzipCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: GzipCanonicalizeError) -> Self {
        Self::Gzip(error)
    }
}

impl From<ElfCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: ElfCanonicalizeError) -> Self {
        Self::Elf(error)
    }
}

impl From<MachOCanonicalizeError> for ArtifactCanonicalizeError {
    fn from(error: MachOCanonicalizeError) -> Self {
        Self::MachO(error)
    }
}

/// Detect the artifact format from leading magic bytes across all 6 supported
/// formats in strict priority order (offset-0 magics before offset-257 USTAR):
/// 1. GNU `ar` (`"!<arch>\n"` at offset 0)
/// 2. ZIP (`PK\x03\x04` or `PK\x05\x06` at offset 0)
/// 3. RFC-1952 Gzip (`0x1f 0x8b`, `CM == 8`, at least 10 bytes)
/// 4. ELF64 LE (`\x7fELF`, class=2, data=1, version=1, at least 64 bytes)
/// 5. Mach-O 64-bit LE (`0xFEEDFACF` LE, at least 32 bytes)
/// 6. POSIX USTAR tar (`"ustar\0"` or `"ustar "` at offset 257, at least 512 bytes)
#[must_use]
pub fn detect_artifact_format(bytes: &[u8]) -> Option<ArtifactFormat> {
    if has_gnu_ar_magic(bytes) {
        Some(ArtifactFormat::Ar)
    } else if has_zip_header(bytes) {
        Some(ArtifactFormat::Zip)
    } else if has_gzip_header(bytes) {
        Some(ArtifactFormat::Gzip)
    } else if has_elf64_le_header(bytes) {
        Some(ArtifactFormat::Elf64Le)
    } else if has_macho64_le_header(bytes) {
        Some(ArtifactFormat::MachO64Le)
    } else if has_ustar_tar_header(bytes) {
        Some(ArtifactFormat::UstarTar)
    } else {
        None
    }
}

/// Detect and strictly canonicalize a known artifact across all 6 formats
/// (`ar`, `ustar-tar`, `zip`, `gzip`, `elf64-le`, `macho64-le`).
///
/// Fails closed with [`ArtifactCanonicalizeError::UnsupportedFormat`] on
/// unrecognized inputs, and fails closed with the format-specific error on
/// malformed or hostile artifacts.
pub fn canonicalize_known_artifact(
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<(Vec<u8>, ArtifactCanonicalizeReport), ArtifactCanonicalizeError> {
    let format = detect_artifact_format(input).ok_or(ArtifactCanonicalizeError::UnsupportedFormat)?;
    canonicalize_detected_artifact(format, input, ar_options)
}

/// Canonicalize `input` when its leading magic matches any of the 6 supported
/// formats (`ar`, `ustar-tar`, `zip`, `gzip`, `elf64-le`, `macho64-le`), or
/// return `Ok(None)` untouched for other artifact types (`.rmeta`, JSON,
/// dep-info, text).
///
/// Recognized archives, ELF64 LE, and Mach-O 64-bit LE artifacts that are
/// malformed, code-signed, or hostile ALWAYS fail closed with `Err(...)`.
pub fn canonicalize_if_known_artifact(
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<Option<(Vec<u8>, ArtifactCanonicalizeReport)>, ArtifactCanonicalizeError> {
    let Some(format) = detect_artifact_format(input) else {
        return Ok(None);
    };
    let result = canonicalize_detected_artifact(format, input, ar_options)?;
    Ok(Some(result))
}

fn canonicalize_detected_artifact(
    format: ArtifactFormat,
    input: &[u8],
    ar_options: ArCanonicalizeOptions,
) -> Result<(Vec<u8>, ArtifactCanonicalizeReport), ArtifactCanonicalizeError> {
    let (canonical_bytes, input_blake3, output_blake3, changed, detail) = match format {
        ArtifactFormat::Ar => {
            let (out, report) = canonicalize_ar_archive(input, ar_options)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::Ar(report),
            )
        }
        ArtifactFormat::UstarTar => {
            let (out, report) = canonicalize_ustar_tar(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::UstarTar(report),
            )
        }
        ArtifactFormat::Zip => {
            let (out, report) = canonicalize_zip_archive(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::Zip(report),
            )
        }
        ArtifactFormat::Gzip => {
            let (out, report) = canonicalize_gzip_stream(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::Gzip(report),
            )
        }
        ArtifactFormat::Elf64Le => {
            let (out, report) = canonicalize_elf64_le_build_id(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::Elf64Le(report),
            )
        }
        ArtifactFormat::MachO64Le => {
            let (out, report) = canonicalize_macho64_le_uuid(input)?;
            (
                out,
                report.input_blake3.clone(),
                report.output_blake3.clone(),
                report.changed,
                ArtifactCanonicalizeDetail::MachO64Le(report),
            )
        }
    };

    assert_eq!(changed, canonical_bytes.as_slice() != input);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
    }

    let report = ArtifactCanonicalizeReport {
        schema: ARTIFACT_CANONICALIZE_SCHEMA_V1.to_string(),
        format,
        input_blake3,
        output_blake3,
        changed,
        detail,
    };
    assert_eq!(report.schema, ARTIFACT_CANONICALIZE_SCHEMA_V1);

    Ok((canonical_bytes, report))
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use super::*;
    use crate::canonical_ar::AR_HEADER_BYTES;
    use crate::canonical_ar::AR_MAGIC;
    use crate::canonical_tar::CanonicalTarEntry;
    use crate::canonical_tar::build_canonical_ustar_tar;
    use crate::canonical_zip::CanonicalZipEntry;
    use crate::canonical_zip::build_canonical_zip_archive;
    use crate::canonical_zip::ieee_crc32;

    fn build_non_canonical_ar(entries: &[(&str, u64, u32, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(AR_MAGIC);
        for &(name, mtime, uid, gid, payload) in entries {
            let formatted_name = format!("{name}/");
            let header = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
                formatted_name,
                mtime,
                uid,
                gid,
                0o100644u32,
                payload.len()
            );
            assert_eq!(header.len(), AR_HEADER_BYTES);
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(payload);
            if !payload.len().is_multiple_of(2) {
                out.push(b'\n');
            }
        }
        out
    }

    fn build_non_canonical_ustar(name: &str, mtime: u64, uid: u32, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; USTAR_BLOCK_BYTES];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        hdr[100..108].copy_from_slice(b"0000600\0");
        let uid_str = format!("{uid:07o}\0");
        hdr[108..116].copy_from_slice(uid_str.as_bytes());
        hdr[116..124].copy_from_slice(b"0001750\0");
        let size_str = format!("{:011o}\0", payload.len());
        hdr[124..136].copy_from_slice(size_str.as_bytes());
        let mtime_str = format!("{mtime:011o}\0");
        hdr[136..148].copy_from_slice(mtime_str.as_bytes());
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        hdr[265..270].copy_from_slice(b"alice");
        hdr[297..302].copy_from_slice(b"staff");

        let checksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let cksum_str = format!("{checksum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum_str.as_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        let rem = payload.len() % USTAR_BLOCK_BYTES;
        if rem != 0 {
            out.resize(out.len() + (USTAR_BLOCK_BYTES - rem), 0);
        }
        out.resize(out.len() + USTAR_BLOCK_BYTES * 2, 0);
        out
    }

    fn build_non_canonical_zip(name: &str, dos_time: u16, dos_date: u16, payload: &[u8]) -> Vec<u8> {
        let crc = ieee_crc32(payload);
        let size = u32::try_from(payload.len()).expect("payload fits u32");
        let name_len = u16::try_from(name.len()).expect("name fits u16");
        let mut out = Vec::new();

        // Local file header
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(payload);

        let cd_offset = u32::try_from(out.len()).expect("cd_offset fits u32");
        out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(0o10_0600_u32 << 16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let cd_size = u32::try_from(out.len()).expect("len fits u32").saturating_sub(cd_offset);

        // EOCD
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_non_canonical_gzip(mtime: u32, os: u8, fname: &[u8]) -> Vec<u8> {
        let plain = b"hello world\n";
        let deflate_body: &[u8] = &[
            0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0x02, 0x00,
        ];
        let crc = ieee_crc32(plain);
        let isize_u32 = u32::try_from(plain.len()).expect("len fits u32");

        let mut out = vec![0x1f, 0x8b, 0x08, 0x08]; // FNAME set
        out.extend_from_slice(&mtime.to_le_bytes());
        out.push(2); // XFL
        out.push(os);
        out.extend_from_slice(fname);
        out.push(0);
        out.extend_from_slice(deflate_body);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&isize_u32.to_le_bytes());
        out
    }

    #[test]
    fn detect_archive_format_respects_magic_priority_and_ignores_non_archives() {
        let ar = build_non_canonical_ar(&[("a.o", 123, 1000, 1000, b"obj")]);
        let tar = build_canonical_ustar_tar(&[CanonicalTarEntry::file("src/lib.rs", b"fn f(){}", false)])
            .expect("canonical tar");
        let zip = build_canonical_zip_archive(&[CanonicalZipEntry::file("src/lib.rs", b"fn f(){}", false)])
            .expect("canonical zip");
        let empty_zip = build_canonical_zip_archive(&[]).expect("empty canonical zip");
        let gz = build_non_canonical_gzip(1_700_000_000, 0, b"file.txt");

        assert_eq!(detect_archive_format(&ar), Some(ArchiveFormat::Ar));
        assert_eq!(detect_archive_format(&tar), Some(ArchiveFormat::UstarTar));
        assert_eq!(detect_archive_format(&zip), Some(ArchiveFormat::Zip));
        assert_eq!(detect_archive_format(&empty_zip), Some(ArchiveFormat::Zip));
        assert_eq!(detect_archive_format(&gz), Some(ArchiveFormat::Gzip));

        // Offset-0 magic MUST beat offset-257 USTAR magic when an outer container embeds "ustar\0" at
        // offset 257.
        let mut ar_with_ustar_bytes = vec![0u8; 512];
        ar_with_ustar_bytes[..AR_MAGIC.len()].copy_from_slice(AR_MAGIC);
        ar_with_ustar_bytes[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(detect_archive_format(&ar_with_ustar_bytes), Some(ArchiveFormat::Ar));

        let mut zip_with_ustar_bytes = vec![0u8; 512];
        zip_with_ustar_bytes[..4].copy_from_slice(&0x0403_4b50_u32.to_le_bytes());
        zip_with_ustar_bytes[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(detect_archive_format(&zip_with_ustar_bytes), Some(ArchiveFormat::Zip));

        let mut gz_with_ustar_bytes = vec![0u8; 512];
        gz_with_ustar_bytes[..3].copy_from_slice(&[0x1f, 0x8b, 0x08]);
        gz_with_ustar_bytes[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(detect_archive_format(&gz_with_ustar_bytes), Some(ArchiveFormat::Gzip));

        // Non-archive blobs return None.
        assert_eq!(detect_archive_format(b""), None);
        assert_eq!(detect_archive_format(b"\x7fELF\x02\x01\x01\x00"), None);
        assert_eq!(detect_archive_format(b"{\"schema\":\"v1\"}\n"), None);
        assert_eq!(detect_archive_format(b"plain text artifact"), None);
    }

    #[test]
    fn canonicalize_known_archive_roundtrips_and_is_idempotent_across_all_four_formats() {
        let ar_opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };

        // 1. GNU ar
        let ar_a = build_non_canonical_ar(&[
            ("z.o", 1_700_000_001, 1000, 1000, b"zzz"),
            ("a.o", 1_700_000_002, 500, 500, b"aaa"),
        ]);
        let ar_b = build_non_canonical_ar(&[
            ("a.o", 1_800_000_001, 0, 0, b"aaa"),
            ("z.o", 1_800_000_002, 0, 0, b"zzz"),
        ]);
        assert_ne!(ar_a, ar_b);
        let (ar_canon_a, ar_rep_a) = canonicalize_known_archive(&ar_a, ar_opts).expect("canon ar a");
        let (ar_canon_b, ar_rep_b) = canonicalize_known_archive(&ar_b, ar_opts).expect("canon ar b");
        assert_eq!(ar_rep_a.schema, ARCHIVE_CANONICALIZE_SCHEMA_V1);
        assert_eq!(ar_rep_a.format, ArchiveFormat::Ar);
        assert!(ar_rep_a.changed);
        assert_eq!(ar_canon_a, ar_canon_b);
        assert_eq!(ar_rep_a.output_blake3, ar_rep_b.output_blake3);
        assert!(matches!(ar_rep_a.detail, ArchiveCanonicalizeDetail::Ar(_)));
        let (ar_second, ar_rep_second) = canonicalize_known_archive(&ar_canon_a, ar_opts).expect("idempotent ar");
        assert!(!ar_rep_second.changed);
        assert_eq!(ar_second, ar_canon_a);

        // 2. USTAR tar
        let tar_a = build_non_canonical_ustar("pkg/lib.rs", 1_700_000_001, 1000, b"pub fn a() {}\n");
        let tar_b = build_non_canonical_ustar("pkg/lib.rs", 1_900_000_999, 501, b"pub fn a() {}\n");
        assert_ne!(tar_a, tar_b);
        let (tar_canon_a, tar_rep_a) = canonicalize_known_archive(&tar_a, ar_opts).expect("canon tar a");
        let (tar_canon_b, tar_rep_b) = canonicalize_known_archive(&tar_b, ar_opts).expect("canon tar b");
        assert_eq!(tar_rep_a.format, ArchiveFormat::UstarTar);
        assert!(tar_rep_a.changed);
        assert_eq!(tar_canon_a, tar_canon_b);
        assert_eq!(tar_rep_a.output_blake3, tar_rep_b.output_blake3);
        assert!(matches!(tar_rep_a.detail, ArchiveCanonicalizeDetail::UstarTar(_)));
        let (tar_second, tar_rep_second) = canonicalize_known_archive(&tar_canon_a, ar_opts).expect("idempotent tar");
        assert!(!tar_rep_second.changed);
        assert_eq!(tar_second, tar_canon_a);

        // 3. ZIP
        let zip_a = build_non_canonical_zip("pkg/main.rs", 0x1111, 0x5521, b"fn main() {}\n");
        let zip_b = build_non_canonical_zip("pkg/main.rs", 0x4444, 0x5821, b"fn main() {}\n");
        assert_ne!(zip_a, zip_b);
        let (zip_canon_a, zip_rep_a) = canonicalize_known_archive(&zip_a, ar_opts).expect("canon zip a");
        let (zip_canon_b, zip_rep_b) = canonicalize_known_archive(&zip_b, ar_opts).expect("canon zip b");
        assert_eq!(zip_rep_a.format, ArchiveFormat::Zip);
        assert!(zip_rep_a.changed);
        assert_eq!(zip_canon_a, zip_canon_b);
        assert_eq!(zip_rep_a.output_blake3, zip_rep_b.output_blake3);
        assert!(matches!(zip_rep_a.detail, ArchiveCanonicalizeDetail::Zip(_)));
        let (zip_second, zip_rep_second) = canonicalize_known_archive(&zip_canon_a, ar_opts).expect("idempotent zip");
        assert!(!zip_rep_second.changed);
        assert_eq!(zip_second, zip_canon_a);

        // 4. Gzip
        let gz_a = build_non_canonical_gzip(1_700_000_001, 0, b"alpha.txt");
        let gz_b = build_non_canonical_gzip(1_900_000_002, 7, b"beta.txt");
        assert_ne!(gz_a, gz_b);
        let (gz_canon_a, gz_rep_a) = canonicalize_known_archive(&gz_a, ar_opts).expect("canon gz a");
        let (gz_canon_b, gz_rep_b) = canonicalize_known_archive(&gz_b, ar_opts).expect("canon gz b");
        assert_eq!(gz_rep_a.format, ArchiveFormat::Gzip);
        assert!(gz_rep_a.changed);
        assert_eq!(gz_canon_a, gz_canon_b);
        assert_eq!(gz_rep_a.output_blake3, gz_rep_b.output_blake3);
        assert!(matches!(gz_rep_a.detail, ArchiveCanonicalizeDetail::Gzip(_)));
        let (gz_second, gz_rep_second) = canonicalize_known_archive(&gz_canon_a, ar_opts).expect("idempotent gz");
        assert!(!gz_rep_second.changed);
        assert_eq!(gz_second, gz_canon_a);

        // Verify JSON serialization + deserialization roundtrip for all 4 report variants.
        for report in [&ar_rep_a, &tar_rep_a, &zip_rep_a, &gz_rep_a] {
            let encoded = serde_json::to_string(report).expect("serialize archive report");
            let decoded: ArchiveCanonicalizeReport =
                serde_json::from_str(&encoded).expect("deserialize archive report");
            assert_eq!(&decoded, report);
        }
    }

    #[test]
    fn canonicalize_if_known_archive_passes_non_archives_through_and_fails_closed_on_corrupt_archives() {
        let ar_opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };

        // Non-archive blobs return Ok(None) for canonicalize_if_known_archive, and Err(UnsupportedFormat)
        // for canonicalize_known_archive.
        for blob in [
            b"".as_slice(),
            b"\x7fELF\x02\x01\x01\x00non-archive-elf-bytes",
            b"{\"kind\":\"metadata\"}",
            b"plain text output",
        ] {
            assert_eq!(canonicalize_if_known_archive(blob, ar_opts).expect("non-archive ok"), None);
            assert_eq!(
                canonicalize_known_archive(blob, ar_opts).expect_err("non-archive fails known"),
                ArchiveCanonicalizeError::UnsupportedFormat
            );
        }

        // Corrupt archives of all 4 formats MUST fail closed (Err) in BOTH functions.
        let corrupt_ar = b"!<arch>\ntruncated-header";
        assert!(matches!(canonicalize_if_known_archive(corrupt_ar, ar_opts), Err(ArchiveCanonicalizeError::Ar(_))));
        assert!(matches!(canonicalize_known_archive(corrupt_ar, ar_opts), Err(ArchiveCanonicalizeError::Ar(_))));

        let mut corrupt_tar = vec![0u8; 512];
        corrupt_tar[257..263].copy_from_slice(b"ustar\0");
        assert!(matches!(
            canonicalize_if_known_archive(&corrupt_tar, ar_opts),
            Err(ArchiveCanonicalizeError::Tar(_))
        ));

        let corrupt_zip = b"PK\x03\x04truncated-zip";
        assert!(matches!(canonicalize_if_known_archive(corrupt_zip, ar_opts), Err(ArchiveCanonicalizeError::Zip(_))));

        let corrupt_gz = [0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 3]; // truncated (< 18 bytes)
        assert!(matches!(
            canonicalize_if_known_archive(&corrupt_gz, ar_opts),
            Err(ArchiveCanonicalizeError::Gzip(_))
        ));
    }

    fn build_non_canonical_elf_with_build_id(build_id: &[u8]) -> Vec<u8> {
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes());
        note.extend_from_slice(&u32::try_from(build_id.len()).expect("len").to_le_bytes());
        note.extend_from_slice(&3u32.to_le_bytes());
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(build_id);
        while !note.len().is_multiple_of(4) {
            note.push(0);
        }

        let shstrtab = b"\0.note.gnu.build-id\0.shstrtab\0";
        let mut image = vec![0u8; 64];
        image[0..4].copy_from_slice(b"\x7fELF");
        image[4] = 2;
        image[5] = 1;
        image[6] = 1;

        let note_off = u64::try_from(image.len()).expect("note_off");
        image.extend_from_slice(&note);
        let str_off = u64::try_from(image.len()).expect("str_off");
        image.extend_from_slice(shstrtab);
        while !image.len().is_multiple_of(8) {
            image.push(0);
        }

        let shoff = u64::try_from(image.len()).expect("shoff");
        image[40..48].copy_from_slice(&shoff.to_le_bytes());
        image[52..54].copy_from_slice(&64u16.to_le_bytes());
        image[58..60].copy_from_slice(&64u16.to_le_bytes());
        image[60..62].copy_from_slice(&3u16.to_le_bytes());
        image[62..64].copy_from_slice(&2u16.to_le_bytes());

        image.extend_from_slice(&[0u8; 64]); // SHT_NULL
        let mut note_hdr = [0u8; 64];
        note_hdr[0..4].copy_from_slice(&1u32.to_le_bytes());
        note_hdr[4..8].copy_from_slice(&7u32.to_le_bytes());
        note_hdr[24..32].copy_from_slice(&note_off.to_le_bytes());
        note_hdr[32..40].copy_from_slice(&u64::try_from(note.len()).expect("note len").to_le_bytes());
        note_hdr[48..56].copy_from_slice(&4u64.to_le_bytes());
        image.extend_from_slice(&note_hdr);

        let mut str_hdr = [0u8; 64];
        str_hdr[0..4].copy_from_slice(&20u32.to_le_bytes());
        str_hdr[4..8].copy_from_slice(&3u32.to_le_bytes());
        str_hdr[24..32].copy_from_slice(&str_off.to_le_bytes());
        str_hdr[32..40].copy_from_slice(&u64::try_from(shstrtab.len()).expect("str len").to_le_bytes());
        str_hdr[48..56].copy_from_slice(&1u64.to_le_bytes());
        image.extend_from_slice(&str_hdr);
        image
    }

    #[test]
    fn five_format_artifact_canonicalizer_handles_all_formats_priority_and_fail_closed() {
        let ar_opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };

        // ELF64 LE offset-0 magic beats offset-257 USTAR magic.
        let mut elf_with_ustar = vec![0u8; 512];
        elf_with_ustar[0..4].copy_from_slice(b"\x7fELF");
        elf_with_ustar[4] = 2;
        elf_with_ustar[5] = 1;
        elf_with_ustar[6] = 1;
        elf_with_ustar[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(detect_artifact_format(&elf_with_ustar), Some(ArtifactFormat::Elf64Le));
        // Archive-only detector still treats ELF as non-archive.
        assert_eq!(detect_archive_format(&elf_with_ustar), Some(ArchiveFormat::UstarTar));

        // 5-format canonicalization on ELF64 LE with differing build-IDs.
        let elf_a = build_non_canonical_elf_with_build_id(&[0x11; 20]);
        let elf_b = build_non_canonical_elf_with_build_id(&[0x22; 20]);
        assert_eq!(detect_artifact_format(&elf_a), Some(ArtifactFormat::Elf64Le));
        assert_eq!(detect_archive_format(&elf_a), None);

        let (canon_a, rep_a) = canonicalize_known_artifact(&elf_a, ar_opts).expect("canon elf a");
        let (canon_b, rep_b) = canonicalize_known_artifact(&elf_b, ar_opts).expect("canon elf b");
        assert_eq!(rep_a.schema, ARTIFACT_CANONICALIZE_SCHEMA_V1);
        assert_eq!(rep_a.format, ArtifactFormat::Elf64Le);
        assert!(rep_a.changed);
        assert!(matches!(rep_a.detail, ArtifactCanonicalizeDetail::Elf64Le(_)));
        assert_eq!(canon_a, canon_b);
        assert_eq!(rep_a.output_blake3, rep_b.output_blake3);

        let (second, rep_second) =
            canonicalize_if_known_artifact(&canon_a, ar_opts).expect("second pass ok").expect("detected as elf");
        assert!(!rep_second.changed);
        assert_eq!(second, canon_a);

        // JSON roundtrip
        let encoded = serde_json::to_string(&rep_a).expect("serialize artifact report");
        let decoded: ArtifactCanonicalizeReport = serde_json::from_str(&encoded).expect("deserialize artifact report");
        assert_eq!(decoded, rep_a);

        // Non-artifact blobs (including ELF32 and ELF64 big-endian) pass through Ok(None) and fail
        // closed on known_artifact.
        let mut elf32 = vec![0u8; 64];
        elf32[0..4].copy_from_slice(b"\x7fELF");
        elf32[4] = 1; // ELFCLASS32
        elf32[5] = 1; // ELFDATA2LSB
        elf32[6] = 1;
        let mut elf64_be = vec![0u8; 64];
        elf64_be[0..4].copy_from_slice(b"\x7fELF");
        elf64_be[4] = 2; // ELFCLASS64
        elf64_be[5] = 2; // ELFDATA2MSB
        elf64_be[6] = 1;

        for passthrough in [b"plain-text".as_slice(), elf32.as_slice(), elf64_be.as_slice()] {
            assert_eq!(canonicalize_if_known_artifact(passthrough, ar_opts).expect("passthrough ok"), None);
            assert_eq!(
                canonicalize_known_artifact(passthrough, ar_opts).expect_err("passthrough unsupported"),
                ArtifactCanonicalizeError::UnsupportedFormat
            );
        }

        // Corrupt ELF64 LE (including valid e_ehsize with e_shoff == 0 && e_phoff == 0) fails closed
        // in both functions.
        let mut corrupt_elf = vec![0u8; 64];
        corrupt_elf[0..4].copy_from_slice(b"\x7fELF");
        corrupt_elf[4] = 2;
        corrupt_elf[5] = 1;
        corrupt_elf[6] = 1;
        corrupt_elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        assert!(matches!(
            canonicalize_if_known_artifact(&corrupt_elf, ar_opts),
            Err(ArtifactCanonicalizeError::Elf(ElfCanonicalizeError::InvalidSectionTable {
                detail: "missing-section-header-table"
            }))
        ));
        assert!(matches!(
            canonicalize_known_artifact(&corrupt_elf, ar_opts),
            Err(ArtifactCanonicalizeError::Elf(ElfCanonicalizeError::InvalidSectionTable {
                detail: "missing-section-header-table"
            }))
        ));
    }

    fn build_non_canonical_macho64_le_with_uuid(uuid: [u8; 16], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + 24 + body.len());
        out.extend_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]); // MH_MAGIC_64 LE
        out.extend_from_slice(&0x0100_000Cu32.to_le_bytes()); // CPU_TYPE_ARM64
        out.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        out.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        out.extend_from_slice(&1u32.to_le_bytes()); // ncmds
        out.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        out.extend_from_slice(&0u32.to_le_bytes()); // flags
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved
        out.extend_from_slice(&0x1Bu32.to_le_bytes()); // LC_UUID
        out.extend_from_slice(&24u32.to_le_bytes()); // cmdsize
        out.extend_from_slice(&uuid);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn sixth_format_macho64_le_artifact_canonicalizer_priority_convergence_and_fail_closed() {
        let ar_opts = ArCanonicalizeOptions {
            sort_regular_members: true,
        };

        // Mach-O 64-bit LE offset-0 magic beats offset-257 USTAR magic.
        let mut macho_with_ustar = vec![0u8; 512];
        macho_with_ustar[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        macho_with_ustar[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(detect_artifact_format(&macho_with_ustar), Some(ArtifactFormat::MachO64Le));
        // Archive-only detector still treats Mach-O as non-archive.
        assert_eq!(detect_archive_format(&macho_with_ustar), Some(ArchiveFormat::UstarTar));

        // 6-format canonicalization on Mach-O 64-bit LE with differing LC_UUIDs.
        let macho_a = build_non_canonical_macho64_le_with_uuid([0x11; 16], b"darwin-arm64-code");
        let macho_b = build_non_canonical_macho64_le_with_uuid([0x22; 16], b"darwin-arm64-code");
        assert_eq!(detect_artifact_format(&macho_a), Some(ArtifactFormat::MachO64Le));
        assert_eq!(detect_archive_format(&macho_a), None);

        let (canon_a, rep_a) = canonicalize_known_artifact(&macho_a, ar_opts).expect("canon macho a");
        let (canon_b, rep_b) = canonicalize_known_artifact(&macho_b, ar_opts).expect("canon macho b");
        assert_eq!(rep_a.schema, ARTIFACT_CANONICALIZE_SCHEMA_V1);
        assert_eq!(rep_a.format, ArtifactFormat::MachO64Le);
        assert_eq!(rep_a.format.as_str(), "macho64-le");
        assert!(rep_a.changed);
        assert!(matches!(rep_a.detail, ArtifactCanonicalizeDetail::MachO64Le(_)));
        assert_eq!(canon_a, canon_b);
        assert_eq!(rep_a.output_blake3, rep_b.output_blake3);

        // Pass 2 idempotence via canonicalize_if_known_artifact.
        let (second, rep_second) = canonicalize_if_known_artifact(&canon_a, ar_opts)
            .expect("second pass ok")
            .expect("detected as macho");
        assert!(!rep_second.changed);
        assert_eq!(second, canon_a);

        // Serde roundtrip uses stable kebab-case "macho64-le".
        let encoded = serde_json::to_string(&rep_a).expect("serialize macho artifact report");
        assert!(encoded.contains("\"format\":\"macho64-le\""));
        assert!(encoded.contains("\"kind\":\"macho64-le\""));
        let decoded: ArtifactCanonicalizeReport =
            serde_json::from_str(&encoded).expect("deserialize macho artifact report");
        assert_eq!(decoded, rep_a);

        // Non-64-LE Mach-O (32-bit LE and fat binary) pass through Ok(None) and UnsupportedFormat.
        let mut macho32 = vec![0u8; 64];
        macho32[0..4].copy_from_slice(&[0xCE, 0xFA, 0xED, 0xFE]);
        let mut fat = vec![0u8; 64];
        fat[0..4].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        for passthrough in [macho32.as_slice(), fat.as_slice()] {
            assert_eq!(canonicalize_if_known_artifact(passthrough, ar_opts).expect("passthrough ok"), None);
            assert_eq!(
                canonicalize_known_artifact(passthrough, ar_opts).expect_err("passthrough unsupported"),
                ArtifactCanonicalizeError::UnsupportedFormat
            );
        }

        // Code-signed Mach-O 64-bit LE fails closed in both functions.
        let mut signed_macho = vec![0u8; 32 + 16];
        signed_macho[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        signed_macho[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        signed_macho[20..24].copy_from_slice(&16u32.to_le_bytes()); // sizeofcmds = 16
        signed_macho[32..36].copy_from_slice(&0x1Du32.to_le_bytes()); // LC_CODE_SIGNATURE
        signed_macho[36..40].copy_from_slice(&16u32.to_le_bytes()); // cmdsize = 16
        assert!(matches!(
            canonicalize_if_known_artifact(&signed_macho, ar_opts),
            Err(ArtifactCanonicalizeError::MachO(MachOCanonicalizeError::CodeSignedBinaryUnsupported {
                command_index: 0
            }))
        ));
        assert!(matches!(
            canonicalize_known_artifact(&signed_macho, ar_opts),
            Err(ArtifactCanonicalizeError::MachO(MachOCanonicalizeError::CodeSignedBinaryUnsupported {
                command_index: 0
            }))
        ));
    }
}
