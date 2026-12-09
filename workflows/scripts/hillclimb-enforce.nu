# Node 4 of workflows/mantle-hillclimb.ncl:
# Keep-or-revert enforcer: appends validated decisions.tsv row, writes mneme negative-memory hook on revert,
# promotes verified patch cleanly if operator checkout is clean, releases narrow kiln_fence, and cleans disposable worktree.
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

def sanitize_tsv [s: string] {
    $s | str replace --all "\t" " " | str replace --all "\n" " " | str replace --all "\r" " " | str trim
}

def cleanup_worktree_and_fence [meta: record] {
    let mut_errors = []
    let wt = ($meta.worktree_path? | default "")
    let wt_err = if (not ($wt | is-empty)) and ($wt | path exists) {
        let rm = (do { cd $meta.repo_root; ^git worktree remove --force $wt | complete })
        if $rm.exit_code != 0 { $"worktree_remove_failed:($rm.stderr | str trim)" } else { "" }
    } else {
        ""
    }

    let fence_err = if ($meta.kiln_claim_acquired? | default false) {
        let kf = (which kiln-fleet | get -o 0.path | default "")
        if not ($kf | is-empty) {
            let rel = (^$kf release --session $meta.run_id --tool "mantle-hillclimb" --note "hillclimb enforce cleanup" | complete)
            if $rel.exit_code != 0 { $"kiln_release_failed:($rel.stderr | str trim)" } else { "" }
        } else {
            "kiln_fleet_missing_during_release"
        }
    } else {
        ""
    }
    [$wt_err $fence_err] | where {|e| not ($e | is-empty) }
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let gate = (open ($run_dir | path join "post-gate.json"))

    let mut_verdict = "REVERTED"
    let mut_reason = ($gate.reason? | default "gate_failed")

    let promote_outcome = if ($gate.ok? | default false) {
        let st = (do { cd $meta.repo_root; ^git status --porcelain | complete })
        let head = (do { cd $meta.repo_root; ^git rev-parse HEAD | complete })
        let clean = ($st.exit_code == 0) and ($st.stdout | str trim | is-empty)
        let same_base = ($head.exit_code == 0) and (($head.stdout | str trim) == $meta.base_commit)
        if $clean and $same_base {
            let ap = (do { cd $meta.repo_root; ^git apply --check $gate.patch_path | complete })
            if $ap.exit_code == 0 {
                let apply_real = (do { cd $meta.repo_root; ^git apply $gate.patch_path | complete })
                if $apply_real.exit_code == 0 {
                    { verdict: "KEPT", reason: "promoted_to_clean_checkout" }
                } else {
                    { verdict: "REVERTED", reason: $"git_apply_failed:($apply_real.stderr | str trim)" }
                }
            } else {
                { verdict: "REVERTED", reason: $"git_apply_check_failed:($ap.stderr | str trim)" }
            }
        } else {
            { verdict: "REVERTED", reason: "operator_checkout_dirty_or_moved_off_base" }
        }
    } else {
        { verdict: "REVERTED", reason: $mut_reason }
    }

    let verdict = $promote_outcome.verdict
    let final_reason = $promote_outcome.reason
    let ts = (date now | format date "%Y-%m-%dT%H:%M:%SZ")

    # Append pre-validated TSV row to decisions.tsv.
    let row = $"($ts)\t(sanitize_tsv $meta.run_id)\t(sanitize_tsv $meta.base_commit)\t(sanitize_tsv ($gate.hypothesis? | default ''))\t($verdict)\t(sanitize_tsv ($gate.pareto_summary? | default ''))\t(sanitize_tsv $final_reason)\n"
    $row | save --append $meta.decisions_tsv

    # Record negative-memory hook for Mneme on REVERTED attempts.
    if $verdict == "REVERTED" {
        let neg_path = ($run_dir | path join "mneme-negative-memory.json")
        {
            schema: "mantle.mneme.negative-memory.v1"
            timestamp_utc: $ts
            run_id: $meta.run_id
            base_commit: $meta.base_commit
            hypothesis: ($gate.hypothesis? | default "")
            verdict: "REVERTED"
            reason: $final_reason
            pareto_summary: ($gate.pareto_summary? | default "")
        } | to json | save --force $neg_path
    }

    let cleanup_errors = (cleanup_worktree_and_fence $meta)
    {
        schema: "mantle.hillclimb.enforce.v1"
        run_id: $meta.run_id
        verdict: $verdict
        reason: $final_reason
        decisions_tsv: $meta.decisions_tsv
        cleanup_errors: $cleanup_errors
    } | to json | save --force ($run_dir | path join "enforce.json")

    print $"RUN_DIR=($run_dir)"
    print $"HILLCLIMB_VERDICT=($verdict)"
    print $"HILLCLIMB_REASON=($final_reason)"
}
