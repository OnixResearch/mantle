# Node 6 of workflows/mantle-factory-loop.ncl:
# Evaluates the merged active route outcome (ARENA, HILLCLIMB, or IDLE) and binds FACTORY_OUTCOME=VERIFIED|FAILED|IDLE.
# Pure Nushell (zero Python, zero POSIX).

def main [] {
    let stdin_text = ($in | default "")
    let matches = (
        $stdin_text
        | parse -r 'FACTORY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    let run_dir = if ($matches | length) == 1 {
        $matches | first
    } else {
        # Fallback to latest run-meta.json if subworkflow stdout omitted FACTORY_RUN_DIR.
        let base_dir = ($env.MANTLE_FACTORY_RUN_BASE? | default ((pwd) | path join "target" "mantle-factory-loop"))
        let candidates = (glob ($base_dir | path join "*" "run-meta.json") | sort)
        if ($candidates | is-empty) {
            print "FACTORY_OUTCOME=FAILED"
            print --stderr "fail-closed: unable to resolve FACTORY_RUN_DIR from stdin or run base"
            return
        }
        $candidates | last | path dirname
    }

    let meta_path = ($run_dir | path join "run-meta.json")
    let meta = if ($meta_path | path exists) { (open $meta_path) } else { {} }

    let outcome = if ($stdin_text | str contains "FACTORY_EXEC_OUTCOME=IDLE") {
        { outcome: "IDLE", reason: "queue_idle" }
    } else if ($stdin_text | str contains "ARENA_VERDICT=PASS") {
        { outcome: "VERIFIED", reason: "mantle_arena_passed" }
    } else if ($stdin_text | str contains "HILLCLIMB_VERDICT=KEPT") {
        { outcome: "VERIFIED", reason: "mantle_hillclimb_kept" }
    } else if ($stdin_text | str contains "HILLCLIMB_VERDICT=REVERTED") {
        { outcome: "FAILED", reason: "mantle_hillclimb_reverted" }
    } else if ($stdin_text | str contains "ARENA_VERDICT=FAIL") {
        { outcome: "FAILED", reason: "mantle_arena_failed" }
    } else {
        { outcome: "FAILED", reason: "unrecognized_or_missing_subworkflow_verdict" }
    }

    {
        schema: "mantle.factory-loop.eval.v1"
        run_id: ($meta.run_id? | default "")
        route: ($meta.route? | default "")
        work_id: ($meta.work_id? | default "")
        cairn_change: ($meta.cairn_change? | default "")
        candidate_commit: ($meta.candidate_commit? | default "")
        outcome: $outcome.outcome
        reason: $outcome.reason
    } | to json | save --force ($run_dir | path join "factory-eval.json")

    print $"FACTORY_RUN_DIR=($run_dir)"
    print $"FACTORY_OUTCOME=($outcome.outcome)"
    print $"FACTORY_EVAL_REASON=($outcome.reason)"
}
