## Why

Mantle already executes Nickel-typed derivations inside bounded Linux sandboxes, persists BLAKE3 content-addressed outputs and PathInfo metadata, tracks causal traces (`mantle-causal-trace-core`), computes deltas (`crunch-delta-core`), and emits structured attestations (`crunch-attestation-core`). Extending Mantle's derivation contract to represent **source-tree commit transformations** (`new_tree = f(parent_tree, recipe, tool_closure)`) unlocks purely functional version control (`mantle-vcs`), early-cutoff rebasing, zero-trust mechanical diff verification, and Fixed-Output Inference Derivations (FODs) across the entire Onix stack (`kiln`, `cairn`, `mneme-core`, `onixos`, `noble`, `choregraph`, `campaign`) without duplicating sandbox or CAS primitives downstream.

## What Changes

- Add the `mantle.vcs.commit-derivation.v1` Nickel contract in `crates/mantle-build-contract` supporting three explicit modes: `hermetic_recipe`, `pijul_residual`, and `fod_inference`.
- Extend `crates/crunch-source-core`, `crates/crunch-build`, and `crates/crunch-store` to materialize source-tree derivations into canonical BLAKE3 `tree_id` outputs with `drv_id -> tree_id` memoization.
- Implement early-cutoff index lookups in `crates/crunch-delta-core` and `crates/mantle-causal-trace-core` so rebased derivation chains short-circuit immediately when an intermediate `tree_id` matches a previously realized tree.
- Emit verifiable `crunch-attestation-core` receipts binding `(drv_id, parent_tree_ids, recipe_digest, tool_closure_digest, tree_id)` for downstream consumption by `cairn verify-recipe` and `kiln-adapter-mantle`.

## Impact

- **Crates**: `crates/mantle-build-contract`, `crates/crunch-source-core`, `crates/crunch-delta-core`, `crates/crunch-build`, `crates/crunch-store`, `crates/crunch-attestation-core`, `crates/mantle-causal-trace-core`.
- **Consumers**: `OnixResearch/kiln` (`derive-world-mantle-vcs-core` + Waves 1–3), `OnixResearch/cairn`, `OnixResearch/mneme-core`, `onixcomputer/OnixOS`, `OnixResearch/noble-lang`.
- **Boundary Discipline**: Preserves ADR 0010 (Mantle remains a typed build/derivation engine; VCS UX, merge trains, and fleet policy stay in `kiln`, `cairn`, and `onixos`).
