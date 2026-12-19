# Mantle Real-World Polyglot, Proc-Macro/build.rs, Monorepo & SLSA-4 Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Repeats**: `5` per benchmark
- **Monorepo**: `/home/brittonr/git/OnixResearch/mantle`

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **gcc**: `gcc (GCC) 16.2.0`
- **rustc**: `rustc 1.97.1 (8bab26f4f 2026-07-14)`
- **cargo**: `cargo 1.97.1 (c980f4866 2026-06-30)`
- **make**: `GNU Make 4.4.1`
- **ninja**: `1.13.2`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`
- **nix**: `nix (Nix) 2.36.0`

## 1. Polyglot C `.so` -> Rust FFI (`libnative.so (C) -> 6 Rust FFI crates -> poly_app`)

### 1a. Cold Build

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `make` | 123.23 | 123.23 | 123.23 | 123.23 | 0.00 | 75.4 | 222.6 | **1.00x** |
| `mantle` | 135.57 | 135.57 | 135.57 | 135.57 | 0.00 | 75.9 | 226.6 | 1.10x |
| `ninja` | 141.82 | 141.82 | 141.82 | 141.82 | 0.00 | 75.0 | 259.1 | 1.15x |
| `buck2` | 234.66 | 234.66 | 234.66 | 234.66 | 0.00 | 53.7 | 27.4 | 1.90x |
| `nix` | 246.73 | 246.73 | 246.73 | 246.73 | 0.00 | 75.1 | 372.9 | 2.00x |
| `cargo_build_rs` | 571.11 | 571.11 | 571.11 | 571.11 | 0.00 | 115.6 | 590.3 | 4.63x |
| `bazel` | 2015.01 | 2015.01 | 2015.01 | 2015.01 | 0.00 | 356.3 | 303.4 | 16.35x |

### 1b. No-Op Incremental

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.12 | 0.22 | 0.11 | 0.22 | 0.05 | 0.0 | 0.0 | **1.00x** |
| `ninja` | 1.29 | 1.66 | 1.16 | 1.66 | 0.20 | 53.7 | 1.1 | 10.75x |
| `make` | 1.41 | 1.56 | 1.31 | 1.56 | 0.09 | 53.7 | 1.3 | 11.75x |
| `buck2` | 13.88 | 15.96 | 13.69 | 15.96 | 1.08 | 53.7 | 15.0 | 115.67x |
| `cargo_build_rs` | 14.79 | 18.07 | 13.41 | 18.07 | 1.81 | 53.7 | 14.6 | 123.25x |
| `nix` | 22.59 | 42.87 | 21.84 | 42.87 | 9.09 | 53.7 | 23.1 | 188.25x |
| `bazel` | 67.45 | 74.90 | 58.69 | 74.90 | 6.46 | 380.1 | 23.8 | 562.08x |

### 1c. Private `native.c` Edit (`native.h` ABI Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 54.30 | 59.54 | 52.00 | 59.54 | 3.07 | 53.7 | 53.6 | **1.00x** |
| `make` | 125.82 | 146.95 | 118.46 | 146.95 | 13.65 | 75.4 | 231.8 | 2.32x |
| `ninja` | 143.27 | 173.21 | 139.13 | 173.21 | 14.54 | 75.5 | 267.5 | 2.64x |
| `buck2` | 155.57 | 169.39 | 139.12 | 169.39 | 12.35 | 53.7 | 15.7 | 2.87x |
| `bazel` | 205.45 | 211.60 | 198.25 | 211.60 | 4.96 | 472.9 | 23.0 | 3.78x |
| `nix` | 277.22 | 302.31 | 254.32 | 302.31 | 17.06 | 75.5 | 397.1 | 5.11x |
| `cargo_build_rs` | 291.01 | 341.68 | 283.26 | 341.68 | 29.44 | 68.5 | 254.6 | 5.36x |

## 2. Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |
|---|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 9.98 | 15.82 | 53.7 | 9.4 |
| `cargo metadata` | 14.67 | 36.86 | 53.7 | 14.5 |

- **Detected**: `proc_macros=1` (`my_macros`=True), `build_scripts=1` (`codegen_lib`=`/tmp/mantle-realworld-gauntlet-ay7gigj0/procmacro_ws/crates/codegen_lib/build.rs`)

## 3. Real `OnixResearch/mantle` Monorepo Graph Benchmark (1197 Crates, 4671 Edges)

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) | Speedup |
|---|---:|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 82.17 | 94.52 | 53.7 | 81.5 | **5.98x** |
| `cargo metadata --locked` | 490.97 | 510.74 | 206.6 | 490.0 | 1.00x |

- **Mantle counts**: `91` workspace + `1106` external (`1197` total), `74` proc-macros, `161` build scripts, `4671` edges
- **Cargo metadata counts**: `92` workspace members, `1128` packages, `4283` resolve edges

## 4. Hermetic Reproducibility & SLSA-4 Provenance Audit

- **mantled Ed25519 Pubkey**: `1fa521d255ce2846b065aa17a90b15d504567090ec581dc2f5d92b490b06de13`
- **Raw Linked Binary Reproducibility (`out_raw_a` == `out_raw_b`)**: `PASS (bit-for-bit identical)` (`bce68ba5d45b4c3f...`)
- **Provenance Verification (`mantle verify`)**: `out_a=True`, `out_b=True`, signers=`['mantled']`
- **1-Byte Tamper Detection**: `PASS (rejected)` (offset `4356752`, exit code `1`)
