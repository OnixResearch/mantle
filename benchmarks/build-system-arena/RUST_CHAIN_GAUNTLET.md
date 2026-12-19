# Mantle Exhaustive Multi-Topology Rust Build System Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Suite**: `chain`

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
| `bazel` | 328.59 | 4803.02 | 277.13 | 5300.18 | 2885.32 | **1.00x** |
| `mantle` | 1694.42 | 1706.85 | 1663.88 | 1708.23 | 22.69 | 5.16x |
| `make` | 2249.29 | 2329.26 | 2232.27 | 2338.15 | 56.86 | 6.85x |
| `ninja` | 2332.59 | 2442.96 | 2332.58 | 2455.22 | 70.81 | 7.10x |
| `cargo` | 2666.70 | 2766.34 | 2604.64 | 2777.41 | 87.52 | 8.12x |
| `nix` | 2771.85 | 2797.80 | 2771.50 | 2800.68 | 16.75 | 8.44x |
| `iets (unix)` | 3113.70 | 3113.70 | 3113.70 | 3113.70 | 0.00 | 9.48x |
| `buck2` | 3225.54 | 3581.60 | 3141.83 | 3621.16 | 256.02 | 9.82x |
| `iets (grpc)` | 4350.80 | 4350.80 | 4350.80 | 4350.80 | 0.00 | 13.24x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.03 | 0.11 | 0.02 | 0.12 | 0.06 | **1.00x** |
| `ninja` | 1.46 | 1.77 | 1.16 | 1.80 | 0.32 | 48.67x |
| `make` | 4.22 | 4.86 | 3.90 | 4.93 | 0.53 | 140.67x |
| `iets (unix)` | 9.51 | 17.22 | 8.76 | 18.07 | 5.17 | 317.00x |
| `buck2` | 11.98 | 12.46 | 10.95 | 12.52 | 0.79 | 399.33x |
| `cargo` | 18.43 | 19.40 | 17.67 | 19.51 | 0.92 | 614.33x |
| `nix` | 37.86 | 82.21 | 33.41 | 87.14 | 29.82 | 1262.00x |
| `iets (grpc)` | 46.20 | 55.23 | 8.53 | 56.24 | 25.15 | 1540.00x |
| `bazel` | 62.84 | 66.66 | 59.43 | 67.09 | 3.84 | 2094.67x |

### 3. Leaf Edit (`app_bin/src/main.rs`) (`leaf_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 68.60 | 75.70 | 67.86 | 76.49 | 4.78 | **1.00x** |
| `make` | 76.10 | 76.53 | 74.95 | 76.58 | 0.84 | 1.11x |
| `mantle` | 78.28 | 79.86 | 77.27 | 80.03 | 1.40 | 1.14x |
| `nix` | 196.49 | 200.06 | 173.50 | 200.46 | 14.56 | 2.86x |
| `cargo` | 276.19 | 309.90 | 234.19 | 313.65 | 39.75 | 4.03x |
| `buck2` | 635.81 | 646.37 | 609.42 | 647.54 | 19.52 | 9.27x |
| `bazel` | 692.08 | 696.76 | 689.94 | 697.27 | 3.77 | 10.09x |

### 4. Mid-Chain Private-Body Edit (`c12` — 11 Downstream Crates Cut Off) (`mid_chain_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 248.34 | 250.54 | 228.37 | 250.79 | 12.30 | **1.00x** |
| `cargo` | 763.69 | 830.71 | 762.15 | 838.15 | 43.44 | 3.08x |
| `make` | 1149.54 | 1149.94 | 1146.49 | 1149.99 | 1.90 | 4.63x |
| `ninja` | 1192.72 | 1207.46 | 1185.99 | 1209.09 | 11.88 | 4.80x |
| `nix` | 1462.69 | 1474.83 | 1444.61 | 1476.18 | 15.84 | 5.89x |
| `buck2` | 2581.91 | 2741.40 | 2539.23 | 2759.12 | 116.60 | 10.40x |
| `bazel` | 2674.49 | 2758.35 | 2618.48 | 2767.66 | 75.36 | 10.77x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 250.37 | 255.36 | 248.63 | 255.92 | 3.81 | **1.00x** |
| `cargo` | 1352.81 | 1363.64 | 1255.54 | 1364.84 | 59.94 | 5.40x |
| `make` | 2287.56 | 2326.44 | 2278.85 | 2330.76 | 27.80 | 9.14x |
| `ninja` | 2323.99 | 2422.11 | 2290.66 | 2433.01 | 74.46 | 9.28x |
| `nix` | 2773.69 | 2886.63 | 2714.91 | 2899.18 | 94.13 | 11.08x |
| `iets (unix)` | 2954.12 | 2973.44 | 2906.32 | 2975.59 | 35.46 | 11.80x |
| `buck2` | 3182.33 | 3255.77 | 3120.34 | 3263.93 | 72.02 | 12.71x |
| `bazel` | 3279.42 | 3396.64 | 3208.18 | 3409.66 | 102.17 | 13.10x |
| `iets (grpc)` | 4246.04 | 4292.08 | 4193.66 | 4297.20 | 51.77 | 16.96x |

### 6. Adversarial Line-Adding Private Edit (`c0`: +15 Lines & Helper Above `pub fn`) (`line_adding_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 259.22 | 273.34 | 245.60 | 274.91 | 14.67 | **1.00x** |
| `cargo` | 1634.05 | 1828.02 | 1618.52 | 1849.57 | 129.15 | 6.30x |
| `make` | 2295.67 | 2296.87 | 2277.47 | 2297.00 | 10.91 | 8.86x |
| `ninja` | 2366.99 | 2369.93 | 2345.37 | 2370.25 | 13.52 | 9.13x |
| `nix` | 2700.37 | 2800.48 | 2695.87 | 2811.61 | 65.56 | 10.42x |
| `iets (unix)` | 2906.21 | 2986.45 | 2902.82 | 2995.36 | 52.48 | 11.21x |
| `bazel` | 3214.27 | 3263.42 | 3172.25 | 3268.88 | 48.45 | 12.40x |
| `buck2` | 3335.08 | 3361.94 | 3219.65 | 3364.92 | 76.72 | 12.87x |
| `iets (grpc)` | 4203.80 | 4268.71 | 4110.25 | 4275.92 | 83.07 | 16.22x |

### 7. Root Public-API Cascade (Full 25-Crate Pipelined Rebuild) (`root_public_api_cascade`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 1764.54 | 1839.66 | 1680.58 | 1848.00 | 83.71 | **1.00x** |
| `make` | 2232.48 | 2271.37 | 2208.68 | 2275.69 | 33.97 | 1.27x |
| `ninja` | 2397.17 | 2406.15 | 2178.68 | 2407.15 | 129.12 | 1.36x |
| `cargo` | 2446.25 | 2471.15 | 2278.54 | 2473.91 | 105.72 | 1.39x |
| `nix` | 2704.25 | 2767.72 | 2635.61 | 2774.77 | 69.58 | 1.53x |
| `iets (unix)` | 2917.48 | 3001.19 | 2907.93 | 3010.49 | 56.66 | 1.65x |
| `buck2` | 3177.50 | 3278.27 | 3141.52 | 3289.47 | 77.15 | 1.80x |
| `bazel` | 3272.76 | 3408.97 | 3236.77 | 3424.10 | 99.41 | 1.85x |
| `iets (grpc)` | 4198.84 | 4314.73 | 4154.33 | 4327.61 | 89.99 | 2.38x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 8.76 | 9.02 | 8.11 | 9.05 | 0.48 | **1.00x** |
| `iets (grpc)` | 19.69 | 41.96 | 15.39 | 44.44 | 15.68 | 2.25x |
| `iets (unix)` | 21.88 | 65.13 | 14.98 | 69.94 | 29.94 | 2.50x |
| `nix` | 44.43 | 78.44 | 43.28 | 82.22 | 22.15 | 5.07x |
| `bazel` | 87.72 | 99.27 | 87.32 | 100.55 | 7.53 | 10.01x |
| `ninja` | 2240.04 | 2291.11 | 2206.43 | 2296.78 | 45.67 | 255.71x |
| `make` | 2251.06 | 2296.62 | 2237.11 | 2301.68 | 33.98 | 256.97x |
| `cargo` | 2498.38 | 2687.08 | 2429.94 | 2708.04 | 144.90 | 285.20x |
| `buck2` | 3095.66 | 3103.65 | 3068.95 | 3104.54 | 18.52 | 353.39x |

### 9. Compile Error Fail-Fast (`E0308` Type Mismatch in `c12`) (`compile_error_fail_fast`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 50.94 | 63.29 | 49.72 | 64.66 | 8.30 | **1.00x** |
| `make` | 52.60 | 58.76 | 49.94 | 59.45 | 4.91 | 1.03x |
| `ninja` | 53.38 | 55.68 | 49.77 | 55.93 | 3.10 | 1.05x |
| `cargo` | 57.22 | 71.31 | 54.65 | 72.88 | 9.87 | 1.12x |
| `buck2` | 61.09 | 61.21 | 57.25 | 61.22 | 2.26 | 1.20x |
| `iets (unix)` | 99.26 | 145.65 | 98.08 | 150.81 | 30.11 | 1.95x |
| `bazel` | 127.44 | 139.70 | 119.47 | 141.06 | 10.92 | 2.50x |
| `nix` | 164.68 | 181.54 | 157.39 | 183.41 | 13.42 | 3.23x |
| `iets (grpc)` | 246.16 | 323.41 | 225.05 | 331.99 | 56.64 | 4.83x |

### 10. Daemon Cold Restart -> First Warm No-Op Build (`daemon_cold_restart_warm_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 64.41 | 64.54 | 64.31 | 64.55 | 0.12 | **1.00x** |
| `bazel` | 1671.90 | 1747.25 | 1576.56 | 1755.62 | 89.59 | 25.96x |
| `buck2` | 3314.41 | 3428.40 | 3091.86 | 3441.07 | 176.78 | 51.46x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `iets (grpc)` | 54.96 | 47886.51 | 49.77 |
| `iets (unix)` | 54.96 | 44704.89 | 47.43 |
| `buck2` | 85.80 | 10572.68 | 85.80 |
| `nix` | 135.79 | 55381.47 | — |
| `ninja` | 136.16 | 84417.68 | — |
| `make` | 136.50 | 82815.27 | — |
| `cargo` | 138.10 | 61451.41 | — |
| `mantle` | 205.83 | 38304.31 | 205.83 |
| `bazel` | 643.72 | 323868.03 | 643.72 |

### Runnable Binary Verification (`arena_result=...`)

| Build System | Verified? | Details |
|---|---|---|
| `mantle` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `cargo` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `ninja` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `make` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `buck2` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `bazel` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `nix` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `iets (grpc)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |
| `iets (unix)` | PASS | cold=`3436165991715789025` restored=`3436165991715789025` |

### Notes
- **mantle_cold**: `crates=25 compiled_rmeta=24`
- **mantle_mid_cutoff**: `compiled=1/25 skipped=11`
- **mantle_root_cutoff**: `compiled=1/25 skipped=23`
- **mantle_line_adding_cutoff**: `compiled=1/25 skipped=23`
- **mantle_pub_cascade**: `compiled=24/25`
- **iets (grpc)**: `live iets build over grpc succeeded`
- **iets (unix)**: `live iets build over unix succeeded`
