use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use assert_cmd::Command;
use mantlepkgs_core::CaEarlyCutoffInput;
use mantlepkgs_core::CaObservedArtifact;
use mantlepkgs_core::Tier1CaRecipe;
use mantlepkgs_core::normalize_and_validate_recipe;
use mantlepkgs_core::plan_ca_early_cutoff;
use serde_json::Value;
use tempfile::TempDir;

fn mantle_cmd() -> Command {
    Command::cargo_bin("mantle").expect("mantle binary")
}

fn parse_json_stdout(bytes: &[u8]) -> Value {
    let text = String::from_utf8(bytes.to_vec()).expect("utf8 stdout");
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("invalid JSON stdout ({err}):\n{text}"))
}

#[test]
fn direnv_export_mantle_devshell_cold_warm_invalidation_without_flake_or_nix() {
    let project = TempDir::new().expect("project tempdir");
    let xdg_cache = TempDir::new().expect("xdg cache tempdir");
    let manifest = project.path().join("mantle-devshell.ncl");
    fs::write(
        &manifest,
        r#"let tool_pkg = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep" in
{
  schema = "mantle.devshell.v1",
  name = "cli-zero-nix",
  packages = [
    tool_pkg,
    "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq",
  ],
  env = {
    MANTLE_TEST_MODE = "cold-v1",
    RUST_LOG = "info",
  },
  path_prepend = ["/opt/local-tools/bin"],
  unset = ["STALE_NIX_VAR"],
}
"#,
    )
    .expect("write mantle-devshell.ncl");

    assert!(!project.path().join("flake.nix").exists());

    // 1. Cold evaluation with PATH pointing nowhere (proves ZERO `nix` binary is needed!).
    let cold_out = mantle_cmd()
        .current_dir(project.path())
        .env("XDG_CACHE_HOME", xdg_cache.path())
        .env("PATH", "/nonexistent-zero-nix-bin")
        .env_remove("MANTLE_DIRENV_NO_CACHE")
        .args(["direnv", "export", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let cold_json = parse_json_stdout(&cold_out);
    assert_eq!(cold_json["schema"], "mantle.dev-env.v1");
    assert_eq!(cold_json["devshell_name"], "cli-zero-nix");
    assert_eq!(cold_json["env"]["MANTLE_TEST_MODE"], "cold-v1");
    assert_eq!(cold_json["env"]["RUST_LOG"], "info");
    assert_eq!(cold_json["env"]["MANTLE_DEVSHELL_NAME"], "cli-zero-nix");
    assert_eq!(cold_json["env"]["IN_MANTLE_SHELL"], "1");
    assert_eq!(cold_json["unset"], serde_json::json!(["STALE_NIX_VAR"]));
    assert_eq!(cold_json["path_entries"][0], "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep/bin");
    assert_eq!(cold_json["path_entries"][1], "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq/bin");
    assert_eq!(cold_json["path_entries"][2], "/opt/local-tools/bin");
    // Repo stays 100% clean (zero `.direnv/` clutter).
    assert!(!project.path().join(".direnv").exists());

    // 2. Warm cache hit via `try_fast_direnv_export_main` (sub-5ms in-process cache lookup).
    let cache_dir = xdg_cache.path().join("mantle").join("direnv");
    let cached_files_before: Vec<_> = fs::read_dir(&cache_dir)
        .expect("read direnv cache dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert_eq!(cached_files_before.len(), 1, "cold run must populate exactly 1 cache file");

    let t0 = Instant::now();
    let warm_out = mantle_cmd()
        .current_dir(project.path())
        .env("XDG_CACHE_HOME", xdg_cache.path())
        .env("PATH", "/nonexistent-zero-nix-bin")
        .env_remove("MANTLE_DIRENV_NO_CACHE")
        .args(["direnv", "export", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let warm_wall_ms = t0.elapsed().as_millis();
    assert_eq!(warm_out, cold_out);
    assert!(warm_wall_ms < 200, "warm CLI subprocess hit should be fast, took {warm_wall_ms}ms");

    // 3. Edit `mantle-devshell.ncl` -> cache invalidates immediately and prunes stale entry.
    fs::write(
        &manifest,
        r#"{
  schema = "mantle.devshell.v1",
  name = "cli-zero-nix-v2",
  packages = ["/mantle/store/cccccccccccccccccccccccccccccccc-fd"],
  env = { MANTLE_TEST_MODE = "updated-v2" },
  path_prepend = [],
}
"#,
    )
    .expect("update mantle-devshell.ncl");

    let updated_out = mantle_cmd()
        .current_dir(project.path())
        .env("XDG_CACHE_HOME", xdg_cache.path())
        .env("PATH", "/nonexistent-zero-nix-bin")
        .env_remove("MANTLE_DIRENV_NO_CACHE")
        .args(["direnv", "export", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let updated_json = parse_json_stdout(&updated_out);
    assert_eq!(updated_json["devshell_name"], "cli-zero-nix-v2");
    assert_eq!(updated_json["env"]["MANTLE_TEST_MODE"], "updated-v2");
    assert_eq!(updated_json["path_entries"][0], "/mantle/store/cccccccccccccccccccccccccccccccc-fd/bin");

    let cached_files_after: Vec<_> = fs::read_dir(&cache_dir)
        .expect("read direnv cache dir after edit")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert_eq!(cached_files_after.len(), 1, "stale cache entry must be pruned");
    assert_ne!(cached_files_after[0], cached_files_before[0]);
}

#[test]
fn direnv_export_mantle_devshell_fails_closed_on_security_violations() {
    let xdg_cache = TempDir::new().expect("xdg cache tempdir");
    let cases = [
        (
            "forbidden-ld-preload",
            r#"{
  schema = "mantle.devshell.v1",
  name = "bad-ld",
  env = { LD_PRELOAD = "/tmp/libevil.so" },
}"#,
        ),
        (
            "forbidden-vault-override",
            r#"{
  schema = "mantle.devshell.v1",
  name = "bad-vault",
  env = { ASPEN_VAULT_IROH_ADDR = "iroh://attacker@127.0.0.1:9999" },
}"#,
        ),
        (
            "secret-marker",
            r#"{
  schema = "mantle.devshell.v1",
  name = "bad-secret",
  env = { OPENAI_API_KEY = "sk-live-do-not-commit" },
}"#,
        ),
        (
            "path-traversal-package",
            r#"{
  schema = "mantle.devshell.v1",
  name = "bad-traversal",
  packages = ["/mantle/store/../../etc"],
}"#,
        ),
        (
            "non-store-package",
            r#"{
  schema = "mantle.devshell.v1",
  name = "bad-non-store",
  packages = ["/usr/local/bin"],
}"#,
        ),
    ];

    for (label, source) in cases {
        let dir = TempDir::new().expect("case tempdir");
        fs::write(dir.path().join("mantle-devshell.ncl"), source).expect("write bad manifest");
        let assert = mantle_cmd()
            .current_dir(dir.path())
            .env("XDG_CACHE_HOME", xdg_cache.path())
            .args(["direnv", "export", "--format", "json", "--no-cache"])
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
        assert!(!stderr.trim().is_empty(), "case {label} must emit diagnostic on stderr");
    }
}

#[test]
fn direnv_export_repo_root_mantle_devshell_ncl_succeeds() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let xdg_cache = TempDir::new().expect("xdg cache tempdir");
    let out = mantle_cmd()
        .current_dir(repo_root)
        .env("XDG_CACHE_HOME", xdg_cache.path())
        .args(["direnv", "export", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let payload = parse_json_stdout(&out);
    assert_eq!(payload["devshell_name"], "mantle-dev");
    assert_eq!(payload["env"]["CARGO_INCREMENTAL"], "0");
    assert_eq!(payload["env"]["MANTLE_ZERO_NIX_DEVSHELL"], "1");
    assert_eq!(payload["unset"], serde_json::json!(["RUSTC_WRAPPER"]));
}

#[test]
fn pure_nickel_tier1_ca_recipes_evaluate_validate_and_prove_early_cutoff() {
    let eval_recipe = |src: &str, name: &str| -> Tier1CaRecipe {
        let json = crunch_eval::evaluate_source_to_json(src, &[], name).expect("nickel eval");
        let recipe: Tier1CaRecipe = serde_json::from_str(&json).expect("deserialize Tier1CaRecipe");
        normalize_and_validate_recipe(&recipe).expect("valid Tier1CaRecipe")
    };

    let glibc_v1 = eval_recipe(
        r#"{
  schema = "mantlepkgs.recipe.v1",
  name = "glibc",
  version = "2.40",
  system = "x86_64-linux",
  source = {
    url = "https://sources.onix.computer/glibc-2.40.tar.zst",
    digest_blake3 = "1111111111111111111111111111111111111111111111111111111111111111",
    patches = [],
  },
  builder = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cc/bin/build",
  args = ["--disable-werror"],
  env = { CFLAGS = "-O2" },
  dependencies = [],
  outputs = ["out"],
  metadata_comment = "release 1",
}"#,
        "glibc-v1.ncl",
    );
    let glibc_v2 = eval_recipe(
        r#"{
  schema = "mantlepkgs.recipe.v1",
  name = "glibc",
  version = "2.40",
  system = "x86_64-linux",
  source = {
    url = "https://sources.onix.computer/glibc-2.40.tar.zst",
    digest_blake3 = "1111111111111111111111111111111111111111111111111111111111111111",
    patches = [
      {
        name = "internal-comment-cleanup.patch",
        digest_blake3 = "2222222222222222222222222222222222222222222222222222222222222222",
      },
    ],
  },
  builder = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-cc/bin/build",
  args = ["--disable-werror"],
  env = { CFLAGS = "-O2" },
  dependencies = [],
  outputs = ["out"],
  metadata_comment = "release 2 — internal patch with identical ABI",
}"#,
        "glibc-v2.ncl",
    );
    let ripgrep = eval_recipe(
        r#"{
  schema = "mantlepkgs.recipe.v1",
  name = "ripgrep",
  version = "14.1.1",
  system = "x86_64-linux",
  source = {
    url = "https://sources.onix.computer/ripgrep-14.1.1.tar.zst",
    digest_blake3 = "3333333333333333333333333333333333333333333333333333333333333333",
    patches = [],
  },
  builder = "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-rustc/bin/cargo",
  args = ["build", "--release"],
  env = { CARGO_INCREMENTAL = "0" },
  dependencies = [
    {
      name = "glibc",
      kind = "runtime",
      resolved_output_blake3 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      abi_digest_blake3 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    },
  ],
  outputs = ["out"],
}"#,
        "ripgrep.ncl",
    );

    let before_artifacts = BTreeMap::from([
        (String::from("glibc"), CaObservedArtifact {
            output_blake3: "a".repeat(64),
            abi_digest_blake3: Some("a".repeat(64)),
        }),
        (String::from("ripgrep"), CaObservedArtifact {
            output_blake3: "c".repeat(64),
            abi_digest_blake3: Some("c".repeat(64)),
        }),
    ]);
    // glibc output bytes changed slightly, but its ABI digest stayed identical (`"a".repeat(64)`).
    let after_artifacts = BTreeMap::from([
        (String::from("glibc"), CaObservedArtifact {
            output_blake3: "f".repeat(64),
            abi_digest_blake3: Some("a".repeat(64)),
        }),
        (String::from("ripgrep"), CaObservedArtifact {
            output_blake3: "c".repeat(64),
            abi_digest_blake3: Some("c".repeat(64)),
        }),
    ]);

    let plan = plan_ca_early_cutoff(&CaEarlyCutoffInput {
        before_recipes: &[glibc_v1, ripgrep.clone()],
        after_recipes: &[glibc_v2, ripgrep],
        before_artifacts: &before_artifacts,
        after_artifacts: &after_artifacts,
    })
    .expect("CA early-cutoff plan must succeed");

    assert_eq!(plan.ia_rebuild_count, 2);
    assert_eq!(plan.ca_rebuild_count, 1);
    assert_eq!(plan.early_cutoff_saved_count, 1);
}

#[test]
fn direnv_export_cache_isolates_ambient_host_env_across_callers() {
    let project = TempDir::new().expect("project tempdir");
    let xdg_cache = TempDir::new().expect("xdg cache tempdir");
    fs::write(
        project.path().join("mantle-devshell.ncl"),
        r#"{
  schema = "mantle.devshell.v1",
  name = "caller-isolation",
  packages = ["/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool"],
  env = { PROJECT_TAG = "isolated" },
  path_prepend = [],
}
"#,
    )
    .expect("write mantle-devshell.ncl");

    // Caller 1 populates cache with PATH=/caller-one/bin and TERM=dumb.
    let c1_stdout = String::from_utf8(
        mantle_cmd()
            .current_dir(project.path())
            .env("XDG_CACHE_HOME", xdg_cache.path())
            .env("PATH", "/caller-one/bin")
            .env("TERM", "dumb")
            .env("LANG", "C")
            .env_remove("MANTLE_DIRENV_NO_CACHE")
            .args(["direnv", "export", "--format", "sh"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8 stdout");
    assert!(c1_stdout.contains("/caller-one/bin"), "c1={c1_stdout}");
    assert!(c1_stdout.contains("export TERM='dumb'"), "c1={c1_stdout}");

    // Caller 2 runs in the SAME project + SAME XDG_CACHE_HOME with different PATH/TERM/LANG.
    let c2_stdout = String::from_utf8(
        mantle_cmd()
            .current_dir(project.path())
            .env("XDG_CACHE_HOME", xdg_cache.path())
            .env("PATH", "/caller-two/bin")
            .env("TERM", "xterm-256color")
            .env("LANG", "en_US.UTF-8")
            .env_remove("MANTLE_DIRENV_NO_CACHE")
            .args(["direnv", "export", "--format", "sh"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .expect("utf8 stdout");
    assert!(
        c2_stdout.contains("/caller-two/bin") && !c2_stdout.contains("/caller-one/bin"),
        "MEDIUM-1: Caller 2 PATH must never be poisoned by Caller 1 cache; got:\n{c2_stdout}"
    );
    assert!(
        c2_stdout.contains("export TERM='xterm-256color'") && !c2_stdout.contains("export TERM='dumb'"),
        "MEDIUM-1: Caller 2 TERM must never be poisoned by Caller 1 cache; got:\n{c2_stdout}"
    );
    assert!(
        c2_stdout.contains("export LANG='en_US.UTF-8'"),
        "MEDIUM-1: Caller 2 LANG must be preserved; got:\n{c2_stdout}"
    );
}

#[test]
fn direnv_export_invalidates_cache_when_local_imported_ncl_changes() {
    let project = TempDir::new().expect("project tempdir");
    let xdg_cache = TempDir::new().expect("xdg cache tempdir");
    let shared_path = project.path().join("shared-env.ncl");
    fs::write(&shared_path, r#"{ IMPORTED_VER = "v1" }"#).expect("write shared-env.ncl");
    fs::write(
        project.path().join("mantle-devshell.ncl"),
        r#"let shared = import "./shared-env.ncl" in
{
  schema = "mantle.devshell.v1",
  name = "import-invalidation",
  env = shared,
  path_prepend = ["/opt/import-test/bin"],
}
"#,
    )
    .expect("write mantle-devshell.ncl");

    let out1 = parse_json_stdout(
        &mantle_cmd()
            .current_dir(project.path())
            .env("XDG_CACHE_HOME", xdg_cache.path())
            .env_remove("MANTLE_DIRENV_NO_CACHE")
            .args(["direnv", "export", "--format", "json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(out1["env"]["IMPORTED_VER"], "v1");

    // Edit ONLY the imported file (leaving mantle-devshell.ncl untouched) -> cache MUST miss!
    fs::write(&shared_path, r#"{ IMPORTED_VER = "v2" }"#).expect("update shared-env.ncl");
    let out2 = parse_json_stdout(
        &mantle_cmd()
            .current_dir(project.path())
            .env("XDG_CACHE_HOME", xdg_cache.path())
            .env_remove("MANTLE_DIRENV_NO_CACHE")
            .args(["direnv", "export", "--format", "json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(
        out2["env"]["IMPORTED_VER"], "v2",
        "LOW-1: editing an imported .ncl file must invalidate cached direnv export"
    );
}

#[cfg(unix)]
#[test]
fn native_hook_nu_live_unsets_and_restores_rustc_wrapper_across_cd() {
    let Ok(nu_check) = std::process::Command::new("nu").arg("--version").output() else {
        return;
    };
    if !nu_check.status.success() {
        return;
    }

    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("proj");
    let outside = tmp.path().join("outside");
    let xdg_cache = tmp.path().join("cache");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&project).expect("create project");
    fs::create_dir_all(&outside).expect("create outside");
    fs::create_dir_all(&bin_dir).expect("create bin");

    // Put our freshly built `mantle` binary on PATH for the Nushell hook.
    let mantle_bin = assert_cmd::cargo::cargo_bin("mantle");
    std::os::unix::fs::symlink(&mantle_bin, bin_dir.join("mantle")).expect("symlink mantle");

    fs::write(
        project.join("mantle-devshell.ncl"),
        r#"{
  schema = "mantle.devshell.v1",
  name = "nu-unset-live",
  env = { DEVSHELL_ACTIVE = "yes" },
  path_prepend = ["/opt/nu-hook-test/bin"],
  unset = ["RUSTC_WRAPPER"],
}
"#,
    )
    .expect("write mantle-devshell.ncl");

    let hook_nu =
        String::from_utf8(mantle_cmd().args(["direnv", "hook", "nu"]).assert().success().get_output().stdout.clone())
            .expect("utf8 nu hook");
    let hook_file = tmp.path().join("hook.nu");
    fs::write(&hook_file, &hook_nu).expect("write hook.nu");

    // Extract the exact `{|before, after| ... }` body from `mantle direnv hook nu` and invoke it
    // via `def --env` (which mirrors Nushell REPL's env-preserving `env_change.PWD` hook execution).
    let start_marker = "code: {|before, after|";
    let body_start = hook_nu.find(start_marker).expect("hook must contain env_change.PWD closure") + start_marker.len();
    let end_marker = "\n      }\n    }\n)";
    let body_end = hook_nu[body_start..].find(end_marker).expect("hook closure closing brace") + body_start;
    let hook_body = &hook_nu[body_start..body_end];

    let script = format!(
        r#"source "{}"
def --env _run_mantle_pwd_hook [before: string, after: string] {{
{}
}}
cd "{}"
_run_mantle_pwd_hook "{}" "{}"
let inside_wrapper = ($env.RUSTC_WRAPPER? | default "UNSET")
let inside_active = ($env.DEVSHELL_ACTIVE? | default "UNSET")
cd "{}"
_run_mantle_pwd_hook "{}" "{}"
let outside_wrapper = ($env.RUSTC_WRAPPER? | default "UNSET")
let outside_active = ($env.DEVSHELL_ACTIVE? | default "UNSET")
print ({{ inside_wrapper: $inside_wrapper, inside_active: $inside_active, outside_wrapper: $outside_wrapper, outside_active: $outside_active }} | to json -r)
"#,
        hook_file.display(),
        hook_body,
        project.display(),
        outside.display(),
        project.display(),
        outside.display(),
        project.display(),
        outside.display()
    );

    let base_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{base_path}", bin_dir.display());
    let output = std::process::Command::new("nu")
        .current_dir(&outside)
        .env("PATH", test_path)
        .env("XDG_CACHE_HOME", &xdg_cache)
        .env("RUSTC_WRAPPER", "sccache")
        .args(["-c", &script])
        .output()
        .expect("run nu hook test");
    assert!(output.status.success(), "nu hook execution failed: {}", String::from_utf8_lossy(&output.stderr));
    let result = parse_json_stdout(&output.stdout);
    assert_eq!(result["inside_active"], "yes");
    assert_eq!(
        result["inside_wrapper"], "UNSET",
        "MEDIUM-2: NATIVE_HOOK_NU must hide keys listed in payload.unset (RUSTC_WRAPPER)"
    );
    assert_eq!(
        result["outside_wrapper"], "sccache",
        "MEDIUM-2: leaving project directory must restore prior RUSTC_WRAPPER value"
    );
    assert_eq!(result["outside_active"], "UNSET");
}
