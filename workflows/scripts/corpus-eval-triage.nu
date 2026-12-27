#!/usr/bin/env nu
# Node 9 (regress terminal) of workflows/mantle-corpus-eval.ncl:
# Emits typed compatibility gap summary and fails closed with CORPUS_VERDICT=FAIL.

def main [] {
    let _stdin = ($in | default "")
    let report_path = "evals/results/corpus-report.v1.json"
    let violations = if ($report_path | path exists) {
        (open $report_path | get -o violations | default [])
    } else {
        ["missing_corpus_report"]
    }
    print $"CORPUS_VIOLATIONS=($violations | str join ',')"
    print "CORPUS_VERDICT=FAIL"
    exit 1
}
