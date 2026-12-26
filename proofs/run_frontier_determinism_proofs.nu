#!/usr/bin/env nu
# 1-Command Orchestrator for all 5 Frontier Determinism Proof Duels (Duels 13..17).
#
# Runs duels 13..17 sequentially, validates every `mantle.vs-nix-duel.v1` receipt
# fail-closed (`passed == true`, exact schema & duel_id match, finite positive factors),
# writes:
#   - `proofs/results/frontier-proof-bundle.json` (`mantle.frontier-determinism-bundle.v1`)
#   - `proofs/results/FRONTIER_SCOREBOARD.md`
# and prints the complete GitHub-Markdown scoreboard.
#
# Usage:
#   nu proofs/run_frontier_determinism_proofs.nu [--release]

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
        error make { msg: $"[run_frontier_determinism_proofs] missing receipt: ($receipt_path)" }
    }
    if ($receipt_path | path type) != "file" {
        error make { msg: $"[run_frontier_determinism_proofs] receipt is not a regular file: ($receipt_path)" }
    }
    let parsed = (open --raw $receipt_path | from json)
    let schema = ($parsed.schema? | default "")
    if $schema != "mantle.vs-nix-duel.v1" {
        error make {
            msg: $"[run_frontier_determinism_proofs] ($expected_id) invalid schema '($schema)', expected 'mantle.vs-nix-duel.v1'"
        }
    }
    let duel_id = ($parsed.duel_id? | default "")
    if $duel_id != $expected_id {
        error make {
            msg: $"[run_frontier_determinism_proofs] receipt ($receipt_path) declares duel_id '($duel_id)', expected '($expected_id)'"
        }
    }
    let passed = ($parsed.passed? | default false)
    if not $passed {
        error make {
            msg: $"[run_frontier_determinism_proofs] duel ($expected_id) reported passed=false"
        }
    }
    for req_field in ["title" "nix_metric_label" "mantle_metric_label" "unit" "summary" "reproduce_cmd"] {
        let val = ($parsed | get -o $req_field | default "" | into string | str trim)
        if ($val | is-empty) {
            error make {
                msg: $"[run_frontier_determinism_proofs] duel ($expected_id) missing required field '($req_field)'"
            }
        }
    }
    let factor = ($parsed.improvement_factor? | default 0.0 | into float)
    if $factor <= 0.0 {
        error make {
            msg: $"[run_frontier_determinism_proofs] duel ($expected_id) improvement_factor must be > 0, got ($factor)"
        }
    }
    $parsed
}

def render-scoreboard [bundle: record]: nothing -> string {
    mut lines = [
        "# Mantle Frontier Determinism Proof Scoreboard (Duels 13..17)"
        ""
        $"- **Schema**: `($bundle.schema)`"
        $"- **Verdict**: **($bundle.verdict)** \(($bundle.duels_passed)/($bundle.duels_total) Frontier Proof Duels Verified\)"
        $"- **Geometric Mean Advantage**: **($bundle.all_duels_geometric_mean_factor | math round --precision 2)x**"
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
    let out_json = ($results_dir | path join "frontier-proof-bundle.json")
    let out_md = ($results_dir | path join "FRONTIER_SCOREBOARD.md")

    mkdir $results_dir

    let sh_candidates = (which sh)
    let default_sh = if ($sh_candidates | is-empty) { "/bin/sh" } else { $sh_candidates | get 0.path }
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc")
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default "")
        SNIX_BUILD_SANDBOX_SHELL: ($env.SNIX_BUILD_SANDBOX_SHELL? | default $default_sh)
        CARGO_TARGET_DIR: ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-frontier-proof-target")
        CARGO_INCREMENTAL: ($env.CARGO_INCREMENTAL? | default "0")
        TMPDIR: ($env.TMPDIR? | default "/tmp")
    }

    let duels = [
        { id: "duel_13_admission_waist", script: "proofs/duel_13_admission_waist.nu" }
        { id: "duel_14_syscall_entropy_virt", script: "proofs/duel_14_syscall_entropy_virt.nu" }
        { id: "duel_15_selfhost_ddc", script: "proofs/duel_15_selfhost_ddc.nu" }
        { id: "duel_16_deterministic_wasi", script: "proofs/duel_16_deterministic_wasi.nu" }
        { id: "duel_17_formal_merkle_ledger", script: "proofs/duel_17_formal_merkle_ledger.nu" }
    ]

    let mode_label = if $release { "release" } else { "debug" }
    print $"=== Mantle Frontier Determinism: Running All 5 Proof Duels \(Duels 13..17, mode=($mode_label)\) ==="

    let verified_receipts = (with-env $cargo_env {
        cd $root
        mut receipts = []

        for duel in $duels {
            let script_path = ($root | path join $duel.script)
            if not ($script_path | path exists) {
                error make { msg: $"[run_frontier_determinism_proofs] missing duel script: ($script_path)" }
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

    let bundle = {
        schema: "mantle.frontier-determinism-bundle.v1"
        verdict: (if $all_passed { "PASS" } else { "FAIL" })
        passed: $all_passed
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
    print $"\n=== Frontier Determinism Proof Suite Verified in ($total_s)s ==="
    print $"  Bundle JSON: ($out_json)"
    print $"  Scoreboard:  ($out_md)\n"
    print $scoreboard_md

    if not $all_passed {
        exit 1
    }
}
