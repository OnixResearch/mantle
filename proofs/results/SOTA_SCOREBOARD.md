# Mantle vs. Nix SOTA Proof Scoreboard (Duels 18..21)

- **Schema**: `mantle.sota-vs-nix-bundle.v1`
- **Verdict**: **PASS** (4/4 SOTA Proof Duels Verified)
- **Geometric Mean Advantage**: **609.17x**
- **Content Fingerprint**: `sha256:c08aefd8886e87c3e4d24833571cd09d1096eb2bf350591ae0d276aa2cf75232`

| Duel | Title | Nix Baseline | Mantle Result | Factor | Verdict |
| :--- | :--- | ---: | ---: | ---: | :---: |
| `duel_18_sota_10k_catalog_eval` | SOTA #1: 10,000-Package Catalog + 200-Package OS Closure Eval (Nix 2.36.0 vs Mantle L2 HotEvalDaemon) | 57.575 ms | 0.0894 ms | **644.2x** | **PASS** |
| `duel_19_sota_128crate_rust` | SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff) | 739.598 ms | 26.193 ms | **28.24x** | **PASS** |
| `duel_20_sota_loopback_cache` | Live Loopback Network Binary Cache Transfer Duel: Real nix-store --dump NAR+zstd over HTTP vs Mantle L5 FastCDC over Live Loopback Iroh QUIC Mesh | 67125611 bytes | 115901 bytes | **579.16x** | **PASS** |
| `duel_21_sota_real_nixpkgs_closure` | SOTA Real /nix/store Closure Materialization: Nix Full Unpack vs Mantle L1 CoW Graduation & L4 O(1) Composefs fs-verity | 127.6808 ms | 0.0098 ms | **13071x** | **PASS** |

## Per-Duel Verification Summaries

### `duel_18_sota_10k_catalog_eval` — SOTA #1: 10,000-Package Catalog + 200-Package OS Closure Eval (Nix 2.36.0 vs Mantle L2 HotEvalDaemon)

- **Summary**: On a 10,000-package modular catalog (100 shards x 100 pkgs) + 200-package transitive OS closure, Mantle L2 HotEvalDaemon achieves 0.0894 ms warm p50 (89.378 us, 50 verified receipts) vs 57.575 ms for real nix (Nix) 2.36.0 — 644.2x faster warm; on a 1-package edit, Mantle memoizes 99/100 shards and re-evaluates in 32.075 ms vs 57.995 ms for Nix (1.81x faster; cold=967.808 ms vs 58.226 ms).
- **Reproduce**: `nu proofs/duel_18_sota_10k_catalog_eval.nu`

### `duel_19_sota_128crate_rust` — SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff)

- **Summary**: 1-line private-body edit in foundation_0 across 128-crate 4-tier DAG (4 workers): Nix/Crane input-hash rebuilt 128/128 crates in 739.598 ms vs Mantle L3 ABI early-cutoff 1/128 crate in 26.193 ms (28.236x faster, 99.219% downstream skipped; 4/4 soundness negative cases invalidated 127/127 downstream crates).
- **Reproduce**: `nu proofs/duel_19_sota_128crate_rust.nu --release`

### `duel_20_sota_loopback_cache` — Live Loopback Network Binary Cache Transfer Duel: Real nix-store --dump NAR+zstd over HTTP vs Mantle L5 FastCDC over Live Loopback Iroh QUIC Mesh

- **Summary**: 64 MiB ELF64 + 16 KiB mid-file shift patch over live loopback sockets: Nix HTTP/1.1 NAR transfers 67125611 B in 21.112 ms (3284.278 MB/s; real nix-store --dump+zstd -3: 67126937 B) vs Mantle L5 FastCDC over live Iroh QUIC 115901 B in 1.002 ms net / 15.507 ms e2e (579.163x wire reduction vs HTTP NAR, 579.175x vs NAR+zstd, 19.453x network wall speedup, 1.361x e2e wall speedup, 1-bit wire tamper rejected fail-closed).
- **Reproduce**: `nu proofs/duel_20_sota_loopback_cache.nu --release`

### `duel_21_sota_real_nixpkgs_closure` — SOTA Real /nix/store Closure Materialization: Nix Full Unpack vs Mantle L1 CoW Graduation & L4 O(1) Composefs fs-verity

- **Summary**: Real upstream /nix/store closure `rad3vm43l3zqnyzz9szga2gf0i09f2px-gcc-16.2.0` (7 store entries, 2756 files, 318.12 MiB): Nix-style full unpack took 127.6808 ms (333572577 B written); Mantle L1 CoW graduate_closure relocated 30 real ELFs and saved 99.21 MiB (31.19%, 2726/2756 zero-copy files, 726.4782 ms, source inodes untouched); Mantle L4 O(1) Composefs mount plan took 0.0098 ms (13071.33x faster, 0 files extracted, 0 B copied, 1-bit tamper rejected on real upstream ELF `rad3vm43l3zqnyzz9szga2gf0i09f2px-gcc-16.2.0/libexec/gcc/x86_64-unknown-linux-gnu/16.2.0/collect2` across page/CAS/superblock).
- **Reproduce**: `nu proofs/duel_21_sota_real_nixpkgs_closure.nu`

