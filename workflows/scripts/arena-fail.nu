# Node 11 of workflows/mantle-arena.ncl:
# Fail-closed terminal on SKIP_GRAFT: removes the 3 candidate worktrees and exits 1 with ARENA_VERDICT=FAIL.
# Pure Nushell (zero Python, zero POSIX).

def main [] {
    let stdin_text = ($in | default "")
    let matches = (
        $stdin_text
        | parse -r 'RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) == 1 {
        let run_dir = ($matches | first)
        let meta_path = ($run_dir | path join "run-meta.json")
        if ($meta_path | path exists) {
            let meta = (open $meta_path)
            for c in ($meta.candidates? | default []) {
                if ($c.worktree_path | path exists) {
                    do { cd $meta.repo_root; ^git worktree remove --force $c.worktree_path | complete } | ignore
                }
            }
            {
                schema: "mantle.arena.verdict.v1"
                run_id: $meta.run_id
                cairn_change: $meta.cairn_change
                winner: "NONE"
                verdict: "FAIL"
                reason: "skip_graft_no_eligible_winner"
            } | to json | save --force ($run_dir | path join "arena-verdict.json")
        }
    }
    print "ARENA_VERDICT=FAIL"
    print --stderr "fail-closed: ARENA_WORKFLOW_FAILED (SKIP_GRAFT)"
    exit 1
}
