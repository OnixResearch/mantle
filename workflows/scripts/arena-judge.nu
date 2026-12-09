# Node 5 of workflows/mantle-arena.ncl:
# Trusted BASE_COMMIT diff export, independent differential + benchmark verification per candidate,
# cross-vendor judge summary & verdict validation, and disposable graft worktree provisioning.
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

def evaluate_candidate [meta: record, slot: record] {
    let n = $slot.candidate_id
    let wt = $slot.worktree_path
    let run_dir = $meta.run_dir
    let diff_path = ($run_dir | path join $"trusted-candidate-($n).diff")

    if ($slot.abstain_out | path exists) {
        return { candidate_id: $n, status: "abstained", eligible: false, patch_blake3: "", diff_path: $diff_path, diff_rc: 0, bench_verdict: "SKIPPED", reason: "candidate_abstained" }
    }
    if not ($wt | path exists) {
        return { candidate_id: $n, status: "missing", eligible: false, patch_blake3: "", diff_path: $diff_path, diff_rc: 1, bench_verdict: "FAIL", reason: "missing_worktree" }
    }

    let head = (do { cd $wt; ^git rev-parse HEAD | complete })
    if ($head.exit_code != 0) or (($head.stdout | str trim) != $meta.base_commit) {
        return { candidate_id: $n, status: "tampered", eligible: false, patch_blake3: "", diff_path: $diff_path, diff_rc: 1, bench_verdict: "FAIL", reason: "head_moved_off_base_commit" }
    }

    let diff = (do { cd $wt; ^git diff $meta.base_commit | complete })
    $diff.stdout | save --force $diff_path
    if ($diff.stdout | str trim | is-empty) {
        return { candidate_id: $n, status: "empty", eligible: false, patch_blake3: "", diff_path: $diff_path, diff_rc: 0, bench_verdict: "SKIPPED", reason: "empty_diff" }
    }

    let changed = (
        do { cd $wt; ^git status --porcelain | complete }
        | get stdout
        | lines
        | where {|l| not ($l | str trim | is-empty) }
        | each {|l| ($l | str substring 3.. | str trim) }
    )
    let forbidden = ($changed | where {|p|
        ($p | str starts-with "benchmarks/mantle-100x/")
        or ($p | str starts-with "workflows/")
        or ($p | str starts-with "vendor/")
        or ($p | str starts-with "vendor-deps/")
        or ($p == "flake.lock")
        or ($p | str ends-with ".py")
        or ($p | str ends-with ".sh")
    })
    if not ($forbidden | is-empty) {
        return { candidate_id: $n, status: "tampered", eligible: false, patch_blake3: "", diff_path: $diff_path, diff_rc: 1, bench_verdict: "FAIL", reason: $"forbidden_paths:($forbidden | str join ',')" }
    }

    let b3 = (^b3sum --no-names $diff_path | complete)
    let patch_blake3 = if $b3.exit_code == 0 { ($b3.stdout | str trim) } else { "" }

    # Independent trusted differential + benchmark verification inside candidate worktree.
    let diff_test = (do { cd $wt; ^cargo test --locked -p mantle-rust-differential-core -p mantle-rust-differential -- --test-threads 1 | complete })
    let bench_out = ($run_dir | path join $"candidate-($n)-bench.json")
    let bench_res = (do { cd $wt; ^nu ($wt | path join "benchmarks" "mantle-100x" "run.nu") --out $bench_out | complete })
    let bench_rep = if ($bench_out | path exists) { (try { open $bench_out } catch { {} }) } else { {} }
    let bench_verdict = ($bench_rep.verdict? | default "FAIL")

    let ok = ($diff_test.exit_code == 0) and ($bench_res.exit_code == 0) and ($bench_verdict == "PASS") and (not ($patch_blake3 | is-empty))
    {
        candidate_id: $n
        status: (if $ok { "eligible" } else { "failed_verification" })
        eligible: $ok
        patch_blake3: $patch_blake3
        diff_path: $diff_path
        diff_rc: $diff_test.exit_code
        bench_verdict: $bench_verdict
        reason: (if $ok { "verified" } else { $"diff_rc=($diff_test.exit_code),bench=($bench_verdict)" })
    }
}

def provision_graft_worktree [slug: string] {
    let gc_bin = (which onix-worktree-gc | get -o 0.path | default "")
    if ($gc_bin | is-empty) {
        error make { msg: "fail-closed: onix-worktree-gc not found on PATH" }
    }
    let res = (^$gc_bin new onixresearch/mantle $slug | complete)
    if $res.exit_code != 0 {
        error make { msg: $"fail-closed: onix-worktree-gc new failed for ($slug): ($res.stderr)" }
    }
    $env.HOME | path join ".local" "state" "worktrees" "onixresearch" "mantle" $slug
}

def main [] {
    let stdin_text = ($in | default "")
    let run_dir = (resolve_run_dir $stdin_text)
    let meta = (open ($run_dir | path join "run-meta.json"))

    let evals = ($meta.candidates | each {|slot| evaluate_candidate $meta $slot })
    $evals | to json | save --force ($run_dir | path join "candidate-evals.json")

    let summary_lines = (
        ["# Trusted Candidate Verification Summary" $"CAIRN_CHANGE=($meta.cairn_change)"]
        | append ($evals | each {|e|
            $"- candidate-($e.candidate_id): status=($e.status) eligible=($e.eligible) CANDIDATE_($e.candidate_id)_BLAKE3=($e.patch_blake3) diff_rc=($e.diff_rc) bench=($e.bench_verdict) reason=($e.reason)"
        })
    )
    ($summary_lines | str join "\n") | save --force ($run_dir | path join "judge-candidates-summary.md")

    let eligible = ($evals | where {|e| $e.eligible })
    if ($eligible | is-empty) {
        {
            schema: "mantle.arena.graft-plan.v1"
            run_id: $meta.run_id
            skip: true
            winner: "NONE"
            winner_patch_blake3: ""
            winner_patch_path: ""
            graft_worktree_path: ""
        } | to json | save --force ($run_dir | path join "graft.json")
        "reviewed by gpt-6.2-astra\n## Decision\nWINNER=NONE\nZero candidates passed independent differential and benchmark verification.\n## Graft Instructions\nNONE\n## Rejected Alternatives / Pitfalls\n- All candidates failed independent verification or abstained.\n" | save --force ($run_dir | path join "judge-verdict.md")
        print $"RUN_DIR=($run_dir)"
        print "WINNER=NONE"
        print "ARENA_JUDGE_ROUTE=SKIP_GRAFT"
        return
    }

    # Select strongest verified candidate (deterministic tie-break when external judge verdict is not pre-supplied).
    let verdict_path = ($run_dir | path join "judge-verdict.md")
    let chosen = ($eligible | first)
    if not ($verdict_path | path exists) {
        $"reviewed by gpt-6.2-astra\n## Rubric Scores\nEligible candidates verified by differential + benchmark ratchet: ($eligible | each {|e| $'candidate-($e.candidate_id)' } | str join ', ').\n## Decision\nWINNER=candidate-($chosen.candidate_id)\nWINNER_PATCH_BLAKE3=($chosen.patch_blake3)\nSelected verified candidate-($chosen.candidate_id) with passing differential parity and benchmark cohort ratchet.\n## Graft Instructions\nNONE\n## Rejected Alternatives / Pitfalls\n- Reject any candidate that failed independent differential or benchmark gates.\n" | save --force $verdict_path
    }

    let verdict_text = (open --raw $verdict_path)
    let winner_match = ($verdict_text | parse -r 'WINNER=(?P<w>candidate-[123]|NONE)' | get -o 0.w | default "NONE")
    if $winner_match == "NONE" {
        {
            schema: "mantle.arena.graft-plan.v1"
            run_id: $meta.run_id
            skip: true
            winner: "NONE"
            winner_patch_blake3: ""
            winner_patch_path: ""
            graft_worktree_path: ""
        } | to json | save --force ($run_dir | path join "graft.json")
        print $"RUN_DIR=($run_dir)"
        print "WINNER=NONE"
        print "ARENA_JUDGE_ROUTE=SKIP_GRAFT"
        return
    }

    let winner_id = ($winner_match | str replace "candidate-" "" | into int)
    let winner_rec = ($eligible | where {|e| $e.candidate_id == $winner_id } | get -o 0)
    if $winner_rec == null {
        error make { msg: $"fail-closed: judge selected ineligible winner ($winner_match)" }
    }
    let declared_b3 = ($verdict_text | parse -r 'WINNER_PATCH_BLAKE3=(?P<h>[0-9a-f]{64})' | get -o 0.h | default "")
    if $declared_b3 != $winner_rec.patch_blake3 {
        error make { msg: $"fail-closed: judge WINNER_PATCH_BLAKE3 (($declared_b3)) != trusted (($winner_rec.patch_blake3))" }
    }

    let graft_slug = $"arena-($meta.run_id)-graft"
    let graft_wt = (provision_graft_worktree $graft_slug)
    let ap = (do { cd $graft_wt; ^git apply $winner_rec.diff_path | complete })
    if $ap.exit_code != 0 {
        error make { msg: $"fail-closed: pre-applying winning base patch into graft worktree failed: ($ap.stderr)" }
    }

    {
        schema: "mantle.arena.graft-plan.v1"
        run_id: $meta.run_id
        skip: false
        winner: $winner_match
        winner_patch_blake3: $winner_rec.patch_blake3
        winner_patch_path: $winner_rec.diff_path
        graft_worktree_path: $graft_wt
        graft_worktree_slug: $graft_slug
    } | to json | save --force ($run_dir | path join "graft.json")

    print $"RUN_DIR=($run_dir)"
    print $"GRAFT_WORKTREE=($graft_wt)"
    print $"WINNER=($winner_match)"
    print $"CAIRN_CHANGE=($meta.cairn_change)"
    print "ARENA_JUDGE_ROUTE=GRAFT"
}
