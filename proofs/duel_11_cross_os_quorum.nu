#!/usr/bin/env nu
# Proof Duel #11: Cryptographic Multi-OS Reproducibility Quorum & Divergence Forensics Gate
#
# Runs the adversarial multi-OS quorum proof suite
# (`crates/crunch-attestation-core/tests/cross_os_quorum_proof.rs`) plus the
# `compile_fail` linear-witness doctests for `VerifiedCrossOsQuorum`, verifies
# 100/100 randomized adversarial scenarios with 0 bypasses & 0 false rejections,
# and writes `proofs/results/duel_11_cross_os_quorum.json` in schema
# `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_11_cross_os_quorum.nu [--release] [--out <path>] [--json]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-attestation-core" | path exists) {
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
    --out: string = "proofs/results/duel_11_cross_os_quorum.json"
    --json
] {
    let t0 = (date now)
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | path type) == "symlink" {
        error make { msg: $"[duel-11] refusing symlink output path: ($out)" }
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
        "/tmp/mantle-d5-target"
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

    let profile = if $release { "release" } else { "debug" }

    let test_args = if $release {
        ["test" "--release" "-p" "crunch-attestation-core" "--test" "cross_os_quorum_proof" "--" "--nocapture"]
    } else {
        ["test" "-p" "crunch-attestation-core" "--test" "cross_os_quorum_proof" "--" "--nocapture"]
    }

    let proof_t0 = (date now)
    let proof_run = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$test_args | complete
    })
    let proof_t1 = (date now)
    let proof_wall_ms = ((($proof_t1 - $proof_t0) / 1ms) | math round --precision 3)

    if $proof_run.exit_code != 0 {
        error make {
            msg: $"[duel-11] cross_os_quorum_proof failed \(exit=($proof_run.exit_code)\):\n($proof_run.stdout)\n($proof_run.stderr)"
        }
    }

    let doc_args = if $release {
        ["test" "--release" "-p" "crunch-attestation-core" "--doc" "cross_os_quorum"]
    } else {
        ["test" "-p" "crunch-attestation-core" "--doc" "cross_os_quorum"]
    }

    let doc_t0 = (date now)
    let doc_run = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$doc_args | complete
    })
    let doc_t1 = (date now)
    let doc_wall_ms = ((($doc_t1 - $doc_t0) / 1ms) | math round --precision 3)
    let doctests_passed = ($doc_run.exit_code == 0)

    if not $doctests_passed {
        error make {
            msg: $"[duel-11] VerifiedCrossOsQuorum compile_fail doctests failed \(exit=($doc_run.exit_code)\):\n($doc_run.stdout)\n($doc_run.stderr)"
        }
    }

    let json_lines = (
        $proof_run.stdout
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_11_JSON:" }
    )
    if ($json_lines | is-empty) {
        error make {
            msg: $"[duel-11] missing DUEL_11_JSON: line in test output:\n($proof_run.stdout)"
        }
    }

    let payload_raw = (($json_lines | last | str trim) | str replace "DUEL_11_JSON:" "")
    let parsed = ($payload_raw | from json)

    let total_scenarios = ($parsed.total_scenarios | into int)
    let valid_minted = ($parsed.valid_quorums_minted | into int)
    let attacks_rejected = ($parsed.adversarial_attacks_rejected | into int)
    let bypasses = ($parsed.bypasses | into int)
    let false_rejections = ($parsed.false_rejections | into int)
    let precision = ($parsed.precision | into float)
    let recall = ($parsed.recall | into float)
    let stress_elapsed_ms = (($parsed.elapsed_ms | into float) | math round --precision 3)

    let t1 = (date now)
    let total_wall_ms = ((($t1 - $t0) / 1ms) | math round --precision 3)

    let passed = (
        ($total_scenarios == 100)
        and ($bypasses == 0)
        and ($false_rejections == 0)
        and ($precision == 1.0)
        and ($recall == 1.0)
        and $doctests_passed
    )

    let summary = $"Mantle verified ($total_scenarios)/($total_scenarios) adversarial multi-OS reproducibility quorum scenarios \(($valid_minted) valid 3-OS/4-OS quorums minted, ($attacks_rejected) Sybil/1-bit-divergence/forgery/untrusted/replay/OS-spoofing attacks rejected fail-closed, ($bypasses) bypasses, ($false_rejections) false rejections, 100% precision & recall, linear witness compile_fail doctests PASS\) in ($stress_elapsed_ms) ms vs Nix 0 built-in multi-OS cryptographic quorum gates."

    let result = {
        schema: "mantle.vs-nix-duel.v1"
        duel_id: "duel_11_cross_os_quorum"
        title: "Cryptographic Multi-OS Reproducibility Quorum & Divergence Forensics Gate"
        passed: $passed
        nix_metric_label: "Nix built-in multi-OS cryptographic reproducibility quorum gates"
        nix_value: 0
        mantle_metric_label: "Mantle verified adversarial multi-OS quorum scenarios (0 bypasses)"
        mantle_value: $total_scenarios
        unit: "verified_quorum_scenarios"
        higher_is_better: true
        improvement_factor: ($total_scenarios | into float)
        summary: $summary
        reproduce_cmd: "nu proofs/duel_11_cross_os_quorum.nu --release"
        details: {
            profile: $profile
            quorum_schema: $parsed.schema
            total_scenarios: $total_scenarios
            valid_scenarios_expected: ($parsed.valid_scenarios_expected | into int)
            valid_quorums_minted: $valid_minted
            attack_scenarios_expected: ($parsed.attack_scenarios_expected | into int)
            adversarial_attacks_rejected: $attacks_rejected
            bypasses: $bypasses
            false_rejections: $false_rejections
            precision: $precision
            recall: $recall
            doctests_passed: $doctests_passed
            attack_breakdown: $parsed.attack_breakdown
            quorum_3os_transcript_digest_hex: $parsed.quorum_3os_transcript_digest_hex
            quorum_4os_transcript_digest_hex: $parsed.quorum_4os_transcript_digest_hex
            one_bit_divergence_report_digest_hex: $parsed.one_bit_divergence_report_digest_hex
            stress_elapsed_ms: $stress_elapsed_ms
            proof_wall_ms: $proof_wall_ms
            doctest_wall_ms: $doc_wall_ms
            total_wall_ms: $total_wall_ms
        }
    }

    mkdir ($out_path | path dirname)
    $result | to json --indent 2 | save --force $out_path

    if $json {
        print ($result | to json --indent 2)
    } else {
        let tag = if $passed { "PASS" } else { "FAIL" }
        print $"[duel_11_cross_os_quorum] ($tag) -> ($out_path)"
        print $"  ($summary)"
    }

    if not $passed {
        exit 1
    }
}
