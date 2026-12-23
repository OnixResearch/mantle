#!/usr/bin/env nu
# Mantle v3 Rigorous Benchmark Suite Orchestrator
# Uses pure-Rust `mantle-bench` (libc::wait4 + Instant::now) for interleaved A/B/C trials
# capturing wall p50/p95/p99, 95% CI, Peak RSS (MiB), User+Sys CPU (ms), and page faults.

const NIX = "/run/current-system/sw/bin/nix"
const NIX_STORE = "/run/current-system/sw/bin/nix-store"
const NIX_LOCATE = "/etc/profiles/per-user/brittonr/bin/nix-locate"
const NIX_EVAL_JOBS = "/nix/store/sridvbqmfgyh1f2gk3pwf9n4zs98bqjw-nix-eval-jobs-2.35.4/bin/nix-eval-jobs"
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

    # 5. Start persistent `mantle fast-daemon` cleanly in background via Nushell job
    let fast_sock = ($BENCH_ROOT | path join "mantle-fast.sock")
    print $"Starting mantle fast-daemon on ($fast_sock)..."
    let daemon_job = (job spawn { ^$mantle_bin fast-daemon --socket $fast_sock e>| ignore })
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

    mut bench_args = ["--spec", $spec_path, "--out", $out_json]
    if not ($check_baseline | is-empty) {
        $bench_args = ($bench_args | append ["--check-baseline", $check_baseline, "--max-regression-pct", ($max_regression_pct | into string)])
    }
    let bench_res = (try { ^$mantle_bench_bin ...$bench_args; true } catch { false })

    # Always terminate fast-daemon and clean temporary workspace
    try { job kill $daemon_job }
    rm -rf $BENCH_ROOT

    if not $bench_res {
        error make { msg: "mantle-bench failed" }
    }
    print $"Completed v3 benchmark -> ($out_json)"
}
