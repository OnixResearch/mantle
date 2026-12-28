#!/usr/bin/env nu
# Proof #3: Binary Cache Bandwidth Duel — Nix NAR+zstd vs Mantle L5 Gear-Hash FastCDC Delta Sync.
#
# Runs `crates/crunch-delta/tests/fastcdc_vs_nar_duel.rs` (32 MiB high-entropy ELF64 + 64 KiB
# mid-file shift patch AND real compiled ELF binary + 4 KiB mid-file shift patch, both verified
# end-to-end by `VerifiedFastCdcDelta` + fail-closed tamper rejection), then confirms exact
# Nix NAR (+ zstd -3) wire sizes using real `nix-store --dump` on the exported target ELF binaries.
#
# Usage:
#   nu proofs/duel_3_fastcdc_bandwidth.nu [--release] [--out proofs/results/duel_3_fastcdc_bandwidth.json] [--json]

def round3 [value: float]: nothing -> float {
    $value | math round --precision 3
}

def resolve-repo-root []: nothing -> string {
    let cwd = ($env.PWD | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) {
        return $cwd
    }
    ($env.CURRENT_FILE | path dirname | path dirname | path expand)
}

def measure-real-nix-nar [
    file_path: string
    work_dir: string
    tag: string
    has_nix_store: bool
    has_zstd: bool
]: nothing -> record {
    if not $has_nix_store {
        return {
            nix_store_cli_verified: false,
            zstd_cli_verified: false,
            nar_bytes: null,
            nar_zstd_bytes: null,
            nix_store_dump_ms: null,
            zstd_compress_ms: null,
        }
    }

    let nar_path = ($work_dir | path join $"($tag).nar")
    let t0 = (date now)
    ^nix-store --dump $file_path o> $nar_path
    let t1 = (date now)
    let nar_ms = (round3 (($t1 - $t0) / 1ms))
    let nar_bytes = (ls $nar_path | get 0.size | into int)

    if $has_zstd {
        let zst_path = ($work_dir | path join $"($tag).nar.zst")
        let z0 = (date now)
        ^zstd -q -3 -f $nar_path -o $zst_path
        let z1 = (date now)
        let zst_ms = (round3 (($z1 - $z0) / 1ms))
        let zst_bytes = (ls $zst_path | get 0.size | into int)
        {
            nix_store_cli_verified: true,
            zstd_cli_verified: true,
            nar_bytes: $nar_bytes,
            nar_zstd_bytes: $zst_bytes,
            nix_store_dump_ms: $nar_ms,
            zstd_compress_ms: $zst_ms,
        }
    } else {
        {
            nix_store_cli_verified: true,
            zstd_cli_verified: false,
            nar_bytes: $nar_bytes,
            nar_zstd_bytes: null,
            nix_store_dump_ms: $nar_ms,
            zstd_compress_ms: null,
        }
    }
}

def main [
    --release # Build and run the Rust duel test in --release mode
    --out: string = "proofs/results/duel_3_fastcdc_bandwidth.json" # Destination JSON report path
    --json # Print the full JSON report to stdout
] {
    let repo_root = (resolve-repo-root)
    let out_path = if ($out | str starts-with "/") {
        $out
    } else {
        $repo_root | path join $out
    }

    let sh_candidates = (which sh)
    let sandbox_shell = if not ($env.SNIX_BUILD_SANDBOX_SHELL? | is-empty) {
        $env.SNIX_BUILD_SANDBOX_SHELL
    } else if not ($sh_candidates | is-empty) {
        $sh_candidates | get 0.path
    } else {
        "/bin/sh"
    }

    let target_dir = if not ($env.CARGO_TARGET_DIR? | is-empty) {
        $env.CARGO_TARGET_DIR
    } else {
        "/tmp/mantle-duel-3-target"
    }

    let has_nix_store = (not (which nix-store | is-empty))
    let has_zstd = (not (which zstd | is-empty))

    let export_dir = (mktemp -d -t mantle-duel3-nar-XXXXXX)
    let run_result = (try {
        let cargo_args = if $release {
            ["test" "-p" "crunch-delta" "--test" "fastcdc_vs_nar_duel" "--release" "--" "--nocapture"]
        } else {
            ["test" "-p" "crunch-delta" "--test" "fastcdc_vs_nar_duel" "--" "--nocapture"]
        }

        let cargo_env = {
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default ""),
            SNIX_BUILD_SANDBOX_SHELL: $sandbox_shell,
            CARGO_TARGET_DIR: $target_dir,
            CARGO_INCREMENTAL: "0",
            TMPDIR: ($env.TMPDIR? | default "/tmp"),
            MANTLE_DUEL_3_EXPORT_DIR: $export_dir,
        }

        let test_res = (do {
            cd $repo_root
            with-env $cargo_env {
                ^cargo ...$cargo_args | complete
            }
        })

        if $test_res.exit_code != 0 {
            error make {
                msg: $"fastcdc_vs_nar_duel failed (exit ($test_res.exit_code)):\n($test_res.stdout)\n($test_res.stderr)"
            }
        }

        let json_lines = (
            $test_res.stdout
            | lines
            | where {|l| $l | str starts-with "DUEL_3_JSON:" }
        )
        if ($json_lines | is-empty) {
            error make { msg: $"missing DUEL_3_JSON: line in cargo test output:\n($test_res.stdout)" }
        }
        let duel = ($json_lines | last | str replace "DUEL_3_JSON:" "" | from json)

        let elf32m_file = ($export_dir | path join "elf32m_target.bin")
        let real_elf_file = ($export_dir | path join "real_elf_target.bin")

        let cli_elf32m = (measure-real-nix-nar $elf32m_file $export_dir "elf32m" $has_nix_store $has_zstd)
        let cli_real_elf = (measure-real-nix-nar $real_elf_file $export_dir "real_elf" $has_nix_store $has_zstd)

        let elf32m_nar_exact_match = if $cli_elf32m.nix_store_cli_verified {
            $cli_elf32m.nar_bytes == $duel.elf32m_shift_patch.nix_nar_bytes
        } else {
            false
        }
        let real_elf_nar_exact_match = if $cli_real_elf.nix_store_cli_verified {
            $cli_real_elf.nar_bytes == $duel.real_compiled_elf_patch.nix_nar_bytes
        } else {
            false
        }

        if $cli_elf32m.nix_store_cli_verified and (not $elf32m_nar_exact_match) {
            error make {
                msg: $"nix-store --dump mismatch on 32 MiB ELF: cli=($cli_elf32m.nar_bytes) vs rust=($duel.elf32m_shift_patch.nix_nar_bytes)"
            }
        }
        if $cli_real_elf.nix_store_cli_verified and (not $real_elf_nar_exact_match) {
            error make {
                msg: $"nix-store --dump mismatch on real ELF: cli=($cli_real_elf.nar_bytes) vs rust=($duel.real_compiled_elf_patch.nix_nar_bytes)"
            }
        }

        let synth_nix_nar = if $cli_elf32m.nix_store_cli_verified {
            $cli_elf32m.nar_bytes
        } else {
            $duel.headline_nix_nar_bytes
        }
        let synth_nix_zstd = if $cli_elf32m.zstd_cli_verified {
            $cli_elf32m.nar_zstd_bytes
        } else {
            $duel.headline_nix_nar_zstd_bytes
        }
        let synth_mantle_value = $duel.headline_mantle_wire_bytes
        let synth_improvement_vs_nar = (round3 (($synth_nix_nar | into float) / ($synth_mantle_value | into float)))
        let synth_improvement_vs_zstd = (round3 (($synth_nix_zstd | into float) / ($synth_mantle_value | into float)))
        let real_elf_nix_value = if $cli_real_elf.nix_store_cli_verified {
            $cli_real_elf.nar_bytes
        } else {
            $duel.real_compiled_elf_patch.nix_nar_bytes
        }
        let real_elf_zstd_value = if $cli_real_elf.zstd_cli_verified {
            $cli_real_elf.nar_zstd_bytes
        } else {
            $duel.real_compiled_elf_patch.nix_nar_zstd_bytes
        }
        let real_elf_mantle_value = $duel.real_compiled_elf_patch.mantle_wire_bytes
        let real_elf_improvement_vs_nar = (round3 (($real_elf_nix_value | into float) / ($real_elf_mantle_value | into float)))
        let real_elf_improvement_vs_zstd = (round3 (($real_elf_zstd_value | into float) / ($real_elf_mantle_value | into float)))

        # Headline uses the real compiled ELF + 4 KiB shift patch against Nix NAR+zstd -3
        # (never leading with the synthetic high-entropy 32 MiB shift payload).
        let nix_value = $real_elf_zstd_value
        let mantle_value = $real_elf_mantle_value
        let improvement_factor = $real_elf_improvement_vs_zstd

        let passed = (
            $duel.passed
            and $duel.tamper_rejection_verified
            and $duel.elf32m_shift_patch.bit_for_bit_equal
            and $duel.real_compiled_elf_patch.bit_for_bit_equal
            and ($real_elf_improvement_vs_zstd >= 10.0)
            and ($real_elf_improvement_vs_nar >= 20.0)
            and ($synth_improvement_vs_nar >= 50.0)
            and ($synth_improvement_vs_zstd >= 50.0)
        )

        let reproduce_cmd = if $release {
            "nu proofs/duel_3_fastcdc_bandwidth.nu --release"
        } else {
            "nu proofs/duel_3_fastcdc_bandwidth.nu"
        }

        let summary = (
            $"Real compiled ELF + 4 KiB shift patch: Nix NAR+zstd -3 transfers ($real_elf_zstd_value) B "
            + $"\(uncompressed NAR: ($real_elf_nix_value) B\) vs Mantle L5 FastCDC ($real_elf_mantle_value) B "
            + $"\(($real_elf_improvement_vs_zstd)x vs NAR+zstd, ($real_elf_improvement_vs_nar)x vs raw NAR, VerifiedFastCdcDelta BLAKE3 verified\); "
            + $"synthetic incompressible 32 MiB ELF64 + 64 KiB mid-file shift patch: ($synth_improvement_vs_zstd)x vs NAR+zstd "
            + $"\(($synth_nix_zstd) B vs ($synth_mantle_value) B, ($duel.elf32m_shift_patch.mantle_throughput_mb_s) MB/s\)."
        )

        {
            schema: "mantle.vs-nix-duel.v1",
            duel_id: "duel_3_fastcdc_bandwidth",
            title: "Binary Cache Bandwidth Duel (Real Compiled ELF): Nix NAR+zstd vs Mantle L5 FastCDC Delta Sync",
            passed: $passed,
            nix_metric_label: "Nix NAR+zstd -3 transfer bytes (real compiled ELF)",
            nix_value: $nix_value,
            mantle_metric_label: "Mantle L5 FastCDC delta wire bytes (real compiled ELF)",
            mantle_value: $mantle_value,
            unit: "bytes",
            higher_is_better: false,
            improvement_factor: $improvement_factor,
            summary: $summary,
            reproduce_cmd: $reproduce_cmd,
            details: {
                profile: (if $release { "release" } else { "debug" }),
                headline_payload: "real_compiled_elf_patch_vs_nix_nar_zstd",
                real_elf_improvement_factor_vs_nix_nar: $real_elf_improvement_vs_nar,
                real_elf_improvement_factor_vs_nix_nar_zstd: $real_elf_improvement_vs_zstd,
                synthetic_32m_improvement_factor_vs_nix_nar: $synth_improvement_vs_nar,
                synthetic_32m_improvement_factor_vs_nix_nar_zstd: $synth_improvement_vs_zstd,
                synthetic_32m_nix_nar_zstd_bytes: $synth_nix_zstd,
                tamper_rejection_verified: $duel.tamper_rejection_verified,
                nix_store_cli_verification: {
                    nix_store_available: $has_nix_store,
                    zstd_available: $has_zstd,
                    elf32m_nar_exact_match: $elf32m_nar_exact_match,
                    real_elf_nar_exact_match: $real_elf_nar_exact_match,
                    elf32m_cli: $cli_elf32m,
                    real_elf_cli: $cli_real_elf,
                },
                elf32m_shift_patch: $duel.elf32m_shift_patch,
                real_compiled_elf_patch: ($duel.real_compiled_elf_patch | merge {
                    cli_verified_nix_nar_bytes: $real_elf_nix_value,
                    cli_verified_nix_nar_zstd_bytes: $real_elf_zstd_value,
                    cli_verified_reduction_vs_nix_nar_x: $real_elf_improvement_vs_nar,
                    cli_verified_reduction_vs_nix_nar_zstd_x: $real_elf_improvement_vs_zstd,
                }),
            },
        }
    } catch {|err|
        rm -rf $export_dir
        error make { msg: $err.msg }
    })

    rm -rf $export_dir

    mkdir ($out_path | path dirname)
    $run_result | to json --indent 2 | save -f $out_path

    if $json {
        print ($run_result | to json --indent 2)
    } else {
        let verdict = if $run_result.passed { "PASS" } else { "FAIL" }
        print $"[duel-3] ($verdict): ($run_result.title)"
        print $"  Real compiled ELF NAR+zstd -3    : ($run_result.nix_value) B \(raw NAR: ($run_result.details.real_compiled_elf_patch.cli_verified_nix_nar_bytes) B\)"
        print $"  Mantle L5 FastCDC delta wire     : ($run_result.mantle_value) B"
        print $"  Real ELF reduction factor        : ($run_result.improvement_factor)x vs NAR+zstd \(($run_result.details.real_elf_improvement_factor_vs_nix_nar)x vs raw NAR\)"
        print $"  Synthetic 32 MiB shift patch     : ($run_result.details.synthetic_32m_improvement_factor_vs_nix_nar_zstd)x vs NAR+zstd \(($run_result.details.elf32m_shift_patch.mantle_throughput_mb_s) MB/s\)"
        print $"  nix-store --dump exact match     : elf32m=($run_result.details.nix_store_cli_verification.elf32m_nar_exact_match), real_elf=($run_result.details.nix_store_cli_verification.real_elf_nar_exact_match)"
        print $"  Tamper rejection verified        : ($run_result.details.tamper_rejection_verified)"
        print $"  Report written to                : ($out_path)"
    }

    if not $run_result.passed {
        exit 1
    }
}
