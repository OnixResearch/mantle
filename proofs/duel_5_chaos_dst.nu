#!/usr/bin/env nu
# Proof #5 ("Pull the Plug" Chaos & TigerBeetle-Style Crash-Safety Proof):
# Runs both the 1,000-seed deterministic crash-injection DST (`crash_dst_1000`)
# and the concurrent SIGKILL / truncation / bit-rot chaos proof (`sigkill_chaos_proof`),
# verifies zero torn/corrupt store states & zero leaked locks, and emits
# `proofs/results/duel_5_chaos_dst.json` in schema `mantle.vs-nix-duel.v1`.
#
# Usage:
#   nu proofs/duel_5_chaos_dst.nu [--release]

def round3 [v: float]: nothing -> float {
    $v | math round --precision 3
}

def duration-ms [t0: datetime, t1: datetime]: nothing -> float {
    round3 (($t1 - $t0) / 1ms)
}

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-store" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def run-cargo-test [
    repo_root: string
    test_name: string
    release: bool
    cargo_env: record
]: nothing -> record {
    let args = if $release {
        ["test" "-p" "crunch-store" "--release" "--test" $test_name "--" "--nocapture"]
    } else {
        ["test" "-p" "crunch-store" "--test" $test_name "--" "--nocapture"]
    }
    let t0 = (date now)
    let res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$args | complete
    })
    let t1 = (date now)
    let elapsed_ms = (duration-ms $t0 $t1)
    {
        exit_code: $res.exit_code,
        stdout: $res.stdout,
        stderr: $res.stderr,
        elapsed_ms: $elapsed_ms,
    }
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
                error make { msg: "[duel_5_chaos_dst] could not locate sh for SNIX_BUILD_SANDBOX_SHELL" }
            }
            $found | get 0.path
        }
    )

    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-p5-target")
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
    print $"[duel_5_chaos_dst] Running 1,000-seed crash-injection DST \(crash_dst_1000, profile=($profile)\)..."
    let dst_run = (run-cargo-test $repo_root "crash_dst_1000" $release $cargo_env)
    if $dst_run.exit_code != 0 {
        print -e $dst_run.stdout
        print -e $dst_run.stderr
        error make { msg: $"[duel_5_chaos_dst] crash_dst_1000 failed with exit code ($dst_run.exit_code)" }
    }

    let dst_combined = $"($dst_run.stdout)\n($dst_run.stderr)"
    let dst_matches = (
        $dst_combined
        | lines
        | each {|line|
            $line | parse --regex 'crash_dst_1000 PASS: seeds=(?P<seeds>\d+) reopens=(?P<reopens>\d+) atomic_rejections=(?P<atomic_rejections>\d+) corrupt_blobs_detected=(?P<corrupt_blobs_detected>\d+) concurrent_reads=(?P<concurrent_reads>\d+)'
        }
        | flatten
    )
    if ($dst_matches | is-empty) {
        print -e $dst_combined
        error make { msg: "[duel_5_chaos_dst] failed to parse `crash_dst_1000 PASS:` telemetry line" }
    }
    let dst_row = ($dst_matches | last)
    let dst_seeds = ($dst_row.seeds | into int)
    let dst_reopens = ($dst_row.reopens | into int)
    let dst_atomic_rejections = ($dst_row.atomic_rejections | into int)
    let dst_corrupt_blobs = ($dst_row.corrupt_blobs_detected | into int)
    let dst_concurrent_reads = ($dst_row.concurrent_reads | into int)
    if $dst_seeds < 1000 {
        error make { msg: $"[duel_5_chaos_dst] crash_dst_1000 reported only ($dst_seeds) seeds \(expected >= 1000\)" }
    }
    print $"  [PASS] crash_dst_1000: seeds=($dst_seeds) reopens=($dst_reopens) atomic_rejections=($dst_atomic_rejections) corrupt_blobs=($dst_corrupt_blobs) concurrent_reads=($dst_concurrent_reads) \(($dst_run.elapsed_ms)ms\)"

    print $"[duel_5_chaos_dst] Running concurrent SIGKILL/truncation/bit-rot chaos proof \(sigkill_chaos_proof, profile=($profile)\)..."
    let chaos_run = (run-cargo-test $repo_root "sigkill_chaos_proof" $release $cargo_env)
    if $chaos_run.exit_code != 0 {
        print -e $chaos_run.stdout
        print -e $chaos_run.stderr
        error make { msg: $"[duel_5_chaos_dst] sigkill_chaos_proof failed with exit code ($chaos_run.exit_code)" }
    }

    let chaos_combined = $"($chaos_run.stdout)\n($chaos_run.stderr)"
    let chaos_json_lines = (
        $chaos_combined
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_5_JSON:" }
    )
    if ($chaos_json_lines | is-empty) {
        print -e $chaos_combined
        error make { msg: "[duel_5_chaos_dst] missing `DUEL_5_JSON:` telemetry line from sigkill_chaos_proof" }
    }
    let raw_json = (($chaos_json_lines | last | str trim) | str replace "DUEL_5_JSON:" "")
    let chaos = ($raw_json | from json)

    if ($chaos.total_waves < 200) {
        error make { msg: $"[duel_5_chaos_dst] sigkill_chaos_proof ran only ($chaos.total_waves) waves \(expected >= 200\)" }
    }
    if ($chaos.torn_reads != 0) or ($chaos.corrupt_visible_entries != 0) or ($chaos.leaked_locks != 0) or ($chaos.unrecovered_reopens != 0) {
        error make {
            msg: $"[duel_5_chaos_dst] crash-safety violation: torn_reads=($chaos.torn_reads) corrupt_visible_entries=($chaos.corrupt_visible_entries) leaked_locks=($chaos.leaked_locks) unrecovered_reopens=($chaos.unrecovered_reopens)"
        }
    }
    if ($chaos.corrupt_blobs_rejected <= 0) {
        error make { msg: "[duel_5_chaos_dst] fault injection did not fire: corrupt_blobs_rejected <= 0" }
    }

    print $"  [PASS] sigkill_chaos_proof: waves=($chaos.total_waves) \(in_process=($chaos.in_process_chaos_waves), os_sigkill=($chaos.sigkill_child_waves)\) torn_reads=($chaos.torn_reads) corrupt_visible=($chaos.corrupt_visible_entries) leaked_locks=($chaos.leaked_locks) unrecovered_reopens=($chaos.unrecovered_reopens) corrupt_blobs_rejected=($chaos.corrupt_blobs_rejected) mean_reopen_ms=($chaos.mean_reopen_latency_ms) \(($chaos_run.elapsed_ms)ms\)"

    let total_t1 = (date now)
    let total_wall_ms = (duration-ms $total_t0 $total_t1)

    let total_verified_waves = ($dst_seeds + $chaos.total_waves)
    let total_reopens_verified = ($dst_reopens + $chaos.reopens_verified)
    let total_corrupt_blobs_rejected = ($dst_corrupt_blobs + $chaos.corrupt_blobs_rejected)
    let total_concurrent_reads_verified = ($dst_concurrent_reads + $chaos.concurrent_reads_verified)
    let passed = (
        ($dst_seeds >= 1000)
        and ($chaos.total_waves >= 200)
        and ($chaos.torn_reads == 0)
        and ($chaos.corrupt_visible_entries == 0)
        and ($chaos.leaked_locks == 0)
        and ($chaos.unrecovered_reopens == 0)
        and ($chaos.corrupt_blobs_rejected > 0)
    )

    let report = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_5_chaos_dst",
        title: "Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos",
        passed: $passed,
        nix_metric_label: "Nix deterministic crash-injection DST seeds in CI",
        nix_value: 0,
        mantle_metric_label: "Mantle verified crash-injection DST + chaos waves (0 torn states)",
        mantle_value: $total_verified_waves,
        unit: "verified_crash_waves",
        higher_is_better: true,
        improvement_factor: ($total_verified_waves | into float),
        summary: $"Mantle verified ($total_verified_waves) deterministic crash-injection DST seeds and concurrent SIGKILL/truncation chaos waves \(($dst_seeds) DST seeds + ($chaos.in_process_chaos_waves) multi-task chaos waves + ($chaos.sigkill_child_waves) live OS SIGKILL child kills\) with 0 torn reads, 0 corrupt visible entries, 0 leaked locks, 0 unrecovered reopens, ($total_corrupt_blobs_rejected) corrupt blobs rejected fail-closed, and ($chaos.mean_reopen_latency_ms)ms mean cold reopen latency without any repair daemon.",
        reproduce_cmd: (if $release { "nu proofs/duel_5_chaos_dst.nu --release" } else { "nu proofs/duel_5_chaos_dst.nu" }),
        details: {
            profile: $profile,
            dst_1000: {
                seeds_verified: $dst_seeds,
                reopens_verified: $dst_reopens,
                atomic_rejections_verified: $dst_atomic_rejections,
                corrupt_blobs_detected: $dst_corrupt_blobs,
                concurrent_reads_verified: $dst_concurrent_reads,
                elapsed_ms: $dst_run.elapsed_ms,
            },
            sigkill_chaos: {
                total_waves: $chaos.total_waves,
                in_process_chaos_waves: $chaos.in_process_chaos_waves,
                sigkill_child_waves: $chaos.sigkill_child_waves,
                torn_reads: $chaos.torn_reads,
                corrupt_visible_entries: $chaos.corrupt_visible_entries,
                leaked_locks: $chaos.leaked_locks,
                unrecovered_reopens: $chaos.unrecovered_reopens,
                corrupt_blobs_rejected: $chaos.corrupt_blobs_rejected,
                concurrent_reads_verified: $chaos.concurrent_reads_verified,
                orphan_temp_files_injected: $chaos.orphan_temp_files_injected,
                staging_truncations_injected: $chaos.staging_truncations_injected,
                aborted_writer_tasks: $chaos.aborted_writer_tasks,
                reopens_verified: $chaos.reopens_verified,
                mean_reopen_latency_ms: $chaos.mean_reopen_latency_ms,
                p95_reopen_latency_ms: $chaos.p95_reopen_latency_ms,
                max_reopen_latency_ms: $chaos.max_reopen_latency_ms,
                harness_elapsed_ms: $chaos.total_elapsed_ms,
                wall_elapsed_ms: $chaos_run.elapsed_ms,
                scenario_counts: $chaos.scenario_counts,
            },
            combined: {
                total_verified_waves: $total_verified_waves,
                total_reopens_verified: $total_reopens_verified,
                total_corrupt_blobs_rejected: $total_corrupt_blobs_rejected,
                total_concurrent_reads_verified: $total_concurrent_reads_verified,
                total_wall_ms: $total_wall_ms,
            },
        },
    }

    let results_dir = ($repo_root | path join "proofs" "results")
    mkdir $results_dir
    let out_path = ($results_dir | path join "duel_5_chaos_dst.json")
    $report | to json --indent 2 | save --force $out_path

    print $"[duel_5_chaos_dst] PASS: ($total_verified_waves) verified crash/chaos waves, 0 torn/corrupt states -> ($out_path)"
}
