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

- **Crates**: `25` | **Repeats**: `3`

### 1. Cold Build (`cold_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 2132.25 | 2132.25 | 2132.25 | 2132.25 | 0.00 | **1.00x** |
| `ninja` | 2407.13 | 2407.13 | 2407.13 | 2407.13 | 0.00 | 1.13x |
| `buck2` | 2416.00 | 2416.00 | 2416.00 | 2416.00 | 0.00 | 1.13x |
| `make` | 2464.51 | 2464.51 | 2464.51 | 2464.51 | 0.00 | 1.16x |
| `cargo` | 2616.38 | 2616.38 | 2616.38 | 2616.38 | 0.00 | 1.23x |
| `nix` | 2689.14 | 2689.14 | 2689.14 | 2689.14 | 0.00 | 1.26x |
| `iets (unix)` | 2930.33 | 2930.33 | 2930.33 | 2930.33 | 0.00 | 1.37x |
| `bazel` | 4076.85 | 4076.85 | 4076.85 | 4076.85 | 0.00 | 1.91x |
| `iets (grpc)` | 4193.79 | 4193.79 | 4193.79 | 4193.79 | 0.00 | 1.97x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 1.89 | 2.01 | 1.28 | 2.03 | 0.40 | **1.00x** |
| `make` | 4.25 | 4.60 | 3.82 | 4.64 | 0.41 | 2.25x |
| `iets (unix)` | 5.69 | 12.17 | 4.77 | 12.89 | 4.45 | 3.01x |
| `mantle` | 10.00 | 10.31 | 9.95 | 10.35 | 0.22 | 5.29x |
| `buck2` | 10.22 | 10.35 | 9.49 | 10.36 | 0.46 | 5.41x |
| `iets (grpc)` | 10.72 | 23.30 | 5.36 | 24.70 | 9.99 | 5.67x |
| `cargo` | 16.52 | 18.93 | 15.24 | 19.20 | 2.02 | 8.74x |
| `nix` | 41.77 | 78.09 | 33.97 | 82.13 | 25.85 | 22.10x |
| `bazel` | 65.97 | 68.56 | 63.61 | 68.85 | 2.63 | 34.90x |

### 3. Leaf Edit (`app_bin/src/main.rs`) (`leaf_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `make` | 76.50 | 82.60 | 74.53 | 83.28 | 4.59 | **1.00x** |
| `ninja` | 77.58 | 86.51 | 75.64 | 87.51 | 6.37 | 1.01x |
| `mantle` | 83.33 | 86.55 | 80.72 | 86.91 | 3.11 | 1.09x |
| `buck2` | 95.77 | 97.64 | 94.71 | 97.85 | 1.60 | 1.25x |
| `bazel` | 155.92 | 158.87 | 147.06 | 159.20 | 6.28 | 2.04x |
| `nix` | 193.62 | 205.84 | 187.83 | 207.20 | 9.94 | 2.53x |
| `cargo` | 303.22 | 312.68 | 303.21 | 313.73 | 6.07 | 3.96x |

### 4. Mid-Chain Private-Body Edit (`c12` — 11 Downstream Crates Cut Off) (`mid_chain_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 329.88 | 474.13 | 264.31 | 490.16 | 116.19 | **1.00x** |
| `cargo` | 847.48 | 907.29 | 770.52 | 913.93 | 71.77 | 2.57x |
| `buck2` | 1220.76 | 1268.98 | 1208.36 | 1274.34 | 35.07 | 3.70x |
| `ninja` | 1252.45 | 1420.36 | 1189.76 | 1439.02 | 129.66 | 3.80x |
| `make` | 1263.93 | 1276.73 | 1230.88 | 1278.15 | 24.25 | 3.83x |
| `bazel` | 1312.34 | 1318.62 | 1295.96 | 1319.31 | 11.99 | 3.98x |
| `nix` | 1412.83 | 1441.36 | 1398.45 | 1444.53 | 23.57 | 4.28x |

### Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 256.69 | 268.13 | 256.36 | 269.40 | 7.43 | **1.00x** |
| `cargo` | 1406.87 | 1407.12 | 1297.89 | 1407.15 | 63.00 | 5.48x |
| `make` | 2335.88 | 2895.70 | 2326.26 | 2957.90 | 361.93 | 9.10x |
| `buck2` | 2359.86 | 2386.36 | 2325.58 | 2389.31 | 31.90 | 9.19x |
| `bazel` | 2469.29 | 2526.15 | 2456.03 | 2532.47 | 40.85 | 9.62x |
| `ninja` | 2567.41 | 3414.87 | 2453.37 | 3509.03 | 579.38 | 10.00x |
| `nix` | 2664.73 | 2672.48 | 2621.68 | 2673.34 | 27.68 | 10.38x |
| `iets (unix)` | 2950.19 | 2971.29 | 2865.06 | 2973.63 | 57.13 | 11.49x |
| `iets (grpc)` | 4153.31 | 4274.72 | 4094.36 | 4288.21 | 99.38 | 16.18x |

### 6. Root Public-API Cascade (Full 25-Crate Pipelined Rebuild) (`root_public_api_cascade`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 2026.64 | 2062.46 | 1976.45 | 2066.44 | 45.10 | **1.00x** |
| `cargo` | 2081.89 | 2237.56 | 2065.28 | 2254.86 | 104.99 | 1.03x |
| `buck2` | 2313.57 | 2319.39 | 2306.39 | 2320.04 | 6.83 | 1.14x |
| `make` | 2332.17 | 2420.71 | 2325.53 | 2430.54 | 58.81 | 1.15x |
| `bazel` | 2512.65 | 2576.55 | 2490.79 | 2583.65 | 48.55 | 1.24x |
| `ninja` | 2685.10 | 2808.19 | 2529.62 | 2821.86 | 146.22 | 1.32x |
| `nix` | 2760.47 | 2764.56 | 2702.48 | 2765.02 | 34.86 | 1.36x |
| `iets (unix)` | 2887.36 | 2926.24 | 2867.10 | 2930.56 | 32.41 | 1.42x |
| `iets (grpc)` | 4165.43 | 4318.00 | 4080.52 | 4334.95 | 129.54 | 2.06x |

### Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 11.67 | 11.89 | 11.21 | 11.92 | 0.36 | **1.00x** |
| `iets (unix)` | 33.43 | 47.93 | 28.91 | 49.54 | 10.84 | 2.86x |
| `nix` | 47.39 | 89.24 | 46.44 | 93.89 | 27.12 | 4.06x |
| `iets (grpc)` | 81.82 | 84.22 | 28.46 | 84.49 | 31.60 | 7.01x |
| `cargo` | 2142.51 | 2182.69 | 2060.86 | 2187.15 | 64.05 | 183.59x |
| `make` | 2233.34 | 2448.79 | 2210.22 | 2472.73 | 145.35 | 191.37x |
| `buck2` | 2344.36 | 2368.14 | 2334.26 | 2370.78 | 18.86 | 200.89x |
| `ninja` | 2459.42 | 2550.82 | 2378.00 | 2560.97 | 91.67 | 210.75x |
| `bazel` | 2525.18 | 2561.10 | 2457.16 | 2565.09 | 54.57 | 216.38x |

### 8. Daemon Cold Restart -> First Warm No-Op Build (`daemon_cold_restart_warm_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 63.87 | 64.47 | 63.03 | 64.54 | 0.75 | **1.00x** |
| `bazel` | 1481.52 | 1481.76 | 1472.42 | 1481.79 | 5.33 | 23.20x |
| `buck2` | 2437.56 | 2444.61 | 2427.38 | 2445.39 | 9.03 | 38.16x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `iets (grpc)` | 53.23 | 33819.90 | 51.11 |
| `iets (unix)` | 53.23 | 31759.99 | 49.74 |
| `buck2` | 70.55 | 3808.79 | 70.55 |
| `nix` | 135.02 | 35706.55 | — |
| `ninja` | 135.05 | 68229.14 | — |
| `make` | 135.56 | 63884.27 | — |
| `cargo` | 136.25 | 44102.46 | — |
| `mantle` | 234.98 | 29326.73 | 234.98 |
| `bazel` | 770.54 | 97197.92 | 770.54 |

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
- **mantle_pub_cascade**: `compiled=24/25`
- **iets (grpc)**: `live iets build over grpc succeeded`
- **iets (unix)**: `live iets build over unix succeeded`
