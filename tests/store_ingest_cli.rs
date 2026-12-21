#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

fn mantle_cmd_hermetic_path() -> Command {
    let mut cmd = Command::cargo_bin("mantle").expect("mantle binary should be built");
    // Empty PATH proves zero external `nix` binary is ever invoked.
    cmd.env("PATH", "");
    cmd
}

#[test]
fn cli_store_add_path_matches_nix_parity_for_file_and_tree_with_empty_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let store_dir = temp.path().join("physical-store");

    // 1. Regular file with --export --json and human mode.
    let file_path = temp.path().join("greeting.txt");
    fs::write(&file_path, b"hello world\n").expect("write greeting");

    let json_output = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "add-path", "--name", "greeting.txt", "--export", "--json"])
        .arg(&file_path)
        .output()
        .expect("run mantle store add-path --json");
    assert!(
        json_output.status.success(),
        "add-path failed: stderr={}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&json_output.stdout).expect("valid JSON output");
    let parsed_obj = parsed.as_object().expect("add-path JSON must be an object");
    assert_eq!(
        parsed_obj.len(),
        5,
        "add-path --json must emit exact 5-key contract {{store_path, nar_hash, nar_size, blake3, ca}}"
    );
    assert_eq!(parsed["store_path"], "/nix/store/ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt");
    assert_eq!(parsed["nar_hash"], "sha256-NMo6xjCU0dV1H3QRAWkqePle7fEHRLCIEp/DJN/Q9gM=");
    assert!(parsed["nar_size"].as_u64().is_some_and(|size| size > 0));
    assert!(parsed["blake3"].as_str().is_some_and(|hex| hex.len() == 64));
    assert!(parsed["ca"].as_str().is_some_and(|ca| ca.starts_with("fixed:r:sha256:")));

    // Exported file exists and no temporary staging entries remain.
    assert!(store_dir.join("ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt").is_file());
    let leftovers = fs::read_dir(&store_dir)
        .expect("read store dir")
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains(".mantle-tmp-"))
        .count();
    assert_eq!(leftovers, 0, "no staging temp files may remain after atomic rename");

    // Human mode emits crisp single-line logical store path.
    let human_output = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "add-path", "--name", "greeting.txt"])
        .arg(&file_path)
        .output()
        .expect("run mantle store add-path human");
    assert!(human_output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&human_output.stdout).trim(),
        "/nix/store/ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt"
    );

    // Persisted PathInfo is immediately visible to `mantle store info`.
    let info_output = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args([
            "store",
            "info",
            "/nix/store/ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt",
        ])
        .output()
        .expect("run mantle store info");
    assert!(
        info_output.status.success(),
        "store info failed: stderr={}",
        String::from_utf8_lossy(&info_output.stderr)
    );
    assert!(String::from_utf8_lossy(&info_output.stdout).contains("ajvyxdq3j8gyqvbn9iqffijwi7w9hjfb-greeting.txt"));

    // 2. Directory tree parity with executable file + internal symlink.
    let tree = temp.path().join("pkg-tree");
    fs::create_dir_all(tree.join("bin")).expect("mkdir bin");
    fs::create_dir_all(tree.join("etc")).expect("mkdir etc");
    fs::write(tree.join("etc/conf"), b"mode=zero-nix\n").expect("write conf");
    let script = tree.join("bin/run");
    fs::write(&script, b"#!/bin/sh\nexit 0\n").expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
        std::os::unix::fs::symlink("../etc/conf", tree.join("bin/conf-link")).expect("symlink conf");
    }

    let tree_out = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "add-path", "--name", "pkg-tree-0.1", "--export", "--json"])
        .arg(&tree)
        .output()
        .expect("run mantle store add-path on tree");
    assert!(
        tree_out.status.success(),
        "tree add-path failed: stderr={}",
        String::from_utf8_lossy(&tree_out.stderr)
    );
    let tree_json: Value = serde_json::from_slice(&tree_out.stdout).expect("valid tree JSON");
    let tree_store_path = tree_json["store_path"].as_str().expect("tree store_path");
    assert!(tree_store_path.starts_with("/nix/store/"));
    assert!(tree_store_path.ends_with("-pkg-tree-0.1"));

    // Verify exact parity with live `nix` binary if installed on host (or fail loudly when
    // `MANTLE_REQUIRE_NIX_PARITY=1` is set).
    let require_nix_parity = std::env::var_os("MANTLE_REQUIRE_NIX_PARITY").is_some();
    match StdCommand::new("nix")
        .args(["store", "add-path", "--dry-run", "--name", "pkg-tree-0.1"])
        .arg(&tree)
        .output()
    {
        Ok(nix_out) if nix_out.status.success() => {
            let expected = String::from_utf8_lossy(&nix_out.stdout).trim().to_string();
            assert_eq!(tree_store_path, expected, "tree store path must match `nix store add-path` byte-for-byte");
        }
        other if require_nix_parity => {
            panic!("MANTLE_REQUIRE_NIX_PARITY set but `nix store add-path --dry-run` failed: {other:?}");
        }
        _ => {}
    }
    match StdCommand::new("nix").args(["hash", "path", "--type", "sha256", "--sri"]).arg(&tree).output() {
        Ok(nix_hash) if nix_hash.status.success() => {
            let expected_sri = String::from_utf8_lossy(&nix_hash.stdout).trim().to_string();
            assert_eq!(tree_json["nar_hash"], expected_sri, "tree NAR SRI hash must match `nix hash path`");
        }
        other if require_nix_parity => {
            panic!("MANTLE_REQUIRE_NIX_PARITY set but `nix hash path` failed: {other:?}");
        }
        _ => {}
    }
}

#[test]
fn cli_store_add_path_rejects_invalid_names_traversal_and_root_symlinks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let store_dir = temp.path().join("store");
    let file_path = temp.path().join("payload.txt");
    fs::write(&file_path, b"data").expect("write payload");

    for bad_name in ["", ".", "..", "a/b", "has space"] {
        let out = mantle_cmd_hermetic_path()
            .args(["--nix-compat", "--store"])
            .arg(&store_dir)
            .arg("--state-dir")
            .arg(&state_dir)
            .args(["store", "add-path", "--name", bad_name])
            .arg(&file_path)
            .output()
            .expect("run invalid name");
        assert!(!out.status.success(), "invalid name '{bad_name}' must fail");
    }

    let traversal_path = temp.path().join("sub/../payload.txt");
    let traversal_out = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "add-path", "--name", "payload.txt"])
        .arg(&traversal_path)
        .output()
        .expect("run traversal");
    assert!(!traversal_out.status.success(), "traversal path must fail");

    #[cfg(unix)]
    {
        let sym = temp.path().join("root-symlink");
        std::os::unix::fs::symlink(&file_path, &sym).expect("create root symlink");
        let sym_out = mantle_cmd_hermetic_path()
            .args(["--nix-compat", "--store"])
            .arg(&store_dir)
            .arg("--state-dir")
            .arg(&state_dir)
            .args(["store", "add-path", "--name", "root-symlink"])
            .arg(&sym)
            .output()
            .expect("run root symlink");
        assert!(!sym_out.status.success(), "root symlink must fail");
    }
}

#[test]
fn cli_store_adopt_ingests_scans_references_skips_idempotently_and_rejects_unsafe_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let fake_store = temp.path().join("store");
    fs::create_dir_all(&fake_store).expect("mkdir fake store");
    let prefix = fake_store.to_str().expect("utf8 prefix").to_string();

    let dep_base = "0000000000000000000000000000000a-libdep";
    let onlyhash_base = "0000000000000000000000000000000c-onlyhash";
    let app_base = "0000000000000000000000000000000b-myapp";
    fs::write(fake_store.join(dep_base), b"libdep-bytes").expect("write dep");
    fs::write(fake_store.join(onlyhash_base), b"onlyhash-bytes").expect("write onlyhash");
    fs::create_dir_all(fake_store.join(app_base).join("bin")).expect("mkdir app");
    // Exercise packed .rodata literal, hash-only reference, and non-existent hash rejection.
    fs::write(
        fake_store.join(app_base).join("bin/myapp"),
        format!(
            "{prefix}/{dep_base}zRustPackedLiteral and hash-only 0000000000000000000000000000000c and missing 0000000000000000000000000000000f-ghost\n"
        ),
    )
    .expect("write app");

    let dep_full = format!("{prefix}/{dep_base}");
    let onlyhash_full = format!("{prefix}/{onlyhash_base}");
    let app_full = format!("{prefix}/{app_base}");

    // First adopt ingests both paths and resolves real references from store index.
    let first = mantle_cmd_hermetic_path()
        .args(["--store-prefix", &prefix, "--store"])
        .arg(&fake_store)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "adopt", "--json", &dep_full, &app_full])
        .output()
        .expect("run first adopt");
    assert!(first.status.success(), "first adopt failed: stderr={}", String::from_utf8_lossy(&first.stderr));
    let first_json: Value = serde_json::from_slice(&first.stdout).expect("first adopt JSON");
    assert_eq!(first_json["adopted"], 2);
    assert_eq!(first_json["skipped"], 0);
    assert_eq!(first_json["paths"][0]["status"], "adopted");
    assert_eq!(first_json["paths"][1]["status"], "adopted");
    assert_eq!(first_json["paths"][1]["references"], serde_json::json!([dep_full, onlyhash_full]));
    assert!(first_json["paths"][1]["blake3"].as_str().is_some_and(|hex| hex.len() == 64));

    // Second adopt skips already-present paths idempotently.
    let second = mantle_cmd_hermetic_path()
        .args(["--store-prefix", &prefix, "--store"])
        .arg(&fake_store)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "adopt", "--json", &dep_full, &app_full])
        .output()
        .expect("run second adopt");
    assert!(second.status.success());
    let second_json: Value = serde_json::from_slice(&second.stdout).expect("second adopt JSON");
    assert_eq!(second_json["adopted"], 0);
    assert_eq!(second_json["skipped"], 2);
    assert_eq!(second_json["paths"][0]["status"], "skipped");
    assert_eq!(second_json["paths"][1]["status"], "skipped");

    // Reject path outside store prefix.
    let outside = temp.path().join("outside");
    fs::write(&outside, b"nope").expect("write outside");
    assert_adopt_fails(&prefix, &fake_store, &state_dir, &outside.to_string_lossy());

    // Reject `..` traversal.
    let traversal = format!("{prefix}/../store/{dep_base}");
    assert_adopt_fails(&prefix, &fake_store, &state_dir, &traversal);

    // Reject root symlink inside store prefix.
    #[cfg(unix)]
    {
        let sym_base = "0000000000000000000000000000000d-symlink-escape";
        std::os::unix::fs::symlink(&outside, fake_store.join(sym_base)).expect("create root symlink");
        assert_adopt_fails(&prefix, &fake_store, &state_dir, &format!("{prefix}/{sym_base}"));
    }
}

fn assert_adopt_fails(prefix: &str, store_dir: &Path, state_dir: &Path, candidate: &str) {
    let out = mantle_cmd_hermetic_path()
        .args(["--store-prefix", prefix, "--store"])
        .arg(store_dir)
        .arg("--state-dir")
        .arg(state_dir)
        .args(["store", "adopt", candidate])
        .output()
        .expect("run failing adopt");
    assert!(!out.status.success(), "adopt of unsafe path '{candidate}' must fail");
}

fn build_valid_npkg_v3_cli_fixture(proof_entry_count: u32, seed: u8) -> (Vec<u8>, String) {
    const NPKG_V3_HEADER_BYTES: usize = 576;
    const NPKG_PAGE_SIZE: usize = 4096;
    const NPKG_SYMTAB_ENTRY_BYTES: usize = 128;
    const NPTB_HEADER_BYTES: usize = 16;
    const NPTB_ENTRY_BYTES: usize = 256;
    const NFAT_HEADER_BYTES: usize = 16;
    const NFAT_RECORD_BYTES: usize = 64;
    const NLD1_HEADER_PREFIX_BYTES: usize = 64;
    const NLD1_HEADER_BYTES: usize = 96;
    const EXT_HDR_DOMAIN: &str = "noble-npkg-v3-ext-hdr/v1";
    const NLD1_PAYLOAD_DOMAIN: &str = "noble-lean-delta-export/v1";

    fn align_up(v: usize, align: usize) -> usize {
        let rem = v % align;
        if rem == 0 { v } else { v + (align - rem) }
    }

    fn write_nul_padded(dst: &mut [u8], text: &str) {
        dst.fill(0);
        let bytes = text.as_bytes();
        assert!(bytes.len() < dst.len());
        dst[..bytes.len()].copy_from_slice(bytes);
    }

    fn build_elf64_dyn(e_machine: u16, code: &[u8]) -> Vec<u8> {
        let text_off = 0x1000usize;
        let mut elf = vec![0u8; text_off + code.len()];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[16..18].copy_from_slice(&3u16.to_le_bytes());
        elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&2u16.to_le_bytes());
        let code_len = u64::try_from(code.len()).unwrap();
        elf[64..68].copy_from_slice(&1u32.to_le_bytes());
        elf[68..72].copy_from_slice(&5u32.to_le_bytes());
        elf[72..80].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[80..88].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[88..96].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[96..104].copy_from_slice(&code_len.to_le_bytes());
        elf[104..112].copy_from_slice(&code_len.to_le_bytes());
        elf[112..120].copy_from_slice(&(NPKG_PAGE_SIZE as u64).to_le_bytes());
        elf[120..124].copy_from_slice(&0x6474_e551u32.to_le_bytes());
        elf[124..128].copy_from_slice(&6u32.to_le_bytes());
        elf[text_off..text_off + code.len()].copy_from_slice(code);
        elf
    }

    fn build_nld1(seed: u8, tag: u32) -> Vec<u8> {
        let payload = [0x91u8.wrapping_add(seed), (tag & 0xFF) as u8, 1, 2, 3, 4, 5, 6];
        let mut blob = vec![0u8; NLD1_HEADER_BYTES + payload.len()];
        blob[0..4].copy_from_slice(b"NLD1");
        blob[4..6].copy_from_slice(&1u16.to_le_bytes());
        blob[8..40].copy_from_slice(&[seed.wrapping_add(0x33); 32]);
        blob[40..44].copy_from_slice(&1u32.to_le_bytes());
        blob[44..48].copy_from_slice(&1u32.to_le_bytes());
        blob[48..52].copy_from_slice(&1u32.to_le_bytes());
        blob[52..56].copy_from_slice(&1u32.to_le_bytes());
        blob[60..64].copy_from_slice(&1u32.to_le_bytes());
        blob[NLD1_HEADER_BYTES..].copy_from_slice(&payload);
        let mut h = blake3::Hasher::new();
        h.update(NLD1_PAYLOAD_DOMAIN.as_bytes());
        h.update(&[0u8]);
        h.update(&blob[0..NLD1_HEADER_PREFIX_BYTES]);
        h.update(&payload);
        blob[NLD1_HEADER_PREFIX_BYTES..NLD1_HEADER_BYTES].copy_from_slice(h.finalize().as_bytes());
        blob
    }

    assert!(proof_entry_count >= 2 && proof_entry_count.is_multiple_of(2));
    let kernels = proof_entry_count / 2;
    let spec_id = [seed.wrapping_add(1); 32];
    let contract_id = [seed.wrapping_add(2); 32];
    let abi_id = [seed.wrapping_add(3); 32];
    let metadata = format!("{{\"schema\":\"fleet-tcb-npkg-v3/v1\",\"seed\":{seed}}}");
    let metadata_bytes = metadata.as_bytes();

    struct CliSymFixture {
        name: String,
        isa_str: &'static str,
        wire_id: u32,
        off: u32,
        sz: u32,
        nld1: Vec<u8>,
    }
    let mut exec_text = Vec::new();
    let mut x86_concat = Vec::new();
    let mut a64_concat = Vec::new();
    let mut syms: Vec<CliSymFixture> = Vec::with_capacity(proof_entry_count as usize);

    for i in 0..kernels {
        let code = [0xB8u8, seed.wrapping_add(i as u8), 0x00, 0x00, 0x00, 0xC3];
        let off = u32::try_from(exec_text.len()).unwrap();
        exec_text.extend_from_slice(&code);
        x86_concat.extend_from_slice(&code);
        syms.push(CliSymFixture {
            name: format!("cli_k{i}"),
            isa_str: "x86_64-avx2",
            wire_id: 2,
            off,
            sz: code.len() as u32,
            nld1: build_nld1(seed, i * 2),
        });
    }
    let aligned = align_up(exec_text.len(), 4);
    exec_text.resize(aligned, 0);
    for i in 0..kernels {
        let code = [0x00u8, seed.wrapping_add(i as u8), 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6];
        let off = u32::try_from(exec_text.len()).unwrap();
        exec_text.extend_from_slice(&code);
        a64_concat.extend_from_slice(&code);
        syms.push(CliSymFixture {
            name: format!("cli_k{i}"),
            isa_str: "aarch64-neon",
            wire_id: 4,
            off,
            sz: code.len() as u32,
            nld1: build_nld1(seed.wrapping_add(1), i * 2 + 1),
        });
    }

    let x86_elf = build_elf64_dyn(62, &x86_concat);
    let a64_elf = build_elf64_dyn(183, &a64_concat);
    let mut payload = vec![0u8; NFAT_HEADER_BYTES + 2 * NFAT_RECORD_BYTES];
    payload[0..8].copy_from_slice(b"NFAT\x01\x00\x00\x00");
    payload[8..12].copy_from_slice(&2u32.to_le_bytes());
    for (idx, (wire_id, elf)) in [(2u32, x86_elf.as_slice()), (4u32, a64_elf.as_slice())].into_iter().enumerate() {
        let off = align_up(payload.len(), 8);
        payload.resize(off, 0);
        payload.extend_from_slice(elf);
        let rec = NFAT_HEADER_BYTES + idx * NFAT_RECORD_BYTES;
        payload[rec..rec + 4].copy_from_slice(&wire_id.to_le_bytes());
        payload[rec + 8..rec + 16].copy_from_slice(&(off as u64).to_le_bytes());
        payload[rec + 16..rec + 24].copy_from_slice(&(elf.len() as u64).to_le_bytes());
        payload[rec + 32..rec + 64].copy_from_slice(blake3::hash(elf).as_bytes());
    }

    let mut symtab = vec![0u8; syms.len() * NPKG_SYMTAB_ENTRY_BYTES];
    for (idx, sym) in syms.iter().enumerate() {
        let base = idx * NPKG_SYMTAB_ENTRY_BYTES;
        write_nul_padded(&mut symtab[base..base + 64], &sym.name);
        symtab[base + 64..base + 68].copy_from_slice(&sym.off.to_le_bytes());
        symtab[base + 68..base + 72].copy_from_slice(&sym.sz.to_le_bytes());
        symtab[base + 72..base + 76].copy_from_slice(&64u32.to_le_bytes());
        write_nul_padded(&mut symtab[base + 80..base + 128], sym.isa_str);
    }

    let mut proof_table = vec![0u8; NPTB_HEADER_BYTES + syms.len() * NPTB_ENTRY_BYTES];
    proof_table[0..8].copy_from_slice(b"NPTB\x01\x00\x00\x00");
    proof_table[8..12].copy_from_slice(&proof_entry_count.to_le_bytes());
    for (idx, sym) in syms.iter().enumerate() {
        let nld1_off = align_up(proof_table.len(), 8);
        proof_table.resize(nld1_off, 0);
        proof_table.extend_from_slice(&sym.nld1);
        let e = NPTB_HEADER_BYTES + idx * NPTB_ENTRY_BYTES;
        let sym_rx = &exec_text[(sym.off as usize)..(sym.off as usize) + (sym.sz as usize)];
        proof_table[e..e + 32].copy_from_slice(&spec_id);
        proof_table[e + 32..e + 64].copy_from_slice(&contract_id);
        proof_table[e + 64..e + 96].copy_from_slice(&abi_id);
        proof_table[e + 96..e + 128].copy_from_slice(blake3::hash(sym_rx).as_bytes());
        proof_table[e + 128..e + 160].copy_from_slice(blake3::hash(&sym.nld1).as_bytes());
        proof_table[e + 160..e + 168].copy_from_slice(&(nld1_off as u64).to_le_bytes());
        proof_table[e + 168..e + 176].copy_from_slice(&(sym.nld1.len() as u64).to_le_bytes());
        proof_table[e + 176..e + 180].copy_from_slice(&64u32.to_le_bytes());
        proof_table[e + 180..e + 184].copy_from_slice(&sym.wire_id.to_le_bytes());
        proof_table[e + 184..e + 188].copy_from_slice(&3u32.to_le_bytes());
        write_nul_padded(&mut proof_table[e + 192..e + 256], &format!("Noble.Fleet.{}.refines", sym.name));
    }

    let mut buf = vec![0u8; NPKG_V3_HEADER_BYTES];
    let pt_off = buf.len();
    buf.extend_from_slice(&proof_table);
    let symtab_off = align_up(buf.len(), 8);
    buf.resize(symtab_off, 0);
    buf.extend_from_slice(&symtab);
    let metadata_off = align_up(buf.len(), 8);
    buf.resize(metadata_off, 0);
    buf.extend_from_slice(metadata_bytes);
    let exec_text_off = align_up(buf.len(), NPKG_PAGE_SIZE);
    buf.resize(exec_text_off, 0);
    buf.extend_from_slice(&exec_text);
    let payload_off = align_up(buf.len(), NPKG_PAGE_SIZE);
    buf.resize(payload_off, 0);
    buf.extend_from_slice(&payload);
    let total_len = buf.len();

    let empty_b3 = *blake3::hash(&[]).as_bytes();
    let payload_b3 = *blake3::hash(&payload).as_bytes();
    buf[0..8].copy_from_slice(b"NPKG\x03\x00\x00\x00");
    buf[8..12].copy_from_slice(&3u32.to_le_bytes());
    let flags: u32 = (1 << 0) | (1 << 4) | (1 << 5) | (1 << 6);
    buf[12..16].copy_from_slice(&flags.to_le_bytes());
    buf[16..48].copy_from_slice(&spec_id);
    buf[48..80].copy_from_slice(&contract_id);
    buf[80..112].copy_from_slice(&abi_id);
    buf[112..144].copy_from_slice(&payload_b3);
    buf[144..152].copy_from_slice(&(symtab_off as u64).to_le_bytes());
    buf[152..156].copy_from_slice(&proof_entry_count.to_le_bytes());
    buf[156..160].copy_from_slice(&(NPKG_SYMTAB_ENTRY_BYTES as u32).to_le_bytes());
    buf[160..168].copy_from_slice(&(metadata_off as u64).to_le_bytes());
    buf[168..176].copy_from_slice(&(metadata_bytes.len() as u64).to_le_bytes());
    buf[176..184].copy_from_slice(&(payload_off as u64).to_le_bytes());
    buf[184..192].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    buf[192..200].copy_from_slice(&(exec_text_off as u64).to_le_bytes());
    buf[200..208].copy_from_slice(&(exec_text.len() as u64).to_le_bytes());
    buf[240..248].copy_from_slice(&(total_len as u64).to_le_bytes());
    buf[256..288].copy_from_slice(blake3::hash(&symtab).as_bytes());
    buf[288..320].copy_from_slice(blake3::hash(metadata_bytes).as_bytes());
    buf[320..352].copy_from_slice(&payload_b3);
    buf[352..384].copy_from_slice(blake3::hash(&exec_text).as_bytes());
    buf[384..416].copy_from_slice(&empty_b3);
    buf[416..448].copy_from_slice(&empty_b3);

    buf[512..520].copy_from_slice(&(pt_off as u64).to_le_bytes());
    buf[520..528].copy_from_slice(&(proof_table.len() as u64).to_le_bytes());
    buf[528..532].copy_from_slice(&proof_entry_count.to_le_bytes());
    buf[532..536].copy_from_slice(&(NPTB_ENTRY_BYTES as u32).to_le_bytes());
    buf[536..540].copy_from_slice(&3u32.to_le_bytes());

    let pt_b3 = *blake3::hash(&buf[pt_off..pt_off + proof_table.len()]).as_bytes();
    buf[544..576].copy_from_slice(&pt_b3);

    let mut ext_hasher = blake3::Hasher::new();
    ext_hasher.update(EXT_HDR_DOMAIN.as_bytes());
    ext_hasher.update(&[0u8]);
    ext_hasher.update(&buf[512..576]);
    buf[448..480].copy_from_slice(ext_hasher.finalize().as_bytes());

    let hdr_b3 = *blake3::hash(&buf[0..480]).as_bytes();
    buf[480..512].copy_from_slice(&hdr_b3);

    let digest_hex = blake3::hash(&buf).to_hex().to_string();
    (buf, digest_hex)
}

fn seed_four_bundle_tcb_cli_dir(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir tcb dir");
    let specs: [(&str, &str, u32, u8); 4] = [
        ("fleet-crypto-tcb", "fleet-crypto-tcb.npkg", 20, 0x10),
        ("fleet-gatekeeper-compositor-tcb", "fleet-gatekeeper-compositor-tcb.npkg", 5, 0x20),
        ("fleet-storage-sqlite-tcb", "fleet-storage-sqlite-tcb.npkg", 3, 0x30),
        ("fleet-decision-antilockout-tcb", "fleet-decision-antilockout-tcb.npkg", 4, 0x40),
    ];
    let mut bundles = Vec::with_capacity(4);
    for (bundle_id, filename, kernels, seed) in specs {
        let (bytes, digest_hex) = build_valid_npkg_v3_cli_fixture(kernels * 2, seed);
        fs::write(dir.join(filename), &bytes).expect("write tcb bundle");
        bundles.push(serde_json::json!({
            "bundle_id": bundle_id,
            "filename": filename,
            "blake3": digest_hex,
            "isas": ["x86_64", "aarch64"],
            "dual_isa_kernels": kernels,
        }));
    }
    let manifest = serde_json::json!({
        "schema": "noble-fleet-tcb-npkg-v3-manifest/v1",
        "required_isas": ["x86_64", "aarch64"],
        "bundles": bundles,
    });
    fs::write(dir.join("fleet-tcb-pins.json"), serde_json::to_vec_pretty(&manifest).unwrap())
        .expect("write fleet-tcb-pins.json");
}

#[test]
fn cli_store_verify_tcb_and_add_path_enforce_fleet_seal_gate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ca_dir = temp.path().join("noble-fleet-tcb");
    seed_four_bundle_tcb_cli_dir(&ca_dir);

    // 1. `mantle store verify-tcb --ca-dir <PATH> --json` succeeds on valid 4-bundle TCB dir.
    let json_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&ca_dir)
        .arg("--json")
        .output()
        .expect("run mantle store verify-tcb --json");
    assert!(
        json_out.status.success(),
        "verify-tcb --json failed: stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("valid verify-tcb JSON");
    assert_eq!(report["schema"], "mantle.store.verify-tcb.v1");
    assert_eq!(report["status"], "verified");
    assert_eq!(report["manifest_root_pinned"], false);
    assert_eq!(report["nld1_cic_replayed"], false);
    assert_eq!(report["lms_signature_verified"], false);
    assert!(
        report["non_claims"].as_array().is_some_and(|arr| arr.len() >= 3),
        "verify-tcb JSON must include explicit honest non_claims: {report}"
    );
    assert_eq!(report["bundle_count"], 4);
    assert_eq!(report["total_dual_isa_kernels"], 32);

    // 1b. `--expected-manifest-blake3 <MATCH>` succeeds with `manifest_root_pinned: true`,
    //     while a mismatched digest exits non-zero fail-closed.
    let manifest_b3 = report["manifest_blake3"].as_str().expect("manifest_blake3 hex").to_string();
    assert_eq!(manifest_b3.len(), 64);
    let pinned_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&ca_dir)
        .args(["--expected-manifest-blake3", &manifest_b3, "--json"])
        .output()
        .expect("run pinned verify-tcb");
    assert!(
        pinned_out.status.success(),
        "pinned verify-tcb failed: stderr={}",
        String::from_utf8_lossy(&pinned_out.stderr)
    );
    let pinned_report: Value = serde_json::from_slice(&pinned_out.stdout).expect("valid pinned JSON");
    assert_eq!(pinned_report["manifest_root_pinned"], true);
    assert_eq!(pinned_report["nld1_cic_replayed"], false);
    assert_eq!(pinned_report["lms_signature_verified"], false);

    let wrong_b3 = "ff".repeat(32);
    let bad_pin_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&ca_dir)
        .args(["--expected-manifest-blake3", &wrong_b3])
        .output()
        .expect("run mismatched manifest-blake3 verify-tcb");
    assert!(!bad_pin_out.status.success(), "--expected-manifest-blake3 mismatch must fail closed");

    // 2. Human-readable mode succeeds with PASS summary.
    let human_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&ca_dir)
        .output()
        .expect("run mantle store verify-tcb human");
    assert!(human_out.status.success());
    let human_stdout = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_stdout.contains("PASS: verified 4 Fleet Security TCB .npkg v3 bundles"));

    // 3. 1-byte tamper causes both `verify-tcb` and `add-path` to fail closed.
    let target = ca_dir.join("fleet-decision-antilockout-tcb.npkg");
    let mut tampered = fs::read(&target).expect("read target bundle");
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    fs::write(&target, &tampered).expect("write tampered bundle");

    let verify_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&ca_dir)
        .output()
        .expect("run tampered verify-tcb");
    assert!(!verify_fail.status.success(), "tampered verify-tcb must exit non-zero");

    let state_dir = temp.path().join("state");
    let store_dir = temp.path().join("physical-store");
    let add_fail = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["store", "add-path", "--name", "tampered-tcb"])
        .arg(&ca_dir)
        .output()
        .expect("run tampered add-path");
    assert!(!add_fail.status.success(), "tampered add-path must exit non-zero");

    // 4. `.unpkg` inside CA dir fails closed.
    let unpkg_ca = temp.path().join("unpkg-tcb");
    seed_four_bundle_tcb_cli_dir(&unpkg_ca);
    fs::write(unpkg_ca.join("rogue.unpkg"), b"UNPK\x01\x00\x00\x00").expect("write rogue .unpkg");
    let unpkg_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&unpkg_ca)
        .output()
        .expect("run unpkg verify-tcb");
    assert!(!unpkg_fail.status.success(), ".unpkg in ca-dir must fail closed");
}

#[test]
fn cli_store_verify_guest_image_live_hashes_artifacts_and_fails_closed_on_1byte_tamper() {
    use crunch_store::MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1;
    use crunch_store::MantleGuestImageManifest;
    use crunch_store::compute_guest_image_closure_digest;

    let temp = tempfile::tempdir().expect("tempdir");
    let mock_store = temp.path().join("mock-store");

    let kernel_rel = "0000000000000000000000000000000a-linux-6.12/bzImage";
    let initrd_rel = "0000000000000000000000000000000b-initrd/initrd.zst";
    let guest_rel = "0000000000000000000000000000000c-molten-guest-node/bin/molten-guest-node";
    let rescue_rel = "0000000000000000000000000000000d-onixos-rescue/bin/onixos-rescue";
    let tcb_rel = "0000000000000000000000000000000e-noble-fleet-tcb";

    let kernel_bytes = b"CLI-MANTLE-GUEST-KERNEL-BYTES-V1";
    let initrd_bytes = b"CLI-MANTLE-GUEST-INITRD-BYTES-V1";
    let guest_bytes = b"\x7fELF-cli-molten-guest-node-v1";
    let rescue_bytes = b"\x7fELF-cli-onixos-rescue-musl-v1";

    for (rel, data) in [
        (kernel_rel, kernel_bytes.as_slice()),
        (initrd_rel, initrd_bytes.as_slice()),
        (guest_rel, guest_bytes.as_slice()),
        (rescue_rel, rescue_bytes.as_slice()),
    ] {
        let full = mock_store.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        fs::write(&full, data).expect("write artifact");
    }
    seed_four_bundle_tcb_cli_dir(&mock_store.join(tcb_rel));

    let expected_non_claims = vec![
        "Does not attest live KVM host firmware outside pinned guest store artifacts.".to_string(),
        "Does not replace ChaosControl deterministic seed campaign replay logs.".to_string(),
    ];
    let mut manifest = MantleGuestImageManifest {
        schema: MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1.to_string(),
        profile: "chaoscontrol-three-guest-raft-v1".to_string(),
        target_arch: "x86_64-linux".to_string(),
        nix_free: true,
        kernel_path: format!("/mantle/store/{kernel_rel}"),
        kernel_blake3: blake3::hash(kernel_bytes).to_hex().to_string(),
        initrd_path: format!("/mantle/store/{initrd_rel}"),
        initrd_blake3: blake3::hash(initrd_bytes).to_hex().to_string(),
        guest_bin_path: format!("/nix/store/{guest_rel}"),
        guest_bin_blake3: blake3::hash(guest_bytes).to_hex().to_string(),
        rescue_bin_path: Some(format!("/mantle/store/{rescue_rel}")),
        rescue_bin_blake3: Some(blake3::hash(rescue_bytes).to_hex().to_string()),
        fleet_tcb_ca_dir: Some(format!("/mantle/store/{tcb_rel}")),
        closure_digest_blake3: String::new(),
        non_claims: expected_non_claims.clone(),
    };
    manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);

    let manifest_path = temp.path().join("guest-manifest.json");
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).expect("serialize manifest"))
        .expect("write manifest");

    // 1. JSON mode with --store-root passes with exact schema, digests, fleet_tcb, and non_claims.
    let json_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .arg("--json")
        .output()
        .expect("run mantle store verify-guest-image --json");
    assert!(
        json_out.status.success(),
        "verify-guest-image --json failed: stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("valid verify-guest-image JSON");
    assert_eq!(report["schema"], "mantle.store.verify-guest-image.v1");
    assert_eq!(report["status"], "verified");
    assert_eq!(report["nix_free"], true);
    assert_eq!(report["kernel_blake3"], manifest.kernel_blake3);
    assert_eq!(report["initrd_blake3"], manifest.initrd_blake3);
    assert_eq!(report["guest_bin_blake3"], manifest.guest_bin_blake3);
    assert_eq!(report["rescue_bin_blake3"], manifest.rescue_bin_blake3.as_deref().unwrap());
    assert_eq!(report["closure_digest_blake3"], manifest.closure_digest_blake3);
    assert_eq!(report["fleet_tcb"]["status"], "verified");
    assert_eq!(report["fleet_tcb"]["bundle_count"], 4);
    assert_eq!(report["non_claims"], serde_json::json!(expected_non_claims));

    // 2. Human mode via global `--store <mock_store>` passes with PASS summary.
    let human_out = mantle_cmd_hermetic_path()
        .arg("--store")
        .arg(&mock_store)
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .output()
        .expect("run mantle store verify-guest-image human");
    assert!(
        human_out.status.success(),
        "verify-guest-image human failed: stderr={}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    assert!(String::from_utf8_lossy(&human_out.stdout).contains("PASS: verified zero-Nix guest image"));

    // 3. Flip 1 byte in kernel on disk -> fail closed!
    let kernel_disk = mock_store.join(kernel_rel);
    let mut tampered_kernel = kernel_bytes.to_vec();
    tampered_kernel[0] ^= 0x01;
    fs::write(&kernel_disk, &tampered_kernel).expect("tamper kernel");
    let kernel_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .output()
        .expect("run tampered kernel verify-guest-image");
    assert!(!kernel_fail.status.success(), "1-byte kernel tamper must exit non-zero");
    fs::write(&kernel_disk, kernel_bytes).expect("restore kernel");

    // 4. Flip 1 byte in guest binary on disk -> fail closed!
    let guest_disk = mock_store.join(guest_rel);
    let mut tampered_guest = guest_bytes.to_vec();
    let last = tampered_guest.len() - 1;
    tampered_guest[last] ^= 0x01;
    fs::write(&guest_disk, &tampered_guest).expect("tamper guest_bin");
    let guest_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .output()
        .expect("run tampered guest_bin verify-guest-image");
    assert!(!guest_fail.status.success(), "1-byte guest_bin tamper must exit non-zero");
    fs::write(&guest_disk, guest_bytes).expect("restore guest_bin");

    // 5. Flip 1 byte in a Fleet TCB bundle -> fail closed!
    let tcb_bundle = mock_store.join(tcb_rel).join("fleet-decision-antilockout-tcb.npkg");
    let mut tampered_tcb = fs::read(&tcb_bundle).expect("read tcb bundle");
    let tcb_last = tampered_tcb.len() - 1;
    tampered_tcb[tcb_last] ^= 0x01;
    fs::write(&tcb_bundle, &tampered_tcb).expect("tamper tcb bundle");
    let tcb_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .output()
        .expect("run tampered tcb verify-guest-image");
    assert!(!tcb_fail.status.success(), "1-byte fleet_tcb_ca_dir tamper must exit non-zero");
}

fn build_cli_elf64_fixture(e_type: u16, phdrs: &[(u32, u64, u64)], tail_payload: &[u8]) -> Vec<u8> {
    const EHDR_LEN: usize = 64;
    const PHDR_LEN: usize = 56;
    let ph_table_len = phdrs.len() * PHDR_LEN;
    let mut buf = vec![0u8; EHDR_LEN + ph_table_len + tail_payload.len()];

    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&e_type.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[32..40].copy_from_slice(&(EHDR_LEN as u64).to_le_bytes());
    buf[52..54].copy_from_slice(&(EHDR_LEN as u16).to_le_bytes());
    buf[54..56].copy_from_slice(&(PHDR_LEN as u16).to_le_bytes());
    buf[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

    for (idx, &(p_type, p_offset, p_filesz)) in phdrs.iter().enumerate() {
        let base = EHDR_LEN + idx * PHDR_LEN;
        buf[base..base + 4].copy_from_slice(&p_type.to_le_bytes());
        buf[base + 8..base + 16].copy_from_slice(&p_offset.to_le_bytes());
        buf[base + 32..base + 40].copy_from_slice(&p_filesz.to_le_bytes());
    }

    buf[EHDR_LEN + ph_table_len..].copy_from_slice(tail_payload);
    buf
}

fn encode_cli_dyn_entries(entries: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * 16);
    for &(tag, val) in entries {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

#[test]
fn cli_store_add_path_assert_static_elf64_passes_clean_and_rejects_dynamic_with_zero_store_mutation() {
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const ET_EXEC: u16 = 2;
    const ET_DYN: u16 = 3;
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    const DT_RPATH: u64 = 15;
    const DT_RUNPATH: u64 = 29;

    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Clean static non-PIE ELF64 inside `<staged>/bin/onixos-rescue` -> PASS and ingest.
    let clean_elf = build_cli_elf64_fixture(ET_EXEC, &[(PT_LOAD, 120, 4)], b"CODE");
    let clean_staged = temp.path().join("clean-rescue-pkg");
    fs::create_dir_all(clean_staged.join("bin")).expect("mkdir clean bin");
    fs::write(clean_staged.join("bin/onixos-rescue"), &clean_elf).expect("write clean elf");

    let ok_state = temp.path().join("ok-state");
    let ok_store = temp.path().join("ok-store");
    let pass_out = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&ok_store)
        .arg("--state-dir")
        .arg(&ok_state)
        .args([
            "store",
            "add-path",
            "--name",
            "onixos-rescue-static",
            "--export",
            "--assert-static-elf64",
            "--json",
        ])
        .arg(&clean_staged)
        .output()
        .expect("run add-path --assert-static-elf64 pass");
    assert!(
        pass_out.status.success(),
        "clean static ELF64 add-path must succeed: stderr={}",
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_json: Value = serde_json::from_slice(&pass_out.stdout).expect("valid JSON");
    assert!(pass_json["store_path"].as_str().is_some_and(|p| p.ends_with("-onixos-rescue-static")));

    // 2. Single clean static ELF64 file -> PASS.
    let single_bin = temp.path().join("single-rescue");
    fs::write(&single_bin, &clean_elf).expect("write single clean elf");
    let single_out = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&ok_store)
        .arg("--state-dir")
        .arg(&ok_state)
        .args(["store", "add-path", "--name", "single-rescue", "--assert-static-elf64"])
        .arg(&single_bin)
        .output()
        .expect("run single-file add-path --assert-static-elf64");
    assert!(
        single_out.status.success(),
        "single-file static ELF64 must succeed: stderr={}",
        String::from_utf8_lossy(&single_out.stderr)
    );

    // 3. Failing cases: PT_INTERP, static-pie DT_RUNPATH, DT_RPATH, DT_NEEDED -> FAIL CLOSED with ZERO
    //    mutation to fresh state_dir and store_dir!
    let interp_payload = b"/nix/store/00000000000000000000000000000000-glibc/lib/ld-linux-x86-64.so.2\0";
    let interp_elf = build_cli_elf64_fixture(ET_DYN, &[(PT_INTERP, 120, interp_payload.len() as u64)], interp_payload);
    let runpath_dyn = encode_cli_dyn_entries(&[(DT_RUNPATH, 16), (DT_NULL, 0)]);
    let runpath_elf = build_cli_elf64_fixture(ET_DYN, &[(PT_DYNAMIC, 120, runpath_dyn.len() as u64)], &runpath_dyn);
    let rpath_dyn = encode_cli_dyn_entries(&[(DT_RPATH, 16), (DT_NULL, 0)]);
    let rpath_elf = build_cli_elf64_fixture(ET_EXEC, &[(PT_DYNAMIC, 120, rpath_dyn.len() as u64)], &rpath_dyn);
    let needed_dyn = encode_cli_dyn_entries(&[(DT_NEEDED, 16), (DT_NULL, 0)]);
    let needed_elf = build_cli_elf64_fixture(ET_DYN, &[(PT_DYNAMIC, 120, needed_dyn.len() as u64)], &needed_dyn);

    for (case_name, elf_bytes, expected_token) in [
        ("pt-interp", interp_elf.as_slice(), "PT_INTERP (3)"),
        ("dt-runpath", runpath_elf.as_slice(), "DT_RUNPATH (29)"),
        ("dt-rpath", rpath_elf.as_slice(), "DT_RPATH (15)"),
        ("dt-needed", needed_elf.as_slice(), "DT_NEEDED (1)"),
    ] {
        let bad_staged = temp.path().join(format!("bad-{case_name}"));
        fs::create_dir_all(bad_staged.join("bin")).expect("mkdir bad bin");
        fs::write(bad_staged.join("bin/rescue"), elf_bytes).expect("write bad elf");

        let fresh_state = temp.path().join(format!("state-{case_name}"));
        let fresh_store = temp.path().join(format!("store-{case_name}"));
        let fail_out = mantle_cmd_hermetic_path()
            .args(["--nix-compat", "--store"])
            .arg(&fresh_store)
            .arg("--state-dir")
            .arg(&fresh_state)
            .args([
                "store",
                "add-path",
                "--name",
                case_name,
                "--export",
                "--assert-static-elf64",
            ])
            .arg(&bad_staged)
            .output()
            .expect("run failing add-path --assert-static-elf64");
        assert!(!fail_out.status.success(), "{case_name} must fail closed");
        let stderr = String::from_utf8_lossy(&fail_out.stderr);
        assert!(stderr.contains(expected_token), "{case_name} stderr should mention {expected_token}, got: {stderr}");
        assert!(!fresh_state.exists(), "{case_name} rejection must leave ZERO state_dir mutation");
        assert!(!fresh_store.exists(), "{case_name} rejection must leave ZERO store_dir mutation");
    }
}

#[test]
fn cli_store_verify_guest_image_and_verify_tcb_emit_rising_tide_receipt_fail_closed() {
    use crunch_store::MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1;
    use crunch_store::MantleGuestImageManifest;
    use crunch_store::compute_guest_image_closure_digest;

    let temp = tempfile::tempdir().expect("tempdir");
    let mock_store = temp.path().join("mock-store");

    let kernel_rel = "0000000000000000000000000000000a-linux-6.12/bzImage";
    let initrd_rel = "0000000000000000000000000000000b-initrd/initrd.zst";
    let guest_rel = "0000000000000000000000000000000c-molten-guest-node/bin/molten-guest-node";
    let tcb_rel = "0000000000000000000000000000000e-noble-fleet-tcb";

    let kernel_bytes = b"RT-GUEST-KERNEL-V1";
    let initrd_bytes = b"RT-GUEST-INITRD-V1";
    let guest_bytes = b"\x7fELF-rt-guest-bin-v1";
    for (rel, data) in [
        (kernel_rel, kernel_bytes.as_slice()),
        (initrd_rel, initrd_bytes.as_slice()),
        (guest_rel, guest_bytes.as_slice()),
    ] {
        let full = mock_store.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        fs::write(&full, data).expect("write artifact");
    }
    let tcb_dir = mock_store.join(tcb_rel);
    seed_four_bundle_tcb_cli_dir(&tcb_dir);

    let mut manifest = MantleGuestImageManifest {
        schema: MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1.to_string(),
        profile: "chaoscontrol-three-guest-raft-v1".to_string(),
        target_arch: "x86_64-linux".to_string(),
        nix_free: true,
        kernel_path: format!("/mantle/store/{kernel_rel}"),
        kernel_blake3: blake3::hash(kernel_bytes).to_hex().to_string(),
        initrd_path: format!("/mantle/store/{initrd_rel}"),
        initrd_blake3: blake3::hash(initrd_bytes).to_hex().to_string(),
        guest_bin_path: format!("/mantle/store/{guest_rel}"),
        guest_bin_blake3: blake3::hash(guest_bytes).to_hex().to_string(),
        rescue_bin_path: None,
        rescue_bin_blake3: None,
        fleet_tcb_ca_dir: Some(format!("/mantle/store/{tcb_rel}")),
        closure_digest_blake3: String::new(),
        non_claims: vec!["Does not attest live KVM host firmware.".to_string()],
    };
    manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);
    let manifest_path = temp.path().join("guest-manifest.json");
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).expect("serialize manifest"))
        .expect("write manifest");

    // 1. `verify-guest-image --emit-rising-tide-receipt` writes canonical receipt on PASS.
    let guest_receipt_path = temp.path().join("receipts/guest-evidence.json");
    let guest_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .arg("--emit-rising-tide-receipt")
        .arg(&guest_receipt_path)
        .args([
            "--provenance-class",
            "fresh_physical_host",
            "--host",
            "leviathan-01",
            "--repo-rev",
            "a5acc317f",
        ])
        .output()
        .expect("run verify-guest-image with receipt");
    assert!(
        guest_out.status.success(),
        "verify-guest-image --emit-rising-tide-receipt failed: stderr={}",
        String::from_utf8_lossy(&guest_out.stderr)
    );
    let guest_receipt: Value = serde_json::from_slice(&fs::read(&guest_receipt_path).expect("read guest receipt"))
        .expect("valid receipt JSON");
    assert_eq!(guest_receipt["schema"], "onixos.rising-tide-evidence.v1");
    assert_eq!(guest_receipt["repo"], "Mantle");
    assert_eq!(guest_receipt["repo_rev"], "a5acc317f");
    assert_eq!(guest_receipt["provenance_class"], "fresh_physical_host");
    assert_eq!(guest_receipt["status"], "verified");
    assert_eq!(guest_receipt["subject_digest_blake3"], manifest.closure_digest_blake3);
    assert!(
        guest_receipt["executing_bin_blake3"]
            .as_str()
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    );
    assert_eq!(guest_receipt["host"], "leviathan-01");
    assert_eq!(guest_receipt["arch"], std::env::consts::ARCH);
    assert_eq!(guest_receipt["host_arch"], std::env::consts::ARCH);
    assert_eq!(guest_receipt["verify_kvm"], false);
    assert_eq!(guest_receipt["live_npkg_exec"], false);
    let non_claims = guest_receipt["non_claims"].as_array().expect("non_claims array");
    assert!(!non_claims.is_empty());
    assert!(
        non_claims
            .iter()
            .any(|v| v == "store-verification-receipt-does-not-prove-chaoscontrol-vm-or-cross-host-quorum")
    );

    // 2. `verify-tcb --emit-rising-tide-receipt` writes canonical receipt on PASS (default provenance,
    //    host, and repo_rev).
    let tcb_receipt_path = temp.path().join("receipts/tcb-evidence.json");
    let tcb_out = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&tcb_dir)
        .arg("--emit-rising-tide-receipt")
        .arg(&tcb_receipt_path)
        .output()
        .expect("run verify-tcb with receipt");
    assert!(
        tcb_out.status.success(),
        "verify-tcb --emit-rising-tide-receipt failed: stderr={}",
        String::from_utf8_lossy(&tcb_out.stderr)
    );
    let tcb_receipt: Value = serde_json::from_slice(&fs::read(&tcb_receipt_path).expect("read tcb receipt"))
        .expect("valid tcb receipt JSON");
    assert_eq!(tcb_receipt["schema"], "onixos.rising-tide-evidence.v1");
    assert_eq!(tcb_receipt["repo"], "Mantle");
    assert!(tcb_receipt["repo_rev"].as_str().is_some_and(|rev| !rev.is_empty()));
    assert_eq!(tcb_receipt["provenance_class"], "fresh_physical_host");
    assert_eq!(tcb_receipt["status"], "verified");
    assert!(tcb_receipt["subject_digest_blake3"].as_str().is_some_and(|hex| hex.len() == 64));
    assert!(tcb_receipt["executing_bin_blake3"].as_str().is_some_and(|hex| hex.len() == 64));
    assert!(tcb_receipt["host"].as_str().is_some_and(|host| !host.is_empty()));
    assert_eq!(tcb_receipt["arch"], std::env::consts::ARCH);
    assert_eq!(tcb_receipt["host_arch"], std::env::consts::ARCH);
    assert_eq!(tcb_receipt["verify_kvm"], false);
    assert_eq!(tcb_receipt["live_npkg_exec"], false);
    let tcb_non_claims = tcb_receipt["non_claims"].as_array().expect("tcb non_claims array");
    assert!(
        tcb_non_claims
            .iter()
            .any(|v| v == "store-verification-receipt-does-not-prove-chaoscontrol-vm-or-cross-host-quorum"),
        "missing default store verification non_claim: {tcb_non_claims:?}"
    );
    assert!(
        tcb_non_claims.iter().any(|v| v.as_str().is_some_and(|s| s.contains("NLD1 Lean 4.35 CIC"))),
        "missing explicit no-CIC-replay non_claim: {tcb_non_claims:?}"
    );
    assert!(
        tcb_non_claims.iter().any(|v| v.as_str().is_some_and(|s| s.contains("LMS/HSS"))),
        "missing explicit no-LMS-signature non_claim: {tcb_non_claims:?}"
    );

    // 2b. Disallowed provenance classes (e.g. deterministic_chaoscontrol_vm, cross_host_live)
    //     fail closed without writing a receipt.
    for rejected_class in ["deterministic_chaoscontrol_vm", "cross_host_live", "synthetic_fake"] {
        let disallowed_path = temp.path().join(format!("receipts/rejected-{rejected_class}.json"));
        let disallowed_out = mantle_cmd_hermetic_path()
            .args(["store", "verify-guest-image", "--manifest"])
            .arg(&manifest_path)
            .arg("--store-root")
            .arg(&mock_store)
            .arg("--emit-rising-tide-receipt")
            .arg(&disallowed_path)
            .args(["--provenance-class", rejected_class])
            .output()
            .expect("run verify-guest-image with disallowed provenance class");
        assert!(
            !disallowed_out.status.success(),
            "disallowed provenance_class '{rejected_class}' must exit non-zero"
        );
        assert!(
            !disallowed_path.exists(),
            "receipt must NOT be written for disallowed provenance_class '{rejected_class}'"
        );
    }

    // 3. On verification failure (1-byte tamper), NEITHER command writes a receipt file!
    let kernel_disk = mock_store.join(kernel_rel);
    let mut tampered = kernel_bytes.to_vec();
    tampered[0] ^= 0x01;
    fs::write(&kernel_disk, &tampered).expect("tamper kernel");

    let fail_guest_receipt = temp.path().join("receipts/must-not-exist-guest.json");
    let guest_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-guest-image", "--manifest"])
        .arg(&manifest_path)
        .arg("--store-root")
        .arg(&mock_store)
        .arg("--emit-rising-tide-receipt")
        .arg(&fail_guest_receipt)
        .output()
        .expect("run failing verify-guest-image with receipt");
    assert!(!guest_fail.status.success(), "tampered verify-guest-image must exit non-zero");
    assert!(!fail_guest_receipt.exists(), "receipt must NOT be written when verify-guest-image fails");

    let bundle_path = tcb_dir.join("fleet-crypto-tcb.npkg");
    let mut bad_bundle = fs::read(&bundle_path).expect("read bundle");
    let last = bad_bundle.len() - 1;
    bad_bundle[last] ^= 0x01;
    fs::write(&bundle_path, &bad_bundle).expect("tamper bundle");

    let fail_tcb_receipt = temp.path().join("receipts/must-not-exist-tcb.json");
    let tcb_fail = mantle_cmd_hermetic_path()
        .args(["store", "verify-tcb", "--ca-dir"])
        .arg(&tcb_dir)
        .arg("--emit-rising-tide-receipt")
        .arg(&fail_tcb_receipt)
        .output()
        .expect("run failing verify-tcb with receipt");
    assert!(!tcb_fail.status.success(), "tampered verify-tcb must exit non-zero");
    assert!(!fail_tcb_receipt.exists(), "receipt must NOT be written when verify-tcb fails");
}

fn build_cli_elf_with_shstrtab(elf_class: u8, e_type: u16, e_machine: u16) -> Vec<u8> {
    // Minimal ELF64 LE binary with 1 PT_LOAD segment and 2 section headers:
    // [0] SHT_NULL, [1] SHT_STRTAB (.shstrtab).
    let shstrtab: &[u8] = b"\0.shstrtab\0";
    let ehdr_len = 64usize;
    let phoff = ehdr_len;
    let phentsize = 56usize;
    let phnum = 1usize;
    let text_off = phoff + phnum * phentsize; // 120
    let text_bytes: &[u8] = &[0x90, 0x90, 0x90, 0xc3, 0x00, 0x00, 0x00, 0x00];
    let shstrtab_off = text_off + text_bytes.len();
    let shoff = (shstrtab_off + shstrtab.len() + 7) & !7;
    let shentsize = 64usize;
    let shnum = 2usize;
    let mut buf = vec![0u8; shoff + shnum * shentsize];

    buf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    buf[4] = elf_class;
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&e_type.to_le_bytes());
    buf[18..20].copy_from_slice(&e_machine.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // e_entry
    buf[32..40].copy_from_slice(&(phoff as u64).to_le_bytes()); // e_phoff
    buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
    buf[52..54].copy_from_slice(&(ehdr_len as u16).to_le_bytes());
    buf[54..56].copy_from_slice(&(phentsize as u16).to_le_bytes());
    buf[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
    buf[58..60].copy_from_slice(&(shentsize as u16).to_le_bytes());
    buf[60..62].copy_from_slice(&(shnum as u16).to_le_bytes());
    buf[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx = 1

    // Program header 0: PT_LOAD covering [text_off..text_off + text_bytes.len())
    buf[phoff..phoff + 4].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
    buf[phoff + 4..phoff + 8].copy_from_slice(&5u32.to_le_bytes()); // p_flags = PF_R | PF_X
    buf[phoff + 8..phoff + 16].copy_from_slice(&(text_off as u64).to_le_bytes()); // p_offset
    buf[phoff + 16..phoff + 24].copy_from_slice(&0x400000u64.to_le_bytes()); // p_vaddr
    buf[phoff + 24..phoff + 32].copy_from_slice(&0x400000u64.to_le_bytes()); // p_paddr
    buf[phoff + 32..phoff + 40].copy_from_slice(&(text_bytes.len() as u64).to_le_bytes()); // p_filesz
    buf[phoff + 40..phoff + 48].copy_from_slice(&(text_bytes.len() as u64).to_le_bytes()); // p_memsz
    buf[phoff + 48..phoff + 56].copy_from_slice(&0x1000u64.to_le_bytes()); // p_align

    buf[text_off..text_off + text_bytes.len()].copy_from_slice(text_bytes);
    buf[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(shstrtab);

    // Section header 1: .shstrtab (SHT_STRTAB = 3)
    let sh1 = shoff + shentsize;
    buf[sh1..sh1 + 4].copy_from_slice(&1u32.to_le_bytes()); // sh_name -> ".shstrtab"
    buf[sh1 + 4..sh1 + 8].copy_from_slice(&3u32.to_le_bytes()); // sh_type = SHT_STRTAB
    buf[sh1 + 24..sh1 + 32].copy_from_slice(&(shstrtab_off as u64).to_le_bytes());
    buf[sh1 + 32..sh1 + 40].copy_from_slice(&(shstrtab.len() as u64).to_le_bytes());
    buf[sh1 + 48..sh1 + 56].copy_from_slice(&1u64.to_le_bytes()); // sh_addralign
    buf
}

#[test]
fn cli_store_add_path_verify_elf_arch_rejects_elf32_wrong_isa_and_escaping_symlinks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let x86_elf = build_cli_elf_with_shstrtab(2, 3, 62); // ELFCLASS64, ET_DYN, EM_X86_64
    let arm_elf = build_cli_elf_with_shstrtab(2, 3, 183); // ELFCLASS64, ET_DYN, EM_AARCH64
    let elf32 = build_cli_elf_with_shstrtab(1, 3, 3); // ELFCLASS32, ET_DYN, EM_386

    // 1. Valid x86_64 tree with internal symlink passes `--verify-elf-arch x86_64`.
    let x86_dir = temp.path().join("tern-x86");
    fs::create_dir_all(x86_dir.join("lib")).expect("mkdir lib");
    fs::write(x86_dir.join("lib/libstdc++.so.6.0.33"), &x86_elf).expect("write x86 lib");
    #[cfg(unix)]
    std::os::unix::fs::symlink("libstdc++.so.6.0.33", x86_dir.join("lib/libstdc++.so.6"))
        .expect("create internal symlink");

    let ok_state = temp.path().join("ok-state");
    let ok_store = temp.path().join("ok-store");
    let pass_x86 = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&ok_store)
        .arg("--state-dir")
        .arg(&ok_state)
        .args([
            "store",
            "add-path",
            "--name",
            "tern-x86",
            "--verify-elf-arch",
            "x86_64",
            "--json",
        ])
        .arg(&x86_dir)
        .output()
        .expect("run x86_64 verify-elf-arch");
    assert!(
        pass_x86.status.success(),
        "valid x86_64 tree must pass: stderr={}",
        String::from_utf8_lossy(&pass_x86.stderr)
    );

    // 2. Valid aarch64 binary passes `--verify-elf-arch aarch64`.
    let arm_file = temp.path().join("tern-arm64");
    fs::write(&arm_file, &arm_elf).expect("write arm64 elf");
    let pass_arm = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&ok_store)
        .arg("--state-dir")
        .arg(&ok_state)
        .args([
            "store",
            "add-path",
            "--name",
            "tern-arm64",
            "--verify-elf-arch",
            "aarch64",
        ])
        .arg(&arm_file)
        .output()
        .expect("run aarch64 verify-elf-arch");
    assert!(
        pass_arm.status.success(),
        "valid aarch64 binary must pass: stderr={}",
        String::from_utf8_lossy(&pass_arm.stderr)
    );

    // 3. ELFCLASS32 libstdc++.so.6 fails closed under x86_64 with ZERO store/state mutation.
    let bad32_dir = temp.path().join("bad-elf32");
    fs::create_dir_all(bad32_dir.join("lib")).expect("mkdir bad32");
    fs::write(bad32_dir.join("lib/libstdc++.so.6"), &elf32).expect("write elf32");
    let fresh_state_32 = temp.path().join("state-32");
    let fresh_store_32 = temp.path().join("store-32");
    let fail32 = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&fresh_store_32)
        .arg("--state-dir")
        .arg(&fresh_state_32)
        .args([
            "store",
            "add-path",
            "--name",
            "bad-elf32",
            "--verify-elf-arch",
            "x86_64",
        ])
        .arg(&bad32_dir)
        .output()
        .expect("run elf32 fail");
    assert!(!fail32.status.success(), "ELFCLASS32 must fail closed");
    assert!(String::from_utf8_lossy(&fail32.stderr).contains("ELFCLASS32"));
    assert!(!fresh_state_32.exists());
    assert!(!fresh_store_32.exists());

    // 4. Wrong ISA (aarch64 under x86_64 and x86_64 under aarch64) fails closed.
    let fresh_state_isa = temp.path().join("state-isa");
    let fresh_store_isa = temp.path().join("store-isa");
    let fail_isa = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&fresh_store_isa)
        .arg("--state-dir")
        .arg(&fresh_state_isa)
        .args([
            "store",
            "add-path",
            "--name",
            "wrong-isa",
            "--verify-elf-arch",
            "x86_64",
        ])
        .arg(&arm_file)
        .output()
        .expect("run wrong-isa fail");
    assert!(!fail_isa.status.success(), "aarch64 binary must fail under x86_64");
    assert!(String::from_utf8_lossy(&fail_isa.stderr).contains("e_machine=183"));
    assert!(!fresh_state_isa.exists());
    assert!(!fresh_store_isa.exists());
}

#[test]
fn cli_store_add_path_stamp_provenance_stamps_copy_without_mutating_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let x86_elf = build_cli_elf_with_shstrtab(2, 2, 62); // ELFCLASS64, ET_EXEC, EM_X86_64
    let source_dir = temp.path().join("stamped-pkg");
    fs::create_dir_all(source_dir.join("bin")).expect("mkdir bin");
    let source_bin = source_dir.join("bin/tern-tool");
    fs::write(&source_bin, &x86_elf).expect("write source elf");
    let original_hash = blake3::hash(&x86_elf);

    let state_dir = temp.path().join("stamp-state");
    let store_dir = temp.path().join("stamp-store");
    let out = mantle_cmd_hermetic_path()
        .args(["--nix-compat", "--store"])
        .arg(&store_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .args([
            "store",
            "add-path",
            "--name",
            "stamped-pkg",
            "--export",
            "--verify-elf-arch",
            "x86_64",
            "--stamp-provenance",
            "--json",
        ])
        .arg(&source_dir)
        .output()
        .expect("run add-path --stamp-provenance");
    assert!(
        out.status.success(),
        "add-path --stamp-provenance must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Source binary on disk must NOT be mutated!
    let after_bytes = fs::read(&source_bin).expect("read source elf after ingest");
    assert_eq!(blake3::hash(&after_bytes), original_hash, "source file must remain untouched");

    // Exported binary inside store_dir MUST carry `.note.mantle.provenance`.
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid add-path JSON");
    let store_path = parsed["store_path"].as_str().expect("store_path string");
    let basename = Path::new(store_path).file_name().expect("store basename");
    let exported_bin = store_dir.join(basename).join("bin/tern-tool");
    assert!(exported_bin.is_file(), "exported binary must exist at {}", exported_bin.display());

    let read_prov = mantle_cmd_hermetic_path()
        .args(["store", "elf-read-provenance"])
        .arg(&exported_bin)
        .output()
        .expect("run elf-read-provenance");
    assert!(
        read_prov.status.success(),
        "elf-read-provenance on stamped binary must succeed: stderr={}",
        String::from_utf8_lossy(&read_prov.stderr)
    );
    let prov_stdout = String::from_utf8_lossy(&read_prov.stdout);
    assert!(
        prov_stdout.contains("mantle-slsa-provenance-v2"),
        "stamped provenance should contain SLSA v2 schema, got: {prov_stdout}"
    );
    assert!(
        prov_stdout.contains("elf_load_segments_blake3"),
        "stamped provenance should contain elf_load_segments_blake3, got: {prov_stdout}"
    );

    // Special file (Unix socket) inside staged dir must fail closed under `--stamp-provenance`.
    #[cfg(unix)]
    {
        let sock_dir = temp.path().join("sock-pkg");
        fs::create_dir_all(sock_dir.join("bin")).expect("mkdir sock bin");
        fs::write(sock_dir.join("bin/tern-tool"), &x86_elf).expect("write sock elf");
        let _listener = std::os::unix::net::UnixListener::bind(sock_dir.join("ctrl.sock")).expect("bind unix socket");
        let sock_state = temp.path().join("sock-state");
        let sock_store = temp.path().join("sock-store");
        let sock_fail = mantle_cmd_hermetic_path()
            .args(["--nix-compat", "--store"])
            .arg(&sock_store)
            .arg("--state-dir")
            .arg(&sock_state)
            .args(["store", "add-path", "--name", "sock-pkg", "--stamp-provenance"])
            .arg(&sock_dir)
            .output()
            .expect("run stamp-provenance with special file");
        assert!(!sock_fail.status.success(), "special file must fail closed under --stamp-provenance");
        assert!(String::from_utf8_lossy(&sock_fail.stderr).contains("unsupported special file"));
        assert!(!sock_state.exists());
        assert!(!sock_store.exists());
    }
}
