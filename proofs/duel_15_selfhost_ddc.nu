#!/usr/bin/env nu
# Proof Duel #15: Real Self-Hosting & Diverse Double-Compiling (DDC) Proof
# on the REAL Mantle Production Crate `mantle-bench` (`serde` + `serde_derive`
# proc-macro + `serde_json` + `syn` + `quote` + `proc-macro2` + `libc`).
#
# Runs `crates/mantle-rust-differential/tests/selfhost_ddc_repro_proof.rs`,
# parses the `DUEL_15_JSON:` telemetry line, enforces all fail-closed invariants
# (0 differing bytes across the full compiled production ELF binary, 0 host-path
# leaks, 10/10 perturbed axes, bit-identical DDC `prove-report` and
# `determinism-report` outputs, and linear `VerifiedBitReproducibleBuild`
# witness minted), and writes `proofs/results/duel_15_selfhost_ddc.json`
# conforming to `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_15_selfhost_ddc.nu [--release] [--out <path>] [--json]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "mantle-rust-differential" | path exists) {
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
    --out: string = "proofs/results/duel_15_selfhost_ddc.json"
    --json
] {
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | path type) == "symlink" {
        error make { msg: $"[duel-15] refusing symlink output path: ($out)" }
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
        "/tmp/mantle-f3-target"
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
        ["test" "--release" "-p" "mantle-rust-differential" "--test" "selfhost_ddc_repro_proof" "--" "--nocapture" "--test-threads=1"]
    } else {
        ["test" "-p" "mantle-rust-differential" "--test" "selfhost_ddc_repro_proof" "--" "--nocapture" "--test-threads=1"]
    }

    let run = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$cargo_args | complete
    })

    if $run.exit_code != 0 {
        error make {
            msg: $"[duel-15] cargo test failed \(exit=($run.exit_code)\):\n($run.stdout)\n($run.stderr)"
        }
    }

    let json_lines = (
        $run.stdout
        | lines
        | where {|l| $l | str contains "DUEL_15_JSON:" }
    )
    if ($json_lines | is-empty) {
        error make {
            msg: $"[duel-15] missing DUEL_15_JSON: line in test output:\n($run.stdout)"
        }
    }

    let payload_raw = (($json_lines | last) | split row "DUEL_15_JSON:" | last | str trim)
    let parsed = ($payload_raw | from json)

    let axes_count = ($parsed.perturbed_axes_count | into int)
    let stage1_bytes = ($parsed.stage1_byte_len | into int)
    let stage2_bytes = ($parsed.stage2_byte_len | into int)
    let differing_bytes = ($parsed.differing_bytes | into int)
    let total_leaks = ($parsed.total_host_path_leaks | into int)
    let blake3_hex = ($parsed.blake3_digest_hex | into string)
    let witness_hex = ($parsed.witness_digest_hex | into string)
    let prove_json_ok = ($parsed.ddc_prove_report_json_identical | into bool)
    let prove_md_ok = ($parsed.ddc_prove_report_md_identical | into bool)
    let det_json_ok = ($parsed.ddc_determinism_report_json_identical | into bool)
    let det_md_ok = ($parsed.ddc_determinism_report_md_identical | into bool)
    let stage1_build_ms = (($parsed.stage1_build_ms | into float) | math round --precision 3)
    let stage2_build_ms = (($parsed.stage2_build_ms | into float) | math round --precision 3)
    let elapsed_ms = (($parsed.elapsed_ms | into float) | math round --precision 3)

    let improvement_factor = if $differing_bytes == 0 {
        ($stage1_bytes | into float)
    } else {
        (($stage1_bytes | into float) / ($differing_bytes | into float)) | math round --precision 3
    }

    let passed = (
        ($axes_count == 10)
        and ($stage1_bytes == $stage2_bytes)
        and ($stage1_bytes > 200000)
        and ($differing_bytes == 0)
        and ($total_leaks == 0)
        and (($blake3_hex | str length) == 64)
        and ($witness_hex | is-not-empty)
        and $prove_json_ok
        and $prove_md_ok
        and $det_json_ok
        and $det_md_ok
        and ($improvement_factor > 0.0)
    )

    let summary = $"Real production self-hosting & DDC double-build of mantle-bench \(serde + serde_derive proc-macro + serde_json + syn + quote + proc-macro2 + libc\) across 10 hostile perturbation axes: Stage 1 and Stage 2 compiled identical ($stage1_bytes)-byte release ELF binaries with ($differing_bytes) differing bytes \(BLAKE3=($blake3_hex)\), ($total_leaks) host-path leaks, bit-identical DDC prove-report & determinism-report outputs, and linear VerifiedBitReproducibleBuild witness minted."

    let result = {
        schema: "mantle.vs-nix-duel.v1"
        duel_id: "duel_15_selfhost_ddc"
        title: "Real Self-Hosting & Diverse Double-Compiling (DDC) Proof on Production mantle-bench"
        passed: $passed
        nix_metric_label: "Compiled production mantle-bench ELF binary bytes exposed to path/env divergence"
        nix_value: $stage1_bytes
        mantle_metric_label: "Mantle 10-axis hostile double-build differing bytes on production mantle-bench"
        mantle_value: $differing_bytes
        unit: "differing_bytes"
        higher_is_better: false
        improvement_factor: $improvement_factor
        summary: $summary
        reproduce_cmd: "nu proofs/duel_15_selfhost_ddc.nu --release"
        details: {
            test_profile: (if $release { "release" } else { "debug" })
            built_crate: $parsed.crate_name
            built_profile: $parsed.profile
            artifact_label: $parsed.artifact_label
            oracle_schema: $parsed.schema
            perturbed_axes_count: $axes_count
            perturbed_axes: $parsed.perturbed_axes
            stage1_byte_len: $stage1_bytes
            stage2_byte_len: $stage2_bytes
            differing_bytes: $differing_bytes
            blake3_digest_hex: $blake3_hex
            witness_digest_hex: $witness_hex
            host_path_leaks_stage1: ($parsed.host_path_leaks_stage1 | into int)
            host_path_leaks_stage2: ($parsed.host_path_leaks_stage2 | into int)
            total_host_path_leaks: $total_leaks
            offline_stage1: ($parsed.offline_stage1 | into bool)
            offline_stage2: ($parsed.offline_stage2 | into bool)
            stage1_build_ms: $stage1_build_ms
            stage2_build_ms: $stage2_build_ms
            ddc_prove_report_json_identical: $prove_json_ok
            ddc_prove_report_md_identical: $prove_md_ok
            ddc_prove_report_fingerprint: $parsed.ddc_prove_report_fingerprint
            ddc_determinism_report_json_identical: $det_json_ok
            ddc_determinism_report_md_identical: $det_md_ok
            ddc_determinism_report_fingerprint: $parsed.ddc_determinism_report_fingerprint
            elapsed_ms: $elapsed_ms
        }
    }

    mkdir ($out_path | path dirname)
    $result | to json --indent 2 | save --force $out_path

    if $json {
        print ($result | to json --indent 2)
    } else {
        let tag = if $passed { "PASS" } else { "FAIL" }
        print $"[duel-15] [($tag)] ($summary)"
        print $"[duel-15] wrote ($out_path)"
    }

    if not $passed {
        exit 1
    }
}
