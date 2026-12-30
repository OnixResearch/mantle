use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MockVaultFetchRequest {
    id: String,
    unit: String,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    capability_token: Option<String>,
    #[serde(default)]
    measured_uki_blake3: Option<String>,
}

struct MockHomeIrohVault {
    addr_uri: String,
    endpoint_id: iroh::EndpointId,
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHomeIrohVault {
    fn start(
        allowed_client_id: Option<iroh::EndpointId>,
        secrets: Vec<(&'static str, &'static str, &'static str)>,
    ) -> Self {
        let mut server_seed = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut server_seed);
        let server_key = iroh::SecretKey::from_bytes(&server_seed);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(iroh::EndpointId, SocketAddr)>();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let secrets = Arc::new(secrets);

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("mock iroh rt");
            rt.block_on(async move {
                let bind_addr: SocketAddr = "127.0.0.1:0".parse().expect("loopback");
                let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .relay_mode(iroh::RelayMode::Disabled)
                    .secret_key(server_key)
                    .alpns(vec![b"/onix/secrets/1".to_vec()])
                    .clear_ip_transports()
                    .bind_addr(bind_addr)
                    .expect("bind addr")
                    .bind()
                    .await
                    .expect("bind mock vault endpoint");
                let endpoint_id = endpoint.id();
                let local_addr = endpoint.addr().ip_addrs().next().copied().expect("local addr");
                ready_tx.send((endpoint_id, local_addr)).expect("send ready");

                let mut shutdown_rx = shutdown_rx;
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => break,
                        incoming = endpoint.accept() => {
                            let Some(incoming) = incoming else { break; };
                            if stop_clone.load(Ordering::Relaxed) { break; }
                            let secrets_ref = Arc::clone(&secrets);
                            tokio::spawn(async move {
                                let Ok(conn) = incoming.await else { return; };
                                if conn.alpn() != b"/onix/secrets/1" {
                                    conn.close(1_u32.into(), b"bad alpn");
                                    return;
                                }
                                let peer_id = conn.remote_id();
                                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                                    let Ok(req_bytes) = recv.read_to_end(64 * 1024).await else { break; };
                                    let resp = if allowed_client_id.is_some_and(|allowed| allowed != peer_id) {
                                        serde_json::json!({
                                            "status": 403,
                                            "error": {
                                                "code": "secret_unauthorized",
                                                "message": "unauthorized peer"
                                            }
                                        })
                                    } else {
                                        match serde_json::from_slice::<MockVaultFetchRequest>(&req_bytes) {
                                            Ok(req) => {
                                                let _ = (&req.capability_token, &req.measured_uki_blake3);
                                                if let Some(unexpected_machine) = req.machine.as_deref() {
                                                    serde_json::json!({
                                                        "status": 403,
                                                        "error": {
                                                            "code": "secret_machine_spoof",
                                                            "message": format!("unexpected machine field: {unexpected_machine}")
                                                        }
                                                    })
                                                } else if let Some((_, _, plaintext)) = secrets_ref
                                                    .iter()
                                                    .find(|(id, unit, _)| *id == req.id && *unit == req.unit)
                                                {
                                                    let b64 = base64::engine::general_purpose::STANDARD
                                                        .encode(plaintext.as_bytes());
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
                                                            "message": format!("denied {} for {}", req.id, req.unit)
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
                                    let encoded = serde_json::to_vec(&resp).expect("encode resp");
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

        let (endpoint_id, listen_addr) = ready_rx.recv().expect("ready");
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

impl Drop for MockHomeIrohVault {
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

fn generate_home_client_key(dir: &Path, name: &str) -> (PathBuf, iroh::EndpointId) {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
    let key = iroh::SecretKey::from_bytes(&seed);
    let path = dir.join(name);
    write_file(&path, &format!("{}\n", data_encoding::HEXLOWER.encode(&seed)));
    (path, key.public())
}

#[test]
fn pure_nickel_manifest_apply_three_tiers_and_early_cutoff_hooks() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let store = tmp.path().join("store");
    let pkg_rg = store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep");
    let pkg_fd = store.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-fd");
    write_file(&pkg_rg.join("bin/rg"), "#!/usr/bin/env true\n");
    write_file(&pkg_fd.join("bin/fd"), "#!/usr/bin/env true\n");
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
    {{ name = "ripgrep", store_path = "{}" }},
    "{}",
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
      provider = "aspen-vault-iroh",
      unit = "onix-sync.service",
      scope = "machine:aspen3",
      artifact = "swarm-news",
      file = "swarm.key",
      runtime_rel_path = "swarm-news/swarm.key",
    }},
  }},
  reload_hooks = {{
    "record-reload" = ["nu", "-c", "{}"],
  }},
}}
"#,
            pkg_rg.display(),
            pkg_fd.display(),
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
        .arg("--store-prefix")
        .arg(&store)
        .args([
            "--expect-generation",
            "empty",
            "--skip-preflight",
            "--skip-credentials",
            "--json",
        ])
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
            .arg("--store-prefix")
            .arg(&store)
            .args([
                "--expect-generation",
                "1",
                "--skip-preflight",
                "--skip-credentials",
                "--json",
            ])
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
            .arg("--store-prefix")
            .arg(&store)
            .args([
                "--expect-generation",
                "1",
                "--skip-preflight",
                "--skip-credentials",
                "--json",
            ])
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
            .arg("--store-prefix")
            .arg(&store)
            .args([
                "--expect-generation",
                "2",
                "--skip-preflight",
                "--skip-credentials",
                "--json",
            ])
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

#[cfg(unix)]
#[test]
fn symlinked_intermediate_parent_and_state_dir_escape_fail_closed_on_apply_and_rollback() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let outside = tmp.path().join("outside-victim");
    fs::create_dir_all(&outside).expect("mkdir outside");
    write_file(&outside.join("secret.conf"), "untouched-victim\n");

    // 1. Symlinked intermediate parent `$HOME/.config/app -> outside` must fail closed even with
    //    --adopt!
    fs::create_dir_all(home.join(".config")).expect("mkdir .config");
    symlink(&outside, home.join(".config/app")).expect("symlink intermediate parent");

    let manifest = tmp.path().join("escape.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app/secret.conf": { "mode": "immutable", "content": "overwritten\n" }
  }
}"#,
    );

    let fail_apply = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--adopt", "--json"])
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(fail_apply["ok"], false);
    assert_eq!(fail_apply["plan"]["conflicts"][0]["reason"]["kind"], "parent-path-is-not-directory");
    assert_eq!(fs::read_to_string(outside.join("secret.conf")).expect("outside untouched"), "untouched-victim\n");

    // 2. Symlinked default `.local/state` under `$HOME` must fail closed when --state-dir is omitted.
    let home_state_escape = tmp.path().join("home-state-escape");
    fs::create_dir_all(home_state_escape.join(".local")).expect("mkdir .local");
    symlink(&outside, home_state_escape.join(".local/state")).expect("symlink .local/state");
    mantle_cmd()
        .args(["home", "plan"])
        .arg(&manifest)
        .arg("--home")
        .arg(&home_state_escape)
        .assert()
        .failure();
    assert!(!outside.join("mantle-home").exists());

    // 3. Symlinked intermediate parent injected AFTER apply must block rollback even with --adopt!
    let home_rb = tmp.path().join("home-rb");
    let state_rb = tmp.path().join("state-rb");
    let m1 = tmp.path().join("rb1.json");
    let m2 = tmp.path().join("rb2.json");
    write_file(
        &m1,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app/secret.conf": { "mode": "immutable", "content": "gen1\n" }
  }
}"#,
    );
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app/secret.conf": { "mode": "immutable", "content": "gen2\n" }
  }
}"#,
    );
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m1)
        .arg("--home")
        .arg(&home_rb)
        .arg("--state-dir")
        .arg(&state_rb)
        .assert()
        .success();
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home_rb)
        .arg("--state-dir")
        .arg(&state_rb)
        .assert()
        .success();

    fs::remove_dir_all(home_rb.join(".config/app")).expect("rm .config/app");
    symlink(&outside, home_rb.join(".config/app")).expect("inject symlink before rollback");

    let fail_rb = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--adopt", "--json"])
            .arg("--home")
            .arg(&home_rb)
            .arg("--state-dir")
            .arg(&state_rb)
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(fail_rb["ok"], false);
    assert_eq!(fail_rb["plan"]["conflicts"][0]["reason"]["kind"], "parent-path-is-not-directory");
    assert_eq!(
        fs::read_to_string(outside.join("secret.conf")).expect("victim untouched after blocked rollback"),
        "untouched-victim\n"
    );
}

#[cfg(unix)]
#[test]
fn preflight_workflow_resolves_enclosing_repo_root_and_exports_mantle_bin_and_path() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let elsewhere = tmp.path().join("elsewhere");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let fake_bin = tmp.path().join("fake-bin");
    let log_file = tmp.path().join("lattice-invocations.jsonl");
    fs::create_dir_all(&elsewhere).expect("mkdir elsewhere");
    fs::create_dir_all(&fake_bin).expect("mkdir fake-bin");

    // Simulate a git worktree root (`.git` file) with nested manifest and repo-root workflow.
    write_file(&repo.join(".git"), "gitdir: /tmp/mock-gitdir\n");
    write_file(&repo.join("workflows/verify.ncl"), "{ meta = { name = \"repo-verify\" } }\n");
    let manifest = repo.join("modules/onix-home/brittonr.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "preflight_workflow": "workflows/verify.ncl",
  "files": {
    ".config/app.conf": { "mode": "immutable", "content": "verified\n" }
  }
}"#,
    );

    // Stub `lattice` implemented in Nushell (zero POSIX sh/bash).
    let fake_lattice = fake_bin.join("lattice");
    write_file(
        &fake_lattice,
        &format!(
            "#!/usr/bin/env nu\ndef --wrapped main [...args] {{\n  let rec = {{ cwd: $env.PWD, mantle_bin: ($env.MANTLE_BIN? | default ''), path_first: (($env.PATH | first) | default ''), args: $args }}\n  (($rec | to json --raw) + (char newline)) | save --append '{}'\n}}\n",
            log_file.display()
        ),
    );
    fs::set_permissions(&fake_lattice, fs::Permissions::from_mode(0o755)).expect("chmod fake lattice");

    // Build a PATH that has fake_bin + nu's dir, deliberately omitting mantle's directory.
    let mut path_entries = vec![fake_bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let test_path = std::env::join_paths(path_entries).expect("join PATH");

    let applied = parse_json_stdout(
        &mantle_cmd()
            .current_dir(&elsewhere)
            .env("PATH", &test_path)
            .env_remove("MANTLE_BIN")
            .args(["home", "apply"])
            .arg(&manifest)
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
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["preflight_ran"], true);
    assert_eq!(applied["active_generation"], 1);

    let log_text = fs::read_to_string(&log_file).expect("read lattice log");
    let rows: Vec<Value> = log_text.lines().map(|line| serde_json::from_str(line).expect("parse log row")).collect();
    assert_eq!(rows.len(), 2, "expected lattice import + lattice run");
    let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
    for row in &rows {
        let logged_cwd = fs::canonicalize(row["cwd"].as_str().expect("cwd")).expect("canon cwd");
        assert_eq!(logged_cwd, canonical_repo, "lattice must execute with repo root as cwd");
        let mantle_bin_str = row["mantle_bin"].as_str().expect("MANTLE_BIN");
        assert!(Path::new(mantle_bin_str).is_file(), "MANTLE_BIN must point to running mantle binary");
        let expected_bin_dir = Path::new(mantle_bin_str).parent().expect("bin dir");
        assert_eq!(
            Path::new(row["path_first"].as_str().expect("path_first")),
            expected_bin_dir,
            "current_exe().parent() must be prepended to PATH"
        );
    }
    let run_args: Vec<&str> =
        rows[1]["args"].as_array().expect("run args").iter().map(|v| v.as_str().expect("arg str")).collect();
    assert!(
        run_args.contains(&"repo-verify"),
        "expected extracted workflow name in lattice run args: {run_args:?}"
    );
    assert!(
        run_args.iter().any(|arg| arg.starts_with("MANTLE_BIN=")),
        "expected --env MANTLE_BIN=... in lattice run args: {run_args:?}"
    );

    // Symlinked workflow inside repo root must fail closed!
    let outside_wf = tmp.path().join("evil.ncl");
    write_file(&outside_wf, "{ meta = { name = \"evil\" } }\n");
    fs::remove_file(repo.join("workflows/verify.ncl")).expect("rm verify.ncl");
    symlink(&outside_wf, repo.join("workflows/verify.ncl")).expect("symlink verify.ncl");
    mantle_cmd()
        .current_dir(&elsewhere)
        .env("PATH", &test_path)
        .args(["home", "apply"])
        .arg(&manifest)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
}

#[cfg(unix)]
#[test]
fn state_dir_blobs_and_ledger_enforce_strict_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    // Pre-create state dir with overly permissive 0o755 to verify tightening to 0o700.
    fs::create_dir_all(&state).expect("mkdir state");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).expect("chmod 755");

    write_file(&home.join(".config/secret.conf"), "existing-secret-data\n");
    fs::set_permissions(home.join(".config/secret.conf"), fs::Permissions::from_mode(0o600)).expect("chmod 600");

    let manifest = tmp.path().join("priv.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/secret.conf": { "mode": "reactive", "content": "new-secret-data\n", "permissions": "0600" }
  }
}"#,
    );

    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--adopt", "--json"])
        .assert()
        .success();

    assert_eq!(fs::metadata(&state).expect("state meta").permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(state.join("blobs")).expect("blobs meta").permissions().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(state.join("generations.json")).expect("ledger meta").permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(home.join(".config/secret.conf")).expect("target meta").permissions().mode() & 0o777,
        0o600
    );
    let mut blob_count = 0usize;
    for entry in fs::read_dir(state.join("blobs")).expect("read blobs dir") {
        let entry = entry.expect("blob entry");
        let mode = entry.metadata().expect("blob meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o400, "blob {:?} must be 0o400, got 0o{:04o}", entry.path(), mode);
        blob_count += 1;
    }
    assert!(blob_count >= 2, "expected staged + backup blobs");
}

#[cfg(unix)]
#[test]
fn multi_generation_rollback_preserves_adopted_and_seeded_backups_and_gates_live_drift() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    // Unmanaged file present before Gen 1 and Gen 2.
    write_file(&home.join(".config/precious.conf"), "original-user-precious\n");
    fs::set_permissions(home.join(".config/precious.conf"), fs::Permissions::from_mode(0o600)).expect("chmod 600");

    // Gen 1 manages bar.conf + seeded seed.conf (NOT precious.conf).
    let m1 = tmp.path().join("m1.json");
    write_file(
        &m1,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/bar.conf": { "mode": "immutable", "content": "bar-v1\n" },
    ".config/seed.conf": { "mode": "seeded", "content": "seed-default\n" }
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
        .assert()
        .success();

    // User customizes seeded file.
    fs::write(home.join(".config/seed.conf"), "user-custom-seed\n").expect("customize seed");

    // Gen 2 adopts precious.conf AND switches seed.conf from seeded -> immutable with --adopt.
    let m2 = tmp.path().join("m2.json");
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/bar.conf": { "mode": "immutable", "content": "bar-v2\n" },
    ".config/precious.conf": { "mode": "immutable", "content": "managed-v2\n" },
    ".config/seed.conf": { "mode": "immutable", "content": "locked-v2\n" }
  }
}"#,
    );
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .arg("--adopt")
        .assert()
        .success();

    // Gen 3 updates bar.conf only (so Gen 3 backup_blobs has NO precious.conf or seed.conf).
    let m3 = tmp.path().join("m3.json");
    write_file(
        &m3,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/bar.conf": { "mode": "immutable", "content": "bar-v3\n" },
    ".config/precious.conf": { "mode": "immutable", "content": "managed-v2\n" },
    ".config/seed.conf": { "mode": "immutable", "content": "locked-v2\n" }
  }
}"#,
    );
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&m3)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .success();

    // Locally modify bar.conf on disk -> rollback --to 1 MUST fail closed without --adopt!
    fs::set_permissions(home.join(".config/bar.conf"), fs::Permissions::from_mode(0o644)).expect("chmod writable");
    fs::write(home.join(".config/bar.conf"), "local-live-edit\n").expect("drift bar.conf");

    let fail_rb = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "1", "--json"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(fail_rb["ok"], false);
    assert_eq!(fail_rb["active_generation"], 3);
    assert_eq!(fail_rb["plan"]["conflicts"].as_array().expect("conflicts").len(), 1);
    assert_eq!(fs::read_to_string(home.join(".config/bar.conf")).expect("drifted untouched"), "local-live-edit\n");

    // With --adopt: rollback --to 1 succeeds AND restores BOTH Gen 2 backups!
    let ok_rb = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "1", "--adopt", "--json"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(ok_rb["ok"], true);
    assert_eq!(ok_rb["active_generation"], 1);
    assert_eq!(fs::read_to_string(home.join(".config/bar.conf")).expect("bar v1"), "bar-v1\n");
    assert_eq!(
        fs::read_to_string(home.join(".config/precious.conf")).expect("precious restored"),
        "original-user-precious\n"
    );
    assert_eq!(
        fs::metadata(home.join(".config/precious.conf")).expect("precious perms").permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/seed.conf")).expect("seeded backup restored"),
        "user-custom-seed\n"
    );

    // Unmanaged file colliding with target generation 2 (precious.conf was restored to unmanaged
    // user file at gen 1) must fail closed when rolling forward to gen 2 without --adopt!
    let fail_fwd = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "2", "--json"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(fail_fwd["ok"], false);
    assert_eq!(fail_fwd["active_generation"], 1);
    assert!(
        fail_fwd["plan"]["conflicts"]
            .as_array()
            .expect("conflicts")
            .iter()
            .any(|c| c["path"] == ".config/precious.conf" && c["reason"]["kind"] == "unmanaged-regular-file")
    );
    assert_eq!(
        fs::read_to_string(home.join(".config/precious.conf")).expect("still original"),
        "original-user-precious\n"
    );

    // Tampered generations.json (shell hook or escaping unit path) must be rejected by CLI!
    let ledger_path = state.join("generations.json");
    let mut tampered: mantle_home_core::HomeLedger =
        serde_json::from_str(&fs::read_to_string(&ledger_path).expect("read ledger")).expect("parse ledger");
    tampered.generations.get_mut(&1).expect("gen 1").reload_hooks.insert(String::from("evil"), vec![
        String::from("env"),
        String::from("env"),
        String::from("sh"),
        String::from("-c"),
        String::from("id"),
    ]);
    fs::write(&ledger_path, serde_json::to_string_pretty(&tampered).expect("ser tampered")).expect("write tampered");
    mantle_cmd()
        .args(["home", "status"])
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
    mantle_cmd()
        .args(["home", "rollback", "--to", "2", "--adopt"])
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
}

#[test]
fn apply_prunes_oldest_non_active_generation_at_max_generations_limit() {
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
    ".config/app.conf": { "mode": "immutable", "content": "v1\n" }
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
        .assert()
        .success();

    // Expand ledger to MAX_GENERATIONS (1024) entries.
    let ledger_path = state.join("generations.json");
    let mut ledger: mantle_home_core::HomeLedger =
        serde_json::from_str(&fs::read_to_string(&ledger_path).expect("read ledger")).expect("parse ledger");
    let template = ledger.generations.get(&1).expect("gen 1").clone();
    let max_gens = u64::from(mantle_home_core::MAX_GENERATIONS);
    for id in 2..=max_gens {
        let mut rec = template.clone();
        rec.generation = id;
        rec.parent_generation = Some(id - 1);
        ledger.generations.insert(id, rec);
    }
    ledger.active_generation = Some(max_gens);
    ledger.next_generation = max_gens + 1;
    fs::write(&ledger_path, serde_json::to_string_pretty(&ledger).expect("ser ledger")).expect("write full ledger");

    // Applying generation 1025 must prune oldest non-active generation (1) and succeed cleanly!
    let m2 = tmp.path().join("g1025.json");
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/app.conf": { "mode": "immutable", "content": "v1025\n" }
  }
}"#,
    );
    let out = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&m2)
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
    assert_eq!(out["ok"], true);
    assert_eq!(out["active_generation"], max_gens + 1);
    let updated: mantle_home_core::HomeLedger =
        serde_json::from_str(&fs::read_to_string(&ledger_path).expect("read updated ledger")).expect("parse updated");
    assert_eq!(updated.generations.len(), usize::try_from(max_gens).expect("usize"));
    assert!(!updated.generations.contains_key(&1), "generation 1 must be pruned");
    assert!(updated.generations.contains_key(&(max_gens + 1)), "generation 1025 must exist");
}

#[cfg(unix)]
#[test]
fn cli_rejects_shell_bypasses_non_reactive_hooks_invalid_cred_unit_and_non_utf8_symlinks() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    // Shell bypasses & L1 schema constraints
    let bad_manifests = [
        (
            "chained-env.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","files":{".config/a":{"mode":"reactive","content":"x","reload_hook":"h"}},"reload_hooks":{"h":["env","env","sh","-c","id"]}}"#,
        ),
        (
            "busybox-sh.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","files":{".config/a":{"mode":"reactive","content":"x","reload_hook":"h"}},"reload_hooks":{"h":["busybox","sh","-c","id"]}}"#,
        ),
        (
            "non-reactive-hook.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","files":{".config/a":{"mode":"immutable","content":"x","reload_hook":"h"}},"reload_hooks":{"h":["niri","msg","action","load-config-file"]}}"#,
        ),
        (
            "bad-cred-unit.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","credentials":{"k":{"provider":"aspen-vault-iroh","unit":"../bad","scope":"shared","artifact":"tok","file":"k.key"}}}"#,
        ),
        (
            "legacy-cred-provider.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","credentials":{"k":{"provider":"aspen-vault-socket","unit":"u","scope":"shared","artifact":"tok","file":"k.key"}}}"#,
        ),
        (
            "bad-cred-scope.json",
            r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","credentials":{"k":{"provider":"aspen-vault-iroh","unit":"u","scope":"user","artifact":"tok","file":"k.key"}}}"#,
        ),
    ];
    for (name, body) in bad_manifests {
        let p = tmp.path().join(name);
        write_file(&p, body);
        mantle_cmd()
            .args(["home", "plan"])
            .arg(&p)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .assert()
            .failure();
    }

    // Non-UTF-8 symlink target in $HOME must fail closed (no lossy U+FFFD coercion).
    fs::create_dir_all(home.join(".config")).expect("mkdir .config");
    let non_utf8_target = OsStr::from_bytes(b"/tmp/non-utf8-\xff-target");
    symlink(non_utf8_target, home.join(".config/link.conf")).expect("create non-utf8 symlink");
    let good = tmp.path().join("good.json");
    write_file(
        &good,
        r#"{"schema":"mantle.home-manifest.v1","version":1,"user":"brittonr","files":{".config/link.conf":{"mode":"immutable","content":"clean\n"}}}"#,
    );
    mantle_cmd()
        .args(["home", "plan"])
        .arg(&good)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .failure();
}

#[cfg(unix)]
#[test]
fn user_unit_changes_trigger_best_effort_systemctl_user_daemon_reload() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let fake_bin = tmp.path().join("fake-bin");
    let xdg_runtime = tmp.path().join("xdg-runtime");
    let log_file = tmp.path().join("systemctl.log");
    fs::create_dir_all(&fake_bin).expect("mkdir fake-bin");
    fs::create_dir_all(&xdg_runtime).expect("mkdir xdg-runtime");

    let fake_systemctl = fake_bin.join("systemctl");
    write_file(
        &fake_systemctl,
        &format!(
            "#!/usr/bin/env nu\ndef --wrapped main [...args] {{\n  (($args | str join ' ') + (char newline)) | save --append '{}'\n}}\n",
            log_file.display()
        ),
    );
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).expect("chmod systemctl");

    let mut path_entries = vec![fake_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let test_path = std::env::join_paths(path_entries).expect("join PATH");

    // 1. Apply adding a user unit -> triggers `systemctl --user daemon-reload`.
    let m1 = tmp.path().join("u1.json");
    write_file(
        &m1,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": { ".config/a.conf": { "mode": "immutable", "content": "v1\n" } },
  "user_units": { "demo.service": "[Unit]\nDescription=v1\n" }
}"#,
    );
    mantle_cmd()
        .env("PATH", &test_path)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args(["home", "apply"])
        .arg(&m1)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log_file).expect("read log").lines().collect::<Vec<_>>(), vec![
        "--user daemon-reload"
    ]);

    // 2. Apply changing ONLY a regular file (NOT user_units) -> does NOT trigger daemon-reload!
    let m2 = tmp.path().join("u2.json");
    write_file(
        &m2,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": { ".config/a.conf": { "mode": "immutable", "content": "v2\n" } },
  "user_units": { "demo.service": "[Unit]\nDescription=v1\n" }
}"#,
    );
    mantle_cmd()
        .env("PATH", &test_path)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args(["home", "apply"])
        .arg(&m2)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log_file).expect("read log").lines().count(), 1);

    // 3. Apply changing user_units + rollback -> triggers daemon-reload on BOTH apply and rollback!
    let m3 = tmp.path().join("u3.json");
    write_file(
        &m3,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": { ".config/a.conf": { "mode": "immutable", "content": "v2\n" } },
  "user_units": { "demo.service": "[Unit]\nDescription=v3\n" }
}"#,
    );
    mantle_cmd()
        .env("PATH", &test_path)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args(["home", "apply"])
        .arg(&m3)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log_file).expect("read log").lines().count(), 2);

    mantle_cmd()
        .env("PATH", &test_path)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args(["home", "rollback"])
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&log_file).expect("read log").lines().count(), 3);
}

#[test]
#[cfg(unix)]
fn import_hm_end_to_end_eval_apply_doctor_and_drift_detection() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let hm_gen = tmp.path().join("hm-gen");
    let hm_files = hm_gen.join("home-files");

    // Immutable files (including tricky Nickel escaping chars and executable script).
    let tricky_fish = "set -gx PROMPT \"%{not_interp} \\%{lit} \\\"quoted\\\" \\\\ \t\r\n\x1b[32mgreen\x1b[0m\"\n";
    write_file(&hm_files.join(".config/fish/config.fish"), tricky_fish);
    write_file(&hm_files.join(".config/starship.toml"), "add_newline = false\n");
    let exec_script = hm_files.join(".local/bin/onix-hello");
    write_file(&exec_script, "#!/usr/bin/env nu\nprint 'hello'\n");
    fs::set_permissions(&exec_script, fs::Permissions::from_mode(0o755)).expect("chmod exec");

    // Reactive files (niri + helix -> populates niri-reload + onix-theme-seed).
    write_file(&hm_files.join(".config/niri/config.kdl"), "binds { Mod+Return { spawn \"rio\"; } }\n");
    write_file(&hm_files.join(".config/helix/config.toml"), "theme = \"onix\"\n");

    // Seeded files.
    write_file(&hm_files.join(".config/onix/local-overrides.kdl"), "// user overrides\n");
    write_file(&hm_files.join(".claude/settings.json"), "{\"theme\":\"dark\"}\n");

    // Systemd user unit.
    write_file(
        &hm_files.join(".config/systemd/user/onix-sync.service"),
        "[Unit]\nDescription=Sync\n[Service]\nExecStart=/usr/bin/true\n",
    );

    // Systemd .wants symlink for declared unit -> auto-populated into enabled_user_units!
    let wants_dir = hm_files.join(".config/systemd/user/default.target.wants");
    fs::create_dir_all(&wants_dir).expect("mkdir wants");
    symlink(hm_files.join(".config/systemd/user/onix-sync.service"), wants_dir.join("onix-sync.service"))
        .expect("wants symlink");

    // Entries that MUST be skipped cleanly:
    // 1. systemd .requires symlink dir entry
    let requires_dir = hm_files.join(".config/systemd/user/graphical-session.target.requires");
    fs::create_dir_all(&requires_dir).expect("mkdir requires");
    symlink(hm_files.join(".config/systemd/user/onix-sync.service"), requires_dir.join("onix-sync.service"))
        .expect("requires symlink");
    // 2. .hm-bak clutter
    write_file(&hm_files.join(".config/fish/config.fish.hm-bak"), "stale backup\n");
    // 3. Plaintext secrets (4 distinct patterns)
    write_file(&hm_files.join(".ssh/id_ed25519"), "PRIVATE_SSH_KEY_DO_NOT_IMPORT\n");
    write_file(&hm_files.join(".aws/credentials"), "AWS_SECRET_KEY_DO_NOT_IMPORT\n");
    write_file(&hm_files.join(".config/gh/api_token"), "GH_TOKEN_DO_NOT_IMPORT\n");
    write_file(&hm_files.join(".config/sops/secrets.yaml"), "SOPS_SECRET_DO_NOT_IMPORT\n");
    // 4. Binary file
    fs::write(hm_files.join(".config/fish/binary.bin"), [0x00, 0xff, 0xfe, 0x42]).expect("write binary");
    // 5. Oversized file (> 2 MiB)
    let huge = vec![b'x'; 2 * 1024 * 1024 + 32];
    fs::write(hm_files.join(".config/fish/huge.txt"), huge).expect("write huge");
    // 6. Symlink escaping generation root
    let outside = tmp.path().join("outside-file.txt");
    write_file(&outside, "OUTSIDE_SECRET_DO_NOT_TRAVERSE\n");
    symlink(&outside, hm_files.join(".config/escape.txt")).expect("escape symlink");

    // 1. `mantle home import-hm` writes Nickel manifest atomically and emits JSON summary.
    let imported_ncl = tmp.path().join("imported-home.ncl");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&hm_gen)
            .args(["--user", "brittonr"])
            .arg("--out")
            .arg(&imported_ncl)
            .args(["--format", "nickel", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["schema"], "mantle.home-import.v1");
    assert_eq!(import_json["format"], "nickel");
    assert_eq!(import_json["summary"]["immutable_count"], 3);
    assert_eq!(import_json["summary"]["reactive_count"], 2);
    assert_eq!(import_json["summary"]["seeded_count"], 2);
    assert_eq!(import_json["summary"]["user_units_count"], 1);
    assert_eq!(import_json["summary"]["skipped_secrets_count"], 4);
    assert_eq!(import_json["summary"]["skipped_count"], 9);
    assert!(import_json.get("manifest").is_none(), "manifest omitted when --out is specified");

    let ncl_source = fs::read_to_string(&imported_ncl).expect("read imported ncl");
    for forbidden in [
        "PRIVATE_SSH_KEY_DO_NOT_IMPORT",
        "AWS_SECRET_KEY_DO_NOT_IMPORT",
        "GH_TOKEN_DO_NOT_IMPORT",
        "SOPS_SECRET_DO_NOT_IMPORT",
        "OUTSIDE_SECRET_DO_NOT_TRAVERSE",
    ] {
        assert!(!ncl_source.contains(forbidden), "imported manifest leaked {forbidden}");
    }

    // 2. Round-trip the rendered Nickel manifest through `mantle eval` and `HomeManifest::parse_json`!
    let eval_stdout = mantle_cmd().args(["eval"]).arg(&imported_ncl).assert().success().get_output().stdout.clone();
    let eval_text = String::from_utf8(eval_stdout).expect("utf8 eval stdout");
    let eval_manifest = mantle_home_core::HomeManifest::parse_json(&eval_text).expect("parse_json after mantle eval");
    assert_eq!(eval_manifest.canonical_blake3(), import_json["manifest_blake3"]);
    assert_eq!(eval_manifest.files[".config/fish/config.fish"].content.as_deref(), Some(tricky_fish));
    assert_eq!(
        eval_manifest.enabled_user_units.get("onix-sync.service"),
        Some(&vec![String::from("default.target")])
    );

    // Also verify auto-discovery from `$HOME/.local/state/onixos/home-manager/current-generation`
    // and inline `manifest` when `--json` is used without `--out`.
    let fake_discover_home = tmp.path().join("discover-home");
    let auto_link = fake_discover_home.join(".local/state/onixos/home-manager/current-generation");
    fs::create_dir_all(auto_link.parent().expect("parent")).expect("mkdir auto-link parent");
    symlink(&hm_gen, &auto_link).expect("symlink current-generation");
    let auto_json = parse_json_stdout(
        &mantle_cmd()
            .env("HOME", &fake_discover_home)
            .env("USER", "brittonr")
            .args(["home", "import-hm", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(auto_json["manifest_blake3"], import_json["manifest_blake3"]);
    assert!(auto_json["manifest"].is_object(), "inline manifest included without --out");

    // 3. Apply the imported Nickel manifest to a fresh $HOME using stub hook binaries on PATH.
    let target_home = tmp.path().join("target-home");
    let state_dir = tmp.path().join("state");
    let fake_bin = tmp.path().join("fake-bin");
    let hook_log = tmp.path().join("hooks.log");
    fs::create_dir_all(&fake_bin).expect("mkdir fake-bin");
    for bin_name in ["niri", "onix-theme"] {
        let stub = fake_bin.join(bin_name);
        write_file(
            &stub,
            &format!(
                "#!/usr/bin/env nu\ndef --wrapped main [...args] {{\n  ('{bin_name} ' + ($args | str join ' ') + (char newline)) | save --append '{}'\n}}\n",
                hook_log.display()
            ),
        );
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }
    let mut path_entries = vec![fake_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let test_path = std::env::join_paths(path_entries).expect("join PATH");

    let apply_json = parse_json_stdout(
        &mantle_cmd()
            .env("PATH", &test_path)
            .args(["home", "apply"])
            .arg(&imported_ncl)
            .arg("--home")
            .arg(&target_home)
            .arg("--state-dir")
            .arg(&state_dir)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply_json["ok"], true);
    assert_eq!(apply_json["active_generation"], 1);
    assert_eq!(fs::read_to_string(target_home.join(".config/fish/config.fish")).expect("fish"), tricky_fish);
    let exec_mode = fs::symlink_metadata(target_home.join(".local/bin/onix-hello"))
        .expect("exec meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(exec_mode, 0o555, "executable immutable script must keep 0555");

    // 4. `mantle home doctor` reports completely healthy (exit 0).
    let doctor_clean = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", tmp.path().join("no-transport.json"))
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&target_home)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(doctor_clean["schema"], "mantle.home-doctor.v1");
    assert_eq!(doctor_clean["status"], "healthy");
    assert_eq!(doctor_clean["active_generation"], 1);
    assert_eq!(doctor_clean["summary"]["fail_count"], 0);
    assert_eq!(doctor_clean["summary"]["warn_count"], 0);
    assert_eq!(doctor_clean["summary"]["drift_count"], 0);

    // 5. Modify a reactive file (drift) and drop a `.hm-bak` file under `.config/` -> doctor catches
    //    BOTH as `degraded` (exit 0)!
    fs::write(target_home.join(".config/niri/config.kdl"), "// drifted locally\n").expect("drift niri");
    write_file(&target_home.join(".config/fish/old.hm-bak"), "clutter\n");

    let doctor_drifted = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", tmp.path().join("no-transport.json"))
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&target_home)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(doctor_drifted["status"], "degraded");
    assert_eq!(doctor_drifted["summary"]["drift_count"], 1);
    assert_eq!(doctor_drifted["summary"]["hm_bak_count"], 1);
    assert_eq!(doctor_drifted["summary"]["fail_count"], 0);
}

#[test]
#[cfg(unix)]
fn doctor_fails_nonzero_on_unhealthy_permissions_broken_symlink_and_corrupt_ledger() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let store_src = tmp.path().join("store-target.txt");
    write_file(&store_src, "immutable-store-payload\n");
    let src_b3 = blake3::hash(b"immutable-store-payload\n").to_hex().to_string();

    let manifest_path = tmp.path().join("home.json");
    write_file(
        &manifest_path,
        &format!(
            r#"{{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {{
    ".config/onix/imm.conf": {{ "mode": "immutable", "content": "locked\n" }},
    ".config/onix/linked.txt": {{ "mode": "immutable", "source_path": "{}", "blake3": "{}" }}
  }},
  "credentials": {{
    "swarm_key": {{
      "provider": "aspen-vault-iroh",
      "unit": "onix-sync.service",
      "scope": "machine:aspen3",
      "artifact": "swarm-news",
      "file": "swarm.key",
      "runtime_rel_path": "swarm-news/swarm.key"
    }}
  }}
}}"#,
            store_src.display(),
            src_b3
        ),
    );

    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest_path)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--skip-preflight", "--skip-credentials"])
        .assert()
        .success();

    // Missing Iroh vault endpoint with declared credentials -> degraded (exit 0).
    let no_transport = tmp.path().join("missing-iroh-transport.json");
    let deg = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &no_transport)
            .args(["home", "doctor"])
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
    assert_eq!(deg["status"], "degraded");

    // Start a real in-process Iroh QUIC ALPN /onix/secrets/1 vault server -> healthy (exit 0)!
    let (client_key, client_id) = generate_home_client_key(tmp.path(), "doctor-client.key");
    let vault = MockHomeIrohVault::start(Some(client_id), vec![]);
    let ok = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "doctor"])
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
    assert_eq!(ok["status"], "healthy");

    // 1. Permission violation on state_dir -> unhealthy (non-zero exit).
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).expect("chmod state 755");
    let bad_state = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(bad_state["status"], "unhealthy");
    assert!(bad_state["summary"]["permission_violation_count"].as_u64().unwrap_or(0) >= 1);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("restore state 700");

    // 2. Permission violation on a managed immutable file -> unhealthy (non-zero exit).
    let imm_file = home.join(".config/onix/imm.conf");
    fs::set_permissions(&imm_file, fs::Permissions::from_mode(0o666)).expect("chmod imm 666");
    let bad_perm = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(bad_perm["status"], "unhealthy");
    assert!(bad_perm["summary"]["permission_violation_count"].as_u64().unwrap_or(0) >= 1);
    fs::set_permissions(&imm_file, fs::Permissions::from_mode(0o444)).expect("restore imm 444");

    // 3. Broken managed symlink -> unhealthy (non-zero exit).
    fs::remove_file(&store_src).expect("remove symlink target");
    let broken_sym = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(broken_sym["status"], "unhealthy");
    assert_eq!(broken_sym["summary"]["broken_symlink_count"], 1);
    write_file(&store_src, "immutable-store-payload\n");

    // 4. Corrupt ledger -> unhealthy (non-zero exit).
    fs::write(state.join("generations.json"), "{ not valid json").expect("corrupt ledger");
    let corrupt = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(corrupt["status"], "unhealthy");
    assert!(corrupt["summary"]["fail_count"].as_u64().unwrap_or(0) >= 1);
}

#[test]
#[cfg(unix)]
fn apply_skip_hooks_commits_generation_without_executing_failing_reactive_hook() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let manifest = tmp.path().join("headless-home.json");
    write_file(
        &manifest,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/niri/config.kdl": {
      "mode": "reactive",
      "content": "binds { Mod+Return { spawn \"rio\"; } }\n",
      "reload_hook": "niri-reload"
    }
  },
  "reload_hooks": {
    "niri-reload": ["/nonexistent-headless-niri-binary", "msg", "action", "load-config-file"]
  }
}"#,
    );

    // Without --skip-hooks: fails and rolls back because the headless compositor binary cannot run.
    let failed = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["rolled_back"], true);
    assert!(!home.join(".config/niri/config.kdl").exists());

    // With --skip-hooks: commits generation 1 cleanly and records the skipped hook!
    let applied = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["active_generation"], 1);
    assert_eq!(applied["hooks_executed"].as_array().expect("hooks_executed").len(), 0);
    let skipped = applied["hooks_skipped"].as_array().expect("hooks_skipped");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["name"], "niri-reload");
    assert!(home.join(".config/niri/config.kdl").is_file());
}

#[test]
#[cfg(unix)]
fn import_hm_preserves_dag_diamond_store_symlinks_and_writes_0600_output() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let hm_gen = tmp.path().join("hm-gen");
    let shared_dir = hm_gen.join("shared-pkg-config");
    let hm_files = hm_gen.join("home-files");
    write_file(&shared_dir.join("common.toml"), "enabled = true\n");
    fs::create_dir_all(hm_files.join(".config")).expect("mkdir .config");

    // Two distinct paths under home-files symlinking to the SAME shared directory (DAG diamond).
    symlink(&shared_dir, hm_files.join(".config/app-a")).expect("symlink app-a");
    symlink(&shared_dir, hm_files.join(".config/app-b")).expect("symlink app-b");
    // Plus a real directory cycle that must terminate safely without looping.
    symlink(hm_files.join(".config"), hm_files.join(".config/loop-back")).expect("symlink loop");

    let out_file = tmp.path().join("imported.ncl");
    let imported = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&hm_gen)
            .args(["--user", "brittonr"])
            .arg("--out")
            .arg(&out_file)
            .args(["--format", "nickel", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(imported["summary"]["immutable_count"], 2, "both DAG diamond branches must be imported");
    assert_eq!(imported["summary"]["skipped_count"], 1, "directory cycle must be skipped safely");

    let mode = fs::symlink_metadata(&out_file).expect("out meta").permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600, "import-hm --out must write manifest with mode 0600");

    let eval_stdout = mantle_cmd().args(["eval"]).arg(&out_file).assert().success().get_output().stdout.clone();
    let manifest =
        mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_stdout).expect("utf8")).expect("parse");
    assert_eq!(manifest.files[".config/app-a/common.toml"].content.as_deref(), Some("enabled = true\n"));
    assert_eq!(manifest.files[".config/app-b/common.toml"].content.as_deref(), Some("enabled = true\n"));
}

#[test]
#[cfg(unix)]
fn doctor_catches_special_mode_bits_corrupt_blobs_ledger_perms_and_iroh_vault_probe() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let manifest_path = tmp.path().join("home.json");
    write_file(
        &manifest_path,
        r#"{
  "schema": "mantle.home-manifest.v1",
  "version": 1,
  "user": "brittonr",
  "files": {
    ".config/onix/imm.conf": { "mode": "immutable", "content": "locked\n" }
  },
  "credentials": {
    "swarm_key": {
      "provider": "aspen-vault-iroh",
      "unit": "onix-sync.service",
      "scope": "machine:aspen3",
      "artifact": "swarm-news",
      "file": "swarm.key",
      "runtime_rel_path": "swarm-news/swarm.key"
    }
  }
}"#,
    );

    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest_path)
        .arg("--home")
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .args(["--skip-preflight", "--skip-credentials"])
        .assert()
        .success();

    // Real Iroh QUIC ALPN /onix/secrets/1 discovery via iroh-transport.json:
    let vault = MockHomeIrohVault::start(None, vec![]);
    let (doctor_key_path, _doctor_client_id) = generate_home_client_key(tmp.path(), "doctor-client.key");
    let transport_json = tmp.path().join("iroh-transport.json");
    write_file(
        &transport_json,
        &serde_json::json!({
            "enabled": true,
            "self_endpoint_id": vault.endpoint_id.to_string(),
            "iroh_listen": vault.listen_addr.to_string(),
            "machine": "aspen3-server"
        })
        .to_string(),
    );

    // MEDIUM-B: Reachable vault + credentials declared + NO enrolled client key -> unhealthy
    // (vault_socket=fail)!
    let empty_home_for_key = tmp.path().join("no-key-home");
    fs::create_dir_all(&empty_home_for_key).expect("mkdir empty home");
    let missing_key = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env_remove("ASPEN_VAULT_IROH_KEY_FILE")
            .env_remove("CREDENTIALS_DIRECTORY")
            .env("HOME", &empty_home_for_key)
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(missing_key["status"], "unhealthy");
    let missing_key_check = missing_key["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "vault_socket")
        .expect("vault_socket check");
    assert_eq!(missing_key_check["status"], "fail");
    assert!(
        missing_key_check["detail"].as_str().unwrap_or("").contains("no client Ed25519 key found"),
        "expected missing key diagnostic, got: {missing_key_check}"
    );

    // With enrolled client key present -> healthy!
    let ok_iroh = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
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
    assert_eq!(ok_iroh["status"], "healthy");

    // HTTP URL in ASPEN_VAULT_IROH_ADDR is rejected -> degraded!
    let bad_http = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", format!("http://{}", vault.listen_addr))
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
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
    assert_eq!(bad_http["status"], "degraded");

    // Wrong server EndpointId must fail verification -> degraded!
    let (_, wrong_id) = generate_home_client_key(tmp.path(), "wrong-id.key");
    let bad_id = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", format!("iroh://{wrong_id}@{}", vault.listen_addr))
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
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
    assert_eq!(bad_id["status"], "degraded");

    // MEDIUM-1: Sticky bit (0o1700) on state_dir triggers permission violation -> unhealthy!
    fs::set_permissions(&state, fs::Permissions::from_mode(0o1700)).expect("chmod state 1700");
    let sticky_state = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(sticky_state["status"], "unhealthy");
    assert!(sticky_state["summary"]["permission_violation_count"].as_u64().unwrap_or(0) >= 1);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("restore state 700");

    // MEDIUM-1: Sticky bit (0o1444) on managed file triggers permission violation AND drift!
    let imm_file = home.join(".config/onix/imm.conf");
    fs::set_permissions(&imm_file, fs::Permissions::from_mode(0o1444)).expect("chmod imm 1444");
    let sticky_file = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(sticky_file["status"], "unhealthy");
    assert!(sticky_file["summary"]["permission_violation_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(sticky_file["summary"]["drift_count"], 1);
    fs::set_permissions(&imm_file, fs::Permissions::from_mode(0o444)).expect("restore imm 444");

    // LOW-3a: generations.json chmod 0o644 -> unhealthy (state_permissions fail).
    let ledger_path = state.join("generations.json");
    fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o644)).expect("chmod ledger 644");
    let bad_ledger_mode = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(bad_ledger_mode["status"], "unhealthy");
    assert!(bad_ledger_mode["summary"]["permission_violation_count"].as_u64().unwrap_or(0) >= 1);
    fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o600)).expect("restore ledger 600");

    // LOW-3b: Non-regular entry inside blobs/ -> unhealthy (blob_store fail).
    let rogue_blob_link = state.join("blobs/rogue-symlink");
    symlink(&ledger_path, &rogue_blob_link).expect("create rogue symlink in blobs/");
    let rogue = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(rogue["status"], "unhealthy");
    fs::remove_file(&rogue_blob_link).expect("remove rogue symlink");

    // LOW-3c: Corrupt blob content (while keeping 0o400 mode!) -> unhealthy (BLAKE3 mismatch).
    let expected_blob = state.join("blobs").join(blake3::hash(b"locked\n").to_hex().as_str());
    fs::set_permissions(&expected_blob, fs::Permissions::from_mode(0o600)).expect("chmod blob writable");
    fs::write(&expected_blob, b"tampered!\n").expect("corrupt blob bytes");
    fs::set_permissions(&expected_blob, fs::Permissions::from_mode(0o400)).expect("restore blob 400");
    let bad_blob = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &doctor_key_path)
            .args(["home", "doctor"])
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--json")
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(bad_blob["status"], "unhealthy");
    let blob_check = bad_blob["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "blob_store")
        .expect("blob_store check");
    assert_eq!(blob_check["status"], "fail");
    assert!(blob_check["detail"].as_str().unwrap_or("").contains("BLAKE3"));
}

#[cfg(unix)]
#[test]
fn import_hm_large_immutable_store_file_emits_source_path_and_roundtrips_eval_and_plan() {
    use std::os::unix::fs::symlink;

    // Locate a real readable UTF-8 text file > 4 KiB and <= 512 KiB in /nix/store/ (if present).
    let store_sample = find_large_utf8_nix_store_file();
    let Some((store_file_path, store_file_bytes)) = store_sample else {
        // Fallback when running on a non-Nix host without /nix/store: still verify Nickel
        // round-trip through `mantle eval` + `mantle home plan` on a store-backed manifest.
        let tmp = TempDir::new().expect("tempdir");
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let blob = tmp.path().join("large-immutable.txt");
        let large_text = "m".repeat(mantle_home_core::INLINE_STORE_FILE_THRESHOLD_BYTES + 256);
        write_file(&blob, &large_text);
        let ncl_path = tmp.path().join("home.ncl");
        let mut files = std::collections::BTreeMap::new();
        files.insert(String::from(".config/app/large.txt"), mantle_home_core::HomeFileSpec {
            mode: mantle_home_core::FileOwnershipMode::Immutable,
            source_path: Some(blob.display().to_string()),
            content: None,
            permissions: Some(mantle_home_core::FilePermissions::IMMUTABLE_DEFAULT),
            reload_hook: None,
            blake3: Some(mantle_home_core::content_blake3(large_text.as_bytes())),
        });
        let manifest = mantle_home_core::HomeManifest {
            schema: String::from(mantle_home_core::HOME_MANIFEST_SCHEMA),
            version: mantle_home_core::HOME_MANIFEST_VERSION,
            user: String::from("brittonr"),
            home_dir: None,
            packages: Vec::new(),
            files,
            user_units: std::collections::BTreeMap::new(),
            enabled_user_units: std::collections::BTreeMap::new(),
            credentials: std::collections::BTreeMap::new(),
            preflight_workflow: None,
            reload_hooks: std::collections::BTreeMap::new(),
        };
        write_file(&ncl_path, &mantle_home_core::render_manifest_nickel(&manifest));
        let eval_out = mantle_cmd().args(["eval"]).arg(&ncl_path).assert().success().get_output().stdout.clone();
        let parsed = mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_out).expect("utf8"))
            .expect("parse evaluated manifest");
        assert_eq!(parsed.files[".config/app/large.txt"].source_path.as_deref(), Some(blob.to_str().expect("utf8")));
        assert_eq!(parsed.files[".config/app/large.txt"].content, None);
        mantle_cmd()
            .args(["home", "plan"])
            .arg(&ncl_path)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success();
        return;
    };

    let tmp = TempDir::new().expect("tempdir");
    let gen_dir = tmp.path().join("hm-gen");
    let home_files = gen_dir.join("home-files");
    fs::create_dir_all(home_files.join(".config/app")).expect("create .config/app");
    fs::create_dir_all(home_files.join(".config/niri")).expect("create .config/niri");

    // Large immutable file backed by /nix/store/ -> MUST emit source_path + blake3 (not inline).
    symlink(&store_file_path, home_files.join(".config/app/large-immutable.txt")).expect("symlink large immutable");
    // Large reactive file backed by /nix/store/ -> MUST stay inline!
    symlink(&store_file_path, home_files.join(".config/niri/large-reactive.kdl")).expect("symlink large reactive");
    // Small immutable file -> MUST stay inline!
    write_file(&home_files.join(".config/app/small.conf"), "small = true\n");

    let out_ncl = tmp.path().join("imported.ncl");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&gen_dir)
            .args(["--user", "brittonr", "--out"])
            .arg(&out_ncl)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["summary"]["immutable_count"], 2);
    assert_eq!(import_json["summary"]["reactive_count"], 1);

    let expected_store_str = store_file_path.display().to_string();
    let expected_blake3 = mantle_home_core::content_blake3(&store_file_bytes);
    let rendered_ncl = fs::read_to_string(&out_ncl).expect("read rendered ncl");
    assert!(
        rendered_ncl.contains(&format!("source_path = \"{expected_store_str}\"")),
        "large immutable store file must render source_path"
    );
    assert!(
        rendered_ncl.contains(&format!("blake3 = \"{expected_blake3}\"")),
        "large immutable store file must render blake3"
    );

    // Round-trip through `mantle eval` and verify parsed structure.
    let eval_stdout = mantle_cmd().args(["eval"]).arg(&out_ncl).assert().success().get_output().stdout.clone();
    let parsed = mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_stdout).expect("utf8"))
        .expect("parse evaluated Nickel manifest");
    let large_imm = &parsed.files[".config/app/large-immutable.txt"];
    assert_eq!(large_imm.source_path.as_deref(), Some(expected_store_str.as_str()));
    assert_eq!(large_imm.content, None);
    assert_eq!(large_imm.blake3.as_deref(), Some(expected_blake3.as_str()));

    let large_react = &parsed.files[".config/niri/large-reactive.kdl"];
    assert_eq!(large_react.source_path, None);
    assert!(large_react.content.is_some(), "reactive store file > 4 KiB must stay inline");

    let small_imm = &parsed.files[".config/app/small.conf"];
    assert_eq!(small_imm.source_path, None);
    assert_eq!(small_imm.content.as_deref(), Some("small = true\n"));

    // Round-trip through `mantle home plan`!
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let plan = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "plan"])
            .arg(&out_ncl)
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
    assert_eq!(plan["schema"], "mantle.home-plan.v1");
    assert_eq!(plan["plan"]["conflicts"].as_array().expect("conflicts").len(), 0);
}

#[cfg(unix)]
fn find_large_utf8_nix_store_file() -> Option<(std::path::PathBuf, Vec<u8>)> {
    let store_dir = Path::new("/nix/store");
    let entries = fs::read_dir(store_dir).ok()?;
    let min_bytes = u64::try_from(mantle_home_core::INLINE_STORE_FILE_THRESHOLD_BYTES).ok()? + 1;
    let max_bytes: u64 = 512 * 1024;
    let mut checked_roots: usize = 0;

    for entry in entries.flatten() {
        checked_roots += 1;
        if checked_roots > 200 {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() && meta.len() >= min_bytes && meta.len() <= max_bytes {
            if let Ok(bytes) = fs::read(&path)
                && !bytes.contains(&0)
                && std::str::from_utf8(&bytes).is_ok()
            {
                let canon = fs::canonicalize(&path).unwrap_or(path);
                if canon.starts_with("/nix/store/") {
                    return Some((canon, bytes));
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
#[test]
fn home_apply_materializes_iroh_credentials_into_tmpfs_flushes_pending_hooks_and_gcs_pruned_blobs() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let hook_log = tmp.path().join("flushed-hooks.log");
    let (client_key, client_id) = generate_home_client_key(tmp.path(), "apply-client.key");
    let vault = MockHomeIrohVault::start(Some(client_id), vec![(
        "machine:aspen3/swarm-news/swarm.key",
        "mantle-home-brittonr.service",
        "super-secret-swarm-key-v1\n",
    )]);

    let hook_expr = format!("'flushed' + (char newline) | save --append '{}'", hook_log.display());
    let manifest_path = tmp.path().join("iroh-home.json");
    write_file(
        &manifest_path,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "files": {
                ".config/niri/bindings.kdl": {
                    "mode": "reactive",
                    "content": "binds { Mod+Return { spawn \"foot\"; } }\n",
                    "reload_hook": "record-reload"
                }
            },
            "credentials": {
                "swarm_news_key": {
                    "provider": "aspen-vault-iroh",
                    "scope": "machine:aspen3",
                    "artifact": "swarm-news",
                    "file": "swarm.key",
                    "unit": "mantle-home-brittonr.service",
                    "runtime_rel_path": "swarm-news/swarm.key"
                }
            },
            "reload_hooks": {
                "record-reload": ["nu", "-c", hook_expr]
            }
        })
        .to_string(),
    );

    // 1. Fail-closed: persistent non-tmpfs directory (e.g. under $HOME) MUST be rejected!
    let persistent_dir = tmp.path().join("persistent-runtime");
    fs::create_dir_all(&persistent_dir).expect("mkdir persistent");
    if rustix::fs::statfs(&persistent_dir).ok().is_some_and(|st| {
        u64::try_from(st.f_type).unwrap_or(0) != 0x0102_1994 && u64::try_from(st.f_type).unwrap_or(0) != 0x8584_58f6
    }) {
        let rejected = parse_json_stdout(
            &mantle_cmd()
                .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
                .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
                .args(["home", "apply"])
                .arg(&manifest_path)
                .arg("--home")
                .arg(&home)
                .arg("--state-dir")
                .arg(&state)
                .arg("--runtime-dir")
                .arg(&persistent_dir)
                .args(["--skip-preflight", "--json"])
                .assert()
                .failure()
                .get_output()
                .stdout,
        );
        assert_eq!(rejected["ok"], false);
        assert!(
            rejected["error"].as_str().unwrap_or("").contains("tmpfs/ramfs"),
            "must refuse writing plaintext secrets to persistent disk: {rejected}"
        );
        assert!(!home.join(".config/niri/bindings.kdl").exists(), "must fail before mutating $HOME");
    }

    // 2. Boot-time apply with `--skip-hooks --skip-credentials` records pending_hooks &
    //    pending_credentials in generations.json!
    let boot_apply = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&manifest_path)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .args(["--skip-preflight", "--skip-hooks", "--skip-credentials", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(boot_apply["ok"], true);
    assert_eq!(boot_apply["active_generation"], 1);
    assert_eq!(boot_apply["hooks_skipped"].as_array().expect("skipped hooks").len(), 1);
    assert_eq!(boot_apply["credentials_skipped"], serde_json::json!(["swarm_news_key"]));
    assert!(!hook_log.exists(), "skipped hook must not have executed yet");

    let ledger_after_boot: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    assert_eq!(ledger_after_boot["generations"]["1"]["pending_hooks"], serde_json::json!(["record-reload"]));
    assert_eq!(ledger_after_boot["generations"]["1"]["pending_credentials"], serde_json::json!(["swarm_news_key"]));

    // 3. Interactive apply on real tmpfs (/dev/shm) WITHOUT --skip-hooks / --skip-credentials:
    //    - First verify rogue key returns real nested 403 error code + message (HIGH-A)!
    //    - Then fetch via iroh-transport.json containing server "machine": "aspen3-server" (HIGH-B:
    //      client MUST NOT stamp server machine into VaultFetchRequest.machine)!
    //    - Materializes 0o600 secret inside 0o700 dir on tmpfs
    //    - Flushes pending_hooks (`record-reload`) AND clears pending_hooks + pending_credentials!
    let tmpfs_runtime = tempfile::Builder::new()
        .prefix("mantle-home-tmpfs-test-")
        .tempdir_in("/dev/shm")
        .expect("tempdir in /dev/shm");
    let (rogue_key, _rogue_id) = generate_home_client_key(tmp.path(), "rogue-apply-client.key");
    let denied_apply = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &rogue_key)
            .args(["home", "apply"])
            .arg(&manifest_path)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--runtime-dir")
            .arg(tmpfs_runtime.path())
            .args(["--skip-preflight", "--json"])
            .assert()
            .failure()
            .get_output()
            .stdout,
    );
    assert_eq!(denied_apply["ok"], false);
    let denied_err = denied_apply["error"].as_str().unwrap_or("");
    assert!(
        denied_err.contains("status=403")
            && denied_err.contains("code=secret_unauthorized")
            && denied_err.contains("unauthorized peer"),
        "HIGH-A: nested aspen-vault error must be surfaced in home apply JSON error, got: {denied_err}"
    );

    let apply_transport_json = tmp.path().join("apply-iroh-transport.json");
    write_file(
        &apply_transport_json,
        &serde_json::json!({
            "enabled": true,
            "self_endpoint_id": vault.endpoint_id.to_string(),
            "iroh_listen": vault.listen_addr.to_string(),
            "machine": "aspen3-server"
        })
        .to_string(),
    );
    let interactive_apply = parse_json_stdout(
        &mantle_cmd()
            .env_remove("ASPEN_VAULT_IROH_ADDR")
            .env_remove("ASPEN_VAULT_MACHINE")
            .env("ASPEN_VAULT_IROH_TRANSPORT_JSON", &apply_transport_json)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "apply"])
            .arg(&manifest_path)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--runtime-dir")
            .arg(tmpfs_runtime.path())
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(interactive_apply["ok"], true);
    assert_eq!(interactive_apply["applied"], true);
    assert_eq!(interactive_apply["active_generation"], 2);
    assert_eq!(interactive_apply["hooks_executed"].as_array().expect("hooks_executed").len(), 1);
    assert_eq!(interactive_apply["credentials_materialized"], serde_json::json!(["swarm_news_key"]));
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 1);

    let creds_dir = tmpfs_runtime.path().join("mantle-home/credentials");
    let cred_file = creds_dir.join("swarm-news/swarm.key");
    assert_eq!(fs::read_to_string(&cred_file).expect("read tmpfs cred"), "super-secret-swarm-key-v1\n");
    assert_eq!(fs::symlink_metadata(&creds_dir).expect("dir meta").permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::symlink_metadata(&cred_file).expect("cred meta").permissions().mode() & 0o777, 0o600);

    let ledger_after_flush: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    assert!(ledger_after_flush["generations"]["2"].get("pending_hooks").is_none());
    assert!(ledger_after_flush["generations"]["2"].get("pending_credentials").is_none());

    // 4. Re-running apply is now a clean 0-mutation, 0-hook idempotent noop!
    let idem = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "apply"])
            .arg(&manifest_path)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--runtime-dir")
            .arg(tmpfs_runtime.path())
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(idem["applied"], false);
    assert_eq!(fs::read_to_string(&hook_log).expect("hook log").lines().count(), 1);

    // 5. Blob GC on generation pruning (LOW-2): seed ledger at MAX_GENERATIONS with an orphan blob only
    //    referenced by generation 1, then trigger a new apply that prunes generation 1 and verifies the
    //    orphan blob is GC'd while active blobs remain!
    let orphan_bytes = b"orphan-generation-1-blob-payload\n";
    let orphan_digest = blake3::hash(orphan_bytes).to_hex().to_string();
    let orphan_blob_path = state.join("blobs").join(&orphan_digest);
    fs::write(&orphan_blob_path, orphan_bytes).expect("write orphan blob");
    fs::set_permissions(&orphan_blob_path, fs::Permissions::from_mode(0o400)).expect("chmod orphan 0400");

    let mut ledger: mantle_home_core::HomeLedger =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("read ledger"))
            .expect("parse ledger");
    let template_gen = ledger.generations.get(&2).expect("gen 2").clone();
    // Make generation 1 reference the orphan blob exclusively.
    if let Some(g1) = ledger.generations.get_mut(&1) {
        if let Some(rec) = g1.files.get_mut(".config/niri/bindings.kdl") {
            rec.blake3 = orphan_digest.clone();
            rec.blob_blake3 = Some(orphan_digest.clone());
        }
    }
    // Fill generations 3..=MAX_GENERATIONS so the next apply prunes generation 1.
    for gen_id in 3..=u64::from(mantle_home_core::MAX_GENERATIONS) {
        let mut g = template_gen.clone();
        g.generation = gen_id;
        g.parent_generation = Some(gen_id - 1);
        ledger.generations.insert(gen_id, g);
    }
    ledger.active_generation = Some(u64::from(mantle_home_core::MAX_GENERATIONS));
    ledger.next_generation = u64::from(mantle_home_core::MAX_GENERATIONS) + 1;
    let ledger_path = state.join("generations.json");
    fs::write(&ledger_path, serde_json::to_string_pretty(&ledger).expect("ser ledger")).expect("write full ledger");
    fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    // Mutate manifest slightly to trigger a new generation (which prunes gen 1 and GCs orphan blob).
    let manifest_v2 = tmp.path().join("iroh-home-v2.json");
    let v2_body = fs::read_to_string(&manifest_path).expect("read m1").replace("foot", "rio");
    write_file(&manifest_v2, &v2_body);
    let prune_apply = parse_json_stdout(
        &mantle_cmd()
            .env("ASPEN_VAULT_IROH_ADDR", &vault.addr_uri)
            .env("ASPEN_VAULT_IROH_KEY_FILE", &client_key)
            .args(["home", "apply"])
            .arg(&manifest_v2)
            .arg("--home")
            .arg(&home)
            .arg("--state-dir")
            .arg(&state)
            .arg("--runtime-dir")
            .arg(tmpfs_runtime.path())
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(prune_apply["ok"], true);
    assert_eq!(prune_apply["applied"], true);
    assert!(
        !orphan_blob_path.exists(),
        "LOW-2: blob only referenced by pruned generation 1 must be garbage-collected"
    );
    let active_blob = state
        .join("blobs")
        .join(blake3::hash(b"binds { Mod+Return { spawn \"rio\"; } }\n").to_hex().as_str());
    assert!(active_blob.is_file(), "active generation blob must be preserved after GC");
}

#[test]
fn packages_profile_materialization_collision_rollback_and_pruning() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let store = tmp.path().join("store");

    let pkg_a = store.join("11111111111111111111111111111111-alpha");
    let pkg_b = store.join("22222222222222222222222222222222-beta");
    let pkg_dup_same = store.join("33333333333333333333333333333333-alpha-alias");
    let pkg_collide = store.join("44444444444444444444444444444444-alpha-conflict");

    write_file(&pkg_a.join("bin/alpha"), "#!/usr/bin/env nu\nprint alpha\n");
    write_file(&pkg_b.join("bin/beta"), "#!/usr/bin/env nu\nprint beta\n");
    write_file(&pkg_collide.join("bin/alpha"), "#!/usr/bin/env nu\nprint conflict\n");
    fs::create_dir_all(pkg_dup_same.join("bin")).expect("mkdir dup bin");
    #[cfg(unix)]
    std::os::unix::fs::symlink(pkg_a.join("bin/alpha"), pkg_dup_same.join("bin/alpha")).expect("symlink same");

    // 1. Outside-store package path fails closed BEFORE mutating $HOME.
    let outside_pkg = tmp.path().join("outside-pkg");
    write_file(&outside_pkg.join("bin/evil"), "evil\n");
    let bad_store_manifest = tmp.path().join("bad-store.json");
    write_file(
        &bad_store_manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [outside_pkg.display().to_string()],
            "files": { ".config/onix/p.txt": { "mode": "immutable", "content": "v1\n" } }
        })
        .to_string(),
    );
    let bad_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&bad_store_manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--store-prefix"])
        .arg(&store)
        .args(["--skip-preflight", "--skip-hooks", "--json"])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let bad_json = parse_json_stdout(&bad_out);
    assert_eq!(bad_json["ok"], false);
    assert!(bad_json["error"].as_str().expect("err").contains("/nix/store/"));
    assert!(!home.join(".config/onix/p.txt").exists(), "must fail closed without mutating $HOME");

    // 2. Collision across two packages with DIFFERENT targets fails closed!
    let collide_manifest = tmp.path().join("collide.json");
    write_file(
        &collide_manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [pkg_a.display().to_string(), pkg_collide.display().to_string()],
            "files": { ".config/onix/p.txt": { "mode": "immutable", "content": "v1\n" } }
        })
        .to_string(),
    );
    let col_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&collide_manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--store-prefix"])
        .arg(&store)
        .args(["--skip-preflight", "--skip-hooks", "--json"])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let col_json = parse_json_stdout(&col_out);
    assert_eq!(col_json["ok"], false);
    assert!(col_json["error"].as_str().expect("err").contains("collision for 'alpha'"));

    // 3. Gen 1: pkg_a + pkg_dup_same (identical target deduplicates cleanly) + pkg_b.
    let gen1_manifest = tmp.path().join("gen1.json");
    write_file(
        &gen1_manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [
                { "name": "alpha", "store_path": pkg_a.display().to_string() },
                pkg_dup_same.display().to_string(),
                { "name": "beta", "store_path": pkg_b.display().to_string() },
            ],
            "files": { ".config/onix/p.txt": { "mode": "immutable", "content": "gen1\n" } }
        })
        .to_string(),
    );
    let apply1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&gen1_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--store-prefix"])
            .arg(&store)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply1["active_generation"], 1);
    assert_eq!(apply1["profile_bins_count"], 2);
    let profile_link = home.join(".local/share/mantle-home/profile");
    let gen1_profile = state.join("profiles/gen-1");
    assert_eq!(fs::read_link(&profile_link).expect("profile link"), gen1_profile);
    assert!(profile_link.join("bin/alpha").is_file());
    assert!(profile_link.join("bin/beta").is_file());

    // 4. Gen 2: empty packages cleanly removes `.local/share/mantle-home/profile` symlink!
    let gen2_manifest = tmp.path().join("gen2.json");
    write_file(
        &gen2_manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [],
            "files": { ".config/onix/p.txt": { "mode": "immutable", "content": "gen2\n" } }
        })
        .to_string(),
    );
    let apply2 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&gen2_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--store-prefix"])
            .arg(&store)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply2["active_generation"], 2);
    assert!(fs::symlink_metadata(&profile_link).is_err(), "empty packages must remove profile symlink");

    // 5. Rollback 2 -> 1 atomically repoints `.local/share/mantle-home/profile` -> gen-1!
    let rb_to_1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "1"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb_to_1["active_generation"], 1);
    assert_eq!(fs::read_link(&profile_link).expect("restored profile link"), gen1_profile);
    assert!(profile_link.join("bin/alpha").is_file());

    // 6. Rollback 1 -> 2 removes profile symlink again (target gen 2 had no packages).
    let rb_to_2 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "rollback", "--to", "2"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb_to_2["active_generation"], 2);
    assert!(
        fs::symlink_metadata(&profile_link).is_err(),
        "rollback to empty-packages gen must remove profile link"
    );

    // 7. Pruning old generations beyond MAX_GENERATIONS prunes orphaned profiles/gen-1!
    let mut ledger: mantle_home_core::HomeLedger =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("read ledger"))
            .expect("parse ledger");
    let template_gen = ledger.generations.get(&2).expect("gen 2").clone();
    for gen_id in 3..=u64::from(mantle_home_core::MAX_GENERATIONS) {
        let mut g = template_gen.clone();
        g.generation = gen_id;
        g.parent_generation = Some(gen_id - 1);
        ledger.generations.insert(gen_id, g);
    }
    ledger.active_generation = Some(u64::from(mantle_home_core::MAX_GENERATIONS));
    ledger.next_generation = u64::from(mantle_home_core::MAX_GENERATIONS) + 1;
    let ledger_path = state.join("generations.json");
    fs::write(&ledger_path, serde_json::to_string_pretty(&ledger).expect("ser ledger")).expect("write full ledger");
    #[cfg(unix)]
    fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    assert!(gen1_profile.is_dir(), "gen-1 profile exists before prune");

    let gen_next_manifest = tmp.path().join("gen-next.json");
    write_file(
        &gen_next_manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [pkg_b.display().to_string()],
            "files": { ".config/onix/p.txt": { "mode": "immutable", "content": "gen-next\n" } }
        })
        .to_string(),
    );
    let prune_apply = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&gen_next_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--store-prefix"])
            .arg(&store)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(prune_apply["ok"], true);
    assert!(!gen1_profile.exists(), "pruned generation 1 profile dir must be removed");
    assert!(profile_link.join("bin/beta").is_file(), "new active profile must be live");
}

#[test]
fn enabled_user_units_wants_symlinks_pending_units_and_early_cutoff_systemctl() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    // Mock systemctl executable written in pure Nushell (zero POSIX shell).
    let systemctl_log = tmp.path().join("systemctl.log");
    let mock_systemctl = tmp.path().join("mock-systemctl");
    write_file(
        &mock_systemctl,
        &format!(
            "#!/usr/bin/env nu\ndef --wrapped main [...rest] {{\n  (($rest | str join ' ') + (char newline)) | save --append '{}'\n}}\n",
            systemctl_log.display()
        ),
    );
    #[cfg(unix)]
    fs::set_permissions(&mock_systemctl, fs::Permissions::from_mode(0o755)).expect("chmod mock systemctl");

    // 1. Apply gen 1 with --skip-hooks -> creates .wants symlinks and records pending_units.
    let m1 = tmp.path().join("units-v1.json");
    write_file(
        &m1,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "user_units": {
                "alpha.service": "[Unit]\nDescription=Alpha v1\n[Service]\nExecStart=/usr/bin/true\n",
                "beta.service": "[Unit]\nDescription=Beta v1\n[Service]\nExecStart=/usr/bin/true\n"
            },
            "enabled_user_units": {
                "alpha.service": ["default.target", "graphical-session.target"],
                "beta.service": ["default.target"]
            }
        })
        .to_string(),
    );

    let apply1 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&m1)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply1["active_generation"], 1);
    assert_eq!(apply1["units_reloaded"], serde_json::json!([]));
    assert_eq!(apply1["units_skipped"], serde_json::json!(["alpha.service", "beta.service"]));
    assert!(!systemctl_log.exists(), "--skip-hooks must not invoke systemctl");

    let alpha_default_wants = home.join(".config/systemd/user/default.target.wants/alpha.service");
    let alpha_gfx_wants = home.join(".config/systemd/user/graphical-session.target.wants/alpha.service");
    let beta_default_wants = home.join(".config/systemd/user/default.target.wants/beta.service");
    assert_eq!(fs::read_link(&alpha_default_wants).expect("alpha default wants"), Path::new("../alpha.service"));
    assert_eq!(fs::read_link(&alpha_gfx_wants).expect("alpha gfx wants"), Path::new("../alpha.service"));
    assert_eq!(fs::read_link(&beta_default_wants).expect("beta default wants"), Path::new("../beta.service"));

    let ledger_v1: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    assert_eq!(ledger_v1["generations"]["1"]["pending_units"], serde_json::json!(["alpha.service", "beta.service"]));

    // 2. Interactive apply WITH live $XDG_RUNTIME_DIR/bus flushes pending_units!
    write_file(&run_dir.join("bus"), "mock-dbus\n");
    let flush_apply = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&m1)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(flush_apply["active_generation"], 2);
    assert_eq!(flush_apply["units_reloaded"], serde_json::json!(["alpha.service", "beta.service"]));
    assert_eq!(flush_apply["units_skipped"], serde_json::json!([]));
    let log1 = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert!(log1.contains("--user daemon-reload"), "log={log1}");
    assert!(log1.contains("--user restart alpha.service"), "log={log1}");
    assert!(log1.contains("--user restart beta.service"), "log={log1}");

    // 3. Gen 3 updates ONLY alpha.service and removes beta.service (and drops alpha from
    //    graphical-session.target): early-cutoff restarts ONLY alpha.service, stops beta.service,
    //    removes stale .wants!
    fs::write(&systemctl_log, "").expect("clear log");
    let m2 = tmp.path().join("units-v2.json");
    write_file(
        &m2,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "user_units": {
                "alpha.service": "[Unit]\nDescription=Alpha v2\n[Service]\nExecStart=/usr/bin/true\n",
                "gamma.service": "[Unit]\nDescription=Gamma v1\n[Service]\nExecStart=/usr/bin/true\n"
            },
            "enabled_user_units": {
                "alpha.service": ["default.target"]
            }
        })
        .to_string(),
    );
    let apply3 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&m2)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply3["active_generation"], 3);
    assert_eq!(apply3["units_reloaded"], serde_json::json!(["alpha.service", "gamma.service"]));
    assert!(fs::symlink_metadata(&alpha_gfx_wants).is_err(), "removed target .wants must be deleted");
    assert!(fs::symlink_metadata(&beta_default_wants).is_err(), "removed unit .wants must be deleted");
    let log2 = fs::read_to_string(&systemctl_log).expect("read systemctl log 2");
    assert!(log2.contains("--user stop beta.service"), "log2={log2}");
    assert!(log2.contains("--user restart alpha.service"), "log2={log2}");
    assert!(log2.contains("--user restart gamma.service"), "log2={log2}");

    // 4. Gen 4 edits ONLY gamma.service -> alpha.service MUST NOT be restarted (early cutoff)!
    fs::write(&systemctl_log, "").expect("clear log");
    let m3 = tmp.path().join("units-v3.json");
    write_file(
        &m3,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "user_units": {
                "alpha.service": "[Unit]\nDescription=Alpha v2\n[Service]\nExecStart=/usr/bin/true\n",
                "gamma.service": "[Unit]\nDescription=Gamma v2\n[Service]\nExecStart=/usr/bin/true\n"
            },
            "enabled_user_units": {
                "alpha.service": ["default.target"]
            }
        })
        .to_string(),
    );
    let apply4 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&m3)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply4["units_reloaded"], serde_json::json!(["gamma.service"]));
    let log3 = fs::read_to_string(&systemctl_log).expect("read systemctl log 3");
    assert!(!log3.contains("restart alpha.service"), "untouched unit must NEVER be restarted: {log3}");
    assert!(log3.contains("restart gamma.service"), "changed unit must be restarted: {log3}");

    // 5. Rollback to gen 2 restores beta.service + graphical-session.target.wants/alpha.service!
    let rb = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "rollback", "--to", "2"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb["active_generation"], 2);
    assert_eq!(fs::read_link(&alpha_gfx_wants).expect("restored alpha gfx wants"), Path::new("../alpha.service"));
    assert_eq!(fs::read_link(&beta_default_wants).expect("restored beta wants"), Path::new("../beta.service"));
}

#[test]
fn doctor_fix_repairs_permissions_hm_bak_and_immutable_files_while_preserving_seeded() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let manifest = tmp.path().join("doctor-fix.json");

    write_file(
        &manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "files": {
                ".config/onix/immutable.txt": {
                    "mode": "immutable",
                    "content": "immutable-canonical\n"
                },
                ".config/onix/missing.txt": {
                    "mode": "immutable",
                    "content": "immutable-restore-me\n"
                },
                ".config/onix/seeded.txt": {
                    "mode": "seeded",
                    "content": "default-seed\n"
                }
            }
        })
        .to_string(),
    );

    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--skip-preflight", "--skip-hooks", "--json"])
        .assert()
        .success();

    // User customizes seeded file -> doctor --fix MUST NEVER touch it!
    let seeded_path = home.join(".config/onix/seeded.txt");
    fs::write(&seeded_path, "user-customized-seeded\n").expect("edit seeded");

    // Introduce 4 drift/clutter conditions:
    // 1. Drift state_dir, blobs dir, generations.json, and blob file permissions.
    #[cfg(unix)]
    {
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).expect("chmod state");
        fs::set_permissions(state.join("blobs"), fs::Permissions::from_mode(0o755)).expect("chmod blobs");
        fs::set_permissions(state.join("generations.json"), fs::Permissions::from_mode(0o644)).expect("chmod ledger");
        for entry in fs::read_dir(state.join("blobs")).expect("read blobs").flatten() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o644)).expect("chmod blob");
        }
    }

    // 2. Plant regular .hm-bak clutter + a non-.hm-bak file + a symlinked .hm-bak (must NOT delete
    //    symlink!).
    let reg_bak = home.join(".config/onix/old.conf.hm-bak");
    write_file(&reg_bak, "legacy backup\n");
    let keep_other = home.join(".config/onix/keep.conf");
    write_file(&keep_other, "keep me\n");
    let symlink_target = tmp.path().join("outside-target.txt");
    write_file(&symlink_target, "do-not-delete\n");
    let sym_bak = home.join(".config/onix/sym.hm-bak");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&symlink_target, &sym_bak).expect("symlink hm-bak");

    // 3. Tamper one immutable file and delete another immutable file.
    let imm_path = home.join(".config/onix/immutable.txt");
    #[cfg(unix)]
    fs::set_permissions(&imm_path, fs::Permissions::from_mode(0o644)).expect("make writable");
    fs::write(&imm_path, "drifted-immutable\n").expect("tamper immutable");
    let missing_imm = home.join(".config/onix/missing.txt");
    fs::remove_file(&missing_imm).expect("delete immutable");

    // Pre-fix doctor must report unhealthy (permission violations).
    mantle_cmd()
        .args(["home", "doctor"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .failure();

    // Run `mantle home doctor --fix --json`!
    let fixed_out = mantle_cmd()
        .args(["home", "doctor", "--fix"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let fixed_json = parse_json_stdout(&fixed_out);
    assert!(fixed_json["repairs_applied"].as_u64().expect("repairs_applied") >= 6);
    assert!(fixed_json["repairs"].as_array().expect("repairs").len() >= 6);

    // Post-fix verifications:
    assert_eq!(fs::read_to_string(&imm_path).expect("restored imm"), "immutable-canonical\n");
    assert_eq!(fs::read_to_string(&missing_imm).expect("restored missing"), "immutable-restore-me\n");
    assert_eq!(
        fs::read_to_string(&seeded_path).expect("seeded preserved"),
        "user-customized-seeded\n",
        "doctor --fix must NEVER touch seeded user files"
    );
    assert!(!reg_bak.exists(), "regular .hm-bak clutter must be removed");
    assert!(keep_other.is_file(), "non-.hm-bak file must never be deleted");
    assert!(fs::symlink_metadata(&sym_bak).is_ok(), "symlink .hm-bak must NOT be deleted");
    assert!(symlink_target.is_file(), "symlink target must remain untouched");
    #[cfg(unix)]
    {
        assert_eq!(fs::symlink_metadata(&state).expect("state").permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::symlink_metadata(state.join("blobs")).expect("blobs").permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::symlink_metadata(state.join("generations.json")).expect("ledger").permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn home_watch_once_live_applies_manifest_edit_and_emits_ndjson() {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::process::Stdio;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let manifest = tmp.path().join("watch.json");

    write_file(
        &manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "files": {
                ".config/onix/live.txt": {
                    "mode": "reactive",
                    "content": "live-v1\n"
                }
            }
        })
        .to_string(),
    );

    // Apply gen 1 first.
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--skip-preflight", "--skip-hooks", "--json"])
        .assert()
        .success();

    let bin = assert_cmd::cargo::cargo_bin("mantle");
    let mut child = std::process::Command::new(bin)
        .args([
            "home",
            "watch",
            "--once",
            "--poll-ms",
            "20",
            "--debounce-ms",
            "30",
            "--skip-preflight",
            "--skip-hooks",
            "--skip-credentials",
            "--json",
            "--home",
        ])
        .arg(&home)
        .arg("--state-dir")
        .arg(&state)
        .arg(&manifest)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mantle home watch");

    // Wait for watcher ready message on stderr to avoid any startup race.
    let stderr = child.stderr.take().expect("stderr");
    let mut stderr_reader = BufReader::new(stderr);
    let mut ready_line = String::new();
    stderr_reader.read_line(&mut ready_line).expect("read ready line");
    assert!(ready_line.contains("watching"), "unexpected ready line: {ready_line}");

    // Edit manifest to v2 while watcher is running!
    write_file(
        &manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "files": {
                ".config/onix/live.txt": {
                    "mode": "reactive",
                    "content": "live-v2-watched\n"
                }
            }
        })
        .to_string(),
    );

    let output = child.wait_with_output().expect("wait watch");
    assert!(output.status.success(), "watch failed: status={:?}", output.status);
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 NDJSON line, got:\n{stdout}");
    let event: Value = serde_json::from_str(lines[0]).expect("valid NDJSON event");
    assert_eq!(event["schema"], "mantle.home-watch-event.v1");
    assert_eq!(event["event"], 1);
    assert_eq!(event["ok"], true);
    assert_eq!(event["applied"], true);
    assert_eq!(event["active_generation"], 2);
    assert_eq!(fs::read_to_string(home.join(".config/onix/live.txt")).expect("live file"), "live-v2-watched\n");
}

#[test]
fn direnv_hook_nu_and_fish_emit_clean_native_hooks() {
    let nu_out = mantle_cmd().args(["direnv", "hook", "nu"]).assert().success().get_output().stdout.clone();
    let nu_text = String::from_utf8(nu_out).expect("utf8 nu");
    assert!(nu_text.contains("$env.config.hooks.env_change.PWD"), "nu hook={nu_text}");
    assert!(nu_text.contains("mantle direnv export --format json"), "nu hook={nu_text}");

    let fish_out = mantle_cmd().args(["direnv", "hook", "fish"]).assert().success().get_output().stdout.clone();
    let fish_text = String::from_utf8(fish_out).expect("utf8 fish");
    assert!(fish_text.contains("function _mantle_pwd_hook --on-variable PWD"), "fish hook={fish_text}");
    assert!(fish_text.contains("mantle direnv export --format fish"), "fish hook={fish_text}");
}

#[test]
fn apply_without_user_dbus_preserves_pending_units_and_flushes_when_bus_appears() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    let systemctl_log = tmp.path().join("systemctl.log");
    let mock_systemctl = tmp.path().join("mock-systemctl");
    write_file(
        &mock_systemctl,
        &format!(
            "#!/usr/bin/env nu\ndef --wrapped main [...rest] {{\n  (($rest | str join ' ') + (char newline)) | save --append '{}'\n}}\n",
            systemctl_log.display()
        ),
    );
    #[cfg(unix)]
    fs::set_permissions(&mock_systemctl, fs::Permissions::from_mode(0o755)).expect("chmod mock systemctl");

    let manifest = tmp.path().join("headless-units.json");
    write_file(
        &manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "user_units": {
                "alpha.service": "[Unit]\nDescription=Alpha\n[Service]\nExecStart=/usr/bin/true\n"
            },
            "enabled_user_units": {
                "alpha.service": ["default.target"]
            }
        })
        .to_string(),
    );

    // 1. Apply WITHOUT --skip-hooks and WITHOUT $XDG_RUNTIME_DIR/bus (headless SSH/console apply).
    let headless = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(headless["active_generation"], 1);
    assert_eq!(headless["units_reloaded"], serde_json::json!([]));
    assert_eq!(headless["units_skipped"], serde_json::json!(["alpha.service"]));

    // Pending units MUST be persisted in generation 1 so a later interactive apply flushes them!
    let ledger1: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    assert_eq!(ledger1["generations"]["1"]["pending_units"], serde_json::json!(["alpha.service"]));

    // 2. Re-applying identical manifest while STILL headless is an idempotent noop (no gen churn).
    let still_headless = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(still_headless["applied"], false);
    assert_eq!(still_headless["active_generation"], 1);

    // 3. Once user D-Bus becomes live ($XDG_RUNTIME_DIR/bus), identical apply flushes pending_units!
    let _ = fs::remove_file(&systemctl_log);
    write_file(&run_dir.join("bus"), "live-dbus\n");
    let flushed = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(flushed["applied"], true);
    assert_eq!(flushed["active_generation"], 2);
    assert_eq!(flushed["units_reloaded"], serde_json::json!(["alpha.service"]));
    assert_eq!(flushed["units_skipped"], serde_json::json!([]));

    let log = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert!(log.contains("--user daemon-reload"), "log={log}");
    assert!(log.contains("--user restart alpha.service"), "log={log}");
    let ledger2: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    assert!(ledger2["generations"]["2"].get("pending_units").is_none());
}

#[test]
fn wants_and_profile_enforce_fail_closed_conflicts_and_drift_tracking_and_doctor_fix() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let store = tmp.path().join("store");
    let pkg = store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-tool");
    write_file(&pkg.join("bin/tool"), "#!/usr/bin/env nu\nprint ok\n");

    let manifest = tmp.path().join("wants-profile.json");
    write_file(
        &manifest,
        &serde_json::json!({
            "schema": "mantle.home-manifest.v1",
            "version": 1,
            "user": "brittonr",
            "packages": [{ "name": "tool", "store_path": pkg.display().to_string() }],
            "user_units": {
                "alpha.service": "[Unit]\nDescription=Alpha\n[Service]\nExecStart=/usr/bin/true\n"
            },
            "enabled_user_units": {
                "alpha.service": ["default.target"]
            }
        })
        .to_string(),
    );

    // Pre-plant unmanaged file at .wants and unmanaged symlink at .local/share/mantle-home/profile!
    let wants_path = home.join(".config/systemd/user/default.target.wants/alpha.service");
    write_file(&wants_path, "unmanaged-wants-file\n");
    let profile_link = home.join(".local/share/mantle-home/profile");
    fs::create_dir_all(profile_link.parent().expect("profile parent")).expect("mkdir profile parent");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/tmp/unmanaged-profile", &profile_link).expect("unmanaged profile symlink");

    // 1. FailClosed apply MUST reject both unmanaged targets with zero mutations!
    let fail_out = mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--store-prefix"])
        .arg(&store)
        .args(["--skip-preflight", "--skip-hooks", "--json"])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let fail_json = parse_json_stdout(&fail_out);
    assert_eq!(fail_json["ok"], false);
    let conflicts = fail_json["plan"]["conflicts"].as_array().expect("conflicts");
    assert!(
        conflicts.iter().any(|c| c["path"] == ".config/systemd/user/default.target.wants/alpha.service"),
        "expected .wants conflict in {conflicts:?}"
    );
    assert!(
        conflicts.iter().any(|c| c["path"] == ".local/share/mantle-home/profile"),
        "expected profile conflict in {conflicts:?}"
    );
    assert_eq!(fs::read_to_string(&wants_path).expect("unmodified wants"), "unmanaged-wants-file\n");

    // 2. Apply with --adopt succeeds and persists backups in ledger backup_blobs!
    let adopt_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply", "--adopt"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--store-prefix"])
            .arg(&store)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(adopt_json["active_generation"], 1);
    let ledger: Value =
        serde_json::from_str(&fs::read_to_string(state.join("generations.json")).expect("ledger")).expect("json");
    let backups = &ledger["generations"]["1"]["backup_blobs"];
    assert_eq!(backups[".config/systemd/user/default.target.wants/alpha.service"]["kind"], "regular-file");
    assert_eq!(backups[".local/share/mantle-home/profile"]["kind"], "symlink");

    // 3. Delete .wants symlink and retarget profile symlink -> status, diff, and doctor MUST report
    //    drift!
    fs::remove_file(&wants_path).expect("delete wants");
    fs::remove_file(&profile_link).expect("delete profile");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/tmp/tampered-profile", &profile_link).expect("tamper profile");

    let status_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(status_json["status"]["clean"], false);
    let drifted = status_json["status"]["drifted"].as_array().expect("drifted");
    assert!(drifted.iter().any(|d| d["path"] == ".config/systemd/user/default.target.wants/alpha.service"));
    assert!(drifted.iter().any(|d| d["path"] == ".local/share/mantle-home/profile"));

    let diff_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "diff"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(diff_json["diff"]["in_sync"], false);
    assert!(diff_json["diff"]["drifted_count"].as_u64().expect("drifted_count") >= 2);

    // 4. `mantle home doctor --fix` restores BOTH .wants and profile symlinks!
    let fix_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "doctor", "--fix"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    let repairs = fix_json["repairs"].as_array().expect("repairs");
    assert!(repairs.iter().any(|r| r["kind"] == "restore-wants"), "repairs={repairs:?}");
    assert!(repairs.iter().any(|r| r["kind"] == "restore-profile"), "repairs={repairs:?}");
    assert_eq!(fs::read_link(&wants_path).expect("restored wants"), Path::new("../alpha.service"));
    assert_eq!(fs::read_link(&profile_link).expect("restored profile"), state.join("profiles/gen-1"));

    let clean_status = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(clean_status["status"]["clean"], true);
}

#[cfg(unix)]
#[test]
fn doctor_fix_rejects_symlinked_state_dir_and_blobs_without_chmodding_target() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).expect("mkdir home");

    // 1. Explicit --state-dir pointing to a symlink -> doctor --fix MUST reject and NEVER chmod target!
    let outside_dir = tmp.path().join("outside-state");
    fs::create_dir_all(&outside_dir).expect("mkdir outside");
    fs::set_permissions(&outside_dir, fs::Permissions::from_mode(0o755)).expect("chmod outside 0755");
    let symlink_state = tmp.path().join("symlink-state");
    std::os::unix::fs::symlink(&outside_dir, &symlink_state).expect("symlink state");

    mantle_cmd()
        .args(["home", "doctor", "--fix"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&symlink_state)
        .arg("--json")
        .assert()
        .failure();
    assert_eq!(
        fs::symlink_metadata(&outside_dir).expect("outside meta").permissions().mode() & 0o777,
        0o755,
        "doctor --fix must NEVER chmod symlinked state_dir target"
    );

    // 2. Real state_dir containing a symlinked blobs/ -> doctor --fix refuses to chmod blobs target!
    let real_state = tmp.path().join("real-state");
    fs::create_dir_all(&real_state).expect("mkdir real state");
    fs::set_permissions(&real_state, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let outside_blobs = tmp.path().join("outside-blobs");
    fs::create_dir_all(&outside_blobs).expect("mkdir outside blobs");
    fs::set_permissions(&outside_blobs, fs::Permissions::from_mode(0o755)).expect("chmod blobs 0755");
    std::os::unix::fs::symlink(&outside_blobs, real_state.join("blobs")).expect("symlink blobs");

    let _ = mantle_cmd()
        .args(["home", "doctor", "--fix"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&real_state)
        .arg("--json")
        .output()
        .expect("run doctor fix");
    assert_eq!(
        fs::symlink_metadata(&outside_blobs).expect("outside blobs meta").permissions().mode() & 0o777,
        0o755,
        "doctor --fix must NEVER chmod symlinked blobs target"
    );
}

#[cfg(unix)]
fn find_binary_nix_store_file() -> Option<(std::path::PathBuf, Vec<u8>)> {
    let store_dir = Path::new("/nix/store");
    let entries = fs::read_dir(store_dir).ok()?;
    let max_bytes: u64 = 1024 * 1024;
    let mut checked_roots: usize = 0;

    for entry in entries.flatten() {
        checked_roots += 1;
        if checked_roots > 250 {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() && meta.len() > 0 && meta.len() <= max_bytes {
            if let Ok(bytes) = fs::read(&path)
                && (bytes.contains(&0) || std::str::from_utf8(&bytes).is_err())
            {
                let canon = fs::canonicalize(&path).unwrap_or(path);
                if canon.starts_with("/nix/store/") {
                    return Some((canon, bytes));
                }
            }
            continue;
        }
        if meta.is_dir() {
            let Ok(sub_entries) = fs::read_dir(&path) else {
                continue;
            };
            for sub in sub_entries.flatten().take(12) {
                let sub_path = sub.path();
                let Ok(sub_meta) = fs::symlink_metadata(&sub_path) else {
                    continue;
                };
                if sub_meta.is_file() && sub_meta.len() > 0 && sub_meta.len() <= max_bytes {
                    if let Ok(bytes) = fs::read(&sub_path)
                        && (bytes.contains(&0) || std::str::from_utf8(&bytes).is_err())
                    {
                        let canon = fs::canonicalize(&sub_path).unwrap_or_else(|_| sub_path.clone());
                        if canon.starts_with("/nix/store/") {
                            return Some((canon, bytes));
                        }
                    }
                    continue;
                }
                if sub_meta.is_dir() {
                    let Ok(leaf_entries) = fs::read_dir(&sub_path) else {
                        continue;
                    };
                    for leaf in leaf_entries.flatten().take(8) {
                        let leaf_path = leaf.path();
                        let Ok(leaf_meta) = fs::symlink_metadata(&leaf_path) else {
                            continue;
                        };
                        if leaf_meta.is_file()
                            && leaf_meta.len() > 0
                            && leaf_meta.len() <= max_bytes
                            && let Ok(bytes) = fs::read(&leaf_path)
                            && (bytes.contains(&0) || std::str::from_utf8(&bytes).is_err())
                        {
                            let canon = fs::canonicalize(&leaf_path).unwrap_or(leaf_path);
                            if canon.starts_with("/nix/store/") {
                                return Some((canon, bytes));
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(unix)]
#[test]
fn import_hm_binary_store_asset_imports_source_path_and_applies_without_utf8_error() {
    use std::os::unix::fs::symlink;

    // 1. Always verify `mantle home apply` handles binary source_path files (both >4 MiB symlinked
    //    binary asset AND regular-file binary with explicit permissions) without requiring UTF-8!
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home-direct");
    let state = tmp.path().join("state-direct");
    let big_bin_path = tmp.path().join("big-asset.bin");
    let mut big_bin = vec![0x00_u8, 0xff, 0xfe, 0x89, b'P', b'N', b'G'];
    big_bin.resize(5 * 1024 * 1024, 0xab);
    fs::write(&big_bin_path, &big_bin).expect("write 5 MiB binary asset");
    let big_bin_digest = mantle_home_core::content_blake3(&big_bin);

    let small_bin_path = tmp.path().join("small-asset.bin");
    let small_bin = vec![0x00_u8, 0xff, 0xfe, 0x01, 0x02, 0xde, 0xad, 0xbe, 0xef];
    fs::write(&small_bin_path, &small_bin).expect("write small binary asset");
    let small_bin_digest = mantle_home_core::content_blake3(&small_bin);

    let direct_manifest = tmp.path().join("binary-manifest.ncl");
    write_file(
        &direct_manifest,
        &format!(
            r#"{{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  files = {{
    ".local/share/assets/big.bin" = {{
      mode = "immutable",
      source_path = "{}",
      blake3 = "{}",
    }},
    ".local/share/assets/small-copy.bin" = {{
      mode = "immutable",
      source_path = "{}",
      permissions = "0444",
      blake3 = "{}",
    }},
  }},
}}"#,
            big_bin_path.display(),
            big_bin_digest,
            small_bin_path.display(),
            small_bin_digest,
        ),
    );
    let apply_direct = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&direct_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply_direct["ok"], true);
    assert_eq!(apply_direct["applied"], true);
    assert_eq!(fs::read_link(home.join(".local/share/assets/big.bin")).expect("big symlink"), big_bin_path);
    assert_eq!(fs::read(home.join(".local/share/assets/small-copy.bin")).expect("small copy"), small_bin);

    // Re-applying must be idempotent (streaming symlink BLAKE3 matches 5 MiB binary!).
    let reapply_direct = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&direct_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(reapply_direct["ok"], true);
    assert_eq!(reapply_direct["applied"], false);

    // 2. When /nix/store/ has a real binary file, test full `import-hm` -> `eval` -> `apply`!
    if let Some((store_bin_path, store_bin_bytes)) = find_binary_nix_store_file() {
        let gen_dir = tmp.path().join("hm-bin-gen");
        let hm_files = gen_dir.join("home-files");
        fs::create_dir_all(hm_files.join(".local/share/assets")).expect("mkdir assets");
        symlink(&store_bin_path, hm_files.join(".local/share/assets/store-asset.bin")).expect("symlink bin");

        let out_ncl = tmp.path().join("imported-bin.ncl");
        let import_json = parse_json_stdout(
            &mantle_cmd()
                .args(["home", "import-hm"])
                .arg(&gen_dir)
                .args(["--user", "brittonr", "--out"])
                .arg(&out_ncl)
                .arg("--json")
                .assert()
                .success()
                .get_output()
                .stdout,
        );
        assert_eq!(import_json["summary"]["immutable_count"], 1);
        assert_eq!(import_json["summary"]["skipped_count"], 0);

        let expected_digest = mantle_home_core::content_blake3(&store_bin_bytes);
        let eval_out = mantle_cmd().args(["eval"]).arg(&out_ncl).assert().success().get_output().stdout.clone();
        let parsed = mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_out).expect("utf8"))
            .expect("parse evaluated binary manifest");
        let spec = &parsed.files[".local/share/assets/store-asset.bin"];
        assert_eq!(spec.source_path.as_deref(), Some(store_bin_path.to_str().expect("utf8 store path")));
        assert_eq!(spec.content, None);
        assert_eq!(spec.permissions, None);
        assert_eq!(spec.blake3.as_deref(), Some(expected_digest.as_str()));

        let bin_home = tmp.path().join("home-imported-bin");
        let bin_state = tmp.path().join("state-imported-bin");
        let applied = parse_json_stdout(
            &mantle_cmd()
                .args(["home", "apply"])
                .arg(&out_ncl)
                .args(["--home"])
                .arg(&bin_home)
                .args(["--state-dir"])
                .arg(&bin_state)
                .args(["--skip-preflight", "--json"])
                .assert()
                .success()
                .get_output()
                .stdout,
        );
        assert_eq!(applied["ok"], true);
        assert_eq!(
            fs::read_link(bin_home.join(".local/share/assets/store-asset.bin")).expect("applied symlink"),
            store_bin_path
        );
    }
}

#[cfg(unix)]
#[test]
fn import_hm_socket_and_target_units_with_wants_roundtrip_eval_and_apply() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let gen_dir = tmp.path().join("hm-units-gen");
    let hm_files = gen_dir.join("home-files");
    let unit_dir = hm_files.join(".config/systemd/user");

    write_file(
        &unit_dir.join("yubikey-agent.socket"),
        "[Unit]\nDescription=Yubikey Agent Socket\n[Socket]\nListenStream=%t/yubikey-agent/yubikey-agent.sock\n",
    );
    write_file(&unit_dir.join("tray.target"), "[Unit]\nDescription=Home Manager System Tray\n");
    write_file(
        &unit_dir.join("onix-sync.service"),
        "[Unit]\nDescription=Sync\n[Service]\nExecStart=/usr/bin/true\n",
    );

    let sockets_wants = unit_dir.join("sockets.target.wants");
    let graphical_wants = unit_dir.join("graphical-session.target.wants");
    let default_wants = unit_dir.join("default.target.wants");
    let graphical_requires = unit_dir.join("graphical-session.target.requires");
    fs::create_dir_all(&sockets_wants).expect("mkdir sockets.wants");
    fs::create_dir_all(&graphical_wants).expect("mkdir graphical.wants");
    fs::create_dir_all(&default_wants).expect("mkdir default.wants");
    fs::create_dir_all(&graphical_requires).expect("mkdir graphical.requires");

    symlink("../yubikey-agent.socket", sockets_wants.join("yubikey-agent.socket")).expect("socket wants");
    symlink(unit_dir.join("tray.target"), graphical_wants.join("tray.target")).expect("target wants");
    symlink("../onix-sync.service", default_wants.join("onix-sync.service")).expect("service wants");
    symlink("../undeclared.service", default_wants.join("undeclared.service")).expect("undeclared wants");
    symlink("../onix-sync.service", graphical_requires.join("onix-sync.service")).expect("requires");

    let out_ncl = tmp.path().join("units.ncl");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&gen_dir)
            .args(["--user", "brittonr", "--out"])
            .arg(&out_ncl)
            .args(["--format", "nickel", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["summary"]["user_units_count"], 3);
    assert_eq!(import_json["summary"]["skipped_count"], 2);

    let eval_out = mantle_cmd().args(["eval"]).arg(&out_ncl).assert().success().get_output().stdout.clone();
    let parsed = mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_out).expect("utf8"))
        .expect("parse evaluated units manifest");
    assert!(parsed.user_units.contains_key("yubikey-agent.socket"));
    assert!(parsed.user_units.contains_key("tray.target"));
    assert!(parsed.user_units.contains_key("onix-sync.service"));
    assert_eq!(parsed.enabled_user_units.get("yubikey-agent.socket"), Some(&vec![String::from("sockets.target")]));
    assert_eq!(parsed.enabled_user_units.get("tray.target"), Some(&vec![String::from("graphical-session.target")]));
    assert_eq!(parsed.enabled_user_units.get("onix-sync.service"), Some(&vec![String::from("default.target")]));

    let home = tmp.path().join("home-units");
    let state = tmp.path().join("state-units");
    let apply_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&out_ncl)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--skip-hooks", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply_json["ok"], true);
    assert!(home.join(".config/systemd/user/yubikey-agent.socket").is_file());
    assert!(home.join(".config/systemd/user/tray.target").is_file());
    assert_eq!(
        fs::read_link(home.join(".config/systemd/user/sockets.target.wants/yubikey-agent.socket")).expect("link"),
        Path::new("../yubikey-agent.socket")
    );
    assert_eq!(
        fs::read_link(home.join(".config/systemd/user/graphical-session.target.wants/tray.target")).expect("link"),
        Path::new("../tray.target")
    );
    assert_eq!(
        fs::read_link(home.join(".config/systemd/user/default.target.wants/onix-sync.service")).expect("link"),
        Path::new("../onix-sync.service")
    );
}

#[test]
fn import_hm_allows_onix_design_tokens_and_rejects_secret_content_markers() {
    let tmp = TempDir::new().expect("tempdir");
    let gen_dir = tmp.path().join("hm-tokens-gen");
    let hm_files = gen_dir.join("home-files");

    // Allowed Onix design-token palette files.
    write_file(
        &hm_files.join(".local/share/onix-themes/tokens.json"),
        "{\"surface\":\"#1e1e2e\",\"accent\":\"#89b4fa\"}\n",
    );
    write_file(&hm_files.join(".config/onix/design-tokens-dark.json"), "{\"text\":\"#cdd6f4\"}\n");

    // Must be rejected: design-token path containing an actual secret marker, other secret markers,
    // and non-Onix tokens.json path.
    write_file(&hm_files.join(".config/onix/tokens.json"), "{\"leaked\":\"ghp_0123456789abcdef\"}\n");
    write_file(&hm_files.join(".config/app/pem.conf"), "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n");
    write_file(&hm_files.join(".config/app/stripe.conf"), "stripe = \"sk-live-secret123\"\n");
    write_file(&hm_files.join(".config/app/aws.conf"), "aws_key = \"AKIAIOSFODNN7EXAMPLE\"\n");
    write_file(&hm_files.join(".config/app/tokens.json"), "{\"access\":\"nope\"}\n");

    let out_ncl = tmp.path().join("tokens.ncl");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&gen_dir)
            .args(["--user", "brittonr", "--out"])
            .arg(&out_ncl)
            .args(["--format", "nickel", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["summary"]["immutable_count"], 2);
    assert_eq!(import_json["summary"]["skipped_count"], 5);
    assert_eq!(import_json["summary"]["skipped_secrets_count"], 5);

    let ncl_text = fs::read_to_string(&out_ncl).expect("read ncl");
    for secret in [
        "ghp_0123456789abcdef",
        "-----BEGIN ",
        "sk-live-secret123",
        "AKIAIOSFODNN7EXAMPLE",
    ] {
        assert!(!ncl_text.contains(secret), "rendered Nickel must never contain {secret}");
    }

    let eval_out = mantle_cmd().args(["eval"]).arg(&out_ncl).assert().success().get_output().stdout.clone();
    let parsed = mantle_home_core::HomeManifest::parse_json(&String::from_utf8(eval_out).expect("utf8"))
        .expect("parse evaluated tokens manifest");
    assert!(parsed.files.contains_key(".local/share/onix-themes/tokens.json"));
    assert!(parsed.files.contains_key(".config/onix/design-tokens-dark.json"));
    assert!(!parsed.files.contains_key(".config/onix/tokens.json"));
}

#[test]
fn import_hm_scans_large_and_binary_files_for_secrets_and_allows_public_certs() {
    let tmp = TempDir::new().expect("tempdir");
    let gen_dir = tmp.path().join("hm-scan-gen");
    let hm_files = gen_dir.join("home-files");

    // 1. > 4 KiB (70 KiB, straddling 64 KiB chunk boundary!) `.config/onix/tokens.json` with a real
    //    OPENSSH PRIVATE KEY header -> MUST skip as PlaintextSecret!
    let mut big_secret_tokens = vec![b' '; 65_526];
    big_secret_tokens.extend_from_slice(b"-----BEGIN OPENSSH PRIVATE KEY-----\nsecret\n");
    fs::create_dir_all(hm_files.join(".config/onix")).expect("mkdir onix");
    fs::write(hm_files.join(".config/onix/tokens.json"), &big_secret_tokens).expect("write big secret");

    // 2. Non-UTF-8 binary file containing embedded `sk-live-...` -> MUST skip as PlaintextSecret!
    let mut bin_with_secret = vec![0x00_u8, 0xff, 0xfe, 0x89, b'P', b'N', b'G'];
    bin_with_secret.extend_from_slice(b"sk-live-embedded-secret-999");
    bin_with_secret.extend_from_slice(&[0x00, 0xab, 0xcd]);
    fs::create_dir_all(hm_files.join(".config/app")).expect("mkdir app");
    fs::write(hm_files.join(".config/app/asset.bin"), &bin_with_secret).expect("write bin secret");

    // 3. Public PEM certificate (`-----BEGIN CERTIFICATE-----`) -> MUST NOT be falsely skipped!
    write_file(
        &hm_files.join(".config/onix/ca-bundle.crt"),
        "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE-----\n",
    );

    let out_ncl = tmp.path().join("scanned.ncl");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&gen_dir)
            .args(["--user", "brittonr", "--out"])
            .arg(&out_ncl)
            .args(["--format", "nickel", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["summary"]["immutable_count"], 1);
    assert_eq!(import_json["summary"]["skipped_count"], 2);
    assert_eq!(import_json["summary"]["skipped_secrets_count"], 2);

    let ncl_text = fs::read_to_string(&out_ncl).expect("read ncl");
    assert!(ncl_text.contains(".config/onix/ca-bundle.crt"), "public cert must be imported");
    assert!(!ncl_text.contains("OPENSSH PRIVATE KEY"), "private key must not leak");
    assert!(!ncl_text.contains("sk-live-embedded-secret-999"), "binary secret must not leak");
}

#[cfg(unix)]
#[test]
fn large_5mib_assets_align_plan_and_apply_and_adopt_drifted_regular_file() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    let store_5m = tmp.path().join("asset-5m.bin");
    let mut bytes_5m = vec![0x00_u8, 0xff, 0xfe, 0x42];
    bytes_5m.resize(5 * 1024 * 1024, 0x5a);
    fs::write(&store_5m, &bytes_5m).expect("write 5 MiB store asset");
    let digest_5m = mantle_home_core::content_blake3(&bytes_5m);

    // (a) 5 MiB source_path with RegularFile materialization (`permissions = "0444"`) MUST fail
    //     closed in `plan` (matching `apply`, zero split-brain!).
    let bad_reg_manifest = tmp.path().join("bad-5m-reg.ncl");
    write_file(
        &bad_reg_manifest,
        &format!(
            r#"{{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  files = {{
    ".local/share/assets/reg5m.bin" = {{
      mode = "immutable",
      source_path = "{}",
      permissions = "0444",
      blake3 = "{}",
    }},
  }},
}}"#,
            store_5m.display(),
            digest_5m
        ),
    );
    mantle_cmd()
        .args(["home", "plan"])
        .arg(&bad_reg_manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .failure();

    // (b) Pre-existing 5 MiB regular file in $HOME at a symlink asset path MUST NOT crash `plan`,
    //     `diff`, `apply --adopt`, `status`, or `doctor`!
    let sym_manifest = tmp.path().join("sym-5m.ncl");
    write_file(
        &sym_manifest,
        &format!(
            r#"{{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  files = {{
    ".local/share/assets/sym5m.bin" = {{
      mode = "immutable",
      source_path = "{}",
      blake3 = "{}",
    }},
  }},
}}"#,
            store_5m.display(),
            digest_5m
        ),
    );
    let preexisting = home.join(".local/share/assets/sym5m.bin");
    fs::create_dir_all(preexisting.parent().expect("parent")).expect("mkdir");
    let mut user_5m = vec![0xde_u8, 0xad, 0xbe, 0xef];
    user_5m.resize(5 * 1024 * 1024, 0x11);
    fs::write(&preexisting, &user_5m).expect("write 5 MiB preexisting file");

    // `plan` succeeds and reports UnmanagedRegularFile conflict (NOT exit-2 crash!).
    let plan_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "plan"])
            .arg(&sym_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(plan_json["plan"]["conflicts"].as_array().expect("conflicts").len(), 1);

    // `diff` reports unmanaged-conflict cleanly without crashing.
    let diff_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "diff"])
            .arg(&sym_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(diff_json["diff"]["conflict_count"], 1);

    // `apply --adopt` streams the 5 MiB backup blob and swaps in the symlink cleanly!
    let adopt_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "apply"])
            .arg(&sym_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--adopt", "--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(adopt_json["ok"], true);
    assert_eq!(fs::read_link(&preexisting).expect("adopted symlink"), store_5m);

    // `status` and `doctor` verify the 5 MiB symlink AND the 5 MiB backup blob cleanly!
    let status_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(status_json["status"]["clean"], true);

    let doctor_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "doctor"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(doctor_json["status"], "healthy");

    // Simulate live drift by replacing symlink with a 5 MiB regular file: `status` & `doctor --fix`
    // must handle it without crashing and restore the symlink!
    fs::remove_file(&preexisting).expect("rm symlink");
    fs::write(&preexisting, &user_5m).expect("write drifted 5 MiB regular file");

    let drifted_status = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status"])
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(drifted_status["status"]["clean"], false);

    mantle_cmd()
        .args(["home", "doctor", "--fix"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .success();
    assert_eq!(fs::read_link(&preexisting).expect("repaired symlink"), store_5m);
}

#[cfg(unix)]
#[test]
fn fifo_at_source_path_fails_closed_immediately_without_hanging() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");

    // 1. Apply a valid symlink asset first so we have an active generation referencing `src`.
    let src = tmp.path().join("store-asset.bin");
    fs::write(&src, b"immutable-payload\n").expect("write asset");
    let digest = mantle_home_core::content_blake3(b"immutable-payload\n");
    let manifest = tmp.path().join("fifo.ncl");
    write_file(
        &manifest,
        &format!(
            r#"{{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  files = {{
    ".local/share/assets/a.bin" = {{
      mode = "immutable",
      source_path = "{}",
      blake3 = "{}",
    }},
  }},
}}"#,
            src.display(),
            digest
        ),
    );
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--skip-preflight", "--json"])
        .assert()
        .success();

    // 2. Replace `src` with a FIFO (no writer!) -> BOTH `plan` AND `doctor --fix` MUST return
    //    immediately (fail closed) without blocking in `open(2)`!
    fs::remove_file(&src).expect("rm regular file");
    rustix::fs::mknodat(rustix::fs::CWD, &src, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0)
        .expect("mkfifo at source_path");

    // `plan` fails closed immediately with MissingSourceContent (does NOT hang!).
    mantle_cmd()
        .args(["home", "plan"])
        .arg(&manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .failure();

    // Remove the symlink in $HOME so `doctor --fix` attempts `restore_immutable_symlink` on the FIFO
    // target -> MUST complete immediately without hanging and refuse to recreate the broken link!
    fs::remove_file(home.join(".local/share/assets/a.bin")).expect("rm symlink");
    let _ = mantle_cmd()
        .args(["home", "doctor", "--fix"])
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .output()
        .expect("doctor --fix must not hang on FIFO");
    assert!(
        !home.join(".local/share/assets/a.bin").exists(),
        "doctor --fix must fail closed and not recreate symlink to FIFO"
    );
}

#[cfg(unix)]
#[test]
fn systemd_target_template_and_socket_units_are_strictly_idempotent_without_generation_churn() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let runtime = tmp.path().join("runtime");
    fs::create_dir_all(&runtime).expect("mkdir runtime");
    // Presence of `$XDG_RUNTIME_DIR/bus` marks a live user D-Bus session for the test.
    fs::write(runtime.join("bus"), "").expect("create fake bus");

    let systemctl_log = tmp.path().join("systemctl.log");
    let mock_systemctl = tmp.path().join("mock-systemctl");
    write_file(
        &mock_systemctl,
        &format!(
            r#"#!/usr/bin/env nu
def --wrapped main [...args] {{
  let line = ($args | str join ' ')
  ($line + (char newline)) | save --append '{}'
  if ($line | str contains "flaky.service") {{
    exit 1
  }}
}}
"#,
            systemctl_log.display()
        ),
    );
    fs::set_permissions(&mock_systemctl, fs::Permissions::from_mode(0o755)).expect("chmod mock systemctl");

    let manifest = tmp.path().join("units-idempotent.ncl");
    write_file(
        &manifest,
        r#"{
  schema = "mantle.home-manifest.v1",
  version = 1,
  user = "brittonr",
  user_units = {
    "tray.target" = "[Unit]\nDescription=Tray\nRefuseManualStart=yes\n",
    "sync@.service" = "[Unit]\nDescription=Sync Template\n[Service]\nExecStart=/usr/bin/true\n",
    "yubikey-agent.socket" = "[Unit]\nDescription=Yubikey\n[Socket]\nListenStream=%t/yk.sock\n",
    "flaky.service" = "[Unit]\nDescription=Flaky\n[Service]\nExecStart=/usr/bin/false\n",
  },
}"#,
    );

    // Run 1: applies generation 1, calls daemon-reload + try-restart for .socket + restart for
    // flaky.service (which exits 1), and NEVER calls restart/stop on tray.target or sync@.service!
    let run1 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(run1["ok"], true);
    assert_eq!(run1["applied"], true);
    assert_eq!(run1["active_generation"], 1);

    let log = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert!(log.contains("--user daemon-reload"), "log={log}");
    assert!(log.contains("--user try-restart yubikey-agent.socket"), "socket must use try-restart: log={log}");
    assert!(!log.contains("tray.target"), "target must never be restarted/stopped: log={log}");
    assert!(!log.contains("sync@.service"), "template unit must never be restarted/stopped: log={log}");

    // Runs 2 & 3 of the identical manifest MUST stay strictly idempotent at active_generation == 1
    // (ZERO infinite generation churn even though flaky.service exited non-zero on run 1!).
    for run_idx in 2..=3 {
        let next = parse_json_stdout(
            &mantle_cmd()
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
                .args(["home", "apply"])
                .arg(&manifest)
                .args(["--home"])
                .arg(&home)
                .args(["--state-dir"])
                .arg(&state)
                .args(["--skip-preflight", "--json"])
                .assert()
                .success()
                .get_output()
                .stdout,
        );
        assert_eq!(next["ok"], true, "run {run_idx}");
        assert_eq!(next["applied"], false, "run {run_idx} must be strictly idempotent");
        assert_eq!(next["active_generation"], 1, "run {run_idx} must not churn generations");
    }
}

#[cfg(unix)]
#[test]
fn import_hm_and_full_lifecycle_handles_systemd_drop_ins_secret_tool_completions_and_large_store_assets() {
    use std::io::Seek;
    use std::io::SeekFrom;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let gen_dir = tmp.path().join("hm-gen");
    let home_files = gen_dir.join("home-files");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let runtime = tmp.path().join("runtime");
    fs::create_dir_all(&runtime).expect("mkdir runtime");
    fs::write(runtime.join("bus"), "").expect("create fake bus");

    let systemctl_log = tmp.path().join("systemctl.log");
    let mock_systemctl = tmp.path().join("mock-systemctl");
    write_file(
        &mock_systemctl,
        &format!(
            r#"#!/usr/bin/env nu
def --wrapped main [...args] {{
  let line = ($args | str join ' ')
  ($line + (char newline)) | save --append '{}'
}}
"#,
            systemctl_log.display()
        ),
    );
    fs::set_permissions(&mock_systemctl, fs::Permissions::from_mode(0o755)).expect("chmod mock systemctl");

    // 1. Create Home Manager generation with:
    //    - regular drop-in: .config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf
    //    - symlinked drop-in dir: .config/systemd/user/ssh-clipboard.service.d -> store dir containing
    //      50-onix-session.conf
    //    - clean fish completion: .local/share/fish/home-manager/generated_completions/secret-tool.fish
    //    - poisoned fish completion with real secret marker -> MUST STILL skip as plaintext-secret
    write_file(
        &home_files.join(".config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf"),
        "[Unit]\nWants=ssh-clipboard.service\n",
    );
    let drop_in_store_dir = gen_dir.join("store-dropin");
    write_file(
        &drop_in_store_dir.join("50-onix-session.conf"),
        "[Service]\nEnvironment=WAYLAND_DISPLAY=wayland-1\n",
    );
    std::os::unix::fs::symlink(&drop_in_store_dir, home_files.join(".config/systemd/user/ssh-clipboard.service.d"))
        .expect("symlink drop-in dir");

    write_file(
        &home_files.join(".local/share/fish/home-manager/generated_completions/secret-tool.fish"),
        "complete -c secret-tool -d 'Store and retrieve passwords'\n",
    );
    write_file(
        &home_files.join(".local/share/fish/home-manager/generated_completions/secret-leaked.fish"),
        "# -----BEGIN OPENSSH PRIVATE KEY-----\nleaked\n",
    );

    let imported_manifest = tmp.path().join("imported.json");
    let import_json = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "import-hm"])
            .arg(&gen_dir)
            .args(["--user", "brittonr", "--format", "json", "--out"])
            .arg(&imported_manifest)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(import_json["summary"]["immutable_count"], 3, "import={import_json}");
    assert_eq!(import_json["summary"]["skipped_count"], 1, "import={import_json}");
    assert_eq!(import_json["summary"]["skipped_secrets_count"], 1, "import={import_json}");
    assert_eq!(
        import_json["skipped"][0]["rel_path"],
        ".local/share/fish/home-manager/generated_completions/secret-leaked.fish"
    );
    assert_eq!(import_json["skipped"][0]["reason"], "plaintext-secret");

    // 2. Add a 70 MiB sparse immutable symlink asset (>64 MiB, <512 MiB) to the imported manifest and
    //    verify plan -> apply -> status -> diff -> doctor -> update -> rollback end-to-end!
    let large_asset = tmp.path().join("swampcat.mp4");
    {
        let mut f = fs::File::create(&large_asset).expect("create large asset");
        f.write_all(b"MP4-HEADER").expect("write header");
        f.seek(SeekFrom::Start(70 * 1024 * 1024 - 10)).expect("seek 70 MiB");
        f.write_all(b"MP4-FOOTER").expect("write footer");
    }

    let mut manifest_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&imported_manifest).expect("read imported")).expect("parse json");
    manifest_val["files"]["Pictures/Wallpapers/swampcat.mp4"] = serde_json::json!({
        "mode": "immutable",
        "source_path": large_asset.display().to_string(),
    });
    let v1_manifest = tmp.path().join("home-v1.json");
    write_file(&v1_manifest, &serde_json::to_string_pretty(&manifest_val).expect("serialize v1"));

    // Plan succeeds with 70 MiB immutable symlink + drop-ins + secret-tool.fish!
    let plan1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "plan"])
            .arg(&v1_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(plan1["plan"]["conflicts"].as_array().expect("conflicts").len(), 0);

    // Apply v1 -> materializes drop-ins, completion, 70 MiB symlink AND fires `systemctl --user
    // daemon-reload`!
    let apply1 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&v1_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply1["ok"], true);
    assert_eq!(apply1["applied"], true);
    assert_eq!(apply1["active_generation"], 1);
    assert!(home.join(".config/systemd/user/graphical-session.target.d/50-ssh-clipboard.conf").is_file());
    assert!(home.join(".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf").is_file());
    assert!(home.join(".local/share/fish/home-manager/generated_completions/secret-tool.fish").is_file());
    assert_eq!(fs::read_link(home.join("Pictures/Wallpapers/swampcat.mp4")).expect("read symlink"), large_asset);
    let log_after_apply1 = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert_eq!(
        log_after_apply1.matches("--user daemon-reload").count(),
        1,
        "creating systemd user drop-in must trigger daemon-reload: {log_after_apply1}"
    );

    // Status, diff, and doctor must all be 100% clean!
    let status1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "status", "--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(status1["status"]["drifted"].as_array().expect("drifted").len(), 0);

    let diff1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "diff"])
            .arg(&v1_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(diff1["diff"]["in_sync"], true);
    assert_eq!(diff1["diff"]["drifted_count"], 0);

    let doctor1 = parse_json_stdout(
        &mantle_cmd()
            .args(["home", "doctor", "--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_ne!(doctor1["status"], "unhealthy", "doctor={doctor1}");

    // Update a drop-in in v2 -> must trigger a 2nd `daemon-reload`, then rollback -> 3rd
    // `daemon-reload`!
    let mut v2_val = manifest_val.clone();
    v2_val["files"][".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf"]["content"] =
        serde_json::json!("[Service]\nEnvironment=WAYLAND_DISPLAY=wayland-2\n");
    v2_val["files"][".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf"]
        .as_object_mut()
        .expect("obj")
        .remove("blake3");
    let v2_manifest = tmp.path().join("home-v2.json");
    write_file(&v2_manifest, &serde_json::to_string_pretty(&v2_val).expect("serialize v2"));

    let apply2 = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "apply"])
            .arg(&v2_manifest)
            .args(["--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .args(["--skip-preflight", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(apply2["active_generation"], 2);
    let log_after_apply2 = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert_eq!(
        log_after_apply2.matches("--user daemon-reload").count(),
        2,
        "updating systemd user drop-in must trigger daemon-reload: {log_after_apply2}"
    );

    let rb = parse_json_stdout(
        &mantle_cmd()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("MANTLE_HOME_SYSTEMCTL_BIN", &mock_systemctl)
            .args(["home", "rollback", "--home"])
            .arg(&home)
            .args(["--state-dir"])
            .arg(&state)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout,
    );
    assert_eq!(rb["ok"], true);
    assert_eq!(rb["active_generation"], 1);
    assert!(
        fs::read_to_string(home.join(".config/systemd/user/ssh-clipboard.service.d/50-onix-session.conf"))
            .expect("read rolled back drop-in")
            .contains("wayland-1")
    );
    let log_after_rb = fs::read_to_string(&systemctl_log).expect("read systemctl log");
    assert_eq!(
        log_after_rb.matches("--user daemon-reload").count(),
        3,
        "rolling back systemd user drop-in must trigger daemon-reload: {log_after_rb}"
    );

    // Negative: RegularFile (`mode != Immutable || permissions.is_some()`) > 4 MiB MUST STILL fail
    // closed in BOTH `plan` and `apply` (zero split-brain!).
    let mut bad_reg_val = manifest_val;
    bad_reg_val["files"]["Pictures/Wallpapers/swampcat.mp4"] = serde_json::json!({
        "mode": "immutable",
        "source_path": large_asset.display().to_string(),
        "permissions": "0444",
    });
    let bad_reg_manifest = tmp.path().join("home-bad-regular.json");
    write_file(&bad_reg_manifest, &serde_json::to_string_pretty(&bad_reg_val).expect("serialize bad"));

    mantle_cmd()
        .args(["home", "plan"])
        .arg(&bad_reg_manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .arg("--json")
        .assert()
        .failure();
    mantle_cmd()
        .args(["home", "apply"])
        .arg(&bad_reg_manifest)
        .args(["--home"])
        .arg(&home)
        .args(["--state-dir"])
        .arg(&state)
        .args(["--skip-preflight", "--json"])
        .assert()
        .failure();
}
