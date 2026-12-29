use std::fs;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

fn mantle_cmd() -> Command {
    Command::cargo_bin("mantle").expect("mantle binary")
}

fn parse_json_stdout(bytes: &[u8]) -> Value {
    let text = String::from_utf8(bytes.to_vec()).expect("utf8 stdout");
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("invalid JSON stdout ({err}):\n{text}"))
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

#[test]
fn pure_nickel_manifest_apply_three_tiers_and_early_cutoff_hooks() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let hook_log = tmp.path().join("hook-runs.log");
    let src_blob = tmp.path().join("store-payload.txt");
    write_file(&src_blob, "immutable-store-source-v1\n");
    let src_blake3 = blake3::hash(b"immutable-store-source-v1\n").to_hex().to_string();

    let hook_expr = format!("'tick' + (char newline) | save --append '{}'", hook_log.display());
    let manifest_v1 = tmp.path().join("home-v1.ncl");
    write_file(
        &manifest_v1,
        &format!(
            r#"let banner = "onix-home-v1" in
{{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  packages = [
    {{ name = "ripgrep", store_path = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep" }},
    "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-fd",
  ],
  files = {{
    ".config/onix/banner.txt" = {{
      mode = "immutable",
      content = "%{{banner}}\n",
    }},
    ".config/onix/linked.txt" = {{
      mode = "immutable",
      source_path = "{}",
      blake3 = "{}",
    }},
    ".config/niri/bindings.kdl" = {{
      mode = "reactive",
      content = "binds {{ Mod+Return {{ spawn \"foot\"; }} }}\n",
      permissions = "0640",
      reload_hook = "record-reload",
    }},
    ".config/onix/local-overrides.kdl" = {{
      mode = "seeded",
      content = "// default-seed-v1\n",
      permissions = "0644",
    }},
  }},
  user_units = {{
    "onix-sync.service" = "[Unit]\nDescription=Onix Sync\n[Service]\nExecStart=/usr/bin/true\n",
  }},
  credentials = {{
    swarm_key = {{
      provider = "aspen-vault-socket",
      unit = "onix-sync.service",
      scope = "user",
      artifact = "swarm-news-key",
      file = ".config/onix/creds/swarm.key",
    }},
  }},
  reload_hooks = {{
    "record-reload" = ["nu", "-c", "{}"],
  }},
}}
"#,
            src_blob.display(),
            src_blake3,
            hook_expr
        ),
    );

    // 1. `plan` evaluates pure Nickel and does NOT mutate disk.
    let plan_out = mantle_cmd()
        .args(["home", "plan"])
        .arg(&manifest_v1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let plan_json = parse_json_stdout(&plan_out);
    assert_eq!(plan_json["schema"], "mantle.home-plan.v1");
    assert_eq!(plan_json["plan"]["next_generation"], 1);
    assert_eq!(plan_json["plan"]["conflicts"].as_array().expect("conflicts").len(), 0);
    assert_eq!(plan_json["plan"]["reload_hooks_to_run"].as_array().expect("hooks").len(), 1);
    assert!(!home.exists(), "plan must not create home directory");
    assert!(!state.exists(), "plan must not create state directory");

    // 2. `apply` generation 1 with `--expect-generation empty`.
    let apply1_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest_v1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "empty", "--skip-preflight", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let apply1 = parse_json_stdout(&apply1_out);
    assert_eq!(apply1["schema"], "mantle.home-apply.v1");
    assert_eq!(apply1["ok"], true);
    assert_eq!(apply1["applied"], true);
    assert_eq!(apply1["active_generation"], 1);
    assert_eq!(apply1["hooks_executed"].as_array().expect("hooks").len(), 1);

    // Verify all 3 tiers + symlink + user_unit + ledger.
    assert_eq!(fs::read_to_string(home.join(".config/onix/banner.txt")).expect("banner"), "onix-home-v1\n");
    let link_meta = fs::symlink_metadata(home.join(".config/onix/linked.txt")).expect("symlink meta");
    assert!(link_meta.file_type().is_symlink(), "immutable source_path must materialize as symlink");
    assert_eq!(fs::read_link(home.join(".config/onix/linked.txt")).expect("readlink"), src_blob);
    assert_eq!(
        fs::read_to_string(home.join(".config/niri/bindings.kdl")).expect("reactive"),
        "binds { Mod+Return { spawn \"foot\"; } }\n"
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/onix/local-overrides.kdl")).expect("seeded"),
        "// default-seed-v1\n"
    );
    assert!(home.join(".config/systemd/user/onix-sync.service").is_file());
    assert!(state.join("generations.json").is_file());
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 1);

    // User modifies the `seeded` file — Mantle must preserve it forever.
    fs::write(home.join(".config/onix/local-overrides.kdl"), "// user-custom-overrides\n").expect("edit seeded");

    // 3. Re-applying identical manifest is idempotent -> 0 hooks executed, seeded preserved!
    let apply_idem = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest_v1)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--expect-generation", "1", "--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply_idem["applied"], false);
    assert_eq!(apply_idem["active_generation"], 1);
    assert_eq!(apply_idem["hooks_executed"].as_array().expect("hooks").len(), 0);
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 1);
    assert_eq!(
        fs::read_to_string(home.join(".config/onix/local-overrides.kdl")).expect("seeded preserved"),
        "// user-custom-overrides\n"
    );

    // 4. Generation 2 changes ONLY the immutable file + seeded default -> reactive hook MUST NOT
    //    re-run!
    let manifest_v2 = tmp.path().join("home-v2.ncl");
    let v2_text = fs::read_to_string(&manifest_v1)
        .expect("read v1")
        .replace("onix-home-v1", "onix-home-v2")
        .replace("default-seed-v1", "default-seed-v2");
    write_file(&manifest_v2, &v2_text);

    let apply2 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest_v2)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--expect-generation", "1", "--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply2["applied"], true);
    assert_eq!(apply2["active_generation"], 2);
    assert_eq!(
        apply2["hooks_executed"].as_array().expect("hooks").len(),
        0,
        "early cutoff: unchanged reactive file must NOT trigger reload_hook"
    );
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 1);
    assert_eq!(fs::read_to_string(home.join(".config/onix/banner.txt")).expect("v2 banner"), "onix-home-v2\n");
    assert_eq!(
        fs::read_to_string(home.join(".config/onix/local-overrides.kdl")).expect("seeded untouched"),
        "// user-custom-overrides\n"
    );

    // 5. Generation 3 changes the reactive file -> reload_hook DOES execute!
    let manifest_v3 = tmp.path().join("home-v3.ncl");
    let v3_text = v2_text.replace("Mod+Return", "Mod+T");
    write_file(&manifest_v3, &v3_text);

    let apply3 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest_v3)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--expect-generation", "2", "--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply3["active_generation"], 3);
    assert_eq!(apply3["hooks_executed"].as_array().expect("hooks").len(), 1);
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 2);

    // 6. Status, generations, and diff all agree.
    let status = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(status["status"]["active_generation"], 3);
    assert_eq!(status["status"]["clean"], true);
    assert_eq!(status["status"]["tiers"]["immutable"], 2);
    assert_eq!(status["status"]["tiers"]["reactive"], 1);
    assert_eq!(status["status"]["tiers"]["seeded"], 1);
    assert_eq!(status["status"]["tiers"]["user_units"], 1);

    let gens = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "generations"])
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(gens["count"], 3);
    assert_eq!(gens["active_generation"], 3);

    let diff = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "diff"])
            .arg(&manifest_v3)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(diff["diff"]["in_sync"], true);
    assert_eq!(diff["diff"]["drifted_count"], 0);
}

#[test]
fn fail_closed_conflict_rejects_with_zero_partial_mutation_and_adopt_backs_up() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    // Pre-existing unmanaged file and unmanaged symlink.
    write_file(&home.join(".config/app/existing.conf"), "precious-user-file\n");
    #[cfg(unix)]
    {
        fs::create_dir_all(home.join(".config/app")).expect("mkdir");
        std::os::unix::fs::symlink("/etc/hosts", home.join(".config/app/existing-link")).expect("symlink");
    }

    let manifest = tmp.path().join("conflict.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app/existing.conf": { "mode": "immutable", "content": "mantle-v1\n" },
    ".config/app/existing-link": { "mode": "immutable", "content": "mantle-link-v1\n" },
    ".config/app/brand-new.conf": { "mode": "immutable", "content": "must-not-be-created\n" }
  }
}"#,
    );

    // Without --adopt: fails closed with ZERO partial mutations!
    let fail_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .arg("--json")
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let fail_json = parse_json_stdout(&fail_out);
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["applied"], false);
    assert_eq!(fail_json["plan"]["conflicts"].as_array().expect("conflicts").len(), 2);

    assert_eq!(
        fs::read_to_string(home.join(".config/app/existing.conf")).expect("untouched"),
        "precious-user-file\n"
    );
    assert!(
        !home.join(".config/app/brand-new.conf").exists(),
        "fail-closed conflict must leave zero partial mutations"
    );
    assert!(!state.join("generations.json").exists(), "fail-closed conflict must not create ledger");

    // With --adopt: backs up pre-existing targets and applies cleanly.
    let adopt_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--adopt", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(adopt_json["ok"], true);
    assert_eq!(adopt_json["active_generation"], 1);
    assert_eq!(fs::read_to_string(home.join(".config/app/existing.conf")).expect("adopted"), "mantle-v1\n");
    assert_eq!(
        fs::read_to_string(home.join(".config/app/brand-new.conf")).expect("created"),
        "must-not-be-created\n"
    );
}

#[test]
fn failing_reload_hook_triggers_automatic_rollback_to_prior_generation() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    let m1 = tmp.path().join("m1.json");
    write_file(
        &m1,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/imm.conf": { "mode": "immutable", "content": "imm-v1\n" },
    ".config/react.conf": { "mode": "reactive", "content": "react-v1\n", "reload_hook": "ok-hook" },
    ".config/only-gen1.conf": { "mode": "immutable", "content": "keep-gen1\n" }
  },
  "user_units": {
    "demo.service": "[Unit]\nDescription=Demo v1\n"
  },
  "reload_hooks": {
    "ok-hook": ["nu", "-c", "exit 0"]
  }
}"#,
    );

    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "empty", "--json"])
        .assert()
        .success();

    // Generation 2 mutates every file, removes only-gen1, adds new files, AND fails its reload hook.
    let m2 = tmp.path().join("m2.json");
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/imm.conf": { "mode": "immutable", "content": "imm-v2-broken\n" },
    ".config/react.conf": { "mode": "reactive", "content": "react-v2-broken\n", "reload_hook": "fail-hook" },
    ".config/only-gen2.conf": { "mode": "immutable", "content": "should-vanish\n" },
    ".config/seeded-gen2.conf": { "mode": "seeded", "content": "should-also-vanish\n" }
  },
  "user_units": {
    "demo.service": "[Unit]\nDescription=Demo v2 broken\n"
  },
  "reload_hooks": {
    "fail-hook": ["nu", "-c", "exit 42"]
  }
}"#,
    );

    let fail_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "1", "--json"])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let fail_json = parse_json_stdout(&fail_out);
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["applied"], false);
    assert_eq!(fail_json["rolled_back"], true);
    assert_eq!(fail_json["active_generation"], 1);

    // Every single target in $HOME must be restored bit-for-bit to generation 1!
    assert_eq!(fs::read_to_string(home.join(".config/imm.conf")).expect("imm"), "imm-v1\n");
    assert_eq!(fs::read_to_string(home.join(".config/react.conf")).expect("react"), "react-v1\n");
    assert_eq!(fs::read_to_string(home.join(".config/only-gen1.conf")).expect("gen1"), "keep-gen1\n");
    assert_eq!(
        fs::read_to_string(home.join(".config/systemd/user/demo.service")).expect("unit"),
        "[Unit]\nDescription=Demo v1\n"
    );
    assert!(!home.join(".config/only-gen2.conf").exists());
    assert!(!home.join(".config/seeded-gen2.conf").exists());

    // Live status must confirm generation 1 is active and clean.
    let status = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(status["status"]["active_generation"], 1);
    assert_eq!(status["status"]["clean"], true);
}

#[test]
fn expect_generation_cas_fence_and_rollback_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    let m1 = tmp.path().join("g1.json");
    write_file(
        &m1,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app.conf": { "mode": "immutable", "content": "gen-1\n" },
    ".config/seed.conf": { "mode": "seeded", "content": "seed-1\n" }
  },
  "user_units": {
    "u1.service": "[Unit]\nDescription=U1\n"
  }
}"#,
    );

    // Expecting generation 1 on an empty state must fail before mutating.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "1"])
        .assert()
        .failure();
    assert!(!home.exists());

    // Apply gen 1 with matching `--expect-generation empty`.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "empty"])
        .assert()
        .success();

    // User edits seeded file.
    fs::write(home.join(".config/seed.conf"), "user-owned-seed\n").expect("edit seed");

    let m2 = tmp.path().join("g2.json");
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app.conf": { "mode": "immutable", "content": "gen-2\n" },
    ".config/gen2-extra.conf": { "mode": "immutable", "content": "extra-2\n" },
    ".config/seed.conf": { "mode": "seeded", "content": "seed-2\n" }
  },
  "user_units": {
    "u1.service": "[Unit]\nDescription=U2\n",
    "u2.timer": "[Timer]\nOnCalendar=daily\n"
  }
}"#,
    );

    // Stale CAS expectation (`empty` or `99`) must fail.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "empty"])
        .assert()
        .failure();
    assert_eq!(fs::read_to_string(home.join(".config/app.conf")).expect("still g1"), "gen-1\n");

    // Matching CAS (`1`) advances to gen 2.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--expect-generation", "1"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(home.join(".config/app.conf")).expect("g2"), "gen-2\n");
    assert!(home.join(".config/gen2-extra.conf").is_file());
    assert!(home.join(".config/systemd/user/u2.timer").is_file());

    // Default rollback (`gen - 1`) restores gen 1, removes gen2-only artifacts, preserves user seed!
    let rb1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb1["ok"], true);
    assert_eq!(rb1["from_generation"], 2);
    assert_eq!(rb1["active_generation"], 1);
    assert_eq!(fs::read_to_string(home.join(".config/app.conf")).expect("back to g1"), "gen-1\n");
    assert!(!home.join(".config/gen2-extra.conf").exists());
    assert!(!home.join(".config/systemd/user/u2.timer").exists());
    assert_eq!(
        fs::read_to_string(home.join(".config/systemd/user/u1.service")).expect("u1 restored"),
        "[Unit]\nDescription=U1\n"
    );
    assert_eq!(fs::read_to_string(home.join(".config/seed.conf")).expect("seed untouched"), "user-owned-seed\n");

    // Explicit `--to 2` round-trips cleanly back to generation 2!
    let rb2 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "2"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb2["from_generation"], 1);
    assert_eq!(rb2["active_generation"], 2);
    assert_eq!(fs::read_to_string(home.join(".config/app.conf")).expect("back to g2"), "gen-2\n");
    assert!(home.join(".config/gen2-extra.conf").is_file());
    assert!(home.join(".config/systemd/user/u2.timer").is_file());
}

#[test]
fn cli_rejects_shell_hook_and_path_traversal_before_mutating() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    let bad_hook = tmp.path().join("bad-hook.json");
    write_file(
        &bad_hook,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/a.conf": { "mode": "reactive", "content": "hi\n", "reload_hook": "bad" }
  },
  "reload_hooks": {
    "bad": ["sh", "-c", "echo pwned"]
  }
}"#,
    );
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&bad_hook)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
    assert!(!home.exists());

    let bad_path = tmp.path().join("bad-path.json");
    write_file(
        &bad_path,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    "../escape.conf": { "mode": "immutable", "content": "nope\n" }
  }
}"#,
    );
    mantle_cmd()
        .args(["home", "plan"])
        .arg(&bad_path)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
}

#[test]
fn preflight_workflow_fails_closed_unless_skip_preflight() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    let manifest = tmp.path().join("with-preflight.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "preflight_workflow": "workflows/missing-preflight.ncl",
  "files": {
    ".config/app.conf": { "mode": "immutable", "content": "preflight-gated\n" }
  }
}"#,
    );

    // Without --skip-preflight: fails closed with zero mutations.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
    assert!(!home.exists(), "failed preflight must leave zero mutations");
    assert!(!state.exists(), "failed preflight must not touch state dir");

    // With --skip-preflight: bypasses preflight and applies cleanly.
    let applied = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["preflight_ran"], false);
    assert_eq!(applied["active_generation"], 1);
    assert_eq!(fs::read_to_string(home.join(".config/app.conf")).expect("applied"), "preflight-gated\n");
}
