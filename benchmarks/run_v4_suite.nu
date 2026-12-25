#!/usr/bin/env nu
# Mantle v4 Live Benchmark Pack (M1-M5 Release Benchmarks, 100% Zero-Nix).
#
# Benchmarks a release `mantle` binary on real workloads inside an ephemeral
# `/tmp/mantle-v4-bench-*` workspace (always cleaned up on exit):
#   B1: Batched Parallel `mantle store adopt` (M2) — 256-entry cold batch,
#       256-entry warm O(1) re-adopt skip, and 32-entry sequential single-path comparison.
#   B2: Parallel Transitive Closure Graduation (`mantle store graduate-closure`, M1) —
#       real local ELF tool closure graduated into an ephemeral Mantle store with
#       `software_ephemeral` provenance stamping, BPF-LSM allowlist emission, auto-adopt,
#       plus idempotent warm re-run skip latency.
#   B3: Immutable Single-Entry Relocation (`mantle store relocate`) —
#       real package relocation latency, source immutability verification, and
#       fail-closed re-run collision verification.
#   B4: Pure Zero-Nix Devshell & Nickel Eval (`benchmarks/mantle_shell.nu` +
#       `mantle.devshell.ncl`) — cold + warm wall-clock ms with 0 Nix invocations.
#
# Usage:
#   nu benchmarks/run_v4_suite.nu --mantle-bin /path/to/mantle --out benchmarks/results/v4-live-report.json [--json]

const NIXBASE32 = "0123456789abcdfghijklmnpqrsvwxyz"

def round3 [v: float]: nothing -> float {
    $v | math round --precision 3
}

def duration-ms [t0: datetime, t1: datetime]: nothing -> float {
    round3 (($t1 - $t0) / 1ms)
}

def safe-rate [count: float, elapsed_ms: float]: nothing -> float {
    if $elapsed_ms <= 0.0 {
        0.0
    } else {
        round3 ($count / ($elapsed_ms / 1000.0))
    }
}

def resolve-repo-root [explicit_root: string]: nothing -> string {
    let expanded = ($explicit_root | path expand)
    if ($expanded | path join "mantle.devshell.ncl" | path exists) {
        return $expanded
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname)
    if ($script_repo | path join "mantle.devshell.ncl" | path exists) {
        return $script_repo
    }
    $expanded
}

def resolve-mantle-bin [explicit_bin: string, repo_root: string]: nothing -> string {
    if not ($explicit_bin | is-empty) {
        let p = ($explicit_bin | path expand)
        if not ($p | path exists) {
            error make { msg: $"mantle binary not found at ($p)" }
        }
        return $p
    }
    let candidates = [
        "/tmp/m9-bench-target/release/mantle"
        ($repo_root | path join "target" "release" "mantle")
    ]
    for c in $candidates {
        if ($c | path exists) {
            return ($c | path expand)
        }
    }
    let found = (which mantle)
    if not ($found | is-empty) {
        return ($found | get 0.path | path expand)
    }
    error make { msg: "could not resolve mantle binary; pass --mantle-bin /path/to/release/mantle" }
    ""
}

def store-entry-root-from-bin [bin_name: string]: nothing -> string {
    let found = (which $bin_name)
    if ($found | is-empty) {
        return ""
    }
    let resolved = ($found | get 0.path | path expand)
    let parts = ($resolved | path split)
    if ($parts | length) < 4 {
        return ""
    }
    let prefix = ($parts | slice 0..2 | path join)
    if ($prefix != "/nix/store") and ($prefix != "/mantle/store") {
        return ""
    }
    let entry_root = ($parts | slice 0..3 | path join)
    if ($entry_root | path exists) {
        $entry_root
    } else {
        ""
    }
}

def discover-package-root [explicit_root: string, candidates: list<string>]: nothing -> string {
    if not ($explicit_root | is-empty) {
        let p = ($explicit_root | path expand)
        if not ($p | path exists) {
            error make { msg: $"explicit package root does not exist: ($p)" }
        }
        return $p
    }
    for bin_name in $candidates {
        let root = (store-entry-root-from-bin $bin_name)
        if not ($root | is-empty) {
            return $root
        }
    }
    error make { msg: $"could not discover a local ELF store package from candidates: ($candidates | str join ', ')" }
    ""
}

def make-nixbase32-hash [idx: int]: nothing -> string {
    let chars = ($NIXBASE32 | split chars)
    let d3 = ($chars | get (($idx // 32768) mod 32))
    let d2 = ($chars | get (($idx // 1024) mod 32))
    let d1 = ($chars | get (($idx // 32) mod 32))
    let d0 = ($chars | get ($idx mod 32))
    let mix1 = ($chars | get ((($idx * 17) + 5) mod 32))
    let mix0 = ($chars | get ((($idx * 29) + 11) mod 32))
    $"m9v4bnch000000000000000000($d3)($d2)($d1)($d0)($mix1)($mix0)"
}

def cleanup-workspace [bench_root: string] {
    if ($bench_root | path exists) {
        try { ^chmod -R u+w $bench_root | complete | ignore }
        try { rm -rf $bench_root }
    }
}

def summarize-ms [samples: list<float>]: nothing -> record {
    let sorted = ($samples | sort)
    let count = ($sorted | length)
    let min_v = ($sorted | first)
    let max_v = ($sorted | last)
    let mean_v = (round3 ($sorted | math avg))
    let median_v = (round3 ($sorted | math median))
    {
        runs: $count,
        samples_ms: $samples,
        min_ms: (round3 $min_v),
        median_ms: $median_v,
        mean_ms: $mean_v,
        max_ms: (round3 $max_v),
    }
}

def run-b1-adopt [
    mantle_bin: string
    bench_root: string
    batch_count: int
    seq_count: int
]: nothing -> record {
    let b1_root = ($bench_root | path join "b1")
    let b1_store = ($b1_root | path join "store")
    let b1_state_batch = ($b1_root | path join "state-batch")
    let b1_state_seq = ($b1_root | path join "state-seq")
    mkdir $b1_store $b1_state_batch $b1_state_seq

    # Generate realistic store entries with unique binary/lib payloads, scripts,
    # relative symlinks, and cross-references across store entries.
    let gen_t0 = (date now)
    let bin_filler = (0..<256 | each {|k| $"BINSEG_($k | fill -a r -c '0' -w 3)_0123456789abcdef0123456789abcdef0123456789abcdef012345\n" } | str join)
    let lib_filler = (0..<384 | each {|k| $"LIBSYM_($k | fill -a r -c '0' -w 3)_fedcba9876543210fedcba9876543210fedcba9876543210fedcba98\n" } | str join)
    let shared_notice = "Mantle v4 Benchmark Suite synthetic store entry notice (Apache-2.0 / MIT).\n"

    mut entry_paths = []
    for i in 0..<$batch_count {
        let h = (make-nixbase32-hash $i)
        let name = $"v4bench-pkg-($i | fill -a r -c '0' -w 3)-1.0.0"
        let entry_dir = ($b1_store | path join $"($h)-($name)")
        let bin_dir = ($entry_dir | path join "bin")
        let lib_dir = ($entry_dir | path join "lib")
        let share_dir = ($entry_dir | path join "share")
        mkdir $bin_dir $lib_dir $share_dir

        let dep_lines = if $i == 0 {
            "dep0=root\n"
        } else if $i == 1 {
            $"dep0=($entry_paths | get 0)\n"
        } else {
            $"dep0=($entry_paths | get ($i - 1))\ndep1=($entry_paths | get ($i - 2))\n"
        }

        $"MANTLE_BENCH_BIN idx=($i) hash=($h)\n($dep_lines)($bin_filler)" | save --raw -f ($bin_dir | path join "tool.bin")
        $"MANTLE_BENCH_LIB idx=($i) hash=($h)\n($dep_lines)($lib_filler)" | save --raw -f ($lib_dir | path join "libpkg.so.1")
        $"#!/usr/bin/env nu\n# Wrapper for ($name)\nlet self_ref = \"($entry_dir)\"\n($dep_lines)" | save --raw -f ($bin_dir | path join "tool-wrap.nu")
        $"package=($name)\nstore_path=($entry_dir)\n($dep_lines)($shared_notice)" | save --raw -f ($share_dir | path join "manifest.txt")
        $shared_notice | save --raw -f ($share_dir | path join "NOTICE.txt")
        ^ln -sfn "libpkg.so.1" ($lib_dir | path join "libpkg.so")
        ^ln -sfn "tool.bin" ($bin_dir | path join "tool")

        $entry_paths = ($entry_paths | append $entry_dir)
    }
    let gen_t1 = (date now)
    let fixture_gen_ms = (duration-ms $gen_t0 $gen_t1)

    # 1. Cold 256-entry single-command parallel batch adopt
    let cold_t0 = (date now)
    let cold_res = (^$mantle_bin --store-prefix $b1_store --state-dir $b1_state_batch --json store adopt ...$entry_paths | complete)
    let cold_t1 = (date now)
    if $cold_res.exit_code != 0 {
        error make { msg: $"B1 cold batch adopt failed (exit ($cold_res.exit_code)): ($cold_res.stderr)" }
    }
    let cold_ms = (duration-ms $cold_t0 $cold_t1)
    let cold_report = ($cold_res.stdout | from json)
    if ($cold_report.adopted != $batch_count) or ($cold_report.skipped != 0) {
        error make { msg: $"B1 cold batch adopt unexpected counts: adopted=($cold_report.adopted) skipped=($cold_report.skipped) expected=($batch_count)" }
    }
    let total_nar_bytes = ($cold_report.paths | get nar_size | math sum)
    let total_nar_mb = (round3 ($total_nar_bytes / 1000000.0))
    let total_nar_mib = (round3 ($total_nar_bytes / 1048576.0))
    let total_refs_detected = ($cold_report.paths | each {|p| $p.references | length } | math sum)
    let cold_paths_per_sec = (safe-rate ($batch_count | into float) $cold_ms)
    let cold_mb_per_sec = (safe-rate ($total_nar_bytes / 1000000.0) $cold_ms)
    let cold_mib_per_sec = (safe-rate ($total_nar_bytes / 1048576.0) $cold_ms)

    # 2. Warm 256-entry O(1) re-adopt skip
    let warm_t0 = (date now)
    let warm_res = (^$mantle_bin --store-prefix $b1_store --state-dir $b1_state_batch --json store adopt ...$entry_paths | complete)
    let warm_t1 = (date now)
    if $warm_res.exit_code != 0 {
        error make { msg: $"B1 warm batch re-adopt failed (exit ($warm_res.exit_code)): ($warm_res.stderr)" }
    }
    let warm_ms = (duration-ms $warm_t0 $warm_t1)
    let warm_report = ($warm_res.stdout | from json)
    if ($warm_report.adopted != 0) or ($warm_report.skipped != $batch_count) {
        error make { msg: $"B1 warm batch re-adopt unexpected counts: adopted=($warm_report.adopted) skipped=($warm_report.skipped) expected_skipped=($batch_count)" }
    }
    let warm_paths_per_sec = (safe-rate ($batch_count | into float) $warm_ms)
    let warm_speedup_vs_cold_x = if $warm_ms > 0.0 { round3 ($cold_ms / $warm_ms) } else { 0.0 }

    # 3. Sequential 32 single-path invocations comparison
    let seq_slice = ($entry_paths | first $seq_count)
    mut seq_nar_bytes = 0
    let seq_t0 = (date now)
    for p in $seq_slice {
        let r = (^$mantle_bin --store-prefix $b1_store --state-dir $b1_state_seq --json store adopt $p | complete)
        if $r.exit_code != 0 {
            error make { msg: $"B1 sequential adopt failed on ($p) (exit ($r.exit_code)): ($r.stderr)" }
        }
        let parsed = ($r.stdout | from json)
        if $parsed.adopted != 1 {
            error make { msg: $"B1 sequential adopt unexpected count on ($p): adopted=($parsed.adopted)" }
        }
        $seq_nar_bytes = ($seq_nar_bytes + ($parsed.paths | get 0.nar_size))
    }
    let seq_t1 = (date now)
    let seq_ms = (duration-ms $seq_t0 $seq_t1)
    let seq_ms_per_path = (round3 ($seq_ms / ($seq_count | into float)))
    let seq_paths_per_sec = (safe-rate ($seq_count | into float) $seq_ms)
    let seq_mb_per_sec = (safe-rate ($seq_nar_bytes / 1000000.0) $seq_ms)
    let seq_projected_batch_ms = (round3 ($seq_ms_per_path * ($batch_count | into float)))
    let batch_speedup_vs_seq_x = if $seq_paths_per_sec > 0.0 {
        round3 ($cold_paths_per_sec / $seq_paths_per_sec)
    } else {
        0.0
    }

    {
        id: "B1_batched_parallel_store_adopt",
        milestone: "M2",
        entry_count: $batch_count,
        sequential_comparison_count: $seq_count,
        fixture_generation_ms: $fixture_gen_ms,
        total_nar_bytes: $total_nar_bytes,
        total_nar_mb: $total_nar_mb,
        total_nar_mib: $total_nar_mib,
        total_cross_references_detected: $total_refs_detected,
        cold_batch: {
            entries_adopted: $cold_report.adopted,
            entries_skipped: $cold_report.skipped,
            elapsed_ms: $cold_ms,
            ms_per_path: (round3 ($cold_ms / ($batch_count | into float))),
            paths_per_sec: $cold_paths_per_sec,
            mb_per_sec: $cold_mb_per_sec,
            mib_per_sec: $cold_mib_per_sec,
        },
        warm_readopt_skip: {
            entries_adopted: $warm_report.adopted,
            entries_skipped: $warm_report.skipped,
            elapsed_ms: $warm_ms,
            ms_per_path: (round3 ($warm_ms / ($batch_count | into float))),
            paths_per_sec: $warm_paths_per_sec,
            speedup_vs_cold_x: $warm_speedup_vs_cold_x,
        },
        sequential_single_path: {
            entries_adopted: $seq_count,
            total_nar_bytes: $seq_nar_bytes,
            elapsed_ms: $seq_ms,
            ms_per_path: $seq_ms_per_path,
            paths_per_sec: $seq_paths_per_sec,
            mb_per_sec: $seq_mb_per_sec,
            projected_256_entries_ms: $seq_projected_batch_ms,
        },
        batch_speedup_vs_sequential_x: $batch_speedup_vs_seq_x,
        ok: true,
    }
}

def run-b2-graduate-closure [
    mantle_bin: string
    bench_root: string
    root_path: string
]: nothing -> record {
    let b2_root = ($bench_root | path join "b2")
    let b2_dest_store = ($b2_root | path join "mantle-store")
    let b2_state = ($b2_root | path join "state")
    let b2_allowlist = ($b2_root | path join "bpf-lsm-allowlist.txt")
    mkdir $b2_dest_store $b2_state

    # 1. Cold parallel transitive closure graduation + software_ephemeral stamp + allowlist + auto-adopt
    let cold_t0 = (date now)
    let cold_res = (
        ^$mantle_bin
            --state-dir $b2_state
            --json
            store graduate-closure
            $root_path
            --dest-store $b2_dest_store
            --stamp-hw-kind software_ephemeral
            --allowlist-out $b2_allowlist
            --adopt
        | complete
    )
    let cold_t1 = (date now)
    if $cold_res.exit_code != 0 {
        error make { msg: $"B2 cold graduate-closure failed (exit ($cold_res.exit_code)): ($cold_res.stderr)" }
    }
    let cold_ms = (duration-ms $cold_t0 $cold_t1)
    let cold_json = ($cold_res.stdout | from json)
    if ($cold_json.schema? | default "") != "mantle.store-graduate-closure-receipt.v1" {
        error make { msg: $"B2 unexpected receipt schema: ($cold_json.schema? | default 'missing')" }
    }

    let total_entries = ($cold_json.total_entries)
    let graduated_count = ($cold_json.graduated_count)
    let skipped_cold = ($cold_json.skipped_existing_count)
    let graduated_entries = ($cold_json.graduated_entries? | default [])
    let total_nar_bytes = ($graduated_entries | each {|e| $e.receipt.nar_size } | math sum)
    let elf_files_processed = ($graduated_entries | each {|e| $e.receipt.elf_files_processed } | math sum)
    let elf_files_relocated = ($graduated_entries | each {|e| $e.receipt.elf_files_relocated } | math sum)
    let elf_executables_stamped = ($graduated_entries | each {|e| $e.receipt.elf_executables_stamped } | math sum)
    let scripts_rewritten = ($graduated_entries | each {|e| $e.receipt.scripts_rewritten } | math sum)
    let symlinks_retargeted = ($graduated_entries | each {|e| $e.receipt.symlinks_retargeted } | math sum)
    let allowlist_lines = if ($b2_allowlist | path exists) {
        open --raw $b2_allowlist | lines | where {|l| not (($l | str trim) | is-empty) }
    } else {
        error make { msg: $"B2 allowlist file was not created at ($b2_allowlist)" }
    }
    let stamped_digest_count = ($cold_json.stamped_elf_digests? | default [] | length)
    let allowlist_digest_count = ($allowlist_lines | length)
    if $allowlist_digest_count != $stamped_digest_count {
        error make { msg: $"B2 allowlist digest count mismatch: file=($allowlist_digest_count) receipt=($stamped_digest_count)" }
    }
    let adopted_count = ($cold_json.adopted? | default [] | length)

    # Verify graduated root binary exists and executes cleanly from ephemeral Mantle store
    let root_basename = ($root_path | path basename)
    let graduated_root_dir = ($b2_dest_store | path join $root_basename)
    mut graduated_exec_verified = false
    mut graduated_exec_cmd = ""
    let bin_dir = ($graduated_root_dir | path join "bin")
    if ($bin_dir | path exists) {
        let bins = (ls $bin_dir | where type == "file" | get name)
        if not ($bins | is-empty) {
            let candidate_bin = ($bins | first)
            $graduated_exec_cmd = $"($candidate_bin) --version"
            let exec_res = (^$candidate_bin --version | complete)
            if $exec_res.exit_code == 0 {
                $graduated_exec_verified = true
            }
        }
    }

    # 2. Idempotent warm re-run skip latency
    let warm_t0 = (date now)
    let warm_res = (
        ^$mantle_bin
            --state-dir $b2_state
            --json
            store graduate-closure
            $root_path
            --dest-store $b2_dest_store
            --stamp-hw-kind software_ephemeral
            --allowlist-out $b2_allowlist
            --adopt
        | complete
    )
    let warm_t1 = (date now)
    if $warm_res.exit_code != 0 {
        error make { msg: $"B2 idempotent warm re-run failed (exit ($warm_res.exit_code)): ($warm_res.stderr)" }
    }
    let warm_ms = (duration-ms $warm_t0 $warm_t1)
    let warm_json = ($warm_res.stdout | from json)
    if ($warm_json.graduated_count != 0) or ($warm_json.skipped_existing_count != $total_entries) {
        error make { msg: $"B2 warm re-run was not idempotent: graduated=($warm_json.graduated_count) skipped=($warm_json.skipped_existing_count) total=($total_entries)" }
    }
    let warm_speedup_vs_cold_x = if $warm_ms > 0.0 { round3 ($cold_ms / $warm_ms) } else { 0.0 }

    {
        id: "B2_parallel_transitive_closure_graduation",
        milestone: "M1",
        root_store_path: $root_path,
        root_package: $root_basename,
        stamp_hw_kind: "software_ephemeral",
        receipt_schema: $cold_json.schema,
        closure_blake3_hex: $cold_json.closure_blake3_hex,
        cold_graduation: {
            total_entries: $total_entries,
            graduated_count: $graduated_count,
            skipped_existing_count: $skipped_cold,
            cycles_broken: $cold_json.cycles_broken,
            adopted_count: $adopted_count,
            topological_entries: ($cold_json.topological_entries? | default []),
            total_nar_bytes: $total_nar_bytes,
            total_nar_mb: (round3 ($total_nar_bytes / 1000000.0)),
            elf_files_processed: $elf_files_processed,
            elf_files_relocated: $elf_files_relocated,
            elf_files_verified: $cold_json.elf_files_verified,
            elf_executables_stamped: $elf_executables_stamped,
            runpath_dirs_verified: $cold_json.runpath_dirs_verified,
            interp_paths_verified: $cold_json.interp_paths_verified,
            scripts_rewritten: $scripts_rewritten,
            symlinks_retargeted: $symlinks_retargeted,
            allowlist_digest_count: $allowlist_digest_count,
            elapsed_ms: $cold_ms,
            entries_per_sec: (safe-rate ($graduated_count | into float) $cold_ms),
            mb_per_sec: (safe-rate ($total_nar_bytes / 1000000.0) $cold_ms),
            graduated_binary_exec_verified: $graduated_exec_verified,
            graduated_binary_exec_probe: $graduated_exec_cmd,
        },
        warm_idempotent_skip: {
            total_entries: $warm_json.total_entries,
            graduated_count: $warm_json.graduated_count,
            skipped_existing_count: $warm_json.skipped_existing_count,
            elapsed_ms: $warm_ms,
            entries_per_sec: (safe-rate ($warm_json.skipped_existing_count | into float) $warm_ms),
            speedup_vs_cold_x: $warm_speedup_vs_cold_x,
        },
        ok: true,
    }
}

def fingerprint-package [pkg_root: string]: nothing -> record {
    let files = (
        glob ($pkg_root | path join "**/*") --no-dir
        | sort
    )
    let file_count = ($files | length)
    let bin_dir = ($pkg_root | path join "bin")
    let main_bin = if ($bin_dir | path exists) {
        let bins = (ls $bin_dir | where type == "file" | sort-by name | get name)
        if ($bins | is-empty) { "" } else { $bins | first }
    } else {
        ""
    }
    let main_bin_sha256 = if (not ($main_bin | is-empty)) and ($main_bin | path exists) {
        open --raw $main_bin | hash sha256
    } else {
        ""
    }
    let main_bin_size = if (not ($main_bin | is-empty)) and ($main_bin | path exists) {
        ls -l $main_bin | get 0.size | into int
    } else {
        0
    }
    {
        file_count: $file_count,
        main_bin: $main_bin,
        main_bin_sha256: $main_bin_sha256,
        main_bin_size: $main_bin_size,
    }
}

def run-b3-relocate [
    mantle_bin: string
    bench_root: string
    source_path: string
]: nothing -> record {
    let b3_root = ($bench_root | path join "b3")
    let b3_dest_store = ($b3_root | path join "mantle-store")
    mkdir $b3_dest_store

    let pre_fp = (fingerprint-package $source_path)

    # 1. Cold immutable single-entry relocation
    let reloc_t0 = (date now)
    let reloc_res = (
        ^$mantle_bin
            store relocate
            $source_path
            --dest-store $b3_dest_store
            --json
        | complete
    )
    let reloc_t1 = (date now)
    if $reloc_res.exit_code != 0 {
        error make { msg: $"B3 cold store relocate failed (exit ($reloc_res.exit_code)): ($reloc_res.stderr)" }
    }
    let reloc_ms = (duration-ms $reloc_t0 $reloc_t1)
    let reloc_json = ($reloc_res.stdout | from json)

    # Verify source immutability after relocation
    let post_fp = (fingerprint-package $source_path)
    let source_immutable_verified = (
        ($pre_fp.file_count == $post_fp.file_count)
        and ($pre_fp.main_bin_sha256 == $post_fp.main_bin_sha256)
        and ($pre_fp.main_bin_size == $post_fp.main_bin_size)
        and ($reloc_json.dest_path != $source_path)
    )
    if not $source_immutable_verified {
        error make { msg: "B3 source immutability verification FAILED" }
    }
    if not ($reloc_json.read_only_enforced? | default false) {
        error make { msg: "B3 relocated destination did not enforce read-only permissions" }
    }
    let dest_fp_before_rerun = (fingerprint-package $reloc_json.dest_path)

    # 2. Fail-closed re-run collision check (exact same command must refuse overwrite)
    let rerun_t0 = (date now)
    let rerun_res = (
        ^$mantle_bin
            store relocate
            $source_path
            --dest-store $b3_dest_store
            --json
        | complete
    )
    let rerun_t1 = (date now)
    let rerun_ms = (duration-ms $rerun_t0 $rerun_t1)
    let fail_closed_collision_verified = ($rerun_res.exit_code != 0)
    if not $fail_closed_collision_verified {
        error make { msg: "B3 fail-closed re-run collision check FAILED: second relocate unexpectedly exited 0" }
    }
    let dest_fp_after_rerun = (fingerprint-package $reloc_json.dest_path)
    let dest_preserved_after_collision = (
        ($dest_fp_before_rerun.file_count == $dest_fp_after_rerun.file_count)
        and ($dest_fp_before_rerun.main_bin_sha256 == $dest_fp_after_rerun.main_bin_sha256)
    )
    if not $dest_preserved_after_collision {
        error make { msg: "B3 destination was altered by failed re-run collision" }
    }

    {
        id: "B3_immutable_single_entry_relocation",
        milestone: "M1-M3",
        source_path: $source_path,
        source_package: ($source_path | path basename),
        dest_path: $reloc_json.dest_path,
        receipt_schema: $reloc_json.schema,
        nar_size: $reloc_json.nar_size,
        nar_mb: (round3 ($reloc_json.nar_size / 1000000.0)),
        nar_blake3: $reloc_json.nar_blake3,
        elf_files_processed: $reloc_json.elf_files_processed,
        elf_files_relocated: $reloc_json.elf_files_relocated,
        scripts_rewritten: $reloc_json.scripts_rewritten,
        symlinks_retargeted: $reloc_json.symlinks_retargeted,
        non_elf_files_copied: $reloc_json.non_elf_files_copied,
        read_only_enforced: $reloc_json.read_only_enforced,
        elapsed_ms: $reloc_ms,
        mb_per_sec: (safe-rate ($reloc_json.nar_size / 1000000.0) $reloc_ms),
        source_immutable_verified: $source_immutable_verified,
        source_main_bin_sha256: $pre_fp.main_bin_sha256,
        fail_closed_rerun_collision: {
            verified: $fail_closed_collision_verified,
            exit_code: $rerun_res.exit_code,
            elapsed_ms: $rerun_ms,
            dest_preserved: $dest_preserved_after_collision,
            error_excerpt: ($rerun_res.stderr | str trim | lines | first | default ""),
        },
        ok: true,
    }
}

def run-b4-zero-nix-devshell [repo_root: string, bench_root: string]: nothing -> record {
    let mantle_shell_nu = ($repo_root | path join "benchmarks" "mantle_shell.nu")
    let devshell_ncl = ($repo_root | path join "mantle.devshell.ncl")
    if not ($mantle_shell_nu | path exists) {
        error make { msg: $"B4 missing ($mantle_shell_nu)" }
    }
    if not ($devshell_ncl | path exists) {
        error make { msg: $"B4 missing ($devshell_ncl)" }
    }

    # Isolate XDG_CACHE_HOME inside bench_root so cold really misses cache and warm hits cache cleanly
    let xdg_cache = ($bench_root | path join "b4-xdg-cache")
    mkdir $xdg_cache

    # 1. Cold devshell check (--no-cache)
    let cold_shell_t0 = (date now)
    let cold_shell_res = (
        with-env { XDG_CACHE_HOME: $xdg_cache } {
            ^nu $mantle_shell_nu --repo-root $repo_root --check --no-cache --json | complete
        }
    )
    let cold_shell_t1 = (date now)
    if $cold_shell_res.exit_code != 0 {
        error make { msg: $"B4 cold mantle_shell.nu failed (exit ($cold_shell_res.exit_code)): ($cold_shell_res.stderr)" }
    }
    let cold_shell_wall_ms = (duration-ms $cold_shell_t0 $cold_shell_t1)
    let cold_shell_json = ($cold_shell_res.stdout | from json)
    if (not ($cold_shell_json.ok? | default false)) or (($cold_shell_json.nix_invocations? | default (-1)) != 0) {
        error make { msg: $"B4 cold mantle_shell.nu contract violated: ok=($cold_shell_json.ok?) nix_invocations=($cold_shell_json.nix_invocations?)" }
    }

    # Prime cache once, then measure 5 warm devshell checks
    let prime_res = (
        with-env { XDG_CACHE_HOME: $xdg_cache } {
            ^nu $mantle_shell_nu --repo-root $repo_root --check --json | complete
        }
    )
    if $prime_res.exit_code != 0 {
        error make { msg: $"B4 warm cache prime failed: ($prime_res.stderr)" }
    }

    mut warm_wall_samples = []
    mut warm_internal_samples = []
    mut all_warm_cache_hit = true
    mut all_warm_zero_nix = true
    for _ in 0..<5 {
        let t0 = (date now)
        let res = (
            with-env { XDG_CACHE_HOME: $xdg_cache } {
                ^nu $mantle_shell_nu --repo-root $repo_root --check --json | complete
            }
        )
        let t1 = (date now)
        if $res.exit_code != 0 {
            error make { msg: $"B4 warm mantle_shell.nu failed: ($res.stderr)" }
        }
        let parsed = ($res.stdout | from json)
        if not ($parsed.cache_hit? | default false) {
            $all_warm_cache_hit = false
        }
        if ($parsed.nix_invocations? | default (-1)) != 0 {
            $all_warm_zero_nix = false
        }
        $warm_wall_samples = ($warm_wall_samples | append (duration-ms $t0 $t1))
        $warm_internal_samples = ($warm_internal_samples | append ($parsed.elapsed_ms? | default 0.0 | into float))
    }
    if (not $all_warm_cache_hit) or (not $all_warm_zero_nix) {
        error make { msg: $"B4 warm devshell invariant failed: cache_hit=($all_warm_cache_hit) zero_nix=($all_warm_zero_nix)" }
    }

    # 2. Pure Nickel typecheck + eval on mantle.devshell.ncl (cold + 5 warm runs)
    let nickel_bin = ($cold_shell_json.required_tools?.nickel?.path? | default "" | str trim)
    if ($nickel_bin | is-empty) or (not ($nickel_bin | path exists)) {
        error make { msg: $"B4 could not resolve nickel binary from mantle_shell.nu: '($nickel_bin)'" }
    }

    let ncl_cold_t0 = (date now)
    let tc_cold = (^$nickel_bin typecheck $devshell_ncl | complete)
    if $tc_cold.exit_code != 0 {
        error make { msg: $"B4 nickel typecheck failed: ($tc_cold.stderr)" }
    }
    let ev_cold = (^$nickel_bin eval $devshell_ncl | complete)
    let ncl_cold_t1 = (date now)
    if $ev_cold.exit_code != 0 {
        error make { msg: $"B4 nickel eval failed: ($ev_cold.stderr)" }
    }
    let ncl_cold_ms = (duration-ms $ncl_cold_t0 $ncl_cold_t1)

    mut ncl_warm_samples = []
    for _ in 0..<5 {
        let t0 = (date now)
        let tc = (^$nickel_bin typecheck $devshell_ncl | complete)
        let ev = (^$nickel_bin eval $devshell_ncl | complete)
        let t1 = (date now)
        if ($tc.exit_code != 0) or ($ev.exit_code != 0) {
            error make { msg: $"B4 warm nickel typecheck+eval failed" }
        }
        $ncl_warm_samples = ($ncl_warm_samples | append (duration-ms $t0 $t1))
    }

    {
        id: "B4_zero_nix_devshell_and_nickel_eval",
        milestone: "M5",
        nix_invocations: 0,
        devshell_ncl: "mantle.devshell.ncl",
        mantle_shell_nu: "benchmarks/mantle_shell.nu",
        nickel_bin: $nickel_bin,
        devshell_cold: {
            ok: $cold_shell_json.ok,
            nix_invocations: $cold_shell_json.nix_invocations,
            config_source: ($cold_shell_json.config_source? | default ""),
            cache_hit: ($cold_shell_json.cache_hit? | default false),
            wall_ms: $cold_shell_wall_ms,
            internal_elapsed_ms: ($cold_shell_json.elapsed_ms? | default 0.0),
        },
        devshell_warm: {
            all_cache_hit: $all_warm_cache_hit,
            nix_invocations: 0,
            wall: (summarize-ms $warm_wall_samples),
            internal: (summarize-ms $warm_internal_samples),
        },
        nickel_typecheck_and_eval: {
            nix_invocations: 0,
            cold_wall_ms: $ncl_cold_ms,
            warm_wall: (summarize-ms $ncl_warm_samples),
        },
        ok: true,
    }
}

def main [
    --mantle-bin: string = ""
    --out: string = "benchmarks/results/v4-live-report.json"
    --repo-root: string = "."
    --b2-root: string = ""
    --b3-root: string = ""
    --b1-count: int = 256
    --b1-seq-count: int = 32
    --json
] {
    let suite_t0 = (date now)
    let root = (resolve-repo-root $repo_root)
    let mantle_bin_abs = (resolve-mantle-bin $mantle_bin $root)
    let out_abs = if ($out | is-empty) {
        ""
    } else if ($out | str starts-with "/") {
        $out
    } else {
        $root | path join $out
    }

    let b2_pkg = (discover-package-root $b2_root ["jq" "rg" "nu" "coreutils"])
    let b3_pkg = (discover-package-root $b3_root ["rg" "jq" "nu" "coreutils"])

    let git_rev = (try { ^git -C $root rev-parse --short HEAD | str trim } catch { "unknown" })
    let git_rev_full = (try { ^git -C $root rev-parse HEAD | str trim } catch { "unknown" })
    let mantle_ver = (try { ^$mantle_bin_abs --version | str trim } catch { "unknown" })
    let host_info = (sys host)
    let cpu_count = (sys cpu | length)

    let ts_ns = (date now | format date "%Y%m%d%H%M%S%f")
    let bench_root = $"/tmp/mantle-v4-bench-($ts_ns)"
    mkdir $bench_root

    let results = try {
        let b1 = (run-b1-adopt $mantle_bin_abs $bench_root $b1_count $b1_seq_count)
        let b2 = (run-b2-graduate-closure $mantle_bin_abs $bench_root $b2_pkg)
        let b3 = (run-b3-relocate $mantle_bin_abs $bench_root $b3_pkg)
        let b4 = (run-b4-zero-nix-devshell $root $bench_root)
        { b1: $b1, b2: $b2, b3: $b3, b4: $b4 }
    } catch {|err|
        cleanup-workspace $bench_root
        error make { msg: $"Mantle v4 benchmark suite failed: ($err.msg)" }
    }

    cleanup-workspace $bench_root
    let workspace_cleaned = (not ($bench_root | path exists))
    let suite_t1 = (date now)
    let total_elapsed_ms = (duration-ms $suite_t0 $suite_t1)

    let report = {
        schema: "mantle.v4-benchmark-report.v1",
        repo: "OnixResearch/mantle",
        git_rev: $git_rev,
        git_rev_full: $git_rev_full,
        timestamp_utc: (date now | date to-timezone utc | format date "%Y-%m-%dT%H:%M:%SZ"),
        host: {
            hostname: ($host_info.hostname? | default "unknown"),
            os: ($host_info.name? | default "linux"),
            kernel: ($host_info.kernel_version? | default "unknown"),
            cpu_logical_cores: $cpu_count,
        },
        mantle_binary: {
            path: $mantle_bin_abs,
            version: $mantle_ver,
            build_profile: "release",
        },
        nix_invocations: 0,
        ephemeral_workspace_cleaned: $workspace_cleaned,
        total_suite_elapsed_ms: $total_elapsed_ms,
        ok: ($results.b1.ok and $results.b2.ok and $results.b3.ok and $results.b4.ok and $workspace_cleaned),
        benchmarks: {
            b1_batched_parallel_store_adopt: $results.b1,
            b2_parallel_transitive_closure_graduation: $results.b2,
            b3_immutable_single_entry_relocation: $results.b3,
            b4_zero_nix_devshell_and_nickel_eval: $results.b4,
        },
    }

    if not ($out_abs | is-empty) {
        mkdir ($out_abs | path dirname)
        $"($report | to json --indent 2)\n" | save --raw -f $out_abs
    }

    if $json {
        print ($report | to json --indent 2)
    } else {
        let b1 = $results.b1
        let b2 = $results.b2
        let b3 = $results.b3
        let b4 = $results.b4
        print $"=== Mantle v4 Live Benchmark Pack \(($git_rev), release, nix_invocations=0\) ==="
        print $"  [B1] Batched Adopt 256 cold : ($b1.cold_batch.elapsed_ms) ms | ($b1.cold_batch.paths_per_sec) paths/s | ($b1.cold_batch.mb_per_sec) MB/s \(($b1.total_nar_mb) MB NAR, ($b1.total_cross_references_detected) refs\)"
        print $"  [B1] Batched Adopt 256 warm : ($b1.warm_readopt_skip.elapsed_ms) ms | ($b1.warm_readopt_skip.paths_per_sec) paths/s \(($b1.warm_readopt_skip.speedup_vs_cold_x)x vs cold\)"
        print $"  [B1] Sequential Adopt 32    : ($b1.sequential_single_path.elapsed_ms) ms | ($b1.sequential_single_path.paths_per_sec) paths/s \(batch speedup: ($b1.batch_speedup_vs_sequential_x)x\)"
        print $"  [B2] Graduate Closure cold  : ($b2.cold_graduation.elapsed_ms) ms | ($b2.cold_graduation.graduated_count)/($b2.cold_graduation.total_entries) entries | ($b2.cold_graduation.elf_files_relocated) ELFs relocated, ($b2.cold_graduation.elf_executables_stamped) stamped, ($b2.cold_graduation.allowlist_digest_count) allowlist digests \(exec_ok=($b2.cold_graduation.graduated_binary_exec_verified)\)"
        print $"  [B2] Graduate Closure warm  : ($b2.warm_idempotent_skip.elapsed_ms) ms | ($b2.warm_idempotent_skip.skipped_existing_count) skipped \(($b2.warm_idempotent_skip.speedup_vs_cold_x)x vs cold\)"
        print $"  [B3] Relocate Single Entry  : ($b3.elapsed_ms) ms | ($b3.source_package) \(($b3.nar_mb) MB, ($b3.elf_files_relocated) ELFs, src_immutable=($b3.source_immutable_verified), collision_exit=($b3.fail_closed_rerun_collision.exit_code) in ($b3.fail_closed_rerun_collision.elapsed_ms) ms\)"
        print $"  [B4] Zero-Nix DevShell      : cold=($b4.devshell_cold.wall_ms) ms \(internal=($b4.devshell_cold.internal_elapsed_ms) ms\), warm_median=($b4.devshell_warm.wall.median_ms) ms \(nix_invocations=0\)"
        print $"  [B4] Nickel Typecheck+Eval  : cold=($b4.nickel_typecheck_and_eval.cold_wall_ms) ms, warm_median=($b4.nickel_typecheck_and_eval.warm_wall.median_ms) ms \(nix_invocations=0\)"
        print $"  [OK] Total suite elapsed: ($total_elapsed_ms) ms | Report saved: ($out_abs) | Workspace cleaned: ($workspace_cleaned)"
    }
}
