# Node 0 of workflows/mantle-hillclimb.ncl:
# Baseline freeze, BLAKE3 trusted-tools hash, disposable onix-worktree-gc worktree, narrow kiln_fence & decisions.tsv init.
# Pure Nushell (zero Python, zero POSIX).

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
        error make { msg: "fail-closed: onix-worktree-gc not found on PATH (never create ad-hoc worktrees)" }
    }
    let res = (^$gc_bin new onixresearch/mantle $slug | complete)
    if $res.exit_code != 0 {
        error make { msg: $"fail-closed: onix-worktree-gc new failed: ($res.stderr)" }
    }
    let expected = ($env.HOME | path join ".local" "state" "worktrees" "onixresearch" "mantle" $slug)
    if ($expected | path exists) {
        return $expected
    }
    let parsed = ($res.stdout | lines | where {|l| $l | str contains $slug } | last | default "" | str trim)
    if not ($parsed | is-empty) and ($parsed | path exists) {
        return $parsed
    }
    error make { msg: $"fail-closed: provisioned worktree path not found for slug ($slug)" }
}

def acquire_narrow_fence [run_id: string, scope: string] {
    let skip = (($env.MANTLE_HILLCLIMB_SKIP_CLAIM? | default "0") == "1")
    if $skip or ($scope | is-empty) {
        return { claim_id: "", fence: 0, scope: $scope, acquired: false }
    }
    let kf = (which kiln-fleet | get -o 0.path | default "")
    if ($kf | is-empty) {
        return { claim_id: "", fence: 0, scope: $scope, acquired: false }
    }
    let res = (
        ^$kf claim
            --scope $"onixresearch/mantle ($scope)"
            --tool "mantle-hillclimb"
            --session $run_id
            --purpose $"mantle-hillclimb single-hypothesis Pareto run ($run_id)"
            --lease-minutes 45
        | complete
    )
    if $res.exit_code != 0 {
        error make { msg: $"fail-closed: narrow kiln-fleet claim failed for scope ($scope): ($res.stderr)" }
    }
    let parsed = (try { $res.stdout | from json } catch { {} })
    {
        claim_id: ($parsed.claim_id? | default ($parsed.id? | default "") | into string)
        fence: ($parsed.fence? | default 0 | into int)
        scope: $scope
        acquired: true
    }
}

def main [] {
    let stdin_text = ($in | default "")
    let repo_root = ($env.MANTLE_REPO_ROOT? | default (pwd) | str trim)
    cd $repo_root

    let base_commit = (resolve_base_commit)
    let run_id = $"mantle-hc-(date now | format date '%Y%m%dT%H%M%S%f')-($nu.pid)"
    let base_dir = ($env.MANTLE_HILLCLIMB_RUN_BASE? | default ($repo_root | path join "target" "mantle-hillclimb") | str trim)
    let run_dir = ($base_dir | path join $run_id)
    mkdir $run_dir

    # Optional scope extracted from upstream factory-loop stdin or env.
    let stdin_scope = (
        $stdin_text
        | parse -r 'FACTORY_SCOPE=(?P<s>[^\s"\\]+)'
        | get -o 0.s
        | default ""
    )
    let scope = ($env.MANTLE_HILLCLIMB_SCOPE? | default $stdin_scope | str trim)

    let trusted = (compute_trusted_blake3)
    $trusted.manifest | save --force ($run_dir | path join "trusted-tools-blake3.txt")

    let decisions_tsv = ($env.MANTLE_DECISIONS_TSV? | default ($base_dir | path join "decisions.tsv") | str trim)
    if not ($decisions_tsv | path exists) {
        "timestamp_utc\trun_id\tbase_commit\thypothesis\tverdict\tpareto_summary\treason\n" | save --force $decisions_tsv
    }

    # Recall recent negative-memory notes from mneme (read-only, best-effort).
    let mneme_bin = (which mneme | get -o 0.path | default "")
    if not ($mneme_bin | is-empty) {
        let m = (^$mneme_bin memory list | complete)
        let note = if $m.exit_code == 0 { $m.stdout } else { $"mneme_recall_unavailable: ($m.stderr)" }
        $note | save --force ($run_dir | path join "mneme-recall.txt")
    } else {
        "unavailable_lab_tool: mneme binary not on PATH\n" | save --force ($run_dir | path join "mneme-recall.txt")
    }

    let slug = $"hc-($run_id)"
    let worktree_path = (provision_worktree $slug)
    let fence_info = (acquire_narrow_fence $run_id $scope)

    # Freeze trusted baseline benchmark cohort inside the disposable worktree.
    let baseline_path = ($run_dir | path join "baseline.json")
    let bench_script = ($worktree_path | path join "benchmarks" "mantle-100x" "run.nu")
    let bench_res = if ($bench_script | path exists) {
        do { cd $worktree_path; ^nu $bench_script --out $baseline_path | complete }
    } else {
        { exit_code: 1, stdout: "", stderr: $"fail-closed: missing ($bench_script)" }
    }
    if ($bench_res.exit_code != 0) or (not ($baseline_path | path exists)) {
        error make { msg: $"fail-closed: baseline benchmark freeze failed: ($bench_res.stderr)" }
    }

    let started_ms = ((date now | into int) // 1000000)
    {
        schema: "mantle.hillclimb.run-meta.v1"
        run_id: $run_id
        repo_root: $repo_root
        base_commit: $base_commit
        run_dir: $run_dir
        worktree_path: $worktree_path
        worktree_slug: $slug
        decisions_tsv: $decisions_tsv
        trusted_tools_blake3: $trusted.digest
        kiln_claim_id: $fence_info.claim_id
        kiln_fence: $fence_info.fence
        kiln_scope: $fence_info.scope
        kiln_claim_acquired: $fence_info.acquired
        started_epoch_ms: $started_ms
    } | to json | save --force ($run_dir | path join "run-meta.json")

    print $"RUN_DIR=($run_dir)"
    print $"WORKTREE_PATH=($worktree_path)"
    print $"BASE_COMMIT=($base_commit)"
    print $"KILN_FENCE=($fence_info.fence)"
    print $"DECISIONS_TSV=($decisions_tsv)"
    print "HILLCLIMB_INIT=PASS"
}
