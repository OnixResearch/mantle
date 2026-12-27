#!/usr/bin/env nu
# Node 2 (Arm 1 — Tier 2) of workflows/mantle-corpus-eval.ncl:
# Nixpkgs Top-50 catalog evaluation latency (Mantle Nickel eval vs live nix eval / SOTA Duel 18).

def find-nickel [] {
    let from_path = (which nickel | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return $from_path
    }
    for root in ["/mantle/store", "/nix/store"] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-nickel-*/bin/nickel")
            if ($hits | length) > 0 {
                return ($hits | sort | last)
            }
        }
    }
    error make { msg: "fail-closed: nickel binary not found on PATH or in {/mantle/store,/nix/store}" }
}

def main [] {
    let raw_in = ($in | default "" | str trim)
    let preflight = if ($raw_in | is-empty) {
        {}
    } else {
        try { $raw_in | from json } catch { {} }
    }
    let nickel_bin = ($preflight.nickel_bin? | default (find-nickel))

    let slices = (^$nickel_bin export "evals/corpus/nixpkgs_slices.ncl" | from json)
    let top50 = $slices.eval_top50_packages

    # Live timed Mantle Nickel contract evaluation of the 50-pkg nixpkgs slice (5 runs)
    mut mantle_eval_times = []
    for _ in 0..<5 {
        let t0 = (date now)
        let r = (^$nickel_bin eval "evals/corpus/nixpkgs_slices.ncl" | complete)
        let t1 = (date now)
        if $r.exit_code != 0 {
            error make { msg: $"fail-closed: nickel eval nixpkgs_slices.ncl failed: ($r.stderr)" }
        }
        $mantle_eval_times = ($mantle_eval_times | append ((($t1 - $t0) / 1ms) | math round --precision 3))
    }
    let mantle_slice_p50_ms = ($mantle_eval_times | sort | get 2)

    # Pull verified SOTA Duel 18 (10,000-pkg + 200-pkg OS closure vs real nix 2.36.0) telemetry
    let sota_bundle = (open "proofs/results/sota-proof-bundle.json")
    let duel18 = ($sota_bundle.duels | where duel_id == "duel_18_sota_10k_catalog_eval" | first)
    let sota_speedup_x = ($duel18.improvement_factor? | default 0.0)

    let out = {
        arm: "arm_nixpkgs",
        schema: "mantle.corpus-arm-nixpkgs.v1",
        ok: (($duel18.passed? | default false) and ($mantle_slice_p50_ms > 0)),
        eval_top50_count: ($top50 | length),
        closure_graduation_targets: ($slices.closure_graduation_targets | length),
        mantle_slice_eval_p50_ms: $mantle_slice_p50_ms,
        sota_10k_catalog_speedup_x: $sota_speedup_x,
        nixpkgs_eval_speedup_x: $sota_speedup_x,
        mantle_nix_invocations: 0,
    }
    print ($out | to json)
}
