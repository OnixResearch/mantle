#!/usr/bin/env nu
# Proof Duel #6: Live TCB & Security Scorecard (Mantle vs. Nix)
#
# Runs Mantle's monotonic TCB ratchet (39+ gates) and Nix-elimination ratchet (5 gates),
# counts live `#![forbid(unsafe_code)]` crate roots and `compile_fail` sealed-witness
# doctests across the repository, verifies 0 Nix invocations in `benchmarks/`, and
# writes `proofs/results/duel_6_tcb_security.json` (`mantle.vs-nix-duel.v1`).
#
# Usage:
#   nu proofs/duel_6_tcb_security.nu [--release]

const MIN_FORBID_UNSAFE_CRATE_ROOTS = 59
const EXPECTED_TCB_RATCHET_GATES = 39

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "benchmarks/tcb_ratchet.nu" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname)
    if ($script_repo | path join "benchmarks/tcb_ratchet.nu" | path exists) {
        return $script_repo
    }
    $cwd
}

def main [--release] {
    let _release_mode = $release
    let t0 = (date now)
    let root = (resolve-repo-root)
    let tcb_script = ($root | path join "benchmarks/tcb_ratchet.nu")
    let nix_elim_script = ($root | path join "benchmarks/nix_elimination_ratchet.nu")
    let results_dir = ($root | path join "proofs/results")
    let out_path = ($results_dir | path join "duel_6_tcb_security.json")

    mkdir $results_dir

    # 1. Run monotonic TCB ratchet (39+ gates).
    let tcb_t0 = (date now)
    let tcb_res = (^nu $tcb_script $root | complete)
    let tcb_t1 = (date now)
    let tcb_elapsed_ms = ((($tcb_t1 - $tcb_t0) / 1ms) | math round --precision 3)
    let tcb_pass_lines = (
        $tcb_res.stdout
        | lines
        | where {|l| ($l | str trim) | str starts-with "[PASS]" }
        | length
    )
    let tcb_all_banner = ($tcb_res.stdout =~ 'ALL \d+ MONOTONIC TCB RATCHETS PASSED\.')
    let tcb_ok = (($tcb_res.exit_code == 0) and ($tcb_pass_lines >= $EXPECTED_TCB_RATCHET_GATES) and $tcb_all_banner)

    # 2. Run monotonic Nix-elimination ratchet (5/5 gates, 0 Nix invocations in benchmarks/).
    let nix_t0 = (date now)
    let nix_res = (^nu $nix_elim_script $root --json | complete)
    let nix_t1 = (date now)
    let nix_elapsed_ms = ((($nix_t1 - $nix_t0) / 1ms) | math round --precision 3)
    let nix_parsed = if $nix_res.exit_code == 0 {
        try {
            $nix_res.stdout | from json
        } catch {
            { ok: false, checks_passed: 0, checks_total: 4, total_nix_invocations: -1, checks: [] }
        }
    } else {
        { ok: false, checks_passed: 0, checks_total: 4, total_nix_invocations: -1, checks: [] }
    }
    let nix_ok = (($nix_res.exit_code == 0) and ($nix_parsed.ok? | default false))
    let nix_checks_passed = ($nix_parsed.checks_passed? | default 0)
    let nix_checks_total = ($nix_parsed.checks_total? | default 4)
    let nix_total_invocations = ($nix_parsed.total_nix_invocations? | default (-1))
    let bench_check = (
        $nix_parsed.checks?
        | default []
        | where {|c| ($c.id? | default "") == "benchmarks_nix_invocations" }
    )
    let benchmarks_nix_invocations = if ($bench_check | is-empty) {
        -1
    } else {
        $bench_check | get 0.actual? | default (-1)
    }
    let nix_file_check = (
        $nix_parsed.checks?
        | default []
        | where {|c| ($c.id? | default "") == "nix_file_count" }
    )
    let repo_nix_file_count = if ($nix_file_check | is-empty) {
        -1
    } else {
        $nix_file_check | get 0.actual? | default (-1)
    }

    # 3. Count `#![forbid(unsafe_code)]` crate roots (matching Gate 25) and total files.
    let crate_root_files = (
        (glob ($root | path join "crates/*/src/lib.rs"))
        | append (glob ($root | path join "crates/*/src/main.rs"))
        | sort
    )
    let forbid_crate_roots = (
        $crate_root_files
        | where {|f| (open --raw $f | str contains "#![forbid(unsafe_code)]") }
        | length
    )

    let all_rs_files = (
        (glob ($root | path join "crates/**/*.rs") --exclude ["**/target/**"])
        | append (glob ($root | path join "src/**/*.rs") --exclude ["**/target/**"])
        | sort
    )
    let forbid_total_files = (
        $all_rs_files
        | where {|f| (open --raw $f | str contains "#![forbid(unsafe_code)]") }
        | length
    )

    # 4. Count `compile_fail` witness doctest blocks across crates/ and src/.
    let compile_fail_per_file = (
        $all_rs_files
        | each {|f|
            open --raw $f
            | lines
            | where {|l| $l =~ '```.*compile_fail' }
            | length
        }
    )
    let compile_fail_blocks = ($compile_fail_per_file | math sum)
    let compile_fail_files = ($compile_fail_per_file | where {|n| $n > 0 } | length)

    let passed = (
        $tcb_ok
        and $nix_ok
        and ($nix_total_invocations == 0)
        and ($benchmarks_nix_invocations == 0)
        and ($forbid_crate_roots >= $MIN_FORBID_UNSAFE_CRATE_ROOTS)
        and ($compile_fail_blocks > 0)
    )

    let t1 = (date now)
    let total_elapsed_ms = ((($t1 - $t0) / 1ms) | math round --precision 3)

    let gate25_line = (
        $tcb_res.stdout
        | lines
        | where {|l| $l | str contains "[PASS] Gate 25:" }
        | get -o 0
        | default ""
        | str trim
    )
    let gate25_unsafe = (
        if ($gate25_line | str contains "crates/*/src/") {
            $gate25_line | split row ", " | last | str trim
        } else {
            "crates/*/src/ unsafe ceiling enforced"
        }
    )
    let summary = $"Qualitative TCB scorecard \(Nix=0 Rust #![forbid\(unsafe_code\)] crates\): ($forbid_crate_roots) #![forbid\(unsafe_code\)] crate roots \(($forbid_total_files) files; Gate 25 remaining unsafe sites: ($gate25_unsafe)\), ($compile_fail_blocks) compile_fail witness doctests across ($compile_fail_files) files, ($tcb_pass_lines)/($EXPECTED_TCB_RATCHET_GATES) TCB ratchets PASS, ($nix_checks_passed)/($nix_checks_total) Nix-elimination ratchets PASS, ($benchmarks_nix_invocations) Nix benchmark invocations."

    let receipt = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_6_tcb_security",
        title: "Live TCB & Security Scorecard",
        passed: $passed,
        nix_metric_label: "Nix C++ daemon crates enforcing compile-time #![forbid(unsafe_code)]",
        nix_value: 0,
        mantle_metric_label: $"Mantle Rust crate roots enforcing #![forbid\(unsafe_code\)] \(($tcb_pass_lines)/($EXPECTED_TCB_RATCHET_GATES) TCB ratchets, 0 Nix bench calls\)",
        mantle_value: $forbid_crate_roots,
        unit: "forbid_unsafe_crates",
        higher_is_better: true,
        improvement_factor: ($forbid_crate_roots * 1.0),
        summary: $summary,
        reproduce_cmd: "nu proofs/duel_6_tcb_security.nu",
        details: {
            tcb_ratchet_passed: $tcb_ok,
            tcb_ratchet_gates_passed: $tcb_pass_lines,
            tcb_ratchet_gates_expected: $EXPECTED_TCB_RATCHET_GATES,
            tcb_ratchet_elapsed_ms: $tcb_elapsed_ms,
            nix_elimination_passed: $nix_ok,
            nix_elimination_checks_passed: $nix_checks_passed,
            nix_elimination_checks_total: $nix_checks_total,
            nix_elimination_elapsed_ms: $nix_elapsed_ms,
            repo_nix_file_count: $repo_nix_file_count,
            benchmarks_nix_invocations: $benchmarks_nix_invocations,
            total_nix_invocations: $nix_total_invocations,
            forbid_unsafe_crate_roots: $forbid_crate_roots,
            forbid_unsafe_crate_roots_floor: $MIN_FORBID_UNSAFE_CRATE_ROOTS,
            forbid_unsafe_total_files: $forbid_total_files,
            compile_fail_witness_doctests: $compile_fail_blocks,
            compile_fail_witness_files: $compile_fail_files,
            total_elapsed_ms: $total_elapsed_ms,
        },
    }

    $receipt | to json --indent 2 | save --force $out_path

    let tag = if $passed { "PASS" } else { "FAIL" }
    print $"[duel_6_tcb_security] ($tag) -> ($out_path)"
    print $"  ($summary)"

    if not $passed {
        if not $tcb_ok {
            print $"  [ERR] tcb_ratchet.nu failed \(exit=($tcb_res.exit_code)\): ($tcb_res.stderr | str trim)"
        }
        if not $nix_ok {
            print $"  [ERR] nix_elimination_ratchet.nu failed \(exit=($nix_res.exit_code)\): ($nix_res.stderr | str trim)"
        }
        exit 1
    }
}
