#!/usr/bin/env nu
# SOTA Benchmark #4 / Duel 21 — Live Real `/nix/store` Multi-Hundred-MiB Toolchain
# Closure Graduation & O(1) Composefs Materialization Duel:
#   Nix-style Full Copy/Unpack Baseline vs Mantle L1 CoW `graduate_closure` vs
#   Mantle L4 O(1) Composefs `fs-verity` Mount Plan on a real upstream `/nix/store` closure.
#
# Usage:
#   nu proofs/duel_21_sota_real_nixpkgs_closure.nu [--release]

const DUEL_SCHEMA = "mantle.vs-nix-duel.v1"
const DUEL_ID = "duel_21_sota_real_nixpkgs_closure"
const DUEL_TITLE = "SOTA Real /nix/store Closure Materialization: Nix Full Unpack vs Mantle L1 CoW Graduation & L4 O(1) Composefs fs-verity"
const NIX_METRIC_LABEL = "Nix-style full recursive copy/unpack of real upstream /nix/store closure"
const MANTLE_METRIC_LABEL = "Mantle L4 O(1) Composefs fs-verity mount plan (0 bytes copied, 0 files extracted)"
const REPRODUCE_CMD = "nu proofs/duel_21_sota_real_nixpkgs_closure.nu"

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "tests" "sota_real_nixpkgs_closure_duel.rs" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def main [
    --release # Compile and run the SOTA duel test in release profile
] {
    let root = (resolve-repo-root)
    let sh_path = (which sh | get -o 0.path | default "/bin/sh")
    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-s4-target")
    let profile_name = (if $release { "release" } else { "debug" })

    let cargo_args = (
        if $release {
            ["test" "-p" "mantle" "--test" "sota_real_nixpkgs_closure_duel" "--release" "--" "--nocapture"]
        } else {
            ["test" "-p" "mantle" "--test" "sota_real_nixpkgs_closure_duel" "--" "--nocapture"]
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
        error make { msg: $"[duel_21] cargo test sota_real_nixpkgs_closure_duel failed with exit code ($run_res.exit_code)" }
    }

    let json_lines = (
        $run_res.stdout
        | lines
        | where {|line| $line | str starts-with "DUEL_21_JSON:" }
    )
    if ($json_lines | is-empty) {
        print -e $run_res.stdout
        error make { msg: "[duel_21] missing DUEL_21_JSON: output line from sota_real_nixpkgs_closure_duel" }
    }

    let raw_payload = ($json_lines | last | str substring 13..)
    let parsed = ($raw_payload | from json)

    let unpack_ms = ($parsed.nix_unpack_wall_ms | math round --precision 4)
    let mount_plan_ms = ($parsed.composefs_mount_plan_ms | math round --precision 4)
    let cow_ms = ($parsed.cow_graduate_wall_ms | math round --precision 4)
    let safe_mantle_ms = (if $parsed.composefs_mount_plan_ms > 0.0001 { $parsed.composefs_mount_plan_ms } else { 0.0001 })
    let improvement_factor = (($parsed.nix_unpack_wall_ms / $safe_mantle_ms) | math round --precision 2)
    let closure_mib = ($parsed.closure_mib | math round --precision 2)
    let cow_saved_mib = ($parsed.cow_bytes_saved_mib | math round --precision 2)
    let cow_saved_pct = ($parsed.cow_bytes_saved_pct | math round --precision 2)
    let cow_zero_copy_files = ($parsed.cow_reflinked_files + $parsed.cow_hardlinked_files)

    let tamper_all_rejected = (
        $parsed.composefs_tamper_1bit_page_rejected
        and $parsed.composefs_tamper_1bit_cas_blob_rejected
        and $parsed.composefs_tamper_1bit_superblock_rejected
    )
    let passed = (
        $parsed.passed
        and ($parsed.closure_entries >= 1)
        and ($parsed.closure_files >= 1)
        and ($parsed.closure_bytes > 0)
        and ($parsed.composefs_extracted_file_count == 0)
        and ($parsed.composefs_copied_bytes == 0)
        and ($parsed.composefs_mount_plan_ms < 1.0)
        and $parsed.cow_source_inodes_untouched
        and ($parsed.cow_elf_files_relocated > 0)
        and $tamper_all_rejected
    )

    if not $passed {
        error make { msg: $"[duel_21] invariant verification failed: ($raw_payload)" }
    }

    let summary = $"Real upstream /nix/store closure `($parsed.root_entry_name)` \(($parsed.closure_entries) store entries, ($parsed.closure_files) files, ($closure_mib) MiB\): Nix-style full unpack took ($unpack_ms) ms \(($parsed.nix_unpack_copied_bytes) B written\); Mantle L1 CoW graduate_closure relocated ($parsed.cow_elf_files_relocated) real ELFs and saved ($cow_saved_mib) MiB \(($cow_saved_pct)%, ($cow_zero_copy_files)/($parsed.closure_files) zero-copy files, ($cow_ms) ms, source inodes untouched\); Mantle L4 O\(1\) Composefs mount plan took ($mount_plan_ms) ms \(($improvement_factor)x faster, 0 files extracted, 0 B copied, 1-bit tamper rejected on real upstream ELF `($parsed.tamper_probe_elf_rel_path)` across page/CAS/superblock\)."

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
            real_closure: {
                real_nix_closure_root: $parsed.real_nix_closure_root
                root_entry_name: $parsed.root_entry_name
                entries: $parsed.closure_entries
                entry_names: $parsed.closure_entry_names
                files: $parsed.closure_files
                symlinks: $parsed.closure_symlinks
                dirs: $parsed.closure_dirs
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
                elf_files_processed: $parsed.cow_elf_files_processed
                elf_files_relocated: $parsed.cow_elf_files_relocated
                elf_files_verified: $parsed.cow_elf_files_verified
                runpath_dirs_verified: $parsed.cow_runpath_dirs_verified
                interp_paths_verified: $parsed.cow_interp_paths_verified
                reflinked_files: $parsed.cow_reflinked_files
                hardlinked_files: $parsed.cow_hardlinked_files
                copied_files: $parsed.cow_copied_files
                cow_bytes_saved: $parsed.cow_bytes_saved
                cow_bytes_saved_mib: $cow_saved_mib
                cow_bytes_saved_pct: $cow_saved_pct
                source_inodes_untouched: $parsed.cow_source_inodes_untouched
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
                tamper_probe_elf_rel_path: $parsed.tamper_probe_elf_rel_path
                tamper_probe_elf_bytes: $parsed.tamper_probe_elf_bytes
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

    print $"[duel_21] PASS \(($profile_name)\): ($summary)"
    print $"[duel_21] receipt written to ($out_path)"
}
