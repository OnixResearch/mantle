# Wave 7: Mantle Adversarially-Proved Quorum-Attested FastCDC/ABI Hyper-Store Specification Delta

## Purpose

Upgrade `mantle-vcs` with Mantle's `#![no_std]` Ed25519 multi-builder quorum receipts, adversarial `perturb-check` + DWARF5 entropy gates, `.rmeta` Rust ABI early cutoff, 5-format artifact canonicalizers, Ed25519 QUIC FastCDC/Bao peer delta sync, persistent Nickel `eval-daemon`, and Noble/SpaceWasm trust kernel compilation.

## ADDED Requirements

### Requirement: Critical commit derivations require N-of-M Ed25519 multi-builder quorum attestation

r[mantle.hyper.quorum] `mantle-vcs` promotion gates MUST verify N-of-M Ed25519 builder quorum receipts (`quorum.rs`) binding identical `(drv_id, tree_id)` across distinct fleet hosts and fail closed with `repro_diff.rs` classification on any single-builder divergence.

### Requirement: Admitted floating recipes survive adversarial `perturb-check` and entropy gates

r[mantle.hyper.perturb_entropy] Every newly admitted floating-tip recipe MUST pass `perturb-check` (path, clock, env, and ordering perturbations) and the fail-closed ELF64 DWARF5 `debug_str`/`debug_line_str` leak analyzer before entering `.cairn/floating-tips.ncl`.

### Requirement: Private-body Rust rebases trigger zero-compile `.rmeta` ABI early cutoff

r[mantle.hyper.rmeta_abi_cutoff] Rebased commits whose compiled crate produces an identical verified `.rmeta` ABI digest (`early_cutoff.rs`) MUST satisfy all downstream crates via zero-compile `LocalHit` without recompilation.

### Requirement: Binary and archive commits normalize deterministically across 5 formats

r[mantle.hyper.five_format_canon] `mantle-vcs` tree materialization MUST run the pure `#![no_std]` 5-format auto-canonicalizer (`ELF64 PT_NOTE`, `Mach-O LC_UUID`, `GNU ar`, `USTAR tar`, `ZIP`, `RFC-1952 Gzip`) so binary/archive derivations produce identical BLAKE3 `tree_id`s across `x86_64-linux`, `aarch64-linux`, and macOS.

### Requirement: Peer sync streams FastCDC + Bao verified deltas over Ed25519 QUIC

r[mantle.hyper.fastcdc_quic_sync] Fleet peers MUST synchronize materialized commit trees via `ALPN /onix/mantle-delta/1` using `--basis-from-store` automatic parent discovery, FastCDC chunking, and incremental Bao Merkle verification with single-flight coalescing.

### Requirement: Persistent `eval-daemon` accelerates multi-commit DAG evaluation and the `#![no_std]` core builds to Noble/SpaceWasm

r[mantle.hyper.eval_daemon] Multi-commit Nickel derivation graphs MUST evaluate through `eval-daemon` + `IncrementalEvalCache` + `CatalogLock` with BLAKE3 transitive import memoization.

r[mantle.hyper.nostd_trust_kernel] The pure `#![no_std]` verification core (`mantle-store-contract`, `crunch-delta-core`, `crunch-rust-cache-core`) MUST compile cleanly to both a Noble `.npkg` and a `spacewasm-molten-abi-bundle` / Lattice WASM Operation Pack with zero POSIX dependencies.
