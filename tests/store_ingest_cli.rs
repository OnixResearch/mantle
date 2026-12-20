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
