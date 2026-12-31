#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use assert_cmd::Command;
use ed25519_dalek::SigningKey;
use mantle::elf_provenance::HwAttestationKind;
use mantle::elf_provenance::verify_elf_provenance;
use mantle::elf_relocate::verify_relocatable_elf64_file;
use mantle::store_relocate::STORE_RELOCATE_RECEIPT_SCHEMA_V1;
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

fn build_synthetic_elf64(e_machine: u16, interp: Option<&str>, runpath: Option<&str>, needed: &[&str]) -> Vec<u8> {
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
fn cli_store_relocate_leaves_source_untouched_rewrites_expected_targets_and_fails_closed_on_rerun() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let src_entry = fake_nix.join("0000000000000000000000000000000a-demo-app-1.0");
    fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
    fs::create_dir_all(src_entry.join("lib/systemd/system")).expect("mkdir systemd");
    fs::create_dir_all(src_entry.join("share")).expect("mkdir share");

    let elf = build_synthetic_elf64(
        EM_X86_64,
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
        &[
            "libc.so.6",
            "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.0/lib/libcrypto.so.3",
        ],
    );
    fs::write(src_entry.join("bin/demo-bin"), &elf).expect("write elf");
    set_mode(&src_entry.join("bin/demo-bin"), 0o755);

    fs::write(
        src_entry.join("bin/demo-wrapper"),
        "#!/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\nexec /nix/store/0000000000000000000000000000000a-demo-app-1.0/bin/demo-bin \"$@\"\n",
    )
    .expect("write wrapper");
    set_mode(&src_entry.join("bin/demo-wrapper"), 0o755);

    for (ext, content) in [
        (
            "service",
            "[Service]\nExecStart=/nix/store/0000000000000000000000000000000a-demo-app-1.0/bin/demo-bin\n",
        ),
        (
            "socket",
            "[Socket]\nExecStartPre=/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash -c true\n",
        ),
        (
            "timer",
            "[Timer]\nUnit=/nix/store/0000000000000000000000000000000a-demo-app-1.0/lib/systemd/system/demo.service\n",
        ),
        (
            "target",
            "[Unit]\nSourcePath=/nix/store/0000000000000000000000000000000a-demo-app-1.0/lib/systemd/system/demo.target\n",
        ),
        ("path", "[Path]\nPathExists=/nix/store/0000000000000000000000000000000a-demo-app-1.0/bin/demo-bin\n"),
    ] {
        fs::write(src_entry.join(format!("lib/systemd/system/demo.{ext}")), content).expect("write unit");
    }

    let raw_bin = b"\x00\x89PNG\r\n/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/bin/x\x00\xff";
    fs::write(src_entry.join("share/asset.bin"), raw_bin).expect("write asset.bin");
    let plain_txt = "note: /nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40\n";
    fs::write(src_entry.join("share/notes.txt"), plain_txt).expect("write notes.txt");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            "/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash",
            src_entry.join("bin/bash-link"),
        )
        .expect("symlink /nix/store");
        std::os::unix::fs::symlink("../share/notes.txt", src_entry.join("bin/notes-link")).expect("relative symlink");
    }

    lock_readonly_recursive(&src_entry);
    let source_snapshot_before = snapshot_tree(&src_entry);

    let out = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--dest-store"])
        .arg(&dest_store)
        .arg("--json")
        .arg(&src_entry)
        .output()
        .expect("run mantle store relocate");
    assert!(
        out.status.success(),
        "mantle store relocate failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 1. Source store entry is byte-for-byte untouched.
    let source_snapshot_after = snapshot_tree(&src_entry);
    assert_eq!(source_snapshot_before, source_snapshot_after);

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(parsed["schema"], STORE_RELOCATE_RECEIPT_SCHEMA_V1);
    assert_eq!(parsed["elf_files_processed"], 1);
    assert_eq!(parsed["elf_files_relocated"], 1);
    assert_eq!(parsed["scripts_rewritten"], 1);
    assert_eq!(parsed["systemd_units_rewritten"], 5);
    assert_eq!(parsed["symlinks_retargeted"], 1);
    assert_eq!(parsed["symlinks_preserved"], 1);
    assert_eq!(parsed["read_only_enforced"], true);

    let dest_path = PathBuf::from(parsed["dest_path"].as_str().expect("dest_path"));
    let dest_prefix = dest_store.to_str().expect("utf8 dest_store");
    assert!(dest_path.starts_with(&dest_store));
    assert_ne!(dest_path.file_name(), src_entry.file_name());

    // 2. Destination entry has relocated ELF, #! script, retargeted symlink, rewritten systemd units,
    //    untouched binary blob & plain file, and read-only 0555/0444 permissions.
    let witness = verify_relocatable_elf64_file(&dest_path.join("bin/demo-bin")).expect("verify elf");
    assert_eq!(
        witness.interp(),
        Some(format!("{dest_prefix}/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2").as_str())
    );
    let script = fs::read_to_string(dest_path.join("bin/demo-wrapper")).expect("read wrapper");
    assert!(script.starts_with(&format!("#!{dest_prefix}/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\n")));
    assert!(!script.contains("/nix/store/"));

    for ext in ["service", "socket", "timer", "target", "path"] {
        let unit_text =
            fs::read_to_string(dest_path.join(format!("lib/systemd/system/demo.{ext}"))).expect("read unit");
        assert!(unit_text.contains(dest_prefix), "demo.{ext} must contain dest_store prefix");
        assert!(!unit_text.contains("/nix/store/"), "demo.{ext} must not contain /nix/store/");
    }

    assert_eq!(
        fs::read_link(dest_path.join("bin/bash-link")).expect("read bash-link"),
        PathBuf::from(format!("{dest_prefix}/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash"))
    );
    assert_eq!(
        fs::read_link(dest_path.join("bin/notes-link")).expect("read notes-link"),
        PathBuf::from("../share/notes.txt")
    );
    assert_eq!(fs::read(dest_path.join("share/asset.bin")).expect("read asset.bin"), raw_bin);
    let rewritten_notes = fs::read_to_string(dest_path.join("share/notes.txt")).expect("read notes.txt");
    assert_eq!(rewritten_notes, plain_txt.replace("/nix/store/", &format!("{dest_prefix}/")));
    assert!(!rewritten_notes.contains("/nix/store/"));

    assert_eq!(file_mode(&fs::symlink_metadata(&dest_path).expect("lstat root")), 0o555);
    assert_eq!(file_mode(&fs::symlink_metadata(dest_path.join("bin/demo-bin")).expect("lstat bin")), 0o555);
    assert_eq!(file_mode(&fs::symlink_metadata(dest_path.join("bin/demo-wrapper")).expect("lstat script")), 0o555);
    assert_eq!(
        file_mode(&fs::symlink_metadata(dest_path.join("lib/systemd/system/demo.service")).expect("lstat unit")),
        0o444
    );

    let dest_snapshot_before_rerun = snapshot_tree(&dest_path);

    // 3. Re-running against already-existing destination MUST FAIL CLOSED!
    let rerun = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--dest-store"])
        .arg(&dest_store)
        .arg(&src_entry)
        .output()
        .expect("run second mantle store relocate");
    assert!(!rerun.status.success(), "re-running against existing destination must fail closed");
    let stderr = String::from_utf8_lossy(&rerun.stderr);
    assert!(
        stderr.contains("refusing to overwrite existing store entry"),
        "expected strict immutability error, got stderr: {stderr}"
    );
    assert_eq!(dest_snapshot_before_rerun, snapshot_tree(&dest_path));

    let tmp_leftovers: Vec<_> = fs::read_dir(&dest_store)
        .expect("read dest_store")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-relocate-"))
        .collect();
    assert!(tmp_leftovers.is_empty(), "leftover temp dirs found: {tmp_leftovers:?}");

    unlock_writable_recursive(&src_entry);
    unlock_writable_recursive(&dest_path);
}

#[test]
fn cli_store_relocate_closure_stamps_provenance_and_auto_adopts_into_state_dir() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let state_dir = temp.path().join("mantle-state");
    let src_entry = fake_nix.join("0000000000000000000000000000000b-svc-tpm");
    fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");

    let elf = build_synthetic_elf64(
        EM_X86_64,
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
        &["libc.so.6"],
    );
    fs::write(src_entry.join("bin/svc"), &elf).expect("write elf");
    set_mode(&src_entry.join("bin/svc"), 0o755);

    let signing_key = SigningKey::from_bytes(&[0x77u8; 32]);
    let key_file = temp.path().join("signing.key");
    fs::write(&key_file, signing_key.to_bytes()).expect("write signing key");

    let out = mantle_cmd_hermetic_path()
        .args(["store", "relocate-closure", "--dest-store"])
        .arg(&dest_store)
        .args(["--stamp-hw-kind", "tpm2", "--signing-key-file"])
        .arg(&key_file)
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--json")
        .arg(&src_entry)
        .output()
        .expect("run mantle store relocate-closure");
    assert!(out.status.success(), "relocate-closure failed: stderr={}", String::from_utf8_lossy(&out.stderr));

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(parsed["elf_executables_stamped"], 1);
    assert_eq!(parsed["adopted"]["status"], "adopted");

    let dest_path = PathBuf::from(parsed["dest_path"].as_str().expect("dest_path"));
    let stamped_bin = dest_path.join("bin/svc");
    let stamped_bytes = fs::read(&stamped_bin).expect("read stamped bin");
    let verified = verify_elf_provenance(&stamped_bytes, &[signing_key.verifying_key()]).expect("verify provenance");
    assert_eq!(verified.note().hw_attestation_kind, HwAttestationKind::Tpm2);
    assert_eq!(verified.note().store_path, stamped_bin.to_string_lossy());

    // Confirm auto-adopted entry is immediately queryable via `mantle store info`.
    let dest_prefix = dest_store.to_str().expect("utf8 dest_store");
    let info = mantle_cmd_hermetic_path()
        .args(["--store-prefix", dest_prefix, "--store"])
        .arg(&dest_store)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "info"])
        .arg(&dest_path)
        .output()
        .expect("run mantle store info");
    assert!(
        info.status.success(),
        "mantle store info failed after auto-adopt: stderr={}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info_stdout = String::from_utf8_lossy(&info.stdout);
    assert!(
        info_stdout.contains(dest_path.file_name().expect("file_name").to_str().expect("utf8")),
        "expected relocated entry in store info output, got: {info_stdout}"
    );

    unlock_writable_recursive(&dest_path);
}

#[test]
fn cli_store_relocate_preserve_basename_and_rejects_symlink_escape() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let basename = "0000000000000000000000000000000c-script-only";
    let src_entry = fake_nix.join(basename);
    fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
    fs::write(
        src_entry.join("bin/hello"),
        "#!/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-bash/bin/bash\necho hi\n",
    )
    .expect("write script");
    set_mode(&src_entry.join("bin/hello"), 0o755);

    let first = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--preserve-basename", "--dest-store"])
        .arg(&dest_store)
        .arg(&src_entry)
        .output()
        .expect("first preserve-basename");
    assert!(first.status.success(), "stderr={}", String::from_utf8_lossy(&first.stderr));
    let printed = String::from_utf8_lossy(&first.stdout).trim().to_string();
    assert_eq!(PathBuf::from(&printed), dest_store.join(basename));

    let second = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--preserve-basename", "--dest-store"])
        .arg(&dest_store)
        .arg(&src_entry)
        .output()
        .expect("second preserve-basename");
    assert!(!second.status.success(), "second preserve-basename must fail closed");

    // Symlink escape rejection
    let bad_entry = fake_nix.join("0000000000000000000000000000000d-bad-escape");
    fs::create_dir_all(bad_entry.join("bin")).expect("mkdir bad");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../../etc/shadow", bad_entry.join("bin/escape")).expect("symlink");

    let bad_out = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--dest-store"])
        .arg(&dest_store)
        .arg(&bad_entry)
        .output()
        .expect("run escape test");
    assert!(!bad_out.status.success(), "symlink escape must fail closed");
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("unsafe symlink"));

    unlock_writable_recursive(&dest_store.join(basename));
}

#[test]
fn cli_store_relocate_cow_telemetry_zero_copies_2mb_blob_and_isolates_mutated_inodes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fake_nix = temp.path().join("nix-store");
    let dest_store = temp.path().join("mantle-store");
    let src_entry = fake_nix.join("0000000000000000000000000000000e-cow-cli-1.0");
    fs::create_dir_all(src_entry.join("bin")).expect("mkdir bin");
    fs::create_dir_all(src_entry.join("lib/systemd/system")).expect("mkdir systemd");
    fs::create_dir_all(src_entry.join("share")).expect("mkdir share");

    // 2 MiB untouched data blob -> zero-copy (Reflinked or Hardlinked).
    let large_blob = vec![0xD2u8; 2 * 1024 * 1024];
    fs::write(src_entry.join("share/payload.bin"), &large_blob).expect("write 2mb blob");

    // Modified ELF64 binary -> freshly allocated.
    let elf = build_synthetic_elf64(
        EM_X86_64,
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib/ld-linux-x86-64.so.2"),
        Some("/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-glibc-2.40/lib"),
        &["libc.so.6"],
    );
    fs::write(src_entry.join("bin/tool"), &elf).expect("write elf");
    set_mode(&src_entry.join("bin/tool"), 0o755);

    // Modified #! script -> freshly allocated.
    fs::write(
        src_entry.join("bin/tool.sh"),
        "#!/nix/store/cccc3333cccc3333cccc3333cccc3333-bash-5.2/bin/bash\nexec /nix/store/0000000000000000000000000000000e-cow-cli-1.0/bin/tool\n",
    )
    .expect("write script");
    set_mode(&src_entry.join("bin/tool.sh"), 0o755);

    // Modified systemd unit -> freshly allocated.
    fs::write(
        src_entry.join("lib/systemd/system/tool.service"),
        "[Service]\nExecStart=/nix/store/0000000000000000000000000000000e-cow-cli-1.0/bin/tool\n",
    )
    .expect("write unit");

    lock_readonly_recursive(&src_entry);
    let src_snapshot_before = snapshot_tree(&src_entry);

    let out = mantle_cmd_hermetic_path()
        .args(["store", "relocate", "--dest-store"])
        .arg(&dest_store)
        .arg("--json")
        .arg(&src_entry)
        .output()
        .expect("run mantle store relocate");
    assert!(out.status.success(), "relocate failed: stderr={}", String::from_utf8_lossy(&out.stderr));

    // Source store entry (every file's bytes, permissions, AND inode) is 100% untouched.
    assert_eq!(src_snapshot_before, snapshot_tree(&src_entry));

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let reflinked = parsed["reflinked_files"].as_u64().expect("reflinked_files");
    let hardlinked = parsed["hardlinked_files"].as_u64().expect("hardlinked_files");
    let copied = parsed["copied_files"].as_u64().expect("copied_files");
    let cow_bytes_saved = parsed["cow_bytes_saved"].as_u64().expect("cow_bytes_saved");

    assert!(
        reflinked + hardlinked >= 1,
        "expected untouched 2 MiB blob to be reflinked or hardlinked, got reflinked={reflinked}, hardlinked={hardlinked}"
    );
    assert!(cow_bytes_saved >= 2_000_000, "expected cow_bytes_saved >= 2_000_000, got {cow_bytes_saved}");
    assert_eq!(copied, 3, "expected exactly 3 freshly allocated mutated files, got {copied}");

    let dest_path = PathBuf::from(parsed["dest_path"].as_str().expect("dest_path"));
    assert_eq!(fs::read(dest_path.join("share/payload.bin")).expect("read dst blob"), large_blob);

    #[cfg(unix)]
    for rel in ["bin/tool", "bin/tool.sh", "lib/systemd/system/tool.service"] {
        let src_ino = file_ino(&fs::symlink_metadata(src_entry.join(rel)).expect("lstat src"));
        let dst_ino = file_ino(&fs::symlink_metadata(dest_path.join(rel)).expect("lstat dst"));
        assert_ne!(src_ino, dst_ino, "mutated file {rel} must have distinct inode from source");
    }

    unlock_writable_recursive(&src_entry);
    unlock_writable_recursive(&dest_path);
}
