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
| `make` | 119.36 | 119.36 | 119.36 | 119.36 | 0.00 | 75.4 | 214.9 | **1.00x** |
| `ninja` | 127.18 | 127.18 | 127.18 | 127.18 | 0.00 | 75.7 | 233.8 | 1.07x |
| `mantle` | 133.96 | 133.96 | 133.96 | 133.96 | 0.00 | 75.5 | 215.4 | 1.12x |
| `buck2` | 196.74 | 196.74 | 196.74 | 196.74 | 0.00 | 53.6 | 21.7 | 1.65x |
| `nix` | 213.05 | 213.05 | 213.05 | 213.05 | 0.00 | 76.0 | 299.5 | 1.78x |
| `cargo_build_rs` | 303.47 | 303.47 | 303.47 | 303.47 | 0.00 | 112.7 | 531.1 | 2.54x |
| `bazel` | 1976.25 | 1976.25 | 1976.25 | 1976.25 | 0.00 | 403.9 | 315.8 | 16.56x |

### 1b. No-Op Incremental

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.17 | 0.27 | 0.16 | 0.27 | 0.05 | 0.0 | 0.0 | **1.00x** |
| `ninja` | 1.18 | 1.65 | 1.07 | 1.65 | 0.23 | 53.6 | 1.1 | 6.94x |
| `make` | 1.35 | 1.62 | 1.28 | 1.62 | 0.14 | 53.6 | 1.2 | 7.94x |
| `buck2` | 11.10 | 11.91 | 9.73 | 11.91 | 0.85 | 53.6 | 10.9 | 65.29x |
| `cargo_build_rs` | 16.20 | 17.36 | 14.04 | 17.36 | 1.39 | 53.6 | 15.7 | 95.29x |
| `nix` | 17.52 | 19.93 | 16.46 | 19.93 | 1.31 | 53.6 | 18.0 | 103.06x |
| `bazel` | 71.06 | 77.29 | 65.27 | 77.29 | 4.32 | 434.1 | 27.3 | 418.00x |

### 1c. Private `native.c` Edit (`native.h` ABI Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 51.88 | 54.84 | 50.59 | 54.84 | 1.82 | 53.6 | 50.5 | **1.00x** |
| `ninja` | 125.08 | 137.50 | 121.67 | 137.50 | 6.41 | 75.8 | 229.4 | 2.41x |
| `make` | 128.31 | 132.58 | 124.40 | 132.58 | 3.12 | 75.5 | 223.1 | 2.47x |
| `buck2` | 133.30 | 140.92 | 128.82 | 140.92 | 4.50 | 53.6 | 14.0 | 2.57x |
| `cargo_build_rs` | 164.89 | 167.63 | 157.47 | 167.63 | 3.98 | 69.2 | 230.1 | 3.18x |
| `nix` | 214.18 | 219.03 | 210.26 | 219.03 | 3.83 | 75.9 | 302.9 | 4.13x |
| `bazel` | 230.15 | 243.33 | 214.35 | 243.33 | 10.62 | 513.4 | 26.7 | 4.44x |

## 2. Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |
|---|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 8.90 | 28.33 | 53.6 | 8.2 |
| `cargo metadata` | 33.76 | 38.60 | 53.6 | 33.3 |

- **Detected**: `proc_macros=1` (`my_macros`=True), `build_scripts=1` (`codegen_lib`=`/tmp/mantle-realworld-gauntlet-5j1nmeds/procmacro_ws/crates/codegen_lib/build.rs`)

## 3. Real `OnixResearch/mantle` Monorepo Graph Benchmark (1197 Crates, 4672 Edges)

| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) | Speedup |
|---|---:|---:|---:|---:|---:|
| `mantle ide cargo-graph` | 74.16 | 177.85 | 53.6 | 73.5 | **6.13x** |
| `cargo metadata --locked` | 454.26 | 512.90 | 206.4 | 454.7 | 1.00x |

- **Mantle counts**: `91` workspace + `1106` external (`1197` total), `74` proc-macros, `161` build scripts, `4672` edges
- **Cargo metadata counts**: `92` workspace members, `1128` packages, `4284` resolve edges

## 4. Hermetic Reproducibility & SLSA-4 Provenance Audit

- **mantled Ed25519 Pubkey**: `1fa521d255ce2846b065aa17a90b15d504567090ec581dc2f5d92b490b06de13`
- **Raw Linked Binary Reproducibility (`out_raw_a` == `out_raw_b`)**: `PASS (bit-for-bit identical)` (`c9697e64396891cd...`)
- **Provenance Verification (`mantle verify`)**: `out_a=True`, `out_b=True`, signers=`['mantled']`
- **1-Byte Tamper Detection**: `PASS (rejected)` (offset `4370128`, exit code `1`)

## 5. End-to-End `mantle ide cargo-build` vs `cargo build --offline` (proc-macro + build.rs + `adler2 2.0.1`)

| Scenario | Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |
|---|---|---:|---:|---:|---:|
| Cold Build | `mantle ide cargo-build` | 162.14 | 162.14 | 125.5 | 260.1 |
| Cold Build | `cargo build --offline` | 204.34 | 204.34 | 125.5 | 358.2 |
| Warm No-Op | `mantle ide cargo-build` | 15.23 | 18.08 | 125.5 | 15.4 |
| Warm No-Op | `cargo build --offline` | 15.05 | 17.15 | 125.5 | 14.8 |

- **Verified Runtime Parity**: `PASS` (`cargo_full_result=1787962449 tag=slsa4_realworld ext=adler2:2.0.1`)
- **Mantle Execution Counts**: `build_scripts=1`, `proc_macros=1`, `external_crates=1`, `workspace_libs=1`, `bins=1`, `warm_cas_hits=5`
