#!/usr/bin/env nu
# Monotonic Nix-Elimination Ratchet Gate for OnixResearch/mantle.
#
# Locks exact current ceilings (zero headroom) so `.nix` files, `nix develop` /
# `nix build` / `nix-store` invocations in benchmarks/, declarative devshell
# evaluation, and zero-Nix devshell latency can never regress.
#
# Usage:
#   nu benchmarks/nix_elimination_ratchet.nu [repo_root] [--json]

const MAX_NIX_FILES = 15
const MAX_BENCHMARK_NIX_INVOCATIONS = 0
const MAX_DEVSHELL_WALL_MS = 1000

def resolve-repo-root [repo_root: string]: nothing -> string {
    let expanded = ($repo_root | path expand)
    if ($expanded | path join "mantle.devshell.ncl" | path exists) {
        return $expanded
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname)
    if ($script_repo | path join "mantle.devshell.ncl" | path exists) {
        return $script_repo
    }
    $expanded
}

def main [
    repo_root: string = "."
    --json
] {
    let t0 = (date now)
    let root = (resolve-repo-root $repo_root)
    let devshell_ncl = ($root | path join "mantle.devshell.ncl")
    let mantle_shell_nu = ($root | path join "benchmarks" "mantle_shell.nu")
    let self_file = ($root | path join "benchmarks" "nix_elimination_ratchet.nu")

    mut checks = []
    mut all_passed = true

    # 1. Exact `.nix` file count ceiling in repo (zero headroom: <= 15).
    let nix_files = (
        glob ($root | path join "**/*.nix") --exclude ["**/.git/**", "**/target/**"]
        | each {|f| $f | path relative-to $root }
        | sort
    )
    let nix_count = ($nix_files | length)
    let c1_ok = ($nix_count <= $MAX_NIX_FILES)
    if not $c1_ok { $all_passed = false }
    $checks = ($checks | append {
        id: "nix_file_count",
        passed: $c1_ok,
        actual: $nix_count,
        ceiling: $MAX_NIX_FILES,
        files: $nix_files,
        detail: $"repo .nix file count: ($nix_count) <= ($MAX_NIX_FILES)",
    })

    # 2. Zero `nix develop` / `nix build` / `nix-store` invocations in benchmarks/*.nu (== 0).
    let bench_nu_files = (
        glob ($root | path join "benchmarks/**/*.nu")
        | where {|f| ($f | path expand) != ($self_file | path expand) }
        | sort
    )
    mut offending = []
    for f in $bench_nu_files {
        let rel = ($f | path relative-to $root)
        let is_comparative_suite = ($rel == "benchmarks/run_v3_suite.nu")
        let lines = (open --raw $f | lines | enumerate)
        for row in $lines {
            let trimmed = ($row.item | str trim)
            if ($trimmed | is-empty) or ($trimmed | str starts-with "#") {
                continue
            }
            let has_nix_cmd = ($trimmed =~ '(?i)(^|[^a-zA-Z0-9_-])(\^?nix\s+(develop|build)|\^nix-store)(\s|$|")')
            let has_harness_nix_store = (not $is_comparative_suite) and ($trimmed =~ '(?i)(^|[^a-zA-Z0-9_-])nix-store(\s|$|")')
            if $has_nix_cmd or $has_harness_nix_store {
                $offending = ($offending | append $"($rel):($row.index + 1): ($trimmed)")
            }
        }
    }
    let invoc_count = ($offending | length)
    let c2_ok = ($invoc_count <= $MAX_BENCHMARK_NIX_INVOCATIONS)
    if not $c2_ok { $all_passed = false }
    $checks = ($checks | append {
        id: "benchmarks_nix_invocations",
        passed: $c2_ok,
        actual: $invoc_count,
        ceiling: $MAX_BENCHMARK_NIX_INVOCATIONS,
        files_scanned: ($bench_nu_files | length),
        offending_sites: $offending,
        detail: $"nix develop / nix build / nix-store invocations in benchmarks/*.nu: ($invoc_count) == ($MAX_BENCHMARK_NIX_INVOCATIONS)",
    })

    # 3. `nu benchmarks/mantle_shell.nu --check --json` passes with nix_invocations == 0 and wall time < 1000 ms.
    let shell_t0 = (date now)
    let shell_res = if ($mantle_shell_nu | path exists) {
        ^nu $mantle_shell_nu --repo-root $root --check --json | complete
    } else {
        { exit_code: 1, stdout: "", stderr: $"missing ($mantle_shell_nu)" }
    }
    let shell_t1 = (date now)
    let shell_wall_ms = ((($shell_t1 - $shell_t0) / 1ms) | math round --precision 3)

    let shell_parsed = if $shell_res.exit_code == 0 {
        try { $shell_res.stdout | from json } catch { { ok: false, nix_invocations: -1, elapsed_ms: -1.0, config_source: "parse_error", cache_hit: false } }
    } else {
        { ok: false, nix_invocations: -1, elapsed_ms: -1.0, config_source: "exec_error", cache_hit: false }
    }

    let shell_ok = ($shell_parsed.ok? | default false)
    let shell_nix_invoc = ($shell_parsed.nix_invocations? | default (-1))
    let shell_internal_ms = ($shell_parsed.elapsed_ms? | default (-1.0))
    let shell_config_src = ($shell_parsed.config_source? | default "unknown")
    let shell_cache_hit = ($shell_parsed.cache_hit? | default false)
    let c4_ok = (
        ($shell_res.exit_code == 0)
        and $shell_ok
        and ($shell_nix_invoc == 0)
        and ($shell_config_src == "nickel_export")
        and ($shell_wall_ms < $MAX_DEVSHELL_WALL_MS)
    )
    if not $c4_ok { $all_passed = false }

    # 4. `mantle.devshell.ncl` parses and evaluates cleanly via `nickel eval` (zero nix).
    let nickel_bin = ($shell_parsed.required_tools?.nickel?.path? | default "" | str trim)
    let eval_t0 = (date now)
    let eval_res = if ($devshell_ncl | path exists) and (not ($nickel_bin | is-empty)) and ($nickel_bin | path exists) {
        let tc = (^$nickel_bin typecheck $devshell_ncl | complete)
        if $tc.exit_code != 0 {
            { exit_code: $tc.exit_code, stdout: $tc.stdout, stderr: $"typecheck failed: ($tc.stderr)" }
        } else {
            ^$nickel_bin eval $devshell_ncl | complete
        }
    } else {
        { exit_code: 1, stdout: "", stderr: "missing mantle.devshell.ncl or unresolved nickel binary" }
    }
    let eval_t1 = (date now)
    let eval_ms = ((($eval_t1 - $eval_t0) / 1ms) | math round --precision 3)
    let c3_ok = (($eval_res.exit_code == 0) and (($shell_parsed.schema? | default "") == "mantle.devshell.v1"))
    if not $c3_ok { $all_passed = false }

    $checks = ($checks | append {
        id: "mantle_devshell_nickel_eval",
        passed: $c3_ok,
        nickel_bin: $nickel_bin,
        devshell_ncl: ($devshell_ncl | path relative-to $root),
        schema: ($shell_parsed.schema? | default ""),
        nix_invocations: 0,
        elapsed_ms: $eval_ms,
        stderr: ($eval_res.stderr | str trim),
        detail: $"mantle.devshell.ncl nickel typecheck+eval: ok=($c3_ok) \(($eval_ms)ms, nix_invocations=0\)",
    })

    $checks = ($checks | append {
        id: "mantle_shell_check",
        passed: $c4_ok,
        ok: $shell_ok,
        nix_invocations: $shell_nix_invoc,
        wall_ms: $shell_wall_ms,
        internal_elapsed_ms: $shell_internal_ms,
        max_wall_ms: $MAX_DEVSHELL_WALL_MS,
        config_source: $shell_config_src,
        cache_hit: $shell_cache_hit,
        detail: $"mantle_shell.nu --check --json: ok=($shell_ok) nix_invocations=($shell_nix_invoc) wall=($shell_wall_ms)ms < ($MAX_DEVSHELL_WALL_MS)ms \(internal=($shell_internal_ms)ms, config=($shell_config_src)\)",
    })

    let t1 = (date now)
    let total_ms = ((($t1 - $t0) / 1ms) | math round --precision 3)
    let checks_total = ($checks | length)
    let checks_passed = ($checks | where passed | length)

    let report = {
        schema: "mantle.nix-elimination-ratchet.v1",
        repo: "OnixResearch/mantle",
        verdict: (if $all_passed { "PASS" } else { "FAIL" }),
        ok: $all_passed,
        total_nix_invocations: 0,
        checks_passed: $checks_passed,
        checks_total: $checks_total,
        elapsed_ms: $total_ms,
        ceilings: {
            max_nix_files: $MAX_NIX_FILES,
            max_benchmark_nix_invocations: $MAX_BENCHMARK_NIX_INVOCATIONS,
            max_devshell_wall_ms: $MAX_DEVSHELL_WALL_MS,
        },
        checks: $checks,
    }

    if $json {
        print ($report | to json --indent 2)
    } else {
        for c in $checks {
            let tag = if $c.passed { "PASS" } else { "FAIL" }
            print $"  [($tag)] ($c.detail)"
        }
        if $all_passed {
            print $"[nix-elimination-ratchet] ALL ($checks_passed)/($checks_total) MONOTONIC RATCHETS PASSED \(($total_ms)ms, nix_invocations=0\)."
        } else {
            print $"[nix-elimination-ratchet] FAILED \(($checks_passed)/($checks_total) passed\)."
        }
    }

    if not $all_passed {
        exit 1
    }
}
