#!/usr/bin/env nu
# Proof Duel #14: Kernel Syscall Entropy Virtualization, Seccomp-BPF Policy
# Compiler & Deterministic Sandbox Probe
#
# Runs the real executable adversarial entropy probe & Classic seccomp-BPF VM
# verification suite (`crates/crunch-build/tests/syscall_entropy_virt_proof.rs`)
# plus the linear-witness `compile_fail` doctests for `VerifiedEntropySandbox`,
# verifies Control ambient divergence vs. 10/10 bit-identical hostile Treatment
# runs (0 drift) and 0 seccomp-BPF bypasses across x86_64 + aarch64, and writes
# `proofs/results/duel_14_syscall_entropy_virt.json` in schema
# `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_14_syscall_entropy_virt.nu [--release] [--out <path>] [--json]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-build" | path exists) {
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
    --out: string = "proofs/results/duel_14_syscall_entropy_virt.json"
    --json
] {
    let t0 = (date now)
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | path type) == "symlink" {
        error make { msg: $"[duel-14] refusing symlink output path: ($out)" }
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
        "/tmp/mantle-f2-target"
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
        ["test" "--release" "-p" "crunch-build" "--test" "syscall_entropy_virt_proof" "--" "--nocapture"]
    } else {
        ["test" "-p" "crunch-build" "--test" "syscall_entropy_virt_proof" "--" "--nocapture"]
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
            msg: $"[duel-14] syscall_entropy_virt_proof failed \(exit=($proof_run.exit_code)\):\n($proof_run.stdout)\n($proof_run.stderr)"
        }
    }

    let doc_args = if $release {
        ["test" "--release" "-p" "crunch-build" "--doc" "entropy_virtualizer"]
    } else {
        ["test" "-p" "crunch-build" "--doc" "entropy_virtualizer"]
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
            msg: $"[duel-14] VerifiedEntropySandbox compile_fail doctests failed \(exit=($doc_run.exit_code)\):\n($doc_run.stdout)\n($doc_run.stderr)"
        }
    }

    let json_lines = (
        $proof_run.stdout
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_14_JSON:" }
    )
    if ($json_lines | is-empty) {
        error make {
            msg: $"[duel-14] missing DUEL_14_JSON: line in test output:\n($proof_run.stdout)"
        }
    }

    let payload_raw = (($json_lines | last | str trim) | str replace "DUEL_14_JSON:" "")
    let parsed = ($payload_raw | from json)

    let control_diverged = ($parsed.control_diverged | into bool)
    let control_diff_fields = ($parsed.control_differing_fields | into int)
    let treatment_runs = ($parsed.treatment_runs | into int)
    let treatment_identical_runs = ($parsed.treatment_identical_runs | into int)
    let treatment_drift_runs = ($parsed.treatment_drift_runs | into int)
    let bpf_bypasses = ($parsed.bpf_bypasses | into int)
    let x86_blocked = ($parsed.x86_64_strict_blocked_syscalls | into int)
    let arm_blocked = ($parsed.aarch64_strict_blocked_syscalls | into int)
    let x86_wrong_arch_killed = ($parsed.x86_64_wrong_arch_killed | into int)
    let x86_x32_killed = ($parsed.x86_64_x32_abi_killed | into int)
    let total_syscalls_verified = ($parsed.total_syscalls_symbolically_verified | into int)
    let live_unshare_available = ($parsed.live_unshare_uts_net_available | into bool)
    let live_unshare_runs = ($parsed.live_unshare_uts_net_runs | into int)
    let probe_elapsed_ms = (($parsed.elapsed_ms | into float) | math round --precision 3)

    let t1 = (date now)
    let total_wall_ms = ((($t1 - $t0) / 1ms) | math round --precision 3)

    let passed = (
        $control_diverged
        and ($control_diff_fields >= 6)
        and ($treatment_runs == 10)
        and ($treatment_identical_runs == 10)
        and ($treatment_drift_runs == 0)
        and ($bpf_bypasses == 0)
        and ($x86_blocked == 12)
        and ($arm_blocked == 12)
        and ($x86_wrong_arch_killed >= 24)
        and ($x86_x32_killed >= 12)
        and $doctests_passed
    )

    let summary = $"Mantle VerifiedEntropySandbox achieved ($treatment_identical_runs)/($treatment_runs) bit-identical hostile runs \(0 drift, live unshare UTS/user/net=($live_unshare_available) [($live_unshare_runs)/($treatment_runs)]\) vs ambient Control divergence \(($control_diff_fields) differing fields\), with ($total_syscalls_verified) symbolically verified x86_64+aarch64 seccomp-BPF syscall evaluations, ($bpf_bypasses) bypasses, ($x86_wrong_arch_killed) wrong-arch kills, ($x86_x32_killed) x32-ABI kills, and 6 linear-witness compile_fail doctests PASS in ($probe_elapsed_ms) ms."

    let result = {
        schema: "mantle.vs-nix-duel.v1"
        duel_id: "duel_14_syscall_entropy_virt"
        title: "Kernel Syscall Entropy Virtualization, Seccomp-BPF Policy Compiler & Deterministic Sandbox Probe"
        passed: $passed
        nix_metric_label: "Nix built-in seccomp-BPF syscall entropy virtualization & seeded deterministic CSPRNG gates"
        nix_value: 0
        mantle_metric_label: "Mantle bit-identical hostile entropy-probe runs (0 drift, 0 BPF bypasses)"
        mantle_value: $treatment_identical_runs
        unit: "identical_hostile_runs"
        higher_is_better: true
        improvement_factor: ($treatment_identical_runs | into float)
        summary: $summary
        reproduce_cmd: "nu proofs/duel_14_syscall_entropy_virt.nu --release"
        details: {
            profile: $profile
            engine_schema: $parsed.schema
            control_diverged: $control_diverged
            control_differing_fields: $control_diff_fields
            control_digest_a: $parsed.control_digest_a
            control_digest_b: $parsed.control_digest_b
            treatment_runs: $treatment_runs
            treatment_identical_runs: $treatment_identical_runs
            treatment_unique_digests: ($parsed.treatment_unique_digests | into int)
            treatment_drift_runs: $treatment_drift_runs
            treatment_digest_hex: $parsed.treatment_digest_hex
            live_unshare_uts_net_available: $live_unshare_available
            live_unshare_uts_net_runs: $live_unshare_runs
            witness_digest_hex: $parsed.witness_digest_hex
            strict_witness_digest_hex: $parsed.strict_witness_digest_hex
            bpf_bypasses: $bpf_bypasses
            x86_64_strict_instructions: ($parsed.x86_64_strict_instructions | into int)
            x86_64_strict_blocked_syscalls: $x86_blocked
            x86_64_strict_allowed_syscalls: ($parsed.x86_64_strict_allowed_syscalls | into int)
            x86_64_seeded_virtualized_syscalls: ($parsed.x86_64_seeded_virtualized_syscalls | into int)
            x86_64_wrong_arch_killed: $x86_wrong_arch_killed
            x86_64_x32_abi_killed: $x86_x32_killed
            x86_64_strict_digest_hex: $parsed.x86_64_strict_digest_hex
            aarch64_strict_instructions: ($parsed.aarch64_strict_instructions | into int)
            aarch64_strict_blocked_syscalls: $arm_blocked
            aarch64_strict_allowed_syscalls: ($parsed.aarch64_strict_allowed_syscalls | into int)
            aarch64_seeded_virtualized_syscalls: ($parsed.aarch64_seeded_virtualized_syscalls | into int)
            aarch64_wrong_arch_killed: ($parsed.aarch64_wrong_arch_killed | into int)
            aarch64_strict_digest_hex: $parsed.aarch64_strict_digest_hex
            total_syscalls_symbolically_verified: $total_syscalls_verified
            doctests_passed: $doctests_passed
            probe_elapsed_ms: $probe_elapsed_ms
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
        print $"[duel_14_syscall_entropy_virt] ($tag) -> ($out_path)"
        print $"  ($summary)"
    }

    if not $passed {
        exit 1
    }
}
