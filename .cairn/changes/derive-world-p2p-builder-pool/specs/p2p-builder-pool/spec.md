# Zero-Trust P2P Builder Pool Specification Delta

## Purpose

Enable zero-SSH P2P Nix/Mantle build pooling with deterministic stateless placement and zero-trust store admission.

## ADDED Requirements

### Requirement: Nix build-hook enforces substitute fetching and zero-trust store admission

r[derive.p2p_pool.build_hook_admission] `crunch-nix-gateway-core::build_hook` MUST frame 8-byte-padded Nix wire strings with bounded lengths, enforce `builders-use-substitutes = true` when delegating to pool peers, and gate store admission on verified N-of-M quorum agreement, explicit fleet allowlisting, or clean replay while quarantining equivocating builders fail-closed.

#### Scenario: Equivocating peer builders fail closed

- GIVEN two signed builder attestations for the same derivation hash reporting different BLAKE3 output digests
- WHEN `evaluate_zero_trust_admission` evaluates the attestations
- THEN it MUST return `EquivocationQuarantined` and refuse store admission.

### Requirement: Stateless pool scheduler prioritizes owners, cache warmth, speed, and distinct quorum owners

r[derive.p2p_pool.stateless_scheduler] `crunch-remote-core::p2p_pool` MUST rank queued wants by speed-normalized weekly-decaying credit without starving idle slots, prioritize owners on their own machines, prefer `built_by` cache-warm workers over raw speed, exclude quarantined peers, and require distinct `owner_member`s for multi-builder quorum placement.

#### Scenario: Quorum placement refuses single-owner double counting

- GIVEN two free workers owned by the same member and a 2-of-2 quorum request
- WHEN `place_p2p_build` evaluates placement
- THEN it MUST NOT assign both slots to the same owner.
