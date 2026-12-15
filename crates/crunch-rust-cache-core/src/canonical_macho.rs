#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` deterministic 64-bit little-endian Mach-O
//! (`MH_MAGIC_64`) `LC_UUID` canonicalizer for Mantle reproducible builds.
//!
//! Apple linkers (`ld64`, `ld_prime`, `lld` Mach-O) embed a 16-byte `LC_UUID`
//! load command (`cmd == 0x1B`, `cmdsize == 24`) that may vary across builds
//! depending on linker invocation details or non-deterministic inputs.
//!
//! This module performs zero filesystem, environment, clock, process, or
//! network I/O. It strictly validates the 32-byte `mach_header_64` and every
//! load command in `32..32 + sizeofcmds` using checked arithmetic and bounded
//! loops:
//! - Rejects truncated headers, non-Mach-O64-LE magics (32-bit, big-endian, fat/universal, ELF,
//!   etc.), overflowing or out-of-bounds `sizeofcmds`, unaligned or malformed load commands,
//!   trailing junk bytes in the load command region, invalid or duplicate `LC_UUID` commands, and
//!   code-signed Mach-O binaries containing `LC_CODE_SIGNATURE` (`0x1D`, because mutating `LC_UUID`
//!   in place would invalidate code-signature page hashes without re-signing).
//! - Passes valid unsigned Mach-O 64-bit LE artifacts without `LC_UUID` (such as relocatable
//!   `MH_OBJECT` `.o` files) through untouched.
//! - Rewrites a single `LC_UUID` payload in place using a domain-separated BLAKE3 digest over the
//!   full image with the 16-byte UUID span zeroed, masked to RFC-4122 version 5 / variant 1 bits
//!   for compatibility with Apple tooling (`dwarfdump`, `otool`, `dsymutil`, `lldb`). File length,
//!   load commands, segments, and sections are never shifted, and a second pass is strictly
//!   idempotent (`changed == false`).

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical JSON Mach-O 64-bit LE canonicalization
/// reports.
pub const MACHO_CANONICALIZE_SCHEMA_V1: &str = "mantle.rust-cache.macho-canonicalize.v1";

/// 4-byte Mach-O 64-bit little-endian magic (`MH_MAGIC_64 = 0xFEEDFACF` LE).
pub const MACHO64_LE_MAGIC_BYTES: [u8; 4] = [0xCF, 0xFA, 0xED, 0xFE];

/// Fixed byte width of a 64-bit Mach-O file header (`mach_header_64`).
pub const MACHO64_HEADER_BYTES: usize = 32;

/// Maximum Mach-O load commands accepted per artifact.
pub const MAX_MACHO_LOAD_COMMANDS: usize = 4_096;

/// Fixed byte width of an `LC_UUID` payload (`uuid_t`, 16 bytes).
pub const MACHO_UUID_BYTES: usize = 16;

const LC_HEADER_BYTES: usize = 8;
const LC_ALIGNMENT_BYTES: usize = 8;
const LC_UUID: u32 = 0x1B;
const LC_UUID_CMDSIZE: usize = 24;
const LC_CODE_SIGNATURE: u32 = 0x1D;

const CANONICAL_MACHO_UUID_DOMAIN: &[u8] = b"mantle.macho.lc-uuid.v1\0";

/// Canonical JSON report emitted by [`canonicalize_macho64_le_uuid`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachOCanonicalizeReport {
    pub schema: String,
    pub input_blake3: String,
    pub output_blake3: String,
    pub changed: bool,
    pub uuid_present: bool,
    pub uuid_normalized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_uuid_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_uuid_hex: Option<String>,
    pub load_command_count: usize,
}

/// Fail-closed validation or canonicalization error for 64-bit little-endian
/// Mach-O artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachOCanonicalizeError {
    TruncatedHeader { byte_len: usize },
    NotMachO64Le,
    InvalidHeader { detail: &'static str },
    InvalidLoadCommand { command_index: usize, detail: &'static str },
    InvalidUuidCommand { command_index: usize, detail: &'static str },
    MultipleUuidCommands { count: usize },
    CodeSignedBinaryUnsupported { command_index: usize },
}

impl MachOCanonicalizeError {
    /// Stable machine-readable error code for receipts and CLI diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TruncatedHeader { .. } => "macho-canonicalize-truncated-header",
            Self::NotMachO64Le => "macho-canonicalize-not-macho64-le",
            Self::InvalidHeader { .. } => "macho-canonicalize-invalid-header",
            Self::InvalidLoadCommand { .. } => "macho-canonicalize-invalid-load-command",
            Self::InvalidUuidCommand { .. } => "macho-canonicalize-invalid-uuid-command",
            Self::MultipleUuidCommands { .. } => "macho-canonicalize-multiple-uuid-commands",
            Self::CodeSignedBinaryUnsupported { .. } => "macho-canonicalize-code-signed-binary-unsupported",
        }
    }
}

impl fmt::Display for MachOCanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { byte_len } => write!(f, "{}:bytes={byte_len}", self.code()),
            Self::NotMachO64Le => f.write_str(self.code()),
            Self::InvalidHeader { detail } => write!(f, "{}:{detail}", self.code()),
            Self::InvalidLoadCommand { command_index, detail } => {
                write!(f, "{}:command={command_index}:{detail}", self.code())
            }
            Self::InvalidUuidCommand { command_index, detail } => {
                write!(f, "{}:command={command_index}:{detail}", self.code())
            }
            Self::MultipleUuidCommands { count } => write!(f, "{}:count={count}", self.code()),
            Self::CodeSignedBinaryUnsupported { command_index } => {
                write!(f, "{}:command={command_index}", self.code())
            }
        }
    }
}

impl core::error::Error for MachOCanonicalizeError {}

/// Returns `true` when `bytes` begins with a 32-byte 64-bit little-endian
/// Mach-O header (`MH_MAGIC_64 = 0xFEEDFACF` encoded as
/// `[0xCF, 0xFA, 0xED, 0xFE]`).
#[must_use]
pub fn has_macho64_le_header(bytes: &[u8]) -> bool {
    bytes.len() >= MACHO64_HEADER_BYTES && bytes[0..4] == MACHO64_LE_MAGIC_BYTES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UuidSpan {
    file_start: usize,
    file_end: usize,
}

/// Strictly validate a 64-bit little-endian Mach-O (`MH_MAGIC_64`) artifact
/// and deterministically canonicalize its `LC_UUID` payload in place.
///
/// Guarantees:
/// - **Fail-closed validation**: rejects non-Mach-O64-LE inputs (including 32-bit, big-endian,
///   fat/universal binaries, and ELF), truncated headers, `ncmds > MAX_MACHO_LOAD_COMMANDS`,
///   overflowing or out-of-bounds `sizeofcmds`, load commands with `cmdsize < 8`, `cmdsize % 8 !=
///   0`, or overflowing/out-of-bounds spans, trailing unread bytes after `ncmds` commands,
///   `LC_UUID` with `cmdsize != 24`, duplicate `LC_UUID` commands, and any Mach-O containing
///   `LC_CODE_SIGNATURE` (`0x1D`).
/// - **Code-signature safety invariant**: mutating `LC_UUID` in place on a signed Mach-O binary
///   would invalidate its `LC_CODE_SIGNATURE` code directory hashes without re-signing; signed
///   binaries are therefore rejected fail-closed with
///   [`MachOCanonicalizeError::CodeSignedBinaryUnsupported`].
/// - **No-UUID passthrough**: valid unsigned Mach-O 64-bit LE artifacts without an `LC_UUID`
///   command (such as relocatable `MH_OBJECT` `.o` files) are returned untouched with `changed ==
///   false` and `uuid_present == false`.
/// - **Exec/link-safe in-place rewrite**: overwrites ONLY the 16-byte `LC_UUID` payload with a
///   domain-separated BLAKE3 digest (`b"mantle.macho.lc-uuid.v1\0"` || image with the 16-byte UUID
///   span zeroed), masked with RFC-4122 version 5 and variant 1 bits. File size, load commands,
///   segments, and sections are never modified.
/// - **Strict idempotence**: invoking `canonicalize_macho64_le_uuid` a second time on its output
///   ALWAYS returns byte-identical bytes with `changed == false` and `uuid_normalized == false`.
pub fn canonicalize_macho64_le_uuid(
    input: &[u8],
) -> Result<(Vec<u8>, MachOCanonicalizeReport), MachOCanonicalizeError> {
    let input_blake3 = blake3::hash(input).to_hex().to_string();

    if input.len() < MACHO64_HEADER_BYTES {
        return Err(MachOCanonicalizeError::TruncatedHeader { byte_len: input.len() });
    }
    if !has_macho64_le_header(input) {
        return Err(MachOCanonicalizeError::NotMachO64Le);
    }

    let ncmds_u32 =
        read_u32_le(input, Some(16)).ok_or(MachOCanonicalizeError::TruncatedHeader { byte_len: input.len() })?;
    let sizeofcmds_u32 =
        read_u32_le(input, Some(20)).ok_or(MachOCanonicalizeError::TruncatedHeader { byte_len: input.len() })?;

    let ncmds = usize::try_from(ncmds_u32).map_err(|_| MachOCanonicalizeError::InvalidHeader {
        detail: "ncmds-overflow",
    })?;
    if ncmds > MAX_MACHO_LOAD_COMMANDS {
        return Err(MachOCanonicalizeError::InvalidHeader {
            detail: "load-command-count-limit-exceeded",
        });
    }

    let sizeofcmds = usize::try_from(sizeofcmds_u32).map_err(|_| MachOCanonicalizeError::InvalidHeader {
        detail: "sizeofcmds-overflow",
    })?;
    let cmds_end = MACHO64_HEADER_BYTES.checked_add(sizeofcmds).ok_or(MachOCanonicalizeError::InvalidHeader {
        detail: "sizeofcmds-overflow",
    })?;
    if cmds_end > input.len() {
        return Err(MachOCanonicalizeError::InvalidHeader {
            detail: "sizeofcmds-out-of-bounds",
        });
    }

    let mut offset = MACHO64_HEADER_BYTES;
    let mut uuid_span: Option<UuidSpan> = None;
    let mut uuid_count = 0usize;
    let mut code_signature_index: Option<usize> = None;

    for command_index in 0..ncmds {
        let header_end = offset.checked_add(LC_HEADER_BYTES).ok_or(MachOCanonicalizeError::InvalidLoadCommand {
            command_index,
            detail: "load-command-offset-overflow",
        })?;
        if header_end > cmds_end {
            return Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index,
                detail: "truncated-load-command-header",
            });
        }

        let cmd = read_u32_le(input, Some(offset)).ok_or(MachOCanonicalizeError::InvalidLoadCommand {
            command_index,
            detail: "truncated-load-command-header",
        })?;
        let cmdsize_u32 =
            read_u32_le(input, offset.checked_add(4)).ok_or(MachOCanonicalizeError::InvalidLoadCommand {
                command_index,
                detail: "truncated-load-command-header",
            })?;
        let cmdsize = usize::try_from(cmdsize_u32).map_err(|_| MachOCanonicalizeError::InvalidLoadCommand {
            command_index,
            detail: "cmdsize-overflow",
        })?;

        if cmdsize < LC_HEADER_BYTES {
            return Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index,
                detail: "cmdsize-too-small",
            });
        }
        if !cmdsize.is_multiple_of(LC_ALIGNMENT_BYTES) {
            return Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index,
                detail: "cmdsize-unaligned",
            });
        }

        let next_offset = offset.checked_add(cmdsize).ok_or(MachOCanonicalizeError::InvalidLoadCommand {
            command_index,
            detail: "cmdsize-overflow",
        })?;
        if next_offset > cmds_end {
            return Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index,
                detail: "cmdsize-out-of-bounds",
            });
        }

        if cmd == LC_CODE_SIGNATURE && code_signature_index.is_none() {
            code_signature_index = Some(command_index);
        }

        if cmd == LC_UUID {
            if cmdsize != LC_UUID_CMDSIZE {
                return Err(MachOCanonicalizeError::InvalidUuidCommand {
                    command_index,
                    detail: "unexpected-uuid-cmdsize",
                });
            }
            let uuid_start = header_end;
            let uuid_end =
                uuid_start.checked_add(MACHO_UUID_BYTES).ok_or(MachOCanonicalizeError::InvalidUuidCommand {
                    command_index,
                    detail: "uuid-span-overflow",
                })?;
            assert_eq!(uuid_end, next_offset);
            uuid_count = uuid_count.saturating_add(1);
            if uuid_count == 1 {
                uuid_span = Some(UuidSpan {
                    file_start: uuid_start,
                    file_end: uuid_end,
                });
            }
        }

        offset = next_offset;
    }

    if offset != cmds_end {
        return Err(MachOCanonicalizeError::InvalidHeader {
            detail: "trailing-load-command-bytes",
        });
    }

    if uuid_count > 1 {
        return Err(MachOCanonicalizeError::MultipleUuidCommands { count: uuid_count });
    }

    if let Some(command_index) = code_signature_index {
        return Err(MachOCanonicalizeError::CodeSignedBinaryUnsupported { command_index });
    }

    let Some(span) = uuid_span else {
        assert_eq!(uuid_count, 0);
        let output = input.to_vec();
        return Ok((output, MachOCanonicalizeReport {
            schema: MACHO_CANONICALIZE_SCHEMA_V1.to_string(),
            input_blake3: input_blake3.clone(),
            output_blake3: input_blake3,
            changed: false,
            uuid_present: false,
            uuid_normalized: false,
            original_uuid_hex: None,
            canonical_uuid_hex: None,
            load_command_count: ncmds,
        }));
    };

    assert_eq!(uuid_count, 1);
    assert_eq!(span.file_end.saturating_sub(span.file_start), MACHO_UUID_BYTES);

    let original_uuid_hex = HEXLOWER.encode(&input[span.file_start..span.file_end]);

    let mut output = input.to_vec();
    output[span.file_start..span.file_end].fill(0);

    let mut hasher = blake3::Hasher::new();
    hasher.update(CANONICAL_MACHO_UUID_DOMAIN);
    hasher.update(&output);
    let canonical_digest = hasher.finalize();

    let mut canonical_uuid = [0u8; MACHO_UUID_BYTES];
    canonical_uuid.copy_from_slice(&canonical_digest.as_bytes()[..MACHO_UUID_BYTES]);
    // Mask RFC-4122 version 5 (0101xxxx) and variant 1 (10xxxxxx) bits for valid
    // deterministic UUID representation across Apple Mach-O tooling.
    canonical_uuid[6] = (canonical_uuid[6] & 0x0f) | 0x50;
    canonical_uuid[8] = (canonical_uuid[8] & 0x3f) | 0x80;

    output[span.file_start..span.file_end].copy_from_slice(&canonical_uuid);
    let canonical_uuid_hex = HEXLOWER.encode(&output[span.file_start..span.file_end]);
    let output_blake3 = blake3::hash(&output).to_hex().to_string();
    let changed = output.as_slice() != input;
    let uuid_normalized = changed;

    assert_eq!(output.len(), input.len());
    assert_eq!(changed, output.as_slice() != input);
    assert_eq!(uuid_normalized, original_uuid_hex != canonical_uuid_hex);
    if !changed {
        assert_eq!(input_blake3, output_blake3);
        assert_eq!(original_uuid_hex, canonical_uuid_hex);
    }

    Ok((output, MachOCanonicalizeReport {
        schema: MACHO_CANONICALIZE_SCHEMA_V1.to_string(),
        input_blake3,
        output_blake3,
        changed,
        uuid_present: true,
        uuid_normalized,
        original_uuid_hex: Some(original_uuid_hex),
        canonical_uuid_hex: Some(canonical_uuid_hex),
        load_command_count: ncmds,
    }))
}

fn read_u32_le(bytes: &[u8], offset: Option<usize>) -> Option<u32> {
    let start = offset?;
    let end = start.checked_add(4)?;
    let slice: [u8; 4] = bytes.get(start..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const MH_OBJECT: u32 = 1;
    const MH_EXECUTE: u32 = 2;
    const CPU_TYPE_ARM64: u32 = 0x0100_000C;
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_SEGMENT_64_CMDSIZE: usize = 72;

    fn build_load_command(cmd: u32, payload: &[u8]) -> Vec<u8> {
        let cmdsize = LC_HEADER_BYTES + payload.len();
        let mut out = Vec::with_capacity(cmdsize);
        out.extend_from_slice(&cmd.to_le_bytes());
        out.extend_from_slice(&u32::try_from(cmdsize).expect("u32 cmdsize").to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn build_segment_64_cmd(segname: &[u8]) -> Vec<u8> {
        let mut payload = vec![0u8; LC_SEGMENT_64_CMDSIZE - LC_HEADER_BYTES];
        let copy_len = segname.len().min(16);
        payload[..copy_len].copy_from_slice(&segname[..copy_len]);
        build_load_command(LC_SEGMENT_64, &payload)
    }

    fn build_uuid_cmd(uuid: [u8; 16]) -> Vec<u8> {
        build_load_command(LC_UUID, &uuid)
    }

    fn build_code_sig_cmd(dataoff: u32, datasize: u32) -> Vec<u8> {
        let mut payload = Vec::with_capacity(8);
        payload.extend_from_slice(&dataoff.to_le_bytes());
        payload.extend_from_slice(&datasize.to_le_bytes());
        build_load_command(LC_CODE_SIGNATURE, &payload)
    }

    fn build_macho64_le(filetype: u32, commands: &[Vec<u8>], body: &[u8]) -> Vec<u8> {
        let sizeofcmds: usize = commands.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(MACHO64_HEADER_BYTES + sizeofcmds + body.len());
        out.extend_from_slice(&MACHO64_LE_MAGIC_BYTES);
        out.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        out.extend_from_slice(&filetype.to_le_bytes());
        out.extend_from_slice(&u32::try_from(commands.len()).expect("u32 ncmds").to_le_bytes());
        out.extend_from_slice(&u32::try_from(sizeofcmds).expect("u32 sizeofcmds").to_le_bytes());
        out.extend_from_slice(&0x0020_0085u32.to_le_bytes()); // MH_NOUNDEFS | MH_DYLDLINK | MH_PIE
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved
        assert_eq!(out.len(), MACHO64_HEADER_BYTES);
        for cmd in commands {
            out.extend_from_slice(cmd);
        }
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn canonicalizes_distinct_lc_uuids_to_byte_identical_and_is_strictly_idempotent() {
        let seg = build_segment_64_cmd(b"__TEXT");
        let body = b"\xd6\x5f\x03\xc0__TEXT_machine_code_payload_v1";
        let uuid_a = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01,
        ];
        let uuid_b = [
            0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        ];

        let img_a = build_macho64_le(MH_EXECUTE, &[seg.clone(), build_uuid_cmd(uuid_a)], body);
        let img_b = build_macho64_le(MH_EXECUTE, &[seg, build_uuid_cmd(uuid_b)], body);
        assert_ne!(img_a, img_b);
        assert!(has_macho64_le_header(&img_a));
        assert!(has_macho64_le_header(&img_b));

        let (canon_a, rep_a) = canonicalize_macho64_le_uuid(&img_a).expect("canon a");
        let (canon_b, rep_b) = canonicalize_macho64_le_uuid(&img_b).expect("canon b");

        assert_eq!(canon_a, canon_b);
        assert_eq!(canon_a.len(), img_a.len());
        assert_eq!(rep_a.schema, MACHO_CANONICALIZE_SCHEMA_V1);
        assert!(rep_a.changed);
        assert!(rep_a.uuid_present);
        assert!(rep_a.uuid_normalized);
        assert_eq!(rep_a.load_command_count, 2);
        assert_eq!(rep_a.original_uuid_hex.as_deref(), Some("112233445566778899aabbccddeeff01"));
        assert_eq!(rep_b.original_uuid_hex.as_deref(), Some("fedcba98765432100011223344556677"));
        assert_eq!(rep_a.canonical_uuid_hex, rep_b.canonical_uuid_hex);
        assert_eq!(rep_a.output_blake3, rep_b.output_blake3);

        // Verify RFC-4122 version 5 / variant 1 bits in the canonical UUID bytes.
        let uuid_offset = MACHO64_HEADER_BYTES + LC_SEGMENT_64_CMDSIZE + LC_HEADER_BYTES;
        let written_uuid = &canon_a[uuid_offset..uuid_offset + MACHO_UUID_BYTES];
        assert_eq!(written_uuid[6] & 0xf0, 0x50, "version 5 nibble");
        assert_eq!(written_uuid[8] & 0xc0, 0x80, "variant 1 bits");

        // All bytes outside the 16-byte UUID span must be 100% preserved.
        assert_eq!(&canon_a[..uuid_offset], &img_a[..uuid_offset]);
        assert_eq!(&canon_a[uuid_offset + MACHO_UUID_BYTES..], &img_a[uuid_offset + MACHO_UUID_BYTES..]);

        // Pass 2 MUST be strictly idempotent.
        let (canon_a2, rep_a2) = canonicalize_macho64_le_uuid(&canon_a).expect("pass 2");
        assert_eq!(canon_a2, canon_a);
        assert!(!rep_a2.changed);
        assert!(rep_a2.uuid_present);
        assert!(!rep_a2.uuid_normalized);
        assert_eq!(rep_a2.input_blake3, rep_a2.output_blake3);
        assert_eq!(rep_a2.original_uuid_hex, rep_a2.canonical_uuid_hex);

        // Serde roundtrip of report.
        let encoded = serde_json::to_string(&rep_a).expect("serialize report");
        let decoded: MachOCanonicalizeReport = serde_json::from_str(&encoded).expect("deserialize report");
        assert_eq!(decoded, rep_a);
    }

    #[test]
    fn passes_mh_object_without_lc_uuid_and_zero_command_header_through_untouched() {
        let obj = build_macho64_le(MH_OBJECT, &[build_segment_64_cmd(b"")], b"relocatable-obj-payload");
        let (out, rep) = canonicalize_macho64_le_uuid(&obj).expect("mh_object passthrough");
        assert_eq!(out, obj);
        assert!(!rep.changed);
        assert!(!rep.uuid_present);
        assert!(!rep.uuid_normalized);
        assert_eq!(rep.original_uuid_hex, None);
        assert_eq!(rep.canonical_uuid_hex, None);
        assert_eq!(rep.load_command_count, 1);
        assert_eq!(rep.input_blake3, rep.output_blake3);

        // Optional UUID hex fields are omitted when absent.
        let encoded = serde_json::to_string(&rep).expect("serialize passthrough report");
        assert!(!encoded.contains("original_uuid_hex"));
        assert!(!encoded.contains("canonical_uuid_hex"));

        // Zero load commands (ncmds=0, sizeofcmds=0) also passes through cleanly.
        let empty = build_macho64_le(MH_OBJECT, &[], b"");
        let (empty_out, empty_rep) = canonicalize_macho64_le_uuid(&empty).expect("empty cmds passthrough");
        assert_eq!(empty_out, empty);
        assert!(!empty_rep.changed);
        assert!(!empty_rep.uuid_present);
        assert_eq!(empty_rep.load_command_count, 0);
    }

    #[test]
    fn rejects_duplicate_lc_uuid_fail_closed() {
        let img = build_macho64_le(
            MH_EXECUTE,
            &[
                build_uuid_cmd([0x11; 16]),
                build_segment_64_cmd(b"__TEXT"),
                build_uuid_cmd([0x22; 16]),
            ],
            b"payload",
        );
        let err = canonicalize_macho64_le_uuid(&img).expect_err("duplicate LC_UUID must fail");
        assert_eq!(err, MachOCanonicalizeError::MultipleUuidCommands { count: 2 });
        assert_eq!(err.code(), "macho-canonicalize-multiple-uuid-commands");
    }

    #[test]
    fn rejects_code_signed_binaries_fail_closed() {
        let signed_with_uuid = build_macho64_le(
            MH_EXECUTE,
            &[
                build_segment_64_cmd(b"__TEXT"),
                build_uuid_cmd([0x33; 16]),
                build_code_sig_cmd(128, 64),
            ],
            b"signed-payload",
        );
        let err = canonicalize_macho64_le_uuid(&signed_with_uuid).expect_err("LC_CODE_SIGNATURE must fail");
        assert_eq!(err, MachOCanonicalizeError::CodeSignedBinaryUnsupported { command_index: 2 });
        assert_eq!(err.code(), "macho-canonicalize-code-signed-binary-unsupported");

        // Even when LC_CODE_SIGNATURE appears before LC_UUID or without LC_UUID, reject fail-closed.
        let signed_first =
            build_macho64_le(MH_EXECUTE, &[build_code_sig_cmd(128, 64), build_uuid_cmd([0x44; 16])], b"signed-payload");
        assert_eq!(
            canonicalize_macho64_le_uuid(&signed_first),
            Err(MachOCanonicalizeError::CodeSignedBinaryUnsupported { command_index: 0 })
        );

        let signed_no_uuid = build_macho64_le(MH_EXECUTE, &[build_code_sig_cmd(64, 32)], b"signed-no-uuid");
        assert_eq!(
            canonicalize_macho64_le_uuid(&signed_no_uuid),
            Err(MachOCanonicalizeError::CodeSignedBinaryUnsupported { command_index: 0 })
        );
    }

    #[test]
    fn rejects_malformed_cmdsize_alignment_and_uuid_size() {
        // cmdsize < 8 (e.g. 4 bytes)
        let mut small_cmd = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x11; 16])], b"");
        small_cmd[MACHO64_HEADER_BYTES + 4..MACHO64_HEADER_BYTES + 8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&small_cmd),
            Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index: 0,
                detail: "cmdsize-too-small",
            })
        );

        // cmdsize not 8-byte aligned (e.g. 12 bytes)
        let mut unaligned_cmd = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x11; 16])], b"");
        unaligned_cmd[MACHO64_HEADER_BYTES + 4..MACHO64_HEADER_BYTES + 8].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&unaligned_cmd),
            Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index: 0,
                detail: "cmdsize-unaligned",
            })
        );

        // LC_UUID with cmdsize != 24 (e.g. 16 bytes or 32 bytes, both 8-byte aligned)
        let short_uuid = build_macho64_le(MH_EXECUTE, &[build_load_command(LC_UUID, &[0u8; 8])], b"");
        assert_eq!(
            canonicalize_macho64_le_uuid(&short_uuid),
            Err(MachOCanonicalizeError::InvalidUuidCommand {
                command_index: 0,
                detail: "unexpected-uuid-cmdsize",
            })
        );

        let long_uuid = build_macho64_le(MH_EXECUTE, &[build_load_command(LC_UUID, &[0u8; 24])], b"");
        assert_eq!(
            canonicalize_macho64_le_uuid(&long_uuid),
            Err(MachOCanonicalizeError::InvalidUuidCommand {
                command_index: 0,
                detail: "unexpected-uuid-cmdsize",
            })
        );
    }

    #[test]
    fn rejects_sizeofcmds_overflow_oob_trailing_garbage_and_ncmds_limit() {
        // sizeofcmds out-of-bounds
        let mut oob = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x55; 16])], b"");
        oob[20..24].copy_from_slice(&1024u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&oob),
            Err(MachOCanonicalizeError::InvalidHeader {
                detail: "sizeofcmds-out-of-bounds",
            })
        );

        // sizeofcmds = u32::MAX (overflows or OOB cleanly without panic)
        let mut max_sizeofcmds = build_macho64_le(MH_EXECUTE, &[], b"");
        max_sizeofcmds[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            canonicalize_macho64_le_uuid(&max_sizeofcmds),
            Err(MachOCanonicalizeError::InvalidHeader { .. })
        ));

        // Trailing junk bytes inside load command region (ncmds=1, cmdsize=24, sizeofcmds=32)
        let mut trailing = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x55; 16])], &[0u8; 16]);
        trailing[20..24].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&trailing),
            Err(MachOCanonicalizeError::InvalidHeader {
                detail: "trailing-load-command-bytes",
            })
        );

        // ncmds=0 with non-zero sizeofcmds also fails trailing-load-command-bytes
        let mut zero_ncmds_trailing = build_macho64_le(MH_EXECUTE, &[], &[0u8; 16]);
        zero_ncmds_trailing[20..24].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&zero_ncmds_trailing),
            Err(MachOCanonicalizeError::InvalidHeader {
                detail: "trailing-load-command-bytes",
            })
        );

        // Premature truncation inside load command region (ncmds=2, sizeofcmds=24)
        let mut truncated_lc = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x55; 16])], b"");
        truncated_lc[16..20].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&truncated_lc),
            Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index: 1,
                detail: "truncated-load-command-header",
            })
        );

        // Command cmdsize exceeds sizeofcmds
        let mut cmd_oob = build_macho64_le(MH_EXECUTE, &[build_uuid_cmd([0x55; 16])], &[0u8; 32]);
        cmd_oob[MACHO64_HEADER_BYTES + 4..MACHO64_HEADER_BYTES + 8].copy_from_slice(&32u32.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&cmd_oob),
            Err(MachOCanonicalizeError::InvalidLoadCommand {
                command_index: 0,
                detail: "cmdsize-out-of-bounds",
            })
        );

        // ncmds > MAX_MACHO_LOAD_COMMANDS
        let mut too_many = build_macho64_le(MH_EXECUTE, &[], b"");
        let over_limit = u32::try_from(MAX_MACHO_LOAD_COMMANDS + 1).expect("u32");
        too_many[16..20].copy_from_slice(&over_limit.to_le_bytes());
        assert_eq!(
            canonicalize_macho64_le_uuid(&too_many),
            Err(MachOCanonicalizeError::InvalidHeader {
                detail: "load-command-count-limit-exceeded",
            })
        );
    }

    #[test]
    fn rejects_non_macho64_le_and_truncated_headers_cleanly() {
        // Truncated
        assert!(!has_macho64_le_header(&MACHO64_LE_MAGIC_BYTES));
        assert_eq!(
            canonicalize_macho64_le_uuid(&[0xCF, 0xFA, 0xED, 0xFE]),
            Err(MachOCanonicalizeError::TruncatedHeader { byte_len: 4 })
        );

        // ELF64, Mach-O 32-bit LE, Mach-O 32-bit BE, Mach-O 64-bit BE, Fat/Universal 32/64
        let bad_magics: &[[u8; 4]] = &[
            *b"\x7fELF",
            [0xCE, 0xFA, 0xED, 0xFE], // MH_MAGIC (32-bit LE)
            [0xFE, 0xED, 0xFA, 0xCE], // MH_CIGAM (32-bit BE)
            [0xFE, 0xED, 0xFA, 0xCF], // MH_CIGAM_64 (64-bit BE)
            [0xCA, 0xFE, 0xBA, 0xBE], // FAT_MAGIC (BE)
            [0xBE, 0xBA, 0xFE, 0xCA], // FAT_CIGAM (LE)
            [0xCA, 0xFE, 0xBA, 0xBF], // FAT_MAGIC_64 (BE)
            [0xBF, 0xBA, 0xFE, 0xCA], // FAT_CIGAM_64 (LE)
        ];
        for magic in bad_magics {
            let mut buf = vec![0u8; 64];
            buf[..4].copy_from_slice(magic);
            assert!(!has_macho64_le_header(&buf));
            assert_eq!(canonicalize_macho64_le_uuid(&buf), Err(MachOCanonicalizeError::NotMachO64Le));
        }
    }
}
