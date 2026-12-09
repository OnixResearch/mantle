# Node 9 of workflows/mantle-arena.ncl:
# Verify grafted worktree (BLAKE3 trusted-tools check, mantle-100x-verify, differential + benchmark ratchet),
# promote cleanly if operator checkout is clean, and remove all disposable arena worktrees.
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

def cleanup_arena_worktrees [meta: record, graft: record] {
    let paths = (
        ($meta.candidates | each {|c| $c.worktree_path })
        | append ($graft.graft_worktree_path? | default "")
        | where {|p| (not ($p | is-empty)) and ($p | path exists) }
    )
    $paths | each {|p|
        let r = (do { cd $meta.repo_root; ^git worktree remove --force $p | complete })
        if $r.exit_code != 0 { $"failed_remove:($p):($r.stderr | str trim)" } else { "" }
    } | where {|e| not ($e | is-empty) }
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let graft = (open ($run_dir | path join "graft.json"))
    let gwt = $graft.graft_worktree_path

    let tools_ok = (verify_trusted_blake3 $gwt $meta.trusted_tools_blake3)
    let head = (do { cd $gwt; ^git rev-parse HEAD | complete })
    let head_ok = ($head.exit_code == 0) and (($head.stdout | str trim) == $meta.base_commit)

    let graft_patch = ($run_dir | path join "graft-final.patch")
    let diff_res = (do { cd $gwt; ^git diff $meta.base_commit | complete })
    $diff_res.stdout | save --force $graft_patch
    let diff_nonempty = not ($diff_res.stdout | str trim | is-empty)

    let lattice_bin = ($env.LATTICE_BIN? | default "/home/brittonr/.local/bin/lattice")
    let verify_run_dir = ($run_dir | path join "graft-verify-100x")
    let verify_res = if ($tools_ok and $head_ok and $diff_nonempty) {
        with-env { MANTLE_REPO_ROOT: $gwt, MANTLE_VERIFY_RUN_DIR: $verify_run_dir } {
            cd $gwt
            ^$lattice_bin run --allow-local-effects mantle-100x-verify | complete
        }
    } else {
        { exit_code: 1, stdout: "", stderr: "skipped verify due to pre-check failure" }
    }
    let verify_ok = ($verify_res.exit_code == 0) and ($verify_res.stdout | str contains "MANTLE_100X_VERDICT=PASS")

    let promoted = if $verify_ok {
        let st = (do { cd $meta.repo_root; ^git status --porcelain | complete })
        let op_head = (do { cd $meta.repo_root; ^git rev-parse HEAD | complete })
        if ($st.exit_code == 0) and ($st.stdout | str trim | is-empty) and ($op_head.exit_code == 0) and (($op_head.stdout | str trim) == $meta.base_commit) {
            let ap = (do { cd $meta.repo_root; ^git apply $graft_patch | complete })
            $ap.exit_code == 0
        } else {
            false
        }
    } else {
        false
    }

    let cleanup_errors = (cleanup_arena_worktrees $meta $graft)
    let passed = ($tools_ok and $head_ok and $diff_nonempty and $verify_ok and $promoted and ($cleanup_errors | is-empty))
    let verdict = if $passed { "PASS" } else { "FAIL" }

    {
        schema: "mantle.arena.verdict.v1"
        run_id: $meta.run_id
        cairn_change: $meta.cairn_change
        winner: $graft.winner
        trusted_tools_ok: $tools_ok
        head_ok: $head_ok
        verify_100x_ok: $verify_ok
        promoted: $promoted
        cleanup_errors: $cleanup_errors
        verdict: $verdict
    } | to json | save --force ($run_dir | path join "arena-verdict.json")

    print $"RUN_DIR=($run_dir)"
    print $"ARENA_VERDICT=($verdict)"
    if not $passed {
        print --stderr $"fail-closed: mantle-arena verification failed \(promoted=($promoted), verify_ok=($verify_ok)\)"
        exit 1
    }
}
