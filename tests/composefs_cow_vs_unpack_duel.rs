//! Proof #4 — Instant O(1) Closure Materialization Duel:
//! Nix-style Full Copy/Unpack Baseline vs Mantle L1 CoW `graduate_closure` vs
//! Mantle L4 `O(1)` Composefs `fs-verity` Mount Plan.
//!
//! Generates a realistic 1,000-file (~64 MiB) 20-package store closure containing
//! synthetic ELF64 executables, dynamic libraries, `#!` wrapper scripts, config files,
//! intra-package symlinks, shared immutable assets, and unique read-only assets, then
//! measures all three real materialization paths head-to-head on that identical closure.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use mantle::closure_graduate::DEFAULT_MAX_CLOSURE_ENTRIES;
use mantle::closure_graduate::GraduateClosureRequest;
use mantle::closure_graduate::MAX_BPF_LSM_ALLOWLIST_DIGESTS;
use mantle::closure_graduate::default_worker_jobs;
use mantle::closure_graduate::graduate_closure;
use mantle::composefs_store::COMPOSEFS_MANIFEST_SCHEMA;
use mantle::composefs_store::COMPOSEFS_MOUNT_PLAN_SCHEMA;
use mantle::composefs_store::COMPOSEFS_SUPERBLOCK_SCHEMA;
use mantle::composefs_store::EROFS_SUPER_MAGIC_V1;
use mantle::composefs_store::EROFS_SUPER_OFFSET_BYTES;
use mantle::composefs_store::FSVERITY_BLOCK_SIZE_BYTES;
use mantle::composefs_store::FsverityHashAlgorithm;
use mantle::composefs_store::build_composefs_closure_image;
use mantle::composefs_store::build_o1_mount_plan;
use mantle::composefs_store::compute_fsverity_merkle_tree;
use mantle::composefs_store::verify_composefs_manifest;
use mantle::composefs_store::verify_composefs_superblock_image;
use mantle::composefs_store::verify_entry_page_against_image;
use serde::Serialize;
use tempfile::TempDir;

const PACKAGE_COUNT: usize = 20;
const FILES_PER_PACKAGE: usize = 50;
const EXPECTED_FILE_COUNT: u64 = (PACKAGE_COUNT * FILES_PER_PACKAGE) as u64;
const SHARED_ASSETS_PER_PKG: usize = 10;
const UNIQUE_ASSETS_PER_PKG: usize = 20;
const CONFIG_FILES_PER_PKG: usize = 10;
const SHARED_ASSET_BYTES: usize = 102_400;
const UNIQUE_ASSET_BYTES: usize = 116_736;
const CONFIG_FILE_BYTES: usize = 2_048;
const COPY_BUF_BYTES: usize = 65_536;
const MAX_O1_MOUNT_PLAN_MS: f64 = 1.0;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_R: u32 = 4;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_RUNPATH: u64 = 29;
const ELF64_EHDR_BYTES: usize = 64;
const ELF64_PHDR_BYTES: usize = 56;
const ELF64_SHDR_BYTES: usize = 64;
const ELF64_DYN_BYTES: usize = 16;

struct UnlockOnDrop(PathBuf);

impl Drop for UnlockOnDrop {
    fn drop(&mut self) {
        unlock_writable_recursive(&self.0);
    }
}

#[derive(Debug, Eq, PartialEq)]
struct FileInodeStamp {
    ino: u64,
    mode: u32,
    size: u64,
    blake3: [u8; 32],
}

#[derive(Debug, Serialize)]
struct Duel4Output {
    closure_packages: usize,
    closure_files: u64,
    closure_symlinks: u64,
    closure_bytes: u64,
    closure_mib: f64,
    nix_unpack_wall_ms: f64,
    nix_unpack_copied_bytes: u64,
    nix_unpack_files_written: u64,
    nix_unpack_dirs_created: u64,
    nix_unpack_symlinks_created: u64,
    cow_graduate_wall_ms: f64,
    cow_total_entries: usize,
    cow_graduated_count: usize,
    cow_reflinked_files: u64,
    cow_hardlinked_files: u64,
    cow_copied_files: u64,
    cow_bytes_saved: u64,
    cow_bytes_saved_pct: f64,
    cow_speedup_vs_unpack: f64,
    cow_source_inodes_untouched: bool,
    cow_elf_files_verified: usize,
    cow_runpath_dirs_verified: usize,
    cow_interp_paths_verified: usize,
    composefs_image_build_ms: f64,
    composefs_mount_plan_ms: f64,
    composefs_speedup_vs_unpack: f64,
    composefs_indexed_file_count: u64,
    composefs_unique_cas_blob_count: u64,
    composefs_deduplicated_file_count: u64,
    composefs_extracted_file_count: u64,
    composefs_copied_bytes: u64,
    composefs_superblock_image_bytes: u64,
    composefs_fsverity_root_digest: String,
    composefs_tamper_1bit_page_rejected: bool,
    composefs_tamper_1bit_cas_blob_rejected: bool,
    composefs_tamper_1bit_superblock_rejected: bool,
    passed: bool,
}

fn align_up(val: u64, align: u64) -> u64 {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn write_phdr(buf: &mut [u8], off: usize, p_type: u32, p_flags: u32, p_offset: u64, p_size: u64, p_align: u64) {
    write_u32_le(buf, off, p_type);
    write_u32_le(buf, off + 4, p_flags);
    write_u64_le(buf, off + 8, p_offset);
    write_u64_le(buf, off + 16, p_offset);
    write_u64_le(buf, off + 24, p_offset);
    write_u64_le(buf, off + 32, p_size);
    write_u64_le(buf, off + 40, p_size);
    write_u64_le(buf, off + 48, p_align);
}

fn build_synthetic_elf64(interp: Option<&str>, runpath: Option<&str>, needed: &[&str], tag_bytes: &[u8]) -> Vec<u8> {
    let mut dynstr: Vec<u8> = vec![0];
    let mut needed_offs = Vec::new();
    for item in needed {
        let off = u64::try_from(dynstr.len()).expect("dynstr len fits u64");
        dynstr.extend_from_slice(item.as_bytes());
        dynstr.push(0);
        needed_offs.push(off);
    }
    let runpath_off = runpath.map(|rp| {
        let off = u64::try_from(dynstr.len()).expect("dynstr len fits u64");
        dynstr.extend_from_slice(rp.as_bytes());
        dynstr.push(0);
        off
    });
    if !tag_bytes.is_empty() {
        dynstr.extend_from_slice(tag_bytes);
        dynstr.push(0);
    }

    let ph_count: u16 = if interp.is_some() { 4 } else { 3 };
    let phoff: u64 = 64;
    let ph_size: u64 = u64::from(ph_count) * u64::try_from(ELF64_PHDR_BYTES).expect("phdr bytes fits u64");
    let mut cursor = align_up(phoff + ph_size, 16);

    let interp_span = interp.map(|s| {
        let start = cursor;
        let len = u64::try_from(s.len() + 1).expect("interp len fits u64");
        cursor = align_up(start + len, 16);
        (start, len, s)
    });

    let dynstr_off = cursor;
    let dynstr_len = u64::try_from(dynstr.len()).expect("dynstr len fits u64");
    cursor = align_up(dynstr_off + dynstr_len, 16);

    let mut dyn_entries = Vec::new();
    for off in needed_offs {
        dyn_entries.push((DT_NEEDED, off));
    }
    if let Some(off) = runpath_off {
        dyn_entries.push((DT_RUNPATH, off));
    }
    dyn_entries.push((DT_STRTAB, dynstr_off));
    dyn_entries.push((DT_STRSZ, dynstr_len));
    dyn_entries.push((DT_NULL, 0));

    let dyn_off = cursor;
    let dyn_len = u64::try_from(dyn_entries.len() * ELF64_DYN_BYTES).expect("dyn len fits u64");
    cursor = align_up(dyn_off + dyn_len, 16);

    let load_size = cursor;
    let shoff = align_up(load_size, 8);
    let shnum: u16 = 4;
    let shoff_usize = usize::try_from(shoff).expect("shoff fits usize");
    let total_size = shoff_usize + usize::from(shnum) * ELF64_SHDR_BYTES;
    let mut img = vec![0u8; total_size];

    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = 1;
    write_u16_le(&mut img, 16, ET_DYN);
    write_u16_le(&mut img, 18, EM_X86_64);
    write_u32_le(&mut img, 20, 1);
    write_u64_le(&mut img, 32, phoff);
    write_u64_le(&mut img, 40, shoff);
    write_u16_le(&mut img, 52, u16::try_from(ELF64_EHDR_BYTES).expect("ehdr bytes fits u16"));
    write_u16_le(&mut img, 54, u16::try_from(ELF64_PHDR_BYTES).expect("phdr bytes fits u16"));
    write_u16_le(&mut img, 56, ph_count);
    write_u16_le(&mut img, 58, u16::try_from(ELF64_SHDR_BYTES).expect("shdr bytes fits u16"));
    write_u16_le(&mut img, 60, shnum);

    let phoff_usize = usize::try_from(phoff).expect("phoff fits usize");
    let mut ph_idx = 0usize;
    write_phdr(&mut img, phoff_usize + ph_idx * ELF64_PHDR_BYTES, PT_PHDR, PF_R, phoff, ph_size, 8);
    ph_idx += 1;

    if let Some((ioff, ilen, istr)) = interp_span {
        let ioff_usize = usize::try_from(ioff).expect("ioff fits usize");
        img[ioff_usize..ioff_usize + istr.len()].copy_from_slice(istr.as_bytes());
        img[ioff_usize + istr.len()] = 0;
        write_phdr(&mut img, phoff_usize + ph_idx * ELF64_PHDR_BYTES, PT_INTERP, PF_R, ioff, ilen, 1);
        ph_idx += 1;
    }

    write_phdr(&mut img, phoff_usize + ph_idx * ELF64_PHDR_BYTES, PT_LOAD, PF_R, 0, load_size, 0x1000);
    ph_idx += 1;

    write_phdr(&mut img, phoff_usize + ph_idx * ELF64_PHDR_BYTES, PT_DYNAMIC, PF_R, dyn_off, dyn_len, 8);

    let dynstr_off_usize = usize::try_from(dynstr_off).expect("dynstr_off fits usize");
    let dynstr_len_usize = usize::try_from(dynstr_len).expect("dynstr_len fits usize");
    img[dynstr_off_usize..dynstr_off_usize + dynstr_len_usize].copy_from_slice(&dynstr);

    let dyn_off_usize = usize::try_from(dyn_off).expect("dyn_off fits usize");
    for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
        let base = dyn_off_usize + idx * ELF64_DYN_BYTES;
        write_u64_le(&mut img, base, *tag);
        write_u64_le(&mut img, base + 8, *val);
    }

    if let Some((ioff, ilen, _)) = interp_span {
        let s1 = shoff_usize + ELF64_SHDR_BYTES;
        write_u32_le(&mut img, s1 + 4, 1);
        write_u64_le(&mut img, s1 + 16, ioff);
        write_u64_le(&mut img, s1 + 24, ioff);
        write_u64_le(&mut img, s1 + 32, ilen);
    }
    let s2 = shoff_usize + 2 * ELF64_SHDR_BYTES;
    write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
    write_u64_le(&mut img, s2 + 16, dynstr_off);
    write_u64_le(&mut img, s2 + 24, dynstr_off);
    write_u64_le(&mut img, s2 + 32, dynstr_len);

    let s3 = shoff_usize + 3 * ELF64_SHDR_BYTES;
    write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
    write_u64_le(&mut img, s3 + 16, dyn_off);
    write_u64_le(&mut img, s3 + 24, dyn_off);
    write_u64_le(&mut img, s3 + 32, dyn_len);
    write_u32_le(&mut img, s3 + 40, 2);
    write_u64_le(&mut img, s3 + 56, u64::try_from(ELF64_DYN_BYTES).expect("dyn bytes fits u64"));

    img
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn file_ino(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn file_ino(_meta: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set_permissions");
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) {
    std::os::unix::fs::symlink(target, link_path).expect("create symlink");
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, _link_path: &Path) {}

fn lock_readonly_recursive(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read_dir").flatten() {
        let p = entry.path();
        let meta = fs::symlink_metadata(&p).expect("lstat");
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            lock_readonly_recursive(&p);
        } else if (file_mode(&meta) & 0o111) != 0 {
            set_mode(&p, 0o555);
        } else {
            set_mode(&p, 0o444);
        }
    }
    set_mode(dir, 0o555);
}

fn unlock_writable_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.file_type().is_dir() {
        set_mode(path, 0o755);
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                unlock_writable_recursive(&entry.path());
            }
        }
    } else {
        set_mode(path, 0o644);
    }
}

fn fill_deterministic_bytes(buf: &mut [u8], seed: u64) {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(0x517C_C1B7_2722_0A95);
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn package_entry_name(pkg_idx: usize) -> String {
    if pkg_idx == 0 {
        format!("{pkg_idx:032x}-glibc-2.40")
    } else if pkg_idx + 1 == PACKAGE_COUNT {
        format!("{pkg_idx:032x}-app-root-{pkg_idx:02}")
    } else {
        format!("{pkg_idx:032x}-runtime-pkg-{pkg_idx:02}")
    }
}

struct GeneratedClosureStats {
    root_package_path: PathBuf,
    total_files: u64,
    total_symlinks: u64,
    total_bytes: u64,
    sample_large_rel_path: String,
    sample_large_bytes: Vec<u8>,
}

/// Generates a realistic 20-package, 1,000-file (~64 MiB) multi-package store closure
/// locked to canonical read-only store permissions (`0444`/`0555`).
fn generate_realistic_1000_file_closure(store_root: &Path) -> GeneratedClosureStats {
    fs::create_dir_all(store_root).expect("create source store root");

    let shared_payloads: Vec<Vec<u8>> = (0..SHARED_ASSETS_PER_PKG)
        .map(|slot| {
            let mut buf = vec![0u8; SHARED_ASSET_BYTES];
            fill_deterministic_bytes(&mut buf, 0xA500_0000 + u64::try_from(slot).expect("slot fits u64"));
            buf
        })
        .collect();

    let glibc_name = package_entry_name(0);
    let mut total_files: u64 = 0;
    let mut total_symlinks: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut sample_large_rel_path = String::new();
    let mut sample_large_bytes = Vec::new();
    let mut unique_buf = vec![0u8; UNIQUE_ASSET_BYTES];

    for pkg_idx in 0..PACKAGE_COUNT {
        let pkg_name = package_entry_name(pkg_idx);
        let pkg_dir = store_root.join(&pkg_name);
        let bin_dir = pkg_dir.join("bin");
        let lib_dir = pkg_dir.join("lib");
        let etc_dir = pkg_dir.join("etc");
        let assets_dir = pkg_dir.join("share/assets");

        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&lib_dir).expect("mkdir lib");
        fs::create_dir_all(&etc_dir).expect("mkdir etc");
        fs::create_dir_all(&assets_dir).expect("mkdir share/assets");

        if pkg_idx == 0 {
            let ld_bytes = build_synthetic_elf64(None, None, &[], b"glibc-ld-linux-x86-64");
            let ld_path = lib_dir.join("ld-linux-x86-64.so.2");
            fs::write(&ld_path, &ld_bytes).expect("write ld-linux");
            set_mode(&ld_path, 0o755);
            total_files += 1;
            total_bytes += u64::try_from(ld_bytes.len()).expect("len fits u64");

            let libc_bytes = build_synthetic_elf64(None, None, &[], b"glibc-libc-so-6");
            fs::write(lib_dir.join("libc.so.6"), &libc_bytes).expect("write libc");
            total_files += 1;
            total_bytes += u64::try_from(libc_bytes.len()).expect("len fits u64");

            for lib_idx in 0..8usize {
                let tag = format!("glibc-core-lib-{lib_idx:02}");
                let lib_bytes = build_synthetic_elf64(None, None, &[], tag.as_bytes());
                fs::write(lib_dir.join(format!("libcore-{lib_idx:02}.so")), &lib_bytes).expect("write core lib");
                total_files += 1;
                total_bytes += u64::try_from(lib_bytes.len()).expect("len fits u64");
            }

            create_symlink(Path::new("ld-linux-x86-64.so.2"), &lib_dir.join("ld-current.so"));
            total_symlinks += 1;
        } else {
            let prev_pkg = package_entry_name(pkg_idx - 1);
            let interp = format!("/nix/store/{glibc_name}/lib/ld-linux-x86-64.so.2");
            let runpath = format!("/nix/store/{glibc_name}/lib:/nix/store/{prev_pkg}/lib");
            let svc_tag = format!("service-bin-{pkg_idx:02}");
            let svc_bytes = build_synthetic_elf64(Some(&interp), Some(&runpath), &["libc.so.6"], svc_tag.as_bytes());
            let svc_path = bin_dir.join(format!("service-{pkg_idx:02}"));
            fs::write(&svc_path, &svc_bytes).expect("write service elf");
            set_mode(&svc_path, 0o755);
            total_files += 1;
            total_bytes += u64::try_from(svc_bytes.len()).expect("len fits u64");

            let script_body = format!(
                "#!/bin/sh\n# wrapper for {pkg_name}\nexec /nix/store/{pkg_name}/bin/service-{pkg_idx:02} \"$@\"\n"
            );
            let script_path = bin_dir.join(format!("launch-{pkg_idx:02}"));
            fs::write(&script_path, script_body.as_bytes()).expect("write wrapper script");
            set_mode(&script_path, 0o755);
            total_files += 1;
            total_bytes += u64::try_from(script_body.len()).expect("len fits u64");

            let reloc_lib_tag = format!("pkg-{pkg_idx:02}-reloc-lib");
            let reloc_lib_bytes = build_synthetic_elf64(
                None,
                Some(&format!("/nix/store/{glibc_name}/lib")),
                &["libc.so.6"],
                reloc_lib_tag.as_bytes(),
            );
            fs::write(lib_dir.join(format!("libpkg-{pkg_idx:02}-00.so")), &reloc_lib_bytes)
                .expect("write relocatable shared lib");
            total_files += 1;
            total_bytes += u64::try_from(reloc_lib_bytes.len()).expect("len fits u64");

            for lib_idx in 1..8usize {
                let tag = format!("pkg-{pkg_idx:02}-static-so-{lib_idx:02}");
                let so_bytes = build_synthetic_elf64(None, None, &[], tag.as_bytes());
                fs::write(lib_dir.join(format!("libpkg-{pkg_idx:02}-{lib_idx:02}.so")), &so_bytes)
                    .expect("write shared lib");
                total_files += 1;
                total_bytes += u64::try_from(so_bytes.len()).expect("len fits u64");
            }

            create_symlink(Path::new(&format!("service-{pkg_idx:02}")), &bin_dir.join("current"));
            total_symlinks += 1;
        }

        for cfg_idx in 0..CONFIG_FILES_PER_PKG {
            let header = format!(
                "# Mantle synthetic closure config\npackage = \"{pkg_name}\"\nindex = {cfg_idx}\nmode = \"immutable\"\n"
            );
            let mut cfg_bytes = Vec::with_capacity(CONFIG_FILE_BYTES);
            cfg_bytes.extend_from_slice(header.as_bytes());
            while cfg_bytes.len() < CONFIG_FILE_BYTES {
                let remaining = CONFIG_FILE_BYTES - cfg_bytes.len();
                let line = format!("entry_{pkg_idx:02}_{cfg_idx:02} = \"value-{remaining:04}\"\n");
                let take = remaining.min(line.len());
                cfg_bytes.extend_from_slice(&line.as_bytes()[..take]);
            }
            fs::write(etc_dir.join(format!("config-{cfg_idx:02}.conf")), &cfg_bytes).expect("write config");
            total_files += 1;
            total_bytes += u64::try_from(cfg_bytes.len()).expect("len fits u64");
        }

        for (slot, shared_payload) in shared_payloads.iter().enumerate() {
            fs::write(assets_dir.join(format!("shared-{slot:02}.bin")), shared_payload).expect("write shared asset");
            total_files += 1;
            total_bytes += u64::try_from(shared_payload.len()).expect("len fits u64");
        }

        for asset_idx in 0..UNIQUE_ASSETS_PER_PKG {
            let seed = u64::try_from(pkg_idx * 1_000 + asset_idx + 1).expect("seed fits u64");
            fill_deterministic_bytes(&mut unique_buf, seed);
            let rel_file = format!("unique-{asset_idx:02}.bin");
            fs::write(assets_dir.join(&rel_file), &unique_buf).expect("write unique asset");
            if pkg_idx == PACKAGE_COUNT - 1 && asset_idx == 0 {
                sample_large_rel_path = format!("{pkg_name}/share/assets/{rel_file}");
                sample_large_bytes = unique_buf.clone();
            }
            total_files += 1;
            total_bytes += u64::try_from(unique_buf.len()).expect("len fits u64");
        }
    }

    for pkg_idx in 0..PACKAGE_COUNT {
        let pkg_dir = store_root.join(package_entry_name(pkg_idx));
        lock_readonly_recursive(&pkg_dir);
    }

    GeneratedClosureStats {
        root_package_path: store_root.join(package_entry_name(PACKAGE_COUNT - 1)),
        total_files,
        total_symlinks,
        total_bytes,
        sample_large_rel_path,
        sample_large_bytes,
    }
}

fn snapshot_regular_file_inodes(root: &Path) -> BTreeMap<PathBuf, FileInodeStamp> {
    let mut out = BTreeMap::new();
    snapshot_inodes_recursive(root, root, &mut out);
    out
}

fn snapshot_inodes_recursive(root: &Path, current: &Path, out: &mut BTreeMap<PathBuf, FileInodeStamp>) {
    let mut children: Vec<PathBuf> =
        fs::read_dir(current).expect("read_dir").map(|entry| entry.expect("dir entry").path()).collect();
    children.sort();
    for child in children {
        let meta = fs::symlink_metadata(&child).expect("lstat");
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            snapshot_inodes_recursive(root, &child, out);
        } else if ft.is_file() {
            let rel = child.strip_prefix(root).expect("strip_prefix").to_path_buf();
            let bytes = fs::read(&child).expect("read source file for snapshot");
            let digest = *blake3::hash(&bytes).as_bytes();
            out.insert(rel, FileInodeStamp {
                ino: file_ino(&meta),
                mode: file_mode(&meta),
                size: meta.len(),
                blake3: digest,
            });
        }
    }
}

struct UnpackStats {
    files_written: u64,
    copied_bytes: u64,
    dirs_created: u64,
    symlinks_created: u64,
}

/// Path A — Nix-style Full Copy/Unpack Baseline:
/// Recursive tree creation + full byte-by-byte write + canonical `0444`/`0555` chmod.
/// Deliberately uses explicit buffered `read`/`write_all` so kernel copy-offload cannot
/// silently turn a full unpack baseline into a CoW clone.
fn nix_style_full_unpack(src_root: &Path, dst_root: &Path) -> UnpackStats {
    fs::create_dir_all(dst_root).expect("mkdir unpack root");
    let mut stats = UnpackStats {
        files_written: 0,
        copied_bytes: 0,
        dirs_created: 1,
        symlinks_created: 0,
    };
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let mut dirs_to_lock = Vec::new();
    unpack_recursive(src_root, dst_root, &mut buf, &mut stats, &mut dirs_to_lock);
    for dir in dirs_to_lock.into_iter().rev() {
        set_mode(&dir, 0o555);
    }
    stats
}

fn unpack_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    buf: &mut [u8],
    stats: &mut UnpackStats,
    dirs_to_lock: &mut Vec<PathBuf>,
) {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(src_dir)
        .expect("read_dir src")
        .map(|entry| entry.expect("dir entry").file_name())
        .collect();
    names.sort();

    for name in names {
        let src_child = src_dir.join(&name);
        let dst_child = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child).expect("lstat src");
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&src_child).expect("read_link");
            create_symlink(&target, &dst_child);
            stats.symlinks_created += 1;
        } else if ft.is_dir() {
            fs::create_dir(&dst_child).expect("create_dir dst");
            set_mode(&dst_child, 0o755);
            stats.dirs_created += 1;
            dirs_to_lock.push(dst_child.clone());
            unpack_recursive(&src_child, &dst_child, buf, stats, dirs_to_lock);
        } else if ft.is_file() {
            let mut src_file = fs::File::open(&src_child).expect("open src file");
            let mut dst_file = fs::File::create(&dst_child).expect("create dst file");
            loop {
                let n = src_file.read(buf).expect("read src chunk");
                if n == 0 {
                    break;
                }
                dst_file.write_all(&buf[..n]).expect("write dst chunk");
                stats.copied_bytes += u64::try_from(n).expect("chunk len fits u64");
            }
            drop(dst_file);
            let final_mode = if (file_mode(&meta) & 0o111) != 0 { 0o555 } else { 0o444 };
            set_mode(&dst_child, final_mode);
            stats.files_written += 1;
        }
    }
}

#[test]
fn proof_4_composefs_o1_and_cow_vs_nix_full_unpack_duel() {
    let tmp = TempDir::new().expect("create duel tempdir");
    let _unlock_guard = UnlockOnDrop(tmp.path().to_path_buf());

    let source_store = tmp.path().join("source-closure-store");
    let nix_unpack_dest = tmp.path().join("nix-unpack-dest");
    let mantle_cow_dest = tmp.path().join("mantle-store-cow");
    let composefs_cas_dir = tmp.path().join("composefs-cas");
    let composefs_manifest_path = tmp.path().join("composefs-out/composefs-manifest.json");

    // 1. Build the identical 1,000-file (~64 MiB) 20-package store closure.
    let closure = generate_realistic_1000_file_closure(&source_store);
    assert_eq!(closure.total_files, EXPECTED_FILE_COUNT);
    assert_eq!(closure.total_symlinks, u64::try_from(PACKAGE_COUNT).expect("pkg count fits u64"));
    assert!(
        closure.total_bytes >= 64 * 1024 * 1024,
        "expected >= 64 MiB closure, got {} bytes",
        closure.total_bytes
    );

    // -----------------------------------------------------------------------
    // Path A: Nix-style Full Copy/Unpack Baseline
    // -----------------------------------------------------------------------
    let unpack_start = Instant::now();
    let unpack_stats = nix_style_full_unpack(&source_store, &nix_unpack_dest);
    let nix_unpack_wall_ms = unpack_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(unpack_stats.files_written, EXPECTED_FILE_COUNT);
    assert_eq!(unpack_stats.copied_bytes, closure.total_bytes);
    assert_eq!(unpack_stats.symlinks_created, closure.total_symlinks);

    // -----------------------------------------------------------------------
    // Path B: Mantle L1 CoW `graduate_closure` (FICLONE reflink / RO hardlink)
    // -----------------------------------------------------------------------
    let source_inodes_before = snapshot_regular_file_inodes(&source_store);
    assert_eq!(u64::try_from(source_inodes_before.len()).expect("len fits u64"), EXPECTED_FILE_COUNT);

    let root_paths = vec![closure.root_package_path.clone()];
    let grad_req = GraduateClosureRequest {
        root_paths: &root_paths,
        dest_store: &mantle_cow_dest,
        extra_source_stores: &[],
        provenance: None,
        allowlist_out: None,
        max_entries: DEFAULT_MAX_CLOSURE_ENTRIES,
        max_jobs: default_worker_jobs(),
        max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
    };

    let cow_start = Instant::now();
    let graduated = graduate_closure(&grad_req).expect("L1 CoW graduate_closure must succeed");
    let cow_graduate_wall_ms = cow_start.elapsed().as_secs_f64() * 1_000.0;

    let source_inodes_after = snapshot_regular_file_inodes(&source_store);
    let cow_source_inodes_untouched = source_inodes_before == source_inodes_after;
    assert!(cow_source_inodes_untouched, "source inodes must remain completely untouched by L1 CoW graduation");
    assert_eq!(graduated.total_entries(), PACKAGE_COUNT);
    assert_eq!(graduated.graduated_count(), PACKAGE_COUNT);
    assert_eq!(graduated.skipped_existing_count(), 0);
    assert!(
        graduated.reflinked_files() + graduated.hardlinked_files() > 900,
        "expected >900 zero-copy CoW files, got reflinked={} hardlinked={}",
        graduated.reflinked_files(),
        graduated.hardlinked_files()
    );
    assert!(
        graduated.cow_bytes_saved() > 60 * 1024 * 1024,
        "expected >60 MiB saved via CoW, got {} bytes",
        graduated.cow_bytes_saved()
    );
    assert_eq!(graduated.interp_paths_verified(), PACKAGE_COUNT - 1);

    // -----------------------------------------------------------------------
    // Path C: Mantle L4 O(1) Composefs fs-verity EROFS + Mount Plan
    // -----------------------------------------------------------------------
    let image_build_start = Instant::now();
    let verified_image =
        build_composefs_closure_image(&source_store, MANTLE_STORE_ROOT, &composefs_cas_dir, &composefs_manifest_path)
            .expect("L4 build_composefs_closure_image must succeed");
    let composefs_image_build_ms = image_build_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(verified_image.manifest().schema, COMPOSEFS_MANIFEST_SCHEMA);
    assert_eq!(verified_image.superblock_descriptor().schema, COMPOSEFS_SUPERBLOCK_SCHEMA);
    assert_eq!(verified_image.verified_file_count(), EXPECTED_FILE_COUNT);
    assert!(
        verified_image.deduplicated_file_count() >= 190,
        "expected >=190 deduplicated shared assets in CAS, got {}",
        verified_image.deduplicated_file_count()
    );

    let sb_bytes = fs::read(verified_image.superblock_image_path()).expect("read superblock image");
    assert_eq!(sb_bytes.len() % FSVERITY_BLOCK_SIZE_BYTES, 0);
    let erofs_magic = u32::from_le_bytes(
        sb_bytes[EROFS_SUPER_OFFSET_BYTES..EROFS_SUPER_OFFSET_BYTES + 4]
            .try_into()
            .expect("4-byte EROFS magic"),
    );
    assert_eq!(erofs_magic, EROFS_SUPER_MAGIC_V1);
    verify_composefs_superblock_image(&verified_image).expect("superblock image verifies");

    // Measure O(1) Composefs mount-plan materialization (target < 1 ms).
    let mountpoint = Path::new("/run/mantle/generations/duel-4-gen-1000");
    let mount_plan_start = Instant::now();
    let mount_plan =
        build_o1_mount_plan(&verified_image, &composefs_cas_dir, mountpoint).expect("build_o1_mount_plan must succeed");
    let composefs_mount_plan_ms = mount_plan_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(mount_plan.schema, COMPOSEFS_MOUNT_PLAN_SCHEMA);
    assert_eq!(mount_plan.filesystem_type, "composefs");
    assert_eq!(mount_plan.overlay_driver, "overlay");
    assert_eq!(mount_plan.store_prefix, MANTLE_STORE_ROOT);
    assert_eq!(mount_plan.indexed_file_count, EXPECTED_FILE_COUNT);
    assert_eq!(mount_plan.extracted_file_count, 0);
    assert_eq!(mount_plan.copied_bytes, 0);
    assert!(mount_plan.mount_options_string.contains("verity=require,ro,nosuid,nodev"));
    assert!(
        composefs_mount_plan_ms < MAX_O1_MOUNT_PLAN_MS,
        "O(1) composefs mount plan exceeded {MAX_O1_MOUNT_PLAN_MS} ms target: {composefs_mount_plan_ms:.4} ms"
    );

    // -----------------------------------------------------------------------
    // Security Proof: 1-bit tamper rejection MUST fail closed on all 3 layers
    // -----------------------------------------------------------------------
    // (1) 1-bit flip in a 4 KiB fs-verity data page fails closed.
    let tree = compute_fsverity_merkle_tree(&closure.sample_large_bytes, FsverityHashAlgorithm::Sha256);
    assert!(tree.page_count >= 28);
    let target_page_idx: u64 = 7;
    let proof = tree.proof_for_page(target_page_idx).expect("proof for page 7");
    let page_start = usize::try_from(target_page_idx).expect("fits usize") * FSVERITY_BLOCK_SIZE_BYTES;
    let page_end = (page_start + FSVERITY_BLOCK_SIZE_BYTES).min(closure.sample_large_bytes.len());
    let clean_page = &closure.sample_large_bytes[page_start..page_end];
    verify_entry_page_against_image(&verified_image, &closure.sample_large_rel_path, clean_page, &proof)
        .expect("clean 4 KiB page verifies against sealed composefs image");

    let mut tampered_page = clean_page.to_vec();
    tampered_page[2048] ^= 0x01;
    let tamper_1bit_page_rejected =
        verify_entry_page_against_image(&verified_image, &closure.sample_large_rel_path, &tampered_page, &proof)
            .is_err();
    assert!(tamper_1bit_page_rejected, "1-bit flip in 4 KiB fs-verity page must fail closed");

    // (2) 1-bit flip in an on-disk CAS blob fails closed (replace via unlink+write so source hardlink
    // stays untouched).
    let sample_entry = verified_image
        .manifest()
        .entries
        .iter()
        .find(|entry| entry.rel_path == closure.sample_large_rel_path)
        .expect("sample entry in manifest");
    let cas_blob_path = composefs_cas_dir.join(&sample_entry.cas_object_rel);
    let mut tampered_cas = closure.sample_large_bytes.clone();
    tampered_cas[(3 * FSVERITY_BLOCK_SIZE_BYTES) + 77] ^= 0x01;
    fs::remove_file(&cas_blob_path).expect("unlink clean cas blob before tamper test");
    fs::write(&cas_blob_path, &tampered_cas).expect("write 1-bit tampered cas blob");
    let tamper_cas_err = verify_composefs_manifest(&composefs_manifest_path, &composefs_cas_dir)
        .expect_err("1-bit flip in CAS blob must fail closed");
    let tamper_1bit_cas_blob_rejected = tamper_cas_err.message().contains("tampered CAS object");
    assert!(tamper_1bit_cas_blob_rejected, "unexpected CAS tamper error: {}", tamper_cas_err.message());

    // Restore clean CAS blob before checking superblock tamper isolation.
    fs::write(&cas_blob_path, &closure.sample_large_bytes).expect("restore clean cas blob");

    // (3) 1-bit flip in the binary .composefs.erofs superblock image fails closed.
    let sb_path = verified_image.superblock_image_path().to_path_buf();
    let mut tampered_sb = sb_bytes.clone();
    tampered_sb[FSVERITY_BLOCK_SIZE_BYTES + 16] ^= 0x01;
    fs::write(&sb_path, &tampered_sb).expect("write 1-bit tampered superblock image");
    let sb_err = verify_composefs_superblock_image(&verified_image)
        .expect_err("1-bit flip in EROFS superblock image must fail closed");
    let tamper_1bit_superblock_rejected = sb_err.message().contains("tampered EROFS superblock image");
    assert!(tamper_1bit_superblock_rejected, "unexpected superblock tamper error: {}", sb_err.message());

    let cow_bytes_saved_pct = (graduated.cow_bytes_saved() as f64 / closure.total_bytes as f64) * 100.0;
    let cow_speedup_vs_unpack = nix_unpack_wall_ms / cow_graduate_wall_ms.max(0.0001);
    let composefs_speedup_vs_unpack = nix_unpack_wall_ms / composefs_mount_plan_ms.max(0.0001);

    let output = Duel4Output {
        closure_packages: PACKAGE_COUNT,
        closure_files: closure.total_files,
        closure_symlinks: closure.total_symlinks,
        closure_bytes: closure.total_bytes,
        closure_mib: (closure.total_bytes as f64) / (1024.0 * 1024.0),
        nix_unpack_wall_ms,
        nix_unpack_copied_bytes: unpack_stats.copied_bytes,
        nix_unpack_files_written: unpack_stats.files_written,
        nix_unpack_dirs_created: unpack_stats.dirs_created,
        nix_unpack_symlinks_created: unpack_stats.symlinks_created,
        cow_graduate_wall_ms,
        cow_total_entries: graduated.total_entries(),
        cow_graduated_count: graduated.graduated_count(),
        cow_reflinked_files: graduated.reflinked_files(),
        cow_hardlinked_files: graduated.hardlinked_files(),
        cow_copied_files: graduated.copied_files(),
        cow_bytes_saved: graduated.cow_bytes_saved(),
        cow_bytes_saved_pct,
        cow_speedup_vs_unpack,
        cow_source_inodes_untouched,
        cow_elf_files_verified: graduated.elf_files_verified(),
        cow_runpath_dirs_verified: graduated.runpath_dirs_verified(),
        cow_interp_paths_verified: graduated.interp_paths_verified(),
        composefs_image_build_ms,
        composefs_mount_plan_ms,
        composefs_speedup_vs_unpack,
        composefs_indexed_file_count: mount_plan.indexed_file_count,
        composefs_unique_cas_blob_count: mount_plan.unique_cas_blob_count,
        composefs_deduplicated_file_count: verified_image.deduplicated_file_count(),
        composefs_extracted_file_count: mount_plan.extracted_file_count,
        composefs_copied_bytes: mount_plan.copied_bytes,
        composefs_superblock_image_bytes: verified_image.superblock_descriptor().image_size_bytes,
        composefs_fsverity_root_digest: mount_plan.fsverity_root_digest,
        composefs_tamper_1bit_page_rejected: tamper_1bit_page_rejected,
        composefs_tamper_1bit_cas_blob_rejected: tamper_1bit_cas_blob_rejected,
        composefs_tamper_1bit_superblock_rejected: tamper_1bit_superblock_rejected,
        passed: true,
    };

    let json_line = serde_json::to_string(&output).expect("serialize DUEL_4_JSON");
    println!("DUEL_4_JSON:{json_line}");
}
