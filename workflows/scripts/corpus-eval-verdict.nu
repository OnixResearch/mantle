#!/usr/bin/env nu
# Node 6 of workflows/mantle-corpus-eval.ncl:
# Monotonic Corpus Ratchet & Failure Taxonomy Verdict.
# Parses Merge(collect) JSON of all 4 arms, enforces every floor in nixpkgs_slices.ncl,
# writes evals/results/{corpus-report.v1.json,CORPUS_SCOREBOARD.md,compatibility-gaps.json},
# and emits CORPUS_ROUTE=PASS or CORPUS_ROUTE=REGRESS for Condition Node 7.

def parse-arm [val: any]: nothing -> record {
    let t = ($val | describe)
    if ($t | str starts-with "record") {
        return $val
    }
    if ($t == "string") {
        let trimmed = ($val | str trim)
        if not ($trimmed | is-empty) {
            return (try { $trimmed | from json } catch { {} })
        }
    }
    {}
}

def find-nickel []: nothing -> string {
    let from_path = (which nickel | get -o 0.path | default "")
    if not ($from_path | is-empty) {
        return ($from_path | path expand)
    }
    for root in ["/mantle/store", "/nix/store"] {
        if ($root | path exists) {
            let hits = (glob $"($root)/*-nickel-*/bin/nickel")
            if not ($hits | is-empty) {
                return ($hits | first | path expand)
            }
        }
    }
    "nickel"
}

def extract-arm [merged: any, key: string]: nothing -> record {
    let t = ($merged | describe)
    if ($t | str starts-with "table") or ($t | str starts-with "list") {
        let hit = ($merged | where {|row| ($row.label? | default "") == $key } | get -o 0)
        if ($hit == null) {
            return {}
        }
        return (parse-arm ($hit.value? | default {}))
    }
    if ($t | str starts-with "record") {
        return (parse-arm ($merged | get -o $key | default {}))
    }
    {}
}

def main [] {
    let raw = ($in | default "" | str trim)
    if ($raw | is-empty) {
        print "CORPUS_ROUTE=REGRESS"
        print '{"error":"empty merged input"}'
        return
    }
    let merged = ($raw | from json)
    let arm0 = (extract-arm $merged "arm_top100")
    let arm1 = (extract-arm $merged "arm_nixpkgs")
    let arm2 = (extract-arm $merged "arm_build")
    let arm3 = (extract-arm $merged "arm_iroh")

    let nickel_bin = (find-nickel)
    let slices = (^$nickel_bin export "evals/corpus/nixpkgs_slices.ncl" | from json)
    let floors = $slices.ratchet_floors

    let total_nix_invoc = (
        ($arm0.mantle_nix_invocations? | default 999)
        + ($arm1.mantle_nix_invocations? | default 999)
        + ($arm2.mantle_nix_invocations? | default 999)
        + ($arm3.mantle_nix_invocations? | default 999)
    )

    mut violations = []
    if not ($arm0.ok? | default false) { $violations = ($violations | append "arm_top100_failed") }
    if not ($arm1.ok? | default false) { $violations = ($violations | append "arm_nixpkgs_failed") }
    if not ($arm2.ok? | default false) { $violations = ($violations | append "arm_build_failed") }
    if not ($arm3.ok? | default false) { $violations = ($violations | append "arm_iroh_failed") }

    if ($arm0.top100_count? | default 0) < $floors.min_top100_manifest_count {
        $violations = ($violations | append "top100_count_below_floor")
    }
    if ($arm0.pilot_count? | default 0) < $floors.min_pilot_count {
        $violations = ($violations | append "pilot_count_below_floor")
    }
    if ($arm0.devshell_speedup_x? | default 0.0) < $floors.min_devshell_speedup_x {
        $violations = ($violations | append "devshell_speedup_below_floor")
    }
    if ($arm1.nixpkgs_eval_speedup_x? | default 0.0) < $floors.min_nixpkgs_eval_speedup_x {
        $violations = ($violations | append "nixpkgs_eval_speedup_below_floor")
    }
    if ($arm3.iroh_wire_reduction_x? | default 0.0) < $floors.min_iroh_wire_reduction_x {
        $violations = ($violations | append "iroh_wire_reduction_below_floor")
    }
    if $total_nix_invoc > $floors.max_nix_invocations_in_mantle_path {
        $violations = ($violations | append "nix_invocations_nonzero")
    }

    let passed = ($violations | is-empty)
    let route = if $passed { "PASS" } else { "REGRESS" }
    let gaps = ($arm0.compatibility_gaps? | default [])

    mkdir "evals/results"
    let report = {
        schema: "mantle.corpus-report.v1",
        workflow: "mantle-corpus-eval",
        passed: $passed,
        route: $route,
        violations: $violations,
        mantle_nix_invocations: $total_nix_invoc,
        floors: $floors,
        arms: {
            arm_top100: $arm0,
            arm_nixpkgs: $arm1,
            arm_build: $arm2,
            arm_iroh: $arm3,
        },
        compatibility_gaps_count: ($gaps | length),
    }
    $report | to json --indent 2 | save --force "evals/results/corpus-report.v1.json"
    { schema: "mantle.corpus-compatibility-gaps.v1", count: ($gaps | length), gaps: $gaps } | to json --indent 2 | save --force "evals/results/compatibility-gaps.json"

    let md = (
        [
            "# Mantle Corpus Eval Scoreboard (`workflows/mantle-corpus-eval.ncl`)"
            ""
            $"**Verdict:** `($route)` | **Mantle Nix Invocations:** `($total_nix_invoc)` | **Violations:** `($violations | length)`"
            ""
            "| Arm / Tier | Metric | Observed | Floor | Status |"
            "|---|---|---:|---:|---|"
            $"| Arm 0 [Tier 0+1] Top-100 Repos | Pinned Manifest / Pilot | ($arm0.top100_count? | default 0) / ($arm0.pilot_count? | default 0) | ($floors.min_top100_manifest_count) / ($floors.min_pilot_count) | (if ($arm0.ok? | default false) { 'PASS' } else { 'FAIL' }) |"
            $"| Arm 0 [Tier 1] DevShell Speedup | Mantle p50 vs Nix baseline | ($arm0.devshell_speedup_x? | default 0)x | ($floors.min_devshell_speedup_x)x | (if ($arm0.devshell_speedup_x? | default 0.0) >= $floors.min_devshell_speedup_x { 'PASS' } else { 'FAIL' }) |"
            $"| Arm 1 [Tier 2] Nixpkgs Eval | 10k-pkg / Top-50 Speedup | ($arm1.nixpkgs_eval_speedup_x? | default 0)x | ($floors.min_nixpkgs_eval_speedup_x)x | (if ($arm1.ok? | default false) { 'PASS' } else { 'FAIL' }) |"
            $"| Arm 2 [Tier 3] Build & Graduation | 128-crate Cutoff / Composefs | ($arm2.rust_128crate_speedup_x? | default 0)x / ($arm2.nixpkgs_closure_composefs_speedup_x? | default 0)x | > 1x | (if ($arm2.ok? | default false) { 'PASS' } else { 'FAIL' }) |"
            $"| Arm 3 [Tier 4] Iroh CA Store | QUIC FastCDC Wire Reduction / Witnesses | ($arm3.iroh_wire_reduction_x? | default 0)x / ($arm3.iroh_100x_witnesses_present? | default 0)/6 | ($floors.min_iroh_wire_reduction_x)x / 6/6 | (if ($arm3.ok? | default false) { 'PASS' } else { 'FAIL' }) |"
        ] | str join "\n"
    )
    $md | save --force "evals/results/CORPUS_SCOREBOARD.md"

    print $"CORPUS_ROUTE=($route)"
    print ($report | to json)
}
