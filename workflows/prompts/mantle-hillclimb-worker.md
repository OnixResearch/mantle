Read `RUN_DIR`, `WORKTREE_PATH`, `BASE_COMMIT`, `KILN_FENCE`, and `DECISIONS_TSV` directly from the upstream prompt input.

Read `$RUN_DIR/baseline.json`, `$RUN_DIR/verify-before.json`, and the last 10 rows of `$DECISIONS_TSV`.

Goal: execute ONE grounded, verifiable Pareto-improving hypothesis inside `$WORKTREE_PATH` that strictly improves at least one metric in `baseline.json` (`builds.max_eval_ms`, `builds.total_cold_build_ms`, `builds.total_warm_build_ms`, `builds.warm_speedup_ratio`, `differential.parity_pass_rate`, or `vein.seam_matches`) with ZERO regression on any other axis and full `mantle-100x-verify` pass.

Protocol:
1. Inspect `$DECISIONS_TSV` and any recalled `mneme` negative-memory hints in `$RUN_DIR/mneme-recall.txt` first. If the last 2 attempts ended in `reverted` on the same premise, crate, or bottleneck, apply an attack-the-premise pivot: state the failed assumption explicitly, discard it, and pick a different mechanism or axis.
2. Formulate ONE hypothesis before editing any file. Name the exact mechanism: target crate/file, symbol or bottleneck, and which metric in `baseline.json` will improve without regressing any other axis.
3. Write a single non-empty line (plain UTF-8 text, 1 to 240 characters, no tabs or newlines) summarizing the hypothesis to `$RUN_DIR/hypothesis.txt`. The trusted post-gate rejects missing, empty, multi-line, or over-length hypothesis files.
4. Apply ONLY the single hypothesis inside `$WORKTREE_PATH`. Never stack unrelated refactors or cosmetic churn.

Hard Rules:
- Edit repository files ONLY inside `$WORKTREE_PATH`. Never modify `/home/brittonr/git/OnixResearch/mantle` directly.
- Never modify `benchmarks/mantle-100x/`, `workflows/`, `vendor/`, `vendor-deps/`, `flake.lock`, `$RUN_DIR/trusted-tools-blake3.txt`, `$RUN_DIR/run-meta.json`, or `$DECISIONS_TSV`. Any verifier or benchmark tampering fails the BLAKE3 check immediately.
- Preserve Functional Core / Imperative Shell boundaries: `#![no_std]` + `alloc` purity on `*-core` crates, narrow store capabilities (ADR 0058), BLAKE3 identity on Mantle-owned digests, and Tiger Style invariants.
- Zero Python (`.py`) and zero POSIX shell (`.sh`) scripts. Never add `#[allow(...)]` for bug-class lints or introduce `unwrap()`/`expect()`/`panic!()`.
- Never run Radicle mutation commands, never create ad-hoc worktrees, and never run `git commit`, `jj commit`, or `git push`. Leave `HEAD` at `BASE_COMMIT`.

Before finishing, run focused `cargo check --locked` and `cargo test --locked` on touched crates inside `$WORKTREE_PATH`. Report the hypothesis, files changed, checks run, and any blockers.
