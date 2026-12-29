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
fn spawn_mock_aspen_vault(
    sock_path: &Path,
    expected_scope: &'static str,
    expected_artifact: &'static str,
    secret_value: &'static str,
    max_requests: usize,
) -> std::thread::JoinHandle<()> {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    let listener = UnixListener::bind(sock_path).expect("bind mock aspen-vault unix socket");
    std::thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(line.trim()).expect("valid vault req json");
            let resp = if req["schema"] == "aspen-vault-cred-req.v1"
                && req["scope"] == expected_scope
                && req["artifact"] == expected_artifact
            {
                serde_json::json!({ "value": secret_value })
            } else {
                serde_json::json!({ "error": "unexpected credential request" })
            };
            let mut encoded = serde_json::to_string(&resp).expect("serialize resp");
            encoded.push('\n');
            let _ = stream.write_all(encoded.as_bytes());
            let _ = stream.flush();
        }
    })
}

#[cfg(unix)]
#[test]
fn nickel_spec_inspect_build_kernel_shebang_exec_and_verify() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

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
      content = "def --wrapped main [...rest: string] {{\n  let cfg_text = (open --raw $env.PROBE_CFG)\n  let payload = {{\n    args: $rest,\n    probe_cfg: $env.PROBE_CFG,\n    cfg_text: $cfg_text,\n    kept: ($env.KEPT_VAR? | default null),\n    stripped: ($env.STRIPPED_VAR? | default null),\n    unset_var: ($env.UNSET_VAR? | default null),\n    path: ($env.PATH? | default null),\n    literal: ($env.LITERAL_SHELL? | default null),\n    api_key: ($env.PROBE_API_KEY? | default null),\n  }}\n  print ($payload | to json -r)\n}}\n",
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

    // 3. `mantle wrap inspect` on the built sealed wrapper executable + NIT-1 (--config-dir rejected)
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

    mantle_cmd()
        .args(["wrap", "inspect"])
        .arg(&bin_path)
        .args(["--config-dir", "/should/be/rejected"])
        .assert()
        .failure();

    // 4a. HIGH-2 + MEDIUM-R1 fail-closed: executing a wrapper with declared credentials fails with
    // exit 1 when explicit $ASPEN_VAULT_SOCKET is missing — EVEN IF a live vault socket exists at
    // $XDG_RUNTIME_DIR/aspen-vault/vault.sock (must never silently fall back!).
    let xdg_runtime = tmp.path().join("xdg-runtime");
    fs::create_dir_all(xdg_runtime.join("aspen-vault")).expect("create xdg aspen-vault dir");
    let xdg_sock = xdg_runtime.join("aspen-vault/vault.sock");
    let _xdg_fallback_listener = std::os::unix::net::UnixListener::bind(&xdg_sock).expect("bind xdg fallback sock");
    let missing_sock = tmp.path().join("no-vault.sock");
    let missing_vault_exec = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_SOCKET", &missing_sock)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .output()
        .expect("run wrapper without vault socket");
    assert_eq!(
        missing_vault_exec.status.code(),
        Some(1),
        "MEDIUM-R1: explicit missing $ASPEN_VAULT_SOCKET must fail closed (exit 1) without falling back to XDG_RUNTIME_DIR"
    );
    drop(_xdg_fallback_listener);

    // 4b. DIRECT OS KERNEL SHEBANG EXECUTION with live mock aspen-vault Unix socket AND a
    // non-UTF-8 ambient env var (HIGH-2 + MEDIUM-2):
    let sock_path = tmp.path().join("vault.sock");
    let vault_thread = spawn_mock_aspen_vault(&sock_path, "user", "probe-api-key", "vault-injected-secret-token", 2);
    let non_utf8_val = OsStr::from_bytes(b"\xff\xfenon-utf8-ambient");
    let exec_out = StdCommand::new(&bin_path)
        .args(["--help", "-v", "--json", "foo"])
        .env("ASPEN_VAULT_SOCKET", &sock_path)
        .env("KEPT_VAR", "allowed-value")
        .env("STRIPPED_VAR", "must-not-leak")
        .env("UNSET_VAR", "must-be-removed")
        .env("NON_UTF8_AMBIENT", non_utf8_val)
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
    assert_eq!(runtime["api_key"], "vault-injected-secret-token");

    // 4c. HIGH-R1: Profile symlink (`profile-bin/onix-probe -> <out>/bin/onix-probe`) must work
    // seamlessly for direct OS kernel shebang execution, `mantle wrap verify`, and `inspect`!
    let profile_bin_dir = tmp.path().join("profile-bin");
    fs::create_dir_all(&profile_bin_dir).expect("create profile-bin");
    let profile_symlink = profile_bin_dir.join("onix-probe");
    symlink(&bin_path, &profile_symlink).expect("create profile symlink");
    let sym_exec_out = StdCommand::new(&profile_symlink)
        .args(["--help", "via-profile-symlink"])
        .env("ASPEN_VAULT_SOCKET", &sock_path)
        .env("KEPT_VAR", "symlink-ok")
        .output()
        .expect("execute sealed wrapper via profile symlink");
    vault_thread.join().expect("vault server thread");
    assert!(
        sym_exec_out.status.success(),
        "HIGH-R1: profile symlink shebang exec failed (status={:?}):\nstderr: {}",
        sym_exec_out.status,
        String::from_utf8_lossy(&sym_exec_out.stderr),
    );
    let sym_runtime = parse_json_stdout(&sym_exec_out.stdout);
    assert_eq!(sym_runtime["kept"], "symlink-ok");
    assert_eq!(sym_runtime["api_key"], "vault-injected-secret-token");
    assert_eq!(
        sym_runtime["args"],
        serde_json::json!([
            "--from-pre-a",
            expected_cfg_file,
            "--from-pre-b",
            "--help",
            "via-profile-symlink",
            "--from-post"
        ])
    );
    mantle_cmd().args(["wrap", "verify"]).arg(&profile_symlink).assert().success();
    mantle_cmd().args(["wrap", "inspect"]).arg(&profile_symlink).arg("--json").assert().success();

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

    // 6. HIGH-1 + LOW-2: Tampering config file causes BOTH `mantle wrap verify` AND direct OS
    // shebang execution to FAIL with exit code 1!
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

    let tampered_cfg_exec = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_SOCKET", &sock_path)
        .output()
        .expect("exec wrapper with tampered config");
    assert_eq!(
        tampered_cfg_exec.status.code(),
        Some(1),
        "HIGH-1: direct shebang exec must exit 1 when config file is tampered"
    );

    // 6b. HIGH-1: Replacing config file with a symlink causes direct shebang execution to exit 1!
    let decoy = tmp.path().join("decoy-settings.toml");
    write_file(&decoy, "theme = \"onix-wrap\"\n");
    fs::remove_file(&settings_file).expect("remove settings");
    symlink(&decoy, &settings_file).expect("symlink settings");
    let symlink_cfg_exec = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_SOCKET", &sock_path)
        .output()
        .expect("exec wrapper with symlinked config");
    assert_eq!(
        symlink_cfg_exec.status.code(),
        Some(1),
        "HIGH-1: direct shebang exec must exit 1 when config file is replaced with a symlink"
    );
    fs::remove_file(&settings_file).expect("remove symlink");

    // 6c. LOW-2: Unsafe mode bits (world-writable 0646 on config file, or non-exec / world-writable
    // on sealed_bin) cause `mantle wrap verify` to exit 1!
    fs::write(&settings_file, "theme = \"onix-wrap\"\n").expect("restore config file");
    fs::set_permissions(&settings_file, fs::Permissions::from_mode(0o646)).expect("chmod world-writable");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().code(1);
    fs::set_permissions(&settings_file, fs::Permissions::from_mode(0o440)).expect("restore 0440");

    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o644)).expect("chmod bin non-exec");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().code(1);
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o757)).expect("chmod bin world-writable");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().code(1);
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).expect("restore 0755");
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

#[cfg(unix)]
#[test]
fn wrap_run_materializes_ephemeral_config_resolves_vault_forwards_exit_code_and_cleans_up() {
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
                "content": "def --wrapped main [...rest: string] {\n  let msg = (open --raw $\"($env.EPHEMERAL_DIR)/msg.txt\" | str trim)\n  print ({ dir: $env.EPHEMERAL_DIR, msg: $msg, args: $rest, token: ($env.RUN_TOKEN? | default null) } | to json -r)\n  exit 42\n}\n",
                "permissions": "0444"
            }
        },
        "credentials": {
            "run_token": {
                "provider": "aspen-vault-socket",
                "scope": "fleet-http",
                "artifact": "run-secret",
                "env_var": "RUN_TOKEN"
            }
        }
    });
    write_file(&spec_path, &serde_json::to_string_pretty(&spec).expect("json"));

    // Fail-closed (exit 1) when vault socket is absent.
    mantle_cmd()
        .env("ASPEN_VAULT_SOCKET", tmp.path().join("absent.sock"))
        .env("XDG_RUNTIME_DIR", tmp.path().join("empty-xdg"))
        .args(["wrap", "run"])
        .arg(&spec_path)
        .assert()
        .code(1);

    // Live mock vault socket -> injects RUN_TOKEN, forwards exit code 42, cleans up 0700 temp dir!
    let sock_path = tmp.path().join("run-vault.sock");
    let vault_thread = spawn_mock_aspen_vault(&sock_path, "fleet-http", "run-secret", "ephemeral-vault-value", 1);
    let out = mantle_cmd()
        .env("ASPEN_VAULT_SOCKET", &sock_path)
        .args(["wrap", "run"])
        .arg(&spec_path)
        .args(["--", "--help", "--custom-flag", "arg1"])
        .assert()
        .code(42)
        .get_output()
        .stdout
        .clone();
    vault_thread.join().expect("vault thread");

    let payload = parse_json_stdout(&out);
    assert_eq!(payload["msg"], "ephemeral-secret-free-config");
    assert_eq!(payload["token"], "ephemeral-vault-value");
    assert_eq!(payload["args"], serde_json::json!(["--help", "--custom-flag", "arg1"]));
    let ephemeral_dir = PathBuf::from(payload["dir"].as_str().expect("dir"));
    assert!(
        !ephemeral_dir.exists(),
        "ephemeral 0700 config dir '{}' must be cleaned up on exit",
        ephemeral_dir.display()
    );
}

#[cfg(unix)]
#[test]
fn wrap_build_rejects_symlink_escapes_in_out_bin_and_config_dirs() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let spec_path = tmp.path().join("simple.json");
    write_file(
        &spec_path,
        r#"{
  "schema": "mantle.wrapper.v1",
  "version": 1,
  "name": "sym-test",
  "bin_name": "sym-test",
  "executable": "/usr/bin/env",
  "config_files": {
    "app.toml": { "content": "k = 1\n", "permissions": "0444" }
  }
}"#,
    );

    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside");

    // 1. `<out>` itself is a symlink -> rejected
    let out_sym = tmp.path().join("out-sym");
    symlink(&outside, &out_sym).expect("symlink out");
    mantle_cmd().args(["wrap", "build"]).arg(&spec_path).arg("--out").arg(&out_sym).assert().failure();

    // 2. `<out>/bin` is a symlink -> rejected
    let out_bin_sym = tmp.path().join("out-bin-sym");
    fs::create_dir_all(&out_bin_sym).expect("create out_bin_sym");
    symlink(&outside, out_bin_sym.join("bin")).expect("symlink bin");
    mantle_cmd()
        .args(["wrap", "build"])
        .arg(&spec_path)
        .arg("--out")
        .arg(&out_bin_sym)
        .assert()
        .failure();

    // 3. `<out>/config` is a symlink -> rejected
    let out_cfg_sym = tmp.path().join("out-cfg-sym");
    fs::create_dir_all(&out_cfg_sym).expect("create out_cfg_sym");
    symlink(&outside, out_cfg_sym.join("config")).expect("symlink config");
    mantle_cmd()
        .args(["wrap", "build"])
        .arg(&spec_path)
        .arg("--out")
        .arg(&out_cfg_sym)
        .assert()
        .failure();
    assert!(!outside.join("app.toml").exists(), "symlinked config dir must never be written to");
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
