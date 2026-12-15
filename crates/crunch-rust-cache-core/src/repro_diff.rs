#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` structural artifact divergence classifier and
//! ambient entropy leak scanner for Mantle Rust build reproducibility.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It parses GNU `ar` archives (`.rlib` / `.a`) and 64-bit
//! little-endian ELF section header tables using strictly bounded, checked
//! slice indexing so callers can pinpoint why two builds diverged and detect
//! ambient host path or hostname leaks before cache promotion.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical JSON structural reproducibility diff reports.
pub const REPRO_DIFF_REPORT_SCHEMA: &str = "mantle.rust-repro-diff-report.v1";

/// Schema identifier for canonical JSON single-artifact entropy leak scan reports.
pub const ENTROPY_SCAN_REPORT_SCHEMA: &str = "mantle.rust-entropy-scan-report.v1";

/// Schema identifier for canonical JSON adversarial perturbation reproducibility reports.
pub const PERTURB_CHECK_REPORT_SCHEMA: &str = "mantle.rust-cache.perturb-check.v1";

/// Maximum artifact byte size accepted by bounded CLI readers (64 MiB).
pub const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum GNU `ar` archive members parsed in one artifact.
pub const MAX_AR_MEMBERS: usize = 16_384;

/// Maximum 64-bit ELF section headers parsed in one artifact.
pub const MAX_ELF_SECTIONS: usize = 4_096;

/// Maximum entropy leak findings emitted per scan.
pub const MAX_ENTROPY_FINDINGS: usize = 256;

/// Maximum divergence findings emitted per diff report.
pub const MAX_DIVERGENCE_FINDINGS: usize = 256;

/// Maximum custom forbidden literals accepted per scan.
pub const MAX_FORBIDDEN_PATTERNS: usize = 64;

/// Maximum byte length of a single custom forbidden literal.
pub const MAX_FORBIDDEN_PATTERN_BYTES: usize = 1_024;

/// Maximum ASCII snippet length captured around a matched leak offset.
pub const MAX_SNIPPET_BYTES: usize = 96;

/// Maximum byte budget scanned in a single ELF DWARF string section
/// (`.debug_str` or `.debug_line_str`).
pub const MAX_DWARF_STRING_SECTION_BYTES: usize = 8 * 1024 * 1024;

/// Maximum NUL-terminated entries scanned in a single ELF DWARF string section.
pub const MAX_DWARF_STRING_ENTRIES_SCANNED: usize = 32_768;

/// Maximum UTF-8 byte length captured for a single DWARF string table entry.
pub const MAX_DWARF_STRING_BYTES: usize = 512;

/// Maximum DWARF string path leak samples surfaced per report.
pub const MAX_DWARF_PATH_LEAKS: usize = 64;

/// ELF64 section header flag indicating a compressed section (`SHF_COMPRESSED`,
/// ELF gABI `0x800`).
pub const SHF_COMPRESSED: u64 = 0x800;

const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_HEADER_BYTES: usize = 60;
const AR_HEADER_TRAILER: &[u8; 2] = b"`\n";

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF64_EHDR_MIN_BYTES: usize = 64;
const ELF64_PHDR_MIN_BYTES: usize = 56;
const ELF64_SHDR_MIN_BYTES: usize = 64;
const MAX_ELF_PROGRAM_HEADERS: usize = 4_096;
const PT_NOTE: u32 = 4;
const SHT_NULL: u32 = 0;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;
const NT_GNU_BUILD_ID: u32 = 3;
const GNU_NOTE_NAME: &[u8] = b"GNU\0";
const ELF_NHDR_BYTES: usize = 12;
const MAX_ELF_NOTES_PER_SECTION: usize = 64;
const MAX_BUILD_ID_BYTES: usize = 64;
const MAX_SECTION_NAME_BYTES: usize = 256;
const MAX_AR_EXTENDED_NAME_BYTES: usize = 256;

const DWARF_PATH_LEAK_PREFIXES: &[&str] = &["/home/", "/Users/", "/tmp/", "/var/tmp/", "/build/"];

const AMBIENT_ENTROPY_PATTERNS: &[(&[u8], EntropyLeakCategory)] = &[
    (b"/home/", EntropyLeakCategory::HomeDirectoryPath),
    (b"/Users/", EntropyLeakCategory::MacOsUserPath),
    (b"/tmp/.tmp", EntropyLeakCategory::EphemeralTmpPath),
    (b"/var/tmp/", EntropyLeakCategory::VarTmpPath),
];

const DIFF_PATH_LEAK_PATTERNS: &[(&[u8], EntropyLeakCategory)] = &[
    (b"/home/", EntropyLeakCategory::HomeDirectoryPath),
    (b"/Users/", EntropyLeakCategory::MacOsUserPath),
    (b"/tmp/", EntropyLeakCategory::EphemeralTmpPath),
    (b"/var/tmp/", EntropyLeakCategory::VarTmpPath),
];

/// Category of an ambient host entropy leak detected in artifact bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntropyLeakCategory {
    HomeDirectoryPath,
    MacOsUserPath,
    EphemeralTmpPath,
    VarTmpPath,
    ForbiddenCustomPrefix,
}

/// Single ambient path or forbidden literal occurrence inside an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntropyLeakFinding {
    pub category: EntropyLeakCategory,
    pub byte_offset: usize,
    pub matched_pattern: String,
    pub context_snippet: String,
}

impl Ord for EntropyLeakFinding {
    fn cmp(&self, other: &Self) -> Ordering {
        self.byte_offset
            .cmp(&other.byte_offset)
            .then_with(|| self.category.cmp(&other.category))
            .then_with(|| self.matched_pattern.cmp(&other.matched_pattern))
            .then_with(|| self.context_snippet.cmp(&other.context_snippet))
    }
}

impl PartialOrd for EntropyLeakFinding {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Canonical JSON report for single-artifact entropy leak scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntropyScanReport {
    pub schema: String,
    pub artifact_blake3: String,
    pub artifact_bytes: usize,
    pub clean: bool,
    pub findings: Vec<EntropyLeakFinding>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dwarf_string_path_leaks: Vec<DwarfStringPathLeak>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compressed_dwarf_sections: Vec<String>,
}

/// Primary root-cause classification for a reproducibility divergence between
/// two build artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DivergenceCategory {
    Identical,
    TimestampLeak,
    ReaddirOrderLeak,
    PathLeak,
    BuildIdOrRandomnessLeak,
    DebugInfoDivergence,
    CodegenNondeterminism,
    SizeOrStructureMismatch,
}

impl DivergenceCategory {
    /// Stable kebab-case identifier for diagnostics and CLI stderr messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identical => "identical",
            Self::TimestampLeak => "timestamp-leak",
            Self::ReaddirOrderLeak => "readdir-order-leak",
            Self::PathLeak => "path-leak",
            Self::BuildIdOrRandomnessLeak => "build-id-or-randomness-leak",
            Self::DebugInfoDivergence => "debug-info-divergence",
            Self::CodegenNondeterminism => "codegen-nondeterminism",
            Self::SizeOrStructureMismatch => "size-or-structure-mismatch",
        }
    }
}

impl fmt::Display for DivergenceCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Human-readable structured finding explaining a specific divergence cause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DivergenceFinding {
    pub category: DivergenceCategory,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_offset: Option<usize>,
}

/// Parsed summary of a single GNU `ar` archive member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArMemberSummary {
    pub index: usize,
    pub name: String,
    pub mtime: String,
    pub uid: String,
    pub gid: String,
    pub mode: String,
    pub size_bytes: usize,
    pub payload_blake3: String,
}

/// Kind of delta detected between GNU `ar` archive members.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArDeltaKind {
    HeaderMetadataOnly,
    OrderOnly,
    PayloadChanged,
    LeftOnly,
    RightOnly,
}

/// Structured delta for one GNU `ar` archive member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArMemberDelta {
    pub member_name: String,
    pub kind: ArDeltaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_uid_gid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_uid_gid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_payload_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_payload_blake3: Option<String>,
}

/// Parsed summary of a single 64-bit little-endian ELF section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfSectionSummary {
    pub index: usize,
    pub name: String,
    pub section_type: u32,
    pub offset: u64,
    pub size_bytes: u64,
    pub blake3: String,
}

/// Kind of delta detected between 64-bit ELF sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElfSectionDeltaKind {
    ContentChanged,
    SizeChanged,
    LeftOnly,
    RightOnly,
}

/// Structured delta for one 64-bit ELF section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElfSectionDelta {
    pub section_name: String,
    pub kind: ElfSectionDeltaKind,
    pub section_type: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_blake3: Option<String>,
}

/// Concrete unremapped build-root or host path string extracted from an ELF
/// DWARF string table section (`.debug_str` or `.debug_line_str`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DwarfStringPathLeak {
    pub section_name: String,
    pub byte_offset: usize,
    pub matched_prefix: String,
    pub leaked_path: String,
}

/// Optional contextual hints supplied to [`classify_artifact_divergence`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReproDiffOptions<'a> {
    pub left_root: Option<&'a str>,
    pub right_root: Option<&'a str>,
    pub extra_forbidden_literals: &'a [&'a str],
}

/// Canonical JSON structural divergence report comparing two artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReproDiffReport {
    pub schema: String,
    pub left_blake3: String,
    pub right_blake3: String,
    pub left_size_bytes: usize,
    pub right_size_bytes: usize,
    pub identical: bool,
    pub primary_category: DivergenceCategory,
    pub findings: Vec<DivergenceFinding>,
    pub ar_member_deltas: Vec<ArMemberDelta>,
    pub elf_section_deltas: Vec<ElfSectionDelta>,
    pub entropy_leaks: Vec<EntropyLeakFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_build_id_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_build_id_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dwarf_sections_diverged: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub debug_str_path_leaks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dwarf_string_path_leaks: Vec<DwarfStringPathLeak>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compressed_dwarf_sections: Vec<String>,
}

/// Independent environmental or filesystem axis perturbed by the adversarial
/// reproducibility oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PerturbationAxis {
    BuildPathLength,
    Timezone,
    Locale,
    SourceDateEpoch,
    Hostname,
}

impl PerturbationAxis {
    /// All adversarial perturbation axes in canonical order.
    pub const ALL: &'static [Self] = &[
        Self::BuildPathLength,
        Self::Timezone,
        Self::Locale,
        Self::SourceDateEpoch,
        Self::Hostname,
    ];

    /// Stable kebab-case identifier for diagnostics and serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuildPathLength => "build-path-length",
            Self::Timezone => "timezone",
            Self::Locale => "locale",
            Self::SourceDateEpoch => "source-date-epoch",
            Self::Hostname => "hostname",
        }
    }
}

impl fmt::Display for PerturbationAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Declarative environment and directory-layout profile for one side of an
/// adversarial reproducibility perturbation check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerturbationProfile {
    pub name: String,
    pub relative_work_subdir: String,
    pub relative_out_subdir: String,
    pub tz: String,
    pub lc_all: String,
    pub lang: String,
    pub source_date_epoch: String,
    pub hostname: String,
}

impl PerturbationProfile {
    /// Return the sorted set of [`PerturbationAxis`] dimensions along which
    /// `self` and `other` intentionally differ.
    #[must_use]
    pub fn perturbed_axes_against(&self, other: &Self) -> Vec<PerturbationAxis> {
        let mut axes = Vec::new();
        if self.relative_work_subdir != other.relative_work_subdir
            || self.relative_out_subdir != other.relative_out_subdir
        {
            axes.push(PerturbationAxis::BuildPathLength);
        }
        if self.tz != other.tz {
            axes.push(PerturbationAxis::Timezone);
        }
        if self.lc_all != other.lc_all || self.lang != other.lang {
            axes.push(PerturbationAxis::Locale);
        }
        if self.source_date_epoch != other.source_date_epoch {
            axes.push(PerturbationAxis::SourceDateEpoch);
        }
        if self.hostname != other.hostname {
            axes.push(PerturbationAxis::Hostname);
        }
        axes
    }
}

/// Fail-closed verdict emitted by the adversarial reproducibility perturbation
/// oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PerturbCheckVerdict {
    ReproducibleBitForBit,
    NonReproducibleDivergence,
    EntropyLeakDetected,
}

impl PerturbCheckVerdict {
    /// Stable kebab-case identifier for diagnostics and serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReproducibleBitForBit => "reproducible-bit-for-bit",
            Self::NonReproducibleDivergence => "non-reproducible-divergence",
            Self::EntropyLeakDetected => "entropy-leak-detected",
        }
    }
}

impl fmt::Display for PerturbCheckVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pure input bundle for [`evaluate_perturb_check_results`].
#[derive(Debug, Clone)]
pub struct PerturbCheckEvalInput<'a> {
    pub profile_a: PerturbationProfile,
    pub profile_b: PerturbationProfile,
    pub artifact_a: &'a [u8],
    pub artifact_b: &'a [u8],
    pub root_a: Option<&'a str>,
    pub root_b: Option<&'a str>,
    pub extra_forbidden_literals: &'a [&'a str],
    pub canonical_sandbox_enforced: bool,
    pub canonical_remap_enabled: bool,
    pub canonicalize_ar_enabled: bool,
    pub canonicalize_archives_enabled: bool,
    pub canonicalize_elf_enabled: bool,
    pub allow_entropy_leaks: bool,
    pub elapsed_a_ms: u64,
    pub elapsed_b_ms: u64,
}

/// Canonical JSON report emitted by `mantle-rust-cache-quorum perturb-check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerturbCheckReport {
    pub schema: String,
    pub verdict: PerturbCheckVerdict,
    pub canonical_sandbox_enforced: bool,
    pub canonical_remap_enabled: bool,
    #[serde(default)]
    pub canonicalize_ar_enabled: bool,
    #[serde(default)]
    pub canonicalize_archives_enabled: bool,
    #[serde(default)]
    pub canonicalize_elf_enabled: bool,
    pub profile_a: PerturbationProfile,
    pub profile_b: PerturbationProfile,
    pub artifact_a_blake3: String,
    pub artifact_b_blake3: String,
    pub diff_report: ReproDiffReport,
    pub entropy_leaks_a: Vec<EntropyLeakFinding>,
    pub entropy_leaks_b: Vec<EntropyLeakFinding>,
    pub elapsed_a_ms: u64,
    pub elapsed_b_ms: u64,
}

/// Return the default opposing adversarial perturbation profile pair covering
/// all five [`PerturbationAxis`] dimensions (path length/nesting, timezone,
/// locale, `SOURCE_DATE_EPOCH`, and hostname).
#[must_use]
pub fn default_adversarial_perturbation_pair() -> (PerturbationProfile, PerturbationProfile) {
    let profile_a = PerturbationProfile {
        name: "baseline-short-utc".to_string(),
        relative_work_subdir: "a".to_string(),
        relative_out_subdir: "a/out".to_string(),
        tz: "UTC".to_string(),
        lc_all: "C".to_string(),
        lang: "C".to_string(),
        source_date_epoch: "1".to_string(),
        hostname: "mantle-build".to_string(),
    };
    let profile_b = PerturbationProfile {
        name: "perturbed-nested-tokyo".to_string(),
        relative_work_subdir: "b-perturbed-long-path/nested/deep".to_string(),
        relative_out_subdir: "b-perturbed-long-path/nested/deep/out".to_string(),
        tz: "Asia/Tokyo".to_string(),
        lc_all: "en_US.UTF-8".to_string(),
        lang: "en_US.UTF-8".to_string(),
        source_date_epoch: "1900000000".to_string(),
        hostname: "mantle-perturb".to_string(),
    };
    assert_eq!(profile_a.perturbed_axes_against(&profile_b).len(), PerturbationAxis::ALL.len());
    (profile_a, profile_b)
}

/// Pure `#![no_std]` evaluator that combines structural divergence
/// classification ([`classify_artifact_divergence`]) and ambient entropy leak
/// scanning ([`scan_artifact_entropy_leaks`]) across two perturbed build
/// artifacts so any 1-byte divergence or ambient path leak fails closed with
/// exact structural blame.
#[must_use]
pub fn evaluate_perturb_check_results(input: PerturbCheckEvalInput<'_>) -> PerturbCheckReport {
    let diff_options = ReproDiffOptions {
        left_root: input.root_a,
        right_root: input.root_b,
        extra_forbidden_literals: input.extra_forbidden_literals,
    };
    let diff_report = classify_artifact_divergence(input.artifact_a, input.artifact_b, &diff_options);

    let forbidden = collect_forbidden_literals(&diff_options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let entropy_leaks_a = scan_artifact_entropy_leaks(input.artifact_a, &forbidden_refs);
    let entropy_leaks_b = scan_artifact_entropy_leaks(input.artifact_b, &forbidden_refs);

    let verdict = if !diff_report.identical {
        PerturbCheckVerdict::NonReproducibleDivergence
    } else if !input.allow_entropy_leaks
        && (!entropy_leaks_a.is_empty()
            || !entropy_leaks_b.is_empty()
            || !diff_report.dwarf_string_path_leaks.is_empty())
    {
        PerturbCheckVerdict::EntropyLeakDetected
    } else {
        PerturbCheckVerdict::ReproducibleBitForBit
    };

    let artifact_a_blake3 = diff_report.left_blake3.clone();
    let artifact_b_blake3 = diff_report.right_blake3.clone();

    if verdict == PerturbCheckVerdict::ReproducibleBitForBit {
        assert!(diff_report.identical);
        assert_eq!(artifact_a_blake3, artifact_b_blake3);
    } else if !diff_report.identical {
        assert_eq!(verdict, PerturbCheckVerdict::NonReproducibleDivergence);
    }

    PerturbCheckReport {
        schema: PERTURB_CHECK_REPORT_SCHEMA.to_string(),
        verdict,
        canonical_sandbox_enforced: input.canonical_sandbox_enforced,
        canonical_remap_enabled: input.canonical_remap_enabled,
        canonicalize_ar_enabled: input.canonicalize_ar_enabled,
        canonicalize_archives_enabled: input.canonicalize_archives_enabled,
        canonicalize_elf_enabled: input.canonicalize_elf_enabled,
        profile_a: input.profile_a,
        profile_b: input.profile_b,
        artifact_a_blake3,
        artifact_b_blake3,
        diff_report,
        entropy_leaks_a,
        entropy_leaks_b,
        elapsed_a_ms: input.elapsed_a_ms,
        elapsed_b_ms: input.elapsed_b_ms,
    }
}

struct ParsedArMember<'a> {
    summary: ArMemberSummary,
    payload: &'a [u8],
}

struct ParsedElfSection<'a> {
    summary: ElfSectionSummary,
    sh_flags: u64,
    data: &'a [u8],
}

/// Scan artifact bytes for ambient host paths (`/home/`, `/Users/`, `/tmp/.tmp`,
/// `/var/tmp/`) and optional caller-supplied forbidden prefixes/hostnames.
///
/// Findings are deterministically sorted by `(byte_offset, category,
/// matched_pattern, context_snippet)`, deduplicated, and bounded to
/// [`MAX_ENTROPY_FINDINGS`].
#[must_use]
pub fn scan_artifact_entropy_leaks(bytes: &[u8], forbidden_literals: &[&str]) -> Vec<EntropyLeakFinding> {
    let (findings, _) = scan_with_patterns(bytes, AMBIENT_ENTROPY_PATTERNS, forbidden_literals);
    findings
}

/// Build a canonical [`EntropyScanReport`] for a single artifact.
///
/// Combines raw literal ambient path scanning with structured ELF64 LE DWARF
/// `.debug_str`/`.debug_line_str` scanning (including ELF64 `.o` members inside
/// GNU `ar` / `.rlib` archives).
#[must_use]
pub fn build_entropy_scan_report(bytes: &[u8], forbidden_literals: &[&str]) -> EntropyScanReport {
    let artifact_blake3 = blake3::hash(bytes).to_hex().to_string();
    let (findings, truncated) = scan_with_patterns(bytes, AMBIENT_ENTROPY_PATTERNS, forbidden_literals);
    let dwarf_string_path_leaks = analyze_artifact_dwarf_string_leaks(bytes, forbidden_literals);
    let compressed_dwarf_sections = detect_artifact_compressed_dwarf_sections(bytes);
    let clean = findings.is_empty() && dwarf_string_path_leaks.is_empty();
    assert_eq!(clean, findings.is_empty() && dwarf_string_path_leaks.is_empty());
    EntropyScanReport {
        schema: ENTROPY_SCAN_REPORT_SCHEMA.to_string(),
        artifact_blake3,
        artifact_bytes: bytes.len(),
        clean,
        findings,
        truncated,
        dwarf_string_path_leaks,
        compressed_dwarf_sections,
    }
}

/// Parse a GNU `ar` archive (`!<arch>\n`) purely in `#![no_std]` and return
/// bounded member summaries, or `None` if `bytes` is not a valid GNU `ar`
/// archive.
#[must_use]
pub fn parse_gnu_ar_members(bytes: &[u8]) -> Option<Vec<ArMemberSummary>> {
    let parsed = parse_gnu_ar_internal(bytes)?;
    Some(parsed.into_iter().map(|member| member.summary).collect())
}

/// Parse a 64-bit little-endian ELF section header table (`\x7fELF`, class=2,
/// data=1) purely in `#![no_std]` and return bounded section summaries, or
/// `None` if `bytes` is not a valid 64-bit LE ELF with a valid section table.
#[must_use]
pub fn parse_elf64_le_sections(bytes: &[u8]) -> Option<Vec<ElfSectionSummary>> {
    let parsed = parse_elf64_le_internal(bytes)?;
    Some(parsed.into_iter().map(|section| section.summary).collect())
}

/// Parse an ELF `SHT_NOTE` section or `PT_NOTE` segment (such as
/// `.note.gnu.build-id`) purely in `#![no_std]` and extract the lowercase hex
/// descriptor of the first `NT_GNU_BUILD_ID` (`type == 3`, name `"GNU\0"`) note.
#[must_use]
pub fn parse_gnu_build_id_note(data: &[u8]) -> Option<String> {
    parse_gnu_build_id_note_aligned(data, 4)
}

fn parse_gnu_build_id_note_aligned(data: &[u8], note_align: usize) -> Option<String> {
    let mut offset = 0usize;
    let mut note_count = 0usize;
    while offset < data.len() && note_count < MAX_ELF_NOTES_PER_SECTION {
        let header_end = offset.checked_add(ELF_NHDR_BYTES)?;
        if header_end > data.len() {
            return None;
        }
        let namesz = usize::try_from(read_u32_le(data, offset)?).ok()?;
        let descsz = usize::try_from(read_u32_le(data, offset.checked_add(4)?)?).ok()?;
        let note_type = read_u32_le(data, offset.checked_add(8)?)?;

        let name_end = header_end.checked_add(namesz)?;
        if name_end > data.len() {
            return None;
        }
        let desc_start = align_up(name_end, note_align)?;
        let desc_end = desc_start.checked_add(descsz)?;
        if desc_end > data.len() {
            return None;
        }

        if note_type == NT_GNU_BUILD_ID
            && &data[header_end..name_end] == GNU_NOTE_NAME
            && descsz > 0
            && descsz <= MAX_BUILD_ID_BYTES
        {
            return Some(data_encoding::HEXLOWER.encode(&data[desc_start..desc_end]));
        }

        offset = align_up(desc_end, note_align)?;
        note_count = note_count.saturating_add(1);
    }
    None
}

/// Extract the lowercase hex GNU build-ID descriptor from a 64-bit
/// little-endian ELF artifact, preferring `.note.gnu.build-id`, falling back
/// to any `SHT_NOTE` section, and falling back to `PT_NOTE` program segments
/// when section headers have been stripped (`e_shoff == 0 && e_shnum == 0`).
#[must_use]
pub fn extract_elf64_le_build_id_hex(bytes: &[u8]) -> Option<String> {
    if let Some(sections) = parse_elf64_le_internal(bytes) {
        return extract_build_id_from_elf_sections(&sections);
    }
    extract_build_id_from_elf_phdrs(bytes)
}

/// Scan a single ELF DWARF string table section (`.debug_str` or DWARF v5
/// `.debug_line_str`) purely in `#![no_std]` for NUL-terminated UTF-8/ASCII
/// unremapped build-root or host path leaks.
///
/// Strictly bounded by [`MAX_DWARF_STRING_SECTION_BYTES`],
/// [`MAX_DWARF_STRING_ENTRIES_SCANNED`], [`MAX_DWARF_STRING_BYTES`], and
/// [`MAX_DWARF_PATH_LEAKS`]. Unterminated trailing strings, control bytes, and
/// invalid UTF-8 sequences are handled safely without panicking.
///
/// Built-in unremapped prefixes checked are `/home/`, `/Users/`, `/tmp/`,
/// `/var/tmp/`, and non-canonical `/build/` paths (excluding Mantle's canonical
/// remapped `/build/work`, `/build/out`, and `/build/in` prefixes unless
/// explicitly listed in `custom_roots`).
#[must_use]
pub fn scan_dwarf_string_section_path_leaks(
    section_name: &str,
    data: &[u8],
    custom_roots: &[&str],
) -> Vec<DwarfStringPathLeak> {
    let mut custom = BTreeSet::new();
    for &root in custom_roots {
        let normalized = if root.starts_with('/') {
            root.trim_end_matches('/')
        } else {
            root
        };
        if !normalized.is_empty() && normalized.len() <= MAX_FORBIDDEN_PATTERN_BYTES {
            if custom.len() >= MAX_FORBIDDEN_PATTERNS && !custom.contains(normalized) {
                continue;
            }
            custom.insert(normalized);
        }
    }
    let custom_list: Vec<&str> = custom.into_iter().take(MAX_FORBIDDEN_PATTERNS).collect();

    let scan_limit = data.len().min(MAX_DWARF_STRING_SECTION_BYTES);
    let bounded = &data[..scan_limit];
    let mut cursor = 0usize;
    let mut entries_scanned = 0usize;
    let mut leaks = BTreeSet::new();

    while cursor < bounded.len() && entries_scanned < MAX_DWARF_STRING_ENTRIES_SCANNED {
        if leaks.len() >= MAX_DWARF_PATH_LEAKS {
            break;
        }
        let mut end = cursor;
        while end < bounded.len() && bounded[end] != 0 {
            end = end.saturating_add(1);
        }
        let entry_len = end.saturating_sub(cursor);
        if entry_len > 0 {
            let capped_end = cursor.saturating_add(entry_len.min(MAX_DWARF_STRING_BYTES));
            if let Some(text) = decode_dwarf_printable_str(&bounded[cursor..capped_end])
                && let Some(matched_prefix) = match_dwarf_path_leak(&text, &custom_list)
            {
                leaks.insert(DwarfStringPathLeak {
                    section_name: section_name.to_string(),
                    byte_offset: cursor,
                    matched_prefix: matched_prefix.to_string(),
                    leaked_path: text,
                });
            }
        }
        entries_scanned = entries_scanned.saturating_add(1);
        cursor = if end < bounded.len() {
            end.saturating_add(1)
        } else {
            bounded.len()
        };
    }

    leaks.into_iter().collect()
}

fn collect_elf_sections_dwarf_string_leaks(
    sections: &[ParsedElfSection<'_>],
    member_prefix: Option<&str>,
    custom_roots: &[&str],
    all_leaks: &mut BTreeSet<DwarfStringPathLeak>,
) {
    for section in sections {
        if all_leaks.len() >= MAX_DWARF_PATH_LEAKS {
            break;
        }
        if !is_elf_debug_str_section(&section.summary.name)
            || is_elf_compressed_debug_str_section(&section.summary.name, section.sh_flags)
        {
            continue;
        }
        let section_label = format_elf_section_label(member_prefix, &section.summary.name);
        for leak in scan_dwarf_string_section_path_leaks(&section_label, section.data, custom_roots) {
            if all_leaks.len() >= MAX_DWARF_PATH_LEAKS {
                break;
            }
            all_leaks.insert(leak);
        }
    }
}

fn collect_elf_compressed_dwarf_sections(
    sections: &[ParsedElfSection<'_>],
    member_prefix: Option<&str>,
    out: &mut BTreeSet<String>,
) {
    for section in sections {
        if out.len() >= MAX_ELF_SECTIONS {
            break;
        }
        if is_elf_compressed_debug_str_section(&section.summary.name, section.sh_flags) {
            out.insert(format_elf_section_label(member_prefix, &section.summary.name));
        }
    }
}

/// Detect compressed DWARF string sections in a 64-bit little-endian ELF
/// artifact: `.debug_str` / `.debug_line_str` carrying `SHF_COMPRESSED`
/// (`0x800`), or legacy GNU `.zdebug_str` / `.zdebug_line_str` sections.
///
/// Returns deterministically sorted, deduplicated section names (bounded by
/// [`MAX_ELF_SECTIONS`]), or an empty `Vec` safely for non-ELF or corrupt
/// inputs.
#[must_use]
pub fn detect_elf64_le_compressed_dwarf_sections(bytes: &[u8]) -> Vec<String> {
    let Some(sections) = parse_elf64_le_internal(bytes) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    collect_elf_compressed_dwarf_sections(&sections, None, &mut found);
    found.into_iter().collect()
}

/// Detect compressed DWARF string sections in an artifact — either a direct
/// 64-bit little-endian ELF binary/object OR a GNU `ar` archive (`.rlib`/`.a`)
/// containing ELF64 `.o` members.
///
/// Compressed sections include `.debug_str`/`.debug_line_str` with
/// `SHF_COMPRESSED` (`0x800`) and GNU `.zdebug_str`/`.zdebug_line_str`.
/// For GNU `ar` members, names are attributed as `<member>:<section>`.
#[must_use]
pub fn detect_artifact_compressed_dwarf_sections(bytes: &[u8]) -> Vec<String> {
    let mut found = BTreeSet::new();
    if let Some(sections) = parse_elf64_le_internal(bytes) {
        collect_elf_compressed_dwarf_sections(&sections, None, &mut found);
    } else if let Some(members) = parse_gnu_ar_internal(bytes) {
        for member in &members {
            if found.len() >= MAX_ELF_SECTIONS {
                break;
            }
            let Some(sections) = parse_elf64_le_internal(member.payload) else {
                continue;
            };
            collect_elf_compressed_dwarf_sections(&sections, Some(member.summary.name.as_str()), &mut found);
        }
    }
    found.into_iter().collect()
}

/// Inspect all `.debug_str` and `.debug_line_str` (DWARF v5) sections in a
/// 64-bit little-endian ELF artifact and return bounded, deterministically
/// sorted unremapped build-root/host path leaks.
///
/// Returns an empty `Vec` safely (zero panics) for non-ELF artifacts,
/// stripped-section ELFs, or binaries with corrupt `.shstrtab` / section bounds.
#[must_use]
pub fn analyze_elf64_le_dwarf_string_leaks(bytes: &[u8], custom_roots: &[&str]) -> Vec<DwarfStringPathLeak> {
    let Some(sections) = parse_elf64_le_internal(bytes) else {
        return Vec::new();
    };
    let mut all_leaks = BTreeSet::new();
    collect_elf_sections_dwarf_string_leaks(&sections, None, custom_roots, &mut all_leaks);
    all_leaks.into_iter().collect()
}

/// Inspect an artifact — either a direct 64-bit little-endian ELF binary,
/// shared object, or object file, OR a GNU `ar` archive (such as a Rust `.rlib`
/// or `.a` static library) containing ELF64 `.o` members — for unremapped
/// build-root/host path leaks in `.debug_str` and DWARF v5 `.debug_line_str`
/// sections.
///
/// For GNU `ar` members, `section_name` is attributed as
/// `<member_name>:<section_name>` (e.g. `crate.rcgu.o:.debug_str`).
/// Returns an empty `Vec` safely (zero panics) for non-ELF/non-`ar` artifacts,
/// stripped-section ELFs, or corrupt headers.
#[must_use]
pub fn analyze_artifact_dwarf_string_leaks(bytes: &[u8], custom_roots: &[&str]) -> Vec<DwarfStringPathLeak> {
    let mut all_leaks = BTreeSet::new();
    if let Some(sections) = parse_elf64_le_internal(bytes) {
        collect_elf_sections_dwarf_string_leaks(&sections, None, custom_roots, &mut all_leaks);
    } else if let Some(members) = parse_gnu_ar_internal(bytes) {
        for member in &members {
            if all_leaks.len() >= MAX_DWARF_PATH_LEAKS {
                break;
            }
            let Some(sections) = parse_elf64_le_internal(member.payload) else {
                continue;
            };
            collect_elf_sections_dwarf_string_leaks(
                &sections,
                Some(member.summary.name.as_str()),
                custom_roots,
                &mut all_leaks,
            );
        }
    }
    all_leaks.into_iter().collect()
}

/// Returns `true` when `name` is an ELF DWARF debug section (`.debug_*` or
/// `.zdebug_*`, including `.debug_str`, `.debug_line_str`, `.debug_line`,
/// `.debug_info`, `.debug_abbrev`, `.debug_ranges`, `.debug_aranges`,
/// `.debug_loc`, and `.debug_frame`).
#[must_use]
pub fn is_elf_dwarf_section(name: &str) -> bool {
    name.starts_with(".debug_") || name.starts_with(".zdebug_")
}

#[derive(Default)]
struct DiffAccumulator {
    findings: Vec<DivergenceFinding>,
    ar_member_deltas: Vec<ArMemberDelta>,
    elf_section_deltas: Vec<ElfSectionDelta>,
    left_build_id_hex: Option<String>,
    right_build_id_hex: Option<String>,
    dwarf_sections_diverged: BTreeSet<String>,
    debug_str_path_leaks: BTreeSet<String>,
    dwarf_string_path_leaks: BTreeSet<DwarfStringPathLeak>,
}

/// Compare two artifacts structurally and classify the root cause of any
/// reproducibility divergence.
#[must_use]
pub fn classify_artifact_divergence(left: &[u8], right: &[u8], options: &ReproDiffOptions<'_>) -> ReproDiffReport {
    let left_blake3 = blake3::hash(left).to_hex().to_string();
    let right_blake3 = blake3::hash(right).to_hex().to_string();
    let identical = left == right;

    let forbidden = collect_forbidden_literals(options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let entropy_leaks = merge_entropy_leaks(
        scan_artifact_entropy_leaks(left, &forbidden_refs),
        scan_artifact_entropy_leaks(right, &forbidden_refs),
    );

    if identical {
        assert_eq!(left_blake3, right_blake3);
        let build_id_hex = extract_elf64_le_build_id_hex(left);
        let dwarf_string_path_leaks = analyze_artifact_dwarf_string_leaks(left, &forbidden_refs);
        let compressed_dwarf_sections = detect_artifact_compressed_dwarf_sections(left);
        let debug_str_path_leaks: Vec<String> = dwarf_string_path_leaks
            .iter()
            .map(|leak| leak.leaked_path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .take(MAX_ENTROPY_FINDINGS)
            .collect();
        return ReproDiffReport {
            schema: REPRO_DIFF_REPORT_SCHEMA.to_string(),
            left_blake3,
            right_blake3,
            left_size_bytes: left.len(),
            right_size_bytes: right.len(),
            identical: true,
            primary_category: DivergenceCategory::Identical,
            findings: Vec::new(),
            ar_member_deltas: Vec::new(),
            elf_section_deltas: Vec::new(),
            entropy_leaks,
            left_build_id_hex: build_id_hex.clone(),
            right_build_id_hex: build_id_hex,
            dwarf_sections_diverged: Vec::new(),
            debug_str_path_leaks,
            dwarf_string_path_leaks,
            compressed_dwarf_sections,
        };
    }

    let mut acc = DiffAccumulator::default();

    let primary_category = if let (Some(left_ar), Some(right_ar)) =
        (parse_gnu_ar_internal(left), parse_gnu_ar_internal(right))
    {
        classify_ar_divergence(&left_ar, &right_ar, options, &mut acc)
    } else if let (Some(left_elf), Some(right_elf)) = (parse_elf64_le_internal(left), parse_elf64_le_internal(right)) {
        classify_elf_divergence(left, right, &left_elf, &right_elf, options, None, &mut acc)
    } else {
        acc.left_build_id_hex = extract_elf64_le_build_id_hex(left);
        acc.right_build_id_hex = extract_elf64_le_build_id_hex(right);
        classify_raw_divergence(left, right, options, None, &mut acc.findings)
    };

    let mut compressed_set = BTreeSet::new();
    for section in detect_artifact_compressed_dwarf_sections(left)
        .into_iter()
        .chain(detect_artifact_compressed_dwarf_sections(right))
    {
        if compressed_set.len() >= MAX_ELF_SECTIONS {
            break;
        }
        compressed_set.insert(section);
    }
    let compressed_dwarf_sections: Vec<String> = compressed_set.into_iter().collect();
    if !compressed_dwarf_sections.is_empty() {
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::DebugInfoDivergence,
            summary: format!(
                "compressed DWARF string section(s) present ({}); uncompressed DWARF string leak scanning skipped",
                compressed_dwarf_sections.join(", ")
            ),
            location: compressed_dwarf_sections.first().cloned(),
            byte_offset: None,
        });
    }

    acc.findings.truncate(MAX_DIVERGENCE_FINDINGS);
    assert_ne!(primary_category, DivergenceCategory::Identical);

    ReproDiffReport {
        schema: REPRO_DIFF_REPORT_SCHEMA.to_string(),
        left_blake3,
        right_blake3,
        left_size_bytes: left.len(),
        right_size_bytes: right.len(),
        identical: false,
        primary_category,
        findings: acc.findings,
        ar_member_deltas: acc.ar_member_deltas,
        elf_section_deltas: acc.elf_section_deltas,
        entropy_leaks,
        left_build_id_hex: acc.left_build_id_hex,
        right_build_id_hex: acc.right_build_id_hex,
        dwarf_sections_diverged: acc.dwarf_sections_diverged.into_iter().take(MAX_ELF_SECTIONS).collect(),
        debug_str_path_leaks: acc.debug_str_path_leaks.into_iter().take(MAX_ENTROPY_FINDINGS).collect(),
        dwarf_string_path_leaks: acc.dwarf_string_path_leaks.into_iter().take(MAX_DWARF_PATH_LEAKS).collect(),
        compressed_dwarf_sections,
    }
}

fn collect_forbidden_literals(options: &ReproDiffOptions<'_>) -> Vec<String> {
    let mut unique = BTreeSet::new();
    if let Some(root) = options.left_root
        && !root.is_empty()
        && root.len() <= MAX_FORBIDDEN_PATTERN_BYTES
    {
        unique.insert(root.to_string());
    }
    if let Some(root) = options.right_root
        && !root.is_empty()
        && root.len() <= MAX_FORBIDDEN_PATTERN_BYTES
    {
        unique.insert(root.to_string());
    }
    for &literal in options.extra_forbidden_literals {
        if unique.len() >= MAX_FORBIDDEN_PATTERNS {
            break;
        }
        if !literal.is_empty() && literal.len() <= MAX_FORBIDDEN_PATTERN_BYTES {
            unique.insert(literal.to_string());
        }
    }
    unique.into_iter().take(MAX_FORBIDDEN_PATTERNS).collect()
}

fn merge_entropy_leaks(left: Vec<EntropyLeakFinding>, right: Vec<EntropyLeakFinding>) -> Vec<EntropyLeakFinding> {
    let mut merged = BTreeSet::new();
    for finding in left.into_iter().chain(right) {
        if merged.len() >= MAX_ENTROPY_FINDINGS {
            break;
        }
        merged.insert(finding);
    }
    merged.into_iter().collect()
}

fn scan_with_patterns(
    bytes: &[u8],
    builtin_patterns: &[(&[u8], EntropyLeakCategory)],
    forbidden_literals: &[&str],
) -> (Vec<EntropyLeakFinding>, bool) {
    let mut findings = BTreeSet::new();
    let mut truncated = false;

    for &(needle, category) in builtin_patterns {
        scan_needle_into(bytes, needle, category, &mut findings, &mut truncated);
    }

    let mut custom = BTreeSet::new();
    for &literal in forbidden_literals {
        if custom.len() >= MAX_FORBIDDEN_PATTERNS {
            break;
        }
        if !literal.is_empty() && literal.len() <= MAX_FORBIDDEN_PATTERN_BYTES {
            custom.insert(literal);
        }
    }
    for literal in custom {
        scan_needle_into(
            bytes,
            literal.as_bytes(),
            EntropyLeakCategory::ForbiddenCustomPrefix,
            &mut findings,
            &mut truncated,
        );
    }

    (findings.into_iter().collect(), truncated)
}

fn scan_needle_into(
    haystack: &[u8],
    needle: &[u8],
    category: EntropyLeakCategory,
    findings: &mut BTreeSet<EntropyLeakFinding>,
    truncated: &mut bool,
) {
    if needle.is_empty() || needle.len() > haystack.len() {
        return;
    }
    let pattern_text = String::from_utf8_lossy(needle).into_owned();
    let mut cursor = 0usize;
    while let Some(rel) = find_subslice(&haystack[cursor..], needle) {
        let offset = cursor.saturating_add(rel);
        if findings.len() >= MAX_ENTROPY_FINDINGS {
            *truncated = true;
            break;
        }
        let context_snippet = extract_ascii_snippet(haystack, offset, MAX_SNIPPET_BYTES);
        findings.insert(EntropyLeakFinding {
            category,
            byte_offset: offset,
            matched_pattern: pattern_text.clone(),
            context_snippet,
        });
        cursor = offset.saturating_add(needle.len());
        if cursor >= haystack.len() {
            break;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len().checked_sub(needle.len())?;
    let mut idx = 0usize;
    while idx <= last_start {
        if haystack[idx] == first && &haystack[idx..idx.saturating_add(needle.len())] == needle {
            return Some(idx);
        }
        idx = idx.saturating_add(1);
    }
    None
}

fn extract_ascii_snippet(bytes: &[u8], start: usize, max_len: usize) -> String {
    let end_limit = start.saturating_add(max_len).min(bytes.len());
    let mut snippet = String::new();
    for &byte in &bytes[start..end_limit] {
        if !(0x20..0x7f).contains(&byte) {
            break;
        }
        snippet.push(char::from(byte));
    }
    snippet
}

fn parse_gnu_ar_internal(bytes: &[u8]) -> Option<Vec<ParsedArMember<'_>>> {
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return None;
    }
    let mut offset = AR_MAGIC.len();
    let mut members = Vec::new();
    let mut extended_names: Option<&[u8]> = None;

    while offset < bytes.len() {
        if members.len() >= MAX_AR_MEMBERS {
            return None;
        }
        let header_end = offset.checked_add(AR_HEADER_BYTES)?;
        if header_end > bytes.len() {
            return None;
        }
        let header = &bytes[offset..header_end];
        if &header[58..60] != AR_HEADER_TRAILER {
            return None;
        }
        let raw_name = trim_ascii_spaces(&header[0..16]);
        let mtime = ascii_field_string(&header[16..28])?;
        let uid = ascii_field_string(&header[28..34])?;
        let gid = ascii_field_string(&header[34..40])?;
        let mode = ascii_field_string(&header[40..48])?;
        let size_str = ascii_field_string(&header[48..58])?;
        let size_bytes = size_str.parse::<usize>().ok()?;

        let payload_start = header_end;
        let payload_end = payload_start.checked_add(size_bytes)?;
        if payload_end > bytes.len() {
            return None;
        }
        let payload = &bytes[payload_start..payload_end];

        let name = if raw_name == b"//" {
            extended_names = Some(payload);
            "//".to_string()
        } else if raw_name == b"/" {
            "/".to_string()
        } else if let Some(ext_offset_bytes) = raw_name.strip_prefix(b"/")
            && !ext_offset_bytes.is_empty()
            && ext_offset_bytes.iter().all(u8::is_ascii_digit)
        {
            resolve_ar_extended_name(extended_names, ext_offset_bytes, raw_name)
        } else {
            let trimmed = raw_name.strip_suffix(b"/").unwrap_or(raw_name);
            String::from_utf8_lossy(trimmed).into_owned()
        };

        let payload_blake3 = blake3::hash(payload).to_hex().to_string();
        let index = members.len();
        members.push(ParsedArMember {
            summary: ArMemberSummary {
                index,
                name,
                mtime,
                uid,
                gid,
                mode,
                size_bytes,
                payload_blake3,
            },
            payload,
        });

        offset = payload_end;
        if size_bytes % 2 == 1 && offset < bytes.len() {
            offset = offset.checked_add(1)?;
        }
    }

    Some(members)
}

fn resolve_ar_extended_name(extended_names: Option<&[u8]>, offset_bytes: &[u8], fallback_raw: &[u8]) -> String {
    let fallback = || String::from_utf8_lossy(fallback_raw).into_owned();
    let Some(table) = extended_names else {
        return fallback();
    };
    let Ok(offset_str) = core::str::from_utf8(offset_bytes) else {
        return fallback();
    };
    let Ok(start) = offset_str.parse::<usize>() else {
        return fallback();
    };
    if start >= table.len() {
        return fallback();
    }
    let slice = &table[start..table.len().min(start.saturating_add(MAX_AR_EXTENDED_NAME_BYTES))];
    let mut end = 0usize;
    while end < slice.len() {
        if slice[end] == b'\n' || slice[end] == b'/' || slice[end] == 0 {
            break;
        }
        end = end.saturating_add(1);
    }
    if end == 0 {
        fallback()
    } else {
        String::from_utf8_lossy(&slice[..end]).into_owned()
    }
}

fn trim_ascii_spaces(mut bytes: &[u8]) -> &[u8] {
    while let Some((&b' ', rest)) = bytes.split_first() {
        bytes = rest;
    }
    while let Some((&b' ', rest)) = bytes.split_last() {
        bytes = rest;
    }
    bytes
}

fn ascii_field_string(bytes: &[u8]) -> Option<String> {
    let trimmed = trim_ascii_spaces(bytes);
    let text = core::str::from_utf8(trimmed).ok()?;
    Some(text.to_string())
}

fn parse_elf64_le_internal(bytes: &[u8]) -> Option<Vec<ParsedElfSection<'_>>> {
    if bytes.len() < ELF64_EHDR_MIN_BYTES {
        return None;
    }
    if &bytes[0..4] != ELF_MAGIC || bytes[4] != ELF_CLASS_64 || bytes[5] != ELF_DATA_LSB {
        return None;
    }

    let e_shoff = read_u64_le(bytes, 40)?;
    let e_shentsize = usize::from(read_u16_le(bytes, 58)?);
    let e_shnum = usize::from(read_u16_le(bytes, 60)?);
    let e_shstrndx = usize::from(read_u16_le(bytes, 62)?);

    if e_shoff == 0 || e_shentsize < ELF64_SHDR_MIN_BYTES || e_shnum == 0 || e_shnum > MAX_ELF_SECTIONS {
        return None;
    }
    if e_shstrndx >= e_shnum {
        return None;
    }
    let shoff_usize = usize::try_from(e_shoff).ok()?;
    let sh_table_bytes = e_shnum.checked_mul(e_shentsize)?;
    let sh_table_end = shoff_usize.checked_add(sh_table_bytes)?;
    if sh_table_end > bytes.len() {
        return None;
    }

    let strtab_hdr_off = shoff_usize.checked_add(e_shstrndx.checked_mul(e_shentsize)?)?;
    let strtab_offset = usize::try_from(read_u64_le(bytes, strtab_hdr_off.checked_add(24)?)?).ok()?;
    let strtab_size = usize::try_from(read_u64_le(bytes, strtab_hdr_off.checked_add(32)?)?).ok()?;
    let strtab_end = strtab_offset.checked_add(strtab_size)?;
    if strtab_end > bytes.len() {
        return None;
    }
    let shstrtab = &bytes[strtab_offset..strtab_end];

    let mut sections = Vec::with_capacity(e_shnum);
    for idx in 0..e_shnum {
        let hdr_off = shoff_usize.checked_add(idx.checked_mul(e_shentsize)?)?;
        let sh_name = usize::try_from(read_u32_le(bytes, hdr_off)?).ok()?;
        let sh_type = read_u32_le(bytes, hdr_off.checked_add(4)?)?;
        let sh_flags = read_u64_le(bytes, hdr_off.checked_add(8)?)?;
        let sh_offset = read_u64_le(bytes, hdr_off.checked_add(24)?)?;
        let sh_size = read_u64_le(bytes, hdr_off.checked_add(32)?)?;

        let name = read_cstr_bounded(shstrtab, sh_name, MAX_SECTION_NAME_BYTES)?;
        let data: &[u8] = if sh_type == SHT_NOBITS || sh_type == SHT_NULL {
            &[]
        } else {
            let off_usize = usize::try_from(sh_offset).ok()?;
            let size_usize = usize::try_from(sh_size).ok()?;
            let end_usize = off_usize.checked_add(size_usize)?;
            if end_usize > bytes.len() {
                return None;
            }
            &bytes[off_usize..end_usize]
        };

        let digest = blake3::hash(data).to_hex().to_string();
        sections.push(ParsedElfSection {
            summary: ElfSectionSummary {
                index: idx,
                name,
                section_type: sh_type,
                offset: sh_offset,
                size_bytes: sh_size,
                blake3: digest,
            },
            sh_flags,
            data,
        });
    }

    Some(sections)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice: [u8; 2] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice: [u8; 4] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let slice: [u8; 8] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

fn read_cstr_bounded(table: &[u8], offset: usize, max_len: usize) -> Option<String> {
    if offset >= table.len() {
        return None;
    }
    let slice = &table[offset..table.len().min(offset.saturating_add(max_len))];
    let mut end = 0usize;
    while end < slice.len() && slice[end] != 0 {
        end = end.saturating_add(1);
    }
    Some(String::from_utf8_lossy(&slice[..end]).into_owned())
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

fn decode_dwarf_printable_str(raw: &[u8]) -> Option<String> {
    if raw.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut valid_len = raw.len();
    while valid_len > 0 {
        if let Ok(text) = core::str::from_utf8(&raw[..valid_len]) {
            return Some(text.to_string());
        }
        if raw.len().saturating_sub(valid_len) > 3 {
            return None;
        }
        valid_len = valid_len.saturating_sub(1);
    }
    None
}

fn is_canonical_mantle_build_path(path: &str) -> bool {
    matches!(path, "/build/work" | "/build/out" | "/build/in")
        || path.starts_with("/build/work/")
        || path.starts_with("/build/out/")
        || path.starts_with("/build/in/")
}

fn matches_custom_path_root(text: &str, root: &str) -> bool {
    let bytes = text.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(root) {
        let pos = search_from.saturating_add(rel);
        let end = pos.saturating_add(root.len());

        let start_ok = pos == 0 || {
            let prev = bytes[pos.saturating_sub(1)];
            !prev.is_ascii_alphanumeric() && !matches!(prev, b'-' | b'_' | b'.' | b'/')
        };
        let end_ok = end == bytes.len() || {
            let next = bytes[end];
            next == b'/' || (!next.is_ascii_alphanumeric() && !matches!(next, b'-' | b'_' | b'.'))
        };
        if start_ok && end_ok {
            return true;
        }

        // `root` begins with ASCII '/', so `pos + 1` is always a valid UTF-8 char boundary.
        search_from = pos.saturating_add(1);
        if search_from >= text.len() {
            break;
        }
    }
    false
}

fn match_dwarf_path_leak<'a>(text: &str, custom_roots: &[&'a str]) -> Option<&'a str> {
    for &root in custom_roots {
        if root.starts_with('/') {
            if matches_custom_path_root(text, root) {
                return Some(root);
            }
        } else if text.contains(root) {
            return Some(root);
        }
    }
    for &prefix in DWARF_PATH_LEAK_PREFIXES {
        if prefix == "/build/" {
            let mut cursor = 0usize;
            while let Some(rel) = text[cursor..].find(prefix) {
                let pos = cursor.saturating_add(rel);
                if !is_canonical_mantle_build_path(&text[pos..]) {
                    return Some(prefix);
                }
                cursor = pos.saturating_add(prefix.len());
                if cursor >= text.len() {
                    break;
                }
            }
        } else if text.contains(prefix) {
            return Some(prefix);
        }
    }
    None
}

fn extract_build_id_from_elf_sections(sections: &[ParsedElfSection<'_>]) -> Option<String> {
    for section in sections {
        if section.summary.name == ".note.gnu.build-id"
            && let Some(hex) = parse_gnu_build_id_note(section.data)
        {
            return Some(hex);
        }
    }
    for section in sections {
        if section.summary.section_type == SHT_NOTE
            && let Some(hex) = parse_gnu_build_id_note(section.data)
        {
            return Some(hex);
        }
    }
    None
}

fn extract_build_id_from_elf_phdrs(bytes: &[u8]) -> Option<String> {
    if bytes.len() < ELF64_EHDR_MIN_BYTES {
        return None;
    }
    if &bytes[0..4] != ELF_MAGIC || bytes[4] != ELF_CLASS_64 || bytes[5] != ELF_DATA_LSB || bytes[6] != 1 {
        return None;
    }
    let e_ehsize = usize::from(read_u16_le(bytes, 52)?);
    if e_ehsize != ELF64_EHDR_MIN_BYTES {
        return None;
    }

    // Strict stripped-section guard: only fall back to PT_NOTE when section headers are cleanly absent.
    let e_shoff = read_u64_le(bytes, 40)?;
    let e_shentsize = usize::from(read_u16_le(bytes, 58)?);
    let e_shnum = usize::from(read_u16_le(bytes, 60)?);
    let e_shstrndx = usize::from(read_u16_le(bytes, 62)?);
    if e_shoff != 0 || e_shnum != 0 || e_shstrndx != 0 || (e_shentsize != 0 && e_shentsize != ELF64_SHDR_MIN_BYTES) {
        return None;
    }

    let e_phoff = read_u64_le(bytes, 32)?;
    let e_phentsize = usize::from(read_u16_le(bytes, 54)?);
    let e_phnum = usize::from(read_u16_le(bytes, 56)?);
    if e_phoff == 0 || e_phentsize != ELF64_PHDR_MIN_BYTES || e_phnum == 0 || e_phnum > MAX_ELF_PROGRAM_HEADERS {
        return None;
    }
    let phoff_usize = usize::try_from(e_phoff).ok()?;
    if phoff_usize < ELF64_EHDR_MIN_BYTES {
        return None;
    }
    let ph_table_bytes = e_phnum.checked_mul(e_phentsize)?;
    let ph_table_end = phoff_usize.checked_add(ph_table_bytes)?;
    if ph_table_end > bytes.len() {
        return None;
    }

    for idx in 0..e_phnum {
        let hdr_off = phoff_usize.checked_add(idx.checked_mul(e_phentsize)?)?;
        let p_type = read_u32_le(bytes, hdr_off)?;
        if p_type != PT_NOTE {
            continue;
        }
        let p_offset = usize::try_from(read_u64_le(bytes, hdr_off.checked_add(8)?)?).ok()?;
        let p_filesz = usize::try_from(read_u64_le(bytes, hdr_off.checked_add(32)?)?).ok()?;
        let p_align = read_u64_le(bytes, hdr_off.checked_add(48)?)?;
        let note_align = match p_align {
            0 | 1 | 4 => 4usize,
            8 => 8usize,
            _ => return None,
        };
        let seg_end = p_offset.checked_add(p_filesz)?;
        if seg_end > bytes.len() {
            return None;
        }
        if p_filesz > 0 && (p_offset < ELF64_EHDR_MIN_BYTES || (p_offset < ph_table_end && phoff_usize < seg_end)) {
            return None;
        }
        if let Some(hex) = parse_gnu_build_id_note_aligned(&bytes[p_offset..seg_end], note_align) {
            return Some(hex);
        }
    }
    None
}

fn classify_ar_divergence(
    left_members: &[ParsedArMember<'_>],
    right_members: &[ParsedArMember<'_>],
    options: &ReproDiffOptions<'_>,
    acc: &mut DiffAccumulator,
) -> DivergenceCategory {
    let left_seq: Vec<(&str, &str)> = left_members
        .iter()
        .map(|member| (member.summary.name.as_str(), member.summary.payload_blake3.as_str()))
        .collect();
    let right_seq: Vec<(&str, &str)> = right_members
        .iter()
        .map(|member| (member.summary.name.as_str(), member.summary.payload_blake3.as_str()))
        .collect();

    // Case 1: Identical ordered (name, payload_blake3) sequence -> header metadata (mtime/uid/gid/mode)
    // leak!
    if left_seq == right_seq {
        for (left_m, right_m) in left_members.iter().zip(right_members.iter()) {
            let l = &left_m.summary;
            let r = &right_m.summary;
            if l.mtime != r.mtime || l.uid != r.uid || l.gid != r.gid || l.mode != r.mode {
                acc.ar_member_deltas.push(ArMemberDelta {
                    member_name: l.name.clone(),
                    kind: ArDeltaKind::HeaderMetadataOnly,
                    left_index: Some(l.index),
                    right_index: Some(r.index),
                    left_mtime: Some(l.mtime.clone()),
                    right_mtime: Some(r.mtime.clone()),
                    left_uid_gid: Some(format!("{}:{}", l.uid, l.gid)),
                    right_uid_gid: Some(format!("{}:{}", r.uid, r.gid)),
                    left_payload_blake3: Some(l.payload_blake3.clone()),
                    right_payload_blake3: Some(r.payload_blake3.clone()),
                });
                push_finding(&mut acc.findings, DivergenceFinding {
                    category: DivergenceCategory::TimestampLeak,
                    summary: format!(
                        "GNU ar member '{}' header metadata differs (mtime {} vs {}, uid:gid {}:{} vs {}:{}, mode {} vs {}) while payload is identical",
                        l.name, l.mtime, r.mtime, l.uid, l.gid, r.uid, r.gid, l.mode, r.mode
                    ),
                    location: Some(l.name.clone()),
                    byte_offset: None,
                });
            }
        }
        if acc.findings.is_empty() {
            push_finding(&mut acc.findings, DivergenceFinding {
                category: DivergenceCategory::TimestampLeak,
                summary: "GNU ar archive payloads match in identical order; archive header padding/metadata differs"
                    .to_string(),
                location: None,
                byte_offset: None,
            });
        }
        return DivergenceCategory::TimestampLeak;
    }

    // Case 2: Exact same multiset of (name, payload_blake3) in a different order -> ReaddirOrderLeak!
    let mut left_multiset = left_seq.clone();
    let mut right_multiset = right_seq.clone();
    left_multiset.sort();
    right_multiset.sort();
    if left_multiset == right_multiset {
        let mut right_positions: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
        for member in right_members {
            right_positions
                .entry((member.summary.name.as_str(), member.summary.payload_blake3.as_str()))
                .or_default()
                .push(member.summary.index);
        }
        let mut used_counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for member in left_members {
            let key = (member.summary.name.as_str(), member.summary.payload_blake3.as_str());
            let occurrence = used_counts.entry(key).or_insert(0);
            let right_idx = right_positions.get(&key).and_then(|indices| indices.get(*occurrence).copied());
            *occurrence = occurrence.saturating_add(1);
            if right_idx != Some(member.summary.index) {
                acc.ar_member_deltas.push(ArMemberDelta {
                    member_name: member.summary.name.clone(),
                    kind: ArDeltaKind::OrderOnly,
                    left_index: Some(member.summary.index),
                    right_index: right_idx,
                    left_mtime: Some(member.summary.mtime.clone()),
                    right_mtime: right_idx.map(|idx| right_members[idx].summary.mtime.clone()),
                    left_uid_gid: None,
                    right_uid_gid: None,
                    left_payload_blake3: Some(member.summary.payload_blake3.clone()),
                    right_payload_blake3: Some(member.summary.payload_blake3.clone()),
                });
            }
        }
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::ReaddirOrderLeak,
            summary: format!(
                "GNU ar archive contains the exact same {} (member, payload) entries in a different order",
                left_members.len()
            ),
            location: None,
            byte_offset: None,
        });
        return DivergenceCategory::ReaddirOrderLeak;
    }

    // Case 3: Member payloads or member name sets differ.
    let left_by_key = index_ar_members_by_name(left_members);
    let right_by_key = index_ar_members_by_name(right_members);
    let mut all_keys = BTreeSet::new();
    for key in left_by_key.keys().chain(right_by_key.keys()) {
        all_keys.insert(key.clone());
    }

    let mut has_structure_mismatch = false;
    let mut has_path_leak = false;
    let mut has_codegen_diff = false;
    let mut has_debug_info_diff = false;
    let mut all_payload_diffs_are_build_id = true;
    let mut all_payload_diffs_are_debug_or_build_id = true;
    let mut saw_payload_diff = false;

    for key in all_keys {
        match (left_by_key.get(&key), right_by_key.get(&key)) {
            (Some(&left_m), Some(&right_m)) => {
                if left_m.summary.payload_blake3 != right_m.summary.payload_blake3 {
                    saw_payload_diff = true;
                    acc.ar_member_deltas.push(ArMemberDelta {
                        member_name: left_m.summary.name.clone(),
                        kind: ArDeltaKind::PayloadChanged,
                        left_index: Some(left_m.summary.index),
                        right_index: Some(right_m.summary.index),
                        left_mtime: Some(left_m.summary.mtime.clone()),
                        right_mtime: Some(right_m.summary.mtime.clone()),
                        left_uid_gid: Some(format!("{}:{}", left_m.summary.uid, left_m.summary.gid)),
                        right_uid_gid: Some(format!("{}:{}", right_m.summary.uid, right_m.summary.gid)),
                        left_payload_blake3: Some(left_m.summary.payload_blake3.clone()),
                        right_payload_blake3: Some(right_m.summary.payload_blake3.clone()),
                    });

                    let member_category = classify_ar_member_payload_diff(
                        &left_m.summary.name,
                        left_m.payload,
                        right_m.payload,
                        options,
                        acc,
                    );
                    match member_category {
                        DivergenceCategory::PathLeak => {
                            has_path_leak = true;
                            all_payload_diffs_are_build_id = false;
                            all_payload_diffs_are_debug_or_build_id = false;
                        }
                        DivergenceCategory::BuildIdOrRandomnessLeak => {}
                        DivergenceCategory::DebugInfoDivergence => {
                            has_debug_info_diff = true;
                            all_payload_diffs_are_build_id = false;
                        }
                        _ => {
                            has_codegen_diff = true;
                            all_payload_diffs_are_build_id = false;
                            all_payload_diffs_are_debug_or_build_id = false;
                        }
                    }
                }
            }
            (Some(&left_m), None) => {
                has_structure_mismatch = true;
                all_payload_diffs_are_build_id = false;
                all_payload_diffs_are_debug_or_build_id = false;
                acc.ar_member_deltas.push(ArMemberDelta {
                    member_name: left_m.summary.name.clone(),
                    kind: ArDeltaKind::LeftOnly,
                    left_index: Some(left_m.summary.index),
                    right_index: None,
                    left_mtime: Some(left_m.summary.mtime.clone()),
                    right_mtime: None,
                    left_uid_gid: Some(format!("{}:{}", left_m.summary.uid, left_m.summary.gid)),
                    right_uid_gid: None,
                    left_payload_blake3: Some(left_m.summary.payload_blake3.clone()),
                    right_payload_blake3: None,
                });
                push_finding(&mut acc.findings, DivergenceFinding {
                    category: DivergenceCategory::SizeOrStructureMismatch,
                    summary: format!("GNU ar member '{}' exists only in left artifact", left_m.summary.name),
                    location: Some(left_m.summary.name.clone()),
                    byte_offset: None,
                });
            }
            (None, Some(&right_m)) => {
                has_structure_mismatch = true;
                all_payload_diffs_are_build_id = false;
                all_payload_diffs_are_debug_or_build_id = false;
                acc.ar_member_deltas.push(ArMemberDelta {
                    member_name: right_m.summary.name.clone(),
                    kind: ArDeltaKind::RightOnly,
                    left_index: None,
                    right_index: Some(right_m.summary.index),
                    left_mtime: None,
                    right_mtime: Some(right_m.summary.mtime.clone()),
                    left_uid_gid: None,
                    right_uid_gid: Some(format!("{}:{}", right_m.summary.uid, right_m.summary.gid)),
                    left_payload_blake3: None,
                    right_payload_blake3: Some(right_m.summary.payload_blake3.clone()),
                });
                push_finding(&mut acc.findings, DivergenceFinding {
                    category: DivergenceCategory::SizeOrStructureMismatch,
                    summary: format!("GNU ar member '{}' exists only in right artifact", right_m.summary.name),
                    location: Some(right_m.summary.name.clone()),
                    byte_offset: None,
                });
            }
            (None, None) => {}
        }
    }

    if has_path_leak {
        DivergenceCategory::PathLeak
    } else if saw_payload_diff && !has_structure_mismatch && all_payload_diffs_are_build_id {
        DivergenceCategory::BuildIdOrRandomnessLeak
    } else if saw_payload_diff
        && !has_structure_mismatch
        && has_debug_info_diff
        && all_payload_diffs_are_debug_or_build_id
    {
        DivergenceCategory::DebugInfoDivergence
    } else if has_codegen_diff {
        DivergenceCategory::CodegenNondeterminism
    } else {
        DivergenceCategory::SizeOrStructureMismatch
    }
}

fn classify_ar_member_payload_diff(
    member_name: &str,
    left_payload: &[u8],
    right_payload: &[u8],
    options: &ReproDiffOptions<'_>,
    acc: &mut DiffAccumulator,
) -> DivergenceCategory {
    if let (Some(left_elf), Some(right_elf)) =
        (parse_elf64_le_internal(left_payload), parse_elf64_le_internal(right_payload))
    {
        return classify_elf_divergence(
            left_payload,
            right_payload,
            &left_elf,
            &right_elf,
            options,
            Some(member_name),
            acc,
        );
    }

    if let Some(path_leak) = detect_path_leak_in_diff(left_payload, right_payload, options) {
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary: format!(
                "GNU ar member '{member_name}' embeds differing ambient/root path '{}'",
                path_leak.context_snippet
            ),
            location: Some(member_name.to_string()),
            byte_offset: Some(path_leak.byte_offset),
        });
        return DivergenceCategory::PathLeak;
    }

    if let Some((offset, width)) = is_isolated_fixed_width_id_diff(left_payload, right_payload) {
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::BuildIdOrRandomnessLeak,
            summary: format!(
                "GNU ar member '{member_name}' differs only in an isolated {width}-byte fixed-width region at offset {offset}"
            ),
            location: Some(member_name.to_string()),
            byte_offset: Some(offset),
        });
        return DivergenceCategory::BuildIdOrRandomnessLeak;
    }

    push_finding(&mut acc.findings, DivergenceFinding {
        category: DivergenceCategory::CodegenNondeterminism,
        summary: format!(
            "GNU ar member '{member_name}' payload differs ({} bytes vs {} bytes) without path, timestamp, or build-id explanation",
            left_payload.len(),
            right_payload.len()
        ),
        location: Some(member_name.to_string()),
        byte_offset: first_differing_offset(left_payload, right_payload),
    });
    DivergenceCategory::CodegenNondeterminism
}

fn index_ar_members_by_name<'a>(
    members: &'a [ParsedArMember<'a>],
) -> BTreeMap<(String, usize), &'a ParsedArMember<'a>> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut indexed = BTreeMap::new();
    for member in members {
        let count = counts.entry(member.summary.name.as_str()).or_insert(0);
        indexed.insert((member.summary.name.clone(), *count), member);
        *count = count.saturating_add(1);
    }
    indexed
}

#[derive(Default)]
struct ElfDiffFlags {
    path_leak_found: bool,
    note_section_changed: bool,
    dwarf_section_changed: bool,
    non_note_non_dwarf_section_changed: bool,
    structural_only_change: bool,
}

fn format_elf_section_label(member_prefix: Option<&str>, section_name: &str) -> String {
    match member_prefix {
        Some(prefix) => format!("{prefix}:{section_name}"),
        None => section_name.to_string(),
    }
}

fn is_elf_debug_str_section(name: &str) -> bool {
    matches!(name, ".debug_str" | ".debug_line_str")
}

fn is_elf_compressed_debug_str_section(name: &str, sh_flags: u64) -> bool {
    matches!(name, ".zdebug_str" | ".zdebug_line_str")
        || (is_elf_debug_str_section(name) && (sh_flags & SHF_COMPRESSED) != 0)
}

fn record_debug_str_leaks_in_diff(
    section_label: &str,
    left_data: &[u8],
    right_data: &[u8],
    options: &ReproDiffOptions<'_>,
    acc: &mut DiffAccumulator,
) -> Option<DwarfStringPathLeak> {
    let forbidden = collect_forbidden_literals(options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let left_leaks = scan_dwarf_string_section_path_leaks(section_label, left_data, &forbidden_refs);
    let right_leaks = scan_dwarf_string_section_path_leaks(section_label, right_data, &forbidden_refs);

    let left_paths: BTreeSet<&str> = left_leaks.iter().map(|leak| leak.leaked_path.as_str()).collect();
    let right_paths: BTreeSet<&str> = right_leaks.iter().map(|leak| leak.leaked_path.as_str()).collect();

    let mut differing = BTreeSet::new();
    for leak in &left_leaks {
        if !right_paths.contains(leak.leaked_path.as_str()) {
            differing.insert(leak.clone());
        }
    }
    for leak in &right_leaks {
        if !left_paths.contains(leak.leaked_path.as_str()) {
            differing.insert(leak.clone());
        }
    }

    let first = differing.iter().next().cloned();
    for leak in differing {
        if acc.debug_str_path_leaks.len() < MAX_ENTROPY_FINDINGS && !leak.leaked_path.is_empty() {
            acc.debug_str_path_leaks.insert(leak.leaked_path.clone());
        }
        if acc.dwarf_string_path_leaks.len() < MAX_DWARF_PATH_LEAKS {
            acc.dwarf_string_path_leaks.insert(leak);
        }
    }
    first
}

fn record_debug_str_leaks_in_single(
    section_label: &str,
    data: &[u8],
    options: &ReproDiffOptions<'_>,
    acc: &mut DiffAccumulator,
) -> Option<DwarfStringPathLeak> {
    let forbidden = collect_forbidden_literals(options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let leaks = scan_dwarf_string_section_path_leaks(section_label, data, &forbidden_refs);
    let first = leaks.first().cloned();
    for leak in leaks {
        if acc.debug_str_path_leaks.len() < MAX_ENTROPY_FINDINGS && !leak.leaked_path.is_empty() {
            acc.debug_str_path_leaks.insert(leak.leaked_path.clone());
        }
        if acc.dwarf_string_path_leaks.len() < MAX_DWARF_PATH_LEAKS {
            acc.dwarf_string_path_leaks.insert(leak);
        }
    }
    first
}

fn compare_shared_elf_section(
    left_sec: &ParsedElfSection<'_>,
    right_sec: &ParsedElfSection<'_>,
    options: &ReproDiffOptions<'_>,
    member_prefix: Option<&str>,
    flags: &mut ElfDiffFlags,
    acc: &mut DiffAccumulator,
) {
    let l = &left_sec.summary;
    let r = &right_sec.summary;
    if l.size_bytes == r.size_bytes && l.blake3 == r.blake3 {
        return;
    }
    let label = format_elf_section_label(member_prefix, &l.name);
    let kind = if l.size_bytes != r.size_bytes {
        ElfSectionDeltaKind::SizeChanged
    } else {
        ElfSectionDeltaKind::ContentChanged
    };
    acc.elf_section_deltas.push(ElfSectionDelta {
        section_name: label.clone(),
        kind,
        section_type: l.section_type,
        left_size: Some(l.size_bytes),
        right_size: Some(r.size_bytes),
        left_blake3: Some(l.blake3.clone()),
        right_blake3: Some(r.blake3.clone()),
    });

    let is_dwarf = is_elf_dwarf_section(&l.name);
    if is_dwarf && acc.dwarf_sections_diverged.len() < MAX_ELF_SECTIONS {
        acc.dwarf_sections_diverged.insert(label.clone());
    }
    let left_compressed_str = is_elf_compressed_debug_str_section(&l.name, left_sec.sh_flags);
    let right_compressed_str = is_elf_compressed_debug_str_section(&r.name, right_sec.sh_flags);
    let dwarf_string_leak = if is_elf_debug_str_section(&l.name) {
        match (left_compressed_str, right_compressed_str) {
            (false, false) => record_debug_str_leaks_in_diff(&label, left_sec.data, right_sec.data, options, acc),
            (false, true) => record_debug_str_leaks_in_single(&label, left_sec.data, options, acc),
            (true, false) => record_debug_str_leaks_in_single(&label, right_sec.data, options, acc),
            (true, true) => None,
        }
    } else {
        None
    };

    if let Some(dwarf_leak) = dwarf_string_leak {
        flags.path_leak_found = true;
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary: format!(
                "ELF DWARF section '{}' embeds differing unremapped path '{}' (matched '{}')",
                label, dwarf_leak.leaked_path, dwarf_leak.matched_prefix
            ),
            location: Some(label),
            byte_offset: Some(dwarf_leak.byte_offset),
        });
    } else if !(left_compressed_str || right_compressed_str)
        && let Some(path_leak) = detect_path_leak_in_diff(left_sec.data, right_sec.data, options)
    {
        flags.path_leak_found = true;
        let summary = if is_dwarf {
            format!("ELF DWARF section '{}' embeds differing ambient/root path '{}'", label, path_leak.context_snippet)
        } else {
            format!("ELF section '{}' embeds differing ambient/root path '{}'", label, path_leak.context_snippet)
        };
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary,
            location: Some(label),
            byte_offset: Some(path_leak.byte_offset),
        });
    } else if is_elf_note_section(&l.name, l.section_type) && is_elf_note_section(&r.name, r.section_type) {
        flags.note_section_changed = true;
        let left_id = parse_gnu_build_id_note(left_sec.data);
        let right_id = parse_gnu_build_id_note(right_sec.data);
        let summary = match (left_id, right_id) {
            (Some(lid), Some(rid)) => {
                format!("ELF note section '{}' GNU build-id differs (left {} vs right {})", label, lid, rid)
            }
            (Some(lid), None) => format!("ELF note section '{}' GNU build-id present only in left ({})", label, lid),
            (None, Some(rid)) => format!("ELF note section '{}' GNU build-id present only in right ({})", label, rid),
            (None, None) => format!("ELF note section '{}' differs while build-id/note metadata is isolated", label),
        };
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::BuildIdOrRandomnessLeak,
            summary,
            location: Some(label),
            byte_offset: first_differing_offset(left_sec.data, right_sec.data),
        });
    } else if is_dwarf {
        flags.dwarf_section_changed = true;
        let summary = if left_compressed_str || right_compressed_str {
            format!(
                "compressed ELF DWARF debug section '{}' differs ({} bytes vs {} bytes; uncompressed string scan skipped)",
                label, l.size_bytes, r.size_bytes
            )
        } else {
            format!("ELF DWARF debug section '{}' differs ({} bytes vs {} bytes)", label, l.size_bytes, r.size_bytes)
        };
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::DebugInfoDivergence,
            summary,
            location: Some(label),
            byte_offset: first_differing_offset(left_sec.data, right_sec.data),
        });
    } else {
        flags.non_note_non_dwarf_section_changed = true;
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::CodegenNondeterminism,
            summary: format!("ELF section '{}' differs ({} bytes vs {} bytes)", label, l.size_bytes, r.size_bytes),
            location: Some(label),
            byte_offset: first_differing_offset(left_sec.data, right_sec.data),
        });
    }
}

fn record_one_sided_elf_section(
    sec: &ParsedElfSection<'_>,
    is_left: bool,
    options: &ReproDiffOptions<'_>,
    member_prefix: Option<&str>,
    flags: &mut ElfDiffFlags,
    acc: &mut DiffAccumulator,
) {
    let s = &sec.summary;
    let label = format_elf_section_label(member_prefix, &s.name);
    let side = if is_left { "left" } else { "right" };
    let delta = if is_left {
        ElfSectionDelta {
            section_name: label.clone(),
            kind: ElfSectionDeltaKind::LeftOnly,
            section_type: s.section_type,
            left_size: Some(s.size_bytes),
            right_size: None,
            left_blake3: Some(s.blake3.clone()),
            right_blake3: None,
        }
    } else {
        ElfSectionDelta {
            section_name: label.clone(),
            kind: ElfSectionDeltaKind::RightOnly,
            section_type: s.section_type,
            left_size: None,
            right_size: Some(s.size_bytes),
            left_blake3: None,
            right_blake3: Some(s.blake3.clone()),
        }
    };
    acc.elf_section_deltas.push(delta);

    let is_dwarf = is_elf_dwarf_section(&s.name);
    if is_dwarf && acc.dwarf_sections_diverged.len() < MAX_ELF_SECTIONS {
        acc.dwarf_sections_diverged.insert(label.clone());
    }
    let is_compressed_str = is_elf_compressed_debug_str_section(&s.name, sec.sh_flags);
    let dwarf_string_leak = if is_elf_debug_str_section(&s.name) && !is_compressed_str {
        record_debug_str_leaks_in_single(&label, sec.data, options, acc)
    } else {
        None
    };

    if let Some(dwarf_leak) = dwarf_string_leak {
        flags.path_leak_found = true;
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary: format!(
                "{side}-only ELF DWARF section '{}' embeds unremapped path '{}' (matched '{}')",
                label, dwarf_leak.leaked_path, dwarf_leak.matched_prefix
            ),
            location: Some(label),
            byte_offset: Some(dwarf_leak.byte_offset),
        });
    } else if !is_compressed_str && let Some(leak) = detect_path_leak_in_single(sec.data, options) {
        flags.path_leak_found = true;
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary: format!("{side}-only ELF section '{}' embeds ambient/root path '{}'", label, leak.context_snippet),
            location: Some(label),
            byte_offset: Some(leak.byte_offset),
        });
    } else if is_dwarf {
        flags.dwarf_section_changed = true;
        let summary = if is_compressed_str {
            format!(
                "compressed ELF DWARF debug section '{}' exists only in {side} artifact (uncompressed string scan skipped)",
                label
            )
        } else {
            format!("ELF DWARF debug section '{}' exists only in {side} artifact", label)
        };
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::DebugInfoDivergence,
            summary,
            location: Some(label),
            byte_offset: None,
        });
    } else {
        flags.structural_only_change = true;
        push_finding(&mut acc.findings, DivergenceFinding {
            category: DivergenceCategory::SizeOrStructureMismatch,
            summary: format!("ELF section '{}' exists only in {side} artifact", label),
            location: Some(label),
            byte_offset: None,
        });
    }
}

fn classify_elf_divergence(
    left_raw: &[u8],
    right_raw: &[u8],
    left_sections: &[ParsedElfSection<'_>],
    right_sections: &[ParsedElfSection<'_>],
    options: &ReproDiffOptions<'_>,
    member_prefix: Option<&str>,
    acc: &mut DiffAccumulator,
) -> DivergenceCategory {
    let left_build_id = extract_build_id_from_elf_sections(left_sections);
    let right_build_id = extract_build_id_from_elf_sections(right_sections);
    let has_new_build_id = left_build_id.is_some() || right_build_id.is_some();
    let should_record_build_id = (acc.left_build_id_hex.is_none() && acc.right_build_id_hex.is_none())
        || (left_build_id != right_build_id && acc.left_build_id_hex == acc.right_build_id_hex);
    if has_new_build_id && should_record_build_id {
        acc.left_build_id_hex = left_build_id;
        acc.right_build_id_hex = right_build_id;
    }

    let left_map = index_elf_sections(left_sections);
    let right_map = index_elf_sections(right_sections);
    let mut all_keys = BTreeSet::new();
    for key in left_map.keys().chain(right_map.keys()) {
        all_keys.insert(key.clone());
    }

    let initial_deltas = acc.elf_section_deltas.len();
    let mut flags = ElfDiffFlags::default();

    for key in all_keys {
        match (left_map.get(&key), right_map.get(&key)) {
            (Some(&left_sec), Some(&right_sec)) => {
                compare_shared_elf_section(left_sec, right_sec, options, member_prefix, &mut flags, acc);
            }
            (Some(&left_sec), None) => {
                record_one_sided_elf_section(left_sec, true, options, member_prefix, &mut flags, acc);
            }
            (None, Some(&right_sec)) => {
                record_one_sided_elf_section(right_sec, false, options, member_prefix, &mut flags, acc);
            }
            (None, None) => {}
        }
    }

    if acc.elf_section_deltas.len() == initial_deltas {
        let loc = match member_prefix {
            Some(prefix) => format!("{prefix}:elf-header-or-padding"),
            None => "elf-header-or-padding".to_string(),
        };
        return classify_raw_divergence(left_raw, right_raw, options, Some(&loc), &mut acc.findings);
    }
    if flags.path_leak_found {
        DivergenceCategory::PathLeak
    } else if flags.dwarf_section_changed && !flags.non_note_non_dwarf_section_changed && !flags.structural_only_change
    {
        DivergenceCategory::DebugInfoDivergence
    } else if flags.note_section_changed
        && !flags.dwarf_section_changed
        && !flags.non_note_non_dwarf_section_changed
        && !flags.structural_only_change
    {
        DivergenceCategory::BuildIdOrRandomnessLeak
    } else if flags.non_note_non_dwarf_section_changed {
        DivergenceCategory::CodegenNondeterminism
    } else {
        DivergenceCategory::SizeOrStructureMismatch
    }
}

fn index_elf_sections<'a>(sections: &'a [ParsedElfSection<'a>]) -> BTreeMap<(String, usize), &'a ParsedElfSection<'a>> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut map = BTreeMap::new();
    for section in sections {
        if section.summary.index == 0 && section.summary.section_type == SHT_NULL {
            continue;
        }
        let count = counts.entry(section.summary.name.as_str()).or_insert(0);
        map.insert((section.summary.name.clone(), *count), section);
        *count = count.saturating_add(1);
    }
    map
}

fn is_elf_note_section(name: &str, section_type: u32) -> bool {
    section_type == SHT_NOTE || name == ".note.gnu.build-id" || name.starts_with(".note.")
}

fn classify_raw_divergence(
    left: &[u8],
    right: &[u8],
    options: &ReproDiffOptions<'_>,
    location: Option<&str>,
    findings: &mut Vec<DivergenceFinding>,
) -> DivergenceCategory {
    if let Some(leak) = detect_path_leak_in_diff(left, right, options) {
        push_finding(findings, DivergenceFinding {
            category: DivergenceCategory::PathLeak,
            summary: format!("differing bytes contain embedded ambient/root path '{}'", leak.context_snippet),
            location: location.map(str::to_string),
            byte_offset: Some(leak.byte_offset),
        });
        return DivergenceCategory::PathLeak;
    }

    if let Some((offset, width)) = is_isolated_fixed_width_id_diff(left, right) {
        push_finding(findings, DivergenceFinding {
            category: DivergenceCategory::BuildIdOrRandomnessLeak,
            summary: format!(
                "identical-length artifacts differ only in an isolated {width}-byte fixed-width build-id/UUID span at offset {offset}"
            ),
            location: location.map(str::to_string),
            byte_offset: Some(offset),
        });
        return DivergenceCategory::BuildIdOrRandomnessLeak;
    }

    let offset = first_differing_offset(left, right);
    push_finding(findings, DivergenceFinding {
        category: DivergenceCategory::SizeOrStructureMismatch,
        summary: format!("raw artifact payload differs (left {} bytes, right {} bytes)", left.len(), right.len()),
        location: location.map(str::to_string),
        byte_offset: offset,
    });
    DivergenceCategory::SizeOrStructureMismatch
}

fn detect_path_leak_in_diff(left: &[u8], right: &[u8], options: &ReproDiffOptions<'_>) -> Option<EntropyLeakFinding> {
    let forbidden = collect_forbidden_literals(options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let (left_leaks, _) = scan_with_patterns(left, DIFF_PATH_LEAK_PATTERNS, &forbidden_refs);
    let (right_leaks, _) = scan_with_patterns(right, DIFF_PATH_LEAK_PATTERNS, &forbidden_refs);

    let left_set: BTreeSet<&EntropyLeakFinding> = left_leaks.iter().collect();
    let right_set: BTreeSet<&EntropyLeakFinding> = right_leaks.iter().collect();

    if let Some(&finding) = left_set.difference(&right_set).next() {
        return Some(finding.clone());
    }
    if let Some(&finding) = right_set.difference(&left_set).next() {
        return Some(finding.clone());
    }
    None
}

fn detect_path_leak_in_single(bytes: &[u8], options: &ReproDiffOptions<'_>) -> Option<EntropyLeakFinding> {
    let forbidden = collect_forbidden_literals(options);
    let forbidden_refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
    let (leaks, _) = scan_with_patterns(bytes, DIFF_PATH_LEAK_PATTERNS, &forbidden_refs);
    leaks.into_iter().next()
}

fn is_isolated_fixed_width_id_diff(left: &[u8], right: &[u8]) -> Option<(usize, usize)> {
    if left.len() != right.len() || left.is_empty() {
        return None;
    }
    let first = first_differing_offset(left, right)?;
    let mut last = left.len().saturating_sub(1);
    while last > first && left[last] == right[last] {
        last = last.saturating_sub(1);
    }
    let span = last.checked_sub(first)?.checked_add(1)?;
    let is_fixed_id_width = matches!(span, 16 | 20 | 32 | 36);
    if is_fixed_id_width && left.len() >= span.saturating_mul(2) {
        Some((first, span))
    } else {
        None
    }
}

fn first_differing_offset(left: &[u8], right: &[u8]) -> Option<usize> {
    let shared = left.len().min(right.len());
    for idx in 0..shared {
        if left[idx] != right[idx] {
            return Some(idx);
        }
    }
    if left.len() != right.len() { Some(shared) } else { None }
}

fn push_finding(findings: &mut Vec<DivergenceFinding>, finding: DivergenceFinding) {
    if findings.len() < MAX_DIVERGENCE_FINDINGS {
        findings.push(finding);
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    struct TestArEntry<'a> {
        name: &'a str,
        mtime: u64,
        uid: u32,
        gid: u32,
        mode: u32,
        payload: &'a [u8],
    }

    fn build_synthetic_ar(entries: &[TestArEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(AR_MAGIC);
        for entry in entries {
            let formatted_name = if entry.name.starts_with('/') {
                entry.name.to_string()
            } else {
                format!("{}/", entry.name)
            };
            let header = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}`\n",
                formatted_name,
                entry.mtime,
                entry.uid,
                entry.gid,
                entry.mode,
                entry.payload.len()
            );
            assert_eq!(header.len(), AR_HEADER_BYTES);
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(entry.payload);
            if entry.payload.len() % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    struct TestElfSection<'a> {
        name: &'a str,
        sh_type: u32,
        data: &'a [u8],
    }

    fn build_synthetic_elf64_le(sections: &[TestElfSection<'_>]) -> Vec<u8> {
        // Build .shstrtab with leading NUL byte, each user section name, and ".shstrtab".
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            let offset = u32::try_from(shstrtab.len()).expect("shstrtab offset fits u32");
            name_offsets.push(offset);
            shstrtab.extend_from_slice(section.name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_offset = u32::try_from(shstrtab.len()).expect("shstrtab name offset fits u32");
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; ELF64_EHDR_MIN_BYTES];
        image[0..4].copy_from_slice(ELF_MAGIC);
        image[4] = ELF_CLASS_64;
        image[5] = ELF_DATA_LSB;
        image[6] = 1; // EV_CURRENT

        let mut data_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            let off = u64::try_from(image.len()).expect("section offset fits u64");
            data_offsets.push(off);
            if section.sh_type != SHT_NOBITS {
                image.extend_from_slice(section.data);
            }
        }
        let shstrtab_data_off = u64::try_from(image.len()).expect("shstrtab data offset fits u64");
        image.extend_from_slice(&shstrtab);

        // Align section header table to 8 bytes.
        while !image.len().is_multiple_of(8) {
            image.push(0);
        }
        let shoff = u64::try_from(image.len()).expect("shoff fits u64");
        // SHT_NULL + user sections + .shstrtab
        let shnum = u16::try_from(sections.len() + 2).expect("shnum fits u16");
        let shstrndx = u16::try_from(sections.len() + 1).expect("shstrndx fits u16");

        image[40..48].copy_from_slice(&shoff.to_le_bytes());
        image[58..60].copy_from_slice(&64u16.to_le_bytes());
        image[60..62].copy_from_slice(&shnum.to_le_bytes());
        image[62..64].copy_from_slice(&shstrndx.to_le_bytes());

        // Entry 0: SHT_NULL
        image.extend_from_slice(&[0u8; 64]);

        // User sections
        for (idx, section) in sections.iter().enumerate() {
            let mut shdr = [0u8; 64];
            shdr[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
            shdr[4..8].copy_from_slice(&section.sh_type.to_le_bytes());
            shdr[24..32].copy_from_slice(&data_offsets[idx].to_le_bytes());
            let sz = u64::try_from(section.data.len()).expect("section size fits u64");
            shdr[32..40].copy_from_slice(&sz.to_le_bytes());
            image.extend_from_slice(&shdr);
        }

        // Last entry: .shstrtab
        let mut strtab_shdr = [0u8; 64];
        strtab_shdr[0..4].copy_from_slice(&shstrtab_name_offset.to_le_bytes());
        strtab_shdr[4..8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        strtab_shdr[24..32].copy_from_slice(&shstrtab_data_off.to_le_bytes());
        let strtab_sz = u64::try_from(shstrtab.len()).expect("shstrtab size fits u64");
        strtab_shdr[32..40].copy_from_slice(&strtab_sz.to_le_bytes());
        image.extend_from_slice(&strtab_shdr);

        image
    }

    #[test]
    fn gnu_ar_identical_reports_identical() {
        let ar = build_synthetic_ar(&[
            TestArEntry {
                name: "lib.rmeta",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"rmeta-payload",
            },
            TestArEntry {
                name: "unit.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"obj-payload",
            },
        ]);
        let members = parse_gnu_ar_members(&ar).expect("valid ar");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].name, "lib.rmeta");
        assert_eq!(members[1].name, "unit.o");

        let report = classify_artifact_divergence(&ar, &ar, &ReproDiffOptions::default());
        assert!(report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::Identical);
        assert!(report.findings.is_empty());
        assert!(report.ar_member_deltas.is_empty());
    }

    #[test]
    fn gnu_ar_mtime_only_diff_classifies_as_timestamp_leak() {
        let left = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1_700_000_001,
            uid: 1000,
            gid: 1000,
            mode: 0o100644,
            payload: b"deterministic-object-bytes",
        }]);
        let right = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1_700_000_999,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"deterministic-object-bytes",
        }]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::TimestampLeak);
        assert_eq!(report.ar_member_deltas.len(), 1);
        assert_eq!(report.ar_member_deltas[0].kind, ArDeltaKind::HeaderMetadataOnly);
        assert_eq!(report.ar_member_deltas[0].left_mtime.as_deref(), Some("1700000001"));
        assert_eq!(report.ar_member_deltas[0].right_mtime.as_deref(), Some("1700000999"));
    }

    #[test]
    fn gnu_ar_swapped_member_order_classifies_as_readdir_order_leak() {
        let left = build_synthetic_ar(&[
            TestArEntry {
                name: "alpha.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"alpha-bytes",
            },
            TestArEntry {
                name: "beta.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"beta-bytes",
            },
        ]);
        let right = build_synthetic_ar(&[
            TestArEntry {
                name: "beta.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"beta-bytes",
            },
            TestArEntry {
                name: "alpha.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"alpha-bytes",
            },
        ]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::ReaddirOrderLeak);
        assert_eq!(report.ar_member_deltas.len(), 2);
        assert!(report.ar_member_deltas.iter().all(|delta| delta.kind == ArDeltaKind::OrderOnly));
    }

    #[test]
    fn gnu_ar_embedded_home_path_classifies_as_path_leak() {
        let left = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"prefix-/home/alice/src/lib.rs\0suffix",
        }]);
        let right = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"prefix-/home/bob/src/lib.rs\0suffix",
        }]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::PathLeak);
        assert!(!report.entropy_leaks.is_empty());
        assert!(report.entropy_leaks.iter().any(|leak| leak.category == EntropyLeakCategory::HomeDirectoryPath));
    }

    #[test]
    fn gnu_ar_payload_diff_without_path_or_build_id_classifies_as_codegen_nondeterminism() {
        let left = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"machine-code-sequence-aaaa-1111",
        }]);
        let right = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"machine-code-sequence-zzzz-9999",
        }]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::CodegenNondeterminism);
        assert_eq!(report.ar_member_deltas.len(), 1);
        assert_eq!(report.ar_member_deltas[0].kind, ArDeltaKind::PayloadChanged);
    }

    #[test]
    fn elf64_build_id_note_only_diff_classifies_as_build_id_or_randomness_leak() {
        let left = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1, // SHT_PROGBITS
                data: &[0x90, 0x90, 0xC3, 0x00],
            },
            TestElfSection {
                name: ".rodata",
                sh_type: 1,
                data: b"mantle-clean-rodata\0",
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0x11; 20],
            },
        ]);
        let right = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0x90, 0xC3, 0x00],
            },
            TestElfSection {
                name: ".rodata",
                sh_type: 1,
                data: b"mantle-clean-rodata\0",
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0x22; 20],
            },
        ]);

        let sections = parse_elf64_le_sections(&left).expect("valid elf64");
        assert!(sections.iter().any(|s| s.name == ".note.gnu.build-id"));

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
        assert_eq!(report.elf_section_deltas.len(), 1);
        assert_eq!(report.elf_section_deltas[0].section_name, ".note.gnu.build-id");
        assert_eq!(report.elf_section_deltas[0].kind, ElfSectionDeltaKind::ContentChanged);
    }

    #[test]
    fn elf64_text_diff_classifies_as_codegen_nondeterminism() {
        let left = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x48, 0x89, 0xE5, 0xC3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0xAA; 20],
            },
        ]);
        let right = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x55, 0x48, 0x89, 0xC3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0xAA; 20],
            },
        ]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::CodegenNondeterminism);
        assert_eq!(report.elf_section_deltas.len(), 1);
        assert_eq!(report.elf_section_deltas[0].section_name, ".text");
    }

    #[test]
    fn entropy_leak_scanner_reports_exact_offsets_and_custom_forbidden_literals() {
        let blob =
            b"ok\0/home/brittonr/repo\0mid\0/tmp/.tmpXYZ/out\0/var/tmp/scratch\0/Users/dev/src\0britton-desktop\0";
        let findings = scan_artifact_entropy_leaks(blob, &["britton-desktop"]);
        assert_eq!(findings.len(), 5);

        assert_eq!(findings[0].category, EntropyLeakCategory::HomeDirectoryPath);
        assert_eq!(findings[0].byte_offset, 3);
        assert_eq!(findings[0].context_snippet, "/home/brittonr/repo");

        assert_eq!(findings[1].category, EntropyLeakCategory::EphemeralTmpPath);
        assert_eq!(findings[1].byte_offset, 27);
        assert_eq!(findings[1].context_snippet, "/tmp/.tmpXYZ/out");

        assert_eq!(findings[2].category, EntropyLeakCategory::VarTmpPath);
        assert_eq!(findings[2].byte_offset, 44);
        assert_eq!(findings[2].context_snippet, "/var/tmp/scratch");

        assert_eq!(findings[3].category, EntropyLeakCategory::MacOsUserPath);
        assert_eq!(findings[3].byte_offset, 61);
        assert_eq!(findings[3].context_snippet, "/Users/dev/src");

        assert_eq!(findings[4].category, EntropyLeakCategory::ForbiddenCustomPrefix);
        assert_eq!(findings[4].byte_offset, 76);
        assert_eq!(findings[4].context_snippet, "britton-desktop");

        let clean_report = build_entropy_scan_report(b"clean-canonical-artifact-bytes", &["britton-desktop"]);
        assert!(clean_report.clean);
        assert!(clean_report.findings.is_empty());
        assert!(!clean_report.truncated);
    }

    #[test]
    fn raw_custom_build_root_diff_classifies_as_path_leak() {
        let left = b"hdr:/build-a/workspace/crate/src/lib.rs:end";
        let right = b"hdr:/build-b/workspace/crate/src/lib.rs:end";
        let options = ReproDiffOptions {
            left_root: Some("/build-a"),
            right_root: Some("/build-b"),
            extra_forbidden_literals: &[],
        };
        let report = classify_artifact_divergence(left, right, &options);
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::PathLeak);
        assert!(!report.entropy_leaks.is_empty());
    }

    #[test]
    fn raw_isolated_uuid_span_classifies_as_build_id_or_randomness_leak() {
        let mut left = vec![0x42u8; 128];
        let mut right = vec![0x42u8; 128];
        left[48..64].copy_from_slice(&[0x10; 16]);
        right[48..64].copy_from_slice(&[0x20; 16]);

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
    }

    #[test]
    fn gnu_ar_nested_elf_build_id_diff_and_extended_names_classify_cleanly() {
        let elf_left = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xC3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0x01; 20],
            },
        ]);
        let elf_right = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xC3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &[0x02; 20],
            },
        ]);

        let ext_table = b"very_long_crate_codegen_unit_0.rcgu.o/\n";
        let left = build_synthetic_ar(&[
            TestArEntry {
                name: "//",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0,
                payload: ext_table,
            },
            TestArEntry {
                name: "/0",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: &elf_left,
            },
        ]);
        let right = build_synthetic_ar(&[
            TestArEntry {
                name: "//",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0,
                payload: ext_table,
            },
            TestArEntry {
                name: "/0",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: &elf_right,
            },
        ]);

        let members = parse_gnu_ar_members(&left).expect("valid extended-name ar");
        assert_eq!(members[1].name, "very_long_crate_codegen_unit_0.rcgu.o");

        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
        assert_eq!(report.elf_section_deltas.len(), 1);
        assert_eq!(
            report.elf_section_deltas[0].section_name,
            "very_long_crate_codegen_unit_0.rcgu.o:.note.gnu.build-id"
        );
    }

    #[test]
    fn gnu_ar_missing_member_and_malformed_headers_are_handled_safely() {
        let left = build_synthetic_ar(&[
            TestArEntry {
                name: "a.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"aaa",
            },
            TestArEntry {
                name: "b.o",
                mtime: 1,
                uid: 0,
                gid: 0,
                mode: 0o100644,
                payload: b"bbb",
            },
        ]);
        let right = build_synthetic_ar(&[TestArEntry {
            name: "a.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"aaa",
        }]);
        let report = classify_artifact_divergence(&left, &right, &ReproDiffOptions::default());
        assert_eq!(report.primary_category, DivergenceCategory::SizeOrStructureMismatch);
        assert_eq!(report.ar_member_deltas.len(), 1);
        assert_eq!(report.ar_member_deltas[0].kind, ArDeltaKind::LeftOnly);

        // Truncated/malformed headers must never panic.
        assert!(parse_gnu_ar_members(b"!<arch>\ntruncated").is_none());
        assert!(parse_elf64_le_sections(b"\x7fELF\x02\x01truncated").is_none());
    }

    #[test]
    fn default_adversarial_perturbation_pair_perturbs_all_five_axes() {
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();

        assert_eq!(profile_a.name, "baseline-short-utc");
        assert_eq!(profile_a.relative_work_subdir, "a");
        assert_eq!(profile_a.relative_out_subdir, "a/out");
        assert_eq!(profile_a.tz, "UTC");
        assert_eq!(profile_a.lc_all, "C");
        assert_eq!(profile_a.lang, "C");
        assert_eq!(profile_a.source_date_epoch, "1");
        assert_eq!(profile_a.hostname, "mantle-build");

        assert_eq!(profile_b.name, "perturbed-nested-tokyo");
        assert_eq!(profile_b.relative_work_subdir, "b-perturbed-long-path/nested/deep");
        assert_eq!(profile_b.relative_out_subdir, "b-perturbed-long-path/nested/deep/out");
        assert_eq!(profile_b.tz, "Asia/Tokyo");
        assert_eq!(profile_b.lc_all, "en_US.UTF-8");
        assert_eq!(profile_b.lang, "en_US.UTF-8");
        assert_eq!(profile_b.source_date_epoch, "1900000000");
        assert_eq!(profile_b.hostname, "mantle-perturb");

        let axes = profile_a.perturbed_axes_against(&profile_b);
        assert_eq!(axes, PerturbationAxis::ALL.to_vec());
        assert!(profile_b.relative_work_subdir.len() > profile_a.relative_work_subdir.len());
    }

    #[test]
    fn evaluate_perturb_check_reproducible_clean_reports_bit_for_bit() {
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();
        let clean_ar = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"canonical-/build/work/src/lib.rs-object",
        }]);

        let report = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a: profile_a.clone(),
            profile_b: profile_b.clone(),
            artifact_a: &clean_ar,
            artifact_b: &clean_ar,
            root_a: Some("/tmp/scratch/a"),
            root_b: Some("/tmp/scratch/b-perturbed-long-path/nested/deep"),
            extra_forbidden_literals: &["/tmp/scratch"],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: true,
            canonicalize_archives_enabled: true,
            canonicalize_elf_enabled: true,
            allow_entropy_leaks: false,
            elapsed_a_ms: 42,
            elapsed_b_ms: 45,
        });

        assert_eq!(report.schema, PERTURB_CHECK_REPORT_SCHEMA);
        assert_eq!(report.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
        assert!(report.canonical_sandbox_enforced);
        assert!(report.canonical_remap_enabled);
        assert!(report.canonicalize_ar_enabled);
        assert!(report.canonicalize_archives_enabled);
        assert!(report.canonicalize_elf_enabled);
        assert_eq!(report.artifact_a_blake3, report.artifact_b_blake3);
        assert!(report.diff_report.identical);
        assert_eq!(report.diff_report.primary_category, DivergenceCategory::Identical);
        assert!(report.entropy_leaks_a.is_empty());
        assert!(report.entropy_leaks_b.is_empty());
        assert_eq!(report.elapsed_a_ms, 42);
        assert_eq!(report.elapsed_b_ms, 45);

        let encoded = serde_json::to_string(&report).expect("serialize perturb-check report");
        assert!(encoded.contains("\"reproducible-bit-for-bit\""));
        assert!(encoded.contains("\"mantle.rust-cache.perturb-check.v1\""));
        assert!(encoded.contains("\"canonicalize_ar_enabled\":true"));
        assert!(encoded.contains("\"canonicalize_archives_enabled\":true"));
        assert!(encoded.contains("\"canonicalize_elf_enabled\":true"));
        let decoded: PerturbCheckReport = serde_json::from_str(&encoded).expect("deserialize perturb-check report");
        assert_eq!(decoded, report);
    }

    #[test]
    fn evaluate_perturb_check_classifies_path_timestamp_and_codegen_divergences() {
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();

        // 1. PathLeak divergence.
        let path_a = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"dbg:/tmp/scratch/a/src/lib.rs\0",
        }]);
        let path_b = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"dbg:/tmp/scratch/b-perturbed-long-path/nested/deep/src/lib.rs\0",
        }]);
        let path_report = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a: profile_a.clone(),
            profile_b: profile_b.clone(),
            artifact_a: &path_a,
            artifact_b: &path_b,
            root_a: Some("/tmp/scratch/a"),
            root_b: Some("/tmp/scratch/b-perturbed-long-path/nested/deep"),
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: false,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: false,
            elapsed_a_ms: 10,
            elapsed_b_ms: 11,
        });
        assert_eq!(path_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
        assert_ne!(path_report.artifact_a_blake3, path_report.artifact_b_blake3);
        assert!(!path_report.diff_report.identical);
        assert_eq!(path_report.diff_report.primary_category, DivergenceCategory::PathLeak);
        assert!(!path_report.entropy_leaks_a.is_empty());
        assert!(!path_report.entropy_leaks_b.is_empty());

        // 2. TimestampLeak divergence.
        let ts_a = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"deterministic-payload",
        }]);
        let ts_b = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1_900_000_000,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"deterministic-payload",
        }]);
        let ts_report = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a: profile_a.clone(),
            profile_b: profile_b.clone(),
            artifact_a: &ts_a,
            artifact_b: &ts_b,
            root_a: None,
            root_b: None,
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: false,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: false,
            elapsed_a_ms: 12,
            elapsed_b_ms: 13,
        });
        assert_eq!(ts_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
        assert_eq!(ts_report.diff_report.primary_category, DivergenceCategory::TimestampLeak);

        // 3. CodegenNondeterminism divergence.
        let cg_a = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"codegen-variant-alpha-00001111",
        }]);
        let cg_b = build_synthetic_ar(&[TestArEntry {
            name: "unit.o",
            mtime: 1,
            uid: 0,
            gid: 0,
            mode: 0o100644,
            payload: b"codegen-variant-omega-99998888",
        }]);
        let cg_report = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a,
            profile_b,
            artifact_a: &cg_a,
            artifact_b: &cg_b,
            root_a: None,
            root_b: None,
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: false,
            elapsed_a_ms: 14,
            elapsed_b_ms: 15,
        });
        assert_eq!(cg_report.verdict, PerturbCheckVerdict::NonReproducibleDivergence);
        assert_eq!(cg_report.diff_report.primary_category, DivergenceCategory::CodegenNondeterminism);
    }

    #[test]
    fn evaluate_perturb_check_flags_identical_artifact_with_ambient_home_leak() {
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();
        let leaky_identical = b"ELF-mock-/home/alice/secret-checkout/src/lib.rs\0";

        let strict = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a: profile_a.clone(),
            profile_b: profile_b.clone(),
            artifact_a: leaky_identical,
            artifact_b: leaky_identical,
            root_a: Some("/tmp/scratch/a"),
            root_b: Some("/tmp/scratch/b-perturbed-long-path/nested/deep"),
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: false,
            elapsed_a_ms: 5,
            elapsed_b_ms: 6,
        });
        assert_eq!(strict.verdict, PerturbCheckVerdict::EntropyLeakDetected);
        assert!(strict.diff_report.identical);
        assert_eq!(strict.artifact_a_blake3, strict.artifact_b_blake3);
        assert_eq!(strict.entropy_leaks_a.len(), 1);
        assert_eq!(strict.entropy_leaks_a[0].category, EntropyLeakCategory::HomeDirectoryPath);
        assert_eq!(strict.entropy_leaks_b.len(), 1);

        // When --allow-entropy-leaks is explicitly enabled, identical leaky artifacts pass while still
        // reporting findings.
        let allowed = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a,
            profile_b,
            artifact_a: leaky_identical,
            artifact_b: leaky_identical,
            root_a: Some("/tmp/scratch/a"),
            root_b: Some("/tmp/scratch/b-perturbed-long-path/nested/deep"),
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: true,
            elapsed_a_ms: 5,
            elapsed_b_ms: 6,
        });
        assert_eq!(allowed.verdict, PerturbCheckVerdict::ReproducibleBitForBit);
        assert_eq!(allowed.entropy_leaks_a.len(), 1);
        assert_eq!(allowed.entropy_leaks_b.len(), 1);
    }

    fn build_elf_note(name: &[u8], note_type: u32, desc: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&u32::try_from(name.len()).expect("namesz fits u32").to_le_bytes());
        out.extend_from_slice(&u32::try_from(desc.len()).expect("descsz fits u32").to_le_bytes());
        out.extend_from_slice(&note_type.to_le_bytes());
        out.extend_from_slice(name);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out.extend_from_slice(desc);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out
    }

    #[test]
    fn elf64_gnu_build_id_nhdr_extraction_and_mismatch_reporting() {
        let desc_left: [u8; 20] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0,
            0xb0, 0xc0,
        ];
        let desc_right: [u8; 20] = [
            0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33,
            0x44, 0x55,
        ];
        let expected_left_hex = "0123456789abcdef102030405060708090a0b0c0";
        let expected_right_hex = "fedcba9876543210aabbccddeeff001122334455";

        // Include a preceding non-build-id note to verify 4-byte alignment traversal across multiple notes.
        let mut note_left = build_elf_note(b"ABI\0", 1, &[0x01, 0x02, 0x03]);
        note_left.extend_from_slice(&build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &desc_left));
        let note_right = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &desc_right);

        assert_eq!(parse_gnu_build_id_note(&note_left).as_deref(), Some(expected_left_hex));
        assert_eq!(parse_gnu_build_id_note(&note_right).as_deref(), Some(expected_right_hex));
        // Malformed / wrong-type / truncated notes fail safely to None.
        assert_eq!(parse_gnu_build_id_note(b"short"), None);
        assert_eq!(parse_gnu_build_id_note(&build_elf_note(b"GNU\0", 1, &desc_left)), None);
        assert_eq!(parse_gnu_build_id_note(&build_elf_note(b"FOO\0", NT_GNU_BUILD_ID, &desc_left)), None);

        let left_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0x90, 0xc3, 0x00],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &note_left,
            },
        ]);
        let right_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0x90, 0xc3, 0x00],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &note_right,
            },
        ]);

        assert_eq!(extract_elf64_le_build_id_hex(&left_elf).as_deref(), Some(expected_left_hex));
        assert_eq!(extract_elf64_le_build_id_hex(&right_elf).as_deref(), Some(expected_right_hex));

        // Identical ELFs still surface matching build-IDs.
        let same_report = classify_artifact_divergence(&left_elf, &left_elf, &ReproDiffOptions::default());
        assert!(same_report.identical);
        assert_eq!(same_report.left_build_id_hex.as_deref(), Some(expected_left_hex));
        assert_eq!(same_report.right_build_id_hex.as_deref(), Some(expected_left_hex));

        // Differing ELFs report exact build-ID hex strings and classify as BuildIdOrRandomnessLeak.
        let diff_report = classify_artifact_divergence(&left_elf, &right_elf, &ReproDiffOptions::default());
        assert!(!diff_report.identical);
        assert_eq!(diff_report.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
        assert_eq!(diff_report.left_build_id_hex.as_deref(), Some(expected_left_hex));
        assert_eq!(diff_report.right_build_id_hex.as_deref(), Some(expected_right_hex));
        assert!(diff_report.dwarf_sections_diverged.is_empty());
        assert!(
            diff_report
                .findings
                .iter()
                .any(|f| { f.summary.contains(expected_left_hex) && f.summary.contains(expected_right_hex) })
        );

        let encoded = serde_json::to_string(&diff_report).expect("serialize elf build-id diff");
        let decoded: ReproDiffReport = serde_json::from_str(&encoded).expect("deserialize elf build-id diff");
        assert_eq!(decoded, diff_report);
    }

    #[test]
    fn elf64_pure_dwarf_section_divergence_classifies_as_debug_info_divergence() {
        let note_left = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &[0xaa; 16]);
        let note_right = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &[0xbb; 16]);

        let left_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x48, 0x89, 0xe5, 0xc3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &note_left,
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"/build/work/src/lib.rs\0rustc-unit-alpha\0",
            },
            TestElfSection {
                name: ".debug_line",
                sh_type: 1,
                data: &[0x01, 0x02, 0x03, 0x04],
            },
        ]);
        let right_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x48, 0x89, 0xe5, 0xc3],
            },
            TestElfSection {
                name: ".note.gnu.build-id",
                sh_type: SHT_NOTE,
                data: &note_right,
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"/build/work/src/lib.rs\0rustc-unit-omega\0",
            },
            TestElfSection {
                name: ".debug_line",
                sh_type: 1,
                data: &[0x01, 0x02, 0x03, 0x09],
            },
        ]);

        let report = classify_artifact_divergence(&left_elf, &right_elf, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::DebugInfoDivergence);
        assert_eq!(report.primary_category.as_str(), "debug-info-divergence");
        assert_eq!(report.dwarf_sections_diverged, vec![".debug_line", ".debug_str"]);
        assert!(report.debug_str_path_leaks.is_empty());
        assert_eq!(report.left_build_id_hex.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert_eq!(report.right_build_id_hex.as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert!(report.findings.iter().any(|f| {
            f.category == DivergenceCategory::DebugInfoDivergence && f.location.as_deref() == Some(".debug_str")
        }));
    }

    #[test]
    fn elf64_debug_str_host_path_leak_surfaces_dwarf_section_and_leaked_paths() {
        let left_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"cu0\0/home/alice/project/src/lib.rs\0",
            },
        ]);
        let right_elf = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"cu0\0/home/bob/project/src/lib.rs\0",
            },
        ]);

        let report = classify_artifact_divergence(&left_elf, &right_elf, &ReproDiffOptions::default());
        assert!(!report.identical);
        assert_eq!(report.primary_category, DivergenceCategory::PathLeak);
        assert_eq!(report.dwarf_sections_diverged, vec![".debug_str"]);
        assert_eq!(report.debug_str_path_leaks, vec!["/home/alice/project/src/lib.rs", "/home/bob/project/src/lib.rs"]);
        assert!(
            report
                .findings
                .iter()
                .any(|f| { f.category == DivergenceCategory::PathLeak && f.location.as_deref() == Some(".debug_str") })
        );

        let encoded = serde_json::to_string(&report).expect("serialize dwarf path leak diff");
        assert!(encoded.contains("\"dwarf_sections_diverged\":[\".debug_str\"]"));
        assert!(encoded.contains("\"/home/alice/project/src/lib.rs\""));
        assert!(encoded.contains("\"/home/bob/project/src/lib.rs\""));
        assert!(encoded.contains("\"dwarf_string_path_leaks\""));
        assert_eq!(report.dwarf_string_path_leaks.len(), 2);
        assert!(report.dwarf_string_path_leaks.iter().all(|l| l.section_name == ".debug_str"));
        let decoded: ReproDiffReport = serde_json::from_str(&encoded).expect("deserialize dwarf path leak diff");
        assert_eq!(decoded, report);
    }

    #[test]
    fn dwarf_string_leak_analyzer_inspects_debug_str_and_dwarf5_debug_line_str_and_handles_corrupt_inputs() {
        // 1. Direct section scanner detects /home/, /Users/, /tmp/, /var/tmp/, non-canonical /build/, and
        //    caller-supplied custom roots while ignoring Mantle canonical /build/{work,out,in}.
        let section_blob = concat!(
            "cu0\0",
            "/build/work/src/lib.rs\0",
            "/build/out/app\0",
            "/build/in/0/dep.rs\0",
            "/build/nix-sandbox-42/src/main.rs\0",
            "/home/brittonr/repo/src/lib.rs\0",
            "/Users/dev/project/lib.rs\0",
            "/tmp/scratch-a/gen.rs\0",
            "/var/tmp/cache-b/out.rs\0",
            "/opt/custom-ci-root/crate/src/mod.rs\0",
            "trailing-unterminated-/home/unterminated/file.rs",
        );
        let leaks =
            scan_dwarf_string_section_path_leaks(".debug_line_str", section_blob.as_bytes(), &["/opt/custom-ci-root"]);
        assert_eq!(leaks.len(), 7);
        assert!(leaks.iter().all(|l| l.section_name == ".debug_line_str"));
        let paths: Vec<&str> = leaks.iter().map(|l| l.leaked_path.as_str()).collect();
        assert!(paths.contains(&"/build/nix-sandbox-42/src/main.rs"));
        assert!(paths.contains(&"/home/brittonr/repo/src/lib.rs"));
        assert!(paths.contains(&"/Users/dev/project/lib.rs"));
        assert!(paths.contains(&"/tmp/scratch-a/gen.rs"));
        assert!(paths.contains(&"/var/tmp/cache-b/out.rs"));
        assert!(paths.contains(&"/opt/custom-ci-root/crate/src/mod.rs"));
        assert!(paths.contains(&"trailing-unterminated-/home/unterminated/file.rs"));
        assert!(!paths.iter().any(|p| p.starts_with("/build/work/")));
        assert!(!paths.iter().any(|p| p.starts_with("/build/out/")));
        assert!(!paths.iter().any(|p| p.starts_with("/build/in/")));

        // 2. Binary garbage / control bytes / invalid UTF-8 / huge unterminated blob never panic.
        let mut hostile = vec![b'a'; 4_096];
        hostile[..6].copy_from_slice(b"/home/");
        let bounded = scan_dwarf_string_section_path_leaks(".debug_str", &hostile, &[]);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0].leaked_path.len(), MAX_DWARF_STRING_BYTES);

        let invalid_utf8_and_ctrl = b"\xff\xfe/home/bad\0\x01/home/ctrl\0ok\0";
        assert!(scan_dwarf_string_section_path_leaks(".debug_str", invalid_utf8_and_ctrl, &[]).is_empty());

        // 3. ELF64 analyzer inspects BOTH `.debug_str` and `.debug_line_str` and fails safely on corrupt
        //    `.shstrtab` / truncated headers.
        let elf_both = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"producer\0/home/alice/src/a.rs\0",
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/ok.rs\0/build/ci-job-9/src/b.rs\0",
            },
        ]);
        let found = analyze_elf64_le_dwarf_string_leaks(&elf_both, &[]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].section_name, ".debug_line_str");
        assert_eq!(found[0].matched_prefix, "/build/");
        assert_eq!(found[0].leaked_path, "/build/ci-job-9/src/b.rs");
        assert_eq!(found[1].section_name, ".debug_str");
        assert_eq!(found[1].matched_prefix, "/home/");
        assert_eq!(found[1].leaked_path, "/home/alice/src/a.rs");

        // Corrupt `.shstrtab` index (e_shstrndx out of range) fails safely to empty Vec.
        let mut corrupt_shstr = elf_both.clone();
        corrupt_shstr[62..64].copy_from_slice(&999u16.to_le_bytes());
        assert!(analyze_elf64_le_dwarf_string_leaks(&corrupt_shstr, &[]).is_empty());
        assert!(analyze_elf64_le_dwarf_string_leaks(b"not-an-elf", &[]).is_empty());
    }

    #[test]
    fn elf64_dwarf5_debug_line_str_diff_attributes_path_leak_and_pure_debug_divergence() {
        // 1. DWARF v5 `.debug_line_str` differing unremapped `/build/<non-mantle>/` path -> PathLeak with
        //    exact section attribution.
        let left_leak = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/remapped.rs\0/build/runner-alpha/crate/src/lib.rs\0",
            },
        ]);
        let right_leak = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/remapped.rs\0/build/runner-beta/crate/src/lib.rs\0",
            },
        ]);

        let leak_report = classify_artifact_divergence(&left_leak, &right_leak, &ReproDiffOptions::default());
        assert!(!leak_report.identical);
        assert_eq!(leak_report.primary_category, DivergenceCategory::PathLeak);
        assert_eq!(leak_report.dwarf_sections_diverged, vec![".debug_line_str"]);
        assert_eq!(leak_report.debug_str_path_leaks, vec![
            "/build/runner-alpha/crate/src/lib.rs",
            "/build/runner-beta/crate/src/lib.rs",
        ]);
        assert_eq!(leak_report.dwarf_string_path_leaks.len(), 2);
        assert!(leak_report.dwarf_string_path_leaks.iter().all(|l| l.section_name == ".debug_line_str"));
        assert!(leak_report.dwarf_string_path_leaks.iter().all(|l| l.matched_prefix == "/build/"));
        assert!(leak_report.findings.iter().any(|f| {
            f.category == DivergenceCategory::PathLeak
                && f.location.as_deref() == Some(".debug_line_str")
                && f.summary.contains(".debug_line_str")
        }));

        // 2. Pure `.debug_line_str` divergence without any unremapped paths -> DebugInfoDivergence.
        let left_pure = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/src/alpha.rs\0",
            },
        ]);
        let right_pure = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/src/omega.rs\0",
            },
        ]);
        let pure_report = classify_artifact_divergence(&left_pure, &right_pure, &ReproDiffOptions::default());
        assert_eq!(pure_report.primary_category, DivergenceCategory::DebugInfoDivergence);
        assert_eq!(pure_report.dwarf_sections_diverged, vec![".debug_line_str"]);
        assert!(pure_report.debug_str_path_leaks.is_empty());
        assert!(pure_report.dwarf_string_path_leaks.is_empty());

        // 3. Stripped-section ELF64 LE (`e_shoff == 0 && e_shnum == 0`) still extracts GNU build-ID via
        //    PT_NOTE in `extract_elf64_le_build_id_hex` and `classify_artifact_divergence`.
        let note_a = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &[0x12; 20]);
        let note_b = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &[0x34; 20]);
        let build_stripped = |note: &[u8]| -> Vec<u8> {
            let mut img = vec![0u8; 64 + 56];
            img[0..4].copy_from_slice(ELF_MAGIC);
            img[4] = ELF_CLASS_64;
            img[5] = ELF_DATA_LSB;
            img[6] = 1;
            img[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
            img[52..54].copy_from_slice(&64u16.to_le_bytes());
            img[54..56].copy_from_slice(&56u16.to_le_bytes());
            img[56..58].copy_from_slice(&1u16.to_le_bytes());
            // Phdr 0: PT_NOTE at offset 120
            img[64..68].copy_from_slice(&PT_NOTE.to_le_bytes());
            img[64 + 8..64 + 16].copy_from_slice(&120u64.to_le_bytes());
            img[64 + 32..64 + 40].copy_from_slice(&u64::try_from(note.len()).expect("len").to_le_bytes());
            img[64 + 48..64 + 56].copy_from_slice(&4u64.to_le_bytes());
            img.extend_from_slice(note);
            img
        };
        let stripped_a = build_stripped(&note_a);
        let stripped_b = build_stripped(&note_b);
        assert_eq!(
            extract_elf64_le_build_id_hex(&stripped_a).as_deref(),
            Some("1212121212121212121212121212121212121212")
        );
        let stripped_diff = classify_artifact_divergence(&stripped_a, &stripped_b, &ReproDiffOptions::default());
        assert_eq!(stripped_diff.primary_category, DivergenceCategory::BuildIdOrRandomnessLeak);
        assert_eq!(stripped_diff.left_build_id_hex.as_deref(), Some("1212121212121212121212121212121212121212"));
        assert_eq!(stripped_diff.right_build_id_hex.as_deref(), Some("3434343434343434343434343434343434343434"));
    }

    #[test]
    fn dwarf_string_custom_roots_normalize_trailing_slashes_reject_root_and_enforce_boundaries() {
        let canonical_and_near_miss = concat!(
            "/build/work/src/lib.rs\0",
            "/build/out/app\0",
            "/build/in/0/dep.rs\0",
            "/opt/ci-other/src/lib.rs\0",
            "/opt/citrix/src/lib.rs\0",
            "/prefix/opt/ci/src/lib.rs\0",
        );

        // 1. "/" and "///" MUST be ignored and never match canonical /build/{work,out,in} or any path.
        assert!(
            scan_dwarf_string_section_path_leaks(".debug_str", canonical_and_near_miss.as_bytes(), &["/", "///"])
                .is_empty()
        );

        // 2. "/opt/ci" MUST NOT false-match "/opt/ci-other/...", "/opt/citrix/...", or
        //    "/prefix/opt/ci/...".
        assert!(
            scan_dwarf_string_section_path_leaks(".debug_str", canonical_and_near_miss.as_bytes(), &["/opt/ci"])
                .is_empty()
        );

        // 3. Trailing-slash "/opt/ci-root/" matches exact DW_AT_comp_dir "/opt/ci-root", subpath
        //    "/opt/ci-root/src/lib.rs", and a later valid match after an earlier false-prefix match.
        let matching_blob = concat!(
            "/opt/ci-root\0",
            "/opt/ci-root/src/lib.rs\0",
            "/opt/ci-other:/opt/ci/src/lib.rs\0",
            "host=my-build-host\0",
        );
        let leaks = scan_dwarf_string_section_path_leaks(".debug_line_str", matching_blob.as_bytes(), &[
            "/opt/ci-root/",
            "/opt/ci",
            "/opt/ci/",
            "my-build-host",
        ]);
        assert_eq!(leaks.len(), 4);
        assert_eq!(leaks[0].leaked_path, "/opt/ci-root");
        assert_eq!(leaks[0].matched_prefix, "/opt/ci-root");
        assert_eq!(leaks[1].leaked_path, "/opt/ci-root/src/lib.rs");
        assert_eq!(leaks[1].matched_prefix, "/opt/ci-root");
        assert_eq!(leaks[2].leaked_path, "/opt/ci-other:/opt/ci/src/lib.rs");
        assert_eq!(leaks[2].matched_prefix, "/opt/ci");
        assert_eq!(leaks[3].leaked_path, "host=my-build-host");
        assert_eq!(leaks[3].matched_prefix, "my-build-host");

        // 4. Deduped "/opt/ci" + "/opt/ci/" produces exactly one leak per entry.
        let single_blob = b"/opt/ci/src/main.rs\0";
        let deduped = scan_dwarf_string_section_path_leaks(".debug_str", single_blob, &["/opt/ci", "/opt/ci/"]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].matched_prefix, "/opt/ci");
    }

    #[test]
    fn extract_elf64_le_build_id_phdr_fallback_fails_closed_on_non_stripped_overlapping_and_oob_notes() {
        let note = build_elf_note(b"GNU\0", NT_GNU_BUILD_ID, &[0xab; 20]);
        let build_valid_stripped = || -> Vec<u8> {
            let mut img = vec![0u8; 64 + 56];
            img[0..4].copy_from_slice(ELF_MAGIC);
            img[4] = ELF_CLASS_64;
            img[5] = ELF_DATA_LSB;
            img[6] = 1;
            img[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
            img[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
            img[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
            img[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
            img[64..68].copy_from_slice(&PT_NOTE.to_le_bytes());
            img[64 + 8..64 + 16].copy_from_slice(&120u64.to_le_bytes());
            img[64 + 32..64 + 40].copy_from_slice(&u64::try_from(note.len()).expect("len").to_le_bytes());
            img[64 + 48..64 + 56].copy_from_slice(&4u64.to_le_bytes());
            img.extend_from_slice(&note);
            img
        };
        let valid = build_valid_stripped();
        assert_eq!(extract_elf64_le_build_id_hex(&valid).as_deref(), Some("abababababababababababababababababababab"));

        // 1. Malformed non-stripped ELF (e_shoff != 0 with corrupt/OOB section table) MUST NOT fall back to
        //    PT_NOTE.
        let mut malformed_non_stripped = valid.clone();
        malformed_non_stripped[40..48].copy_from_slice(&999_999u64.to_le_bytes()); // corrupt e_shoff
        malformed_non_stripped[58..60].copy_from_slice(&64u16.to_le_bytes());
        malformed_non_stripped[60..62].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&malformed_non_stripped), None);

        // Non-zero e_shstrndx / bad e_shentsize / bad EI_VERSION / bad e_ehsize / bad e_phentsize -> None.
        let mut bad_shstrndx = valid.clone();
        bad_shstrndx[62..64].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&bad_shstrndx), None);

        let mut bad_version = valid.clone();
        bad_version[6] = 2;
        assert_eq!(extract_elf64_le_build_id_hex(&bad_version), None);

        let mut bad_ehsize = valid.clone();
        bad_ehsize[52..54].copy_from_slice(&52u16.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&bad_ehsize), None);

        let mut bad_phentsize = valid.clone();
        bad_phentsize[54..56].copy_from_slice(&64u16.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&bad_phentsize), None);

        // 2. PT_NOTE overlapping Ehdr (offset 32) or Phdr table (offset 80) MUST return None.
        let mut overlaps_ehdr = valid.clone();
        overlaps_ehdr[64 + 8..64 + 16].copy_from_slice(&32u64.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&overlaps_ehdr), None);

        let mut overlaps_phdr = valid.clone();
        overlaps_phdr[64 + 8..64 + 16].copy_from_slice(&80u64.to_le_bytes());
        assert_eq!(extract_elf64_le_build_id_hex(&overlaps_phdr), None);

        // 3. Out-of-bounds PT_NOTE MUST fail closed immediately (not skip to a subsequent valid PT_NOTE).
        let mut two_notes = vec![0u8; 64 + 2 * 56];
        two_notes[0..4].copy_from_slice(ELF_MAGIC);
        two_notes[4] = ELF_CLASS_64;
        two_notes[5] = ELF_DATA_LSB;
        two_notes[6] = 1;
        two_notes[32..40].copy_from_slice(&64u64.to_le_bytes());
        two_notes[52..54].copy_from_slice(&64u16.to_le_bytes());
        two_notes[54..56].copy_from_slice(&56u16.to_le_bytes());
        two_notes[56..58].copy_from_slice(&2u16.to_le_bytes());
        // Phdr 0: OOB PT_NOTE
        two_notes[64..68].copy_from_slice(&PT_NOTE.to_le_bytes());
        two_notes[64 + 8..64 + 16].copy_from_slice(&176u64.to_le_bytes());
        two_notes[64 + 32..64 + 40].copy_from_slice(&9999u64.to_le_bytes());
        two_notes[64 + 48..64 + 56].copy_from_slice(&4u64.to_le_bytes());
        // Phdr 1: valid PT_NOTE at offset 176
        two_notes[120..124].copy_from_slice(&PT_NOTE.to_le_bytes());
        two_notes[120 + 8..120 + 16].copy_from_slice(&176u64.to_le_bytes());
        two_notes[120 + 32..120 + 40].copy_from_slice(&u64::try_from(note.len()).expect("len").to_le_bytes());
        two_notes[120 + 48..120 + 56].copy_from_slice(&4u64.to_le_bytes());
        two_notes.extend_from_slice(&note);
        assert_eq!(extract_elf64_le_build_id_hex(&two_notes), None);
    }

    #[test]
    fn entropy_scan_report_and_artifact_dwarf_analyzer_cover_elf_and_ar_rlib_with_backward_compat() {
        // 1. Direct ELF64 LE with DWARF5 `.debug_line_str` non-canonical `/build/...` leak (missed by raw
        //    AMBIENT_ENTROPY_PATTERNS!) MUST be flagged by `build_entropy_scan_report`.
        let elf_line_str_leak = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/work/src/ok.rs\0/build/ci-runner-42/src/leak.rs\0",
            },
        ]);
        let scan_leak = build_entropy_scan_report(&elf_line_str_leak, &[]);
        assert!(!scan_leak.clean);
        assert!(scan_leak.findings.is_empty(), "raw ambient scan does not flag /build/; DWARF scan MUST catch it");
        assert_eq!(scan_leak.dwarf_string_path_leaks.len(), 1);
        assert_eq!(scan_leak.dwarf_string_path_leaks[0].section_name, ".debug_line_str");
        assert_eq!(scan_leak.dwarf_string_path_leaks[0].matched_prefix, "/build/");
        assert_eq!(scan_leak.dwarf_string_path_leaks[0].leaked_path, "/build/ci-runner-42/src/leak.rs");

        // 2. Clean ELF64 LE with only canonical `/build/{work,out,in}` passes and omits
        //    `dwarf_string_path_leaks` from JSON for 100% backward compatibility.
        let elf_clean = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0x90, 0xc3],
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"/build/work/src/lib.rs\0/build/out/app\0",
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/build/in/0/dep.rs\0",
            },
        ]);
        let scan_clean = build_entropy_scan_report(&elf_clean, &[]);
        assert!(scan_clean.clean);
        assert!(scan_clean.findings.is_empty());
        assert!(scan_clean.dwarf_string_path_leaks.is_empty());
        let encoded_clean = serde_json::to_string(&scan_clean).expect("serialize clean scan");
        assert!(!encoded_clean.contains("dwarf_string_path_leaks"));
        let decoded_clean: EntropyScanReport = serde_json::from_str(&encoded_clean).expect("deserialize legacy scan");
        assert_eq!(decoded_clean, scan_clean);

        // 3. GNU `ar` archive (`.rlib`) containing an ELF64 `.o` object with `.debug_str` +
        //    `.debug_line_str` leaks attributes them as `<member>:<section>`.
        let member_obj = build_synthetic_elf64_le(&[
            TestElfSection {
                name: ".text",
                sh_type: 1,
                data: &[0xc3],
            },
            TestElfSection {
                name: ".debug_str",
                sh_type: 1,
                data: b"/tmp/host-build/src/lib.rs\0",
            },
            TestElfSection {
                name: ".debug_line_str",
                sh_type: 1,
                data: b"/opt/custom-root/src/gen.rs\0",
            },
        ]);
        let rlib = build_synthetic_ar(&[
            TestArEntry {
                name: "lib.rmeta",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0o644,
                payload: b"not-an-elf-rmeta-payload",
            },
            TestArEntry {
                name: "demo.rcgu.o",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0o644,
                payload: &member_obj,
            },
        ]);
        let ar_leaks = analyze_artifact_dwarf_string_leaks(&rlib, &["/opt/custom-root"]);
        assert_eq!(ar_leaks.len(), 2);
        assert_eq!(ar_leaks[0].section_name, "demo.rcgu.o:.debug_line_str");
        assert_eq!(ar_leaks[0].matched_prefix, "/opt/custom-root");
        assert_eq!(ar_leaks[0].leaked_path, "/opt/custom-root/src/gen.rs");
        assert_eq!(ar_leaks[1].section_name, "demo.rcgu.o:.debug_str");
        assert_eq!(ar_leaks[1].matched_prefix, "/tmp/");
        assert_eq!(ar_leaks[1].leaked_path, "/tmp/host-build/src/lib.rs");

        // 4. `evaluate_perturb_check_results` flags identical ELF artifacts with DWARF `.debug_line_str`
        //    leaks as `EntropyLeakDetected` unless `allow_entropy_leaks` is true.
        let (profile_a, profile_b) = default_adversarial_perturbation_pair();
        let perturb_strict = evaluate_perturb_check_results(PerturbCheckEvalInput {
            profile_a: profile_a.clone(),
            profile_b: profile_b.clone(),
            artifact_a: &elf_line_str_leak,
            artifact_b: &elf_line_str_leak,
            root_a: None,
            root_b: None,
            extra_forbidden_literals: &[],
            canonical_sandbox_enforced: true,
            canonical_remap_enabled: true,
            canonicalize_ar_enabled: false,
            canonicalize_archives_enabled: false,
            canonicalize_elf_enabled: false,
            allow_entropy_leaks: false,
            elapsed_a_ms: 10,
            elapsed_b_ms: 10,
        });
        assert_eq!(perturb_strict.verdict, PerturbCheckVerdict::EntropyLeakDetected);
        assert_eq!(perturb_strict.diff_report.dwarf_string_path_leaks.len(), 1);

        // 5. A 4-byte UTF-8 character split at `MAX_DWARF_STRING_BYTES` (leaving 3 trailing bytes at
        //    509..512) MUST decode the 509-byte valid UTF-8 prefix cleanly instead of dropping the entry.
        let mut split_utf8 = Vec::with_capacity(MAX_DWARF_STRING_BYTES + 4);
        split_utf8.extend_from_slice(b"/home/");
        split_utf8.resize(MAX_DWARF_STRING_BYTES - 3, b'x');
        split_utf8.extend_from_slice("😀".as_bytes()); // 4-byte UTF-8: 3 bytes inside 512, 1 byte past
        split_utf8.push(0);
        let split_leaks = scan_dwarf_string_section_path_leaks(".debug_str", &split_utf8, &[]);
        assert_eq!(split_leaks.len(), 1, "split 4-byte UTF-8 at byte 512 MUST NOT drop leak");
        assert_eq!(split_leaks[0].matched_prefix, "/home/");
        assert_eq!(split_leaks[0].leaked_path.len(), MAX_DWARF_STRING_BYTES - 3);
    }

    struct TestElfSectionWithFlags<'a> {
        name: &'a str,
        sh_type: u32,
        sh_flags: u64,
        data: &'a [u8],
    }

    fn build_synthetic_elf64_le_with_flags(sections: &[TestElfSectionWithFlags<'_>]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            let offset = u32::try_from(shstrtab.len()).expect("shstrtab offset fits u32");
            name_offsets.push(offset);
            shstrtab.extend_from_slice(section.name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_offset = u32::try_from(shstrtab.len()).expect("shstrtab name offset fits u32");
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; ELF64_EHDR_MIN_BYTES];
        image[0..4].copy_from_slice(ELF_MAGIC);
        image[4] = ELF_CLASS_64;
        image[5] = ELF_DATA_LSB;
        image[6] = 1;

        let mut data_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            let off = u64::try_from(image.len()).expect("section offset fits u64");
            data_offsets.push(off);
            if section.sh_type != SHT_NOBITS {
                image.extend_from_slice(section.data);
            }
        }
        let shstrtab_data_off = u64::try_from(image.len()).expect("shstrtab data offset fits u64");
        image.extend_from_slice(&shstrtab);

        while !image.len().is_multiple_of(8) {
            image.push(0);
        }
        let shoff = u64::try_from(image.len()).expect("shoff fits u64");
        let shnum = u16::try_from(sections.len() + 2).expect("shnum fits u16");
        let shstrndx = u16::try_from(sections.len() + 1).expect("shstrndx fits u16");

        image[40..48].copy_from_slice(&shoff.to_le_bytes());
        image[58..60].copy_from_slice(&64u16.to_le_bytes());
        image[60..62].copy_from_slice(&shnum.to_le_bytes());
        image[62..64].copy_from_slice(&shstrndx.to_le_bytes());

        image.extend_from_slice(&[0u8; 64]); // SHT_NULL
        for (idx, section) in sections.iter().enumerate() {
            let mut shdr = [0u8; 64];
            shdr[0..4].copy_from_slice(&name_offsets[idx].to_le_bytes());
            shdr[4..8].copy_from_slice(&section.sh_type.to_le_bytes());
            shdr[8..16].copy_from_slice(&section.sh_flags.to_le_bytes());
            shdr[24..32].copy_from_slice(&data_offsets[idx].to_le_bytes());
            let sz = u64::try_from(section.data.len()).expect("section size fits u64");
            shdr[32..40].copy_from_slice(&sz.to_le_bytes());
            image.extend_from_slice(&shdr);
        }

        let mut strtab_shdr = [0u8; 64];
        strtab_shdr[0..4].copy_from_slice(&shstrtab_name_offset.to_le_bytes());
        strtab_shdr[4..8].copy_from_slice(&3u32.to_le_bytes());
        strtab_shdr[24..32].copy_from_slice(&shstrtab_data_off.to_le_bytes());
        let strtab_sz = u64::try_from(shstrtab.len()).expect("shstrtab size fits u64");
        strtab_shdr[32..40].copy_from_slice(&strtab_sz.to_le_bytes());
        image.extend_from_slice(&strtab_shdr);

        image
    }

    #[test]
    fn compressed_dwarf_sections_detected_across_shf_compressed_zdebug_and_ar_members() {
        // 1. Direct ELF64 LE with SHF_COMPRESSED on `.debug_str` and `.debug_line_str` (even if raw bytes
        //    happen to look like `/home/noise\0`, compressed sections MUST NOT be scanned as plain
        //    uncompressed DWARF string tables).
        let shf_compressed_elf = build_synthetic_elf64_le_with_flags(&[
            TestElfSectionWithFlags {
                name: ".text",
                sh_type: 1,
                sh_flags: 0x6,
                data: &[0x90, 0xc3],
            },
            TestElfSectionWithFlags {
                name: ".debug_str",
                sh_type: 1,
                sh_flags: SHF_COMPRESSED | 0x30, // SHF_MERGE | SHF_STRINGS | SHF_COMPRESSED
                data: b"\x01\x00\x00\x00\x00\x00\x00\x00\x78\x9c\x01\x02/build/noise\0",
            },
            TestElfSectionWithFlags {
                name: ".debug_line_str",
                sh_type: 1,
                sh_flags: SHF_COMPRESSED,
                data: b"\x01\x00\x00\x00\x00\x00\x00\x00\x78\x9c\xab\xcd",
            },
        ]);
        assert_eq!(detect_elf64_le_compressed_dwarf_sections(&shf_compressed_elf), vec![
            ".debug_line_str".to_string(),
            ".debug_str".to_string()
        ]);
        assert_eq!(detect_artifact_compressed_dwarf_sections(&shf_compressed_elf), vec![
            ".debug_line_str".to_string(),
            ".debug_str".to_string()
        ]);
        assert!(
            analyze_elf64_le_dwarf_string_leaks(&shf_compressed_elf, &[]).is_empty(),
            "compressed DWARF string sections MUST NOT be scanned as raw NUL-terminated UTF-8 strings"
        );

        let scan = build_entropy_scan_report(&shf_compressed_elf, &[]);
        assert!(scan.clean, "compressed_dwarf_sections is advisory visibility, not a false leak");
        assert!(scan.dwarf_string_path_leaks.is_empty());
        assert_eq!(scan.compressed_dwarf_sections, vec![".debug_line_str".to_string(), ".debug_str".to_string()]);

        // Identical diff still surfaces compressed_dwarf_sections.
        let identical_diff =
            classify_artifact_divergence(&shf_compressed_elf, &shf_compressed_elf, &ReproDiffOptions::default());
        assert!(identical_diff.identical);
        assert_eq!(identical_diff.compressed_dwarf_sections, vec![
            ".debug_line_str".to_string(),
            ".debug_str".to_string()
        ]);
        assert!(identical_diff.findings.is_empty());

        // Divergent diff with compressed DWARF emits structured DivergenceFinding +
        // compressed_dwarf_sections.
        let shf_compressed_elf_b = build_synthetic_elf64_le_with_flags(&[
            TestElfSectionWithFlags {
                name: ".text",
                sh_type: 1,
                sh_flags: 0x6,
                data: &[0x90, 0xc3],
            },
            TestElfSectionWithFlags {
                name: ".debug_str",
                sh_type: 1,
                sh_flags: SHF_COMPRESSED | 0x30,
                data: b"\x01\x00\x00\x00\x00\x00\x00\x00\x78\x9c\xff\xee\xdd",
            },
            TestElfSectionWithFlags {
                name: ".debug_line_str",
                sh_type: 1,
                sh_flags: SHF_COMPRESSED,
                data: b"\x01\x00\x00\x00\x00\x00\x00\x00\x78\x9c\xab\xcd",
            },
        ]);
        let div_diff =
            classify_artifact_divergence(&shf_compressed_elf, &shf_compressed_elf_b, &ReproDiffOptions::default());
        assert!(!div_diff.identical);
        assert_eq!(div_diff.primary_category, DivergenceCategory::DebugInfoDivergence);
        assert_eq!(div_diff.compressed_dwarf_sections, vec![".debug_line_str".to_string(), ".debug_str".to_string()]);
        assert!(
            div_diff.findings.iter().any(|f| {
                f.category == DivergenceCategory::DebugInfoDivergence
                    && f.summary.contains("compressed DWARF string section(s) present")
                    && f.summary.contains(".debug_str")
            }),
            "expected structured compressed DWARF finding: {:?}",
            div_diff.findings
        );

        // 2. Legacy GNU `.zdebug_str` and `.zdebug_line_str` (with sh_flags == 0) are detected too.
        let zdebug_elf = build_synthetic_elf64_le_with_flags(&[
            TestElfSectionWithFlags {
                name: ".text",
                sh_type: 1,
                sh_flags: 0x6,
                data: &[0xc3],
            },
            TestElfSectionWithFlags {
                name: ".zdebug_str",
                sh_type: 1,
                sh_flags: 0,
                data: b"ZLIB\x00\x00\x00\x00\x00\x00\x00\x10\x78\x9c",
            },
            TestElfSectionWithFlags {
                name: ".zdebug_line_str",
                sh_type: 1,
                sh_flags: 0,
                data: b"ZLIB\x00\x00\x00\x00\x00\x00\x00\x10\x78\x9c",
            },
        ]);
        assert_eq!(detect_artifact_compressed_dwarf_sections(&zdebug_elf), vec![
            ".zdebug_line_str".to_string(),
            ".zdebug_str".to_string()
        ]);

        // 3. GNU `ar` / `.rlib` members attribute compressed sections as `<member>:<section>`.
        let rlib = build_synthetic_ar(&[
            TestArEntry {
                name: "lib.rmeta",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0o644,
                payload: b"rmeta-bytes",
            },
            TestArEntry {
                name: "a.rcgu.o",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0o644,
                payload: &shf_compressed_elf,
            },
            TestArEntry {
                name: "b.rcgu.o",
                mtime: 0,
                uid: 0,
                gid: 0,
                mode: 0o644,
                payload: &zdebug_elf,
            },
        ]);
        assert_eq!(detect_artifact_compressed_dwarf_sections(&rlib), vec![
            "a.rcgu.o:.debug_line_str".to_string(),
            "a.rcgu.o:.debug_str".to_string(),
            "b.rcgu.o:.zdebug_line_str".to_string(),
            "b.rcgu.o:.zdebug_str".to_string(),
        ]);

        // 4. Uncompressed ELF `.debug_str` still scans cleanly and omits `compressed_dwarf_sections` in
        //    JSON.
        let uncompressed_elf = build_synthetic_elf64_le(&[TestElfSection {
            name: ".debug_str",
            sh_type: 1,
            data: b"/build/work/ok.rs\0",
        }]);
        let uncompressed_scan = build_entropy_scan_report(&uncompressed_elf, &[]);
        assert!(uncompressed_scan.compressed_dwarf_sections.is_empty());
        let scan_json = serde_json::to_string(&uncompressed_scan).expect("serialize scan");
        assert!(!scan_json.contains("compressed_dwarf_sections"));
        let scan_roundtrip: EntropyScanReport = serde_json::from_str(&scan_json).expect("deserialize legacy scan");
        assert_eq!(scan_roundtrip, uncompressed_scan);

        let uncompressed_diff =
            classify_artifact_divergence(&uncompressed_elf, &uncompressed_elf, &ReproDiffOptions::default());
        assert!(uncompressed_diff.compressed_dwarf_sections.is_empty());
        let diff_json = serde_json::to_string(&uncompressed_diff).expect("serialize diff");
        assert!(!diff_json.contains("compressed_dwarf_sections"));
        let diff_roundtrip: ReproDiffReport = serde_json::from_str(&diff_json).expect("deserialize legacy diff");
        assert_eq!(diff_roundtrip, uncompressed_diff);
    }
}
