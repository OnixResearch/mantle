#![forbid(unsafe_code)]

//! Cross-OS deterministic binary purity scrubber, fail-closed host-path leak
//! scanner, and structured root-cause binary diffoscope.
//!
//! Covers all five portable build artifact formats in pure `#![no_std]` Rust
//! (`alloc` only, zero external subprocesses, zero OS-specific APIs):
//! - **ELF64** (`\x7fELF`): validates headers/segments/sections, rewrites `NT_GNU_BUILD_ID` notes
//!   to a content-derived deterministic BLAKE3 digest.
//! - **Mach-O 64-bit** (`0xFEEDFACF` / `0xCFFAEDFE`): parses load commands, rewrites `LC_UUID`
//!   (`0x1B`) to a content-derived deterministic UUID.
//! - **PE/COFF** (`MZ` + `e_lfanew` -> `PE\0\0`): validates DOS/COFF/Optional headers, zeroes
//!   `TimeDateStamp` and PE Optional Header `CheckSum`, and rejects Windows host & `.pdb` path
//!   leaks.
//! - **GNU/BSD `ar` / Rust `.rlib`** (`!<arch>\n`): parses every 60-byte member header, rewrites
//!   `mtime = 0`, `uid = 0`, `gid = 0`, `mode = 100644`, and verifies odd-size newline padding.
//! - **WASM** (`\0asm\x01\x00\x00\x00`): validates binary module framing and UTF-8 custom section
//!   headers, deterministically rewrites `build_id` custom sections, and rejects host-path leaks in
//!   debug/name/producers sections.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

/// Domain separation tag for deterministic ELF64 `NT_GNU_BUILD_ID` derivation.
const ELF64_BUILD_ID_DOMAIN: &[u8] = b"mantle.binary_purity.elf64.build_id.v1\0";

/// Domain separation tag for deterministic Mach-O 64-bit `LC_UUID` derivation.
const MACHO64_UUID_DOMAIN: &[u8] = b"mantle.binary_purity.macho64.lc_uuid.v1\0";

/// Domain separation tag for deterministic WASM `build_id` custom section derivation.
const WASM_BUILD_ID_DOMAIN: &[u8] = b"mantle.binary_purity.wasm.build_id.v1\0";

/// ELF64 minimum header size in bytes.
const ELF64_HEADER_SIZE: usize = 64;
/// ELF64 program header `PT_NOTE` type.
const ELF_PT_NOTE: u32 = 4;
/// ELF64 section header `SHT_NOTE` type.
const ELF_SHT_NOTE: u32 = 7;
/// GNU note type `NT_GNU_BUILD_ID`.
const ELF_NT_GNU_BUILD_ID: u32 = 3;

/// Mach-O 64-bit header size in bytes.
const MACHO64_HEADER_SIZE: usize = 32;
/// Mach-O load command `LC_UUID`.
const MACHO_LC_UUID: u32 = 0x1B;
/// Mach-O `LC_UUID` exact command size (8-byte header + 16-byte UUID).
const MACHO_LC_UUID_SIZE: usize = 24;

/// PE DOS header minimum size (must cover `e_lfanew` at `0x3C..0x40`).
const PE_DOS_MIN_SIZE: usize = 64;
/// PE COFF header size in bytes.
const PE_COFF_HEADER_SIZE: usize = 20;
/// PE section header entry size in bytes.
const PE_SECTION_HEADER_SIZE: usize = 40;
/// PE32 Optional Header magic.
const PE32_OPT_MAGIC: u16 = 0x010B;
/// PE32+ (64-bit) Optional Header magic.
const PE32PLUS_OPT_MAGIC: u16 = 0x020B;

/// `ar` archive global magic header.
const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
/// `ar` archive member header size in bytes.
const AR_MEMBER_HEADER_SIZE: usize = 60;
/// Canonical `ar` member `mtime` field (`0`, 12 bytes, space-padded).
const AR_CANONICAL_MTIME: &[u8; 12] = b"0           ";
/// Canonical `ar` member `uid` field (`0`, 6 bytes, space-padded).
const AR_CANONICAL_UID: &[u8; 6] = b"0     ";
/// Canonical `ar` member `gid` field (`0`, 6 bytes, space-padded).
const AR_CANONICAL_GID: &[u8; 6] = b"0     ";
/// Canonical `ar` member `mode` field (`100644`, 8 bytes, space-padded).
const AR_CANONICAL_MODE: &[u8; 8] = b"100644  ";

/// WebAssembly binary v1 magic + version header.
const WASM_MAGIC_V1: &[u8; 8] = b"\0asm\x01\x00\x00\x00";
/// Maximum standard WebAssembly section ID (12 = DataCount).
const WASM_MAX_SECTION_ID: u8 = 12;

/// Maximum printable excerpt bytes captured for a host-path leak finding.
const MAX_LEAK_EXCERPT_BYTES: usize = 96;

/// Universal case-sensitive Unix/macOS host-path leak patterns.
const UNIX_HOST_LEAK_PATTERNS: &[&str] = &[
    "/Library/Developer/CommandLineTools",
    "/Library/Developer/Xcode",
    "/Library/Developer/",
    "/var/folders/",
    "/Users/",
    "/home/",
    "/tmp/",
];

/// Universal ASCII case-insensitive Windows host-path leak patterns.
const WINDOWS_HOST_LEAK_PATTERNS: &[&str] = &[r"C:\Program Files\", "C:/Program Files/", r"C:\Users\", "C:/Users/"];

/// Supported portable binary and archive artifact formats.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize
)]
#[serde(rename_all = "snake_case")]
pub enum BinaryFormat {
    Elf64,
    MachO64,
    PeCoff,
    ArArchive,
    Wasm,
}

impl BinaryFormat {
    /// Canonical lowercase format label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Elf64 => "elf64",
            Self::MachO64 => "mach_o_64",
            Self::PeCoff => "pe_coff",
            Self::ArArchive => "ar_archive",
            Self::Wasm => "wasm",
        }
    }
}

/// Detected embedded host-path leak inside a binary artifact.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostPathLeak {
    pub pattern: String,
    pub byte_offset: usize,
    pub excerpt: String,
}

/// Root-cause classification emitted by [`diff_repro_root_cause`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReproDivergenceCause {
    Identical,
    ElfBuildIdDrift,
    MachOUuidDrift,
    PeTimeDateStampDrift,
    ArHeaderMetadataDrift,
    WasmCustomSectionDrift,
    EmbeddedHostPathLeak,
    RawByteDivergence,
}

impl ReproDivergenceCause {
    /// Canonical lowercase label for structured reporting.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identical => "identical",
            Self::ElfBuildIdDrift => "elf_build_id_drift",
            Self::MachOUuidDrift => "mach_o_uuid_drift",
            Self::PeTimeDateStampDrift => "pe_time_date_stamp_drift",
            Self::ArHeaderMetadataDrift => "ar_header_metadata_drift",
            Self::WasmCustomSectionDrift => "wasm_custom_section_drift",
            Self::EmbeddedHostPathLeak => "embedded_host_path_leak",
            Self::RawByteDivergence => "raw_byte_divergence",
        }
    }
}

/// Structured reproducibility diffoscope report comparing two binary artifacts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReproDiffReport {
    pub identical: bool,
    pub format_a: Option<BinaryFormat>,
    pub format_b: Option<BinaryFormat>,
    pub cause: ReproDivergenceCause,
    pub first_diff_offset: Option<usize>,
    pub differing_byte_count: usize,
    pub diagnostic_hint: String,
}

/// Fail-closed error returned by format detection, scrubbing, and verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryPurityError {
    EmptyArtifact,
    UnknownBinaryFormat,
    MalformedFormat {
        format: BinaryFormat,
        reason: &'static str,
    },
    HostPathLeakDetected {
        format: BinaryFormat,
        leaks: Vec<HostPathLeak>,
    },
    UnscrubbedMetadata {
        format: BinaryFormat,
        cause: ReproDivergenceCause,
        byte_offset: usize,
    },
}

impl fmt::Display for BinaryPurityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyArtifact => f.write_str("binary artifact is empty"),
            Self::UnknownBinaryFormat => {
                f.write_str("unrecognized binary format (expected ELF64, Mach-O 64, PE/COFF, ar/rlib, or WASM)")
            }
            Self::MalformedFormat { format, reason } => {
                write!(f, "malformed {} artifact: {reason}", format.as_str())
            }
            Self::HostPathLeakDetected { format, leaks } => {
                write!(f, "host path leak detected in {} artifact ({} finding(s))", format.as_str(), leaks.len())
            }
            Self::UnscrubbedMetadata {
                format,
                cause,
                byte_offset,
            } => write!(
                f,
                "unscrubbed non-deterministic metadata in {} artifact ({} at byte offset {byte_offset})",
                format.as_str(),
                cause.as_str()
            ),
        }
    }
}

impl Error for BinaryPurityError {}

/// Linear, non-forgeable proof witness that a binary artifact has been
/// structurally validated, deterministically scrubbed across all non-deterministic
/// metadata fields, and verified free of embedded host-path leaks.
///
/// Security invariants enforced at compile time:
/// - All fields are private (no struct literal construction outside this module).
/// - No `pub fn new`, no `Default`, no `Deserialize`.
/// - Linear resource (no `Clone`, no `Copy`): cannot be duplicated once minted.
///
/// ```compile_fail
/// use mantle_build_contract::binary_purity::BinaryFormat;
/// use mantle_build_contract::binary_purity::VerifiedPureArtifact;
///
/// let _forged = VerifiedPureArtifact {
///     format: BinaryFormat::Elf64,
///     blake3_digest: [0u8; 32],
///     byte_len: 0,
///     scrub_actions_applied: 0,
///     scrubbed_bytes: Vec::new(),
/// };
/// ```
///
/// ```compile_fail
/// use mantle_build_contract::binary_purity::VerifiedPureArtifact;
///
/// let _forged: VerifiedPureArtifact = Default::default();
/// ```
///
/// ```compile_fail
/// use mantle_build_contract::binary_purity::BinaryFormat;
/// use mantle_build_contract::binary_purity::VerifiedPureArtifact;
///
/// let _forged = VerifiedPureArtifact::new(BinaryFormat::Wasm, Vec::new());
/// ```
///
/// ```compile_fail
/// use mantle_build_contract::binary_purity::VerifiedPureArtifact;
///
/// fn duplicate(witness: &VerifiedPureArtifact) -> VerifiedPureArtifact {
///     witness.clone()
/// }
/// ```
///
/// ```compile_fail
/// use mantle_build_contract::binary_purity::VerifiedPureArtifact;
///
/// fn requires_deserialize<T: serde::Deserialize<'static>>() {}
///
/// fn try_deserialize() {
///     requires_deserialize::<VerifiedPureArtifact>();
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedPureArtifact {
    format: BinaryFormat,
    blake3_digest: [u8; 32],
    byte_len: usize,
    scrub_actions_applied: usize,
    scrubbed_bytes: Vec<u8>,
}

impl VerifiedPureArtifact {
    /// Validated binary format of this artifact.
    #[must_use]
    pub const fn format(&self) -> BinaryFormat {
        self.format
    }

    /// Canonical 32-byte BLAKE3 digest of the verified pure artifact bytes.
    #[must_use]
    pub const fn blake3_digest(&self) -> &[u8; 32] {
        &self.blake3_digest
    }

    /// Lowercase 64-character hexadecimal BLAKE3 digest of the verified bytes.
    #[must_use]
    pub fn blake3_hex(&self) -> String {
        String::from(blake3::Hash::from_bytes(self.blake3_digest).to_hex().as_str())
    }

    /// Exact byte length of the verified artifact.
    #[must_use]
    pub const fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// Number of deterministic metadata scrub rewrites applied while minting.
    #[must_use]
    pub const fn scrub_actions_applied(&self) -> usize {
        self.scrub_actions_applied
    }

    /// Borrow the verified, scrubbed artifact bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.scrubbed_bytes
    }

    /// Consume the linear witness and yield the verified artifact bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.scrubbed_bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteSpan {
    offset: usize,
    len: usize,
}

impl ByteSpan {
    const fn end(self) -> Option<usize> {
        self.offset.checked_add(self.len)
    }

    const fn contains(self, pos: usize) -> bool {
        match self.end() {
            Some(end) => pos >= self.offset && pos < end,
            None => false,
        }
    }
}

/// Detect the binary artifact format fail-closed from its header magic.
pub fn detect_binary_format(bytes: &[u8]) -> Result<BinaryFormat, BinaryPurityError> {
    if bytes.is_empty() {
        return Err(BinaryPurityError::EmptyArtifact);
    }
    if bytes.get(0..4) == Some(b"\x7fELF".as_slice()) {
        return Ok(BinaryFormat::Elf64);
    }
    if matches!(bytes.get(0..4), Some([0xCF, 0xFA, 0xED, 0xFE]) | Some([0xFE, 0xED, 0xFA, 0xCF])) {
        return Ok(BinaryFormat::MachO64);
    }
    if bytes.get(0..2) == Some(b"MZ".as_slice()) {
        return Ok(BinaryFormat::PeCoff);
    }
    if bytes.get(0..8) == Some(AR_MAGIC.as_slice()) {
        return Ok(BinaryFormat::ArArchive);
    }
    if bytes.get(0..8) == Some(WASM_MAGIC_V1.as_slice()) {
        return Ok(BinaryFormat::Wasm);
    }
    Err(BinaryPurityError::UnknownBinaryFormat)
}

/// Scan a binary artifact for embedded host-path leaks fail-closed.
///
/// Rejects `/home/`, `/Users/`, `/tmp/`, `/var/folders/`, `C:\Users\`,
/// `C:/Users/`, `C:\Program Files\`, `C:/Program Files/`, `/Library/Developer/`,
/// and (for PE/COFF) absolute `.pdb` host paths as well as UTF-16LE Windows
/// user/program-files paths.
#[must_use]
pub fn scan_host_path_leaks(bytes: &[u8], format: Option<BinaryFormat>) -> Vec<HostPathLeak> {
    let mut leaks: Vec<HostPathLeak> = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let mut matched: Option<&'static str> = None;
        for &pattern in UNIX_HOST_LEAK_PATTERNS {
            if matches_exact_at(bytes, idx, pattern.as_bytes()) {
                matched = Some(pattern);
                break;
            }
        }
        if matched.is_none() {
            for &pattern in WINDOWS_HOST_LEAK_PATTERNS {
                if matches_ascii_ci_at(bytes, idx, pattern.as_bytes()) {
                    matched = Some(pattern);
                    break;
                }
            }
        }
        if let Some(pattern) = matched {
            let excerpt = extract_ascii_excerpt(bytes, idx);
            let skip = pattern.len().max(1);
            leaks.push(HostPathLeak {
                pattern: String::from(pattern),
                byte_offset: idx,
                excerpt,
            });
            idx = idx.saturating_add(skip);
        } else {
            idx = idx.saturating_add(1);
        }
    }

    if format == Some(BinaryFormat::PeCoff) {
        scan_pe_pdb_host_paths(bytes, &mut leaks);
        scan_utf16le_windows_paths(bytes, &mut leaks);
    }

    leaks.sort_by_key(|leak| leak.byte_offset);
    dedup_leaks_by_offset(&mut leaks);
    leaks
}

/// Deterministically scrub non-deterministic metadata across any of the 5
/// supported formats, verify fail-closed absence of host-path leaks, and mint
/// a linear [`VerifiedPureArtifact`] witness.
pub fn scrub_and_verify_binary(bytes: &[u8]) -> Result<VerifiedPureArtifact, BinaryPurityError> {
    let format = detect_binary_format(bytes)?;
    let mut scrubbed = bytes.to_vec();
    let scrub_actions = match format {
        BinaryFormat::Elf64 => scrub_elf64(&mut scrubbed)?,
        BinaryFormat::MachO64 => scrub_macho64(&mut scrubbed)?,
        BinaryFormat::PeCoff => scrub_pe_coff(&mut scrubbed)?,
        BinaryFormat::ArArchive => scrub_ar_archive(&mut scrubbed)?,
        BinaryFormat::Wasm => scrub_wasm(&mut scrubbed)?,
    };

    let leaks = scan_host_path_leaks(&scrubbed, Some(format));
    if !leaks.is_empty() {
        return Err(BinaryPurityError::HostPathLeakDetected { format, leaks });
    }

    let digest = *blake3::hash(&scrubbed).as_bytes();
    let byte_len = scrubbed.len();
    Ok(VerifiedPureArtifact {
        format,
        blake3_digest: digest,
        byte_len,
        scrub_actions_applied: scrub_actions,
        scrubbed_bytes: scrubbed,
    })
}

/// Verify an already-scrubbed binary artifact without mutating it, rejecting
/// any unscrubbed non-deterministic metadata or host-path leak fail-closed.
pub fn verify_pure_binary(bytes: &[u8]) -> Result<VerifiedPureArtifact, BinaryPurityError> {
    let format = detect_binary_format(bytes)?;
    let scrubbed = scrub_and_verify_binary(bytes)?;
    if scrubbed.as_bytes() != bytes {
        let diff_offset = first_byte_diff(bytes, scrubbed.as_bytes()).unwrap_or(0);
        let cause = match format {
            BinaryFormat::Elf64 => ReproDivergenceCause::ElfBuildIdDrift,
            BinaryFormat::MachO64 => ReproDivergenceCause::MachOUuidDrift,
            BinaryFormat::PeCoff => ReproDivergenceCause::PeTimeDateStampDrift,
            BinaryFormat::ArArchive => ReproDivergenceCause::ArHeaderMetadataDrift,
            BinaryFormat::Wasm => ReproDivergenceCause::WasmCustomSectionDrift,
        };
        return Err(BinaryPurityError::UnscrubbedMetadata {
            format,
            cause,
            byte_offset: diff_offset,
        });
    }
    Ok(scrubbed)
}

/// Classify the exact reproducibility root cause between two binary artifacts,
/// reporting the first differing byte offset and an actionable diagnostic hint.
#[must_use]
pub fn diff_repro_root_cause(a: &[u8], b: &[u8]) -> ReproDiffReport {
    let format_a = detect_binary_format(a).ok();
    let format_b = detect_binary_format(b).ok();

    let Some(first_diff) = first_byte_diff(a, b) else {
        return ReproDiffReport {
            identical: true,
            format_a,
            format_b,
            cause: ReproDivergenceCause::Identical,
            first_diff_offset: None,
            differing_byte_count: 0,
            diagnostic_hint: String::from("artifacts are bit-for-bit identical"),
        };
    };

    let diff_count = count_differing_bytes(a, b);
    let leaks_a = scan_host_path_leaks(a, format_a);
    let leaks_b = scan_host_path_leaks(b, format_b);

    if let Some(leak) =
        leak_covering_offset(&leaks_a, first_diff).or_else(|| leak_covering_offset(&leaks_b, first_diff))
    {
        return ReproDiffReport {
            identical: false,
            format_a,
            format_b,
            cause: ReproDivergenceCause::EmbeddedHostPathLeak,
            first_diff_offset: Some(first_diff),
            differing_byte_count: diff_count,
            diagnostic_hint: format!(
                "embedded host path leak matching `{}` (`{}`) at byte offset {first_diff}",
                leak.pattern, leak.excerpt
            ),
        };
    }

    if let Some(fmt) = format_a
        && format_b == Some(fmt)
        && let Some((cause, hint)) = classify_format_divergence(fmt, a, b, first_diff)
    {
        return ReproDiffReport {
            identical: false,
            format_a,
            format_b,
            cause,
            first_diff_offset: Some(first_diff),
            differing_byte_count: diff_count,
            diagnostic_hint: hint,
        };
    }

    if let Some(leak) = leaks_a.first().or_else(|| leaks_b.first()) {
        return ReproDiffReport {
            identical: false,
            format_a,
            format_b,
            cause: ReproDivergenceCause::EmbeddedHostPathLeak,
            first_diff_offset: Some(first_diff),
            differing_byte_count: diff_count,
            diagnostic_hint: format!(
                "embedded host path leak matching `{}` (`{}`) at byte offset {} (first diff at {first_diff})",
                leak.pattern, leak.excerpt, leak.byte_offset
            ),
        };
    }

    ReproDiffReport {
        identical: false,
        format_a,
        format_b,
        cause: ReproDivergenceCause::RawByteDivergence,
        first_diff_offset: Some(first_diff),
        differing_byte_count: diff_count,
        diagnostic_hint: format!(
            "unclassified raw byte divergence at offset {first_diff} ({diff_count} differing byte(s))"
        ),
    }
}

fn classify_format_divergence(
    format: BinaryFormat,
    a: &[u8],
    b: &[u8],
    first_diff: usize,
) -> Option<(ReproDivergenceCause, String)> {
    match format {
        BinaryFormat::Elf64 => {
            let spans_a = collect_elf64_build_id_spans(a).ok()?;
            let spans_b = collect_elf64_build_id_spans(b).ok()?;
            if spans_a.iter().any(|s| s.contains(first_diff)) || spans_b.iter().any(|s| s.contains(first_diff)) {
                return Some((
                    ReproDivergenceCause::ElfBuildIdDrift,
                    format!(
                        "ELF64 NT_GNU_BUILD_ID note payload diverges at byte offset {first_diff}; scrub with content-derived BLAKE3 build ID"
                    ),
                ));
            }
            None
        }
        BinaryFormat::MachO64 => {
            let spans_a = collect_macho64_uuid_spans(a).ok()?;
            let spans_b = collect_macho64_uuid_spans(b).ok()?;
            if spans_a.iter().any(|s| s.contains(first_diff)) || spans_b.iter().any(|s| s.contains(first_diff)) {
                return Some((
                    ReproDivergenceCause::MachOUuidDrift,
                    format!(
                        "Mach-O 64-bit LC_UUID payload diverges at byte offset {first_diff}; rewrite LC_UUID deterministically from loadable bytes"
                    ),
                ));
            }
            None
        }
        BinaryFormat::PeCoff => {
            let fields_a = parse_pe_coff_scrub_fields(a).ok()?;
            let fields_b = parse_pe_coff_scrub_fields(b).ok()?;
            let in_ts = fields_a.time_date_stamp.contains(first_diff) || fields_b.time_date_stamp.contains(first_diff);
            let in_cs = fields_a.optional_checksum.is_some_and(|s| s.contains(first_diff))
                || fields_b.optional_checksum.is_some_and(|s| s.contains(first_diff));
            if in_ts || in_cs {
                return Some((
                    ReproDivergenceCause::PeTimeDateStampDrift,
                    format!(
                        "PE/COFF header TimeDateStamp/CheckSum diverges at byte offset {first_diff}; zero COFF TimeDateStamp and Optional Header CheckSum"
                    ),
                ));
            }
            None
        }
        BinaryFormat::ArArchive => {
            let headers_a = collect_ar_member_headers(a).ok()?;
            let headers_b = collect_ar_member_headers(b).ok()?;
            if headers_a.iter().any(|h| h.metadata_span.contains(first_diff))
                || headers_b.iter().any(|h| h.metadata_span.contains(first_diff))
            {
                return Some((
                    ReproDivergenceCause::ArHeaderMetadataDrift,
                    format!(
                        "GNU/BSD ar member header metadata (mtime/uid/gid/mode) diverges at byte offset {first_diff}; normalize to mtime=0 uid=0 gid=0 mode=100644"
                    ),
                ));
            }
            None
        }
        BinaryFormat::Wasm => {
            let sections_a = collect_wasm_custom_sections(a).ok()?;
            let sections_b = collect_wasm_custom_sections(b).ok()?;
            let hit = sections_a
                .iter()
                .find(|s| s.payload_span.contains(first_diff))
                .or_else(|| sections_b.iter().find(|s| s.payload_span.contains(first_diff)));
            if let Some(sec) = hit {
                return Some((
                    ReproDivergenceCause::WasmCustomSectionDrift,
                    format!(
                        "WASM custom section `{}` diverges at byte offset {first_diff}; deterministically scrub custom metadata",
                        sec.name
                    ),
                ));
            }
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 1. ELF64 parser & deterministic NT_GNU_BUILD_ID scrubber
// ---------------------------------------------------------------------------

fn collect_elf64_build_id_spans(bytes: &[u8]) -> Result<Vec<ByteSpan>, BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::Elf64,
        reason,
    };

    if bytes.len() < ELF64_HEADER_SIZE {
        return Err(err("truncated ELF64 header"));
    }
    if bytes.get(0..4) != Some(b"\x7fELF".as_slice()) {
        return Err(err("invalid ELF magic"));
    }
    if bytes.get(4) != Some(&2) {
        return Err(err("expected ELFCLASS64 (EI_CLASS == 2)"));
    }
    let endian = match bytes.get(5) {
        Some(&1) => Endian::Little,
        Some(&2) => Endian::Big,
        _ => return Err(err("invalid ELF endianness (EI_DATA)")),
    };
    if bytes.get(6) != Some(&1) {
        return Err(err("unsupported ELF version (EI_VERSION != 1)"));
    }

    let e_phoff = usize::try_from(read_u64(bytes, 32, endian).ok_or_else(|| err("missing e_phoff"))?)
        .map_err(|_| err("e_phoff overflow"))?;
    let e_shoff = usize::try_from(read_u64(bytes, 40, endian).ok_or_else(|| err("missing e_shoff"))?)
        .map_err(|_| err("e_shoff overflow"))?;
    let e_ehsize = usize::from(read_u16(bytes, 52, endian).ok_or_else(|| err("missing e_ehsize"))?);
    let e_phentsize = usize::from(read_u16(bytes, 54, endian).ok_or_else(|| err("missing e_phentsize"))?);
    let e_phnum = usize::from(read_u16(bytes, 56, endian).ok_or_else(|| err("missing e_phnum"))?);
    let e_shentsize = usize::from(read_u16(bytes, 58, endian).ok_or_else(|| err("missing e_shentsize"))?);
    let e_shnum = usize::from(read_u16(bytes, 60, endian).ok_or_else(|| err("missing e_shnum"))?);

    if e_ehsize < ELF64_HEADER_SIZE || e_ehsize > bytes.len() {
        return Err(err("invalid e_ehsize"));
    }

    let mut note_regions: Vec<ByteSpan> = Vec::new();

    if e_phnum > 0 {
        if e_phentsize < 56 {
            return Err(err("invalid e_phentsize for ELF64"));
        }
        let ph_total = e_phnum
            .checked_mul(e_phentsize)
            .and_then(|n| e_phoff.checked_add(n))
            .ok_or_else(|| err("program header table overflow"))?;
        if ph_total > bytes.len() {
            return Err(err("program header table out of bounds"));
        }
        for i in 0..e_phnum {
            let base = i
                .checked_mul(e_phentsize)
                .and_then(|o| e_phoff.checked_add(o))
                .ok_or_else(|| err("program header offset overflow"))?;
            let p_type = read_u32(bytes, base, endian).ok_or_else(|| err("truncated p_type"))?;
            if p_type == ELF_PT_NOTE {
                let p_offset = usize::try_from(
                    read_u64(bytes, base.saturating_add(8), endian).ok_or_else(|| err("truncated p_offset"))?,
                )
                .map_err(|_| err("p_offset overflow"))?;
                let p_filesz = usize::try_from(
                    read_u64(bytes, base.saturating_add(32), endian).ok_or_else(|| err("truncated p_filesz"))?,
                )
                .map_err(|_| err("p_filesz overflow"))?;
                let end = p_offset.checked_add(p_filesz).ok_or_else(|| err("PT_NOTE size overflow"))?;
                if end > bytes.len() {
                    return Err(err("PT_NOTE segment out of bounds"));
                }
                note_regions.push(ByteSpan {
                    offset: p_offset,
                    len: p_filesz,
                });
            }
        }
    }

    if e_shnum > 0 {
        if e_shentsize < 64 {
            return Err(err("invalid e_shentsize for ELF64"));
        }
        let sh_total = e_shnum
            .checked_mul(e_shentsize)
            .and_then(|n| e_shoff.checked_add(n))
            .ok_or_else(|| err("section header table overflow"))?;
        if sh_total > bytes.len() {
            return Err(err("section header table out of bounds"));
        }
        for i in 0..e_shnum {
            let base = i
                .checked_mul(e_shentsize)
                .and_then(|o| e_shoff.checked_add(o))
                .ok_or_else(|| err("section header offset overflow"))?;
            let sh_type = read_u32(bytes, base.saturating_add(4), endian).ok_or_else(|| err("truncated sh_type"))?;
            if sh_type == ELF_SHT_NOTE {
                let sh_offset = usize::try_from(
                    read_u64(bytes, base.saturating_add(24), endian).ok_or_else(|| err("truncated sh_offset"))?,
                )
                .map_err(|_| err("sh_offset overflow"))?;
                let sh_size = usize::try_from(
                    read_u64(bytes, base.saturating_add(32), endian).ok_or_else(|| err("truncated sh_size"))?,
                )
                .map_err(|_| err("sh_size overflow"))?;
                let end = sh_offset.checked_add(sh_size).ok_or_else(|| err("SHT_NOTE size overflow"))?;
                if end > bytes.len() {
                    return Err(err("SHT_NOTE section out of bounds"));
                }
                note_regions.push(ByteSpan {
                    offset: sh_offset,
                    len: sh_size,
                });
            }
        }
    }

    let mut build_id_spans: Vec<ByteSpan> = Vec::new();
    for region in note_regions {
        parse_elf_note_region(bytes, region, endian, &mut build_id_spans)?;
    }
    build_id_spans.sort_by_key(|s| (s.offset, s.len));
    build_id_spans.dedup();
    Ok(build_id_spans)
}

fn parse_elf_note_region(
    bytes: &[u8],
    region: ByteSpan,
    endian: Endian,
    out: &mut Vec<ByteSpan>,
) -> Result<(), BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::Elf64,
        reason,
    };
    let region_end = region.end().ok_or_else(|| err("note region overflow"))?;
    let mut cursor = region.offset;
    while cursor < region_end {
        let header_end = cursor.checked_add(12).ok_or_else(|| err("note header overflow"))?;
        if header_end > region_end {
            return Err(err("truncated ELF note header"));
        }
        let namesz = usize::try_from(read_u32(bytes, cursor, endian).ok_or_else(|| err("missing note namesz"))?)
            .map_err(|_| err("note namesz overflow"))?;
        let descsz = usize::try_from(
            read_u32(bytes, cursor.saturating_add(4), endian).ok_or_else(|| err("missing note descsz"))?,
        )
        .map_err(|_| err("note descsz overflow"))?;
        let note_type = read_u32(bytes, cursor.saturating_add(8), endian).ok_or_else(|| err("missing note type"))?;

        let name_start = header_end;
        let name_end = name_start.checked_add(namesz).ok_or_else(|| err("note name overflow"))?;
        let name_aligned = align_up_4(namesz).ok_or_else(|| err("note name align overflow"))?;
        let desc_start = name_start.checked_add(name_aligned).ok_or_else(|| err("note desc start overflow"))?;
        let desc_end = desc_start.checked_add(descsz).ok_or_else(|| err("note desc overflow"))?;
        let desc_aligned = align_up_4(descsz).ok_or_else(|| err("note desc align overflow"))?;
        let next_cursor = desc_start.checked_add(desc_aligned).ok_or_else(|| err("note next cursor overflow"))?;

        if desc_end > region_end {
            return Err(err("ELF note payload exceeds note region"));
        }
        let name_bytes = bytes.get(name_start..name_end).ok_or_else(|| err("ELF note name out of bounds"))?;
        let is_gnu = name_bytes == b"GNU\0" || name_bytes == b"GNU";
        if is_gnu && note_type == ELF_NT_GNU_BUILD_ID && descsz > 0 {
            out.push(ByteSpan {
                offset: desc_start,
                len: descsz,
            });
        }

        cursor = if next_cursor <= region_end {
            next_cursor
        } else {
            region_end
        };
    }
    Ok(())
}

fn scrub_elf64(bytes: &mut [u8]) -> Result<usize, BinaryPurityError> {
    let spans = collect_elf64_build_id_spans(bytes)?;
    if spans.is_empty() {
        return Ok(0);
    }

    let base_hash = hash_with_masked_spans(ELF64_BUILD_ID_DOMAIN, bytes, &spans);
    let mut actions = 0usize;
    for (idx, span) in spans.iter().enumerate() {
        let mut derived = vec![0u8; span.len];
        let mut xof_hasher = blake3::Hasher::new();
        xof_hasher.update(ELF64_BUILD_ID_DOMAIN);
        xof_hasher.update(base_hash.as_bytes());
        let idx_u64 = u64::try_from(idx).unwrap_or(u64::MAX);
        xof_hasher.update(&idx_u64.to_le_bytes());
        xof_hasher.finalize_xof().fill(&mut derived);
        if copy_into(bytes, span.offset, &derived) == Some(true) {
            actions = actions.saturating_add(1);
        }
    }
    Ok(actions)
}

// ---------------------------------------------------------------------------
// 2. Mach-O 64-bit parser & deterministic LC_UUID scrubber
// ---------------------------------------------------------------------------

fn collect_macho64_uuid_spans(bytes: &[u8]) -> Result<Vec<ByteSpan>, BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::MachO64,
        reason,
    };
    if bytes.len() < MACHO64_HEADER_SIZE {
        return Err(err("truncated Mach-O 64-bit header"));
    }
    let endian = match bytes.get(0..4) {
        Some([0xCF, 0xFA, 0xED, 0xFE]) => Endian::Little,
        Some([0xFE, 0xED, 0xFA, 0xCF]) => Endian::Big,
        _ => return Err(err("invalid Mach-O 64-bit magic")),
    };
    let ncmds = usize::try_from(read_u32(bytes, 16, endian).ok_or_else(|| err("missing ncmds"))?)
        .map_err(|_| err("ncmds overflow"))?;
    let sizeofcmds = usize::try_from(read_u32(bytes, 20, endian).ok_or_else(|| err("missing sizeofcmds"))?)
        .map_err(|_| err("sizeofcmds overflow"))?;

    let cmds_end = MACHO64_HEADER_SIZE.checked_add(sizeofcmds).ok_or_else(|| err("sizeofcmds overflow"))?;
    if cmds_end > bytes.len() {
        return Err(err("Mach-O load commands exceed file size"));
    }

    let mut cursor = MACHO64_HEADER_SIZE;
    let mut uuid_spans: Vec<ByteSpan> = Vec::new();
    for _ in 0..ncmds {
        let cmd_hdr_end = cursor.checked_add(8).ok_or_else(|| err("load command header overflow"))?;
        if cmd_hdr_end > cmds_end {
            return Err(err("truncated Mach-O load command header"));
        }
        let cmd = read_u32(bytes, cursor, endian).ok_or_else(|| err("missing load command cmd"))?;
        let cmdsize = usize::try_from(
            read_u32(bytes, cursor.saturating_add(4), endian).ok_or_else(|| err("missing load command cmdsize"))?,
        )
        .map_err(|_| err("cmdsize overflow"))?;
        if cmdsize < 8 {
            return Err(err("Mach-O load command cmdsize < 8"));
        }
        let cmd_end = cursor.checked_add(cmdsize).ok_or_else(|| err("load command end overflow"))?;
        if cmd_end > cmds_end {
            return Err(err("Mach-O load command exceeds sizeofcmds"));
        }
        if cmd == MACHO_LC_UUID {
            if cmdsize != MACHO_LC_UUID_SIZE {
                return Err(err("LC_UUID cmdsize must be 24 bytes"));
            }
            uuid_spans.push(ByteSpan {
                offset: cursor.saturating_add(8),
                len: 16,
            });
        }
        cursor = cmd_end;
    }
    Ok(uuid_spans)
}

fn scrub_macho64(bytes: &mut [u8]) -> Result<usize, BinaryPurityError> {
    let spans = collect_macho64_uuid_spans(bytes)?;
    if spans.is_empty() {
        return Ok(0);
    }

    let base_hash = hash_with_masked_spans(MACHO64_UUID_DOMAIN, bytes, &spans);
    let mut actions = 0usize;
    for (idx, span) in spans.iter().enumerate() {
        let mut uuid = [0u8; 16];
        let mut xof_hasher = blake3::Hasher::new();
        xof_hasher.update(MACHO64_UUID_DOMAIN);
        xof_hasher.update(base_hash.as_bytes());
        let idx_u64 = u64::try_from(idx).unwrap_or(u64::MAX);
        xof_hasher.update(&idx_u64.to_le_bytes());
        xof_hasher.finalize_xof().fill(&mut uuid);
        // Set RFC 4122 deterministic v5 version & variant bits.
        if let Some(byte6) = uuid.get_mut(6) {
            *byte6 = (*byte6 & 0x0F) | 0x50;
        }
        if let Some(byte8) = uuid.get_mut(8) {
            *byte8 = (*byte8 & 0x3F) | 0x80;
        }
        if copy_into(bytes, span.offset, &uuid) == Some(true) {
            actions = actions.saturating_add(1);
        }
    }
    Ok(actions)
}

// ---------------------------------------------------------------------------
// 3. PE/COFF parser & deterministic TimeDateStamp / CheckSum scrubber
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct PeCoffScrubFields {
    time_date_stamp: ByteSpan,
    optional_checksum: Option<ByteSpan>,
}

fn parse_pe_coff_scrub_fields(bytes: &[u8]) -> Result<PeCoffScrubFields, BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::PeCoff,
        reason,
    };
    if bytes.len() < PE_DOS_MIN_SIZE {
        return Err(err("truncated DOS header"));
    }
    if bytes.get(0..2) != Some(b"MZ".as_slice()) {
        return Err(err("missing MZ DOS magic"));
    }
    let e_lfanew = usize::try_from(read_u32(bytes, 0x3C, Endian::Little).ok_or_else(|| err("missing e_lfanew"))?)
        .map_err(|_| err("e_lfanew overflow"))?;
    let sig_end = e_lfanew.checked_add(4).ok_or_else(|| err("PE signature offset overflow"))?;
    if bytes.get(e_lfanew..sig_end) != Some(b"PE\0\0".as_slice()) {
        return Err(err("missing PE\\0\\0 signature at e_lfanew"));
    }

    let coff_start = sig_end;
    let coff_end = coff_start.checked_add(PE_COFF_HEADER_SIZE).ok_or_else(|| err("COFF header overflow"))?;
    if coff_end > bytes.len() {
        return Err(err("truncated COFF header"));
    }

    let num_sections = usize::from(
        read_u16(bytes, coff_start.saturating_add(2), Endian::Little).ok_or_else(|| err("missing NumberOfSections"))?,
    );
    let size_of_optional = usize::from(
        read_u16(bytes, coff_start.saturating_add(16), Endian::Little)
            .ok_or_else(|| err("missing SizeOfOptionalHeader"))?,
    );

    let opt_start = coff_end;
    let opt_end = opt_start.checked_add(size_of_optional).ok_or_else(|| err("Optional Header overflow"))?;
    if opt_end > bytes.len() {
        return Err(err("Optional Header exceeds file size"));
    }

    let sections_total = num_sections
        .checked_mul(PE_SECTION_HEADER_SIZE)
        .and_then(|n| opt_end.checked_add(n))
        .ok_or_else(|| err("section table overflow"))?;
    if sections_total > bytes.len() {
        return Err(err("PE section headers exceed file size"));
    }

    let optional_checksum = if size_of_optional >= 2 {
        let magic = read_u16(bytes, opt_start, Endian::Little).ok_or_else(|| err("missing Optional Header magic"))?;
        if magic != PE32_OPT_MAGIC && magic != PE32PLUS_OPT_MAGIC {
            return Err(err("unsupported PE Optional Header magic"));
        }
        if size_of_optional >= 68 {
            Some(ByteSpan {
                offset: opt_start.saturating_add(64),
                len: 4,
            })
        } else {
            None
        }
    } else {
        None
    };

    // COFF TimeDateStamp is at `e_lfanew + 8` (`coff_start + 4`).
    Ok(PeCoffScrubFields {
        time_date_stamp: ByteSpan {
            offset: coff_start.saturating_add(4),
            len: 4,
        },
        optional_checksum,
    })
}

fn scrub_pe_coff(bytes: &mut [u8]) -> Result<usize, BinaryPurityError> {
    let fields = parse_pe_coff_scrub_fields(bytes)?;
    let zero_u32 = [0u8; 4];
    let mut actions = 0usize;
    if copy_into(bytes, fields.time_date_stamp.offset, &zero_u32) == Some(true) {
        actions = actions.saturating_add(1);
    }
    if let Some(cs_span) = fields.optional_checksum
        && copy_into(bytes, cs_span.offset, &zero_u32) == Some(true)
    {
        actions = actions.saturating_add(1);
    }
    Ok(actions)
}

// ---------------------------------------------------------------------------
// 4. GNU/BSD `ar` / Rust `.rlib` parser & deterministic member header scrubber
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ArMemberHeader {
    header_offset: usize,
    metadata_span: ByteSpan,
}

fn collect_ar_member_headers(bytes: &[u8]) -> Result<Vec<ArMemberHeader>, BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::ArArchive,
        reason,
    };
    if bytes.get(0..8) != Some(AR_MAGIC.as_slice()) {
        return Err(err("missing !<arch>\\n magic"));
    }

    let mut headers: Vec<ArMemberHeader> = Vec::new();
    let mut cursor = AR_MAGIC.len();
    while cursor < bytes.len() {
        let hdr_end = cursor.checked_add(AR_MEMBER_HEADER_SIZE).ok_or_else(|| err("ar member header overflow"))?;
        if hdr_end > bytes.len() {
            return Err(err("truncated 60-byte ar member header"));
        }
        let trailer_start = cursor.saturating_add(58);
        if bytes.get(trailer_start..hdr_end) != Some(b"`\n".as_slice()) {
            return Err(err("invalid ar member header trailer (expected `\\n)"));
        }
        let size_slice = bytes
            .get(cursor.saturating_add(48)..cursor.saturating_add(58))
            .ok_or_else(|| err("missing ar member size field"))?;
        let member_size = parse_ar_decimal(size_slice).ok_or_else(|| err("invalid decimal ar member size"))?;

        let payload_end = hdr_end.checked_add(member_size).ok_or_else(|| err("ar member payload overflow"))?;
        if payload_end > bytes.len() {
            return Err(err("ar member payload exceeds archive bounds"));
        }

        // Metadata fields occupy offsets 16..48 of the 60-byte header:
        // mtime (16..28), uid (28..34), gid (34..40), mode (40..48).
        headers.push(ArMemberHeader {
            header_offset: cursor,
            metadata_span: ByteSpan {
                offset: cursor.saturating_add(16),
                len: 32,
            },
        });

        if member_size % 2 == 1 {
            if bytes.get(payload_end) != Some(&b'\n') {
                return Err(err("missing or non-newline padding byte after odd-sized ar member"));
            }
            cursor = payload_end.checked_add(1).ok_or_else(|| err("ar padding offset overflow"))?;
        } else {
            cursor = payload_end;
        }
    }
    Ok(headers)
}

fn scrub_ar_archive(bytes: &mut [u8]) -> Result<usize, BinaryPurityError> {
    let headers = collect_ar_member_headers(bytes)?;
    let mut actions = 0usize;
    for hdr in headers {
        let mut member_changed = false;
        if copy_into(bytes, hdr.header_offset.saturating_add(16), AR_CANONICAL_MTIME) == Some(true) {
            member_changed = true;
        }
        if copy_into(bytes, hdr.header_offset.saturating_add(28), AR_CANONICAL_UID) == Some(true) {
            member_changed = true;
        }
        if copy_into(bytes, hdr.header_offset.saturating_add(34), AR_CANONICAL_GID) == Some(true) {
            member_changed = true;
        }
        if copy_into(bytes, hdr.header_offset.saturating_add(40), AR_CANONICAL_MODE) == Some(true) {
            member_changed = true;
        }
        if member_changed {
            actions = actions.saturating_add(1);
        }
    }
    Ok(actions)
}

fn parse_ar_decimal(field: &[u8]) -> Option<usize> {
    let mut end = field.len();
    while end > 0 && field.get(end.saturating_sub(1)) == Some(&b' ') {
        end = end.saturating_sub(1);
    }
    let trimmed = field.get(0..end)?;
    if trimmed.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for &byte in trimmed {
        if !byte.is_ascii_digit() {
            return None;
        }
        let digit = usize::from(byte.saturating_sub(b'0'));
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    Some(value)
}

// ---------------------------------------------------------------------------
// 5. WebAssembly binary parser & custom section validator / build_id scrubber
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct WasmCustomSection {
    name: String,
    payload_span: ByteSpan,
}

fn collect_wasm_custom_sections(bytes: &[u8]) -> Result<Vec<WasmCustomSection>, BinaryPurityError> {
    let err = |reason: &'static str| BinaryPurityError::MalformedFormat {
        format: BinaryFormat::Wasm,
        reason,
    };
    if bytes.get(0..8) != Some(WASM_MAGIC_V1.as_slice()) {
        return Err(err("invalid WASM v1 magic/version header"));
    }

    let mut custom_sections: Vec<WasmCustomSection> = Vec::new();
    let mut cursor = WASM_MAGIC_V1.len();
    while cursor < bytes.len() {
        let section_id = *bytes.get(cursor).ok_or_else(|| err("truncated WASM section id"))?;
        if section_id > WASM_MAX_SECTION_ID {
            return Err(err("unknown WASM section id"));
        }
        cursor = cursor.saturating_add(1);

        let section_size =
            usize::try_from(read_leb128_u32(bytes, &mut cursor).ok_or_else(|| err("malformed LEB128 section size"))?)
                .map_err(|_| err("WASM section size overflow"))?;
        let section_end = cursor.checked_add(section_size).ok_or_else(|| err("WASM section end overflow"))?;
        if section_end > bytes.len() {
            return Err(err("WASM section exceeds module bounds"));
        }

        if section_id == 0 {
            let mut inner = cursor;
            let name_len = usize::try_from(
                read_leb128_u32(bytes, &mut inner).ok_or_else(|| err("malformed custom section name length"))?,
            )
            .map_err(|_| err("custom section name length overflow"))?;
            let name_end = inner.checked_add(name_len).ok_or_else(|| err("custom section name end overflow"))?;
            if name_end > section_end {
                return Err(err("custom section name exceeds section bounds"));
            }
            let name_bytes = bytes.get(inner..name_end).ok_or_else(|| err("custom section name out of bounds"))?;
            let name = core::str::from_utf8(name_bytes).map_err(|_| err("custom section name is not valid UTF-8"))?;
            custom_sections.push(WasmCustomSection {
                name: String::from(name),
                payload_span: ByteSpan {
                    offset: name_end,
                    len: section_end.saturating_sub(name_end),
                },
            });
        }
        cursor = section_end;
    }
    Ok(custom_sections)
}

fn scrub_wasm(bytes: &mut [u8]) -> Result<usize, BinaryPurityError> {
    let custom_sections = collect_wasm_custom_sections(bytes)?;
    let build_id_spans: Vec<ByteSpan> = custom_sections
        .iter()
        .filter(|sec| sec.name == "build_id" && sec.payload_span.len > 0)
        .map(|sec| sec.payload_span)
        .collect();
    if build_id_spans.is_empty() {
        return Ok(0);
    }

    let base_hash = hash_with_masked_spans(WASM_BUILD_ID_DOMAIN, bytes, &build_id_spans);
    let mut actions = 0usize;
    for (idx, span) in build_id_spans.iter().enumerate() {
        let mut derived = vec![0u8; span.len];
        let mut xof_hasher = blake3::Hasher::new();
        xof_hasher.update(WASM_BUILD_ID_DOMAIN);
        xof_hasher.update(base_hash.as_bytes());
        let idx_u64 = u64::try_from(idx).unwrap_or(u64::MAX);
        xof_hasher.update(&idx_u64.to_le_bytes());
        xof_hasher.finalize_xof().fill(&mut derived);
        if copy_into(bytes, span.offset, &derived) == Some(true) {
            actions = actions.saturating_add(1);
        }
    }
    Ok(actions)
}

fn read_leb128_u32(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let byte = *bytes.get(*cursor)?;
        *cursor = cursor.checked_add(1)?;
        if shift == 28 && (byte & 0xF0) != 0 {
            return None;
        }
        result |= u32::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift = shift.saturating_add(7);
    }
    None
}

// ---------------------------------------------------------------------------
// Shared pure-Rust helpers (zero indexing, zero panics)
// ---------------------------------------------------------------------------

fn hash_with_masked_spans(domain: &[u8], bytes: &[u8], spans: &[ByteSpan]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());

    let zeros = [0u8; 64];
    let mut cursor = 0usize;
    for span in spans {
        if span.offset > cursor
            && let Some(chunk) = bytes.get(cursor..span.offset)
        {
            hasher.update(chunk);
        }
        let mut remaining = span.len;
        while remaining > 0 {
            let take = remaining.min(zeros.len());
            if let Some(zero_slice) = zeros.get(0..take) {
                hasher.update(zero_slice);
            }
            remaining = remaining.saturating_sub(take);
        }
        if let Some(end) = span.end()
            && end > cursor
        {
            cursor = end;
        }
    }
    if cursor < bytes.len()
        && let Some(tail) = bytes.get(cursor..)
    {
        hasher.update(tail);
    }
    hasher.finalize()
}

fn copy_into(buf: &mut [u8], offset: usize, src: &[u8]) -> Option<bool> {
    let end = offset.checked_add(src.len())?;
    let target = buf.get_mut(offset..end)?;
    let changed = target != src;
    if changed {
        target.copy_from_slice(src);
    }
    Some(changed)
}

fn read_u16(bytes: &[u8], offset: usize, endian: Endian) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    let arr: [u8; 2] = slice.try_into().ok()?;
    Some(match endian {
        Endian::Little => u16::from_le_bytes(arr),
        Endian::Big => u16::from_be_bytes(arr),
    })
}

fn read_u32(bytes: &[u8], offset: usize, endian: Endian) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(match endian {
        Endian::Little => u32::from_le_bytes(arr),
        Endian::Big => u32::from_be_bytes(arr),
    })
}

fn read_u64(bytes: &[u8], offset: usize, endian: Endian) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(match endian {
        Endian::Little => u64::from_le_bytes(arr),
        Endian::Big => u64::from_be_bytes(arr),
    })
}

const fn align_up_4(value: usize) -> Option<usize> {
    match value.checked_add(3) {
        Some(v) => Some(v & !3usize),
        None => None,
    }
}

fn first_byte_diff(a: &[u8], b: &[u8]) -> Option<usize> {
    let shared = a.len().min(b.len());
    for i in 0..shared {
        if a.get(i) != b.get(i) {
            return Some(i);
        }
    }
    if a.len() != b.len() { Some(shared) } else { None }
}

fn count_differing_bytes(a: &[u8], b: &[u8]) -> usize {
    let shared = a.len().min(b.len());
    let mut diffs = a.len().abs_diff(b.len());
    for i in 0..shared {
        if a.get(i) != b.get(i) {
            diffs = diffs.saturating_add(1);
        }
    }
    diffs
}

fn matches_exact_at(haystack: &[u8], offset: usize, needle: &[u8]) -> bool {
    offset.checked_add(needle.len()).and_then(|end| haystack.get(offset..end)) == Some(needle)
}

fn matches_ascii_ci_at(haystack: &[u8], offset: usize, needle: &[u8]) -> bool {
    let Some(end) = offset.checked_add(needle.len()) else {
        return false;
    };
    let Some(slice) = haystack.get(offset..end) else {
        return false;
    };
    slice.eq_ignore_ascii_case(needle)
}

fn extract_ascii_excerpt(bytes: &[u8], start: usize) -> String {
    let mut out = String::new();
    let limit = start.saturating_add(MAX_LEAK_EXCERPT_BYTES).min(bytes.len());
    for idx in start..limit {
        let Some(&b) = bytes.get(idx) else {
            break;
        };
        if !(0x20..=0x7E).contains(&b) {
            break;
        }
        out.push(char::from(b));
    }
    out
}

fn scan_pe_pdb_host_paths(bytes: &[u8], leaks: &mut Vec<HostPathLeak>) {
    let mut idx = 0usize;
    while idx.saturating_add(4) <= bytes.len() {
        if matches_ascii_ci_at(bytes, idx, b".pdb") {
            let mut path_start = idx;
            let floor = idx.saturating_sub(MAX_LEAK_EXCERPT_BYTES);
            while path_start > floor {
                let prev = path_start.saturating_sub(1);
                let Some(&b) = bytes.get(prev) else {
                    break;
                };
                if !is_path_byte(b) {
                    break;
                }
                path_start = prev;
            }
            let is_windows_drive = bytes.get(path_start).is_some_and(u8::is_ascii_alphabetic)
                && bytes.get(path_start.saturating_add(1)) == Some(&b':')
                && matches!(bytes.get(path_start.saturating_add(2)), Some(&b'\\') | Some(&b'/'));
            let is_unc = bytes.get(path_start..path_start.saturating_add(2)) == Some(b"\\\\".as_slice());
            let is_unix_abs = bytes.get(path_start) == Some(&b'/');
            if is_windows_drive || is_unc || is_unix_abs {
                leaks.push(HostPathLeak {
                    pattern: String::from(".pdb"),
                    byte_offset: path_start,
                    excerpt: extract_ascii_excerpt(bytes, path_start),
                });
            }
            idx = idx.saturating_add(4);
        } else {
            idx = idx.saturating_add(1);
        }
    }
}

fn scan_utf16le_windows_paths(bytes: &[u8], leaks: &mut Vec<HostPathLeak>) {
    for &pattern in WINDOWS_HOST_LEAK_PATTERNS {
        let pat_bytes = pattern.as_bytes();
        let utf16_len = pat_bytes.len().saturating_mul(2);
        if utf16_len == 0 || bytes.len() < utf16_len {
            continue;
        }
        let mut idx = 0usize;
        while idx.saturating_add(utf16_len) <= bytes.len() {
            let mut all_match = true;
            for (j, &pb) in pat_bytes.iter().enumerate() {
                let lo = bytes.get(idx.saturating_add(j.saturating_mul(2)));
                let hi = bytes.get(idx.saturating_add(j.saturating_mul(2).saturating_add(1)));
                if !lo.is_some_and(|b| b.eq_ignore_ascii_case(&pb)) || hi != Some(&0) {
                    all_match = false;
                    break;
                }
            }
            if all_match {
                leaks.push(HostPathLeak {
                    pattern: String::from(pattern),
                    byte_offset: idx,
                    excerpt: String::from(pattern),
                });
                idx = idx.saturating_add(utf16_len);
            } else {
                idx = idx.saturating_add(1);
            }
        }
    }
}

const fn is_path_byte(b: u8) -> bool {
    matches!(b, 0x21..=0x7E) && !matches!(b, b'"' | b'\'' | b'<' | b'>' | b'|')
}

fn dedup_leaks_by_offset(leaks: &mut Vec<HostPathLeak>) {
    let mut write_idx = 0usize;
    let mut last_offset: Option<usize> = None;
    for read_idx in 0..leaks.len() {
        let cur_offset = leaks.get(read_idx).map(|l| l.byte_offset);
        if cur_offset != last_offset {
            if write_idx != read_idx {
                leaks.swap(write_idx, read_idx);
            }
            write_idx = write_idx.saturating_add(1);
            last_offset = cur_offset;
        }
    }
    leaks.truncate(write_idx);
}

fn leak_covering_offset(leaks: &[HostPathLeak], offset: usize) -> Option<&HostPathLeak> {
    leaks.iter().find(|leak| {
        let span_len = leak.excerpt.len().max(leak.pattern.len());
        let span = ByteSpan {
            offset: leak.byte_offset,
            len: span_len,
        };
        span.contains(offset)
    })
}
