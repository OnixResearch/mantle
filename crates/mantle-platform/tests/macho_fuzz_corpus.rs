#![forbid(unsafe_code)]

//! Deterministic adversarial fuzz-corpus regression suite for pure-Rust
//! Mach-O 64-bit (`arm64` and `x86_64`) parsing, relocation, and Apple Silicon
//! ad-hoc `LC_CODE_SIGNATURE` signing/verification.

use mantle_platform::MachO64Arch;
use mantle_platform::MachOPathCommandKind;
use mantle_platform::MachORelocateError;
use mantle_platform::MachORelocateMode;
use mantle_platform::MachORelocateOptions;
use mantle_platform::inspect_macho64;
use mantle_platform::macho_relocate::CS_ADHOC;
use mantle_platform::macho_relocate::CS_CODEDIRECTORY_VERSION;
use mantle_platform::macho_relocate::CS_HASHTYPE_SHA256;
use mantle_platform::macho_relocate::CS_MAGIC_CODEDIRECTORY;
use mantle_platform::macho_relocate::CS_MAGIC_EMBEDDED_SIGNATURE;
use mantle_platform::macho_relocate::CS_PAGE_SIZE_4K;
use mantle_platform::macho_relocate::CS_PAGE_SIZE_SHIFT_4K;
use mantle_platform::macho_relocate::CS_SHA256_HASH_SIZE;
use mantle_platform::macho_relocate::FAT_CIGAM;
use mantle_platform::macho_relocate::FAT_CIGAM_64;
use mantle_platform::macho_relocate::FAT_MAGIC;
use mantle_platform::macho_relocate::FAT_MAGIC_64;
use mantle_platform::macho_relocate::LC_CODE_SIGNATURE;
use mantle_platform::macho_relocate::LC_ID_DYLIB;
use mantle_platform::macho_relocate::LC_LOAD_DYLIB;
use mantle_platform::macho_relocate::LC_LOAD_WEAK_DYLIB;
use mantle_platform::macho_relocate::LC_REEXPORT_DYLIB;
use mantle_platform::macho_relocate::LC_RPATH;
use mantle_platform::macho_relocate::LC_SEGMENT_64;
use mantle_platform::macho_relocate::MH_DYLIB;
use mantle_platform::macho_relocate::MH_EXECUTE;
use mantle_platform::macho_relocate::MH_MAGIC_64;
use mantle_platform::macho_relocate::sha256;
use mantle_platform::relocate_macho64;
use mantle_platform::verify_macho64_adhoc_signature;
use mantle_platform::verify_relocatable_macho64;

const MACH_HEADER_64_SIZE: usize = 32;
const DYLIB_FIXED_SIZE: usize = 24;
const RPATH_FIXED_SIZE: usize = 12;
const SEGMENT_64_FIXED_SIZE: usize = 72;
const SECTION_64_SIZE: usize = 80;
const LINKEDIT_DATA_CMD_SIZE: usize = 16;
const MAX_IDENTIFIER_BYTES: usize = 4_096;
const MAX_REL_UP_DEPTH: usize = 64;

struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "PRNG bound must be non-zero");
        (self.next_u64() as usize) % bound
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() & 0xFF) as u8
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for slot in buf.iter_mut() {
            *slot = self.next_u8();
        }
    }
}

fn write_u32_le(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn write_u32_be(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn write_u64_be(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
}

fn align_up_u64(value: u64, align: u64) -> u64 {
    let mask = align - 1;
    (value + mask) & !mask
}

fn make_dylib_cmd(cmd: u32, path: &str) -> Vec<u8> {
    let needed = DYLIB_FIXED_SIZE + path.len() + 1;
    let aligned = (needed + 7) & !7;
    let mut buf = vec![0u8; aligned];
    write_u32_le(&mut buf, 0, cmd);
    write_u32_le(&mut buf, 4, aligned as u32);
    write_u32_le(&mut buf, 8, DYLIB_FIXED_SIZE as u32);
    write_u32_le(&mut buf, 12, 2);
    write_u32_le(&mut buf, 16, 0x0001_0000);
    write_u32_le(&mut buf, 20, 0x0001_0000);
    buf[DYLIB_FIXED_SIZE..DYLIB_FIXED_SIZE + path.len()].copy_from_slice(path.as_bytes());
    buf
}

fn make_rpath_cmd(path: &str) -> Vec<u8> {
    let needed = RPATH_FIXED_SIZE + path.len() + 1;
    let aligned = (needed + 7) & !7;
    let mut buf = vec![0u8; aligned];
    write_u32_le(&mut buf, 0, LC_RPATH);
    write_u32_le(&mut buf, 4, aligned as u32);
    write_u32_le(&mut buf, 8, RPATH_FIXED_SIZE as u32);
    buf[RPATH_FIXED_SIZE..RPATH_FIXED_SIZE + path.len()].copy_from_slice(path.as_bytes());
    buf
}

fn make_segment_64_cmd(
    segname: &str,
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    sections: &[(&str, u64, u64, u32)],
) -> Vec<u8> {
    let cmdsize = SEGMENT_64_FIXED_SIZE + sections.len() * SECTION_64_SIZE;
    let mut buf = vec![0u8; cmdsize];
    write_u32_le(&mut buf, 0, LC_SEGMENT_64);
    write_u32_le(&mut buf, 4, cmdsize as u32);
    let seg_bytes = segname.as_bytes();
    buf[8..8 + seg_bytes.len()].copy_from_slice(seg_bytes);
    write_u64_le(&mut buf, 24, vmaddr);
    write_u64_le(&mut buf, 32, vmsize);
    write_u64_le(&mut buf, 40, fileoff);
    write_u64_le(&mut buf, 48, filesize);
    write_u32_le(&mut buf, 56, 5);
    write_u32_le(&mut buf, 60, 5);
    write_u32_le(&mut buf, 64, sections.len() as u32);
    for (idx, &(sectname, addr, size, offset)) in sections.iter().enumerate() {
        let off = SEGMENT_64_FIXED_SIZE + idx * SECTION_64_SIZE;
        buf[off..off + sectname.len()].copy_from_slice(sectname.as_bytes());
        buf[off + 16..off + 16 + seg_bytes.len()].copy_from_slice(seg_bytes);
        write_u64_le(&mut buf, off + 32, addr);
        write_u64_le(&mut buf, off + 40, size);
        write_u32_le(&mut buf, off + 48, offset);
        write_u32_le(&mut buf, off + 52, 2);
        write_u32_le(&mut buf, off + 64, 0x8000_0400);
    }
    buf
}

fn make_code_sig_cmd(dataoff: u32, datasize: u32) -> Vec<u8> {
    let mut buf = vec![0u8; LINKEDIT_DATA_CMD_SIZE];
    write_u32_le(&mut buf, 0, LC_CODE_SIGNATURE);
    write_u32_le(&mut buf, 4, LINKEDIT_DATA_CMD_SIZE as u32);
    write_u32_le(&mut buf, 8, dataoff);
    write_u32_le(&mut buf, 12, datasize);
    buf
}

fn append_load_command_in_header_padding(base: &[u8], extra_cmd: &[u8]) -> Option<Vec<u8>> {
    if base.len() < MACH_HEADER_64_SIZE || !extra_cmd.len().is_multiple_of(8) {
        return None;
    }
    let ncmds = u32::from_le_bytes([base[16], base[17], base[18], base[19]]);
    let sizeofcmds = u32::from_le_bytes([base[20], base[21], base[22], base[23]]) as usize;
    let insert_at = MACH_HEADER_64_SIZE.checked_add(sizeofcmds)?;
    let new_end = insert_at.checked_add(extra_cmd.len())?;
    if new_end > 0x1000 || new_end > base.len() {
        return None;
    }
    let mut out = base.to_vec();
    write_u32_le(&mut out, 16, ncmds.checked_add(1)?);
    write_u32_le(&mut out, 20, u32::try_from(sizeofcmds.checked_add(extra_cmd.len())?).ok()?);
    out[insert_at..new_end].copy_from_slice(extra_cmd);
    Some(out)
}

fn build_synthetic_macho64_with_text_offset(
    arch: MachO64Arch,
    filetype: u32,
    text_section_offset: u32,
    text_pages: usize,
    linkedit_len: usize,
    path_commands: Vec<Vec<u8>>,
) -> Vec<u8> {
    let text_segment_size: u64 = (text_pages as u64) * (CS_PAGE_SIZE_4K as u64);
    assert!(text_segment_size > u64::from(text_section_offset));

    let mut cmds = Vec::new();
    cmds.push(make_segment_64_cmd("__PAGEZERO", 0, 0x1_0000_0000, 0, 0, &[]));
    let text_sect_size = text_segment_size - u64::from(text_section_offset);
    cmds.push(make_segment_64_cmd("__TEXT", 0x1_0000_0000, text_segment_size, 0, text_segment_size, &[(
        "__text",
        0x1_0000_0000 + u64::from(text_section_offset),
        text_sect_size,
        text_section_offset,
    )]));
    let linkedit_off = text_segment_size;
    let linkedit_filesize = linkedit_len as u64;
    let linkedit_vmsize = align_up_u64(linkedit_filesize.max(1), arch.segment_page_size());
    cmds.push(make_segment_64_cmd(
        "__LINKEDIT",
        0x1_0000_0000 + text_segment_size,
        linkedit_vmsize,
        linkedit_off,
        linkedit_filesize,
        &[],
    ));
    cmds.extend(path_commands);

    let ncmds = cmds.len() as u32;
    let sizeofcmds: u32 = cmds.iter().map(|c| c.len() as u32).sum();
    assert!(MACH_HEADER_64_SIZE + (sizeofcmds as usize) <= (text_section_offset as usize));

    let total_len = (linkedit_off + linkedit_filesize) as usize;
    let mut buf = vec![0u8; total_len];
    write_u32_le(&mut buf, 0, MH_MAGIC_64);
    write_u32_le(&mut buf, 4, arch.cputype());
    write_u32_le(&mut buf, 8, 0);
    write_u32_le(&mut buf, 12, filetype);
    write_u32_le(&mut buf, 16, ncmds);
    write_u32_le(&mut buf, 20, sizeofcmds);
    write_u32_le(&mut buf, 24, 0x0020_0085);

    let mut cursor = MACH_HEADER_64_SIZE;
    for cmd in &cmds {
        buf[cursor..cursor + cmd.len()].copy_from_slice(cmd);
        cursor += cmd.len();
    }

    let text_start = text_section_offset as usize;
    let text_end = text_segment_size as usize;
    for (i, word) in buf[text_start..text_end].chunks_exact_mut(4).enumerate() {
        let base_word = match arch {
            MachO64Arch::Arm64Darwin => 0xD503_201Fu32,
            MachO64Arch::X86_64Darwin => 0x9090_9090u32,
        };
        let insn = base_word.wrapping_add((i as u32).wrapping_mul(0x0001_0101));
        word.copy_from_slice(&insn.to_le_bytes());
    }

    let le_start = linkedit_off as usize;
    for (i, byte) in buf[le_start..total_len].iter_mut().enumerate() {
        *byte = (0xA5u8).wrapping_add((i as u8).wrapping_mul(17));
    }
    buf
}

fn build_synthetic_macho64(
    arch: MachO64Arch,
    filetype: u32,
    text_pages: usize,
    linkedit_len: usize,
    path_commands: Vec<Vec<u8>>,
) -> Vec<u8> {
    build_synthetic_macho64_with_text_offset(arch, filetype, 0x1000, text_pages, linkedit_len, path_commands)
}

fn sample_arm64_fixture() -> Vec<u8> {
    build_synthetic_macho64(MachO64Arch::Arm64Darwin, MH_EXECUTE, 5, 517, vec![
        make_dylib_cmd(LC_ID_DYLIB, "/nix/store/0123456789abcdef0123456789abcdef-app-1.0/lib/libapp.dylib"),
        make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.2/lib/libfoo.dylib"),
        make_dylib_cmd(LC_LOAD_WEAK_DYLIB, "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-opt-2.0/lib/libopt.dylib"),
        make_dylib_cmd(LC_REEXPORT_DYLIB, "/nix/store/cccccccccccccccccccccccccccccccc-reexp-3.0/lib/libreexp.dylib"),
        make_dylib_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"),
        make_rpath_cmd("/mantle/store/dddddddddddddddddddddddddddddddd-deps-1.0/lib"),
    ])
}

fn sample_x86_64_fixture() -> Vec<u8> {
    build_synthetic_macho64(MachO64Arch::X86_64Darwin, MH_DYLIB, 4, 333, vec![
        make_dylib_cmd(LC_ID_DYLIB, "/nix/store/11111111111111111111111111111111-zstd-1.5/lib/libzstd.1.dylib"),
        make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/22222222222222222222222222222222-lz4-1.9/lib/liblz4.dylib"),
        make_dylib_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"),
        make_rpath_cmd("/nix/store/22222222222222222222222222222222-lz4-1.9/lib"),
    ])
}

fn mode_for_index(idx: usize) -> MachORelocateOptions {
    let mode = match idx % 5 {
        0 => MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
        1 => MachORelocateMode::LoaderPathStoreRelative { up_depth: 2 },
        2 => MachORelocateMode::RpathBasename { rpath_up_depth: 1 },
        3 => MachORelocateMode::RpathPackageRelative { rpath_up_depth: 1 },
        _ => MachORelocateMode::RpathStoreRelative { rpath_up_depth: 2 },
    };
    MachORelocateOptions {
        mode,
        code_sign_identifier: format!("dev.mantle.fuzz.id-{idx}"),
    }
}

fn exercise_all_macho_apis(case_label: &str, bytes: &[u8], opts: &MachORelocateOptions) -> (bool, bool, bool, bool) {
    let inspect_res = inspect_macho64(bytes);
    let sig_res = verify_macho64_adhoc_signature(bytes);
    let reloc_verify_res = verify_relocatable_macho64(bytes);
    let reloc_res = relocate_macho64(bytes, opts);

    if let Ok(ref verified) = reloc_verify_res {
        for (kind, value) in &verified.path_commands {
            assert!(
                !value.contains("/nix/store/") && !value.contains("/mantle/store/"),
                "{case_label}: verify_relocatable_macho64 accepted forbidden store ref in {}: {value}",
                kind.as_str()
            );
        }
        assert!(
            sig_res.is_ok(),
            "{case_label}: verify_relocatable_macho64 succeeded but verify_macho64_adhoc_signature failed"
        );
    }

    if let Ok((ref relocated_bytes, ref report)) = reloc_res {
        let verified = verify_relocatable_macho64(relocated_bytes)
            .unwrap_or_else(|err| panic!("{case_label}: relocate_macho64 output failed re-verification: {err}"));
        let verified_sig = verify_macho64_adhoc_signature(relocated_bytes)
            .unwrap_or_else(|err| panic!("{case_label}: relocate_macho64 output failed signature verify: {err}"));
        assert_eq!(verified_sig.cd_hash_sha256, report.code_signature.cd_hash_sha256);
        assert_eq!(verified.arch, report.arch);
    }

    (inspect_res.is_ok(), sig_res.is_ok(), reloc_verify_res.is_ok(), reloc_res.is_ok())
}

fn corrupt_macho_structured_field(seed: &[u8], rng: &mut XorShift64, case_idx: usize) -> Vec<u8> {
    let mut buf = seed.to_vec();
    let extreme_u32s = [
        0u32,
        1,
        3,
        4,
        7,
        8,
        12,
        15,
        16,
        20,
        24,
        31,
        32,
        43,
        44,
        72,
        87,
        88,
        4_096,
        4_097,
        0x7FFF_FFFF,
        u32::MAX - 7,
        u32::MAX,
    ];
    let extreme_u64s = [
        0u64,
        1,
        16,
        32,
        0x1000,
        0x4000,
        u64::from(u32::MAX),
        0x7FFF_FFFF_FFFF_FFFF,
        u64::MAX - 0xFFF,
        u64::MAX,
    ];
    let pick_u32 = extreme_u32s[rng.next_usize(extreme_u32s.len())];
    let pick_u64 = extreme_u64s[rng.next_usize(extreme_u64s.len())];

    match case_idx % 15 {
        0 => write_u32_le(&mut buf, 0, pick_u32),  // magic
        1 => write_u32_le(&mut buf, 4, pick_u32),  // cputype
        2 => write_u32_le(&mut buf, 16, pick_u32), // ncmds
        3 => write_u32_le(&mut buf, 20, pick_u32), // sizeofcmds
        4 => {
            // Corrupt first load command id or cmdsize.
            let field_off = if rng.next_usize(2) == 0 { 0 } else { 4 };
            write_u32_le(&mut buf, MACH_HEADER_64_SIZE + field_off, pick_u32);
        }
        5 => {
            // Corrupt __TEXT segment (2nd command, offset 32 + 72 = 104): vmsize / fileoff / filesize / nsects.
            let text_base = MACH_HEADER_64_SIZE + SEGMENT_64_FIXED_SIZE;
            match rng.next_usize(4) {
                0 => write_u64_le(&mut buf, text_base + 32, pick_u64),
                1 => write_u64_le(&mut buf, text_base + 40, pick_u64),
                2 => write_u64_le(&mut buf, text_base + 48, pick_u64),
                _ => write_u32_le(&mut buf, text_base + 64, pick_u32),
            }
        }
        6 => {
            // Corrupt __text section (inside __TEXT at 104 + 72 = 176): size, offset, flags.
            let sec_base = MACH_HEADER_64_SIZE + SEGMENT_64_FIXED_SIZE + SEGMENT_64_FIXED_SIZE;
            match rng.next_usize(3) {
                0 => write_u64_le(&mut buf, sec_base + 40, pick_u64),
                1 => write_u32_le(&mut buf, sec_base + 48, pick_u32),
                _ => write_u32_le(&mut buf, sec_base + 64, pick_u32),
            }
        }
        7 => {
            // Corrupt __LINKEDIT segment (3rd command, offset 32 + 72 + 152 = 256).
            let le_base = MACH_HEADER_64_SIZE + SEGMENT_64_FIXED_SIZE + (SEGMENT_64_FIXED_SIZE + SECTION_64_SIZE);
            match rng.next_usize(3) {
                0 => write_u64_le(&mut buf, le_base + 32, pick_u64),
                1 => write_u64_le(&mut buf, le_base + 40, pick_u64),
                _ => write_u64_le(&mut buf, le_base + 48, pick_u64),
            }
        }
        8 => {
            // Corrupt first path command (4th command, offset 32 + 72 + 152 + 72 = 328): stroff or string
            // bytes.
            let path_base = MACH_HEADER_64_SIZE + SEGMENT_64_FIXED_SIZE * 3 + SECTION_64_SIZE;
            match rng.next_usize(3) {
                0 => write_u32_le(&mut buf, path_base + 8, pick_u32),
                1 => {
                    // Strip NUL terminators in path command.
                    let end = (path_base + 64).min(buf.len());
                    for b in &mut buf[path_base + 24..end] {
                        if *b == 0 {
                            *b = b'X';
                        }
                    }
                }
                _ => {
                    // Inject invalid UTF-8 in path command string.
                    if path_base + 26 < buf.len() {
                        buf[path_base + 24] = 0xFF;
                        buf[path_base + 25] = 0xFE;
                    }
                }
            }
        }
        9 => {
            // Corrupt LC_CODE_SIGNATURE if present in signed seed, else inject a bad LC_CODE_SIGNATURE.
            if let Ok(insp) = inspect_macho64(&buf)
                && let Some(sig) = insp.code_signature
            {
                let sb_off = sig.data_offset as usize;
                if sb_off + 108 <= buf.len() {
                    match rng.next_usize(6) {
                        0 => write_u32_be(&mut buf, sb_off, pick_u32),      // SuperBlob magic
                        1 => write_u32_be(&mut buf, sb_off + 4, pick_u32),  // SuperBlob length
                        2 => write_u32_be(&mut buf, sb_off + 8, pick_u32),  // SuperBlob count
                        3 => write_u32_be(&mut buf, sb_off + 16, pick_u32), // CodeDirectory blob offset
                        4 => write_u32_be(&mut buf, sb_off + 20, pick_u32), // CodeDirectory magic
                        _ => write_u32_be(&mut buf, sb_off + 24, pick_u32), // CodeDirectory length
                    }
                }
            } else {
                write_u32_le(&mut buf, MACH_HEADER_64_SIZE, LC_CODE_SIGNATURE);
                write_u32_le(&mut buf, MACH_HEADER_64_SIZE + 4, LINKEDIT_DATA_CMD_SIZE as u32);
                write_u32_le(&mut buf, MACH_HEADER_64_SIZE + 8, pick_u32);
                write_u32_le(&mut buf, MACH_HEADER_64_SIZE + 12, pick_u32);
            }
        }
        10 => {
            // Corrupt CodeDirectory internal fields (version, flags, hashOffset, identOffset, nCodeSlots,
            // codeLimit, codeLimit64, hashSize, hashType, pageSize).
            if let Ok(insp) = inspect_macho64(&buf)
                && let Some(sig) = insp.code_signature
            {
                let cd_off = (sig.data_offset as usize) + 20;
                if cd_off + 88 <= buf.len() {
                    match rng.next_usize(10) {
                        0 => write_u32_be(&mut buf, cd_off + 8, pick_u32),  // version
                        1 => write_u32_be(&mut buf, cd_off + 12, pick_u32), // flags
                        2 => write_u32_be(&mut buf, cd_off + 16, pick_u32), // hashOffset
                        3 => write_u32_be(&mut buf, cd_off + 20, pick_u32), // identOffset
                        4 => write_u32_be(&mut buf, cd_off + 28, pick_u32), // nCodeSlots
                        5 => write_u32_be(&mut buf, cd_off + 32, pick_u32), // codeLimit
                        6 => buf[cd_off + 36] = (pick_u32 & 0xFF) as u8,    // hashSize
                        7 => buf[cd_off + 37] = (pick_u32 & 0xFF) as u8,    // hashType
                        8 => buf[cd_off + 39] = (pick_u32 & 0xFF) as u8,    // pageSize
                        _ => write_u64_be(&mut buf, cd_off + 56, pick_u64), // codeLimit64
                    }
                }
            } else {
                write_u32_le(&mut buf, 0, FAT_MAGIC);
            }
        }
        11 => {
            // Inject FAT binary magics or flip non-zero trailing byte after signature.
            match rng.next_usize(5) {
                0 => write_u32_le(&mut buf, 0, FAT_MAGIC),
                1 => write_u32_le(&mut buf, 0, FAT_CIGAM),
                2 => write_u32_le(&mut buf, 0, FAT_MAGIC_64),
                3 => write_u32_le(&mut buf, 0, FAT_CIGAM_64),
                _ => {
                    buf.push(0xDE);
                    buf.push(0xAD);
                }
            }
        }
        12 => {
            // Append duplicate __TEXT LC_SEGMENT_64 command into header padding.
            let dup_text = make_segment_64_cmd("__TEXT", 0x1_0000_0000, 0x4000, 0, 0x4000, &[]);
            if let Some(extended) = append_load_command_in_header_padding(&buf, &dup_text) {
                buf = extended;
            }
        }
        13 => {
            // Append duplicate __LINKEDIT LC_SEGMENT_64 command into header padding.
            let dup_le = make_segment_64_cmd("__LINKEDIT", 0x1_0001_0000, 0x4000, buf.len() as u64, 0, &[]);
            if let Some(extended) = append_load_command_in_header_padding(&buf, &dup_le) {
                buf = extended;
            }
        }
        _ => {
            // Append duplicate LC_CODE_SIGNATURE command(s) into header padding.
            let (dataoff, datasize) = inspect_macho64(&buf)
                .ok()
                .and_then(|insp| insp.code_signature.map(|sig| (sig.data_offset, sig.data_size)))
                .unwrap_or((buf.len() as u32, 0));
            let sig_cmd = make_code_sig_cmd(dataoff, datasize);
            if let Some(once) = append_load_command_in_header_padding(&buf, &sig_cmd) {
                let already_had_sig = inspect_macho64(&buf).ok().and_then(|i| i.code_signature).is_some();
                if already_had_sig {
                    buf = once;
                } else if let Some(twice) = append_load_command_in_header_padding(&once, &sig_cmd) {
                    buf = twice;
                }
            }
        }
    }
    buf
}

#[test]
fn macho64_prng_fuzz_corpus_600_mutations_zero_panics_and_fail_closed() {
    let arm64_raw = sample_arm64_fixture();
    let x86_64_raw = sample_x86_64_fixture();

    let (arm64_signed, _) = relocate_macho64(&arm64_raw, &mode_for_index(0)).expect("arm64 seed relocation");
    let (x86_64_signed, _) = relocate_macho64(&x86_64_raw, &mode_for_index(2)).expect("x86_64 seed relocation");

    assert!(verify_relocatable_macho64(&arm64_raw).is_err());
    assert!(verify_relocatable_macho64(&x86_64_raw).is_err());
    assert!(verify_relocatable_macho64(&arm64_signed).is_ok());
    assert!(verify_relocatable_macho64(&x86_64_signed).is_ok());

    let seeds: [&[u8]; 4] = [&arm64_raw, &x86_64_raw, &arm64_signed, &x86_64_signed];
    let mut rng = XorShift64::new(0x4D41_4348_4F5F_4655);

    let mut total_cases = 0usize;
    let mut total_rejected_verify = 0usize;

    // 1. 120 bit-flip mutations across all 4 seeds.
    for i in 0..120 {
        let base = seeds[i % seeds.len()];
        let mut mutated = base.to_vec();
        let flips = 1 + rng.next_usize(4);
        for _ in 0..flips {
            let pos = rng.next_usize(mutated.len());
            let bit = 1u8 << rng.next_usize(8);
            mutated[pos] ^= bit;
        }
        let (_, _, rv_ok, _) = exercise_all_macho_apis(&format!("bitflip-{i}"), &mutated, &mode_for_index(i));
        if !rv_ok {
            total_rejected_verify += 1;
        }
        total_cases += 1;
    }

    // 2. 100 truncation mutations (including every small boundary 0..=40 + PRNG cuts).
    for i in 0..100 {
        let base = seeds[i % seeds.len()];
        let cut = if i <= 40 {
            i
        } else if i == 41 {
            base.len() - 1
        } else {
            rng.next_usize(base.len())
        };
        let mutated = &base[..cut];
        let (insp_ok, sig_ok, rv_ok, reloc_ok) =
            exercise_all_macho_apis(&format!("truncate-{i}-len{cut}"), mutated, &mode_for_index(i));
        assert!(!sig_ok && !rv_ok && !reloc_ok, "truncate-{i} (cut={cut}) must fail closed on signing/relocation");
        if cut < 0x1000 {
            assert!(!insp_ok, "truncate-{i} (cut={cut}) must fail closed on inspect_macho64");
        }
        total_rejected_verify += 1;
        total_cases += 1;
    }

    // 3. 100 splice / extend mutations.
    for i in 0..100 {
        let a = seeds[i % seeds.len()];
        let b = seeds[(i + 1) % seeds.len()];
        let mut mutated = match i % 4 {
            0 => {
                // Append random trailing bytes.
                let mut v = a.to_vec();
                let extra = 1 + rng.next_usize(256);
                let mut tail = vec![0u8; extra];
                rng.fill_bytes(&mut tail);
                v.extend_from_slice(&tail);
                v
            }
            1 => {
                // Splice prefix of `a` with suffix of `b`.
                let split_a = rng.next_usize(a.len());
                let split_b = rng.next_usize(b.len());
                let mut v = Vec::with_capacity(split_a + (b.len() - split_b));
                v.extend_from_slice(&a[..split_a]);
                v.extend_from_slice(&b[split_b..]);
                v
            }
            2 => {
                // Insert random bytes inside header / load-command / linkedit region.
                let mut v = a.to_vec();
                let at = rng.next_usize(v.len());
                let insert_len = 1 + rng.next_usize(64);
                let mut chunk = vec![0u8; insert_len];
                rng.fill_bytes(&mut chunk);
                v.splice(at..at, chunk);
                v
            }
            _ => {
                // Delete a middle slice.
                let start = rng.next_usize(a.len());
                let max_del = (a.len() - start).clamp(1, 512);
                let del_len = 1 + rng.next_usize(max_del);
                let mut v = a.to_vec();
                v.drain(start..(start + del_len).min(v.len()));
                v
            }
        };
        if mutated.is_empty() {
            mutated.push(0xFE);
        }
        let (_, _, rv_ok, _) = exercise_all_macho_apis(&format!("splice-{i}"), &mutated, &mode_for_index(i));
        if !rv_ok {
            total_rejected_verify += 1;
        }
        total_cases += 1;
    }

    // 4. 180 structured header / load-command / segment / signature field corruptions.
    for i in 0..180 {
        let base = seeds[i % seeds.len()];
        let mutated = corrupt_macho_structured_field(base, &mut rng, i);
        let (_, _, rv_ok, _) = exercise_all_macho_apis(&format!("structured-{i}"), &mutated, &mode_for_index(i));
        if !rv_ok {
            total_rejected_verify += 1;
        }
        total_cases += 1;
    }

    // 5. 100 random garbage blobs (including magic-prefixed random payloads).
    for i in 0..100 {
        let len = if i == 0 { 0 } else { rng.next_usize(2048) + 1 };
        let mut blob = vec![0u8; len];
        rng.fill_bytes(&mut blob);
        if i % 3 == 0 && blob.len() >= 4 {
            write_u32_le(&mut blob, 0, MH_MAGIC_64);
        } else if i % 5 == 0 && blob.len() >= 4 {
            write_u32_le(&mut blob, 0, FAT_MAGIC);
        }
        let (insp_ok, sig_ok, rv_ok, reloc_ok) =
            exercise_all_macho_apis(&format!("garbage-{i}"), &blob, &mode_for_index(i));
        assert!(
            !insp_ok && !sig_ok && !rv_ok && !reloc_ok,
            "random garbage-{i} (len={len}) must fail closed on every Mach-O entry point"
        );
        total_rejected_verify += 1;
        total_cases += 1;
    }

    assert_eq!(total_cases, 600);
    assert!(
        total_rejected_verify >= 550,
        "expected overwhelming fail-closed rejection rate, got {total_rejected_verify}/{total_cases}"
    );
}

#[test]
fn macho64_adhoc_signature_100_percent_1bit_tamper_detection_across_every_4k_page() {
    let mut rng = XorShift64::new(0x5441_4D50_4552_344B);

    for (label, raw, opts) in [
        ("arm64-exec", sample_arm64_fixture(), mode_for_index(0)),
        ("x86_64-dylib", sample_x86_64_fixture(), mode_for_index(2)),
    ] {
        let (signed, report) =
            relocate_macho64(&raw, &opts).unwrap_or_else(|err| panic!("{label}: initial relocation failed: {err}"));

        let inspected = verify_relocatable_macho64(&signed)
            .unwrap_or_else(|err| panic!("{label}: signed image must verify cleanly: {err}"));
        let sig = inspected.code_signature.expect("LC_CODE_SIGNATURE present");
        let code_limit = sig.code_limit as usize;
        let page_count = sig.code_slot_hashes.len();
        assert_eq!(page_count, code_limit.div_ceil(CS_PAGE_SIZE_4K));
        assert!(page_count >= 5, "{label}: expected multi-page fixture, got {page_count} pages");
        assert_eq!(sig.version, CS_CODEDIRECTORY_VERSION);
        assert_eq!(sig.flags, CS_ADHOC);
        assert_eq!(sig.hash_type, CS_HASHTYPE_SHA256);
        assert_eq!(sig.hash_size, CS_SHA256_HASH_SIZE);
        assert_eq!(sig.page_size_shift, CS_PAGE_SIZE_SHIFT_4K);
        assert_eq!(sig.cd_hash_sha256, report.code_signature.cd_hash_sha256);

        let header_end = MACH_HEADER_64_SIZE + (inspected.sizeofcmds as usize);
        let mut tampered_checks = 0usize;

        for page_idx in 0..page_count {
            let page_start = page_idx * CS_PAGE_SIZE_4K;
            let page_end = ((page_idx + 1) * CS_PAGE_SIZE_4K).min(code_limit);
            let page_len = page_end - page_start;
            assert!(page_len > 0);

            // Independently confirm the page hash matches raw SHA-256.
            assert_eq!(sig.code_slot_hashes[page_idx], sha256(&signed[page_start..page_end]));

            let mut offsets = vec![
                page_start,
                page_start + (page_len / 4),
                page_start + (page_len / 2),
                page_start + ((page_len * 3) / 4),
                page_end - 1,
            ];
            if page_idx == 0 && header_end < 0x1000 {
                offsets.push(header_end);
                offsets.push(0x0FFF);
            }
            for _ in 0..4 {
                offsets.push(page_start + rng.next_usize(page_len));
            }

            for offset in offsets {
                for bit_idx in [0u8, 7u8] {
                    let mut tampered = signed.clone();
                    tampered[offset] ^= 1u8 << bit_idx;
                    let sig_err = verify_macho64_adhoc_signature(&tampered).expect_err(&format!(
                        "{label}: 1-bit flip at page {page_idx} offset {offset:#x} bit {bit_idx} MUST be rejected"
                    ));
                    assert!(
                        verify_relocatable_macho64(&tampered).is_err(),
                        "{label}: verify_relocatable_macho64 must also reject 1-bit flip at offset {offset:#x}"
                    );

                    // Any flip outside the parsed header/load-command prefix must report exact PageHashMismatch.
                    if offset >= header_end {
                        assert_eq!(
                            sig_err,
                            MachORelocateError::PageHashMismatch {
                                page_index: page_idx as u32,
                            },
                            "{label}: expected exact PageHashMismatch({page_idx}) at offset {offset:#x}"
                        );
                    }
                    tampered_checks += 1;
                }
            }
        }

        // Also flip 1 bit inside every stored SHA-256 hash slot in CodeDirectory.
        let cd_start = (sig.data_offset as usize) + 20;
        let hash_offset = u32::from_be_bytes([
            signed[cd_start + 16],
            signed[cd_start + 17],
            signed[cd_start + 18],
            signed[cd_start + 19],
        ]) as usize;
        assert_eq!(
            u32::from_be_bytes([
                signed[sig.data_offset as usize],
                signed[sig.data_offset as usize + 1],
                signed[sig.data_offset as usize + 2],
                signed[sig.data_offset as usize + 3],
            ]),
            CS_MAGIC_EMBEDDED_SIGNATURE
        );
        assert_eq!(
            u32::from_be_bytes([
                signed[cd_start],
                signed[cd_start + 1],
                signed[cd_start + 2],
                signed[cd_start + 3]
            ]),
            CS_MAGIC_CODEDIRECTORY
        );

        for page_idx in 0..page_count {
            let slot_byte = cd_start + hash_offset + page_idx * usize::from(CS_SHA256_HASH_SIZE) + (page_idx % 32);
            let mut tampered = signed.clone();
            tampered[slot_byte] ^= 0x40;
            let err = verify_macho64_adhoc_signature(&tampered)
                .expect_err(&format!("{label}: 1-bit flip in CodeDirectory slot #{page_idx} MUST be rejected"));
            assert_eq!(err, MachORelocateError::PageHashMismatch {
                page_index: page_idx as u32,
            });
            tampered_checks += 1;
        }

        assert!(tampered_checks >= page_count * 18, "{label}: insufficient tamper checks ({tampered_checks})");
    }
}

#[test]
fn macho64_idempotent_relocation_and_resigning_is_byte_identical_across_arches_and_modes() {
    let modes = [
        MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
        MachORelocateMode::LoaderPathStoreRelative { up_depth: 2 },
        MachORelocateMode::RpathBasename { rpath_up_depth: 1 },
        MachORelocateMode::RpathPackageRelative { rpath_up_depth: 1 },
        MachORelocateMode::RpathStoreRelative { rpath_up_depth: 2 },
    ];

    for (arch_label, raw) in [("arm64", sample_arm64_fixture()), ("x86_64", sample_x86_64_fixture())] {
        for (mode_idx, mode) in modes.iter().enumerate() {
            let opts = MachORelocateOptions {
                mode: mode.clone(),
                code_sign_identifier: format!("dev.mantle.idempotent.{arch_label}.mode-{mode_idx}"),
            };

            let (pass1, rep1) = relocate_macho64(&raw, &opts)
                .unwrap_or_else(|err| panic!("{arch_label} mode {mode_idx}: pass 1 failed: {err}"));
            let (fresh1, fresh_rep1) = relocate_macho64(&raw, &opts)
                .unwrap_or_else(|err| panic!("{arch_label} mode {mode_idx}: fresh pass 1 failed: {err}"));
            assert_eq!(pass1, fresh1, "{arch_label} mode {mode_idx}: relocation must be deterministic");
            assert_eq!(rep1, fresh_rep1);
            assert!(!rep1.rewrites.is_empty());

            let (pass2, rep2) = relocate_macho64(&pass1, &opts)
                .unwrap_or_else(|err| panic!("{arch_label} mode {mode_idx}: pass 2 re-sign failed: {err}"));
            assert_eq!(pass2, pass1, "{arch_label} mode {mode_idx}: re-relocation/re-signing must be byte-identical");
            assert!(rep2.rewrites.is_empty(), "{arch_label} mode {mode_idx}: pass 2 must perform zero rewrites");
            assert_eq!(rep2.code_signature, rep1.code_signature);

            let (pass3, rep3) = relocate_macho64(&pass2, &opts)
                .unwrap_or_else(|err| panic!("{arch_label} mode {mode_idx}: pass 3 re-sign failed: {err}"));
            assert_eq!(pass3, pass1, "{arch_label} mode {mode_idx}: pass 3 must remain byte-identical");
            assert!(rep3.rewrites.is_empty());
            assert_eq!(rep3.code_signature, rep1.code_signature);

            let verified = verify_relocatable_macho64(&pass3)
                .unwrap_or_else(|err| panic!("{arch_label} mode {mode_idx}: pass 3 verification failed: {err}"));
            assert!(
                verified
                    .path_commands
                    .iter()
                    .any(|(kind, p)| *kind == MachOPathCommandKind::LoadDylib && p == "/usr/lib/libSystem.B.dylib"),
                "{arch_label} mode {mode_idx}: system dylib must be preserved"
            );
        }
    }
}

fn mode_with_depth(kind_idx: usize, depth: usize) -> MachORelocateMode {
    match kind_idx % 5 {
        0 => MachORelocateMode::LoaderPathStoreRelative { up_depth: depth },
        1 => MachORelocateMode::LoaderPathPackageRelative { up_depth: depth },
        2 => MachORelocateMode::RpathBasename { rpath_up_depth: depth },
        3 => MachORelocateMode::RpathPackageRelative { rpath_up_depth: depth },
        _ => MachORelocateMode::RpathStoreRelative { rpath_up_depth: depth },
    }
}

#[test]
fn macho64_options_fuzz_identifier_up_depth_and_header_padding_boundaries() {
    let arm64_raw = sample_arm64_fixture();
    let x86_64_raw = sample_x86_64_fixture();

    // 1. Deterministic `code_sign_identifier` rejection & boundary cases.
    let invalid_identifiers = [
        ("empty", String::new()),
        ("single-nul", "\0".to_string()),
        ("embedded-nul", "dev.mantle\0evil".to_string()),
        ("trailing-nul", "dev.mantle.id\0".to_string()),
        ("oversized-4097", "a".repeat(MAX_IDENTIFIER_BYTES + 1)),
        ("oversized-8192", "x".repeat(MAX_IDENTIFIER_BYTES * 2)),
    ];
    for (arch_label, raw) in [("arm64", &arm64_raw), ("x86_64", &x86_64_raw)] {
        for (id_label, bad_id) in &invalid_identifiers {
            let opts = MachORelocateOptions {
                mode: MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
                code_sign_identifier: bad_id.clone(),
            };
            let err = relocate_macho64(raw, &opts)
                .expect_err(&format!("{arch_label}/{id_label}: invalid identifier must fail closed"));
            assert!(
                matches!(err, MachORelocateError::InvalidIdentifier(_)),
                "{arch_label}/{id_label}: expected InvalidIdentifier, got {err}"
            );
        }
    }

    // Exact MAX_IDENTIFIER_BYTES (4096B) and non-NUL control characters must never panic;
    // any accepted identifier must round-trip cleanly through signature verification.
    let boundary_identifiers = [
        ("max-4096", "i".repeat(MAX_IDENTIFIER_BYTES)),
        ("ctrl-lf", "dev.mantle\nid".to_string()),
        ("ctrl-crlf", "dev.mantle\r\nid".to_string()),
        ("ctrl-tab", "dev.mantle\tid".to_string()),
        ("ctrl-soh-us-del", "dev\x01mantle\x1fdel\x7f".to_string()),
    ];
    for (id_label, ident) in &boundary_identifiers {
        let opts = MachORelocateOptions {
            mode: MachORelocateMode::LoaderPathPackageRelative { up_depth: 1 },
            code_sign_identifier: ident.clone(),
        };
        match relocate_macho64(&arm64_raw, &opts) {
            Ok((relocated, report)) => {
                assert_eq!(&report.code_signature.identifier, ident, "{id_label}: report identifier mismatch");
                let verified = verify_relocatable_macho64(&relocated)
                    .unwrap_or_else(|err| panic!("{id_label}: relocated binary failed verification: {err}"));
                let sig = verify_macho64_adhoc_signature(&relocated)
                    .unwrap_or_else(|err| panic!("{id_label}: ad-hoc signature verify failed: {err}"));
                assert_eq!(&sig.identifier, ident, "{id_label}: verified signature identifier mismatch");
                assert_eq!(verified.code_signature.expect("sig").cd_hash_sha256, report.code_signature.cd_hash_sha256);
            }
            Err(err) => {
                assert!(
                    matches!(err, MachORelocateError::InvalidIdentifier(_)),
                    "{id_label}: unexpected error variant: {err}"
                );
            }
        }
    }

    // 2. `up_depth` boundary sweeps around `MAX_REL_UP_DEPTH = 64` across all 5 relocation modes.
    let ample_padding_fixture =
        build_synthetic_macho64_with_text_offset(MachO64Arch::Arm64Darwin, MH_EXECUTE, 0x2000, 4, 256, vec![
            make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.0/lib/libfoo.dylib"),
            make_rpath_cmd("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bar-1.0/lib"),
        ]);
    for mode_idx in 0..5 {
        for ok_depth in [0usize, 1, 32, MAX_REL_UP_DEPTH - 1, MAX_REL_UP_DEPTH] {
            let opts = MachORelocateOptions {
                mode: mode_with_depth(mode_idx, ok_depth),
                code_sign_identifier: format!("dev.mantle.depth-ok.{mode_idx}.{ok_depth}"),
            };
            let (relocated, _) = relocate_macho64(&ample_padding_fixture, &opts)
                .unwrap_or_else(|err| panic!("mode {mode_idx} depth {ok_depth} should succeed: {err}"));
            verify_relocatable_macho64(&relocated)
                .unwrap_or_else(|err| panic!("mode {mode_idx} depth {ok_depth} failed re-verify: {err}"));
        }
        for bad_depth in [
            MAX_REL_UP_DEPTH + 1,
            MAX_REL_UP_DEPTH + 2,
            128,
            1024,
            usize::MAX / 2,
            usize::MAX,
        ] {
            let opts = MachORelocateOptions {
                mode: mode_with_depth(mode_idx, bad_depth),
                code_sign_identifier: format!("dev.mantle.depth-bad.{mode_idx}"),
            };
            let err = relocate_macho64(&ample_padding_fixture, &opts)
                .expect_err(&format!("mode {mode_idx} depth {bad_depth} > {MAX_REL_UP_DEPTH} must fail closed"));
            assert!(
                matches!(err, MachORelocateError::StorePathCannotBeRelocated { .. }),
                "mode {mode_idx} depth {bad_depth}: expected StorePathCannotBeRelocated, got {err}"
            );
        }
    }

    // 3. `InsufficientHeaderPadding` growth boundary checks (exact fit vs +8B overflow vs path growth).
    let fixed_dylib = make_dylib_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib");
    let fixed_cmds_bytes =
        SEGMENT_64_FIXED_SIZE + (SEGMENT_64_FIXED_SIZE + SECTION_64_SIZE) + SEGMENT_64_FIXED_SIZE + fixed_dylib.len();
    let fixed_header_end = (MACH_HEADER_64_SIZE + fixed_cmds_bytes) as u32;

    // 3a. Exact fit for appending LC_CODE_SIGNATURE (16 bytes) when existing commands stay constant
    // size.
    let exact_fit_fixture = build_synthetic_macho64_with_text_offset(
        MachO64Arch::Arm64Darwin,
        MH_EXECUTE,
        fixed_header_end + LINKEDIT_DATA_CMD_SIZE as u32,
        2,
        128,
        vec![fixed_dylib.clone()],
    );
    let shrink_opts = MachORelocateOptions {
        mode: MachORelocateMode::RpathBasename { rpath_up_depth: 0 },
        code_sign_identifier: "dev.mantle.exact-fit".to_string(),
    };
    let (exact_reloc, exact_report) =
        relocate_macho64(&exact_fit_fixture, &shrink_opts).expect("exact-fit header should succeed");
    assert_eq!(
        u64::from(exact_report.sizeofcmds) + MACH_HEADER_64_SIZE as u64,
        exact_report.header_limit,
        "exact-fit fixture must consume 100% of available header padding"
    );
    verify_relocatable_macho64(&exact_reloc).expect("exact-fit output verifies");

    // 3b. 8 bytes too tight for appending LC_CODE_SIGNATURE -> InsufficientHeaderPadding.
    let too_tight_for_sig = build_synthetic_macho64_with_text_offset(
        MachO64Arch::Arm64Darwin,
        MH_EXECUTE,
        fixed_header_end + 8,
        2,
        128,
        vec![fixed_dylib],
    );
    let sig_pad_err = relocate_macho64(&too_tight_for_sig, &shrink_opts)
        .expect_err("header 8 bytes short of LC_CODE_SIGNATURE must fail closed");
    assert!(
        matches!(sig_pad_err, MachORelocateError::InsufficientHeaderPadding { required, available } if required == available + 8),
        "expected InsufficientHeaderPadding (+8B), got {sig_pad_err}"
    );

    // 3c. Path-growth overflow: plenty of room for LC_CODE_SIGNATURE alone, but expanding
    //     `/nix/store/a-b/lib/x.dylib` with `up_depth = 32` (`../` * 32) overflows `header_limit`.
    let single_dylib = make_dylib_cmd(LC_LOAD_DYLIB, "/nix/store/a-b/lib/x.dylib");
    let base_cmds_bytes =
        SEGMENT_64_FIXED_SIZE + (SEGMENT_64_FIXED_SIZE + SECTION_64_SIZE) + SEGMENT_64_FIXED_SIZE + single_dylib.len();
    let base_header_end = (MACH_HEADER_64_SIZE + base_cmds_bytes) as u32;
    let growth_fixture = build_synthetic_macho64_with_text_offset(
        MachO64Arch::Arm64Darwin,
        MH_EXECUTE,
        base_header_end + 48,
        2,
        128,
        vec![single_dylib],
    );
    let growth_opts = MachORelocateOptions {
        mode: MachORelocateMode::LoaderPathStoreRelative { up_depth: 32 },
        code_sign_identifier: "dev.mantle.path-growth".to_string(),
    };
    let growth_err = relocate_macho64(&growth_fixture, &growth_opts)
        .expect_err("load-command path growth past first section offset must fail closed");
    assert!(
        matches!(growth_err, MachORelocateError::InsufficientHeaderPadding { required, available } if required > available),
        "expected InsufficientHeaderPadding on path growth, got {growth_err}"
    );

    // 4. 80 PRNG randomized `MachORelocateOptions` fuzz cases across both arches.
    let mut rng = XorShift64::new(0x4F50_5453_4655_5A5A);
    let fixtures: [&[u8]; 3] = [&arm64_raw, &x86_64_raw, &growth_fixture];
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    for i in 0..80 {
        let base = fixtures[i % fixtures.len()];
        let depth = match i % 8 {
            0 => 0,
            1 => 1 + rng.next_usize(10),
            2 => MAX_REL_UP_DEPTH,
            3 => MAX_REL_UP_DEPTH + 1,
            4 => MAX_REL_UP_DEPTH + 1 + rng.next_usize(500),
            5 => usize::MAX / 2,
            6 => usize::MAX,
            _ => rng.next_usize(MAX_REL_UP_DEPTH + 1),
        };
        let identifier = match i % 7 {
            0 => String::new(),
            1 => format!("fuzz\0{i}"),
            2 => "z".repeat(MAX_IDENTIFIER_BYTES + 1 + rng.next_usize(64)),
            3 => "m".repeat(MAX_IDENTIFIER_BYTES),
            4 => format!("ctrl\n\r\t\x01-{i}"),
            _ => format!("dev.mantle.opts-fuzz-{i}"),
        };
        let opts = MachORelocateOptions {
            mode: mode_with_depth(rng.next_usize(5), depth),
            code_sign_identifier: identifier,
        };
        let (_, _, _, reloc_ok) = exercise_all_macho_apis(&format!("opts-fuzz-{i}"), base, &opts);
        if reloc_ok {
            ok_count += 1;
        } else {
            err_count += 1;
        }
    }
    assert!(
        ok_count > 0 && err_count > 0,
        "options fuzz must exercise both Ok ({ok_count}) and Err ({err_count})"
    );
}

#[test]
fn macho64_duplicate_text_linkedit_and_code_signature_commands_fail_closed() {
    for (arch_label, raw) in [("arm64", sample_arm64_fixture()), ("x86_64", sample_x86_64_fixture())] {
        let opts = mode_for_index(0);
        let (signed, _) = relocate_macho64(&raw, &opts).expect("baseline sign succeeds");
        let inspected_signed = inspect_macho64(&signed).expect("inspect signed");
        let sig = inspected_signed.code_signature.expect("signed binary has LC_CODE_SIGNATURE");

        // 1. Duplicate __TEXT LC_SEGMENT_64.
        let dup_text_cmd = make_segment_64_cmd("__TEXT", 0x1_0000_0000, 0x4000, 0, 0x4000, &[]);
        let dup_text = append_load_command_in_header_padding(&signed, &dup_text_cmd).expect("append dup __TEXT");
        for (api, err) in [
            ("inspect", inspect_macho64(&dup_text).expect_err("dup __TEXT inspect")),
            ("verify_sig", verify_macho64_adhoc_signature(&dup_text).expect_err("dup __TEXT verify_sig")),
            ("verify_reloc", verify_relocatable_macho64(&dup_text).expect_err("dup __TEXT verify_reloc")),
            ("relocate", relocate_macho64(&dup_text, &opts).expect_err("dup __TEXT relocate")),
        ] {
            assert!(
                matches!(err, MachORelocateError::MalformedLoadCommand { ref reason, .. } if reason.contains("duplicate __TEXT")),
                "{arch_label}/{api}: expected duplicate __TEXT error, got {err}"
            );
        }

        // 2. Duplicate __LINKEDIT LC_SEGMENT_64.
        let dup_le_cmd = make_segment_64_cmd("__LINKEDIT", 0x1_0002_0000, 0x4000, signed.len() as u64, 0, &[]);
        let dup_le = append_load_command_in_header_padding(&signed, &dup_le_cmd).expect("append dup __LINKEDIT");
        for (api, err) in [
            ("inspect", inspect_macho64(&dup_le).expect_err("dup __LINKEDIT inspect")),
            ("verify_sig", verify_macho64_adhoc_signature(&dup_le).expect_err("dup __LINKEDIT verify_sig")),
            ("verify_reloc", verify_relocatable_macho64(&dup_le).expect_err("dup __LINKEDIT verify_reloc")),
            ("relocate", relocate_macho64(&dup_le, &opts).expect_err("dup __LINKEDIT relocate")),
        ] {
            assert!(
                matches!(err, MachORelocateError::MalformedLoadCommand { ref reason, .. } if reason.contains("duplicate __LINKEDIT")),
                "{arch_label}/{api}: expected duplicate __LINKEDIT error, got {err}"
            );
        }

        // 3. Duplicate LC_CODE_SIGNATURE.
        let dup_sig_cmd = make_code_sig_cmd(sig.data_offset, sig.data_size);
        let dup_sig =
            append_load_command_in_header_padding(&signed, &dup_sig_cmd).expect("append dup LC_CODE_SIGNATURE");
        for (api, err) in [
            ("inspect", inspect_macho64(&dup_sig).expect_err("dup LC_CODE_SIGNATURE inspect")),
            (
                "verify_sig",
                verify_macho64_adhoc_signature(&dup_sig).expect_err("dup LC_CODE_SIGNATURE verify_sig"),
            ),
            (
                "verify_reloc",
                verify_relocatable_macho64(&dup_sig).expect_err("dup LC_CODE_SIGNATURE verify_reloc"),
            ),
            ("relocate", relocate_macho64(&dup_sig, &opts).expect_err("dup LC_CODE_SIGNATURE relocate")),
        ] {
            assert!(
                matches!(err, MachORelocateError::MalformedLoadCommand { ref reason, .. } if reason.contains("duplicate LC_CODE_SIGNATURE")),
                "{arch_label}/{api}: expected duplicate LC_CODE_SIGNATURE error, got {err}"
            );
        }
    }
}
