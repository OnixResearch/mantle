#!/usr/bin/env nu
# One-command Mantle benchmark + Verus --no-cheating formal proof runner.
#
# Usage:
#   nu benchmarks/bench.nu                  # Run 62 Verus proofs + build + 20-workload suite
#   nu benchmarks/bench.nu --gate           # Same, failing if any p50 regresses vs baseline_v3.json
#   nu benchmarks/bench.nu --proofs-only    # Run only the 62 Verus --no-cheating proofs (~2s)
#   nu benchmarks/bench.nu --update-baseline
#   nix run .#bench                         # Same via Nix flake app
#   nix run .#proofs                        # Same (--proofs-only) via Nix flake app

def find-verus []: nothing -> string {
    let from_path = (which verus | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return $from_path
    }
    let store_hits = (glob "/nix/store/*-octet-production-verus*/bin/verus")
    if not ($store_hits | is-empty) {
        return ($store_hits | first)
    }
    ""
}

def find-linker-dirs []: nothing -> list<string> {
    mut extra = []
    if (which clang | is-empty) {
        let clang_bins = (glob "/nix/store/*-clang-wrapper-*/bin/clang")
        if not ($clang_bins | is-empty) {
            $extra = ($extra | append ($clang_bins | first | path dirname))
        }
    }
    if (which ld.lld | is-empty) {
        let lld_bins = (glob "/nix/store/*-lld-*/bin/ld.lld")
        if not ($lld_bins | is-empty) {
            $extra = ($extra | append ($lld_bins | first | path dirname))
        }
    }
    $extra
}

def run-verus-proofs [repo_root: string] {
    let verus_bin = (find-verus)
    if ($verus_bin | is-empty) {
        error make { msg: "verus binary not found on PATH or in /nix/store/*-octet-production-verus*/bin/verus" }
    }
    let tmp_proofs = "/tmp/mantle-verus-proofs-out"
    rm -rf $tmp_proofs
    mkdir $tmp_proofs

    print $"[proofs] Running Verus --no-cheating suite via ($verus_bin)..."
    let proof_ok = (try {
        print "  1/4 crates/crunch-rust-cache-core/src/quic_pool.rs"
        ^$verus_bin --crate-type=lib --no-cheating --triggers-mode silent -o ($tmp_proofs | path join "libquic_pool.rlib") ($repo_root | path join "crates/crunch-rust-cache-core/src/quic_pool.rs")
        print "  2/4 crates/crunch-rust-cache-core/src/nix_accel.rs"
        ^$verus_bin --crate-type=lib --no-cheating --triggers-mode silent -o ($tmp_proofs | path join "libnix_accel.rlib") ($repo_root | path join "crates/crunch-rust-cache-core/src/nix_accel.rs")
        print "  3/4 verus/midx_lookup_spec.rs"
        ^$verus_bin --no-cheating --triggers-mode silent -o ($tmp_proofs | path join "midx_lookup_spec") ($repo_root | path join "verus/midx_lookup_spec.rs")
        print "  4/4 verus/aterm_stream_spec.rs"
        ^$verus_bin --no-cheating --triggers-mode silent -o ($tmp_proofs | path join "aterm_stream_spec") ($repo_root | path join "verus/aterm_stream_spec.rs")
        true
    } catch { false })

    rm -rf $tmp_proofs
    if not $proof_ok {
        error make { msg: "Verus --no-cheating formal proof verification failed" }
    }
    print "[proofs] All Verus --no-cheating proofs verified (0 errors)."
}

def main [
    --gate                         # Fail non-zero if p50 regresses vs benchmarks/baseline_v3.json
    --max-regression-pct: float = 15.0  # Allowed p50 regression percentage when --gate is set
    --proofs-only                  # Only run the Verus --no-cheating formal proofs (~2s)
    --skip-proofs                  # Skip Verus proofs and run only build + benchmarks
    --update-baseline              # Overwrite benchmarks/baseline_v3.json with this run's results
    --keep-target                  # Preserve /tmp/mantle-bench-target for faster repeated runs
    --out: string = "/tmp/mantle-bench-latest.json"  # Output path for raw JSON results
] {
    let repo_root = (pwd)
    let suite_script = ($repo_root | path join "benchmarks/run_v3_suite.nu")
    let baseline_file = ($repo_root | path join "benchmarks/baseline_v3.json")

    if not ($suite_script | path exists) {
        error make { msg: $"Must be run from the mantle repository root (missing ($suite_script))" }
    }

    if not $skip_proofs {
        run-verus-proofs $repo_root
    }

    if $proofs_only {
        return
    }

    let target_dir = "/tmp/mantle-bench-target"
    let extra_path = (find-linker-dirs)
    let full_path = if ($extra_path | is-empty) {
        $env.PATH
    } else {
        ($extra_path | append $env.PATH)
    }

    print $"[bench] Building release binaries into ($target_dir)..."
    let run_ok = (try {
        with-env {
            PATH: $full_path
            CARGO_TARGET_DIR: $target_dir
            CARGO_INCREMENTAL: "0"
            TMPDIR: "/tmp"
            SNIX_BUILD_SANDBOX_SHELL: "/run/current-system/sw/bin/sh"
        } {
            ^cargo build --release -p mantle -p mantle-fast -p mantle-bench --bin mantle --bin mantle-fast --bin mantle-bench
        }

        let mantle_bin = ($target_dir | path join "release/mantle")
        let mantle_fast_bin = ($target_dir | path join "release/mantle-fast")
        let mantle_bench_bin = ($target_dir | path join "release/mantle-bench")
        let out_path = if $update_baseline { $baseline_file } else { $out }

        mut args = [$suite_script $mantle_bin $mantle_fast_bin $mantle_bench_bin $out_path]
        if $gate and (not $update_baseline) {
            if not ($baseline_file | path exists) {
                error make { msg: $"Baseline file missing: ($baseline_file)" }
            }
            $args = ($args | append ["--check-baseline" $baseline_file "--max-regression-pct" ($max_regression_pct | into string)])
        }

        ^nu ...$args
        true
    } catch {|err|
        print -e $"[bench] Failed: ($err.msg)"
        false
    })

    if not $keep_target {
        rm -rf $target_dir
    }

    if not $run_ok {
        error make { msg: "Benchmark suite failed" }
    }

    let final_out = if $update_baseline { $baseline_file } else { $out }
    print $"[bench] Done. Results saved to ($final_out)"
}
