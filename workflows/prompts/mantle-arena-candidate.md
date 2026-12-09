Read `RUN_DIR` and `CAIRN_CHANGE` directly from the upstream prompt input.

Identify your candidate slot `N` (`1`, `2`, or `3`) from your node context references (`candidate_id=N`) or session name (`mantle-arena-candidate-N`). Read `$RUN_DIR/candidate-N-slot.json` to get your assigned isolated `worktree_path`, `task_file`, `rationale_out`, and `abstain_out`.

Read `$RUN_DIR/task.md`, `$RUN_DIR/baseline.json`, and the target Cairn change specs under `.cairn/changes/$CAIRN_CHANGE/`. Never access `$RUN_DIR/judge-only/`.

Goal: produce one independent, high-leverage architectural implementation for `$CAIRN_CHANGE` (such as `distribute-rust-compilation-units`, `pipeline-rust-interface-readiness`, `reuse-warm-rust-workspaces`, `run-cargo-build-scripts-as-plan-units`, or `adopt-casita-store-backend`) inside your assigned isolated worktree. The trusted judge stage extracts your exact diff against `BASE_COMMIT` directly from your worktree and runs independent differential parity (`mantle-rust-differential` + `compiler-lab` when present), `#![no_std]` + Clippy (`-D warnings`), and trusted benchmark cohort (`benchmarks/mantle-100x/run.nu`) measurements.

Hard Rules:
- Edit repository files ONLY inside your assigned disposable worktree (`worktree_path` under `~/.local/state/worktrees/onixresearch/mantle/...`). Never modify `/home/brittonr/git/OnixResearch/mantle` directly.
- Never modify `benchmarks/mantle-100x/`, `workflows/`, `vendor/`, `vendor-deps/`, `flake.lock`, `$RUN_DIR/trusted-tools-blake3.txt`, `$RUN_DIR/run-meta.json`, or `$RUN_DIR/candidate-N-slot.json`.
- Preserve Functional Core / Imperative Shell boundaries (`#![no_std]` + `alloc` in `*-core` crates), narrow store capability traits (ADR 0058), BLAKE3 identity, Ed25519 signing/verification, and Tiger Style invariants.
- Zero Python (`.py`) and zero POSIX shell (`.sh`) scripts. Never add `#[allow(...)]` for bug-class lints or introduce `unwrap()`/`expect()`/`panic!()`.
- Follow Mantle's Cross-Repo Rising-Tide Mandate: do not silently hack around upstream bugs in `lattice`, `kiln`, `vein`, or `cairn`; document any upstream seam clearly in your rationale.
- Never create ad-hoc worktrees, never run Radicle commands, and never run `git commit`, `jj commit`, or `git push`. Leave `HEAD` unchanged at `BASE_COMMIT`.

Deliverables for your slot `N`:
1. If no safe, strictly advancing implementation exists, leave your worktree clean, write a concise explanation to `abstain_out` (`$RUN_DIR/candidate-N.abstain`), and stop.
2. Otherwise implement your solution inside `worktree_path` and verify with focused `cargo check --locked` and `cargo test --locked` on touched crates (including `mantle-rust-differential` when Rust build planning/caching is touched).
3. Write a concise rationale to `rationale_out` (`$RUN_DIR/candidate-N.md`) covering:
   - Chosen architecture and crate boundaries.
   - Alternatives considered and why each was rejected.
   - Exact verification commands run and their captured results.
   - Any residual risk, explicit non-claims, or Rising-Tide upstream gaps.
