#!/usr/bin/env nu
# Node 0 of workflows/mantle-corpus-eval.ncl:
# Preflight, zero-Python/POSIX check, Nickel contract validation, and BLAKE3 corpus binding.

def find-nickel [] {
    let from_path = (which nickel | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return ($from_path | path expand)
    }
    for root in ["/mantle/store", "/nix/store"] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-nickel-*/bin/nickel")
            if not ($hits | is-empty) {
                return ($hits | first | path expand)
            }
        }
    }
    error make { msg: "fail-closed: nickel binary not found on PATH or in {/mantle/store,/nix/store}" }
}

def main [] {
    let _stdin = ($in | default "")
    let nickel_bin = (find-nickel)

    # 1. Zero Python/POSIX check across evals/ and workflows/
    let forbidden = (
        (glob "evals/**/*.py")
        | append (glob "evals/**/*.sh")
        | append (glob "workflows/**/*.py")
        | append (glob "workflows/**/*.sh")
    )
    if not ($forbidden | is-empty) {
        let joined = ($forbidden | str join ", ")
        error make { msg: $"fail-closed: forbidden Python/POSIX files in corpus workflow: ($joined)" }
    }

    # 2. Typecheck + export both corpus Nickel contracts
    for ncl in ["evals/corpus/top100_nix_repos.ncl", "evals/corpus/nixpkgs_slices.ncl", "workflows/mantle-corpus-eval.ncl"] {
        let tc = (^$nickel_bin typecheck $ncl | complete)
        if $tc.exit_code != 0 {
            error make { msg: $"fail-closed: nickel typecheck failed on ($ncl): ($tc.stderr)" }
        }
    }

    let top100_raw = (^$nickel_bin export "evals/corpus/top100_nix_repos.ncl" | complete)
    if $top100_raw.exit_code != 0 {
        error make { msg: $"fail-closed: nickel export top100 failed: ($top100_raw.stderr)" }
    }
    let top100 = ($top100_raw.stdout | from json)
    let repo_count = ($top100.repos | length)
    let unique_count = ($top100.repos | each {|r| $"($r.owner)/($r.repo)" } | uniq | length)
    let pilot_count = ($top100.repos | where pilot | length)
    if $repo_count != 100 or $unique_count != 100 {
        error make { msg: $"fail-closed: expected 100 unique repos, got count=($repo_count) unique=($unique_count)" }
    }
    if $pilot_count != 20 {
        error make { msg: $"fail-closed: expected 20 pilot repos, got ($pilot_count)" }
    }

    let slices_raw = (^$nickel_bin export "evals/corpus/nixpkgs_slices.ncl" | complete)
    if $slices_raw.exit_code != 0 {
        error make { msg: $"fail-closed: nickel export nixpkgs_slices failed: ($slices_raw.stderr)" }
    }
    let slices = ($slices_raw.stdout | from json)

    # 3. BLAKE3 bind all corpus & workflow inputs
    let files = (
        (glob "evals/corpus/*.ncl")
        | append ["workflows/mantle-corpus-eval.ncl"]
        | append (glob "workflows/scripts/corpus-eval-*.nu")
        | uniq
        | sort
    )
    let manifest = (
        $files | each {|f|
            let h = (^b3sum --no-names $f | complete)
            if $h.exit_code != 0 {
                error make { msg: $"fail-closed: b3sum failed on ($f): ($h.stderr)" }
            }
            $"($h.stdout | str trim)  ($f)"
        } | str join "\n"
    )
    let corpus_digest = ($manifest | ^b3sum --no-names - | str trim)

    let commit = (try { ^git rev-parse --short HEAD | str trim } catch { "unknown" })
    let out = {
        schema: "mantle.corpus-eval-preflight.v1",
        ok: true,
        commit: $commit,
        nickel_bin: $nickel_bin,
        corpus_blake3: $corpus_digest,
        bound_files: ($files | length),
        top100_count: $repo_count,
        pilot_count: $pilot_count,
        nixpkgs_eval_top50_count: ($slices.eval_top50_packages | length),
        ratchet_floors: $slices.ratchet_floors,
    }
    print ($out | to json)
}
