#![forbid(unsafe_code)]
//! Integration tests for Audit Fix #4:
//! - Semantic ELF64-LE `ElfDylibIdentity` hashing:
//!   - Unpadded differing-length `DT_RUNPATH` (shifting `.dynstr` size, `DT_SONAME` / `.dynsym`
//!     `st_name` offsets, and `e_shoff`)
//!   - Linker `.dynstr` `SHF_STRINGS` suffix tail-merging (`DT_NEEDED` sharing suffix with
//!     `DT_RUNPATH`)
//!   - `PT_DYNAMIC`, extended `e_shnum == 0` / `SHN_XINDEX`, and 4/8-byte `SHT_NOTE` alignment
//!   - Production wiring through `crunch_rustc_wrapper::declared_input_digest_blake3` for `.so`
//!     proc-macros
//! - Hardened streaming stderr/stdout tee:
//!   - Live Cargo `--json=artifacts` pipelining delivery before child process exit
//!   - Wall-clock timeout killing hung child cleanly (`did_timeout == true`) + bounded post-kill
//!     drain surviving leaked grandchildren
//!   - Line-boundary-safe JSON stderr truncation (`preserve_complete_lines = true`) never emitting
//!     a half-written JSON line in `stderr_captured`

use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache_core::procmacro_id::ELF_MAGIC;
use crunch_rust_cache_core::procmacro_id::ELF64_DYN_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_EHDR_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_PHDR_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_SHDR_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_SYM_BYTES;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdentityKind;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id_with_policy;
use crunch_rust_cache_core::wrapper::DeclaredInputKind;
use crunch_rustc_wrapper::declared_input_digest_blake3;
use crunch_rustc_wrapper::procmacro_stream::ProcMacroStreamError;
use crunch_rustc_wrapper::procmacro_stream::StreamTeeConfig;
use crunch_rustc_wrapper::procmacro_stream::compute_procmacro_file_id;
use crunch_rustc_wrapper::procmacro_stream::run_command_streaming_tee;
use crunch_rustc_wrapper::procmacro_stream::run_command_streaming_tee_with_config;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const SHT_NULL: u32 = 0;
const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOTE: u32 = 7;
const SHT_DYNSYM: u32 = 11;

const SHN_UNDEF: u16 = 0;
const SHN_XINDEX: u16 = 0xffff;

const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_STRTAB: i64 = 5;
const DT_STRSZ: i64 = 10;
const DT_SONAME: i64 = 14;
const DT_RPATH: i64 = 15;
const DT_RUNPATH: i64 = 29;
const DT_FLAGS: i64 = 30;
const NT_GNU_BUILD_ID: u32 = 3;
const NT_GNU_PROPERTY_TYPE_0: u32 = 5;

struct SyntheticDylibConfig<'a> {
    needed: &'a [u8],
    soname: &'a [u8],
    runpath: &'a [u8],
    rpath: &'a [u8],
    exported_symbol: &'a [u8],
    text: &'a [u8],
    rodata: &'a [u8],
    build_id: &'a [u8],
    tail_merge_needed_with_runpath: bool,
    include_pt_dynamic: bool,
    extended_shnum: bool,
    note_align: u64,
    extra_note: Option<&'a [u8]>,
}

impl<'a> Default for SyntheticDylibConfig<'a> {
    fn default() -> Self {
        Self {
            needed: b"libc.so.6",
            soname: b"libserde_derive-1234abcd.so",
            runpath: b"/mantle/store/short/lib",
            rpath: b"/mantle/store/rpath-1111/lib",
            exported_symbol: b"__rustc_proc_macro_decls_serde_derive",
            text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
            rodata: b"serde_derive_macro_v1\0",
            build_id: &[0x1a; 20],
            tail_merge_needed_with_runpath: false,
            include_pt_dynamic: true,
            extended_shnum: false,
            note_align: 4,
            extra_note: None,
        }
    }
}

struct BuiltSyntheticDylib {
    bytes: Vec<u8>,
    dynstr_len: usize,
    soname_dynstr_off: u64,
    sym_st_name: u32,
    e_shoff: u64,
}

fn push_phdr(buf: &mut Vec<u8>, p_type: u32, p_flags: u32, p_offset: u64, p_vaddr: u64, p_filesz: u64) {
    buf.extend_from_slice(&p_type.to_le_bytes());
    buf.extend_from_slice(&p_flags.to_le_bytes());
    buf.extend_from_slice(&p_offset.to_le_bytes());
    buf.extend_from_slice(&p_vaddr.to_le_bytes());
    buf.extend_from_slice(&p_vaddr.to_le_bytes());
    buf.extend_from_slice(&p_filesz.to_le_bytes());
    buf.extend_from_slice(&p_filesz.to_le_bytes());
    buf.extend_from_slice(&8u64.to_le_bytes());
}

fn push_shdr(
    buf: &mut Vec<u8>,
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
    sh_addralign: u64,
    sh_entsize: u64,
) {
    buf.extend_from_slice(&sh_name.to_le_bytes());
    buf.extend_from_slice(&sh_type.to_le_bytes());
    buf.extend_from_slice(&sh_flags.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
    buf.extend_from_slice(&sh_offset.to_le_bytes());
    buf.extend_from_slice(&sh_size.to_le_bytes());
    buf.extend_from_slice(&sh_link.to_le_bytes());
    buf.extend_from_slice(&sh_info.to_le_bytes());
    buf.extend_from_slice(&sh_addralign.to_le_bytes());
    buf.extend_from_slice(&sh_entsize.to_le_bytes());
}

fn push_sym(buf: &mut Vec<u8>, st_name: u32, st_info: u8, st_other: u8, st_shndx: u16, st_value: u64, st_size: u64) {
    buf.extend_from_slice(&st_name.to_le_bytes());
    buf.push(st_info);
    buf.push(st_other);
    buf.extend_from_slice(&st_shndx.to_le_bytes());
    buf.extend_from_slice(&st_value.to_le_bytes());
    buf.extend_from_slice(&st_size.to_le_bytes());
}

fn append_note(buf: &mut Vec<u8>, name: &[u8], note_type: u32, desc: &[u8], align: usize) {
    buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    buf.extend_from_slice(&note_type.to_le_bytes());
    buf.extend_from_slice(name);
    while !buf.len().is_multiple_of(align) {
        buf.push(0);
    }
    buf.extend_from_slice(desc);
    while !buf.len().is_multiple_of(align) {
        buf.push(0);
    }
}

fn build_synthetic_elf64_le_dylib(cfg: &SyntheticDylibConfig<'_>) -> BuiltSyntheticDylib {
    let mut shstrtab = vec![0u8];
    let name_shstrtab = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");
    let name_dynstr = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynstr\0");
    let name_dynamic = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynamic\0");
    let name_dynsym = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynsym\0");
    let name_text = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".text\0");
    let name_rodata = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".rodata\0");
    let name_note = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".note.gnu.build-id\0");

    // NO slot padding! `DT_RUNPATH` is placed first so changing its length
    // genuinely changes `.dynstr` `sh_size`, shifts `DT_SONAME`, shifts
    // `.dynsym` `st_name`, and shifts `e_shoff`.
    let mut dynstr = vec![0u8];
    let off_runpath = dynstr.len() as u64;
    dynstr.extend_from_slice(cfg.runpath);
    dynstr.push(0);

    let off_needed = if cfg.tail_merge_needed_with_runpath {
        assert!(cfg.runpath.ends_with(cfg.needed), "tail-merge test requires runpath to end with needed suffix");
        off_runpath + (cfg.runpath.len() - cfg.needed.len()) as u64
    } else {
        let off = dynstr.len() as u64;
        dynstr.extend_from_slice(cfg.needed);
        dynstr.push(0);
        off
    };

    let off_rpath = dynstr.len() as u64;
    dynstr.extend_from_slice(cfg.rpath);
    dynstr.push(0);

    let off_soname = dynstr.len() as u64;
    dynstr.extend_from_slice(cfg.soname);
    dynstr.push(0);

    let off_sym = dynstr.len() as u32;
    dynstr.extend_from_slice(cfg.exported_symbol);
    dynstr.push(0);

    let mut dynsym = Vec::new();
    push_sym(&mut dynsym, 0, 0, 0, SHN_UNDEF, 0, 0);
    push_sym(&mut dynsym, off_sym, 0x12, 0, 5, 0x2000, cfg.text.len() as u64);

    let note_align = cfg.note_align.max(4) as usize;
    let mut note = Vec::new();
    append_note(&mut note, b"GNU\0", NT_GNU_BUILD_ID, cfg.build_id, note_align);
    if let Some(extra) = cfg.extra_note {
        append_note(&mut note, b"GNU\0", NT_GNU_PROPERTY_TYPE_0, extra, note_align);
    }

    let phdr_count = if cfg.include_pt_dynamic { 2usize } else { 0usize };
    let phoff = if phdr_count > 0 { ELF64_EHDR_BYTES as u64 } else { 0 };
    let mut elf = vec![0u8; ELF64_EHDR_BYTES + phdr_count * ELF64_PHDR_BYTES];

    let shstrtab_off = elf.len() as u64;
    elf.extend_from_slice(&shstrtab);
    let dynstr_off = elf.len() as u64;
    elf.extend_from_slice(&dynstr);
    while !elf.len().is_multiple_of(8) {
        elf.push(0);
    }

    let mut dynamic = Vec::new();
    for (tag, val) in [
        (DT_NEEDED, off_needed),
        (DT_SONAME, off_soname),
        (DT_RPATH, off_rpath),
        (DT_RUNPATH, off_runpath),
        (DT_STRTAB, dynstr_off),
        (DT_STRSZ, dynstr.len() as u64),
        (DT_FLAGS, 0x8),
        (DT_NULL, 0u64),
    ] {
        dynamic.extend_from_slice(&tag.to_le_bytes());
        dynamic.extend_from_slice(&val.to_le_bytes());
    }

    let dynamic_off = elf.len() as u64;
    elf.extend_from_slice(&dynamic);
    let dynsym_off = elf.len() as u64;
    elf.extend_from_slice(&dynsym);
    let text_off = elf.len() as u64;
    elf.extend_from_slice(cfg.text);
    let rodata_off = elf.len() as u64;
    elf.extend_from_slice(cfg.rodata);
    while !elf.len().is_multiple_of(8) {
        elf.push(0);
    }
    let note_off = elf.len() as u64;
    elf.extend_from_slice(&note);
    while !elf.len().is_multiple_of(8) {
        elf.push(0);
    }

    let load_filesz = elf.len() as u64;
    let shoff = elf.len() as u64;
    let total_sections = 8u64;
    let shstrndx = 1u32;

    push_shdr(
        &mut elf,
        0,
        SHT_NULL,
        0,
        0,
        if cfg.extended_shnum { total_sections } else { 0 },
        if cfg.extended_shnum { shstrndx } else { 0 },
        0,
        0,
        0,
    );
    push_shdr(&mut elf, name_shstrtab, SHT_STRTAB, 0, shstrtab_off, shstrtab.len() as u64, 0, 0, 1, 0);
    push_shdr(&mut elf, name_dynstr, SHT_STRTAB, 2, dynstr_off, dynstr.len() as u64, 0, 0, 1, 0);
    push_shdr(
        &mut elf,
        name_dynamic,
        SHT_DYNAMIC,
        3,
        dynamic_off,
        dynamic.len() as u64,
        2, // sh_link -> .dynstr
        0,
        8,
        ELF64_DYN_BYTES as u64,
    );
    push_shdr(
        &mut elf,
        name_dynsym,
        SHT_DYNSYM,
        2,
        dynsym_off,
        dynsym.len() as u64,
        2, // sh_link -> .dynstr
        1,
        8,
        ELF64_SYM_BYTES as u64,
    );
    push_shdr(&mut elf, name_text, SHT_PROGBITS, 6, text_off, cfg.text.len() as u64, 0, 0, 16, 0);
    push_shdr(&mut elf, name_rodata, SHT_PROGBITS, 2, rodata_off, cfg.rodata.len() as u64, 0, 0, 8, 0);
    push_shdr(&mut elf, name_note, SHT_NOTE, 2, note_off, note.len() as u64, 0, 0, cfg.note_align, 0);

    if cfg.include_pt_dynamic {
        let mut ph_buf = Vec::with_capacity(phdr_count * ELF64_PHDR_BYTES);
        push_phdr(&mut ph_buf, PT_LOAD, 5, 0, 0, load_filesz);
        push_phdr(&mut ph_buf, PT_DYNAMIC, 6, dynamic_off, dynamic_off, dynamic.len() as u64);
        elf[ELF64_EHDR_BYTES..ELF64_EHDR_BYTES + ph_buf.len()].copy_from_slice(&ph_buf);
    }

    elf[0..4].copy_from_slice(&ELF_MAGIC);
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    elf[32..40].copy_from_slice(&phoff.to_le_bytes());
    elf[40..48].copy_from_slice(&shoff.to_le_bytes());
    elf[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes());
    elf[54..56].copy_from_slice(&(if phdr_count > 0 { ELF64_PHDR_BYTES as u16 } else { 0 }).to_le_bytes());
    elf[56..58].copy_from_slice(&(phdr_count as u16).to_le_bytes());
    elf[58..60].copy_from_slice(&(ELF64_SHDR_BYTES as u16).to_le_bytes());
    elf[60..62].copy_from_slice(
        &(if cfg.extended_shnum {
            0u16
        } else {
            total_sections as u16
        })
        .to_le_bytes(),
    );
    elf[62..64].copy_from_slice(
        &(if cfg.extended_shnum {
            SHN_XINDEX
        } else {
            shstrndx as u16
        })
        .to_le_bytes(),
    );

    BuiltSyntheticDylib {
        bytes: elf,
        dynstr_len: dynstr.len(),
        soname_dynstr_off: off_soname,
        sym_st_name: off_sym,
        e_shoff: shoff,
    }
}

#[test]
fn unpadded_differing_length_runpath_shifts_dynstr_sym_and_shoff_yet_produces_identical_digest() {
    let short_runpath = b"/mantle/store/short/lib";
    let long_runpath = b"/mantle/store/much-longer-store-hash-prefix-0123456789/lib";

    let short = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        runpath: short_runpath,
        rpath: b"/mantle/store/r1/lib",
        build_id: &[0x1a; 20],
        ..SyntheticDylibConfig::default()
    });
    let long = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        runpath: long_runpath,
        rpath: b"/mantle/store/much-longer-rpath-prefix-999999/lib",
        build_id: &[0x2b; 20],
        ..SyntheticDylibConfig::default()
    });

    // Prove the test is genuinely unpadded and shifts every downstream offset.
    assert_ne!(short.dynstr_len, long.dynstr_len);
    assert_ne!(short.soname_dynstr_off, long.soname_dynstr_off);
    assert_ne!(short.sym_st_name, long.sym_st_name);
    assert_ne!(short.e_shoff, long.e_shoff);
    assert_ne!(short.bytes.len(), long.bytes.len());

    let id_short = compute_elf_dylib_id(&short.bytes);
    let id_long = compute_elf_dylib_id(&long.bytes);

    assert_eq!(id_short.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_long.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_short.digest_hex, id_long.digest_hex);
    assert_eq!(id_short.masked_runpath_bytes, short_runpath.len());
    assert_eq!(id_long.masked_runpath_bytes, long_runpath.len());
    assert_eq!(id_short.masked_build_id_bytes, 20);
    assert_eq!(id_long.masked_build_id_bytes, 20);

    // Verify production wiring: `declared_input_digest_blake3` hashes `.so` files
    // via `compute_procmacro_file_id` so rebuilt proc-macros hit cache.
    let dir = tempfile::tempdir().expect("tempdir");
    let path_a = dir.path().join("libserde_derive-a.so");
    let path_b = dir.path().join("libserde_derive-b.so");
    fs::write(&path_a, &short.bytes).expect("write a");
    fs::write(&path_b, &long.bytes).expect("write b");

    let file_id_a = compute_procmacro_file_id(&path_a, &ElfDylibIdPolicy::default(), 1024 * 1024).expect("file id a");
    let file_id_b = compute_procmacro_file_id(&path_b, &ElfDylibIdPolicy::default(), 1024 * 1024).expect("file id b");
    assert_eq!(file_id_a.digest_hex, id_short.digest_hex);
    assert_eq!(file_id_a.digest_hex, file_id_b.digest_hex);

    let wrapper_digest_a =
        declared_input_digest_blake3(&path_a, DeclaredInputKind::File, 1024 * 1024).expect("wrapper digest a");
    let wrapper_digest_b =
        declared_input_digest_blake3(&path_b, DeclaredInputKind::File, 1024 * 1024).expect("wrapper digest b");
    assert_eq!(wrapper_digest_a, id_short.digest_hex);
    assert_eq!(wrapper_digest_a, wrapper_digest_b);

    let bound_err = compute_procmacro_file_id(&path_a, &ElfDylibIdPolicy::default(), 16).unwrap_err();
    assert!(matches!(bound_err, ProcMacroStreamError::FileTooLarge { .. }));
}

#[test]
fn dynstr_suffix_tail_merging_preserves_needed_sensitivity_and_runpath_invariance() {
    let base = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libfoo.so",
        runpath: b"/mantle/store/x/libfoo.so",
        tail_merge_needed_with_runpath: true,
        ..SyntheticDylibConfig::default()
    });
    let different_runpath_prefix = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libfoo.so",
        runpath: b"/mantle/store/different-longer-prefix-0123456789/libfoo.so",
        tail_merge_needed_with_runpath: true,
        ..SyntheticDylibConfig::default()
    });
    let mutated_needed = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libbar.so",
        runpath: b"/mantle/store/x/libbar.so",
        tail_merge_needed_with_runpath: true,
        ..SyntheticDylibConfig::default()
    });

    assert_ne!(base.dynstr_len, different_runpath_prefix.dynstr_len);

    let id_base = compute_elf_dylib_id(&base.bytes);
    let id_prefix = compute_elf_dylib_id(&different_runpath_prefix.bytes);
    let id_needed = compute_elf_dylib_id(&mutated_needed.bytes);

    assert_eq!(id_base.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_prefix.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_needed.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(
        id_base.digest_hex, id_prefix.digest_hex,
        "mutating only the DT_RUNPATH prefix must preserve digest even when DT_NEEDED is suffix tail-merged"
    );
    assert_ne!(
        id_base.digest_hex, id_needed.digest_hex,
        "mutating tail-merged DT_NEEDED must still change digest_hex"
    );
}

#[test]
fn semantic_mutations_and_extended_elf_features_behave_accurately() {
    let base = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig::default());
    let mutated_text = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\x90",
        ..SyntheticDylibConfig::default()
    });
    let mutated_rodata = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        rodata: b"serde_derive_macro_v2\0",
        ..SyntheticDylibConfig::default()
    });
    let mutated_needed = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libm.so.6",
        ..SyntheticDylibConfig::default()
    });
    let mutated_soname = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        soname: b"libserde_derive-9999ffff.so",
        ..SyntheticDylibConfig::default()
    });
    let mutated_symbol = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        exported_symbol: b"__rustc_proc_macro_decls_other",
        ..SyntheticDylibConfig::default()
    });
    let extended_and_8byte_notes = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        runpath: b"/mantle/store/ext-long-runpath/lib",
        build_id: &[0xfe; 20],
        extended_shnum: true,
        note_align: 8,
        extra_note: Some(&[1, 2, 3, 4, 5, 6, 7, 8]),
        ..SyntheticDylibConfig::default()
    });
    let matching_8byte_notes = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        runpath: b"/mantle/store/s/lib",
        build_id: &[0x01; 20],
        extended_shnum: false,
        note_align: 8,
        extra_note: Some(&[1, 2, 3, 4, 5, 6, 7, 8]),
        ..SyntheticDylibConfig::default()
    });

    let id_base = compute_elf_dylib_id(&base.bytes);
    assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&mutated_text.bytes).digest_hex);
    assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&mutated_rodata.bytes).digest_hex);
    assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&mutated_needed.bytes).digest_hex);
    assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&mutated_soname.bytes).digest_hex);
    assert_ne!(id_base.digest_hex, compute_elf_dylib_id(&mutated_symbol.bytes).digest_hex);

    let id_ext = compute_elf_dylib_id(&extended_and_8byte_notes.bytes);
    let id_match = compute_elf_dylib_id(&matching_8byte_notes.bytes);
    assert_eq!(id_ext.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_ext.digest_hex, id_match.digest_hex);
    assert_ne!(id_ext.digest_hex, id_base.digest_hex);

    // Policy toggle: keeping build-ID makes differing build-IDs produce different digests.
    let diff_build_id = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        build_id: &[0x77; 20],
        ..SyntheticDylibConfig::default()
    });
    let keep_build_id = ElfDylibIdPolicy {
        strip_gnu_build_id: false,
        ..ElfDylibIdPolicy::default()
    };
    let id_keep_a = compute_elf_dylib_id_with_policy(&base.bytes, &keep_build_id);
    let id_keep_b = compute_elf_dylib_id_with_policy(&diff_build_id.bytes, &keep_build_id);
    assert_eq!(id_keep_a.masked_build_id_bytes, 0);
    assert_ne!(id_keep_a.digest_hex, id_keep_b.digest_hex);
}

#[test]
fn elf_dylib_id_falls_back_cleanly_on_truncated_corrupt_and_non_elf_bytes() {
    let valid = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig::default()).bytes;

    let mut bad_shnum = valid.clone();
    bad_shnum[60..62].copy_from_slice(&500u16.to_le_bytes());

    let mut bad_e_ehsize = valid.clone();
    bad_e_ehsize[52..54].copy_from_slice(&32u16.to_le_bytes());

    let mut big_endian = valid.clone();
    big_endian[5] = 2; // ELFDATA2MSB

    let corrupt_inputs: &[&[u8]] = &[
        b"",
        b"\x7fEL",
        b"\x7fELF\x02\x01\x01",
        b"plain text file instead of shared object",
        &valid[..64],
        &valid[..valid.len() / 2],
        &valid[..valid.len() - 1],
        &bad_shnum,
        &bad_e_ehsize,
        &big_endian,
    ];

    for input in corrupt_inputs {
        let expected_raw = blake3::hash(input).to_hex().to_string();
        let identity = compute_elf_dylib_id(input);
        assert_eq!(identity.kind, ElfDylibIdentityKind::RawFallback(expected_raw.clone()));
        assert_eq!(identity.digest_hex, expected_raw);
        assert_eq!(identity.masked_runpath_bytes, 0);
        assert_eq!(identity.masked_rpath_bytes, 0);
        assert_eq!(identity.masked_build_id_bytes, 0);
    }
}

struct ObservedStderrState {
    bytes: Vec<u8>,
    flush_count: usize,
    artifact_seen_at: Option<Instant>,
    needle: Vec<u8>,
}

struct LiveArtifactObserverSink {
    state: Arc<Mutex<ObservedStderrState>>,
}

impl Write for LiveArtifactObserverSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.state.lock().expect("lock observer");
        guard.bytes.extend_from_slice(buf);
        if guard.artifact_seen_at.is_none()
            && guard.bytes.windows(guard.needle.len()).any(|window| window == guard.needle.as_slice())
        {
            guard.artifact_seen_at = Some(Instant::now());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self.state.lock().expect("lock observer");
        guard.flush_count += 1;
        Ok(())
    }
}

#[test]
fn live_stderr_streaming_delivers_cargo_artifact_json_before_child_exits() {
    let artifact_json =
        r#"{"$message_type":"artifact","emit":"metadata","artifact":"target/debug/deps/libdemo.rmeta"}"#;
    let final_line = r#"{"$message_type":"artifact","emit":"link","artifact":"target/debug/deps/libdemo.rlib"}"#;
    let expected_stderr = format!("{artifact_json}\n{final_line}\n");

    let observer_state = Arc::new(Mutex::new(ObservedStderrState {
        bytes: Vec::new(),
        flush_count: 0,
        artifact_seen_at: None,
        needle: format!("{artifact_json}\n").into_bytes(),
    }));

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = LiveArtifactObserverSink {
        state: Arc::clone(&observer_state),
    };

    let script = format!("printf '%s\\n' '{artifact_json}' >&2; sleep 0.25; printf '%s\\n' '{final_line}' >&2");
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);

    let output = run_command_streaming_tee(&mut cmd, &mut stdout_sink, &mut stderr_sink, 64 * 1024)
        .expect("streaming execution");
    let finished_at = Instant::now();

    assert!(output.status.success());
    assert!(!output.did_timeout);
    assert_eq!(output.stderr_captured, expected_stderr.as_bytes());
    assert_eq!(output.stderr_total_bytes, expected_stderr.len() as u64);
    assert!(!output.stderr_truncated);
    assert!(stdout_sink.is_empty());

    let guard = observer_state.lock().expect("lock observer");
    assert_eq!(guard.bytes, expected_stderr.as_bytes());
    assert!(guard.flush_count >= 1, "live stderr sink must be flushed per chunk");

    let artifact_seen_at = guard.artifact_seen_at.expect("live stderr sink must observe artifact JSON line");
    let lead_time_before_exit = finished_at.saturating_duration_since(artifact_seen_at);
    assert!(
        lead_time_before_exit >= Duration::from_millis(120),
        "expected Cargo artifact JSON to arrive well before child exit (250ms sleep), observed lead time {lead_time_before_exit:?}",
    );
    let first_chunk_ms =
        output.first_stderr_chunk_elapsed_ms.expect("first_stderr_chunk_elapsed_ms should be recorded");
    assert!(
        first_chunk_ms < 220,
        "expected first stderr chunk before 250ms sleep finished, got {first_chunk_ms}ms",
    );
}

#[test]
fn line_boundary_safe_json_stderr_truncation_never_emits_half_written_json_line() {
    // Each JSON line is ~96 bytes; cap capture at 350 bytes so only 3 complete
    // JSON lines fit (288 bytes), leaving ~62 bytes that must NOT hold a half-written 4th line.
    let max_capture_bytes = 350usize;
    let script = concat!(
        "i=0; ",
        "while [ $i -lt 40 ]; do ",
        "printf '{\"$message_type\":\"diagnostic\",\"level\":\"warning\",\"index\":%d,\"message\":\"mantle-json-line\"}\\n' \"$i\" >&2; ",
        "i=$((i + 1)); ",
        "done"
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = Vec::new();
    let output = run_command_streaming_tee(&mut cmd, &mut stdout_sink, &mut stderr_sink, max_capture_bytes)
        .expect("line-safe streaming truncation run");

    assert!(output.status.success());
    assert!(!output.did_timeout);
    assert!(output.stderr_truncated);
    assert_eq!(stderr_sink.len() as u64, output.stderr_total_bytes);
    assert!(output.stderr_total_bytes > max_capture_bytes as u64);
    assert!(output.stderr_captured.len() <= max_capture_bytes);
    assert!(
        output.stderr_captured.ends_with(b"\n"),
        "truncated line-safe stderr_captured must end on a newline boundary"
    );

    let captured_text = std::str::from_utf8(&output.stderr_captured).expect("valid utf-8");
    let captured_lines: Vec<&str> = captured_text.lines().collect();
    assert!(captured_lines.len() >= 2, "expected multiple complete JSON lines captured");
    for (idx, line) in captured_lines.iter().enumerate() {
        let parsed: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("line {idx} in stderr_captured was truncated mid-JSON: {line:?}: {err}"));
        assert_eq!(parsed["index"].as_u64(), Some(idx as u64));
    }

    // All 40 JSON lines must still reach the live `stderr_sink` completely intact.
    let live_text = std::str::from_utf8(&stderr_sink).expect("valid utf-8 live sink");
    assert_eq!(live_text.lines().count(), 40);
}

#[test]
fn bounded_raw_capture_truncates_cleanly_while_streaming_all_bytes_to_live_sink() {
    let max_capture_bytes = 1_024usize;
    let expected_total_bytes = 32_768u64;

    let script = concat!(
        "s='0123456789abcdef0123456789abcdef';",
        "s=\"$s$s$s$s\";",
        "s=\"$s$s$s$s\";",
        "i=0;",
        "while [ $i -lt 64 ]; do printf '%s' \"$s\" >&2; i=$((i + 1)); done"
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = Vec::new();
    let output = run_command_streaming_tee_with_config(&mut cmd, &mut stdout_sink, &mut stderr_sink, StreamTeeConfig {
        max_stdout_capture_bytes: max_capture_bytes,
        max_stderr_capture_bytes: max_capture_bytes,
        preserve_complete_lines: false,
        ..StreamTeeConfig::default()
    })
    .expect("raw streaming truncation run");

    assert!(output.status.success());
    assert!(!output.did_timeout);
    assert_eq!(stderr_sink.len() as u64, expected_total_bytes);
    assert_eq!(output.stderr_total_bytes, expected_total_bytes);
    assert_eq!(output.stderr_captured.len(), max_capture_bytes);
    assert_eq!(output.stderr_captured.as_slice(), &stderr_sink[..max_capture_bytes]);
    assert!(output.stderr_truncated);
    assert!(!output.stdout_truncated);
    assert_eq!(output.stdout_total_bytes, 0);
    assert!(output.first_stderr_chunk_elapsed_ms.is_some());
}

#[test]
fn timeout_kills_hung_child_cleanly_and_bounded_drain_does_not_hang_on_leaked_grandchild() {
    let mut cmd = Command::new("sh");
    // Emit a live diagnostic line, leak a long-lived grandchild holding stderr,
    // and hang in the parent far past the timeout.
    cmd.arg("-c").arg("printf '{\"stage\":\"started\"}\\n' >&2; (sleep 10) & sleep 10");

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = Vec::new();
    let started = Instant::now();
    let output = run_command_streaming_tee_with_config(&mut cmd, &mut stdout_sink, &mut stderr_sink, StreamTeeConfig {
        max_stdout_capture_bytes: 4096,
        max_stderr_capture_bytes: 4096,
        timeout: Some(Duration::from_millis(120)),
        preserve_complete_lines: true,
        post_exit_drain_timeout: Duration::from_millis(100),
        poll_interval: Duration::from_millis(10),
    })
    .expect("hung child with timeout must terminate cleanly");
    let elapsed = started.elapsed();

    assert!(output.did_timeout, "hung child must report did_timeout == true");
    assert!(!output.status.success(), "killed child must not report success");
    assert_eq!(stderr_sink, b"{\"stage\":\"started\"}\n");
    assert_eq!(output.stderr_captured, b"{\"stage\":\"started\"}\n");
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout + bounded post-kill drain must return promptly despite leaked grandchild (took {elapsed:?})"
    );
}
