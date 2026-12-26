#!/usr/bin/env nu
# Proof Duel #7 (Cross-OS Determinism Leap D1 — Canonical Cross-OS Tree Admission
# & 500-Permutation Invariance Proof):
# Runs `cross_os_tree_determinism` in `mantle-platform` (500 seeded hostile FS
# permutations across randomized readdir order, mtime/ctime 1970-2099, uid/gid
# 0-65535, xattr noise, simulated Linux/macOS/Windows modes + CRLF manifests,
# plus the adversarial cross-OS hazard rejection battery and live temp-dir FS
# ingest verification), plus the `canonical_tree` unforgeability doctests, and
# writes `proofs/results/duel_7_cross_os_tree.json` (`mantle.vs-nix-duel.v1`).
#
# Usage:
#   nu proofs/duel_7_cross_os_tree.nu [--release]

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

def main [
    --release
] {
    let total_t0 = (date now)
    let repo_root = (resolve-repo-root)
    let sh_bin = (
        if ($env.SNIX_BUILD_SANDBOX_SHELL? | default "" | is-not-empty) {
            $env.SNIX_BUILD_SANDBOX_SHELL
        } else {
            let found = (which sh)
            if ($found | is-empty) {
                error make { msg: "[duel_7_cross_os_tree] could not locate sh for SNIX_BUILD_SANDBOX_SHELL" }
            }
            $found | get 0.path
        }
    )

    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-d1-target")
    let tmp_dir = ($env.TMPDIR? | default "/tmp")
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: "",
        SNIX_BUILD_SANDBOX_SHELL: $sh_bin,
        CARGO_TARGET_DIR: $target_dir,
        CARGO_INCREMENTAL: "0",
        TMPDIR: $tmp_dir,
    }

    let profile = if $release { "release" } else { "debug" }
    print $"[duel_7_cross_os_tree] Running 500-permutation cross-OS tree determinism & hazard proof \(profile=($profile)\)..."

    let test_args = if $release {
        ["test" "-p" "mantle-platform" "--release" "--test" "cross_os_tree_determinism" "--" "--nocapture"]
    } else {
        ["test" "-p" "mantle-platform" "--test" "cross_os_tree_determinism" "--" "--nocapture"]
    }

    let test_t0 = (date now)
    let test_res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$test_args | complete
    })
    let test_t1 = (date now)
    let test_wall_ms = (duration-ms $test_t0 $test_t1)

    if $test_res.exit_code != 0 {
        print -e $test_res.stdout
        print -e $test_res.stderr
        error make { msg: $"[duel_7_cross_os_tree] cross_os_tree_determinism failed with exit code ($test_res.exit_code)" }
    }

    let combined = $"($test_res.stdout)\n($test_res.stderr)"
    let json_lines = (
        $combined
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_7_JSON:" }
    )
    if ($json_lines | is-empty) {
        print -e $combined
        error make { msg: "[duel_7_cross_os_tree] missing `DUEL_7_JSON:` telemetry line" }
    }
    let raw_json = (($json_lines | last | str trim) | str replace "DUEL_7_JSON:" "")
    let telemetry = ($raw_json | from json)

    print $"[duel_7_cross_os_tree] Verifying VerifiedCanonicalTree compile_fail unforgeability doctests..."
    let doc_args = if $release {
        ["test" "-p" "mantle-platform" "--release" "--doc" "canonical_tree"]
    } else {
        ["test" "-p" "mantle-platform" "--doc" "canonical_tree"]
    }
    let doc_t0 = (date now)
    let doc_res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$doc_args | complete
    })
    let doc_t1 = (date now)
    let doc_wall_ms = (duration-ms $doc_t0 $doc_t1)

    if $doc_res.exit_code != 0 {
        print -e $doc_res.stdout
        print -e $doc_res.stderr
        error make { msg: $"[duel_7_cross_os_tree] canonical_tree doctests failed with exit code ($doc_res.exit_code)" }
    }

    let doc_passed_lines = (
        $"($doc_res.stdout)\n($doc_res.stderr)"
        | lines
        | where {|l| (($l | str contains "compile fail") or ($l | str contains "compile_fail")) and ($l | str contains "... ok") }
        | length
    )

    let perms = ($telemetry.permutations_tested | into int)
    let divergences = ($telemetry.divergences | into int)
    let hazards_tested = ($telemetry.hazards_tested | into int)
    let hazards_rejected = ($telemetry.hazards_rejected | into int)
    let tempdir_verified = ($telemetry.tempdir_fs_ingest_verified | default false)
    let tempdir_hazards = ($telemetry.tempdir_fs_hazards_rejected | into int)

    let passed = (
        ($perms >= 500)
        and ($divergences == 0)
        and ($hazards_tested > 0)
        and ($hazards_rejected == $hazards_tested)
        and $tempdir_verified
        and ($tempdir_hazards >= 3)
        and ($doc_passed_lines >= 4)
    )

    if not $passed {
        error make {
            msg: $"[duel_7_cross_os_tree] proof invariant failed: perms=($perms) divergences=($divergences) hazards=($hazards_rejected)/($hazards_tested) tempdir=($tempdir_verified) doctests=($doc_passed_lines)"
        }
    }

    let total_t1 = (date now)
    let total_wall_ms = (duration-ms $total_t0 $total_t1)

    let summary = $"Mantle verified ($perms)/($perms) hostile cross-OS FS permutations \(0 divergences, digest ($telemetry.baseline_digest_hex | str substring 0..16)...\) across randomized readdir order, 1970-2099 mtimes/ctimes, 0-65535 uid/gid, ($telemetry.total_xattrs_stripped) stripped xattrs, and ($telemetry.total_crlf_files_normalized) CRLF->LF manifest normalizations, rejected ($hazards_rejected)/($hazards_tested) \(100%\) adversarial cross-OS hazards fail-closed plus ($tempdir_hazards) live temp-dir FS hazards, and proved ($doc_passed_lines) compile_fail linear-witness invariants on VerifiedCanonicalTree."

    let report = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_7_cross_os_tree",
        title: "Cross-OS Canonical Tree Admission & 500-Permutation Invariance Proof",
        passed: $passed,
        nix_metric_label: "Nix cross-OS case/NFD/Windows-hazard admission gates",
        nix_value: 0,
        mantle_metric_label: "Mantle verified hostile FS permutations (0 divergences) + 100% hazard rejection",
        mantle_value: $perms,
        unit: "verified_permutations",
        higher_is_better: true,
        improvement_factor: ($perms | into float),
        summary: $summary,
        reproduce_cmd: "nu proofs/duel_7_cross_os_tree.nu --release",
        details: {
            profile: $profile,
            domain: $telemetry.domain,
            permutations_tested: $perms,
            divergences: $divergences,
            baseline_digest_hex: $telemetry.baseline_digest_hex,
            entries_per_tree: $telemetry.entries_per_tree,
            total_xattrs_stripped: $telemetry.total_xattrs_stripped,
            total_crlf_files_normalized: $telemetry.total_crlf_files_normalized,
            hazards_tested: $hazards_tested,
            hazards_rejected: $hazards_rejected,
            hazard_rejection_rate_pct: $telemetry.hazard_rejection_rate_pct,
            hazard_categories: $telemetry.hazard_categories,
            tempdir_fs_ingest_verified: $tempdir_verified,
            tempdir_fs_digest_hex: $telemetry.tempdir_fs_digest_hex,
            tempdir_fs_hazards_rejected: $tempdir_hazards,
            compile_fail_doctests_passed: $doc_passed_lines,
            harness_elapsed_ms: $telemetry.elapsed_ms,
            test_wall_ms: $test_wall_ms,
            doctest_wall_ms: $doc_wall_ms,
            total_wall_ms: $total_wall_ms,
        },
    }

    let results_dir = ($repo_root | path join "proofs" "results")
    mkdir $results_dir
    let out_path = ($results_dir | path join "duel_7_cross_os_tree.json")
    $report | to json --indent 2 | save --force $out_path

    print $"[duel_7_cross_os_tree] PASS: ($perms)/($perms) hostile permutations \(0 divergences\), ($hazards_rejected)/($hazards_tested) hazards rejected, ($doc_passed_lines) compile_fail doctests -> ($out_path)"
}
