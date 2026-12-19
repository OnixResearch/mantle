# Mantle Exhaustive Multi-Topology Rust Build System Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Suite**: `chain`

## Methodology & Fairness Notes
- **`mantle (cli)` vs `mantle (daemon rpc)`**: Both are reported side-by-side on all warm scenarios. `mantle (cli)` measures real `subprocess` `fork/exec` of `mantle daemon --socket ... build --workspace ... --out ... --full-link` (exact same `os.wait4` CLI measurement as `buck2`, `bazel`, `cargo`, `ninja`, `make`, `nix`), while `mantle (daemon rpc)` measures direct Unix-domain socket RPC to `mantled` (IDE/LSP/agent integration path).
- **Buck2 & Bazel Starlark Rules**: Both Buck2 (`buck_rust.bzl`) and Bazel (`bazel_rust.bzl`) run clean, zero-handicap single-stage Starlark `rustc --emit=link` (direct `rustc` argv, full default parallel codegen units, no shell wrapper or `ar rcs` — fastest for `rustc 1.97.1` without Buck2 Prelude's custom `ar`/linker pipeline). Bazel has `--disk_cache` enabled for local CAS branch-switch parity and wiped cleanly before every `cold_build` repeat.

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **rustc**: `rustc 1.97.1 (8bab26f4f 2026-07-14)`
- **cargo**: `cargo 1.97.1 (c980f4866 2026-06-30)`
- **ninja**: `1.13.2`
- **make**: `GNU Make 4.4.1`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`
- **nix**: `nix (Nix) 2.36.0`
- **iets**: `iets 0.4.1`

## Suite: `chain` — Heavy-Codegen 24-Crate Deep Serial Chain (c0 -> c1 -> ... -> c23 -> app_bin = 25 crates)

- **Crates**: `25` | **Repeats**: `3` | **Cold Repeats**: `3`

### 1. Cold Build (`cold_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 1654.90 | 1729.84 | 1612.26 | 1738.17 | 64.04 | **1.00x** |
| `make` | 2272.76 | 2328.13 | 2229.94 | 2334.28 | 52.45 | 1.37x |
| `ninja` | 2282.90 | 2289.80 | 2255.79 | 2290.57 | 18.27 | 1.38x |
| `buck2` | 2399.97 | 2420.18 | 2333.48 | 2422.43 | 46.25 | 1.45x |
| `nix` | 2617.31 | 2715.78 | 2613.08 | 2726.72 | 64.42 | 1.58x |
| `bazel` | 2706.05 | 17232.95 | 2677.92 | 18847.05 | 9327.14 | 1.64x |
| `cargo` | 2765.80 | 2794.27 | 2694.40 | 2797.43 | 52.78 | 1.67x |
| `iets (unix)` | 3251.68 | 3251.68 | 3251.68 | 3251.68 | 0.00 | 1.96x |
| `iets (grpc)` | 4173.63 | 4173.63 | 4173.63 | 4173.63 | 0.00 | 2.52x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.03 | 0.13 | 0.02 | 0.14 | 0.06 | **1.00x** |
| `ninja` | 1.21 | 1.70 | 1.09 | 1.75 | 0.35 | 40.33x |
| `make` | 4.14 | 4.58 | 3.51 | 4.63 | 0.56 | 138.00x |
| `mantle (cli)` | 4.50 | 4.68 | 4.30 | 4.70 | 0.20 | 150.00x |
| `iets (grpc)` | 6.15 | 13.75 | 4.32 | 14.59 | 5.48 | 205.00x |
| `buck2` | 10.57 | 10.76 | 10.48 | 10.78 | 0.15 | 352.33x |
| `iets (unix)` | 19.22 | 27.36 | 11.00 | 28.27 | 8.64 | 640.67x |
| `cargo` | 19.49 | 20.20 | 16.52 | 20.28 | 1.98 | 649.67x |
| `nix` | 39.74 | 48.77 | 38.15 | 49.77 | 6.30 | 1324.67x |
| `bazel` | 65.11 | 68.48 | 60.32 | 68.86 | 4.28 | 2170.33x |

### 3. Leaf Edit (`app_bin/src/main.rs`) (`leaf_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `make` | 74.22 | 75.42 | 72.61 | 75.56 | 1.47 | **1.00x** |
| `mantle (daemon rpc)` | 74.76 | 78.20 | 74.55 | 78.58 | 2.27 | 1.01x |
| `ninja` | 75.63 | 76.06 | 72.19 | 76.11 | 2.13 | 1.02x |
| `mantle (cli)` | 82.39 | 83.01 | 78.66 | 83.08 | 2.38 | 1.11x |
| `buck2` | 97.22 | 98.81 | 95.65 | 98.98 | 1.67 | 1.31x |
| `bazel` | 170.41 | 174.83 | 163.38 | 175.33 | 6.00 | 2.30x |
| `nix` | 194.63 | 195.07 | 178.52 | 195.12 | 9.45 | 2.62x |
| `cargo` | 723.23 | 747.44 | 625.28 | 750.13 | 65.71 | 9.74x |

### 4. Mid-Chain Private-Body Edit (`c12` — 11 Downstream Crates Cut Off) (`mid_chain_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 232.01 | 235.64 | 227.59 | 236.05 | 4.23 | **1.00x** |
| `mantle (cli)` | 241.72 | 246.44 | 232.55 | 246.97 | 7.30 | 1.04x |
| `cargo` | 1010.87 | 1024.74 | 867.82 | 1026.28 | 87.37 | 4.36x |
| `make` | 1173.94 | 1182.63 | 1162.35 | 1183.59 | 10.64 | 5.06x |
| `ninja` | 1184.29 | 1200.12 | 1164.93 | 1201.87 | 18.48 | 5.10x |
| `buck2` | 1236.41 | 1247.10 | 1174.84 | 1248.28 | 39.42 | 5.33x |
| `nix` | 1407.22 | 1461.62 | 1400.40 | 1467.66 | 37.02 | 6.07x |
| `bazel` | 1421.28 | 1437.21 | 1383.19 | 1438.98 | 28.51 | 6.13x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 244.67 | 249.78 | 237.90 | 250.35 | 6.23 | **1.00x** |
| `mantle (cli)` | 253.85 | 263.87 | 251.44 | 264.98 | 7.22 | 1.04x |
| `cargo` | 1571.76 | 1581.59 | 1484.86 | 1582.68 | 53.60 | 6.42x |
| `ninja` | 2277.86 | 2332.96 | 2275.47 | 2339.09 | 36.06 | 9.31x |
| `make` | 2283.70 | 2489.21 | 2243.99 | 2512.04 | 144.67 | 9.33x |
| `buck2` | 2338.39 | 2353.62 | 2273.57 | 2355.32 | 43.15 | 9.56x |
| `bazel` | 2593.22 | 2620.67 | 2581.90 | 2623.72 | 21.63 | 10.60x |
| `nix` | 2634.27 | 2681.88 | 2488.48 | 2687.17 | 102.90 | 10.77x |
| `iets (unix)` | 3021.02 | 3425.91 | 2936.96 | 3470.90 | 287.10 | 12.35x |
| `iets (grpc)` | 4176.37 | 4235.89 | 4171.41 | 4242.50 | 39.69 | 17.07x |

### 6. Adversarial Line-Adding Private Edit (`c0`: +15 Lines & Helper Above `pub fn`) (`line_adding_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 244.41 | 257.80 | 240.75 | 259.29 | 9.82 | **1.00x** |
| `mantle (cli)` | 273.99 | 279.01 | 250.83 | 279.56 | 15.24 | 1.12x |
| `cargo` | 1624.00 | 1675.96 | 1407.92 | 1681.73 | 144.34 | 6.64x |
| `make` | 2294.02 | 2316.66 | 2266.69 | 2319.17 | 26.25 | 9.39x |
| `ninja` | 2310.07 | 2356.43 | 2271.63 | 2361.58 | 45.13 | 9.45x |
| `buck2` | 2327.96 | 2398.41 | 2306.23 | 2406.24 | 52.60 | 9.52x |
| `bazel` | 2585.30 | 2589.02 | 2557.66 | 2589.43 | 17.27 | 10.58x |
| `nix` | 2639.31 | 2644.46 | 2530.32 | 2645.03 | 64.64 | 10.80x |
| `iets (unix)` | 2994.22 | 3139.82 | 2951.02 | 3155.99 | 108.05 | 12.25x |
| `iets (grpc)` | 4106.26 | 4237.73 | 4062.13 | 4252.34 | 99.55 | 16.80x |

### 7. Root Public-API Cascade (Full 25-Crate Pipelined Rebuild) (`root_public_api_cascade`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 1736.00 | 1752.46 | 1721.23 | 1754.29 | 16.56 | **1.00x** |
| `mantle (cli)` | 1740.31 | 1752.40 | 1708.21 | 1753.75 | 23.39 | 1.00x |
| `make` | 2243.08 | 2285.43 | 2241.27 | 2290.13 | 27.70 | 1.29x |
| `cargo` | 2276.67 | 2348.39 | 2096.62 | 2356.36 | 133.06 | 1.31x |
| `buck2` | 2322.45 | 2341.84 | 2268.36 | 2343.99 | 38.97 | 1.34x |
| `ninja` | 2346.09 | 2369.72 | 2281.99 | 2372.34 | 46.48 | 1.35x |
| `bazel` | 2444.79 | 2643.49 | 2420.38 | 2665.56 | 135.06 | 1.41x |
| `nix` | 2690.85 | 2750.89 | 2618.23 | 2757.56 | 69.69 | 1.55x |
| `iets (unix)` | 3021.10 | 3048.52 | 2913.77 | 3051.57 | 72.38 | 1.74x |
| `iets (grpc)` | 4209.26 | 4237.36 | 4069.20 | 4240.48 | 91.22 | 2.42x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 9.22 | 9.93 | 9.07 | 10.01 | 0.50 | **1.00x** |
| `mantle (cli)` | 14.76 | 15.04 | 14.55 | 15.07 | 0.26 | 1.60x |
| `iets (unix)` | 17.70 | 59.45 | 10.17 | 64.09 | 29.20 | 1.92x |
| `iets (grpc)` | 27.02 | 58.53 | 18.42 | 62.03 | 23.10 | 2.93x |
| `nix` | 49.83 | 79.77 | 40.27 | 83.10 | 22.48 | 5.40x |
| `bazel` | 94.49 | 100.62 | 93.51 | 101.30 | 4.24 | 10.25x |
| `cargo` | 2258.32 | 2276.36 | 2236.85 | 2278.36 | 20.76 | 244.94x |
| `make` | 2305.27 | 2336.66 | 2062.31 | 2340.15 | 151.35 | 250.03x |
| `ninja` | 2308.69 | 2318.29 | 2304.96 | 2319.35 | 7.47 | 250.40x |
| `buck2` | 2329.55 | 2339.88 | 2304.60 | 2341.02 | 18.62 | 252.66x |

### 9. Compile Error Fail-Fast (`E0308` Type Mismatch in `c12`) (`compile_error_fail_fast`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 49.48 | 57.36 | 47.69 | 58.24 | 5.64 | **1.00x** |
| `ninja` | 51.26 | 52.34 | 49.30 | 52.46 | 1.60 | 1.04x |
| `make` | 56.77 | 57.87 | 49.89 | 57.99 | 4.37 | 1.15x |
| `mantle (cli)` | 58.61 | 59.13 | 56.57 | 59.19 | 1.37 | 1.18x |
| `cargo` | 58.68 | 60.46 | 58.07 | 60.66 | 1.35 | 1.19x |
| `buck2` | 60.37 | 61.37 | 59.10 | 61.49 | 1.19 | 1.22x |
| `iets (unix)` | 87.51 | 95.90 | 73.63 | 96.83 | 11.67 | 1.77x |
| `bazel` | 132.48 | 157.46 | 124.22 | 160.24 | 18.87 | 2.68x |
| `nix` | 166.86 | 195.80 | 147.47 | 199.01 | 26.03 | 3.37x |
| `iets (grpc)` | 243.33 | 296.84 | 226.81 | 302.78 | 39.96 | 4.92x |

### 10. Daemon Cold Restart -> First Warm No-Op Build (`daemon_cold_restart_warm_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 64.33 | 64.40 | 64.25 | 64.41 | 0.08 | **1.00x** |
| `bazel` | 1539.71 | 1546.85 | 1503.31 | 1547.64 | 23.64 | 23.93x |
| `buck2` | 2547.09 | 2569.70 | 2430.80 | 2572.21 | 75.44 | 39.59x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `mantle (cli)` | 54.36 | 137.67 | — |
| `iets (grpc)` | 54.36 | 47004.94 | 49.30 |
| `buck2` | 74.00 | 4416.07 | 74.00 |
| `iets (unix)` | 77.29 | 46386.01 | 47.40 |
| `ninja` | 135.85 | 83920.21 | — |
| `make` | 136.85 | 82997.48 | — |
| `nix` | 137.48 | 53268.70 | — |
| `cargo` | 139.06 | 59987.31 | — |
| `mantle (daemon rpc)` | 288.46 | 56595.25 | 288.46 |
| `bazel` | 610.32 | 97894.18 | 610.32 |

### Runnable Binary Verification (`arena_result=...`)

| Build System | Verified? | Details |
|---|---|---|
| `mantle (daemon rpc)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `mantle (cli)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `cargo` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `ninja` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `make` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `buck2` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `bazel` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `nix` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `iets (grpc)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `iets (unix)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |

### Notes
- **buck2_bazel_rules**: `Buck2 & Bazel run clean single-stage Starlark `rustc --emit=link` (direct argv, default parallel codegen, no shell wrapper or `ar rcs` handicap — fastest for `rustc 1.97.1` without Buck2 Prelude's custom linker pipeline); Bazel has `--disk_cache` enabled for local CAS branch-switch parity (wiped before each cold_build repeat).`
- **mantle_cold**: `crates=25 compiled_rmeta=24`
- **mantle_mid_cutoff**: `compiled=1/25 skipped=11`
- **mantle_root_cutoff**: `compiled=1/25 skipped=23`
- **mantle_line_adding_cutoff**: `compiled=1/25 skipped=23`
- **mantle_pub_cascade**: `compiled=24/25`
- **iets (grpc)**: `live iets build over grpc succeeded`
- **iets (unix)**: `live iets build over unix succeeded`
