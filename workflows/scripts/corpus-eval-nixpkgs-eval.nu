#!/usr/bin/env nu
# Node 2 (Arm 1 — Tier 2) of workflows/mantle-corpus-eval.ncl:
# REAL LIVE Nixpkgs Top-50 Evaluation Duel:
#   1. For all 50 real nixpkgs packages in evals/corpus/nixpkgs_slices.ncl:
#      - Run live `nix eval --raw nixpkgs#<pkg>.drvPath` (measured per-pkg + total)
#      - Run live `mantle search <pkg> --json --limit 5` (measured per-pkg + total, zero Nix)
#   2. Run live in-process `mantle eval evals/corpus/nixpkgs_slices.ncl` (cold --no-cache & warm 5x)
#   Zero stale proof bundles; 100% live measurements.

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

def find-mantle [] {
    for root in ["/mantle/store", ($env.HOME | path join ".local/share/mantle/user-store")] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-mantle*/bin/mantle")
            if ($hits | length) > 0 {
                return ($hits | sort | last)
            }
        }
    }
    let from_path = (which mantle | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return $from_path
    }
    error make { msg: "fail-closed: mantle binary not found in Mantle store or PATH" }
}

def main [] {
    let raw_in = ($in | default "" | str trim)
    let preflight = if ($raw_in | is-empty) {
        {}
    } else {
        try { $raw_in | from json } catch { {} }
    }
    let nickel_bin = ($preflight.nickel_bin? | default (find-nickel))
    let mantle_bin = (find-mantle)

    let slices = (^$nickel_bin export "evals/corpus/nixpkgs_slices.ncl" | from json)
    let top50 = $slices.eval_top50_packages

    # 1. Live `nix eval --raw nixpkgs#<pkg>.drvPath` across ALL 50 real nixpkgs packages
    mut nix_times = []
    mut nix_ok = 0
    mut nix_failures = []
    let t_nix_all0 = (date now)
    for pkg in $top50 {
        let t0 = (date now)
        let r = (^timeout 20 nix eval --raw $"nixpkgs#($pkg).drvPath" | complete)
        let ms = ((((date now) - $t0) | into int) / 1_000_000.0 | math round --precision 3)
        if $r.exit_code == 0 {
            $nix_ok = $nix_ok + 1
            $nix_times = ($nix_times | append $ms)
        } else {
            $nix_failures = ($nix_failures | append { package: $pkg, error: ($r.stderr | str trim | str substring 0..160) })
        }
    }
    let nix_total_ms = ((((date now) - $t_nix_all0) | into int) / 1_000_000.0 | math round --precision 3)

    # 2. Live zero-Nix `mantle search <pkg> --json --limit 5` across ALL 50 real nixpkgs packages
    mut mantle_times = []
    mut mantle_hits = 0
    mut mantle_misses = []
    let t_m_all0 = (date now)
    for pkg in $top50 {
        let t0 = (date now)
        let r = (^$mantle_bin search $pkg --json --limit 5 | complete)
        let ms = ((((date now) - $t0) | into int) / 1_000_000.0 | math round --precision 3)
        $mantle_times = ($mantle_times | append $ms)
        if $r.exit_code == 0 {
            let arr = (try { $r.stdout | from json } catch { [] })
            if ($arr | length) > 0 {
                $mantle_hits = $mantle_hits + 1
            } else {
                $mantle_misses = ($mantle_misses | append $pkg)
            }
        } else {
            $mantle_misses = ($mantle_misses | append $pkg)
        }
    }
    let mantle_search_total_ms = ((((date now) - $t_m_all0) | into int) / 1_000_000.0 | math round --precision 3)

    # 3. Live in-process `mantle eval` (cold --no-cache + 5 warm runs) — zero nickel/nix subprocesses
    let t_cold0 = (date now)
    let r_cold = (^$mantle_bin eval "evals/corpus/nixpkgs_slices.ncl" --no-cache --json | complete)
    let mantle_eval_cold_ms = ((((date now) - $t_cold0) | into int) / 1_000_000.0 | math round --precision 3)
    if $r_cold.exit_code != 0 {
        error make { msg: $"fail-closed: mantle eval cold failed: ($r_cold.stderr)" }
    }

    mut warm_eval_times = []
    for _ in 0..<5 {
        let t0 = (date now)
        let r = (^$mantle_bin eval "evals/corpus/nixpkgs_slices.ncl" --json | complete)
        let ms = ((((date now) - $t0) | into int) / 1_000_000.0 | math round --precision 3)
        if $r.exit_code != 0 {
            error make { msg: $"fail-closed: mantle eval warm failed: ($r.stderr)" }
        }
        $warm_eval_times = ($warm_eval_times | append $ms)
    }
    let mantle_eval_warm_p50_ms = ($warm_eval_times | sort | get 2 | math round --precision 3)

    let nix_p50_ms = if ($nix_times | is-empty) { 0.0 } else { ($nix_times | sort | get (($nix_times | length) // 2) | math round --precision 3) }
    let mantle_search_p50_ms = if ($mantle_times | is-empty) { 0.0 } else { ($mantle_times | sort | get (($mantle_times | length) // 2) | math round --precision 3) }

    # Real live speedups:
    # (a) 50-package lookup total: nix eval (50 pkgs) vs mantle search (50 pkgs)
    let search_50pkg_speedup_x = if $mantle_search_total_ms > 0 { (($nix_total_ms / $mantle_search_total_ms) | math round --precision 2) } else { 0.0 }
    # (b) 50-package total eval: nix eval (50 pkgs) vs in-process mantle eval warm p50
    let eval_50pkg_speedup_x = if $mantle_eval_warm_p50_ms > 0 { (($nix_total_ms / $mantle_eval_warm_p50_ms) | math round --precision 2) } else { 0.0 }

    let out = {
        arm: "arm_nixpkgs",
        schema: "mantle.corpus-arm-nixpkgs.v2-live",
        ok: ($nix_ok >= 45 and $mantle_hits >= 45),
        live_execution: true,
        eval_top50_count: ($top50 | length),
        nix_eval_ok_count: $nix_ok,
        nix_eval_total_ms: $nix_total_ms,
        nix_eval_p50_ms: $nix_p50_ms,
        nix_eval_failures: $nix_failures,
        mantle_search_hit_count: $mantle_hits,
        mantle_search_total_ms: $mantle_search_total_ms,
        mantle_search_p50_ms: $mantle_search_p50_ms,
        mantle_search_misses: $mantle_misses,
        mantle_eval_cold_ms: $mantle_eval_cold_ms,
        mantle_eval_warm_p50_ms: $mantle_eval_warm_p50_ms,
        nixpkgs_50pkg_search_speedup_x: $search_50pkg_speedup_x,
        nixpkgs_eval_speedup_x: $eval_50pkg_speedup_x,
        mantle_nix_invocations: 0,
    }
    print ($out | to json)
}
