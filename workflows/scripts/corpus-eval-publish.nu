#!/usr/bin/env nu
# Node 8 (pass terminal) of workflows/mantle-corpus-eval.ncl:
# Seals the corpus report BLAKE3 digest and emits CORPUS_VERDICT=PASS.

def main [] {
    let _stdin = ($in | default "")
    let report_path = "evals/results/corpus-report.v1.json"
    if not ($report_path | path exists) {
        error make { msg: $"fail-closed: missing ($report_path)" }
    }
    let report = (open $report_path)
    if not ($report.passed? | default false) {
        error make { msg: "fail-closed: publish node invoked on non-passing corpus report" }
    }
    let digest = (^b3sum --no-names $report_path | str trim)
    print $"CORPUS_REPORT_BLAKE3=($digest)"
    print "CORPUS_VERDICT=PASS"
}
