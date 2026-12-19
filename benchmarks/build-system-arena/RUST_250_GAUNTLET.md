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

- **Crates**: `250` | **Repeats**: `3` | **Cold Repeats**: `2`

### 1. Cold Build (`cold_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 291.15 | 292.11 | 290.09 | 292.22 | 1.51 | **1.00x** |
| `make` | 355.32 | 355.59 | 355.02 | 355.62 | 0.42 | 1.22x |
| `mantle` | 443.65 | 449.37 | 437.30 | 450.00 | 8.98 | 1.52x |
| `buck2` | 836.32 | 853.79 | 816.91 | 855.73 | 27.45 | 2.87x |
| `cargo` | 971.45 | 1012.52 | 925.81 | 1017.09 | 64.54 | 3.34x |
| `nix` | 1525.29 | 1666.96 | 1367.88 | 1682.70 | 222.61 | 5.24x |
| `bazel` | 1644.44 | 2807.85 | 351.76 | 2937.12 | 1828.13 | 5.65x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.07 | 0.17 | 0.06 | 0.18 | 0.07 | **1.00x** |
| `ninja` | 2.47 | 2.49 | 2.39 | 2.50 | 0.06 | 35.29x |
| `buck2` | 14.44 | 18.75 | 13.71 | 19.22 | 2.99 | 206.29x |
| `make` | 23.43 | 25.72 | 22.91 | 25.97 | 1.64 | 334.71x |
| `cargo` | 65.27 | 67.82 | 65.12 | 68.10 | 1.68 | 932.43x |
| `bazel` | 82.71 | 97.50 | 76.23 | 99.14 | 11.81 | 1181.57x |
| `nix` | 118.31 | 136.07 | 111.87 | 138.04 | 13.63 | 1690.14x |

### 3. Touch Only (mtime Changed, Content Identical) (`touch_mtime_only`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.06 | 0.07 | 0.05 | 0.07 | 0.01 | **1.00x** |
| `buck2` | 14.60 | 16.53 | 13.80 | 16.75 | 1.52 | 243.33x |
| `bazel` | 88.06 | 88.33 | 80.86 | 88.36 | 4.25 | 1467.67x |
| `nix` | 122.15 | 122.77 | 115.71 | 122.84 | 3.93 | 2035.83x |
| `ninja` | 314.22 | 337.39 | 303.97 | 339.97 | 18.55 | 5237.00x |
| `make` | 355.13 | 379.25 | 336.50 | 381.93 | 22.84 | 5918.83x |
| `cargo` | 760.34 | 790.49 | 686.14 | 793.84 | 55.11 | 12672.33x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 103.34 | 107.36 | 100.49 | 107.81 | 3.69 | **1.00x** |
| `ninja` | 349.52 | 354.41 | 336.50 | 354.95 | 9.48 | 3.38x |
| `make` | 350.62 | 357.00 | 343.22 | 357.71 | 7.24 | 3.39x |
| `cargo` | 749.37 | 764.58 | 714.90 | 766.27 | 26.18 | 7.25x |
| `buck2` | 777.44 | 784.55 | 764.15 | 785.34 | 10.71 | 7.52x |
| `bazel` | 1147.27 | 1149.96 | 1071.51 | 1150.26 | 44.63 | 11.10x |
| `nix` | 1384.23 | 1387.55 | 1357.03 | 1387.92 | 16.87 | 13.39x |

### 5. Leaf Binary Edit (`app_0/src/main.rs`) (`leaf_bin_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 62.37 | 64.80 | 61.47 | 65.07 | 1.87 | **1.00x** |
| `make` | 62.40 | 63.31 | 62.13 | 63.41 | 0.68 | 1.00x |
| `mantle` | 69.31 | 71.68 | 69.20 | 71.95 | 1.56 | 1.11x |
| `buck2` | 91.26 | 102.89 | 91.09 | 104.19 | 7.51 | 1.46x |
| `bazel` | 150.89 | 157.74 | 143.50 | 158.50 | 7.50 | 2.42x |
| `cargo` | 248.62 | 276.77 | 236.40 | 279.90 | 22.44 | 3.99x |
| `nix` | 267.70 | 291.53 | 258.78 | 294.18 | 18.41 | 4.29x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 16.07 | 16.24 | 15.89 | 16.26 | 0.18 | **1.00x** |
| `bazel` | 98.80 | 323.38 | 87.58 | 348.33 | 147.41 | 6.15x |
| `nix` | 149.71 | 167.77 | 136.67 | 169.77 | 16.67 | 9.32x |
| `make` | 346.30 | 350.26 | 343.42 | 350.70 | 3.67 | 21.55x |
| `ninja` | 352.38 | 360.45 | 346.67 | 361.35 | 7.40 | 21.93x |
| `cargo` | 799.79 | 848.54 | 724.52 | 853.96 | 65.01 | 49.77x |
| `buck2` | 800.65 | 823.84 | 799.93 | 826.41 | 15.08 | 49.82x |

### 7. Reverse-Dependency Query (`rdeps`) (`rdeps_query`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon)` | 2.59 | 4.40 | 2.55 | 4.60 | 1.17 | **1.00x** |
| `mantle (cli)` | 6.53 | 7.91 | 6.23 | 8.07 | 0.98 | 2.52x |
| `buck2` | 15.03 | 28.87 | 13.18 | 30.40 | 9.46 | 5.80x |
| `nix (referrers)` | 22.11 | 55.11 | 20.78 | 58.78 | 21.56 | 8.54x |
| `iets (eval-jobs)` | 28.94 | 33.23 | 26.58 | 33.70 | 3.63 | 11.17x |
| `cargo (metadata)` | 36.14 | 38.01 | 34.04 | 38.22 | 2.09 | 13.95x |
| `bazel` | 50.30 | 1167.18 | 46.81 | 1291.28 | 717.49 | 19.42x |

### 8. Cached Test Re-Run (`cached_test_rerun`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle` | 5.86 | 6.54 | 5.43 | 6.61 | 0.60 | **1.00x** |
| `bazel` | 63.81 | 78.95 | 61.39 | 80.63 | 10.48 | 10.89x |
| `nix` | 67.14 | 68.59 | 50.07 | 68.75 | 10.35 | 11.46x |
| `cargo` | 2976.95 | 3193.75 | 2873.78 | 3217.84 | 176.56 | 508.01x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `iets (eval-jobs)` | 54.96 | 296.67 | — |
| `ninja` | 80.04 | 99430.32 | — |
| `nix` | 80.19 | 50914.12 | — |
| `make` | 80.59 | 100185.64 | — |
| `cargo` | 89.68 | 146649.58 | — |
| `mantle` | 147.41 | 28306.25 | 147.41 |
| `buck2` | 204.13 | 17152.45 | 204.13 |
| `bazel` | 1447.26 | 143675.05 | 1447.26 |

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
