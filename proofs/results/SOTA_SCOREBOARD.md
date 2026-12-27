# Mantle vs. Nix SOTA Proof Scoreboard (Duels 18..21)

- **Schema**: `mantle.sota-vs-nix-bundle.v1`
- **Verdict**: **PASS** (4/4 SOTA Proof Duels Verified)
- **Geometric Mean Advantage**: **591.73x**
- **Content Fingerprint**: `sha256:5acfea4bc193ec2ab0f086f724b5319fdb47214deb5c60502ff30dbf287b6d0d`

| Duel | Title | Nix Baseline | Mantle Result | Factor | Verdict |
| :--- | :--- | ---: | ---: | ---: | :---: |
| `duel_18_sota_10k_catalog_eval` | SOTA #1: 10,000-Package Catalog + 200-Package OS Closure Eval (Nix 2.36.0 vs Mantle L2 HotEvalDaemon) | 61.909 ms | 0.114 ms | **542.9x** | **PASS** |
| `duel_19_sota_128crate_rust` | SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff) | 728.822 ms | 26.895 ms | **27.1x** | **PASS** |
| `duel_20_sota_loopback_cache` | Live Loopback Network Binary Cache Transfer Duel: Real nix-store --dump NAR+zstd over HTTP vs Mantle L5 FastCDC over Live Loopback Iroh QUIC Mesh | 67125611 bytes | 115901 bytes | **579.16x** | **PASS** |
| `duel_21_sota_real_nixpkgs_closure` | SOTA Real /nix/store Closure Materialization: Nix Full Unpack vs Mantle L1 CoW Graduation & L4 O(1) Composefs fs-verity | 122.6799 ms | 0.0085 ms | **14389x** | **PASS** |

## Per-Duel Verification Summaries

### `duel_18_sota_10k_catalog_eval` — SOTA #1: 10,000-Package Catalog + 200-Package OS Closure Eval (Nix 2.36.0 vs Mantle L2 HotEvalDaemon)

- **Summary**: On a 10,000-package modular catalog (100 shards x 100 pkgs) + 200-package transitive OS closure, Mantle L2 HotEvalDaemon achieves 0.114 ms warm p50 (114.034 us, 50 verified receipts) vs 61.909 ms for real nix (Nix) 2.36.0 — 542.9x faster warm; on a 1-package edit, Mantle memoizes 99/100 shards and re-evaluates in 30.004 ms vs 60.975 ms for Nix (2.03x faster; cold=197.405 ms vs 66.931 ms).
- **Reproduce**: `nu proofs/duel_18_sota_10k_catalog_eval.nu`

### `duel_19_sota_128crate_rust` — SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff)

- **Summary**: 1-line private-body edit in foundation_0 across 128-crate 4-tier DAG (4 workers): Nix/Crane input-hash rebuilt 128/128 crates in 728.822 ms vs Mantle L3 ABI early-cutoff 1/128 crate in 26.895 ms (27.099x faster, 99.219% downstream skipped; 4/4 soundness negative cases invalidated 127/127 downstream crates).
- **Reproduce**: `nu proofs/duel_19_sota_128crate_rust.nu --release`

### `duel_20_sota_loopback_cache` — Live Loopback Network Binary Cache Transfer Duel: Real nix-store --dump NAR+zstd over HTTP vs Mantle L5 FastCDC over Live Loopback Iroh QUIC Mesh

- **Summary**: 64 MiB ELF64 + 16 KiB mid-file shift patch over live loopback sockets: Nix HTTP/1.1 NAR transfers 67125611 B in 18.624 ms (3739.658 MB/s; real nix-store --dump+zstd -3: 67126937 B) vs Mantle L5 FastCDC over live Iroh QUIC 115901 B in 0.733 ms net / 15.179 ms e2e (579.163x wire reduction vs HTTP NAR, 579.175x vs NAR+zstd, 23.353x network wall speedup, 1.227x e2e wall speedup, 1-bit wire tamper rejected fail-closed).
- **Reproduce**: `nu proofs/duel_20_sota_loopback_cache.nu --release`

### `duel_21_sota_real_nixpkgs_closure` — SOTA Real /nix/store Closure Materialization: Nix Full Unpack vs Mantle L1 CoW Graduation & L4 O(1) Composefs fs-verity

- **Summary**: Real upstream /nix/store closure `nxfbwx2pxbqrpslgm59jl1gchsp15ki5-gcc-16.2.0` (7 store entries, 2756 files, 318.12 MiB): Nix-style full unpack took 122.6799 ms (333572577 B written); Mantle L1 CoW graduate_closure relocated 30 real ELFs and saved 99.21 MiB (31.19%, 2726/2756 zero-copy files, 827.6608 ms, source inodes untouched); Mantle L4 O(1) Composefs mount plan took 0.0085 ms (14388.92x faster, 0 files extracted, 0 B copied, 1-bit tamper rejected on real upstream ELF `yzl4176ph4kia9q5l7gp6rqn0fi03qb9-isl-0.20/lib/libisl.so.19.1.0` across page/CAS/superblock).
- **Reproduce**: `nu proofs/duel_21_sota_real_nixpkgs_closure.nu`

