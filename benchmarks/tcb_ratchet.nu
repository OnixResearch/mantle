#!/usr/bin/env nu
# Monotonic Subtractive TCB Ratchet Gate for Mantle
# Enforces hard ceilings so collapsed sinks, banned legacy paths, raw trust-boundary
# types, lint suppressions, and forgeable witness constructors can never regress.

const MAX_FLEET_REMOVE_DIR_ALL = 1
const MAX_FLEET_ALLOW_ATTRS = 0

def main [repo_root: string = "."] {
    let root = ($repo_root | path expand)
    let fleet_rs = ($root | path join "src/fleet_exec_cmd.rs")
    let det_rs = ($root | path join "crates/crunch-rust-cache-core/src/determinism_proof.rs")
    let sealed_rs = ($root | path join "crates/crunch-rust-cache-core/src/sealed_crate_name.rs")

    for p in [$fleet_rs $det_rs $sealed_rs] {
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

    print "[tcb-ratchet] ALL MONOTONIC TCB RATCHETS PASSED."
}
