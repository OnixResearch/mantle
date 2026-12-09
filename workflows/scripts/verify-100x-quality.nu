# Node 1 (Arm 0) of workflows/mantle-100x-verify.ncl:
# Core #![no_std] verification + first-party Clippy (-D warnings, excluding vendored snix) + Vein seam check.
# Pure Nushell (zero Python, zero POSIX).

def resolve_candidate_commit [] {
    let jj_res = (^jj log -r "@" -n 1 --no-graph -T "commit_id" | complete)
    if ($jj_res.exit_code == 0) and (not ($jj_res.stdout | str trim | is-empty)) {
        return ($jj_res.stdout | str trim)
    }
    let git_res = (^git rev-parse HEAD | complete)
    if ($git_res.exit_code == 0) and (not ($git_res.stdout | str trim | is-empty)) {
        return ($git_res.stdout | str trim)
    }
    ""
}

def resolve_ctx [stdin_text: string] {
    let matches = (
        $stdin_text
        | parse -r 'MANTLE_VERIFY_RUN_DIR=(?P<dir>[^\s"\\]+)'
        | get dir
        | uniq
    )
    if ($matches | length) != 1 {
        error make { msg: $"fail-closed: expected exactly 1 MANTLE_VERIFY_RUN_DIR on stdin, got ($matches | to json -r)" }
    }
    let run_dir = ($matches | first)
    let meta = (open ($run_dir | path join "run-meta.json"))
    let live = (resolve_candidate_commit)
    if ($live | is-empty) or ($live != $meta.candidate_commit) {
        error make { msg: $"fail-closed: live commit ($live) != bound candidate ($meta.candidate_commit)" }
    }
    { run_dir: $run_dir, meta: $meta }
}

def discover_no_std_core_crates [] {
    glob "crates/*-core/src/lib.rs"
    | sort
    | where {|f| (open --raw $f | str contains "#![no_std]") }
    | each {|f| ($f | path dirname | path dirname | path basename) }
}

def main [] {
    let stdin_text = ($in | default "")
    let ctx = (resolve_ctx $stdin_text)
    cd $ctx.meta.repo_root

    let core_crates = (discover_no_std_core_crates)
    let core_args = ($core_crates | each {|c| ["-p" $c] } | flatten)

    # 1. Check all #![no_std] *-core crates on host (and wasm32-unknown-unknown if installed).
    let host_nostd_res = if ($core_args | is-empty) {
        { exit_code: 1, stdout: "", stderr: "fail-closed: zero #![no_std] *-core crates discovered" }
    } else {
        ^cargo check --locked ...$core_args | complete
    }

    let wasm_probe = (^rustc --print target-libdir --target wasm32-unknown-unknown | complete)
    let wasm_installed = (
        ($wasm_probe.exit_code == 0)
        and (not ($wasm_probe.stdout | str trim | is-empty))
        and (not (glob (($wasm_probe.stdout | str trim) | path join "libcore-*.rlib") | is-empty))
    )
    let wasm_res = if $wasm_installed and (not ($core_args | is-empty)) {
        ^cargo check --locked --target wasm32-unknown-unknown ...$core_args | complete
    } else {
        { exit_code: 0, stdout: "", stderr: "wasm32-unknown-unknown target not installed on host sysroot" }
    }
    let wasm_class = if $wasm_installed { "live_wasm_no_std_check" } else { "unavailable_wasm_target" }

    # 2. First-party Clippy -D warnings (excluding vendored snix workspace members per AGENTS.md).
    let clippy_res = (
        ^cargo clippy --locked --workspace --all-targets --no-deps
            --exclude fuse-backend-rs
            --exclude nix-compat
            --exclude nix-compat-derive
            --exclude snix-build
            --exclude snix-castore
            --exclude snix-store
            --exclude snix-tracing
            -- -D warnings
        | complete
    )

    # 3. Vein structural seam check (cross-repo / same-repo earned-abstraction audit).
    let vein_bin = (which vein | get -o 0.path | default "")
    let vein_out_path = ($ctx.run_dir | path join "vein-seams.json")
    let vein_result = if not ($vein_bin | is-empty) {
        let v = (^$vein_bin --json --include-same-repo $ctx.meta.repo_root | complete)
        if $v.exit_code == 0 {
            $v.stdout | save --force $vein_out_path
            let parsed = (try { $v.stdout | from json } catch { {} })
            let match_count = ($parsed.matches? | default [] | length)
            { exit_code: 0, execution_class: "live_vein_scan", match_count: $match_count, stderr: $v.stderr }
        } else {
            { exit_code: $v.exit_code, execution_class: "live_vein_scan", match_count: (-1), stderr: $v.stderr }
        }
    } else {
        { exit_code: 0, execution_class: "unavailable_lab_tool", match_count: 0, stderr: "vein binary not found on PATH" }
    }

    let ok = (
        ($host_nostd_res.exit_code == 0)
        and ($wasm_res.exit_code == 0)
        and ($clippy_res.exit_code == 0)
        and ($vein_result.exit_code == 0)
    )
    let rc = if $ok { 0 } else { 1 }
    let status = if $ok { "PASS" } else { "FAIL" }
    let tail = (
        $"($host_nostd_res.stderr)\n($wasm_res.stderr)\n($clippy_res.stderr)\n($vein_result.stderr)"
        | lines
        | last 60
        | str join "\n"
    )

    {
        schema: "mantle.verify-100x.arm-receipt.v1"
        arm: "arm_quality"
        run_id: $ctx.meta.run_id
        candidate_commit: $ctx.meta.candidate_commit
        no_std_core_count: ($core_crates | length)
        no_std_host_rc: $host_nostd_res.exit_code
        no_std_wasm_class: $wasm_class
        no_std_wasm_rc: $wasm_res.exit_code
        clippy_rc: $clippy_res.exit_code
        vein_execution_class: $vein_result.execution_class
        vein_match_count: $vein_result.match_count
        vein_rc: $vein_result.exit_code
        exit_code: $rc
        status: $status
        tail: $tail
    } | to json | save --force ($ctx.run_dir | path join "arm-quality.json")

    print $"MANTLE_VERIFY_RUN_DIR=($ctx.run_dir)"
    print $"ARM_QUALITY=($status)"
}
