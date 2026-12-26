#!/usr/bin/env nu
# SOTA Benchmark #2 / Duel 19: 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel
# (Nix/Crane Derivation Input-Hash Full Rebuild vs Mantle L3 Sound Public-ABI Early-Cutoff)
#
# Runs the real 128-crate 4-tier DAG `rustc --edition=2024 --crate-type=rlib -D warnings`
# incremental rebuild duel (`crates/crunch-rust-cache/tests/sota_128crate_monorepo_duel.rs`),
# parses the `DUEL_19_JSON:` report, verifies all early-cutoff and 4/4 soundness-negative
# invariants, and writes `proofs/results/duel_19_sota_128crate_rust.json` conforming to
# schema `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_19_sota_128crate_rust.nu [--release] [--out <path>] [--json]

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
    --out: string = "proofs/results/duel_19_sota_128crate_rust.json"
    --json
] {
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | path type) == "symlink" {
        error make { msg: $"[duel-19] refusing symlink output path: ($out)" }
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
        [
            "test" "--release" "-p" "crunch-rust-cache" "--test" "sota_128crate_monorepo_duel"
            "--" "--nocapture" "--test-threads=1"
        ]
    } else {
        [
            "test" "-p" "crunch-rust-cache" "--test" "sota_128crate_monorepo_duel"
            "--" "--nocapture" "--test-threads=1"
        ]
    }

    let run = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$cargo_args | complete
    })

    if $run.exit_code != 0 {
        error make {
            msg: $"[duel-19] cargo test failed \(exit=($run.exit_code)\):\n($run.stdout)\n($run.stderr)"
        }
    }

    let json_lines = (
        $run.stdout
        | lines
        | where {|l| $l | str contains "DUEL_19_JSON:" }
    )
    if ($json_lines | is-empty) {
        error make {
            msg: $"[duel-19] missing DUEL_19_JSON: line in test output:\n($run.stdout)"
        }
    }

    let payload_raw = (($json_lines | last) | split row "DUEL_19_JSON:" | last | str trim)
    let parsed = ($payload_raw | from json)

    let crates_total = ($parsed.crates_total | into int)
    let nix_recompiled = ($parsed.nix_recompiled | into int)
    let mantle_recompiled = ($parsed.mantle_recompiled | into int)
    let downstream_skipped = ($parsed.downstream_crates_skipped | into int)
    let downstream_skipped_pct = (($parsed.downstream_skipped_pct | into float) | math round --precision 3)
    let nix_wall_ms = (($parsed.nix_wall_ms | into float) | math round --precision 3)
    let mantle_wall_ms = (($parsed.mantle_wall_ms | into float) | math round --precision 3)
    let nix_cpu_ms = (($parsed.nix_total_rustc_cpu_ms | into float) | math round --precision 3)
    let mantle_cpu_ms = (($parsed.mantle_total_rustc_cpu_ms | into float) | math round --precision 3)
    let speedup = (
        if $mantle_wall_ms > 0.0 {
            ($nix_wall_ms / $mantle_wall_ms) | math round --precision 3
        } else {
            ($parsed.speedup_factor | into float) | math round --precision 3
        }
    )
    let soundness_passed = ($parsed.soundness_negative_passed | into int)
    let soundness_total = ($parsed.soundness_negative_total | into int)
    let soundness_all_ok = ($parsed.soundness_all_passed | into bool)
    let core_rlib_changed = ($parsed.core_rlib_changed | into bool)
    let worker_parallelism = ($parsed.worker_parallelism | into int)

    let passed = (
        ($crates_total == 128)
        and ($nix_recompiled == 128)
        and ($mantle_recompiled == 1)
        and ($downstream_skipped == 127)
        and ($soundness_passed == 4)
        and ($soundness_total == 4)
        and $soundness_all_ok
        and $core_rlib_changed
        and ($nix_wall_ms > 0.0)
        and ($mantle_wall_ms > 0.0)
        and ($speedup > 1.0)
    )

    let summary = $"1-line private-body edit in foundation_0 across ($crates_total)-crate 4-tier DAG \(($worker_parallelism) workers\): Nix/Crane input-hash rebuilt ($nix_recompiled)/($crates_total) crates in ($nix_wall_ms) ms vs Mantle L3 ABI early-cutoff ($mantle_recompiled)/($crates_total) crate in ($mantle_wall_ms) ms \(($speedup)x faster, ($downstream_skipped_pct)% downstream skipped; ($soundness_passed)/($soundness_total) soundness negative cases invalidated 127/127 downstream crates\)."

    let reproduce_cmd = if $release {
        "nu proofs/duel_19_sota_128crate_rust.nu --release"
    } else {
        "nu proofs/duel_19_sota_128crate_rust.nu"
    }

    let result = {
        schema: "mantle.vs-nix-duel.v1"
        duel_id: "duel_19_sota_128crate_rust"
        title: "SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff)"
        passed: $passed
        nix_metric_label: "Nix/Crane input-hash rebuild (128/128 crates)"
        nix_value: $nix_wall_ms
        mantle_metric_label: "Mantle L3 sound ABI early-cutoff (1/128 crates)"
        mantle_value: $mantle_wall_ms
        unit: "ms"
        higher_is_better: false
        improvement_factor: $speedup
        summary: $summary
        reproduce_cmd: $reproduce_cmd
        details: {
            profile: (if $release { "release" } else { "debug" })
            crates_total: $crates_total
            tier0_foundation_crates: ($parsed.tier0_foundation_crates | into int)
            tier1_core_crates: ($parsed.tier1_core_crates | into int)
            tier2_domain_crates: ($parsed.tier2_domain_crates | into int)
            tier3_service_crates: ($parsed.tier3_service_crates | into int)
            worker_parallelism: $worker_parallelism
            nix_recompiled: $nix_recompiled
            mantle_recompiled: $mantle_recompiled
            downstream_crates_skipped: $downstream_skipped
            downstream_skipped_pct: $downstream_skipped_pct
            nix_wall_ms: $nix_wall_ms
            mantle_wall_ms: $mantle_wall_ms
            nix_total_rustc_cpu_ms: $nix_cpu_ms
            mantle_total_rustc_cpu_ms: $mantle_cpu_ms
            speedup_factor: $speedup
            soundness_negative_passed: $soundness_passed
            soundness_negative_total: $soundness_total
            soundness_all_passed: $soundness_all_ok
            core_rlib_changed: $core_rlib_changed
            foundation_abi_digest_hex: $parsed.foundation_abi_digest_hex
            cutoff_witness_digest_hex: $parsed.cutoff_witness_digest_hex
        }
    }

    mkdir ($out_path | path dirname)
    $result | to json --indent 2 | save --force $out_path

    if $json {
        print ($result | to json --indent 2)
    } else {
        let tag = if $passed { "PASS" } else { "FAIL" }
        print $"[duel-19] [($tag)] ($summary)"
        print $"[duel-19] wrote ($out_path)"
    }

    if not $passed {
        exit 1
    }
}
