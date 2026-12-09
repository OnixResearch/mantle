# Node 3 (Arm 2) of workflows/mantle-100x-verify.ncl:
# Trusted benchmark cohort (`nu benchmarks/mantle-100x/run.nu`) + crunch-rust-cache ratchet verification.
# Pure Nushell (zero Python, zero POSIX).

def resolve_candidate_commit [] {
    let jj_res = (^jj log -r "@" -n 1 --no-graph -T "commit_id" | complete)
    if ($jj_res.exit_code == 0) and (not ($jj_res.stdout | str trim | is-empty)) {
        return ($jj_res.stdout | str trim)
    }
    let git_res = (^git rev-parse HEAD | complete)
    if ($git_res.exit_code == 0) and (not ($git_res.stdout | str trim | is-empty)) {
        return ($git_res.stdout | str trim)
    }
    ""
}

def resolve_ctx [stdin_text: string] {
    let matches = (
        $stdin_text
        | parse -r 'MANTLE_VERIFY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) != 1 {
        error make { msg: $"fail-closed: expected exactly 1 MANTLE_VERIFY_RUN_DIR on stdin, got ($matches | to json -r)" }
    }
    let run_dir = ($matches | first)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let live = (resolve_candidate_commit)
    if ($live | is-empty) or ($live != $meta.candidate_commit) {
        error make { msg: $"fail-closed: live commit ($live) != bound candidate ($meta.candidate_commit)" }
    }
    { run_dir: $run_dir, meta: $meta }
}

def main [] {
    let stdin_text = ($in | default "")
    let ctx = (resolve_ctx $stdin_text)
    cd $ctx.meta.repo_root

    let bench_script = ($ctx.meta.repo_root | path join "benchmarks" "mantle-100x" "run.nu")
    let bench_report_path = ($ctx.run_dir | path join "mantle-100x-bench.json")
    let bench_res = if ($bench_script | path exists) {
        ^nu $bench_script --out $bench_report_path | complete
    } else {
        { exit_code: 1, stdout: "", stderr: $"fail-closed: missing trusted benchmark runner ($bench_script)" }
    }

    let cache_res = (
        ^cargo test --locked -p crunch-rust-cache-core -p crunch-rust-cache -- --test-threads 1
        | complete
    )

    let report_exists = ($bench_report_path | path exists)
    let report = if $report_exists { (try { open $bench_report_path } catch { {} }) } else { {} }
    let report_schema = ($report.schema? | default "")
    let report_verdict = ($report.verdict? | default "")
    let file_b3 = if $report_exists {
        let h = (^b3sum --no-names $bench_report_path | complete)
        if $h.exit_code == 0 { ($h.stdout | str trim) } else { "" }
    } else {
        ""
    }
    let report_digest = ($report.report_digest? | default "")
    let trusted_tools_digest = ($report.trusted_tools?.trusted_tools_digest? | default "")

    let ok = (
        ($bench_res.exit_code == 0)
        and ($cache_res.exit_code == 0)
        and $report_exists
        and ($report_schema == "mantle.100x-benchmark-report.v1")
        and ($report_verdict == "PASS")
        and (not ($report_digest | is-empty))
        and (not ($trusted_tools_digest | is-empty))
        and (not ($file_b3 | is-empty))
    )
    let rc = if $ok { 0 } else { 1 }
    let status = if $ok { "PASS" } else { "FAIL" }
    let tail = (
        $"($bench_res.stdout)($bench_res.stderr)\n($cache_res.stdout)($cache_res.stderr)"
        | lines
        | last 60
        | str join "\n"
    )

    {
        schema: "mantle.verify-100x.arm-receipt.v1"
        arm: "arm_benchmarks"
        run_id: $ctx.meta.run_id
        candidate_commit: $ctx.meta.candidate_commit
        bench_rc: $bench_res.exit_code
        cache_test_rc: $cache_res.exit_code
        report_path: $bench_report_path
        report_file_blake3: $file_b3
        report_digest: $report_digest
        report_verdict: $report_verdict
        exit_code: $rc
        status: $status
        tail: $tail
    } | to json | save --force ($ctx.run_dir | path join "arm-benchmarks.json")

    print $"MANTLE_VERIFY_RUN_DIR=($ctx.run_dir)"
    print $"ARM_BENCHMARKS=($status)"
}
