#!/usr/bin/env nu
# 1-Command Orchestrator for all 6 Cross-OS Determinism & Post-POSIX Proof Duels (Duels 7..12).
#
# Runs duels 7..12 sequentially, aggregates and verifies every `mantle.vs-nix-duel.v1`
# receipt fail-closed via `mantle-bench determinism-report`, writes:
#   - `proofs/results/determinism-proof-bundle.json` (`mantle.determinism-proof-bundle.v1`)
#   - `proofs/results/DETERMINISM_SCOREBOARD.md`
# and prints the complete GitHub-Markdown scoreboard.
#
# Usage:
#   nu proofs/run_determinism_proofs.nu [--release]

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

def main [--release] {
    let t0 = (date now)
    let root = (resolve-repo-root)
    let results_dir = ($root | path join "proofs" "results")
    let out_json = ($results_dir | path join "determinism-proof-bundle.json")
    let out_md = ($results_dir | path join "DETERMINISM_SCOREBOARD.md")

    mkdir $results_dir

    # Provide clean, reproducible Cargo defaults if caller did not override them.
    let sh_candidates = (which sh)
    let default_sh = if ($sh_candidates | is-empty) { "/bin/sh" } else { $sh_candidates | get 0.path }
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default ""),
        SNIX_BUILD_SANDBOX_SHELL: ($env.SNIX_BUILD_SANDBOX_SHELL? | default $default_sh),
        CARGO_TARGET_DIR: ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-determinism-proof-target"),
        CARGO_INCREMENTAL: ($env.CARGO_INCREMENTAL? | default "0"),
        TMPDIR: ($env.TMPDIR? | default "/tmp"),
    }

    let duels = [
        { id: "duel_7_cross_os_tree", script: "proofs/duel_7_cross_os_tree.nu", accepts_release: true }
        { id: "duel_8_binary_purity", script: "proofs/duel_8_binary_purity.nu", accepts_release: true }
        { id: "duel_9_perturbation_repro", script: "proofs/duel_9_perturbation_repro.nu", accepts_release: true }
        { id: "duel_10_nssa_npkg_unikernel", script: "proofs/duel_10_nssa_npkg_unikernel.nu", accepts_release: true }
        { id: "duel_11_cross_os_quorum", script: "proofs/duel_11_cross_os_quorum.nu", accepts_release: true }
        { id: "duel_12_cross_os_portability", script: "proofs/duel_12_cross_os_portability.nu", accepts_release: true }
    ]

    let mode_label = if $release { "release" } else { "debug" }
    print $"=== Mantle Cross-OS Determinism: Running All 6 Proof Duels \(Duels 7..12, mode=($mode_label)\) ==="

    with-env $cargo_env {
        cd $root

        for duel in $duels {
            let script_path = ($root | path join $duel.script)
            if not ($script_path | path exists) {
                error make { msg: $"[run_determinism_proofs] missing duel script: ($script_path)" }
            }
            print $"\n--- Running ($duel.id) \(($duel.script)\) ---"
            let duel_t0 = (date now)
            let args = if ($release and $duel.accepts_release) {
                [$script_path "--release"]
            } else {
                [$script_path]
            }
            ^nu ...$args
            let duel_t1 = (date now)
            let duel_ms = ((($duel_t1 - $duel_t0) / 1ms) | math round --precision 1)
            let expected_receipt = ($results_dir | path join $"($duel.id).json")
            if not ($expected_receipt | path exists) {
                error make { msg: $"[run_determinism_proofs] duel ($duel.id) completed without writing ($expected_receipt)" }
            }
            print $"--- Completed ($duel.id) in ($duel_ms)ms ---"
        }

        print "\n--- Aggregating & Verifying Determinism Bundle via mantle-bench determinism-report ---"
        let cargo_args = if $release {
            [
                "run" "--release" "-p" "mantle-bench" "--bin" "mantle-bench" "--"
                "determinism-report"
                "--input-dir" $results_dir
                "--out-json" $out_json
                "--out-md" $out_md
            ]
        } else {
            [
                "run" "-p" "mantle-bench" "--bin" "mantle-bench" "--"
                "determinism-report"
                "--input-dir" $results_dir
                "--out-json" $out_json
                "--out-md" $out_md
            ]
        }

        ^cargo ...$cargo_args
    }

    let t1 = (date now)
    let total_s = ((($t1 - $t0) / 1sec) | math round --precision 2)
    print $"\n=== Cross-OS Determinism Proof Suite Verified in ($total_s)s ==="
    print $"  Bundle JSON: ($out_json)"
    print $"  Scoreboard:  ($out_md)"
}
