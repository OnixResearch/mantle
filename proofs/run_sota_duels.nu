#!/usr/bin/env nu
# 1-Command Orchestrator for all 4 SOTA Mantle vs. Nix Proof Duels (Duels 18..21).
#
# Runs duels 18..21 sequentially, validates every `mantle.vs-nix-duel.v1` receipt
# fail-closed (`passed == true`, exact schema & duel_id match, finite positive factors),
# computes the geometric mean improvement factor and SHA-256 content fingerprint,
# writes:
#   - `proofs/results/sota-proof-bundle.json` (`mantle.sota-vs-nix-bundle.v1`)
#   - `proofs/results/SOTA_SCOREBOARD.md`
# and prints the complete GitHub-Markdown scoreboard.
#
# Usage:
#   nu proofs/run_sota_duels.nu [--release]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "proofs" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def format-factor [factor: float]: nothing -> string {
    if $factor >= 1000.0 {
        let rounded = ($factor | math round --precision 0 | into int)
        $"($rounded)x"
    } else {
        let rounded = ($factor | math round --precision 2)
        $"($rounded)x"
    }
}

def validate-receipt [receipt_path: string, expected_id: string]: nothing -> record {
    if not ($receipt_path | path exists) {
        error make { msg: $"[run_sota_duels] missing receipt: ($receipt_path)" }
    }
    if ($receipt_path | path type) != "file" {
        error make { msg: $"[run_sota_duels] receipt is not a regular file: ($receipt_path)" }
    }
    let parsed = (open --raw $receipt_path | from json)
    let schema = ($parsed.schema? | default "")
    if $schema != "mantle.vs-nix-duel.v1" {
        error make {
            msg: $"[run_sota_duels] ($expected_id) invalid schema '($schema)', expected 'mantle.vs-nix-duel.v1'"
        }
    }
    let duel_id = ($parsed.duel_id? | default "")
    if $duel_id != $expected_id {
        error make {
            msg: $"[run_sota_duels] receipt ($receipt_path) declares duel_id '($duel_id)', expected '($expected_id)'"
        }
    }
    let passed = ($parsed.passed? | default false)
    if not $passed {
        error make {
            msg: $"[run_sota_duels] duel ($expected_id) reported passed=false"
        }
    }
    for req_field in ["title" "nix_metric_label" "mantle_metric_label" "unit" "summary" "reproduce_cmd"] {
        let val = ($parsed | get -o $req_field | default "" | into string | str trim)
        if ($val | is-empty) {
            error make {
                msg: $"[run_sota_duels] duel ($expected_id) missing required field '($req_field)'"
            }
        }
    }
    let factor = ($parsed.improvement_factor? | default 0.0 | into float)
    if $factor <= 0.0 {
        error make {
            msg: $"[run_sota_duels] duel ($expected_id) improvement_factor must be > 0, got ($factor)"
        }
    }
    $parsed
}

def render-scoreboard [bundle: record]: nothing -> string {
    mut lines = [
        "# Mantle vs. Nix SOTA Proof Scoreboard (Duels 18..21)"
        ""
        $"- **Schema**: `($bundle.schema)`"
        $"- **Verdict**: **($bundle.verdict)** \(($bundle.duels_passed)/($bundle.duels_total) SOTA Proof Duels Verified\)"
        $"- **Commit**: `($bundle.commit_sha)` | **Code Tree Clean**: `($bundle.code_tree_dirty == false)` | **UTC**: `($bundle.timestamp_utc)`"
        $"- **All-4 Geometric Mean Factor** *\(mixed units: ms incremental/ingest + wire bytes\)*: **($bundle.all_duels_geometric_mean_factor | math round --precision 2)x**"
        $"- **Content Fingerprint**: `($bundle.content_fingerprint)`"
        ""
        "| Duel | Title | Nix Baseline | Mantle Result | Factor | Verdict |"
        "| :--- | :--- | ---: | ---: | ---: | :---: |"
    ]

    for d in $bundle.duels {
        let factor_str = (format-factor ($d.improvement_factor | into float))
        let verdict_str = if $d.passed { "PASS" } else { "FAIL" }
        let row = $"| `($d.duel_id)` | ($d.title) | ($d.nix_value) ($d.unit) | ($d.mantle_value) ($d.unit) | **($factor_str)** | **($verdict_str)** |"
        $lines = ($lines | append $row)
    }

    $lines = ($lines | append "")
    $lines = ($lines | append "## Per-Duel Verification Summaries")
    $lines = ($lines | append "")

    for d in $bundle.duels {
        $lines = ($lines | append $"### `($d.duel_id)` — ($d.title)")
        $lines = ($lines | append "")
        $lines = ($lines | append $"- **Summary**: ($d.summary)")
        $lines = ($lines | append $"- **Reproduce**: `($d.reproduce_cmd)`")
        $lines = ($lines | append "")
    }

    ($lines | str join "\n") + "\n"
}

def main [--release] {
    let t0 = (date now)
    let root = (resolve-repo-root)
    let results_dir = ($root | path join "proofs" "results")
    let out_json = ($results_dir | path join "sota-proof-bundle.json")
    let out_md = ($results_dir | path join "SOTA_SCOREBOARD.md")

    mkdir $results_dir

    let sh_candidates = (which sh)
    let default_sh = if ($sh_candidates | is-empty) { "/bin/sh" } else { $sh_candidates | get 0.path }
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc")
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default "")
        SNIX_BUILD_SANDBOX_SHELL: ($env.SNIX_BUILD_SANDBOX_SHELL? | default $default_sh)
        CARGO_TARGET_DIR: ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-sota-proof-target")
        CARGO_INCREMENTAL: ($env.CARGO_INCREMENTAL? | default "0")
        TMPDIR: ($env.TMPDIR? | default "/tmp")
    }

    let duels = [
        { id: "duel_18_sota_10k_catalog_eval", script: "proofs/duel_18_sota_10k_catalog_eval.nu" }
        { id: "duel_19_sota_128crate_rust", script: "proofs/duel_19_sota_128crate_rust.nu" }
        { id: "duel_20_sota_loopback_cache", script: "proofs/duel_20_sota_loopback_cache.nu" }
        { id: "duel_21_sota_real_nixpkgs_closure", script: "proofs/duel_21_sota_real_nixpkgs_closure.nu" }
    ]

    let mode_label = if $release { "release" } else { "debug" }
    print $"=== Mantle vs. Nix SOTA Proof Suite: Running All 4 Proof Duels \(Duels 18..21, mode=($mode_label)\) ==="

    let verified_receipts = (with-env $cargo_env {
        cd $root
        mut receipts = []

        for duel in $duels {
            let script_path = ($root | path join $duel.script)
            if not ($script_path | path exists) {
                error make { msg: $"[run_sota_duels] missing duel script: ($script_path)" }
            }
            print $"\n--- Running ($duel.id) \(($duel.script)\) ---"
            let duel_t0 = (date now)
            let args = if $release {
                [$script_path "--release"]
            } else {
                [$script_path]
            }
            ^nu ...$args
            let duel_t1 = (date now)
            let duel_ms = ((($duel_t1 - $duel_t0) / 1ms) | math round --precision 1)
            let receipt_path = ($results_dir | path join $"($duel.id).json")
            let receipt = (validate-receipt $receipt_path $duel.id)
            $receipts = ($receipts | append $receipt)
            print $"--- Completed ($duel.id) in ($duel_ms)ms ---"
        }

        $receipts
    })

    let duels_total = ($duels | length)
    let duels_passed = ($verified_receipts | where passed | length)
    let all_passed = ($duels_passed == $duels_total)

    let log_factors = ($verified_receipts | each {|r| ($r.improvement_factor | into float | math ln) })
    let mean_log = ($log_factors | math avg)
    let geo_mean = (($mean_log | math exp) | math round --precision 4)

    let fingerprint_payload = ($verified_receipts | to json --raw)
    let fingerprint = $"sha256:($fingerprint_payload | hash sha256)"
    let commit_sha = (^git -C $root rev-parse HEAD | str trim)
    let dirty_code_out = (^git -C $root status --porcelain --untracked-files=no -- . ":!proofs/results" | str trim)
    let code_tree_dirty = ($dirty_code_out | is-not-empty)
    let timestamp_utc = (date now | date to-timezone UTC | format date "%Y-%m-%dT%H:%M:%SZ")

    let bundle = {
        schema: "mantle.sota-vs-nix-bundle.v1"
        verdict: (if $all_passed { "PASS" } else { "FAIL" })
        passed: $all_passed
        commit_sha: $commit_sha
        code_tree_dirty: $code_tree_dirty
        timestamp_utc: $timestamp_utc
        profile: $mode_label
        duels_passed: $duels_passed
        duels_total: $duels_total
        all_duels_geometric_mean_factor: $geo_mean
        content_fingerprint: $fingerprint
        duels: $verified_receipts
    }

    let scoreboard_md = (render-scoreboard $bundle)
    $bundle | to json --indent 2 | save --force $out_json
    $scoreboard_md | save --force $out_md

    let t1 = (date now)
    let total_s = ((($t1 - $t0) / 1sec) | math round --precision 2)
    print $"\n=== SOTA Proof Suite Verified in ($total_s)s ==="
    print $"  Bundle JSON: ($out_json)"
    print $"  Scoreboard:  ($out_md)\n"
    print $scoreboard_md

    if not $all_passed {
        exit 1
    }
}
