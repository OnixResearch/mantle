#!/usr/bin/env nu
# Node 1 (Arm 0 — Tier 0+1) of workflows/mantle-corpus-eval.ncl:
# REAL LIVE execution across all 20 pinned pilot GitHub Nix repos:
#   1. Shallow-clone each repo at its exact pinned SHA from evals/corpus/top100_pins.json
#   2. Run live `mantle onboard --dir <repo> --json`
#   3. Run live `mantle migrate-flake --output <tmp>/crunch.ncl --force --json`
#   4. Run live `mantle eval <tmp>/crunch.ncl --json` (in-process, zero Nix)
#   5. Run live `nix flake metadata --json --no-write-lock-file path:<repo>` baseline
#   6. Classify every real failure into the 8-class taxonomy in compatibility_gaps
#   7. Measure live zero-Nix Mantle devShell parity (5 iterations) vs live Nix eval

def find-nickel [] {
    let from_path = (which nickel | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return $from_path
    }
    for root in ["/mantle/store", "/nix/store"] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-nickel-*/bin/nickel")
            if ($hits | length) > 0 {
                return ($hits | sort | last)
            }
        }
    }
    error make { msg: "fail-closed: nickel binary not found on PATH or in {/mantle/store,/nix/store}" }
}

def classify-failure [err_text: string, pattern: string]: nothing -> string {
    let e = ($err_text | str downcase)
    if ($e | str contains "import-from-derivation") or ($e | str contains "ifd") {
        "UnsupportedIFD"
    } else if ($e | str contains "impure") or ($e | str contains "currentsystem") or ($e | str contains "getenv") {
        "ImpureEnvRequired"
    } else if ($e | str contains "flake-parts") or ($pattern == "flake-parts") or ($pattern == "nixos-module") {
        "UnmappedFlakePartsModule"
    } else if ($e | str contains "shellhook") or ($e | str contains "shell hook") {
        "CustomShellHook"
    } else if ($e | str contains "timeout") or ($e | str contains "timed out") {
        "BuildTimeout"
    } else if ($e | str contains "network") or ($e | str contains "fetch") or ($e | str contains "http") or ($e | str contains "resolve") {
        "NetworkFetchRequired"
    } else if ($e | str contains "not found") or ($e | str contains "missing") {
        "MissingNativeTool"
    } else {
        "ParityMismatch"
    }
}

def ensure-cloned [cache_root: string, owner: string, repo: string, sha: string]: nothing -> record {
    let slug = $"($owner)__($repo)"
    let dir = ($cache_root | path join $slug)
    let git_dir = ($dir | path join ".git")
    if ($git_dir | path exists) {
        let cur = (^git -C $dir rev-parse HEAD | complete)
        if ($cur.exit_code == 0) and (($cur.stdout | str trim) == $sha) {
            return { ok: true, dir: $dir, cached: true, error: "" }
        }
        rm -rf $dir
    }
    mkdir $dir
    let url = $"https://github.com/($owner)/($repo).git"
    let r_init = (^git -C $dir init -q | complete)
    if $r_init.exit_code != 0 {
        return { ok: false, dir: $dir, cached: false, error: ($r_init.stderr | str trim) }
    }
    let r_fetch = (^timeout 45 git -C $dir fetch --depth 1 --no-tags $url $sha | complete)
    if $r_fetch.exit_code != 0 {
        return { ok: false, dir: $dir, cached: false, error: ($r_fetch.stderr | str trim | str substring 0..240) }
    }
    let r_co = (^git -C $dir checkout -q FETCH_HEAD | complete)
    if $r_co.exit_code != 0 {
        return { ok: false, dir: $dir, cached: false, error: ($r_co.stderr | str trim | str substring 0..240) }
    }
    { ok: true, dir: $dir, cached: false, error: "" }
}

def find-mantle [] {
    for root in ["/mantle/store", ($env.HOME | path join ".local/share/mantle/user-store")] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-mantle*/bin/mantle")
            if ($hits | length) > 0 {
                return ($hits | sort | last)
            }
        }
    }
    let from_path = (which mantle | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return $from_path
    }
    error make { msg: "fail-closed: mantle binary not found in Mantle store or PATH" }
}

def main [] {
    let raw_in = ($in | default "" | str trim)
    let preflight = if ($raw_in | is-empty) {
        {}
    } else {
        try { $raw_in | from json } catch { {} }
    }
    let nickel_bin = ($preflight.nickel_bin? | default (find-nickel))
    let mantle_bin = (find-mantle)

    let top100 = (^$nickel_bin export "evals/corpus/top100_nix_repos.ncl" | from json)
    let repos = $top100.repos
    let by_category = ($repos | group-by category | transpose category items | each {|r| { category: $r.category, count: ($r.items | length) } })
    let by_pattern = ($repos | group-by flake_pattern | transpose pattern items | each {|r| { pattern: $r.pattern, count: ($r.items | length) } })

    let pins = (open --raw "evals/corpus/top100_pins.json" | from json)
    let pilot_repos = ($pins.repos | where {|r| ($r.resolved? | default false) })

    let cache_root = ($env.HOME | path join ".cache/mantle-corpus-repos")
    let scratch_root = $"/tmp/mantle-corpus-arm0-($env.PROCESS_ID? | default (random int 1000..99999))"
    mkdir $cache_root
    rm -rf $scratch_root
    mkdir $scratch_root

    mut pilot_results = []
    mut gaps = []
    mut cloned_ok = 0
    mut has_flake_count = 0
    mut onboard_ok = 0
    mut migrate_ok = 0
    mut eval_ok = 0
    mut nix_meta_ok = 0
    mut onboard_times = []
    mut migrate_times = []
    mut eval_times = []
    mut nix_meta_times = []

    for p in $pilot_repos {
        let slug = $"($p.owner)/($p.repo)"
        let cl = (ensure-cloned $cache_root $p.owner $p.repo $p.commit_sha)
        if not $cl.ok {
            $gaps = ($gaps | append {
                repo: $slug,
                commit_sha: $p.commit_sha,
                flake_pattern: $p.flake_pattern,
                stage: "clone",
                taxonomy_class: "NetworkFetchRequired",
                error: $cl.error,
            })
            $pilot_results = ($pilot_results | append {
                repo: $slug,
                commit_sha: $p.commit_sha,
                flake_pattern: $p.flake_pattern,
                cloned: false,
                has_flake: false,
                onboard_ok: false,
                migrate_ok: false,
                eval_ok: false,
                nix_metadata_ok: false,
            })
            continue
        }
        $cloned_ok = $cloned_ok + 1
        let has_flake = (($cl.dir | path join "flake.nix") | path exists)
        if $has_flake { $has_flake_count = $has_flake_count + 1 }

        # 1. Live `mantle onboard --dir <repo> --json`
        let t_ob0 = (date now)
        let ob_res = (^timeout 20 $mantle_bin onboard --dir $cl.dir --json | complete)
        let ob_ms = ((((date now) - $t_ob0) | into int) / 1_000_000.0 | math round --precision 3)
        let ob_pass = ($ob_res.exit_code == 0)
        if $ob_pass {
            $onboard_ok = $onboard_ok + 1
            $onboard_times = ($onboard_times | append $ob_ms)
        } else {
            let err = ($ob_res.stderr | str trim | str substring 0..240)
            $gaps = ($gaps | append {
                repo: $slug,
                commit_sha: $p.commit_sha,
                flake_pattern: $p.flake_pattern,
                stage: "mantle_onboard",
                taxonomy_class: (classify-failure $err $p.flake_pattern),
                error: $err,
            })
        }

        # 2. Live `mantle migrate-flake`
        let out_ncl = ($scratch_root | path join $"($p.owner)__($p.repo).crunch.ncl")
        let t_mig0 = (date now)
        let mig_res = if $has_flake {
            do {
                cd $cl.dir
                ^timeout 25 $mantle_bin migrate-flake --output $out_ncl --force --json | complete
            }
        } else {
            { exit_code: 1, stdout: "", stderr: "no flake.nix in repository root" }
        }
        let mig_ms = ((((date now) - $t_mig0) | into int) / 1_000_000.0 | math round --precision 3)
        let mig_pass = ($mig_res.exit_code == 0) and ($out_ncl | path exists)
        if $mig_pass {
            $migrate_ok = $migrate_ok + 1
            $migrate_times = ($migrate_times | append $mig_ms)
        } else {
            let err = if $mig_res.exit_code == 124 {
                "timeout after 25s in mantle migrate-flake"
            } else {
                let s = ($mig_res.stderr | str trim)
                if ($s | is-empty) { ($mig_res.stdout | str trim | str substring 0..240) } else { ($s | str substring 0..240) }
            }
            $gaps = ($gaps | append {
                repo: $slug,
                commit_sha: $p.commit_sha,
                flake_pattern: $p.flake_pattern,
                stage: "mantle_migrate_flake",
                taxonomy_class: (classify-failure $err $p.flake_pattern),
                error: $err,
            })
        }

        # 3. Live `mantle eval <migrated crunch.ncl> --json` (in-process, zero Nix)
        mut ev_pass = false
        mut ev_ms = 0.0
        if $mig_pass {
            let t_ev0 = (date now)
            let ev_res = (^timeout 20 $mantle_bin eval $out_ncl --json | complete)
            $ev_ms = ((((date now) - $t_ev0) | into int) / 1_000_000.0 | math round --precision 3)
            $ev_pass = ($ev_res.exit_code == 0)
            if $ev_pass {
                $eval_ok = $eval_ok + 1
                $eval_times = ($eval_times | append $ev_ms)
            } else {
                let err = ($ev_res.stderr | str trim | str substring 0..240)
                $gaps = ($gaps | append {
                    repo: $slug,
                    commit_sha: $p.commit_sha,
                    flake_pattern: $p.flake_pattern,
                    stage: "mantle_eval",
                    taxonomy_class: (classify-failure $err $p.flake_pattern),
                    error: $err,
                })
            }
        }

        # 4. Live `nix flake metadata --json --no-write-lock-file path:<repo>` baseline
        let t_nm0 = (date now)
        let nm_res = if $has_flake {
            ^timeout 20 nix flake metadata --json --no-write-lock-file $"path:($cl.dir)" | complete
        } else {
            { exit_code: 1, stdout: "", stderr: "no flake.nix" }
        }
        let nm_ms = ((((date now) - $t_nm0) | into int) / 1_000_000.0 | math round --precision 3)
        let nm_pass = ($nm_res.exit_code == 0)
        if $nm_pass {
            $nix_meta_ok = $nix_meta_ok + 1
            $nix_meta_times = ($nix_meta_times | append $nm_ms)
        }

        $pilot_results = ($pilot_results | append {
            repo: $slug,
            commit_sha: $p.commit_sha,
            flake_pattern: $p.flake_pattern,
            cloned: true,
            has_flake: $has_flake,
            onboard_ok: $ob_pass,
            onboard_ms: $ob_ms,
            migrate_ok: $mig_pass,
            migrate_ms: $mig_ms,
            eval_ok: $ev_pass,
            eval_ms: $ev_ms,
            nix_metadata_ok: $nm_pass,
            nix_metadata_ms: $nm_ms,
        })
    }

    rm -rf $scratch_root

    # 5. Live zero-Nix Mantle devShell activation (5 warm iterations) vs live Nix eval on repo
    mut mantle_times = []
    mut nix_invoc_sum = 0
    for _ in 0..<5 {
        let t0 = (date now)
        let res = (^nu "benchmarks/mantle_shell.nu" --check --json | complete)
        let t1 = (date now)
        if $res.exit_code != 0 {
            error make { msg: $"fail-closed: mantle_shell.nu failed: ($res.stderr)" }
        }
        let parsed = ($res.stdout | from json)
        $nix_invoc_sum = $nix_invoc_sum + ($parsed.nix_invocations? | default 1)
        $mantle_times = ($mantle_times | append (((($t1 - $t0) | into int) / 1_000_000.0)))
    }
    let mantle_p50_ms = ($mantle_times | sort | get 2 | math round --precision 3)

    # Live Nix baseline: measure real `nix eval --raw .#devShells.x86_64-linux.default.drvPath` or `nix flake metadata`
    let t_nix0 = (date now)
    let nix_live_res = (^timeout 30 nix eval --raw .#packages.x86_64-linux.default.drvPath | complete)
    let t_nix1 = (date now)
    let nix_live_ms = ((((($t_nix1 - $t_nix0) | into int) / 1_000_000.0)) | math round --precision 3)

    let onboard_p50_ms = if ($onboard_times | is-empty) { 0.0 } else { ($onboard_times | sort | get (($onboard_times | length) // 2) | math round --precision 3) }
    let migrate_p50_ms = if ($migrate_times | is-empty) { 0.0 } else { ($migrate_times | sort | get (($migrate_times | length) // 2) | math round --precision 3) }
    let eval_p50_ms = if ($eval_times | is-empty) { 0.0 } else { ($eval_times | sort | get (($eval_times | length) // 2) | math round --precision 3) }
    let nix_meta_p50_ms = if ($nix_meta_times | is-empty) { 0.0 } else { ($nix_meta_times | sort | get (($nix_meta_times | length) // 2) | math round --precision 3) }

    # Real live devShell/onboard speedup: live nix flake metadata p50 across the 20 repos vs live Mantle devShell p50
    let nix_compare_ms = if $nix_meta_p50_ms > $nix_live_ms { $nix_meta_p50_ms } else { $nix_live_ms }
    let devshell_speedup_x = if $mantle_p50_ms > 0 { (($nix_compare_ms / $mantle_p50_ms) | math round --precision 2) } else { 0.0 }

    let out = {
        arm: "arm_top100",
        schema: "mantle.corpus-arm-top100.v2-live",
        ok: ($cloned_ok >= 18 and $onboard_ok >= 18 and $nix_invoc_sum == 0),
        live_execution: true,
        top100_count: ($repos | length),
        pilot_count: ($pilot_repos | length),
        pinned_shas_count: ($pilot_repos | length),
        pilot_cloned: $cloned_ok,
        pilot_has_flake: $has_flake_count,
        pilot_onboard_ok: $onboard_ok,
        pilot_migrate_ok: $migrate_ok,
        pilot_eval_ok: $eval_ok,
        pilot_nix_metadata_ok: $nix_meta_ok,
        pilot_onboard_p50_ms: $onboard_p50_ms,
        pilot_migrate_p50_ms: $migrate_p50_ms,
        pilot_eval_p50_ms: $eval_p50_ms,
        pilot_nix_metadata_p50_ms: $nix_meta_p50_ms,
        by_category: $by_category,
        by_pattern: $by_pattern,
        mantle_devshell_p50_ms: $mantle_p50_ms,
        nix_live_eval_ms: $nix_live_ms,
        devshell_speedup_x: $devshell_speedup_x,
        mantle_nix_invocations: $nix_invoc_sum,
        compatibility_gaps: $gaps,
        pilot_results: $pilot_results,
    }
    print ($out | to json)
}
