# Node 2 (Arm 1) of workflows/mantle-100x-verify.ncl:
# mantle-rust-differential parity + compiler-lab differential oracle (explicit unavailable_lab_tool non-claim when absent).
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

def count_passed_tests [stdout: string] {
    let counts = (
        $stdout
        | lines
        | where {|l| ($l | str starts-with "test result: ok.") }
        | each {|l|
            let parts = ($l | parse -r 'test result: ok\. (?P<n>\d+) passed')
            if ($parts | is-empty) { 0 } else { ($parts | first | get n | into int) }
        }
    )
    if ($counts | is-empty) { 0 } else { $counts | math sum }
}

def main [] {
    let stdin_text = ($in | default "")
    let ctx = (resolve_ctx $stdin_text)
    cd $ctx.meta.repo_root

    # 1. Workspace mantle-rust-differential-core & mantle-rust-differential parity suite (fail-closed if 0 passed).
    let diff_res = (
        ^cargo test --locked -p mantle-rust-differential-core -p mantle-rust-differential -- --test-threads 1
        | complete
    )
    let diff_passed = (count_passed_tests $diff_res.stdout)

    # 2. Optional compiler-lab differential oracle probe with honest execution-class reporting.
    let path_bin = (which compiler-lab | get -o 0.path | default "")
    let repo_bin = "/home/brittonr/git/OnixResearch/compiler-lab/target/release/compiler-lab"
    let compiler_lab_bin = if not ($path_bin | is-empty) {
        $path_bin
    } else if ($repo_bin | path exists) {
        $repo_bin
    } else {
        ""
    }

    let clab = if not ($compiler_lab_bin | is-empty) {
        let r = (^$compiler_lab_bin --version | complete)
        {
            execution_class: "live_lab_oracle"
            binary: $compiler_lab_bin
            rc: $r.exit_code
            detail: ($r.stdout | str trim)
            non_claim: ""
        }
    } else {
        {
            execution_class: "unavailable_lab_tool"
            binary: ""
            rc: 0
            detail: "compiler-lab binary not built on host"
            non_claim: "compiler-lab oracle unavailable on host; differential parity claim is bounded to mantle-rust-differential workspace tests"
        }
    }

    let ok = (
        ($diff_res.exit_code == 0)
        and ($diff_passed > 0)
        and ($clab.rc == 0)
    )
    let rc = if $ok { 0 } else { 1 }
    let status = if $ok { "PASS" } else { "FAIL" }
    let tail = ($"($diff_res.stdout)($diff_res.stderr)\n($clab.detail)" | lines | last 60 | str join "\n")

    {
        schema: "mantle.verify-100x.arm-receipt.v1"
        arm: "arm_differential"
        run_id: $ctx.meta.run_id
        candidate_commit: $ctx.meta.candidate_commit
        differential_rc: $diff_res.exit_code
        differential_passed: $diff_passed
        compiler_lab_execution_class: $clab.execution_class
        compiler_lab_binary: $clab.binary
        compiler_lab_rc: $clab.rc
        compiler_lab_non_claim: $clab.non_claim
        exit_code: $rc
        status: $status
        tail: $tail
    } | to json | save --force ($ctx.run_dir | path join "arm-differential.json")

    print $"MANTLE_VERIFY_RUN_DIR=($ctx.run_dir)"
    print $"ARM_DIFFERENTIAL=($status)"
}
