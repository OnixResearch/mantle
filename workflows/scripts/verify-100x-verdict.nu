# Node 6 of workflows/mantle-100x-verify.ncl: Fail-closed MANTLE_100X_VERDICT=PASS|FAIL fan-in gate.
# Verifies candidate commit binding, BLAKE3 trusted-tools integrity, all 4 arm receipts, and benchmark report binding.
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

def verify_trusted_blake3 [expected_digest: string] {
    let files = (
        glob "workflows/*.ncl"
        | append (glob "workflows/scripts/*.nu")
        | append (glob "benchmarks/mantle-100x/*.ncl")
        | append (glob "benchmarks/mantle-100x/*.nu")
        | uniq
        | sort
    )
    if ($files | is-empty) {
        return false
    }
    let lines = ($files | each {|f|
        let h = (^b3sum --no-names $f | complete)
        if $h.exit_code != 0 { "" } else { $"($h.stdout | str trim)  ($f)" }
    })
    if ($lines | any {|l| $l | is-empty }) {
        return false
    }
    let agg = (($lines | str join "\n") | ^b3sum --no-names - | complete)
    ($agg.exit_code == 0) and (($agg.stdout | str trim) == $expected_digest)
}

def main [] {
    let stdin_text = ($in | default "")
    let matches = (
        $stdin_text
        | parse -r 'MANTLE_VERIFY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) != 1 {
        print "MANTLE_100X_VERDICT=FAIL"
        print --stderr $"fail-closed: expected exactly 1 unique MANTLE_VERIFY_RUN_DIR on stdin, got ($matches | to json -r)"
        exit 1
    }
    let run_dir = ($matches | first)
    let meta_path = ($run_dir | path join "run-meta.json")
    let verdict_txt = ($run_dir | path join "mantle-100x.verdict")
    let verdict_json = ($run_dir | path join "mantle-100x-verdict.json")

    if not ($meta_path | path exists) {
        "MANTLE_100X_VERDICT=FAIL\n" | save --force $verdict_txt
        print "MANTLE_100X_VERDICT=FAIL"
        print --stderr $"fail-closed: missing ($meta_path)"
        exit 1
    }
    let meta = (open $meta_path)
    cd $meta.repo_root

    let live_commit = (resolve_candidate_commit)
    if ($live_commit | is-empty) or ($live_commit != $meta.candidate_commit) {
        "MANTLE_100X_VERDICT=FAIL\n" | save --force $verdict_txt
        print "MANTLE_100X_VERDICT=FAIL"
        print --stderr $"fail-closed: live commit ($live_commit) != bound candidate ($meta.candidate_commit)"
        exit 1
    }

    let trusted_intact = (verify_trusted_blake3 ($meta.trusted_tools_blake3? | default ""))

    let required_arms = [
        { arm: "arm_quality", file: "arm-quality.json" }
        { arm: "arm_differential", file: "arm-differential.json" }
        { arm: "arm_benchmarks", file: "arm-benchmarks.json" }
        { arm: "arm_selfbuild", file: "arm-selfbuild.json" }
    ]

    let arm_results = ($required_arms | each {|spec|
        let p = ($run_dir | path join $spec.file)
        if not ($p | path exists) {
            { arm: $spec.arm, ok: false, reason: $"missing receipt ($p)" }
        } else {
            let rec = (open $p)
            let bound = (
                (($rec.run_id? | default "") == $meta.run_id)
                and (($rec.candidate_commit? | default "") == $meta.candidate_commit)
                and (($rec.arm? | default "") == $spec.arm)
            )
            let passed = ($bound and (($rec.exit_code? | default 1) == 0) and (($rec.status? | default "") == "PASS"))
            let reason = if not $bound {
                "receipt run_id/candidate_commit/arm binding mismatch"
            } else if not $passed {
                $"arm failed \(exit_code=($rec.exit_code? | default (-1))\)"
            } else {
                "ok"
            }
            { arm: $spec.arm, ok: $passed, reason: $reason }
        }
    })

    # Independently verify the bound benchmark report file via BLAKE3.
    let bench_report_path = ($run_dir | path join "mantle-100x-bench.json")
    let bench_arm_path = ($run_dir | path join "arm-benchmarks.json")
    let bench_ok = if ($bench_report_path | path exists) and ($bench_arm_path | path exists) {
        let rep = (try { open $bench_report_path } catch { {} })
        let arm_rec = (open $bench_arm_path)
        let b3 = (^b3sum --no-names $bench_report_path | complete)
        let file_b3 = if $b3.exit_code == 0 { ($b3.stdout | str trim) } else { "" }
        (
            (($rep.schema? | default "") == "mantle.100x-benchmark-report.v1")
            and (($rep.verdict? | default "") == "PASS")
            and (($rep.report_digest? | default "") == ($arm_rec.report_digest? | default ""))
            and (not (($rep.report_digest? | default "") | is-empty))
            and (not ($file_b3 | is-empty))
            and ($file_b3 == ($arm_rec.report_file_blake3? | default ""))
        )
    } else {
        false
    }

    let failed_arms = ($arm_results | where {|r| not $r.ok })
    let all_ok = ($trusted_intact and ($failed_arms | is-empty) and $bench_ok)
    let verdict = if $all_ok { "PASS" } else { "FAIL" }

    {
        schema: "mantle.verify-100x.verdict.v1"
        run_id: $meta.run_id
        candidate_commit: $meta.candidate_commit
        trusted_tools_intact: $trusted_intact
        benchmark_report_bound: $bench_ok
        verdict: $verdict
        arms: $arm_results
    } | to json | save --force $verdict_json
    $"MANTLE_100X_VERDICT=($verdict)\n" | save --force $verdict_txt

    print $"MANTLE_VERIFY_RUN_DIR=($run_dir)"
    print $"MANTLE_100X_VERDICT=($verdict)"
    if not $all_ok {
        print --stderr $"fail-closed: mantle-100x-verify failed trusted_intact=($trusted_intact) bench_ok=($bench_ok) failed_arms=($failed_arms | to json -r)"
        exit 1
    }
}
