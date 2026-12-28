#![forbid(unsafe_code)]

//! Deterministic adversarial fuzz-corpus regression suite for `mantle::elf_relocate`
//! pure-Rust ELF64 little-endian (`x86_64` and `aarch64`) parsing, relocation,
//! and sealed `VerifiedRelocatableElf` verification.

use std::path::Path;

use mantle::elf_relocate::Elf64TargetArch;
use mantle::elf_relocate::RelocateMode;
use mantle::elf_relocate::relocate_elf64_bytes;
use mantle::elf_relocate::verify_relocatable_elf64;

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_SHDR_SIZE: usize = 64;
const ELF64_DYN_SIZE: usize = 16;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_R: u32 = 4;

const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;

struct ElfFuzzRng {
    state: u64,
}

impl ElfFuzzRng {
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

    fn fill_bytes(&mut self, out: &mut [u8]) {
        for slot in out.iter_mut() {
            *slot = self.next_u8();
        }
    }
}

fn write_u16_le(bytes: &mut [u8], offset: usize, val: u16) {
    bytes[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(bytes: &mut [u8], offset: usize, val: u32) {
    bytes[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(bytes: &mut [u8], offset: usize, val: u64) {
    bytes[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn align_up_u64(val: u64, align: u64) -> u64 {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

struct PhdrSpec {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

fn write_phdr(bytes: &mut [u8], base: usize, ph: &PhdrSpec) {
    write_u32_le(bytes, base, ph.p_type);
    write_u32_le(bytes, base + 4, ph.p_flags);
    write_u64_le(bytes, base + 8, ph.p_offset);
    write_u64_le(bytes, base + 16, ph.p_vaddr);
    write_u64_le(bytes, base + 24, ph.p_paddr);
    write_u64_le(bytes, base + 32, ph.p_filesz);
    write_u64_le(bytes, base + 40, ph.p_memsz);
    write_u64_le(bytes, base + 48, ph.p_align);
}

fn build_synthetic_elf64(
    e_machine: u16,
    interp: Option<&str>,
    runpath: Option<&str>,
    rpath: Option<&str>,
    needed: &[&str],
) -> Vec<u8> {
    let mut dynstr: Vec<u8> = vec![0];
    let mut needed_offs = Vec::new();
    for entry in needed {
        let off = dynstr.len() as u64;
        dynstr.extend_from_slice(entry.as_bytes());
        dynstr.push(0);
        needed_offs.push(off);
    }
    let runpath_off = runpath.map(|rp| {
        let off = dynstr.len() as u64;
        dynstr.extend_from_slice(rp.as_bytes());
        dynstr.push(0);
        off
    });
    let rpath_off = rpath.map(|rp| {
        let off = dynstr.len() as u64;
        dynstr.extend_from_slice(rp.as_bytes());
        dynstr.push(0);
        off
    });

    let ph_count: u16 = if interp.is_some() { 4 } else { 3 };
    let phoff: u64 = ELF64_EHDR_SIZE as u64;
    let ph_size: u64 = u64::from(ph_count) * (ELF64_PHDR_SIZE as u64);

    let mut cursor = align_up_u64(phoff + ph_size, 16);
    let interp_span = interp.map(|s| {
        let start = cursor;
        let len = (s.len() + 1) as u64;
        cursor = align_up_u64(start + len, 16);
        (start, len, s)
    });

    let dynstr_off = cursor;
    let dynstr_len = dynstr.len() as u64;
    cursor = align_up_u64(dynstr_off + dynstr_len, 16);

    let mut dyn_entries: Vec<(u64, u64)> = Vec::new();
    for off in needed_offs {
        dyn_entries.push((DT_NEEDED, off));
    }
    if let Some(off) = runpath_off {
        dyn_entries.push((DT_RUNPATH, off));
    }
    if let Some(off) = rpath_off {
        dyn_entries.push((DT_RPATH, off));
    }
    dyn_entries.push((DT_STRTAB, dynstr_off));
    dyn_entries.push((DT_STRSZ, dynstr_len));
    dyn_entries.push((DT_NULL, 0));

    let dyn_off = cursor;
    let dyn_len = (dyn_entries.len() * ELF64_DYN_SIZE) as u64;
    cursor = align_up_u64(dyn_off + dyn_len, 16);

    let load_size = cursor;
    let shoff = align_up_u64(load_size, 8);
    let shnum: u16 = 4;
    let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_SIZE;
    let mut img = vec![0u8; total_size];

    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = 1;
    write_u16_le(&mut img, 16, 3);
    write_u16_le(&mut img, 18, e_machine);
    write_u32_le(&mut img, 20, 1);
    write_u64_le(&mut img, 32, phoff);
    write_u64_le(&mut img, 40, shoff);
    write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut img, 56, ph_count);
    write_u16_le(&mut img, 58, ELF64_SHDR_SIZE as u16);
    write_u16_le(&mut img, 60, shnum);
    write_u16_le(&mut img, 62, 0);

    let page_align = if e_machine == EM_AARCH64 { 0x1_0000 } else { 0x1000 };
    let mut ph_idx = 0usize;
    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_PHDR,
        p_flags: PF_R,
        p_offset: phoff,
        p_vaddr: phoff,
        p_paddr: phoff,
        p_filesz: ph_size,
        p_memsz: ph_size,
        p_align: 8,
    });
    ph_idx += 1;

    if let Some((ioff, ilen, istr)) = interp_span {
        img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
        img[(ioff as usize) + istr.len()] = 0;
        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &PhdrSpec {
            p_type: PT_INTERP,
            p_flags: PF_R,
            p_offset: ioff,
            p_vaddr: ioff,
            p_paddr: ioff,
            p_filesz: ilen,
            p_memsz: ilen,
            p_align: 1,
        });
        ph_idx += 1;
    }

    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0,
        p_paddr: 0,
        p_filesz: load_size,
        p_memsz: load_size,
        p_align: page_align,
    });
    ph_idx += 1;

    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_DYNAMIC,
        p_flags: PF_R,
        p_offset: dyn_off,
        p_vaddr: dyn_off,
        p_paddr: dyn_off,
        p_filesz: dyn_len,
        p_memsz: dyn_len,
        p_align: 8,
    });

    img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
    for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
        let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
        write_u64_le(&mut img, base, *tag);
        write_u64_le(&mut img, base + 8, *val);
    }

    if let Some((ioff, ilen, _)) = interp_span {
        let s1 = (shoff as usize) + ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s1 + 4, SHT_PROGBITS);
        write_u64_le(&mut img, s1 + 16, ioff);
        write_u64_le(&mut img, s1 + 24, ioff);
        write_u64_le(&mut img, s1 + 32, ilen);
    }
    let s2 = (shoff as usize) + 2 * ELF64_SHDR_SIZE;
    write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
    write_u64_le(&mut img, s2 + 16, dynstr_off);
    write_u64_le(&mut img, s2 + 24, dynstr_off);
    write_u64_le(&mut img, s2 + 32, dynstr_len);

    let s3 = (shoff as usize) + 3 * ELF64_SHDR_SIZE;
    write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
    write_u64_le(&mut img, s3 + 16, dyn_off);
    write_u64_le(&mut img, s3 + 24, dyn_off);
    write_u64_le(&mut img, s3 + 32, dyn_len);
    write_u32_le(&mut img, s3 + 40, 2);
    write_u64_le(&mut img, s3 + 56, ELF64_DYN_SIZE as u64);

    img
}

fn sample_x86_64_elf() -> Vec<u8> {
    build_synthetic_elf64(
        EM_X86_64,
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
        Some(
            "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib:/mantle/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib",
        ),
        Some("/nix/store/cccc3333cccc3333cccc3333cccc3333-extra-1.0/lib"),
        &[
            "libc.so.6",
            "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-zlib-1.3/lib/libz.so.1",
        ],
    )
}

fn sample_aarch64_elf() -> Vec<u8> {
    build_synthetic_elf64(
        EM_AARCH64,
        Some("/nix/store/dddd4444dddd4444dddd4444dddd4444-glibc-2.40/lib/ld-linux-aarch64.so.1"),
        Some("/nix/store/dddd4444dddd4444dddd4444dddd4444-glibc-2.40/lib"),
        None,
        &[
            "libc.so.6",
            "/nix/store/eeee5555eeee5555eeee5555eeee5555-zstd-1.5/lib/libzstd.so.1",
        ],
    )
}

fn exercise_elf_relocate_apis(case_label: &str, bytes: &[u8]) -> (bool, bool, bool) {
    let logical = Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool");
    let verify_res = verify_relocatable_elf64(bytes);
    let origin_res = relocate_elf64_bytes(bytes, logical, &RelocateMode::Origin { origin_up_depth: None });
    let prefix_res = relocate_elf64_bytes(bytes, logical, &RelocateMode::Prefix {
        dest_store: "/mantle/store".to_string(),
    });

    if let Ok(ref witness) = verify_res {
        if let Some(interp) = witness.interp() {
            assert!(!interp.contains("/nix/store/"), "{case_label}: witness leaked /nix/store/ in PT_INTERP");
        }
        if let Some(rp) = witness.runpath() {
            assert!(!rp.contains("/nix/store/"), "{case_label}: witness leaked /nix/store/ in DT_RUNPATH");
        }
        if let Some(rp) = witness.rpath() {
            assert!(!rp.contains("/nix/store/"), "{case_label}: witness leaked /nix/store/ in DT_RPATH");
        }
        for needed in witness.needed() {
            assert!(!needed.contains("/nix/store/"), "{case_label}: witness leaked /nix/store/ in DT_NEEDED");
        }
    }

    for (mode_label, res) in [("origin", &origin_res), ("prefix", &prefix_res)] {
        if let Ok((reloc_bytes, report, witness)) = res {
            let re_verified = verify_relocatable_elf64(reloc_bytes).unwrap_or_else(|err| {
                panic!("{case_label} ({mode_label}): relocated output failed verify_relocatable_elf64: {err}")
            });
            assert_eq!(re_verified.blake3_hex(), witness.blake3_hex());
            assert_eq!(report.verified_blake3, witness.blake3_hex());
        }
    }

    (verify_res.is_ok(), origin_res.is_ok(), prefix_res.is_ok())
}

fn corrupt_elf_structured_field(seed: &[u8], rng: &mut ElfFuzzRng, case_idx: usize) -> Vec<u8> {
    let mut buf = seed.to_vec();
    let extreme_u16s = [0u16, 1, 2, 3, 55, 56, 57, 62, 63, 64, 65, 183, 4_097, u16::MAX];
    let extreme_u32s = [0u32, 1, 2, 3, 6, 16, 0xFFFF, u32::MAX];
    let extreme_u64s = [
        0u64,
        1,
        16,
        64,
        0x1000,
        0x1_0000,
        0x0400_0001,
        u64::from(u32::MAX),
        u64::MAX - 0xFFF,
        u64::MAX,
    ];
    let pick_u16 = extreme_u16s[rng.next_usize(extreme_u16s.len())];
    let pick_u32 = extreme_u32s[rng.next_usize(extreme_u32s.len())];
    let pick_u64 = extreme_u64s[rng.next_usize(extreme_u64s.len())];

    let phoff = read_u64_le(&buf, 32) as usize;
    let shoff = read_u64_le(&buf, 40) as usize;

    match case_idx % 12 {
        0 => buf[rng.next_usize(6)] ^= 1u8 << rng.next_usize(8), // ELF magic / class / endian
        1 => write_u16_le(&mut buf, 18, pick_u16),               // e_machine
        2 => write_u64_le(&mut buf, 32, pick_u64),               // e_phoff
        3 => write_u64_le(&mut buf, 40, pick_u64),               // e_shoff
        4 => {
            // e_phentsize / e_phnum / e_shentsize / e_shnum
            let off = [54usize, 56, 58, 60][rng.next_usize(4)];
            write_u16_le(&mut buf, off, pick_u16);
        }
        5 => {
            // Corrupt a PT_LOAD / PT_INTERP / PT_DYNAMIC phdr field.
            let ph_idx = rng.next_usize(4);
            let base = phoff + ph_idx * ELF64_PHDR_SIZE;
            if base + ELF64_PHDR_SIZE <= buf.len() {
                match rng.next_usize(6) {
                    0 => write_u32_le(&mut buf, base, pick_u32),      // p_type
                    1 => write_u64_le(&mut buf, base + 8, pick_u64),  // p_offset
                    2 => write_u64_le(&mut buf, base + 16, pick_u64), // p_vaddr
                    3 => write_u64_le(&mut buf, base + 32, pick_u64), // p_filesz
                    4 => write_u64_le(&mut buf, base + 40, pick_u64), // p_memsz
                    _ => write_u64_le(&mut buf, base + 48, pick_u64), // p_align
                }
            }
        }
        6 => {
            // Violate PT_LOAD p_vaddr % p_align != p_offset % p_align or p_filesz > p_memsz.
            let load_base = phoff + 2 * ELF64_PHDR_SIZE;
            if load_base + ELF64_PHDR_SIZE <= buf.len() {
                if rng.next_usize(2) == 0 {
                    write_u64_le(&mut buf, load_base + 16, 0x123);
                } else {
                    write_u64_le(&mut buf, load_base + 40, 1);
                }
            }
        }
        7 => {
            // Corrupt a dynamic table entry (DT_STRTAB / DT_STRSZ / DT_RUNPATH / DT_NEEDED).
            let dyn_ph = phoff + 3 * ELF64_PHDR_SIZE;
            if dyn_ph + ELF64_PHDR_SIZE <= buf.len() {
                let dyn_off = read_u64_le(&buf, dyn_ph + 8) as usize;
                let dyn_sz = read_u64_le(&buf, dyn_ph + 32) as usize;
                if dyn_sz >= ELF64_DYN_SIZE && dyn_off + dyn_sz <= buf.len() {
                    let count = dyn_sz / ELF64_DYN_SIZE;
                    let entry = dyn_off + rng.next_usize(count) * ELF64_DYN_SIZE;
                    let field = if rng.next_usize(2) == 0 { 0 } else { 8 };
                    write_u64_le(&mut buf, entry + field, pick_u64);
                }
            }
        }
        8 => {
            // Corrupt section header fields (sh_type, sh_offset, sh_size, sh_link).
            let sec_idx = 1 + rng.next_usize(3);
            let base = shoff + sec_idx * ELF64_SHDR_SIZE;
            if base + ELF64_SHDR_SIZE <= buf.len() {
                match rng.next_usize(4) {
                    0 => write_u32_le(&mut buf, base + 4, pick_u32),
                    1 => write_u64_le(&mut buf, base + 24, pick_u64),
                    2 => write_u64_le(&mut buf, base + 32, pick_u64),
                    _ => write_u32_le(&mut buf, base + 40, pick_u32),
                }
            }
        }
        9 => {
            // Strip NUL bytes or inject invalid UTF-8 in .dynstr.
            let s2 = shoff + 2 * ELF64_SHDR_SIZE;
            if s2 + ELF64_SHDR_SIZE <= buf.len() {
                let str_off = read_u64_le(&buf, s2 + 24) as usize;
                let str_sz = read_u64_le(&buf, s2 + 32) as usize;
                if str_off + str_sz <= buf.len() && str_sz > 2 {
                    if rng.next_usize(2) == 0 {
                        for b in &mut buf[str_off..str_off + str_sz] {
                            if *b == 0 {
                                *b = b'Z';
                            }
                        }
                    } else {
                        buf[str_off + 1] = 0xFF;
                        buf[str_off + 2] = 0xFE;
                    }
                }
            }
        }
        10 => {
            // Inject invalid UTF-8 into PT_INTERP.
            let interp_ph = phoff + ELF64_PHDR_SIZE;
            if interp_ph + ELF64_PHDR_SIZE <= buf.len() {
                let ioff = read_u64_le(&buf, interp_ph + 8) as usize;
                if ioff + 2 < buf.len() {
                    buf[ioff] = 0xFF;
                    buf[ioff + 1] = 0xC0;
                }
            }
        }
        _ => {
            // Point DT_STRTAB outside PT_LOAD or corrupt PT_LOAD file span past EOF.
            let load_base = phoff + 2 * ELF64_PHDR_SIZE;
            if load_base + ELF64_PHDR_SIZE <= buf.len() {
                let oversize = (buf.len() as u64) + 0x1000;
                write_u64_le(&mut buf, load_base + 32, oversize);
                write_u64_le(&mut buf, load_base + 40, oversize);
            }
        }
    }
    buf
}

#[test]
fn elf64_prng_fuzz_corpus_360_mutations_zero_panics_and_fail_closed() {
    let x86_raw = sample_x86_64_elf();
    let arm_raw = sample_aarch64_elf();
    let logical = Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool");

    // Baseline verification: unrelocated images fail closed; relocated images pass and are idempotent.
    assert!(verify_relocatable_elf64(&x86_raw).is_err());
    assert!(verify_relocatable_elf64(&arm_raw).is_err());

    let (x86_origin, _, x86_w) =
        relocate_elf64_bytes(&x86_raw, logical, &RelocateMode::Origin { origin_up_depth: None })
            .expect("x86_64 origin relocation");
    assert_eq!(x86_w.arch(), Elf64TargetArch::X86_64);
    let (x86_origin_2, rep_x86_2, _) =
        relocate_elf64_bytes(&x86_origin, logical, &RelocateMode::Origin { origin_up_depth: None })
            .expect("x86_64 second origin relocation");
    assert!(!rep_x86_2.changed);
    assert_eq!(x86_origin_2, x86_origin);

    let (arm_origin, _, arm_w) =
        relocate_elf64_bytes(&arm_raw, logical, &RelocateMode::Origin { origin_up_depth: None })
            .expect("aarch64 origin relocation");
    assert_eq!(arm_w.arch(), Elf64TargetArch::Aarch64);
    let (arm_origin_2, rep_arm_2, _) =
        relocate_elf64_bytes(&arm_origin, logical, &RelocateMode::Origin { origin_up_depth: None })
            .expect("aarch64 second origin relocation");
    assert!(!rep_arm_2.changed);
    assert_eq!(arm_origin_2, arm_origin);

    let (x86_prefix, _, _) = relocate_elf64_bytes(&x86_raw, logical, &RelocateMode::Prefix {
        dest_store: "/mantle/store".to_string(),
    })
    .expect("x86_64 prefix relocation");
    let (arm_prefix, _, _) = relocate_elf64_bytes(&arm_raw, logical, &RelocateMode::Prefix {
        dest_store: "/mantle/store".to_string(),
    })
    .expect("aarch64 prefix relocation");

    let seeds: [&[u8]; 6] = [&x86_raw, &arm_raw, &x86_origin, &arm_origin, &x86_prefix, &arm_prefix];
    let mut rng = ElfFuzzRng::new(0x454C_4636_345F_4655);

    let mut total_cases = 0usize;
    let mut rejected_verify = 0usize;

    // 1. 90 truncation mutations (including 0..=64 header boundaries + PRNG cuts).
    let mut truncate_false_accepts = Vec::new();
    for i in 0..90 {
        let base = seeds[i % seeds.len()];
        let cut = if i <= 64 {
            i
        } else if i == 65 {
            base.len() - 1
        } else {
            rng.next_usize(base.len())
        };
        let (v_ok, o_ok, p_ok) = exercise_elf_relocate_apis(&format!("truncate-{i}-len{cut}"), &base[..cut]);
        if v_ok || o_ok || p_ok {
            truncate_false_accepts.push(format!(
                "truncate-{i} (seed={}, cut={cut}/{}, verify_ok={v_ok}, origin_ok={o_ok}, prefix_ok={p_ok})",
                i % seeds.len(),
                base.len()
            ));
        } else {
            rejected_verify += 1;
        }
        total_cases += 1;
    }

    // 2. 80 1-bit / multi-bit flip mutations across header, phdrs, dynamic, strtab, shdrs, and body.
    for i in 0..80 {
        let base = seeds[i % seeds.len()];
        let mut mutated = base.to_vec();
        let flips = 1 + rng.next_usize(3);
        let phoff = read_u64_le(&mutated, 32) as usize;
        let shoff = read_u64_le(&mutated, 40) as usize;
        for _ in 0..flips {
            let pos = if i % 2 == 0 {
                // Target active ELF64 metadata regions (ehdr, phdrs, shdrs, or tail appended segment).
                match rng.next_usize(4) {
                    0 => rng.next_usize(ELF64_EHDR_SIZE.min(mutated.len())),
                    1 if phoff < mutated.len() => {
                        let span = (mutated.len() - phoff).min(512);
                        phoff + rng.next_usize(span)
                    }
                    2 if shoff < mutated.len() => {
                        let span = (mutated.len() - shoff).min(256);
                        shoff + rng.next_usize(span)
                    }
                    _ => {
                        let tail_start = mutated.len().saturating_sub(512);
                        tail_start + rng.next_usize(mutated.len() - tail_start)
                    }
                }
            } else {
                rng.next_usize(mutated.len())
            };
            mutated[pos] ^= 1u8 << rng.next_usize(8);
        }
        let (v_ok, _, _) = exercise_elf_relocate_apis(&format!("bitflip-{i}"), &mutated);
        if !v_ok {
            rejected_verify += 1;
        }
        total_cases += 1;
    }

    // 3. 110 structured ELF64 field corruptions on raw x86_64 and aarch64 binaries.
    let mut structured_rejected = 0usize;
    for i in 0..110 {
        let base = if i % 2 == 0 { &x86_raw } else { &arm_raw };
        let mutated = corrupt_elf_structured_field(base, &mut rng, i);
        let (v_ok, _, _) = exercise_elf_relocate_apis(&format!("structured-{i}"), &mutated);
        if !v_ok {
            rejected_verify += 1;
            structured_rejected += 1;
        }
        total_cases += 1;
    }

    // 4. 80 random garbage blobs (including ELF64-LE magic-prefixed random payloads).
    for i in 0..80 {
        let len = if i == 0 { 0 } else { rng.next_usize(2048) + 1 };
        let mut blob = vec![0u8; len];
        rng.fill_bytes(&mut blob);
        if i % 3 == 0 && blob.len() >= 20 {
            blob[0..4].copy_from_slice(&ELF_MAGIC);
            blob[4] = ELFCLASS64;
            blob[5] = ELFDATA2LSB;
            write_u16_le(&mut blob, 18, if i % 2 == 0 { EM_X86_64 } else { EM_AARCH64 });
        }
        let (v_ok, o_ok, p_ok) = exercise_elf_relocate_apis(&format!("garbage-{i}"), &blob);
        assert!(!v_ok && !o_ok && !p_ok, "random garbage-{i} (len={len}) must fail closed");
        rejected_verify += 1;
        total_cases += 1;
    }

    assert_eq!(total_cases, 360);
    assert!(
        truncate_false_accepts.is_empty(),
        "truncated ELF64 inputs MUST fail closed in all APIs, but {} were accepted:\n{}",
        truncate_false_accepts.len(),
        truncate_false_accepts.join("\n")
    );
    assert_eq!(structured_rejected, 110, "all 110 structured ELF64 corruptions must fail verify_relocatable_elf64");
    assert!(
        rejected_verify >= 310,
        "expected overwhelming fail-closed rejection rate, got {rejected_verify}/{total_cases}"
    );
}

#[test]
fn adversarial_elf64_interp_overlapping_ehdr_phoff_must_not_panic() {
    // Minimal 512-byte ELF64-LE x86_64 where PT_INTERP overlaps e_phoff (bytes 32..40):
    // bytes[20..33] = "/nix/store/a\0", byte 33 = 1 -> e_phoff = 0x0100 = 256.
    // Rewriting "/nix/store/a" -> "$ORIGIN/../../a" in-place overwrites e_phoff.
    let mut img = vec![0u8; 512];
    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = 1;
    write_u16_le(&mut img, 16, 3);
    write_u16_le(&mut img, 18, EM_X86_64);
    img[20..33].copy_from_slice(b"/nix/store/a\0");
    img[33] = 1; // e_phoff = 0x0000_0000_0000_0100 = 256
    write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut img, 56, 2); // 2 phdrs at offset 256

    write_phdr(&mut img, 256, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0,
        p_paddr: 0,
        p_filesz: 512,
        p_memsz: 512,
        p_align: 0x1000,
    });
    write_phdr(&mut img, 256 + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_INTERP,
        p_flags: PF_R,
        p_offset: 20,
        p_vaddr: 20,
        p_paddr: 20,
        p_filesz: 32,
        p_memsz: 32,
        p_align: 1,
    });

    let res = relocate_elf64_bytes(&img, Path::new("/tmp/tool"), &RelocateMode::Origin {
        origin_up_depth: Some(2),
    });
    assert!(res.is_err(), "PT_INTERP overlapping ELF64 header must fail closed without panicking");
}

#[test]
fn adversarial_elf64_high_vaddr_pt_load_must_not_overflow() {
    // Minimal ELF64-LE x86_64 with 74 phdrs (so new_phnum=75 -> phdr_table_size=4200 > 0x1000)
    // and a PT_LOAD at p_vaddr = 0xffff_ffff_ffff_f000, p_memsz = 0.
    // Appended segment places interp_vaddr = new_seg_vaddr + interp_rel, overflowing u64.
    let ph_count: u16 = 74;
    let phoff: usize = ELF64_EHDR_SIZE;
    let interp_str = b"/nix/store/a/ld.so\0";
    let interp_off = align_up_u64((phoff + usize::from(ph_count) * ELF64_PHDR_SIZE) as u64, 16) as usize;
    let total = interp_off + 64;
    let mut img = vec![0u8; total];

    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = 1;
    write_u16_le(&mut img, 16, 3);
    write_u16_le(&mut img, 18, EM_X86_64);
    write_u32_le(&mut img, 20, 1);
    write_u64_le(&mut img, 32, phoff as u64);
    write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut img, 56, ph_count);

    img[interp_off..interp_off + interp_str.len()].copy_from_slice(interp_str);

    // Phdr 0: PT_LOAD with p_vaddr = 0xffff_ffff_ffff_f000, p_memsz = 0.
    write_phdr(&mut img, phoff, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0xFFFF_FFFF_FFFF_F000,
        p_paddr: 0xFFFF_FFFF_FFFF_F000,
        p_filesz: 0,
        p_memsz: 0,
        p_align: 0x1000,
    });
    // Phdr 1: PT_INTERP whose rewritten $ORIGIN path is longer than p_filesz (triggers appended
    // segment).
    write_phdr(&mut img, phoff + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_INTERP,
        p_flags: PF_R,
        p_offset: interp_off as u64,
        p_vaddr: interp_off as u64,
        p_paddr: interp_off as u64,
        p_filesz: interp_str.len() as u64,
        p_memsz: interp_str.len() as u64,
        p_align: 1,
    });
    // Remaining 72 phdrs: benign PT_NULL entries (p_type = 0).

    let res = relocate_elf64_bytes(&img, Path::new("/tmp/tool"), &RelocateMode::Origin {
        origin_up_depth: Some(2),
    });
    assert!(res.is_err(), "PT_LOAD near u64::MAX must fail closed without u64 addition overflow");
}

#[test]
fn adversarial_elf64_wrapping_pt_load_vaddr_memsz_rejected_by_verify() {
    // ELF64-LE x86_64 with PT_LOAD whose p_vaddr + p_memsz wraps past u64::MAX must fail closed.
    let mut img = build_synthetic_elf64(EM_X86_64, None, None, None, &["libc.so.6"]);
    let phoff = read_u64_le(&img, 32) as usize;
    let load_base = phoff + ELF64_PHDR_SIZE; // phdr 0 = PT_PHDR, phdr 1 = PT_LOAD (no PT_INTERP)
    write_u64_le(&mut img, load_base + 16, 0xFFFF_FFFF_FFFF_F000);
    write_u64_le(&mut img, load_base + 40, 0x2000); // vaddr + memsz wraps u64
    assert!(
        verify_relocatable_elf64(&img).is_err(),
        "verify_relocatable_elf64 must reject PT_LOAD with p_vaddr + p_memsz overflow"
    );
    assert!(
        relocate_elf64_bytes(&img, Path::new("/tmp/tool"), &RelocateMode::Origin {
            origin_up_depth: Some(2),
        })
        .is_err(),
        "relocate_elf64_bytes must reject PT_LOAD with p_vaddr + p_memsz overflow"
    );
}

#[test]
fn adversarial_elf64_truncated_pt_load_and_shdr_must_fail_closed() {
    let logical = Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool");
    let arm_raw = sample_aarch64_elf();
    let (arm_prefix, _, _) = relocate_elf64_bytes(&arm_raw, logical, &RelocateMode::Prefix {
        dest_store: "/mantle/store".to_string(),
    })
    .expect("prefix relocation");

    // 1. Truncating 1 byte off the appended PT_LOAD must fail closed in Origin mode too.
    let trunc_load = &arm_prefix[..arm_prefix.len() - 1];
    assert!(verify_relocatable_elf64(trunc_load).is_err());
    assert!(relocate_elf64_bytes(trunc_load, logical, &RelocateMode::Origin { origin_up_depth: None }).is_err());

    // 2. Truncating mid-section-header-table must fail closed in both Origin and Prefix modes.
    let trunc_shdr = &arm_raw[..arm_raw.len() - 40];
    assert!(verify_relocatable_elf64(trunc_shdr).is_err());
    assert!(relocate_elf64_bytes(trunc_shdr, logical, &RelocateMode::Origin { origin_up_depth: None }).is_err());
    assert!(
        relocate_elf64_bytes(trunc_shdr, logical, &RelocateMode::Prefix {
            dest_store: "/mantle/store".to_string(),
        })
        .is_err()
    );
}
