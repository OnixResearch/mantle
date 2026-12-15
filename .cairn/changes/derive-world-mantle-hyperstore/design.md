## Adversarially-Proved Quorum-Attested FastCDC/ABI Hyper-Store (Wave 7)

```text
Commit Derivation (.ncl)
  --[persistent eval-daemon + IncrementalEvalCache + CatalogLock]--> ms-scale DAG eval
  --[canonical bwrap + adversarial perturb-check + DWARF5 entropy gate]--> hermeticity proof
  --[5-format #![no_std] auto-canonicalizer (ELF/Mach-O/ar/tar/zip/gzip)]--> canonical BLAKE3 tree_id
  --[N-of-M Ed25519 quorum replay across britton-desktop + aspen1..3 + mac-pro]--> quorum receipt
  --[verified .rmeta ABI early-cutoff index (early_cutoff.rs)]--> zero-compile LocalHit downstream
  --[Ed25519 QUIC FastCDC + Bao delta sync (ALPN /onix/mantle-delta/1, --basis-from-store)]--> chunked mesh sync
  --[#![no_std] trust kernel compiled to Noble .npkg + spacewasm-molten-abi-bundle]--> zero-POSIX verifier
```

### Trust & Determinism Invariants
1. **Byzantine Single-Builder Tolerance (`quorum.rs`)**: Promotion gates fail closed unless `N` distinct Ed25519 builder identities sign identical `(drv_id, tree_id)` attestations; any discrepancy invokes `repro_diff.rs` to pinpoint the exact byte-level divergence.
2. **Adversarial Hermeticity (`perturb-check`)**: New floating-tip recipes must survive path, clock, environment, and directory-order perturbations with zero DWARF5/path leaks before admission.
3. **ABI-Level Early Cutoff (`early_cutoff.rs`)**: Downstream Cargo/Mantle build units key on verified `.rmeta` ABI digests, turning private implementation rebases into zero-compile `LocalHit`s across the fleet.
4. **Zero-POSIX Verifier Kernel (`mantle-store-contract`)**: All verification, canonicalization, FastCDC/Bao streaming, ABI hashing, and Ed25519 quorum checking stay strictly `#![no_std]` so the identical core compiles into both Noble `.npkg` and SpaceWasm/Lattice WASM components.
