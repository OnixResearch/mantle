#!/usr/bin/env nu
# Mantle v3 Rigorous Benchmark Suite Orchestrator
# Uses pure-Rust `mantle-bench` (libc::wait4 + Instant::now) for interleaved A/B/C trials
# capturing wall p50/p95/p99, 95% CI, Peak RSS (MiB), User+Sys CPU (ms), and page faults.

const NIX = "/run/current-system/sw/bin/nix"
const NIX_STORE = "/run/current-system/sw/bin/nix-store"
const NIX_LOCATE = "/etc/profiles/per-user/brittonr/bin/nix-locate"
const NIX_EVAL_JOBS = "/nix/store/sridvbqmfgyh1f2gk3pwf9n4zs98bqjw-nix-eval-jobs-2.35.4/bin/nix-eval-jobs"
const NINJA = "/nix/store/4nsdla28c4177ssp0hlyv5l2yzj8wcba-ninja-1.13.2/bin/ninja"
const CP_BIN = "/run/current-system/sw/bin/cp"
const FULL_NIX_INDEX_FILE = "/nix/store/6vf2pd8kkpap3434h1752dcbmp6bxbsr-index-x86_64-linux"
const NIXPKGS_SRC = "/nix/store/22wgynxys0wkin1s3g38y9fghidikm0w-source"
const HM_SRC = "/nix/store/8sp96qrpjlzhmfvhr94z8k0yq03mszk8-source"
const HW_SRC = "/nix/store/q2650pwcvr0jbbj1a80nrswcis4jk995-source"
const NIXD_SRC = "/nix/store/li5kv71ypmcsxy39byyrkajhpn1zn5yf-source"
const DISKO_SRC = "/nix/store/m16fx76vqa3v1s240n1ir6inila7c6dr-source"
const PY3_STORE = "/nix/store/0r6k8xa2kgqyp3r4v2w7yrb80ma2iawm-python3-3.13.12"
const GLIBC_STORE = "/nix/store/fjkx1l5cnskzrqacf08z7i8z17256w0j-glibc-2.42-61"
const GCC_STORE = "/nix/store/0bchm5z0mbr7agdjg40yj778marg93rw-gcc-15.3.0"
const BIG_DRV = "/nix/store/msm5c5vhqrklci2ycim6sv5fr5kvic2j-options.json.drv"
const BENCH_ROOT = "/tmp/mantle-bench-v3"

def main [
    mantle_bin: string
    mantle_fast_bin: string
    mantle_bench_bin: string
    out_json: string
    --check-baseline: string = ""
    --max-regression-pct: float = 15.0
] {
    let out_json_abs = ($out_json | path expand)
    let check_baseline_abs = if ($check_baseline | is-empty) { "" } else { ($check_baseline | path expand) }
    cd /tmp
    rm -rf $BENCH_ROOT
    mkdir ($BENCH_ROOT | path join "nix-index-db")
    mkdir ($BENCH_ROOT | path join "community-devshell" ".mantle" "devshell-lock")
    mkdir ($BENCH_ROOT | path join "pe-crate" "src")
    mkdir ($BENCH_ROOT | path join "pe-crate" "cas")
    mkdir ($BENCH_ROOT | path join "pe-crate" "out-cap")
    mkdir ($BENCH_ROOT | path join "pe-crate" "out-rep")
    mkdir ($BENCH_ROOT | path join "iroh-mesh")

    let idx_dir = ($BENCH_ROOT | path join "nix-index-db")
    ^ln -sfn $FULL_NIX_INDEX_FILE ($idx_dir | path join "files")

    # 1. Multi-input nix-community DevShell fixture
    print "Preparing multi-input nix-community DevShell fixture..."
    let dev_dir = ($BENCH_ROOT | path join "community-devshell")
    let flake_nix = $"{\n  inputs = {\n    nixpkgs.url = \"path:($NIXPKGS_SRC)\";\n    home-manager = { url = \"path:($HM_SRC)\"; inputs.nixpkgs.follows = \"nixpkgs\"; };\n    disko = { url = \"path:($DISKO_SRC)\"; inputs.nixpkgs.follows = \"nixpkgs\"; };\n  };\n  outputs = { self, nixpkgs, home-manager, disko }: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {\n    devShells.x86_64-linux.default = pkgs.mkShell {\n      packages = [ pkgs.jq pkgs.ripgrep pkgs.fd ];\n      COMMUNITY_BENCH_MARKER = \"mantle-v3-ok\";\n    };\n  };\n}\n"
    $flake_nix | save -f ($dev_dir | path join "flake.nix")
    cd $dev_dir
    ^git init -q
    ^git add -f flake.nix
    ^$NIX flake lock --offline $dev_dir | ignore
    ^git add -f flake.lock
    let dev_env_json = ($dev_dir | path join "dev-env.json")
    ^$NIX print-dev-env --json --offline $dev_dir | save -f $dev_env_json
    let lock_dir = ($dev_dir | path join ".mantle" "devshell-lock")
    ^$mantle_bin shell --from-nix-dev-env $dev_env_json --write-flake-lock $lock_dir --print-env sh | ignore
    let lock_file = ($lock_dir | path join "default.json")
    # Prime direnv cache once
    ^$mantle_bin direnv export --format bash --from-flake-lock $lock_file | ignore
    cd /tmp

    # 2. 10x cc -O2 build.rs partial-evaluation fixture
    print "Preparing 10x cc -O2 build.rs partial-evaluation fixture..."
    let pe_dir = ($BENCH_ROOT | path join "pe-crate")
    "[package]\nname = \"pebench\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($pe_dir | path join "Cargo.toml")
    let gcc_bin = (^which gcc | str trim)
    let gcc_dir = ($gcc_bin | path dirname)
    let bench_path = $"($gcc_dir):($env.PATH | str join ':')"
    for u in 0..<10 {
        $"#include <stdint.h>\nuint64_t pe_unit_($u)\(uint64_t x) { uint64_t a = x ^ ($u + 1)ULL; for \(int i = 0; i < 64; i++) a = \(a * 6364136223846793005ULL) + ($u + 17)ULL; return a; }\n" | save -f ($pe_dir | path join "src" $"unit_($u).c")
    }
    let build_rs = '
use std::env;
use std::path::PathBuf;
use std::process::Command;
fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let mut objs = Vec::new();
    for u in 0..10 {
        let src = format!("src/unit_{u}.c");
        let obj = out.join(format!("unit_{u}.o"));
        let st = Command::new("gcc").args(["-O2", "-c", &src, "-o"]).arg(&obj).status().expect("gcc");
        assert!(st.success());
        objs.push(obj);
    }
    let archive = out.join("libpebench.a");
    let st = Command::new("ar").arg("crs").arg(&archive).args(&objs).status().expect("ar");
    assert!(st.success());
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=pebench");
}
'
    $build_rs | save -f ($pe_dir | path join "build.rs")
    ^rustc -O ($pe_dir | path join "build.rs") -o ($pe_dir | path join "build-script-main")
    with-env { PATH: $bench_path } {
        ^$mantle_bin rust-cache build-script-pe capture --build-script-bin ($pe_dir | path join "build-script-main") --manifest-dir $pe_dir --out-dir ($pe_dir | path join "out-cap") --cas-dir ($pe_dir | path join "cas") --entry-out ($pe_dir | path join "entry.json") --crate-name pebench --crate-version 0.1.0 | ignore
    }

    # 3. Push live Ed25519-pinned Iroh QUIC blob to fleet peer
    print "Pushing live Iroh QUIC test blob to LAN peer..."
    let payload = (0..<128 | each {|i| $"line-($i)-mantle-v3-iroh-quic-benchmark-0123456789abcdef\n"} | str join)
    let mesh_payload = ($BENCH_ROOT | path join "iroh-mesh" "blob.bin")
    $payload | save -f $mesh_payload
    let push_json = (^$mantle_bin rust-cache cas-push --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --file $mesh_payload | from json)
    let fetched_cold = ($BENCH_ROOT | path join "iroh-mesh" "fetched-cold.bin")
    let fetched_daemon = ($BENCH_ROOT | path join "iroh-mesh" "fetched-daemon.bin")

    # 4. Pre-build .midx binary index once so both cold CLI and daemon use the warm .midx
    print "Priming zero-copy .midx binary index..."
    ^$mantle_bin nix-index locate rg | ignore

    # 5. Start persistent `mantle fast-daemon` (+ loopback Nix substituter) via Nushell job
    let fast_sock = ($BENCH_ROOT | path join "mantle-fast.sock")
    let sub_port = 18499
    print $"Starting mantle fast-daemon on ($fast_sock) + loopback substituter :($sub_port)..."
    let daemon_job = (job spawn { ^$mantle_bin fast-daemon --socket $fast_sock --substituter-port $sub_port --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop e>| ignore })
    for _ in 0..<60 {
        if ($fast_sock | path exists) { break }
        sleep 50ms
    }
    if not ($fast_sock | path exists) {
        try { job kill $daemon_job }
        error make { msg: "mantle fast-daemon socket failed to appear" }
    }

    let daemon_env = { MANTLE_FAST_SOCKET: $fast_sock, MANTLE_BIN: $mantle_bin }

    # 6. Output equivalence verification before timing
    print "Verifying output parity across Nix, Mantle cold CLI, and Mantle fast-daemon..."
    let h_nix = (^$NIX hash path $HM_SRC | str trim)
    let h_cold = (^$mantle_bin compat nix hash path $HM_SRC | str trim)
    let h_fast = (with-env $daemon_env { ^$mantle_fast_bin compat nix hash path $HM_SRC | str trim })
    if $h_nix != $h_cold or $h_nix != $h_fast {
        try { job kill $daemon_job }
        error make { msg: $"home-manager NAR parity mismatch: nix=($h_nix) cold=($h_cold) fast=($h_fast)" }
    }
    let drv_fast = (with-env $daemon_env { ^$mantle_fast_bin compat nix derivation show $BIG_DRV | from json })
    if not ($BIG_DRV in ($drv_fast | columns)) {
        try { job kill $daemon_job }
        error make { msg: "streaming derivation show JSON missing key" }
    }
    # Verify warm daemon Iroh QUIC fetch payload
    with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cas-fetch --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --object $push_json.object --out $fetched_daemon | ignore
    }
    if (open --raw $fetched_daemon) != $payload {
        try { job kill $daemon_job }
        error make { msg: "daemon Iroh QUIC cas-fetch payload mismatch" }
    }

    # 6b. Prepare & verify B21 (real Nix-eval cache), B22 (cache.nixos.org -> Aspen pull-through),
    #     and B23 (zero-manual-lock cold-flake direnv auto-locking).
    let eval_target = $"path:($NIXPKGS_SRC)#legacyPackages.x86_64-linux.ripgrep.meta.description"
    let eval_nix = (^$NIX eval --no-eval-cache --json $eval_target | str trim)
    let eval_cold = (^$mantle_bin compat nix eval --json $eval_target | str trim)
    let eval_fast = (with-env $daemon_env { ^$mantle_fast_bin compat nix eval --json $eval_target | str trim })
    if $eval_nix != $eval_cold or $eval_nix != $eval_fast {
        try { job kill $daemon_job }
        error make { msg: $"B21 Nix eval parity mismatch: nix=($eval_nix) cold=($eval_cold) fast=($eval_fast)" }
    }

    let pt_hash = "08kxrd768k24nbwb23i4yw56ir5hl6j4"
    let pt_cold = ($BENCH_ROOT | path join "pt-cold.nar")
    let pt_daemon = ($BENCH_ROOT | path join "pt-daemon.nar")
    # First pull-through fetches signed narinfo + zstd NAR from cache.nixos.org and publishes to Aspen LAN peer
    let pt_seed = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cas-pull-through --store-hash $pt_hash --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --skip-local-store --out $pt_daemon | from json
    })
    let pt_hit = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cas-pull-through --store-hash $pt_hash --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --skip-local-store --out $pt_daemon | from json
    })
    if $pt_hit.tier != "aspen-lan-quic" {
        try { job kill $daemon_job }
        error make { msg: $"B22 pull-through expected aspen-lan-quic hit on 2nd call, got ($pt_hit.tier)" }
    }

    let cold_flake_dir = ($BENCH_ROOT | path join "cold-flake-autolock")
    mkdir $cold_flake_dir
    let cold_flake_nix = $"{\n  inputs.nixpkgs.url = \"path:($NIXPKGS_SRC)\";\n  outputs = { self, nixpkgs }: {\n    devShells.x86_64-linux.default = let pkgs = import nixpkgs { system = \"x86_64-linux\"; }; in pkgs.mkShell {\n      packages = [ pkgs.hello ];\n      MANTLE_B23_COLD_AUTOLOCK = \"verified-1\";\n    };\n  };\n}\n"
    $cold_flake_nix | save -f ($cold_flake_dir | path join "flake.nix")
    # Zero manual `mantle devshell lock` step — first `direnv export` must auto-lock cleanly!
    let autolock_env_cold = (do { cd $cold_flake_dir; ^$mantle_bin direnv export --format sh })
    if not (($cold_flake_dir | path join ".mantle/devshell-lock/default.json") | path exists) {
        try { job kill $daemon_job }
        error make { msg: "B23 cold-flake auto-lock did not create .mantle/devshell-lock/default.json" }
    }
    if not (($cold_flake_dir | path join ".mantle/devshell-lock/default.fp.json") | path exists) {
        try { job kill $daemon_job }
        error make { msg: "B23 cold-flake auto-lock did not create .mantle/devshell-lock/default.fp.json" }
    }
    if not ($autolock_env_cold | str contains "MANTLE_B23_COLD_AUTOLOCK") {
        try { job kill $daemon_job }
        error make { msg: "B23 cold-flake auto-lock output missing MANTLE_B23_COLD_AUTOLOCK" }
    }
    let autolock_env_fast = (with-env $daemon_env { cd $cold_flake_dir; ^$mantle_fast_bin direnv export --format sh })
    if $autolock_env_cold != $autolock_env_fast {
        try { job kill $daemon_job }
        error make { msg: "B23 cold-flake autolock direnv parity mismatch" }
    }

    # Verify loopback Nix binary-cache substituter backed by pooled Aspen QUIC
    let curl_bin = (which curl | get 0.path)
    let sub_info = (^$curl_bin -fsS $"http://127.0.0.1:($sub_port)/nix-cache-info")
    if not ($sub_info | str contains "StoreDir: /nix/store") {
        try { job kill $daemon_job }
        error make { msg: "loopback Nix substituter /nix-cache-info mismatch" }
    }
    let sub_narinfo = (^$curl_bin -fsS $"http://127.0.0.1:($sub_port)/($pt_hash).narinfo")
    if not ($sub_narinfo | str contains "NarHash: sha256:") {
        try { job kill $daemon_job }
        error make { msg: "loopback Nix substituter narinfo mismatch" }
    }

    # 6c. Prepare & verify B24 (zero-spawn pipelined batch RPC: 50 queries on ONE socket)
    let batch_file = ($BENCH_ROOT | path join "batch50.txt")
    mut batch_lines = []
    for _ in 0..<25 {
        $batch_lines = ($batch_lines | append "nix-index locate rg")
        $batch_lines = ($batch_lines | append $"compat nix hash path ($HM_SRC)")
    }
    ($batch_lines | str join "\n") + "\n" | save -f $batch_file
    let batch_out = (with-env $daemon_env { ^$mantle_fast_bin --batch-file $batch_file })
    if not ($batch_out | str contains "ripgrep") {
        try { job kill $daemon_job }
        error make { msg: "B24 batch-file RPC output missing ripgrep" }
    }

    # 6d. Prepare & verify B25 (pooled-QUIC fleet RUSTC_WRAPPER on Cargo-style --crate-type rlib -C opt-level=3)
    let rustc_bin = (which rustc | get 0.path)
    let rustc_dir = ($BENCH_ROOT | path join "rustc-wrap-bench")
    mkdir $rustc_dir
    let rustc_src = ($rustc_dir | path join "fleet_lib.rs")
    let lib_code = "use std::collections::{BTreeMap, HashMap};\npub fn hash_mix(mut x: u64) -> u64 { x ^= x >> 30; x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9); x ^= x >> 27; x = x.wrapping_mul(0x94d0_49bb_1331_11eb); x ^ (x >> 31) }\npub fn build_index<T: Ord + Clone>(items: &[(String, T)]) -> BTreeMap<String, Vec<T>> { let mut out: BTreeMap<String, Vec<T>> = BTreeMap::new(); for (k, v) in items { out.entry(k.clone()).or_default().push(v.clone()); } for vals in out.values_mut() { vals.sort(); vals.dedup(); } out }\npub fn fold_table(keys: &[String]) -> HashMap<String, u64> { let mut m = HashMap::with_capacity(keys.len()); for (idx, k) in keys.iter().enumerate() { let mut acc = hash_mix(idx as u64); for b in k.bytes() { acc = hash_mix(acc ^ u64::from(b)); } *m.entry(k.clone()).or_insert(0) ^= acc; } m }\npub fn eval_poly(xs: &[f64], coeffs: &[f64]) -> Vec<f64> { xs.iter().map(|&x| coeffs.iter().rev().fold(0.0, |acc, &c| acc * x + c)).collect() }\npub fn parse_kv_lines(input: &str) -> BTreeMap<String, String> { let mut out = BTreeMap::new(); for line in input.lines() { if let Some((k, v)) = line.split_once('=') { out.insert(k.trim().to_string(), v.trim().to_string()); } } out }\npub fn merge_sorted(a: &[u32], b: &[u32]) -> Vec<u32> { let (mut i, mut j) = (0, 0); let mut out = Vec::with_capacity(a.len() + b.len()); while i < a.len() && j < b.len() { if a[i] <= b[j] { out.push(a[i]); i += 1; } else { out.push(b[j]); j += 1; } } out.extend_from_slice(&a[i..]); out.extend_from_slice(&b[j..]); out }\n"
    $lib_code | save -f $rustc_src
    let rustc_out_base = ($rustc_dir | path join "libfleet_base.rlib")
    let rustc_out_cold = ($rustc_dir | path join "libfleet_cold.rlib")
    let rustc_out_daemon = ($rustc_dir | path join "libfleet_daemon.rlib")
    # Seed Aspen LAN QUIC fleet rustc cache with one rlib compilation, then verify rlib hydrate parity
    with-env $daemon_env {
        ^$mantle_fast_bin rust-cache rustc-wrap --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --skip-local-cache -- $rustc_bin --edition=2024 --crate-name fleet_lib --crate-type rlib -C opt-level=3 $rustc_src -o $rustc_out_daemon
    }
    if not ($rustc_out_daemon | path exists) or ((ls $rustc_out_daemon | get 0.size) < 1024B) {
        try { job kill $daemon_job }
        error make { msg: "B25 rustc-wrap rlib artifact missing or empty" }
    }

    # 6e. Prepare & verify Build-System Arena fixtures (B26-B31) using pure-Rust helpers (zero Python/POSIX)
    print "Preparing Build-System Arena fixtures (B26-B31)..."
    let cargo_bin = (which cargo | get 0.path)
    let arena_dir = ($BENCH_ROOT | path join "arena")
    mkdir $arena_dir

    let fixture_gen_rs = '
use std::fs;
use std::path::Path;

fn write_file(p: &Path, data: &[u8]) {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(p, data).expect("write");
}

fn gen_diamond_workspace(root: &Path, extra_mods: usize, heavy_downstream: bool) {
    let mut members = vec!["leaf".to_string()];
    for i in 0..10 {
        members.push(format!("mid_{i}"));
    }
    members.push("top".to_string());
    let members_toml: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
    write_file(
        &root.join("Cargo.toml"),
        format!("[workspace]\nresolver = \"2\"\nmembers = [{}]\n", members_toml.join(", ")).as_bytes(),
    );

    // leaf crate
    write_file(
        &root.join("leaf/Cargo.toml"),
        b"[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    let mut leaf_mods = String::new();
    let mut leaf_calls = String::from("0u64");
    for m in 1..=extra_mods {
        leaf_mods.push_str(&format!("pub mod m{m:02};\n"));
        leaf_calls = format!("({leaf_calls}).wrapping_add(m{m:02}::step(x))");
        write_file(
            &root.join(format!("leaf/src/m{m:02}.rs")),
            format!("pub fn step(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({}) }}\n", m * 131 + 7, m * 17 + 3).as_bytes(),
        );
    }
    let leaf_lib = format!(
        "{leaf_mods}\nfn private_kernel(x: u64) -> u64 {{\n    let mut a = x.wrapping_add(1000);\n    a ^= a >> 30;\n    a = a.wrapping_mul(0xbf58_476d_1ce4_e5b9);\n    a ^ 1000\n}}\n\npub fn leaf_compute(x: u64) -> u64 {{\n    private_kernel(x).wrapping_add({leaf_calls})\n}}\n"
    );
    write_file(&root.join("leaf/src/lib.rs"), leaf_lib.as_bytes());

    let heavy_block = |tag: usize| -> String {
        if !heavy_downstream {
            return String::new();
        }
        format!(
            "use std::collections::{{BTreeMap, HashMap}};\n\
             pub fn build_map_{tag}(items: &[(String, u64)]) -> BTreeMap<String, Vec<u64>> {{\n\
                 let mut out: BTreeMap<String, Vec<u64>> = BTreeMap::new();\n\
                 for (k, v) in items {{ out.entry(k.clone()).or_default().push(leaf::leaf_compute(*v)); }}\n\
                 for vals in out.values_mut() {{ vals.sort_unstable(); vals.dedup(); }}\n\
                 out\n\
             }}\n\
             pub fn fold_keys_{tag}(keys: &[String]) -> HashMap<String, u64> {{\n\
                 let mut m = HashMap::with_capacity(keys.len());\n\
                 for (idx, k) in keys.iter().enumerate() {{\n\
                     let mut acc = leaf::leaf_compute(idx as u64 ^ {tag});\n\
                     for b in k.bytes() {{ acc = leaf::leaf_compute(acc ^ u64::from(b)); }}\n\
                     *m.entry(k.clone()).or_insert(0) ^= acc;\n\
                 }}\n\
                 m\n\
             }}\n\
             pub fn eval_poly_{tag}(xs: &[f64], coeffs: &[f64]) -> Vec<f64> {{\n\
                 xs.iter().map(|&x| coeffs.iter().rev().fold(0.0, |acc, &c| acc * x + c)).collect()\n\
             }}\n"
        )
    };

    // mid_0 .. mid_9
    for i in 0..10 {
        let name = format!("mid_{i}");
        write_file(
            &root.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nleaf = {{ path = \"../leaf\" }}\n").as_bytes(),
        );
        let mut mods = String::new();
        let mut calls = format!("leaf::leaf_compute(x.wrapping_add({i}))");
        for m in 1..=extra_mods {
            mods.push_str(&format!("pub mod m{m:02};\n"));
            calls = format!("({calls}).wrapping_add(m{m:02}::step(x))");
            write_file(
                &root.join(format!("{name}/src/m{m:02}.rs")),
                format!("pub fn step(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({}) }}\n", (i + 1) * 97 + m, m + i).as_bytes(),
            );
        }
        let body = format!("{mods}{}\npub fn mid_compute(x: u64) -> u64 {{ {calls} }}\n", heavy_block(i));
        write_file(&root.join(format!("{name}/src/lib.rs")), body.as_bytes());
    }

    // top crate depending on leaf + mid_0..mid_9
    let mut top_deps = String::from("leaf = { path = \"../leaf\" }\n");
    let mut top_sum = String::from("leaf::leaf_compute(x)");
    for i in 0..10 {
        top_deps.push_str(&format!("mid_{i} = {{ path = \"../mid_{i}\" }}\n"));
        top_sum = format!("({top_sum}).wrapping_add(mid_{i}::mid_compute(x))");
    }
    write_file(
        &root.join("top/Cargo.toml"),
        format!("[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{top_deps}").as_bytes(),
    );
    let mut top_mods = String::new();
    for m in 1..=extra_mods {
        top_mods.push_str(&format!("pub mod m{m:02};\n"));
        top_sum = format!("({top_sum}).wrapping_add(m{m:02}::step(x))");
        write_file(
            &root.join(format!("top/src/m{m:02}.rs")),
            format!("pub fn step(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({}) }}\n", 211 + m, m * 5).as_bytes(),
        );
    }
    let top_body = format!("{top_mods}{}\npub fn top_compute(x: u64) -> u64 {{ {top_sum} }}\n", heavy_block(99));
    write_file(&root.join("top/src/lib.rs"), top_body.as_bytes());
}

fn gen_ninja_500(root: &Path) {
    fs::create_dir_all(root).expect("mkdir ninja");
    let mut ninja = String::from("rule cp_file\n  command = /run/current-system/sw/bin/cp $in $out\n\n");
    for i in 0..500 {
        let inp = format!("in_{i:03}.txt");
        let out = format!("out_{i:03}.txt");
        write_file(&root.join(&inp), format!("ninja-bench-target-{i:03}-payload-0123456789\n").as_bytes());
        ninja.push_str(&format!("build {out}: cp_file {inp}\n"));
    }
    write_file(&root.join("build.ninja"), ninja.as_bytes());
}

fn gen_sandbox_2000(root: &Path) {
    let mut chunk = vec![0u8; 4096];
    for (i, b) in chunk.iter_mut().enumerate() {
        *b = ((i * 31 + 17) & 0xff) as u8;
    }
    for d in 0..20 {
        let dir = root.join(format!("pkg_{d:02}"));
        fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..100 {
            chunk[0] = d as u8;
            chunk[1] = f as u8;
            fs::write(dir.join(format!("file_{f:03}.bin")), &chunk).expect("write");
        }
    }
}

fn gen_cdc_4mb(root: &Path) {
    fs::create_dir_all(root).expect("mkdir cdc");
    let total = 4 * 1024 * 1024;
    let mut data = vec![0u8; total];
    let mut state: u64 = 0x1234_5678_9abc_def0;
    for chunk in data.chunks_exact_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes());
    }
    write_file(&root.join("v1.bin"), &data);
    // Modify final 1% (40 KiB) for v2.bin
    let tail_start = total - 40_960;
    let mut s2: u64 = 0xfeed_face_cafe_beef;
    for chunk in data[tail_start..].chunks_exact_mut(8) {
        s2 = s2.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s2;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z ^= z >> 27;
        chunk.copy_from_slice(&z.to_le_bytes());
    }
    write_file(&root.join("v2.bin"), &data);
    write_file(&root.join("v2_push.bin"), &data);
    write_file(&root.join("v2_cdc_cold.bin"), &data);
    write_file(&root.join("v2_cdc_daemon.bin"), &data);
}

fn main() {
    let root = std::env::args().nth(1).expect("arena root");
    let base = Path::new(&root);
    // B26: 12-crate workspace with 20 .rs files/crate = 240 .rs files
    gen_diamond_workspace(&base.join("b26-ws"), 19, false);
    // B27: 500-target build.ninja
    gen_ninja_500(&base.join("b27-ninja"));
    // B28: 12-crate diamond workspaces for Cargo and Mantle ABI early cutoff
    gen_diamond_workspace(&base.join("b28-ws-cargo"), 0, true);
    gen_diamond_workspace(&base.join("b28-ws-mantle-cold"), 0, true);
    gen_diamond_workspace(&base.join("b28-ws-mantle-daemon"), 0, true);
    // B29: 12-crate diamond workspace for clean build vs pooled Aspen QUIC hydrate
    gen_diamond_workspace(&base.join("b29-ws"), 0, true);
    // B30: 2,000-file sandbox tree (8 MiB)
    gen_sandbox_2000(&base.join("b30-src"));
    // B31: 4 MiB incompressible artifact + 1% modified tail
    gen_cdc_4mb(&base.join("b31-cdc"));
}
'
    $fixture_gen_rs | save -f ($arena_dir | path join "fixture_gen.rs")
    ^$rustc_bin -O ($arena_dir | path join "fixture_gen.rs") -o ($arena_dir | path join "fixture_gen")
    ^($arena_dir | path join "fixture_gen") $arena_dir

    # Pure-Rust zero-overhead exec toggle helper for B28 (1-line private edit) and B31 (1% tail edit)
    let toggle_rs = '
use std::fs;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn next_counter(counter_file: &Path) -> u64 {
    let cur = fs::read_to_string(counter_file)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000);
    let next = cur.wrapping_add(1);
    let _ = fs::write(counter_file, next.to_string());
    next
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = &args[0];
    let target = Path::new(&args[1]);
    let sep = args.iter().position(|a| a == "--").expect("missing --");
    let prog = &args[sep + 1];
    let rest = &args[sep + 2..];

    let counter_file = target.with_extension("toggle_counter");
    let seq = next_counter(&counter_file);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let salt = seq.wrapping_mul(6364136223846793005).wrapping_add(nanos & 0xffff);

    if mode == "abi" {
        let body = format!(
            "fn private_kernel(x: u64) -> u64 {{\n    let mut a = x.wrapping_add({seq});\n    a ^= a >> 30;\n    a = a.wrapping_mul(0xbf58_476d_1ce4_e5b9);\n    a ^ {salt}\n}}\n\npub fn leaf_compute(x: u64) -> u64 {{\n    private_kernel(x).wrapping_add(0u64)\n}}\n"
        );
        fs::write(target, body).expect("write leaf lib.rs");
    } else if mode == "cdc" {
        let mut f = fs::OpenOptions::new().write(true).open(target).expect("open cdc file");
        let len = f.metadata().expect("stat").len();
        let tail_start = len.saturating_sub(40_960);
        let mut tail = vec![0u8; 40_960];
        let mut st = salt ^ 0xfeed_face_cafe_beef;
        for chunk in tail.chunks_exact_mut(8) {
            st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = st;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z ^= z >> 27;
            chunk.copy_from_slice(&z.to_le_bytes());
        }
        f.seek(SeekFrom::Start(tail_start)).expect("seek");
        f.write_all(&tail).expect("write tail");
        f.flush().expect("flush");
    } else {
        panic!("unknown toggle mode: {}", mode);
    }

    let err = Command::new(prog).args(rest).exec();
    eprintln!("exec {prog} failed: {err}");
    std::process::exit(127);
}
'
    $toggle_rs | save -f ($arena_dir | path join "b_toggle.rs")
    let toggle_bin = ($arena_dir | path join "b_toggle")
    ^$rustc_bin -O ($arena_dir | path join "b_toggle.rs") -o $toggle_bin

    # B26 setup & parity verification: warm Cargo 12-crate 240-file workspace + warm inotify watch DAG
    let b26_ws = ($arena_dir | path join "b26-ws")
    let b26_target = ($arena_dir | path join "b26-target")
    do { cd $b26_ws; ^$cargo_bin check --offline --target-dir $b26_target | ignore }
    # Prime WatchDagEngine in fast-daemon (1st call installs watches, 2nd call must be zero_stat!)
    with-env $daemon_env { ^$mantle_fast_bin watch query $b26_ws | ignore }
    let b26_check = (with-env $daemon_env { ^$mantle_fast_bin watch query $b26_ws | from json })
    if (not $b26_check.zero_stat) or (not ($b26_check.dirty_files | is-empty)) or ($b26_check.watched_files < 240) {
        try { job kill $daemon_job }
        error make { msg: $"B26 watch query parity failed: ($b26_check | to json)" }
    }

    # B27 setup & parity verification: build 500-target ninja once + verify warm no-op + warm watch DAG
    let b27_dir = ($arena_dir | path join "b27-ninja")
    ^$NINJA -C $b27_dir | ignore
    let ninja_noop = (^$NINJA -C $b27_dir | str trim)
    if not ($ninja_noop | str contains "no work to do") {
        try { job kill $daemon_job }
        error make { msg: $"B27 ninja warm check expected no work to do, got: ($ninja_noop)" }
    }
    with-env $daemon_env { ^$mantle_fast_bin watch query $b27_dir | ignore }
    let b27_check = (with-env $daemon_env { ^$mantle_fast_bin watch query $b27_dir | from json })
    if (not $b27_check.zero_stat) or (not ($b27_check.dirty_files | is-empty)) or ($b27_check.watched_files < 500) {
        try { job kill $daemon_job }
        error make { msg: $"B27 watch query parity failed: ($b27_check | to json)" }
    }

    # B28 setup & parity verification: warm Cargo + warm Mantle ABI early cutoff, then verify 1-line private edit skips >=10 downstream crates!
    let b28_ws_cargo = ($arena_dir | path join "b28-ws-cargo")
    let b28_target_cargo = ($arena_dir | path join "b28-target-cargo")
    let b28_ws_cold = ($arena_dir | path join "b28-ws-mantle-cold")
    let b28_ws_daemon = ($arena_dir | path join "b28-ws-mantle-daemon")
    let b28_out_cold = ($arena_dir | path join "b28-out-cold")
    let b28_out_daemon = ($arena_dir | path join "b28-out-daemon")
    do { cd $b28_ws_cargo; ^$cargo_bin build --release --offline --target-dir $b28_target_cargo | ignore }
    ^$mantle_bin rust-cache fleet-build --workspace $b28_ws_cold --out-dir $b28_out_cold --rustc $rustc_bin --abi-cutoff | ignore
    with-env $daemon_env {
        ^$mantle_fast_bin rust-cache fleet-build --workspace $b28_ws_daemon --out-dir $b28_out_daemon --rustc $rustc_bin --abi-cutoff | ignore
    }
    # Verify 1-line private body edit rebuilds ONLY leaf and skips >= 10 downstream crates via Verus decide_abi_early_cutoff
    let b28_verify = (with-env $daemon_env {
        ^$toggle_bin abi ($b28_ws_daemon | path join "leaf/src/lib.rs") -- $mantle_fast_bin rust-cache fleet-build --workspace $b28_ws_daemon --out-dir $b28_out_daemon --rustc $rustc_bin --abi-cutoff | from json
    })
    if ($b28_verify.crates_compiled != 1) or ($b28_verify.crates_skipped_abi_cutoff < 10) {
        try { job kill $daemon_job }
        error make { msg: $"B28 ABI cutoff parity failed: ($b28_verify | to json)" }
    }
    let b28_rlibs = (glob ($b28_out_daemon | path join "*.rlib") | length)
    if $b28_rlibs < 12 {
        try { job kill $daemon_job }
        error make { msg: $"B28 expected 12 .rlib outputs, found ($b28_rlibs)" }
    }

    # B29 setup & parity verification: seed Aspen LAN QUIC with 12-crate workspace, clear out-dir, verify 12/12 Aspen QUIC hydrate
    let b29_ws = ($arena_dir | path join "b29-ws")
    let b29_target_base = ($arena_dir | path join "b29-target-cargo")
    let b29_out_cold = ($arena_dir | path join "b29-out-cold")
    let b29_out_daemon = ($arena_dir | path join "b29-out-daemon")
    with-env $daemon_env {
        ^$mantle_fast_bin rust-cache fleet-build --workspace $b29_ws --out-dir $b29_out_daemon --rustc $rustc_bin --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --skip-local-cache --pipelined | ignore
    }
    rm -rf $b29_out_daemon
    let b29_verify = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache fleet-build --workspace $b29_ws --out-dir $b29_out_daemon --rustc $rustc_bin --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop --skip-local-cache --pipelined | from json
    })
    let b29_rlibs = (glob ($b29_out_daemon | path join "*.rlib") | length)
    if ($b29_verify.crates_hydrated_aspen != 12) or ($b29_rlibs != 12) {
        try { job kill $daemon_job }
        error make { msg: $"B29 Aspen QUIC fleet hydrate parity failed: ($b29_verify | to json), rlibs=($b29_rlibs)" }
    }

    # B30 setup & parity verification: 2,000-file zero-copy materialization
    let b30_src = ($arena_dir | path join "b30-src")
    let b30_dst_base = ($arena_dir | path join "b30-dst-cp")
    let b30_dst_cold = ($arena_dir | path join "b30-dst-cold")
    let b30_dst_daemon = ($arena_dir | path join "b30-dst-daemon")
    let b30_verify = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache materialize --src $b30_src --dst $b30_dst_daemon --immutable | from json
    })
    let b30_count = (glob ($b30_dst_daemon | path join "**" "*.bin") | length)
    if ($b30_verify.files != 2000) or ($b30_count != 2000) {
        try { job kill $daemon_job }
        error make { msg: $"B30 materialize parity failed: summary=($b30_verify | to json), actual_files=($b30_count)" }
    }

    # B31 setup & parity verification: 4 MB FastCDC delta sync (1% tail edit) over Aspen LAN QUIC + hydrate verification
    let b31_dir = ($arena_dir | path join "b31-cdc")
    let b31_v1 = ($b31_dir | path join "v1.bin")
    let b31_v2 = ($b31_dir | path join "v2.bin")
    let b31_v2_push = ($b31_dir | path join "v2_push.bin")
    let b31_v2_cold = ($b31_dir | path join "v2_cdc_cold.bin")
    let b31_v2_daemon = ($b31_dir | path join "v2_cdc_daemon.bin")
    let b31_run_tag = (date now | format date "%Y%m%d%H%M%S")
    let b31_key_verify = $"mantle-v3-b31-verify-($b31_run_tag)"
    let b31_key_cold = $"mantle-v3-b31-cold-($b31_run_tag)"
    let b31_key_daemon = $"mantle-v3-b31-daemon-($b31_run_tag)"
    # Seed base v1.bin for verify, cold, and daemon keys
    with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cdc-sync --file $b31_v1 --key $b31_key_verify --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop | ignore
        ^$mantle_fast_bin rust-cache cdc-sync --file $b31_v1 --key $b31_key_cold --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop | ignore
        ^$mantle_fast_bin rust-cache cdc-sync --file $b31_v1 --key $b31_key_daemon --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop | ignore
    }
    let b31_verify = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cdc-sync --file $b31_v2 --key $b31_key_verify --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop | from json
    })
    if $b31_verify.savings_pct < 90.0 {
        try { job kill $daemon_job }
        error make { msg: $"B31 FastCDC delta sync savings_pct < 90.0: ($b31_verify | to json)" }
    }
    # Also verify cdc-hydrate reconstructs v2.bin bit-identically from v1.bin + missing 1% chunks
    let b31_hydrated = ($b31_dir | path join "hydrated.bin")
    ^$CP_BIN $b31_v1 $b31_hydrated
    let b31_hyd = (with-env $daemon_env {
        ^$mantle_fast_bin rust-cache cdc-hydrate --key $b31_key_verify --out $b31_hydrated --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop | from json
    })
    if ($b31_hyd.savings_pct < 90.0) or ((open --raw $b31_hydrated | hash sha256) != (open --raw $b31_v2 | hash sha256)) {
        try { job kill $daemon_job }
        error make { msg: $"B31 FastCDC hydrate parity failed: ($b31_hyd | to json)" }
    }

    let cases = [
        {
            id: "B01", category: "NAR-Hash", workload: "Full NixOS/nixpkgs NAR hash (55,469 files, 332 MB)",
            runs: 5, warmup: 1, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["hash", "path", $NIXPKGS_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "hash", "path", $NIXPKGS_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "hash", "path", $NIXPKGS_SRC], env: $daemon_env },
            notes: "Cold = live 12-core depth-3 parallel hash; Daemon = verified immutable /nix/store cache"
        },
        {
            id: "B02", category: "NAR-Hash", workload: "nix-community/home-manager NAR hash (5,268 files, 26 MB)",
            runs: 9, warmup: 1, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["hash", "path", $HM_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "hash", "path", $HM_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "hash", "path", $HM_SRC], env: $daemon_env },
            notes: "Bit-identical SRI SHA-256 verified"
        },
        {
            id: "B03", category: "NAR-Hash", workload: "NixOS/nixos-hardware NAR hash (999 files, 5.0 MB)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["hash", "path", $HW_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "hash", "path", $HW_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "hash", "path", $HW_SRC], env: $daemon_env },
            notes: "Bit-identical SRI SHA-256"
        },
        {
            id: "B04", category: "NAR-Hash", workload: "nix-community/nixd NAR hash (434 files, 4.2 MB)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["hash", "path", $NIXD_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "hash", "path", $NIXD_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "hash", "path", $NIXD_SRC], env: $daemon_env },
            notes: "Bit-identical SRI SHA-256"
        },
        {
            id: "B05", category: "Flakes", workload: "NixOS/nixpkgs input-free flake metadata --json",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["flake", "metadata", "--json", "--no-write-lock-file", "--offline", $NIXPKGS_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "flake", "metadata", "--json", $NIXPKGS_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "flake", "metadata", "--json", $NIXPKGS_SRC], env: $daemon_env },
            notes: "Zero-Nix input-free v7 lock synthesis"
        },
        {
            id: "B06", category: "Flakes", workload: "nix-community/home-manager flake metadata --json",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["flake", "metadata", "--json", "--no-write-lock-file", "--offline", $HM_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "flake", "metadata", "--json", $HM_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "flake", "metadata", "--json", $HM_SRC], env: $daemon_env },
            notes: "Zero-Nix flake.lock parser"
        },
        {
            id: "B07", category: "Flakes", workload: "nix-community/disko flake show --json (offline)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["flake", "show", "--json", "--no-write-lock-file", "--offline", $DISKO_SRC] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "flake", "show", "--json", $DISKO_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "flake", "show", "--json", $DISKO_SRC], env: $daemon_env },
            notes: "Zero-Nix flake output summary"
        },
        {
            id: "B08", category: "Challenger", workload: "nix-eval-jobs 2.35.4 parallel flake eval (disko) vs Mantle",
            runs: 5, warmup: 1, baseline_label: "nix-eval-jobs 2.35.4",
            baseline: { program: $NIX_EVAL_JOBS, args: ["--flake", $"path:($DISKO_SRC)#packages.x86_64-linux", "--workers", "4", "--option", "eval-cache", "true"] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "flake", "show", "--json", $DISKO_SRC] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "flake", "show", "--json", $DISKO_SRC], env: $daemon_env },
            notes: "Parallel Nix evaluator challenger vs zero-Nix output summary"
        },
        {
            id: "B09", category: "Discovery", workload: "nixpkgs package search (ripgrep, 154,511 packages)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["search", "--offline", "nixpkgs", "^ripgrep$"] },
            mantle_cold: { program: $mantle_bin, args: ["search", "ripgrep"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["search", "ripgrep"], env: $daemon_env },
            notes: "Zero-copy mmap .midx binary index"
        },
        {
            id: "B10", category: "Discovery", workload: "nixpkgs package search (rust-analyzer, 154,511 packages)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["search", "--offline", "nixpkgs", "^rust-analyzer$"] },
            mantle_cold: { program: $mantle_bin, args: ["search", "rust-analyzer"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["search", "rust-analyzer"], env: $daemon_env },
            notes: "Zero-copy mmap .midx binary index"
        },
        {
            id: "B11", category: "Challenger", workload: "Binary locate: rg -> ripgrep (vs nix-locate 100 MB DB)",
            runs: 9, warmup: 1, baseline_label: "nix-locate 0.1.11",
            baseline: { program: $NIX_LOCATE, args: ["-d", $idx_dir, "--minimal", "--at-root", "--whole-name", "/bin/rg"] },
            mantle_cold: { program: $mantle_bin, args: ["nix-index", "locate", "rg"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["nix-index", "locate", "rg"], env: $daemon_env },
            notes: "O(log n) mmap .midx vs 100 MB zstd full-file DB"
        },
        {
            id: "B12", category: "DevShells", workload: "Ad-hoc tool exec (nixpkgs#ripgrep -> rg --version)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["shell", "--offline", "nixpkgs#ripgrep", "-c", "rg", "--version"] },
            mantle_cold: { program: $mantle_bin, args: ["try", "ripgrep", "--", "rg", "--version"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["try", "ripgrep", "--", "rg", "--version"], env: $daemon_env },
            notes: "Daemon returns EXEC_LOCAL -> thin client execs rg directly"
        },
        {
            id: "B13", category: "DevShells", workload: "Ad-hoc tool exec (nixpkgs#jq -> jq --version)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["shell", "--offline", "nixpkgs#jq", "-c", "jq", "--version"] },
            mantle_cold: { program: $mantle_bin, args: ["try", "jq", "--", "jq", "--version"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["try", "jq", "--", "jq", "--version"], env: $daemon_env },
            notes: "Daemon returns EXEC_LOCAL -> thin client execs jq directly"
        },
        {
            id: "B14", category: "Store", workload: "Store path-info JSON (python3-3.13.12, 85 MB, 18 refs)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["path-info", "--json", "--json-format", "2", $PY3_STORE] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "path-info", "--json", $PY3_STORE] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "path-info", "--json", $PY3_STORE], env: $daemon_env },
            notes: "Persistent Nix daemon socket inside fast-daemon"
        },
        {
            id: "B15", category: "Store", workload: "Store references (gcc-15.3.0, 145 MB tree)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX_STORE, args: ["-q", "--references", $GCC_STORE] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix-store", "-q", "--references", $GCC_STORE] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix-store", "-q", "--references", $GCC_STORE], env: $daemon_env },
            notes: "Persistent Nix daemon socket inside fast-daemon"
        },
        {
            id: "B16", category: "Store", workload: "Store why-depends (python3 85 MB -> glibc)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["why-depends", $PY3_STORE, $GLIBC_STORE] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "why-depends", $PY3_STORE, $GLIBC_STORE] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "why-depends", $PY3_STORE, $GLIBC_STORE], env: $daemon_env },
            notes: "Persistent Nix daemon socket BFS"
        },
        {
            id: "B17", category: "Store", workload: "Giant 3.53 MB .drv show (options.json.drv)",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["derivation", "show", $BIG_DRV] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "derivation", "show", $BIG_DRV] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "derivation", "show", $BIG_DRV], env: $daemon_env },
            notes: "Zero-copy single-pass ATerm -> JSON streamer"
        },
        {
            id: "B18", category: "DevShells", workload: "Multi-input nix-community DevShell env export",
            runs: 15, warmup: 2, baseline_label: "nix 2.36.0",
            baseline: { program: $NIX, args: ["print-dev-env", "--offline", $dev_dir] },
            mantle_cold: { program: $mantle_bin, args: ["direnv", "export", "--format", "bash", "--from-flake-lock", $lock_file], cwd: $dev_dir },
            mantle_daemon: { program: $mantle_fast_bin, args: ["direnv", "export", "--format", "bash", "--from-flake-lock", $lock_file], cwd: $dev_dir, env: $daemon_env },
            notes: "nixpkgs + home-manager + disko locked inputs"
        },
        {
            id: "B19", category: "PartialEval", workload: "10x cc -O2 build.rs vs build-script-pe replay",
            runs: 11, warmup: 2, baseline_label: "native gcc -O2 build.rs",
            baseline: { program: ($pe_dir | path join "build-script-main"), args: [], cwd: $pe_dir, env: { PATH: $bench_path, OUT_DIR: ($pe_dir | path join "out-cap") } },
            mantle_cold: { program: $mantle_bin, args: ["rust-cache", "build-script-pe", "replay", "--entry", ($pe_dir | path join "entry.json"), "--manifest-dir", $pe_dir, "--out-dir", ($pe_dir | path join "out-rep"), "--cas-dir", ($pe_dir | path join "cas")], env: { PATH: $bench_path } },
            notes: "Zero cc spawns; cached toolchain digest + BLAKE3 OUT_DIR"
        },
        {
            id: "B20", category: "Iroh-Mesh", workload: $"Live Ed25519-pinned Iroh QUIC LAN cas-fetch [($push_json.peer)]",
            runs: 11, warmup: 2, baseline_label: "cold-CLI warm-cache wire",
            baseline: { program: $mantle_bin, args: ["rust-cache", "cas-fetch", "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--object", $push_json.object, "--out", $fetched_cold], remove_before: [$fetched_cold] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["rust-cache", "cas-fetch", "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--object", $push_json.object, "--out", $fetched_daemon], env: $daemon_env, remove_before: [$fetched_daemon] },
            notes: "Fresh --out deleted before EVERY run: compares per-CLI QUIC handshake vs pooled persistent QUIC in fast-daemon"
        },
        {
            id: "B21", category: "Nix-Eval-Cache", workload: "True nixpkgs Nix-language eval (ripgrep.meta.description --json)",
            runs: 7, warmup: 1, baseline_label: "nix 2.36.0 eval",
            baseline: { program: $NIX, args: ["eval", "--no-eval-cache", "--json", $eval_target] },
            mantle_cold: { program: $mantle_bin, args: ["compat", "nix", "eval", "--json", $eval_target] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["compat", "nix", "eval", "--json", $eval_target], env: $daemon_env },
            notes: "Real Nix-language evaluation of nixpkgs vs Verus-verified content-addressed eval cache (local + fast-daemon LRU)"
        },
        {
            id: "B22", category: "Pull-Through", workload: $"cache.nixos.org -> Aspen LAN QUIC pull-through [($pt_hit.peer)] which-2.25-man",
            runs: 9, warmup: 1, baseline_label: "cache.nixos.org narinfo",
            baseline: { program: (which curl | get 0.path), args: ["-fsS", $"https://cache.nixos.org/($pt_hash).narinfo"] },
            mantle_cold: { program: $mantle_bin, args: ["rust-cache", "cas-pull-through", "--store-hash", $pt_hash, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-store", "--out", $pt_cold], remove_before: [$pt_cold] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["rust-cache", "cas-pull-through", "--store-hash", $pt_hash, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-store", "--out", $pt_daemon], env: $daemon_env, remove_before: [$pt_daemon] },
            notes: "Signed cache.nixos.org artifact pulled once & published to Aspen LAN QUIC; subsequent fleet fetches verify BLAKE3 over pooled QUIC"
        },
        {
            id: "B23", category: "Auto-Lock", workload: "Zero-manual-lock cold-flake direnv export (auto-locked flake.nix)",
            runs: 11, warmup: 2, baseline_label: "nix 2.36.0 print-dev-env",
            baseline: { program: $NIX, args: ["print-dev-env"], cwd: $cold_flake_dir },
            mantle_cold: { program: $mantle_bin, args: ["direnv", "export", "--format", "sh"], cwd: $cold_flake_dir },
            mantle_daemon: { program: $mantle_fast_bin, args: ["direnv", "export", "--format", "sh"], cwd: $cold_flake_dir, env: $daemon_env },
            notes: "Zero manual lock step: Verus-verified 768-bit fingerprint auto-locks cold flakes on first direnv export"
        },
        {
            id: "B24", category: "Zero-Spawn", workload: "50-op pipelined batch RPC on 1 persistent socket (vs 1 nix-locate)",
            runs: 15, warmup: 2, baseline_label: "1x nix-locate (vs 50x Mantle)",
            baseline: { program: $NIX_LOCATE, args: ["-d", $idx_dir, "--minimal", "--at-root", "--whole-name", "/bin/rg"] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["--batch-file", $batch_file], env: $daemon_env },
            notes: "Breaks fork+exec wall: 50 full locate+NAR-hash RPCs over 1 Unix socket governed by Verus BatchFrameBudget (~20-50 us/op)"
        },
        {
            id: "B25", category: "Fleet-Rustc", workload: "Pooled-QUIC fleet RUSTC_WRAPPER (rustc --crate-type rlib -O3 vs Aspen QUIC)",
            runs: 9, warmup: 1, baseline_label: "rustc rlib -O3",
            baseline: { program: $rustc_bin, args: ["--edition=2024", "--crate-name", "fleet_lib", "--crate-type", "rlib", "-C", "opt-level=3", $rustc_src, "-o", $rustc_out_base], remove_before: [$rustc_out_base] },
            mantle_cold: { program: $mantle_bin, args: ["rust-cache", "rustc-wrap", "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-cache", "--", $rustc_bin, "--edition=2024", "--crate-name", "fleet_lib", "--crate-type", "rlib", "-C", "opt-level=3", $rustc_src, "-o", $rustc_out_cold], remove_before: [$rustc_out_cold] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["rust-cache", "rustc-wrap", "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-cache", "--", $rustc_bin, "--edition=2024", "--crate-name", "fleet_lib", "--crate-type", "rlib", "-C", "opt-level=3", $rustc_src, "-o", $rustc_out_daemon], env: $daemon_env, remove_before: [$rustc_out_daemon] },
            notes: "Fresh .rlib deleted before EVERY run: compares local rustc -O3 vs BLAKE3-verified pooled Aspen QUIC hydrate (cached rustc -vV)"
        },
        {
            id: "B26", category: "Build-Arena", workload: "Null build vs Cargo (12-crate Rust workspace, 240 files)",
            runs: 11, warmup: 2, baseline_label: "cargo check --offline",
            baseline: { program: $cargo_bin, args: ["check", "--offline", "--target-dir", $b26_target], cwd: $b26_ws },
            mantle_cold: { program: $mantle_bin, args: ["watch", "query", $b26_ws] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["watch", "query", $b26_ws], env: $daemon_env },
            notes: "Real warm 12-crate 240-file Cargo workspace vs Verus-verified in-memory Linux inotify zero-stat DAG"
        },
        {
            id: "B27", category: "Build-Arena", workload: "Null build vs Ninja 1.13.2 (500-target build.ninja)",
            runs: 15, warmup: 2, baseline_label: "ninja 1.13.2",
            baseline: { program: $NINJA, args: ["-C", $b27_dir] },
            mantle_cold: { program: $mantle_bin, args: ["watch", "query", $b27_dir] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["watch", "query", $b27_dir], env: $daemon_env },
            notes: "Real warm 500-target build.ninja vs Verus-verified in-memory Linux inotify zero-stat DAG"
        },
        {
            id: "B28", category: "Build-Arena", workload: "1-line private body edit in leaf crate (12-crate diamond ABI early cutoff)",
            runs: 7, warmup: 1, baseline_label: "cargo build --release",
            baseline: { program: $toggle_bin, args: ["abi", ($b28_ws_cargo | path join "leaf/src/lib.rs"), "--", $cargo_bin, "build", "--release", "--offline", "--target-dir", $b28_target_cargo], cwd: $b28_ws_cargo },
            mantle_cold: { program: $toggle_bin, args: ["abi", ($b28_ws_cold | path join "leaf/src/lib.rs"), "--", $mantle_bin, "rust-cache", "fleet-build", "--workspace", $b28_ws_cold, "--out-dir", $b28_out_cold, "--rustc", $rustc_bin, "--abi-cutoff"] },
            mantle_daemon: { program: $toggle_bin, args: ["abi", ($b28_ws_daemon | path join "leaf/src/lib.rs"), "--", $mantle_fast_bin, "rust-cache", "fleet-build", "--workspace", $b28_ws_daemon, "--out-dir", $b28_out_daemon, "--rustc", $rustc_bin, "--abi-cutoff"], env: $daemon_env },
            notes: "Pure-Rust exec toggle mutates leaf private body on EVERY run: Cargo cascades all 12 crates vs Mantle Verus decide_abi_early_cutoff skipping all 11 downstream crates"
        },
        {
            id: "B29", category: "Build-Arena", workload: "Cold clean 12-crate workspace build vs pooled Aspen QUIC fleet hydrate",
            runs: 7, warmup: 1, baseline_label: "cargo build --release (clean)",
            baseline: { program: $cargo_bin, args: ["build", "--release", "--offline", "--target-dir", $b29_target_base], cwd: $b29_ws, remove_before: [$b29_target_base] },
            mantle_cold: { program: $mantle_bin, args: ["rust-cache", "fleet-build", "--workspace", $b29_ws, "--out-dir", $b29_out_cold, "--rustc", $rustc_bin, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-cache", "--pipelined"], remove_before: [$b29_out_cold] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["rust-cache", "fleet-build", "--workspace", $b29_ws, "--out-dir", $b29_out_daemon, "--rustc", $rustc_bin, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--skip-local-cache", "--pipelined"], env: $daemon_env, remove_before: [$b29_out_daemon] },
            notes: "Clean target/out cleared before EVERY run: full 12-crate cargo release build vs parallel BLAKE3-verified pooled Aspen QUIC hydrate"
        },
        {
            id: "B30", category: "Build-Arena", workload: "Zero-copy 2,000-file (8 MiB) sandbox materialization vs cp -a",
            runs: 11, warmup: 2, baseline_label: "cp -a (2,000 files)",
            baseline: { program: $CP_BIN, args: ["-a", $b30_src, $b30_dst_base], remove_before: [$b30_dst_base] },
            mantle_cold: { program: $mantle_bin, args: ["rust-cache", "materialize", "--src", $b30_src, "--dst", $b30_dst_cold, "--immutable"], remove_before: [$b30_dst_cold] },
            mantle_daemon: { program: $mantle_fast_bin, args: ["rust-cache", "materialize", "--src", $b30_src, "--dst", $b30_dst_daemon, "--immutable"], env: $daemon_env, remove_before: [$b30_dst_daemon] },
            notes: "Destination tree removed before EVERY run: compares cp -a vs Verus-governed zero-copy FICLONE / hardlink materializer"
        },
        {
            id: "B31", category: "Build-Arena", workload: "FastCDC delta sync (1% tail edit to 4 MiB artifact over Aspen LAN QUIC)",
            runs: 7, warmup: 1, baseline_label: "full 4 MiB Aspen QUIC push",
            baseline: { program: $toggle_bin, args: ["cdc", $b31_v2_push, "--", $mantle_bin, "rust-cache", "cas-push", "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop", "--file", $b31_v2_push] },
            mantle_cold: { program: $toggle_bin, args: ["cdc", $b31_v2_cold, "--", $mantle_bin, "rust-cache", "cdc-sync", "--file", $b31_v2_cold, "--key", $b31_key_cold, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop"] },
            mantle_daemon: { program: $toggle_bin, args: ["cdc", $b31_v2_daemon, "--", $mantle_fast_bin, "rust-cache", "cdc-sync", "--file", $b31_v2_daemon, "--key", $b31_key_daemon, "--peers", "/etc/kiln/mantle-cas-peers.json", "--host", "britton-desktop"], env: $daemon_env },
            notes: "Pure-Rust exec toggle mutates final 40 KiB (1%) on EVERY run: full 4 MiB push vs Gear-hash FastCDC delta sync over pooled Aspen QUIC (>=90% wire savings)"
        },
    ]

    let spec = {
        suite_name: "Mantle v3 Multi-Metric Interleaved Ecosystem Benchmark",
        metadata: {
            timestamp_utc: (date now | format date "%Y-%m-%dT%H:%M:%SZ"),
            host: (^hostname | str trim),
            nix_version: (^$NIX --version | str trim),
            nix_locate_version: (^$NIX_LOCATE --version | str trim),
            nix_eval_jobs_version: "nix-eval-jobs 2.35.4",
            mantle_bin: $mantle_bin,
            mantle_fast_bin: $mantle_fast_bin,
        },
        cases: $cases,
    }
    let spec_path = ($BENCH_ROOT | path join "spec.json")
    $spec | to json --indent 2 | save -f $spec_path

    mut bench_args = ["--spec", $spec_path, "--out", $out_json_abs]
    if not ($check_baseline_abs | is-empty) {
        $bench_args = ($bench_args | append ["--check-baseline", $check_baseline_abs, "--max-regression-pct", ($max_regression_pct | into string)])
    }
    let bench_res = (try { ^$mantle_bench_bin ...$bench_args; true } catch { false })

    # Always terminate fast-daemon and clean temporary workspace
    try { job kill $daemon_job }
    rm -rf $BENCH_ROOT

    if not $bench_res {
        error make { msg: "mantle-bench failed" }
    }
    print $"Completed v3 benchmark -> ($out_json_abs)"
}
