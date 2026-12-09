# Node 4 (Arm 3) of workflows/mantle-100x-verify.ncl:
# Self-build canary & `mantle doctor` preflight proof (with explicit non-claim vs full 30-min bootstrap proof).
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

def resolve_mantle_bin [repo_root: string] {
    let local_dbg = ($repo_root | path join "target" "debug" "mantle")
    if ($local_dbg | path exists) {
        return { bin: $local_dbg, source: "workspace_target_debug" }
    }
    let installed = (which mantle | get -o 0.path | default "")
    if not ($installed | is-empty) {
        return { bin: $installed, source: "host_installed_mantle" }
    }
    { bin: "", source: "missing" }
}

def main [] {
    let stdin_text = ($in | default "")
    let ctx = (resolve_ctx $stdin_text)
    cd $ctx.meta.repo_root

    let mantle_info = (resolve_mantle_bin $ctx.meta.repo_root)
    let doctor_res = if not ($mantle_info.bin | is-empty) {
        ^$mantle_info.bin doctor | complete
    } else {
        { exit_code: 1, stdout: "", stderr: "fail-closed: no mantle binary found for doctor canary" }
    }

    # Smoke e2e + self_hosting harness compile/discovery check (bounded canary; not a full 30-min bootstrap claim).
    let smoke_res = (^cargo test --locked -p mantle --test smoke -- --test-threads 1 | complete)
    let self_host_list = (^cargo test --locked -p mantle --test self_hosting -- --list | complete)

    let ok = (
        ($doctor_res.exit_code == 0)
        and ($smoke_res.exit_code == 0)
        and ($self_host_list.exit_code == 0)
    )
    let rc = if $ok { 0 } else { 1 }
    let status = if $ok { "PASS" } else { "FAIL" }
    let tail = (
        $"($doctor_res.stdout)($doctor_res.stderr)\n($smoke_res.stdout)($smoke_res.stderr)\n($self_host_list.stderr)"
        | lines
        | last 60
        | str join "\n"
    )

    {
        schema: "mantle.verify-100x.arm-receipt.v1"
        arm: "arm_selfbuild"
        run_id: $ctx.meta.run_id
        candidate_commit: $ctx.meta.candidate_commit
        execution_class: "bounded_canary_proof"
        non_claim: "mantle doctor + smoke + self_hosting --list verify CLI/harness integrity only; they do not constitute a full fixed-point self-hosting bootstrap proof (see docs/operator-proof-guide.md)"
        mantle_bin: $mantle_info.bin
        mantle_bin_source: $mantle_info.source
        doctor_rc: $doctor_res.exit_code
        smoke_rc: $smoke_res.exit_code
        self_hosting_discovery_rc: $self_host_list.exit_code
        exit_code: $rc
        status: $status
        tail: $tail
    } | to json | save --force ($ctx.run_dir | path join "arm-selfbuild.json")

    print $"MANTLE_VERIFY_RUN_DIR=($ctx.run_dir)"
    print $"ARM_SELFBUILD=($status)"
}
