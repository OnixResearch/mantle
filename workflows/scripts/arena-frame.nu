# Node 0 of workflows/mantle-arena.ncl:
# Frame architectural Cairn target, isolate external ARENA_RUBRIC_FILE, snapshot BLAKE3 trusted-tools hash,
# freeze baseline benchmark cohort, and provision 3 isolated onix-worktree-gc candidate worktrees.
# Pure Nushell (zero Python, zero POSIX).

const ARCHITECTURAL_CAIRN_TARGETS = [
    "distribute-rust-compilation-units"
    "pipeline-rust-interface-readiness"
    "reuse-warm-rust-workspaces"
    "run-cargo-build-scripts-as-plan-units"
    "adopt-casita-store-backend"
]

def resolve_base_commit [] {
    let git_res = (^git rev-parse HEAD | complete)
    if ($git_res.exit_code == 0) and (not ($git_res.stdout | str trim | is-empty)) {
        return ($git_res.stdout | str trim)
    }
    error make { msg: "fail-closed: unable to resolve BASE_COMMIT via git rev-parse HEAD" }
}

def compute_trusted_blake3 [] {
    let files = (
        glob "workflows/*.ncl"
        | append (glob "workflows/scripts/*.nu")
        | append (glob "benchmarks/mantle-100x/*.ncl")
        | append (glob "benchmarks/mantle-100x/*.nu")
        | uniq
        | sort
    )
    let lines = ($files | each {|f|
        let h = (^b3sum --no-names $f | complete)
        if $h.exit_code != 0 {
            error make { msg: $"fail-closed: b3sum failed on ($f)" }
        }
        $"($h.stdout | str trim)  ($f)"
    })
    let manifest = ($lines | str join "\n")
    let agg = ($manifest | ^b3sum --no-names - | complete)
    if $agg.exit_code != 0 {
        error make { msg: "fail-closed: b3sum aggregate failed" }
    }
    { digest: ($agg.stdout | str trim), manifest: $manifest }
}

def provision_worktree [slug: string] {
    let gc_bin = (which onix-worktree-gc | get -o 0.path | default "")
    if ($gc_bin | is-empty) {
        error make { msg: "fail-closed: onix-worktree-gc not found on PATH" }
    }
    let res = (^$gc_bin new onixresearch/mantle $slug | complete)
    if $res.exit_code != 0 {
        error make { msg: $"fail-closed: onix-worktree-gc new failed for ($slug): ($res.stderr)" }
    }
    let expected = ($env.HOME | path join ".local" "state" "worktrees" "onixresearch" "mantle" $slug)
    if ($expected | path exists) {
        return $expected
    }
    error make { msg: $"fail-closed: provisioned worktree ($expected) does not exist" }
}

def main [] {
    let stdin_text = ($in | default "")
    let repo_root = ($env.MANTLE_REPO_ROOT? | default (pwd) | str trim)
    cd $repo_root

    let stdin_change = (
        $stdin_text
        | parse -r 'FACTORY_CAIRN_CHANGE=(?P<c>[^\s"\\]+)'
        | get -o 0.c
        | default ""
    )
    let cairn_change = ($env.ARENA_CAIRN_CHANGE? | default $stdin_change | default "distribute-rust-compilation-units" | str trim)
    let change_dir = ($repo_root | path join ".cairn" "changes" $cairn_change)
    if not ($change_dir | path exists) {
        error make { msg: $"fail-closed: target Cairn change directory missing: ($change_dir)" }
    }

    let base_commit = (resolve_base_commit)
    let run_id = $"mantle-arena-(date now | format date '%Y%m%dT%H%M%S%f')-($nu.pid)"
    let base_dir = ($env.MANTLE_ARENA_RUN_BASE? | default ($repo_root | path join "target" "mantle-arena") | str trim)
    let run_dir = ($base_dir | path join $run_id)
    let judge_dir = ($run_dir | path join "judge-only")
    mkdir $judge_dir

    # Isolate external operator rubric in judge-only/ (candidates are forbidden from reading judge-only/).
    let ext_rubric = ($env.ARENA_RUBRIC_FILE? | default "" | str trim)
    let rubric_dest = ($judge_dir | path join "rubric.md")
    if not ($ext_rubric | is-empty) {
        if not ($ext_rubric | path exists) {
            error make { msg: $"fail-closed: ARENA_RUBRIC_FILE not found: ($ext_rubric)" }
        }
        open --raw $ext_rubric | save --force $rubric_dest
    } else {
        $"# Mantle Arena Default Architectural Rubric for ($cairn_change)\n1. Functional Core / Imperative Shell purity (#![no_std] *-core boundaries)\n2. Differential parity (mantle-rust-differential & determinism)\n3. Trusted benchmark cohort ratchet improvement (benchmarks/mantle-100x)\n4. Minimal blast radius, Tiger Style & ADR 0058 store capability discipline\n" | save --force $rubric_dest
    }

    let trusted = (compute_trusted_blake3)
    $trusted.manifest | save --force ($run_dir | path join "trusted-tools-blake3.txt")

    # Assemble candidate task prompt from Cairn proposal/design/tasks.
    let proposal_path = ($change_dir | path join "proposal.md")
    let proposal_text = if ($proposal_path | path exists) { (open --raw $proposal_path) } else { "" }
    $"# Arena Architectural Breakthrough Task: ($cairn_change)\n\nTarget Cairn Change: `.cairn/changes/($cairn_change)`\nBase Commit: `($base_commit)`\nRecognized Architectural Cohort: `($ARCHITECTURAL_CAIRN_TARGETS | str join ', ')`\n\n## Proposal Summary\n($proposal_text)\n" | save --force ($run_dir | path join "task.md")

    # Baseline benchmark freeze.
    let baseline_path = ($run_dir | path join "baseline.json")
    let bench_script = ($repo_root | path join "benchmarks" "mantle-100x" "run.nu")
    let bench_res = if ($bench_script | path exists) {
        ^nu $bench_script --out $baseline_path | complete
    } else {
        { exit_code: 1, stdout: "", stderr: $"fail-closed: missing ($bench_script)" }
    }
    if ($bench_res.exit_code != 0) or (not ($baseline_path | path exists)) {
        error make { msg: $"fail-closed: arena baseline benchmark freeze failed: ($bench_res.stderr)" }
    }

    # Provision 3 isolated disposable candidate worktrees.
    let slots = ([1 2 3] | each {|n|
        let slug = $"arena-($run_id)-c($n)"
        let wt = (provision_worktree $slug)
        let slot = {
            candidate_id: $n
            worktree_path: $wt
            worktree_slug: $slug
            task_file: ($run_dir | path join "task.md")
            rationale_out: ($run_dir | path join $"candidate-($n).md")
            abstain_out: ($run_dir | path join $"candidate-($n).abstain")
        }
        $slot | to json | save --force ($run_dir | path join $"candidate-($n)-slot.json")
        $slot
    })

    let started_ms = ((date now | into int) // 1000000)
    {
        schema: "mantle.arena.run-meta.v1"
        run_id: $run_id
        repo_root: $repo_root
        cairn_change: $cairn_change
        base_commit: $base_commit
        run_dir: $run_dir
        rubric_path: $rubric_dest
        trusted_tools_blake3: $trusted.digest
        candidates: $slots
        started_epoch_ms: $started_ms
    } | to json | save --force ($run_dir | path join "run-meta.json")

    print $"RUN_DIR=($run_dir)"
    print $"CAIRN_CHANGE=($cairn_change)"
    print $"BASE_COMMIT=($base_commit)"
    print "ARENA_FRAME=PASS"
}
