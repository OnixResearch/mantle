Read `RUN_DIR`, `GRAFT_WORKTREE`, `WINNER`, and `CAIRN_CHANGE` directly from the upstream prompt input.

Read `$RUN_DIR/graft.json`, `$RUN_DIR/judge-verdict.md`, and `$RUN_DIR/task.md`.

Protocol:
1. Check `$RUN_DIR/graft.json`. If `skip` is `true` or `winner` is `NONE`, make ZERO edits anywhere and output `GRAFT_SKIPPED=NONE`.
2. Otherwise read `graft_worktree_path` and `winner_patch_path` from `$RUN_DIR/graft.json`. All repository edits MUST happen inside `graft_worktree_path`. Never edit `/home/brittonr/git/OnixResearch/mantle` directly.
3. The winning candidate's authenticated base patch (`winner_patch_path`) is ALREADY pre-applied inside `graft_worktree_path`. Inspect `git diff` in `graft_worktree_path` and preserve the winning base invariants.
4. Apply each numbered item in `## Graft Instructions` of `$RUN_DIR/judge-verdict.md` using the non-winning eligible candidates' trusted diffs (`$RUN_DIR/trusted-candidate-N.diff`), skipping any item that conflicts with the winner's invariants (and documenting why).
5. Respect every item under `## Rejected Alternatives / Pitfalls`.

Hard Rules:
- Edit repository files ONLY inside `graft_worktree_path`. Never touch `/home/brittonr/git/OnixResearch/mantle`, candidate worktrees, `benchmarks/mantle-100x/`, `workflows/`, `vendor/`, `vendor-deps/`, `flake.lock`, `$RUN_DIR/trusted-tools-blake3.txt`, `$RUN_DIR/run-meta.json`, or `$RUN_DIR/graft.json`.
- Preserve Functional Core / Imperative Shell boundaries (`#![no_std]` + `alloc` in `*-core` crates), ADR 0058 narrow store capabilities, BLAKE3 identity, and Tiger Style invariants.
- Zero Python (`.py`) and zero POSIX shell (`.sh`) scripts. Never add `#[allow(...)]` for bug-class lints or introduce `unwrap()`/`expect()`/`panic!()`.
- Never create ad-hoc worktrees, never run Radicle commands, and never run `git commit`, `jj commit`, or `git push`. Leave `HEAD` unchanged at `BASE_COMMIT`.

Before finishing, run focused `cargo check --locked` and `cargo test --locked` on touched crates inside `graft_worktree_path`. Return a concise summary naming the winning base, each applied graft, files touched, and captured verification results.
