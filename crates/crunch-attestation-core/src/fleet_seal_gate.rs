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

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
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

/// Required prefix for allowed `/mantle/store/<non-empty>` symlink targets.
pub const SYMLINK_MANTLE_STORE_PREFIX: &str = "/mantle/store/";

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

/// Required page alignment in bytes for `.npkg` v3 `payload` and `exec_text` sections.
pub const NPKG_PAGE_SIZE: u64 = 4096;

/// Fixed byte length of one flat `.npkg` v3 symbol table record.
pub const NPKG_SYMTAB_ENTRY_BYTES: u32 = 128;

/// Maximum byte width of a NUL-padded symbol name in `symtab`.
pub const NPKG_SYM_NAME_MAX: usize = 64;

/// Maximum byte width of a NUL-padded ISA profile label in `symtab`.
pub const NPKG_SYM_ISA_MAX: usize = 48;

/// Upper bound on exported symbols in one `.npkg` v3 container.
pub const NPKG_MAX_SYMBOLS: u32 = 4096;

/// Upper bound on `.npkg` v3 metadata section byte length (16 MiB).
pub const NPKG_MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;

/// Canonical 8-byte `NFAT` multi-ISA directory magic (`NFAT\x01\x00\x00\x00`).
pub const NFAT_MAGIC: [u8; 8] = *b"NFAT\x01\x00\x00\x00";

/// Exact byte length of the `NFAT` directory header (`16` bytes).
pub const NFAT_HEADER_BYTES: usize = 16;

/// Exact byte length of one `NFAT` slice directory record (`64` bytes).
pub const NFAT_RECORD_BYTES: usize = 64;

/// Upper bound on `NFAT` ISA slices in one fat `.npkg` v3 container.
pub const NFAT_MAX_SLICES: u32 = 16;

/// Required byte alignment for `NFAT` slice payload offsets.
pub const NFAT_SLICE_ALIGN_8: u64 = 8;

/// Canonical 4-byte `NLD1` embedded Lean proof-delta wire magic.
pub const NLD1_MAGIC: [u8; 4] = *b"NLD1";

/// Supported `NLD1` embedded proof-delta wire version (`1`).
pub const NLD1_VERSION: u16 = 1;

/// Byte length of the BLAKE3-covered `NLD1` header prefix `[0..64)`.
pub const NLD1_HEADER_PREFIX_BYTES: usize = 64;

/// Fixed byte length of the `NLD1` embedded proof-delta header (`96` bytes).
pub const NLD1_HEADER_BYTES: usize = 96;

/// Upper bound on one embedded `NLD1` proof-delta wire blob (16 MiB).
pub const NLD1_MAX_WIRE_BYTES: u64 = 16 * 1024 * 1024;

/// Upper bound on `NLD1` base checkpoint declaration count.
pub const NLD1_MAX_BASE_DECLS: u32 = 500_000;

/// Upper bound on `NLD1` delta declaration count.
pub const NLD1_MAX_DECLS: u32 = 50_000;

/// Upper bound on `NLD1` interned string table entries.
pub const NLD1_MAX_STRINGS: u32 = 250_000;

/// Upper bound on `NLD1` interned name table entries.
pub const NLD1_MAX_NAMES: u32 = 250_000;

/// Upper bound on `NLD1` universe level table entries.
pub const NLD1_MAX_LEVELS: u32 = 250_000;

/// Upper bound on `NLD1` expression table entries.
pub const NLD1_MAX_EXPRS: u32 = 500_000;

/// Domain separation tag for `NLD1` embedded proof-delta `delta_payload_blake3`.
pub const NLD1_PAYLOAD_DIGEST_DOMAIN: &str = "noble-lean-delta-export/v1";

/// Domain separation tag for `noble-pack` Fleet Security TCB Layer-4 `impl_cert`.
pub const FLEET_TCB_IMPL_CERT_DOMAIN_V1: &str = "noble-fleet-tcb-impl-cert/v1";

/// Domain separation tag for `noble-store-core::fleet_ca_store` Layer-4 `impl_cert`.
pub const FLEET_CA_IMPL_CERT_DOMAIN_V1: &str = "noble-fleet-npkg-v3-impl-cert/v1";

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
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const EM_RISCV: u16 = 243;
const ELF64_EHDR_SIZE: u16 = 64;
const ELF64_PHENTSIZE: u16 = 56;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PT_GNU_STACK: u32 = 0x6474_e551;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const AARCH64_NOP_LE: [u8; 4] = [0x1f, 0x20, 0x03, 0xd5];
const RISCV64_NOP_LE: [u8; 4] = [0x13, 0x00, 0x00, 0x00];

const _: () = assert!(MANTLE_SEAL_HEADER_BYTES + MANTLE_SEAL_MAX_SYMLINK_LEN == MANTLE_SEAL_REQ_BYTES);
const _: () = assert!(NPKG_V3_HEADER_BYTES == NPKG_BASE_HEADER_BYTES + 64);
const _: () = assert!(NPKG_V3_KNOWN_FLAGS_MASK == 0x7f);
const _: () = assert!(FLAG_FAT_MULTI_ISA == (1 << 5));
const _: () = assert!(FLAG_HAS_PROOF_TABLE == (1 << 6));
const _: () = assert!(NPKG_SYMTAB_ENTRY_BYTES == 128);
const _: () = assert!(NLD1_HEADER_BYTES == NLD1_HEADER_PREFIX_BYTES + SEAL_BLAKE3_LEN);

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
    /// Valid `/mantle/store/<non-empty>` symlink (`wire_code = 3`).
    MantleStore,
}

impl SymlinkClass {
    /// Wire code written into `audit[16..24)` by `mantle_seal_verify.nssa`.
    #[must_use]
    pub const fn wire_code(self) -> u64 {
        match self {
            Self::None => 0,
            Self::DevNullMask => 1,
            Self::NixStore => 2,
            Self::MantleStore => 3,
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
///
/// NOTE: Structural verification binds header hashes, section digests, `symtab`, `exec_text`,
/// `NFAT` slices, `ELF64` W^X/`PF_X` parity, 256-byte `NPTB` entries, and `NLD1` wire envelopes.
/// It does NOT perform Lean 4.35 CIC kernel replay (`NoStdLeanKernel`) or SP 800-208 LMS/HSS
/// signature verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpkgV3EnvelopeSummary {
    /// Constant-time-verified BLAKE3-256 digest of the entire `.npkg` v3 container.
    pub envelope_blake3: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `spec_id` bound in header `[16..48)`.
    pub spec_id: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `contract_id` bound in header `[48..80)`.
    pub contract_id: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `abi_id` bound in header `[80..112)`.
    pub abi_id: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `artifact_blake3` bound in header `[112..144)` and verified against `payload`.
    pub artifact_blake3: [u8; SEAL_BLAKE3_LEN],
    /// 32-byte `exec_text_blake3` bound in header `[352..384)` and verified against `exec_text`.
    pub exec_text_blake3: [u8; SEAL_BLAKE3_LEN],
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
    /// Verified non-zero `NPTB` proof entry count (guaranteed equal to `symtab_count`).
    pub proof_entry_count: u32,
    /// Verified `symtab` exported symbol entry count.
    pub symtab_count: u32,
    /// Verified `NFAT` multi-ISA slice count.
    pub nfat_slice_count: u32,
    /// Whether the verified `NFAT` directory carries an `x86_64` ELF64 slice.
    pub has_x86_64_slice: bool,
    /// Whether the verified `NFAT` directory carries an `aarch64` ELF64 slice.
    pub has_aarch64_slice: bool,
    /// Exact container byte length matching header `total_file_len`.
    pub total_file_len: u64,
}

/// Inputs for computing the `noble-store-core::fleet_ca_store` Layer-4 `impl_cert` digest.
#[derive(Clone, Copy, Debug)]
pub struct FleetCaImplCertInputs<'a> {
    pub spec_id: &'a [u8; SEAL_BLAKE3_LEN],
    pub contract_id: &'a [u8; SEAL_BLAKE3_LEN],
    pub abi_id: &'a [u8; SEAL_BLAKE3_LEN],
    pub envelope_blake3: &'a [u8; SEAL_BLAKE3_LEN],
    pub exec_text_blake3: &'a [u8; SEAL_BLAKE3_LEN],
    pub proof_table_blake3: &'a [u8; SEAL_BLAKE3_LEN],
    pub lms_pubkey_blake3: &'a [u8; SEAL_BLAKE3_LEN],
    pub required_isas: &'a [String],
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
    /// Header section flags (`FLAG_ELF_EXEC`, `FLAG_ELF_DYN`, `FLAG_HAS_*`) are invalid or
    /// disagree with section lengths.
    SectionFlagMismatch,
    /// Section offsets, lengths, alignment, or disjointness bounds are invalid.
    SectionBoundsInvalid,
    /// Inter-section or trailing padding gap carried a non-zero byte.
    SectionPaddingTamper,
    /// Section BLAKE3 digest or `artifact_blake3 == payload_blake3` binding failed.
    SectionDigestMismatch,
    /// `symtab` structure, UTF-8 names, ISA profile, alignment, `exec_text` bounds, non-overlap,
    /// or executable gap padding failed.
    SymtabInvalid,
    /// `NFAT` multi-ISA directory framing, slice bounds, zero gaps, slice BLAKE3, or ISA coverage
    /// failed.
    NfatDirectoryInvalid,
    /// Embedded `ELF64` slice failed header, `e_type`/`e_machine`, W^X, forbidden phdr
    /// (`PT_INTERP`/`PT_TLS`/`PT_DYNAMIC`), or `PF_X` `PT_LOAD` validation.
    Elf64SliceInvalid,
    /// Exact `exec_text` bytes for an ISA slice disagree with its embedded `ELF64` `PF_X` bytes
    /// (`.npkg` v3 split-brain rejection).
    ExecTextElfBindingMismatch,
    /// One or more 256-byte `NPTB` proof directory entries failed bounds, bijection, digest, or
    /// zero-gap validation.
    ProofEntryInvalid,
    /// One or more embedded `NLD1` proof blobs failed magic/version/flags, non-zero payload,
    /// `BLAKE3(nld1) == entry.proof_blake3`, or `delta_payload_blake3` validation.
    Nld1BlobInvalid,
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
            Self::MissingFatMultiIsaFlag { .. } | Self::MissingProofTableFlag { .. } | Self::SectionFlagMismatch => -16,
            Self::NpkgLengthMismatch { .. } => -17,
            Self::SectionBoundsInvalid | Self::SectionPaddingTamper => -18,
            Self::SymtabInvalid => -19,
            Self::NfatDirectoryInvalid => -20,
            Self::Elf64SliceInvalid | Self::ExecTextElfBindingMismatch => -21,
            Self::UnverifiedNpkgDepth { .. } => -45,
            Self::ProofTableBoundsInvalid
            | Self::InvalidProofTableMagic
            | Self::EmptyProofTable
            | Self::ProofTableCountMismatch { .. }
            | Self::ProofEntryInvalid
            | Self::Nld1BlobInvalid => -46,
            Self::EnvelopeDigestMismatch
            | Self::ProofTableDigestMismatch
            | Self::HeaderDigestMismatch
            | Self::SectionDigestMismatch => -47,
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
                write!(
                    f,
                    "symlink target must be exact '/dev/null' or '/nix/store/<entry>' (first entry byte not '.' or '/')"
                )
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
            Self::SectionFlagMismatch => {
                write!(f, ".npkg v3 header section/ELF flags are invalid or disagree with section lengths")
            }
            Self::SectionBoundsInvalid => {
                write!(f, ".npkg v3 section bounds, alignment, or pairwise disjointness failed")
            }
            Self::SectionPaddingTamper => write!(f, ".npkg v3 non-zero inter-section or trailing padding byte"),
            Self::SectionDigestMismatch => {
                write!(f, ".npkg v3 section BLAKE3 or artifact_blake3 == payload_blake3 integrity mismatch")
            }
            Self::SymtabInvalid => {
                write!(f, ".npkg v3 symtab entry, UTF-8 name, alignment, or exec_text span coverage invalid")
            }
            Self::NfatDirectoryInvalid => {
                write!(f, ".npkg v3 NFAT multi-ISA slice directory, zero gaps, or slice digest invalid")
            }
            Self::Elf64SliceInvalid => {
                write!(f, ".npkg v3 embedded ELF64 slice failed header, W^X, phdr allowlist, or PF_X check")
            }
            Self::ExecTextElfBindingMismatch => {
                write!(f, ".npkg v3 exec_text bytes disagree with embedded ELF64 PF_X PT_LOAD bytes")
            }
            Self::ProofEntryInvalid => {
                write!(f, ".npkg v3 NPTB 256-byte proof entry failed bijection, bounds, or RX digest check")
            }
            Self::Nld1BlobInvalid => {
                write!(f, ".npkg v3 embedded NLD1 proof blob failed framing, non-zero payload, or digest check")
            }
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
/// - Allows ONLY exact `/dev/null` ([`SymlinkClass::DevNullMask`]) or `/nix/store/<entry>`
///   ([`SymlinkClass::NixStore`]) where `<entry>` is non-empty and its first byte is neither `.`
///   nor `/` (rejecting `/nix/store/.`, `/nix/store//`, `/nix/store/./foo`)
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
    if let Some(rest) = path_bytes.strip_prefix(store_prefix)
        && let Some(&first_byte) = rest.first()
        && first_byte != b'/'
        && first_byte != b'.'
    {
        return Ok(SymlinkClass::NixStore);
    }

    let mantle_prefix = SYMLINK_MANTLE_STORE_PREFIX.as_bytes();
    if let Some(rest) = path_bytes.strip_prefix(mantle_prefix)
        && let Some(&first_byte) = rest.first()
        && first_byte != b'/'
        && first_byte != b'.'
    {
        return Ok(SymlinkClass::MantleStore);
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

/// Compute the domain-separated BLAKE3-256 `delta_payload_blake3` over an embedded `NLD1` proof
/// blob (`"noble-lean-delta-export/v1\0" || nld1[0..64) || nld1[96..)`).
#[must_use]
pub fn compute_nld1_payload_blake3(
    header_prefix_64: &[u8; NLD1_HEADER_PREFIX_BYTES],
    payload: &[u8],
) -> [u8; SEAL_BLAKE3_LEN] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(NLD1_PAYLOAD_DIGEST_DOMAIN.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(header_prefix_64);
    hasher.update(payload);
    *hasher.finalize().as_bytes()
}

/// Compute the deterministic `noble-pack` Layer-4 `impl_cert` binding container identity and
/// proof-table roots (`"noble-fleet-tcb-impl-cert/v1\0" || spec_id || contract_id || abi_id ||
/// artifact_blake3 || exec_text_blake3 || proof_table_blake3`).
#[must_use]
pub fn compute_fleet_tcb_impl_cert_v1(
    spec_id: &[u8; SEAL_BLAKE3_LEN],
    contract_id: &[u8; SEAL_BLAKE3_LEN],
    abi_id: &[u8; SEAL_BLAKE3_LEN],
    artifact_blake3: &[u8; SEAL_BLAKE3_LEN],
    exec_text_blake3: &[u8; SEAL_BLAKE3_LEN],
    proof_table_blake3: &[u8; SEAL_BLAKE3_LEN],
) -> [u8; SEAL_BLAKE3_LEN] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(FLEET_TCB_IMPL_CERT_DOMAIN_V1.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(spec_id);
    hasher.update(contract_id);
    hasher.update(abi_id);
    hasher.update(artifact_blake3);
    hasher.update(exec_text_blake3);
    hasher.update(proof_table_blake3);
    *hasher.finalize().as_bytes()
}

/// Compute the deterministic `noble-store-core::fleet_ca_store` Layer-4 `impl_cert` binding all 4
/// identity layers plus `exec_text_blake3`, `proof_table_blake3`, `lms_pubkey_blake3`, and
/// `required_isas`.
#[must_use]
pub fn compute_fleet_ca_impl_cert_v1(inputs: &FleetCaImplCertInputs<'_>) -> [u8; SEAL_BLAKE3_LEN] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(FLEET_CA_IMPL_CERT_DOMAIN_V1.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(inputs.spec_id);
    hasher.update(&[0u8]);
    hasher.update(inputs.contract_id);
    hasher.update(&[0u8]);
    hasher.update(inputs.abi_id);
    hasher.update(&[0u8]);
    hasher.update(inputs.envelope_blake3);
    hasher.update(&[0u8]);
    hasher.update(inputs.exec_text_blake3);
    hasher.update(&[0u8]);
    hasher.update(inputs.proof_table_blake3);
    hasher.update(&[0u8]);
    hasher.update(inputs.lms_pubkey_blake3);
    hasher.update(&[0u8]);
    let isa_count = u64::try_from(inputs.required_isas.len()).unwrap_or(u64::MAX);
    hasher.update(&isa_count.to_le_bytes());
    for isa in inputs.required_isas {
        let len = u64::try_from(isa.len()).unwrap_or(u64::MAX);
        hasher.update(&len.to_le_bytes());
        hasher.update(isa.as_bytes());
        hasher.update(&[0u8]);
    }
    *hasher.finalize().as_bytes()
}

/// Verify a fat `.npkg` v3 CA-store envelope fail-closed.
///
/// Enforces:
/// 1. Constant-time BLAKE3-256 match of `bytes` against `expected_blake3`.
/// 2. Explicit rejection of `.unpkg` (`UNPK\x01\x00\x00\x00`) and legacy `.npkg` v1/v2 containers.
/// 3. Exact `NPKG\x03\x00\x00\x00` magic, `version == 3`, `total_file_len == bytes.len()`, zero
///    reserved fields, `verification_depth == SPEC_VERIFIED (3)`, valid flag mask with mandatory
///    [`FLAG_FAT_MULTI_ISA`] + [`FLAG_HAS_PROOF_TABLE`] + [`FLAG_HAS_EXEC_TEXT`] + exclusive
///    `FLAG_ELF_EXEC`/`FLAG_ELF_DYN`, and constant-time `ext_hdr_blake3` + `header_blake3`.
/// 4. Disjoint section layout, 4096-byte page alignment on `payload` & `exec_text`, zero-padding
///    inter-section/trailing gaps, constant-time BLAKE3 integrity of every section, and
///    `artifact_blake3 == payload_blake3 == BLAKE3(payload)`.
/// 5. Full `symtab` validation: 128-byte entries, valid UTF-8 NUL-padded symbol & canonical ISA
///    names, non-overlapping spans inside `exec_text`, ISA alignment, and inert executable gaps.
/// 6. Full `NFAT` directory + embedded `ELF64` verification: zero gaps, per-slice BLAKE3, valid
///    ELF64 header/machine/type, W^X (`!(PF_W && PF_X)` + non-exec `PT_GNU_STACK`), rejection of
///    `PT_INTERP`/`PT_TLS`/`PT_DYNAMIC`, at least one `PF_X` `PT_LOAD`, and exact byte-for-byte
///    `exec_text` vs `ELF64` `PF_X` binding per ISA (preventing `.npkg` v3 split-brain).
/// 7. Full `NPTB` proof-table verification: `NPTB\x01\x00\x00\x00` header, 1-to-1 bijection with
///    `symtab`, every 256-byte entry's bounds/alignment/ordering/zero-gaps/`artifact_blake3` vs
///    exact symbol RX bytes, and every embedded `NLD1` blob's `NLD1` magic + version `1` + flags
///    `0` + non-zero payload + `BLAKE3(nld1) == entry.proof_blake3` + `delta_payload_blake3`.
///
/// NOTE: Structural verification does NOT replay `NLD1` proofs through `NoStdLeanKernel` or verify
/// SP 800-208 LMS/HSS publisher signatures.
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

    let hdr = parse_npkg_v3_header_fields(bytes)?;
    if hdr.reserved_zero != 0 || hdr.v3_reserved_zero != 0 {
        return Err(SealRejectReason::NonZeroReservedField);
    }
    if hdr.total_file_len != file_len_u64 {
        return Err(SealRejectReason::NpkgLengthMismatch {
            declared: hdr.total_file_len,
            actual: file_len_u64,
        });
    }
    if hdr.verification_depth != NPKG_V3_DEPTH_SPEC_VERIFIED {
        return Err(SealRejectReason::UnverifiedNpkgDepth {
            depth: hdr.verification_depth,
        });
    }

    let ext_hdr_blake3_actual = compute_npkg_v3_ext_header_blake3(&hdr.ext_hdr_64);
    if !ct_eq_32(&ext_hdr_blake3_actual, &hdr.ext_hdr_blake3_claimed) {
        return Err(SealRejectReason::HeaderDigestMismatch);
    }

    let header_prefix = bytes.get(0..NPKG_HEADER_HASH_COVERED_BYTES).ok_or(SealRejectReason::EnvelopeTooShort {
        actual: bytes.len(),
        minimum: NPKG_V3_HEADER_BYTES,
    })?;
    let header_blake3_actual = *blake3::hash(header_prefix).as_bytes();
    if !ct_eq_32(&header_blake3_actual, &hdr.header_blake3_claimed) {
        return Err(SealRejectReason::HeaderDigestMismatch);
    }

    // Validate proof-table header framing & digest first to preserve exact NPTB framing diagnostics.
    let (proof_table_slice, proof_entry_count, pt_dir_end) = validate_proof_table_header(bytes, file_len_u64, &hdr)?;

    // Validate ELF kind, section flags, section geometry, zero gaps, and all section BLAKE3 digests.
    let elf_kind = validate_elf_and_section_flags(flags, &hdr)?;
    let sections = validate_sections_and_digests(bytes, file_len_u64, &hdr, proof_table_slice)?;

    // Parse & verify flat symtab + non-overlapping exec_text coverage + inert gap padding.
    let symbols = validate_symtab_and_exec_text(sections.symtab, sections.exec_text, hdr.symtab_count)?;

    // Parse & verify NFAT directory, every embedded ELF64 slice (W^X, phdr allowlist, PF_X),
    // and exact byte-for-byte exec_text <-> ELF64 PF_X binding per ISA.
    let nfat_summary = validate_nfat_elf64_and_exec_binding(sections.payload, sections.exec_text, elf_kind, &symbols)?;

    // Parse & verify EVERY 256-byte NPTB entry (1-to-1 bijection with symtab, exact RX symbol
    // digest, bounds/ordering/zero-gaps) and EVERY embedded NLD1 blob (magic/version/flags,
    // non-zero payload, BLAKE3(nld1) == entry.proof_blake3, domain-separated delta_payload_blake3).
    validate_nptb_entries_and_nld1_blobs(proof_table_slice, pt_dir_end, &hdr, sections.exec_text, &symbols)?;

    Ok(NpkgV3EnvelopeSummary {
        envelope_blake3: actual_blake3,
        spec_id: hdr.spec_id,
        contract_id: hdr.contract_id,
        abi_id: hdr.abi_id,
        artifact_blake3: hdr.artifact_blake3,
        exec_text_blake3: hdr.exec_text_blake3,
        proof_table_blake3: hdr.proof_table_blake3,
        version,
        flags,
        verification_depth: hdr.verification_depth,
        proof_table_off: hdr.proof_table_off,
        proof_table_len: hdr.proof_table_len,
        proof_entry_count,
        symtab_count: hdr.symtab_count,
        nfat_slice_count: nfat_summary.slice_count,
        has_x86_64_slice: nfat_summary.has_x86_64,
        has_aarch64_slice: nfat_summary.has_aarch64,
        total_file_len: hdr.total_file_len,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ElfKind {
    Exec,
    Dyn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum IsaProfile {
    X86_64Avx512Vl,
    X86_64Avx2,
    X86_64Baseline,
    Aarch64Neon,
    Wasm32,
    Riscv64,
}

impl IsaProfile {
    const fn wire_id(self) -> u32 {
        match self {
            Self::X86_64Avx512Vl => 1,
            Self::X86_64Avx2 => 2,
            Self::X86_64Baseline => 3,
            Self::Aarch64Neon => 4,
            Self::Wasm32 => 5,
            Self::Riscv64 => 6,
        }
    }

    const fn from_wire_id(id: u32) -> Option<Self> {
        match id {
            1 => Some(Self::X86_64Avx512Vl),
            2 => Some(Self::X86_64Avx2),
            3 => Some(Self::X86_64Baseline),
            4 => Some(Self::Aarch64Neon),
            5 => Some(Self::Wasm32),
            6 => Some(Self::Riscv64),
            _ => None,
        }
    }

    fn parse_strict(raw: &str) -> Option<Self> {
        match raw {
            "x86_64-avx512vl" => Some(Self::X86_64Avx512Vl),
            "x86_64-avx2" => Some(Self::X86_64Avx2),
            "x86_64-baseline" => Some(Self::X86_64Baseline),
            "aarch64-neon" => Some(Self::Aarch64Neon),
            "wasm32" => Some(Self::Wasm32),
            "riscv64" => Some(Self::Riscv64),
            _ => None,
        }
    }

    const fn expected_e_machine(self) -> Option<u16> {
        match self {
            Self::X86_64Avx512Vl | Self::X86_64Avx2 | Self::X86_64Baseline => Some(EM_X86_64),
            Self::Aarch64Neon => Some(EM_AARCH64),
            Self::Riscv64 => Some(EM_RISCV),
            Self::Wasm32 => None,
        }
    }

    const fn is_x86_64(self) -> bool {
        matches!(self, Self::X86_64Avx512Vl | Self::X86_64Avx2 | Self::X86_64Baseline)
    }

    const fn is_aarch64(self) -> bool {
        matches!(self, Self::Aarch64Neon)
    }
}

struct NpkgV3HeaderFields {
    spec_id: [u8; SEAL_BLAKE3_LEN],
    contract_id: [u8; SEAL_BLAKE3_LEN],
    abi_id: [u8; SEAL_BLAKE3_LEN],
    artifact_blake3: [u8; SEAL_BLAKE3_LEN],
    symtab_off: u64,
    symtab_count: u32,
    symtab_entry_size: u32,
    metadata_off: u64,
    metadata_len: u64,
    payload_off: u64,
    payload_len: u64,
    exec_text_off: u64,
    exec_text_len: u64,
    witness_off: u64,
    witness_len: u64,
    approval_off: u64,
    approval_len: u64,
    total_file_len: u64,
    reserved_zero: u64,
    symtab_blake3: [u8; SEAL_BLAKE3_LEN],
    metadata_blake3: [u8; SEAL_BLAKE3_LEN],
    payload_blake3: [u8; SEAL_BLAKE3_LEN],
    exec_text_blake3: [u8; SEAL_BLAKE3_LEN],
    witness_blake3: [u8; SEAL_BLAKE3_LEN],
    approval_blake3: [u8; SEAL_BLAKE3_LEN],
    ext_hdr_blake3_claimed: [u8; SEAL_BLAKE3_LEN],
    header_blake3_claimed: [u8; SEAL_BLAKE3_LEN],
    ext_hdr_64: [u8; 64],
    proof_table_off: u64,
    proof_table_len: u64,
    proof_table_count: u32,
    proof_table_entry_size: u32,
    verification_depth: u32,
    v3_reserved_zero: u32,
    proof_table_blake3: [u8; SEAL_BLAKE3_LEN],
}

struct VerifiedSections<'a> {
    symtab: &'a [u8],
    payload: &'a [u8],
    exec_text: &'a [u8],
}

struct ParsedSymbol {
    exec_offset: usize,
    size_bytes: usize,
    stack_bound_bytes: u32,
    isa: IsaProfile,
}

struct NfatSummary {
    slice_count: u32,
    has_x86_64: bool,
    has_aarch64: bool,
}

fn parse_npkg_v3_header_fields(bytes: &[u8]) -> Result<NpkgV3HeaderFields, SealRejectReason> {
    Ok(NpkgV3HeaderFields {
        spec_id: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 16)?,
        contract_id: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 48)?,
        abi_id: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 80)?,
        artifact_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 112)?,
        symtab_off: read_u64_le(bytes, 144)?,
        symtab_count: read_u32_le(bytes, 152)?,
        symtab_entry_size: read_u32_le(bytes, 156)?,
        metadata_off: read_u64_le(bytes, 160)?,
        metadata_len: read_u64_le(bytes, 168)?,
        payload_off: read_u64_le(bytes, 176)?,
        payload_len: read_u64_le(bytes, 184)?,
        exec_text_off: read_u64_le(bytes, 192)?,
        exec_text_len: read_u64_le(bytes, 200)?,
        witness_off: read_u64_le(bytes, 208)?,
        witness_len: read_u64_le(bytes, 216)?,
        approval_off: read_u64_le(bytes, 224)?,
        approval_len: read_u64_le(bytes, 232)?,
        total_file_len: read_u64_le(bytes, 240)?,
        reserved_zero: read_u64_le(bytes, 248)?,
        symtab_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 256)?,
        metadata_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 288)?,
        payload_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 320)?,
        exec_text_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 352)?,
        witness_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 384)?,
        approval_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 416)?,
        ext_hdr_blake3_claimed: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 448)?,
        header_blake3_claimed: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 480)?,
        ext_hdr_64: read_bytes::<64>(bytes, NPKG_BASE_HEADER_BYTES)?,
        proof_table_off: read_u64_le(bytes, 512)?,
        proof_table_len: read_u64_le(bytes, 520)?,
        proof_table_count: read_u32_le(bytes, 528)?,
        proof_table_entry_size: read_u32_le(bytes, 532)?,
        verification_depth: read_u32_le(bytes, 536)?,
        v3_reserved_zero: read_u32_le(bytes, 540)?,
        proof_table_blake3: read_bytes::<SEAL_BLAKE3_LEN>(bytes, 544)?,
    })
}

fn validate_proof_table_header<'a>(
    bytes: &'a [u8],
    file_len_u64: u64,
    hdr: &NpkgV3HeaderFields,
) -> Result<(&'a [u8], u32, usize), SealRejectReason> {
    if hdr.proof_table_count == 0 || hdr.proof_table_count > NPKG_MAX_V3_PROOF_ENTRIES {
        return Err(SealRejectReason::EmptyProofTable);
    }
    if hdr.proof_table_entry_size != NPKG_PROOF_ENTRY_BYTES {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }
    let header_size_u64 = u64::try_from(NPKG_V3_HEADER_BYTES).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
    if hdr.proof_table_off < header_size_u64
        || !hdr.proof_table_off.is_multiple_of(NPKG_PROOF_ALIGN_8)
        || hdr.proof_table_len < NPKG_PROOF_TABLE_HEADER_BYTES
    {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }
    let proof_table_end = hdr
        .proof_table_off
        .checked_add(hdr.proof_table_len)
        .ok_or(SealRejectReason::ProofTableBoundsInvalid)?;
    if proof_table_end > file_len_u64 {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }

    let pt_start = usize::try_from(hdr.proof_table_off).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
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
    if nptb_entry_count != hdr.proof_table_count {
        return Err(SealRejectReason::ProofTableCountMismatch {
            header_count: hdr.proof_table_count,
            nptb_count: nptb_entry_count,
        });
    }

    let dir_bytes = u64::from(nptb_entry_count)
        .checked_mul(u64::from(NPKG_PROOF_ENTRY_BYTES))
        .and_then(|n| n.checked_add(NPKG_PROOF_TABLE_HEADER_BYTES))
        .ok_or(SealRejectReason::ProofTableBoundsInvalid)?;
    if dir_bytes > hdr.proof_table_len {
        return Err(SealRejectReason::ProofTableBoundsInvalid);
    }

    let proof_table_blake3_actual = *blake3::hash(proof_table_slice).as_bytes();
    if !ct_eq_32(&proof_table_blake3_actual, &hdr.proof_table_blake3) {
        return Err(SealRejectReason::ProofTableDigestMismatch);
    }

    let dir_end = usize::try_from(dir_bytes).map_err(|_| SealRejectReason::ProofTableBoundsInvalid)?;
    Ok((proof_table_slice, nptb_entry_count, dir_end))
}

fn validate_elf_and_section_flags(flags: u32, hdr: &NpkgV3HeaderFields) -> Result<ElfKind, SealRejectReason> {
    let has_elf_exec = (flags & FLAG_ELF_EXEC) != 0;
    let has_elf_dyn = (flags & FLAG_ELF_DYN) != 0;
    let elf_kind = match (has_elf_exec, has_elf_dyn) {
        (true, false) => ElfKind::Exec,
        (false, true) => ElfKind::Dyn,
        (false, false) | (true, true) => return Err(SealRejectReason::SectionFlagMismatch),
    };
    if (flags & FLAG_HAS_EXEC_TEXT) == 0
        || ((flags & FLAG_HAS_EXEC_TEXT) != 0) != (hdr.exec_text_len > 0)
        || ((flags & FLAG_HAS_WITNESS) != 0) != (hdr.witness_len > 0)
        || ((flags & FLAG_HAS_APPROVAL) != 0) != (hdr.approval_len > 0)
    {
        return Err(SealRejectReason::SectionFlagMismatch);
    }
    Ok(elf_kind)
}

fn validate_sections_and_digests<'a>(
    bytes: &'a [u8],
    file_len_u64: u64,
    hdr: &NpkgV3HeaderFields,
    proof_table_slice: &'a [u8],
) -> Result<VerifiedSections<'a>, SealRejectReason> {
    if hdr.symtab_entry_size != NPKG_SYMTAB_ENTRY_BYTES
        || hdr.symtab_count == 0
        || hdr.symtab_count > NPKG_MAX_SYMBOLS
        || hdr.symtab_count != hdr.proof_table_count
    {
        return Err(SealRejectReason::SymtabInvalid);
    }
    if hdr.metadata_len == 0 || hdr.metadata_len > NPKG_MAX_METADATA_BYTES {
        return Err(SealRejectReason::SectionBoundsInvalid);
    }
    if hdr.payload_len == 0 || !hdr.payload_off.is_multiple_of(NPKG_PAGE_SIZE) {
        return Err(SealRejectReason::SectionBoundsInvalid);
    }
    if hdr.exec_text_len == 0 || !hdr.exec_text_off.is_multiple_of(NPKG_PAGE_SIZE) {
        return Err(SealRejectReason::SectionBoundsInvalid);
    }

    let symtab_len = u64::from(hdr.symtab_count)
        .checked_mul(u64::from(hdr.symtab_entry_size))
        .ok_or(SealRejectReason::SectionBoundsInvalid)?;

    let symtab_slice = checked_section_slice(bytes, file_len_u64, hdr.symtab_off, symtab_len)?;
    let metadata_slice = checked_section_slice(bytes, file_len_u64, hdr.metadata_off, hdr.metadata_len)?;
    let exec_text_slice = checked_section_slice(bytes, file_len_u64, hdr.exec_text_off, hdr.exec_text_len)?;
    let payload_slice = checked_section_slice(bytes, file_len_u64, hdr.payload_off, hdr.payload_len)?;
    let witness_slice = checked_section_slice(bytes, file_len_u64, hdr.witness_off, hdr.witness_len)?;
    let approval_slice = checked_section_slice(bytes, file_len_u64, hdr.approval_off, hdr.approval_len)?;

    // Verify strict pairwise disjointness and zero-filled padding across all container sections.
    let mut regions: Vec<(usize, usize)> = Vec::with_capacity(8);
    regions.push((0, NPKG_V3_HEADER_BYTES));
    for (off, len) in [
        (hdr.symtab_off, symtab_len),
        (hdr.metadata_off, hdr.metadata_len),
        (hdr.exec_text_off, hdr.exec_text_len),
        (hdr.payload_off, hdr.payload_len),
        (hdr.witness_off, hdr.witness_len),
        (hdr.approval_off, hdr.approval_len),
        (hdr.proof_table_off, hdr.proof_table_len),
    ] {
        if len > 0 {
            let start = usize::try_from(off).map_err(|_| SealRejectReason::SectionBoundsInvalid)?;
            let sz = usize::try_from(len).map_err(|_| SealRejectReason::SectionBoundsInvalid)?;
            let end = start.checked_add(sz).ok_or(SealRejectReason::SectionBoundsInvalid)?;
            regions.push((start, end));
        }
    }
    regions.sort_unstable();
    let mut cursor = 0usize;
    for &(start, end) in &regions {
        if start < cursor {
            return Err(SealRejectReason::SectionBoundsInvalid);
        }
        if bytes.get(cursor..start).is_none_or(|gap| gap.iter().any(|&b| b != 0)) {
            return Err(SealRejectReason::SectionPaddingTamper);
        }
        cursor = end;
    }
    if bytes.get(cursor..).is_none_or(|tail| tail.iter().any(|&b| b != 0)) {
        return Err(SealRejectReason::SectionPaddingTamper);
    }

    // Constant-time BLAKE3 verification of every section + artifact_blake3 == BLAKE3(payload).
    let payload_b3_actual = *blake3::hash(payload_slice).as_bytes();
    if !ct_eq_32(blake3::hash(symtab_slice).as_bytes(), &hdr.symtab_blake3)
        || !ct_eq_32(blake3::hash(metadata_slice).as_bytes(), &hdr.metadata_blake3)
        || !ct_eq_32(blake3::hash(exec_text_slice).as_bytes(), &hdr.exec_text_blake3)
        || !ct_eq_32(&payload_b3_actual, &hdr.payload_blake3)
        || !ct_eq_32(&payload_b3_actual, &hdr.artifact_blake3)
        || !ct_eq_32(blake3::hash(witness_slice).as_bytes(), &hdr.witness_blake3)
        || !ct_eq_32(blake3::hash(approval_slice).as_bytes(), &hdr.approval_blake3)
        || !ct_eq_32(blake3::hash(proof_table_slice).as_bytes(), &hdr.proof_table_blake3)
    {
        return Err(SealRejectReason::SectionDigestMismatch);
    }

    Ok(VerifiedSections {
        symtab: symtab_slice,
        payload: payload_slice,
        exec_text: exec_text_slice,
    })
}

fn checked_section_slice(bytes: &[u8], file_len_u64: u64, off: u64, len: u64) -> Result<&[u8], SealRejectReason> {
    if len == 0 {
        if off != 0 {
            return Err(SealRejectReason::SectionBoundsInvalid);
        }
        return Ok(&[]);
    }
    let header_u64 = u64::try_from(NPKG_V3_HEADER_BYTES).map_err(|_| SealRejectReason::SectionBoundsInvalid)?;
    if off < header_u64 {
        return Err(SealRejectReason::SectionBoundsInvalid);
    }
    let end_u64 = off.checked_add(len).ok_or(SealRejectReason::SectionBoundsInvalid)?;
    if end_u64 > file_len_u64 {
        return Err(SealRejectReason::SectionBoundsInvalid);
    }
    let start = usize::try_from(off).map_err(|_| SealRejectReason::SectionBoundsInvalid)?;
    let end = usize::try_from(end_u64).map_err(|_| SealRejectReason::SectionBoundsInvalid)?;
    bytes.get(start..end).ok_or(SealRejectReason::SectionBoundsInvalid)
}

fn decode_nul_padded_utf8(slice: &[u8]) -> Result<String, SealRejectReason> {
    let first_nul = slice.iter().position(|&b| b == 0).ok_or(SealRejectReason::SymtabInvalid)?;
    if first_nul == 0 {
        return Err(SealRejectReason::SymtabInvalid);
    }
    if slice[first_nul..].iter().any(|&b| b != 0) {
        return Err(SealRejectReason::SymtabInvalid);
    }
    let raw = &slice[..first_nul];
    if raw.iter().any(|&b| b < ASCII_MIN_PRINTABLE || b == ASCII_DEL) {
        return Err(SealRejectReason::SymtabInvalid);
    }
    core::str::from_utf8(raw).map(ToString::to_string).map_err(|_| SealRejectReason::SymtabInvalid)
}

fn validate_symtab_and_exec_text(
    symtab_slice: &[u8],
    exec_text_slice: &[u8],
    symtab_count: u32,
) -> Result<Vec<ParsedSymbol>, SealRejectReason> {
    let count = usize::try_from(symtab_count).map_err(|_| SealRejectReason::SymtabInvalid)?;
    let entry_size = usize::try_from(NPKG_SYMTAB_ENTRY_BYTES).map_err(|_| SealRejectReason::SymtabInvalid)?;
    let expected_len = count.checked_mul(entry_size).ok_or(SealRejectReason::SymtabInvalid)?;
    if symtab_slice.len() != expected_len {
        return Err(SealRejectReason::SymtabInvalid);
    }

    let mut symbols: Vec<ParsedSymbol> = Vec::with_capacity(count);
    let mut seen_fat: BTreeSet<(String, IsaProfile)> = BTreeSet::new();
    let mut intervals: Vec<(usize, usize, IsaProfile)> = Vec::with_capacity(count);

    for idx in 0..count {
        let base = idx.checked_mul(entry_size).ok_or(SealRejectReason::SymtabInvalid)?;
        let entry = symtab_slice.get(base..base + entry_size).ok_or(SealRejectReason::SymtabInvalid)?;
        let name = decode_nul_padded_utf8(&entry[0..NPKG_SYM_NAME_MAX])?;
        let offset = u32::from_le_bytes([entry[64], entry[65], entry[66], entry[67]]);
        let size = u32::from_le_bytes([entry[68], entry[69], entry[70], entry[71]]);
        let stack_bound = u32::from_le_bytes([entry[72], entry[73], entry[74], entry[75]]);
        let sym_reserved = u32::from_le_bytes([entry[76], entry[77], entry[78], entry[79]]);
        if sym_reserved != 0 || size == 0 {
            return Err(SealRejectReason::SymtabInvalid);
        }

        let start = usize::try_from(offset).map_err(|_| SealRejectReason::SymtabInvalid)?;
        let sz = usize::try_from(size).map_err(|_| SealRejectReason::SymtabInvalid)?;
        let end = start.checked_add(sz).ok_or(SealRejectReason::SymtabInvalid)?;
        if end > exec_text_slice.len() {
            return Err(SealRejectReason::SymtabInvalid);
        }

        let isa_raw = decode_nul_padded_utf8(&entry[80..80 + NPKG_SYM_ISA_MAX])?;
        let isa = IsaProfile::parse_strict(&isa_raw).ok_or(SealRejectReason::SymtabInvalid)?;
        if matches!(isa, IsaProfile::Aarch64Neon | IsaProfile::Riscv64)
            && (!start.is_multiple_of(4) || !sz.is_multiple_of(4))
        {
            return Err(SealRejectReason::SymtabInvalid);
        }
        if !seen_fat.insert((name, isa)) {
            return Err(SealRejectReason::SymtabInvalid);
        }

        intervals.push((start, end, isa));
        symbols.push(ParsedSymbol {
            exec_offset: start,
            size_bytes: sz,
            stack_bound_bytes: stack_bound,
            isa,
        });
    }

    // Enforce strict non-overlapping symbol intervals and inert-only padding across exec_text.
    intervals.sort_unstable_by_key(|&(start, end, _)| (start, end));
    let mut cursor = 0usize;
    let mut prev_isa: Option<IsaProfile> = None;
    for &(start, end, isa) in &intervals {
        if start < cursor {
            return Err(SealRejectReason::SymtabInvalid);
        }
        let gap_isa = prev_isa.unwrap_or(isa);
        verify_exec_text_gap_padding(&exec_text_slice[cursor..start], cursor, gap_isa)?;
        cursor = end;
        prev_isa = Some(isa);
    }
    if let Some(last_isa) = prev_isa {
        verify_exec_text_gap_padding(&exec_text_slice[cursor..], cursor, last_isa)?;
    }

    Ok(symbols)
}

fn verify_exec_text_gap_padding(gap: &[u8], gap_offset: usize, isa: IsaProfile) -> Result<(), SealRejectReason> {
    if gap.is_empty() {
        return Ok(());
    }
    match isa {
        IsaProfile::X86_64Baseline | IsaProfile::X86_64Avx2 | IsaProfile::X86_64Avx512Vl => {
            if gap.iter().any(|&b| b != 0x00 && b != 0x90 && b != 0xcc) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            Ok(())
        }
        IsaProfile::Aarch64Neon => {
            if gap.iter().all(|&b| b == 0x00) {
                return Ok(());
            }
            if !gap_offset.is_multiple_of(4) || !gap.len().is_multiple_of(4) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            if gap.chunks_exact(4).any(|word| word != [0, 0, 0, 0] && word != AARCH64_NOP_LE) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            Ok(())
        }
        IsaProfile::Riscv64 => {
            if gap.iter().all(|&b| b == 0x00) {
                return Ok(());
            }
            if !gap_offset.is_multiple_of(4) || !gap.len().is_multiple_of(4) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            if gap.chunks_exact(4).any(|word| word != [0, 0, 0, 0] && word != RISCV64_NOP_LE) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            Ok(())
        }
        IsaProfile::Wasm32 => {
            if gap.iter().any(|&b| b != 0x00) {
                return Err(SealRejectReason::SymtabInvalid);
            }
            Ok(())
        }
    }
}

fn validate_nfat_elf64_and_exec_binding(
    payload_slice: &[u8],
    exec_text_slice: &[u8],
    elf_kind: ElfKind,
    symbols: &[ParsedSymbol],
) -> Result<NfatSummary, SealRejectReason> {
    if payload_slice.len() < NFAT_HEADER_BYTES {
        return Err(SealRejectReason::NfatDirectoryInvalid);
    }
    let nfat_magic = read_bytes::<8>(payload_slice, 0).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
    if nfat_magic != NFAT_MAGIC {
        return Err(SealRejectReason::NfatDirectoryInvalid);
    }
    let slice_count = read_u32_le(payload_slice, 8).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
    let nfat_reserved = read_u32_le(payload_slice, 12).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
    if nfat_reserved != 0 || slice_count == 0 || slice_count > NFAT_MAX_SLICES {
        return Err(SealRejectReason::NfatDirectoryInvalid);
    }

    let count_usize = usize::try_from(slice_count).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
    let dir_end = count_usize
        .checked_mul(NFAT_RECORD_BYTES)
        .and_then(|n| n.checked_add(NFAT_HEADER_BYTES))
        .ok_or(SealRejectReason::NfatDirectoryInvalid)?;
    if dir_end > payload_slice.len() {
        return Err(SealRejectReason::NfatDirectoryInvalid);
    }

    // Group symbols by ISA profile to verify 1-to-1 ISA coverage and exec_text <-> ELF64 PF_X binding.
    let mut syms_by_isa: BTreeMap<IsaProfile, Vec<(usize, usize)>> = BTreeMap::new();
    for sym in symbols {
        syms_by_isa.entry(sym.isa).or_default().push((sym.exec_offset, sym.exec_offset + sym.size_bytes));
    }
    for spans in syms_by_isa.values_mut() {
        spans.sort_unstable();
    }

    let mut seen_isas: BTreeSet<IsaProfile> = BTreeSet::new();
    let mut cursor = dir_end;
    let mut has_x86_64 = false;
    let mut has_aarch64 = false;

    for idx in 0..count_usize {
        let rec_off = NFAT_HEADER_BYTES + idx * NFAT_RECORD_BYTES;
        let isa_wire_id = read_u32_le(payload_slice, rec_off).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let rec_reserved0 =
            read_u32_le(payload_slice, rec_off + 4).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let slice_off_u64 =
            read_u64_le(payload_slice, rec_off + 8).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let slice_len_u64 =
            read_u64_le(payload_slice, rec_off + 16).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let rec_reserved1 =
            read_u64_le(payload_slice, rec_off + 24).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let slice_b3_claimed = read_bytes::<SEAL_BLAKE3_LEN>(payload_slice, rec_off + 32)
            .map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;

        if rec_reserved0 != 0 || rec_reserved1 != 0 || slice_len_u64 == 0 {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
        let isa = IsaProfile::from_wire_id(isa_wire_id).ok_or(SealRejectReason::NfatDirectoryInvalid)?;
        if !seen_isas.insert(isa) {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
        if !slice_off_u64.is_multiple_of(NFAT_SLICE_ALIGN_8) {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
        let slice_start = usize::try_from(slice_off_u64).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let slice_len = usize::try_from(slice_len_u64).map_err(|_| SealRejectReason::NfatDirectoryInvalid)?;
        let slice_end = slice_start.checked_add(slice_len).ok_or(SealRejectReason::NfatDirectoryInvalid)?;
        if slice_start < cursor || slice_end > payload_slice.len() {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
        if payload_slice[cursor..slice_start].iter().any(|&b| b != 0) {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
        cursor = slice_end;

        let slice_bytes = &payload_slice[slice_start..slice_end];
        let slice_b3_actual = *blake3::hash(slice_bytes).as_bytes();
        if !ct_eq_32(&slice_b3_actual, &slice_b3_claimed) {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }

        let isa_sym_spans = syms_by_isa.get(&isa).ok_or(SealRejectReason::NfatDirectoryInvalid)?;
        if isa_sym_spans.is_empty() {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }

        if let Some(expected_e_machine) = isa.expected_e_machine() {
            let elf_pf_x_bytes = validate_elf64_slice_and_extract_pf_x(slice_bytes, elf_kind, expected_e_machine, isa)?;
            verify_exec_text_matches_elf_pf_x(exec_text_slice, symbols, isa, isa_sym_spans, &elf_pf_x_bytes)?;
        } else if slice_bytes.starts_with(&ELF_MAGIC) {
            return Err(SealRejectReason::Elf64SliceInvalid);
        }

        if isa.is_x86_64() {
            has_x86_64 = true;
        }
        if isa.is_aarch64() {
            has_aarch64 = true;
        }
    }

    if payload_slice[cursor..].iter().any(|&b| b != 0) {
        return Err(SealRejectReason::NfatDirectoryInvalid);
    }

    // Every ISA present in symtab must have a corresponding verified NFAT slice.
    for isa in syms_by_isa.keys() {
        if !seen_isas.contains(isa) {
            return Err(SealRejectReason::NfatDirectoryInvalid);
        }
    }

    Ok(NfatSummary {
        slice_count,
        has_x86_64,
        has_aarch64,
    })
}

fn validate_elf64_slice_and_extract_pf_x(
    elf: &[u8],
    elf_kind: ElfKind,
    expected_e_machine: u16,
    isa: IsaProfile,
) -> Result<Vec<u8>, SealRejectReason> {
    if elf.len() < usize::from(ELF64_EHDR_SIZE) {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }
    if elf[0..4] != ELF_MAGIC || elf[4] != ELFCLASS64 || elf[5] != ELFDATA2LSB || elf[6] != EV_CURRENT {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let e_type = read_u16_le(elf, 16).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    let expected_e_type = match elf_kind {
        ElfKind::Exec => ET_EXEC,
        ElfKind::Dyn => ET_DYN,
    };
    if e_type != expected_e_type {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let e_machine = read_u16_le(elf, 18).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    if e_machine != expected_e_machine {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let e_version = read_u32_le(elf, 20).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    if e_version != u32::from(EV_CURRENT) {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let e_entry = read_u64_le(elf, 24).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    if matches!(isa, IsaProfile::Aarch64Neon | IsaProfile::Riscv64) && !e_entry.is_multiple_of(4) {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let e_phoff = read_u64_le(elf, 32).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    let e_ehsize = read_u16_le(elf, 52).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    let e_phentsize = read_u16_le(elf, 54).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    let e_phnum = read_u16_le(elf, 56).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;

    if e_ehsize != ELF64_EHDR_SIZE || e_phentsize != ELF64_PHENTSIZE || e_phnum == 0 {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }
    if e_phoff < u64::from(ELF64_EHDR_SIZE) {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let ph_table_bytes = u64::from(e_phnum)
        .checked_mul(u64::from(ELF64_PHENTSIZE))
        .ok_or(SealRejectReason::Elf64SliceInvalid)?;
    let ph_table_end = e_phoff.checked_add(ph_table_bytes).ok_or(SealRejectReason::Elf64SliceInvalid)?;
    let elf_len_u64 = u64::try_from(elf.len()).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    if ph_table_end > elf_len_u64 {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    let phoff = usize::try_from(e_phoff).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
    let phent = usize::from(ELF64_PHENTSIZE);

    struct LoadSeg {
        vaddr: u64,
        memsz: u64,
        offset: usize,
        filesz: usize,
        is_exec: bool,
    }

    let mut loads: Vec<LoadSeg> = Vec::new();
    let mut entry_in_pf_x = false;

    for idx in 0..usize::from(e_phnum) {
        let base = idx
            .checked_mul(phent)
            .and_then(|o| phoff.checked_add(o))
            .ok_or(SealRejectReason::Elf64SliceInvalid)?;
        let p_type = read_u32_le(elf, base).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
        let p_flags = read_u32_le(elf, base + 4).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;

        if p_type == PT_INTERP || p_type == PT_TLS || p_type == PT_DYNAMIC {
            return Err(SealRejectReason::Elf64SliceInvalid);
        }
        if p_type == PT_GNU_STACK && (p_flags & PF_X) != 0 {
            return Err(SealRejectReason::Elf64SliceInvalid);
        }
        if p_type == PT_LOAD {
            // Strict W^X enforcement: never writable and executable simultaneously.
            if (p_flags & (PF_W | PF_X)) == (PF_W | PF_X) {
                return Err(SealRejectReason::Elf64SliceInvalid);
            }
            let p_offset = read_u64_le(elf, base + 8).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            let p_vaddr = read_u64_le(elf, base + 16).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            let p_filesz = read_u64_le(elf, base + 32).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            let p_memsz = read_u64_le(elf, base + 40).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            let p_align = read_u64_le(elf, base + 48).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;

            let is_exec = (p_flags & PF_X) != 0;
            if p_filesz > p_memsz || (is_exec && (p_filesz != p_memsz || p_filesz == 0)) {
                return Err(SealRejectReason::Elf64SliceInvalid);
            }
            let file_end = p_offset.checked_add(p_filesz).ok_or(SealRejectReason::Elf64SliceInvalid)?;
            if file_end > elf_len_u64 {
                return Err(SealRejectReason::Elf64SliceInvalid);
            }
            let vaddr_end = p_vaddr.checked_add(p_memsz).ok_or(SealRejectReason::Elf64SliceInvalid)?;
            if p_align > 1 && (!p_align.is_power_of_two() || (p_offset % p_align) != (p_vaddr % p_align)) {
                return Err(SealRejectReason::Elf64SliceInvalid);
            }
            if (p_offset % NPKG_PAGE_SIZE) != (p_vaddr % NPKG_PAGE_SIZE) {
                return Err(SealRejectReason::Elf64SliceInvalid);
            }
            if is_exec && e_entry != 0 {
                let exec_file_end = p_vaddr.checked_add(p_filesz).ok_or(SealRejectReason::Elf64SliceInvalid)?;
                if e_entry >= p_vaddr && e_entry < exec_file_end {
                    entry_in_pf_x = true;
                }
            }
            // Reject overflow even when p_memsz == 0
            let _ = vaddr_end;
            let off_usize = usize::try_from(p_offset).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            let filesz_usize = usize::try_from(p_filesz).map_err(|_| SealRejectReason::Elf64SliceInvalid)?;
            loads.push(LoadSeg {
                vaddr: p_vaddr,
                memsz: p_memsz,
                offset: off_usize,
                filesz: filesz_usize,
                is_exec,
            });
        }
    }

    loads.sort_unstable_by_key(|seg| seg.vaddr);
    let mut prev_vaddr_end: Option<u64> = None;
    let mut pf_x_bytes: Vec<u8> = Vec::new();
    let mut pf_x_seg_count = 0usize;

    for seg in &loads {
        if let Some(prev_end) = prev_vaddr_end
            && seg.vaddr < prev_end
        {
            return Err(SealRejectReason::Elf64SliceInvalid);
        }
        prev_vaddr_end = Some(seg.vaddr.checked_add(seg.memsz).ok_or(SealRejectReason::Elf64SliceInvalid)?);
        if seg.is_exec && seg.filesz > 0 {
            pf_x_seg_count += 1;
            let end = seg.offset.checked_add(seg.filesz).ok_or(SealRejectReason::Elf64SliceInvalid)?;
            let slice = elf.get(seg.offset..end).ok_or(SealRejectReason::Elf64SliceInvalid)?;
            pf_x_bytes.extend_from_slice(slice);
        }
    }

    if pf_x_seg_count != 1 || pf_x_bytes.is_empty() {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }
    if e_entry != 0 && !entry_in_pf_x {
        return Err(SealRejectReason::Elf64SliceInvalid);
    }

    Ok(pf_x_bytes)
}

fn verify_exec_text_matches_elf_pf_x(
    exec_text_slice: &[u8],
    all_symbols: &[ParsedSymbol],
    isa: IsaProfile,
    isa_sym_spans: &[(usize, usize)],
    elf_pf_x_bytes: &[u8],
) -> Result<(), SealRejectReason> {
    let total_sym_bytes: usize = isa_sym_spans.iter().map(|&(s, e)| e - s).sum();
    let mut concat = Vec::with_capacity(total_sym_bytes);
    for &(start, end) in isa_sym_spans {
        let bytes = exec_text_slice.get(start..end).ok_or(SealRejectReason::ExecTextElfBindingMismatch)?;
        concat.extend_from_slice(bytes);
    }
    if elf_pf_x_bytes == concat.as_slice() {
        return Ok(());
    }

    // Also allow exact binding to `exec_text_slice[first_start..end]` where
    // `end = first_start + elf_pf_x_bytes.len()`, `end >= last_end`, and NO other ISA's symbols
    // overlap `[first_start..end)` (supports `noble-pack fat-pack-v3` slices with trailing inert
    // alignment padding; every gap byte in `exec_text` was already verified inert-only by
    // `validate_symtab_and_exec_text`, and we re-verify `[last_end..end)` for `isa`).
    if let (Some(&(first_start, _)), Some(&(_, last_end))) = (isa_sym_spans.first(), isa_sym_spans.last())
        && let Some(end) = first_start.checked_add(elf_pf_x_bytes.len())
        && end >= last_end
        && end <= exec_text_slice.len()
    {
        let overlaps_other_isa = all_symbols
            .iter()
            .any(|sym| sym.isa != isa && sym.exec_offset < end && (sym.exec_offset + sym.size_bytes) > first_start);
        if !overlaps_other_isa
            && let Some(contiguous) = exec_text_slice.get(first_start..end)
            && elf_pf_x_bytes == contiguous
            && verify_exec_text_gap_padding(&exec_text_slice[last_end..end], last_end, isa).is_ok()
        {
            return Ok(());
        }
    }

    Err(SealRejectReason::ExecTextElfBindingMismatch)
}

fn validate_nptb_entries_and_nld1_blobs(
    proof_table_slice: &[u8],
    dir_end: usize,
    hdr: &NpkgV3HeaderFields,
    exec_text_slice: &[u8],
    symbols: &[ParsedSymbol],
) -> Result<(), SealRejectReason> {
    let dir_header_usize =
        usize::try_from(NPKG_PROOF_TABLE_HEADER_BYTES).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
    let entry_bytes_usize = usize::try_from(NPKG_PROOF_ENTRY_BYTES).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
    let pt_len_u64 = u64::try_from(proof_table_slice.len()).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
    let zero_digest = [0u8; SEAL_BLAKE3_LEN];

    let mut cursor = dir_end;

    for (idx, sym) in symbols.iter().enumerate() {
        let entry_off = idx
            .checked_mul(entry_bytes_usize)
            .and_then(|n| n.checked_add(dir_header_usize))
            .ok_or(SealRejectReason::ProofEntryInvalid)?;
        let e = proof_table_slice
            .get(entry_off..entry_off + entry_bytes_usize)
            .ok_or(SealRejectReason::ProofEntryInvalid)?;

        let entry_spec_id = read_bytes::<SEAL_BLAKE3_LEN>(e, 0).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_contract_id =
            read_bytes::<SEAL_BLAKE3_LEN>(e, 32).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_abi_id = read_bytes::<SEAL_BLAKE3_LEN>(e, 64).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_artifact_b3 =
            read_bytes::<SEAL_BLAKE3_LEN>(e, 96).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_nld1_b3 = read_bytes::<SEAL_BLAKE3_LEN>(e, 128).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let nld1_off_u64 = read_u64_le(e, 160).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let nld1_len_u64 = read_u64_le(e, 168).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let stack_bound_bytes = read_u32_le(e, 176).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let isa_wire_id = read_u32_le(e, 180).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_depth = read_u32_le(e, 184).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let entry_reserved = read_u32_le(e, 188).map_err(|_| SealRejectReason::ProofEntryInvalid)?;

        if entry_reserved != 0
            || entry_depth != NPKG_V3_DEPTH_SPEC_VERIFIED
            || ct_eq_32(&entry_spec_id, &zero_digest)
            || !ct_eq_32(&entry_contract_id, &hdr.contract_id)
            || !ct_eq_32(&entry_abi_id, &hdr.abi_id)
            || stack_bound_bytes != sym.stack_bound_bytes
            || isa_wire_id != sym.isa.wire_id()
        {
            return Err(SealRejectReason::ProofEntryInvalid);
        }

        // Validate NUL-padded non-empty UTF-8 Lean target_root in e[192..256).
        let _target_root = decode_nul_padded_utf8(&e[192..256]).map_err(|_| SealRejectReason::ProofEntryInvalid)?;

        // Bind entry.artifact_blake3 to exact RX machine bytes of symbols[idx].
        let sym_rx = exec_text_slice
            .get(sym.exec_offset..sym.exec_offset + sym.size_bytes)
            .ok_or(SealRejectReason::ProofEntryInvalid)?;
        let actual_sym_b3 = *blake3::hash(sym_rx).as_bytes();
        if !ct_eq_32(&actual_sym_b3, &entry_artifact_b3) {
            return Err(SealRejectReason::ProofEntryInvalid);
        }

        // Bounds, 8-byte alignment, strict ordering, and zero-gap check for embedded NLD1 blob.
        let min_nld1_len = u64::try_from(NLD1_HEADER_BYTES).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
        if nld1_len_u64 < min_nld1_len
            || nld1_len_u64 > NLD1_MAX_WIRE_BYTES
            || !nld1_off_u64.is_multiple_of(NPKG_PROOF_ALIGN_8)
        {
            return Err(SealRejectReason::ProofEntryInvalid);
        }
        let nld1_end_u64 = nld1_off_u64.checked_add(nld1_len_u64).ok_or(SealRejectReason::ProofEntryInvalid)?;
        if nld1_end_u64 > pt_len_u64 {
            return Err(SealRejectReason::ProofEntryInvalid);
        }
        let nld1_start = usize::try_from(nld1_off_u64).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        let nld1_end = usize::try_from(nld1_end_u64).map_err(|_| SealRejectReason::ProofEntryInvalid)?;
        if nld1_start < cursor {
            return Err(SealRejectReason::ProofEntryInvalid);
        }
        if proof_table_slice[cursor..nld1_start].iter().any(|&b| b != 0) {
            return Err(SealRejectReason::ProofEntryInvalid);
        }
        cursor = nld1_end;

        let nld1_bytes = &proof_table_slice[nld1_start..nld1_end];
        validate_embedded_nld1_blob(nld1_bytes, &entry_nld1_b3)?;
    }

    if proof_table_slice[cursor..].iter().any(|&b| b != 0) {
        return Err(SealRejectReason::ProofEntryInvalid);
    }

    Ok(())
}

fn validate_embedded_nld1_blob(
    nld1_bytes: &[u8],
    expected_proof_blake3: &[u8; SEAL_BLAKE3_LEN],
) -> Result<(), SealRejectReason> {
    let actual_nld1_b3 = *blake3::hash(nld1_bytes).as_bytes();
    if !ct_eq_32(&actual_nld1_b3, expected_proof_blake3) {
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    if nld1_bytes.len() <= NLD1_HEADER_BYTES {
        // Rejects truncated blobs AND dummy 96-byte header-only NLD1 blobs with empty payload.
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    let magic = read_bytes::<4>(nld1_bytes, 0).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let version = read_u16_le(nld1_bytes, 4).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let flags = read_u16_le(nld1_bytes, 6).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    if magic != NLD1_MAGIC || version != NLD1_VERSION || flags != 0 {
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    let base_closure_b3 =
        read_bytes::<SEAL_BLAKE3_LEN>(nld1_bytes, 8).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    if ct_eq_32(&base_closure_b3, &[0u8; SEAL_BLAKE3_LEN]) {
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    let base_decl_count = read_u32_le(nld1_bytes, 40).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let delta_decl_count = read_u32_le(nld1_bytes, 44).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let string_table_len = read_u32_le(nld1_bytes, 48).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let name_table_len = read_u32_le(nld1_bytes, 52).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let level_table_len = read_u32_le(nld1_bytes, 56).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let expr_table_len = read_u32_le(nld1_bytes, 60).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;

    if base_decl_count > NLD1_MAX_BASE_DECLS
        || delta_decl_count == 0
        || delta_decl_count > NLD1_MAX_DECLS
        || string_table_len > NLD1_MAX_STRINGS
        || name_table_len > NLD1_MAX_NAMES
        || level_table_len > NLD1_MAX_LEVELS
        || expr_table_len > NLD1_MAX_EXPRS
    {
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    let payload = &nld1_bytes[NLD1_HEADER_BYTES..];
    if !payload.iter().any(|&b| b != 0) {
        // Reject dummy zero-filled NLD1 payloads.
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    let header_prefix_64 =
        read_bytes::<NLD1_HEADER_PREFIX_BYTES>(nld1_bytes, 0).map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let claimed_payload_b3 = read_bytes::<SEAL_BLAKE3_LEN>(nld1_bytes, NLD1_HEADER_PREFIX_BYTES)
        .map_err(|_| SealRejectReason::Nld1BlobInvalid)?;
    let actual_payload_b3 = compute_nld1_payload_blake3(&header_prefix_64, payload);
    if !ct_eq_32(&actual_payload_b3, &claimed_payload_b3) {
        return Err(SealRejectReason::Nld1BlobInvalid);
    }

    Ok(())
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, SealRejectReason> {
    Ok(u16::from_le_bytes(read_bytes::<2>(bytes, offset)?))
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

    fn align_up(val: usize, align: usize) -> usize {
        let rem = val % align;
        if rem == 0 { val } else { val + (align - rem) }
    }

    fn write_nul_padded(dst: &mut [u8], text: &str) {
        dst.fill(0);
        let bytes = text.as_bytes();
        assert!(bytes.len() < dst.len(), "string too long for NUL-padded field");
        dst[..bytes.len()].copy_from_slice(bytes);
    }

    fn build_wx_elf64_carrier(e_type: u16, e_machine: u16, code: &[u8]) -> Vec<u8> {
        let text_off = 0x1000usize;
        let mut elf = vec![0u8; text_off + code.len()];
        elf[0..4].copy_from_slice(&ELF_MAGIC);
        elf[4] = ELFCLASS64;
        elf[5] = ELFDATA2LSB;
        elf[6] = EV_CURRENT;
        elf[16..18].copy_from_slice(&e_type.to_le_bytes());
        elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        elf[20..24].copy_from_slice(&u32::from(EV_CURRENT).to_le_bytes());
        elf[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&ELF64_EHDR_SIZE.to_le_bytes());
        elf[54..56].copy_from_slice(&ELF64_PHENTSIZE.to_le_bytes());
        elf[56..58].copy_from_slice(&2u16.to_le_bytes());

        // PHDR 0: PT_LOAD (PF_R | PF_X = 5)
        let p0 = 64usize;
        let code_len = u64::try_from(code.len()).unwrap();
        elf[p0..p0 + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        elf[p0 + 4..p0 + 8].copy_from_slice(&(4u32 | PF_X).to_le_bytes());
        elf[p0 + 8..p0 + 16].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[p0 + 16..p0 + 24].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[p0 + 24..p0 + 32].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[p0 + 32..p0 + 40].copy_from_slice(&code_len.to_le_bytes());
        elf[p0 + 40..p0 + 48].copy_from_slice(&code_len.to_le_bytes());
        elf[p0 + 48..p0 + 56].copy_from_slice(&NPKG_PAGE_SIZE.to_le_bytes());

        // PHDR 1: PT_GNU_STACK (PF_R | PF_W = 6, non-executable)
        let p1 = 120usize;
        elf[p1..p1 + 4].copy_from_slice(&PT_GNU_STACK.to_le_bytes());
        elf[p1 + 4..p1 + 8].copy_from_slice(&(4u32 | PF_W).to_le_bytes());

        elf[text_off..text_off + code.len()].copy_from_slice(code);
        elf
    }

    fn build_valid_nld1_blob(seed: u8, tag: u32) -> Vec<u8> {
        let payload = [
            0xA1u8.wrapping_add(seed),
            0xB2,
            (tag & 0xFF) as u8,
            0x01,
            0x02,
            0x03,
            0x04,
            0x05,
        ];
        let mut blob = vec![0u8; NLD1_HEADER_BYTES + payload.len()];
        blob[0..4].copy_from_slice(&NLD1_MAGIC);
        blob[4..6].copy_from_slice(&NLD1_VERSION.to_le_bytes());
        blob[6..8].copy_from_slice(&0u16.to_le_bytes());
        blob[8..40].copy_from_slice(&[0x33u8.wrapping_add(seed); 32]);
        blob[40..44].copy_from_slice(&1u32.to_le_bytes()); // base_decl_count
        blob[44..48].copy_from_slice(&1u32.to_le_bytes()); // delta_decl_count > 0
        blob[48..52].copy_from_slice(&1u32.to_le_bytes()); // string_table_len
        blob[52..56].copy_from_slice(&1u32.to_le_bytes()); // name_table_len
        blob[56..60].copy_from_slice(&0u32.to_le_bytes()); // level_table_len
        blob[60..64].copy_from_slice(&1u32.to_le_bytes()); // expr_table_len
        blob[NLD1_HEADER_BYTES..].copy_from_slice(&payload);
        let hdr_prefix: [u8; NLD1_HEADER_PREFIX_BYTES] = blob[0..NLD1_HEADER_PREFIX_BYTES].try_into().unwrap();
        let payload_b3 = compute_nld1_payload_blake3(&hdr_prefix, &payload);
        blob[NLD1_HEADER_PREFIX_BYTES..NLD1_HEADER_BYTES].copy_from_slice(&payload_b3);
        blob
    }

    fn build_nfat_payload(slices: &[(IsaProfile, &[u8])]) -> Vec<u8> {
        let dir_end = NFAT_HEADER_BYTES + slices.len() * NFAT_RECORD_BYTES;
        let mut out = vec![0u8; dir_end];
        out[0..8].copy_from_slice(&NFAT_MAGIC);
        out[8..12].copy_from_slice(&(slices.len() as u32).to_le_bytes());
        for (idx, &(isa, blob)) in slices.iter().enumerate() {
            let off = align_up(out.len(), NFAT_SLICE_ALIGN_8 as usize);
            out.resize(off, 0);
            out.extend_from_slice(blob);
            let rec = NFAT_HEADER_BYTES + idx * NFAT_RECORD_BYTES;
            out[rec..rec + 4].copy_from_slice(&isa.wire_id().to_le_bytes());
            out[rec + 8..rec + 16].copy_from_slice(&(off as u64).to_le_bytes());
            out[rec + 16..rec + 24].copy_from_slice(&(blob.len() as u64).to_le_bytes());
            let b3 = *blake3::hash(blob).as_bytes();
            out[rec + 32..rec + 64].copy_from_slice(&b3);
        }
        out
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
        assert!(entry_count >= 1);
        let spec_id = [0xA5u8; 32];
        let contract_id = [0xC1u8; 32];
        let abi_id = [0xABu8; 32];
        let metadata = b"{\"schema\":\"fleet-tcb-npkg-v3/v1\",\"fixture\":true}";

        // Build exec_text and symbol descriptors. If entry_count >= 2, include both x86_64-avx2
        // and aarch64-neon; if entry_count == 1, include x86_64-avx2.
        let x86_count = if entry_count == 1 { 1 } else { entry_count.div_ceil(2) };
        let a64_count = entry_count - x86_count;

        let mut exec_text: Vec<u8> = Vec::new();
        let mut x86_concat: Vec<u8> = Vec::new();
        let mut a64_concat: Vec<u8> = Vec::new();
        struct SymSpec {
            name: String,
            isa: IsaProfile,
            isa_str: &'static str,
            off: u32,
            sz: u32,
            stack: u32,
            nld1: Vec<u8>,
        }
        let mut sym_specs: Vec<SymSpec> = Vec::with_capacity(entry_count as usize);

        for i in 0..x86_count {
            let code = [0xB8u8, (i & 0xFF) as u8, 0x00, 0x00, 0x00, 0xC3]; // mov eax, i; ret
            let off = u32::try_from(exec_text.len()).unwrap();
            exec_text.extend_from_slice(&code);
            x86_concat.extend_from_slice(&code);
            sym_specs.push(SymSpec {
                name: alloc::format!("kernel_{i}"),
                isa: IsaProfile::X86_64Avx2,
                isa_str: "x86_64-avx2",
                off,
                sz: u32::try_from(code.len()).unwrap(),
                stack: 64,
                nld1: build_valid_nld1_blob(0x10, i),
            });
        }
        if a64_count > 0 {
            let aligned = align_up(exec_text.len(), 4);
            exec_text.resize(aligned, 0);
            for i in 0..a64_count {
                let code = [0x00u8, 0x00, 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6]; // mov x0, #0; ret
                let off = u32::try_from(exec_text.len()).unwrap();
                exec_text.extend_from_slice(&code);
                a64_concat.extend_from_slice(&code);
                sym_specs.push(SymSpec {
                    name: alloc::format!("kernel_{i}"),
                    isa: IsaProfile::Aarch64Neon,
                    isa_str: "aarch64-neon",
                    off,
                    sz: u32::try_from(code.len()).unwrap(),
                    stack: 64,
                    nld1: build_valid_nld1_blob(0x20, i),
                });
            }
        }

        let x86_elf = build_wx_elf64_carrier(ET_DYN, EM_X86_64, &x86_concat);
        let payload = if a64_count > 0 {
            let a64_elf = build_wx_elf64_carrier(ET_DYN, EM_AARCH64, &a64_concat);
            build_nfat_payload(&[
                (IsaProfile::X86_64Avx2, x86_elf.as_slice()),
                (IsaProfile::Aarch64Neon, a64_elf.as_slice()),
            ])
        } else {
            build_nfat_payload(&[(IsaProfile::X86_64Avx2, x86_elf.as_slice())])
        };

        // Symtab (128 B/entry)
        let mut symtab = vec![0u8; sym_specs.len() * (NPKG_SYMTAB_ENTRY_BYTES as usize)];
        for (idx, sym) in sym_specs.iter().enumerate() {
            let base = idx * (NPKG_SYMTAB_ENTRY_BYTES as usize);
            write_nul_padded(&mut symtab[base..base + NPKG_SYM_NAME_MAX], &sym.name);
            symtab[base + 64..base + 68].copy_from_slice(&sym.off.to_le_bytes());
            symtab[base + 68..base + 72].copy_from_slice(&sym.sz.to_le_bytes());
            symtab[base + 72..base + 76].copy_from_slice(&sym.stack.to_le_bytes());
            write_nul_padded(&mut symtab[base + 80..base + 128], sym.isa_str);
        }

        // Proof table: 16 B NPTB header + 256 B/entry + 8B-aligned NLD1 blobs
        let pt_dir_end = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + sym_specs.len() * (NPKG_PROOF_ENTRY_BYTES as usize);
        let mut proof_table = vec![0u8; pt_dir_end];
        proof_table[0..8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        proof_table[8..12].copy_from_slice(&entry_count.to_le_bytes());
        for (idx, sym) in sym_specs.iter().enumerate() {
            let nld1_off = align_up(proof_table.len(), NPKG_PROOF_ALIGN_8 as usize);
            proof_table.resize(nld1_off, 0);
            proof_table.extend_from_slice(&sym.nld1);

            let e = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + idx * (NPKG_PROOF_ENTRY_BYTES as usize);
            let sym_rx = &exec_text[(sym.off as usize)..(sym.off as usize) + (sym.sz as usize)];
            let sym_rx_b3 = *blake3::hash(sym_rx).as_bytes();
            let nld1_b3 = *blake3::hash(&sym.nld1).as_bytes();
            proof_table[e..e + 32].copy_from_slice(&spec_id);
            proof_table[e + 32..e + 64].copy_from_slice(&contract_id);
            proof_table[e + 64..e + 96].copy_from_slice(&abi_id);
            proof_table[e + 96..e + 128].copy_from_slice(&sym_rx_b3);
            proof_table[e + 128..e + 160].copy_from_slice(&nld1_b3);
            proof_table[e + 160..e + 168].copy_from_slice(&(nld1_off as u64).to_le_bytes());
            proof_table[e + 168..e + 176].copy_from_slice(&(sym.nld1.len() as u64).to_le_bytes());
            proof_table[e + 176..e + 180].copy_from_slice(&sym.stack.to_le_bytes());
            proof_table[e + 180..e + 184].copy_from_slice(&sym.isa.wire_id().to_le_bytes());
            proof_table[e + 184..e + 188].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());
            let target_root = alloc::format!("Noble.Fleet.{}.refines", sym.name);
            write_nul_padded(&mut proof_table[e + 192..e + 256], &target_root);
        }

        // Assemble container with zero gaps and 4096-byte page alignment for exec_text & payload:
        // [0..576) header_v3 | proof_table (at 576) | symtab | metadata | exec_text (4096-aligned) |
        // payload (4096-aligned)
        let mut buf = vec![0u8; NPKG_V3_HEADER_BYTES];
        let pt_off = buf.len();
        buf.extend_from_slice(&proof_table);
        let symtab_off = align_up(buf.len(), 8);
        buf.resize(symtab_off, 0);
        buf.extend_from_slice(&symtab);
        let metadata_off = align_up(buf.len(), 8);
        buf.resize(metadata_off, 0);
        buf.extend_from_slice(metadata);
        let exec_text_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(exec_text_off, 0);
        buf.extend_from_slice(&exec_text);
        let payload_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(payload_off, 0);
        buf.extend_from_slice(&payload);
        let total_len = buf.len();

        let empty_b3 = *blake3::hash(&[]).as_bytes();
        let symtab_b3 = *blake3::hash(&symtab).as_bytes();
        let metadata_b3 = *blake3::hash(metadata).as_bytes();
        let payload_b3 = *blake3::hash(&payload).as_bytes();
        let exec_text_b3 = *blake3::hash(&exec_text).as_bytes();

        buf[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        buf[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_DYN | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        buf[12..16].copy_from_slice(&flags.to_le_bytes());
        buf[16..48].copy_from_slice(&spec_id);
        buf[48..80].copy_from_slice(&contract_id);
        buf[80..112].copy_from_slice(&abi_id);
        buf[112..144].copy_from_slice(&payload_b3); // artifact_blake3 == payload_blake3
        buf[144..152].copy_from_slice(&(symtab_off as u64).to_le_bytes());
        buf[152..156].copy_from_slice(&entry_count.to_le_bytes());
        buf[156..160].copy_from_slice(&NPKG_SYMTAB_ENTRY_BYTES.to_le_bytes());
        buf[160..168].copy_from_slice(&(metadata_off as u64).to_le_bytes());
        buf[168..176].copy_from_slice(&(metadata.len() as u64).to_le_bytes());
        buf[176..184].copy_from_slice(&(payload_off as u64).to_le_bytes());
        buf[184..192].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf[192..200].copy_from_slice(&(exec_text_off as u64).to_le_bytes());
        buf[200..208].copy_from_slice(&(exec_text.len() as u64).to_le_bytes());
        buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());
        buf[256..288].copy_from_slice(&symtab_b3);
        buf[288..320].copy_from_slice(&metadata_b3);
        buf[320..352].copy_from_slice(&payload_b3);
        buf[352..384].copy_from_slice(&exec_text_b3);
        buf[384..416].copy_from_slice(&empty_b3);
        buf[416..448].copy_from_slice(&empty_b3);

        // Extension header [512..576)
        buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        buf[520..528].copy_from_slice(&(proof_table.len() as u64).to_le_bytes());
        buf[528..532].copy_from_slice(&entry_count.to_le_bytes());
        buf[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        buf[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());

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

        let mantle_req = valid_seal_request(Some("/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin/bin/jq"));
        let mantle_verdict = evaluate_mantle_seal(&mantle_req).unwrap();
        assert_eq!(mantle_verdict.symlink_class, SymlinkClass::MantleStore);
        assert_eq!(mantle_verdict.symlink_class.wire_code(), 3);
        assert_eq!(
            evaluate_mantle_seal(&valid_seal_request(Some("/mantle/store/"))),
            Err(SealRejectReason::SymlinkEscape)
        );
        assert_eq!(
            evaluate_mantle_seal(&valid_seal_request(Some("/mantle/store/.hidden"))),
            Err(SealRejectReason::SymlinkEscape)
        );
        assert!(matches!(
            evaluate_mantle_seal(&valid_seal_request(Some("/mantle/store/../etc/passwd"))),
            Err(SealRejectReason::PathTraversal { .. })
        ));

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
            "/nix/store/.",
            "/nix/store//",
            "/nix/store/./",
            "/nix/store/./foo",
            "/nix/store/.hidden",
            "/nix/store//foo",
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
            ("/nix/store/abc/../etc/passwd", 15usize),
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
        assert_eq!(summary.contract_id, [0xC1u8; 32]);
        assert_eq!(summary.abi_id, [0xABu8; 32]);
        assert_eq!(summary.version, NPKG_VERSION_V3);
        assert_ne!(summary.flags & FLAG_FAT_MULTI_ISA, 0);
        assert_ne!(summary.flags & FLAG_HAS_PROOF_TABLE, 0);
        assert_eq!(summary.verification_depth, NPKG_V3_DEPTH_SPEC_VERIFIED);
        assert_eq!(summary.proof_table_off, NPKG_V3_HEADER_BYTES as u64);
        assert_eq!(summary.proof_entry_count, 2);
        assert_eq!(summary.symtab_count, 2);
        assert_eq!(summary.nfat_slice_count, 2);
        assert!(summary.has_x86_64_slice);
        assert!(summary.has_aarch64_slice);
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

    #[test]
    fn npkg_v3_ca_envelope_rejects_header_only_zeroed_nptb_entries() {
        // Construct the exact legacy header-only fake container: valid 576 B header + 16 B NPTB
        // header + zeroed 256 B entry slots and zeroed payload/symtab/exec_text.
        let entry_count = 2u32;
        let pt_off = NPKG_V3_HEADER_BYTES;
        let pt_len =
            (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + (entry_count as usize) * (NPKG_PROOF_ENTRY_BYTES as usize) + 96;
        let total_len = pt_off + pt_len;
        let mut fake = vec![0u8; total_len];

        fake[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        fake[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_EXEC | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        fake[12..16].copy_from_slice(&flags.to_le_bytes());
        fake[16..48].copy_from_slice(&[0xA5u8; 32]);
        fake[112..144].copy_from_slice(&[0x5Au8; 32]);
        fake[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());

        fake[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        fake[520..528].copy_from_slice(&(pt_len as u64).to_le_bytes());
        fake[528..532].copy_from_slice(&entry_count.to_le_bytes());
        fake[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        fake[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());

        fake[pt_off..pt_off + 8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        fake[pt_off + 8..pt_off + 12].copy_from_slice(&entry_count.to_le_bytes());

        seal_npkg_v3_header_hashes(&mut fake);
        let fake_b3 = *blake3::hash(&fake).as_bytes();
        assert!(
            verify_npkg_v3_ca_envelope(&fake, &fake_b3).is_err(),
            "header-only .npkg v3 with zeroed NPTB entries MUST be rejected",
        );
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_split_brain_exec_text_vs_elf64_pf_x() {
        let (mut buf, _) = build_valid_fat_npkg_v3(2);
        let payload_off = usize::try_from(u64::from_le_bytes(buf[176..184].try_into().unwrap())).unwrap();
        let payload_len = usize::try_from(u64::from_le_bytes(buf[184..192].try_into().unwrap())).unwrap();

        // Locate slice 0 (x86_64 ELF64) inside NFAT payload and flip 1 machine-code byte at
        // ELF64 text offset 0x1000 while re-sealing NFAT slice hash, payload hash, artifact_blake3,
        // and header hashes so ONLY exec_text != ELF64 PF_X diverges.
        let rec0 = payload_off + NFAT_HEADER_BYTES;
        let slice0_off = usize::try_from(u64::from_le_bytes(buf[rec0 + 8..rec0 + 16].try_into().unwrap())).unwrap();
        let slice0_len = usize::try_from(u64::from_le_bytes(buf[rec0 + 16..rec0 + 24].try_into().unwrap())).unwrap();
        buf[payload_off + slice0_off + 0x1000] ^= 0xFF;

        let new_slice0_b3 =
            *blake3::hash(&buf[payload_off + slice0_off..payload_off + slice0_off + slice0_len]).as_bytes();
        buf[rec0 + 32..rec0 + 64].copy_from_slice(&new_slice0_b3);
        let new_payload_b3 = *blake3::hash(&buf[payload_off..payload_off + payload_len]).as_bytes();
        buf[112..144].copy_from_slice(&new_payload_b3);
        buf[320..352].copy_from_slice(&new_payload_b3);
        seal_npkg_v3_header_hashes(&mut buf);
        let outer_b3 = *blake3::hash(&buf).as_bytes();

        assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::ExecTextElfBindingMismatch),);
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_dummy_all_zero_nld1_blobs() {
        // Case 1: 104-byte NLD1 blob with valid NLD1 magic/version/flags and valid hashes,
        // but all-zero payload bytes.
        let (mut buf, _) = build_valid_fat_npkg_v3(2);
        let pt_off = usize::try_from(u64::from_le_bytes(buf[512..520].try_into().unwrap())).unwrap();
        let e0 = pt_off + (NPKG_PROOF_TABLE_HEADER_BYTES as usize);
        let nld1_off = usize::try_from(u64::from_le_bytes(buf[e0 + 160..e0 + 168].try_into().unwrap())).unwrap();
        let nld1_len = usize::try_from(u64::from_le_bytes(buf[e0 + 168..e0 + 176].try_into().unwrap())).unwrap();
        let abs_nld1 = pt_off + nld1_off;

        buf[abs_nld1 + NLD1_HEADER_BYTES..abs_nld1 + nld1_len].fill(0);
        let hdr_prefix: [u8; NLD1_HEADER_PREFIX_BYTES] =
            buf[abs_nld1..abs_nld1 + NLD1_HEADER_PREFIX_BYTES].try_into().unwrap();
        let zero_payload_b3 =
            compute_nld1_payload_blake3(&hdr_prefix, &buf[abs_nld1 + NLD1_HEADER_BYTES..abs_nld1 + nld1_len]);
        buf[abs_nld1 + NLD1_HEADER_PREFIX_BYTES..abs_nld1 + NLD1_HEADER_BYTES].copy_from_slice(&zero_payload_b3);
        let new_nld1_b3 = *blake3::hash(&buf[abs_nld1..abs_nld1 + nld1_len]).as_bytes();
        buf[e0 + 128..e0 + 160].copy_from_slice(&new_nld1_b3);
        seal_npkg_v3_header_hashes(&mut buf);
        let outer_b3 = *blake3::hash(&buf).as_bytes();

        assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::Nld1BlobInvalid));

        // Case 2: 96-byte dummy zero-filled NLD1 blob (header-only, empty payload).
        let (mut buf96, _) = build_valid_fat_npkg_v3(2);
        let pt_off = usize::try_from(u64::from_le_bytes(buf96[512..520].try_into().unwrap())).unwrap();
        let e0 = pt_off + (NPKG_PROOF_TABLE_HEADER_BYTES as usize);
        let nld1_off = usize::try_from(u64::from_le_bytes(buf96[e0 + 160..e0 + 168].try_into().unwrap())).unwrap();
        let nld1_len = usize::try_from(u64::from_le_bytes(buf96[e0 + 168..e0 + 176].try_into().unwrap())).unwrap();
        let abs_nld1 = pt_off + nld1_off;
        buf96[abs_nld1..abs_nld1 + nld1_len].fill(0);
        buf96[abs_nld1..abs_nld1 + 4].copy_from_slice(&NLD1_MAGIC);
        buf96[abs_nld1 + 4..abs_nld1 + 6].copy_from_slice(&NLD1_VERSION.to_le_bytes());
        buf96[e0 + 168..e0 + 176].copy_from_slice(&(NLD1_HEADER_BYTES as u64).to_le_bytes());
        let b3_96 = *blake3::hash(&buf96[abs_nld1..abs_nld1 + NLD1_HEADER_BYTES]).as_bytes();
        buf96[e0 + 128..e0 + 160].copy_from_slice(&b3_96);
        seal_npkg_v3_header_hashes(&mut buf96);
        let outer_b3_96 = *blake3::hash(&buf96).as_bytes();

        assert_eq!(verify_npkg_v3_ca_envelope(&buf96, &outer_b3_96), Err(SealRejectReason::Nld1BlobInvalid));
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_elf64_wx_forbidden_phdrs_artifact_digest_and_bad_symtab() {
        // 1. W^X violation (PF_W | PF_X on PT_LOAD)
        {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            let payload_off = usize::try_from(u64::from_le_bytes(buf[176..184].try_into().unwrap())).unwrap();
            let payload_len = usize::try_from(u64::from_le_bytes(buf[184..192].try_into().unwrap())).unwrap();
            let rec0 = payload_off + NFAT_HEADER_BYTES;
            let s0_off = usize::try_from(u64::from_le_bytes(buf[rec0 + 8..rec0 + 16].try_into().unwrap())).unwrap();
            let s0_len = usize::try_from(u64::from_le_bytes(buf[rec0 + 16..rec0 + 24].try_into().unwrap())).unwrap();
            let p0 = payload_off + s0_off + 64;
            buf[p0 + 4..p0 + 8].copy_from_slice(&(4u32 | PF_W | PF_X).to_le_bytes());
            let s0_b3 = *blake3::hash(&buf[payload_off + s0_off..payload_off + s0_off + s0_len]).as_bytes();
            buf[rec0 + 32..rec0 + 64].copy_from_slice(&s0_b3);
            let p_b3 = *blake3::hash(&buf[payload_off..payload_off + payload_len]).as_bytes();
            buf[112..144].copy_from_slice(&p_b3);
            buf[320..352].copy_from_slice(&p_b3);
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::Elf64SliceInvalid));
        }

        // 2. Forbidden PT_INTERP / PT_TLS / PT_DYNAMIC phdr
        for forbidden_phdr in [PT_INTERP, PT_TLS, PT_DYNAMIC] {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            let payload_off = usize::try_from(u64::from_le_bytes(buf[176..184].try_into().unwrap())).unwrap();
            let payload_len = usize::try_from(u64::from_le_bytes(buf[184..192].try_into().unwrap())).unwrap();
            let rec0 = payload_off + NFAT_HEADER_BYTES;
            let s0_off = usize::try_from(u64::from_le_bytes(buf[rec0 + 8..rec0 + 16].try_into().unwrap())).unwrap();
            let s0_len = usize::try_from(u64::from_le_bytes(buf[rec0 + 16..rec0 + 24].try_into().unwrap())).unwrap();
            // Overwrite PHDR 1 (PT_GNU_STACK) with forbidden phdr type
            let p1 = payload_off + s0_off + 120;
            buf[p1..p1 + 4].copy_from_slice(&forbidden_phdr.to_le_bytes());
            let s0_b3 = *blake3::hash(&buf[payload_off + s0_off..payload_off + s0_off + s0_len]).as_bytes();
            buf[rec0 + 32..rec0 + 64].copy_from_slice(&s0_b3);
            let p_b3 = *blake3::hash(&buf[payload_off..payload_off + payload_len]).as_bytes();
            buf[112..144].copy_from_slice(&p_b3);
            buf[320..352].copy_from_slice(&p_b3);
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::Elf64SliceInvalid));
        }

        // 3. artifact_blake3 disagrees with payload_blake3
        {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            buf[112] ^= 0xFF;
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::SectionDigestMismatch));
        }

        // 4. Invalid UTF-8 symbol name in symtab
        {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            let sym_off = usize::try_from(u64::from_le_bytes(buf[144..152].try_into().unwrap())).unwrap();
            let sym_len = 2 * (NPKG_SYMTAB_ENTRY_BYTES as usize);
            buf[sym_off] = 0xFF;
            let sym_b3 = *blake3::hash(&buf[sym_off..sym_off + sym_len]).as_bytes();
            buf[256..288].copy_from_slice(&sym_b3);
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::SymtabInvalid));
        }
    }

    #[test]
    fn npkg_v3_ca_envelope_rejects_elf64_pf_x_memsz_gt_filesz_and_multiple_pf_x_segments() {
        // 1. PT_LOAD(PF_X) with p_memsz > p_filesz maps unverified executable zero pages and MUST be
        //    rejected with Elf64SliceInvalid.
        {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            let payload_off = usize::try_from(u64::from_le_bytes(buf[176..184].try_into().unwrap())).unwrap();
            let payload_len = usize::try_from(u64::from_le_bytes(buf[184..192].try_into().unwrap())).unwrap();
            let rec0 = payload_off + NFAT_HEADER_BYTES;
            let s0_off = usize::try_from(u64::from_le_bytes(buf[rec0 + 8..rec0 + 16].try_into().unwrap())).unwrap();
            let s0_len = usize::try_from(u64::from_le_bytes(buf[rec0 + 16..rec0 + 24].try_into().unwrap())).unwrap();
            let p0 = payload_off + s0_off + 64;
            let filesz = u64::from_le_bytes(buf[p0 + 32..p0 + 40].try_into().unwrap());
            let inflated_memsz = filesz + NPKG_PAGE_SIZE;
            buf[p0 + 40..p0 + 48].copy_from_slice(&inflated_memsz.to_le_bytes());

            let s0_b3 = *blake3::hash(&buf[payload_off + s0_off..payload_off + s0_off + s0_len]).as_bytes();
            buf[rec0 + 32..rec0 + 64].copy_from_slice(&s0_b3);
            let p_b3 = *blake3::hash(&buf[payload_off..payload_off + payload_len]).as_bytes();
            buf[112..144].copy_from_slice(&p_b3);
            buf[320..352].copy_from_slice(&p_b3);
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::Elf64SliceInvalid));
        }

        // 2. Multiple PT_LOAD(PF_X) segments MUST be rejected with Elf64SliceInvalid.
        {
            let (mut buf, _) = build_valid_fat_npkg_v3(2);
            let payload_off = usize::try_from(u64::from_le_bytes(buf[176..184].try_into().unwrap())).unwrap();
            let payload_len = usize::try_from(u64::from_le_bytes(buf[184..192].try_into().unwrap())).unwrap();
            let rec0 = payload_off + NFAT_HEADER_BYTES;
            let s0_off = usize::try_from(u64::from_le_bytes(buf[rec0 + 8..rec0 + 16].try_into().unwrap())).unwrap();
            let s0_len = usize::try_from(u64::from_le_bytes(buf[rec0 + 16..rec0 + 24].try_into().unwrap())).unwrap();
            let p0 = payload_off + s0_off + 64;
            let p1 = payload_off + s0_off + 120;
            let filesz = u64::from_le_bytes(buf[p0 + 32..p0 + 40].try_into().unwrap());
            // Split the single PF_X segment into two non-overlapping PT_LOAD(PF_X) segments.
            buf[p0 + 32..p0 + 40].copy_from_slice(&3u64.to_le_bytes());
            buf[p0 + 40..p0 + 48].copy_from_slice(&3u64.to_le_bytes());
            buf[p1..p1 + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            buf[p1 + 4..p1 + 8].copy_from_slice(&(4u32 | PF_X).to_le_bytes());
            buf[p1 + 8..p1 + 16].copy_from_slice(&0x1003u64.to_le_bytes());
            buf[p1 + 16..p1 + 24].copy_from_slice(&0x2003u64.to_le_bytes());
            buf[p1 + 24..p1 + 32].copy_from_slice(&0x2003u64.to_le_bytes());
            let rem = filesz - 3;
            buf[p1 + 32..p1 + 40].copy_from_slice(&rem.to_le_bytes());
            buf[p1 + 40..p1 + 48].copy_from_slice(&rem.to_le_bytes());
            buf[p1 + 48..p1 + 56].copy_from_slice(&NPKG_PAGE_SIZE.to_le_bytes());

            let s0_b3 = *blake3::hash(&buf[payload_off + s0_off..payload_off + s0_off + s0_len]).as_bytes();
            buf[rec0 + 32..rec0 + 64].copy_from_slice(&s0_b3);
            let p_b3 = *blake3::hash(&buf[payload_off..payload_off + payload_len]).as_bytes();
            buf[112..144].copy_from_slice(&p_b3);
            buf[320..352].copy_from_slice(&p_b3);
            seal_npkg_v3_header_hashes(&mut buf);
            let outer_b3 = *blake3::hash(&buf).as_bytes();
            assert_eq!(verify_npkg_v3_ca_envelope(&buf, &outer_b3), Err(SealRejectReason::Elf64SliceInvalid));
        }
    }

    fn build_fat_npkg_v3_with_trailing_pf_x_padding(x86_trailing: &[u8], a64_trailing: &[u8]) -> (Vec<u8>, [u8; 32]) {
        let spec_id = [0xA5u8; 32];
        let contract_id = [0xC1u8; 32];
        let abi_id = [0xABu8; 32];
        let metadata = b"{\"schema\":\"fleet-tcb-npkg-v3/v1\",\"trailing_padding\":true}";

        let x86_code = [0xB8u8, 0x2A, 0x00, 0x00, 0x00, 0xC3];
        let mut x86_pf_x = Vec::from(x86_code);
        x86_pf_x.extend_from_slice(x86_trailing);

        let a64_code = [0x00u8, 0x00, 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6];
        let mut a64_pf_x = Vec::from(a64_code);
        a64_pf_x.extend_from_slice(a64_trailing);

        // Mirror `noble-pack fat-pack-v3`: copy full PF_X slice (including trailing alignment
        // padding) into `exec_text` and align the next ISA slice to 4 bytes with zero fill.
        let mut exec_text = x86_pf_x.clone();
        let a64_off = align_up(exec_text.len(), 4);
        exec_text.resize(a64_off, 0);
        exec_text.extend_from_slice(&a64_pf_x);

        let x86_elf = build_wx_elf64_carrier(ET_DYN, EM_X86_64, &x86_pf_x);
        let a64_elf = build_wx_elf64_carrier(ET_DYN, EM_AARCH64, &a64_pf_x);
        let payload = build_nfat_payload(&[
            (IsaProfile::X86_64Avx2, x86_elf.as_slice()),
            (IsaProfile::Aarch64Neon, a64_elf.as_slice()),
        ]);

        let syms = [
            (
                "kernel_0",
                IsaProfile::X86_64Avx2,
                "x86_64-avx2",
                0u32,
                u32::try_from(x86_code.len()).unwrap(),
                build_valid_nld1_blob(0x10, 0),
            ),
            (
                "kernel_0",
                IsaProfile::Aarch64Neon,
                "aarch64-neon",
                u32::try_from(a64_off).unwrap(),
                u32::try_from(a64_code.len()).unwrap(),
                build_valid_nld1_blob(0x20, 0),
            ),
        ];

        let mut symtab = vec![0u8; syms.len() * (NPKG_SYMTAB_ENTRY_BYTES as usize)];
        for (idx, (name, _, isa_str, off, sz, _)) in syms.iter().enumerate() {
            let base = idx * (NPKG_SYMTAB_ENTRY_BYTES as usize);
            write_nul_padded(&mut symtab[base..base + NPKG_SYM_NAME_MAX], name);
            symtab[base + 64..base + 68].copy_from_slice(&off.to_le_bytes());
            symtab[base + 68..base + 72].copy_from_slice(&sz.to_le_bytes());
            symtab[base + 72..base + 76].copy_from_slice(&64u32.to_le_bytes());
            write_nul_padded(&mut symtab[base + 80..base + 128], isa_str);
        }

        let entry_count = u32::try_from(syms.len()).unwrap();
        let pt_dir_end = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + syms.len() * (NPKG_PROOF_ENTRY_BYTES as usize);
        let mut proof_table = vec![0u8; pt_dir_end];
        proof_table[0..8].copy_from_slice(&NPKG_PROOF_TABLE_MAGIC);
        proof_table[8..12].copy_from_slice(&entry_count.to_le_bytes());
        for (idx, (name, isa, _, off, sz, nld1)) in syms.iter().enumerate() {
            let nld1_off = align_up(proof_table.len(), NPKG_PROOF_ALIGN_8 as usize);
            proof_table.resize(nld1_off, 0);
            proof_table.extend_from_slice(nld1);
            let e = (NPKG_PROOF_TABLE_HEADER_BYTES as usize) + idx * (NPKG_PROOF_ENTRY_BYTES as usize);
            let sym_rx = &exec_text[(*off as usize)..(*off as usize) + (*sz as usize)];
            let sym_rx_b3 = *blake3::hash(sym_rx).as_bytes();
            let nld1_b3 = *blake3::hash(nld1).as_bytes();
            proof_table[e..e + 32].copy_from_slice(&spec_id);
            proof_table[e + 32..e + 64].copy_from_slice(&contract_id);
            proof_table[e + 64..e + 96].copy_from_slice(&abi_id);
            proof_table[e + 96..e + 128].copy_from_slice(&sym_rx_b3);
            proof_table[e + 128..e + 160].copy_from_slice(&nld1_b3);
            proof_table[e + 160..e + 168].copy_from_slice(&(nld1_off as u64).to_le_bytes());
            proof_table[e + 168..e + 176].copy_from_slice(&(nld1.len() as u64).to_le_bytes());
            proof_table[e + 176..e + 180].copy_from_slice(&64u32.to_le_bytes());
            proof_table[e + 180..e + 184].copy_from_slice(&isa.wire_id().to_le_bytes());
            proof_table[e + 184..e + 188].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());
            let target_root = alloc::format!("Noble.Fleet.{name}.refines");
            write_nul_padded(&mut proof_table[e + 192..e + 256], &target_root);
        }

        let mut buf = vec![0u8; NPKG_V3_HEADER_BYTES];
        let pt_off = buf.len();
        buf.extend_from_slice(&proof_table);
        let symtab_off = align_up(buf.len(), 8);
        buf.resize(symtab_off, 0);
        buf.extend_from_slice(&symtab);
        let metadata_off = align_up(buf.len(), 8);
        buf.resize(metadata_off, 0);
        buf.extend_from_slice(metadata);
        let exec_text_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(exec_text_off, 0);
        buf.extend_from_slice(&exec_text);
        let payload_off = align_up(buf.len(), NPKG_PAGE_SIZE as usize);
        buf.resize(payload_off, 0);
        buf.extend_from_slice(&payload);
        let total_len = buf.len();

        let empty_b3 = *blake3::hash(&[]).as_bytes();
        let symtab_b3 = *blake3::hash(&symtab).as_bytes();
        let metadata_b3 = *blake3::hash(metadata).as_bytes();
        let payload_b3 = *blake3::hash(&payload).as_bytes();
        let exec_text_b3 = *blake3::hash(&exec_text).as_bytes();

        buf[0..8].copy_from_slice(&NPKG_MAGIC_V3);
        buf[8..12].copy_from_slice(&NPKG_VERSION_V3.to_le_bytes());
        let flags = FLAG_HAS_EXEC_TEXT | FLAG_ELF_DYN | FLAG_FAT_MULTI_ISA | FLAG_HAS_PROOF_TABLE;
        buf[12..16].copy_from_slice(&flags.to_le_bytes());
        buf[16..48].copy_from_slice(&spec_id);
        buf[48..80].copy_from_slice(&contract_id);
        buf[80..112].copy_from_slice(&abi_id);
        buf[112..144].copy_from_slice(&payload_b3);
        buf[144..152].copy_from_slice(&(symtab_off as u64).to_le_bytes());
        buf[152..156].copy_from_slice(&entry_count.to_le_bytes());
        buf[156..160].copy_from_slice(&NPKG_SYMTAB_ENTRY_BYTES.to_le_bytes());
        buf[160..168].copy_from_slice(&(metadata_off as u64).to_le_bytes());
        buf[168..176].copy_from_slice(&(metadata.len() as u64).to_le_bytes());
        buf[176..184].copy_from_slice(&(payload_off as u64).to_le_bytes());
        buf[184..192].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf[192..200].copy_from_slice(&(exec_text_off as u64).to_le_bytes());
        buf[200..208].copy_from_slice(&(exec_text.len() as u64).to_le_bytes());
        buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());
        buf[256..288].copy_from_slice(&symtab_b3);
        buf[288..320].copy_from_slice(&metadata_b3);
        buf[320..352].copy_from_slice(&payload_b3);
        buf[352..384].copy_from_slice(&exec_text_b3);
        buf[384..416].copy_from_slice(&empty_b3);
        buf[416..448].copy_from_slice(&empty_b3);

        buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
        buf[520..528].copy_from_slice(&(proof_table.len() as u64).to_le_bytes());
        buf[528..532].copy_from_slice(&entry_count.to_le_bytes());
        buf[532..536].copy_from_slice(&NPKG_PROOF_ENTRY_BYTES.to_le_bytes());
        buf[536..540].copy_from_slice(&NPKG_V3_DEPTH_SPEC_VERIFIED.to_le_bytes());

        seal_npkg_v3_header_hashes(&mut buf);
        let digest = *blake3::hash(&buf).as_bytes();
        (buf, digest)
    }

    #[test]
    fn npkg_v3_ca_envelope_accepts_trailing_inert_pf_x_alignment_padding_and_rejects_non_inert_trailing_bytes() {
        // Positive: noble-pack fat-pack-v3 slices with trailing inert alignment padding in both
        // x86_64 (0x90/0xCC/0x00) and aarch64 (AARCH64_NOP_LE + 0x00000000) MUST be accepted.
        let (valid_padded, valid_b3) = build_fat_npkg_v3_with_trailing_pf_x_padding(&[0x90, 0xCC, 0x00, 0x00], &[
            0x1f, 0x20, 0x03, 0xd5, 0x00, 0x00, 0x00, 0x00,
        ]);
        let summary = verify_npkg_v3_ca_envelope(&valid_padded, &valid_b3)
            .expect("valid fat-pack-v3 with trailing inert alignment padding must be accepted");
        assert!(summary.has_x86_64_slice);
        assert!(summary.has_aarch64_slice);
        assert_eq!(summary.proof_entry_count, 2);

        // Negative 1: trailing non-inert x86_64 instruction (0xEB = JMP rel8) MUST be rejected.
        let (bad_x86, bad_x86_b3) = build_fat_npkg_v3_with_trailing_pf_x_padding(&[0xEB, 0xFE], &[]);
        assert_eq!(verify_npkg_v3_ca_envelope(&bad_x86, &bad_x86_b3), Err(SealRejectReason::SymtabInvalid));

        // Negative 2: trailing non-inert aarch64 instruction (ret) MUST be rejected.
        let (bad_a64, bad_a64_b3) = build_fat_npkg_v3_with_trailing_pf_x_padding(&[], &[0xC0, 0x03, 0x5F, 0xD6]);
        assert_eq!(verify_npkg_v3_ca_envelope(&bad_a64, &bad_a64_b3), Err(SealRejectReason::SymtabInvalid));
    }
}
