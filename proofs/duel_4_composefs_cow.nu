#!/usr/bin/env nu
# Proof #4 — Instant O(1) Closure Materialization Duel:
# Nix-style Full Copy/Unpack Baseline vs Mantle L1 CoW `graduate_closure` vs
# Mantle L4 O(1) Composefs `fs-verity` Mount Plan.
#
# Usage:
#   nu proofs/duel_4_composefs_cow.nu [--release]

const DUEL_SCHEMA = "mantle.vs-nix-duel.v1"
const DUEL_ID = "duel_4_composefs_cow"
const DUEL_TITLE = "Instant O(1) Closure Materialization: Nix-style Full Unpack vs Mantle L4 Composefs fs-verity + L1 FICLONE CoW"
const NIX_METRIC_LABEL = "Full closure copy/unpack materialization (1,000 files, 64 MiB)"
const MANTLE_METRIC_LABEL = "Mantle L4 O(1) Composefs mount plan (0 bytes copied)"
const REPRODUCE_CMD = "nu proofs/duel_4_composefs_cow.nu"

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "tests" "composefs_cow_vs_unpack_duel.rs" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def main [
    --release # Compile and run the duel test in release profile
] {
    let root = (resolve-repo-root)
    let sh_path = (which sh | get -o 0.path | default "/bin/sh")
    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-p4-target")
    let profile_name = (if $release { "release" } else { "debug" })

    let cargo_args = (
        if $release {
            ["test" "-p" "mantle" "--test" "composefs_cow_vs_unpack_duel" "--release" "--" "--nocapture"]
        } else {
            ["test" "-p" "mantle" "--test" "composefs_cow_vs_unpack_duel" "--" "--nocapture"]
        }
    )

    let run_res = (
        with-env {
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: "cc"
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ""
            SNIX_BUILD_SANDBOX_SHELL: $sh_path
            CARGO_TARGET_DIR: $target_dir
            CARGO_INCREMENTAL: "0"
            TMPDIR: "/tmp"
        } {
            cd $root
            ^cargo ...$cargo_args | complete
        }
    )

    if $run_res.exit_code != 0 {
        print -e $run_res.stdout
        print -e $run_res.stderr
        error make { msg: $"[duel_4] cargo test composefs_cow_vs_unpack_duel failed with exit code ($run_res.exit_code)" }
    }

    let json_lines = (
        $run_res.stdout
        | lines
        | where {|line| $line | str starts-with "DUEL_4_JSON:" }
    )
    if ($json_lines | is-empty) {
        print -e $run_res.stdout
        error make { msg: "[duel_4] missing DUEL_4_JSON: output line from composefs_cow_vs_unpack_duel" }
    }

    let raw_payload = ($json_lines | last | str substring 12..)
    let parsed = ($raw_payload | from json)

    let unpack_ms = ($parsed.nix_unpack_wall_ms | math round --precision 4)
    let mount_plan_ms = ($parsed.composefs_mount_plan_ms | math round --precision 4)
    let cow_ms = ($parsed.cow_graduate_wall_ms | math round --precision 4)
    let safe_mantle_ms = (if $parsed.composefs_mount_plan_ms > 0.0001 { $parsed.composefs_mount_plan_ms } else { 0.0001 })
    let improvement_factor = (($parsed.nix_unpack_wall_ms / $safe_mantle_ms) | math round --precision 2)
    let cow_saved_mib = (($parsed.cow_bytes_saved / 1048576.0) | math round --precision 2)
    let cow_saved_pct = ($parsed.cow_bytes_saved_pct | math round --precision 2)
    let cow_zero_copy_files = ($parsed.cow_reflinked_files + $parsed.cow_hardlinked_files)
    let closure_mib = ($parsed.closure_mib | math round --precision 2)

    let tamper_all_rejected = (
        $parsed.composefs_tamper_1bit_page_rejected
        and $parsed.composefs_tamper_1bit_cas_blob_rejected
        and $parsed.composefs_tamper_1bit_superblock_rejected
    )
    let passed = (
        $parsed.passed
        and ($parsed.closure_files == 1000)
        and ($parsed.composefs_extracted_file_count == 0)
        and ($parsed.composefs_copied_bytes == 0)
        and ($parsed.composefs_mount_plan_ms < 1.0)
        and $parsed.cow_source_inodes_untouched
        and $tamper_all_rejected
    )

    if not $passed {
        error make { msg: $"[duel_4] invariant verification failed: ($raw_payload)" }
    }

    let summary = $"1,000-file \(($closure_mib) MiB\) closure: Nix-style full unpack took ($unpack_ms) ms \(($parsed.nix_unpack_copied_bytes) B written\); Mantle L1 CoW graduate_closure saved ($cow_saved_mib) MiB \(($cow_saved_pct)%, ($cow_zero_copy_files)/1000 zero-copy files, ($cow_ms) ms, source inodes untouched\); Mantle L4 O\(1\) Composefs mount plan took ($mount_plan_ms) ms \(($improvement_factor)x faster, 0 files extracted, 0 B copied, 1-bit tamper rejected across page/CAS/superblock\)."

    let receipt = {
        schema: $DUEL_SCHEMA
        duel_id: $DUEL_ID
        title: $DUEL_TITLE
        passed: $passed
        nix_metric_label: $NIX_METRIC_LABEL
        nix_value: $unpack_ms
        mantle_metric_label: $MANTLE_METRIC_LABEL
        mantle_value: $mount_plan_ms
        unit: "ms"
        higher_is_better: false
        improvement_factor: $improvement_factor
        summary: $summary
        reproduce_cmd: $REPRODUCE_CMD
        details: {
            profile: $profile_name
            closure: {
                packages: $parsed.closure_packages
                files: $parsed.closure_files
                symlinks: $parsed.closure_symlinks
                bytes: $parsed.closure_bytes
                mib: $closure_mib
            }
            nix_full_unpack: {
                wall_ms: $unpack_ms
                copied_bytes: $parsed.nix_unpack_copied_bytes
                files_written: $parsed.nix_unpack_files_written
                dirs_created: $parsed.nix_unpack_dirs_created
                symlinks_created: $parsed.nix_unpack_symlinks_created
            }
            mantle_l1_cow_graduate: {
                wall_ms: $cow_ms
                speedup_vs_unpack: ($parsed.cow_speedup_vs_unpack | math round --precision 2)
                total_entries: $parsed.cow_total_entries
                graduated_count: $parsed.cow_graduated_count
                reflinked_files: $parsed.cow_reflinked_files
                hardlinked_files: $parsed.cow_hardlinked_files
                copied_files: $parsed.cow_copied_files
                cow_bytes_saved: $parsed.cow_bytes_saved
                cow_bytes_saved_mib: $cow_saved_mib
                cow_bytes_saved_pct: $cow_saved_pct
                source_inodes_untouched: $parsed.cow_source_inodes_untouched
                elf_files_verified: $parsed.cow_elf_files_verified
                runpath_dirs_verified: $parsed.cow_runpath_dirs_verified
                interp_paths_verified: $parsed.cow_interp_paths_verified
            }
            mantle_l4_composefs_o1: {
                image_build_ms: ($parsed.composefs_image_build_ms | math round --precision 3)
                mount_plan_ms: $mount_plan_ms
                speedup_vs_unpack: $improvement_factor
                indexed_file_count: $parsed.composefs_indexed_file_count
                unique_cas_blob_count: $parsed.composefs_unique_cas_blob_count
                deduplicated_file_count: $parsed.composefs_deduplicated_file_count
                extracted_file_count: $parsed.composefs_extracted_file_count
                copied_bytes: $parsed.composefs_copied_bytes
                superblock_image_bytes: $parsed.composefs_superblock_image_bytes
                fsverity_root_digest: $parsed.composefs_fsverity_root_digest
                tamper_1bit_page_rejected: $parsed.composefs_tamper_1bit_page_rejected
                tamper_1bit_cas_blob_rejected: $parsed.composefs_tamper_1bit_cas_blob_rejected
                tamper_1bit_superblock_rejected: $parsed.composefs_tamper_1bit_superblock_rejected
            }
        }
    }

    let results_dir = ($root | path join "proofs" "results")
    mkdir $results_dir
    let out_path = ($results_dir | path join $"($DUEL_ID).json")
    $receipt | to json --indent 2 | save -f $out_path

    print $"[duel_4] PASS \(($profile_name)\): ($summary)"
    print $"[duel_4] receipt written to ($out_path)"
}
