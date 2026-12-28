#![forbid(unsafe_code)]

//! Deterministic adversarial fuzz-corpus regression suite for `mantle::elf_relocate`
//! pure-Rust ELF64 little-endian (`x86_64` and `aarch64`) parsing, relocation,
//! and sealed `VerifiedRelocatableElf` verification.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use mantle::elf_relocate::Elf64TargetArch;
use mantle::elf_relocate::MAX_REL_UP_DEPTH;
use mantle::elf_relocate::RelocateMode;
use mantle::elf_relocate::relocate_elf64_bytes;
use mantle::elf_relocate::relocate_elf64_file;
use mantle::elf_relocate::verify_relocatable_elf64;

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_REL: u16 = 1;
const ET_CORE: u16 = 4;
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
const DT_DEBUG: u64 = 21;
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

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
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

#[derive(Clone, Copy)]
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

fn sample_x86_64_interp_only_elf() -> Vec<u8> {
    build_synthetic_elf64(
        EM_X86_64,
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
        None,
        None,
        &["libc.so.6"],
    )
}

fn read_phdrs(bytes: &[u8]) -> Vec<PhdrSpec> {
    let phoff = read_u64_le(bytes, 32) as usize;
    let phnum = usize::from(read_u16_le(bytes, 56));
    let mut out = Vec::with_capacity(phnum);
    for idx in 0..phnum {
        let base = phoff + idx * ELF64_PHDR_SIZE;
        out.push(PhdrSpec {
            p_type: read_u32_le(bytes, base),
            p_flags: read_u32_le(bytes, base + 4),
            p_offset: read_u64_le(bytes, base + 8),
            p_vaddr: read_u64_le(bytes, base + 16),
            p_paddr: read_u64_le(bytes, base + 24),
            p_filesz: read_u64_le(bytes, base + 32),
            p_memsz: read_u64_le(bytes, base + 40),
            p_align: read_u64_le(bytes, base + 48),
        });
    }
    out
}

fn exercise_elf_relocate_apis(case_label: &str, bytes: &[u8]) -> (bool, bool, bool) {
    let logical = Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool");
    let verify_res = verify_relocatable_elf64(bytes);
    let origin_res = relocate_elf64_bytes(bytes, logical, &RelocateMode::Origin { origin_up_depth: None });
    let prefix_res = relocate_elf64_bytes(bytes, logical, &RelocateMode::Prefix {
        dest_store: "/mantle/store".to_string(),
    });
    let inplace_prefix_res = relocate_elf64_bytes(bytes, logical, &RelocateMode::Prefix {
        dest_store: "/m".to_string(),
    });

    if let Ok(ref witness) = verify_res {
        if let Some(interp) = witness.interp() {
            assert!(!interp.contains("/nix/store"), "{case_label}: witness leaked /nix/store in PT_INTERP");
        }
        if let Some(rp) = witness.runpath() {
            assert!(!rp.contains("/nix/store"), "{case_label}: witness leaked /nix/store in DT_RUNPATH");
        }
        if let Some(rp) = witness.rpath() {
            assert!(!rp.contains("/nix/store"), "{case_label}: witness leaked /nix/store in DT_RPATH");
        }
        for needed in witness.needed() {
            assert!(!needed.contains("/nix/store"), "{case_label}: witness leaked /nix/store in DT_NEEDED");
        }
    }

    for (mode_label, res) in [
        ("origin", &origin_res),
        ("prefix", &prefix_res),
        ("inplace-prefix", &inplace_prefix_res),
    ] {
        if let Ok((reloc_bytes, report, witness)) = res {
            let re_verified = verify_relocatable_elf64(reloc_bytes).unwrap_or_else(|err| {
                panic!("{case_label} ({mode_label}): relocated output failed verify_relocatable_elf64: {err}")
            });
            assert_eq!(re_verified.blake3_hex(), witness.blake3_hex());
            assert_eq!(report.verified_blake3, witness.blake3_hex());
        }
    }

    (verify_res.is_ok(), origin_res.is_ok(), prefix_res.is_ok() || inplace_prefix_res.is_ok())
}

fn corrupt_elf_structured_field(seed: &[u8], rng: &mut ElfFuzzRng, case_idx: usize) -> Vec<u8> {
    let mut buf = seed.to_vec();
    let phoff = read_u64_le(&buf, 32) as usize;
    let phnum = usize::from(read_u16_le(&buf, 56));
    let shoff = read_u64_le(&buf, 40) as usize;

    match case_idx % 12 {
        0 => buf[rng.next_usize(6)] ^= 1u8 << rng.next_usize(8), // ELF magic / class / endian
        1 => {
            // Invalid e_machine or invalid e_type (ET_NONE / ET_REL / ET_CORE / u16::MAX).
            if rng.next_usize(2) == 0 {
                let bad_machines = [0u16, 1, 3, 40, 61, 63, 182, 184, u16::MAX];
                write_u16_le(&mut buf, 18, bad_machines[rng.next_usize(bad_machines.len())]);
            } else {
                let bad_types = [0u16, ET_REL, ET_CORE, u16::MAX];
                write_u16_le(&mut buf, 16, bad_types[rng.next_usize(bad_types.len())]);
            }
        }
        2 => {
            // Invalid e_phoff (zero with phnum>0, overlaps ehdr, truncated, or overflow).
            let bad_phoffs = [
                0u64,
                1,
                16,
                63,
                (buf.len() as u64).saturating_sub(8),
                (buf.len() as u64) + 64,
                u64::MAX - 0xFFF,
                u64::MAX,
            ];
            write_u64_le(&mut buf, 32, bad_phoffs[rng.next_usize(bad_phoffs.len())]);
        }
        3 => {
            // Invalid e_shoff (zero with shnum>0, overlaps ehdr, truncated, or overflow).
            let bad_shoffs = [
                0u64,
                1,
                32,
                63,
                (buf.len() as u64).saturating_sub(16),
                (buf.len() as u64) + 64,
                u64::MAX,
            ];
            write_u64_le(&mut buf, 40, bad_shoffs[rng.next_usize(bad_shoffs.len())]);
        }
        4 => {
            // Invalid e_phentsize / e_phnum / e_shentsize / e_shnum.
            match rng.next_usize(4) {
                0 => {
                    let bad = [0u16, 1, 55, 57, 64, u16::MAX];
                    write_u16_le(&mut buf, 54, bad[rng.next_usize(bad.len())]);
                }
                1 => {
                    let bad = [0u16, 4_097, u16::MAX];
                    write_u16_le(&mut buf, 56, bad[rng.next_usize(bad.len())]);
                }
                2 => {
                    let bad = [0u16, 1, 63, 65, u16::MAX];
                    write_u16_le(&mut buf, 58, bad[rng.next_usize(bad.len())]);
                }
                _ => {
                    let bad = [0u16, 1_000, u16::MAX];
                    write_u16_le(&mut buf, 60, bad[rng.next_usize(bad.len())]);
                }
            }
        }
        5 => {
            // Targeted program header invariant violations.
            match rng.next_usize(6) {
                0 => {
                    // Duplicate PT_DYNAMIC or PT_INTERP by repurposing PT_PHDR (idx 0).
                    let dup_type = if rng.next_usize(2) == 0 { PT_DYNAMIC } else { PT_INTERP };
                    write_u32_le(&mut buf, phoff, dup_type);
                }
                1 => {
                    // Non-power-of-two PT_LOAD.p_align > 1.
                    let bad_aligns = [3u64, 6, 12, 0x1001];
                    let load_base = phoff + 2 * ELF64_PHDR_SIZE;
                    write_u64_le(&mut buf, load_base + 48, bad_aligns[rng.next_usize(bad_aligns.len())]);
                }
                2 => {
                    // PT_DYNAMIC vaddr/offset divergence or zero p_filesz.
                    let dyn_base = phoff + 3 * ELF64_PHDR_SIZE;
                    if rng.next_usize(2) == 0 {
                        write_u64_le(&mut buf, dyn_base + 16, 0xDEAD_0000);
                    } else {
                        write_u64_le(&mut buf, dyn_base + 32, 0);
                    }
                }
                3 => {
                    // PT_INTERP overlapping ehdr, zero size, or > MAX_INTERP_BYTES.
                    let interp_base = phoff + ELF64_PHDR_SIZE;
                    match rng.next_usize(3) {
                        0 => write_u64_le(&mut buf, interp_base + 8, 16),
                        1 => write_u64_le(&mut buf, interp_base + 32, 0),
                        _ => write_u64_le(&mut buf, interp_base + 32, 5_000),
                    }
                }
                4 => {
                    // Overlapping PT_LOADs (when appended segment exists) or vaddr+memsz overflow.
                    if phnum >= 5 {
                        let appended_load = phoff + 4 * ELF64_PHDR_SIZE;
                        write_u64_le(&mut buf, appended_load + 16, 0);
                    } else {
                        let load_base = phoff + 2 * ELF64_PHDR_SIZE;
                        write_u64_le(&mut buf, load_base + 16, 0xFFFF_FFFF_FFFF_F000);
                        write_u64_le(&mut buf, load_base + 40, 0x2000);
                    }
                }
                _ => {
                    // Erase PT_LOAD[0] so PT_DYNAMIC / DT_STRTAB have no PT_LOAD mapping.
                    let load_base = phoff + 2 * ELF64_PHDR_SIZE;
                    write_u32_le(&mut buf, load_base, 0);
                }
            }
        }
        6 => {
            // Violate PT_LOAD alignment congruence, p_filesz > p_memsz, or p_align <= 1 page congruence.
            let load_base = phoff + 2 * ELF64_PHDR_SIZE;
            match rng.next_usize(3) {
                0 => write_u64_le(&mut buf, load_base + 16, 0x123),
                1 => write_u64_le(&mut buf, load_base + 40, 1),
                _ => {
                    write_u64_le(&mut buf, load_base + 48, 1);
                    write_u64_le(&mut buf, load_base + 16, 0x100);
                }
            }
        }
        7 => {
            // Targeted dynamic table corruptions (omitted DT_STRSZ/DT_STRTAB, missing DT_NULL,
            // out-of-PT_LOAD DT_STRTAB, oversized DT_STRSZ, duplicate DT_STRSZ).
            let dyn_ph = phoff + 3 * ELF64_PHDR_SIZE;
            let dyn_off = read_u64_le(&buf, dyn_ph + 8) as usize;
            let dyn_sz = read_u64_le(&buf, dyn_ph + 32) as usize;
            let count = dyn_sz / ELF64_DYN_SIZE;
            let mut strtab_idx = None;
            let mut strsz_idx = None;
            let mut null_idx = None;
            let mut needed_idx = None;
            for i in 0..count {
                let tag = read_u64_le(&buf, dyn_off + i * ELF64_DYN_SIZE);
                match tag {
                    DT_STRTAB => strtab_idx = Some(i),
                    DT_STRSZ => strsz_idx = Some(i),
                    DT_NULL if null_idx.is_none() => null_idx = Some(i),
                    DT_NEEDED if needed_idx.is_none() => needed_idx = Some(i),
                    _ => {}
                }
            }
            match rng.next_usize(6) {
                0 => {
                    let idx = strsz_idx.expect("seed has DT_STRSZ");
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE, 0x1234);
                }
                1 => {
                    let idx = strtab_idx.expect("seed has DT_STRTAB");
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE, 0x1234);
                }
                2 => {
                    let idx = null_idx.expect("seed has DT_NULL");
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE, DT_DEBUG);
                }
                3 => {
                    let idx = strtab_idx.expect("seed has DT_STRTAB");
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE + 8, 0xDEAD_BEEF);
                }
                4 => {
                    let idx = strsz_idx.expect("seed has DT_STRSZ");
                    let bad_sz = if rng.next_usize(2) == 0 { 0x10_0000 } else { 0x0400_0001 };
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE + 8, bad_sz);
                }
                _ => {
                    let idx = needed_idx.expect("seed has DT_NEEDED");
                    write_u64_le(&mut buf, dyn_off + idx * ELF64_DYN_SIZE, DT_STRSZ);
                }
            }
        }
        8 => {
            // Targeted section header corruptions (duplicate SHT_DYNAMIC, bad sh_link, wrong strtab type,
            // truncated SHT_DYNAMIC).
            let s1 = shoff + ELF64_SHDR_SIZE;
            let s2 = shoff + 2 * ELF64_SHDR_SIZE;
            let s3 = shoff + 3 * ELF64_SHDR_SIZE;
            match rng.next_usize(4) {
                0 => write_u32_le(&mut buf, s1 + 4, SHT_DYNAMIC),
                1 => write_u32_le(&mut buf, s3 + 40, if rng.next_usize(2) == 0 { 0 } else { 99 }),
                2 => write_u32_le(&mut buf, s2 + 4, SHT_PROGBITS),
                _ => {
                    let past_eof = (buf.len() as u64) + 0x100;
                    write_u64_le(&mut buf, s3 + 24, past_eof);
                }
            }
        }
        9 => {
            // Strip NUL bytes or inject invalid UTF-8 in relocated .dynstr.
            let s2 = shoff + 2 * ELF64_SHDR_SIZE;
            let str_off = read_u64_le(&buf, s2 + 24) as usize;
            let str_sz = read_u64_le(&buf, s2 + 32) as usize;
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
        10 => {
            // Inject invalid UTF-8 into relocated PT_INTERP.
            let interp_ph = phoff + ELF64_PHDR_SIZE;
            let ioff = read_u64_le(&buf, interp_ph + 8) as usize;
            buf[ioff] = 0xFF;
            buf[ioff + 1] = 0xC0;
        }
        _ => {
            // Corrupt PT_LOAD file span past EOF.
            let load_base = phoff + 2 * ELF64_PHDR_SIZE;
            let oversize = (buf.len() as u64) + 0x1000;
            write_u64_le(&mut buf, load_base + 32, oversize);
            write_u64_le(&mut buf, load_base + 40, oversize);
        }
    }
    buf
}

#[test]
fn elf64_prng_fuzz_corpus_360_mutations_zero_panics_and_fail_closed() {
    let x86_raw = sample_x86_64_elf();
    let arm_raw = sample_aarch64_elf();
    let x86_interp_only_raw = sample_x86_64_interp_only_elf();
    let logical = Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool");

    // Baseline verification: unrelocated images fail closed; relocated images pass and are idempotent.
    assert!(verify_relocatable_elf64(&x86_raw).is_err());
    assert!(verify_relocatable_elf64(&arm_raw).is_err());
    assert!(verify_relocatable_elf64(&x86_interp_only_raw).is_err());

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

    // In-place PT_INTERP rewrite fuzz seed (`interp_changed && interp_fits_in_place &&
    // !dynstr_changed`).
    let (x86_inplace, inplace_report, inplace_witness) =
        relocate_elf64_bytes(&x86_interp_only_raw, logical, &RelocateMode::Prefix {
            dest_store: "/m".to_string(),
        })
        .expect("x86_64 in-place PT_INTERP relocation");
    assert!(inplace_report.changed, "in-place PT_INTERP rewrite must mark changed");
    assert!(!inplace_report.segment_appended, "in-place PT_INTERP rewrite must NOT append a new PT_LOAD segment");
    assert_eq!(
        inplace_witness.interp(),
        Some("/m/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2")
    );
    let (x86_inplace_2, inplace_rep_2, _) = relocate_elf64_bytes(&x86_inplace, logical, &RelocateMode::Prefix {
        dest_store: "/m".to_string(),
    })
    .expect("second in-place PT_INTERP pass");
    assert!(!inplace_rep_2.changed);
    assert_eq!(x86_inplace_2, x86_inplace);

    let seeds: [&[u8]; 8] = [
        &x86_raw,
        &arm_raw,
        &x86_interp_only_raw,
        &x86_origin,
        &arm_origin,
        &x86_prefix,
        &arm_prefix,
        &x86_inplace,
    ];
    let clean_seeds: [&[u8]; 5] = [&x86_origin, &arm_origin, &x86_prefix, &arm_prefix, &x86_inplace];
    for (idx, clean) in clean_seeds.iter().enumerate() {
        assert!(
            verify_relocatable_elf64(clean).is_ok(),
            "clean seed #{idx} must pass verify_relocatable_elf64 pre-mutation"
        );
    }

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

    // 3. 110 structured ELF64 field corruptions on CLEAN relocated binaries (non-tautological!).
    let mut structured_rejected = 0usize;
    for i in 0..110 {
        let base = clean_seeds[i % clean_seeds.len()];
        assert!(verify_relocatable_elf64(base).is_ok(), "clean seed pre-mutation must verify cleanly");
        let mutated = corrupt_elf_structured_field(base, &mut rng, i);
        let (v_ok, o_ok, p_ok) = exercise_elf_relocate_apis(&format!("structured-{i}"), &mutated);
        assert!(
            !v_ok && !o_ok && !p_ok,
            "structured corruption #{i} (arm={}, seed={}) on clean ELF MUST fail closed in all APIs (verify={v_ok}, origin={o_ok}, prefix={p_ok})",
            i % 12,
            i % clean_seeds.len()
        );
        rejected_verify += 1;
        structured_rejected += 1;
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
    assert_eq!(structured_rejected, 110, "all 110 structured ELF64 corruptions must fail closed");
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

fn strip_section_headers(img: &mut [u8]) {
    write_u64_le(img, 40, 0); // e_shoff = 0
    write_u16_le(img, 60, 0); // e_shnum = 0
}

#[test]
fn regression_1a_omitted_dt_strsz_fails_closed() {
    // 1. PT_DYNAMIC with DT_STRTAB + DT_RUNPATH=/nix/store/... and omitted DT_STRSZ (stripped shdrs).
    let mut img =
        build_synthetic_elf64(EM_X86_64, None, Some("/nix/store/evil1111evil1111evil1111evil1111-pkg/lib"), None, &[
            "libc.so.6",
        ]);
    strip_section_headers(&mut img);
    let phoff = read_u64_le(&img, 32) as usize;
    let dyn_ph = phoff + 2 * ELF64_PHDR_SIZE; // phdr 0 = PT_PHDR, 1 = PT_LOAD, 2 = PT_DYNAMIC
    let dyn_off = read_u64_le(&img, dyn_ph + 8) as usize;
    let dyn_sz = read_u64_le(&img, dyn_ph + 32) as usize;
    let count = dyn_sz / ELF64_DYN_SIZE;
    let mut patched_strsz = false;
    for i in 0..count {
        let base = dyn_off + i * ELF64_DYN_SIZE;
        if read_u64_le(&img, base) == DT_STRSZ {
            write_u64_le(&mut img, base, DT_DEBUG);
            patched_strsz = true;
        }
    }
    assert!(patched_strsz, "must locate DT_STRSZ entry");
    assert!(verify_relocatable_elf64(&img).is_err(), "omitted DT_STRSZ must fail verify");
    assert!(
        relocate_elf64_bytes(&img, Path::new("/tmp/tool"), &RelocateMode::Origin {
            origin_up_depth: Some(2),
        })
        .is_err(),
        "omitted DT_STRSZ must fail relocate"
    );

    // 2. DT_RUNPATH without either DT_STRTAB or DT_STRSZ must also fail closed.
    let mut no_strtab_or_sz = img.clone();
    for i in 0..count {
        let base = dyn_off + i * ELF64_DYN_SIZE;
        if read_u64_le(&no_strtab_or_sz, base) == DT_STRTAB {
            write_u64_le(&mut no_strtab_or_sz, base, DT_DEBUG);
        }
    }
    assert!(verify_relocatable_elf64(&no_strtab_or_sz).is_err());

    // 3. Empty DT_NULL-only PT_DYNAMIC with clean binary succeeds.
    let mut empty_dyn = build_synthetic_elf64(EM_X86_64, None, None, None, &[]);
    strip_section_headers(&mut empty_dyn);
    let e_phoff = read_u64_le(&empty_dyn, 32) as usize;
    let e_dyn_off = read_u64_le(&empty_dyn, e_phoff + 2 * ELF64_PHDR_SIZE + 8) as usize;
    write_u64_le(&mut empty_dyn, e_dyn_off, DT_NULL);
    write_u64_le(&mut empty_dyn, e_dyn_off + 8, 0);
    assert!(verify_relocatable_elf64(&empty_dyn).is_ok(), "empty DT_NULL-only PT_DYNAMIC should verify cleanly");
}

#[test]
fn regression_1b_duplicates_and_unterminated_dynamic_table_fail_closed() {
    // 1. Duplicate PT_DYNAMIC: first clean, second points to /nix/store/ (e_shnum = 0).
    let mut dup_dyn = build_synthetic_elf64(EM_X86_64, None, Some("/mantle/store/clean/lib"), None, &["libc.so.6"]);
    strip_section_headers(&mut dup_dyn);
    let orig_phoff = read_u64_le(&dup_dyn, 32) as usize;
    let orig_phnum = usize::from(read_u16_le(&dup_dyn, 56));
    let dyn_ph_spec = read_phdrs(&dup_dyn)[2];
    let new_phoff = align_up_u64(dup_dyn.len() as u64, 16) as usize;
    let new_phnum = orig_phnum + 1;
    let orig_ph_bytes = dup_dyn[orig_phoff..orig_phoff + orig_phnum * ELF64_PHDR_SIZE].to_vec();
    dup_dyn.resize(new_phoff + new_phnum * ELF64_PHDR_SIZE, 0);
    dup_dyn[new_phoff..new_phoff + orig_ph_bytes.len()].copy_from_slice(&orig_ph_bytes);
    write_phdr(&mut dup_dyn, new_phoff + orig_phnum * ELF64_PHDR_SIZE, &dyn_ph_spec);
    write_u64_le(&mut dup_dyn, 32, new_phoff as u64);
    write_u16_le(&mut dup_dyn, 56, new_phnum as u16);
    assert!(verify_relocatable_elf64(&dup_dyn).is_err(), "duplicate PT_DYNAMIC must fail closed");

    // 2. Duplicate PT_INTERP: first clean, second present.
    let mut dup_interp =
        build_synthetic_elf64(EM_X86_64, Some("/mantle/store/clean/ld.so"), None, None, &["libc.so.6"]);
    let ip_phoff = read_u64_le(&dup_interp, 32) as usize;
    let ip_phnum = usize::from(read_u16_le(&dup_interp, 56));
    let interp_spec = read_phdrs(&dup_interp)[1];
    let new_ip_phoff = align_up_u64(dup_interp.len() as u64, 16) as usize;
    let orig_ip_bytes = dup_interp[ip_phoff..ip_phoff + ip_phnum * ELF64_PHDR_SIZE].to_vec();
    dup_interp.resize(new_ip_phoff + (ip_phnum + 1) * ELF64_PHDR_SIZE, 0);
    dup_interp[new_ip_phoff..new_ip_phoff + orig_ip_bytes.len()].copy_from_slice(&orig_ip_bytes);
    write_phdr(&mut dup_interp, new_ip_phoff + ip_phnum * ELF64_PHDR_SIZE, &interp_spec);
    write_u64_le(&mut dup_interp, 32, new_ip_phoff as u64);
    write_u16_le(&mut dup_interp, 56, (ip_phnum + 1) as u16);
    assert!(verify_relocatable_elf64(&dup_interp).is_err(), "duplicate PT_INTERP must fail closed");

    // 3. Duplicate SHT_DYNAMIC section.
    let mut dup_sh_dyn = build_synthetic_elf64(EM_X86_64, None, Some("/mantle/store/clean/lib"), None, &["libc.so.6"]);
    let shoff = read_u64_le(&dup_sh_dyn, 40) as usize;
    write_u32_le(&mut dup_sh_dyn, shoff + ELF64_SHDR_SIZE + 4, SHT_DYNAMIC);
    assert!(verify_relocatable_elf64(&dup_sh_dyn).is_err(), "duplicate SHT_DYNAMIC must fail closed");

    // 4. Duplicate DT_RUNPATH, DT_RPATH, DT_STRTAB, and DT_STRSZ inside one dynamic table.
    let mut dup_rp =
        build_synthetic_elf64(EM_X86_64, None, Some("/mantle/store/clean/lib"), None, &["/nix/store/evil1111/lib"]);
    strip_section_headers(&mut dup_rp);
    let rp_phoff = read_u64_le(&dup_rp, 32) as usize;
    let rp_dyn_off = read_u64_le(&dup_rp, rp_phoff + 2 * ELF64_PHDR_SIZE + 8) as usize;
    assert_eq!(read_u64_le(&dup_rp, rp_dyn_off), DT_NEEDED);
    for dup_tag in [DT_RUNPATH, DT_STRTAB, DT_STRSZ] {
        let mut mutated = dup_rp.clone();
        write_u64_le(&mut mutated, rp_dyn_off, dup_tag);
        assert!(verify_relocatable_elf64(&mutated).is_err(), "duplicate tag {dup_tag} must fail closed");
    }

    let mut dup_rpath =
        build_synthetic_elf64(EM_X86_64, None, None, Some("/mantle/store/clean/lib"), &["/nix/store/evil1111/lib"]);
    strip_section_headers(&mut dup_rpath);
    let rpath_phoff = read_u64_le(&dup_rpath, 32) as usize;
    let rpath_dyn_off = read_u64_le(&dup_rpath, rpath_phoff + 2 * ELF64_PHDR_SIZE + 8) as usize;
    assert_eq!(read_u64_le(&dup_rpath, rpath_dyn_off), DT_NEEDED);
    write_u64_le(&mut dup_rpath, rpath_dyn_off, DT_RPATH);
    assert!(verify_relocatable_elf64(&dup_rpath).is_err(), "duplicate DT_RPATH must fail closed");

    // 5. > 8,192 non-DT_NULL dynamic entries (both with DT_NULL past 8,192 and with no DT_NULL).
    let mut dynstr: Vec<u8> = vec![0];
    let evil_rp_off = dynstr.len() as u64;
    dynstr.extend_from_slice(b"/nix/store/hidden-past-8192/lib\0");

    let phoff: u64 = ELF64_EHDR_SIZE as u64;
    let ph_count: u16 = 2; // PT_LOAD, PT_DYNAMIC
    let dynstr_off = align_up_u64(phoff + u64::from(ph_count) * ELF64_PHDR_SIZE as u64, 16);
    let dyn_off = align_up_u64(dynstr_off + dynstr.len() as u64, 16);
    let total_entries = 8_195usize; // DT_STRTAB, DT_STRSZ, 8191 DT_DEBUG, DT_RUNPATH at 8193, DT_NULL at 8194
    let dyn_len = (total_entries * ELF64_DYN_SIZE) as u64;
    let load_size = align_up_u64(dyn_off + dyn_len, 16);
    let mut huge = vec![0u8; load_size as usize];
    huge[0..4].copy_from_slice(&ELF_MAGIC);
    huge[4] = ELFCLASS64;
    huge[5] = ELFDATA2LSB;
    huge[6] = 1;
    write_u16_le(&mut huge, 16, 3);
    write_u16_le(&mut huge, 18, EM_X86_64);
    write_u32_le(&mut huge, 20, 1);
    write_u64_le(&mut huge, 32, phoff);
    write_u16_le(&mut huge, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut huge, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut huge, 56, ph_count);
    write_phdr(&mut huge, phoff as usize, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0,
        p_paddr: 0,
        p_filesz: load_size,
        p_memsz: load_size,
        p_align: 0x1000,
    });
    write_phdr(&mut huge, phoff as usize + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_DYNAMIC,
        p_flags: PF_R,
        p_offset: dyn_off,
        p_vaddr: dyn_off,
        p_paddr: dyn_off,
        p_filesz: dyn_len,
        p_memsz: dyn_len,
        p_align: 8,
    });
    huge[dynstr_off as usize..(dynstr_off as usize) + dynstr.len()].copy_from_slice(&dynstr);
    let write_entry = |buf: &mut [u8], idx: usize, tag: u64, val: u64| {
        let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
        write_u64_le(buf, base, tag);
        write_u64_le(buf, base + 8, val);
    };
    write_entry(&mut huge, 0, DT_STRTAB, dynstr_off);
    write_entry(&mut huge, 1, DT_STRSZ, dynstr.len() as u64);
    for i in 2..8_193 {
        write_entry(&mut huge, i, DT_DEBUG, 0);
    }
    write_entry(&mut huge, 8_193, DT_RUNPATH, evil_rp_off);
    write_entry(&mut huge, 8_194, DT_NULL, 0);
    assert!(
        verify_relocatable_elf64(&huge).is_err(),
        ">8192 dynamic entries with DT_NULL past limit must fail closed"
    );

    // Also test replacing final DT_NULL with DT_DEBUG (zero DT_NULL anywhere in table).
    write_entry(&mut huge, 8_194, DT_DEBUG, 0);
    assert!(
        verify_relocatable_elf64(&huge).is_err(),
        ">8192 dynamic entries without any DT_NULL must fail closed"
    );
}

#[test]
fn regression_1c_pt_dynamic_vaddr_mismatch_cross_load_strtab_and_overlapping_loads_fail_closed() {
    // 1. PT_DYNAMIC file-offset vs vaddr mapping mismatch.
    let mut mismatch = build_synthetic_elf64(EM_X86_64, None, Some("/mantle/store/clean/lib"), None, &["libc.so.6"]);
    strip_section_headers(&mut mismatch);
    let phoff = read_u64_le(&mismatch, 32) as usize;
    let dyn_ph_base = phoff + 2 * ELF64_PHDR_SIZE;
    let orig_dyn_vaddr = read_u64_le(&mismatch, dyn_ph_base + 16);
    // Shift PT_DYNAMIC.p_vaddr by +16 while keeping p_offset unchanged (still inside PT_LOAD,
    // so only the file-offset == mapped-vaddr check catches it!).
    write_u64_le(&mut mismatch, dyn_ph_base + 16, orig_dyn_vaddr.saturating_sub(16));
    assert!(
        verify_relocatable_elf64(&mismatch).is_err(),
        "PT_DYNAMIC file-offset vs PT_LOAD vaddr mismatch must fail closed"
    );

    // 2. Cross-PT_LOAD DT_STRTAB (starts in PT_LOAD[0] at 0x400ff0, strsz=0x40 crosses into
    //    PT_LOAD[1]).
    let total = 0x3000usize;
    let mut cross = vec![0u8; total];
    cross[0..4].copy_from_slice(&ELF_MAGIC);
    cross[4] = ELFCLASS64;
    cross[5] = ELFDATA2LSB;
    cross[6] = 1;
    write_u16_le(&mut cross, 16, 3);
    write_u16_le(&mut cross, 18, EM_X86_64);
    write_u32_le(&mut cross, 20, 1);
    write_u64_le(&mut cross, 32, ELF64_EHDR_SIZE as u64);
    write_u16_le(&mut cross, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut cross, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut cross, 56, 3); // PT_LOAD[0], PT_LOAD[1], PT_DYNAMIC

    // PT_LOAD[0]: vaddr 0x400000..0x401000, file offset 0x0000..0x1000
    write_phdr(&mut cross, ELF64_EHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 0x1000,
        p_memsz: 0x1000,
        p_align: 0x1000,
    });
    // PT_LOAD[1]: vaddr 0x401000..0x402000, file offset 0x2000..0x3000 (file gap at 0x1000..0x2000!)
    write_phdr(&mut cross, ELF64_EHDR_SIZE + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0x2000,
        p_vaddr: 0x40_1000,
        p_paddr: 0x40_1000,
        p_filesz: 0x1000,
        p_memsz: 0x1000,
        p_align: 0x1000,
    });
    let dyn_off = 0x200usize;
    let dyn_entries: [(u64, u64); 4] = [
        (DT_STRTAB, 0x40_0FF0),
        (DT_STRSZ, 0x40),
        (DT_RUNPATH, 0x20),
        (DT_NULL, 0),
    ];
    let dyn_len = (dyn_entries.len() * ELF64_DYN_SIZE) as u64;
    write_phdr(&mut cross, ELF64_EHDR_SIZE + 2 * ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_DYNAMIC,
        p_flags: PF_R,
        p_offset: dyn_off as u64,
        p_vaddr: 0x40_0000 + dyn_off as u64,
        p_paddr: 0x40_0000 + dyn_off as u64,
        p_filesz: dyn_len,
        p_memsz: dyn_len,
        p_align: 8,
    });
    for (i, (tag, val)) in dyn_entries.iter().enumerate() {
        write_u64_le(&mut cross, dyn_off + i * ELF64_DYN_SIZE, *tag);
        write_u64_le(&mut cross, dyn_off + i * ELF64_DYN_SIZE + 8, *val);
    }
    // Decoy clean string in file gap at 0x1010 vs evil /nix/store string in runtime PT_LOAD[1] at
    // 0x2010!
    cross[0x1010..0x1010 + b"/mantle/store/ok\0".len()].copy_from_slice(b"/mantle/store/ok\0");
    cross[0x2010..0x2010 + b"/nix/store/evil\0".len()].copy_from_slice(b"/nix/store/evil\0");
    assert!(
        verify_relocatable_elf64(&cross).is_err(),
        "DT_STRTAB spanning across two PT_LOAD segments must fail closed"
    );

    // 3. Overlapping PT_LOAD segments (raw overlap AND shared-page MAP_FIXED conflict).
    let mut overlap = vec![0u8; 0x3000];
    overlap[0..4].copy_from_slice(&ELF_MAGIC);
    overlap[4] = ELFCLASS64;
    overlap[5] = ELFDATA2LSB;
    overlap[6] = 1;
    write_u16_le(&mut overlap, 16, 3);
    write_u16_le(&mut overlap, 18, EM_X86_64);
    write_u32_le(&mut overlap, 20, 1);
    write_u64_le(&mut overlap, 32, ELF64_EHDR_SIZE as u64);
    write_u16_le(&mut overlap, 52, ELF64_EHDR_SIZE as u16);
    write_u16_le(&mut overlap, 54, ELF64_PHDR_SIZE as u16);
    write_u16_le(&mut overlap, 56, 2);
    write_phdr(&mut overlap, ELF64_EHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 0x2000,
        p_memsz: 0x2000,
        p_align: 0x1000,
    });
    write_phdr(&mut overlap, ELF64_EHDR_SIZE + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0x1000,
        p_vaddr: 0x40_1000,
        p_paddr: 0x40_1000,
        p_filesz: 0x1000,
        p_memsz: 0x1000,
        p_align: 0x1000,
    });
    assert!(verify_relocatable_elf64(&overlap).is_err(), "overlapping PT_LOAD virtual ranges must fail closed");

    // Shared-page MAP_FIXED conflict (non-overlapping raw ranges on same page with different file
    // offsets).
    write_phdr(&mut overlap, ELF64_EHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: 0x40_0000,
        p_paddr: 0x40_0000,
        p_filesz: 0x500,
        p_memsz: 0x500,
        p_align: 0x1000,
    });
    write_phdr(&mut overlap, ELF64_EHDR_SIZE + ELF64_PHDR_SIZE, &PhdrSpec {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0x1500,
        p_vaddr: 0x40_0500,
        p_paddr: 0x40_0500,
        p_filesz: 0x200,
        p_memsz: 0x200,
        p_align: 0x1000,
    });
    assert!(verify_relocatable_elf64(&overlap).is_err(), "shared-page MAP_FIXED conflict must fail closed");
}

#[test]
fn regression_1d_non_normalized_nix_store_paths_fail_closed() {
    let sneaky_paths = [
        "/nix//store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld.so",
        "/nix/./store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld.so",
        "/nix/a/../store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc/lib/ld.so",
        "/../../../nix/foo/.././store/aaaa1111/lib/ld.so",
        "/nix/a:b/../store/aaaa1111/lib/ld.so",
        "$ORIGIN/../../nix/./store/aaaa1111/lib/ld.so",
    ];
    for sneaky in sneaky_paths {
        let interp_img = build_synthetic_elf64(EM_X86_64, Some(sneaky), None, None, &["libc.so.6"]);
        assert!(verify_relocatable_elf64(&interp_img).is_err(), "PT_INTERP={sneaky:?} must fail closed");

        let needed_img = build_synthetic_elf64(EM_X86_64, None, None, None, &[sneaky]);
        assert!(verify_relocatable_elf64(&needed_img).is_err(), "DT_NEEDED={sneaky:?} must fail closed");
    }

    let sneaky_lists = [
        "/mantle/store/ok:/nix//store/aaaa1111/lib",
        "/mantle/store/ok:/nix/./store/aaaa1111/lib",
        "/mantle/store/ok:/nix/foo/../store/aaaa1111/lib",
        "/nix/a/../store",
    ];
    for list in sneaky_lists {
        let rp_img = build_synthetic_elf64(EM_X86_64, None, Some(list), None, &["libc.so.6"]);
        assert!(verify_relocatable_elf64(&rp_img).is_err(), "DT_RUNPATH={list:?} must fail closed");

        let rpath_img = build_synthetic_elf64(EM_X86_64, None, None, Some(list), &["libc.so.6"]);
        assert!(verify_relocatable_elf64(&rpath_img).is_err(), "DT_RPATH={list:?} must fail closed");
    }

    // Prefix mode --dest-store must also reject non-normalized /nix/store paths.
    let raw = sample_x86_64_elf();
    for bad_dest in ["/nix//store", "/nix/./store", "/nix/a/../store"] {
        assert!(
            relocate_elf64_bytes(&raw, Path::new("/tmp/tool"), &RelocateMode::Prefix {
                dest_store: bad_dest.to_string(),
            })
            .is_err(),
            "--dest-store {bad_dest:?} must fail closed"
        );
    }
}

#[test]
fn regression_2_origin_up_depth_cap_fails_closed_without_oom() {
    assert_eq!(MAX_REL_UP_DEPTH, 64);
    let raw = sample_x86_64_elf();
    let logical = Path::new("/tmp/tool");

    for bad_depth in [MAX_REL_UP_DEPTH + 1, 65, 1_000_000, usize::MAX / 2, usize::MAX] {
        let res = relocate_elf64_bytes(&raw, logical, &RelocateMode::Origin {
            origin_up_depth: Some(bad_depth),
        });
        assert!(res.is_err(), "origin_up_depth={bad_depth} must fail closed without panicking or OOM");
    }

    let ok_res = relocate_elf64_bytes(&raw, logical, &RelocateMode::Origin {
        origin_up_depth: Some(MAX_REL_UP_DEPTH),
    });
    assert!(ok_res.is_ok(), "origin_up_depth={MAX_REL_UP_DEPTH} at exact cap should succeed");
}

#[test]
fn regression_3_live_compiled_big_bss_relocated_verified_and_executed() {
    // 0. Unconditional synthetic 64 KiB .bss PT_LOAD zero-materialization test.
    let mut synth_bss = sample_x86_64_elf();
    let s_phoff = read_u64_le(&synth_bss, 32) as usize;
    let s_load_base = s_phoff + 2 * ELF64_PHDR_SIZE;
    let s_orig_filesz = read_u64_le(&synth_bss, s_load_base + 32);
    write_u64_le(&mut synth_bss, s_load_base + 40, s_orig_filesz + 65_536);
    let (synth_reloc, synth_rep, _) = relocate_elf64_bytes(
        &synth_bss,
        Path::new("/nix/store/ffff6666ffff6666ffff6666ffff6666-tool-1.0/bin/tool"),
        &RelocateMode::Origin { origin_up_depth: None },
    )
    .expect("synthetic 64 KiB .bss relocation should succeed");
    assert!(synth_rep.changed && synth_rep.segment_appended);
    assert!(verify_relocatable_elf64(&synth_reloc).is_ok());
    for ph in read_phdrs(&synth_reloc).iter().filter(|ph| ph.p_type == PT_LOAD) {
        assert_eq!(ph.p_filesz, ph.p_memsz, "synthetic .bss PT_LOAD must be zero-materialized");
    }

    // 1. Live compiled ELF64 with 64 KiB .bss (`static volatile char big_bss[65536]`).
    let temp = tempfile::tempdir().expect("tempdir");
    let c_src = temp.path().join("big_bss.c");
    let bin_path = temp.path().join("big_bss");
    let reloc_path = temp.path().join("big_bss_reloc");
    fs::write(
        &c_src,
        concat!(
            "#include <stdio.h>\n",
            "static volatile char big_bss[65536];\n",
            "int main(void) {\n",
            "    int init_zero = (big_bss[0] == 0 && big_bss[32768] == 0 && big_bss[65535] == 0);\n",
            "    big_bss[0] = 42;\n",
            "    big_bss[65535] = 99;\n",
            "    printf(\"zero=%d first=%d last=%d\\n\", init_zero, (int)big_bss[0], (int)big_bss[65535]);\n",
            "    return init_zero ? 0 : 1;\n",
            "}\n"
        ),
    )
    .expect("write big_bss.c");

    let cc_status = Command::new("cc").args(["-O2", "-o"]).arg(&bin_path).arg(&c_src).status().expect("invoke cc");
    assert!(cc_status.success(), "cc compilation of big_bss.c failed");

    let orig_bytes = fs::read(&bin_path).expect("read compiled big_bss");
    let orig_phdrs = read_phdrs(&orig_bytes);
    let max_orig_bss = orig_phdrs
        .iter()
        .filter(|ph| ph.p_type == PT_LOAD)
        .map(|ph| ph.p_memsz.saturating_sub(ph.p_filesz))
        .max()
        .unwrap_or(0);
    assert!(
        max_orig_bss >= 65_536,
        "compiled big_bss binary must have >= 64 KiB .bss gap in PT_LOAD, got {max_orig_bss}"
    );

    let fake_store = temp.path().join("mantle-live-big-bss-longer-store-prefix");
    fs::create_dir_all(&fake_store).expect("create fake store");
    let mode = RelocateMode::Prefix {
        dest_store: fake_store.to_string_lossy().into_owned(),
    };

    let (report, witness) = relocate_elf64_file(&bin_path, Some(&reloc_path), &mode).expect("relocate big_bss binary");

    if let Some(ref orig_interp) = report.orig_interp
        && let Some(rest) = orig_interp.strip_prefix("/nix/store/")
    {
        assert!(report.changed, "big_bss binary should be relocated");
        assert!(report.segment_appended, "longer store prefix must append PT_LOAD");
        assert!(
            witness.interp().expect("rewritten interp").starts_with(fake_store.to_string_lossy().as_ref()),
            "witness interp must point inside fake_store"
        );

        let reloc_bytes = fs::read(&reloc_path).expect("read relocated big_bss");
        let reloc_phdrs = read_phdrs(&reloc_bytes);
        let reloc_load_count = reloc_phdrs.iter().filter(|ph| ph.p_type == PT_LOAD).count();
        for ph in reloc_phdrs.iter().filter(|ph| ph.p_type == PT_LOAD) {
            assert_eq!(
                ph.p_filesz, ph.p_memsz,
                "every PT_LOAD after segment append must have zero .bss gap for Linux < 6.7 ABI safety (vaddr={:#x})",
                ph.p_vaddr
            );
        }

        // Symlink every /nix/store entry referenced by original PT_INTERP / RUNPATH / RPATH into
        // fake_store.
        let mut entries_to_link = BTreeSet::new();
        if let Some(entry) = rest.split('/').next() {
            entries_to_link.insert(entry.to_string());
        }
        for maybe_list in [report.orig_runpath.as_deref(), report.orig_rpath.as_deref()] {
            if let Some(list) = maybe_list {
                for dir in list.split(':') {
                    if let Some(r) = dir.strip_prefix("/nix/store/")
                        && let Some(entry) = r.split('/').next()
                    {
                        entries_to_link.insert(entry.to_string());
                    }
                }
            }
        }
        for entry in entries_to_link {
            let target = Path::new("/nix/store").join(&entry);
            let link = fake_store.join(&entry);
            if target.exists() && !link.exists() {
                std::os::unix::fs::symlink(&target, &link).expect("symlink store entry");
            }
        }

        let output = Command::new(&reloc_path).output().expect("execute relocated big_bss binary");
        assert!(
            output.status.success(),
            "relocated big_bss ELF64 binary failed to execute: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert_eq!(stdout, "zero=1 first=42 last=99");
        eprintln!(
            "[live-big-bss] orig_bss={max_orig_bss}B -> reloc_loads={reloc_load_count} (all p_filesz==p_memsz), stdout={stdout:?}"
        );
    }
}

#[test]
fn regression_6_alignment_etype_and_header_overlap_fail_closed() {
    let clean = build_synthetic_elf64(EM_X86_64, Some("/mantle/store/clean/ld.so"), None, None, &["libc.so.6"]);
    assert!(verify_relocatable_elf64(&clean).is_ok(), "clean baseline must verify");

    // 1. Non-power-of-two PT_LOAD.p_align = 3.
    let mut bad_align = clean.clone();
    let phoff = read_u64_le(&bad_align, 32) as usize;
    let load_base = phoff + 2 * ELF64_PHDR_SIZE;
    write_u64_le(&mut bad_align, load_base + 48, 3);
    assert!(verify_relocatable_elf64(&bad_align).is_err(), "p_align=3 must fail closed");

    // 2. PT_LOAD.p_align <= 1 with non-page-congruent vaddr/offset.
    let mut bad_unit_align = clean.clone();
    write_u64_le(&mut bad_unit_align, load_base + 48, 1);
    write_u64_le(&mut bad_unit_align, load_base + 16, 0x100);
    assert!(verify_relocatable_elf64(&bad_unit_align).is_err(), "p_align=1 misaligned must fail closed");

    // 3. ET_REL and ET_CORE must never mint VerifiedRelocatableElf.
    for bad_etype in [ET_REL, ET_CORE] {
        let mut obj = clean.clone();
        write_u16_le(&mut obj, 16, bad_etype);
        assert!(verify_relocatable_elf64(&obj).is_err(), "e_type={bad_etype} must fail closed");
    }

    // 4. e_phoff in 1..64 even when e_phnum == 0.
    let mut bad_phoff = clean.clone();
    write_u64_le(&mut bad_phoff, 32, 32);
    write_u16_le(&mut bad_phoff, 56, 0);
    assert!(verify_relocatable_elf64(&bad_phoff).is_err(), "e_phoff=32 with e_phnum=0 must fail closed");

    // 5. e_shoff < 64 when e_shnum > 0 (and non-zero e_shoff < 64 when e_shnum == 0).
    let mut bad_shoff = clean.clone();
    write_u64_le(&mut bad_shoff, 40, 32);
    assert!(verify_relocatable_elf64(&bad_shoff).is_err(), "e_shoff=32 with e_shnum>0 must fail closed");

    write_u16_le(&mut bad_shoff, 60, 0);
    assert!(verify_relocatable_elf64(&bad_shoff).is_err(), "e_shoff=32 with e_shnum=0 must fail closed");
}
