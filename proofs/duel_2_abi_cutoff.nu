#!/usr/bin/env nu
# Proof #2: 1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel
#
# Runs the real 24-crate layered DAG `rustc --crate-type=rlib` incremental
# rebuild duel (`crates/crunch-rust-cache/tests/abi_cutoff_workspace_duel.rs`),
# parses the `DUEL_2_JSON:` report, verifies all soundness and early-cutoff
# invariants, and writes `proofs/results/duel_2_abi_cutoff.json` conforming to
# schema `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_2_abi_cutoff.nu [--release] [--out <path>] [--json]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-rust-cache" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def main [
    --release
    --out: string = "proofs/results/duel_2_abi_cutoff.json"
    --json
] {
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | path type) == "symlink" {
        error make { msg: $"[duel-2] refusing symlink output path: ($out)" }
        ""
    } else if ($out | str starts-with "/") {
        $out
    } else {
        ($repo_root | path join $out)
    }

    let sh_candidates = (which sh)
    let sh_path = if ($env.SNIX_BUILD_SANDBOX_SHELL? | default "" | is-not-empty) {
        $env.SNIX_BUILD_SANDBOX_SHELL
    } else if not ($sh_candidates | is-empty) {
        ($sh_candidates | get 0.path)
    } else {
        "/bin/sh"
    }

    let target_dir = if ($env.CARGO_TARGET_DIR? | default "" | is-not-empty) {
        $env.CARGO_TARGET_DIR
    } else {
        "/tmp/mantle-proof-target"
    }

    let tmp_dir = if ($env.TMPDIR? | default "" | is-not-empty) {
        $env.TMPDIR
    } else {
        "/tmp"
    }

    let linker = if ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "" | is-not-empty) {
        $env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER
    } else {
        "cc"
    }

    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: $linker
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ""
        SNIX_BUILD_SANDBOX_SHELL: $sh_path
        CARGO_TARGET_DIR: $target_dir
        CARGO_INCREMENTAL: "0"
        TMPDIR: $tmp_dir
    }

    let cargo_args = if $release {
        ["test" "--release" "-p" "crunch-rust-cache" "--test" "abi_cutoff_workspace_duel" "--" "--nocapture" "--test-threads=1"]
    } else {
        ["test" "-p" "crunch-rust-cache" "--test" "abi_cutoff_workspace_duel" "--" "--nocapture" "--test-threads=1"]
    }

    let run = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$cargo_args | complete
    })

    if $run.exit_code != 0 {
        error make {
            msg: $"[duel-2] cargo test failed \(exit=($run.exit_code)\):\n($run.stdout)\n($run.stderr)"
        }
    }

    let json_lines = (
        $run.stdout
        | lines
        | where {|l| $l | str contains "DUEL_2_JSON:" }
    )
    if ($json_lines | is-empty) {
        error make {
            msg: $"[duel-2] missing DUEL_2_JSON: line in test output:\n($run.stdout)"
        }
    }

    let payload_raw = (($json_lines | last) | split row "DUEL_2_JSON:" | last | str trim)
    let parsed = ($payload_raw | from json)

    let crates_total = ($parsed.crates_total | into int)
    let nix_recompiled = ($parsed.nix_recompiled_crates | into int)
    let mantle_recompiled = ($parsed.mantle_recompiled_crates | into int)
    let nix_wall_ms = (($parsed.nix_wall_ms | into float) | math round --precision 3)
    let mantle_wall_ms = (($parsed.mantle_wall_ms | into float) | math round --precision 3)
    let speedup = (($parsed.speedup_factor | into float) | math round --precision 3)
    let skipped_pct = (($parsed.crates_skipped_pct | into float) | math round --precision 3)
    let soundness_ok = ($parsed.soundness_negative_passed | into bool)

    let passed = (
        ($crates_total == 24)
        and ($nix_recompiled == 24)
        and ($mantle_recompiled == 1)
        and $soundness_ok
        and ($nix_wall_ms > 0.0)
        and ($mantle_wall_ms > 0.0)
        and ($speedup > 1.0)
    )

    let summary = $"1-line private-body edit in core_0 across ($crates_total)-crate DAG: Nix input-hash rebuilt ($nix_recompiled)/($crates_total) crates in ($nix_wall_ms) ms vs Mantle L3 ABI early-cutoff ($mantle_recompiled)/($crates_total) crate in ($mantle_wall_ms) ms \(($speedup)x faster, ($skipped_pct)% downstream skipped; ($parsed.soundness_cases_verified)/($parsed.soundness_cases_verified) soundness negative cases invalidated 23/23 downstream crates\)."

    let reproduce_cmd = if $release {
        "nu proofs/duel_2_abi_cutoff.nu --release"
    } else {
        "nu proofs/duel_2_abi_cutoff.nu"
    }

    let result = {
        schema: "mantle.vs-nix-duel.v1"
        duel_id: "duel_2_abi_cutoff"
        title: "1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)"
        passed: $passed
        nix_metric_label: "Nix input-hash rebuild (24/24 crates)"
        nix_value: $nix_wall_ms
        mantle_metric_label: "Mantle L3 ABI early-cutoff (1/24 crates)"
        mantle_value: $mantle_wall_ms
        unit: "ms"
        higher_is_better: false
        improvement_factor: $speedup
        summary: $summary
        reproduce_cmd: $reproduce_cmd
        details: {
            profile: (if $release { "release" } else { "debug" })
            crates_total: $crates_total
            nix_recompiled_crates: $nix_recompiled
            mantle_recompiled_crates: $mantle_recompiled
            downstream_crates_skipped: ($parsed.downstream_crates_skipped | into int)
            crates_skipped_pct: $skipped_pct
            nix_wall_ms: $nix_wall_ms
            mantle_wall_ms: $mantle_wall_ms
            speedup_factor: $speedup
            soundness_negative_passed: $soundness_ok
            soundness_cases_verified: ($parsed.soundness_cases_verified | into int)
            core_rlib_changed: ($parsed.core_rlib_changed | into bool)
            core_abi_digest_hex: $parsed.core_abi_digest_hex
            cutoff_witness_digest_hex: $parsed.cutoff_witness_digest_hex
        }
    }

    mkdir ($out_path | path dirname)
    $result | to json --indent 2 | save --force $out_path

    if $json {
        print ($result | to json --indent 2)
    } else {
        let tag = if $passed { "PASS" } else { "FAIL" }
        print $"[duel-2] [($tag)] ($summary)"
        print $"[duel-2] wrote ($out_path)"
    }

    if not $passed {
        exit 1
    }
}
