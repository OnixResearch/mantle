//! End-to-end `AF_UNIX` integration tests for the hot persistent incremental
//! Nickel evaluation & shell memoization daemon (`crunch_eval::hot_daemon`).

#![forbid(unsafe_code)]

use std::fs;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use crunch_eval::hot_daemon::CacheOutcome;
use crunch_eval::hot_daemon::HOT_EVAL_SCHEMA_V1;
use crunch_eval::hot_daemon::HOT_EVAL_WIRE_MAGIC;
use crunch_eval::hot_daemon::HotDaemonConfig;
use crunch_eval::hot_daemon::HotDaemonError;
use crunch_eval::hot_daemon::HotEvalClient;
use crunch_eval::hot_daemon::HotEvalDaemon;

fn write_multi_module_project(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let common = dir.join("common.ncl");
    let pkg_a = dir.join("pkg_a.ncl");
    let root = dir.join("workspace.ncl");

    fs::write(
        &common,
        r#"{
          mk_pkg = fun pkg_name pkg_version pkg_deps => {
            name = pkg_name,
            version = pkg_version,
            full_id = "%{pkg_name}-%{pkg_version}",
            deps = pkg_deps,
            flags = std.array.map (fun d => "--with-%{d}") pkg_deps,
            checks = std.array.generate (fun i => i * i + 1) 32,
          },
        }"#,
    )
    .unwrap();

    fs::write(
        &pkg_a,
        r#"let c = import "common.ncl" in {
          base_version = "2.4.0",
          core = c.mk_pkg "mantle-core" "2.4.0" ["blake3", "serde", "nickel", "store"],
        }"#,
    )
    .unwrap();

    fs::write(
        &root,
        r#"let c = import "common.ncl" in
        let a = import "pkg_a.ncl" in {
          alpha = c.mk_pkg "alpha" a.base_version ["mantle-core", "eval", "daemon"],
          beta = c.mk_pkg "beta" "1.0.0" ["runtime", "net"],
          shell = {
            env = {
              MANTLE_ENV = "hot-daemon-e2e",
              MANTLE_CORE_VERSION = a.base_version,
              MANTLE_JOBS = 16,
            },
            path_prepend = ["/mantle/store/00000000000000000000000000000000-mantle/bin"],
            shell_hook = "echo hot-shell-ready",
          },
        }"#,
    )
    .unwrap();

    (common, pkg_a, root)
}

#[test]
fn e2e_cold_vs_warm_1rtt_af_unix_latency_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let (_common, _pkg_a, root) = write_multi_module_project(dir.path());
    let sock = dir.path().join("hot-mantled.sock");

    let mut daemon = HotEvalDaemon::bind(&sock, HotDaemonConfig::default()).unwrap();

    // Verify bound socket carries strict 0600 owner-only permissions.
    let sock_meta = fs::symlink_metadata(&sock).unwrap();
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let mut client = HotEvalClient::connect(&sock).unwrap();

    // Measure cold 1-RTT AF_UNIX eval (full Nickel parse + eval + closure hash).
    let cold_start = Instant::now();
    let cold = client.eval_file(&root, Some("alpha"), &[]).unwrap();
    let cold_elapsed = cold_start.elapsed();
    assert_eq!(cold.schema(), HOT_EVAL_SCHEMA_V1);
    assert_eq!(cold.outcome(), CacheOutcome::Miss);
    assert_eq!(cold.tracked_inputs().len(), 3);

    // Measure warm 1-RTT AF_UNIX hits across 25 consecutive RPCs.
    let iterations = 25_u32;
    let mut warm_samples_us = Vec::with_capacity(usize::try_from(iterations).unwrap());
    for _ in 0..iterations {
        let warm_start = Instant::now();
        let warm = client.eval_file(&root, Some("alpha"), &[]).unwrap();
        let warm_elapsed = warm_start.elapsed();
        assert_eq!(warm.outcome(), CacheOutcome::Hit);
        assert_eq!(warm.canonical_json(), cold.canonical_json());
        assert_eq!(warm.key(), cold.key());
        assert_eq!(warm.output_blake3(), cold.output_blake3());
        warm_samples_us.push(warm_elapsed.as_micros());
    }

    warm_samples_us.sort_unstable();
    let median_warm_us = warm_samples_us[warm_samples_us.len() / 2];
    let avg_warm_us = warm_samples_us.iter().sum::<u128>() / u128::from(iterations);
    let cold_ms = cold_elapsed.as_secs_f64() * 1_000.0;
    let median_warm_ms = (median_warm_us as f64) / 1_000.0;
    let speedup = cold_ms / median_warm_ms.max(0.001);

    eprintln!(
        "[l2-hot-mantled] cold={cold_ms:.3}ms warm_median={median_warm_ms:.3}ms warm_avg={:.3}ms speedup={speedup:.1}x",
        (avg_warm_us as f64) / 1_000.0
    );

    assert!(
        median_warm_ms < 5.0,
        "expected warm 1-RTT AF_UNIX RPC median latency < 5 ms, observed {median_warm_ms:.3} ms"
    );

    let stats = client.stats().unwrap();
    assert_eq!(stats.nickel_evals, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, u64::from(iterations));
    assert_eq!(stats.entries, 1);

    // Graceful Shutdown RPC stops daemon cleanly and removes socket.
    client.shutdown().unwrap();
    daemon.shutdown().unwrap();
    assert!(!sock.exists(), "socket file should be unlinked after clean shutdown");
}

#[test]
fn e2e_one_file_edit_invalidates_only_dependent_targets_and_keeps_unrelated_hot() {
    let dir = tempfile::tempdir().unwrap();
    let dep_a = dir.path().join("dep_a.ncl");
    let dep_b = dir.path().join("dep_b.ncl");
    let app_a = dir.path().join("app_a.ncl");
    let app_b = dir.path().join("app_b.ncl");

    fs::write(&dep_a, r#"{ rev = "rev-001", port = 7001 }"#).unwrap();
    fs::write(&dep_b, r#"{ rev = "rev-999", port = 9001 }"#).unwrap();
    fs::write(
        &app_a,
        r#"let d = import "dep_a.ncl" in {
          service = "alpha",
          rev = d.rev,
          port = d.port,
          env = { ALPHA_REV = d.rev, ALPHA_PORT = d.port },
        }"#,
    )
    .unwrap();
    fs::write(
        &app_b,
        r#"let d = import "dep_b.ncl" in {
          service = "beta",
          rev = d.rev,
          port = d.port,
        }"#,
    )
    .unwrap();

    let sock = dir.path().join("invalidate.sock");
    let mut daemon = HotEvalDaemon::bind(&sock, HotDaemonConfig::default()).unwrap();
    let mut client = HotEvalClient::connect(&sock).unwrap();

    // Populate app_a (both EvalFile and ShellExport) and unrelated app_b.
    let a_cold = client.eval_file(&app_a, None, &[]).unwrap();
    let a_shell_cold = client.shell_export(&app_a, None, &[]).unwrap();
    let b_cold = client.eval_file(&app_b, None, &[]).unwrap();
    assert_eq!(a_cold.outcome(), CacheOutcome::Miss);
    assert_eq!(a_shell_cold.outcome(), CacheOutcome::Miss);
    assert_eq!(b_cold.outcome(), CacheOutcome::Miss);

    // Confirm app_b is warm before the edit.
    let b_hit_1 = client.eval_file(&app_b, None, &[]).unwrap();
    assert_eq!(b_hit_1.outcome(), CacheOutcome::Hit);
    let stats_before = client.stats().unwrap();
    assert_eq!(stats_before.hits, 1);
    assert_eq!(stats_before.nickel_evals, 3);

    // Edit ONLY dep_a.ncl (same byte length to prove BLAKE3 content detection).
    fs::write(&dep_a, r#"{ rev = "rev-002", port = 7002 }"#).unwrap();

    // Automatic detection invalidates app_a's dependent entries (both EvalFile & ShellExport).
    let a_re = client.eval_file(&app_a, None, &[]).unwrap();
    assert_eq!(a_re.outcome(), CacheOutcome::Miss);
    assert_ne!(a_re.key().input_closure_blake3, a_cold.key().input_closure_blake3);
    let parsed_a: serde_json::Value = serde_json::from_str(a_re.canonical_json()).unwrap();
    assert_eq!(parsed_a["rev"], "rev-002");
    assert_eq!(parsed_a["port"], 7002);

    // ShellExport for app_a also picks up the edited dep_a cleanly.
    let a_shell_re = client.shell_export(&app_a, None, &[]).unwrap();
    assert_eq!(a_shell_re.outcome(), CacheOutcome::Miss);
    assert_eq!(a_shell_re.shell_export().unwrap().env.get("ALPHA_REV").map(String::as_str), Some("rev-002"));

    // Unrelated app_b MUST STILL BE HOT (hit_count increases, nickel_evals unchanged!).
    let stats_mid = client.stats().unwrap();
    let b_hit_2 = client.eval_file(&app_b, None, &[]).unwrap();
    assert_eq!(b_hit_2.outcome(), CacheOutcome::Hit);
    assert_eq!(b_hit_2.canonical_json(), b_cold.canonical_json());
    let stats_after = client.stats().unwrap();
    assert_eq!(stats_after.hits, stats_mid.hits + 1);
    assert_eq!(stats_after.nickel_evals, stats_mid.nickel_evals);

    // Explicit InvalidatePath RPC evicts ONLY app_b while keeping app_a hot.
    let evicted = client.invalidate_path(&dep_b).unwrap();
    assert_eq!(evicted, 1);
    assert_eq!(client.eval_file(&app_a, None, &[]).unwrap().outcome(), CacheOutcome::Hit);
    assert_eq!(client.eval_file(&app_b, None, &[]).unwrap().outcome(), CacheOutcome::Miss);

    daemon.shutdown().unwrap();
}

#[test]
fn e2e_fail_closed_oversized_frame_symlink_socket_and_nonexistent_path_without_crashing() {
    let dir = tempfile::tempdir().unwrap();
    let valid_ncl = dir.path().join("ok.ncl");
    fs::write(&valid_ncl, r#"{ status = "alive", count = 7 }"#).unwrap();

    // 1. Reject symlink socket path on bind AND symlink parent directory on bind.
    let target_dummy = dir.path().join("dummy_target");
    fs::write(&target_dummy, b"not a socket").unwrap();
    let symlink_sock = dir.path().join("evil.sock");
    symlink(&target_dummy, &symlink_sock).unwrap();
    assert!(matches!(
        HotEvalDaemon::bind(&symlink_sock, HotDaemonConfig::default()),
        Err(HotDaemonError::UnsafeSocketPath(_))
    ));

    let real_subdir = dir.path().join("real_dir");
    fs::create_dir(&real_subdir).unwrap();
    let symlink_parent = dir.path().join("link_dir");
    symlink(&real_subdir, &symlink_parent).unwrap();
    assert!(matches!(
        HotEvalDaemon::bind(symlink_parent.join("d.sock"), HotDaemonConfig::default()),
        Err(HotDaemonError::UnsafeSocketPath(_))
    ));

    // 2. Start daemon with tight max_request_bytes (256 bytes) to test oversized frame rejection.
    let sock = dir.path().join("resilient.sock");
    let cfg = HotDaemonConfig {
        max_request_bytes: 256,
        io_timeout: Duration::from_secs(2),
        ..HotDaemonConfig::default()
    };
    let mut daemon = HotEvalDaemon::bind(&sock, cfg).unwrap();

    // Reject connecting through a symlink pointing at the live daemon socket.
    let link_to_live = dir.path().join("link_to_live.sock");
    symlink(&sock, &link_to_live).unwrap();
    assert!(matches!(HotEvalClient::connect(&link_to_live), Err(HotDaemonError::UnsafeSocketPath(_))));

    // 3. Send a raw oversized frame header (declared len = 10_000 > 256) to the live daemon.
    {
        let mut raw = UnixStream::connect(&sock).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut bad_header = [0u8; 8];
        bad_header[0..4].copy_from_slice(&HOT_EVAL_WIRE_MAGIC);
        bad_header[4..8].copy_from_slice(&10_000_u32.to_be_bytes());
        raw.write_all(&bad_header).unwrap();
        raw.flush().unwrap();

        // Daemon must reply with a framed Error response and close the offending stream cleanly.
        let mut resp_header = [0u8; 8];
        raw.read_exact(&mut resp_header).unwrap();
        assert_eq!(&resp_header[0..4], &HOT_EVAL_WIRE_MAGIC);
        let resp_len =
            usize::try_from(u32::from_be_bytes([resp_header[4], resp_header[5], resp_header[6], resp_header[7]]))
                .unwrap();
        let mut resp_body = vec![0u8; resp_len];
        raw.read_exact(&mut resp_body).unwrap();
        let resp_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(resp_json["status"], "error");
        assert_eq!(resp_json["code"], "frame_too_large");
    }

    // 4. Send a corrupted magic frame to verify protocol error fail-closed without crash.
    {
        let mut raw = UnixStream::connect(&sock).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        raw.write_all(b"NOPE\x00\x00\x00\x04{}").unwrap();
        raw.flush().unwrap();

        let mut resp_header = [0u8; 8];
        raw.read_exact(&mut resp_header).unwrap();
        assert_eq!(&resp_header[0..4], &HOT_EVAL_WIRE_MAGIC);
    }

    // 5. Daemon must STILL be healthy: nonexistent path fails closed, valid path succeeds!
    let mut client = HotEvalClient::connect(&sock).unwrap();
    let missing = dir.path().join("does-not-exist.ncl");
    assert!(client.eval_file(&missing, None, &[]).is_err());

    let ok_receipt = client.eval_file(&valid_ncl, None, &[]).unwrap();
    assert_eq!(ok_receipt.outcome(), CacheOutcome::Miss);
    let parsed: serde_json::Value = serde_json::from_str(ok_receipt.canonical_json()).unwrap();
    assert_eq!(parsed["status"], "alive");
    assert_eq!(parsed["count"], 7);

    let warm_receipt = client.eval_file(&valid_ncl, None, &[]).unwrap();
    assert_eq!(warm_receipt.outcome(), CacheOutcome::Hit);

    let stats = client.stats().unwrap();
    assert!(stats.rejected_requests >= 3, "expected >=3 rejected requests, got {}", stats.rejected_requests);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.nickel_evals, 1);

    daemon.shutdown().unwrap();
}

#[test]
fn e2e_bounded_lru_and_shell_export_over_af_unix() {
    let dir = tempfile::tempdir().unwrap();
    let (_common, _pkg_a, root) = write_multi_module_project(dir.path());
    let extra = dir.path().join("extra.ncl");
    fs::write(&extra, r#"{ name = "extra", value = 99 }"#).unwrap();

    let sock = dir.path().join("lru-shell.sock");
    let cfg = HotDaemonConfig {
        max_entries: 2,
        ..HotDaemonConfig::default()
    };
    let mut daemon = HotEvalDaemon::bind(&sock, cfg).unwrap();
    let mut client = HotEvalClient::connect(&sock).unwrap();

    // Cold shell export + warm hit over AF_UNIX.
    let shell_cold = client.shell_export(&root, Some("shell"), &[]).unwrap();
    assert_eq!(shell_cold.outcome(), CacheOutcome::Miss);
    let shell_payload = shell_cold.shell_export().expect("shell payload must be present");
    assert_eq!(shell_payload.env.get("MANTLE_ENV").map(String::as_str), Some("hot-daemon-e2e"));
    assert_eq!(shell_payload.env.get("MANTLE_CORE_VERSION").map(String::as_str), Some("2.4.0"));
    assert_eq!(shell_payload.env.get("MANTLE_JOBS").map(String::as_str), Some("16"));

    let shell_warm = client.shell_export(&root, Some("shell"), &[]).unwrap();
    assert_eq!(shell_warm.outcome(), CacheOutcome::Hit);
    assert_eq!(shell_warm.shell_export(), shell_cold.shell_export());

    // Fill slot 2 with beta, touch shell so beta is LRU, then insert extra -> evicts beta.
    assert_eq!(client.eval_file(&root, Some("beta"), &[]).unwrap().outcome(), CacheOutcome::Miss);
    assert_eq!(client.shell_export(&root, Some("shell"), &[]).unwrap().outcome(), CacheOutcome::Hit);
    assert_eq!(client.eval_file(&extra, None, &[]).unwrap().outcome(), CacheOutcome::Miss);

    let stats = client.stats().unwrap();
    assert_eq!(stats.entries, 2);
    assert_eq!(stats.evictions, 1);
    assert_eq!(client.shell_export(&root, Some("shell"), &[]).unwrap().outcome(), CacheOutcome::Hit);
    assert_eq!(client.eval_file(&root, Some("beta"), &[]).unwrap().outcome(), CacheOutcome::Miss);

    daemon.shutdown().unwrap();
}
