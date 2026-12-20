#![forbid(unsafe_code)]

//! Pure `#![no_std]` Fleet TCB Double-Build Mantle Seal & Fat `.npkg` v3 CA-Store
//! Envelope Admission Gate.
//!
//! Provides exact functional-core parity with:
//! - `kernels/fleet/mantle_seal_verify.nssa` (double-build distinct builders, constant-time 32-byte
//!   BLAKE3 NAR digest equality, zero-Nix closure enforcement, UKI PCR & signature verification,
//!   and 512-byte StoreWorld ABI encoding)
//! - `onixos-decision-core::generation_seal` strict symlink target classification (allowing ONLY
//!   exact `/dev/null` or `/nix/store/<non-empty>`, rejecting NUL, control bytes `< 0x20` or
//!   `0x7F`, any `..` traversal, and all escape paths)
//! - Fat `.npkg` v3 (`NPKG\x03\x00\x00\x00`) CA-store envelope admission with constant-time BLAKE3
//!   verification, mandatory `FLAG_FAT_MULTI_ISA` + `FLAG_HAS_PROOF_TABLE`, `NPTB\x01\x00\x00\x00`
//!   proof-table validation, and fail-closed rejection of `.unpkg` and legacy v1/v2 containers.

use alloc::string::String;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Byte width of a BLAKE3-256 digest.
pub const SEAL_BLAKE3_LEN: usize = 32;

/// Exact byte length of the `kernels/fleet/mantle_seal_verify.nssa` request buffer.
pub const MANTLE_SEAL_REQ_BYTES: usize = 512;

/// Maximum permitted byte length of a generation-seal symlink target path.
pub const MANTLE_SEAL_MAX_SYMLINK_LEN: usize = 384;

/// `mantle_seal_verify.nssa` flag bit 0: reject any closure containing a `nix` binary.
pub const SEAL_FLAG_ZERO_NIX_REQUIRED: u64 = 1 << 0;

/// `mantle_seal_verify.nssa` flag bit 1: require two distinct builders with identical NAR BLAKE3.
pub const SEAL_FLAG_DOUBLE_BUILD_REQUIRED: u64 = 1 << 1;

/// Production fail-closed flag mask (`ZERO_NIX_REQUIRED | DOUBLE_BUILD_REQUIRED`).
pub const SEAL_FLAGS_PRODUCTION_DEFAULT: u64 = SEAL_FLAG_ZERO_NIX_REQUIRED | SEAL_FLAG_DOUBLE_BUILD_REQUIRED;

/// Exact allowed `/dev/null` mask symlink target.
pub const SYMLINK_DEV_NULL_MASK: &str = "/dev/null";

/// Required prefix for allowed `/nix/store/<non-empty>` symlink targets.
pub const SYMLINK_NIX_STORE_PREFIX: &str = "/nix/store/";

/// Legacy `.npkg` v1 8-byte wire magic (retired in production v3 gates).
pub const NPKG_MAGIC_V1: [u8; 8] = *b"NPKG\x01\x00\x00\x00";

/// Legacy `.npkg` v2 8-byte wire magic (retired in production v3 gates).
pub const NPKG_MAGIC_V2: [u8; 8] = *b"NPKG\x02\x00\x00\x00";

/// Canonical `.npkg` v3 8-byte wire magic.
pub const NPKG_MAGIC_V3: [u8; 8] = *b"NPKG\x03\x00\x00\x00";

/// Unverified `.unpkg` 8-byte wire magic (unconditionally forbidden in admission gates).
pub const UNPKG_MAGIC: [u8; 8] = *b"UNPK\x01\x00\x00\x00";

/// Canonical `NPTB` embedded proof-table 8-byte wire magic.
pub const NPKG_PROOF_TABLE_MAGIC: [u8; 8] = *b"NPTB\x01\x00\x00\x00";

/// `.npkg` v3 wire format version.
pub const NPKG_VERSION_V3: u32 = 3;

/// `.npkg` v3 fixed header size in bytes (512 B base header + 64 B v3 extension header).
pub const NPKG_V3_HEADER_BYTES: usize = 576;

/// Base header bytes covered by `header_blake3` (`[0..480)`).
pub const NPKG_HEADER_HASH_COVERED_BYTES: usize = 480;

/// Maximum permitted `.npkg` v3 container size in bytes (256 MiB).
pub const NPKG_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// `NPTB` proof-table header size in bytes (`magic[8] || count[4] || reserved[4]`).
pub const NPKG_PROOF_TABLE_HEADER_BYTES: u64 = 16;

/// Fixed per-entry directory record size in bytes within an `NPTB` proof table.
pub const NPKG_PROOF_ENTRY_BYTES: u32 = 256;

/// Required byte alignment for the `NPTB` proof-table section offset.
pub const NPKG_PROOF_ALIGN_8: u64 = 8;

/// Upper bound on proof-table directory entries in one `.npkg` v3 container.
pub const NPKG_MAX_V3_PROOF_ENTRIES: u32 = 4096;

/// Mandatory `.npkg` v3 `verification_depth` value (`SPEC_VERIFIED`).
pub const NPKG_V3_DEPTH_SPEC_VERIFIED: u32 = 3;

/// Domain separation label for `.npkg` v3 64-byte extension header BLAKE3 binding.
pub const NPKG_V3_EXT_HEADER_DIGEST_DOMAIN: &str = "noble-npkg-v3-ext-hdr/v1";

/// `.npkg` flag bit 0: container carries an executable text section.
pub const FLAG_HAS_EXEC_TEXT: u32 = 1 << 0;

/// `.npkg` flag bit 1: container carries a witness section.
pub const FLAG_HAS_WITNESS: u32 = 1 << 1;

/// `.npkg` flag bit 2: container carries an approval section.
pub const FLAG_HAS_APPROVAL: u32 = 1 << 2;

/// `.npkg` flag bit 3: ELF `ET_EXEC` payload.
pub const FLAG_ELF_EXEC: u32 = 1 << 3;

/// `.npkg` flag bit 4: ELF `ET_DYN` payload.
pub const FLAG_ELF_DYN: u32 = 1 << 4;

/// `.npkg` flag bit 5: fat multi-ISA container (`NFAT` slices).
pub const FLAG_FAT_MULTI_ISA: u32 = 1 << 5;

/// `.npkg` flag bit 6: container carries a mandatory `NPTB` proof table.
pub const FLAG_HAS_PROOF_TABLE: u32 = 1 << 6;

/// Bitmask of all defined `.npkg` v3 header flag bits (`bits 0..=6`).
pub const NPKG_V3_KNOWN_FLAGS_MASK: u32 = FLAG_HAS_EXEC_TEXT
    | FLAG_HAS_WITNESS
    | FLAG_HAS_APPROVAL
    | FLAG_ELF_EXEC
    | FLAG_ELF_DYN
    | FLAG_FAT_MULTI_ISA
    | FLAG_HAS_PROOF_TABLE;

const MANTLE_SEAL_HEADER_BYTES: usize = 128;
const ASCII_MIN_PRINTABLE: u8 = 0x20;
const ASCII_DEL: u8 = 0x7F;
const NPKG_BASE_HEADER_BYTES: usize = 512;

const _: () = assert!(MANTLE_SEAL_HEADER_BYTES + MANTLE_SEAL_MAX_SYMLINK_LEN == MANTLE_SEAL_REQ_BYTES);
const _: () = assert!(NPKG_V3_HEADER_BYTES == NPKG_BASE_HEADER_BYTES + 64);
const _: () = assert!(NPKG_V3_KNOWN_FLAGS_MASK == 0x7f);
const _: () = assert!(FLAG_FAT_MULTI_ISA == (1 << 5));
const _: () = assert!(FLAG_HAS_PROOF_TABLE == (1 << 6));

/// Classified symlink target category matching `kernels/fleet/mantle_seal_verify.nssa`
/// and `onixos-decision-core::generation_seal`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SymlinkClass {
    /// No symlink target was evaluated (`wire_code = 0`).
    None,
    /// Exact `/dev/null` mask symlink (`wire_code = 1`).
    DevNullMask,
    /// Valid `/nix/store/<non-empty>` symlink (`wire_code = 2`).
    NixStore,
}

impl SymlinkClass {
    /// Wire code written into `audit[16..24)` by `mantle_seal_verify.nssa`.
    #[must_use]
    pub const fn wire_code(self) -> u64 {
        match self {
            Self::None => 0,
            Self::DevNullMask => 1,
            Self::NixStore => 2,
        }
    }
}

/// Pure input request for the Fleet TCB Double-Build Mantle Seal admission gate.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoubleBuildSealRequest {
    /// Numeric identifier of independent builder A (must be non-zero).
    pub builder_a_id: u64,
    /// Numeric identifier of independent builder B (must be non-zero and `!= builder_a_id`).
    pub builder_b_id: u64,
    /// 32-byte BLAKE3 NAR digest produced by builder A.
    pub nar_blake3_a: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte BLAKE3 NAR digest produced by builder B.
    pub nar_blake3_b: [u8; SEAL_BLAKE3_LEN],
    /// Whether UKI PCR attestation was verified for the target boot image.
    pub uki_pcr_verified: bool,
    /// Whether the closure contains a `nix` binary (must be `false` under `ZERO_NIX_REQUIRED`).
    pub closure_has_nix_binary: bool,
    /// Whether detached builder attestation signatures were cryptographically verified.
    pub sig_verified: bool,
    /// Optional generation-seal symlink target path to classify fail-closed.
    pub symlink_target: Option<String>,
}

/// Verified admission verdict returned by [`evaluate_mantle_seal`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealVerdict {
    /// Always `true` when returned inside `Ok(SealVerdict)`.
    pub admitted: bool,
    /// Verified builder A identifier.
    pub builder_a_id: u64,
    /// Verified builder B identifier.
    pub builder_b_id: u64,
    /// Agreed constant-time-verified 32-byte NAR BLAKE3 digest.
    pub verified_nar_blake3: [u8; SEAL_BLAKE3_LEN],
    /// Classified symlink category (`None`, `DevNullMask`, or `NixStore`).
    pub symlink_class: SymlinkClass,
    /// Enforced policy flags (`SEAL_FLAGS_PRODUCTION_DEFAULT == 0x3`).
    pub flags_checked: u64,
}

/// Verified structural & cryptographic summary returned by [`verify_npkg_v3_ca_envelope`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpkgV3EnvelopeSummary {
    /// Constant-time-verified BLAKE3-256 digest of the entire `.npkg` v3 container.
    pub envelope_blake3: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `spec_id` bound in header `[16..48)`.
    pub spec_id: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `artifact_blake3` bound in header `[112..144)`.
    pub artifact_blake3: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `proof_table_blake3` bound in v3 extension header `[544..576)`.
    pub proof_table_blake3: [u8; SEAL_BLAKE3_LEN],
    /// Verified container version (always `3`).
    pub version: u32,
    /// Verified header flags (guaranteed to include `FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE`).
    pub flags: u32,
    /// Verified `verification_depth` (always `NPKG_V3_DEPTH_SPEC_VERIFIED == 3`).
    pub verification_depth: u32,
    /// Byte offset of the `NPTB` proof table section.
    pub proof_table_off: u64,
    /// Byte length of the `NPTB` proof table section.
    pub proof_table_len: u64,
    /// Verified non-zero `NPTB` proof entry count.
    pub proof_entry_count: u32,
    /// Exact container byte length matching header `total_file_len`.
    pub total_file_len: u64,
}

/// Fail-closed rejection reasons for Mantle double-build seal and `.npkg` v3 CA-envelope gates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealRejectReason {
    /// `builder_a_id == 0`, `builder_b_id == 0`, or `builder_a_id == builder_b_id` (`nssa -2`).
    SingleBuilder,
    /// `nar_blake3_a != nar_blake3_b` under constant-time comparison (`nssa -3`).
    DoubleBuildDigestMismatch,
    /// UKI PCR attestation was not verified (`nssa -4`).
    UkiPcrAttestationMissing,
    /// Closure contains a `nix` binary while `ZERO_NIX_REQUIRED` is enforced (`nssa -5`).
    ZeroNixViolation,
    /// Symlink target length exceeded `MANTLE_SEAL_MAX_SYMLINK_LEN` (`nssa -6`).
    BadSymlinkLength { len: usize },
    /// Builder attestation signatures were not verified (`nssa -7`).
    UnsignedArtifact,
    /// Symlink target contained NUL, an ASCII control byte `< 0x20`, or `0x7F` (`nssa -9`).
    ForbiddenPathByte { offset: usize, byte: u8 },
    /// Symlink target contained a `..` traversal sequence (`nssa -10`).
    PathTraversal { offset: usize },
    /// Symlink target was neither exact `/dev/null` nor `/nix/store/<non-empty>` (`nssa -11`).
    SymlinkEscape,
    /// Whole-container BLAKE3 digest did not match `expected_blake3` in constant time.
    EnvelopeDigestMismatch,
    /// Container begins with `.unpkg` magic (`UNPK\x01\x00\x00\x00`), which is unconditionally
    /// forbidden.
    UnpkgContainerForbidden,
    /// Legacy `.npkg` v1 or v2 container is retired and rejected fail-closed.
    LegacyNpkgVersionRetired { version: u32 },
    /// Container is shorter than required for a `.npkg` v3 header or referenced slice.
    EnvelopeTooShort { actual: usize, minimum: usize },
    /// Container exceeds `NPKG_MAX_FILE_BYTES`.
    EnvelopeTooLarge { actual: u64, maximum: u64 },
    /// Container magic is not `NPKG\x03\x00\x00\x00`.
    InvalidNpkgMagic,
    /// Container version field is not `3`.
    InvalidNpkgVersion { version: u32 },
    /// Header flags contain unknown bits outside `NPKG_V3_KNOWN_FLAGS_MASK`.
    UnknownNpkgFlags { flags: u32 },
    /// Header flags are missing mandatory `FLAG_FAT_MULTI_ISA`.
    MissingFatMultiIsaFlag { flags: u32 },
    /// Header flags are missing mandatory `FLAG_HAS_PROOF_TABLE`.
    MissingProofTableFlag { flags: u32 },
    /// Header `total_file_len` disagrees with actual buffer length.
    NpkgLengthMismatch { declared: u64, actual: u64 },
    /// Reserved-zero header or `NPTB` field carried a non-zero value.
    NonZeroReservedField,
    /// `verification_depth` is not `NPKG_V3_DEPTH_SPEC_VERIFIED` (`3`).
    UnverifiedNpkgDepth { depth: u32 },
    /// Proof-table section offset, alignment, length, entry size, or directory bounds are invalid.
    ProofTableBoundsInvalid,
    /// Proof-table section does not begin with `NPTB\x01\x00\x00\x00`.
    InvalidProofTableMagic,
    /// Proof-table entry count is zero or exceeds `NPKG_MAX_V3_PROOF_ENTRIES`.
    EmptyProofTable,
    /// Header `proof_table_count` disagrees with `NPTB` header `entry_count`.
    ProofTableCountMismatch { header_count: u32, nptb_count: u32 },
    /// `proof_table_blake3` in the v3 extension header does not match the proof-table section
    /// bytes.
    ProofTableDigestMismatch,
    /// Base `header_blake3` or v3 `ext_hdr_blake3` does not match the header bytes.
    HeaderDigestMismatch,
}

impl SealRejectReason {
    /// Canonical negative error code aligned with `mantle_seal_verify.nssa` and
    /// `admitter_npkg_v3.nssa`.
    #[must_use]
    pub const fn nssa_code(self) -> i64 {
        match self {
            Self::SingleBuilder => -2,
            Self::DoubleBuildDigestMismatch => -3,
            Self::UkiPcrAttestationMissing => -4,
            Self::ZeroNixViolation => -5,
            Self::BadSymlinkLength { .. } => -6,
            Self::UnsignedArtifact => -7,
            Self::ForbiddenPathByte { .. } => -9,
            Self::PathTraversal { .. } => -10,
            Self::SymlinkEscape => -11,
            Self::EnvelopeTooShort { .. } => -10,
            Self::EnvelopeTooLarge { .. } => -11,
            Self::InvalidNpkgMagic | Self::UnpkgContainerForbidden => -12,
            Self::LegacyNpkgVersionRetired { .. } | Self::InvalidNpkgVersion { .. } => -13,
            Self::UnknownNpkgFlags { .. } => -14,
            Self::NonZeroReservedField => -15,
            Self::MissingFatMultiIsaFlag { .. } | Self::MissingProofTableFlag { .. } => -16,
            Self::NpkgLengthMismatch { .. } => -17,
            Self::UnverifiedNpkgDepth { .. } => -45,
            Self::ProofTableBoundsInvalid
            | Self::InvalidProofTableMagic
            | Self::EmptyProofTable
            | Self::ProofTableCountMismatch { .. } => -46,
            Self::EnvelopeDigestMismatch | Self::ProofTableDigestMismatch | Self::HeaderDigestMismatch => -47,
        }
    }
}

impl fmt::Display for SealRejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SingleBuilder => write!(f, "double-build requires two distinct non-zero builder IDs"),
            Self::DoubleBuildDigestMismatch => write!(f, "double-build NAR BLAKE3 digests do not match"),
            Self::UkiPcrAttestationMissing => write!(f, "UKI PCR attestation is required"),
            Self::ZeroNixViolation => write!(f, "zero-Nix closure invariant violated: nix binary present"),
            Self::BadSymlinkLength { len } => {
                write!(f, "symlink target length {len} exceeds maximum {MANTLE_SEAL_MAX_SYMLINK_LEN}")
            }
            Self::UnsignedArtifact => write!(f, "builder attestation signature verification is required"),
            Self::ForbiddenPathByte { offset, byte } => {
                write!(f, "forbidden control/NUL byte 0x{byte:02x} in symlink target at offset {offset}")
            }
            Self::PathTraversal { offset } => {
                write!(f, "forbidden path traversal '..' in symlink target at offset {offset}")
            }
            Self::SymlinkEscape => {
                write!(f, "symlink target must be exact '/dev/null' or '/nix/store/<non-empty>'")
            }
            Self::EnvelopeDigestMismatch => write!(f, "CA-store .npkg v3 BLAKE3 digest mismatch"),
            Self::UnpkgContainerForbidden => {
                write!(f, "unverified .unpkg container is unconditionally forbidden")
            }
            Self::LegacyNpkgVersionRetired { version } => {
                write!(f, "legacy .npkg v{version} container is retired; fat .npkg v3 is required")
            }
            Self::EnvelopeTooShort { actual, minimum } => {
                write!(f, ".npkg v3 envelope too short: {actual} B < {minimum} B")
            }
            Self::EnvelopeTooLarge { actual, maximum } => {
                write!(f, ".npkg v3 envelope too large: {actual} B > {maximum} B")
            }
            Self::InvalidNpkgMagic => write!(f, "invalid .npkg v3 magic (expected NPKG\\x03\\x00\\x00\\x00)"),
            Self::InvalidNpkgVersion { version } => {
                write!(f, "invalid .npkg version {version} (expected {NPKG_VERSION_V3})")
            }
            Self::UnknownNpkgFlags { flags } => write!(f, "unknown .npkg v3 header flags 0x{flags:08x}"),
            Self::MissingFatMultiIsaFlag { flags } => {
                write!(f, ".npkg v3 header flags 0x{flags:08x} missing mandatory FLAG_FAT_MULTI_ISA")
            }
            Self::MissingProofTableFlag { flags } => {
                write!(f, ".npkg v3 header flags 0x{flags:08x} missing mandatory FLAG_HAS_PROOF_TABLE")
            }
            Self::NpkgLengthMismatch { declared, actual } => {
                write!(f, ".npkg v3 total_file_len mismatch: header {declared} B != actual {actual} B")
            }
            Self::NonZeroReservedField => write!(f, "non-zero reserved field in .npkg v3 or NPTB header"),
            Self::UnverifiedNpkgDepth { depth } => {
                write!(
                    f,
                    ".npkg v3 verification_depth {depth} != required SPEC_VERIFIED ({NPKG_V3_DEPTH_SPEC_VERIFIED})"
                )
            }
            Self::ProofTableBoundsInvalid => write!(f, ".npkg v3 NPTB proof-table section bounds are invalid"),
            Self::InvalidProofTableMagic => {
                write!(f, "invalid .npkg v3 proof-table magic (expected NPTB\\x01\\x00\\x00\\x00)")
            }
            Self::EmptyProofTable => write!(f, ".npkg v3 NPTB proof table must contain at least one entry"),
            Self::ProofTableCountMismatch {
                header_count,
                nptb_count,
            } => {
                write!(f, ".npkg v3 proof_table_count mismatch: header {header_count} != NPTB {nptb_count}")
            }
            Self::ProofTableDigestMismatch => write!(f, ".npkg v3 proof_table_blake3 integrity mismatch"),
            Self::HeaderDigestMismatch => write!(f, ".npkg v3 header_blake3 or ext_hdr_blake3 integrity mismatch"),
        }
    }
}

impl core::error::Error for SealRejectReason {}

/// Constant-time 32-byte XOR+OR equality check (never short-circuits).
#[must_use]
pub fn ct_eq_32(lhs: &[u8; SEAL_BLAKE3_LEN], rhs: &[u8; SEAL_BLAKE3_LEN]) -> bool {
    let mut diff = 0u8;
    for (a, b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Classify a generation-seal symlink target path under exact
/// `onixos-decision-core::generation_seal` + `mantle_seal_verify.nssa` rules:
///
/// - Rejects empty paths and paths longer than [`MANTLE_SEAL_MAX_SYMLINK_LEN`] (384 bytes)
/// - Rejects NUL (`0x00`), any ASCII control byte `< 0x20`, and `DEL` (`0x7F`)
/// - Rejects any `..` path traversal (`0x2E, 0x2E`) anywhere in the path
/// - Allows ONLY exact `/dev/null` ([`SymlinkClass::DevNullMask`]) or `/nix/store/<non-empty>`
///   ([`SymlinkClass::NixStore`])
/// - Fails closed on all other paths (`/dev/null2`, `/dev/null/x`, `/etc/passwd`, relative paths)
pub fn classify_generation_seal_symlink(path_bytes: &[u8]) -> Result<SymlinkClass, SealRejectReason> {
    if path_bytes.len() > MANTLE_SEAL_MAX_SYMLINK_LEN {
        return Err(SealRejectReason::BadSymlinkLength { len: path_bytes.len() });
    }
    if path_bytes.is_empty() {
        return Err(SealRejectReason::SymlinkEscape);
    }

    let mut prev = 0u8;
    for (offset, &byte) in path_bytes.iter().enumerate() {
        if byte < ASCII_MIN_PRINTABLE || byte == ASCII_DEL {
            return Err(SealRejectReason::ForbiddenPathByte { offset, byte });
        }
        if prev == b'.' && byte == b'.' {
            return Err(SealRejectReason::PathTraversal {
                offset: offset.saturating_sub(1),
            });
        }
        prev = byte;
    }

    if path_bytes == SYMLINK_DEV_NULL_MASK.as_bytes() {
        return Ok(SymlinkClass::DevNullMask);
    }

    let store_prefix = SYMLINK_NIX_STORE_PREFIX.as_bytes();
    if path_bytes.len() > store_prefix.len() && path_bytes.starts_with(store_prefix) {
        return Ok(SymlinkClass::NixStore);
    }

    Err(SealRejectReason::SymlinkEscape)
}

/// Evaluate a [`DoubleBuildSealRequest`] under fail-closed production Fleet TCB rules
/// (`DOUBLE_BUILD_REQUIRED | ZERO_NIX_REQUIRED`), matching `kernels/fleet/mantle_seal_verify.nssa`.
pub fn evaluate_mantle_seal(req: &DoubleBuildSealRequest) -> Result<SealVerdict, SealRejectReason> {
    if req.builder_a_id == 0 || req.builder_b_id == 0 || req.builder_a_id == req.builder_b_id {
        return Err(SealRejectReason::SingleBuilder);
    }

    if !ct_eq_32(&req.nar_blake3_a, &req.nar_blake3_b) {
        return Err(SealRejectReason::DoubleBuildDigestMismatch);
    }

    if !req.uki_pcr_verified {
        return Err(SealRejectReason::UkiPcrAttestationMissing);
    }

    if req.closure_has_nix_binary {
        return Err(SealRejectReason::ZeroNixViolation);
    }

    if let Some(target) = req.symlink_target.as_deref()
        && target.len() > MANTLE_SEAL_MAX_SYMLINK_LEN
    {
        return Err(SealRejectReason::BadSymlinkLength { len: target.len() });
    }

    if !req.sig_verified {
        return Err(SealRejectReason::UnsignedArtifact);
    }

    let symlink_class = match req.symlink_target.as_deref() {
        None => SymlinkClass::None,
        Some(target) => classify_generation_seal_symlink(target.as_bytes())?,
    };

    Ok(SealVerdict {
        admitted: true,
        builder_a_id: req.builder_a_id,
        builder_b_id: req.builder_b_id,
        verified_nar_blake3: req.nar_blake3_a,
        symlink_class,
        flags_checked: SEAL_FLAGS_PRODUCTION_DEFAULT,
    })
}

/// Encode a [`DoubleBuildSealRequest`] into the exact 512-byte little-endian request buffer
/// expected by `kernels/fleet/mantle_seal_verify.nssa`.
pub fn encode_mantle_seal_request_wire(
    req: &DoubleBuildSealRequest,
) -> Result<[u8; MANTLE_SEAL_REQ_BYTES], SealRejectReason> {
    let symlink_bytes = req.symlink_target.as_deref().map_or(&[][..], str::as_bytes);
    if symlink_bytes.len() > MANTLE_SEAL_MAX_SYMLINK_LEN {
        return Err(SealRejectReason::BadSymlinkLength {
            len: symlink_bytes.len(),
        });
    }

    let symlink_len_u64 = u64::try_from(symlink_bytes.len()).map_err(|_| SealRejectReason::BadSymlinkLength {
        len: symlink_bytes.len(),
    })?;

    let mut buf = [0u8; MANTLE_SEAL_REQ_BYTES];
    buf[0..8].copy_from_slice(&req.builder_a_id.to_le_bytes());
    buf[8..16].copy_from_slice(&req.builder_b_id.to_le_bytes());
    buf[16..48].copy_from_slice(&req.nar_blake3_a);
    buf[48..80].copy_from_slice(&req.nar_blake3_b);
    buf[80..88].copy_from_slice(&u64::from(req.uki_pcr_verified).to_le_bytes());
    buf[88..96].copy_from_slice(&u64::from(req.closure_has_nix_binary).to_le_bytes());
    buf[96..104].copy_from_slice(&symlink_len_u64.to_le_bytes());
    buf[104..112].copy_from_slice(&u64::from(req.sig_verified).to_le_bytes());
    // [112..128) reserved_zero stays all-zero.
    if let Some(dst) = buf.get_mut(MANTLE_SEAL_HEADER_BYTES..MANTLE_SEAL_HEADER_BYTES + symlink_bytes.len()) {
        dst.copy_from_slice(symlink_bytes);
    } else {
        return Err(SealRejectReason::BadSymlinkLength {
            len: symlink_bytes.len(),
        });
    }
    Ok(buf)
}

/// Compute the domain-separated BLAKE3-256 digest over the 64-byte `.npkg` v3 extension header
/// (`"noble-npkg-v3-ext-hdr/v1\0" || ext_hdr[0..64)`).
#[must_use]
pub fn compute_npkg_v3_ext_header_blake3(ext_hdr_64: &[u8; 64]) -> [u8; SEAL_BLAKE3_LEN] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(NPKG_V3_EXT_HEADER_DIGEST_DOMAIN.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(ext_hdr_64);
    *hasher.finalize().as_bytes()
}

/// Verify a fat `.npkg` v3 CA-store envelope fail-closed.
///
/// Enforces:
/// 1. Constant-time BLAKE3-256 match of `bytes` against `expected_blake3`.
/// 2. Explicit rejection of `.unpkg` (`UNPK\x01\x00\x00\x00`) and legacy `.npkg` v1/v2 containers.
/// 3. Exact `NPKG\x03\x00\x00\x00` magic, `version == 3`, `total_file_len == bytes.len()`, zero
///    reserved fields, `verification_depth == SPEC_VERIFIED (3)`, and valid flag mask with both
///    [`FLAG_FAT_MULTI_ISA`] and [`FLAG_HAS_PROOF_TABLE`] set.
/// 4. Valid `NPTB\x01\x00\x00\x00` proof-table header, `proof_entry_count > 0`, matching header and
///    `NPTB` entry counts, non-overflowing 8-byte-aligned proof-table bounds, and constant-time
///    verification of `proof_table_blake3`, `ext_hdr_blake3`, and `header_blake3`.
pub fn verify_npkg_v3_ca_envelope(
    bytes: &[u8],
    expected_blake3: &[u8; SEAL_BLAKE3_LEN],
) -> Result<NpkgV3EnvelopeSummary, SealRejectReason> {
    let actual_blake3 = *blake3::hash(bytes).as_bytes();
    if !ct_eq_32(&actual_blake3, expected_blake3) {
        return Err(SealRejectReason::EnvelopeDigestMismatch);
    }

    if let Some(magic_prefix) = bytes.get(0..8) {
        if magic_prefix == UNPKG_MAGIC {
            return Err(SealRejectReason::UnpkgContainerForbidden);
        }
        if magic_prefix == NPKG_MAGIC_V1 {
            return Err(SealRejectReason::LegacyNpkgVersionRetired { version: 1 });
        }
        if magic_prefix == NPKG_MAGIC_V2 {
            return Err(SealRejectReason::LegacyNpkgVersionRetired { version: 2 });
        }
    }

    if bytes.len() < NPKG_V3_HEADER_BYTES {
        return Err(SealRejectReason::EnvelopeTooShort {
            actual: bytes.len(),
            minimum: NPKG_V3_HEADER_BYTES,
        });
    }

    let file_len_u64 = u64::try_from(bytes.len()).map_err(|_| SealRejectReason::EnvelopeTooLarge {
        actual: u64::MAX,
        maximum: NPKG_MAX_FILE_BYTES,
    })?;
    if file_len_u64 > NPKG_MAX_FILE_BYTES {
        return Err(SealRejectReason::EnvelopeTooLarge {
            actual: file_len_u64,
            maximum: NPKG_MAX_FILE_BYTES,
        });
    }

    let magic = read_bytes::<8>(bytes, 0)?;
    if magic != NPKG_MAGIC_V3 {
        return Err(SealRejectReason::InvalidNpkgMagic);
    }

    let version = read_u32_le(bytes, 8)?;
    if version == 1 || version == 2 {
        return Err(SealRejectReason::LegacyNpkgVersionRetired { version });
    }
    if version != NPKG_VERSION_V3 {
        return Err(SealRejectReason::InvalidNpkgVersion { version });
    }

    let flags = read_u32_le(bytes, 12)?;
    if (flags & !NPKG_V3_KNOWN_FLAGS_MASK) != 0 {
        return Err(SealRejectReason::UnknownNpkgFlags { flags });
    }
    if (flags & FLAG_FAT_MULTI_ISA) == 0 {
        return Err(SealRejectReason::MissingFatMultiIsaFlag { flags });
    }
    if (flags & FLAG_HAS_PROOF_TABLE) == 0 {
        return Err(SealRejectReason::MissingProofTableFlag { flags });
    }

    let spec_id = read_bytes::<SEAL_BLAKE3_LEN>(bytes, 16)?;
    let artifact_blake3 = read_bytes::<SEAL_BLAKE3_LEN>(bytes, 112)?;
    let total_file_len = read_u64_le(bytes, 240)?;
    let reserved_zero = read_u64_le(bytes, 248)?;
    let ext_hdr_blake3_claimed = read_bytes::<SEAL_BLAKE3_LEN>(bytes, 448)?;
    let header_blake3_claimed = read_bytes::<SEAL_BLAKE3_LEN>(bytes, 480)?;

    let ext_hdr_64 = read_bytes::<64>(bytes, NPKG_BASE_HEADER_BYTES)?;
    let proof_table_off = read_u64_le(bytes, 512)?;
    let proof_table_len = read_u64_le(bytes, 520)?;
    let proof_table_count = read_u32_le(bytes, 528)?;
    let proof_table_entry_size = read_u32_le(bytes, 532)?;
    let verification_depth = read_u32_le(bytes, 536)?;
    let v3_reserved_zero = read_u32_le(bytes, 540)?;
    let proof_table_blake3 = read_bytes::<SEAL_BLAKE3_LEN>(bytes, 544)?;

    if reserved_zero != 0 || v3_reserved_zero != 0 {
        return Err(SealRejectReason::NonZeroReservedField);
    }

    if total_file_len != file_len_u64 {
        return Err(SealRejectReason::NpkgLengthMismatch {
            declared: total_file_len,
            actual: file_len_u64,
        });
    }

    if verification_depth != NPKG_V3_DEPTH_SPEC_VERIFIED {
        return Err(SealRejectReason::UnverifiedNpkgDepth {
            depth: verification_depth,
        });
    }

    let ext_hdr_blake3_actual = compute_npkg_v3_ext_header_blake3(&ext_hdr_64);
    if !ct_eq_32(&ext_hdr_blake3_actual, &ext_hdr_blake3_claimed) {
        return Err(SealRejectReason::HeaderDigestMismatch);
    }

    let header_prefix = bytes.get(0..NPKG_HEADER_HASH_COVERED_BYTES).ok_or(SealRejectReason::EnvelopeTooShort {
        actual: bytes.len(),
        minimum: NPKG_V3_HEADER_BYTES,
    })?;
    let header_blake3_actual = *blake3::hash(header_prefix).as_bytes();
    if !ct_eq_32(&header_blake3_actual, &header_blake3_claimed) {
        return Err(SealRejectReason::HeaderDigestMismatch);
    }

    let proof_entry_count = validate_proof_table_section(
        bytes,
        file_len_u64,
        proof_table_off,
        proof_table_len,
        proof_table_count,
        proof_table_entry_size,
        &proof_table_blake3,
    )?;

    Ok(NpkgV3EnvelopeSummary {
        envelope_blake3: actual_blake3,
        spec_id,
        artifact_blake3,
        proof_table_blake3,
        version,
        flags,
        verification_depth,
        proof_table_off,
        proof_table_len,
        proof_entry_count,
        total_file_len,
    })
}

fn validate_proof_table_section(
    bytes: &[u8],
    file_len_u64: u64,
    proof_table_off: u64,
    proof_table_len: u64,
    proof_table_count: u32,
    proof_table_entry_size: u32,
    proof_table_blake3: &[u8; SEAL_BLAKE3_LEN],
) -> Result<u32, SealRejectReason> {
    if proof_table_count == 0 || proof_table_count > NPKG_MAX_V3_PROOF_ENTRIES {
        return Err(SealRejectReason::EmptyProofTable);
    }
    if proof_table_entry_size != NPKG_PROOF_ENTRY_BYTES {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }
    let header_size_u64 = u64::try_from(NPKG_V3_HEADER_BYTES).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
    if proof_table_off < header_size_u64
        || !proof_table_off.is_multiple_of(NPKG_PROOF_ALIGN_8)
        || proof_table_len < NPKG_PROOF_TABLE_HEADER_BYTES
    {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }
    let proof_table_end =
        proof_table_off.checked_add(proof_table_len).ok_or(SealRejectReason::ProofTableBoundsInvalid)?;
    if proof_table_end > file_len_u64 {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }

    let pt_start = usize::try_from(proof_table_off).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
    let pt_end = usize::try_from(proof_table_end).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
    let proof_table_slice = bytes.get(pt_start..pt_end).ok_or(SealRejectReason::ProofTableBoundsInvalid)?;

    let nptb_magic = read_bytes::<8>(proof_table_slice, 0)?;
    if nptb_magic != NPKG_PROOF_TABLE_MAGIC {
        return Err(SealRejectReason::InvalidProofTableMagic);
    }

    let nptb_entry_count = read_u32_le(proof_table_slice, 8)?;
    let nptb_reserved = read_u32_le(proof_table_slice, 12)?;
    if nptb_reserved != 0 {
        return Err(SealRejectReason::NonZeroReservedField);
    }
    if nptb_entry_count == 0 || nptb_entry_count > NPKG_MAX_V3_PROOF_ENTRIES {
        return Err(SealRejectReason::EmptyProofTable);
    }
    if nptb_entry_count != proof_table_count {
        return Err(SealRejectReason::ProofTableCountMismatch {
            header_count: proof_table_count,
            nptb_count: nptb_entry_count,
        });
    }

    let dir_bytes = u64::from(nptb_entry_count)
        .checked_mul(u64::from(NPKG_PROOF_ENTRY_BYTES))
        .and_then(|n| n.checked_add(NPKG_PROOF_TABLE_HEADER_BYTES))
        .ok_or(SealRejectReason::ProofTableBoundsInvalid)?;
    if dir_bytes > proof_table_len {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }

    let proof_table_blake3_actual = *blake3::hash(proof_table_slice).as_bytes();
    if !ct_eq_32(&proof_table_blake3_actual, proof_table_blake3) {
        return Err(SealRejectReason::ProofTableDigestMismatch);
    }

    Ok(nptb_entry_count)
}

fn read_bytes<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], SealRejectReason> {
    let end = offset.checked_add(N).ok_or(SealRejectReason::EnvelopeTooShort {
        actual: bytes.len(),
        minimum: NPKG_V3_HEADER_BYTES,
    })?;
    let slice = bytes.get(offset..end).ok_or(SealRejectReason::EnvelopeTooShort {
        actual: bytes.len(),
        minimum: end,
    })?;
    slice.try_into().map_err(|_| SealRejectReason::EnvelopeTooShort {
        actual: bytes.len(),
        minimum: end,
    })
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, SealRejectReason> {
    Ok(u32::from_le_bytes(read_bytes::<4>(bytes, offset)?))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, SealRejectReason> {
    Ok(u64::from_le_bytes(read_bytes::<8>(bytes, offset)?))
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn valid_seal_request(symlink_target: Option<&str>) -> DoubleBuildSealRequest {
        let digest = *blake3::hash(b"mantle-double-build-nar-fixture-v1").as_bytes();
        DoubleBuildSealRequest {
            builder_a_id: 101,
            builder_b_id: 202,
            nar_blake3_a: digest,
            nar_blake3_b: digest,
            uki_pcr_verified: true,
            closure_has_nix_binary: false,
            sig_verified: true,
            symlink_target: symlink_target.map(ToString::to_string),
        }
    }

    fn seal_npkg_v3_header_hashes(buf: &mut [u8]) {
        let pt_off = usize::try_from(u64::from_le_bytes(buf[512..520].try_into().unwrap())).unwrap();
        let pt_len = usize::try_from(u64::from_le_bytes(buf[520..528].try_into().unwrap())).unwrap();
        if pt_off + pt_len <= buf.len() {
            let pt_b3 = *blake3::hash(&buf[pt_off..pt_off + pt_len]).as_bytes();
            buf[544..576].copy_from_slice(&pt_b3);
        }
        let ext_hdr: [u8; 64] = buf[512..576].try_into().unwrap();
        let ext_b3 = compute_npkg_v3_ext_header_blake3(&ext_hdr);
        buf[448..480].copy_from_slice(&ext_b3);
        let hdr_b3 = *blake3::hash(&buf[0..480]).as_bytes();
        buf[480..512].copy_from_slice(&hdr_b3);
    }

    fn build_valid_fat_npkg_v3(entry_count: u32) -> (Vec<u8>, [u8; 32]) {
        let pt_off = NPKG_V3_HEADER_BYTES;
        let pt_len = usize::try_from(NPKG_PROOF_TABLE_HEADER_BYTES).unwrap()
            + usize::try_from(entry_count).unwrap() * usize::try_from(NPKG_PROOF_ENTRY_BYTES).unwrap()
            + 96;
        let total_len = pt_off + pt_len;
        let mut buf = vec![0u8; total_len];

        buf[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        buf[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        buf[12..16].copy_from_slice(&flags.to_le_bytes());
        buf[16..48].copy_from_slice(&[0xA5u8; 32]);
        buf[112..144].copy_from_slice(&[0x5Au8; 32]);
        buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());

        // Extension header [512..576)
        buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        buf[520..528].copy_from_slice(&(pt_len as u64).to_le_bytes());
        buf[528..532].copy_from_slice(&entry_count.to_le_bytes());
        buf[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        buf[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());
        // [540..544) v3_reserved_zero = 0

        // NPTB proof-table header at pt_off
        buf[pt_off..pt_off + 8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        buf[pt_off + 8..pt_off + 12].copy_from_slice(&entry_count.to_le_bytes());
        // [pt_off + 12..pt_off + 16) reserved = 0

        seal_npkg_v3_header_hashes(&mut buf);
        let digest = *blake3::hash(&buf).as_bytes();
        (buf, digest)
    }

    #[test]
    fn mantle_seal_admits_valid_double_build_without_symlink() {
        let req = valid_seal_request(None);
        let verdict = evaluate_mantle_seal(&req).unwrap();
        assert!(verdict.admitted);
        assert_eq!(verdict.builder_a_id, 101);
        assert_eq!(verdict.builder_b_id, 202);
        assert_eq!(verdict.verified_nar_blake3, req.nar_blake3_a);
        assert_eq!(verdict.symlink_class, SymlinkClass::None);
        assert_eq!(verdict.symlink_class.wire_code(), 0);
        assert_eq!(verdict.flags_checked, SEAL_FLAGS_PRODUCTION_DEFAULT);
    }

    #[test]
    fn mantle_seal_admits_dev_null_mask_and_nix_store_symlinks() {
        let dev_null_req = valid_seal_request(Some("/dev/null"));
        let dev_null_verdict = evaluate_mantle_seal(&dev_null_req).unwrap();
        assert_eq!(dev_null_verdict.symlink_class, SymlinkClass::DevNullMask);
        assert_eq!(dev_null_verdict.symlink_class.wire_code(), 1);

        let store_req = valid_seal_request(Some("/nix/store/0123456789abcdef-mantle-tcb/bin/onix"));
        let store_verdict = evaluate_mantle_seal(&store_req).unwrap();
        assert_eq!(store_verdict.symlink_class, SymlinkClass::NixStore);
        assert_eq!(store_verdict.symlink_class.wire_code(), 2);

        // Exact 384-byte max boundary passes.
        let mut max_store_path = String::from("/nix/store/");
        for _ in 0..(MANTLE_SEAL_MAX_SYMLINK_LEN - SYMLINK_NIX_STORE_PREFIX.len()) {
            max_store_path.push('a');
        }
        assert_eq!(max_store_path.len(), MANTLE_SEAL_MAX_SYMLINK_LEN);
        let max_req = valid_seal_request(Some(&max_store_path));
        let max_verdict = evaluate_mantle_seal(&max_req).unwrap();
        assert_eq!(max_verdict.symlink_class, SymlinkClass::NixStore);
    }

    #[test]
    fn mantle_seal_rejects_single_builder_zero_or_identical_ids() {
        let mut zero_a = valid_seal_request(None);
        zero_a.builder_a_id = 0;
        assert_eq!(evaluate_mantle_seal(&zero_a), Err(SealRejectReason::SingleBuilder));
        assert_eq!(SealRejectReason::SingleBuilder.nssa_code(), -2);

        let mut zero_b = valid_seal_request(None);
        zero_b.builder_b_id = 0;
        assert_eq!(evaluate_mantle_seal(&zero_b), Err(SealRejectReason::SingleBuilder));

        let mut same_builder = valid_seal_request(None);
        same_builder.builder_b_id = same_builder.builder_a_id;
        assert_eq!(evaluate_mantle_seal(&same_builder), Err(SealRejectReason::SingleBuilder));
    }

    #[test]
    fn mantle_seal_rejects_one_bit_nar_blake3_flip_across_all_32_bytes() {
        let base = valid_seal_request(Some("/dev/null"));
        for byte_idx in 0..SEAL_BLAKE3_LEN {
            for bit_idx in 0..8u8 {
                let mut flipped_b = base.clone();
                flipped_b.nar_blake3_b[byte_idx] ^= 1u8 << bit_idx;
                assert_eq!(
                    evaluate_mantle_seal(&flipped_b),
                    Err(SealRejectReason::DoubleBuildDigestMismatch),
                    "expected mismatch on nar_blake3_b byte {byte_idx} bit {bit_idx}",
                );

                let mut flipped_a = base.clone();
                flipped_a.nar_blake3_a[byte_idx] ^= 1u8 << bit_idx;
                assert_eq!(
                    evaluate_mantle_seal(&flipped_a),
                    Err(SealRejectReason::DoubleBuildDigestMismatch),
                    "expected mismatch on nar_blake3_a byte {byte_idx} bit {bit_idx}",
                );
            }
        }
        assert_eq!(SealRejectReason::DoubleBuildDigestMismatch.nssa_code(), -3);
    }

    #[test]
    fn mantle_seal_rejects_zero_nix_violation_and_missing_attestations() {
        let mut has_nix = valid_seal_request(None);
        has_nix.closure_has_nix_binary = true;
        assert_eq!(evaluate_mantle_seal(&has_nix), Err(SealRejectReason::ZeroNixViolation));
        assert_eq!(SealRejectReason::ZeroNixViolation.nssa_code(), -5);

        let mut no_uki = valid_seal_request(None);
        no_uki.uki_pcr_verified = false;
        assert_eq!(evaluate_mantle_seal(&no_uki), Err(SealRejectReason::UkiPcrAttestationMissing));
        assert_eq!(SealRejectReason::UkiPcrAttestationMissing.nssa_code(), -4);

        let mut unsigned = valid_seal_request(None);
        unsigned.sig_verified = false;
        assert_eq!(evaluate_mantle_seal(&unsigned), Err(SealRejectReason::UnsignedArtifact));
        assert_eq!(SealRejectReason::UnsignedArtifact.nssa_code(), -7);
    }

    #[test]
    fn mantle_seal_rejects_symlink_escapes_and_traversals() {
        for escape in [
            "/dev/null2",
            "/dev/null/x",
            "/dev/null/",
            "/etc/passwd",
            "/nix/store/",
            "nix/store/abc",
            "./dev/null",
            "relative/path",
            "",
        ] {
            let req = valid_seal_request(Some(escape));
            assert_eq!(
                evaluate_mantle_seal(&req),
                Err(SealRejectReason::SymlinkEscape),
                "expected SymlinkEscape for {escape:?}",
            );
        }
        assert_eq!(SealRejectReason::SymlinkEscape.nssa_code(), -11);

        for (traversal, expected_offset) in [
            ("/nix/store/../etc/passwd", 11usize),
            ("/nix/store/pkg/..", 15usize),
            ("../dev/null", 0usize),
            ("/dev/..null", 5usize),
        ] {
            let req = valid_seal_request(Some(traversal));
            assert_eq!(
                evaluate_mantle_seal(&req),
                Err(SealRejectReason::PathTraversal {
                    offset: expected_offset,
                }),
                "expected PathTraversal for {traversal:?}",
            );
        }
        assert_eq!(SealRejectReason::PathTraversal { offset: 0 }.nssa_code(), -10);
    }

    #[test]
    fn mantle_seal_rejects_nul_control_bytes_del_and_oversized_symlink() {
        for forbidden in (0x00u8..0x20u8).chain(core::iter::once(0x7Fu8)) {
            let mut target = String::from("/nix/store/pkg");
            target.push(char::from(forbidden));
            target.push_str("tail");
            let req = valid_seal_request(Some(&target));
            assert_eq!(
                evaluate_mantle_seal(&req),
                Err(SealRejectReason::ForbiddenPathByte {
                    offset: 14,
                    byte: forbidden,
                }),
                "expected ForbiddenPathByte for 0x{forbidden:02x}",
            );
        }

        let mut oversized = String::from("/nix/store/");
        for _ in 0..(MANTLE_SEAL_MAX_SYMLINK_LEN - SYMLINK_NIX_STORE_PREFIX.len() + 1) {
            oversized.push('b');
        }
        let req = valid_seal_request(Some(&oversized));
        assert_eq!(
            evaluate_mantle_seal(&req),
            Err(SealRejectReason::BadSymlinkLength {
                len: MANTLE_SEAL_MAX_SYMLINK_LEN + 1,
            }),
        );
    }

    #[test]
    fn mantle_seal_wire_encoding_matches_nssa_abi_layout() {
        let req = valid_seal_request(Some("/dev/null"));
        let wire = encode_mantle_seal_request_wire(&req).unwrap();
        assert_eq!(wire.len(), MANTLE_SEAL_REQ_BYTES);
        assert_eq!(u64::from_le_bytes(wire[0..8].try_into().unwrap()), 101);
        assert_eq!(u64::from_le_bytes(wire[8..16].try_into().unwrap()), 202);
        assert_eq!(&wire[16..48], &req.nar_blake3_a);
        assert_eq!(&wire[48..80], &req.nar_blake3_b);
        assert_eq!(u64::from_le_bytes(wire[80..88].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(wire[88..96].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(wire[96..104].try_into().unwrap()), 9);
        assert_eq!(u64::from_le_bytes(wire[104..112].try_into().unwrap()), 1);
        assert_eq!(&wire[112..128], &[0u8; 16]);
        assert_eq!(&wire[128..137], b"/dev/null");
        assert!(wire[137..].iter().all(|&b| b == 0));
    }

    #[test]
    fn npkg_v3_ca_envelope_accepts_valid_fat_container_with_nptb() {
        let (buf, expected_blake3) = build_valid_fat_npkg_v3(2);
        let summary = verify_npkg_v3_ca_envelope(&buf, &expected_blake3).unwrap();
        assert_eq!(summary.envelope_blake3, expected_blake3);
        assert_eq!(summary.spec_id, [0xA5u8; 32]);
        assert_eq!(summary.artifact_blake3, [0x5Au8; 32]);
        assert_eq!(summary.version, NPKG_VERSION_V3);
        assert_ne!(summary.flags & FLAG_FAT_MULTI_ISA, 0);
        assert_ne!(summary.flags & FLAG_HAS_PROOF_TABLE, 0);
        assert_eq!(summary.verification_depth, NPKG_V3_DEPTH_SPEC_VERIFIED);
        assert_eq!(summary.proof_table_off, NPKG_V3_HEADER_BYTES as u64);
        assert_eq!(summary.proof_entry_count, 2);
        assert_eq!(summary.total_file_len, buf.len() as u64);
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_one_byte_tamper_across_container() {
        let (buf, expected_blake3) = build_valid_fat_npkg_v3(2);
        let probe_offsets = [0usize, 8, 12, 16, 112, 240, 480, 512, 536, 576, 584, buf.len() - 1];
        for offset in probe_offsets {
            let mut tampered = buf.clone();
            tampered[offset] ^= 0x01;
            assert_eq!(
                verify_npkg_v3_ca_envelope(&tampered, &expected_blake3),
                Err(SealRejectReason::EnvelopeDigestMismatch),
                "expected EnvelopeDigestMismatch when flipping byte at offset {offset}",
            );
        }
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_unpkg_containers() {
        for size in [64usize, NPKG_V3_HEADER_BYTES + 64] {
            let mut unpkg = vec![0u8; size];
            unpkg[0..8].copy_from_slice(&UNPKG_MAGIC);
            let digest = *blake3::hash(&unpkg).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&unpkg, &digest), Err(SealRejectReason::UnpkgContainerForbidden),);
        }
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_legacy_v1_and_v2_containers() {
        for (magic, ver, size) in [
            (NPKG_MAGIC_V1, 1u32, NPKG_BASE_HEADER_BYTES),
            (NPKG_MAGIC_V1, 1u32, NPKG_V3_HEADER_BYTES + 64),
            (NPKG_MAGIC_V2, 2u32, NPKG_BASE_HEADER_BYTES),
            (NPKG_MAGIC_V2, 2u32, NPKG_V3_HEADER_BYTES + 64),
        ] {
            let mut legacy = vec![0u8; size];
            legacy[0..8].copy_from_slice(&magic);
            legacy[8..12].copy_from_slice(&ver.to_le_bytes());
            let digest = *blake3::hash(&legacy).as_bytes();
            assert_eq!(
                verify_npkg_v3_ca_envelope(&legacy, &digest),
                Err(SealRejectReason::LegacyNpkgVersionRetired { version: ver }),
            );
        }
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_missing_required_flags_and_unknown_flags() {
        // Missing FLAG_FAT_MULTI_ISA
        let (mut no_fat, _) = build_valid_fat_npkg_v3(1);
        let flags_no_fat = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_HAS_PROOF_TABLE;
        no_fat[12..16].copy_from_slice(&flags_no_fat.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut no_fat);
        let no_fat_b3 = *blake3::hash(&no_fat).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&no_fat, &no_fat_b3),
            Err(SealRejectReason::MissingFatMultiIsaFlag { flags: flags_no_fat }),
        );

        // Missing FLAG_HAS_PROOF_TABLE
        let (mut no_pt_flag, _) = build_valid_fat_npkg_v3(1);
        let flags_no_pt = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_FAT_MULTI_ISA;
        no_pt_flag[12..16].copy_from_slice(&flags_no_pt.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut no_pt_flag);
        let no_pt_b3 = *blake3::hash(&no_pt_flag).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&no_pt_flag, &no_pt_b3),
            Err(SealRejectReason::MissingProofTableFlag { flags: flags_no_pt }),
        );

        // Unknown flag bit set
        let (mut unk_flags, _) = build_valid_fat_npkg_v3(1);
        let bad_flags = FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE | (1 << 15);
        unk_flags[12..16].copy_from_slice(&bad_flags.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut unk_flags);
        let unk_b3 = *blake3::hash(&unk_flags).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&unk_flags, &unk_b3),
            Err(SealRejectReason::UnknownNpkgFlags { flags: bad_flags }),
        );
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_missing_nptb_zero_entries_mismatch_and_bad_depth() {
        // Corrupted NPTB magic
        let (mut bad_nptb, _) = build_valid_fat_npkg_v3(1);
        bad_nptb[NPKG_V3_HEADER_BYTES..NPKG_V3_HEADER_BYTES + 4].copy_from_slice(b"XXXX");
        seal_npkg_v3_header_hashes(&mut bad_nptb);
        let bad_nptb_b3 = *blake3::hash(&bad_nptb).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&bad_nptb, &bad_nptb_b3), Err(SealRejectReason::InvalidProofTableMagic),);

        // Zero proof entries
        let (mut zero_entries, _) = build_valid_fat_npkg_v3(1);
        zero_entries[528..532].copy_from_slice(&0u32.to_le_bytes());
        zero_entries[NPKG_V3_HEADER_BYTES + 8..NPKG_V3_HEADER_BYTES + 12].copy_from_slice(&0u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut zero_entries);
        let zero_b3 = *blake3::hash(&zero_entries).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&zero_entries, &zero_b3), Err(SealRejectReason::EmptyProofTable),);

        // Header vs NPTB count mismatch
        let (mut count_mismatch, _) = build_valid_fat_npkg_v3(2);
        count_mismatch[NPKG_V3_HEADER_BYTES + 8..NPKG_V3_HEADER_BYTES + 12].copy_from_slice(&1u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut count_mismatch);
        let mm_b3 = *blake3::hash(&count_mismatch).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&count_mismatch, &mm_b3),
            Err(SealRejectReason::ProofTableCountMismatch {
                header_count: 2,
                nptb_count: 1,
            }),
        );

        // Unverified depth != SPEC_VERIFIED (3)
        let (mut bad_depth, _) = build_valid_fat_npkg_v3(1);
        bad_depth[536..540].copy_from_slice(&2u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut bad_depth);
        let depth_b3 = *blake3::hash(&bad_depth).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&bad_depth, &depth_b3),
            Err(SealRejectReason::UnverifiedNpkgDepth { depth: 2 }),
        );

        // Tampered internal proof_table_blake3 (even with valid outer envelope digest)
        let (mut bad_pt_digest, _) = build_valid_fat_npkg_v3(1);
        bad_pt_digest[544] ^= 0xFF;
        // Recompute ext_hdr + header digests so only proof_table_blake3 disagrees with proof_table bytes.
        let ext_hdr: [u8; 64] = bad_pt_digest[512..576].try_into().unwrap();
        let ext_b3 = compute_npkg_v3_ext_header_blake3(&ext_hdr);
        bad_pt_digest[448..480].copy_from_slice(&ext_b3);
        let hdr_b3 = *blake3::hash(&bad_pt_digest[0..480]).as_bytes();
        bad_pt_digest[480..512].copy_from_slice(&hdr_b3);
        let bad_pt_outer_b3 = *blake3::hash(&bad_pt_digest).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&bad_pt_digest, &bad_pt_outer_b3),
            Err(SealRejectReason::ProofTableDigestMismatch),
        );

        // Tampered header_blake3 (even with valid outer envelope digest)
        let (mut bad_hdr_digest, _) = build_valid_fat_npkg_v3(1);
        bad_hdr_digest[480] ^= 0xFF;
        let bad_hdr_outer_b3 = *blake3::hash(&bad_hdr_digest).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&bad_hdr_digest, &bad_hdr_outer_b3),
            Err(SealRejectReason::HeaderDigestMismatch),
        );
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_reserved_length_magic_version_and_bounds() {
        // Short buffer with unknown magic
        let short = vec![0x42u8; 32];
        let short_b3 = *blake3::hash(&short).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&short, &short_b3),
            Err(SealRejectReason::EnvelopeTooShort {
                actual: 32,
                minimum: NPKG_V3_HEADER_BYTES,
            }),
        );

        // Bogus magic >= 576 bytes
        let bogus = vec![0x42u8; NPKG_V3_HEADER_BYTES];
        let bogus_b3 = *blake3::hash(&bogus).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&bogus, &bogus_b3), Err(SealRejectReason::InvalidNpkgMagic),);

        // Wrong version field under v3 magic
        let (mut bad_ver, _) = build_valid_fat_npkg_v3(1);
        bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut bad_ver);
        let bad_ver_b3 = *blake3::hash(&bad_ver).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&bad_ver, &bad_ver_b3),
            Err(SealRejectReason::InvalidNpkgVersion { version: 99 }),
        );

        // Non-zero base reserved_zero
        let (mut res_base, _) = build_valid_fat_npkg_v3(1);
        res_base[248..256].copy_from_slice(&1u64.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut res_base);
        let res_base_b3 = *blake3::hash(&res_base).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&res_base, &res_base_b3), Err(SealRejectReason::NonZeroReservedField),);

        // Non-zero v3_reserved_zero
        let (mut res_v3, _) = build_valid_fat_npkg_v3(1);
        res_v3[540..544].copy_from_slice(&1u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut res_v3);
        let res_v3_b3 = *blake3::hash(&res_v3).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&res_v3, &res_v3_b3), Err(SealRejectReason::NonZeroReservedField),);

        // Non-zero NPTB reserved field
        let (mut res_nptb, _) = build_valid_fat_npkg_v3(1);
        res_nptb[NPKG_V3_HEADER_BYTES + 12..NPKG_V3_HEADER_BYTES + 16].copy_from_slice(&7u32.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut res_nptb);
        let res_nptb_b3 = *blake3::hash(&res_nptb).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&res_nptb, &res_nptb_b3), Err(SealRejectReason::NonZeroReservedField),);

        // total_file_len mismatch
        let (mut bad_len, _) = build_valid_fat_npkg_v3(1);
        let declared = (bad_len.len() as u64) + 16;
        bad_len[240..248].copy_from_slice(&declared.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut bad_len);
        let bad_len_b3 = *blake3::hash(&bad_len).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&bad_len, &bad_len_b3),
            Err(SealRejectReason::NpkgLengthMismatch {
                declared,
                actual: bad_len.len() as u64,
            }),
        );

        // Unaligned proof_table_off
        let (mut unaligned_pt, _) = build_valid_fat_npkg_v3(1);
        unaligned_pt[512..520].copy_from_slice(&((NPKG_V3_HEADER_BYTES + 4) as u64).to_le_bytes());
        unaligned_pt[520..528].copy_from_slice(&16u64.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut unaligned_pt);
        let unaligned_b3 = *blake3::hash(&unaligned_pt).as_bytes();
        assert_eq!(
            verify_npkg_v3_ca_envelope(&unaligned_pt, &unaligned_b3),
            Err(SealRejectReason::ProofTableBoundsInvalid),
        );

        // Proof table directory exceeds proof_table_len
        let (mut short_pt, _) = build_valid_fat_npkg_v3(1);
        short_pt[520..528].copy_from_slice(&32u64.to_le_bytes());
        seal_npkg_v3_header_hashes(&mut short_pt);
        let short_pt_b3 = *blake3::hash(&short_pt).as_bytes();
        assert_eq!(verify_npkg_v3_ca_envelope(&short_pt, &short_pt_b3), Err(SealRejectReason::ProofTableBoundsInvalid),);
    }

    #[test]
    fn seal_request_and_verdict_json_roundtrip() {
        let req = valid_seal_request(Some("/nix/store/abc-onix"));
        let req_json = serde_json::to_string(&req).unwrap();
        let parsed_req: DoubleBuildSealRequest = serde_json::from_str(&req_json).unwrap();
        assert_eq!(parsed_req, req);

        let verdict = evaluate_mantle_seal(&req).unwrap();
        let verdict_json = serde_json::to_string(&verdict).unwrap();
        let parsed_verdict: SealVerdict = serde_json::from_str(&verdict_json).unwrap();
        assert_eq!(parsed_verdict, verdict);
    }
}
