## Phase 1: Ed25519 Quorum Attestation & Adversarial `perturb-check` Admission

- [x] [serial] Wire `crunch-rust-cache-core/src/quorum.rs` and `mantle-rust-cache-quorum` into `mantle-vcs` commit promotion so N-of-M independent builders co-sign `(drv_id, tree_id)` Ed25519 receipts, failing closed with `repro_diff.rs` diagnostics on disagreement. r[mantle.hyper.quorum]
- [x] [parallel] Gate every newly admitted floating-tip `hermetic_recipe` on the adversarial `perturb-check` reproducibility oracle, `canonical_remap.rs`, and fail-closed ELF64 DWARF5 `debug_str`/`debug_line_str` entropy gate. r[mantle.hyper.perturb_entropy]

## Phase 2: `.rmeta` ABI Early Cutoff, 5-Format Canonicalizer & Ed25519 QUIC FastCDC Sync

- [x] [parallel] Connect `early_cutoff.rs` verified `.rmeta` ABI digests to `mantle-vcs` rebases so private-body edits hit zero-compile `LocalHit` across downstream crates and consumer repos. r[mantle.hyper.rmeta_abi_cutoff]
- [x] [parallel] Integrate the 5-format pure `#![no_std]` auto-canonicalizer (`canonical_{elf,macho,ar,tar,zip,gzip,archive}.rs`) into `mantle-vcs` tree normalization for cross-arch binary/archive commits. r[mantle.hyper.five_format_canon]
- [x] [parallel] Wire `mantle store delta sync --basis-from-store` over Ed25519 QUIC (`ALPN /onix/mantle-delta/1`, FastCDC + `bao_stream.rs`, `--concurrency 1..=8`, single-flight coalescing) as the primary peer tree transport replacing Git packfiles. r[mantle.hyper.fastcdc_quic_sync]

## Phase 3: Persistent `eval-daemon` & Proof-Carrying `#![no_std]` Noble/SpaceWasm Trust Kernel

- [x] [parallel] Route multi-commit `mantle-vcs` Nickel graph evaluation through persistent `eval-daemon` + `IncrementalEvalCache` + `CatalogLock` (`--prewarm`). r[mantle.hyper.eval_daemon]
- [x] [serial] Compile the pure `#![no_std]` `mantle-store-contract` + `crunch-delta-core` + `crunch-rust-cache-core` trust kernel into both a Noble `.npkg` and a `spacewasm-molten-abi-bundle` / Lattice WASM Operation Pack. r[mantle.hyper.nostd_trust_kernel]
