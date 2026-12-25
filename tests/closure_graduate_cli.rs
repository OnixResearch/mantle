#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use assert_cmd::Command;
use ed25519_dalek::SigningKey;
use mantle::closure_graduate::CLOSURE_GRADUATE_RECEIPT_SCHEMA_V1;
use mantle::closure_graduate::ClosureGraduateError;
use mantle::closure_graduate::MAX_BPF_LSM_ALLOWLIST_DIGESTS;
use mantle::closure_graduate::write_bpf_lsm_allowlist_atomic;
use mantle::elf_provenance::HwAttestationKind;
use mantle::elf_provenance::verify_elf_provenance;
use mantle::elf_relocate::verify_relocatable_elf64_file;
use serde_json::Value;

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

fn mantle_cmd_hermetic_path() -> Command {
    let mut cmd = Command::cargo_bin("mantle").expect("mantle binary should be built");
    cmd.env("PATH", "");
    cmd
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

fn build_synthetic_elf64(
    e_machine: u16,
    interp: Option<&str>,
    runpath: Option<&str>,
    needed: &[&str],
    tag_bytes: &[u8],
) -> Vec<u8> {
    let mut dynstr: Vec<u8> = vec![0];
    let mut needed_offs = Vec::new();
    for item in needed {
        let off = dynstr.len() as u64;
        dynstr.extend_from_slice(item.as_bytes());
        dynstr.push(0);
        needed_offs.push(off);
    }
    let runpath_off = runpath.map(|rp| {
        let off = dynstr.len() as u64;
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
    let ph_size: u64 = u64::from(ph_count) * ELF64_PHDR_BYTES as u64;
    let mut cursor = align_up(phoff + ph_size, 16);

    let interp_span = interp.map(|s| {
        let start = cursor;
        let len = (s.len() + 1) as u64;
        cursor = align_up(start + len, 16);
        (start, len, s)
    });

    let dynstr_off = cursor;
    let dynstr_len = dynstr.len() as u64;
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
    let dyn_len = (dyn_entries.len() * ELF64_DYN_BYTES) as u64;
    cursor = align_up(dyn_off + dyn_len, 16);

    let load_size = cursor;
    let shoff = align_up(load_size, 8);
    let shnum: u16 = 4;
    let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_BYTES;
    let mut img = vec![0u8; total_size];

    img[0..4].copy_from_slice(&ELF_MAGIC);
    img[4] = ELFCLASS64;
    img[5] = ELFDATA2LSB;
    img[6] = 1;
    write_u16_le(&mut img, 16, ET_DYN);
    write_u16_le(&mut img, 18, e_machine);
    write_u32_le(&mut img, 20, 1);
    write_u64_le(&mut img, 32, phoff);
    write_u64_le(&mut img, 40, shoff);
    write_u16_le(&mut img, 52, ELF64_EHDR_BYTES as u16);
    write_u16_le(&mut img, 54, ELF64_PHDR_BYTES as u16);
    write_u16_le(&mut img, 56, ph_count);
    write_u16_le(&mut img, 58, ELF64_SHDR_BYTES as u16);
    write_u16_le(&mut img, 60, shnum);

    let mut ph_idx = 0usize;
    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_PHDR, PF_R, phoff, ph_size, 8);
    ph_idx += 1;

    if let Some((ioff, ilen, istr)) = interp_span {
        img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
        img[(ioff as usize) + istr.len()] = 0;
        write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_INTERP, PF_R, ioff, ilen, 1);
        ph_idx += 1;
    }

    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_LOAD, PF_R, 0, load_size, 0x1000);
    ph_idx += 1;

    write_phdr(&mut img, (phoff as usize) + ph_idx * ELF64_PHDR_BYTES, PT_DYNAMIC, PF_R, dyn_off, dyn_len, 8);

    img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
    for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
        let base = (dyn_off as usize) + idx * ELF64_DYN_BYTES;
        write_u64_le(&mut img, base, *tag);
        write_u64_le(&mut img, base + 8, *val);
    }

    if let Some((ioff, ilen, _)) = interp_span {
        let s1 = (shoff as usize) + ELF64_SHDR_BYTES;
        write_u32_le(&mut img, s1 + 4, 1);
        write_u64_le(&mut img, s1 + 16, ioff);
        write_u64_le(&mut img, s1 + 24, ioff);
        write_u64_le(&mut img, s1 + 32, ilen);
    }
    let s2 = (shoff as usize) + 2 * ELF64_SHDR_BYTES;
    write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
    write_u64_le(&mut img, s2 + 16, dynstr_off);
    write_u64_le(&mut img, s2 + 24, dynstr_off);
    write_u64_le(&mut img, s2 + 32, dynstr_len);

    let s3 = (shoff as usize) + 3 * ELF64_SHDR_BYTES;
    write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
    write_u64_le(&mut img, s3 + 16, dyn_off);
    write_u64_le(&mut img, s3 + 24, dyn_off);
    write_u64_le(&mut img, s3 + 32, dyn_len);
    write_u32_le(&mut img, s3 + 40, 2);
    write_u64_le(&mut img, s3 + 56, ELF64_DYN_BYTES as u64);

    img
}

#[derive(Debug, Eq, PartialEq)]
enum TreeEntrySnapshot {
    Dir { mode: u32, ino: u64 },
    File { mode: u32, ino: u64, bytes: Vec<u8> },
    Symlink { target: PathBuf },
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, TreeEntrySnapshot> {
    let mut map = BTreeMap::new();
    snapshot_inner(root, root, &mut map);
    map
}

fn snapshot_inner(root: &Path, current: &Path, out: &mut BTreeMap<PathBuf, TreeEntrySnapshot>) {
    let meta = fs::symlink_metadata(current).expect("lstat");
    let rel = current.strip_prefix(root).expect("strip_prefix").to_path_buf();
    let mode = file_mode(&meta);
    let ino = file_ino(&meta);
    if meta.file_type().is_symlink() {
        out.insert(rel, TreeEntrySnapshot::Symlink {
            target: fs::read_link(current).expect("read_link"),
        });
    } else if meta.file_type().is_dir() {
        out.insert(rel, TreeEntrySnapshot::Dir { mode, ino });
        let mut children: Vec<_> = fs::read_dir(current).expect("read_dir").map(|e| e.expect("entry").path()).collect();
        children.sort();
        for child in children {
            snapshot_inner(root, &child, out);
        }
    } else {
        out.insert(rel, TreeEntrySnapshot::File {
            mode,
            ino,
            bytes: fs::read(current).expect("read"),
        });
    }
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

#[test]
fn cli_graduate_closure_dag_immutability_allowlist_adopt_and_idempotent_rerun() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let state_dir = temp.path().join("state");
    let allowlist_path = temp.path().join("bpf-lsm/trusted-digests.txt");
    let key_path = temp.path().join("signing.key");

    let signing_key = SigningKey::from_bytes(&[0x5au8; 32]);
    let verifying_key = signing_key.verifying_key();
    fs::write(&key_path, signing_key.to_bytes()).expect("write signing key");

    let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
    let openssl = "bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.6.3";
    let bash = "cccc3333cccc3333cccc3333cccc3333-bash-5.2";
    let svc_helper = "dddd4444dddd4444dddd4444dddd4444-svc-helper-1.0";
    let root_app = "0000000000000000000000000000000a-demo-app-1.0";

    // 1. glibc: dynamic linker + libc
    let glibc_dir = fake_nix.join(glibc);
    fs::create_dir_all(glibc_dir.join("lib")).expect("mkdir glibc");
    fs::write(
        glibc_dir.join("lib/ld-linux-x86-64.so.2"),
        build_synthetic_elf64(EM_X86_64, None, None, &[], b"glibc-ld"),
    )
    .expect("write ld");
    set_mode(&glibc_dir.join("lib/ld-linux-x86-64.so.2"), 0o755);
    fs::write(glibc_dir.join("lib/libc.so.6"), build_synthetic_elf64(EM_X86_64, None, None, &[], b"glibc-libc"))
        .expect("write libc");

    // 2. openssl: shared library depending on glibc
    let openssl_dir = fake_nix.join(openssl);
    fs::create_dir_all(openssl_dir.join("lib")).expect("mkdir openssl");
    fs::write(
        openssl_dir.join("lib/libcrypto.so.3"),
        build_synthetic_elf64(
            EM_X86_64,
            None,
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"openssl-libcrypto",
        ),
    )
    .expect("write libcrypto");

    // 3. bash: executable depending on glibc
    let bash_dir = fake_nix.join(bash);
    fs::create_dir_all(bash_dir.join("bin")).expect("mkdir bash");
    fs::write(
        bash_dir.join("bin/bash"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"bash-exe",
        ),
    )
    .expect("write bash");
    set_mode(&bash_dir.join("bin/bash"), 0o755);

    // 4. svc-helper: executable referenced via systemd unit
    let helper_dir = fake_nix.join(svc_helper);
    fs::create_dir_all(helper_dir.join("bin")).expect("mkdir helper");
    fs::write(
        helper_dir.join("bin/helper"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"svc-helper-exe",
        ),
    )
    .expect("write helper");
    set_mode(&helper_dir.join("bin/helper"), 0o755);

    // 5. root_app: ELF binary -> openssl + glibc, #! script -> bash, symlink -> bash, systemd ->
    //    svc_helper
    let app_dir = fake_nix.join(root_app);
    fs::create_dir_all(app_dir.join("bin")).expect("mkdir app bin");
    fs::create_dir_all(app_dir.join("lib/systemd/system")).expect("mkdir app systemd");
    fs::create_dir_all(app_dir.join("share")).expect("mkdir app share");

    fs::write(
        app_dir.join("bin/demo-bin"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib:/nix/store/{openssl}/lib")),
            &["libc.so.6", "libcrypto.so.3"],
            b"demo-app-exe",
        ),
    )
    .expect("write demo-bin");
    set_mode(&app_dir.join("bin/demo-bin"), 0o755);

    fs::write(
        app_dir.join("bin/demo-wrapper"),
        format!("#!/nix/store/{bash}/bin/bash\nexec /nix/store/{root_app}/bin/demo-bin \"$@\"\n"),
    )
    .expect("write wrapper");
    set_mode(&app_dir.join("bin/demo-wrapper"), 0o755);

    fs::write(
        app_dir.join("lib/systemd/system/demo.service"),
        format!(
            "[Service]\nExecStartPre=/nix/store/{svc_helper}/bin/helper\nExecStart=/nix/store/{root_app}/bin/demo-bin\n"
        ),
    )
    .expect("write demo.service");

    let raw_bin = b"\x00\x89PNG\r\n/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/bin/x\x00\xff";
    fs::write(app_dir.join("share/asset.bin"), raw_bin).expect("write asset.bin");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(format!("/nix/store/{bash}/bin/bash"), app_dir.join("bin/bash-link"))
            .expect("symlink bash-link");
    }

    let all_src_dirs = [&glibc_dir, &openssl_dir, &bash_dir, &helper_dir, &app_dir];
    for dir in &all_src_dirs {
        lock_readonly_recursive(dir);
    }
    let src_snapshots_before: Vec<_> = all_src_dirs.iter().map(|d| snapshot_tree(d)).collect();

    // First graduation pass: graduates all 5 entries, stamps TPM2 provenance, emits allowlist, adopts
    // into state_dir.
    let out = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(&app_dir)
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2"])
        .args(["--signing-key-file"])
        .arg(&key_path)
        .args(["--allowlist-out"])
        .arg(&allowlist_path)
        .args(["--state-dir"])
        .arg(&state_dir)
        .args(["--jobs", "4", "--json"])
        .output()
        .expect("run mantle store graduate-closure");
    assert!(out.status.success(), "graduate-closure failed: stderr={}", String::from_utf8_lossy(&out.stderr));

    // Source store entries must remain byte-for-byte untouched.
    let src_snapshots_after: Vec<_> = all_src_dirs.iter().map(|d| snapshot_tree(d)).collect();
    assert_eq!(src_snapshots_before, src_snapshots_after);

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON receipt");
    assert_eq!(parsed["schema"], CLOSURE_GRADUATE_RECEIPT_SCHEMA_V1);
    assert_eq!(parsed["total_entries"], 5);
    assert_eq!(parsed["graduated_count"], 5);
    assert_eq!(parsed["skipped_existing_count"], 0);
    assert_eq!(parsed["cycles_broken"], 0);
    assert_eq!(parsed["elf_files_verified"], 6);
    assert_eq!(parsed["interp_paths_verified"], 3);
    assert_eq!(parsed["hw_attestation_kind"], "tpm2");
    assert_eq!(parsed["adopted"].as_array().expect("adopted array").len(), 5);

    // Verify all 3 executable ELFs carry valid TPM2 provenance and zero /nix/store/ references.
    let dest_prefix = dest_store.to_str().expect("utf8 dest_store");
    let mut expected_digests: BTreeSet<String> = BTreeSet::new();
    for rel_bin in [
        format!("{root_app}/bin/demo-bin"),
        format!("{bash}/bin/bash"),
        format!("{svc_helper}/bin/helper"),
    ] {
        let bin_path = dest_store.join(&rel_bin);
        let reloc_witness = verify_relocatable_elf64_file(&bin_path).expect("verify relocated ELF");
        assert_eq!(reloc_witness.interp(), Some(format!("{dest_prefix}/{glibc}/lib/ld-linux-x86-64.so.2").as_str()));
        let bin_bytes = fs::read(&bin_path).expect("read stamped ELF");
        let prov_witness = verify_elf_provenance(&bin_bytes, &[verifying_key]).expect("verify TPM2 provenance");
        assert_eq!(prov_witness.note().hw_attestation_kind, HwAttestationKind::Tpm2);
        expected_digests.insert(prov_witness.note().blake3_code_digest.clone());
    }
    assert_eq!(expected_digests.len(), 3);

    // Verify trusted-digests.txt exists, is mode 0644, and matches the exact sorted unique 64-hex
    // digests.
    let allowlist_text = fs::read_to_string(&allowlist_path).expect("read trusted-digests.txt");
    let allowlist_lines: Vec<String> = allowlist_text.lines().map(str::to_string).collect();
    let expected_vec: Vec<String> = expected_digests.into_iter().collect();
    assert_eq!(allowlist_lines, expected_vec);
    #[cfg(unix)]
    {
        let mode = file_mode(&fs::metadata(&allowlist_path).expect("stat allowlist"));
        assert_eq!(mode, 0o644);
    }

    // Verify script, systemd unit, symlink, and untouched binary asset.
    let script = fs::read_to_string(dest_store.join(root_app).join("bin/demo-wrapper")).expect("read wrapper");
    assert!(script.starts_with(&format!("#!{dest_prefix}/{bash}/bin/bash\n")));
    assert!(!script.contains("/nix/store/"));

    let unit = fs::read_to_string(dest_store.join(root_app).join("lib/systemd/system/demo.service"))
        .expect("read demo.service");
    assert!(unit.contains(&format!("{dest_prefix}/{svc_helper}/bin/helper")));
    assert!(!unit.contains("/nix/store/"));

    assert_eq!(fs::read(dest_store.join(root_app).join("share/asset.bin")).expect("read asset.bin"), raw_bin);
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_link(dest_store.join(root_app).join("bin/bash-link")).expect("read bash-link"),
            PathBuf::from(format!("{dest_prefix}/{bash}/bin/bash"))
        );
    }

    // Snapshot graduated destination store (including inodes & modes) before re-run.
    let dest_entries = [glibc, openssl, bash, svc_helper, root_app];
    let dest_snapshots_before: Vec<_> = dest_entries.iter().map(|e| snapshot_tree(&dest_store.join(e))).collect();

    // Second pass (re-run): must skip all 5 existing entries without mutating them,
    // verify RUNPATHs, and emit the exact same trusted-digests.txt.
    let rerun = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(&app_dir)
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2"])
        .args(["--signing-key-file"])
        .arg(&key_path)
        .args(["--allowlist-out"])
        .arg(&allowlist_path)
        .args(["--jobs", "4", "--json"])
        .output()
        .expect("re-run mantle store graduate-closure");
    assert!(
        rerun.status.success(),
        "graduate-closure re-run failed: stderr={}",
        String::from_utf8_lossy(&rerun.stderr)
    );

    let rerun_json: Value = serde_json::from_slice(&rerun.stdout).expect("valid re-run JSON");
    assert_eq!(rerun_json["total_entries"], 5);
    assert_eq!(rerun_json["graduated_count"], 0);
    assert_eq!(rerun_json["skipped_existing_count"], 5);
    assert_eq!(rerun_json["elf_files_verified"], 6);
    assert_eq!(rerun_json["stamped_elf_digests"].as_array().expect("digests").len(), 3);

    let dest_snapshots_after: Vec<_> = dest_entries.iter().map(|e| snapshot_tree(&dest_store.join(e))).collect();
    assert_eq!(
        dest_snapshots_before, dest_snapshots_after,
        "re-running graduate-closure must never mutate existing destination entries"
    );

    let allowlist_after = fs::read_to_string(&allowlist_path).expect("read trusted-digests.txt after re-run");
    assert_eq!(allowlist_after, allowlist_text);

    for dir in &all_src_dirs {
        unlock_writable_recursive(dir);
    }
    unlock_writable_recursive(&dest_store);
}

#[test]
fn cli_graduate_closure_missing_runpath_dependency_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let allowlist_path = temp.path().join("trusted-digests.txt");

    let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
    let missing_openssl = "bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.6.3";
    let app = "cccc3333cccc3333cccc3333cccc3333-broken-app-1.0";

    fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
    fs::write(
        fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"),
        build_synthetic_elf64(EM_X86_64, None, None, &[], b"ld"),
    )
    .expect("write ld");

    fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app");
    fs::write(
        fake_nix.join(app).join("bin/broken-app"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib:/nix/store/{missing_openssl}/lib")),
            &["libc.so.6", "libcrypto.so.3"],
            b"broken",
        ),
    )
    .expect("write broken-app");
    set_mode(&fake_nix.join(app).join("bin/broken-app"), 0o755);

    let out = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(fake_nix.join(app))
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2"])
        .args(["--allowlist-out"])
        .arg(&allowlist_path)
        .output()
        .expect("run graduate-closure missing runpath");

    assert!(!out.status.success(), "missing RUNPATH dependency must fail closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("RUNPATH completeness failed") && stderr.contains(missing_openssl),
        "unexpected stderr: {stderr}"
    );
    assert!(!allowlist_path.exists(), "allowlist must not be written when RUNPATH completeness fails");

    unlock_writable_recursive(&dest_store);
}

#[test]
fn cli_graduate_closure_exceeding_bpf_allowlist_cap_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let allowlist_path = temp.path().join("trusted-digests.txt");

    // 1. Direct verification of the hard 16,384 BPF-LSM map ceiling.
    let mut overflowing: BTreeSet<String> = BTreeSet::new();
    for i in 0..=MAX_BPF_LSM_ALLOWLIST_DIGESTS {
        overflowing.insert(format!("{i:064x}"));
    }
    let cap_err = write_bpf_lsm_allowlist_atomic(&allowlist_path, &overflowing, MAX_BPF_LSM_ALLOWLIST_DIGESTS)
        .expect_err("16,385 digests must exceed MAX_BPF_LSM_ALLOWLIST_DIGESTS");
    assert_eq!(cap_err, ClosureGraduateError::AllowlistLimitExceeded {
        count: MAX_BPF_LSM_ALLOWLIST_DIGESTS + 1,
        limit: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
    });
    assert!(!allowlist_path.exists());

    // 2. CLI verification: 2 unique executable digests with --max-allowlist-digests 1 fails closed, and
    //    --max-allowlist-digests 16385 (> 16,384) fails closed.
    let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
    let app = "cccc3333cccc3333cccc3333cccc3333-two-bins-1.0";
    fs::create_dir_all(fake_nix.join(glibc).join("lib")).expect("mkdir glibc");
    fs::write(
        fake_nix.join(glibc).join("lib/ld-linux-x86-64.so.2"),
        build_synthetic_elf64(EM_X86_64, None, None, &[], b"ld"),
    )
    .expect("write ld");
    fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app");
    fs::write(
        fake_nix.join(app).join("bin/bin-one"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"bin-one",
        ),
    )
    .expect("write bin-one");
    fs::write(
        fake_nix.join(app).join("bin/bin-two"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"bin-two",
        ),
    )
    .expect("write bin-two");
    set_mode(&fake_nix.join(app).join("bin/bin-one"), 0o755);
    set_mode(&fake_nix.join(app).join("bin/bin-two"), 0o755);

    let out_exceeded = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(fake_nix.join(app))
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2"])
        .args(["--allowlist-out"])
        .arg(&allowlist_path)
        .args(["--max-allowlist-digests", "1"])
        .output()
        .expect("run graduate-closure over allowlist cap");
    assert!(!out_exceeded.status.success(), "exceeding allowlist cap must fail closed");
    let stderr_exceeded = String::from_utf8_lossy(&out_exceeded.stderr);
    assert!(stderr_exceeded.contains("exceeds hard map ceiling"), "unexpected stderr: {stderr_exceeded}");
    assert!(!allowlist_path.exists());

    let out_over_hard = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(fake_nix.join(app))
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--max-allowlist-digests", "16385"])
        .output()
        .expect("run graduate-closure over hard 16384 limit");
    assert!(!out_over_hard.status.success(), "raising allowlist cap above 16384 must fail closed");

    unlock_writable_recursive(&dest_store);
}

#[cfg(unix)]
#[test]
fn cli_graduate_closure_symlink_parent_escape_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let allowlist_path = temp.path().join("trusted-digests.txt");

    let app = "eeee5555eeee5555eeee5555eeee5555-escape-app-1.0";
    fs::create_dir_all(fake_nix.join(app).join("bin")).expect("mkdir app");
    std::os::unix::fs::symlink("../../../etc/passwd", fake_nix.join(app).join("bin/evil-link"))
        .expect("create escaping symlink");

    let out = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(fake_nix.join(app))
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--allowlist-out"])
        .arg(&allowlist_path)
        .output()
        .expect("run graduate-closure with escaping symlink");

    assert!(!out.status.success(), "symlink .. escape must fail closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unsafe symlink"), "unexpected stderr: {stderr}");
    assert!(!dest_store.join(app).exists(), "escaping entry must not be published");
    assert!(!allowlist_path.exists(), "allowlist must not be written on symlink escape");
}

#[test]
fn cli_graduate_closure_cow_telemetry_zero_copies_large_assets_and_preserves_source_inodes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let key_path = temp.path().join("signing.key");
    let signing_key = SigningKey::from_bytes(&[0x6cu8; 32]);
    fs::write(&key_path, signing_key.to_bytes()).expect("write signing key");

    let glibc = "aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40";
    let app = "0000000000000000000000000000001a-cow-app-1.0";

    // 1. glibc: unmodified ld-linux + libc + 2 MiB untouched locale-archive -> all zero-copy!
    let glibc_dir = fake_nix.join(glibc);
    fs::create_dir_all(glibc_dir.join("lib")).expect("mkdir glibc lib");
    fs::create_dir_all(glibc_dir.join("share")).expect("mkdir glibc share");
    fs::write(
        glibc_dir.join("lib/ld-linux-x86-64.so.2"),
        build_synthetic_elf64(EM_X86_64, None, None, &[], b"cow-glibc-ld"),
    )
    .expect("write ld");
    set_mode(&glibc_dir.join("lib/ld-linux-x86-64.so.2"), 0o755);
    fs::write(
        glibc_dir.join("lib/libc.so.6"),
        build_synthetic_elf64(EM_X86_64, None, None, &[], b"cow-glibc-libc"),
    )
    .expect("write libc");
    let locale_blob = vec![0x7Eu8; 2 * 1024 * 1024];
    fs::write(glibc_dir.join("share/locale-archive"), &locale_blob).expect("write locale-archive");

    // 2. app: modified ELF + modified #! script + modified systemd unit (all freshly allocated)
    //    + 2 MiB untouched data asset (zero-copy!).
    let app_dir = fake_nix.join(app);
    fs::create_dir_all(app_dir.join("bin")).expect("mkdir app bin");
    fs::create_dir_all(app_dir.join("lib/systemd/system")).expect("mkdir app systemd");
    fs::create_dir_all(app_dir.join("share")).expect("mkdir app share");
    fs::write(
        app_dir.join("bin/app"),
        build_synthetic_elf64(
            EM_X86_64,
            Some(&format!("/nix/store/{glibc}/lib/ld-linux-x86-64.so.2")),
            Some(&format!("/nix/store/{glibc}/lib")),
            &["libc.so.6"],
            b"cow-app-exe",
        ),
    )
    .expect("write app");
    set_mode(&app_dir.join("bin/app"), 0o755);
    fs::write(
        app_dir.join("bin/run"),
        format!("#!/nix/store/{app}/bin/app\n# wrapper referencing /nix/store/{glibc}/lib\n"),
    )
    .expect("write run");
    set_mode(&app_dir.join("bin/run"), 0o755);
    fs::write(
        app_dir.join("lib/systemd/system/app.service"),
        format!("[Service]\nExecStart=/nix/store/{app}/bin/app\n"),
    )
    .expect("write service");
    let data_blob = vec![0x4Bu8; 2 * 1024 * 1024];
    fs::write(app_dir.join("share/data.pak"), &data_blob).expect("write data.pak");

    lock_readonly_recursive(&glibc_dir);
    lock_readonly_recursive(&app_dir);
    let glibc_before = snapshot_tree(&glibc_dir);
    let app_before = snapshot_tree(&app_dir);

    let out = mantle_cmd_hermetic_path()
        .args(["store", "graduate-closure"])
        .arg(&app_dir)
        .args(["--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2"])
        .args(["--signing-key-file"])
        .arg(&key_path)
        .args(["--jobs", "2", "--json"])
        .output()
        .expect("run mantle store graduate-closure");
    assert!(out.status.success(), "graduate-closure failed: stderr={}", String::from_utf8_lossy(&out.stderr));

    // Source store entries (bytes, permissions, AND inodes) are 100% untouched!
    assert_eq!(glibc_before, snapshot_tree(&glibc_dir));
    assert_eq!(app_before, snapshot_tree(&app_dir));

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let reflinked = parsed["reflinked_files"].as_u64().expect("reflinked_files");
    let hardlinked = parsed["hardlinked_files"].as_u64().expect("hardlinked_files");
    let copied = parsed["copied_files"].as_u64().expect("copied_files");
    let cow_bytes_saved = parsed["cow_bytes_saved"].as_u64().expect("cow_bytes_saved");

    assert_eq!(
        reflinked + hardlinked,
        4,
        "expected 4 zero-copy files (ld-linux, libc, locale-archive, data.pak), got reflinked={reflinked}, hardlinked={hardlinked}"
    );
    assert_eq!(copied, 3, "expected 3 freshly allocated mutated files (app, run, app.service), got {copied}");
    assert!(
        cow_bytes_saved >= 4 * 1024 * 1024,
        "expected >= 4 MiB saved via CoW across closure, got {cow_bytes_saved}"
    );

    // Top-level totals must equal sum of per-entry receipts.
    let entries = parsed["graduated_entries"].as_array().expect("graduated_entries");
    let sum_reflinked: u64 = entries.iter().map(|e| e["receipt"]["reflinked_files"].as_u64().unwrap()).sum();
    let sum_hardlinked: u64 = entries.iter().map(|e| e["receipt"]["hardlinked_files"].as_u64().unwrap()).sum();
    let sum_copied: u64 = entries.iter().map(|e| e["receipt"]["copied_files"].as_u64().unwrap()).sum();
    let sum_saved: u64 = entries.iter().map(|e| e["receipt"]["cow_bytes_saved"].as_u64().unwrap()).sum();
    assert_eq!(reflinked, sum_reflinked);
    assert_eq!(hardlinked, sum_hardlinked);
    assert_eq!(copied, sum_copied);
    assert_eq!(cow_bytes_saved, sum_saved);

    // Mutated files MUST have strictly distinct inodes from source!
    #[cfg(unix)]
    for rel in ["bin/app", "bin/run", "lib/systemd/system/app.service"] {
        let src_ino = file_ino(&fs::symlink_metadata(app_dir.join(rel)).expect("lstat src"));
        let dst_ino = file_ino(&fs::symlink_metadata(dest_store.join(app).join(rel)).expect("lstat dst"));
        assert_ne!(src_ino, dst_ino, "mutated file {rel} must be freshly allocated (distinct inode)");
    }

    assert_eq!(fs::read(dest_store.join(glibc).join("share/locale-archive")).expect("read locale"), locale_blob);
    assert_eq!(fs::read(dest_store.join(app).join("share/data.pak")).expect("read data.pak"), data_blob);

    unlock_writable_recursive(&glibc_dir);
    unlock_writable_recursive(&app_dir);
    unlock_writable_recursive(&dest_store);
}
