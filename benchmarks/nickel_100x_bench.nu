#!/usr/bin/env nu
# Pure-Nushell Nickel 100x Benchmark & Contract Verification Harness.
#
# Measures and verifies:
# 1. `mantle.ncl` canonical repo manifest schema contract (`schema == "mantle.repo.v1"`,
#    algebraic overlay merging, negative contract rejection, zero Nix invocations).
# 2. External `nickel export` subprocess cold wall time on `mantle.ncl` (or `--target`).
# 3. Embedded in-process `mantle eval` cold, persistent BLAKE3 disk-cached (`--cache-dir`),
#    optional Aspen Iroh QUIC fleet cache (`--peers`/`--host`), parallel multi-field
#    (`--fields`), and `mantle-fast eval` warm RAM daemon dispatch (gracefully detected).
# 4. Confined import-closure escape check (`--allow-root` rejecting `../outside.ncl`).
#
# Zero Python, zero POSIX shell, zero Nix CLI invocations.
#
# Usage:
#   nu benchmarks/nickel_100x_bench.nu [--json]
#   nu benchmarks/nickel_100x_bench.nu --mantle <path> --target <file> [--peers <path> --host <name>] [--json]

const SCHEMA_VERSION = "mantle.nickel-100x-bench.v1"
const EXPECTED_MANIFEST_SCHEMA = "mantle.repo.v1"
const PREFERRED_NICKEL_BIN = "/nix/store/pac5iqpjwzikq5gagg3vp3bcr6fj6ahh-nickel-1.18.0/bin/nickel"
const DEFAULT_MANTLE_BIN = "/nix/store/2zq1r65fjrmjsf59ims0zf9g5rfbki2c-mantle-5642ab4bf-x86_64/bin/mantle"

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd)
    if ($cwd | path join "mantle.ncl" | path exists) and ($cwd | path join "lib/repo_manifest.ncl" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE? | default "" | path dirname | path dirname)
    if (not ($script_repo | is-empty)) and ($script_repo | path join "mantle.ncl" | path exists) {
        return $script_repo
    }
    $cwd
}

def find-nickel [] {
    if ($PREFERRED_NICKEL_BIN | path exists) {
        return $PREFERRED_NICKEL_BIN
    }
    let on_path = (which nickel | get -o 0.path | default "")
    if (not ($on_path | is-empty)) and ($on_path | path exists) {
        return ($on_path | path expand)
    }
    let mantle_hits = (try { glob "/mantle/store/*-nickel-*/bin/nickel" | sort } catch { [] })
    if ($mantle_hits | is-not-empty) {
        return ($mantle_hits | last)
    }
    let store_hits = (try { glob "/nix/store/*-nickel-*/bin/nickel" | sort } catch { [] })
    if ($store_hits | is-not-empty) {
        let ranked = (
            $store_hits
            | each {|p|
                let m = ($p | parse -r 'nickel-(?<ver>[0-9]+\.[0-9]+\.[0-9]+)')
                let ver = if ($m | is-not-empty) { $m.0.ver } else { "0.0.0" }
                { path: $p, ver: $ver }
            }
            | sort-by ver path
        )
        return ($ranked | last | get path)
    }
    error make { msg: "[nickel-100x-bench] nickel binary not found on PATH, /mantle/store, or /nix/store" }
}

def find-mantle [explicit: string]: nothing -> string {
    if not ($explicit | is-empty) {
        let expanded = ($explicit | path expand)
        if not ($expanded | path exists) {
            error make { msg: $"[nickel-100x-bench] --mantle binary not found: ($expanded)" }
        }
        return $expanded
    }
    let on_path = (which mantle | get -o 0.path | default "")
    if (not ($on_path | is-empty)) and ($on_path | path exists) {
        return ($on_path | path expand)
    }
    if ($DEFAULT_MANTLE_BIN | path exists) {
        return $DEFAULT_MANTLE_BIN
    }
    let mantle_hits = (try { glob "/mantle/store/*-mantle-*/bin/mantle" | sort } catch { [] })
    if ($mantle_hits | is-not-empty) {
        return ($mantle_hits | last)
    }
    let store_hits = (try { glob "/nix/store/*-mantle-*/bin/mantle" | sort } catch { [] })
    if ($store_hits | is-not-empty) {
        return ($store_hits | last)
    }
    ""
}

def find-mantle-fast [explicit: string, mantle_bin: string]: nothing -> string {
    if not ($explicit | is-empty) {
        let expanded = ($explicit | path expand)
        if not ($expanded | path exists) {
            error make { msg: $"[nickel-100x-bench] --mantle-fast binary not found: ($expanded)" }
        }
        return $expanded
    }
    if not ($mantle_bin | is-empty) {
        let sibling = (($mantle_bin | path dirname) | path join "mantle-fast")
        if ($sibling | path exists) {
            return ($sibling | path expand)
        }
    }
    let on_path = (which mantle-fast | get -o 0.path | default "")
    if (not ($on_path | is-empty)) and ($on_path | path exists) {
        return ($on_path | path expand)
    }
    ""
}

def probe-mantle-eval [mantle_bin: string]: nothing -> bool {
    if ($mantle_bin | is-empty) or (not ($mantle_bin | path exists)) {
        return false
    }
    let res = (^$mantle_bin eval --help | complete)
    ($res.exit_code == 0) and (($res.stdout | str contains "--cache-dir") or ($res.stdout | str contains "--field") or ($res.stdout | str contains "--receipt"))
}

def stats-from-ms [samples: list<float>]: nothing -> record {
    let sorted = ($samples | sort)
    let count = ($sorted | length)
    if $count == 0 {
        return { trials: 0, trials_ms: [], min_ms: 0.0, median_ms: 0.0, max_ms: 0.0, mean_ms: 0.0 }
    }
    let mid = ($count // 2)
    let median = if (($count mod 2) == 1) {
        $sorted | get $mid
    } else {
        ((($sorted | get ($mid - 1)) + ($sorted | get $mid)) / 2.0) | math round --precision 3
    }
    let mean = (($sorted | math avg) | math round --precision 3)
    {
        trials: $count,
        trials_ms: $samples,
        min_ms: ($sorted | first | math round --precision 3),
        median_ms: ($median | math round --precision 3),
        max_ms: ($sorted | last | math round --precision 3),
        mean_ms: $mean,
    }
}

def compute-speedup [baseline_ms: float, candidate_ms: float] {
    if ($candidate_ms <= 0.0) or ($baseline_ms <= 0.0) {
        return null
    }
    (($baseline_ms / $candidate_ms) | math round --precision 2)
}

def is-compatible-onixos-lib [lib_dir: string]: nothing -> bool {
    let onix_ncl = ($lib_dir | path join "onix.ncl")
    let testing_ncl = ($lib_dir | path join "testing.ncl")
    if (not ($onix_ncl | path exists)) or (not ($testing_ncl | path exists)) {
        return false
    }
    let raw = (try { open --raw $testing_ncl } catch { "" })
    $raw | str contains "package_paths"
}

def resolve-onixos-lib-dir [explicit: string]: nothing -> string {
    if not ($explicit | is-empty) {
        let p = ($explicit | path expand)
        if ($p | path join "onix.ncl" | path exists) {
            return $p
        }
        if ($p | path join "lib/onix.ncl" | path exists) {
            return ($p | path join "lib")
        }
        error make { msg: $"[nickel-100x-bench] --onixos-lib missing onix.ncl: ($p)" }
    }
    let env_lib = ($env.ONIXOS_LIB? | default "")
    if not ($env_lib | is-empty) {
        let p = ($env_lib | path expand)
        if ($p | path join "onix.ncl" | path exists) {
            return $p
        }
        if ($p | path join "lib/onix.ncl" | path exists) {
            return ($p | path join "lib")
        }
    }
    let home = ($env.HOME? | default "/home/brittonr")
    let candidates = [
        "/var/lib/onixos-builder/onixos/lib",
        ($home | path join "git/OnixResearch/onixos/lib"),
        ($home | path join "git/onixcomputer/OnixOS/lib"),
        ($home | path join "git/onixos/lib"),
    ]
    for c in $candidates {
        if (is-compatible-onixos-lib $c) {
            return $c
        }
    }
    mut store_cands = []
    for pat in ["/mantle/store/*-source/lib/onix.ncl", "/nix/store/*-source/lib/onix.ncl"] {
        let hits = (try { glob $pat } catch { [] })
        for h in $hits {
            let d = ($h | path dirname)
            if (is-compatible-onixos-lib $d) {
                let sz = (try { ls -l $h | get 0.size | into int } catch { 0 })
                $store_cands = ($store_cands | append { dir: $d, size: $sz })
            }
        }
    }
    if ($store_cands | is-not-empty) {
        return ($store_cands | sort-by size dir | last | get dir)
    }
    ""
}

def prepare-target-eval [target_file: string, tmp_dir: string, onixos_lib_explicit: string]: nothing -> record {
    let raw = (open --raw $target_file)
    let first_code_line = (
        $raw
        | lines
        | each {|l| $l | str trim }
        | where {|l| (not ($l | is-empty)) and (not ($l | str starts-with "#")) }
        | get -o 0
        | default ""
    )
    if ($first_code_line | str starts-with "fun onix =>") {
        let lib_dir = (resolve-onixos-lib-dir $onixos_lib_explicit)
        if ($lib_dir | is-empty) {
            error make { msg: $"[nickel-100x-bench] target ($target_file) expects an OnixOS lib (`fun onix =>`); pass --onixos-lib <dir>" }
        }
        let onix_ncl = ($lib_dir | path join "onix.ncl")
        let driver = ($tmp_dir | path join "onixos_target_driver.ncl")
        $"let onix = import \"($onix_ncl)\" in \(import \"($target_file)\"\) onix\n" | save -f $driver
        return {
            eval_file: $driver,
            wrapped_onixos_target: true,
            import_paths: [$lib_dir, ($target_file | path dirname)],
        }
    }
    {
        eval_file: $target_file,
        wrapped_onixos_target: false,
        import_paths: [($target_file | path dirname)],
    }
}

def build-import-args [flag: string, dirs: list<string>]: nothing -> list<string> {
    mut out = []
    for d in $dirs {
        $out = ($out | append [$flag, $d])
    }
    $out
}

def verify-mantle-manifest [repo_root: string, nickel_bin: string, tmp_dir: string]: nothing -> record {
    let t0 = (date now)
    let contract_ncl = ($repo_root | path join "lib/repo_manifest.ncl")
    let manifest_ncl = ($repo_root | path join "mantle.ncl")

    if not ($contract_ncl | path exists) {
        return { passed: false, nix_invocations: 0, error: $"missing ($contract_ncl)" }
    }
    if not ($manifest_ncl | path exists) {
        return { passed: false, nix_invocations: 0, error: $"missing ($manifest_ncl)" }
    }

    let tc = (^$nickel_bin typecheck $contract_ncl $manifest_ncl | complete)
    if $tc.exit_code != 0 {
        return {
            passed: false,
            nix_invocations: 0,
            stage: "typecheck",
            stderr: ($tc.stderr | str trim),
        }
    }

    let exp = (^$nickel_bin export --format json $manifest_ncl | complete)
    if $exp.exit_code != 0 {
        return {
            passed: false,
            nix_invocations: 0,
            stage: "export",
            stderr: ($exp.stderr | str trim),
        }
    }

    let parsed = ($exp.stdout | from json)
    mut failures = []

    if ($parsed.schema? | default "") != $EXPECTED_MANIFEST_SCHEMA {
        $failures = ($failures | append $"schema expected ($EXPECTED_MANIFEST_SCHEMA), got ($parsed.schema? | default '')")
    }
    if (($parsed.repo?.org? | default "") != "OnixResearch") or (($parsed.repo?.name? | default "") != "mantle") or (($parsed.repo?.edition? | default "") != "2024") {
        $failures = ($failures | append "repo identity mismatch")
    }
    if (($parsed.devShell?.schema? | default "") != "mantle.devshell.v1") or (($parsed.devShell?.nix_invocations_allowed? | default (-1)) != 0) {
        $failures = ($failures | append "devShell schema or nix_invocations_allowed mismatch")
    }

    let pkg_names = ($parsed.packages? | default {} | columns)
    for req_pkg in ["mantle", "mantle-rustc-wrapper", "mantle-p2p-hook"] {
        if not ($req_pkg in $pkg_names) {
            $failures = ($failures | append $"missing package: ($req_pkg)")
        } else {
            let p = ($parsed.packages | get $req_pkg)
            if (($p.store_prefix? | default "") != "/mantle/store") or (not ($p.hermetic_sandbox? | default false)) {
                $failures = ($failures | append $"package ($req_pkg) must enforce /mantle/store + hermetic_sandbox")
            }
        }
    }

    let check_names = ($parsed.checks? | default {} | columns)
    for req_chk in ["tcb_ratchet", "nix_elimination_ratchet", "repro_gate", "dominance_proof"] {
        if not ($req_chk in $check_names) {
            $failures = ($failures | append $"missing check: ($req_chk)")
        } else {
            let c = ($parsed.checks | get $req_chk)
            if (($c.nix_invocations_cap? | default (-1)) != 0) {
                $failures = ($failures | append $"check ($req_chk) nix_invocations_cap != 0")
            }
        }
    }

    let r = ($parsed.ratchets? | default {})
    if (($r.max_nix_files? | default (-1)) != 15) {
        $failures = ($failures | append $"ratchets.max_nix_files expected 15, got ($r.max_nix_files? | default (-1))")
    }
    if (($r.max_allow_suppressions? | default (-1)) != 0) {
        $failures = ($failures | append $"ratchets.max_allow_suppressions expected 0, got ($r.max_allow_suppressions? | default (-1))")
    }
    if (($r.max_remove_dir_all_sites? | default (-1)) != 1) {
        $failures = ($failures | append $"ratchets.max_remove_dir_all_sites expected 1, got ($r.max_remove_dir_all_sites? | default (-1))")
    }
    if (($r.min_verus_proofs? | default (-1)) != 197) {
        $failures = ($failures | append $"ratchets.min_verus_proofs expected 197, got ($r.min_verus_proofs? | default (-1))")
    }
    if (($r.max_devshell_wall_ms? | default (-1)) != 1000) {
        $failures = ($failures | append $"ratchets.max_devshell_wall_ms expected 1000, got ($r.max_devshell_wall_ms? | default (-1))")
    }

    let wf_names = ($parsed.workflows? | default [] | get name)
    for req_wf in ["mantle-nix-elimination-ratchet", "mantle-dominance-proof", "mantle-ratchet-master"] {
        if not ($req_wf in $wf_names) {
            $failures = ($failures | append $"missing workflow: ($req_wf)")
        }
    }

    # Verify algebraic overlay merging (&) preserves defaults and composes cleanly.
    let overlay_ok_file = ($tmp_dir | path join "overlay_valid.ncl")
    (
        $"let base = import \"($manifest_ncl)\" in\n"
        + $"let { MantleRepoManifest, .. } = import \"($contract_ncl)\" in\n"
        + "(base & { packages.mantle-fast = { bin = \"mantle-fast\", crate = \"mantle-fast\" } }) | MantleRepoManifest\n"
    ) | save -f $overlay_ok_file
    let overlay_ok_res = (^$nickel_bin export --format json $overlay_ok_file | complete)
    let overlay_merge_ok = if $overlay_ok_res.exit_code == 0 {
        let ov = ($overlay_ok_res.stdout | from json)
        (($ov.packages?.mantle-fast?.store_prefix? | default "") == "/mantle/store") and ($ov.packages?.mantle-fast?.hermetic_sandbox? | default false)
    } else {
        false
    }
    if not $overlay_merge_ok {
        $failures = ($failures | append "algebraic overlay merge test failed")
    }

    # Verify strict fail-closed contract rejection on forged schema.
    let overlay_bad_file = ($tmp_dir | path join "overlay_bad_schema.ncl")
    (
        $"let base = import \"($manifest_ncl)\" in\n"
        + $"let { MantleRepoManifest, .. } = import \"($contract_ncl)\" in\n"
        + "(base & { schema | force = \"mantle.repo.v0\" }) | MantleRepoManifest\n"
    ) | save -f $overlay_bad_file
    let overlay_bad_res = (^$nickel_bin export --format json $overlay_bad_file | complete)
    let bad_schema_rejected = ($overlay_bad_res.exit_code != 0)
    if not $bad_schema_rejected {
        $failures = ($failures | append "forged schema 'mantle.repo.v0' was not rejected")
    }

    let elapsed_ms = ((((date now) - $t0) / 1ms) | math round --precision 3)
    {
        passed: ($failures | is-empty),
        schema: ($parsed.schema? | default ""),
        packages_count: ($pkg_names | length),
        checks_count: ($check_names | length),
        workflows_count: ($wf_names | length),
        overlay_merge_ok: $overlay_merge_ok,
        bad_schema_rejected: $bad_schema_rejected,
        nix_invocations: 0,
        elapsed_ms: $elapsed_ms,
        failures: $failures,
    }
}

def bench-external-nickel [nickel_bin: string, eval_file: string, import_paths: list<string>, trials: int]: nothing -> record {
    let i_args = (build-import-args "-I" $import_paths)
    mut samples = []
    mut last_stdout = ""
    mut last_err = ""
    mut all_ok = true

    for _ in 0..<$trials {
        let t0 = (date now)
        let res = (^$nickel_bin export --format json ...$i_args $eval_file | complete)
        let dt = ((((date now) - $t0) / 1ms) | math round --precision 3)
        if $res.exit_code != 0 {
            $all_ok = false
            $last_err = ($res.stderr | str trim)
        } else {
            $samples = ($samples | append $dt)
            $last_stdout = $res.stdout
        }
    }

    let parsed = if $all_ok and (not ($last_stdout | is-empty)) {
        try { $last_stdout | from json } catch { null }
    } else {
        null
    }
    let top_fields = if ($parsed != null) and (($parsed | describe) | str starts-with "record") {
        $parsed | columns | sort
    } else {
        []
    }

    {
        passed: $all_ok,
        nix_invocations: 0,
        nickel_subprocesses: $trials,
        stats: (stats-from-ms $samples),
        output_bytes: ($last_stdout | str length),
        top_level_fields: $top_fields,
        parsed_value: $parsed,
        stderr: $last_err,
    }
}

def bench-mantle-eval-cold [
    mantle_bin: string,
    eval_file: string,
    import_paths: list<string>,
    trials: int,
    baseline_ms: float,
    expected_value,
]: nothing -> record {
    let i_args = (build-import-args "--import-path" $import_paths)
    mut samples = []
    mut all_ok = true
    mut parity_ok = true
    mut last_err = ""
    mut closure_b3 = ""

    for _ in 0..<$trials {
        let t0 = (date now)
        let res = (^$mantle_bin eval $eval_file ...$i_args --no-cache --receipt | complete)
        let dt = ((((date now) - $t0) / 1ms) | math round --precision 3)
        if $res.exit_code != 0 {
            $all_ok = false
            $last_err = ($res.stderr | str trim)
        } else {
            $samples = ($samples | append $dt)
            let rec = (try { $res.stdout | from json } catch { null })
            if ($rec == null) or (($rec.status? | default "") != "ok") or (($rec.nix_invocations? | default (-1)) != 0) or (($rec.nickel_subprocesses? | default (-1)) != 0) {
                $all_ok = false
                $last_err = "mantle eval cold receipt invariant failed"
            } else {
                $closure_b3 = ($rec.closure_blake3? | default "")
                if ($expected_value != null) and (($rec.value? | default null) != $expected_value) {
                    $parity_ok = false
                }
            }
        }
    }

    let st = (stats-from-ms $samples)
    {
        status: (if ($all_ok and $parity_ok) { "ok" } else { "failed" }),
        supported: true,
        passed: ($all_ok and $parity_ok),
        parity_with_nickel_export: $parity_ok,
        closure_blake3: $closure_b3,
        nix_invocations: 0,
        nickel_subprocesses: 0,
        stats: $st,
        speedup_vs_nickel_export: (compute-speedup $baseline_ms $st.median_ms),
        stderr: $last_err,
    }
}

def bench-mantle-eval-disk-cache [
    mantle_bin: string,
    eval_file: string,
    import_paths: list<string>,
    cache_dir: string,
    peers: string,
    host: string,
    trials: int,
    baseline_ms: float,
]: nothing -> record {
    mkdir $cache_dir
    let i_args = (build-import-args "--import-path" $import_paths)

    # Warm disk cache once.
    let warm = (^$mantle_bin eval $eval_file ...$i_args --cache-dir $cache_dir --receipt | complete)
    if $warm.exit_code != 0 {
        return {
            status: "failed",
            supported: true,
            passed: false,
            nix_invocations: 0,
            nickel_subprocesses: 0,
            stderr: ($warm.stderr | str trim),
        }
    }

    mut samples = []
    mut all_ok = true
    mut saw_disk_hit = true
    mut last_cache_status = ""
    mut last_err = ""

    for _ in 0..<$trials {
        let t0 = (date now)
        let res = (^$mantle_bin eval $eval_file ...$i_args --cache-dir $cache_dir --receipt | complete)
        let dt = ((((date now) - $t0) / 1ms) | math round --precision 3)
        if $res.exit_code != 0 {
            $all_ok = false
            $last_err = ($res.stderr | str trim)
        } else {
            $samples = ($samples | append $dt)
            let rec = (try { $res.stdout | from json } catch { null })
            if ($rec == null) or (($rec.status? | default "") != "ok") or (($rec.nix_invocations? | default (-1)) != 0) or (($rec.nickel_subprocesses? | default (-1)) != 0) {
                $all_ok = false
                $last_err = "mantle eval disk-cache receipt invariant failed"
            } else {
                $last_cache_status = ($rec.cache_status? | default "" | into string)
                if not (($last_cache_status | str lowercase) | str contains "disk") {
                    $saw_disk_hit = false
                }
            }
        }
    }

    let fleet_probe = if (not ($peers | is-empty)) and (not ($host | is-empty)) {
        let fleet_cache = ($cache_dir | path join "fleet-probe")
        mkdir $fleet_cache
        let ft0 = (date now)
        let fres = (^$mantle_bin eval $eval_file ...$i_args --cache-dir $fleet_cache --peers $peers --host $host --receipt | complete)
        let fdt = ((((date now) - $ft0) / 1ms) | math round --precision 3)
        if $fres.exit_code == 0 {
            let frec = (try { $fres.stdout | from json } catch { {} })
            {
                enabled: true,
                passed: (($frec.status? | default "") == "ok"),
                elapsed_ms: $fdt,
                fleet_cache_hit: ($frec.fleet_cache_hit? | default false),
                cache_status: ($frec.cache_status? | default ""),
            }
        } else {
            {
                enabled: true,
                passed: false,
                elapsed_ms: $fdt,
                fleet_cache_hit: false,
                stderr: ($fres.stderr | str trim),
            }
        }
    } else {
        { enabled: false, passed: true }
    }

    let st = (stats-from-ms $samples)
    {
        status: (if ($all_ok and $saw_disk_hit and $fleet_probe.passed) { "ok" } else { "failed" }),
        supported: true,
        passed: ($all_ok and $saw_disk_hit and $fleet_probe.passed),
        cache_status: $last_cache_status,
        disk_hit_verified: $saw_disk_hit,
        fleet_cache_probe: $fleet_probe,
        nix_invocations: 0,
        nickel_subprocesses: 0,
        stats: $st,
        speedup_vs_nickel_export: (compute-speedup $baseline_ms $st.median_ms),
        stderr: $last_err,
    }
}

def bench-mantle-eval-parallel [
    mantle_bin: string,
    eval_file: string,
    import_paths: list<string>,
    top_fields: list<string>,
    trials: int,
    baseline_ms: float,
]: nothing -> record {
    if ($top_fields | length) < 2 {
        return {
            status: "skipped_single_value_target",
            supported: true,
            passed: true,
            fields_count: ($top_fields | length),
            nix_invocations: 0,
            nickel_subprocesses: 0,
        }
    }

    let fields_csv = ($top_fields | str join ",")
    let i_args = (build-import-args "--import-path" $import_paths)
    mut samples = []
    mut all_ok = true
    mut fields_parity_ok = true
    mut last_err = ""

    for _ in 0..<$trials {
        let t0 = (date now)
        let res = (^$mantle_bin eval $eval_file ...$i_args --fields $fields_csv --no-cache --receipt | complete)
        let dt = ((((date now) - $t0) / 1ms) | math round --precision 3)
        if $res.exit_code != 0 {
            $all_ok = false
            $last_err = ($res.stderr | str trim)
        } else {
            $samples = ($samples | append $dt)
            let rec = (try { $res.stdout | from json } catch { null })
            if ($rec == null) or (($rec.status? | default "") != "ok") or (($rec.nix_invocations? | default (-1)) != 0) or (($rec.nickel_subprocesses? | default (-1)) != 0) {
                $all_ok = false
                $last_err = "mantle eval --fields receipt invariant failed"
            } else {
                let got_cols = (try { $rec.value | columns | sort } catch { [] })
                if $got_cols != $top_fields {
                    $fields_parity_ok = false
                }
            }
        }
    }

    let st = (stats-from-ms $samples)
    {
        status: (if ($all_ok and $fields_parity_ok) { "ok" } else { "failed" }),
        supported: true,
        passed: ($all_ok and $fields_parity_ok),
        fields_count: ($top_fields | length),
        fields_parity_ok: $fields_parity_ok,
        nix_invocations: 0,
        nickel_subprocesses: 0,
        stats: $st,
        speedup_vs_nickel_export: (compute-speedup $baseline_ms $st.median_ms),
        stderr: $last_err,
    }
}

def bench-mantle-fast-daemon [
    mantle_bin: string,
    mantle_fast_bin: string,
    eval_file: string,
    import_paths: list<string>,
    tmp_dir: string,
    trials: int,
    baseline_ms: float,
]: nothing -> record {
    if ($mantle_fast_bin | is-empty) or (not ($mantle_fast_bin | path exists)) {
        return {
            status: "skipped_missing_mantle_fast",
            supported: false,
            passed: true,
            nix_invocations: 0,
            nickel_subprocesses: 0,
            reason: "mantle-fast thin client binary not found on PATH or next to --mantle",
        }
    }

    let sock_path = ($tmp_dir | path join "mantle-fast-bench.sock")
    let i_args = (build-import-args "--import-path" $import_paths)
    let daemon_job = (job spawn {
        ^$mantle_bin fast-daemon --socket $sock_path | complete | ignore
    })

    # Wait up to 2500ms for daemon socket readiness.
    mut ready = false
    for _ in 0..<50 {
        if ($sock_path | path exists) {
            $ready = true
            break
        }
        sleep 50ms
    }

    let result = if not $ready {
        {
            status: "failed",
            supported: true,
            passed: false,
            nix_invocations: 0,
            nickel_subprocesses: 0,
            stderr: $"fast-daemon socket did not appear at ($sock_path)",
        }
    } else {
        try {
            let env_map = { MANTLE_FAST_SOCKET: $sock_path, MANTLE_BIN: $mantle_bin }
            # Warm RAM cache once.
            let warm = (with-env $env_map { ^$mantle_fast_bin eval $eval_file ...$i_args --receipt | complete })
            if $warm.exit_code != 0 {
                {
                    status: "failed",
                    supported: true,
                    passed: false,
                    nix_invocations: 0,
                    nickel_subprocesses: 0,
                    stderr: ($warm.stderr | str trim),
                }
            } else {
                mut samples = []
                mut all_ok = true
                mut last_cache_status = ""
                mut last_err = ""
                for _ in 0..<$trials {
                    let t0 = (date now)
                    let res = (with-env $env_map { ^$mantle_fast_bin eval $eval_file ...$i_args --receipt | complete })
                    let dt = ((((date now) - $t0) / 1ms) | math round --precision 3)
                    if $res.exit_code != 0 {
                        $all_ok = false
                        $last_err = ($res.stderr | str trim)
                    } else {
                        $samples = ($samples | append $dt)
                        let rec = (try { $res.stdout | from json } catch { null })
                        if ($rec == null) or (($rec.status? | default "") != "ok") or (($rec.nix_invocations? | default (-1)) != 0) or (($rec.nickel_subprocesses? | default (-1)) != 0) {
                            $all_ok = false
                            $last_err = "mantle-fast eval receipt invariant failed"
                        } else {
                            $last_cache_status = ($rec.cache_status? | default "" | into string)
                        }
                    }
                }
                let st = (stats-from-ms $samples)
                {
                    status: (if $all_ok { "ok" } else { "failed" }),
                    supported: true,
                    passed: $all_ok,
                    cache_status: $last_cache_status,
                    nix_invocations: 0,
                    nickel_subprocesses: 0,
                    stats: $st,
                    speedup_vs_nickel_export: (compute-speedup $baseline_ms $st.median_ms),
                    stderr: $last_err,
                }
            }
        } catch {|err|
            {
                status: "failed",
                supported: true,
                passed: false,
                nix_invocations: 0,
                nickel_subprocesses: 0,
                stderr: $err.msg,
            }
        }
    }

    try { job kill $daemon_job }
    $result
}

def verify-confined-closure [mantle_bin: string, mantle_eval_supported: bool, tmp_dir: string]: nothing -> record {
    let outside = ($tmp_dir | path join "outside.ncl")
    let sandbox = ($tmp_dir | path join "sandbox")
    mkdir $sandbox
    let clean = ($sandbox | path join "clean.ncl")
    let escape = ($sandbox | path join "escape.ncl")

    "{ secret = \"outside-escape-sentinel\" }\n" | save -f $outside
    "{ ok = true, confined = true }\n" | save -f $clean
    "{ leaked = import \"../outside.ncl\" }\n" | save -f $escape

    if not $mantle_eval_supported {
        return {
            status: "skipped_pending_mantle_eval",
            supported: false,
            passed: true,
            fixture_verified: (($outside | path exists) and ($clean | path exists) and ($escape | path exists)),
            nix_invocations: 0,
            reason: "mantle binary does not yet expose `mantle eval --allow-root`",
        }
    }

    let ok_res = (^$mantle_bin eval $clean --allow-root $sandbox --no-cache --receipt | complete)
    let esc_res = (^$mantle_bin eval $escape --allow-root $sandbox --no-cache --receipt | complete)

    let clean_allowed = ($ok_res.exit_code == 0)
    let escape_rejected = ($esc_res.exit_code != 0)
    {
        status: (if ($clean_allowed and $escape_rejected) { "ok" } else { "failed" }),
        supported: true,
        passed: ($clean_allowed and $escape_rejected),
        clean_import_allowed: $clean_allowed,
        parent_escape_rejected: $escape_rejected,
        escape_stderr: ($esc_res.stderr | str trim),
        nix_invocations: 0,
        nickel_subprocesses: 0,
    }
}

def main [
    --mantle: string = ""       # Path to mantle binary (auto-detected if omitted)
    --mantle-fast: string = ""  # Path to mantle-fast binary (auto-detected if omitted)
    --target: string = ""       # Target .ncl file to benchmark (defaults to <repo>/mantle.ncl)
    --onixos-lib: string = ""   # Optional OnixOS lib/ dir when --target is onixos/tests.ncl
    --peers: string = ""        # Optional Aspen peers manifest JSON for fleet eval cache probe
    --host: string = ""         # Optional local host name for fleet eval cache probe
    --trials: int = 3           # Timed iterations per benchmark mode (>= 1)
    --json                      # Emit structured JSON report
] {
    if $trials < 1 {
        error make { msg: "[nickel-100x-bench] --trials must be >= 1" }
    }

    let t_start = (date now)
    let repo_root = (resolve-repo-root)
    let nickel_bin = (find-nickel)
    let mantle_bin = (find-mantle $mantle)
    let mantle_fast_bin = (find-mantle-fast $mantle_fast $mantle_bin)
    let mantle_eval_supported = (probe-mantle-eval $mantle_bin)

    let target_file = if ($target | is-empty) {
        $repo_root | path join "mantle.ncl"
    } else {
        $target | path expand
    }
    if not ($target_file | path exists) {
        error make { msg: $"[nickel-100x-bench] target file does not exist: ($target_file)" }
    }

    let suffix = (random chars --length 10)
    let tmp_dir = $"/tmp/mantle-nickel-100x-bench-($suffix)"
    mkdir $tmp_dir

    let run_outcome = (try {
        let manifest_check = (verify-mantle-manifest $repo_root $nickel_bin $tmp_dir)
        let target_prep = (prepare-target-eval $target_file $tmp_dir $onixos_lib)
        let ext_bench = (bench-external-nickel $nickel_bin $target_prep.eval_file $target_prep.import_paths $trials)

        let baseline_ms = $ext_bench.stats.median_ms

        let cold_bench = if $mantle_eval_supported {
            bench-mantle-eval-cold $mantle_bin $target_prep.eval_file $target_prep.import_paths $trials $baseline_ms $ext_bench.parsed_value
        } else {
            {
                status: "skipped_pending_mantle_eval",
                supported: false,
                passed: true,
                nix_invocations: 0,
                nickel_subprocesses: 0,
                reason: "mantle binary does not yet expose `mantle eval`",
            }
        }

        let disk_bench = if $mantle_eval_supported {
            bench-mantle-eval-disk-cache $mantle_bin $target_prep.eval_file $target_prep.import_paths ($tmp_dir | path join "disk-cache") $peers $host $trials $baseline_ms
        } else {
            {
                status: "skipped_pending_mantle_eval",
                supported: false,
                passed: true,
                nix_invocations: 0,
                nickel_subprocesses: 0,
                reason: "mantle binary does not yet expose `mantle eval --cache-dir`",
            }
        }

        let par_bench = if $mantle_eval_supported {
            bench-mantle-eval-parallel $mantle_bin $target_prep.eval_file $target_prep.import_paths $ext_bench.top_level_fields $trials $baseline_ms
        } else {
            {
                status: "skipped_pending_mantle_eval",
                supported: false,
                passed: true,
                nix_invocations: 0,
                nickel_subprocesses: 0,
                reason: "mantle binary does not yet expose `mantle eval --fields`",
            }
        }

        let daemon_bench = if $mantle_eval_supported {
            bench-mantle-fast-daemon $mantle_bin $mantle_fast_bin $target_prep.eval_file $target_prep.import_paths $tmp_dir $trials $baseline_ms
        } else {
            {
                status: "skipped_pending_mantle_eval",
                supported: false,
                passed: true,
                nix_invocations: 0,
                nickel_subprocesses: 0,
                reason: "mantle binary does not yet expose `mantle eval` / warm daemon RPC",
            }
        }

        let closure_check = (verify-confined-closure $mantle_bin $mantle_eval_supported $tmp_dir)

        let ext_clean = ($ext_bench | reject parsed_value)
        let all_passed = (
            $manifest_check.passed
            and $ext_clean.passed
            and $cold_bench.passed
            and $disk_bench.passed
            and $par_bench.passed
            and $daemon_bench.passed
            and $closure_check.passed
        )

        {
            ok: true,
            err: "",
            all_passed: $all_passed,
            manifest_check: $manifest_check,
            target_prep: $target_prep,
            external_nickel_export: $ext_clean,
            mantle_eval_cold: $cold_bench,
            mantle_eval_disk_cache: $disk_bench,
            mantle_eval_parallel_fields: $par_bench,
            mantle_fast_daemon_warm_ram: $daemon_bench,
            confined_import_closure: $closure_check,
        }
    } catch {|err|
        { ok: false, err: $err.msg, all_passed: false }
    })

    # Unconditional temp directory cleanup.
    rm -rf $tmp_dir
    let tmp_cleaned = (not ($tmp_dir | path exists))

    if not $run_outcome.ok {
        error make { msg: $"[nickel-100x-bench] fatal error: ($run_outcome.err)" }
    }

    let elapsed_ms = ((((date now) - $t_start) / 1ms) | math round --precision 3)
    let passed = ($run_outcome.all_passed and $tmp_cleaned)

    let report = {
        schema: $SCHEMA_VERSION,
        repo: "OnixResearch/mantle",
        verdict: (if $passed { "PASS" } else { "FAIL" }),
        passed: $passed,
        nix_invocations: 0,
        elapsed_ms: $elapsed_ms,
        tmp_cleaned: $tmp_cleaned,
        environment: {
            repo_root: $repo_root,
            target_file: $target_file,
            wrapped_onixos_target: $run_outcome.target_prep.wrapped_onixos_target,
            nickel_bin: $nickel_bin,
            mantle_bin: $mantle_bin,
            mantle_fast_bin: $mantle_fast_bin,
            mantle_eval_supported: $mantle_eval_supported,
            trials: $trials,
        },
        manifest_contract: $run_outcome.manifest_check,
        benchmarks: {
            external_nickel_export: $run_outcome.external_nickel_export,
            mantle_eval_cold: $run_outcome.mantle_eval_cold,
            mantle_eval_disk_cache: $run_outcome.mantle_eval_disk_cache,
            mantle_eval_parallel_fields: $run_outcome.mantle_eval_parallel_fields,
            mantle_fast_daemon_warm_ram: $run_outcome.mantle_fast_daemon_warm_ram,
        },
        confined_import_closure: $run_outcome.confined_import_closure,
    }

    if $json {
        print ($report | to json --indent 2)
    } else {
        let m_tag = if $report.manifest_contract.passed { "PASS" } else { "FAIL" }
        print $"  [($m_tag)] mantle.ncl schema contract \(schema=($report.manifest_contract.schema), pkgs=($report.manifest_contract.packages_count), checks=($report.manifest_contract.checks_count), workflows=($report.manifest_contract.workflows_count), overlay=($report.manifest_contract.overlay_merge_ok)\)"
        print $"  [INFO] external nickel export \(($target_file | path basename)\): median=($report.benchmarks.external_nickel_export.stats.median_ms)ms \(min=($report.benchmarks.external_nickel_export.stats.min_ms)ms, max=($report.benchmarks.external_nickel_export.stats.max_ms)ms, bytes=($report.benchmarks.external_nickel_export.output_bytes)\)"
        if $mantle_eval_supported {
            print $"  [INFO] mantle eval cold:     median=($report.benchmarks.mantle_eval_cold.stats.median_ms)ms \(speedup=($report.benchmarks.mantle_eval_cold.speedup_vs_nickel_export)x\)"
            print $"  [INFO] mantle eval disk:     median=($report.benchmarks.mantle_eval_disk_cache.stats.median_ms)ms \(speedup=($report.benchmarks.mantle_eval_disk_cache.speedup_vs_nickel_export)x, status=($report.benchmarks.mantle_eval_disk_cache.cache_status)\)"
            if ($report.benchmarks.mantle_eval_parallel_fields.status == "ok") {
                print $"  [INFO] mantle eval parallel: median=($report.benchmarks.mantle_eval_parallel_fields.stats.median_ms)ms \(speedup=($report.benchmarks.mantle_eval_parallel_fields.speedup_vs_nickel_export)x, fields=($report.benchmarks.mantle_eval_parallel_fields.fields_count)\)"
            }
            if ($report.benchmarks.mantle_fast_daemon_warm_ram.status == "ok") {
                print $"  [INFO] mantle-fast warm RAM: median=($report.benchmarks.mantle_fast_daemon_warm_ram.stats.median_ms)ms \(speedup=($report.benchmarks.mantle_fast_daemon_warm_ram.speedup_vs_nickel_export)x, status=($report.benchmarks.mantle_fast_daemon_warm_ram.cache_status)\)"
            }
            let c_tag = if $report.confined_import_closure.passed { "PASS" } else { "FAIL" }
            print $"  [($c_tag)] confined import-closure --allow-root \(clean_ok=($report.confined_import_closure.clean_import_allowed), escape_rejected=($report.confined_import_closure.parent_escape_rejected)\)"
        } else {
            print "  [SKIP] mantle eval / disk cache / parallel fields / fast-daemon / --allow-root \(pending `mantle eval` subcommand on installed mantle binary\)"
        }
        print $"[nickel-100x-bench] ($report.verdict) \(($elapsed_ms)ms, nix_invocations=0, tmp_cleaned=($tmp_cleaned)\)."
    }

    if not $passed {
        exit 1
    }
}
