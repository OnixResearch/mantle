#![forbid(unsafe_code)]

use std::error::Error;

use mantle_build_contract::binary_purity::BinaryFormat;
use mantle_build_contract::binary_purity::BinaryPurityError;
use mantle_build_contract::binary_purity::ReproDivergenceCause;
use mantle_build_contract::binary_purity::detect_binary_format;
use mantle_build_contract::binary_purity::diff_repro_root_cause;
use mantle_build_contract::binary_purity::scan_host_path_leaks;
use mantle_build_contract::binary_purity::scrub_and_verify_binary;
use mantle_build_contract::binary_purity::verify_pure_binary;
use serde::Serialize;

const ADVERSARIAL_HOST_LEAKS: [&str; 5] = [
    "/home/alice/mantle/src/main.rs",
    "/Users/bob/src/mantle/lib.rs",
    r"C:\Users\carol\work\mantle\target\app.exe",
    "/var/folders/xx/9k8z_tmp/build.o",
    "/Library/Developer/Xcode/DerivedData/Mantle/Build",
];

#[derive(Debug, Serialize)]
struct FormatProofTelemetry {
    format: &'static str,
    before_cause: &'static str,
    before_diff_offset: usize,
    after_identical: bool,
    after_blake3: String,
    scrub_actions_a: usize,
    scrub_actions_b: usize,
    adversarial_leaks_tested: usize,
    adversarial_leaks_rejected: usize,
}

#[derive(Debug, Serialize)]
struct Duel8Telemetry {
    verified_formats: usize,
    total_formats: usize,
    all_before_causes_pinpointed: bool,
    all_after_bit_identical: bool,
    all_witnesses_minted: bool,
    adversarial_matrix_total: usize,
    adversarial_matrix_rejected: usize,
    format_specific_leaks_total: usize,
    format_specific_leaks_rejected: usize,
    formats: Vec<FormatProofTelemetry>,
}

fn push_u16_le(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32_le(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64_le(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_leb128_u32(buf: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Build a realistic ELF64 binary with:
/// - 64-byte ELF64 little-endian header
/// - 1 `PT_NOTE` program header pointing to `.note.gnu.build-id`
/// - 20-byte `NT_GNU_BUILD_ID` note payload
/// - `.text` / `.rodata` payload section
/// - 2 section headers (`SHT_NULL`, `SHT_NOTE`)
fn build_elf64_fixture(build_id: &[u8; 20], rodata: &[u8]) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phdr_size = 56usize;
    let shdr_size = 64usize;

    // ELF note: 12-byte header + 4-byte "GNU\0" + 20-byte build_id = 36 bytes
    let note_offset = ehdr_size + phdr_size; // 120
    let note_size = 36usize;
    let rodata_offset = note_offset + note_size; // 156
    let rodata_padded_len = (rodata.len() + 7) & !7usize;
    let shoff = rodata_offset + rodata_padded_len;

    let mut out = Vec::with_capacity(shoff + 2 * shdr_size);

    // e_ident (16 bytes)
    out.extend_from_slice(b"\x7fELF");
    out.push(2); // ELFCLASS64
    out.push(1); // ELFDATA2LSB
    out.push(1); // EV_CURRENT
    out.push(0); // ELFOSABI_NONE
    out.extend_from_slice(&[0u8; 8]); // padding

    push_u16_le(&mut out, 3); // ET_DYN
    push_u16_le(&mut out, 62); // EM_X86_64
    push_u32_le(&mut out, 1); // EV_CURRENT
    push_u64_le(&mut out, 0x1000); // e_entry
    push_u64_le(&mut out, ehdr_size as u64); // e_phoff
    push_u64_le(&mut out, shoff as u64); // e_shoff
    push_u32_le(&mut out, 0); // e_flags
    push_u16_le(&mut out, ehdr_size as u16); // e_ehsize
    push_u16_le(&mut out, phdr_size as u16); // e_phentsize
    push_u16_le(&mut out, 1); // e_phnum
    push_u16_le(&mut out, shdr_size as u16); // e_shentsize
    push_u16_le(&mut out, 2); // e_shnum
    push_u16_le(&mut out, 0); // e_shstrndx

    // PT_NOTE Program Header (56 bytes)
    push_u32_le(&mut out, 4); // PT_NOTE
    push_u32_le(&mut out, 4); // PF_R
    push_u64_le(&mut out, note_offset as u64); // p_offset
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64); // p_vaddr
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64); // p_paddr
    push_u64_le(&mut out, note_size as u64); // p_filesz
    push_u64_le(&mut out, note_size as u64); // p_memsz
    push_u64_le(&mut out, 4); // p_align

    // NT_GNU_BUILD_ID Note (36 bytes)
    push_u32_le(&mut out, 4); // namesz ("GNU\0")
    push_u32_le(&mut out, 20); // descsz
    push_u32_le(&mut out, 3); // NT_GNU_BUILD_ID
    out.extend_from_slice(b"GNU\0");
    out.extend_from_slice(build_id);

    // Payload (.text + .rodata)
    out.extend_from_slice(rodata);
    while out.len() < shoff {
        out.push(0);
    }

    // Section Header 0: SHT_NULL (64 bytes)
    out.extend_from_slice(&[0u8; 64]);

    // Section Header 1: SHT_NOTE (64 bytes)
    push_u32_le(&mut out, 0); // sh_name
    push_u32_le(&mut out, 7); // SHT_NOTE
    push_u64_le(&mut out, 2); // SHF_ALLOC
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64); // sh_addr
    push_u64_le(&mut out, note_offset as u64); // sh_offset
    push_u64_le(&mut out, note_size as u64); // sh_size
    push_u32_le(&mut out, 0); // sh_link
    push_u32_le(&mut out, 0); // sh_info
    push_u64_le(&mut out, 4); // sh_addralign
    push_u64_le(&mut out, 0); // sh_entsize

    out
}

/// Build a realistic Mach-O 64-bit little-endian binary with:
/// - 32-byte `mach_header_64` (`0xFEEDFACF` in LE bytes `CF FA ED FE`)
/// - `LC_SEGMENT_64` (72 bytes) + `LC_UUID` (`0x1B`, 24 bytes)
/// - Loadable code/data payload
fn build_macho64_fixture(uuid: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let lc_segment_64_size = 72u32;
    let lc_uuid_size = 24u32;
    let sizeofcmds = lc_segment_64_size + lc_uuid_size;

    let mut out = Vec::with_capacity(32 + sizeofcmds as usize + payload.len());

    // mach_header_64 (32 bytes)
    out.extend_from_slice(&0xFEED_FACFu32.to_le_bytes()); // MH_MAGIC_64 (CF FA ED FE)
    push_u32_le(&mut out, 0x0100_000C); // CPU_TYPE_ARM64
    push_u32_le(&mut out, 0); // CPU_SUBTYPE_ARM64_ALL
    push_u32_le(&mut out, 2); // MH_EXECUTE
    push_u32_le(&mut out, 2); // ncmds
    push_u32_le(&mut out, sizeofcmds); // sizeofcmds
    push_u32_le(&mut out, 0x0020_0085); // MH_NOUNDEFS | MH_DYLDLINK | MH_PIE
    push_u32_le(&mut out, 0); // reserved

    // Load command 1: LC_SEGMENT_64 (0x19, 72 bytes)
    push_u32_le(&mut out, 0x19); // LC_SEGMENT_64
    push_u32_le(&mut out, lc_segment_64_size);
    let mut segname = [0u8; 16];
    if let Some(dst) = segname.get_mut(0..6) {
        dst.copy_from_slice(b"__TEXT");
    }
    out.extend_from_slice(&segname);
    push_u64_le(&mut out, 0x1_0000_0000); // vmaddr
    push_u64_le(&mut out, 0x4000); // vmsize
    push_u64_le(&mut out, 0); // fileoff
    push_u64_le(&mut out, (32 + sizeofcmds as usize + payload.len()) as u64); // filesize
    push_u32_le(&mut out, 5); // maxprot (r-x)
    push_u32_le(&mut out, 5); // initprot (r-x)
    push_u32_le(&mut out, 0); // nsects
    push_u32_le(&mut out, 0); // flags

    // Load command 2: LC_UUID (0x1B, 24 bytes)
    push_u32_le(&mut out, 0x1B); // LC_UUID
    push_u32_le(&mut out, lc_uuid_size);
    out.extend_from_slice(uuid);

    // Payload
    out.extend_from_slice(payload);
    out
}

/// Build a realistic PE32+ (64-bit Windows PE/COFF) executable with:
/// - 128-byte DOS stub (`MZ` + `e_lfanew = 0x80`)
/// - `PE\0\0` signature + 20-byte COFF header with injected `TimeDateStamp`
/// - 240-byte PE32+ Optional Header (`0x020B`) with injected `CheckSum`
/// - 1 `.text` section header (40 bytes) + section payload
fn build_pe64_fixture(timestamp: u32, checksum: u32, payload: &[u8]) -> Vec<u8> {
    let e_lfanew: usize = 0x80;
    let opt_size: u16 = 240;

    let mut out = vec![0u8; e_lfanew];
    if let Some(mz) = out.get_mut(0..2) {
        mz.copy_from_slice(b"MZ");
    }
    if let Some(lfa) = out.get_mut(0x3C..0x40) {
        lfa.copy_from_slice(&(e_lfanew as u32).to_le_bytes());
    }

    // PE\0\0 signature
    out.extend_from_slice(b"PE\0\0");

    // COFF File Header (20 bytes)
    push_u16_le(&mut out, 0x8664); // IMAGE_FILE_MACHINE_AMD64
    push_u16_le(&mut out, 1); // NumberOfSections
    push_u32_le(&mut out, timestamp); // TimeDateStamp (at e_lfanew + 8)
    push_u32_le(&mut out, 0); // PointerToSymbolTable
    push_u32_le(&mut out, 0); // NumberOfSymbols
    push_u16_le(&mut out, opt_size); // SizeOfOptionalHeader
    push_u16_le(&mut out, 0x0022); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

    // PE32+ Optional Header (240 bytes)
    let opt_start = out.len();
    out.resize(opt_start + usize::from(opt_size), 0u8);
    if let Some(magic_slot) = out.get_mut(opt_start..opt_start + 2) {
        magic_slot.copy_from_slice(&0x020Bu16.to_le_bytes()); // PE32+
    }
    if let Some(cs_slot) = out.get_mut(opt_start + 64..opt_start + 68) {
        cs_slot.copy_from_slice(&checksum.to_le_bytes()); // CheckSum
    }

    // Section Header 1: `.text` (40 bytes)
    let mut sec = [0u8; 40];
    if let Some(name) = sec.get_mut(0..5) {
        name.copy_from_slice(b".text");
    }
    if let Some(vsize) = sec.get_mut(8..12) {
        vsize.copy_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    if let Some(raw_size) = sec.get_mut(16..20) {
        raw_size.copy_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    let raw_ptr = (out.len() + 40) as u32;
    if let Some(ptr) = sec.get_mut(20..24) {
        ptr.copy_from_slice(&raw_ptr.to_le_bytes());
    }
    out.extend_from_slice(&sec);

    // Payload
    out.extend_from_slice(payload);
    out
}

fn push_ar_padded(buf: &mut Vec<u8>, text: &str, width: usize) {
    let bytes = text.as_bytes();
    let take = bytes.len().min(width);
    if let Some(slice) = bytes.get(0..take) {
        buf.extend_from_slice(slice);
    }
    for _ in take..width {
        buf.push(b' ');
    }
}

/// Build a realistic GNU/BSD `ar` / Rust `.rlib` archive with two members
/// (one odd-sized requiring `\n` padding, one even-sized) and caller-supplied
/// per-build `mtime`, `uid`, `gid`, and `mode`.
fn build_ar_rlib_fixture(mtime: u64, uid: u32, gid: u32, mode: &str, extra_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"!<arch>\n");

    let members: [(&str, &[u8]); 2] = [
        ("lib.rmeta/", b"MANTLE_RMETA_V1_ODD"), // 19 bytes (odd -> newline padded)
        ("crate_unit.o/", extra_payload),
    ];

    for (name, data) in members {
        push_ar_padded(&mut out, name, 16);
        push_ar_padded(&mut out, &mtime.to_string(), 12);
        push_ar_padded(&mut out, &uid.to_string(), 6);
        push_ar_padded(&mut out, &gid.to_string(), 6);
        push_ar_padded(&mut out, mode, 8);
        push_ar_padded(&mut out, &data.len().to_string(), 10);
        out.extend_from_slice(b"`\n");
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

/// Build a realistic WebAssembly v1 binary module with Type, Function, Code
/// standard sections, a `producers` custom section, and a `build_id` custom
/// section carrying per-build random entropy.
fn build_wasm_fixture(build_id: &[u8; 16], producers_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\0asm\x01\x00\x00\x00");

    // Section 1 (Type): 1 func type `() -> ()`
    out.push(1);
    let type_sec = [0x01u8, 0x60, 0x00, 0x00];
    push_leb128_u32(&mut out, type_sec.len() as u32);
    out.extend_from_slice(&type_sec);

    // Section 3 (Function): 1 function of type 0
    out.push(3);
    let func_sec = [0x01u8, 0x00];
    push_leb128_u32(&mut out, func_sec.len() as u32);
    out.extend_from_slice(&func_sec);

    // Section 10 (Code): 1 empty body (nop, end)
    out.push(10);
    let code_sec = [0x01u8, 0x03, 0x00, 0x01, 0x0B];
    push_leb128_u32(&mut out, code_sec.len() as u32);
    out.extend_from_slice(&code_sec);

    // Custom section 0: `build_id`
    let mut build_id_sec = Vec::new();
    let bid_name = b"build_id";
    push_leb128_u32(&mut build_id_sec, bid_name.len() as u32);
    build_id_sec.extend_from_slice(bid_name);
    build_id_sec.extend_from_slice(build_id);
    out.push(0);
    push_leb128_u32(&mut out, build_id_sec.len() as u32);
    out.extend_from_slice(&build_id_sec);

    // Custom section 0: `producers`
    let mut prod_sec = Vec::new();
    let prod_name = b"producers";
    push_leb128_u32(&mut prod_sec, prod_name.len() as u32);
    prod_sec.extend_from_slice(prod_name);
    prod_sec.extend_from_slice(producers_payload);
    out.push(0);
    push_leb128_u32(&mut out, prod_sec.len() as u32);
    out.extend_from_slice(&prod_sec);

    out
}

struct FormatTestCase {
    label: &'static str,
    expected_format: BinaryFormat,
    expected_cause: ReproDivergenceCause,
    raw_a: Vec<u8>,
    raw_b: Vec<u8>,
}

#[test]
fn undeniable_multi_os_binary_purity_proof() -> Result<(), Box<dyn Error>> {
    let clean_code = b"mantle-hermetic-code-v1\0\x90\x90\xC3\0";

    // Build all 5 realistic format pairs with hostile per-build entropy.
    let elf_a = build_elf64_fixture(&[0x11; 20], clean_code);
    let elf_b = build_elf64_fixture(&[0xEE; 20], clean_code);

    let macho_a = build_macho64_fixture(&[0xAA; 16], clean_code);
    let macho_b = build_macho64_fixture(&[0x55; 16], clean_code);

    let pe_a = build_pe64_fixture(0x6710_1111, 0xDEAD_0001, clean_code);
    let pe_b = build_pe64_fixture(0x6720_9999, 0xBEEF_0002, clean_code);

    let ar_a = build_ar_rlib_fixture(1_730_000_111, 1000, 1000, "100755", clean_code);
    let ar_b = build_ar_rlib_fixture(1_739_999_888, 501, 20, "100600", clean_code);

    let wasm_a = build_wasm_fixture(&[0x22; 16], b"mantle-rustc-1.90");
    let wasm_b = build_wasm_fixture(&[0xCC; 16], b"mantle-rustc-1.90");

    let cases: [FormatTestCase; 5] = [
        FormatTestCase {
            label: "elf64",
            expected_format: BinaryFormat::Elf64,
            expected_cause: ReproDivergenceCause::ElfBuildIdDrift,
            raw_a: elf_a,
            raw_b: elf_b,
        },
        FormatTestCase {
            label: "mach_o_64",
            expected_format: BinaryFormat::MachO64,
            expected_cause: ReproDivergenceCause::MachOUuidDrift,
            raw_a: macho_a,
            raw_b: macho_b,
        },
        FormatTestCase {
            label: "pe_coff",
            expected_format: BinaryFormat::PeCoff,
            expected_cause: ReproDivergenceCause::PeTimeDateStampDrift,
            raw_a: pe_a,
            raw_b: pe_b,
        },
        FormatTestCase {
            label: "ar_archive",
            expected_format: BinaryFormat::ArArchive,
            expected_cause: ReproDivergenceCause::ArHeaderMetadataDrift,
            raw_a: ar_a,
            raw_b: ar_b,
        },
        FormatTestCase {
            label: "wasm",
            expected_format: BinaryFormat::Wasm,
            expected_cause: ReproDivergenceCause::WasmCustomSectionDrift,
            raw_a: wasm_a,
            raw_b: wasm_b,
        },
    ];

    let mut telemetry_rows: Vec<FormatProofTelemetry> = Vec::new();
    let mut verified_formats = 0usize;
    let mut all_before_causes_pinpointed = true;
    let mut all_after_bit_identical = true;
    let mut all_witnesses_minted = true;
    let mut adversarial_matrix_total = 0usize;
    let mut adversarial_matrix_rejected = 0usize;

    for FormatTestCase {
        label,
        expected_format,
        expected_cause,
        raw_a,
        raw_b,
    } in cases
    {
        assert_eq!(detect_binary_format(&raw_a)?, expected_format);
        assert_eq!(detect_binary_format(&raw_b)?, expected_format);
        assert_ne!(raw_a, raw_b, "{label} pair must start non-identical");

        // (a) Before scrubbing: diff_repro_root_cause pinpoints exact root cause.
        let before_diff = diff_repro_root_cause(&raw_a, &raw_b);
        assert!(!before_diff.identical);
        assert_eq!(before_diff.format_a, Some(expected_format));
        assert_eq!(before_diff.format_b, Some(expected_format));
        assert_eq!(before_diff.cause, expected_cause, "unexpected before-scrub cause for {label}: {before_diff:?}");
        let before_offset = before_diff.first_diff_offset.ok_or("missing before-scrub first_diff_offset")?;
        if before_diff.cause != expected_cause {
            all_before_causes_pinpointed = false;
        }

        // Unscrubbed artifacts must be rejected by strict verify_pure_binary.
        let unverified = verify_pure_binary(&raw_a);
        assert!(
            matches!(
                unverified,
                Err(BinaryPurityError::UnscrubbedMetadata { format, .. }) if format == expected_format
            ),
            "unscrubbed {label} must fail verify_pure_binary"
        );

        // (b) After Mantle deterministic scrubbing: 100% bit-for-bit identical + witness minted.
        let witness_a = scrub_and_verify_binary(&raw_a)?;
        let witness_b = scrub_and_verify_binary(&raw_b)?;
        assert_eq!(witness_a.format(), expected_format);
        assert_eq!(witness_b.format(), expected_format);
        assert!(witness_a.scrub_actions_applied() > 0);
        assert!(witness_b.scrub_actions_applied() > 0);
        assert_eq!(witness_a.as_bytes(), witness_b.as_bytes());
        assert_eq!(witness_a.blake3_digest(), witness_b.blake3_digest());
        assert_eq!(witness_a.blake3_hex(), witness_b.blake3_hex());
        assert_eq!(witness_a.byte_len(), raw_a.len());

        let after_diff = diff_repro_root_cause(witness_a.as_bytes(), witness_b.as_bytes());
        assert!(after_diff.identical);
        assert_eq!(after_diff.cause, ReproDivergenceCause::Identical);
        assert_eq!(after_diff.first_diff_offset, None);

        // Idempotence: verify_pure_binary succeeds on already-scrubbed bytes with 0 new scrub actions.
        let reverified = verify_pure_binary(witness_a.as_bytes())?;
        assert_eq!(reverified.scrub_actions_applied(), 0);
        assert_eq!(reverified.blake3_digest(), witness_a.blake3_digest());

        let identical = witness_a.as_bytes() == witness_b.as_bytes();
        if !identical {
            all_after_bit_identical = false;
        }
        if reverified.blake3_digest() != witness_a.blake3_digest() {
            all_witnesses_minted = false;
        }

        // (c) Adversarial Leak Rejection across all 5 host leak payloads on this format.
        let mut fmt_leaks_tested = 0usize;
        let mut fmt_leaks_rejected = 0usize;
        for leak_str in ADVERSARIAL_HOST_LEAKS {
            let poisoned = match expected_format {
                BinaryFormat::Elf64 => build_elf64_fixture(&[0x11; 20], leak_str.as_bytes()),
                BinaryFormat::MachO64 => build_macho64_fixture(&[0xAA; 16], leak_str.as_bytes()),
                BinaryFormat::PeCoff => build_pe64_fixture(0x6710_1111, 0xDEAD_0001, leak_str.as_bytes()),
                BinaryFormat::ArArchive => {
                    build_ar_rlib_fixture(1_730_000_111, 1000, 1000, "100644", leak_str.as_bytes())
                }
                BinaryFormat::Wasm => build_wasm_fixture(&[0x22; 16], leak_str.as_bytes()),
            };
            fmt_leaks_tested = fmt_leaks_tested.saturating_add(1);
            adversarial_matrix_total = adversarial_matrix_total.saturating_add(1);
            let res = scrub_and_verify_binary(&poisoned);
            assert!(
                matches!(
                    res,
                    Err(BinaryPurityError::HostPathLeakDetected { format, ref leaks })
                        if format == expected_format && !leaks.is_empty()
                ),
                "expected fail-closed leak rejection for {label} with payload `{leak_str}`, got {res:?}"
            );
            fmt_leaks_rejected = fmt_leaks_rejected.saturating_add(1);
            adversarial_matrix_rejected = adversarial_matrix_rejected.saturating_add(1);
        }

        verified_formats = verified_formats.saturating_add(1);
        telemetry_rows.push(FormatProofTelemetry {
            format: label,
            before_cause: before_diff.cause.as_str(),
            before_diff_offset: before_offset,
            after_identical: identical,
            after_blake3: witness_a.blake3_hex(),
            scrub_actions_a: witness_a.scrub_actions_applied(),
            scrub_actions_b: witness_b.scrub_actions_applied(),
            adversarial_leaks_tested: fmt_leaks_tested,
            adversarial_leaks_rejected: fmt_leaks_rejected,
        });
    }

    // Format-specific extra adversarial leaks (CommandLineTools, Program Files, .pdb, /tmp/, WASM
    // debug).
    let format_specific_cases: [(BinaryFormat, Vec<u8>); 6] = [
        (
            BinaryFormat::MachO64,
            build_macho64_fixture(&[0x33; 16], b"/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"),
        ),
        (BinaryFormat::PeCoff, build_pe64_fixture(0, 0, br"C:\Program Files\LLVM\bin\lld-link.exe")),
        (BinaryFormat::PeCoff, build_pe64_fixture(0, 0, br"D:\ci\workspace\target\release\mantle.pdb")),
        (BinaryFormat::Elf64, build_elf64_fixture(&[0x44; 20], b"/tmp/mantle-sandbox-999/obj.o")),
        (
            BinaryFormat::ArArchive,
            build_ar_rlib_fixture(0, 0, 0, "100644", b"C:/Users/dev/cargo/registry/crate.rs"),
        ),
        (BinaryFormat::Wasm, build_wasm_fixture(&[0x55; 16], b"/tmp/wasm-bindgen-scratch/mod.rs")),
    ];

    let format_specific_leaks_total = format_specific_cases.len();
    let mut format_specific_leaks_rejected = 0usize;
    for (expected_fmt, poisoned) in format_specific_cases {
        let res = scrub_and_verify_binary(&poisoned);
        assert!(
            matches!(
                res,
                Err(BinaryPurityError::HostPathLeakDetected { format, ref leaks })
                    if format == expected_fmt && !leaks.is_empty()
            ),
            "expected format-specific leak rejection for {expected_fmt:?}, got {res:?}"
        );
        format_specific_leaks_rejected = format_specific_leaks_rejected.saturating_add(1);
    }

    assert_eq!(verified_formats, 5);
    assert_eq!(adversarial_matrix_total, 25);
    assert_eq!(adversarial_matrix_rejected, 25);
    assert_eq!(format_specific_leaks_rejected, format_specific_leaks_total);

    let telemetry = Duel8Telemetry {
        verified_formats,
        total_formats: 5,
        all_before_causes_pinpointed,
        all_after_bit_identical,
        all_witnesses_minted,
        adversarial_matrix_total,
        adversarial_matrix_rejected,
        format_specific_leaks_total,
        format_specific_leaks_rejected,
        formats: telemetry_rows,
    };
    let json = serde_json::to_string(&telemetry)?;
    println!("DUEL_8_JSON:{json}");

    Ok(())
}

#[test]
fn diffoscope_classifies_host_leaks_and_raw_byte_divergence() {
    let leak_a = build_wasm_fixture(&[0x11; 16], b"/home/alice/project/lib.rs");
    let leak_b = build_wasm_fixture(&[0x11; 16], b"/home/bob00/project/lib.rs");
    let report = diff_repro_root_cause(&leak_a, &leak_b);
    assert!(!report.identical);
    assert_eq!(report.cause, ReproDivergenceCause::EmbeddedHostPathLeak);
    assert!(report.first_diff_offset.is_some());
    assert!(report.diagnostic_hint.contains("/home/"));

    let raw_a = build_elf64_fixture(&[0x11; 20], b"clean-payload-alpha");
    let raw_b = build_elf64_fixture(&[0x11; 20], b"clean-payload-bravo");
    let raw_report = diff_repro_root_cause(&raw_a, &raw_b);
    assert!(!raw_report.identical);
    assert_eq!(raw_report.cause, ReproDivergenceCause::RawByteDivergence);
    assert!(raw_report.first_diff_offset.is_some());
}

#[test]
fn big_endian_macho64_and_utf16le_pe_leaks_handled_fail_closed() -> Result<(), Box<dyn Error>> {
    // Big-endian Mach-O 64-bit (`0xFEEDFACF` big-endian bytes FE ED FA CF)
    let mut be_a = Vec::new();
    be_a.extend_from_slice(&0xFEED_FACFu32.to_be_bytes());
    be_a.extend_from_slice(&0x0100_0007u32.to_be_bytes()); // cputype
    be_a.extend_from_slice(&0u32.to_be_bytes()); // cpusubtype
    be_a.extend_from_slice(&2u32.to_be_bytes()); // filetype
    be_a.extend_from_slice(&1u32.to_be_bytes()); // ncmds
    be_a.extend_from_slice(&24u32.to_be_bytes()); // sizeofcmds
    be_a.extend_from_slice(&0u32.to_be_bytes()); // flags
    be_a.extend_from_slice(&0u32.to_be_bytes()); // reserved
    be_a.extend_from_slice(&0x1Bu32.to_be_bytes()); // LC_UUID
    be_a.extend_from_slice(&24u32.to_be_bytes()); // cmdsize
    be_a.extend_from_slice(&[0x12u8; 16]);
    be_a.extend_from_slice(b"big-endian-macho-text");

    let mut be_b = be_a.clone();
    if let Some(uuid_slot) = be_b.get_mut(40..56) {
        uuid_slot.copy_from_slice(&[0x99u8; 16]);
    }

    let diff = diff_repro_root_cause(&be_a, &be_b);
    assert_eq!(diff.cause, ReproDivergenceCause::MachOUuidDrift);
    assert_eq!(diff.first_diff_offset, Some(40));

    let pure_a = scrub_and_verify_binary(&be_a)?;
    let pure_b = scrub_and_verify_binary(&be_b)?;
    assert_eq!(pure_a.as_bytes(), pure_b.as_bytes());
    assert_eq!(pure_a.blake3_digest(), pure_b.blake3_digest());

    // UTF-16LE `C:\Users\carol` inside PE64
    let mut utf16_payload = Vec::new();
    for ch in r"C:\Users\carol\app.exe".encode_utf16() {
        utf16_payload.extend_from_slice(&ch.to_le_bytes());
    }
    let pe_utf16 = build_pe64_fixture(0, 0, &utf16_payload);
    let leaks = scan_host_path_leaks(&pe_utf16, Some(BinaryFormat::PeCoff));
    assert!(!leaks.is_empty());
    assert!(matches!(
        scrub_and_verify_binary(&pe_utf16),
        Err(BinaryPurityError::HostPathLeakDetected {
            format: BinaryFormat::PeCoff,
            ..
        })
    ));

    Ok(())
}

#[test]
fn malformed_artifacts_rejected_fail_closed() {
    assert_eq!(scrub_and_verify_binary(&[]), Err(BinaryPurityError::EmptyArtifact));
    assert_eq!(scrub_and_verify_binary(b"NOT_A_KNOWN_BINARY"), Err(BinaryPurityError::UnknownBinaryFormat));

    // Truncated ELF64 header
    assert!(matches!(
        scrub_and_verify_binary(b"\x7fELF\x02\x01\x01"),
        Err(BinaryPurityError::MalformedFormat {
            format: BinaryFormat::Elf64,
            ..
        })
    ));

    // Bad `ar` odd-sized padding byte (space instead of newline)
    let mut bad_ar = build_ar_rlib_fixture(0, 0, 0, "100644", b"even");
    if let Some(pad) = bad_ar.get_mut(8 + 60 + 19) {
        *pad = b' ';
    }
    assert!(matches!(
        scrub_and_verify_binary(&bad_ar),
        Err(BinaryPurityError::MalformedFormat {
            format: BinaryFormat::ArArchive,
            ..
        })
    ));

    // Malformed WASM truncated section
    assert!(matches!(
        scrub_and_verify_binary(b"\0asm\x01\x00\x00\x00\x00\x10\x04name"),
        Err(BinaryPurityError::MalformedFormat {
            format: BinaryFormat::Wasm,
            ..
        })
    ));

    // Malformed PE missing PE\0\0 signature
    let mut bad_pe = vec![0u8; 128];
    if let Some(mz) = bad_pe.get_mut(0..2) {
        mz.copy_from_slice(b"MZ");
    }
    if let Some(lfa) = bad_pe.get_mut(0x3C..0x40) {
        lfa.copy_from_slice(&0x80u32.to_le_bytes());
    }
    assert!(matches!(
        scrub_and_verify_binary(&bad_pe),
        Err(BinaryPurityError::MalformedFormat {
            format: BinaryFormat::PeCoff,
            ..
        })
    ));
}
