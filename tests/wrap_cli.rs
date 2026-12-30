use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use assert_cmd::Command;
use base64::Engine;
use serde::Deserialize;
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
    let raw = find_raw_executable_in_path(name);
    fs::canonicalize(&raw).unwrap_or(raw)
}

fn find_raw_executable_in_path(name: &str) -> PathBuf {
    let path_var = std::env::var_os("PATH").expect("PATH must be set");
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedVaultFetchRequest {
    id: String,
    unit: String,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    capability_token: Option<String>,
    #[serde(default)]
    measured_uki_blake3: Option<String>,
}

struct MockIrohVaultServer {
    addr_uri: String,
    endpoint_id: iroh::EndpointId,
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockIrohVaultServer {
    fn start(
        allowed_client_id: iroh::EndpointId,
        expected_id: &'static str,
        expected_unit: &'static str,
        secret_plaintext: &'static str,
    ) -> Self {
        let mut server_seed = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut server_seed);
        let server_key = iroh::SecretKey::from_bytes(&server_seed);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(iroh::EndpointId, SocketAddr)>();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("mock iroh runtime");
            rt.block_on(async move {
                let bind_addr: SocketAddr = "127.0.0.1:0".parse().expect("loopback addr");
                let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .relay_mode(iroh::RelayMode::Disabled)
                    .secret_key(server_key)
                    .alpns(vec![b"/onix/secrets/1".to_vec()])
                    .clear_ip_transports()
                    .bind_addr(bind_addr)
                    .expect("configure bind addr")
                    .bind()
                    .await
                    .expect("bind mock vault iroh endpoint");

                let endpoint_id = endpoint.id();
                let local_addr = endpoint.addr().ip_addrs().next().copied().expect("bound ip addr");
                ready_tx.send((endpoint_id, local_addr)).expect("send ready");

                let mut shutdown_rx = shutdown_rx;
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => {
                            break;
                        }
                        incoming = endpoint.accept() => {
                            let Some(incoming) = incoming else {
                                break;
                            };
                            if stop_clone.load(Ordering::Relaxed) {
                                break;
                            }
                            tokio::spawn(async move {
                                let Ok(conn) = incoming.await else {
                                    return;
                                };
                                if conn.alpn() != b"/onix/secrets/1" {
                                    conn.close(1_u32.into(), b"bad alpn");
                                    return;
                                }
                                let peer_id = conn.remote_id();
                                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                                    let Ok(req_bytes) = recv.read_to_end(64 * 1024).await else {
                                        break;
                                    };
                                    let resp_json = if peer_id != allowed_client_id {
                                        serde_json::json!({
                                            "status": 403,
                                            "error": {
                                                "code": "secret_unauthorized",
                                                "message": "peer endpoint id is not enrolled"
                                            }
                                        })
                                    } else {
                                        match serde_json::from_slice::<ExpectedVaultFetchRequest>(&req_bytes) {
                                            Ok(req) => {
                                                let _ = (&req.capability_token, &req.measured_uki_blake3);
                                                if let Some(unexpected_machine) = req.machine.as_deref() {
                                                    serde_json::json!({
                                                        "status": 403,
                                                        "error": {
                                                            "code": "secret_machine_spoof",
                                                            "message": format!("unexpected server machine stamped in request: {unexpected_machine}")
                                                        }
                                                    })
                                                } else if req.id == expected_id && req.unit == expected_unit {
                                                    let b64 = base64::engine::general_purpose::STANDARD
                                                        .encode(secret_plaintext.as_bytes());
                                                    serde_json::json!({
                                                        "status": 200,
                                                        "id_canonical": req.id,
                                                        "plaintext_b64": b64
                                                    })
                                                } else {
                                                    serde_json::json!({
                                                        "status": 403,
                                                        "error": {
                                                            "code": "secret_acl_denied",
                                                            "message": format!("denied id={} unit={}", req.id, req.unit)
                                                        }
                                                    })
                                                }
                                            }
                                            Err(err) => serde_json::json!({
                                                "status": 400,
                                                "error": {
                                                    "code": "secret_bad_request",
                                                    "message": err.to_string()
                                                }
                                            }),
                                        }
                                    };
                                    let encoded = serde_json::to_vec(&resp_json).expect("encode resp");
                                    let _ = send.write_all(&encoded).await;
                                    let _ = send.finish();
                                    let _ = send.stopped().await;
                                }
                            });
                        }
                    }
                }
                endpoint.close().await;
            });
        });

        let (endpoint_id, listen_addr) = ready_rx.recv().expect("receive mock server addr");
        let addr_uri = format!("iroh://{endpoint_id}@{listen_addr}");
        Self {
            addr_uri,
            endpoint_id,
            listen_addr,
            stop,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        }
    }
}

impl Drop for MockIrohVaultServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn generate_client_key_file(dir: &Path, name: &str) -> (PathBuf, iroh::EndpointId) {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
    let key = iroh::SecretKey::from_bytes(&seed);
    let path = dir.join(name);
    let hex = data_encoding::HEXLOWER.encode(&seed);
    write_file(&path, &format!("{hex}\n"));
    (path, key.public())
}

#[cfg(unix)]
#[test]
fn nickel_spec_inspect_build_kernel_shebang_exec_and_verify_over_iroh() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let nu_bin = find_executable_in_path("nu");
    let spec_path = tmp.path().join("probe.ncl");
    let out_dir = tmp.path().join("out");

    let (client_key_path, client_id) = generate_client_key_file(tmp.path(), "client.key");
    let (rogue_key_path, _rogue_id) = generate_client_key_file(tmp.path(), "rogue.key");
    let vault = MockIrohVaultServer::start(
        client_id,
        "machine:aspen3/probe-app/api.token",
        "probe-app.service",
        "vault-injected-iroh-secret",
    );

    let ncl = format!(
        r#"let app_name = "onix-probe" in
{{
  schema = "mantle.wrapper.v1",
  version = 1,
  name = app_name,
  bin_name = "onix-probe",
  executable = "{}",
  clean_env = true,
  env_keep = ["KEPT_VAR", "UNSET_VAR", "HOME", "ASPEN_VAULT_IROH_ADDR", "ASPEN_VAULT_IROH_KEY_FILE", "ASPEN_VAULT_IROH_TRANSPORT_JSON"],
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
      provider = "aspen-vault-iroh",
      scope = "machine:aspen3",
      artifact = "probe-app",
      file = "api.token",
      unit = "probe-app.service",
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
    assert_eq!(inspect_spec["credentials"]["api_key"]["provider"], "aspen-vault-iroh");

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

    let sealed_raw = fs::read_to_string(&bin_path).expect("read sealed bin");
    let first_line = sealed_raw.lines().next().expect("shebang line");
    assert!(first_line.starts_with("#!/"));
    assert!(first_line.ends_with(" wrap-exec"));
    assert!(!sealed_raw.contains("/bin/sh"));
    assert_eq!(fs::metadata(&bin_path).expect("bin meta").permissions().mode() & 0o777, 0o755);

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

    // 4a. Fail-closed on HTTP URL in ASPEN_VAULT_IROH_ADDR, wrong EndpointId, and unauthorized key!
    let http_fail = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_IROH_ADDR", format!("http://{}", vault.listen_addr))
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .output()
        .expect("exec with http url");
    assert_eq!(http_fail.status.code(), Some(1), "HTTP URL must fail closed");

    let (_, wrong_server_id) = generate_client_key_file(tmp.path(), "wrong-server.key");
    let wrong_id_fail = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_IROH_ADDR", format!("iroh://{wrong_server_id}@{}", vault.listen_addr))
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .output()
        .expect("exec with wrong server endpoint id");
    assert_eq!(wrong_id_fail.status.code(), Some(1), "wrong server EndpointId must fail closed");

    let unauth_fail = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
        .env("ASPEN_VAULT_IROH_KEY_FILE", &rogue_key_path)
        .output()
        .expect("exec with unauthorized client key");
    assert_eq!(unauth_fail.status.code(), Some(1), "403 unknown client key must fail closed");
    let unauth_stderr = String::from_utf8_lossy(&unauth_fail.stderr);
    assert!(
        unauth_stderr.contains("status=403")
            && unauth_stderr.contains("code=secret_unauthorized")
            && unauth_stderr.contains("peer endpoint id is not enrolled"),
        "HIGH-A: nested aspen-vault error status/code/message must be surfaced, got: {unauth_stderr}"
    );

    // 4b. DIRECT OS KERNEL SHEBANG EXECUTION over real Iroh QUIC ALPN /onix/secrets/1!
    let non_utf8_val = OsStr::from_bytes(b"\xff\xfenon-utf8-ambient");
    let exec_out = StdCommand::new(&bin_path)
        .args(["--help", "-v", "--json", "foo"])
        .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .env("KEPT_VAR", "allowed-value")
        .env("STRIPPED_VAR", "must-not-leak")
        .env("UNSET_VAR", "must-be-removed")
        .env("NON_UTF8_AMBIENT", non_utf8_val)
        .output()
        .expect("execute sealed wrapper via OS kernel shebang");
    assert!(
        exec_out.status.success(),
        "direct shebang exec over Iroh failed (status={:?}):\nstdout: {}\nstderr: {}",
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
    assert_eq!(runtime["api_key"], "vault-injected-iroh-secret");

    // 4c. Auto-discovery via ASPEN_VAULT_IROH_TRANSPORT_JSON (with server "machine": "aspen3-server"
    //     that MUST NOT be stamped into VaultFetchRequest.machine!) + profile symlink execution!
    let transport_json = tmp.path().join("iroh-transport.json");
    write_file(
        &transport_json,
        &serde_json::json!({
            "enabled": true,
            "self_endpoint_id": vault.endpoint_id.to_string(),
            "iroh_listen": vault.listen_addr.to_string(),
            "machine": "aspen3-server",
            "extra_ignored_field": true
        })
        .to_string(),
    );
    let profile_bin_dir = tmp.path().join("profile-bin");
    fs::create_dir_all(&profile_bin_dir).expect("create profile-bin");
    let profile_symlink = profile_bin_dir.join("onix-probe");
    symlink(&bin_path, &profile_symlink).expect("create profile symlink");
    let sym_exec_out = StdCommand::new(&profile_symlink)
        .args(["--help", "via-profile-symlink"])
        .env_remove("ASPEN_VAULT_IROH_ADDR")
        .env_remove("ASPEN_VAULT_MACHINE")
        .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .env("KEPT_VAR", "symlink-ok")
        .output()
        .expect("execute sealed wrapper via profile symlink");
    assert!(
        sym_exec_out.status.success(),
        "profile symlink exec via transport JSON failed: {}",
        String::from_utf8_lossy(&sym_exec_out.stderr),
    );
    let sym_runtime = parse_json_stdout(&sym_exec_out.stdout);
    assert_eq!(sym_runtime["kept"], "symlink-ok");
    assert_eq!(sym_runtime["api_key"], "vault-injected-iroh-secret");

    // 5. `mantle wrap verify` + tamper checks
    mantle_cmd().args(["wrap", "verify"]).arg(&profile_symlink).assert().success();
    let settings_file = cfg_dir.join("settings.toml");
    fs::set_permissions(&settings_file, fs::Permissions::from_mode(0o640)).expect("chmod writable");
    fs::write(&settings_file, "theme = \"tampered\"\n").expect("tamper config file");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().code(1);

    let tampered_cfg_exec = StdCommand::new(&bin_path)
        .arg("--help")
        .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .output()
        .expect("exec wrapper with tampered config");
    assert_eq!(tampered_cfg_exec.status.code(), Some(1));

    let tampered_bin = sealed_raw.replace("--from-post", "--evil-flag");
    fs::write(&bin_path, tampered_bin).expect("tamper sealed executable");
    mantle_cmd().args(["wrap", "verify"]).arg(&bin_path).assert().code(1);
    let tampered_exec = StdCommand::new(&bin_path).arg("--help").output().expect("run tampered wrapper");
    assert_eq!(tampered_exec.status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn wrap_run_and_ergonomic_argv0_env_default_chdir_and_store_symlink_resolution() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let nu_bin = find_executable_in_path("nu");
    let spec_path = tmp.path().join("ephemeral.json");

    let (client_key_path, client_id) = generate_client_key_file(tmp.path(), "run-client.key");
    let vault = MockIrohVaultServer::start(client_id, "shared/run-app/token.txt", "run-app", "ephemeral-iroh-value");

    // Create a profile-style symlink to `nu_bin` to verify build-time store canonicalization.
    let profile_link = tmp.path().join("fake-profile-nu");
    symlink(&nu_bin, &profile_link).expect("symlink to nu");

    let spec = serde_json::json!({
        "schema": "mantle.wrapper.v1",
        "version": 1,
        "name": "ephemeral-probe",
        "bin_name": "ephemeral-probe",
        "executable": profile_link.display().to_string(),
        "argv0": "custom-argv0-name",
        "chdir": "${CONFIG_DIR}/subdir",
        "env_default": {
            "DEFAULT_UNSET": "from-default-${CONFIG_DIR}",
            "DEFAULT_INHERITED": "should-not-override"
        },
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
            "subdir/msg.txt": {
                "content": "ephemeral-secret-free-config\n",
                "permissions": "0400"
            },
            "run.nu": {
                "content": "def --wrapped main [...rest: string] {\n  let msg = (open --raw msg.txt | str trim)\n  let argv0 = (open --raw /proc/self/cmdline | split row (char nul) | first)\n  print ({ dir: $env.EPHEMERAL_DIR, pwd: $env.PWD, argv0: $argv0, msg: $msg, args: $rest, def_unset: $env.DEFAULT_UNSET, def_inherited: $env.DEFAULT_INHERITED, token: ($env.RUN_TOKEN? | default null) } | to json -r)\n  exit 42\n}\n",
                "permissions": "0444"
            }
        },
        "credentials": {
            "run_token": {
                "provider": "aspen-vault-iroh",
                "scope": "shared",
                "artifact": "run-app",
                "file": "token.txt",
                "unit": "run-app",
                "env_var": "RUN_TOKEN"
            }
        }
    });
    write_file(&spec_path, &serde_json::to_string_pretty(&spec).expect("json"));

    // 1. Fail-closed (exit 1) when vault target is missing.
    mantle_cmd()
        .env_remove("ASPEN_VAULT_IROH_ADDR")
        .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", tmp.path().join("missing-transport.json"))
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .args(["wrap", "run"])
        .arg(&spec_path)
        .assert()
        .code(1);

    // 2. Live Iroh vault -> verifies argv0, chdir (${CONFIG_DIR}/subdir), env_default, RUN_TOKEN, exit
    //    code 42, and 0700 temp dir cleanup!
    let out = mantle_cmd()
        .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
        .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key_path)
        .env("DEFAULT_INHERITED", "caller-wins")
        .env_remove("DEFAULT_UNSET")
        .args(["wrap", "run"])
        .arg(&spec_path)
        .args(["--", "--help", "arg1"])
        .assert()
        .code(42)
        .get_output()
        .stdout
        .clone();

    let payload = parse_json_stdout(&out);
    assert_eq!(payload["msg"], "ephemeral-secret-free-config");
    assert_eq!(payload["argv0"], "custom-argv0-name");
    assert_eq!(payload["def_inherited"], "caller-wins");
    let ephemeral_dir = PathBuf::from(payload["dir"].as_str().expect("dir"));
    assert_eq!(payload["def_unset"], format!("from-default-{}", ephemeral_dir.display()));
    assert_eq!(payload["pwd"], ephemeral_dir.join("subdir").display().to_string());
    assert_eq!(payload["token"], "ephemeral-iroh-value");
    assert_eq!(payload["args"], serde_json::json!(["--help", "arg1"]));
    assert!(!ephemeral_dir.exists(), "ephemeral 0700 config dir must be cleaned up on exit");

    // 3. Build-time canonicalization of symlinks pointing into /nix/store/ or /mantle/store/
    let build_out = tmp.path().join("built-canon");
    let built = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "build"])
            .arg(&spec_path)
            .arg("--out")
            .arg(&build_out)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    let built_bin = PathBuf::from(built["bin_path"].as_str().expect("bin_path"));
    let inspected = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "inspect"])
            .arg(&built_bin)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    let nu_str = nu_bin.display().to_string();
    if nu_str.starts_with("/nix/store/") || nu_str.starts_with("/mantle/store/") {
        assert_eq!(
            inspected["executable"].as_str(),
            Some(nu_str.as_str()),
            "mantle wrap build must resolve profile symlink to canonical immutable store path"
        );
    }
    assert_eq!(inspected["argv0"], "custom-argv0-name");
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

    let out_sym = tmp.path().join("out-sym");
    symlink(&outside, &out_sym).expect("symlink out");
    mantle_cmd().args(["wrap", "build"]).arg(&spec_path).arg("--out").arg(&out_sym).assert().failure();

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
    assert!(!outside.join("app.toml").exists());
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

#[cfg(unix)]
#[test]
fn wrap_exec_env_default_preserves_inherited_non_utf8_value() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    // Use an un-canonicalized `env` symlink (works identically for GNU coreutils single-binary,
    // uutils-coreutils, BusyBox multicall, and standalone `env` inside or outside Nix devshells).
    let raw_env = find_raw_executable_in_path("env");
    let env_symlink = tmp.path().join("bin").join("env");
    fs::create_dir_all(env_symlink.parent().expect("parent")).expect("create bin dir");
    symlink(&raw_env, &env_symlink).expect("symlink env");

    let spec_path = tmp.path().join("non-utf8-default.json");
    write_file(
        &spec_path,
        &serde_json::json!({
            "schema": "mantle.wrapper.v1",
            "version": 1,
            "name": "non-utf8-probe",
            "bin_name": "non-utf8-probe",
            "executable": env_symlink.display().to_string(),
            "chdir": "/",
            "clean_env": false,
            "env_default": {
                "NON_UTF8_DEFAULT": "should-not-override",
                "MISSING_DEFAULT": "desk-mode"
            },
            "flags": [
                {
                    "id": "dump-env",
                    "args": ["-0"],
                    "before": ["user-args"]
                }
            ]
        })
        .to_string(),
    );

    // Build sealed wrapper so `resolve_immutable_store_executable` canonicalizes `bin/env` ->
    // `/nix/store/.../coreutils` while preserving `argv0 = "env"` automatically!
    let out_dir = tmp.path().join("out");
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
    let bin_path = PathBuf::from(build_json["bin_path"].as_str().expect("bin_path"));

    let raw_val = OsStr::from_bytes(b"\xff\xfecaller-raw-bytes");
    let built_exec = StdCommand::new(&bin_path)
        .env("NON_UTF8_DEFAULT", raw_val)
        .env_remove("MISSING_DEFAULT")
        .output()
        .expect("execute built env wrapper");
    assert!(
        built_exec.status.success(),
        "sealed env wrapper failed (status={:?}): {}",
        built_exec.status,
        String::from_utf8_lossy(&built_exec.stderr)
    );

    for env_bytes in [
        // 1. Ephemeral `mantle wrap run` via the un-canonicalized `env` symlink
        mantle_cmd()
            .env("NON_UTF8_DEFAULT", raw_val)
            .env_remove("MISSING_DEFAULT")
            .args(["wrap", "run"])
            .arg(&spec_path)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
        // 2. Sealed kernel-shebang execution after store canonicalization + multicall preservation
        built_exec.stdout,
    ] {
        let expected_entry = b"NON_UTF8_DEFAULT=\xff\xfecaller-raw-bytes\0";
        assert!(
            env_bytes.windows(expected_entry.len()).any(|w| w == expected_entry),
            "LOW-B: env_default must preserve inherited non-UTF-8 value; environ={:?}",
            String::from_utf8_lossy(&env_bytes)
        );
        let forbidden_override = b"NON_UTF8_DEFAULT=should-not-override";
        assert!(
            !env_bytes.windows(forbidden_override.len()).any(|w| w == forbidden_override),
            "LOW-B: env_default must not overwrite inherited non-UTF-8 value"
        );
        let expected_missing = b"MISSING_DEFAULT=desk-mode\0";
        assert!(
            env_bytes.windows(expected_missing.len()).any(|w| w == expected_missing),
            "unset env_default with non-secret 'desk-mode' value must still apply"
        );
    }
}

#[cfg(unix)]
#[test]
fn wrap_build_preserves_multicall_symlink_argv0_on_store_canonicalization() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let nu_bin = find_executable_in_path("nu");
    let nu_str = nu_bin.display().to_string();
    let is_immutable_store = nu_str.starts_with("/nix/store/") || nu_str.starts_with("/mantle/store/");

    // Create a multicall-style symlink whose basename differs from `nu`'s canonical basename.
    let alias_link = tmp.path().join("multicall-nu-alias");
    symlink(&nu_bin, &alias_link).expect("symlink multicall alias");

    let spec_path = tmp.path().join("multicall.json");
    write_file(
        &spec_path,
        &serde_json::json!({
            "schema": "mantle.wrapper.v1",
            "version": 1,
            "name": "multicall-probe",
            "bin_name": "multicall-probe",
            "executable": alias_link.display().to_string(),
            "flags": [
                {
                    "id": "script",
                    "args": ["${CONFIG_DIR}/argv0.nu"],
                    "before": ["user-args"]
                }
            ],
            "config_files": {
                "argv0.nu": {
                    "content": "def main [] {\n  let argv0 = (open --raw /proc/self/cmdline | split row (char nul) | first)\n  print ({ argv0: $argv0 } | to json -r)\n}\n",
                    "permissions": "0444"
                }
            }
        })
        .to_string(),
    );

    let out_dir = tmp.path().join("out");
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
    let bin_path = PathBuf::from(build_json["bin_path"].as_str().expect("bin_path"));
    let inspected = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "inspect"])
            .arg(&bin_path)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );

    if is_immutable_store {
        assert_eq!(inspected["executable"].as_str(), Some(nu_str.as_str()));
        assert_eq!(
            inspected["argv0"].as_str(),
            Some("multicall-nu-alias"),
            "LOW-B: canonicalizing a symlink with a different basename must preserve argv0 automatically"
        );
    }

    let exec_out = StdCommand::new(&bin_path).output().expect("execute multicall sealed wrapper");
    assert!(
        exec_out.status.success(),
        "multicall wrapper exec failed: {}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    let runtime = parse_json_stdout(&exec_out.stdout);
    let observed_argv0 = runtime["argv0"].as_str().expect("argv0 string");
    if is_immutable_store {
        assert_eq!(observed_argv0, "multicall-nu-alias");
    } else {
        assert!(observed_argv0.ends_with("multicall-nu-alias"));
    }

    // Same-basename symlink must NOT synthesize a redundant argv0.
    let same_name_dir = tmp.path().join("same-name");
    fs::create_dir_all(&same_name_dir).expect("create same-name dir");
    let same_name = nu_bin.file_name().expect("nu basename");
    let same_link = same_name_dir.join(same_name);
    symlink(&nu_bin, &same_link).expect("symlink same basename");
    let same_spec = tmp.path().join("same-name.json");
    write_file(
        &same_spec,
        &serde_json::json!({
            "schema": "mantle.wrapper.v1",
            "version": 1,
            "name": "same-name-probe",
            "bin_name": "same-name-probe",
            "executable": same_link.display().to_string()
        })
        .to_string(),
    );
    let same_out = tmp.path().join("same-out");
    let same_build = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "build"])
            .arg(&same_spec)
            .arg("--out")
            .arg(&same_out)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    let same_bin = PathBuf::from(same_build["bin_path"].as_str().expect("bin_path"));
    let same_inspected = parse_json_stdout(
        &mantle_cmd()
            .args(["wrap", "inspect"])
            .arg(&same_bin)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert!(
        same_inspected.get("argv0").is_none(),
        "same-basename symlink must leave argv0 unset, got {:?}",
        same_inspected.get("argv0")
    );
}
