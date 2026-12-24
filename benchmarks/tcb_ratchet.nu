#!/usr/bin/env nu
# Monotonic Subtractive TCB Ratchet Gate for Mantle
# Enforces hard ceilings so collapsed sinks, banned legacy paths, raw trust-boundary
# types, lint suppressions, and forgeable witness constructors can never regress.

const MAX_FLEET_REMOVE_DIR_ALL = 1
const MAX_FLEET_ALLOW_ATTRS = 0
const MAX_NIXBASE32_VALIDATOR_SITES = 1

def main [repo_root: string = "."] {
    let root = ($repo_root | path expand)
    let fleet_rs = ($root | path join "src/fleet_exec_cmd.rs")
    let det_rs = ($root | path join "crates/crunch-rust-cache-core/src/determinism_proof.rs")
    let sealed_rs = ($root | path join "crates/crunch-rust-cache-core/src/sealed_crate_name.rs")
    let sealed_hash_rs = ($root | path join "crates/crunch-rust-cache-core/src/sealed_store_hash.rs")
    let singularity_rs = ($root | path join "src/build_singularity_cmd.rs")

    for p in [$fleet_rs $det_rs $sealed_rs $sealed_hash_rs $singularity_rs] {
        if not ($p | path exists) {
            error make { msg: $"[tcb-ratchet] missing required TCB file: ($p)" }
        }
    }

    let fleet_lines = (open --raw $fleet_rs | lines)
    let fleet_code_lines = ($fleet_lines | where {|l| not (($l | str trim) | str starts-with "//") })

    # 1. Single reference-monitor recursive deletion sink (ratcheted: 13 -> 1)
    let rmdir_count = ($fleet_code_lines | where {|l| $l | str contains "remove_dir_all(" } | length)
    if $rmdir_count > $MAX_FLEET_REMOVE_DIR_ALL {
        error make { msg: $"[tcb-ratchet] FAIL: src/fleet_exec_cmd.rs has ($rmdir_count) remove_dir_all call sites (ceiling: ($MAX_FLEET_REMOVE_DIR_ALL))" }
    }
    print $"  [PASS] fleet_exec_cmd.rs remove_dir_all call sites: ($rmdir_count) <= ($MAX_FLEET_REMOVE_DIR_ALL)"

    # 2. Zero lint suppressions in fleet_exec_cmd.rs (ratcheted: 2 -> 0)
    let allow_count = ($fleet_code_lines | where {|l| ($l | str contains "#[allow(") or ($l | str contains "#![allow(") } | length)
    if $allow_count > $MAX_FLEET_ALLOW_ATTRS {
        error make { msg: $"[tcb-ratchet] FAIL: src/fleet_exec_cmd.rs has ($allow_count) allow suppressions \(ceiling: ($MAX_FLEET_ALLOW_ATTRS)\)" }
    }
    print $"  [PASS] fleet_exec_cmd.rs allow suppressions: ($allow_count) <= ($MAX_FLEET_ALLOW_ATTRS)"

    # 3. Sealed SafeCrateName witness required in WorkspaceCrate & RawMemberManifest (no raw crate_name: String)
    let ws_struct = (open --raw $fleet_rs | parse --regex '(?s)struct WorkspaceCrate \{(?P<body>[^}]*)\}' | get 0.body)
    if not ($ws_struct | str contains "crate_name: SafeCrateName") {
        error make { msg: "[tcb-ratchet] FAIL: WorkspaceCrate.crate_name must be sealed SafeCrateName" }
    }
    let raw_struct = (open --raw $fleet_rs | parse --regex '(?s)struct RawMemberManifest \{(?P<body>[^}]*)\}' | get 0.body)
    if not ($raw_struct | str contains "crate_name: SafeCrateName") {
        error make { msg: "[tcb-ratchet] FAIL: RawMemberManifest.crate_name must be sealed SafeCrateName" }
    }
    print "  [PASS] WorkspaceCrate & RawMemberManifest seal crate_name: SafeCrateName"

    # 4. Banned unsound legacy ABI body-retention dual path must stay deleted (ratcheted: 2 -> 1)
    let det_text = (open --raw $det_rs)
    if ($det_text | str contains "fn decide_abi_body_retention(") or ($det_text | str contains "fn decide_abi_body_retention_spec(") {
        error make { msg: "[tcb-ratchet] FAIL: banned legacy unsound decide_abi_body_retention reappeared in determinism_proof.rs" }
    }
    print "  [PASS] legacy unsound decide_abi_body_retention absent (single strict -O3 path)"

    # 5. Sealed witness unforgeability invariants in sealed_crate_name.rs
    let sealed_code = (open --raw $sealed_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned in ["pub fn new(" "Default" "Deserialize" "#[cfg(test)]" "pub struct SafeCrateName(pub"] {
        if ($sealed_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden bypass token '($banned)' found in sealed_crate_name.rs" }
        }
    }
    print "  [PASS] sealed_crate_name.rs has zero forgeable constructors, Default, Deserialize, or test backdoors"

    # 6. Single nixbase32 validator site across crates/ and src/ (excluding rising_tide.rs definition itself)
    let rs_files = ((glob ($root | path join "crates/**/*.rs")) | append (glob ($root | path join "src/**/*.rs")))
    mut nixbase32_sites = 0
    mut nixbase32_files = []
    for f in $rs_files {
        if ($f | str ends-with "rising_tide.rs") {
            continue
        }
        let hits = (open --raw $f | lines | where {|l| (not (($l | str trim) | str starts-with "//")) and ($l | str contains "validate_nixbase32_hash_32(") } | length)
        if $hits > 0 {
            $nixbase32_sites = ($nixbase32_sites + $hits)
            $nixbase32_files = ($nixbase32_files | append $"($f):($hits)")
        }
    }
    if $nixbase32_sites > $MAX_NIXBASE32_VALIDATOR_SITES {
        error make { msg: $"[tcb-ratchet] FAIL: validate_nixbase32_hash_32 call sites across crates/ + src/ = ($nixbase32_sites) \(ceiling: ($MAX_NIXBASE32_VALIDATOR_SITES)\) in ($nixbase32_files | str join ', ')" }
    }
    print $"  [PASS] validate_nixbase32_hash_32 call sites \(excluding rising_tide.rs\): ($nixbase32_sites) <= ($MAX_NIXBASE32_VALIDATOR_SITES)"

    # 7. Sealed NixStoreHash32 witness unforgeability invariants in sealed_store_hash.rs
    let sealed_hash_code = (open --raw $sealed_hash_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned in ["pub fn new(" "Default" "Deserialize" "#[cfg(test)]" "pub struct NixStoreHash32(pub"] {
        if ($sealed_hash_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden bypass token '($banned)' found in sealed_store_hash.rs" }
        }
    }
    print "  [PASS] sealed_store_hash.rs has zero forgeable constructors, Default, Deserialize, or test backdoors"

    # 8. Real syn::parse_file AST canonicalizer required in build_singularity_cmd.rs (hand-written tokenizer retired)
    let singularity_code = (open --raw $singularity_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($singularity_code | str contains "syn::parse_file") {
        error make { msg: "[tcb-ratchet] FAIL: src/build_singularity_cmd.rs must use syn::parse_file AST canonicalizer" }
    }
    print "  [PASS] build_singularity_cmd.rs uses syn::parse_file AST canonicalizer"

    print "[tcb-ratchet] ALL MONOTONIC TCB RATCHETS PASSED."
}
