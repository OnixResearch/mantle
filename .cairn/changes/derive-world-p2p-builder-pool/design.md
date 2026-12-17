# Design: Zero-Trust P2P Builder Pool

## Components

1. `crunch-nix-gateway-core::build_hook`: `#![no_std]` Nix `build-hook` 8-byte padded wire framing, precedence routing (`Here` -> static `/etc/nix/machines` -> P2P pool), automatic `builders-use-substitutes = true` rewriting, and `evaluate_zero_trust_admission` (`QuorumVerified`, `TrustedFleetOnly`, `ReplayVerified`, plus `EquivocationQuarantined`).
2. `crunch-remote-core::p2p_pool`: `#![no_std]` fixed-point milli-credit ledger (`SpeedBenchmark` peak retention, weekly half-life decay, physical-core-only `0.1x` readiness credit) and `place_p2p_build` stateless scheduler (`Whose::Own` before `Whose::Anybodys`, `built_by` affinity, distinct-owner multi-builder quorum placement, and quarantined-peer exclusion).
