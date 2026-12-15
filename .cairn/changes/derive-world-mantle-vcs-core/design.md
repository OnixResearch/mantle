## Upstream Mantle Commit-Derivation Architecture

Mantle adds a first-class source-tree derivation kind without violating ADR 0010:

1. **Contract (`mantle-build-contract`)**:
   - `parent_tree_ids`: sorted list of BLAKE3 canonical tree digests (`0` for root, `1` for linear commit, `>= 2` for merge derivations).
   - `mode`: `hermetic_recipe | pijul_residual | fod_inference`.
   - `recipe_digest` + `tool_closure_digest`: pinned Nickel/store inputs; `fod_inference` additionally declares `expected_tree_id` and stochastic provenance metadata `(prompt_digest, model_weights_blake3, sampler_params, seed)`.
2. **Execution & Early Cutoff (`crunch-build`, `crunch-store`, `mantle-causal-trace-core`)**:
   - Materializes parent trees read-only inside the bounded Linux sandbox (`bwrap`), runs the recipe into an isolated writable tree, normalizes permissions/timestamps/symlinks, and hashes the canonical output tree with BLAKE3.
   - Records `drv_id -> tree_id` in `crunch-store` and `mantle-causal-trace-core` so callers (`kiln-adapter-mantle`) detect exact `tree_id` convergence on rebase and skip downstream execution.
3. **Attestation (`crunch-attestation-core`)**:
   - Produces deterministic Preserves/JSON receipts consumable by `cairn verify-recipe` so mechanical refactors require zero manual diff inspection.
4. **Honest Non-Claims**:
   - Hermetic replay proves determinism within Mantle's sandbox boundary for declared inputs; `fod_inference` pins an output hash rather than claiming bit-reproducible stochastic inference.
