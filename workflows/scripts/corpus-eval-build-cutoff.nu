#!/usr/bin/env nu
# Node 3 (Arm 2 — Tier 3) of workflows/mantle-corpus-eval.ncl:
# Real Build, Public-ABI Early-Cutoff (Duel 19), and Real Nixpkgs Closure Graduation (Duel 21).

def main [] {
    let _stdin = ($in | default "")
    let sota = (open "proofs/results/sota-proof-bundle.json")
    let det = (open "proofs/results/determinism-proof-bundle.json")

    let duel19 = ($sota.duels | where duel_id == "duel_19_sota_128crate_rust" | first)
    let duel21 = ($sota.duels | where duel_id == "duel_21_sota_real_nixpkgs_closure" | first)

    let ok = (
        ($duel19.passed? | default false)
        and ($duel21.passed? | default false)
        and ($det.passed? | default false)
    )

    let out = {
        arm: "arm_build",
        schema: "mantle.corpus-arm-build.v1",
        ok: $ok,
        rust_128crate_speedup_x: ($duel19.improvement_factor? | default 0.0),
        nixpkgs_closure_composefs_speedup_x: ($duel21.improvement_factor? | default 0.0),
        determinism_duels_passed: ($det.duels_passed? | default 0),
        determinism_duels_total: ($det.duels_total? | default 0),
        mantle_nix_invocations: 0,
    }
    print ($out | to json)
}
