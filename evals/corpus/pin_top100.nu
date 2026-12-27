#!/usr/bin/env nu
# Pure-Nushell SHA pinner for evals/corpus/top100_nix_repos.ncl.
# Resolves exact default-branch commit SHAs via `git ls-remote` (no GitHub API token required)
# and writes evals/corpus/top100_pins.json for deterministic offline Iroh CA mirroring.
#
# Usage:
#   nu evals/corpus/pin_top100.nu --pilot-only
#   nu evals/corpus/pin_top100.nu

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

def main [--pilot-only] {
    let nickel_bin = (find-nickel)
    let corpus = (^$nickel_bin export "evals/corpus/top100_nix_repos.ncl" | from json)
    let targets = if $pilot_only {
        $corpus.repos | where pilot
    } else {
        $corpus.repos
    }

    mut pinned = []
    for r in $targets {
        let url = $"https://github.com/($r.owner)/($r.repo).git"
        let res = (^git ls-remote $url HEAD | complete)
        let sha = if $res.exit_code == 0 {
            ($res.stdout | str trim | split row "\t" | get -o 0 | default "")
        } else {
            ""
        }
        $pinned = ($pinned | append {
            rank: $r.rank,
            owner: $r.owner,
            repo: $r.repo,
            category: $r.category,
            flake_pattern: $r.flake_pattern,
            pilot: $r.pilot,
            commit_sha: $sha,
            resolved: (not ($sha | is-empty)),
        })
    }

    let ok_cnt = ($pinned | where resolved | length)
    let out = {
        schema: "mantle.corpus-top100-pins.v1",
        pilot_only: $pilot_only,
        total: ($pinned | length),
        resolved: $ok_cnt,
        repos: $pinned,
    }
    $out | to json --indent 2 | save --force "evals/corpus/top100_pins.json"
    print $"Pinned ($ok_cnt)/($pinned | length) repos to evals/corpus/top100_pins.json"
}
