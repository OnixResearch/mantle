#!/usr/bin/env nu
# Pure-Nushell Zero-Tolerance Adversarial Determinism, ABI Soundness & Kernel Sandbox Gate.
#
# Usage:
#   nu benchmarks/repro_gate.nu <mantle-bin> <mantle-fast-bin> [--rustc <rustc-bin>]

def assert-eq [label: string, actual, expected] {
    if $actual != $expected {
        error make { msg: $"ASSERTION FAILED [($label)]: expected ($expected | to json -r), got ($actual | to json -r)" }
    }
}

def assert-true [label: string, cond: bool, detail: string = ""] {
    if not $cond {
        let suffix = if ($detail | is-empty) { "" } else { $": ($detail)" }
        error make { msg: $"ASSERTION FAILED [($label)]($suffix)" }
    }
}

def run-cmd-json [label: string, env_rec: record, bin: string, args: list<string>] {
    let res = (do {
        with-env $env_rec {
            ^$bin ...$args
        }
    } | complete)
    if $res.exit_code != 0 {
        error make { msg: $"($label) failed \(exit=($res.exit_code)\): stderr='($res.stderr | str trim)' stdout='($res.stdout | str trim)'" }
    }
    $res.stdout | str trim | from json
}

def gen-diamond-workspace [root: string] {
    mkdir $root
    mut members = ["leaf"]
    for i in 0..<10 {
        $members = ($members | append $"mid_($i)")
    }
    $members = ($members | append "top")
    let members_toml = ($members | each {|m| $"\"($m)\""} | str join ", ")
    $"[workspace]\nresolver = \"2\"\nmembers = [($members_toml)]\n" | save -f ($root | path join "Cargo.toml")

    # leaf crate (`#[inline(never)]` prevents rustc -O3 cross-crate MIR inlining so
    # runtime link parity genuinely exercises cross-crate calls into the rebuilt `libleaf.rlib`)
    mkdir ($root | path join "leaf/src")
    "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($root | path join "leaf/Cargo.toml")
    "#[inline(never)]\npub fn leaf_val(x: u64) -> u64 {\n    x * 7 + 3\n}\n" | save -f ($root | path join "leaf/src/lib.rs")

    # mid_0 .. mid_9
    for i in 0..<10 {
        let name = $"mid_($i)"
        mkdir ($root | path join $"($name)/src")
        $"[package]\nname = \"($name)\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n" | save -f ($root | path join $"($name)/Cargo.toml")
        $"#[inline\(never)]\npub fn mid_val\(x: u64) -> u64 {\n    leaf::leaf_val\(x + ($i)) + ($i + 1)\n}\n" | save -f ($root | path join $"($name)/src/lib.rs")
    }

    # top crate depending on leaf + mid_0..mid_9
    mkdir ($root | path join "top/src")
    mut top_deps = "leaf = { path = \"../leaf\" }\n"
    mut top_expr = "leaf::leaf_val(x)"
    for i in 0..<10 {
        $top_deps = $"($top_deps)mid_($i) = { path = \"../mid_($i)\" }\n"
        $top_expr = $"($top_expr) + mid_($i)::mid_val\(x)"
    }
    $"[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n($top_deps)" | save -f ($root | path join "top/Cargo.toml")
    $"pub fn top_val\(x: u64) -> u64 {\n    ($top_expr)\n}\n\n#[unsafe\(no_mangle)]\npub extern \"C\" fn top_entry\(x: u64) -> u64 {\n    top_val\(x)\n}\n" | save -f ($root | path join "top/src/lib.rs")
}

def check-abi-case [
    mantle_fast_bin: string
    daemon_env: record
    abi_dir: string
    case_id: string
    before_src: string
    after_src: string
    expect_changed: bool
    expect_action: string
] {
    let rs_file = ($abi_dir | path join $"($case_id).rs")
    let key = $"repro-gate-abi-($case_id)"
    $before_src | save -f $rs_file
    let seed = (run-cmd-json $"abi-cutoff seed ($case_id)" $daemon_env $mantle_fast_bin ["rust-cache" "abi-cutoff" "--key" $key "--file" $rs_file])
    assert-eq $"($case_id) seed interface_changed" $seed.interface_changed true

    $after_src | save -f $rs_file
    let after = (run-cmd-json $"abi-cutoff check ($case_id)" $daemon_env $mantle_fast_bin ["rust-cache" "abi-cutoff" "--key" $key "--file" $rs_file])
    assert-eq $"($case_id) interface_changed" $after.interface_changed $expect_changed
    assert-eq $"($case_id) action" $after.action $expect_action
    print $"  [PASS] ABI case ($case_id): interface_changed=($after.interface_changed) action=($after.action)"
}

def main [
    mantle_bin: string
    mantle_fast_bin: string
    --rustc: string = ""
] {
    let mantle_abs = ($mantle_bin | path expand)
    let mantle_fast_abs = ($mantle_fast_bin | path expand)
    let rustc_bin = if ($rustc | is-empty) {
        (which rustc | get 0.path)
    } else {
        $rustc
    }

    let suffix = (random chars --length 8)
    let gate_root = $"/tmp/mantle-repro-gate-($suffix)"
    let xdg_cache = ($gate_root | path join "xdg-cache")
    let fast_sock = ($gate_root | path join "mantle-fast.sock")
    mkdir $gate_root
    mkdir $xdg_cache

    let daemon_env = {
        MANTLE_FAST_SOCKET: $fast_sock
        MANTLE_BIN: $mantle_abs
        XDG_CACHE_HOME: $xdg_cache
        RUSTC_WRAPPER: ""
    }

    let sub_port = (random int 19100..29999)
    let daemon_job = (job spawn {
        with-env { XDG_CACHE_HOME: $xdg_cache, RUSTC_WRAPPER: "" } {
            ^$mantle_abs fast-daemon --socket $fast_sock --substituter-port $sub_port e>| ignore
        }
    })

    let gate_res = (try {
        for _ in 0..<60 {
            if ($fast_sock | path exists) { break }
            sleep 50ms
        }
        assert-true "fast-daemon socket ready" ($fast_sock | path exists) $"missing ($fast_sock)"

        # ------------------------------------------------------------------
        # Proof 1 — Adversarial Double-Build Bit-Identity (`repro-verify`)
        # ------------------------------------------------------------------
        print "[Proof 1] Adversarial Double-Build Bit-Identity (12-crate diamond via repro-verify)..."
        let ws_p1 = ($gate_root | path join "ws-p1")
        let out_p1 = ($gate_root | path join "out-p1")
        gen-diamond-workspace $ws_p1
        let p1 = (run-cmd-json "Proof 1 repro-verify" $daemon_env $mantle_fast_abs ["rust-cache" "repro-verify" "--workspace" $ws_p1 "--out-dir" $out_p1 "--rustc" $rustc_bin])
        assert-eq "Proof 1 crates_verified" $p1.crates_verified 12
        assert-eq "Proof 1 bit_identical_count" $p1.bit_identical_count 12
        assert-eq "Proof 1 divergent_count" $p1.divergent_count 0
        assert-eq "Proof 1 quorum_decision" $p1.quorum_decision "promote_trusted"
        assert-eq "Proof 1 hermetic_sandbox" $p1.hermetic_sandbox true
        assert-eq "Proof 1 attestation_mode" $p1.attestation_mode "local_double_build_ed25519"
        print $"[Proof 1] PASS: crates_verified=($p1.crates_verified) bit_identical=($p1.bit_identical_count) divergent=($p1.divergent_count) quorum=($p1.quorum_decision) attestation_mode=($p1.attestation_mode) hermetic_sandbox=($p1.hermetic_sandbox) elapsed_ms=($p1.elapsed_ms)"

        # ------------------------------------------------------------------
        # Proof 2 — Adversarial ABI Cutoff Soundness + Dep-Info + Runtime Link Parity
        # ------------------------------------------------------------------
        print "[Proof 2] Adversarial ABI Cutoff Soundness (5 positive propagations + 1 safe cutoff + runtime link parity + dep-info)..."
        let abi_dir = ($gate_root | path join "abi-cases")
        mkdir $abi_dir

        # 2a) #[inline] pub fn
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2a-inline" "#[inline]\npub fn f(x: u64) -> u64 { x + 1 }\n" "#[inline]\npub fn f(x: u64) -> u64 { x + 2 }\n" true "propagate"

        # 2b) generic pub fn<T: Copy>
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2b-generic" "pub fn g<T: Copy>(x: T) -> T { x }\n" "pub fn g<T: Copy>(x: T) -> T { let y = x; y }\n" true "propagate"

        # 2c) pub const fn
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2c-const-fn" "pub const fn c(x: u64) -> u64 { x + 1 }\n" "pub const fn c(x: u64) -> u64 { x + 9 }\n" true "propagate"

        # 2d) macro_rules!
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2d-macro" "macro_rules! m { ($x:expr) => { $x + 1 }; }\n" "macro_rules! m { ($x:expr) => { $x + 2 }; }\n" true "propagate"

        # 2f) plain pub fn WITHOUT #[inline(never)] -> MUST propagate under -O3 (closes H4)
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2f-plain-pub-fn" "pub fn plain_pub(x: u64) -> u64 { x * 7 + 3 }\n" "pub fn plain_pub(x: u64) -> u64 { x * 13 + 99 }\n" true "propagate"

        # 2e) #[inline(never)] pub fn -> safe early cutoff + 12-crate fleet-build + runtime link parity
        check-abi-case $mantle_fast_abs $daemon_env $abi_dir "2e-safe-cutoff" "#[inline(never)]\npub fn leaf_val(x: u64) -> u64 { x * 7 + 3 }\n" "#[inline(never)]\npub fn leaf_val(x: u64) -> u64 { x * 13 + 99 }\n" false "skip_downstream"

        let ws_p2 = ($gate_root | path join "ws-p2")
        let out_p2 = ($gate_root | path join "out-p2")
        let out_p2_clean = ($gate_root | path join "out-p2-clean")
        gen-diamond-workspace $ws_p2

        let fb1 = (run-cmd-json "Proof 2e baseline fleet-build" $daemon_env $mantle_fast_abs ["rust-cache" "fleet-build" "--workspace" $ws_p2 "--out-dir" $out_p2 "--rustc" $rustc_bin "--abi-cutoff"])
        assert-eq "Proof 2e baseline crates_total" $fb1.crates_total 12
        assert-eq "Proof 2e baseline crates_compiled" $fb1.crates_compiled 12

        # Mutate ONLY the #[inline(never)] function body in leaf/src/lib.rs
        "#[inline(never)]\npub fn leaf_val(x: u64) -> u64 {\n    x * 13 + 99\n}\n" | save -f ($ws_p2 | path join "leaf/src/lib.rs")

        let fb2 = (run-cmd-json "Proof 2e incremental fleet-build" $daemon_env $mantle_fast_abs ["rust-cache" "fleet-build" "--workspace" $ws_p2 "--out-dir" $out_p2 "--rustc" $rustc_bin "--abi-cutoff"])
        assert-eq "Proof 2e incremental crates_compiled" $fb2.crates_compiled 1
        assert-eq "Proof 2e incremental crates_skipped_abi_cutoff" $fb2.crates_skipped_abi_cutoff 11
        print $"  [PASS] 12-crate fleet-build --abi-cutoff: crates_compiled=($fb2.crates_compiled) crates_skipped_abi_cutoff=($fb2.crates_skipped_abi_cutoff)"

        # Clean scratch rebuild of the mutated workspace for runtime link parity comparison
        let fb_clean = (run-cmd-json "Proof 2e clean fleet-build" $daemon_env $mantle_fast_abs ["rust-cache" "fleet-build" "--workspace" $ws_p2 "--out-dir" $out_p2_clean "--rustc" $rustc_bin "--skip-local-cache"])
        assert-eq "Proof 2e clean crates_compiled" $fb_clean.crates_compiled 12

        # Link all 12 `.rlib`s (11 ABI-cutoff-skipped + 1 freshly recompiled `libleaf.rlib`)
        # into a consumer binary and verify bit-identical runtime output vs the clean build.
        let consumer_rs = ($gate_root | path join "consumer.rs")
        "unsafe extern \"C\" {\n    fn top_entry(x: u64) -> u64;\n}\nfn main() {\n    println!(\"top={}\", unsafe { top_entry(5) });\n}\n" | save -f $consumer_rs
        let bin_cutoff = ($gate_root | path join "consumer-cutoff")
        let bin_clean = ($gate_root | path join "consumer-clean")
        let rlib_link_args = [
            "-l" "static:+verbatim=libtop.rlib"
            "-l" "static:+verbatim=libmid_0.rlib"
            "-l" "static:+verbatim=libmid_1.rlib"
            "-l" "static:+verbatim=libmid_2.rlib"
            "-l" "static:+verbatim=libmid_3.rlib"
            "-l" "static:+verbatim=libmid_4.rlib"
            "-l" "static:+verbatim=libmid_5.rlib"
            "-l" "static:+verbatim=libmid_6.rlib"
            "-l" "static:+verbatim=libmid_7.rlib"
            "-l" "static:+verbatim=libmid_8.rlib"
            "-l" "static:+verbatim=libmid_9.rlib"
            "-l" "static:+verbatim=libleaf.rlib"
        ]

        with-env { RUSTC_WRAPPER: "" } {
            ^$rustc_bin --edition=2024 $consumer_rs -L $"native=($out_p2)" ...$rlib_link_args -o $bin_cutoff
            ^$rustc_bin --edition=2024 $consumer_rs -L $"native=($out_p2_clean)" ...$rlib_link_args -o $bin_clean
        }
        let run_cutoff = (^$bin_cutoff | str trim)
        let run_clean = (^$bin_clean | str trim)
        assert-eq "Proof 2e runtime link parity" $run_cutoff $run_clean
        assert-eq "Proof 2e mutated leaf_val reflected through all 12 crates" $run_cutoff "top=2444"
        print $"  [PASS] 2e runtime link parity verified \(cutoff='($run_cutoff)' == clean='($run_clean)'\)"

        # 2g) --emit=dep-info tracking for include_str! non-.rs inputs (closes H5)
        let ws_p2g = ($gate_root | path join "ws-p2g")
        let out_p2g = ($gate_root | path join "out-p2g")
        mkdir ($ws_p2g | path join "depcrate/src")
        "[workspace]\nresolver = \"2\"\nmembers = [\"depcrate\"]\n" | save -f ($ws_p2g | path join "Cargo.toml")
        "[package]\nname = \"depcrate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($ws_p2g | path join "depcrate/Cargo.toml")
        "hello-dep-info-v1\n" | save -f ($ws_p2g | path join "depcrate/src/msg.txt")
        "pub const MSG: &str = include_str!(\"msg.txt\");\n" | save -f ($ws_p2g | path join "depcrate/src/lib.rs")

        let fb_2g_1 = (run-cmd-json "Proof 2g baseline fleet-build" $daemon_env $mantle_fast_abs ["rust-cache" "fleet-build" "--workspace" $ws_p2g "--out-dir" $out_p2g "--rustc" $rustc_bin "--abi-cutoff"])
        assert-eq "Proof 2g baseline crates_compiled" $fb_2g_1.crates_compiled 1

        # Mutate ONLY msg.txt (without touching lib.rs!)
        "hello-dep-info-v2-mutated\n" | save -f ($ws_p2g | path join "depcrate/src/msg.txt")
        let fb_2g_2 = (run-cmd-json "Proof 2g dep-info invalidated fleet-build" $daemon_env $mantle_fast_abs ["rust-cache" "fleet-build" "--workspace" $ws_p2g "--out-dir" $out_p2g "--rustc" $rustc_bin "--abi-cutoff"])
        assert-eq "Proof 2g mutated msg.txt crates_compiled" $fb_2g_2.crates_compiled 1
        assert-eq "Proof 2g mutated msg.txt crates_skipped_abi_cutoff" $fb_2g_2.crates_skipped_abi_cutoff 0
        print $"[Proof 2] PASS: 2a-2g ABI soundness + runtime link parity + dep-info include_str! invalidation \(crates_compiled=($fb_2g_2.crates_compiled)\)"

        # ------------------------------------------------------------------
        # Proof 3 — Strict Kernel Landlock + CLONE_NEWNET + Security Hardening
        # ------------------------------------------------------------------
        print "[Proof 3] Strict Kernel Landlock + Security Hardening (3a-3f)..."
        # 3a: Host `/etc/passwd` escape (real file under `/etc`, not a NixOS `/nix/store` symlink)
        let evil_ws = ($gate_root | path join "ws-evil")
        let evil_out = ($gate_root | path join "out-evil")
        mkdir ($evil_ws | path join "evil/src")
        "[workspace]\nresolver = \"2\"\nmembers = [\"evil\"]\n" | save -f ($evil_ws | path join "Cargo.toml")
        "[package]\nname = \"evil\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($evil_ws | path join "evil/Cargo.toml")
        "pub const LEAK: &[u8] = include_bytes!(\"/etc/passwd\");\n" | save -f ($evil_ws | path join "evil/src/lib.rs")

        let evil_res = (do {
            with-env { XDG_CACHE_HOME: $xdg_cache, RUSTC_WRAPPER: "" } {
                ^$mantle_abs rust-cache fleet-build --workspace $evil_ws --out-dir $evil_out --rustc $rustc_bin --skip-local-cache
            }
        } | complete)

        assert-true "Proof 3a sandbox exit_code != 0" ($evil_res.exit_code != 0) $"unexpected exit_code=($evil_res.exit_code) stdout=($evil_res.stdout)"
        let err_lower = ($evil_res.stderr | str lowercase)
        assert-true "Proof 3a sandbox stderr strictly reports permission denied" ($err_lower | str contains "permission denied") $"stderr=($evil_res.stderr)"
        assert-true "Proof 3a no artifact emitted" (not (($evil_out | path join "libevil.rlib") | path exists)) "unexpected libevil.rlib"
        let first_err = ($evil_res.stderr | lines | where {|l| $l | str lowercase | str contains "permission denied"} | first | default ($evil_res.stderr | str trim))
        print $"  [PASS] 3a /etc/passwd escape blocked \(exit=($evil_res.exit_code), stderr='($first_err | str trim)'\)"

        # 3b: Undeclared temp canary file outside workspace & out_dir
        let canary_file = ($gate_root | path join "host-secret-canary.txt")
        "TOP-SECRET-UNDECLARED-INPUT\n" | save -f $canary_file
        $"pub const LEAK_CANARY: &[u8] = include_bytes!\(\"($canary_file)\"\);\n" | save -f ($evil_ws | path join "evil/src/lib.rs")
        let evil_out_b = ($gate_root | path join "out-evil-canary")
        let evil_res_b = (do {
            with-env { XDG_CACHE_HOME: $xdg_cache, RUSTC_WRAPPER: "" } {
                ^$mantle_abs rust-cache fleet-build --workspace $evil_ws --out-dir $evil_out_b --rustc $rustc_bin --skip-local-cache
            }
        } | complete)

        assert-true "Proof 3b canary exit_code != 0" ($evil_res_b.exit_code != 0) $"unexpected exit_code=($evil_res_b.exit_code) stdout=($evil_res_b.stdout)"
        let err_lower_b = ($evil_res_b.stderr | str lowercase)
        assert-true "Proof 3b canary stderr strictly reports permission denied" ($err_lower_b | str contains "permission denied") $"stderr=($evil_res_b.stderr)"
        assert-true "Proof 3b no artifact emitted" (not (($evil_out_b | path join "libevil.rlib") | path exists)) "unexpected libevil.rlib"
        let first_err_b = ($evil_res_b.stderr | lines | where {|l| $l | str lowercase | str contains "permission denied"} | first | default ($evil_res_b.stderr | str trim))
        print $"  [PASS] 3b undeclared /tmp canary blocked \(exit=($evil_res_b.exit_code), stderr='($first_err_b | str trim)'\)"

        # 3c: H1 Path-traversal crate name rejected fail-closed
        let ws_3c = ($gate_root | path join "ws-3c")
        let out_3c = ($gate_root | path join "out-3c")
        let victim_dir_3c = ($gate_root | path join "evil_delete")
        let victim_file_3c = ($victim_dir_3c | path join "keep.txt")
        mkdir $victim_dir_3c
        "DO-NOT-DELETE-H1-CANARY\n" | save -f $victim_file_3c
        mkdir ($ws_3c | path join "badcrate/src")
        "[workspace]\nresolver = \"2\"\nmembers = [\"badcrate\"]\n" | save -f ($ws_3c | path join "Cargo.toml")
        "[package]\nname = \"../evil_delete\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($ws_3c | path join "badcrate/Cargo.toml")
        "pub fn x() -> u64 { 1 }\n" | save -f ($ws_3c | path join "badcrate/src/lib.rs")

        let res_3c = (do {
            with-env { XDG_CACHE_HOME: $xdg_cache, RUSTC_WRAPPER: "" } {
                ^$mantle_abs rust-cache fleet-build --workspace $ws_3c --out-dir $out_3c --rustc $rustc_bin --skip-local-cache
            }
        } | complete)
        assert-true "Proof 3c path-traversal crate exit_code != 0" ($res_3c.exit_code != 0) $"unexpected exit_code=($res_3c.exit_code) stdout=($res_3c.stdout)"
        let err_3c_lower = ($res_3c.stderr | str lowercase)
        assert-true "Proof 3c stderr reports unsafe crate name" ($err_3c_lower | str contains "unsafe crate name") $"stderr=($res_3c.stderr)"
        assert-true "Proof 3c sibling dir untouched" ($victim_file_3c | path exists) "victim sibling file was deleted!"
        assert-eq "Proof 3c sibling canary content intact" (open --raw $victim_file_3c) "DO-NOT-DELETE-H1-CANARY\n"
        print $"  [PASS] 3c H1 path-traversal crate name rejected \(exit=($res_3c.exit_code), sibling dir intact\)"

        # 3d: H2 Materializer hardlink inode safety + symlink unlink safety
        let src_3d = ($gate_root | path join "mat-src-3d")
        let dst_3d = ($gate_root | path join "mat-dst-3d")
        mkdir $src_3d
        let src_file_3d = ($src_3d | path join "payload.txt")
        let payload_3d = "MANTLE-H2-INODE-SAFETY-PAYLOAD-0123456789abcdef\n"
        $payload_3d | save -f $src_file_3d
        let orig_sha_3d = (open --raw $src_file_3d | hash sha256)

        # 3d.1: Materialize --immutable (hardlinked), then re-materialize non-immutable
        let mat_imm = (run-cmd-json "Proof 3d.1 materialize --immutable" $daemon_env $mantle_fast_abs ["rust-cache" "materialize" "--src" $src_3d "--dst" $dst_3d "--immutable"])
        assert-eq "Proof 3d.1 immutable files" $mat_imm.files 1
        let mat_mut = (run-cmd-json "Proof 3d.1 re-materialize non-immutable" $daemon_env $mantle_fast_abs ["rust-cache" "materialize" "--src" $src_3d "--dst" $dst_3d])
        assert-eq "Proof 3d.1 mutable files" $mat_mut.files 1
        let after_sha_3d = (open --raw $src_file_3d | hash sha256)
        assert-eq "Proof 3d.1 source file intact (not truncated)" $after_sha_3d $orig_sha_3d
        assert-eq "Proof 3d.1 dst file matches source" (open --raw ($dst_3d | path join "payload.txt") | hash sha256) $orig_sha_3d

        # 3d.2: Symlink dst/canary.txt -> outside victim file must be unlinked, never followed
        let victim_3d = ($gate_root | path join "mat-outside-victim.txt")
        let victim_body_3d = "OUTSIDE-VICTIM-MUST-REMAIN-UNCHANGED\n"
        $victim_body_3d | save -f $victim_3d
        let src_canary_3d = ($src_3d | path join "canary.txt")
        "MATERIALIZED-CANARY-OVERWRITE\n" | save -f $src_canary_3d
        let dst_canary_3d = ($dst_3d | path join "canary.txt")
        ^ln -sfn $victim_3d $dst_canary_3d
        let mat_sym = (run-cmd-json "Proof 3d.2 materialize over symlink" $daemon_env $mantle_fast_abs ["rust-cache" "materialize" "--src" $src_3d "--dst" $dst_3d])
        assert-eq "Proof 3d.2 files" $mat_sym.files 2
        assert-eq "Proof 3d.2 outside victim file unchanged" (open --raw $victim_3d) $victim_body_3d
        assert-eq "Proof 3d.2 dst canary materialized safely" (open --raw $dst_canary_3d) "MATERIALIZED-CANARY-OVERWRITE\n"
        print "  [PASS] 3d H2 materializer inode safety (hardlink preserved) + symlink unlink safety verified"

        # 3e: H2 Pull-through store-hash path traversal rejected fail-closed
        let res_3e = (do {
            with-env { XDG_CACHE_HOME: $xdg_cache, RUSTC_WRAPPER: "" } {
                ^$mantle_abs rust-cache cas-pull-through --store-hash "../../../../../../../../../../../.." --peers /etc/kiln/mantle-cas-peers.json --host britton-desktop
            }
        } | complete)
        assert-true "Proof 3e pull-through path traversal exit_code != 0" ($res_3e.exit_code != 0) $"unexpected exit_code=($res_3e.exit_code) stdout=($res_3e.stdout)"
        print $"  [PASS] 3e H2 cas-pull-through path traversal rejected \(exit=($res_3e.exit_code)\)"

        # 3f: M4 Loopback HTTP substituter DNS rebinding protection (Host: evil.example.com -> 403 Forbidden)
        let curl_bin = (which curl | get 0.path)
        mut sub_ready = false
        for _ in 0..<40 {
            let probe = (do { ^$curl_bin -sS -i $"http://127.0.0.1:($sub_port)/nix-cache-info" } | complete)
            if ($probe.exit_code == 0) and ($probe.stdout | str contains "200 OK") and ($probe.stdout | str contains "StoreDir: /nix/store") {
                $sub_ready = true
                break
            }
            sleep 50ms
        }
        assert-true "Proof 3f loopback substituter ready" $sub_ready $"substituter on 127.0.0.1:($sub_port) did not respond 200 OK"
        let rebind_res = (do {
            ^$curl_bin -sS -i -H "Host: evil.example.com" $"http://127.0.0.1:($sub_port)/nix-cache-info"
        } | complete)
        assert-true "Proof 3f curl completed" ($rebind_res.exit_code == 0) $"curl failed: ($rebind_res.stderr)"
        let rebind_first_line = ($rebind_res.stdout | lines | first | default "")
        assert-true "Proof 3f DNS rebinding Host rejected with 403 Forbidden" ($rebind_first_line | str contains "403") $"unexpected response line='($rebind_first_line)' body='($rebind_res.stdout)'"
        print $"[Proof 3] PASS: 3a-3f Landlock + H1/H2/M4 security hardening verified \(3f Host: evil.example.com -> '($rebind_first_line | str trim)'\)"

        # ------------------------------------------------------------------
        # Proof 5 — Real 2-Crate Cargo Workspace `cargo-accel` + Clean Rebuild Parity
        # ------------------------------------------------------------------
        print "[Proof 5] Real 2-Crate Cargo Workspace cargo-accel (build.rs + path dep + clean rebuild parity)..."
        let ws_p5 = ($gate_root | path join "ws-p5")
        mkdir ($ws_p5 | path join "mylib/src")
        mkdir ($ws_p5 | path join "myapp/src")
        "[workspace]\nresolver = \"2\"\nmembers = [\"mylib\", \"myapp\"]\n" | save -f ($ws_p5 | path join "Cargo.toml")
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n" | save -f ($ws_p5 | path join "mylib/Cargo.toml")
        "fn main() {\n    println!(\"cargo:rustc-env=MYLIB_MAGIC=42\");\n}\n" | save -f ($ws_p5 | path join "mylib/build.rs")
        "pub fn answer(x: u64) -> u64 {\n    let m: u64 = env!(\"MYLIB_MAGIC\").parse().unwrap_or(0);\n    x * m + 7\n}\n" | save -f ($ws_p5 | path join "mylib/src/lib.rs")
        "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nmylib = { path = \"../mylib\" }\n" | save -f ($ws_p5 | path join "myapp/Cargo.toml")
        "fn main() {\n    println!(\"cargo-accel={}\", mylib::answer(10));\n}\n" | save -f ($ws_p5 | path join "myapp/src/main.rs")

        let p5_target = ($ws_p5 | path join "target")
        let p5_env = ($daemon_env | merge { CARGO_TARGET_DIR: $p5_target, CARGO_INCREMENTAL: "0" })
        let ca1 = (run-cmd-json "Proof 5a cargo-accel build 1" $p5_env $mantle_abs ["rust-cache" "cargo-accel" "--workspace" $ws_p5 "--peers" "/etc/kiln/mantle-cas-peers.json" "--host" "britton-desktop" "--" "build" "--release" "--offline" "--target-dir" $p5_target])
        assert-eq "Proof 5a exit_code" $ca1.exit_code 0
        assert-eq "Proof 5a workspace_packages" $ca1.workspace_packages 2
        let bin_p5 = ($p5_target | path join "release/myapp")
        assert-true "Proof 5a binary emitted" ($bin_p5 | path exists) $"missing ($bin_p5)"
        let out_p5_1 = (^$bin_p5 | str trim)
        let sha_p5_1 = (open --raw $bin_p5 | hash sha256)
        assert-eq "Proof 5a runtime output" $out_p5_1 "cargo-accel=427"

        rm -rf $p5_target
        assert-true "Proof 5 target cleaned" (not ($p5_target | path exists)) "target dir not removed"

        let ca2 = (run-cmd-json "Proof 5b cargo-accel build 2" $p5_env $mantle_abs ["rust-cache" "cargo-accel" "--workspace" $ws_p5 "--peers" "/etc/kiln/mantle-cas-peers.json" "--host" "britton-desktop" "--" "build" "--release" "--offline" "--target-dir" $p5_target])
        assert-eq "Proof 5b exit_code" $ca2.exit_code 0
        assert-eq "Proof 5b workspace_packages" $ca2.workspace_packages 2
        assert-true "Proof 5b binary emitted" ($bin_p5 | path exists) $"missing ($bin_p5)"
        let out_p5_2 = (^$bin_p5 | str trim)
        let sha_p5_2 = (open --raw $bin_p5 | hash sha256)
        assert-eq "Proof 5b runtime parity" $out_p5_2 $out_p5_1
        assert-eq "Proof 5b binary SHA256 parity" $sha_p5_2 $sha_p5_1
        print $"[Proof 5] PASS: cargo-accel 2-crate workspace \(build.rs + path dep\) run1=($ca1.elapsed_ms)ms run2=($ca2.elapsed_ms)ms binary_sha256_parity=true output='($out_p5_2)'"

        # ------------------------------------------------------------------
        # Proof 6 — Sealed Witness Forgery Compile-Fail Doctests (`SafeCrateName` + `NixStoreHash32`)
        # ------------------------------------------------------------------
        print "[Proof 6] Sealed Witness Compile-Fail Forgery Doctests (crunch-rust-cache-core)..."
        let doc_target = ($gate_root | path join "doc-test-target")
        let doc_res = (do {
            with-env {
                CARGO_TARGET_DIR: $doc_target
                CARGO_INCREMENTAL: "0"
                TMPDIR: "/tmp"
                RUSTC_WRAPPER: ""
            } {
                ^cargo test --doc -p crunch-rust-cache-core --offline
            }
        } | complete)
        assert-eq "Proof 6 doctest exit_code" $doc_res.exit_code 0
        let cf_passed = ($doc_res.stdout | lines | where {|l| ($l | str contains "- compile fail ... ok") } | length)
        assert-eq "Proof 6 compile_fail forgery doctests passed" $cf_passed 6
        assert-true "Proof 6 SafeCrateName doctests present" ($doc_res.stdout | str contains "sealed_crate_name.rs") "missing sealed_crate_name doctests"
        assert-true "Proof 6 NixStoreHash32 doctests present" ($doc_res.stdout | str contains "sealed_store_hash.rs") "missing sealed_store_hash doctests"
        assert-true "Proof 6 zero failed doctests" (not ($doc_res.stdout | str contains "FAILED")) $"unexpected failure in ($doc_res.stdout)"
        print $"[Proof 6] PASS: ($cf_passed)/6 compile_fail forgery doctests verified \(SafeCrateName + NixStoreHash32\)"

        { ok: true, err: "" }
    } catch {|err|
        { ok: false, err: $err.msg }
    })

    # ------------------------------------------------------------------
    # Proof 4 — Unconditional Temp Dir & Daemon Cleanup
    # ------------------------------------------------------------------
    try { job kill $daemon_job }
    rm -rf $gate_root
    if ($gate_root | path exists) {
        error make { msg: $"[Proof 4] FAILED: temp directory still exists after cleanup: ($gate_root)" }
    }
    print $"[Proof 4] PASS: daemon stopped and temp directory ($gate_root) cleaned up."

    if not $gate_res.ok {
        error make { msg: $"Adversarial repro-gate FAILED: ($gate_res.err)" }
    }
    print "[repro-gate] ALL 6 ADVERSARIAL PROOFS PASSED (0 failures)."
}
