//! Proof #1 head-to-head benchmark & verification test:
//! Cold Nickel multi-module `mantle.devshell.v1` evaluation vs warm L2
//! [`HotEvalDaemon`] 1-RTT `AF_UNIX` shell export across >= 50 warm requests.

#![forbid(unsafe_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use crunch_eval::hot_daemon::CacheOutcome;
use crunch_eval::hot_daemon::HOT_EVAL_SCHEMA_V1;
use crunch_eval::hot_daemon::HotDaemonConfig;
use crunch_eval::hot_daemon::HotEvalClient;
use crunch_eval::hot_daemon::HotEvalDaemon;
use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;

const WARM_ITERATIONS: usize = 100;

fn write_devshell_project(dir: &Path, toolchain_rev: &str) -> (PathBuf, PathBuf, PathBuf) {
    let contracts = dir.join("contracts.ncl");
    let tools = dir.join("tools.ncl");
    let devshell = dir.join("mantle.devshell.ncl");

    fs::write(
        &contracts,
        r#"let non_empty_str =
  std.contract.from_predicate (fun s => std.is_string s && std.string.length s > 0)
in

let tool_spec = {
  bin | non_empty_str,
  description | non_empty_str,
  store_name_prefixes | Array non_empty_str,
  exclude_patterns | Array non_empty_str | default = [".drv", "-musl-", "-aarch64-", "-doc", "-man", "-nls", "-dev"],
  version_args | Array non_empty_str | default = ["--version"],
}
in

let pkg_config_spec = {
  package | non_empty_str,
  pc_file | non_empty_str,
  description | non_empty_str,
  store_name_prefixes | Array non_empty_str,
  required_suffix | String | default = "",
  exclude_patterns | Array non_empty_str | default = [".drv", "-musl-", "-aarch64-"],
  subdir | non_empty_str | default = "lib/pkgconfig",
}
in

{
  NonEmptyString = non_empty_str,
  ToolSpec = tool_spec,
  PkgConfigSpec = pkg_config_spec,
  DevShell = {
    schema | std.contract.Equal "mantle.devshell.v1",
    repo | non_empty_str,
    nix_invocations_allowed | std.contract.Equal 0,
    store_roots | Array non_empty_str,
    required_tools | { _ : tool_spec },
    optional_tools | { _ : tool_spec },
    pkgconfig_deps | { _ : pkg_config_spec },
    env | { _ : String },
    path_prepend | Array non_empty_str,
    shell_hook | String,
    env_policy | {
      RUSTC_WRAPPER | String,
      RUSTC_WRAPPER_OPT_IN | non_empty_str,
      CARGO_INCREMENTAL | std.contract.Equal "0",
      TMPDIR | non_empty_str,
      OPENSSL_PKG_CONFIG_AUTO | Bool,
    },
    linker_policy | {
      linker | non_empty_str,
      mold_flag | non_empty_str,
    },
  },
}
"#,
    )
    .expect("write contracts.ncl");

    fs::write(
        &tools,
        format!(
            r#"let mk_tool = fun bin_name desc prefixes => {{
  bin = bin_name,
  description = desc,
  store_name_prefixes = prefixes,
}}
in
{{
  toolchain_rev = "{toolchain_rev}",
  required_tools = {{
    rustc = mk_tool "rustc" "Rust compiler matching rust-toolchain.toml" ["rust-default-", "rustc-"],
    cargo = mk_tool "cargo" "Cargo workspace build driver" ["rust-default-", "cargo-"],
    clang = mk_tool "clang" "Clang C/C++ compiler and linker driver" ["clang-wrapper-", "clang-"],
    mold = mk_tool "mold" "Fast ELF linker" ["mold-unwrapped-wrapper-", "mold-"],
    pkg-config = mk_tool "pkg-config" "Native library discovery" ["pkg-config-wrapper-", "pkg-config-"],
    ar = mk_tool "ar" "Static archive tool" ["binutils-wrapper-", "llvm-binutils-wrapper-", "binutils-"],
    nu = mk_tool "nu" "Nushell interpreter" ["nushell-"],
    nickel = mk_tool "nickel" "Nickel configuration evaluator" ["nickel-1.", "nickel-lang-1."],
  }},
  optional_tools = {{
    verus = mk_tool "verus" "Verus formal verifier" ["octet-production-verus-", "verus-"],
    rustfmt = mk_tool "rustfmt" "Rust 2024 source formatter" ["rust-default-", "rustfmt-"],
  }},
  pkgconfig_deps = {{
    openssl-dev = {{
      package = "openssl",
      pc_file = "openssl.pc",
      description = "OpenSSL development headers and pkg-config metadata",
      store_name_prefixes = ["openssl-3.", "openssl-"],
      required_suffix = "-dev",
      subdir = "lib/pkgconfig",
    }},
  }},
  checks = std.array.generate (fun i => i * i + 1) 48,
}}
"#
        ),
    )
    .expect("write tools.ncl");

    fs::write(
        &devshell,
        r#"let contracts = import "contracts.ncl" in
let tools = import "tools.ncl" in
{
  schema = "mantle.devshell.v1",
  repo = "OnixResearch/mantle",
  nix_invocations_allowed = 0,
  store_roots = ["/mantle/store", "/nix/store"],
  required_tools = tools.required_tools,
  optional_tools = tools.optional_tools,
  pkgconfig_deps = tools.pkgconfig_deps,
  env = {
    CARGO_INCREMENTAL = "0",
    MANTLE_DEVSHELL_SCHEMA = "mantle.devshell.v1",
    MANTLE_DEVSHELL_ZERO_NIX = "1",
    MANTLE_TOOLCHAIN_REV = tools.toolchain_rev,
    RUST_LOG = "info",
    TMPDIR = "/tmp",
  },
  path_prepend = [
    "/mantle/store/00000000000000000000000000000000-rust-default/bin",
    "/mantle/store/00000000000000000000000000000000-clang-wrapper/bin",
    "/mantle/store/00000000000000000000000000000000-mold/bin",
  ],
  shell_hook = "",
  env_policy = {
    RUSTC_WRAPPER = "",
    RUSTC_WRAPPER_OPT_IN = "mantle rust-cache cargo-accel",
    CARGO_INCREMENTAL = "0",
    TMPDIR = "/tmp",
    OPENSSL_PKG_CONFIG_AUTO = true,
  },
  linker_policy = {
    linker = "clang",
    mold_flag = "-fuse-ld=mold",
  },
} | contracts.DevShell
"#,
    )
    .expect("write mantle.devshell.ncl");

    (contracts, tools, devshell)
}

fn assert_valid_receipt(receipt: &VerifiedHotEvalReceipt, expected_outcome: CacheOutcome, expected_rev: &str) {
    assert_eq!(receipt.schema(), HOT_EVAL_SCHEMA_V1);
    assert_eq!(receipt.outcome(), expected_outcome);
    assert_eq!(receipt.tracked_inputs().len(), 3);
    assert_eq!(receipt.output_blake3().len(), 64);

    let payload = receipt.shell_export().expect("shell_export payload must be present");
    assert_eq!(payload.env.get("CARGO_INCREMENTAL").map(String::as_str), Some("0"));
    assert_eq!(payload.env.get("MANTLE_DEVSHELL_SCHEMA").map(String::as_str), Some("mantle.devshell.v1"));
    assert_eq!(payload.env.get("MANTLE_TOOLCHAIN_REV").map(String::as_str), Some(expected_rev));
    assert_eq!(payload.path_prepend.len(), 3);
    assert!(payload.export_script.contains("export CARGO_INCREMENTAL='0'"));
}

fn percentile_sorted(sorted: &[f64], pct: f64) -> f64 {
    assert!(!sorted.is_empty());
    let max_idx = sorted.len() - 1;
    let rank = ((pct / 100.0) * (max_idx as f64)).round() as usize;
    sorted[rank.min(max_idx)]
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

#[test]
fn duel_1_cold_nickel_vs_warm_l2_hot_eval_daemon_over_af_unix() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let (_contracts, _tools, devshell_ncl) = write_devshell_project(dir.path(), "rust-1.88.0-r1");
    let sock = dir.path().join("duel1-hot-mantled.sock");

    let mut daemon = HotEvalDaemon::bind(&sock, HotDaemonConfig::default()).expect("bind HotEvalDaemon");
    let sock_meta = fs::symlink_metadata(&sock).expect("stat daemon socket");
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let mut client = HotEvalClient::connect(&sock).expect("connect HotEvalClient");

    // 1. Cold 1-RTT AF_UNIX shell export (full Nickel parse + contract eval + closure hash).
    let cold_t0 = Instant::now();
    let cold_receipt = client.shell_export(&devshell_ncl, None, &[]).expect("cold shell_export");
    let cold_elapsed = cold_t0.elapsed();
    assert_valid_receipt(&cold_receipt, CacheOutcome::Miss, "rust-1.88.0-r1");

    // 2. Warm 1-RTT AF_UNIX shell exports across >= 50 requests, verifying every sealed receipt.
    let mut warm_samples_us = Vec::with_capacity(WARM_ITERATIONS);
    for _ in 0..WARM_ITERATIONS {
        let t0 = Instant::now();
        let warm_receipt = client.shell_export(&devshell_ncl, None, &[]).expect("warm shell_export");
        let elapsed_us = (t0.elapsed().as_nanos() as f64) / 1_000.0;

        assert_valid_receipt(&warm_receipt, CacheOutcome::Hit, "rust-1.88.0-r1");
        assert_eq!(warm_receipt.key(), cold_receipt.key());
        assert_eq!(warm_receipt.canonical_json(), cold_receipt.canonical_json());
        assert_eq!(warm_receipt.output_blake3(), cold_receipt.output_blake3());
        assert_eq!(warm_receipt.shell_export(), cold_receipt.shell_export());

        warm_samples_us.push(elapsed_us);
    }

    warm_samples_us.sort_by(|a, b| a.total_cmp(b));
    let cold_us = (cold_elapsed.as_nanos() as f64) / 1_000.0;
    let cold_ms = cold_us / 1_000.0;

    let warm_min_us = warm_samples_us[0];
    let warm_p50_us = percentile_sorted(&warm_samples_us, 50.0);
    let warm_p95_us = percentile_sorted(&warm_samples_us, 95.0);
    let warm_p99_us = percentile_sorted(&warm_samples_us, 99.0);
    let warm_max_us = warm_samples_us[warm_samples_us.len() - 1];
    let warm_mean_us = warm_samples_us.iter().sum::<f64>() / (warm_samples_us.len() as f64);

    let warm_p50_ms = warm_p50_us / 1_000.0;
    let warm_p95_ms = warm_p95_us / 1_000.0;
    let warm_p99_ms = warm_p99_us / 1_000.0;
    let warm_mean_ms = warm_mean_us / 1_000.0;
    let speedup = cold_us / warm_p50_us.max(0.001);

    let stats = client.stats().expect("fetch daemon stats");
    assert_eq!(stats.nickel_evals, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, WARM_ITERATIONS as u64);
    assert_eq!(stats.entries, 1);

    let report = serde_json::json!({
        "schema": HOT_EVAL_SCHEMA_V1,
        "warm_iterations": WARM_ITERATIONS,
        "verified_receipts": WARM_ITERATIONS + 1,
        "tracked_inputs": cold_receipt.tracked_inputs().len(),
        "cold_eval_us": round3(cold_us),
        "cold_eval_ms": round3(cold_ms),
        "warm_min_us": round3(warm_min_us),
        "warm_p50_us": round3(warm_p50_us),
        "warm_p95_us": round3(warm_p95_us),
        "warm_p99_us": round3(warm_p99_us),
        "warm_max_us": round3(warm_max_us),
        "warm_mean_us": round3(warm_mean_us),
        "warm_p50_ms": round3(warm_p50_ms),
        "warm_p95_ms": round3(warm_p95_ms),
        "warm_p99_ms": round3(warm_p99_ms),
        "warm_mean_ms": round3(warm_mean_ms),
        "speedup_cold_vs_warm_p50": (speedup * 10.0).round() / 10.0,
        "nickel_evals": stats.nickel_evals,
        "cache_hits": stats.hits,
        "cache_misses": stats.misses,
        "output_blake3": cold_receipt.output_blake3(),
    });

    println!("DUEL_1_JSON: {}", serde_json::to_string(&report).expect("serialize duel report"));

    client.shutdown().expect("shutdown client");
    daemon.shutdown().expect("shutdown daemon");
    assert!(!sock.exists(), "socket must be removed after clean daemon shutdown");

    assert!(
        warm_p50_ms < 1.0,
        "expected warm L2 HotEvalDaemon 1-RTT AF_UNIX p50 < 1.0 ms, observed {warm_p50_ms:.4} ms ({warm_p50_us:.1} us)"
    );
    assert!(
        speedup >= 50.0,
        "expected warm L2 HotEvalDaemon speedup >= 50x vs cold Nickel eval, observed {speedup:.1}x (cold={cold_ms:.3} ms, warm_p50={warm_p50_ms:.4} ms)"
    );
}

#[test]
fn duel_1_single_file_edit_invalidates_devshell_and_recovers_warm_hits() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let (_contracts, tools_ncl, devshell_ncl) = write_devshell_project(dir.path(), "rust-1.88.0-r1");
    let sock = dir.path().join("duel1-invalidate.sock");

    let mut daemon = HotEvalDaemon::bind(&sock, HotDaemonConfig::default()).expect("bind HotEvalDaemon");
    let mut client = HotEvalClient::connect(&sock).expect("connect HotEvalClient");

    let initial = client.shell_export(&devshell_ncl, None, &[]).expect("initial shell_export");
    assert_valid_receipt(&initial, CacheOutcome::Miss, "rust-1.88.0-r1");

    let warm_before = client.shell_export(&devshell_ncl, None, &[]).expect("warm before edit");
    assert_valid_receipt(&warm_before, CacheOutcome::Hit, "rust-1.88.0-r1");

    // Mutate imported tools.ncl with identical byte length to verify BLAKE3 content invalidation.
    let updated_tools =
        fs::read_to_string(&tools_ncl).expect("read tools.ncl").replace("rust-1.88.0-r1", "rust-1.88.0-r2");
    fs::write(&tools_ncl, updated_tools).expect("write updated tools.ncl");

    let after_edit = client.shell_export(&devshell_ncl, None, &[]).expect("shell_export after edit");
    assert_valid_receipt(&after_edit, CacheOutcome::Miss, "rust-1.88.0-r2");
    assert_ne!(
        after_edit.key().input_closure_blake3,
        initial.key().input_closure_blake3,
        "closure digest must change after transitive dependency edit"
    );

    let warm_after = client.shell_export(&devshell_ncl, None, &[]).expect("warm after edit");
    assert_valid_receipt(&warm_after, CacheOutcome::Hit, "rust-1.88.0-r2");
    assert_eq!(warm_after.output_blake3(), after_edit.output_blake3());

    let stats = client.stats().expect("stats");
    assert_eq!(stats.nickel_evals, 2);
    assert_eq!(stats.hits, 2);

    client.shutdown().expect("shutdown client");
    daemon.shutdown().expect("shutdown daemon");
}
