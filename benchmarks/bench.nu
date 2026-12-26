#!/usr/bin/env nu
# One-command Mantle benchmark + Verus --no-cheating --rlimit 30 formal proof runner.
#
# Usage:
#   nu benchmarks/bench.nu                  # Run all 7 Verus proof modules (cached) + build + 31-workload suite
#   nu benchmarks/bench.nu --gate           # Same, failing if any p50 regresses vs baseline_v3.json
#   nu benchmarks/bench.nu --repro-gate     # Build release binaries + run adversarial determinism/ABI/sandbox gate
#   nu benchmarks/bench.nu --proofs-only    # Run only the 7 Verus --no-cheating --rlimit 30 proof modules
#   nu benchmarks/bench.nu --no-proof-cache # Force fresh Z3 verification of all 7 proof modules
#   nu benchmarks/bench.nu --update-baseline
#   nix run .#bench                         # Same via Nix flake app
#   nix run .#proofs                        # Same (--proofs-only) via Nix flake app

const VERUS_RLIMIT = 30
const STORE_ROOTS = ["/mantle/store", "/nix/store"]

def find-in-stores [rel_glob: string]: nothing -> string {
    for root in $STORE_ROOTS {
        if ($root | path exists) {
            let hits = (glob $"($root)/($rel_glob)")
            if not ($hits | is-empty) {
                return ($hits | first | path expand)
            }
        }
    }
    ""
}

def find-verus []: nothing -> string {
    let from_path = (which verus | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return ($from_path | path expand)
    }
    find-in-stores "*-octet-production-verus*/bin/verus"
}

def find-z3 [verus_bin: string]: nothing -> string {
    let verus_dir = ($verus_bin | path dirname)
    let libexec_z3 = ($verus_dir | path dirname | path join "libexec/verus/z3")
    if ($libexec_z3 | path exists) {
        return ($libexec_z3 | path expand)
    }
    let sibling_z3 = ($verus_dir | path join "z3")
    if ($sibling_z3 | path exists) {
        return ($sibling_z3 | path expand)
    }
    let from_path = (which z3 | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return ($from_path | path expand)
    }
    ""
}

def find-linker-dirs []: nothing -> list<string> {
    mut extra = []
    if (which clang | is-empty) {
        let clang_bin = (find-in-stores "*-clang-wrapper-*/bin/clang")
        if not ($clang_bin | is-empty) {
            $extra = ($extra | append ($clang_bin | path dirname))
        }
    }
    if (which ld.lld | is-empty) {
        let lld_bin = (find-in-stores "*-lld-*/bin/ld.lld")
        if not ($lld_bin | is-empty) {
            $extra = ($extra | append ($lld_bin | path dirname))
        }
    }
    $extra
}

def proof-cache-dir []: nothing -> string {
    let xdg = ($env.XDG_CACHE_HOME? | default "")
    if not ($xdg | is-empty) {
        return ($xdg | path join "mantle/verus-proof-cache")
    }
    let home = ($env.HOME? | default "/tmp")
    ($home | path join ".cache/mantle/verus-proof-cache")
}

def run-verus-proofs [repo_root: string, use_cache: bool] {
    let verus_bin = (find-verus)
    if ($verus_bin | is-empty) {
        error make { msg: "verus binary not found on PATH or in {/mantle/store,/nix/store}/*-octet-production-verus*/bin/verus" }
    }
    let verus_store = ($verus_bin | path expand)
    let z3_store = (find-z3 $verus_store)
    let verus_ver = (^$verus_bin --version | str trim)
    let rlimit_str = ($VERUS_RLIMIT | into string)
    let cache_dir = (proof-cache-dir)
    mkdir $cache_dir
    let tmp_proofs = "/tmp/mantle-verus-proofs-out"
    rm -rf $tmp_proofs
    mkdir $tmp_proofs

    let specs = [
        { rel: "crates/crunch-rust-cache-core/src/quic_pool.rs", crate_type: "lib", out: "libquic_pool.rlib" }
        { rel: "crates/crunch-rust-cache-core/src/nix_accel.rs", crate_type: "lib", out: "libnix_accel.rlib" }
        { rel: "crates/crunch-rust-cache-core/src/rising_tide.rs", crate_type: "lib", out: "librising_tide.rlib" }
        { rel: "crates/crunch-rust-cache-core/src/build_singularity.rs", crate_type: "lib", out: "libbuild_singularity.rlib" }
        { rel: "crates/crunch-rust-cache-core/src/determinism_proof.rs", crate_type: "lib", out: "libdeterminism_proof.rlib" }
        { rel: "verus/midx_lookup_spec.rs", crate_type: "", out: "midx_lookup_spec" }
        { rel: "verus/aterm_stream_spec.rs", crate_type: "", out: "aterm_stream_spec" }
    ]

    print $"[proofs] Running Verus --no-cheating --rlimit ($rlimit_str) suite via ($verus_store) \(z3=($z3_store)\)..."
    let total = ($specs | length)
    let proof_ok = (try {
        for idx in 0..<$total {
            let item = ($specs | get $idx)
            let abs_path = ($repo_root | path join $item.rel)
            let src_hash = (open --raw $abs_path | hash sha256)
            let flags_tag = $"($verus_ver)|verus=($verus_store)|z3=($z3_store)|($item.crate_type)|--no-cheating|--rlimit=($rlimit_str)"
            let key = ($"($src_hash)|($flags_tag)" | hash sha256)
            let receipt_path = ($cache_dir | path join $"($key).json")

            if $use_cache and ($receipt_path | path exists) {
                let rec = (try { open $receipt_path } catch { null })
                if (
                    ($rec != null)
                    and (($rec.errors? | default 1) == 0)
                    and (($rec.verified? | default 0) > 0)
                    and (($rec.key? | default "") == $key)
                    and (($rec.source_hash? | default "") == $src_hash)
                    and (($rec.verus_store? | default "") == $verus_store)
                    and (($rec.z3_store? | default "") == $z3_store)
                    and (($rec.rlimit? | default 0) == $VERUS_RLIMIT)
                    and (($rec.no_cheating? | default false) == true)
                ) {
                    print $"  ($idx + 1)/($total) ($item.rel) -> ($rec.summary) [cached]"
                    continue
                }
            }

            print $"  ($idx + 1)/($total) ($item.rel)"
            mut vargs = ["--no-cheating" "--rlimit" $rlimit_str "--triggers-mode" "silent" "-o" ($tmp_proofs | path join $item.out) $abs_path]
            if not ($item.crate_type | is-empty) {
                $vargs = (["--crate-type=lib"] | append $vargs)
            }
            let out_text = (^$verus_bin ...$vargs | str trim)
            print $out_text
            let summary_lines = ($out_text | lines | where { |l| $l | str contains "verification results::" })
            if ($summary_lines | is-empty) {
                error make { msg: $"Verus output missing 'verification results::' summary for ($item.rel)" }
            }
            let summary_line = ($summary_lines | last)
            let parsed = ($summary_line | parse --regex '(?P<verified>\d+)\s+verified,\s+(?P<errors>\d+)\s+errors?')
            if ($parsed | is-empty) {
                error make { msg: $"Failed to parse Verus verification results for ($item.rel): ($summary_line)" }
            }
            let verified_count = ($parsed | get 0.verified | into int)
            let error_count = ($parsed | get 0.errors | into int)
            if ($error_count != 0) or ($verified_count <= 0) {
                error make { msg: $"Verus proof failed for ($item.rel): verified=($verified_count), errors=($error_count)" }
            }
            {
                schema: "mantle.verus-proof-receipt.v2"
                key: $key
                file: $item.rel
                source_hash: $src_hash
                verus_store: $verus_store
                z3_store: $z3_store
                rlimit: $VERUS_RLIMIT
                no_cheating: true
                verified: $verified_count
                errors: $error_count
                summary: $summary_line
            } | to json | save -f $receipt_path
        }
        true
    } catch {|err|
        print -e $"[proofs] ($err.msg)"
        false
    })

    rm -rf $tmp_proofs
    if not $proof_ok {
        error make { msg: "Verus --no-cheating --rlimit 30 formal proof verification failed" }
    }
    print $"[proofs] All ($total)/($total) Verus --no-cheating --rlimit ($rlimit_str) proof modules verified \(0 errors\)."
}

def main [
    --gate                         # Fail non-zero if p50 regresses vs benchmarks/baseline_v3.json
    --repro-gate                   # Run adversarial determinism, ABI soundness, and kernel sandbox gate
    --tcb-ratchet                  # Run monotonic subtractive TCB ratchet gate only
    --max-regression-pct: float = 15.0  # Allowed p50 regression percentage when --gate is set
    --proofs-only                  # Only run the Verus --no-cheating --rlimit 30 formal proofs
    --no-proof-cache               # Force fresh Z3 verification (bypass content-addressed proof cache)
    --skip-proofs                  # Skip Verus proofs and run only build + benchmarks/gate
    --update-baseline              # Overwrite benchmarks/baseline_v3.json with this run's results
    --keep-target                  # Preserve /tmp/mantle-bench-target for faster repeated runs
    --out: string = "/tmp/mantle-bench-latest.json"  # Output path for raw JSON results
] {
    let repo_root = (pwd)
    let suite_script = ($repo_root | path join "benchmarks/run_v3_suite.nu")
    let repro_gate_script = ($repo_root | path join "benchmarks/repro_gate.nu")
    let tcb_ratchet_script = ($repo_root | path join "benchmarks/tcb_ratchet.nu")
    let baseline_file = ($repo_root | path join "benchmarks/baseline_v3.json")

    if not ($suite_script | path exists) {
        error make { msg: $"Must be run from the mantle repository root (missing ($suite_script))" }
    }
    if $repro_gate and (not ($repro_gate_script | path exists)) {
        error make { msg: $"Missing adversarial repro gate script: ($repro_gate_script)" }
    }
    if ($tcb_ratchet or $repro_gate) and (not ($tcb_ratchet_script | path exists)) {
        error make { msg: $"Missing TCB ratchet gate script: ($tcb_ratchet_script)" }
    }

    if $tcb_ratchet or $repro_gate {
        print "[tcb-ratchet] Running monotonic subtractive TCB ratchet gate..."
        ^nu $tcb_ratchet_script $repo_root
        if $tcb_ratchet and (not $repro_gate) and (not $gate) and (not $update_baseline) {
            return
        }
    }

    if not $skip_proofs {
        run-verus-proofs $repo_root (not $no_proof_cache)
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
    let run_v3_suite = (not $repro_gate) or $gate or $update_baseline

    print $"[bench] Building release binaries into ($target_dir)..."
    let run_ok = (try {
        with-env {
            PATH: $full_path
            CARGO_TARGET_DIR: $target_dir
            CARGO_INCREMENTAL: "0"
            TMPDIR: "/tmp"
            RUSTC_WRAPPER: ""
            SNIX_BUILD_SANDBOX_SHELL: "/run/current-system/sw/bin/sh"
        } {
            if $run_v3_suite {
                ^cargo build --release -p mantle -p mantle-fast -p mantle-bench --bin mantle --bin mantle-fast --bin mantle-bench
            } else {
                ^cargo build --release -p mantle -p mantle-fast --bin mantle --bin mantle-fast
            }
        }

        let mantle_bin = ($target_dir | path join "release/mantle")
        let mantle_fast_bin = ($target_dir | path join "release/mantle-fast")

        if $repro_gate {
            print "[repro-gate] Running adversarial determinism, ABI soundness & kernel sandbox gate..."
            with-env { PATH: $full_path, RUSTC_WRAPPER: "" } {
                ^nu $repro_gate_script $mantle_bin $mantle_fast_bin
            }
        }

        if $run_v3_suite {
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
        }
        true
    } catch {|err|
        print -e $"[bench] Failed: ($err.msg)"
        false
    })

    if not $keep_target {
        rm -rf $target_dir
    }

    if not $run_ok {
        error make { msg: "Benchmark / repro-gate suite failed" }
    }

    if $run_v3_suite {
        let final_out = if $update_baseline { $baseline_file } else { $out }
        print $"[bench] Done. Results saved to ($final_out)"
    } else {
        print "[repro-gate] Done. All adversarial proofs PASSED and build artifacts cleaned up."
    }
}
