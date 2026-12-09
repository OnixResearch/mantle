# Node 0 of workflows/mantle-100x-verify.ncl: Preflight, zero-Python/POSIX check & BLAKE3 candidate binding.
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
    error make { msg: "fail-closed: unable to resolve candidate commit via jj or git" }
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
    if ($files | is-empty) {
        error make { msg: "fail-closed: no trusted workflow or benchmark files found to hash" }
    }
    let lines = ($files | each {|f|
        let h = (^b3sum --no-names $f | complete)
        if ($h.exit_code != 0) {
            error make { msg: $"fail-closed: b3sum failed on ($f): ($h.stderr)" }
        }
        $"($h.stdout | str trim)  ($f)"
    })
    let manifest = ($lines | str join "\n")
    let agg = ($manifest | ^b3sum --no-names - | complete)
    if ($agg.exit_code != 0) {
        error make { msg: $"fail-closed: b3sum aggregate digest failed: ($agg.stderr)" }
    }
    {
        digest: ($agg.stdout | str trim)
        manifest: $manifest
        file_count: ($files | length)
    }
}

def main [] {
    let _stdin = ($in | default "")
    let repo_root = ($env.MANTLE_REPO_ROOT? | default (pwd) | str trim)
    cd $repo_root

    let commit = (resolve_candidate_commit)
    let run_id = $"mantle-verify-100x-(date now | format date '%Y%m%dT%H%M%S%f')-($nu.pid)"
    let base_dir = ($env.MANTLE_VERIFY_RUN_BASE? | default ($repo_root | path join "target" "mantle-100x-verify") | str trim)
    let run_dir = ($env.MANTLE_VERIFY_RUN_DIR? | default ($base_dir | path join $run_id) | str trim)
    mkdir $run_dir

    # Enforce zero .py/.sh files under workflows/ and benchmarks/mantle-100x/.
    let forbidden = (
        glob "workflows/**/*.{py,sh}"
        | append (glob "benchmarks/mantle-100x/**/*.{py,sh}")
    )
    if not ($forbidden | is-empty) {
        error make { msg: $"fail-closed: forbidden Python/POSIX files detected: ($forbidden | to json -r)" }
    }

    let trusted = (compute_trusted_blake3)
    $trusted.manifest | save --force ($run_dir | path join "trusted-tools-blake3.txt")

    let started_ms = ((date now | into int) // 1000000)
    {
        schema: "mantle.verify-100x.run-meta.v1"
        run_id: $run_id
        candidate_commit: $commit
        run_dir: $run_dir
        repo_root: $repo_root
        trusted_tools_blake3: $trusted.digest
        trusted_file_count: $trusted.file_count
        started_epoch_ms: $started_ms
    } | to json | save --force ($run_dir | path join "run-meta.json")

    print $"MANTLE_VERIFY_RUN_DIR=($run_dir)"
    print $"MANTLE_VERIFY_RUN_ID=($run_id)"
    print $"MANTLE_TRUSTED_TOOLS_BLAKE3=($trusted.digest)"
    print "MANTLE_VERIFY_PREFLIGHT=PASS"
}
