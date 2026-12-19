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
| `make` | 131.54 | 131.54 | 131.54 | 131.54 | 0.00 | 74.5 | 233.8 | **1.00x** |
| `ninja` | 132.89 | 132.89 | 132.89 | 132.89 | 0.00 | 73.8 | 238.0 | 1.01x |
| `mantle` | 139.77 | 139.77 | 139.77 | 139.77 | 0.00 | 73.8 | 217.5 | 1.06x |
| `buck2` | 188.26 | 188.26 | 188.26 | 188.26 | 0.00 | 53.8 | 22.6 | 1.43x |
| `nix` | 325.07 | 325.07 | 325.07 | 325.07 | 0.00 | 74.4 | 457.7 | 2.47x |
| `cargo_build_rs` | 669.35 | 669.35 | 669.35 | 669.35 | 0.00 | 109.3 | 586.0 | 5.09x |
| `bazel` | 1840.16 | 1840.16 | 1840.16 | 1840.16 | 0.00 | 135.6 | 335.1 | 13.99x |

### 1b. No-Op Incremental

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.21 | 0.30 | 0.16 | 0.30 | 0.06 | 0.0 | 0.0 | **1.00x** |
| `ninja` | 1.07 | 1.63 | 0.99 | 1.63 | 0.26 | 53.8 | 1.0 | 5.10x |
| `make` | 1.14 | 1.79 | 1.01 | 1.79 | 0.32 | 53.8 | 1.0 | 5.43x |
| `buck2` | 10.36 | 11.21 | 9.96 | 11.21 | 0.56 | 53.8 | 10.3 | 49.33x |
| `cargo_build_rs` | 15.67 | 16.95 | 13.08 | 16.95 | 1.58 | 53.8 | 14.9 | 74.62x |
| `nix` | 30.92 | 38.40 | 21.08 | 38.40 | 7.92 | 53.8 | 31.6 | 147.24x |
| `bazel` | 66.90 | 74.72 | 60.28 | 74.72 | 6.51 | 53.8 | 25.3 | 318.57x |

### 1c. Private `native.c` Edit (`native.h` ABI Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 55.60 | 64.22 | 52.52 | 64.22 | 4.82 | 53.8 | 54.1 | **1.00x** |
| `ninja` | 122.10 | 126.14 | 116.44 | 126.14 | 3.80 | 75.0 | 225.4 | 2.20x |
| `make` | 124.27 | 125.24 | 119.68 | 125.24 | 2.42 | 74.7 | 218.7 | 2.24x |
| `buck2` | 144.38 | 145.08 | 134.24 | 145.08 | 4.52 | 53.8 | 14.0 | 2.60x |
| `bazel` | 206.45 | 1057.49 | 193.76 | 1057.49 | 383.09 | 53.8 | 26.7 | 3.71x |
| `nix` | 256.38 | 286.82 | 247.87 | 286.82 | 15.99 | 74.7 | 381.2 | 4.61x |
| `cargo_build_rs` | 295.21 | 333.56 | 273.47 | 333.56 | 23.46 | 68.2 | 239.3 | 5.31x |

## 2. Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |
|---|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 9.10 | 16.14 | 53.8 | 8.9 |
| `cargo metadata` | 15.39 | 16.58 | 53.8 | 15.3 |

- **Detected**: `proc_macros=1` (`my_macros`=True), `build_scripts=1` (`codegen_lib`=`/tmp/mantle-realworld-gauntlet-qudpus33/procmacro_ws/crates/codegen_lib/build.rs`)

## 3. Real `OnixResearch/mantle` Monorepo Graph Benchmark (1197 Crates, 4671 Edges)

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) | Speedup |
|---|---:|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 80.14 | 202.65 | 53.8 | 79.5 | **5.21x** |
| `cargo metadata --locked` | 417.36 | 590.52 | 206.9 | 417.9 | 1.00x |

- **Mantle counts**: `91` workspace + `1106` external (`1197` total), `74` proc-macros, `161` build scripts, `4671` edges
- **Cargo metadata counts**: `92` workspace members, `1128` packages, `4283` resolve edges

## 4. Hermetic Reproducibility & SLSA-4 Provenance Audit

- **mantled Ed25519 Pubkey**: `1fa521d255ce2846b065aa17a90b15d504567090ec581dc2f5d92b490b06de13`
- **Raw Linked Binary Reproducibility (`out_raw_a` == `out_raw_b`)**: `PASS (bit-for-bit identical)` (`bce68ba5d45b4c3f...`)
- **Provenance Verification (`mantle verify`)**: `out_a=True`, `out_b=True`, signers=`['mantled']`
- **1-Byte Tamper Detection**: `PASS (rejected)` (offset `4356752`, exit code `1`)
