//! SOTA Benchmark #1 / Duel 18:
//! 10,000-Package Modular Catalog + 200-Package Transitive OS Closure Graph Evaluation
//! on Mantle L2 Salsa/DICE [`HotEvalDaemon`] over 1-RTT `AF_UNIX` IPC.
//!
//! Generates a deterministic 100-shard x 100-package (10,000 packages total) Nickel catalog
//! with realistic dependency edges, versions, licenses, and categories, plus an
//! `os_closure.ncl` profile performing deduplicated transitive BFS closure resolution over
//! a 20-layer diamond DAG reaching exactly 200 unique OS packages.
//!
//! Benchmarks three real end-to-end workflows over `AF_UNIX` `HotEvalDaemon`:
//! 1. Cold 10,000-package catalog (100 shards) + 200-package OS closure evaluation (`cold_ms`)
//! 2. 1-package incremental edit in 1 shard -> invalidate ONLY that shard -> verify 99/100 shards
//!    remain memoized (`CacheOutcome::Hit`, 0 Nickel evals) and re-evaluate only the edited shard +
//!    `os_closure.ncl` (`incremental_1pkg_ms`)
//! 3. Warm repeated OS closure query across 50 `AF_UNIX` requests verifying a sealed
//!    [`VerifiedHotEvalReceipt`] on every query (`warm_p50_ms`, `warm_p95_ms`, `warm_p99_ms`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use crunch_eval::hot_daemon::CacheOutcome;
use crunch_eval::hot_daemon::HOT_EVAL_SCHEMA_V1;
use crunch_eval::hot_daemon::HotDaemonConfig;
use crunch_eval::hot_daemon::HotEvalClient;
use crunch_eval::hot_daemon::HotEvalDaemon;
use crunch_eval::hot_daemon::VerifiedHotEvalReceipt;
use serde::Deserialize;

const SHARD_COUNT: usize = 100;
const PACKAGES_PER_SHARD: usize = 100;
const TOTAL_PACKAGES: usize = SHARD_COUNT * PACKAGES_PER_SHARD;
const OS_CLOSURE_COUNT: usize = 200;
const OS_DAG_LAYERS: usize = 20;
const OS_LAYER_WIDTH: usize = 10;
const WARM_ITERATIONS: usize = 50;

const EDITED_SHARD_IDX: usize = 0;
const EDITED_PKG_LOCAL_IDX: usize = 7;
const EDITED_PKG_KEY: &str = "pkg_00_07";
const EDITED_PKG_NAME: &str = "pkg-00-07";
const INITIAL_EDITED_VERSION: &str = "2.4.1";
const UPDATED_EDITED_VERSION: &str = "2.4.2";

const LICENSES: [&str; 5] = ["MIT", "Apache-2.0", "BSD-3-Clause", "GPL-3.0-only", "MPL-2.0"];

const CATEGORIES: [&str; 10] = [
    "kernel", "libc", "crypto", "net", "fs", "runtime", "cli", "dev", "db", "gui",
];

#[derive(Debug, Deserialize)]
struct ShardPackageMeta {
    license: String,
}

#[derive(Debug, Deserialize)]
struct EvaluatedShard {
    shard_id: usize,
    pkg_count: usize,
    packages: BTreeMap<String, ShardPackageMeta>,
}

#[derive(Debug, Deserialize)]
struct EvaluatedOsClosure {
    schema: String,
    profile: String,
    os_root_count: usize,
    os_closure_count: usize,
    frontier_remaining: usize,
    edited_pkg_name: String,
    edited_pkg_version: String,
    closure_specs: Vec<String>,
}

struct CatalogFixture {
    shard_paths: Vec<PathBuf>,
    os_closure_path: PathBuf,
}

fn pkg_key(global_idx: usize) -> String {
    let shard = global_idx / PACKAGES_PER_SHARD;
    let local = global_idx % PACKAGES_PER_SHARD;
    format!("pkg_{shard:02}_{local:02}")
}

fn pkg_name(global_idx: usize) -> String {
    let shard = global_idx / PACKAGES_PER_SHARD;
    let local = global_idx % PACKAGES_PER_SHARD;
    format!("pkg-{shard:02}-{local:02}")
}

fn pkg_version(shard: usize, local: usize, edited_version: &str) -> String {
    if shard == EDITED_SHARD_IDX && local == EDITED_PKG_LOCAL_IDX {
        edited_version.to_owned()
    } else {
        format!("{}.{}.{}", 1 + (shard % 4), local / 10, local % 10)
    }
}

fn pkg_deps(global_idx: usize) -> Vec<String> {
    if global_idx < OS_CLOSURE_COUNT {
        let layer = global_idx / OS_LAYER_WIDTH;
        let slot = global_idx % OS_LAYER_WIDTH;
        if layer == 0 {
            if slot < 5 { Vec::new() } else { vec![pkg_key(slot - 5)] }
        } else {
            let direct = (layer - 1) * OS_LAYER_WIDTH + slot;
            let diamond = (layer - 1) * OS_LAYER_WIDTH + ((slot + 3) % OS_LAYER_WIDTH);
            vec![pkg_key(direct), pkg_key(diamond)]
        }
    } else {
        vec![pkg_key(global_idx - 1), pkg_key(global_idx % OS_CLOSURE_COUNT)]
    }
}

fn render_shard_nickel(shard: usize, edited_version: &str) -> String {
    let mut out = String::with_capacity(18_000);
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  shard_id = {shard},");
    let _ = writeln!(out, "  pkg_count = {PACKAGES_PER_SHARD},");
    let _ = writeln!(out, "  packages = {{");

    for local in 0..PACKAGES_PER_SHARD {
        let global = shard * PACKAGES_PER_SHARD + local;
        let key = pkg_key(global);
        let name = pkg_name(global);
        let version = pkg_version(shard, local, edited_version);
        let license = LICENSES[global % LICENSES.len()];
        let category = CATEGORIES[global % CATEGORIES.len()];
        let abi_rev = 1 + (global % 7);
        let deps = pkg_deps(global);

        let _ = write!(
            out,
            "    {key} = {{ name = \"{name}\", version = \"{version}\", license = \"{license}\", category = \"{category}\", shard = {shard}, abi_rev = {abi_rev}, deps = ["
        );
        for (idx, dep) in deps.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "\"{dep}\"");
        }
        out.push_str("] },\n");
    }

    out.push_str("  },\n}\n");
    out
}

fn render_os_closure_nickel() -> String {
    let mut root_keys = String::new();
    for slot in 0..OS_LAYER_WIDTH {
        let global = (OS_DAG_LAYERS - 1) * OS_LAYER_WIDTH + slot;
        if slot > 0 {
            root_keys.push_str(", ");
        }
        let _ = write!(root_keys, "\"{}\"", pkg_key(global));
    }

    format!(
        r#"let s0 = import "shards/shard_00.ncl" in
let s1 = import "shards/shard_01.ncl" in
let pkg_map = s0.packages & s1.packages in

let os_roots = [{root_keys}] in

let bfs_step = fun state _idx =>
  if std.array.length state.frontier == 0 then
    state
  else
    std.array.fold_left
      (fun acc key =>
        let pkg = std.record.get key pkg_map in
        std.array.fold_left
          (fun inner dep =>
            if std.record.has_field dep inner.visited then
              inner
            else
              {{
                visited = std.record.insert dep true inner.visited,
                frontier = std.array.concat inner.frontier [dep],
              }}
          )
          acc
          pkg.deps
      )
      {{ visited = state.visited, frontier = [] }}
      state.frontier
in

let initial_visited =
  std.array.fold_left (fun r k => std.record.insert k true r) {{}} os_roots
in

let final_state =
  std.array.fold_left
    bfs_step
    {{ visited = initial_visited, frontier = os_roots }}
    (std.array.generate (fun i => i) 24)
in

let closure_keys = std.record.fields final_state.visited in
let resolved_packages =
  std.array.map
    (fun k =>
      let p = std.record.get k pkg_map in
      {{
        key = k,
        name = p.name,
        version = p.version,
        license = p.license,
        category = p.category,
        shard = p.shard,
        abi_rev = p.abi_rev,
        dep_count = std.array.length p.deps,
      }}
    )
    closure_keys
in

let edited_pkg = std.record.get "{EDITED_PKG_KEY}" pkg_map in
{{
  schema = "mantle.os-closure.v1",
  profile = "onix-server-minimal-200",
  os_root_count = std.array.length os_roots,
  os_closure_count = std.array.length resolved_packages,
  frontier_remaining = std.array.length final_state.frontier,
  edited_pkg_name = edited_pkg.name,
  edited_pkg_version = edited_pkg.version,
  closure_specs = std.array.map (fun p => "%{{p.name}}@%{{p.version}}") resolved_packages,
  packages = resolved_packages,
}}
"#
    )
}

fn write_10k_catalog_fixture(root_dir: &Path, edited_version: &str) -> CatalogFixture {
    let shards_dir = root_dir.join("shards");
    fs::create_dir_all(&shards_dir).expect("create shards directory");

    let mut shard_paths = Vec::with_capacity(SHARD_COUNT);
    for shard in 0..SHARD_COUNT {
        let path = shards_dir.join(format!("shard_{shard:02}.ncl"));
        fs::write(&path, render_shard_nickel(shard, edited_version)).expect("write shard .ncl");
        shard_paths.push(path);
    }

    let os_closure_path = root_dir.join("os_closure.ncl");
    fs::write(&os_closure_path, render_os_closure_nickel()).expect("write os_closure.ncl");

    CatalogFixture {
        shard_paths,
        os_closure_path,
    }
}

fn verify_and_tally_shard(
    receipt: &VerifiedHotEvalReceipt,
    expected_shard_id: usize,
    expected_outcome: CacheOutcome,
    license_counts: &mut BTreeMap<String, usize>,
) -> usize {
    assert_eq!(receipt.schema(), HOT_EVAL_SCHEMA_V1);
    assert_eq!(receipt.outcome(), expected_outcome);
    assert_eq!(receipt.output_blake3().len(), 64);
    assert_eq!(receipt.tracked_inputs().len(), 1);

    let parsed: EvaluatedShard = serde_json::from_str(receipt.canonical_json()).expect("parse shard canonical JSON");
    assert_eq!(parsed.shard_id, expected_shard_id);
    assert_eq!(parsed.pkg_count, PACKAGES_PER_SHARD);
    assert_eq!(parsed.packages.len(), PACKAGES_PER_SHARD);

    for meta in parsed.packages.values() {
        *license_counts.entry(meta.license.clone()).or_insert(0) += 1;
    }

    parsed.packages.len()
}

fn verify_os_closure_receipt(
    receipt: &VerifiedHotEvalReceipt,
    expected_outcome: CacheOutcome,
    expected_edited_version: &str,
) -> EvaluatedOsClosure {
    assert_eq!(receipt.schema(), HOT_EVAL_SCHEMA_V1);
    assert_eq!(receipt.outcome(), expected_outcome);
    assert_eq!(receipt.output_blake3().len(), 64);
    assert_eq!(receipt.tracked_inputs().len(), 3, "os_closure.ncl must track itself + shard_00.ncl + shard_01.ncl");

    let parsed: EvaluatedOsClosure =
        serde_json::from_str(receipt.canonical_json()).expect("parse os_closure canonical JSON");
    assert_eq!(parsed.schema, "mantle.os-closure.v1");
    assert_eq!(parsed.profile, "onix-server-minimal-200");
    assert_eq!(parsed.os_root_count, OS_LAYER_WIDTH);
    assert_eq!(parsed.os_closure_count, OS_CLOSURE_COUNT);
    assert_eq!(parsed.frontier_remaining, 0);
    assert_eq!(parsed.edited_pkg_name, EDITED_PKG_NAME);
    assert_eq!(parsed.edited_pkg_version, expected_edited_version);
    assert_eq!(parsed.closure_specs.len(), OS_CLOSURE_COUNT);
    assert!(
        parsed
            .closure_specs
            .iter()
            .any(|spec| spec == &format!("{EDITED_PKG_NAME}@{expected_edited_version}")),
        "resolved OS closure must include edited package spec"
    );

    parsed
}

fn expected_license_counts() -> BTreeMap<String, usize> {
    let per_license = TOTAL_PACKAGES / LICENSES.len();
    LICENSES.iter().map(|lic| ((*lic).to_owned(), per_license)).collect()
}

fn closure_specs_blake3(specs: &[String]) -> String {
    let canonical = serde_json::to_string(specs).expect("serialize closure specs");
    blake3::hash(canonical.as_bytes()).to_hex().to_string()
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

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[test]
fn duel_18_sota_10k_catalog_and_200pkg_os_closure_hot_eval_daemon() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let fixture = write_10k_catalog_fixture(dir.path(), INITIAL_EDITED_VERSION);
    let sock = dir.path().join("duel18-10k-hot-mantled.sock");

    let daemon_cfg = HotDaemonConfig {
        max_entries: 512,
        max_cached_bytes: 128 * 1024 * 1024,
        max_request_bytes: 1024 * 1024,
        max_response_bytes: 16 * 1024 * 1024,
        io_timeout: Duration::from_secs(120),
    };

    let mut daemon = HotEvalDaemon::bind(&sock, daemon_cfg.clone()).expect("bind HotEvalDaemon");
    let sock_meta = fs::symlink_metadata(&sock).expect("stat daemon socket");
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let mut client = HotEvalClient::connect_with_config(&sock, &daemon_cfg).expect("connect HotEvalClient");

    let expected_licenses = expected_license_counts();

    // -------------------------------------------------------------------------
    // Workflow 1: Cold 10,000-package catalog (100 shards via parallel EvalBatch)
    //             + 200-package OS closure eval
    // -------------------------------------------------------------------------
    let cold_t0 = Instant::now();
    let mut cold_total_packages = 0_usize;
    let mut cold_licenses: BTreeMap<String, usize> = BTreeMap::new();
    let cold_shard_receipts = client.eval_batch(&fixture.shard_paths).expect("cold parallel shard batch eval");
    assert_eq!(cold_shard_receipts.len(), SHARD_COUNT);
    for (shard_idx, receipt) in cold_shard_receipts.iter().enumerate() {
        cold_total_packages += verify_and_tally_shard(receipt, shard_idx, CacheOutcome::Miss, &mut cold_licenses);
    }
    let cold_os_receipt = client.eval_file(&fixture.os_closure_path, None, &[]).expect("cold os_closure eval");
    let cold_os = verify_os_closure_receipt(&cold_os_receipt, CacheOutcome::Miss, INITIAL_EDITED_VERSION);
    let cold_elapsed = cold_t0.elapsed();

    assert_eq!(cold_total_packages, TOTAL_PACKAGES);
    assert_eq!(cold_licenses, expected_licenses);

    let stats_after_cold = client.stats().expect("stats after cold eval");
    assert_eq!(stats_after_cold.entries, SHARD_COUNT + 1);
    assert_eq!(stats_after_cold.nickel_evals, (SHARD_COUNT + 1) as u64);
    assert_eq!(stats_after_cold.misses, (SHARD_COUNT + 1) as u64);
    assert_eq!(stats_after_cold.hits, 0);

    let cold_closure_specs_blake3 = closure_specs_blake3(&cold_os.closure_specs);

    // -------------------------------------------------------------------------
    // Workflow 2: 1-Package Incremental Edit (edit 1 package in shard_00.ncl)
    // Invalidate ONLY shard_00.ncl -> verify 99/100 shards stay memoized (Hit)
    // and ONLY shard_00.ncl + os_closure.ncl re-evaluate (Miss).
    // -------------------------------------------------------------------------
    let edited_shard_path = &fixture.shard_paths[EDITED_SHARD_IDX];
    let updated_shard_src = fs::read_to_string(edited_shard_path).expect("read shard_00.ncl").replace(
        &format!("name = \"{EDITED_PKG_NAME}\", version = \"{INITIAL_EDITED_VERSION}\""),
        &format!("name = \"{EDITED_PKG_NAME}\", version = \"{UPDATED_EDITED_VERSION}\""),
    );
    assert!(
        updated_shard_src.contains(&format!("name = \"{EDITED_PKG_NAME}\", version = \"{UPDATED_EDITED_VERSION}\"")),
        "1-package edit must update target package version"
    );
    fs::write(edited_shard_path, updated_shard_src).expect("write edited shard_00.ncl");

    let inc_t0 = Instant::now();
    let evicted_entries = client.invalidate_path(edited_shard_path).expect("invalidate edited shard");
    assert_eq!(evicted_entries, 2, "editing shard_00.ncl must evict ONLY shard_00.ncl and os_closure.ncl");

    let inc_os_receipt = client.eval_file(&fixture.os_closure_path, None, &[]).expect("incremental os_closure eval");
    let inc_elapsed = inc_t0.elapsed();
    let inc_os = verify_os_closure_receipt(&inc_os_receipt, CacheOutcome::Miss, UPDATED_EDITED_VERSION);

    // Verify full 100-shard catalog state after the edit: 99/100 shards remain memoized (Hit,
    // 0 Nickel evals) and ONLY the edited shard_00.ncl re-evaluates (Miss).
    let mut inc_total_packages = 0_usize;
    let mut inc_licenses: BTreeMap<String, usize> = BTreeMap::new();
    let mut memoized_shard_hits = 0_usize;
    let mut reevaluated_shard_misses = 0_usize;
    for (shard_idx, shard_path) in fixture.shard_paths.iter().enumerate() {
        let expected_outcome = if shard_idx == EDITED_SHARD_IDX {
            CacheOutcome::Miss
        } else {
            CacheOutcome::Hit
        };
        let receipt = client.eval_file(shard_path, None, &[]).expect("incremental shard eval");
        inc_total_packages += verify_and_tally_shard(&receipt, shard_idx, expected_outcome, &mut inc_licenses);
        match receipt.outcome() {
            CacheOutcome::Hit => memoized_shard_hits += 1,
            CacheOutcome::Miss => reevaluated_shard_misses += 1,
        }
    }
    let inc_full_catalog_elapsed = inc_t0.elapsed();

    assert_eq!(inc_total_packages, TOTAL_PACKAGES);
    assert_eq!(inc_licenses, expected_licenses);
    assert_eq!(memoized_shard_hits, SHARD_COUNT - 1);
    assert_eq!(reevaluated_shard_misses, 1);
    assert_ne!(
        inc_os_receipt.output_blake3(),
        cold_os_receipt.output_blake3(),
        "os_closure output digest must reflect the 1-package edit"
    );
    assert_ne!(
        inc_os_receipt.key().input_closure_blake3,
        cold_os_receipt.key().input_closure_blake3,
        "os_closure input closure digest must change after shard edit"
    );

    let post_edit_closure_specs_blake3 = closure_specs_blake3(&inc_os.closure_specs);
    assert_ne!(post_edit_closure_specs_blake3, cold_closure_specs_blake3);

    let stats_after_inc = client.stats().expect("stats after incremental edit");
    assert_eq!(stats_after_inc.entries, SHARD_COUNT + 1);
    assert_eq!(
        stats_after_inc.nickel_evals,
        stats_after_cold.nickel_evals + 2,
        "incremental 1-package edit must trigger ONLY 2 Nickel evals (1 edited shard + os_closure)"
    );
    assert_eq!(stats_after_inc.hits, (SHARD_COUNT - 1) as u64);

    // -------------------------------------------------------------------------
    // Workflow 3: Warm Repeated OS Closure Query across 50 AF_UNIX requests
    // -------------------------------------------------------------------------
    let mut warm_samples_us = Vec::with_capacity(WARM_ITERATIONS);
    for _ in 0..WARM_ITERATIONS {
        let t0 = Instant::now();
        let warm_receipt = client.eval_file(&fixture.os_closure_path, None, &[]).expect("warm os_closure eval");
        let elapsed_us = (t0.elapsed().as_nanos() as f64) / 1_000.0;

        let _ = verify_os_closure_receipt(&warm_receipt, CacheOutcome::Hit, UPDATED_EDITED_VERSION);
        assert_eq!(warm_receipt.key(), inc_os_receipt.key());
        assert_eq!(warm_receipt.output_blake3(), inc_os_receipt.output_blake3());
        assert_eq!(warm_receipt.canonical_json(), inc_os_receipt.canonical_json());

        warm_samples_us.push(elapsed_us);
    }

    warm_samples_us.sort_by(|a, b| a.total_cmp(b));

    let stats_final = client.stats().expect("final daemon stats");
    assert_eq!(
        stats_final.nickel_evals, stats_after_inc.nickel_evals,
        "50 warm OS closure queries must trigger 0 Nickel evaluations"
    );
    assert_eq!(stats_final.hits, stats_after_inc.hits + (WARM_ITERATIONS as u64));

    let cold_ms = (cold_elapsed.as_nanos() as f64) / 1_000_000.0;
    let incremental_1pkg_ms = (inc_elapsed.as_nanos() as f64) / 1_000_000.0;
    let incremental_full_100shard_verify_ms = (inc_full_catalog_elapsed.as_nanos() as f64) / 1_000_000.0;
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

    let speedup_cold_vs_inc = cold_ms / incremental_1pkg_ms.max(0.001);
    let speedup_cold_vs_warm_p50 = cold_ms / warm_p50_ms.max(0.0001);

    let report = serde_json::json!({
        "schema": HOT_EVAL_SCHEMA_V1,
        "shard_count": SHARD_COUNT,
        "packages_per_shard": PACKAGES_PER_SHARD,
        "total_packages": TOTAL_PACKAGES,
        "os_closure_count": OS_CLOSURE_COUNT,
        "os_dag_layers": OS_DAG_LAYERS,
        "edited_pkg_name": EDITED_PKG_NAME,
        "initial_edited_version": INITIAL_EDITED_VERSION,
        "updated_edited_version": UPDATED_EDITED_VERSION,
        "cold_ms": round3(cold_ms),
        "incremental_1pkg_ms": round3(incremental_1pkg_ms),
        "incremental_full_100shard_verify_ms": round3(incremental_full_100shard_verify_ms),
        "incremental_evicted_entries": evicted_entries,
        "incremental_memoized_shards": memoized_shard_hits,
        "incremental_reevaluated_shards": reevaluated_shard_misses,
        "incremental_nickel_evals": stats_after_inc.nickel_evals - stats_after_cold.nickel_evals,
        "warm_iterations": WARM_ITERATIONS,
        "warm_verified_receipts": WARM_ITERATIONS,
        "warm_min_us": round3(warm_min_us),
        "warm_p50_us": round3(warm_p50_us),
        "warm_p95_us": round3(warm_p95_us),
        "warm_p99_us": round3(warm_p99_us),
        "warm_max_us": round3(warm_max_us),
        "warm_mean_us": round3(warm_mean_us),
        "warm_p50_ms": round4(warm_p50_ms),
        "warm_p95_ms": round4(warm_p95_ms),
        "warm_p99_ms": round4(warm_p99_ms),
        "warm_mean_ms": round4(warm_mean_ms),
        "speedup_cold_vs_incremental_1pkg": (speedup_cold_vs_inc * 10.0).round() / 10.0,
        "speedup_cold_vs_warm_p50": (speedup_cold_vs_warm_p50 * 10.0).round() / 10.0,
        "total_nickel_evals": stats_final.nickel_evals,
        "total_cache_hits": stats_final.hits,
        "total_cache_misses": stats_final.misses,
        "license_counts": expected_licenses,
        "cold_os_closure_output_blake3": cold_os_receipt.output_blake3(),
        "post_edit_os_closure_output_blake3": inc_os_receipt.output_blake3(),
        "cold_closure_specs_blake3": cold_closure_specs_blake3,
        "post_edit_closure_specs_blake3": post_edit_closure_specs_blake3,
        "post_edit_closure_specs": inc_os.closure_specs,
    });

    println!("DUEL_18_JSON: {}", serde_json::to_string(&report).expect("serialize DUEL_18_JSON report"));

    client.shutdown().expect("shutdown client");
    daemon.shutdown().expect("shutdown daemon");
    assert!(!sock.exists(), "socket must be unlinked after clean daemon shutdown");

    assert!(
        warm_p50_ms < 5.0,
        "expected warm L2 HotEvalDaemon 1-RTT AF_UNIX OS closure p50 < 5.0 ms, observed {warm_p50_ms:.4} ms"
    );
    assert!(
        speedup_cold_vs_inc >= 2.0,
        "expected 1-package incremental edit speedup >= 2x vs parallel cold 10k catalog eval, observed {speedup_cold_vs_inc:.1}x (cold={cold_ms:.3} ms, inc={incremental_1pkg_ms:.3} ms)"
    );
}

#[test]
fn duel_18_unrelated_shard_edit_keeps_os_closure_hot_with_zero_nickel_evals() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let fixture = write_10k_catalog_fixture(dir.path(), INITIAL_EDITED_VERSION);
    let sock = dir.path().join("duel18-isolation.sock");

    let daemon_cfg = HotDaemonConfig {
        max_entries: 512,
        max_cached_bytes: 128 * 1024 * 1024,
        max_request_bytes: 1024 * 1024,
        max_response_bytes: 16 * 1024 * 1024,
        io_timeout: Duration::from_secs(120),
    };

    let mut daemon = HotEvalDaemon::bind(&sock, daemon_cfg.clone()).expect("bind HotEvalDaemon");
    let mut client = HotEvalClient::connect_with_config(&sock, &daemon_cfg).expect("connect HotEvalClient");

    let unrelated_shard_idx = SHARD_COUNT - 1;
    let unrelated_shard_path = &fixture.shard_paths[unrelated_shard_idx];

    let cold_os = client.eval_file(&fixture.os_closure_path, None, &[]).expect("cold os_closure eval");
    let _ = verify_os_closure_receipt(&cold_os, CacheOutcome::Miss, INITIAL_EDITED_VERSION);

    let cold_unrelated = client.eval_file(unrelated_shard_path, None, &[]).expect("cold shard_99 eval");
    assert_eq!(cold_unrelated.outcome(), CacheOutcome::Miss);

    // Edit 1 package inside shard_99.ncl (outside the 200-package OS closure).
    let updated_unrelated = fs::read_to_string(unrelated_shard_path)
        .expect("read shard_99.ncl")
        .replace("name = \"pkg-99-42\", version = \"4.4.2\"", "name = \"pkg-99-42\", version = \"4.4.3\"");
    assert!(updated_unrelated.contains("name = \"pkg-99-42\", version = \"4.4.3\""));
    fs::write(unrelated_shard_path, updated_unrelated).expect("write shard_99.ncl");

    // Invalidate ONLY shard_99.ncl -> must evict ONLY 1 entry, NOT os_closure.ncl!
    let evicted = client.invalidate_path(unrelated_shard_path).expect("invalidate shard_99");
    assert_eq!(evicted, 1);

    let stats_before_os_hit = client.stats().expect("stats before os_closure hit");
    let hot_os = client
        .eval_file(&fixture.os_closure_path, None, &[])
        .expect("hot os_closure eval after unrelated shard edit");
    let _ = verify_os_closure_receipt(&hot_os, CacheOutcome::Hit, INITIAL_EDITED_VERSION);
    assert_eq!(hot_os.output_blake3(), cold_os.output_blake3());

    let stats_after_os_hit = client.stats().expect("stats after os_closure hit");
    assert_eq!(
        stats_after_os_hit.nickel_evals, stats_before_os_hit.nickel_evals,
        "unrelated shard edit must cause 0 Nickel evals for os_closure.ncl"
    );
    assert_eq!(stats_after_os_hit.hits, stats_before_os_hit.hits + 1);

    // Re-evaluating shard_99 picks up the edited package cleanly.
    let updated_unrelated_receipt = client.eval_file(unrelated_shard_path, None, &[]).expect("re-eval shard_99");
    assert_eq!(updated_unrelated_receipt.outcome(), CacheOutcome::Miss);
    assert_ne!(updated_unrelated_receipt.output_blake3(), cold_unrelated.output_blake3());
    assert!(updated_unrelated_receipt.canonical_json().contains("4.4.3"));

    client.shutdown().expect("shutdown client");
    daemon.shutdown().expect("shutdown daemon");
}
