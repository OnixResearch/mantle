# Node 9 of workflows/mantle-factory-loop.ncl:
# Emits a bounded, deterministic `kiln.failure-trace.v1` JSON artifact for replay in `kiln-sim`
# and records a Mneme negative-memory artifact before failing closed (exit 1).
# Pure Nushell (zero Python, zero POSIX).

def resolve_run_dir [stdin_text: string] {
    let matches = (
        $stdin_text
        | parse -r 'FACTORY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) == 1 {
        return ($matches | first)
    }
    let fallback = ((pwd) | path join "target" "mantle-factory-loop" "unmatched-failure")
    mkdir $fallback
    $fallback
}

def deterministic_trace_id [seed_input: string] {
    let h = ($seed_input | ^b3sum --no-names - | complete)
    if $h.exit_code == 0 {
        $"ft-($h.stdout | str trim | str substring 0..16)"
    } else {
        "ft-fallback-000000"
    }
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta_path = ($run_dir | path join "run-meta.json")
    let eval_path = ($run_dir | path join "factory-eval.json")

    let meta = if ($meta_path | path exists) { (open $meta_path) } else { {} }
    let eval_rec = if ($eval_path | path exists) { (open $eval_path) } else { {} }

    let now_ms = ((date now | into int) // 1000000)
    let host = ($env.HOSTNAME? | default (try { ^hostname | str trim } catch { "mantle-worker" }))
    let candidate_id = ($meta.run_id? | default $"mantle-fail-($now_ms)")
    let reason = ($eval_rec.reason? | default "batch_ci_failure")
    let trace_id = (deterministic_trace_id $"kiln.failure-trace.id.v1\nOnixResearch/mantle\n($host)\n($candidate_id)\n($now_ms)")

    # Matches `kiln-fleet::delivery::queue::failure_trace::FAILURE_TRACE_SCHEMA_V1` (`kiln.failure-trace.v1`).
    let failure_trace = {
        schema: "kiln.failure-trace.v1"
        trace_id: $trace_id
        repository: "OnixResearch/mantle"
        hosts: [$host]
        captured_at_ms: $now_ms
        events: [
            {
                seq: 1
                at_ms: $now_ms
                host: $host
                kind: {
                    type: "merge_train_kickback"
                    candidate_id: $candidate_id
                    target_branch: "main"
                    reason: "batch_ci_failure"
                    conflicted_paths: []
                }
            }
        ]
    }
    let trace_path = ($run_dir | path join "failure-trace.v1.json")
    $failure_trace | to json | save --force $trace_path

    # Record negative-memory note for Mneme so future factory iterations avoid repeating this failure mode.
    {
        schema: "mantle.mneme.negative-memory.v1"
        captured_at_ms: $now_ms
        trace_id: $trace_id
        run_id: ($meta.run_id? | default "")
        route: ($meta.route? | default "")
        work_id: ($meta.work_id? | default "")
        cairn_change: ($meta.cairn_change? | default "")
        reason: $reason
        failure_trace_path: $trace_path
    } | to json | save --force ($run_dir | path join "mneme-negative-memory.json")

    {
        schema: "mantle.factory-loop.verdict.v1"
        run_id: ($meta.run_id? | default "")
        verdict: "FAILED"
        trace_id: $trace_id
        reason: $reason
    } | to json | save --force ($run_dir | path join "factory-verdict.json")

    print $"FACTORY_RUN_DIR=($run_dir)"
    print $"FAILURE_TRACE_ID=($trace_id)"
    print $"FAILURE_TRACE_PATH=($trace_path)"
    print "FACTORY_VERDICT=FAILED"
    print --stderr $"fail-closed: mantle-factory-loop failed \(trace_id=($trace_id), reason=($reason)\)"
    exit 1
}
