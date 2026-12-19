# Mantle Exhaustive Multi-Topology Rust Build System Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Suite**: `scale250`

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

## Suite: `scale250` — Massive-Scale 250-Crate Multi-Binary Monorepo (crate_00 -> [48,48,48,50,50] -> app_0..app_4)

- **Crates**: `250` | **Repeats**: `3`

### 1. Cold Build (`cold_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 298.47 | 298.47 | 298.47 | 298.47 | 0.00 | **1.00x** |
| `make` | 337.05 | 337.05 | 337.05 | 337.05 | 0.00 | 1.13x |
| `buck2` | 463.80 | 463.80 | 463.80 | 463.80 | 0.00 | 1.55x |
| `mantle` | 538.92 | 538.92 | 538.92 | 538.92 | 0.00 | 1.81x |
| `cargo` | 1164.29 | 1164.29 | 1164.29 | 1164.29 | 0.00 | 3.90x |
| `nix` | 1441.88 | 1441.88 | 1441.88 | 1441.88 | 0.00 | 4.83x |
| `bazel` | 2205.76 | 2205.76 | 2205.76 | 2205.76 | 0.00 | 7.39x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 2.40 | 2.84 | 2.17 | 2.88 | 0.37 | **1.00x** |
| `mantle` | 10.86 | 11.03 | 10.65 | 11.05 | 0.20 | 4.53x |
| `buck2` | 12.97 | 14.45 | 12.36 | 14.61 | 1.16 | 5.40x |
| `make` | 23.63 | 24.25 | 23.37 | 24.32 | 0.49 | 9.85x |
| `cargo` | 64.51 | 65.36 | 60.16 | 65.46 | 2.82 | 26.88x |
| `bazel` | 82.23 | 89.57 | 78.95 | 90.39 | 5.89 | 34.26x |
| `nix` | 152.53 | 175.37 | 123.49 | 177.91 | 27.23 | 63.55x |

### 3. Touch Only (mtime Changed, Content Identical) (`touch_mtime_only`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 10.66 | 12.74 | 9.77 | 12.98 | 1.66 | **1.00x** |
| `buck2` | 11.68 | 11.91 | 11.59 | 11.94 | 0.18 | 1.10x |
| `bazel` | 80.15 | 85.83 | 79.60 | 86.47 | 3.82 | 7.52x |
| `nix` | 119.87 | 141.51 | 116.58 | 143.92 | 14.93 | 11.24x |
| `ninja` | 281.76 | 293.19 | 276.07 | 294.46 | 9.41 | 26.43x |
| `make` | 321.36 | 332.63 | 307.87 | 333.88 | 13.01 | 30.15x |
| `cargo` | 1057.91 | 1277.85 | 761.72 | 1302.28 | 270.70 | 99.24x |

### Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 112.98 | 141.63 | 107.22 | 144.81 | 20.25 | **1.00x** |
| `ninja` | 317.15 | 320.64 | 310.88 | 321.03 | 5.12 | 2.81x |
| `make` | 320.13 | 323.14 | 312.10 | 323.48 | 5.85 | 2.83x |
| `buck2` | 380.89 | 382.18 | 372.33 | 382.32 | 5.40 | 3.37x |
| `bazel` | 445.07 | 456.69 | 444.66 | 457.98 | 7.57 | 3.94x |
| `cargo` | 1030.52 | 1164.01 | 709.95 | 1178.84 | 239.66 | 9.12x |
| `nix` | 1351.49 | 1416.55 | 1318.89 | 1423.78 | 53.68 | 11.96x |

### 5. Leaf Binary Edit (`app_0/src/main.rs`) (`leaf_bin_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 62.12 | 63.04 | 60.27 | 63.15 | 1.46 | **1.00x** |
| `make` | 65.73 | 71.60 | 55.96 | 72.25 | 8.20 | 1.06x |
| `mantle` | 72.17 | 73.65 | 71.16 | 73.82 | 1.34 | 1.16x |
| `buck2` | 83.79 | 89.96 | 81.22 | 90.65 | 4.87 | 1.35x |
| `bazel` | 131.22 | 135.28 | 127.69 | 135.73 | 4.03 | 2.11x |
| `nix` | 289.03 | 299.04 | 275.39 | 300.15 | 12.40 | 4.65x |
| `cargo` | 322.02 | 475.55 | 301.98 | 492.61 | 104.75 | 5.18x |

### Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 15.56 | 15.57 | 15.11 | 15.57 | 0.26 | **1.00x** |
| `nix` | 153.67 | 174.20 | 148.39 | 176.48 | 14.93 | 9.88x |
| `make` | 333.58 | 338.63 | 318.41 | 339.19 | 10.75 | 21.44x |
| `ninja` | 336.39 | 351.67 | 328.87 | 353.37 | 12.55 | 21.62x |
| `buck2` | 373.59 | 499.44 | 365.23 | 513.43 | 83.25 | 24.01x |
| `bazel` | 453.82 | 526.58 | 446.41 | 534.67 | 48.96 | 29.17x |
| `cargo` | 909.26 | 920.33 | 893.63 | 921.56 | 14.00 | 58.44x |

### 7. Reverse-Dependency Query (`rdeps`) (`rdeps_query`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon)` | 3.01 | 4.47 | 2.76 | 4.64 | 1.02 | **1.00x** |
| `mantle (cli)` | 6.41 | 7.19 | 6.24 | 7.27 | 0.56 | 2.13x |
| `buck2` | 12.18 | 27.74 | 11.87 | 29.47 | 10.07 | 4.05x |
| `iets (eval-jobs)` | 34.01 | 46.09 | 23.10 | 47.43 | 12.18 | 11.30x |
| `cargo (metadata)` | 35.68 | 36.84 | 34.50 | 36.97 | 1.24 | 11.85x |
| `nix (referrers)` | 50.57 | 57.26 | 22.59 | 58.01 | 18.68 | 16.80x |
| `bazel` | 52.87 | 1233.48 | 49.71 | 1364.66 | 758.27 | 17.56x |

### 8. Cached Test Re-Run (`cached_test_rerun`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 4.91 | 5.02 | 4.41 | 5.03 | 0.33 | **1.00x** |
| `nix` | 71.52 | 84.93 | 63.42 | 86.42 | 11.67 | 14.57x |
| `bazel` | 72.30 | 82.47 | 71.22 | 83.60 | 6.86 | 14.73x |
| `cargo` | 3289.05 | 3406.11 | 2970.95 | 3419.12 | 230.57 | 669.87x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `iets (eval-jobs)` | 53.98 | 341.47 | — |
| `make` | 78.73 | 87708.50 | — |
| `nix` | 79.29 | 42753.61 | — |
| `ninja` | 79.30 | 88830.07 | — |
| `cargo` | 88.59 | 128943.58 | — |
| `buck2` | 153.04 | 7539.01 | 153.04 |
| `mantle` | 158.93 | 25630.34 | 158.93 |
| `bazel` | 995.81 | 103129.70 | 995.81 |

### Runnable Binary Verification (`arena_result=...`)

| Build System | Verified? | Details |
|---|---|---|
| `mantle` | PASS | 5/5 binaries verified & restored |
| `cargo` | PASS | 5/5 binaries verified & restored |
| `ninja` | PASS | 5/5 binaries verified & restored |
| `make` | PASS | 5/5 binaries verified & restored |
| `buck2` | PASS | 5/5 binaries verified & restored |
| `bazel` | PASS | 5/5 binaries verified & restored |
| `nix` | PASS | 5/5 binaries verified & restored |

### Notes
- **mantle_cold**: `crates=250 compiled_rmeta=245`
- **mantle_early_cutoff**: `compiled=1/250 skipped=244`
