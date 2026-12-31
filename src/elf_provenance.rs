//! Pure-Rust ELF64 `.note.mantle.provenance` stamper, verifier, and sealed witness.
//!
//! Appends both:
//! 1. A standard ELF64 note block (`Elf64_Nhdr`, owner `"MANTLE\0"`, type `0x4d4e544c`, 4-byte
//!    aligned canonical JSON [`MantleProvenanceNote`]), and
//! 2. A fixed 128-byte EOF trailer (`MANTLEPROV01`) so the Linux 7.3+ sleepable BPF-LSM
//!    `bprm_check_security` gate (`mantle_provenance_lsm.bpf.c`) can inspect provenance metadata in
//!    O(1) bounded BPF instructions via `bpf_dynptr_from_file()`.
//!
//! The [`VerifiedProvenanceElf`] witness cannot be forged outside this module:
//! all fields are private, it implements neither `Clone`, `Copy`, nor `Default`,
//! and it is constructed exclusively by [`verify_elf_provenance`].

use std::fmt;

use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;
use subtle::ConstantTimeEq;

/// Schema version tag for canonical JSON provenance payloads.
pub const PROVENANCE_SCHEMA_V1: &str = "mantle.elf-provenance.v1";

/// Conventional ELF64 note section name for Mantle provenance metadata.
pub const ELF_NOTE_SECTION_NAME: &str = ".note.mantle.provenance";

/// ELF64 note owner bytes (`"MANTLE\0"`), 7 bytes including NUL terminator.
pub const ELF_NOTE_OWNER: &[u8; 7] = b"MANTLE\0";

/// 4-byte aligned ELF64 note owner bytes (`"MANTLE\0\0"`).
const ELF_NOTE_OWNER_PADDED: &[u8; 8] = b"MANTLE\0\0";

/// ELF64 note type (`"MNTL"` = `0x4d4e544c`).
pub const ELF_NOTE_TYPE_MANTLE: u32 = 0x4d4e_544c;

/// Fixed 12-byte magic prefix of the O(1) EOF provenance trailer.
pub const TRAILER_MAGIC: &[u8; 12] = b"MANTLEPROV01";

/// Fixed byte length of the O(1) EOF trailer read by the BPF-LSM gate.
///
/// Layout (128 bytes total, little-endian):
/// - `[0..12]`:   magic `"MANTLEPROV01"` (12 bytes)
/// - `[12..16]`:  `payload_len` (`u32` LE — byte length of the ELF64 note block before trailer)
/// - `[16..48]`:  raw 32-byte BLAKE3 digest of ELF code excluding appended note & trailer
/// - `[48..112]`: raw 64-byte Ed25519 signature
/// - `[112..128]`: NUL-padded ASCII hardware attestation kind (`"tpm2"`, `"apple_m1n1"`,
///   `"sw_ephemeral"`)
pub const TRAILER_SIZE_BYTES: usize = 128;

/// Minimum size of a valid ELF64 header.
pub const ELF64_HEADER_SIZE_BYTES: usize = 64;

/// Maximum accepted ELF64 provenance note block size (64 KiB).
pub const MAX_NOTE_PAYLOAD_BYTES: usize = 64 * 1024;

const ELF_NHDR_SIZE_BYTES: usize = 12;
const ELF_NOTE_MIN_BYTES: usize = ELF_NHDR_SIZE_BYTES + ELF_NOTE_OWNER_PADDED.len();
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

const HW_KIND_TRAILER_TPM2: [u8; 16] = *b"tpm2\0\0\0\0\0\0\0\0\0\0\0\0";
const HW_KIND_TRAILER_APPLE_M1N1: [u8; 16] = *b"apple_m1n1\0\0\0\0\0\0";
const HW_KIND_TRAILER_SOFTWARE_EPHEMERAL: [u8; 16] = *b"sw_ephemeral\0\0\0\0";

/// Supported ELF64 target architectures for Mantle provenance signing.
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
pub enum ElfArch {
    /// `EM_X86_64` (62).
    X86_64,
    /// `EM_AARCH64` (183).
    Aarch64,
}

impl ElfArch {
    /// Canonical architecture identifier bound into the Ed25519 signature payload.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// Hardware root-of-trust attestation kind bound into a provenance note.
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub enum HwAttestationKind {
    /// Discrete or firmware TPM 2.0 root of trust.
    #[serde(rename = "tpm2")]
    Tpm2,
    /// Apple Silicon m1n1 / Secure Enclave boot-chain attestation.
    #[serde(rename = "apple_m1n1")]
    AppleM1n1,
    /// Software-ephemeral RAM-only attestation fallback.
    #[serde(rename = "software_ephemeral")]
    SoftwareEphemeral,
}

impl HwAttestationKind {
    /// Canonical JSON representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tpm2 => "tpm2",
            Self::AppleM1n1 => "apple_m1n1",
            Self::SoftwareEphemeral => "software_ephemeral",
        }
    }

    /// Fixed 16-byte NUL-padded encoding placed in the O(1) BPF trailer.
    pub fn trailer_bytes(self) -> [u8; 16] {
        match self {
            Self::Tpm2 => HW_KIND_TRAILER_TPM2,
            Self::AppleM1n1 => HW_KIND_TRAILER_APPLE_M1N1,
            Self::SoftwareEphemeral => HW_KIND_TRAILER_SOFTWARE_EPHEMERAL,
        }
    }

    /// Parses the 16-byte NUL-padded BPF trailer encoding.
    pub fn from_trailer_bytes(raw: &[u8; 16]) -> Option<Self> {
        if raw == &HW_KIND_TRAILER_TPM2 {
            Some(Self::Tpm2)
        } else if raw == &HW_KIND_TRAILER_APPLE_M1N1 {
            Some(Self::AppleM1n1)
        } else if raw == &HW_KIND_TRAILER_SOFTWARE_EPHEMERAL {
            Some(Self::SoftwareEphemeral)
        } else {
            None
        }
    }
}

/// Canonical JSON payload stored inside the `.note.mantle.provenance` ELF64 note.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MantleProvenanceNote {
    /// Must equal [`PROVENANCE_SCHEMA_V1`] (`"mantle.elf-provenance.v1"`).
    pub schema: String,
    /// Lowercase 64-hex BLAKE3 digest of the ELF64 binary excluding the appended note and trailer.
    pub blake3_code_digest: String,
    /// Lowercase 64-hex Ed25519 verifying key that produced `signature_hex`.
    pub signer_pubkey_hex: String,
    /// Lowercase 128-hex Ed25519 signature over `blake3_code_digest || arch || store_path ||
    /// hw_attestation_digest`.
    pub signature_hex: String,
    /// Hardware attestation root-of-trust kind.
    pub hw_attestation_kind: HwAttestationKind,
    /// Lowercase 64-hex BLAKE3 digest of the hardware attestation report.
    pub hw_attestation_digest: String,
    /// Canonical store path bound to this binary (e.g. `/mantle/store/...`).
    pub store_path: String,
    /// Whether this binary uses `$ORIGIN`-relocatable `PT_INTERP` / `RUNPATH`.
    pub origin_relocatable: bool,
}

/// Structured parameters for [`stamp_elf_provenance`].
pub struct StampProvenanceRequest<'a> {
    /// Ed25519 signing key used to sign the provenance statement.
    pub signing_key: &'a SigningKey,
    /// Hardware attestation root-of-trust kind.
    pub hw_attestation_kind: HwAttestationKind,
    /// Lowercase 64-hex BLAKE3 hardware attestation digest.
    pub hw_attestation_digest: &'a str,
    /// Canonical absolute store path (e.g. `/mantle/store/...`).
    pub store_path: &'a str,
    /// Whether the ELF binary is `$ORIGIN`-relocatable.
    pub origin_relocatable: bool,
}

/// Non-forgeable compile-time witness proving an ELF64 binary passed full cryptographic
/// provenance verification against a trusted Ed25519 signer set.
///
/// External callers cannot construct a [`VerifiedProvenanceElf`] directly:
///
/// ```compile_fail
/// use mantle::elf_provenance::{ElfArch, HwAttestationKind, MantleProvenanceNote, VerifiedProvenanceElf};
///
/// let note = MantleProvenanceNote {
///     schema: "mantle.elf-provenance.v1".to_string(),
///     blake3_code_digest: "0".repeat(64),
///     signer_pubkey_hex: "0".repeat(64),
///     signature_hex: "0".repeat(128),
///     hw_attestation_kind: HwAttestationKind::Tpm2,
///     hw_attestation_digest: "0".repeat(64),
///     store_path: "/mantle/store/forged/bin/app".to_string(),
///     origin_relocatable: true,
/// };
/// let _forged = VerifiedProvenanceElf {
///     note,
///     arch: ElfArch::X86_64,
///     code_size_bytes: 64,
///     stamped_size_bytes: 256,
///     verified_signer_pubkey: [0u8; 32],
/// };
/// ```
///
/// Nor can external callers forge a witness via `Default` or duplicate an existing permit via
/// `Clone`:
///
/// ```compile_fail
/// use mantle::elf_provenance::VerifiedProvenanceElf;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedProvenanceElf>();
/// ```
///
/// ```compile_fail
/// use mantle::elf_provenance::VerifiedProvenanceElf;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedProvenanceElf>();
/// ```
#[derive(Debug)]
#[derive(PartialEq)]
#[derive(Eq)]
pub struct VerifiedProvenanceElf {
    note: MantleProvenanceNote,
    arch: ElfArch,
    code_size_bytes: usize,
    stamped_size_bytes: usize,
    verified_signer_pubkey: [u8; 32],
    _sealed: (),
}

impl VerifiedProvenanceElf {
    /// Verified provenance note metadata.
    pub fn note(&self) -> &MantleProvenanceNote {
        &self.note
    }

    /// Verified ELF64 architecture.
    pub fn arch(&self) -> ElfArch {
        self.arch
    }

    /// Byte length of the verified base ELF64 binary (excluding note + trailer).
    pub fn code_size_bytes(&self) -> usize {
        self.code_size_bytes
    }

    /// Total byte length of the verified stamped ELF64 binary.
    pub fn stamped_size_bytes(&self) -> usize {
        self.stamped_size_bytes
    }

    /// Raw 32-byte Ed25519 verifying key that matched a trusted signer.
    pub fn signer_pubkey_bytes(&self) -> &[u8; 32] {
        &self.verified_signer_pubkey
    }
}

/// Fail-closed error returned by ELF64 provenance stamping and verification.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
pub enum ProvenanceError {
    /// Input does not begin with a valid 64-byte little-endian ELF64 header.
    NotElf64,
    /// Input is not little-endian (`ELFDATA2LSB`).
    UnsupportedEndianness,
    /// ELF64 `e_machine` is not a supported Mantle target architecture.
    UnsupportedElfArch { e_machine: u16 },
    /// Store path is empty, non-absolute, contains traversal, or unsafe characters.
    InvalidStorePath(String),
    /// A hex digest or key/signature field had wrong length or non-lowercase-hex chars.
    InvalidHexField { field: &'static str },
    /// Verification was called with an empty trusted signer list.
    NoTrustedSigners,
    /// Binary lacks a valid 128-byte `MANTLEPROV01` EOF trailer.
    MissingProvenanceTrailer,
    /// Trailer `payload_len` is out of bounds for the binary size.
    InvalidTrailerPayloadLength { payload_len_bytes: usize },
    /// Trailer hardware attestation kind field is unrecognized.
    InvalidTrailerHwKind,
    /// ELF64 note header (`Elf64_Nhdr`) failed owner, type, or length checks.
    InvalidElfNoteHeader,
    /// ELF64 note alignment padding contained non-zero bytes.
    InvalidElfNotePadding,
    /// Note JSON descriptor could not be parsed canonically.
    InvalidNoteJson(String),
    /// Note schema tag did not match [`PROVENANCE_SCHEMA_V1`].
    UnsupportedSchema(String),
    /// Recomputed BLAKE3 digest of ELF code did not match note digest.
    CodeDigestMismatch,
    /// Trailer BLAKE3 digest did not match recomputed code digest.
    TrailerDigestMismatch,
    /// Trailer Ed25519 signature bytes did not match note `signature_hex`.
    TrailerSignatureMismatch,
    /// Trailer hardware attestation kind did not match note `hw_attestation_kind`.
    TrailerHwKindMismatch,
    /// Signer public key in note is not present in `trusted_signers`.
    UntrustedSigner,
    /// Strict Ed25519 signature verification failed.
    InvalidSignature,
    /// Encoded note section exceeded [`MAX_NOTE_PAYLOAD_BYTES`].
    NotePayloadTooLarge { payload_len_bytes: usize },
}

impl fmt::Display for ProvenanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotElf64 => write!(f, "input is not a valid ELF64 binary"),
            Self::UnsupportedEndianness => write!(f, "ELF64 binary must be little-endian (ELFDATA2LSB)"),
            Self::UnsupportedElfArch { e_machine } => {
                write!(f, "unsupported ELF64 e_machine value: {e_machine}")
            }
            Self::InvalidStorePath(path) => write!(f, "invalid provenance store_path: {path}"),
            Self::InvalidHexField { field } => {
                write!(f, "invalid lowercase hex encoding in provenance field '{field}'")
            }
            Self::NoTrustedSigners => write!(f, "trusted_signers must not be empty"),
            Self::MissingProvenanceTrailer => write!(f, "missing or invalid MANTLEPROV01 EOF trailer"),
            Self::InvalidTrailerPayloadLength { payload_len_bytes } => {
                write!(f, "invalid provenance note payload_len: {payload_len_bytes} bytes")
            }
            Self::InvalidTrailerHwKind => write!(f, "unrecognized hardware attestation kind in trailer"),
            Self::InvalidElfNoteHeader => write!(f, "invalid ELF64 .note.mantle.provenance header"),
            Self::InvalidElfNotePadding => write!(f, "non-zero alignment padding in ELF64 provenance note"),
            Self::InvalidNoteJson(msg) => write!(f, "invalid provenance note JSON: {msg}"),
            Self::UnsupportedSchema(schema) => write!(f, "unsupported provenance schema: {schema}"),
            Self::CodeDigestMismatch => write!(f, "ELF64 code BLAKE3 digest mismatch"),
            Self::TrailerDigestMismatch => write!(f, "EOF trailer BLAKE3 digest mismatch"),
            Self::TrailerSignatureMismatch => write!(f, "EOF trailer Ed25519 signature mismatch"),
            Self::TrailerHwKindMismatch => write!(f, "EOF trailer hardware attestation kind mismatch"),
            Self::UntrustedSigner => write!(f, "provenance signer public key is not trusted"),
            Self::InvalidSignature => write!(f, "Ed25519 provenance signature verification failed"),
            Self::NotePayloadTooLarge { payload_len_bytes } => {
                write!(
                    f,
                    "provenance note payload ({payload_len_bytes} bytes) exceeds limit ({MAX_NOTE_PAYLOAD_BYTES} bytes)"
                )
            }
        }
    }
}

impl std::error::Error for ProvenanceError {}

struct DecodedTrailer {
    payload_len_bytes: usize,
    blake3_digest: [u8; 32],
    signature_bytes: [u8; 64],
    hw_kind: HwAttestationKind,
}

/// Parses and validates the ELF64 header and returns its target architecture.
pub fn parse_elf64_arch(elf_bytes: &[u8]) -> Result<ElfArch, ProvenanceError> {
    if elf_bytes.len() < ELF64_HEADER_SIZE_BYTES {
        return Err(ProvenanceError::NotElf64);
    }
    if elf_bytes.get(0..4) != Some(&ELF_MAGIC[..]) || elf_bytes.get(4).copied() != Some(ELFCLASS64) {
        return Err(ProvenanceError::NotElf64);
    }
    if elf_bytes.get(5).copied() != Some(ELFDATA2LSB) {
        return Err(ProvenanceError::UnsupportedEndianness);
    }
    let machine_lo = elf_bytes.get(18).copied().ok_or(ProvenanceError::NotElf64)?;
    let machine_hi = elf_bytes.get(19).copied().ok_or(ProvenanceError::NotElf64)?;
    let e_machine = u16::from_le_bytes([machine_lo, machine_hi]);
    match e_machine {
        EM_X86_64 => Ok(ElfArch::X86_64),
        EM_AARCH64 => Ok(ElfArch::Aarch64),
        other => Err(ProvenanceError::UnsupportedElfArch { e_machine: other }),
    }
}

/// Encodes a [`MantleProvenanceNote`] into a canonical 4-byte-aligned ELF64 `SHT_NOTE`/`PT_NOTE`
/// byte block (`Elf64_Nhdr` + `"MANTLE\0\0"` + canonical JSON descriptor + zero padding).
pub fn encode_elf_note_section(note: &MantleProvenanceNote) -> Result<Vec<u8>, ProvenanceError> {
    let json_bytes = serde_json::to_vec(note).map_err(|err| ProvenanceError::InvalidNoteJson(err.to_string()))?;
    let desc_len_u32 = u32::try_from(json_bytes.len()).map_err(|_| ProvenanceError::NotePayloadTooLarge {
        payload_len_bytes: json_bytes.len(),
    })?;
    let padded_desc_len = align_up_4(json_bytes.len()).ok_or(ProvenanceError::NotePayloadTooLarge {
        payload_len_bytes: json_bytes.len(),
    })?;
    let total_len_bytes =
        ELF_NOTE_MIN_BYTES.checked_add(padded_desc_len).ok_or(ProvenanceError::NotePayloadTooLarge {
            payload_len_bytes: json_bytes.len(),
        })?;
    if total_len_bytes > MAX_NOTE_PAYLOAD_BYTES {
        return Err(ProvenanceError::NotePayloadTooLarge {
            payload_len_bytes: total_len_bytes,
        });
    }

    let namesz_u32 = u32::try_from(ELF_NOTE_OWNER.len()).map_err(|_| ProvenanceError::InvalidElfNoteHeader)?;
    let mut out = Vec::with_capacity(total_len_bytes);
    out.extend_from_slice(&namesz_u32.to_le_bytes());
    out.extend_from_slice(&desc_len_u32.to_le_bytes());
    out.extend_from_slice(&ELF_NOTE_TYPE_MANTLE.to_le_bytes());
    out.extend_from_slice(ELF_NOTE_OWNER_PADDED);
    out.extend_from_slice(&json_bytes);
    let pad_bytes = padded_desc_len.checked_sub(json_bytes.len()).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    out.resize(out.len().checked_add(pad_bytes).ok_or(ProvenanceError::InvalidElfNoteHeader)?, 0u8);
    Ok(out)
}

/// Decodes and strictly validates an ELF64 `.note.mantle.provenance` byte block.
pub fn decode_elf_note_section(note_bytes: &[u8]) -> Result<MantleProvenanceNote, ProvenanceError> {
    if note_bytes.len() < ELF_NOTE_MIN_BYTES || note_bytes.len() > MAX_NOTE_PAYLOAD_BYTES {
        return Err(ProvenanceError::InvalidElfNoteHeader);
    }
    let namesz = read_u32_le(note_bytes, 0)?;
    let descsz = read_u32_le(note_bytes, 4)?;
    let n_type = read_u32_le(note_bytes, 8)?;
    if namesz != 7 || n_type != ELF_NOTE_TYPE_MANTLE {
        return Err(ProvenanceError::InvalidElfNoteHeader);
    }
    let owner_slice = note_bytes
        .get(ELF_NHDR_SIZE_BYTES..ELF_NOTE_MIN_BYTES)
        .ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    if owner_slice != ELF_NOTE_OWNER_PADDED {
        return Err(ProvenanceError::InvalidElfNoteHeader);
    }
    let desc_len_bytes = usize::try_from(descsz).map_err(|_| ProvenanceError::InvalidElfNoteHeader)?;
    let padded_desc_len = align_up_4(desc_len_bytes).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    let expected_total_len =
        ELF_NOTE_MIN_BYTES.checked_add(padded_desc_len).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    if note_bytes.len() != expected_total_len {
        return Err(ProvenanceError::InvalidElfNoteHeader);
    }
    let desc_end = ELF_NOTE_MIN_BYTES.checked_add(desc_len_bytes).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    let desc_slice = note_bytes.get(ELF_NOTE_MIN_BYTES..desc_end).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    let pad_slice = note_bytes.get(desc_end..expected_total_len).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    if pad_slice.iter().any(|byte| *byte != 0u8) {
        return Err(ProvenanceError::InvalidElfNotePadding);
    }
    serde_json::from_slice(desc_slice).map_err(|err| ProvenanceError::InvalidNoteJson(err.to_string()))
}

/// Stamps an ELF64 binary with a signed `.note.mantle.provenance` note block and a 128-byte
/// `MANTLEPROV01` O(1) EOF trailer, then cryptographically re-verifies the stamped bytes before
/// returning `(stamped_bytes, VerifiedProvenanceElf)`.
///
/// Stamping is idempotent: if `elf_bytes` already carries a valid Mantle provenance envelope at
/// EOF, the existing envelope is stripped back to the original base ELF64 bytes before stamping.
pub fn stamp_elf_provenance(
    elf_bytes: &[u8],
    request: &StampProvenanceRequest<'_>,
) -> Result<(Vec<u8>, VerifiedProvenanceElf), ProvenanceError> {
    let arch = parse_elf64_arch(elf_bytes)?;
    validate_store_path(request.store_path)?;
    let _hw_digest = decode_hex_fixed::<32>(request.hw_attestation_digest, "hw_attestation_digest")?;

    let base_elf = strip_existing_provenance_envelope(elf_bytes);
    let code_hash = blake3::hash(base_elf);
    let code_digest_bytes = *code_hash.as_bytes();
    let code_digest_hex = encode_hex_lower(&code_digest_bytes);

    let verifying_key = request.signing_key.verifying_key();
    let signer_pubkey_hex = encode_hex_lower(verifying_key.as_bytes());

    let signing_message =
        build_signing_message(&code_digest_hex, arch, request.store_path, request.hw_attestation_digest);
    let signature = request.signing_key.sign(&signing_message);
    let signature_bytes = signature.to_bytes();
    let signature_hex = encode_hex_lower(&signature_bytes);

    let note = MantleProvenanceNote {
        schema: PROVENANCE_SCHEMA_V1.to_string(),
        blake3_code_digest: code_digest_hex,
        signer_pubkey_hex,
        signature_hex,
        hw_attestation_kind: request.hw_attestation_kind,
        hw_attestation_digest: request.hw_attestation_digest.to_string(),
        store_path: request.store_path.to_string(),
        origin_relocatable: request.origin_relocatable,
    };
    let note_block = encode_elf_note_section(&note)?;
    let trailer = encode_trailer(note_block.len(), &code_digest_bytes, &signature_bytes, request.hw_attestation_kind)?;

    let total_len_bytes = base_elf
        .len()
        .checked_add(note_block.len())
        .and_then(|len| len.checked_add(TRAILER_SIZE_BYTES))
        .ok_or(ProvenanceError::NotePayloadTooLarge {
            payload_len_bytes: note_block.len(),
        })?;
    let mut stamped = Vec::with_capacity(total_len_bytes);
    stamped.extend_from_slice(base_elf);
    stamped.extend_from_slice(&note_block);
    stamped.extend_from_slice(&trailer);

    let verified = verify_elf_provenance(&stamped, &[verifying_key])?;
    Ok((stamped, verified))
}

/// Cryptographically verifies a stamped ELF64 binary against `trusted_signers` and returns a
/// sealed [`VerifiedProvenanceElf`] witness on success.
pub fn verify_elf_provenance(
    elf_bytes: &[u8],
    trusted_signers: &[VerifyingKey],
) -> Result<VerifiedProvenanceElf, ProvenanceError> {
    if trusted_signers.is_empty() {
        return Err(ProvenanceError::NoTrustedSigners);
    }
    let arch = parse_elf64_arch(elf_bytes)?;
    let trailer = decode_trailer(elf_bytes)?;

    let trailer_offset_bytes =
        elf_bytes.len().checked_sub(TRAILER_SIZE_BYTES).ok_or(ProvenanceError::MissingProvenanceTrailer)?;
    let note_offset_bytes = trailer_offset_bytes.checked_sub(trailer.payload_len_bytes).ok_or(
        ProvenanceError::InvalidTrailerPayloadLength {
            payload_len_bytes: trailer.payload_len_bytes,
        },
    )?;
    if note_offset_bytes < ELF64_HEADER_SIZE_BYTES {
        return Err(ProvenanceError::InvalidTrailerPayloadLength {
            payload_len_bytes: trailer.payload_len_bytes,
        });
    }

    let code_slice = elf_bytes.get(..note_offset_bytes).ok_or(ProvenanceError::InvalidTrailerPayloadLength {
        payload_len_bytes: trailer.payload_len_bytes,
    })?;
    let note_slice =
        elf_bytes
            .get(note_offset_bytes..trailer_offset_bytes)
            .ok_or(ProvenanceError::InvalidTrailerPayloadLength {
                payload_len_bytes: trailer.payload_len_bytes,
            })?;

    let note = decode_elf_note_section(note_slice)?;
    let verified_signer_pubkey =
        verify_note_against_code_and_trailer(&note, arch, code_slice, &trailer, trusted_signers)?;

    Ok(VerifiedProvenanceElf {
        note,
        arch,
        code_size_bytes: code_slice.len(),
        stamped_size_bytes: elf_bytes.len(),
        verified_signer_pubkey,
        _sealed: (),
    })
}

fn verify_note_against_code_and_trailer(
    note: &MantleProvenanceNote,
    arch: ElfArch,
    code_slice: &[u8],
    trailer: &DecodedTrailer,
    trusted_signers: &[VerifyingKey],
) -> Result<[u8; 32], ProvenanceError> {
    if note.schema != PROVENANCE_SCHEMA_V1 {
        return Err(ProvenanceError::UnsupportedSchema(note.schema.clone()));
    }
    validate_store_path(&note.store_path)?;
    let _hw_digest = decode_hex_fixed::<32>(&note.hw_attestation_digest, "hw_attestation_digest")?;
    let note_code_digest = decode_hex_fixed::<32>(&note.blake3_code_digest, "blake3_code_digest")?;
    let note_signer_pubkey = decode_hex_fixed::<32>(&note.signer_pubkey_hex, "signer_pubkey_hex")?;
    let note_sig_bytes = decode_hex_fixed::<64>(&note.signature_hex, "signature_hex")?;

    let actual_code_hash = blake3::hash(code_slice);
    let actual_code_digest = *actual_code_hash.as_bytes();
    if !bool::from(actual_code_digest.ct_eq(&note_code_digest)) {
        return Err(ProvenanceError::CodeDigestMismatch);
    }
    if !bool::from(actual_code_digest.ct_eq(&trailer.blake3_digest)) {
        return Err(ProvenanceError::TrailerDigestMismatch);
    }
    if !bool::from(note_sig_bytes.ct_eq(&trailer.signature_bytes)) {
        return Err(ProvenanceError::TrailerSignatureMismatch);
    }
    if note.hw_attestation_kind != trailer.hw_kind {
        return Err(ProvenanceError::TrailerHwKindMismatch);
    }

    let trusted_key =
        find_trusted_signer(trusted_signers, &note_signer_pubkey).ok_or(ProvenanceError::UntrustedSigner)?;
    let signature = Signature::from_bytes(&note_sig_bytes);
    let signing_message =
        build_signing_message(&note.blake3_code_digest, arch, &note.store_path, &note.hw_attestation_digest);
    trusted_key
        .verify_strict(&signing_message, &signature)
        .map_err(|_| ProvenanceError::InvalidSignature)?;
    Ok(note_signer_pubkey)
}

fn find_trusted_signer<'a>(
    trusted_signers: &'a [VerifyingKey],
    candidate_pubkey: &[u8; 32],
) -> Option<&'a VerifyingKey> {
    let mut matched: Option<&'a VerifyingKey> = None;
    for key in trusted_signers {
        if bool::from(key.as_bytes().ct_eq(candidate_pubkey)) {
            matched = Some(key);
        }
    }
    matched
}

fn strip_existing_provenance_envelope(elf_bytes: &[u8]) -> &[u8] {
    let Ok(trailer) = decode_trailer(elf_bytes) else {
        return elf_bytes;
    };
    let Some(trailer_offset) = elf_bytes.len().checked_sub(TRAILER_SIZE_BYTES) else {
        return elf_bytes;
    };
    let Some(note_offset) = trailer_offset.checked_sub(trailer.payload_len_bytes) else {
        return elf_bytes;
    };
    if note_offset < ELF64_HEADER_SIZE_BYTES {
        return elf_bytes;
    }
    let Some(note_slice) = elf_bytes.get(note_offset..trailer_offset) else {
        return elf_bytes;
    };
    if decode_elf_note_section(note_slice).is_ok() {
        elf_bytes.get(..note_offset).unwrap_or(elf_bytes)
    } else {
        elf_bytes
    }
}

fn encode_trailer(
    payload_len_bytes: usize,
    blake3_digest: &[u8; 32],
    signature_bytes: &[u8; 64],
    hw_kind: HwAttestationKind,
) -> Result<[u8; TRAILER_SIZE_BYTES], ProvenanceError> {
    let payload_len_u32 =
        u32::try_from(payload_len_bytes).map_err(|_| ProvenanceError::NotePayloadTooLarge { payload_len_bytes })?;
    let mut trailer = [0u8; TRAILER_SIZE_BYTES];
    trailer[0..12].copy_from_slice(TRAILER_MAGIC);
    trailer[12..16].copy_from_slice(&payload_len_u32.to_le_bytes());
    trailer[16..48].copy_from_slice(blake3_digest);
    trailer[48..112].copy_from_slice(signature_bytes);
    trailer[112..128].copy_from_slice(&hw_kind.trailer_bytes());
    Ok(trailer)
}

fn decode_trailer(elf_bytes: &[u8]) -> Result<DecodedTrailer, ProvenanceError> {
    let min_stamped_len = ELF64_HEADER_SIZE_BYTES
        .checked_add(TRAILER_SIZE_BYTES)
        .ok_or(ProvenanceError::MissingProvenanceTrailer)?;
    if elf_bytes.len() < min_stamped_len {
        return Err(ProvenanceError::MissingProvenanceTrailer);
    }
    let start = elf_bytes.len().checked_sub(TRAILER_SIZE_BYTES).ok_or(ProvenanceError::MissingProvenanceTrailer)?;
    let trailer_slice = elf_bytes.get(start..).ok_or(ProvenanceError::MissingProvenanceTrailer)?;
    if trailer_slice.get(0..12) != Some(&TRAILER_MAGIC[..]) {
        return Err(ProvenanceError::MissingProvenanceTrailer);
    }
    let payload_len_u32 = read_u32_le(trailer_slice, 12)?;
    let payload_len_bytes =
        usize::try_from(payload_len_u32).map_err(|_| ProvenanceError::InvalidTrailerPayloadLength {
            payload_len_bytes: usize::MAX,
        })?;
    if !(ELF_NOTE_MIN_BYTES..=MAX_NOTE_PAYLOAD_BYTES).contains(&payload_len_bytes) {
        return Err(ProvenanceError::InvalidTrailerPayloadLength { payload_len_bytes });
    }

    let mut blake3_digest = [0u8; 32];
    blake3_digest.copy_from_slice(trailer_slice.get(16..48).ok_or(ProvenanceError::MissingProvenanceTrailer)?);
    let mut signature_bytes = [0u8; 64];
    signature_bytes.copy_from_slice(trailer_slice.get(48..112).ok_or(ProvenanceError::MissingProvenanceTrailer)?);
    let mut hw_kind_raw = [0u8; 16];
    hw_kind_raw.copy_from_slice(trailer_slice.get(112..128).ok_or(ProvenanceError::MissingProvenanceTrailer)?);
    let hw_kind = HwAttestationKind::from_trailer_bytes(&hw_kind_raw).ok_or(ProvenanceError::InvalidTrailerHwKind)?;

    Ok(DecodedTrailer {
        payload_len_bytes,
        blake3_digest,
        signature_bytes,
        hw_kind,
    })
}

fn build_signing_message(
    blake3_code_digest: &str,
    arch: ElfArch,
    store_path: &str,
    hw_attestation_digest: &str,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(
        PROVENANCE_SCHEMA_V1.len()
            + blake3_code_digest.len()
            + arch.as_str().len()
            + store_path.len()
            + hw_attestation_digest.len()
            + 4,
    );
    msg.extend_from_slice(PROVENANCE_SCHEMA_V1.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(blake3_code_digest.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(arch.as_str().as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(store_path.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(hw_attestation_digest.as_bytes());
    msg
}

fn validate_store_path(store_path: &str) -> Result<(), ProvenanceError> {
    if store_path.len() < 2
        || store_path.len() > 1024
        || !store_path.starts_with('/')
        || store_path.contains("..")
        || store_path.contains("//")
    {
        return Err(ProvenanceError::InvalidStorePath(store_path.to_string()));
    }
    let all_safe = store_path.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'@' | b'+' | b':' | b'=')
    });
    if !all_safe {
        return Err(ProvenanceError::InvalidStorePath(store_path.to_string()));
    }
    Ok(())
}

fn align_up_4(len_bytes: usize) -> Option<usize> {
    let rem = len_bytes % 4;
    if rem == 0 {
        Some(len_bytes)
    } else {
        len_bytes.checked_add(4 - rem)
    }
}

fn read_u32_le(buf: &[u8], offset_bytes: usize) -> Result<u32, ProvenanceError> {
    let end = offset_bytes.checked_add(4).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    let bytes = buf.get(offset_bytes..end).ok_or(ProvenanceError::InvalidElfNoteHeader)?;
    let arr: [u8; 4] = bytes.try_into().map_err(|_| ProvenanceError::InvalidElfNoteHeader)?;
    Ok(u32::from_le_bytes(arr))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn decode_hex_fixed<const N: usize>(hex_str: &str, field: &'static str) -> Result<[u8; N], ProvenanceError> {
    let expected_chars = N.checked_mul(2).ok_or(ProvenanceError::InvalidHexField { field })?;
    if hex_str.len() != expected_chars {
        return Err(ProvenanceError::InvalidHexField { field });
    }
    let raw = hex_str.as_bytes();
    let mut out = [0u8; N];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi_idx = idx.checked_mul(2).ok_or(ProvenanceError::InvalidHexField { field })?;
        let lo_idx = hi_idx.checked_add(1).ok_or(ProvenanceError::InvalidHexField { field })?;
        let hi = decode_lower_nibble(*raw.get(hi_idx).ok_or(ProvenanceError::InvalidHexField { field })?)
            .ok_or(ProvenanceError::InvalidHexField { field })?;
        let lo = decode_lower_nibble(*raw.get(lo_idx).ok_or(ProvenanceError::InvalidHexField { field })?)
            .ok_or(ProvenanceError::InvalidHexField { field })?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_lower_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_elf64(e_machine: u16, body: &[u8]) -> Vec<u8> {
        let mut elf = vec![0u8; ELF64_HEADER_SIZE_BYTES];
        elf[0..4].copy_from_slice(&ELF_MAGIC);
        elf[4] = ELFCLASS64;
        elf[5] = ELFDATA2LSB;
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        elf.extend_from_slice(body);
        elf
    }

    fn test_signing_key(seed_byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed_byte; 32])
    }

    fn test_hw_digest(label: &[u8]) -> String {
        encode_hex_lower(blake3::hash(label).as_bytes())
    }

    #[test]
    fn roundtrip_stamp_and_verify_x86_64() {
        let key = test_signing_key(0x11);
        let elf = minimal_elf64(EM_X86_64, b"\x90\x90\xc3mantle-x86-payload");
        let hw_digest = test_hw_digest(b"aspen2-tpm2-pcr0");
        let req = StampProvenanceRequest {
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/abc123-ripgrep/bin/rg",
            origin_relocatable: true,
        };

        let (stamped, stamped_witness) = stamp_elf_provenance(&elf, &req).expect("stamp x86_64 ELF64");
        let verified = verify_elf_provenance(&stamped, &[key.verifying_key()]).expect("verify x86_64 ELF64");

        assert_eq!(stamped_witness, verified);
        assert_eq!(verified.arch(), ElfArch::X86_64);
        assert_eq!(verified.code_size_bytes(), elf.len());
        assert_eq!(verified.stamped_size_bytes(), stamped.len());
        assert_eq!(verified.note().schema, PROVENANCE_SCHEMA_V1);
        assert_eq!(verified.note().hw_attestation_kind, HwAttestationKind::Tpm2);
        assert!(verified.note().origin_relocatable);
        assert_eq!(verified.signer_pubkey_bytes(), key.verifying_key().as_bytes());
        assert_eq!(
            &stamped[stamped.len() - TRAILER_SIZE_BYTES..stamped.len() - TRAILER_SIZE_BYTES + 12],
            TRAILER_MAGIC
        );
    }

    #[test]
    fn roundtrip_stamp_and_verify_aarch64() {
        let key = test_signing_key(0x22);
        let elf = minimal_elf64(EM_AARCH64, b"\x1f\x20\x03\xd5\xc0\x03\x5f\xd6");
        let hw_digest = test_hw_digest(b"britton-mac-pro-m1n1");
        let req = StampProvenanceRequest {
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::AppleM1n1,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/def456-mantle/bin/mantle",
            origin_relocatable: true,
        };

        let (stamped, _) = stamp_elf_provenance(&elf, &req).expect("stamp aarch64 ELF64");
        let verified = verify_elf_provenance(&stamped, &[key.verifying_key()]).expect("verify aarch64 ELF64");

        assert_eq!(verified.arch(), ElfArch::Aarch64);
        assert_eq!(verified.note().hw_attestation_kind, HwAttestationKind::AppleM1n1);
        assert_eq!(verified.note().store_path, "/mantle/store/def456-mantle/bin/mantle");
    }

    #[test]
    fn tamper_single_code_byte_fails_closed() {
        let key = test_signing_key(0x33);
        let elf = minimal_elf64(EM_X86_64, b"trusted-executable-code-segment");
        let hw_digest = test_hw_digest(b"tpm2-pcr");
        let req = StampProvenanceRequest {
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/aaa-bin/bin/app",
            origin_relocatable: false,
        };

        let (mut stamped, _) = stamp_elf_provenance(&elf, &req).expect("stamp");
        stamped[ELF64_HEADER_SIZE_BYTES] ^= 0x01;

        let err = verify_elf_provenance(&stamped, &[key.verifying_key()]).expect_err("tampered code must fail");
        assert_eq!(err, ProvenanceError::CodeDigestMismatch);
    }

    #[test]
    fn bad_signature_and_untrusted_signer_fail_closed() {
        let key = test_signing_key(0x44);
        let other_key = test_signing_key(0x55);
        let elf = minimal_elf64(EM_X86_64, b"signed-code");
        let hw_digest = test_hw_digest(b"sw-ephemeral");
        let req = StampProvenanceRequest {
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::SoftwareEphemeral,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/bbb-bin/bin/tool",
            origin_relocatable: true,
        };

        let (stamped, _) = stamp_elf_provenance(&elf, &req).expect("stamp");

        let untrusted =
            verify_elf_provenance(&stamped, &[other_key.verifying_key()]).expect_err("untrusted signer must fail");
        assert_eq!(untrusted, ProvenanceError::UntrustedSigner);

        let empty_trust = verify_elf_provenance(&stamped, &[]).expect_err("empty trusted_signers must fail");
        assert_eq!(empty_trust, ProvenanceError::NoTrustedSigners);

        let mut corrupted_sig = stamped.clone();
        let sig_offset = corrupted_sig.len() - TRAILER_SIZE_BYTES + 48;
        corrupted_sig[sig_offset] ^= 0xff;
        let mismatch = verify_elf_provenance(&corrupted_sig, &[key.verifying_key()])
            .expect_err("corrupted trailer signature must fail");
        assert_eq!(mismatch, ProvenanceError::TrailerSignatureMismatch);
    }

    #[test]
    fn missing_provenance_note_fails_closed() {
        let key = test_signing_key(0x66);
        let unstamped = minimal_elf64(EM_X86_64, b"plain-unstamped-binary");

        let err = verify_elf_provenance(&unstamped, &[key.verifying_key()]).expect_err("unstamped ELF must fail");
        assert_eq!(err, ProvenanceError::MissingProvenanceTrailer);
    }

    #[test]
    fn restamping_is_idempotent_and_replaces_existing_envelope() {
        let key1 = test_signing_key(0x77);
        let key2 = test_signing_key(0x88);
        let elf = minimal_elf64(EM_X86_64, b"idempotent-elf-code-section");
        let hw_digest = test_hw_digest(b"tpm2-idempotent");

        let req1 = StampProvenanceRequest {
            signing_key: &key1,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/ccc-bin/bin/idempotent",
            origin_relocatable: true,
        };
        let (stamped_once, witness_once) = stamp_elf_provenance(&elf, &req1).expect("first stamp");
        let (stamped_twice, witness_twice) = stamp_elf_provenance(&stamped_once, &req1).expect("second stamp");

        assert_eq!(stamped_once, stamped_twice);
        assert_eq!(witness_once, witness_twice);
        assert_eq!(witness_twice.code_size_bytes(), elf.len());

        let req2 = StampProvenanceRequest {
            signing_key: &key2,
            hw_attestation_kind: HwAttestationKind::SoftwareEphemeral,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/ccc-bin/bin/idempotent",
            origin_relocatable: false,
        };
        let (restamped, witness_rotated) = stamp_elf_provenance(&stamped_twice, &req2).expect("key rotation restamp");
        assert_eq!(witness_rotated.code_size_bytes(), elf.len());
        assert_eq!(witness_rotated.note().blake3_code_digest, witness_once.note().blake3_code_digest);
        let verified_rotated =
            verify_elf_provenance(&restamped, &[key2.verifying_key()]).expect("verify rotated signer");
        assert_eq!(verified_rotated.note().hw_attestation_kind, HwAttestationKind::SoftwareEphemeral);
        assert!(verify_elf_provenance(&restamped, &[key1.verifying_key()]).is_err());
    }

    #[test]
    fn elf_note_section_encoding_matches_elf64_nhdr_spec() {
        let key = test_signing_key(0x99);
        let elf = minimal_elf64(EM_X86_64, b"nhdr-check");
        let hw_digest = test_hw_digest(b"nhdr");
        let req = StampProvenanceRequest {
            signing_key: &key,
            hw_attestation_kind: HwAttestationKind::Tpm2,
            hw_attestation_digest: &hw_digest,
            store_path: "/mantle/store/ddd-bin/bin/nhdr",
            origin_relocatable: true,
        };
        let (stamped, witness) = stamp_elf_provenance(&elf, &req).expect("stamp");
        let note_slice = &stamped[elf.len()..stamped.len() - TRAILER_SIZE_BYTES];
        assert_eq!(&note_slice[0..4], &7u32.to_le_bytes());
        assert_eq!(&note_slice[8..12], &ELF_NOTE_TYPE_MANTLE.to_le_bytes());
        assert_eq!(&note_slice[12..20], ELF_NOTE_OWNER_PADDED);
        assert_eq!(note_slice.len() % 4, 0);

        let decoded = decode_elf_note_section(note_slice).expect("decode note section");
        assert_eq!(&decoded, witness.note());
    }
}
