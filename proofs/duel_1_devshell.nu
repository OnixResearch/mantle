#!/usr/bin/env nu
# Proof #1: Instant DevShell Duel — Real Nix vs Mantle Zero-Nix DevShell & L2 HotEvalDaemon
#
# Benchmarks:
#   1. Real `/run/current-system/sw/bin/nix` offline flake & file devshell evaluation (0 network)
#   2. Mantle CLI zero-Nix devshell (`benchmarks/mantle_shell.nu --check --json`, 0 nix invocations)
#   3. Mantle L2 persistent `HotEvalDaemon` 1-RTT `AF_UNIX` shell export (`devshell_vs_nix_duel`)
#
# Writes: proofs/results/duel_1_devshell.json (schema: mantle.vs-nix-duel.v1)
#
# Usage:
#   nu proofs/duel_1_devshell.nu [--release]

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd)
    if ($cwd | path join "mantle.devshell.ncl" | path exists) and ($cwd | path join "Cargo.toml" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname)
    if ($script_repo | path join "mantle.devshell.ncl" | path exists) {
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

def write-offline-nix-fixtures [tmp_dir: string]: nothing -> record {
    let flake_nix = ($tmp_dir | path join "flake.nix")
    let file_nix = ($tmp_dir | path join "devshell.nix")

    let flake_src = '{
  description = "Self-contained offline Nix devshell duel fixture (zero inputs, zero network)";
  outputs = { self }: let
    mkTool = name: bin: prefixes: {
      inherit name bin;
      store_name_prefixes = prefixes;
      exclude_patterns = [ ".drv" "-musl-" "-aarch64-" "-doc" "-man" "-nls" "-dev" ];
      version_args = [ "--version" ];
    };
    required_tools = {
      rustc = mkTool "rustc" "rustc" [ "rust-default-" "rustc-" ];
      cargo = mkTool "cargo" "cargo" [ "rust-default-" "cargo-" ];
      clang = mkTool "clang" "clang" [ "clang-wrapper-" "clang-" ];
      mold = mkTool "mold" "mold" [ "mold-unwrapped-wrapper-" "mold-" ];
      pkg-config = mkTool "pkg-config" "pkg-config" [ "pkg-config-wrapper-" "pkg-config-" ];
      ar = mkTool "ar" "ar" [ "binutils-wrapper-" "llvm-binutils-wrapper-" "binutils-" ];
      nu = mkTool "nu" "nu" [ "nushell-" ];
      nickel = mkTool "nickel" "nickel" [ "nickel-1." "nickel-lang-1." ];
    };
    env_policy = {
      RUSTC_WRAPPER = "";
      RUSTC_WRAPPER_OPT_IN = "mantle rust-cache cargo-accel";
      CARGO_INCREMENTAL = "0";
      TMPDIR = "/tmp";
      OPENSSL_PKG_CONFIG_AUTO = true;
    };
    checks = builtins.genList (i: i * i + 1) 48;
  in {
    devShellSpec = {
      schema = "nix.devshell-fixture.v1";
      inherit required_tools env_policy checks;
      export_lines = builtins.attrValues (builtins.mapAttrs (k: v: "export ${k}=${toString v}") env_policy);
    };
  };
}
'

    let file_src = 'let
  mkTool = name: bin: prefixes: {
    inherit name bin;
    store_name_prefixes = prefixes;
    exclude_patterns = [ ".drv" "-musl-" "-aarch64-" "-doc" "-man" "-nls" "-dev" ];
    version_args = [ "--version" ];
  };
  required_tools = {
    rustc = mkTool "rustc" "rustc" [ "rust-default-" "rustc-" ];
    cargo = mkTool "cargo" "cargo" [ "rust-default-" "cargo-" ];
    clang = mkTool "clang" "clang" [ "clang-wrapper-" "clang-" ];
    mold = mkTool "mold" "mold" [ "mold-unwrapped-wrapper-" "mold-" ];
    pkg-config = mkTool "pkg-config" "pkg-config" [ "pkg-config-wrapper-" "pkg-config-" ];
    ar = mkTool "ar" "ar" [ "binutils-wrapper-" "llvm-binutils-wrapper-" "binutils-" ];
    nu = mkTool "nu" "nu" [ "nushell-" ];
    nickel = mkTool "nickel" "nickel" [ "nickel-1." "nickel-lang-1." ];
  };
  env_policy = {
    RUSTC_WRAPPER = "";
    RUSTC_WRAPPER_OPT_IN = "mantle rust-cache cargo-accel";
    CARGO_INCREMENTAL = "0";
    TMPDIR = "/tmp";
    OPENSSL_PKG_CONFIG_AUTO = true;
  };
  checks = builtins.genList (i: i * i + 1) 48;
in {
  schema = "nix.devshell-fixture.v1";
  inherit required_tools env_policy checks;
  export_lines = builtins.attrValues (builtins.mapAttrs (k: v: "export ${k}=${toString v}") env_policy);
}
'

    $flake_src | save --force $flake_nix
    $file_src | save --force $file_nix
    { flake_nix: $flake_nix, file_nix: $file_nix }
}

def bench-nix-offline [nix_bin: string]: nothing -> record {
    let tmp_dir = ("/tmp" | path join $"mantle-duel1-nix-(random uuid)")
    mkdir $tmp_dir

    let result = try {
        let fixtures = (write-offline-nix-fixtures $tmp_dir)
        let flake_ref = $"path:($tmp_dir)#devShellSpec"

        let nix_ver_res = (^$nix_bin --version | complete)
        let nix_version = if $nix_ver_res.exit_code == 0 {
            $nix_ver_res.stdout | str trim
        } else {
            "unknown"
        }

        # 1. Cold Nix flake eval (--no-eval-cache, --offline, --no-write-lock-file)
        let cold_t0 = (date now)
        let cold_res = (^$nix_bin eval --offline --no-write-lock-file --no-eval-cache --json $flake_ref | complete)
        let cold_t1 = (date now)
        if $cold_res.exit_code != 0 {
            error make { msg: $"nix cold flake eval failed: ($cold_res.stderr)" }
        }
        let cold_parsed = ($cold_res.stdout | from json)
        if ($cold_parsed.schema? | default "") != "nix.devshell-fixture.v1" {
            error make { msg: "unexpected JSON schema from nix cold flake eval" }
        }
        let cold_flake_ms = ((($cold_t1 - $cold_t0) / 1ms) | math round --precision 3)

        # 2. Warm Nix flake eval (5 runs with Nix eval-cache enabled, 100% offline)
        # Prime Nix eval cache once so warm runs reflect best-case cached Nix flake eval.
        let prime_res = (^$nix_bin eval --offline --no-write-lock-file --json $flake_ref | complete)
        if $prime_res.exit_code != 0 {
            error make { msg: $"nix flake cache prime failed: ($prime_res.stderr)" }
        }

        mut warm_flake_samples = []
        for _ in 0..<5 {
            let t0 = (date now)
            let res = (^$nix_bin eval --offline --no-write-lock-file --json $flake_ref | complete)
            let t1 = (date now)
            if $res.exit_code != 0 {
                error make { msg: $"nix warm flake eval failed: ($res.stderr)" }
            }
            let ms = ((($t1 - $t0) / 1ms) | math round --precision 3)
            $warm_flake_samples = ($warm_flake_samples | append $ms)
        }

        # 3. Non-flake `nix eval --offline --json --file` baseline (5 runs)
        mut file_eval_samples = []
        for _ in 0..<5 {
            let t0 = (date now)
            let res = (^$nix_bin eval --offline --json --file $fixtures.file_nix | complete)
            let t1 = (date now)
            if $res.exit_code != 0 {
                error make { msg: $"nix --file eval failed: ($res.stderr)" }
            }
            let ms = ((($t1 - $t0) / 1ms) | math round --precision 3)
            $file_eval_samples = ($file_eval_samples | append $ms)
        }

        let warm_flake_p50_ms = ((median-ms $warm_flake_samples) | math round --precision 3)
        let warm_flake_mean_ms = (($warm_flake_samples | math avg) | math round --precision 3)
        let file_eval_p50_ms = ((median-ms $file_eval_samples) | math round --precision 3)

        {
            ok: true,
            nix_bin: $nix_bin,
            nix_version: $nix_version,
            cold_flake_ms: $cold_flake_ms,
            warm_flake_p50_ms: $warm_flake_p50_ms,
            warm_flake_mean_ms: $warm_flake_mean_ms,
            warm_flake_samples_ms: $warm_flake_samples,
            file_eval_p50_ms: $file_eval_p50_ms,
            file_eval_samples_ms: $file_eval_samples,
        }
    } catch {|err|
        rm -rf $tmp_dir
        error make { msg: $"nix offline benchmark failed: ($err.msg)" }
    }

    rm -rf $tmp_dir
    $result
}

def bench-mantle-cli-shell [root: string]: nothing -> record {
    let shell_script = ($root | path join "benchmarks" "mantle_shell.nu")
    if not ($shell_script | path exists) {
        error make { msg: $"missing ($shell_script)" }
    }

    # Prime self-validating cache once before measuring warm runs.
    let prime = (^nu $shell_script --repo-root $root --check --json | complete)
    if $prime.exit_code != 0 {
        error make { msg: $"mantle_shell.nu warmup failed: ($prime.stderr)" }
    }

    mut wall_samples = []
    mut internal_samples = []
    mut all_ok = true
    mut max_nix_invoc = 0
    mut config_source = "unknown"

    for _ in 0..<5 {
        let t0 = (date now)
        let res = (^nu $shell_script --repo-root $root --check --json | complete)
        let t1 = (date now)
        if $res.exit_code != 0 {
            error make { msg: $"mantle_shell.nu --check --json failed: ($res.stderr)" }
        }
        let parsed = ($res.stdout | from json)
        let wall_ms = ((($t1 - $t0) / 1ms) | math round --precision 3)
        let internal_ms = ($parsed.elapsed_ms? | default 0.0 | into float)
        let nix_inv = ($parsed.nix_invocations? | default 1 | into int)
        if not ($parsed.ok? | default false) {
            $all_ok = false
        }
        if $nix_inv > $max_nix_invoc {
            $max_nix_invoc = $nix_inv
        }
        $config_source = ($parsed.config_source? | default "unknown")
        $wall_samples = ($wall_samples | append $wall_ms)
        $internal_samples = ($internal_samples | append $internal_ms)
    }

    {
        ok: $all_ok,
        nix_invocations: $max_nix_invoc,
        config_source: $config_source,
        wall_p50_ms: ((median-ms $wall_samples) | math round --precision 3),
        wall_samples_ms: $wall_samples,
        internal_p50_ms: ((median-ms $internal_samples) | math round --precision 3),
        internal_samples_ms: $internal_samples,
    }
}

def bench-mantle-l2-hot-daemon [root: string, release: bool]: nothing -> record {
    let sh_bin = (which sh | get -o 0.path | default "/bin/sh")
    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-p1-target")
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: "cc",
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: "",
        SNIX_BUILD_SANDBOX_SHELL: $sh_bin,
        CARGO_TARGET_DIR: $target_dir,
        CARGO_INCREMENTAL: "0",
        TMPDIR: "/tmp",
    }

    let cargo_args = if $release {
        ["test", "--release", "-p", "crunch-eval", "--test", "devshell_vs_nix_duel", "--", "--nocapture"]
    } else {
        ["test", "-p", "crunch-eval", "--test", "devshell_vs_nix_duel", "--", "--nocapture"]
    }

    let res = (with-env $cargo_env {
        cd $root
        ^cargo ...$cargo_args | complete
    })
    if $res.exit_code != 0 {
        error make {
            msg: $"cargo test devshell_vs_nix_duel failed \(exit ($res.exit_code)\):\nstdout:\n($res.stdout)\nstderr:\n($res.stderr)"
        }
    }

    let duel_lines = (
        $res.stdout
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_1_JSON:" }
    )
    if ($duel_lines | is-empty) {
        error make { msg: $"devshell_vs_nix_duel did not emit DUEL_1_JSON line:\n($res.stdout)" }
    }

    let raw_json = (($duel_lines | first | str trim) | str replace "DUEL_1_JSON:" "" | str trim)
    $raw_json | from json
}

def main [
    --release  # Build and run Rust L2 HotEvalDaemon duel in --release mode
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

    print "[duel-1] Running real offline Nix flake/file devShell eval benchmark..."
    let nix_bench = (bench-nix-offline $nix_bin)

    print "[duel-1] Running Mantle CLI zero-Nix devShell benchmark (mantle_shell.nu)..."
    let cli_bench = (bench-mantle-cli-shell $root)

    let profile = if $release { "release" } else { "debug" }
    print $"[duel-1] Running Mantle L2 HotEvalDaemon 1-RTT AF_UNIX duel \(profile=($profile)\)..."
    let l2_bench = (bench-mantle-l2-hot-daemon $root $release)

    let nix_value = $nix_bench.warm_flake_p50_ms
    let mantle_l2_ms_exact = (($l2_bench.warm_p50_us | into float) / 1000.0)
    let mantle_l2_ms = ($mantle_l2_ms_exact | math round --precision 4)
    let l2_vs_nix_factor = (($nix_value / ([ $mantle_l2_ms_exact 0.0001 ] | math max)) | math round --precision 1)
    let cli_vs_nix_factor = (($nix_value / ([ $cli_bench.wall_p50_ms 0.001 ] | math max)) | math round --precision 2)
    # Headline compares like-for-like CLI process invocations (mantle_shell.nu vs nix eval);
    # persistent AF_UNIX L2 HotEvalDaemon RPC latency is reported separately.
    let mantle_value = $cli_bench.wall_p50_ms
    let improvement_factor = $cli_vs_nix_factor

    let passed = (
        $nix_bench.ok
        and $cli_bench.ok
        and ($cli_bench.nix_invocations == 0)
        and ($cli_bench.config_source == "nickel_export")
        and ($mantle_l2_ms_exact < 1.0)
        and (($l2_bench.speedup_cold_vs_warm_p50 | into float) >= 50.0)
        and ($l2_vs_nix_factor >= 50.0)
        and ($cli_vs_nix_factor >= 1.1)
        and (($l2_bench.warm_iterations | into int) >= 50)
    )

    let summary = (
        $"Like-for-like CLI devShell activation: Mantle zero-Nix CLI `mantle_shell.nu` warm p50 ($mantle_value) ms "
        + $"\(internal=($cli_bench.internal_p50_ms) ms, 0 nix invocations\) vs offline `nix eval` CLI warm p50 ($nix_value) ms "
        + $"\(($cli_vs_nix_factor)x faster CLI-to-CLI; cold Nickel ($l2_bench.cold_eval_ms) ms vs cold Nix ($nix_bench.cold_flake_ms) ms\). "
        + $"Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX RPC \(asymmetric daemon vs CLI\): ($mantle_l2_ms) ms "
        + $"\(($l2_bench.warm_p50_us) us, ($l2_bench.warm_iterations) receipts, ($l2_vs_nix_factor)x vs CLI spawn\)."
    )

    let report = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_1_devshell",
        title: "DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)",
        passed: $passed,
        nix_metric_label: "Nix offline flake devShell eval CLI (warm p50)",
        nix_value: $nix_value,
        mantle_metric_label: "Mantle zero-Nix CLI mantle_shell.nu (warm p50, 0 nix calls)",
        mantle_value: $mantle_value,
        unit: "ms",
        higher_is_better: false,
        improvement_factor: $improvement_factor,
        summary: $summary,
        reproduce_cmd: (if $release { "nu proofs/duel_1_devshell.nu --release" } else { "nu proofs/duel_1_devshell.nu" }),
        details: {
            profile: $profile,
            nix: $nix_bench,
            mantle_cli_shell: ($cli_bench | upsert speedup_vs_nix_flake $cli_vs_nix_factor),
            mantle_l2_hot_daemon: ($l2_bench | upsert speedup_vs_nix_cli_asymmetric $l2_vs_nix_factor),
        },
    }

    let results_dir = ($root | path join "proofs" "results")
    mkdir $results_dir
    let out_file = ($results_dir | path join "duel_1_devshell.json")
    $report | to json --indent 2 | save --force $out_file

    print $"[duel-1] Verdict: (if $passed { 'PASS' } else { 'FAIL' })"
    print $"  Nix offline flake eval \(warm p50\):      ($nix_value) ms \(cold=($nix_bench.cold_flake_ms) ms, --file p50=($nix_bench.file_eval_p50_ms) ms\)"
    print $"  Mantle CLI mantle_shell.nu \(warm p50\):  ($cli_bench.wall_p50_ms) ms \(internal=($cli_bench.internal_p50_ms) ms, nix_invocations=($cli_bench.nix_invocations)\)"
    print $"  Mantle L2 HotEvalDaemon \(warm p50\):     ($mantle_l2_ms) ms \(($l2_bench.warm_p50_us) us, p95=($l2_bench.warm_p95_us) us, p99=($l2_bench.warm_p99_us) us, cold=($l2_bench.cold_eval_ms) ms\)"
    print $"  CLI-to-CLI speedup vs Nix flake eval:   ($cli_vs_nix_factor)x faster \(L2 daemon RPC: ($l2_vs_nix_factor)x vs CLI spawn\)"
    print $"  Wrote: ($out_file)"

    if not $passed {
        exit 1
    }
}
