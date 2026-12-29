use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as StdCommand;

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

fn find_executable_in_path(name: &str) -> PathBuf {
    let path_var = std::env::var_os("PATH").expect("PATH must be set");
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return fs::canonicalize(&candidate).unwrap_or(candidate);
        }
    }
    panic!("required test executable '{name}' not found in PATH");
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

#[cfg(unix)]
#[test]
fn nickel_spec_inspect_build_kernel_shebang_exec_and_verify() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let nu_bin = find_executable_in_path("nu");
    let spec_path = tmp.path().join("probe.ncl");
    let out_dir = tmp.path().join("out");

    // Pure Nickel wrapper spec using let-bindings, DAG flags, clean_env, PATH mutations,
    // ${CONFIG_DIR} substitution, read-only config files, and aspen-vault credential binding.
    let ncl = format!(
        r#"let app_name = "onix-probe" in
{{
  schema = "mantle.wrapper.v1",
  version = 1,
  name = app_name,
  bin_name = "onix-probe",
  executable = "{}",
  clean_env = true,
  env_keep = ["KEPT_VAR", "UNSET_VAR", "HOME"],
  env_unset = ["UNSET_VAR"],
  env = {{
    PROBE_CFG = "${{CONFIG_DIR}}/settings.toml",
    LITERAL_SHELL = "${{HOME}}:$(id)",
  }},
  path_prepend = ["/mantle/prepend/bin"],
  path_append = ["/mantle/append/bin"],
  flags = [
    {{
      id = "pre_b",
      args = ["--from-pre-b"],
      after = ["pre_a"],
    }},
    {{
      id = "script",
      args = ["${{CONFIG_DIR}}/probe.nu"],
      before = ["pre_a"],
    }},
    {{
      id = "pre_a",
      args = ["--from-pre-a", "${{CONFIG_DIR}}/settings.toml"],
    }},
    {{
      id = "post_tail",
      args = ["--from-post"],
      after = ["user-args"],
    }},
  ],
  config_files = {{
    "settings.toml" = {{
      content = "theme = \"onix-wrap\"\n",
      permissions = "0440",
    }},
    "probe.nu" = {{
      content = "def --wrapped main [...rest: string] {{\n  let cfg_text = (open --raw $env.PROBE_CFG)\n  let payload = {{\n    args: $rest,\n    probe_cfg: $env.PROBE_CFG,\n    cfg_text: $cfg_text,\n    kept: ($env.KEPT_VAR? | default null),\n    stripped: ($env.STRIPPED_VAR? | default null),\n    unset_var: ($env.UNSET_VAR? | default null),\n    path: ($env.PATH? | default null),\n    literal: ($env.LITERAL_SHELL? | default null),\n  }}\n  print ($payload | to json -r)\n}}\n",
      permissions = "0444",
    }},
  }},
  credentials = {{
    api_key = {{
      provider = "aspen-vault-socket",
      scope = "user",
      artifact = "probe-api-key",
      env_var = "PROBE_API_KEY",
    }},
  }},
}}
"#,
        nu_bin.display()
    );
    write_file(&spec_path, &ncl);

    // 1. `mantle wrap inspect` on the Nickel spec
    let inspect_spec = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "inspect"])
            .arg(&spec_path)
            .args(["--config-dir", "/preview/cfg", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(inspect_spec["schema"], "mantle.wrapper-inspect.v1");
    assert_eq!(inspect_spec["source_kind"], "spec");
    assert_eq!(inspect_spec["name"], "onix-probe");
    assert_eq!(inspect_spec["flag_order"], serde_json::json!(["script", "pre_a", "pre_b", "post_tail"]));
    assert_eq!(
        inspect_spec["prepend_args"],
        serde_json::json!([
            "/preview/cfg/probe.nu",
            "--from-pre-a",
            "/preview/cfg/settings.toml",
            "--from-pre-b"
        ])
    );
    assert_eq!(inspect_spec["append_args"], serde_json::json!(["--from-post"]));
    assert_eq!(inspect_spec["env"]["PROBE_CFG"], "/preview/cfg/settings.toml");
    assert_eq!(inspect_spec["env"]["LITERAL_SHELL"], "${HOME}:$(id)");
    assert_eq!(inspect_spec["credentials"]["api_key"]["provider"], "aspen-vault-socket");

    // 2. `mantle wrap build` materializes config files and BLAKE3-sealed executable
    let build_json = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "build"])
            .arg(&spec_path)
            .arg("--out")
            .arg(&out_dir)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(build_json["schema"], "mantle.wrapper-build.v1");
    assert_eq!(build_json["config_file_count"], 2);
    let bin_path = PathBuf::from(build_json["bin_path"].as_str().expect("bin_path"));
    let cfg_dir = PathBuf::from(build_json["config_dir"].as_str().expect("config_dir"));
    let expected_digest = build_json["digest_blake3"].as_str().expect("digest_blake3").to_string();

    // Verify shebang uses `<mantle> wrap-exec` with zero `/bin/sh` and exact modes.
    let sealed_raw = fs::read_to_string(&bin_path).expect("read sealed bin");
    let first_line = sealed_raw.lines().next().expect("shebang line");
    assert!(first_line.starts_with("#!/"), "must start with absolute shebang");
    assert!(first_line.ends_with(" wrap-exec"), "shebang must invoke mantle wrap-exec");
    assert!(!sealed_raw.contains("/bin/sh"), "wrapper must never invoke /bin/sh");
    assert_eq!(fs::metadata(&bin_path).expect("bin meta").permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::metadata(cfg_dir.join("settings.toml")).expect("cfg meta").permissions().mode() & 0o777, 0o440);
    assert_eq!(fs::metadata(cfg_dir.join("probe.nu")).expect("probe meta").permissions().mode() & 0o777, 0o444);

    // 3. `mantle wrap inspect` on the built sealed wrapper executable
    let inspect_sealed = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "inspect"])
            .arg(&bin_path)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(inspect_sealed["source_kind"], "sealed");
    assert_eq!(inspect_sealed["digest_blake3"], expected_digest);

    // 4. DIRECT OS KERNEL SHEBANG EXECUTION (`Command::new(&bin_path)`):
    // Proves zero-shell execve, zero Clap interference on `--help -v --json`, DAG flag order,
    // ${CONFIG_DIR} config file reading, clean_env + env_unset + path_prepend/append!
    let exec_out = StdCommand::new(&bin_path)
        .args(["--help", "-v", "--json", "foo"])
        .env("KEPT_VAR", "allowed-value")
        .env("STRIPPED_VAR", "must-not-leak")
        .env("UNSET_VAR", "must-be-removed")
        .output()
        .expect("execute sealed wrapper via OS kernel shebang");
    assert!(
        exec_out.status.success(),
        "direct shebang exec failed (status={:?}):\nstdout: {}\nstderr: {}",
        exec_out.status,
        String::from_utf8_lossy(&exec_out.stdout),
        String::from_utf8_lossy(&exec_out.stderr),
    );
    let runtime = parse_json_stdout(&exec_out.stdout);
    let expected_cfg_file = cfg_dir.join("settings.toml").display().to_string();
    assert_eq!(
        runtime["args"],
        serde_json::json!([
            "--from-pre-a",
            expected_cfg_file,
            "--from-pre-b",
            "--help",
            "-v",
            "--json",
            "foo",
            "--from-post"
        ])
    );
    assert_eq!(runtime["probe_cfg"], expected_cfg_file);
    assert_eq!(runtime["cfg_text"], "theme = \"onix-wrap\"\n");
    assert_eq!(runtime["kept"], "allowed-value");
    assert_eq!(runtime["stripped"], Value::Null);
    assert_eq!(runtime["unset_var"], Value::Null);
    assert_eq!(runtime["path"], serde_json::json!(["/mantle/prepend/bin", "/mantle/append/bin"]));
    assert_eq!(runtime["literal"], "${HOME}:$(id)");

    // 5. `mantle wrap verify` passes on intact wrapper
    let verify_ok = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "verify"])
            .arg(&bin_path)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(verify_ok["schema"], "mantle.wrapper-verify.v1");
    assert_eq!(verify_ok["ok"], true);
    assert_eq!(verify_ok["seal_valid"], true);
    assert_eq!(verify_ok["executable_valid"], true);
    assert_eq!(verify_ok["config_files_valid"], true);
    assert_eq!(verify_ok["config_files_checked"], 2);

    // 6. Tampering a config file causes `mantle wrap verify` to FAIL with exit code 1!
    let settings_file = cfg_dir.join("settings.toml");
    fs::set_permissions(&settings_file, fs::Permissions::from_mode(0o640)).expect("chmod writable");
    fs::write(&settings_file, "theme = \"tampered\"\n").expect("tamper config file");
    let verify_bad_cfg = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "verify"])
            .arg(&bin_path)
            .arg("--json")
            .assert()
            .code(1)
            .get_output()
            .stdout,
    );
    assert_eq!(verify_bad_cfg["ok"], false);
    assert_eq!(verify_bad_cfg["seal_valid"], true);
    assert_eq!(verify_bad_cfg["config_files_valid"], false);

    // Restore config file and verify passes again.
    fs::write(&settings_file, "theme = \"onix-wrap\"\n").expect("restore config file");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().success();

    // 7. Tampering the sealed executable payload causes BOTH `mantle wrap verify` AND direct
    // shebang execution to FAIL closed (exit code 1)!
    let tampered_bin = sealed_raw.replace("--from-post", "--evil-flag");
    fs::write(&bin_path, tampered_bin).expect("tamper sealed executable");
    let verify_bad_seal = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "verify"])
            .arg(&bin_path)
            .arg("--json")
            .assert()
            .code(1)
            .get_output()
            .stdout,
    );
    assert_eq!(verify_bad_seal["ok"], false);
    assert_eq!(verify_bad_seal["seal_valid"], false);

    let tampered_exec = StdCommand::new(&bin_path).arg("--help").output().expect("run tampered wrapper");
    assert_eq!(tampered_exec.status.code(), Some(1), "tampered wrapper must refuse execution with exit 1");
}

#[test]
fn wrap_run_materializes_ephemeral_config_forwards_exit_code_and_cleans_up() {
    let tmp = TempDir::new().expect("tempdir");
    let nu_bin = find_executable_in_path("nu");
    let spec_path = tmp.path().join("ephemeral.json");

    let spec = serde_json::json!({
        "schema": "mantle.wrapper.v1",
        "version": 1,
        "name": "ephemeral-probe",
        "bin_name": "ephemeral-probe",
        "executable": nu_bin.display().to_string(),
        "env": {
            "EPHEMERAL_DIR": "${CONFIG_DIR}"
        },
        "flags": [
            {
                "id": "script",
                "args": ["${CONFIG_DIR}/run.nu"],
                "before": ["user-args"]
            }
        ],
        "config_files": {
            "msg.txt": {
                "content": "ephemeral-secret-free-config\n",
                "permissions": "0400"
            },
            "run.nu": {
                "content": "def --wrapped main [...rest: string] {\n  let msg = (open --raw $\"($env.EPHEMERAL_DIR)/msg.txt\" | str trim)\n  print ({ dir: $env.EPHEMERAL_DIR, msg: $msg, args: $rest } | to json -r)\n  exit 42\n}\n",
                "permissions": "0444"
            }
        }
    });
    write_file(&spec_path, &serde_json::to_string_pretty(&spec).expect("json"));

    let out = mantle_cmd()
        .args(["wrap", "run"])
        .arg(&spec_path)
        .args(["--", "--help", "--custom-flag", "arg1"])
        .assert()
        .code(42)
        .get_output()
        .stdout
        .clone();

    let payload = parse_json_stdout(&out);
    assert_eq!(payload["msg"], "ephemeral-secret-free-config");
    assert_eq!(payload["args"], serde_json::json!(["--help", "--custom-flag", "arg1"]));
    let ephemeral_dir = PathBuf::from(payload["dir"].as_str().expect("dir"));
    assert!(
        !ephemeral_dir.exists(),
        "ephemeral 0700 config dir '{}' must be cleaned up on exit",
        ephemeral_dir.display()
    );
}

#[test]
fn wrap_rejects_flag_dag_cycle_and_oversized_shebang() {
    let tmp = TempDir::new().expect("tempdir");
    let cycle_spec = tmp.path().join("cycle.json");
    write_file(
        &cycle_spec,
        r#"{
  "schema": "mantle.wrapper.v1",
  "version": 1,
  "name": "cycle-app",
  "bin_name": "cycle-app",
  "executable": "/usr/bin/env",
  "flags": [
    { "id": "a", "args": ["-a"], "before": ["b"] },
    { "id": "b", "args": ["-b"], "before": ["a"] }
  ]
}"#,
    );

    mantle_cmd().args(["wrap", "inspect"]).arg(&cycle_spec).assert().failure();

    let ok_spec = tmp.path().join("ok.json");
    write_file(
        &ok_spec,
        r#"{
  "schema": "mantle.wrapper.v1",
  "version": 1,
  "name": "ok-app",
  "bin_name": "ok-app",
  "executable": "/usr/bin/env"
}"#,
    );
    let too_long_mantle_bin = format!("/{}/mantle", "a".repeat(120));
    mantle_cmd()
        .args(["wrap", "build"])
        .arg(&ok_spec)
        .arg("--out")
        .arg(tmp.path().join("out"))
        .args(["--mantle-bin", &too_long_mantle_bin])
        .assert()
        .failure();
}
