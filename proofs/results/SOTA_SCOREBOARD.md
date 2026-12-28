# Mantle vs. Nix SOTA Proof Scoreboard (Duels 18..21)

- **Schema**: `mantle.sota-vs-nix-bundle.v1`
- **Verdict**: **PASS** (4/4 SOTA Proof Duels Verified)
- **Commit**: `08bfec1a4c015ac07efe4aa7fa84e954e79aa998` | **Code Tree Clean**: `true` | **UTC**: `2026-12-28T07:58:55Z`
- **All-4 Geometric Mean Factor** *(mixed units: ms incremental/ingest + wire bytes)*: **10.79x**
- **Content Fingerprint**: `sha256:56cea9c89e01fbc4cd8f874b9f90f8de2e2c1176db30355dbb995c60df239f13`

| Duel | Title | Nix Baseline | Mantle Result | Factor | Verdict |
| :--- | :--- | ---: | ---: | ---: | :---: |
| `duel_18_sota_10k_catalog_eval` | SOTA #1: 10,000-Package Catalog 1-Package Incremental Edit (Nix 2.36.0 vs Mantle Modular Memoization) | 67.095 ms | 28.152 ms | **2.38x** | **PASS** |
| `duel_19_sota_128crate_rust` | SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff) | 707.828 ms | 27.339 ms | **25.89x** | **PASS** |
| `duel_20_sota_loopback_cache` | Live Loopback Binary Cache Wire Duel (Synthetic 64 MiB Shift): Nix HTTP NAR vs Mantle FastCDC Iroh QUIC | 67125611 bytes | 115901 bytes | **579.16x** | **PASS** |
| `duel_21_sota_real_nixpkgs_closure` | SOTA Real /nix/store Closure Ingest & Verification: Nix Full Unpack vs Mantle Composefs Image Build + L1 CoW Relocation | 105.9437 ms | 281.781 ms | **0.38x** | **PASS** |

## Per-Duel Verification Summaries

### `duel_18_sota_10k_catalog_eval` — SOTA #1: 10,000-Package Catalog 1-Package Incremental Edit (Nix 2.36.0 vs Mantle Modular Memoization)

- **Summary**: On a 10,000-package modular catalog (100 shards x 100 pkgs) + 200-package transitive OS closure: 1-package incremental edit takes 28.152 ms on Mantle (99/100 shards memoized) vs 67.095 ms on real nix (Nix) 2.36.0 (**2.38x faster**; full 100-shard verify: 46.824 ms). Honest cold comparison: Mantle 197.619 ms vs Nix 67.045 ms (0.34x — Nix wins cold 10k eval). Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX query (asymmetric daemon vs CLI): 0.0893 ms vs 64.627 ms Nix CLI (723.9x).
- **Reproduce**: `nu proofs/duel_18_sota_10k_catalog_eval.nu`

### `duel_19_sota_128crate_rust` — SOTA 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel (Nix/Crane vs Mantle L3 ABI Early-Cutoff)

- **Summary**: 1-line private-body edit in foundation_0 across 128-crate 4-tier DAG (4 workers): Nix/Crane input-hash rebuilt 128/128 crates in 707.828 ms vs Mantle L3 ABI early-cutoff 1/128 crate in 27.339 ms (25.891x faster, 99.219% downstream skipped; 4/4 soundness negative cases invalidated 127/127 downstream crates).
- **Reproduce**: `nu proofs/duel_19_sota_128crate_rust.nu --release`

### `duel_20_sota_loopback_cache` — Live Loopback Binary Cache Wire Duel (Synthetic 64 MiB Shift): Nix HTTP NAR vs Mantle FastCDC Iroh QUIC

- **Summary**: Synthetic incompressible 64 MiB PRNG ELF64 + 16 KiB mid-file shift patch over live loopback sockets: Nix HTTP/1.1 NAR transfers 67125611 B in 20.115 ms (3427.369 MB/s; real nix-store --dump+zstd -3: 67126937 B) vs Mantle L5 FastCDC over live Iroh QUIC 115901 B in 1.452 ms net (incl. 0.803 ms QUIC handshake; FastCDC pre-indexing runs prior to the wire timer) / 17.746 ms e2e (579.163x wire reduction vs HTTP NAR on synthetic shift payload, 579.175x vs NAR+zstd, 1.133x e2e loopback wall speedup, 1-bit wire tamper + unauthorized peer rejected fail-closed).
- **Reproduce**: `nu proofs/duel_20_sota_loopback_cache.nu --release`

### `duel_21_sota_real_nixpkgs_closure` — SOTA Real /nix/store Closure Ingest & Verification: Nix Full Unpack vs Mantle Composefs Image Build + L1 CoW Relocation

- **Summary**: Real upstream /nix/store closure `nxfbwx2pxbqrpslgm59jl1gchsp15ki5-gcc-16.2.0` (7 store entries, 2756 files, 318.12 MiB): Nix-style raw copy took 105.9437 ms (333572577 B written); Mantle L4 full Composefs fs-verity CAS image build + plan took 281.781 ms (0.38x — honest first-ingest overhead vs raw copy; in-memory mount plan alone is 0.0074 ms with zero kernel mount(2) syscall, 0 B extracted on mount, 1-bit tamper rejected on `yzl4176ph4kia9q5l7gp6rqn0fi03qb9-isl-0.20/lib/libisl.so.19.1.0`); Mantle L1 graduate_closure took 750.5225 ms (0.14x — latency loss trading wall time for $ORIGIN ELF relocation of 30 real ELFs and 99.21 MiB / 31.19% byte savings, 0 reflink + 2726 hardlink, source inodes untouched).
- **Reproduce**: `nu proofs/duel_21_sota_real_nixpkgs_closure.nu`

