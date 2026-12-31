//! End-to-end conformance tests driving the real upstream `nix` and `nix-store`
//! CLI binaries against a live Mantle [`NixDaemonServerHandle`].
//!
//! Skips gracefully only when no `nix` binary is available on `PATH` or at
//! `/run/current-system/sw/bin/nix`.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use crunch_store::PathInfo;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use crunch_store::nix_daemon_server::DAEMON_VERSION;
use crunch_store::nix_daemon_server::NixDaemonSecurityPolicy;
use crunch_store::nix_daemon_server::NixDaemonServerConfig;
use crunch_store::nix_daemon_server::NixDaemonServerHandle;
use crunch_store::nix_daemon_server::UntrustedOptionPolicy;
use crunch_store::nix_daemon_server::start_nix_daemon_server_with_policy;
use data_encoding::BASE64;
use nix_compat::nar::writer::sync as nar_writer;
use nix_compat::narinfo::SigningKey;
use nix_compat::store_path::StorePath;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Node;
use snix_store::nar::ingest_nar_and_hash;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

const CLI_TIMEOUT: Duration = Duration::from_secs(30);

// ── Binary discovery & hermetic CLI runner ───────────────────────────────────

fn find_nix_binary(name: &str) -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let nixos_path = Path::new("/run/current-system/sw/bin").join(name);
    if nixos_path.is_file() {
        return Some(nixos_path);
    }
    None
}

struct CliEnv {
    home: PathBuf,
    xdg_cache: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_state: PathBuf,
    nix_conf_dir: PathBuf,
}

impl CliEnv {
    fn new(root: &Path) -> Self {
        let env = Self {
            home: root.join("home"),
            xdg_cache: root.join("xdg/cache"),
            xdg_config: root.join("xdg/config"),
            xdg_data: root.join("xdg/data"),
            xdg_state: root.join("xdg/state"),
            nix_conf_dir: root.join("nix-conf"),
        };
        for dir in [
            &env.home,
            &env.xdg_cache,
            &env.xdg_config,
            &env.xdg_data,
            &env.xdg_state,
            &env.nix_conf_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        env
    }

    async fn run(&self, bin: &Path, args: &[&str], nix_remote: Option<&str>, nix_config: Option<&str>) -> Output {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .env("NIX_CONF_DIR", &self.nix_conf_dir)
            .env("NIX_USER_CONF_FILES", "")
            .env_remove("NIX_PATH")
            .env_remove("NIX_SSL_CERT_FILE");
        if let Some(remote) = nix_remote {
            cmd.env("NIX_REMOTE", remote);
        } else {
            cmd.env_remove("NIX_REMOTE");
        }
        if let Some(cfg) = nix_config {
            cmd.env("NIX_CONFIG", cfg);
        } else {
            cmd.env_remove("NIX_CONFIG");
        }

        tokio::time::timeout(CLI_TIMEOUT, cmd.output())
            .await
            .unwrap_or_else(|_| panic!("command timed out after {CLI_TIMEOUT:?}: {} {args:?}", bin.display()))
            .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", bin.display()))
    }
}

fn format_output(out: &Output) -> String {
    format!(
        "status={}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

// ── Store & daemon test harness ──────────────────────────────────────────────

#[derive(Debug)]
struct TestAdmission;

impl StoreSourceLease for TestAdmission {}

impl StoreSourceAdmission for TestAdmission {
    fn admit(
        &self,
        _source: StoreSource<'_>,
        _store_prefix: &str,
    ) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
        Ok(Arc::new(Self))
    }
}

async fn open_test_store(dir: &Path) -> Arc<StoreHandle> {
    let state_dir = dir.join("state");
    let output_dir = dir.join("output");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&output_dir).unwrap();
    Arc::new(
        StoreHandle::open(StoreConfig {
            backend: StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
            source_admission: Some(Arc::new(TestAdmission)),
        })
        .await
        .unwrap(),
    )
}

async fn start_daemon(
    store: Arc<StoreHandle>,
    socket_path: PathBuf,
    trusted: bool,
    host_store_root: Option<PathBuf>,
    policy: NixDaemonSecurityPolicy,
) -> NixDaemonServerHandle {
    let config = NixDaemonServerConfig {
        socket_path,
        store_dir: "/nix/store".to_string(),
        trusted,
        host_store_root,
        ..NixDaemonServerConfig::default()
    };
    start_nix_daemon_server_with_policy(store, config, None, policy).await.unwrap()
}

fn make_store_path(name: &str, seed: u8) -> StorePath<String> {
    let mut digest = [seed; 20];
    for (idx, b) in name.as_bytes().iter().enumerate().take(20) {
        digest[idx] ^= *b;
    }
    StorePath::from_name_and_digest_fixed(name, digest).unwrap()
}

fn full_path(sp: &StorePath<String>) -> String {
    format!("/nix/store/{sp}")
}

fn sri_sha256(bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    format!("sha256-{}", BASE64.encode(&digest))
}

async fn put_file_path(
    store: &StoreHandle,
    name: &str,
    seed: u8,
    content: &[u8],
    references: Vec<StorePath<String>>,
    deriver: Option<StorePath<String>>,
) -> (PathInfo, Vec<u8>) {
    let mut writer = store.blob_service().open_write().await;
    writer.write_all(content).await.unwrap();
    let digest = writer.close().await.unwrap();
    let node = Node::File {
        digest,
        size: content.len() as u64,
        executable: false,
    };
    let mut nar = Vec::new();
    store.render_nar(&node, &mut nar).await.unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let signing_key = SigningKey::new("real-cli-test-1".to_string(), key);
    let mut pi = PathInfo {
        store_path: make_store_path(name, seed),
        node,
        references,
        nar_size: nar.len() as u64,
        nar_sha256: Sha256::digest(&nar).into(),
        signatures: Vec::new(),
        deriver,
        ca: None,
    };
    let mut narinfo = pi.to_narinfo();
    narinfo.add_signature_with_store_dir(&signing_key, store.store_dir());
    pi.signatures = narinfo.signatures.into_iter().map(|s| s.to_owned()).collect();
    store.pathinfo_service().put(pi.clone()).await.unwrap();
    (pi, nar)
}

async fn put_dir_path(
    store: &StoreHandle,
    name: &str,
    seed: u8,
    references: Vec<StorePath<String>>,
    deriver: Option<StorePath<String>>,
) -> (PathInfo, Vec<u8>) {
    let mut nar = Vec::new();
    {
        let root = nar_writer::open(&mut nar).unwrap();
        let mut dir = root.directory().unwrap();

        // NAR directory entries must be sorted lexicographically by raw byte order:
        // "README.txt" (0x52) < "bin" (0x62) < "current" (0x63).
        let readme = b"mantle real nix cli directory fixture\n";
        let mut readme_cursor = Cursor::new(readme.as_slice());
        dir.entry(b"README.txt").unwrap().file(false, readme.len() as u64, &mut readme_cursor).unwrap();

        let bin_node = dir.entry(b"bin").unwrap();
        let mut bin_dir = bin_node.directory().unwrap();
        let tool_bytes = b"#!/bin/sh\necho mantle-real-nix-cli\n";
        let mut tool_cursor = Cursor::new(tool_bytes.as_slice());
        bin_dir.entry(b"tool").unwrap().file(true, tool_bytes.len() as u64, &mut tool_cursor).unwrap();
        bin_dir.close().unwrap();

        dir.entry(b"current").unwrap().symlink(b"bin/tool").unwrap();

        dir.close().unwrap();
    }

    let mut cursor = Cursor::new(&nar);
    let (node, nar_sha256, nar_size) =
        ingest_nar_and_hash(store.blob_service(), store.directory_service(), &mut cursor, &None)
            .await
            .unwrap();
    assert_eq!(nar_size, nar.len() as u64);

    let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let signing_key = SigningKey::new("real-cli-test-1".to_string(), key);
    let mut pi = PathInfo {
        store_path: make_store_path(name, seed),
        node,
        references,
        nar_size,
        nar_sha256,
        signatures: Vec::new(),
        deriver,
        ca: None,
    };
    let mut narinfo = pi.to_narinfo();
    narinfo.add_signature_with_store_dir(&signing_key, store.store_dir());
    pi.signatures = narinfo.signatures.into_iter().map(|s| s.to_owned()).collect();
    store.pathinfo_service().put(pi.clone()).await.unwrap();
    (pi, nar)
}

// ── Test 1: nix store ping (untrusted + NixOS nix.conf options & trusted) ────

#[tokio::test]
async fn real_nix_store_ping_untrusted_and_trusted() {
    let Some(nix_bin) = find_nix_binary("nix") else {
        eprintln!("skipping real_nix_store_ping_untrusted_and_trusted: `nix` binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let cli = CliEnv::new(tmp.path());
    let store = open_test_store(tmp.path()).await;

    // 1a. Default untrusted daemon (WarnAndIgnore) with NixOS-style restricted NIX_CONFIG.
    let untrusted_sock = tmp.path().join("untrusted.sock");
    let untrusted =
        start_daemon(Arc::clone(&store), untrusted_sock.clone(), false, None, NixDaemonSecurityPolicy::default()).await;
    let untrusted_url = untrusted.unix_url();

    let nixos_config =
        "substituters = https://cache.nixos.org\nsandbox = true\nrequire-sigs = true\ntrusted-users = root\n";
    let out = cli
        .run(
            &nix_bin,
            &[
                "--extra-experimental-features",
                "nix-command",
                "store",
                "ping",
                "--store",
                &untrusted_url,
            ],
            Some(&untrusted_url),
            Some(nixos_config),
        )
        .await;
    eprintln!("Test 1a (untrusted ping):\n{}", format_output(&out));
    assert!(
        out.status.success(),
        "real `nix store ping` against untrusted daemon failed:\n{}",
        format_output(&out)
    );
    let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(combined.contains(&untrusted_url), "output missing store url: {combined}");
    assert!(
        combined.contains(DAEMON_VERSION) || combined.contains("mantle"),
        "output missing daemon version: {combined}"
    );
    assert!(combined.contains("Trusted: 0"), "expected untrusted daemon to report Trusted: 0, got:\n{combined}");
    untrusted.shutdown().await.unwrap();

    // 1b. Trusted daemon.
    let trusted_sock = tmp.path().join("trusted.sock");
    let trusted = start_daemon(Arc::clone(&store), trusted_sock, true, None, NixDaemonSecurityPolicy::default()).await;
    let trusted_url = trusted.unix_url();

    let out_trusted = cli
        .run(
            &nix_bin,
            &[
                "--extra-experimental-features",
                "nix-command",
                "store",
                "ping",
                "--store",
                &trusted_url,
            ],
            Some(&trusted_url),
            Some(nixos_config),
        )
        .await;
    eprintln!("Test 1b (trusted ping):\n{}", format_output(&out_trusted));
    assert!(
        out_trusted.status.success(),
        "real `nix store ping` against trusted daemon failed:\n{}",
        format_output(&out_trusted)
    );
    let combined_trusted =
        format!("{}\n{}", String::from_utf8_lossy(&out_trusted.stdout), String::from_utf8_lossy(&out_trusted.stderr));
    assert!(
        combined_trusted.contains("Trusted: 1"),
        "expected trusted daemon to report Trusted: 1, got:\n{combined_trusted}"
    );
    trusted.shutdown().await.unwrap();

    // 1c. Strict UntrustedOptionPolicy::Reject rejects restricted settings from untrusted client.
    let strict_sock = tmp.path().join("strict.sock");
    let strict = start_daemon(Arc::clone(&store), strict_sock, false, None, NixDaemonSecurityPolicy {
        untrusted_option_policy: UntrustedOptionPolicy::Reject,
        ..NixDaemonSecurityPolicy::default()
    })
    .await;
    let strict_url = strict.unix_url();
    let out_strict = cli
        .run(
            &nix_bin,
            &[
                "--extra-experimental-features",
                "nix-command",
                "store",
                "ping",
                "--store",
                &strict_url,
            ],
            Some(&strict_url),
            Some(nixos_config),
        )
        .await;
    eprintln!("Test 1c (strict untrusted ping):\n{}", format_output(&out_strict));
    assert!(
        !out_strict.status.success(),
        "expected strict UntrustedOptionPolicy::Reject to reject restricted NIX_CONFIG:\n{}",
        format_output(&out_strict)
    );
    strict.shutdown().await.unwrap();
}

// ── Test 2: nix path-info --json & nix nar dump-path ─────────────────────────

#[tokio::test]
async fn real_nix_path_info_and_nar_dump_path() {
    let Some(nix_bin) = find_nix_binary("nix") else {
        eprintln!("skipping real_nix_path_info_and_nar_dump_path: `nix` binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let cli = CliEnv::new(tmp.path());
    let store = open_test_store(tmp.path()).await;

    let (file_pi, file_nar) =
        put_file_path(&store, "real-cli-leaf.txt", 0x11, b"hello from mantle store leaf\n", Vec::new(), None).await;
    let (dir_pi, dir_nar) =
        put_dir_path(&store, "real-cli-pkg-1.0", 0x22, vec![file_pi.store_path.clone()], None).await;

    let file_full = full_path(&file_pi.store_path);
    let dir_full = full_path(&dir_pi.store_path);

    // Materialize into an isolated temp store root so upstream Nix's LocalFSStore
    // (`unix://<sock>?real=<host_store_root>`) can read store paths without touching `/nix/store`.
    let host_store_root = tmp.path().join("host-store");
    std::fs::create_dir_all(&host_store_root).unwrap();
    for pi in [&file_pi, &dir_pi] {
        let dest = host_store_root.join(pi.store_path.to_string());
        let bs = store.blob_service();
        let ds = store.directory_service();
        crunch_store::export_castore_to_disk(&pi.node, dest.to_str().unwrap(), &bs, &ds).await.unwrap();
    }

    for trusted in [false, true] {
        let label = if trusted { "trusted" } else { "untrusted" };
        let sock = tmp.path().join(format!("pathinfo-{label}.sock"));
        let daemon = start_daemon(
            Arc::clone(&store),
            sock,
            trusted,
            Some(host_store_root.clone()),
            NixDaemonSecurityPolicy::default(),
        )
        .await;
        let url = daemon.unix_url();
        let url_with_real = format!("{url}?real={}", host_store_root.display());

        // 2a. `nix path-info --json`
        let info_out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "path-info",
                    "--store",
                    &url,
                    "--json",
                    &file_full,
                    &dir_full,
                ],
                Some(&url),
                None,
            )
            .await;
        eprintln!("Test 2a ({label} path-info):\n{}", format_output(&info_out));
        assert!(info_out.status.success(), "`nix path-info --json` ({label}) failed:\n{}", format_output(&info_out));
        let json: serde_json::Value =
            serde_json::from_slice(&info_out.stdout).expect("nix path-info --json produced invalid JSON");

        // Handle both JSON object (Nix >= 2.19 default) and array formats.
        let lookup_entry = |path: &str| -> &serde_json::Value {
            if let Some(obj) = json.as_object() {
                obj.get(path).unwrap_or_else(|| panic!("missing key '{path}' in JSON object: {json}"))
            } else if let Some(arr) = json.as_array() {
                arr.iter()
                    .find(|v| v.get("path").and_then(|p| p.as_str()) == Some(path))
                    .unwrap_or_else(|| panic!("missing path '{path}' in JSON array: {json}"))
            } else {
                panic!("unexpected JSON shape from nix path-info: {json}");
            }
        };

        let file_entry = lookup_entry(&file_full);
        assert_eq!(file_entry["narSize"].as_u64(), Some(file_pi.nar_size));
        assert_eq!(file_entry["narHash"].as_str(), Some(sri_sha256(&file_nar).as_str()));
        let file_refs: Vec<&str> =
            file_entry["references"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(file_refs.is_empty(), "expected empty refs for leaf, got {file_refs:?}");

        let dir_entry = lookup_entry(&dir_full);
        assert_eq!(dir_entry["narSize"].as_u64(), Some(dir_pi.nar_size));
        assert_eq!(dir_entry["narHash"].as_str(), Some(sri_sha256(&dir_nar).as_str()));
        let dir_refs: Vec<&str> =
            dir_entry["references"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(dir_refs, vec![file_full.as_str()]);

        // 2b. `nix store dump-path` on file and directory paths (byte-for-byte NAR match).
        for (path, expected_nar) in [(&file_full, &file_nar), (&dir_full, &dir_nar)] {
            let dump_out = cli
                .run(
                    &nix_bin,
                    &[
                        "--extra-experimental-features",
                        "nix-command",
                        "store",
                        "dump-path",
                        "--store",
                        &url_with_real,
                        path,
                    ],
                    Some(&url_with_real),
                    None,
                )
                .await;
            assert!(
                dump_out.status.success(),
                "`nix store dump-path` ({label}) failed for {path}:\n{}",
                format_output(&dump_out)
            );
            assert_eq!(
                dump_out.stdout, *expected_nar,
                "NAR bytes from `nix store dump-path` ({label}) differed for {path}"
            );
        }

        daemon.shutdown().await.unwrap();
    }
}

// ── Test 3: real nix store add-file / nix copy into Mantle store ─────────────

#[tokio::test]
async fn real_nix_copy_and_add_file_untrusted_and_trusted() {
    let Some(nix_bin) = find_nix_binary("nix") else {
        eprintln!("skipping real_nix_copy_and_add_file_untrusted_and_trusted: `nix` binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let cli = CliEnv::new(tmp.path());

    // Create two sample files on disk.
    let ca_file = tmp.path().join("mantle-ca-sample.txt");
    let ca_content = b"content-addressed file uploaded by real upstream nix\n";
    std::fs::write(&ca_file, ca_content).unwrap();

    // Populate a temp local source store using real `nix store add-file`.
    let src_root = tmp.path().join("local-src-store");
    std::fs::create_dir_all(&src_root).unwrap();
    let src_store_url = format!("local?root={}", src_root.display());

    let add_local = cli
        .run(
            &nix_bin,
            &[
                "--extra-experimental-features",
                "nix-command",
                "store",
                "add-file",
                "--store",
                &src_store_url,
                ca_file.to_str().unwrap(),
            ],
            None,
            None,
        )
        .await;
    eprintln!("Test 3 setup (local store add-file):\n{}", format_output(&add_local));
    assert!(add_local.status.success(), "local `nix store add-file` failed:\n{}", format_output(&add_local));
    let copied_path = String::from_utf8_lossy(&add_local.stdout).trim().to_string();
    assert!(copied_path.starts_with("/nix/store/"), "unexpected store path from add-file: {copied_path:?}");

    // Also inspect what `nix store add-file` directly against our daemon does.
    for trusted in [false, true] {
        let label = if trusted { "trusted" } else { "untrusted" };
        let store_dir_root = tmp.path().join(format!("mantle-store-{label}"));
        let host_store_root = tmp.path().join(format!("mantle-host-store-{label}"));
        std::fs::create_dir_all(&host_store_root).unwrap();
        let store = open_test_store(&store_dir_root).await;
        let sock = tmp.path().join(format!("upload-{label}.sock"));
        let daemon = start_daemon(
            Arc::clone(&store),
            sock,
            trusted,
            Some(host_store_root.clone()),
            NixDaemonSecurityPolicy::default(),
        )
        .await;
        let url = daemon.unix_url();
        let url_with_real = format!("{url}?real={}", host_store_root.display());

        // 3a. Probe `nix copy --from local?root=<src> --to unix://<sock> <path>`
        let mut copy_args = vec![
            "--extra-experimental-features",
            "nix-command",
            "copy",
            "--from",
            &src_store_url,
            "--to",
            &url,
        ];
        if trusted {
            copy_args.push("--no-check-sigs");
        }
        copy_args.push(&copied_path);

        let copy_out = cli.run(&nix_bin, &copy_args, Some(&url), None).await;
        eprintln!("Test 3a ({label} nix copy):\n{}", format_output(&copy_out));
        assert!(copy_out.status.success(), "`nix copy` ({label}) failed:\n{}", format_output(&copy_out));

        // Verify via real `nix path-info --json` against our daemon.
        let pi_out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "path-info",
                    "--store",
                    &url,
                    "--json",
                    &copied_path,
                ],
                Some(&url),
                None,
            )
            .await;
        eprintln!("Test 3a ({label} path-info after copy):\n{}", format_output(&pi_out));
        assert!(pi_out.status.success(), "`nix path-info` after copy ({label}) failed:\n{}", format_output(&pi_out));

        // Verify directly via Mantle's `StoreHandle`.
        let base = copied_path.strip_prefix("/nix/store/").unwrap();
        let sp = StorePath::<String>::from_bytes(base.as_bytes()).unwrap();
        let stored = store
            .pathinfo_service()
            .get(*sp.digest())
            .await
            .unwrap()
            .expect("copied store path must exist in Mantle StoreHandle");
        assert_eq!(stored.store_path, sp);
        assert!(stored.ca.is_some(), "CA hash should be preserved in Mantle PathInfo");

        // Verify NAR round-trip matches the local source store's NAR (and that
        // `ingest_wire_path` materialized the copied path into `host_store_root`).
        let dump_mantle = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "store",
                    "dump-path",
                    "--store",
                    &url_with_real,
                    &copied_path,
                ],
                Some(&url_with_real),
                None,
            )
            .await;
        assert!(
            dump_mantle.status.success(),
            "`nix store dump-path` on mantle ({label}) failed:\n{}",
            format_output(&dump_mantle)
        );
        let dump_src = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "store",
                    "dump-path",
                    "--store",
                    &src_store_url,
                    &copied_path,
                ],
                None,
                None,
            )
            .await;
        assert!(
            dump_src.status.success(),
            "`nix store dump-path` on src ({label}) failed:\n{}",
            format_output(&dump_src)
        );
        assert_eq!(dump_mantle.stdout, dump_src.stdout);

        // 3b. Direct `nix store add-file --store unix://<sock>` (flat CA fixed-output upload)
        let direct_file = tmp.path().join(format!("direct-add-{label}.txt"));
        let direct_content = format!("direct add-file test ({label})\n");
        std::fs::write(&direct_file, &direct_content).unwrap();
        let add_direct = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "store",
                    "add-file",
                    "--store",
                    &url,
                    direct_file.to_str().unwrap(),
                ],
                Some(&url),
                None,
            )
            .await;
        eprintln!("Test 3b ({label} direct nix store add-file):\n{}", format_output(&add_direct));
        assert!(
            add_direct.status.success(),
            "direct `nix store add-file` ({label}) failed:\n{}",
            format_output(&add_direct)
        );
        let direct_path = String::from_utf8_lossy(&add_direct.stdout).trim().to_string();
        assert!(direct_path.starts_with("/nix/store/"), "unexpected direct store path: {direct_path:?}");
        let direct_sp =
            StorePath::<String>::from_bytes(direct_path.strip_prefix("/nix/store/").unwrap().as_bytes()).unwrap();
        let direct_stored = store
            .pathinfo_service()
            .get(*direct_sp.digest())
            .await
            .unwrap()
            .expect("directly added file must exist in Mantle StoreHandle");
        assert_eq!(direct_stored.store_path, direct_sp);
        assert!(direct_stored.ca.is_some(), "direct add-file must preserve CA hash");
        let direct_pi_out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "path-info",
                    "--store",
                    &url,
                    "--json",
                    &direct_path,
                ],
                Some(&url),
                None,
            )
            .await;
        assert!(
            direct_pi_out.status.success(),
            "`nix path-info` after direct add-file ({label}) failed:\n{}",
            format_output(&direct_pi_out)
        );

        // 3c. Direct `nix store add --mode nar --store unix://<sock>` (recursive CA directory upload)
        let direct_dir = tmp.path().join(format!("direct-dir-{label}"));
        std::fs::create_dir_all(direct_dir.join("sub")).unwrap();
        std::fs::write(direct_dir.join("sub/hello.txt"), format!("recursive dir upload ({label})\n")).unwrap();
        let add_dir = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "store",
                    "add",
                    "--mode",
                    "nar",
                    "--store",
                    &url,
                    direct_dir.to_str().unwrap(),
                ],
                Some(&url),
                None,
            )
            .await;
        eprintln!("Test 3c ({label} direct nix store add --mode nar):\n{}", format_output(&add_dir));
        assert!(
            add_dir.status.success(),
            "direct `nix store add --mode nar` ({label}) failed:\n{}",
            format_output(&add_dir)
        );
        let direct_dir_path = String::from_utf8_lossy(&add_dir.stdout).trim().to_string();
        let direct_dir_sp =
            StorePath::<String>::from_bytes(direct_dir_path.strip_prefix("/nix/store/").unwrap().as_bytes()).unwrap();
        let direct_dir_stored = store
            .pathinfo_service()
            .get(*direct_dir_sp.digest())
            .await
            .unwrap()
            .expect("directly added directory must exist in Mantle StoreHandle");
        assert_eq!(direct_dir_stored.store_path, direct_dir_sp);
        assert!(direct_dir_stored.ca.is_some(), "direct add --mode nar must preserve recursive CA hash");

        daemon.shutdown().await.unwrap();
    }
}

// ── Test 3d: multi-path closure nix copy + untrusted Ed25519 signature gate ──

#[tokio::test]
async fn real_nix_copy_closure_signature_enforcement() {
    let Some(nix_bin) = find_nix_binary("nix") else {
        eprintln!("skipping real_nix_copy_closure_signature_enforcement: `nix` binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let cli = CliEnv::new(tmp.path());

    // Source Mantle daemon with a signed two-path input-addressed closure (dir -> file).
    let src_store = open_test_store(&tmp.path().join("src-store")).await;
    let src_host_root = tmp.path().join("src-host-store");
    std::fs::create_dir_all(&src_host_root).unwrap();

    let (file_pi, file_nar) =
        put_file_path(&src_store, "closure-leaf.txt", 0x41, b"signed closure leaf\n", Vec::new(), None).await;
    let (dir_pi, dir_nar) =
        put_dir_path(&src_store, "closure-pkg-1.0", 0x42, vec![file_pi.store_path.clone()], None).await;

    for pi in [&file_pi, &dir_pi] {
        let dest = src_host_root.join(pi.store_path.to_string());
        let bs = src_store.blob_service();
        let ds = src_store.directory_service();
        crunch_store::export_castore_to_disk(&pi.node, dest.to_str().unwrap(), &bs, &ds).await.unwrap();
    }

    let src_daemon = start_daemon(
        Arc::clone(&src_store),
        tmp.path().join("src.sock"),
        true,
        Some(src_host_root.clone()),
        NixDaemonSecurityPolicy::default(),
    )
    .await;
    let src_url = format!("{}?real={}", src_daemon.unix_url(), src_host_root.display());
    let dir_full = full_path(&dir_pi.store_path);
    let file_full = full_path(&file_pi.store_path);

    let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let pubkey_str = format!("real-cli-test-1:{}", BASE64.encode(key.verifying_key().as_bytes()));

    // (a) Untrusted destination WITHOUT trusted_public_keys must REJECT the closure copy.
    {
        let dst_store = open_test_store(&tmp.path().join("dst-untrusted-nokey")).await;
        let dst_daemon = start_daemon(
            Arc::clone(&dst_store),
            tmp.path().join("dst-nokey.sock"),
            false,
            None,
            NixDaemonSecurityPolicy::default(),
        )
        .await;
        let dst_url = dst_daemon.unix_url();
        let out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "copy",
                    "--from",
                    &src_url,
                    "--to",
                    &dst_url,
                    &dir_full,
                ],
                Some(&dst_url),
                None,
            )
            .await;
        eprintln!("Test 3d(a) untrusted copy without trusted key:\n{}", format_output(&out));
        assert!(
            !out.status.success(),
            "untrusted daemon without trusted_public_keys must reject input-addressed closure copy"
        );
        assert!(
            dst_store.pathinfo_service().get(*dir_pi.store_path.digest()).await.unwrap().is_none(),
            "rejected closure path must not be persisted"
        );
        dst_daemon.shutdown().await.unwrap();
    }

    // (b) Untrusted destination WITH matching trusted_public_keys must ACCEPT the signed closure!
    {
        let dst_store = open_test_store(&tmp.path().join("dst-untrusted-withkey")).await;
        let dst_daemon = start_daemon(
            Arc::clone(&dst_store),
            tmp.path().join("dst-withkey.sock"),
            false,
            None,
            NixDaemonSecurityPolicy {
                trusted_public_keys: vec![pubkey_str],
                ..NixDaemonSecurityPolicy::default()
            },
        )
        .await;
        let dst_url = dst_daemon.unix_url();
        let out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "copy",
                    "--from",
                    &src_url,
                    "--to",
                    &dst_url,
                    &dir_full,
                ],
                Some(&dst_url),
                None,
            )
            .await;
        eprintln!("Test 3d(b) untrusted copy WITH trusted key:\n{}", format_output(&out));
        assert!(
            out.status.success(),
            "untrusted daemon with matching trusted_public_keys failed to accept signed closure:\n{}",
            format_output(&out)
        );
        for (sp, expected_nar) in [(&file_pi.store_path, &file_nar), (&dir_pi.store_path, &dir_nar)] {
            let stored = dst_store
                .pathinfo_service()
                .get(*sp.digest())
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("expected {sp} to land in dst_store"));
            assert_eq!(stored.nar_size, expected_nar.len() as u64);
            let mut rendered = Vec::new();
            dst_store.render_nar(&stored.node, &mut rendered).await.unwrap();
            assert_eq!(rendered, *expected_nar);
        }
        // Verify references survived via real `nix path-info --json`
        let pi_out = cli
            .run(
                &nix_bin,
                &[
                    "--extra-experimental-features",
                    "nix-command",
                    "path-info",
                    "--store",
                    &dst_url,
                    "--json",
                    &dir_full,
                ],
                Some(&dst_url),
                None,
            )
            .await;
        assert!(pi_out.status.success());
        let json: serde_json::Value = serde_json::from_slice(&pi_out.stdout).unwrap();
        let entry = json.as_object().unwrap().get(&dir_full).unwrap();
        let refs: Vec<&str> = entry["references"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(refs, vec![file_full.as_str()]);

        dst_daemon.shutdown().await.unwrap();
    }

    src_daemon.shutdown().await.unwrap();
}

// ── Test 4: nix-store --query --referrers & --gc --print-roots ───────────────

#[tokio::test]
async fn real_nix_store_query_referrers_and_gc_roots() {
    let Some(nix_store_bin) = find_nix_binary("nix-store") else {
        eprintln!("skipping real_nix_store_query_referrers_and_gc_roots: `nix-store` binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let cli = CliEnv::new(tmp.path());
    let store = open_test_store(tmp.path()).await;

    let (drv_pi, _) = put_file_path(
        &store,
        "real-cli-leaf.drv",
        0x30,
        b"Derive([],[],[],\"x86_64-linux\",\"/bin/sh\",[],[])\n",
        Vec::new(),
        None,
    )
    .await;
    let (leaf_pi, _) = put_file_path(
        &store,
        "real-cli-shared-lib",
        0x31,
        b"shared library payload\n",
        Vec::new(),
        Some(drv_pi.store_path.clone()),
    )
    .await;
    let (ref_a_pi, _) =
        put_file_path(&store, "real-cli-consumer-a", 0x32, b"consumer a\n", vec![leaf_pi.store_path.clone()], None)
            .await;
    let (ref_b_pi, _) =
        put_file_path(&store, "real-cli-consumer-b", 0x33, b"consumer b\n", vec![leaf_pi.store_path.clone()], None)
            .await;

    let drv_full = full_path(&drv_pi.store_path);
    let leaf_full = full_path(&leaf_pi.store_path);
    let ref_a_full = full_path(&ref_a_pi.store_path);
    let ref_b_full = full_path(&ref_b_pi.store_path);

    // Register a retained GC root directly in Mantle's store.
    store.pin_retained_root(&ref_a_full, "real-cli-gate", "test-retained-root").await.unwrap();

    for trusted in [false, true] {
        let label = if trusted { "trusted" } else { "untrusted" };
        let sock = tmp.path().join(format!("referrers-{label}.sock"));
        let daemon = start_daemon(Arc::clone(&store), sock, trusted, None, NixDaemonSecurityPolicy::default()).await;
        let url = daemon.unix_url();

        // 4a. `nix-store --query --referrers <leaf>`
        let ref_out = cli.run(&nix_store_bin, &["--query", "--referrers", &leaf_full], Some(&url), None).await;
        eprintln!("Test 4a ({label} nix-store --query --referrers):\n{}", format_output(&ref_out));
        assert!(
            ref_out.status.success(),
            "`nix-store --query --referrers` ({label}) failed:\n{}",
            format_output(&ref_out)
        );
        let referrers: BTreeSet<String> = String::from_utf8_lossy(&ref_out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            referrers,
            BTreeSet::from([ref_a_full.clone(), ref_b_full.clone()]),
            "unexpected referrers ({label}): {referrers:?}"
        );

        // 4b. `nix-store --query --valid-derivers <leaf>`
        let drv_out = cli.run(&nix_store_bin, &["--query", "--valid-derivers", &leaf_full], Some(&url), None).await;
        eprintln!("Test 4b ({label} nix-store --query --valid-derivers):\n{}", format_output(&drv_out));
        assert!(
            drv_out.status.success(),
            "`nix-store --query --valid-derivers` ({label}) failed:\n{}",
            format_output(&drv_out)
        );
        let derivers: Vec<String> = String::from_utf8_lossy(&drv_out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(derivers, vec![drv_full.clone()]);

        // 4c. `nix-store --gc --print-roots` (exercises FIND_ROOTS opcode 14)
        let roots_out = cli.run(&nix_store_bin, &["--gc", "--print-roots"], Some(&url), None).await;
        eprintln!("Test 4c ({label} nix-store --gc --print-roots):\n{}", format_output(&roots_out));
        assert!(
            roots_out.status.success(),
            "`nix-store --gc --print-roots` ({label}) failed:\n{}",
            format_output(&roots_out)
        );
        let roots_stdout = String::from_utf8_lossy(&roots_out.stdout);
        assert!(
            roots_stdout.contains(&ref_a_full),
            "expected `--gc --print-roots` ({label}) to contain '{ref_a_full}', got:\n{roots_stdout}"
        );

        // 4d. `nix path-info --derivation` & `nix store path-from-hash-part`
        if let Some(nix_bin) = find_nix_binary("nix") {
            let pi_drv_out = cli
                .run(
                    &nix_bin,
                    &[
                        "--extra-experimental-features",
                        "nix-command",
                        "path-info",
                        "--store",
                        &url,
                        "--derivation",
                        &leaf_full,
                    ],
                    Some(&url),
                    None,
                )
                .await;
            eprintln!("Test 4d ({label} nix path-info --derivation):\n{}", format_output(&pi_drv_out));
            assert!(
                pi_drv_out.status.success(),
                "`nix path-info --derivation` ({label}) failed:\n{}",
                format_output(&pi_drv_out)
            );
            assert!(
                String::from_utf8_lossy(&pi_drv_out.stdout).contains(&drv_full),
                "expected `nix path-info --derivation` ({label}) to contain '{drv_full}'"
            );

            let hash_part = &leaf_pi.store_path.to_string()[..32];
            let hash_out = cli
                .run(
                    &nix_bin,
                    &[
                        "--extra-experimental-features",
                        "nix-command",
                        "store",
                        "path-from-hash-part",
                        "--store",
                        &url,
                        hash_part,
                    ],
                    Some(&url),
                    None,
                )
                .await;
            eprintln!("Test 4e ({label} nix store path-from-hash-part):\n{}", format_output(&hash_out));
            assert!(
                hash_out.status.success(),
                "`nix store path-from-hash-part` ({label}) failed:\n{}",
                format_output(&hash_out)
            );
            assert_eq!(String::from_utf8_lossy(&hash_out.stdout).trim(), leaf_full);
        }

        // 4f. Verify `nix-store --realise --add-root <link> <leaf>` creates an indirect GC root
        // via ADD_INDIRECT_ROOT (12), is listed by FIND_ROOTS (`--gc --print-roots`), and
        // disappears once the symlink is removed.
        {
            let root_link = tmp.path().join(format!("real-cli-indirect-root-{label}"));
            let add_root_out = cli
                .run(
                    &nix_store_bin,
                    &["--add-root", root_link.to_str().unwrap(), "--realise", &leaf_full],
                    Some(&url),
                    None,
                )
                .await;
            eprintln!("Test 4f ({label} nix-store --add-root --realise):\n{}", format_output(&add_root_out));
            assert!(
                add_root_out.status.success(),
                "`nix-store --add-root --realise` ({label}) failed:\n{}",
                format_output(&add_root_out)
            );
            assert_eq!(
                std::fs::read_link(&root_link).unwrap(),
                PathBuf::from(&leaf_full),
                "expected indirect root symlink ({label}) to point to leaf"
            );

            let roots_after = cli.run(&nix_store_bin, &["--gc", "--print-roots"], Some(&url), None).await;
            eprintln!(
                "Test 4f ({label} nix-store --gc --print-roots after --add-root):\n{}",
                format_output(&roots_after)
            );
            assert!(roots_after.status.success());
            let roots_after_stdout = String::from_utf8_lossy(&roots_after.stdout);
            assert!(
                roots_after_stdout.contains(root_link.to_str().unwrap()) && roots_after_stdout.contains(&leaf_full),
                "expected `--gc --print-roots` ({label}) after `--add-root` to list '{}' -> '{leaf_full}', got:\n{roots_after_stdout}",
                root_link.display()
            );

            std::fs::remove_file(&root_link).unwrap();
            let roots_removed = cli.run(&nix_store_bin, &["--gc", "--print-roots"], Some(&url), None).await;
            assert!(roots_removed.status.success());
            let roots_removed_stdout = String::from_utf8_lossy(&roots_removed.stdout);
            assert!(
                !roots_removed_stdout.contains(root_link.to_str().unwrap()),
                "removed indirect root '{}' must no longer be listed by `--gc --print-roots` ({label}):\n{roots_removed_stdout}",
                root_link.display()
            );
        }

        daemon.shutdown().await.unwrap();
    }
}
