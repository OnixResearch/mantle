#!/usr/bin/env nu
# SOTA Benchmark #1 / Duel 18:
# 10,000-Package Modular Catalog + 200-Package Transitive OS Closure Graph Eval
# Real `nix 2.36.0` (`nix eval --impure --json --file`) vs Mantle L2 Salsa/DICE `HotEvalDaemon`
#
# Benchmarks (100% offline, identical 100-shard x 100-package = 10,000-package topology
# and 20-layer diamond 200-package transitive OS closure):
#   1. Real `/run/current-system/sw/bin/nix eval --impure --json --file`:
#      - Cold 10,000-package catalog + 200-package OS closure eval (`nix_cold_ms`)
#      - 1-package edit in `shards/shard_00.nix` + full re-eval (`nix_1pkg_edit_ms`)
#      - Warm repeated eval across 5 runs (`nix_warm_p50_ms`)
#   2. Mantle L2 `HotEvalDaemon` over real 1-RTT `AF_UNIX` IPC (`sota_10k_catalog_eval_duel`):
#      - Cold 10,000-package catalog (100 shards) + 200-package OS closure (`cold_ms`)
#      - 1-package incremental edit -> 99/100 shards memoized (`incremental_1pkg_ms`)
#      - Warm repeated OS closure query across 50 requests (`warm_p50_ms`, `warm_p95_ms`, `warm_p99_ms`)
#
# Writes: proofs/results/duel_18_sota_10k_catalog_eval.json (schema: mantle.vs-nix-duel.v1)
#
# Usage:
#   nu proofs/duel_18_sota_10k_catalog_eval.nu [--release]

const SHARD_COUNT = 100
const PACKAGES_PER_SHARD = 100
const TOTAL_PACKAGES = 10000
const OS_CLOSURE_COUNT = 200
const OS_LAYER_WIDTH = 10
const EDITED_SHARD_IDX = 0
const EDITED_PKG_LOCAL_IDX = 7
const EDITED_PKG_NAME = "pkg-00-07"
const INITIAL_EDITED_VERSION = "2.4.1"
const UPDATED_EDITED_VERSION = "2.4.2"
const NIX_WARM_RUNS = 5

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-eval" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def median-ms [samples: list<float>]: nothing -> float {
    let sorted = ($samples | sort)
    let n = ($sorted | length)
    if $n == 0 {
        return 0.0
    }
    let mid = ($n // 2)
    if ($n mod 2) == 1 {
        $sorted | get $mid
    } else {
        ((($sorted | get ($mid - 1)) + ($sorted | get $mid)) / 2.0)
    }
}

def pad2 [n: int]: nothing -> string {
    if $n < 10 { $"0($n)" } else { $"($n)" }
}

def pkg-key [global_idx: int]: nothing -> string {
    let s = ($global_idx // $PACKAGES_PER_SHARD)
    let l = ($global_idx mod $PACKAGES_PER_SHARD)
    $"pkg_(pad2 $s)_(pad2 $l)"
}

def render-nix-shard [shard: int, edited_version: string]: nothing -> string {
    let licenses = ["MIT", "Apache-2.0", "BSD-3-Clause", "GPL-3.0-only", "MPL-2.0"]
    let categories = ["kernel", "libc", "crypto", "net", "fs", "runtime", "cli", "dev", "db", "gui"]
    let s2 = (pad2 $shard)
    let major = (1 + ($shard mod 4))

    let pkg_lines = (
        0..<$PACKAGES_PER_SHARD
        | each {|local|
            let global = ($shard * $PACKAGES_PER_SHARD + $local)
            let l2 = (pad2 $local)
            let key = $"pkg_($s2)_($l2)"
            let name = $"pkg-($s2)-($l2)"
            let version = if ($shard == $EDITED_SHARD_IDX) and ($local == $EDITED_PKG_LOCAL_IDX) {
                $edited_version
            } else {
                $"($major).($local // 10).($local mod 10)"
            }
            let license = ($licenses | get ($global mod 5))
            let category = ($categories | get ($global mod 10))
            let abi_rev = (1 + ($global mod 7))

            let deps_str = if $global < $OS_CLOSURE_COUNT {
                let layer = ($global // $OS_LAYER_WIDTH)
                let slot = ($global mod $OS_LAYER_WIDTH)
                if $layer == 0 {
                    if $slot < 5 {
                        ""
                    } else {
                        $"\"(pkg-key ($slot - 5))\""
                    }
                } else {
                    let direct = (($layer - 1) * $OS_LAYER_WIDTH + $slot)
                    let diamond = (($layer - 1) * $OS_LAYER_WIDTH + (($slot + 3) mod $OS_LAYER_WIDTH))
                    $"\"(pkg-key $direct)\" \"(pkg-key $diamond)\""
                }
            } else {
                $"\"(pkg-key ($global - 1))\" \"(pkg-key ($global mod $OS_CLOSURE_COUNT))\""
            }

            $'    ($key) = { name = "($name)"; version = "($version)"; license = "($license)"; category = "($category)"; shard = ($shard); abi_rev = ($abi_rev); deps = [ ($deps_str) ]; };'
        }
        | str join "\n"
    )

    $"{\n  shard_id = ($shard);\n  pkg_count = ($PACKAGES_PER_SHARD);\n  packages = {\n($pkg_lines)\n  };\n}\n"
}

def write-offline-nix-10k-catalog [tmp_dir: string]: nothing -> record {
    let shards_dir = ($tmp_dir | path join "shards")
    mkdir $shards_dir

    for shard in 0..<$SHARD_COUNT {
        let s2 = (pad2 $shard)
        let shard_file = ($shards_dir | path join $"shard_($s2).nix")
        (render-nix-shard $shard $INITIAL_EDITED_VERSION) | save --force $shard_file
    }

    let import_lines = (
        0..<$SHARD_COUNT
        | each {|s| $"    \(import ./shards/shard_(pad2 $s).nix\)" }
        | str join "\n"
    )

    let catalog_src = $"let
  shards = [
($import_lines)
  ];
  allPkgLists = map \(s: builtins.attrValues s.packages\) shards;
  allPkgs = builtins.concatLists allPkgLists;
  total_packages = builtins.length allPkgs;
  byLicense = builtins.groupBy \(p: p.license\) allPkgs;
  license_counts = builtins.mapAttrs \(_: xs: builtins.length xs\) byLicense;

  osCatalog = \(builtins.elemAt shards 0\).packages // \(builtins.elemAt shards 1\).packages;
  osRoots = [
    \"pkg_01_90\" \"pkg_01_91\" \"pkg_01_92\" \"pkg_01_93\" \"pkg_01_94\"
    \"pkg_01_95\" \"pkg_01_96\" \"pkg_01_97\" \"pkg_01_98\" \"pkg_01_99\"
  ];
  closureNodes = builtins.genericClosure {
    startSet = map \(k: { key = k; }\) osRoots;
    operator = item: map \(d: { key = d; }\) osCatalog.\${item.key}.deps;
  };
  closureKeys = builtins.sort builtins.lessThan \(map \(n: n.key\) closureNodes\);
  closure_specs = map \(k:
    let p = osCatalog.\${k};
    in \"\${p.name}@\${p.version}\"
  \) closureKeys;
  edited = osCatalog.pkg_00_07;
in {
  schema = \"nix.10k-catalog-eval.v1\";
  shard_count = builtins.length shards;
  inherit total_packages license_counts closure_specs;
  os_closure_count = builtins.length closureKeys;
  edited_pkg_name = edited.name;
  edited_pkg_version = edited.version;
}
"

    let catalog_nix = ($tmp_dir | path join "catalog.nix")
    $catalog_src | save --force $catalog_nix
    {
        catalog_nix: $catalog_nix,
        shard_00_nix: ($shards_dir | path join "shard_00.nix"),
    }
}

def bench-nix-10k-catalog [nix_bin: string]: nothing -> record {
    let tmp_dir = ("/tmp" | path join $"mantle-duel18-nix-(random uuid)")
    mkdir $tmp_dir

    let result = try {
        let fixtures = (write-offline-nix-10k-catalog $tmp_dir)
        let nix_ver_res = (^$nix_bin --version | complete)
        let nix_version = if $nix_ver_res.exit_code == 0 {
            $nix_ver_res.stdout | str trim
        } else {
            "unknown"
        }

        # 1. Cold Nix 10,000-package catalog + 200-package OS closure eval
        let cold_t0 = (date now)
        let cold_res = (^$nix_bin eval --impure --offline --json --file $fixtures.catalog_nix | complete)
        let cold_t1 = (date now)
        if $cold_res.exit_code != 0 {
            error make { msg: $"nix cold 10k catalog eval failed: ($cold_res.stderr)" }
        }
        let cold_parsed = ($cold_res.stdout | from json)
        if ($cold_parsed.total_packages | into int) != $TOTAL_PACKAGES {
            error make { msg: $"expected ($TOTAL_PACKAGES) packages from nix cold eval, got ($cold_parsed.total_packages)" }
        }
        if ($cold_parsed.os_closure_count | into int) != $OS_CLOSURE_COUNT {
            error make { msg: $"expected ($OS_CLOSURE_COUNT) OS closure packages from nix cold eval, got ($cold_parsed.os_closure_count)" }
        }
        if ($cold_parsed.edited_pkg_version) != $INITIAL_EDITED_VERSION {
            error make { msg: $"unexpected initial version from nix cold eval: ($cold_parsed.edited_pkg_version)" }
        }
        let nix_cold_ms = ((($cold_t1 - $cold_t0) / 1ms) | math round --precision 3)

        # 2. 1-package edit in shards/shard_00.nix (exact same edit as Mantle)
        let updated_shard = (
            open --raw $fixtures.shard_00_nix
            | str replace $'name = "($EDITED_PKG_NAME)"; version = "($INITIAL_EDITED_VERSION)"' $'name = "($EDITED_PKG_NAME)"; version = "($UPDATED_EDITED_VERSION)"'
        )
        $updated_shard | save --force $fixtures.shard_00_nix

        let edit_t0 = (date now)
        let edit_res = (^$nix_bin eval --impure --offline --json --file $fixtures.catalog_nix | complete)
        let edit_t1 = (date now)
        if $edit_res.exit_code != 0 {
            error make { msg: $"nix 1-pkg edit 10k catalog eval failed: ($edit_res.stderr)" }
        }
        let edit_parsed = ($edit_res.stdout | from json)
        if ($edit_parsed.total_packages | into int) != $TOTAL_PACKAGES {
            error make { msg: $"expected ($TOTAL_PACKAGES) packages from nix 1-pkg edit eval, got ($edit_parsed.total_packages)" }
        }
        if ($edit_parsed.os_closure_count | into int) != $OS_CLOSURE_COUNT {
            error make { msg: $"expected ($OS_CLOSURE_COUNT) OS closure packages from nix 1-pkg edit eval, got ($edit_parsed.os_closure_count)" }
        }
        if ($edit_parsed.edited_pkg_version) != $UPDATED_EDITED_VERSION {
            error make { msg: $"nix 1-pkg edit did not reflect updated version: ($edit_parsed.edited_pkg_version)" }
        }
        let nix_1pkg_edit_ms = ((($edit_t1 - $edit_t0) / 1ms) | math round --precision 3)

        # 3. Warm repeated Nix evals (>= 3 runs; 5 runs for clean p50 median)
        mut warm_samples = []
        for _ in 0..<$NIX_WARM_RUNS {
            let t0 = (date now)
            let res = (^$nix_bin eval --impure --offline --json --file $fixtures.catalog_nix | complete)
            let t1 = (date now)
            if $res.exit_code != 0 {
                error make { msg: $"nix warm 10k catalog eval failed: ($res.stderr)" }
            }
            let parsed = ($res.stdout | from json)
            if ($parsed.os_closure_count | into int) != $OS_CLOSURE_COUNT or ($parsed.edited_pkg_version) != $UPDATED_EDITED_VERSION {
                error make { msg: "nix warm eval output mismatch" }
            }
            let ms = ((($t1 - $t0) / 1ms) | math round --precision 3)
            $warm_samples = ($warm_samples | append $ms)
        }

        let nix_warm_p50_ms = ((median-ms $warm_samples) | math round --precision 3)
        let nix_warm_mean_ms = (($warm_samples | math avg) | math round --precision 3)

        {
            ok: true,
            nix_bin: $nix_bin,
            nix_version: $nix_version,
            shard_count: ($edit_parsed.shard_count | into int),
            total_packages: ($edit_parsed.total_packages | into int),
            os_closure_count: ($edit_parsed.os_closure_count | into int),
            edited_pkg_name: $edit_parsed.edited_pkg_name,
            initial_edited_version: $cold_parsed.edited_pkg_version,
            updated_edited_version: $edit_parsed.edited_pkg_version,
            license_counts: $edit_parsed.license_counts,
            nix_cold_ms: $nix_cold_ms,
            nix_1pkg_edit_ms: $nix_1pkg_edit_ms,
            nix_warm_runs: $NIX_WARM_RUNS,
            nix_warm_p50_ms: $nix_warm_p50_ms,
            nix_warm_mean_ms: $nix_warm_mean_ms,
            nix_warm_samples_ms: $warm_samples,
            post_edit_closure_specs: $edit_parsed.closure_specs,
        }
    } catch {|err|
        rm -rf $tmp_dir
        error make { msg: $"nix 10k catalog benchmark failed: ($err.msg)" }
    }

    rm -rf $tmp_dir
    $result
}

def bench-mantle-l2-10k-catalog [root: string, release: bool]: nothing -> record {
    let sh_bin = (which sh | get -o 0.path | default "/bin/sh")
    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-s1-target")
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: "cc",
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: "",
        SNIX_BUILD_SANDBOX_SHELL: $sh_bin,
        CARGO_TARGET_DIR: $target_dir,
        CARGO_INCREMENTAL: "0",
        TMPDIR: "/tmp",
    }

    let cargo_args = if $release {
        ["test", "--release", "-p", "crunch-eval", "--test", "sota_10k_catalog_eval_duel", "--", "--nocapture"]
    } else {
        ["test", "-p", "crunch-eval", "--test", "sota_10k_catalog_eval_duel", "--", "--nocapture"]
    }

    let res = (with-env $cargo_env {
        cd $root
        ^cargo ...$cargo_args | complete
    })
    if $res.exit_code != 0 {
        error make {
            msg: $"cargo test sota_10k_catalog_eval_duel failed \(exit ($res.exit_code)\):\nstdout:\n($res.stdout)\nstderr:\n($res.stderr)"
        }
    }

    let duel_lines = (
        $res.stdout
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_18_JSON:" }
    )
    if ($duel_lines | is-empty) {
        error make { msg: $"sota_10k_catalog_eval_duel did not emit DUEL_18_JSON line:\n($res.stdout)" }
    }

    let raw_json = (($duel_lines | first | str trim) | str replace "DUEL_18_JSON:" "" | str trim)
    $raw_json | from json
}

def main [
    --release  # Build and run Mantle L2 HotEvalDaemon 10k catalog duel in --release mode
] {
    let root = (resolve-repo-root)
    let nix_bin = if ("/run/current-system/sw/bin/nix" | path exists) {
        "/run/current-system/sw/bin/nix"
    } else {
        which nix | get -o 0.path | default ""
    }
    if ($nix_bin | is-empty) or (not ($nix_bin | path exists)) {
        error make { msg: "real nix binary not found at /run/current-system/sw/bin/nix or on PATH" }
    }

    print "[duel-18] Running real offline Nix 10,000-package catalog + 200-package OS closure benchmark..."
    let nix_bench = (bench-nix-10k-catalog $nix_bin)

    let profile = if $release { "release" } else { "debug" }
    print $"[duel-18] Running Mantle L2 HotEvalDaemon 10,000-package catalog + OS closure duel \(profile=($profile)\)..."
    let mantle_bench = (bench-mantle-l2-10k-catalog $root $release)

    let packages_match = (
        ($nix_bench.total_packages == $TOTAL_PACKAGES)
        and (($mantle_bench.total_packages | into int) == $TOTAL_PACKAGES)
    )
    let closure_count_match = (
        ($nix_bench.os_closure_count == $OS_CLOSURE_COUNT)
        and (($mantle_bench.os_closure_count | into int) == $OS_CLOSURE_COUNT)
    )
    let license_parity = ($nix_bench.license_counts == $mantle_bench.license_counts)
    let edit_version_parity = (
        ($nix_bench.initial_edited_version == $INITIAL_EDITED_VERSION)
        and ($mantle_bench.initial_edited_version == $INITIAL_EDITED_VERSION)
        and ($nix_bench.updated_edited_version == $UPDATED_EDITED_VERSION)
        and ($mantle_bench.updated_edited_version == $UPDATED_EDITED_VERSION)
    )
    let exact_closure_specs_parity = (
        if ($mantle_bench.post_edit_closure_specs? != null) {
            ($nix_bench.post_edit_closure_specs == $mantle_bench.post_edit_closure_specs)
        } else {
            false
        }
    )

    let nix_warm_p50_ms = ($nix_bench.nix_warm_p50_ms | into float)
    let nix_1pkg_edit_ms = ($nix_bench.nix_1pkg_edit_ms | into float)
    let mantle_warm_p50_ms_exact = (($mantle_bench.warm_p50_us | into float) / 1000.0)
    let mantle_warm_p50_ms = ($mantle_warm_p50_ms_exact | math round --precision 4)
    let mantle_inc_1pkg_ms = ($mantle_bench.incremental_1pkg_ms | into float)
    let mantle_cold_ms = ($mantle_bench.cold_ms | into float)

    let warm_speedup = (($nix_warm_p50_ms / ([ $mantle_warm_p50_ms_exact 0.0001 ] | math max)) | math round --precision 1)
    let inc_1pkg_speedup = (($nix_1pkg_edit_ms / ([ $mantle_inc_1pkg_ms 0.001 ] | math max)) | math round --precision 2)

    let passed = (
        $nix_bench.ok
        and $packages_match
        and $closure_count_match
        and $license_parity
        and $edit_version_parity
        and $exact_closure_specs_parity
        and (($mantle_bench.incremental_memoized_shards | into int) == ($SHARD_COUNT - 1))
        and (($mantle_bench.incremental_reevaluated_shards | into int) == 1)
        and (($mantle_bench.warm_iterations | into int) >= 50)
        and ($mantle_warm_p50_ms_exact < 5.0)
        and ($warm_speedup >= 50.0)
    )

    let nix_details = ($nix_bench | reject post_edit_closure_specs)
    let mantle_details = if ($mantle_bench.post_edit_closure_specs? != null) {
        $mantle_bench | reject post_edit_closure_specs
    } else {
        $mantle_bench
    }

    let cold_speedup = (($nix_bench.nix_cold_ms / ([ $mantle_cold_ms 0.001 ] | math max)) | math round --precision 2)
    let summary = (
        $"On a 10,000-package modular catalog \(100 shards x 100 pkgs\) + 200-package transitive OS closure: "
        + $"1-package incremental edit takes ($mantle_inc_1pkg_ms) ms on Mantle \(99/100 shards memoized\) vs "
        + $"($nix_1pkg_edit_ms) ms on real ($nix_bench.nix_version) \(**($inc_1pkg_speedup)x faster**; full 100-shard verify: ($mantle_bench.incremental_full_100shard_verify_ms) ms\). "
        + $"Honest cold comparison: Mantle ($mantle_cold_ms) ms vs Nix ($nix_bench.nix_cold_ms) ms \(($cold_speedup)x — Nix wins cold 10k eval\). "
        + $"Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX query \(asymmetric daemon vs CLI\): ($mantle_warm_p50_ms) ms vs ($nix_warm_p50_ms) ms Nix CLI \(($warm_speedup)x\)."
    )

    let report = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_18_sota_10k_catalog_eval",
        title: "SOTA #1: 10,000-Package Catalog 1-Package Incremental Edit (Nix 2.36.0 vs Mantle Modular Memoization)",
        passed: $passed,
        nix_metric_label: "Nix 2.36.0 10k-package catalog + 200-pkg OS closure (1-pkg edit)",
        nix_value: $nix_1pkg_edit_ms,
        mantle_metric_label: "Mantle 1-pkg incremental re-eval (99/100 shards memoized)",
        mantle_value: $mantle_inc_1pkg_ms,
        unit: "ms",
        higher_is_better: false,
        improvement_factor: $inc_1pkg_speedup,
        summary: $summary,
        reproduce_cmd: "nu proofs/duel_18_sota_10k_catalog_eval.nu",
        details: {
            profile: $profile,
            parity: {
                total_packages: $TOTAL_PACKAGES,
                os_closure_count: $OS_CLOSURE_COUNT,
                packages_match: $packages_match,
                closure_count_match: $closure_count_match,
                license_parity: $license_parity,
                edit_version_parity: $edit_version_parity,
                exact_closure_specs_parity: $exact_closure_specs_parity,
            },
            head_to_head: {
                nix_cold_ms: $nix_bench.nix_cold_ms,
                mantle_cold_ms: $mantle_cold_ms,
                speedup_cold_vs_nix: $cold_speedup,
                nix_1pkg_edit_ms: $nix_1pkg_edit_ms,
                mantle_incremental_1pkg_ms: $mantle_inc_1pkg_ms,
                mantle_incremental_full_100shard_verify_ms: $mantle_bench.incremental_full_100shard_verify_ms,
                speedup_1pkg_edit_vs_nix: $inc_1pkg_speedup,
                nix_warm_p50_ms: $nix_warm_p50_ms,
                mantle_warm_p50_ms: $mantle_warm_p50_ms,
                mantle_warm_p95_ms: $mantle_bench.warm_p95_ms,
                mantle_warm_p99_ms: $mantle_bench.warm_p99_ms,
                speedup_warm_p50_vs_nix_asymmetric_daemon_vs_cli: $warm_speedup,
            },
            nix: $nix_details,
            mantle_l2_hot_daemon: $mantle_details,
        },
    }

    let results_dir = ($root | path join "proofs" "results")
    mkdir $results_dir
    let out_file = ($results_dir | path join "duel_18_sota_10k_catalog_eval.json")
    $report | to json --indent 2 | save --force $out_file

    print $"[duel-18] Verdict: (if $passed { 'PASS' } else { 'FAIL' })"
    print $"  Parity: 10,000 pkgs=($packages_match), 200 OS closure=($closure_count_match), 200/200 specs=($exact_closure_specs_parity), licenses=($license_parity)"
    print $"  Nix 2.36.0:             cold=($nix_bench.nix_cold_ms) ms, 1-pkg edit=($nix_1pkg_edit_ms) ms, warm p50=($nix_warm_p50_ms) ms"
    print $"  Mantle L2 HotDaemon:    cold=($mantle_cold_ms) ms, 1-pkg edit=($mantle_inc_1pkg_ms) ms \(99/100 shards memoized\), warm p50=($mantle_warm_p50_ms) ms \(p95=($mantle_bench.warm_p95_ms) ms, p99=($mantle_bench.warm_p99_ms) ms\)"
    print $"  Speedup vs Nix:         1-pkg edit=($inc_1pkg_speedup)x, warm p50=($warm_speedup)x"
    print $"  Wrote: ($out_file)"

    if not $passed {
        exit 1
    }
}
