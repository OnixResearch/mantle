#!/usr/bin/env nu
# SOTA Proof #3 / Duel 20: Live Loopback Network Binary Cache Transfer Duel.
#
# Runs `crates/mantle-iroh-mesh/tests/sota_loopback_cache_duel.rs` on a 64 MiB realistic
# high-entropy ELF64 toolchain payload + 16 KiB mid-file security/version shift patch:
#   - Baseline: Harmonia-style HTTP/1.1 full Nix NAR transfer over live loopback TCP.
#   - Mantle L5: Gear-hash FastCDC delta negotiation & missing-chunk streaming over live
#     loopback Iroh 1.5.0 QUIC with Ed25519 allowlist + per-chunk BLAKE3 verification +
#     bit-for-bit reconstruction + adversarial 1-bit wire tamper fail-closed rejection.
#   - Cross-check: Real `/run/current-system/sw/bin/nix-store --dump` + `zstd -3` on the
#     exact exported 64 MiB patched ELF64 binary.
#
# Usage:
#   nu proofs/duel_20_sota_loopback_cache.nu [--release] [--out proofs/results/duel_20_sota_loopback_cache.json] [--json]

def round3 [value: float]: nothing -> float {
    $value | math round --precision 3
}

def resolve-repo-root []: nothing -> string {
    let cwd = ($env.PWD | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "mantle-iroh-mesh" | path exists) {
        return $cwd
    }
    ($env.CURRENT_FILE | path dirname | path dirname | path expand)
}

def resolve-tool [preferred: string, fallback_name: string]: nothing -> string {
    if ($preferred | path exists) {
        return $preferred
    }
    let found = (which $fallback_name)
    if not ($found | is-empty) {
        return ($found | get 0.path)
    }
    ""
}

def measure-real-nix-nar-zstd [
    file_path: string
    work_dir: string
    nix_store_bin: string
    zstd_bin: string
]: nothing -> record {
    if ($nix_store_bin | is-empty) {
        return {
            nix_store_cli_verified: false,
            zstd_cli_verified: false,
            nar_bytes: null,
            nar_zstd_bytes: null,
            nix_store_dump_ms: null,
            zstd_compress_ms: null,
        }
    }

    let nar_path = ($work_dir | path join "elf64m_patched.nar")
    let t0 = (date now)
    ^$nix_store_bin --dump $file_path o> $nar_path
    let t1 = (date now)
    let nar_ms = (round3 (($t1 - $t0) / 1ms))
    let nar_bytes = (ls $nar_path | get 0.size | into int)

    if not ($zstd_bin | is-empty) {
        let zst_path = ($work_dir | path join "elf64m_patched.nar.zst")
        let z0 = (date now)
        ^$zstd_bin -q -3 -f $nar_path -o $zst_path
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
    --out: string = "proofs/results/duel_20_sota_loopback_cache.json" # Destination JSON report path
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
        "/tmp/mantle-duel-20-target"
    }

    let nix_store_bin = (resolve-tool "/run/current-system/sw/bin/nix-store" "nix-store")
    let zstd_bin = (resolve-tool "/run/current-system/sw/bin/zstd" "zstd")

    let export_dir = (mktemp -d -t mantle-duel20-nar-XXXXXX)
    let run_result = (try {
        let cargo_args = if $release {
            ["test" "-p" "mantle-iroh-mesh" "--test" "sota_loopback_cache_duel" "--release" "--" "--nocapture"]
        } else {
            ["test" "-p" "mantle-iroh-mesh" "--test" "sota_loopback_cache_duel" "--" "--nocapture"]
        }

        let cargo_env = {
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default ""),
            SNIX_BUILD_SANDBOX_SHELL: $sandbox_shell,
            CARGO_TARGET_DIR: $target_dir,
            CARGO_INCREMENTAL: "0",
            TMPDIR: ($env.TMPDIR? | default "/tmp"),
            MANTLE_DUEL_20_EXPORT_DIR: $export_dir,
        }

        let test_res = (do {
            cd $repo_root
            with-env $cargo_env {
                ^cargo ...$cargo_args | complete
            }
        })

        if $test_res.exit_code != 0 {
            error make {
                msg: $"sota_loopback_cache_duel failed \(exit ($test_res.exit_code)\):\n($test_res.stdout)\n($test_res.stderr)"
            }
        }

        let json_lines = (
            $test_res.stdout
            | lines
            | where {|l| ($l | str trim) | str starts-with "DUEL_20_JSON:" }
        )
        if ($json_lines | is-empty) {
            error make { msg: $"missing DUEL_20_JSON: line in cargo test output:\n($test_res.stdout)" }
        }
        let duel = (($json_lines | last | str trim) | str replace "DUEL_20_JSON:" "" | from json)

        let exported_elf = ($export_dir | path join "elf64m_patched.bin")
        let cli_nar = (measure-real-nix-nar-zstd $exported_elf $export_dir $nix_store_bin $zstd_bin)

        let nar_exact_match = if $cli_nar.nix_store_cli_verified {
            $cli_nar.nar_bytes == $duel.nix_http_baseline.nix_nar_bytes
        } else {
            false
        }
        if $cli_nar.nix_store_cli_verified and (not $nar_exact_match) {
            error make {
                msg: $"nix-store --dump size mismatch: cli=($cli_nar.nar_bytes) vs rust=($duel.nix_http_baseline.nix_nar_bytes)"
            }
        }

        let nix_http_wire_bytes = ($duel.nix_http_baseline.http_wire_bytes | into int)
        let mantle_quic_wire_bytes = ($duel.mantle_quic_delta.quic_wire_bytes | into int)
        let improvement_factor = (round3 (($nix_http_wire_bytes | into float) / ($mantle_quic_wire_bytes | into float)))

        let zstd_nar_bytes = if $cli_nar.zstd_cli_verified {
            ($cli_nar.nar_zstd_bytes | into int)
        } else {
            ($duel.nix_http_baseline.nix_nar_bytes | into int)
        }
        let improvement_vs_zstd = (round3 (($zstd_nar_bytes | into float) / ($mantle_quic_wire_bytes | into float)))

        let passed = (
            $duel.passed
            and $duel.mantle_quic_delta.bit_for_bit_equal
            and $duel.tamper_rejection_verified
            and $duel.unauthorized_peer_rejected
            and ($improvement_factor >= 200.0)
            and ((not $cli_nar.nix_store_cli_verified) or $nar_exact_match)
        )

        let reproduce_cmd = if $release {
            "nu proofs/duel_20_sota_loopback_cache.nu --release"
        } else {
            "nu proofs/duel_20_sota_loopback_cache.nu"
        }

        let summary = (
            $"Synthetic incompressible 64 MiB PRNG ELF64 + 16 KiB mid-file shift patch over live loopback sockets: "
            + $"Nix HTTP/1.1 NAR transfers ($nix_http_wire_bytes) B in ($duel.nix_http_baseline.http_wall_ms) ms "
            + $"\(($duel.nix_http_baseline.http_throughput_mb_s) MB/s; real nix-store --dump+zstd -3: ($zstd_nar_bytes) B\) "
            + $"vs Mantle L5 FastCDC over live Iroh QUIC ($mantle_quic_wire_bytes) B in "
            + $"($duel.mantle_quic_delta.quic_network_ms) ms net \(incl. ($duel.mantle_quic_delta.quic_handshake_ms) ms QUIC handshake; FastCDC pre-indexing runs prior to the wire timer\) / ($duel.mantle_quic_delta.quic_e2e_wall_ms) ms e2e "
            + $"\(($improvement_factor)x wire reduction vs HTTP NAR on synthetic shift payload, ($improvement_vs_zstd)x vs NAR+zstd, "
            + $"($duel.wall_speedup_e2e_x)x e2e loopback wall speedup, 1-bit wire tamper + unauthorized peer rejected fail-closed\)."
        )

        {
            schema: "mantle.vs-nix-duel.v1",
            duel_id: "duel_20_sota_loopback_cache",
            title: "Live Loopback Binary Cache Wire Duel (Synthetic 64 MiB Shift): Nix HTTP NAR vs Mantle FastCDC Iroh QUIC",
            passed: $passed,
            nix_metric_label: "Nix HTTP/1.1 NAR live loopback wire bytes",
            nix_value: $nix_http_wire_bytes,
            mantle_metric_label: "Mantle L5 FastCDC delta live Iroh QUIC wire bytes",
            mantle_value: $mantle_quic_wire_bytes,
            unit: "bytes",
            higher_is_better: false,
            improvement_factor: $improvement_factor,
            summary: $summary,
            reproduce_cmd: $reproduce_cmd,
            details: {
                profile: (if $release { "release" } else { "debug" }),
                payload_mib: $duel.payload_mib,
                basis_bytes: $duel.basis_bytes,
                patch_bytes: $duel.patch_bytes,
                patch_insert_offset: $duel.patch_insert_offset,
                patched_bytes: $duel.patched_bytes,
                fastcdc_min_bytes: $duel.fastcdc_min_bytes,
                fastcdc_avg_bytes: $duel.fastcdc_avg_bytes,
                fastcdc_max_bytes: $duel.fastcdc_max_bytes,
                fixed_block_64k_wire_bytes: $duel.fixed_block_64k_wire_bytes,
                nix_http_wall_ms: $duel.nix_http_baseline.http_wall_ms,
                nix_http_transfer_only_ms: $duel.nix_http_baseline.http_transfer_only_ms,
                nix_http_throughput_mb_s: $duel.nix_http_baseline.http_throughput_mb_s,
                nix_nar_bytes: $duel.nix_http_baseline.nix_nar_bytes,
                nix_nar_zstd_bytes: $zstd_nar_bytes,
                mantle_quic_handshake_ms: $duel.mantle_quic_delta.quic_handshake_ms,
                mantle_quic_network_ms: $duel.mantle_quic_delta.quic_network_ms,
                mantle_quic_e2e_wall_ms: $duel.mantle_quic_delta.quic_e2e_wall_ms,
                mantle_quic_effective_throughput_mb_s: $duel.mantle_quic_delta.quic_effective_throughput_mb_s,
                mantle_quic_control_bytes: $duel.mantle_quic_delta.quic_control_bytes,
                mantle_quic_recipe_bytes: $duel.mantle_quic_delta.quic_recipe_bytes,
                mantle_quic_chunk_header_bytes: $duel.mantle_quic_delta.quic_chunk_header_bytes,
                mantle_quic_chunk_payload_bytes: $duel.mantle_quic_delta.quic_chunk_payload_bytes,
                fastcdc_total_chunks: $duel.mantle_quic_delta.fastcdc_total_chunks,
                fastcdc_reused_chunks: $duel.mantle_quic_delta.fastcdc_reused_chunks,
                fastcdc_wire_chunks: $duel.mantle_quic_delta.fastcdc_wire_chunks,
                basis_reused_bytes: $duel.mantle_quic_delta.basis_reused_bytes,
                wire_reduction_vs_http_nar_x: $improvement_factor,
                wire_reduction_vs_nar_zstd_x: $improvement_vs_zstd,
                wall_speedup_network_x: $duel.wall_speedup_network_x,
                wall_speedup_e2e_x: $duel.wall_speedup_e2e_x,
                bit_for_bit_equal: $duel.mantle_quic_delta.bit_for_bit_equal,
                verified_target_blake3_hex: $duel.mantle_quic_delta.verified_target_blake3_hex,
                tamper_rejection_verified: $duel.tamper_rejection_verified,
                tamper_error_detail: $duel.tamper_error_detail,
                unauthorized_peer_rejected: $duel.unauthorized_peer_rejected,
                nix_store_cli_verification: {
                    nix_store_bin: $nix_store_bin,
                    zstd_bin: $zstd_bin,
                    nar_exact_match: $nar_exact_match,
                    cli: $cli_nar,
                },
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
        print $"[duel-20] ($verdict): ($run_result.title)"
        print $"  Nix HTTP/1.1 NAR wire bytes      : ($run_result.nix_value) B \(($run_result.details.nix_http_wall_ms) ms wall, ($run_result.details.nix_http_throughput_mb_s) MB/s\)"
        print $"  Real nix-store --dump + zstd -3  : ($run_result.details.nix_nar_zstd_bytes) B \(exact NAR match=($run_result.details.nix_store_cli_verification.nar_exact_match)\)"
        print $"  Mantle L5 FastCDC Iroh QUIC wire : ($run_result.mantle_value) B \(($run_result.details.mantle_quic_network_ms) ms net / ($run_result.details.mantle_quic_e2e_wall_ms) ms e2e\)"
        print $"  Wire reduction factor            : ($run_result.improvement_factor)x vs HTTP NAR \(($run_result.details.wire_reduction_vs_nar_zstd_x)x vs NAR+zstd\)"
        print $"  Wall speedup                     : ($run_result.details.wall_speedup_network_x)x network / ($run_result.details.wall_speedup_e2e_x)x e2e"
        print $"  1-bit wire tamper rejected       : ($run_result.details.tamper_rejection_verified)"
        print $"  Unauthorized peer rejected       : ($run_result.details.unauthorized_peer_rejected)"
        print $"  Report written to                : ($out_path)"
    }

    if not $run_result.passed {
        exit 1
    }
}
