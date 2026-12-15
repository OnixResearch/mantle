# Mantle Commit-Derivation Core Specification Delta

## Purpose

Provide upstream BLAKE3 content-addressed commit derivations, early-cutoff memoization, FOD output-hash pinning, and attestation receipts inside Mantle while preserving ADR 0010's build-tool boundary.

## ADDED Requirements

### Requirement: Mantle validates typed commit derivations with canonical BLAKE3 identities

r[mantle.derive_vcs.contract] `mantle-build-contract` MUST validate `mantle.vcs.commit-derivation.v1` derivations across `hermetic_recipe`, `pijul_residual`, and `fod_inference` modes and reject malformed or undeclared inputs before execution.

#### Scenario: Canonical tree hashing normalizes metadata deterministically

r[mantle.derive_vcs.tree_hash]
- GIVEN two sandbox runs producing identical file paths, modes, symlinks, and contents at different wall-clock timestamps
- WHEN `crunch-store` hashes the output trees
- THEN both runs yield the exact same BLAKE3 `tree_id`

### Requirement: Hermetic recipes execute in bounded sandboxes and FODs pin output hashes

r[mantle.derive_vcs.sandbox] `hermetic_recipe` derivations MUST execute inside a network-isolated Mantle sandbox with only declared parent trees and pinned tool closures visible.

#### Scenario: FOD derivations verify expected_tree_id and fail closed on mismatch

r[mantle.derive_vcs.fod]
- GIVEN a `fod_inference` derivation declaring `expected_tree_id` and stochastic provenance metadata
- WHEN materialized or verified against a tree whose BLAKE3 digest differs from `expected_tree_id`
- THEN `crunch-build` MUST fail closed with a hash-mismatch diagnostic

### Requirement: Early cutoff and attestation receipts support downstream VCS and Cairn gates

r[mantle.derive_vcs.early_cutoff] `mantle-causal-trace-core` MUST expose `drv_id -> tree_id` lookup so callers short-circuit rebased derivation chains whenever an intermediate `tree_id` converges.

#### Scenario: Attestation receipts bind recipe and output digests verifiably

r[mantle.derive_vcs.attestation]
- GIVEN a completed `hermetic_recipe` commit derivation
- WHEN `crunch-attestation-core` emits its receipt
- THEN replaying the receipt in a fresh store reproduces the identical `tree_id` and tampered receipts fail verification
