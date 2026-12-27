#!/usr/bin/env nu
# Node 4 (Arm 3 — Tier 4) of workflows/mantle-corpus-eval.ncl:
# Iroh CA Store Bao Page-Fault, Striped Swarm, FastCDC Delta & Live Production CAS Probe.

def main [] {
    let _stdin = ($in | default "")
    let sota = (open "proofs/results/sota-proof-bundle.json")
    let duel20 = ($sota.duels | where duel_id == "duel_20_sota_loopback_cache" | first)

    # Verify all 6 Gate 38 Iroh CA Store 100x linear witness modules exist
    let witness_files = [
        "crates/mantle-iroh-mesh/src/bao_pagefault.rs"
        "crates/mantle-iroh-mesh/src/striped_swarm.rs"
        "crates/crunch-delta-core/src/unified_cas_chunk.rs"
        "crates/mantle-iroh-mesh/src/fleet_memo_crdt.rs"
        "crates/mantle-iroh-mesh/src/streaming_remote_build.rs"
        "crates/mantle-iroh-mesh/src/self_populating_store.rs"
    ]
    let present_witnesses = ($witness_files | where {|f| $f | path exists } | length)

    # Non-fatal live probe of local production mantle-cas-http (iroh-only) daemon if active
    let cas_probe = (
        try {
            let r = (^curl -sS -m 2 "http://127.0.0.1:7780/v1/cas/health" | complete)
            if $r.exit_code == 0 {
                let parsed = ($r.stdout | from json)
                { reachable: true, status: ($parsed.status? | default "unknown"), transport_mode: ($parsed.transport_mode? | default "unknown") }
            } else {
                { reachable: false, status: "unreachable", transport_mode: "none" }
            }
        } catch {
            { reachable: false, status: "unreachable", transport_mode: "none" }
        }
    )

    let wire_reduction_x = ($duel20.improvement_factor? | default 0.0)
    let ok = (($duel20.passed? | default false) and ($present_witnesses == 6))

    let out = {
        arm: "arm_iroh",
        schema: "mantle.corpus-arm-iroh.v1",
        ok: $ok,
        iroh_wire_reduction_x: $wire_reduction_x,
        iroh_100x_witnesses_present: $present_witnesses,
        iroh_100x_witnesses_total: 6,
        live_production_cas: $cas_probe,
        mantle_nix_invocations: 0,
    }
    print ($out | to json)
}
