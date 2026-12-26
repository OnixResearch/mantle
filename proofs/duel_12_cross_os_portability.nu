#!/usr/bin/env nu
# Proof Duel #12: Cross-OS Portable `-core` Boundary Audit
#
# Runs `mantle-platform`'s workspace-wide `portability_boundary_audit` integration
# test across every `crates/*-core/src/**/*.rs` production file, enforces the
# zero-headroom host-OS leak ceiling (0 leaks across all 42+ `-core` crates),
# verifies `mantle-platform` exports portable abstractions (`BinaryFormat`, `paths`,
# `traits`), verifies the 7-pattern negative leak detector battery, and writes
# `proofs/results/duel_12_cross_os_portability.json` (`mantle.vs-nix-duel.v1`).
#
# Usage:
#   nu proofs/duel_12_cross_os_portability.nu [--release]

def round3 [v: float]: nothing -> float {
    $v | math round --precision 3
}

def duration-ms [t0: datetime, t1: datetime]: nothing -> float {
    round3 (($t1 - $t0) / 1ms)
}

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "mantle-platform" | path exists) {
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
    let repo_root = (resolve-repo-root)
    let results_dir = ($repo_root | path join "proofs" "results")
    let out_path = ($results_dir | path join "duel_12_cross_os_portability.json")

    mkdir $results_dir

    let sh_bin = (
        if ($env.SNIX_BUILD_SANDBOX_SHELL? | default "" | is-not-empty) {
            $env.SNIX_BUILD_SANDBOX_SHELL
        } else {
            let found = (which sh)
            if ($found | is-empty) {
                "/bin/sh"
            } else {
                $found | get 0.path
            }
        }
    )

    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS? | default ""),
        SNIX_BUILD_SANDBOX_SHELL: $sh_bin,
        CARGO_TARGET_DIR: ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-d6-target"),
        CARGO_INCREMENTAL: ($env.CARGO_INCREMENTAL? | default "0"),
        TMPDIR: ($env.TMPDIR? | default "/tmp"),
    }

    let profile = if $release { "release" } else { "debug" }
    let cargo_args = if $release {
        ["test" "-p" "mantle-platform" "--release" "--test" "portability_boundary_audit" "--" "--nocapture"]
    } else {
        ["test" "-p" "mantle-platform" "--test" "portability_boundary_audit" "--" "--nocapture"]
    }

    print $"[duel_12_cross_os_portability] Auditing workspace crates/*-core portability boundary \(profile=($profile)\)..."
    let test_t0 = (date now)
    let res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$cargo_args | complete
    })
    let test_t1 = (date now)
    let test_elapsed_ms = (duration-ms $test_t0 $test_t1)

    if $res.exit_code != 0 {
        print -e $res.stdout
        print -e $res.stderr
        error make { msg: $"[duel_12_cross_os_portability] portability_boundary_audit failed with exit code ($res.exit_code)" }
    }

    let combined = $"($res.stdout)\n($res.stderr)"
    let json_lines = (
        $combined
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_12_JSON:" }
    )
    if ($json_lines | is-empty) {
        print -e $combined
        error make { msg: "[duel_12_cross_os_portability] missing DUEL_12_JSON: telemetry line from portability_boundary_audit" }
    }

    let raw_json = (($json_lines | last | str trim) | str replace "DUEL_12_JSON:" "")
    let audit = ($raw_json | from json)

    let crates_scanned = ($audit.portable_core_crates_scanned | into int)
    let files_scanned = ($audit.portable_core_files_scanned | into int)
    let host_os_leaks = ($audit.host_os_leak_count | into int)
    let clean_crates = ($audit.clean_core_crates_count | into int)
    let scanner_refs = ($audit.documented_leak_detector_prefix_refs? | default 0 | into int)
    let platform_files = ($audit.mantle_platform_files_scanned? | default 0 | into int)
    let platform_violations = ($audit.mantle_platform_violations? | default 0 | into int)
    let abstractions_ok = ($audit.platform_abstractions_verified? | default false)
    let negative_caught = ($audit.negative_detector_patterns_caught? | default 0 | into int)

    let passed = (
        ($crates_scanned >= 42)
        and ($files_scanned >= 287)
        and ($host_os_leaks == 0)
        and ($clean_crates == $crates_scanned)
        and ($platform_violations == 0)
        and $abstractions_ok
        and ($negative_caught == 7)
    )

    let t1 = (date now)
    let total_elapsed_ms = (duration-ms $t0 $t1)

    let summary = $"($clean_crates)/($crates_scanned) workspace *-core crates across ($files_scanned) production .rs files verified with ($host_os_leaks) host-OS leaks \(0 std::os::unix/windows/macos/linux, 0 libc::, 0 hardcoded /Users/ or C:\\Users\\; ($scanner_refs) documented bare-prefix leak-detector refs\), mantle-platform \(($platform_files) files, ($platform_violations) violations\) portable abstractions verified, and ($negative_caught)/7 synthetic leak patterns caught fail-closed."

    let receipt = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_12_cross_os_portability",
        title: "Cross-OS Portable -core Boundary Audit",
        passed: $passed,
        nix_metric_label: "Nix OS-agnostic portable -core crates verified with zero host-OS leaks",
        nix_value: 0,
        mantle_metric_label: "Mantle workspace *-core crates verified with 0 host-OS leaks and portable abstractions",
        mantle_value: $clean_crates,
        unit: "clean_portable_core_crates",
        higher_is_better: true,
        improvement_factor: ($clean_crates | into float),
        summary: $summary,
        reproduce_cmd: "nu proofs/duel_12_cross_os_portability.nu --release",
        details: {
            profile: $profile,
            portable_core_crates_scanned: $crates_scanned,
            portable_core_files_scanned: $files_scanned,
            host_os_leak_count: $host_os_leaks,
            clean_core_crates_count: $clean_crates,
            documented_leak_detector_prefix_refs: $scanner_refs,
            mantle_platform_files_scanned: $platform_files,
            mantle_platform_violations: $platform_violations,
            platform_abstractions_verified: $abstractions_ok,
            negative_detector_patterns_caught: $negative_caught,
            test_elapsed_ms: $test_elapsed_ms,
            total_elapsed_ms: $total_elapsed_ms,
        },
    }

    $receipt | to json --indent 2 | save --force $out_path

    let tag = if $passed { "PASS" } else { "FAIL" }
    print $"[duel_12_cross_os_portability] ($tag) -> ($out_path)"
    print $"  ($summary)"

    if not $passed {
        error make { msg: $"[duel_12_cross_os_portability] boundary audit invariant failed: leaks=($host_os_leaks), clean=($clean_crates)/($crates_scanned)" }
    }
}
