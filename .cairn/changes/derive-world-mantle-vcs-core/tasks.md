## Phase 1: Contract & Canonical Tree Hashing

- [x] [serial] Add `mantle.vcs.commit-derivation.v1` contract and validation tests in `crates/mantle-build-contract` and `crates/crunch-source-core`. r[mantle.derive_vcs.contract]
- [x] [parallel] Implement canonical BLAKE3 source-tree normalization and `drv_id -> tree_id` store mapping in `crates/crunch-store`. r[mantle.derive_vcs.tree_hash]

## Phase 2: Sandbox Materialization, Early Cutoff & Attestations

- [ ] [serial] Implement sandboxed commit-derivation executor (`hermetic_recipe`, `pijul_residual`, `fod_inference`) in `crates/crunch-build`. r[mantle.derive_vcs.sandbox] r[mantle.derive_vcs.fod]
- [x] [parallel] Implement causal-trace early-cutoff lookup in `crates/crunch-delta-core` and `crates/mantle-causal-trace-core`. r[mantle.derive_vcs.early_cutoff]
- [x] [parallel] Emit `crunch-attestation-core` commit-derivation verification receipts and negative tamper tests. r[mantle.derive_vcs.attestation]
