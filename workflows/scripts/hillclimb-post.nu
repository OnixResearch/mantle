# Node 3 of workflows/mantle-hillclimb.ncl:
# Trusted post-gate: BLAKE3 trusted-tools integrity, hypothesis validation, BASE_COMMIT diff audit,
# trusted `mantle-100x-verify` execution, and strict Pareto benchmark ratchet comparison.
# Pure Nushell (zero Python, zero POSIX).

def resolve_run_dir [stdin_text: string] {
    let matches = (
        $stdin_text
        | parse -r 'RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) != 1 {
        error make { msg: $"fail-closed: expected exactly 1 unique RUN_DIR on stdin, got ($matches | to json -r)" }
    }
    $matches | first
}

def verify_trusted_blake3 [root: string, expected: string] {
    cd $root
    let files = (
        glob "workflows/*.ncl"
        | append (glob "workflows/scripts/*.nu")
        | append (glob "benchmarks/mantle-100x/*.ncl")
        | append (glob "benchmarks/mantle-100x/*.nu")
        | uniq
        | sort
    )
    if ($files | is-empty) { return false }
    let lines = ($files | each {|f|
        let h = (^b3sum --no-names $f | complete)
        if $h.exit_code != 0 { "" } else { $"($h.stdout | str trim)  ($f)" }
    })
    if ($lines | any {|l| $l | is-empty }) { return false }
    let agg = (($lines | str join "\n") | ^b3sum --no-names - | complete)
    ($agg.exit_code == 0) and (($agg.stdout | str trim) == $expected)
}

def validate_hypothesis [hyp_path: string] {
    if not ($hyp_path | path exists) {
        return { ok: false, text: "", reason: "missing hypothesis.txt" }
    }
    let raw = (open --raw $hyp_path)
    let lines = ($raw | lines | where {|l| not ($l | str trim | is-empty) })
    if ($lines | length) != 1 {
        return { ok: false, text: "", reason: "hypothesis.txt must contain exactly 1 non-empty line" }
    }
    let text = ($lines | first | str trim)
    let len = ($text | str length)
    if ($len < 1) or ($len > 240) or ($text | str contains "\t") {
        return { ok: false, text: $text, reason: $"hypothesis length ($len) out of 1..240 or contains tab" }
    }
    { ok: true, text: $text, reason: "ok" }
}

def compare_pareto [before: record, after: record] {
    # Compare mantle.100x-benchmark-report.v1 axes strictly:
    # lower-is-better: builds.max_eval_ms, builds.total_cold_build_ms, builds.total_warm_build_ms, vein.seam_matches
    # higher-is-better: builds.warm_speedup_ratio, differential.parity_pass_rate
    let axes = [
        { name: "max_eval_ms", before: ($before.builds?.max_eval_ms?), after: ($after.builds?.max_eval_ms?), dir: "lower" }
        { name: "total_cold_build_ms", before: ($before.builds?.total_cold_build_ms?), after: ($after.builds?.total_cold_build_ms?), dir: "lower" }
        { name: "total_warm_build_ms", before: ($before.builds?.total_warm_build_ms?), after: ($after.builds?.total_warm_build_ms?), dir: "lower" }
        { name: "warm_speedup_ratio", before: ($before.builds?.warm_speedup_ratio?), after: ($after.builds?.warm_speedup_ratio?), dir: "higher" }
        { name: "parity_pass_rate", before: ($before.differential?.parity_pass_rate?), after: ($after.differential?.parity_pass_rate?), dir: "higher" }
        { name: "vein_seam_matches", before: ($before.vein?.seam_matches?), after: ($after.vein?.seam_matches?), dir: "lower" }
    ]
    let valid = ($axes | where {|a| ($a.before != null) and ($a.after != null) } | each {|a|
        { name: $a.name, before: ($a.before | into float), after: ($a.after | into float), dir: $a.dir }
    })

    if ($valid | is-empty) {
        return { improved: false, regressed: true, summary: "no_comparable_metrics" }
    }
    let regressed = ($valid | any {|m|
        if $m.dir == "lower" { $m.after > $m.before } else { $m.after < $m.before }
    })
    let improved = ($valid | any {|m|
        if $m.dir == "lower" { $m.after < $m.before } else { $m.after > $m.before }
    })
    let summary = (
        $valid
        | each {|m| $"($m.name):($m.before)->($m.after)" }
        | str join ","
    )
    { improved: $improved, regressed: $regressed, summary: $summary }
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let wt = $meta.worktree_path

    let tools_ok = (verify_trusted_blake3 $wt $meta.trusted_tools_blake3)
    let hyp = (validate_hypothesis ($run_dir | path join "hypothesis.txt"))

    let head_res = (do { cd $wt; ^git rev-parse HEAD | complete })
    let head_ok = (($head_res.exit_code == 0) and (($head_res.stdout | str trim) == $meta.base_commit))

    # Extract trusted diff and verify no forbidden files or .py/.sh files were touched.
    let diff_res = (do { cd $wt; ^git diff $meta.base_commit | complete })
    let patch_path = ($run_dir | path join "candidate.patch")
    $diff_res.stdout | save --force $patch_path

    let changed_files = (
        do { cd $wt; ^git status --porcelain | complete }
        | get stdout
        | lines
        | where {|l| not ($l | str trim | is-empty) }
        | each {|l| ($l | str substring 3.. | str trim) }
    )
    let forbidden_touched = ($changed_files | where {|p|
        ($p | str starts-with "benchmarks/mantle-100x/")
        or ($p | str starts-with "workflows/")
        or ($p | str starts-with "vendor/")
        or ($p | str starts-with "vendor-deps/")
        or ($p == "flake.lock")
        or ($p | str ends-with ".py")
        or ($p | str ends-with ".sh")
    })
    let diff_nonempty = not ($diff_res.stdout | str trim | is-empty)
    let paths_ok = ($forbidden_touched | is-empty) and $diff_nonempty

    # Run trusted `mantle-100x-verify` inside the candidate worktree via Lattice CLI.
    let lattice_bin = ($env.LATTICE_BIN? | default "/home/brittonr/.local/bin/lattice")
    let verify_run_dir = ($run_dir | path join "verify-100x")
    let verify_res = if ($tools_ok and $hyp.ok and $head_ok and $paths_ok) {
        with-env { MANTLE_REPO_ROOT: $wt, MANTLE_VERIFY_RUN_DIR: $verify_run_dir } {
            cd $wt
            ^$lattice_bin run --allow-local-effects mantle-100x-verify | complete
        }
    } else {
        { exit_code: 1, stdout: "", stderr: "skipped verify due to pre-check failure" }
    }
    let verify_ok = ($verify_res.exit_code == 0) and ($verify_res.stdout | str contains "MANTLE_100X_VERDICT=PASS")

    # Capture post-candidate benchmark report and compare Pareto frontier against baseline.
    let after_path = ($run_dir | path join "after.json")
    let bench_res = if $verify_ok {
        do { cd $wt; ^nu ($wt | path join "benchmarks" "mantle-100x" "run.nu") --out $after_path | complete }
    } else {
        { exit_code: 1, stdout: "", stderr: "skipped benchmark compare because verify failed" }
    }

    let before_json = (try { open ($run_dir | path join "baseline.json") } catch { {} })
    let after_json = if ($after_path | path exists) { (try { open $after_path } catch { {} }) } else { {} }
    let after_pass = (($after_json.verdict? | default "") == "PASS")
    let pareto = (compare_pareto $before_json $after_json)

    let gate_ok = (
        $tools_ok
        and $hyp.ok
        and $head_ok
        and $paths_ok
        and $verify_ok
        and ($bench_res.exit_code == 0)
        and $after_pass
        and $pareto.improved
        and (not $pareto.regressed)
    )
    let reason = if not $tools_ok {
        "trusted_tools_blake3_mismatch"
    } else if not $hyp.ok {
        $"invalid_hypothesis:($hyp.reason)"
    } else if not $head_ok {
        "worktree_head_moved_off_base_commit"
    } else if not $paths_ok {
        if not $diff_nonempty { "empty_diff" } else { $"forbidden_paths:($forbidden_touched | str join ',')" }
    } else if not $verify_ok {
        "mantle_100x_verify_failed"
    } else if not $after_pass {
        "benchmark_ratchet_failed"
    } else if $pareto.regressed {
        "pareto_regression_detected"
    } else if not $pareto.improved {
        "no_strict_pareto_improvement"
    } else {
        "pareto_improved_and_verified"
    }

    {
        schema: "mantle.hillclimb.post-gate.v1"
        run_id: $meta.run_id
        base_commit: $meta.base_commit
        hypothesis: $hyp.text
        trusted_tools_ok: $tools_ok
        head_ok: $head_ok
        paths_ok: $paths_ok
        verify_100x_ok: $verify_ok
        benchmark_after_pass: $after_pass
        pareto_improved: $pareto.improved
        pareto_regressed: $pareto.regressed
        pareto_summary: $pareto.summary
        patch_path: $patch_path
        ok: $gate_ok
        reason: $reason
    } | to json | save --force ($run_dir | path join "post-gate.json")

    print $"RUN_DIR=($run_dir)"
    print $"HILLCLIMB_GATE=(if $gate_ok { 'PASS' } else { 'FAIL' })"
    print $"HILLCLIMB_REASON=($reason)"
}
