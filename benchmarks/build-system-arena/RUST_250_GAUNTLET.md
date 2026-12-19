# Mantle Exhaustive Multi-Topology Rust Build System Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Suite**: `scale250`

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

## Suite: `scale250` — Massive-Scale 250-Crate Multi-Binary Monorepo (crate_00 -> [48,48,48,50,50] -> app_0..app_4)

- **Crates**: `250` | **Repeats**: `3` | **Cold Repeats**: `2`

### 1. Cold Build (`cold_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 309.64 | 317.12 | 301.33 | 317.95 | 11.75 | **1.00x** |
| `make` | 334.19 | 337.52 | 330.49 | 337.89 | 5.24 | 1.08x |
| `mantle (daemon rpc)` | 429.84 | 435.82 | 423.19 | 436.48 | 9.40 | 1.39x |
| `buck2` | 491.88 | 537.63 | 441.04 | 542.72 | 71.90 | 1.59x |
| `cargo` | 750.76 | 832.33 | 660.13 | 841.40 | 128.18 | 2.42x |
| `bazel` | 1701.57 | 2430.84 | 891.26 | 2511.87 | 1145.94 | 5.50x |
| `nix` | 1776.22 | 1925.63 | 1610.20 | 1942.24 | 234.78 | 5.74x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.13 | 0.24 | 0.08 | 0.25 | 0.09 | **1.00x** |
| `ninja` | 2.68 | 2.72 | 2.56 | 2.72 | 0.08 | 20.62x |
| `mantle (cli)` | 5.28 | 5.47 | 4.79 | 5.49 | 0.36 | 40.62x |
| `buck2` | 11.84 | 13.27 | 11.19 | 13.43 | 1.15 | 91.08x |
| `make` | 25.13 | 27.02 | 22.87 | 27.23 | 2.18 | 193.31x |
| `cargo` | 66.94 | 67.58 | 60.21 | 67.65 | 4.10 | 514.92x |
| `bazel` | 78.97 | 95.43 | 73.43 | 97.26 | 12.47 | 607.46x |
| `nix` | 118.43 | 162.42 | 112.71 | 167.31 | 30.01 | 911.00x |

### 3. Touch Only (mtime Changed, Content Identical) (`touch_mtime_only`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.07 | 0.11 | 0.07 | 0.12 | 0.03 | **1.00x** |
| `mantle (cli)` | 4.96 | 5.16 | 4.42 | 5.19 | 0.39 | 70.86x |
| `buck2` | 12.79 | 13.83 | 12.39 | 13.95 | 0.81 | 182.71x |
| `bazel` | 80.66 | 82.61 | 79.97 | 82.82 | 1.49 | 1152.29x |
| `nix` | 107.31 | 140.22 | 98.77 | 143.87 | 23.96 | 1533.00x |
| `ninja` | 322.10 | 337.50 | 310.56 | 339.21 | 14.42 | 4601.43x |
| `make` | 324.06 | 335.62 | 318.87 | 336.90 | 9.28 | 4629.43x |
| `cargo` | 514.48 | 852.33 | 478.16 | 889.87 | 227.94 | 7349.71x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 104.88 | 106.09 | 104.04 | 106.22 | 1.10 | **1.00x** |
| `mantle (cli)` | 107.60 | 112.39 | 107.28 | 112.92 | 3.17 | 1.03x |
| `make` | 325.88 | 335.23 | 324.82 | 336.27 | 6.33 | 3.11x |
| `ninja` | 345.45 | 360.61 | 338.46 | 362.30 | 12.25 | 3.29x |
| `buck2` | 386.70 | 401.58 | 368.42 | 403.23 | 17.41 | 3.69x |
| `cargo` | 550.56 | 669.42 | 544.62 | 682.62 | 78.02 | 5.25x |
| `bazel` | 571.58 | 587.13 | 565.56 | 588.85 | 12.09 | 5.45x |
| `nix` | 1529.50 | 1662.87 | 1414.32 | 1677.69 | 132.03 | 14.58x |

### 5. Leaf Binary Edit (`app_0/src/main.rs`) (`leaf_bin_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 64.75 | 69.28 | 63.63 | 69.79 | 3.28 | **1.00x** |
| `make` | 68.35 | 69.11 | 63.50 | 69.19 | 3.07 | 1.06x |
| `mantle (daemon rpc)` | 70.50 | 71.70 | 70.18 | 71.84 | 0.88 | 1.09x |
| `mantle (cli)` | 75.22 | 75.93 | 74.19 | 76.01 | 0.91 | 1.16x |
| `buck2` | 89.09 | 96.32 | 88.29 | 97.12 | 4.89 | 1.38x |
| `cargo` | 138.36 | 146.14 | 136.48 | 147.01 | 5.61 | 2.14x |
| `bazel` | 167.52 | 920.78 | 159.67 | 1004.47 | 485.50 | 2.59x |
| `nix` | 280.76 | 281.26 | 265.85 | 281.32 | 8.77 | 4.34x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 15.29 | 15.45 | 15.21 | 15.47 | 0.13 | **1.00x** |
| `mantle (cli)` | 20.11 | 20.38 | 19.96 | 20.41 | 0.23 | 1.32x |
| `bazel` | 101.14 | 108.57 | 98.55 | 109.39 | 5.66 | 6.61x |
| `nix` | 150.50 | 170.58 | 124.76 | 172.81 | 24.04 | 9.84x |
| `make` | 328.37 | 333.91 | 324.86 | 334.53 | 4.89 | 21.48x |
| `ninja` | 358.71 | 372.48 | 332.16 | 374.00 | 21.17 | 23.46x |
| `buck2` | 390.00 | 411.00 | 383.92 | 413.33 | 15.52 | 25.51x |
| `cargo` | 537.06 | 544.91 | 525.10 | 545.78 | 10.38 | 35.12x |

### 7. Reverse-Dependency Query (`rdeps`) (`rdeps_query`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 2.53 | 4.26 | 2.44 | 4.45 | 1.14 | **1.00x** |
| `mantle (cli)` | 6.34 | 6.90 | 6.14 | 6.96 | 0.42 | 2.51x |
| `buck2` | 14.04 | 22.22 | 12.57 | 23.13 | 5.72 | 5.55x |
| `nix (referrers)` | 24.70 | 76.68 | 21.44 | 82.45 | 34.32 | 9.76x |
| `iets (eval-jobs)` | 33.47 | 56.75 | 21.85 | 59.34 | 19.19 | 13.23x |
| `cargo (metadata)` | 37.63 | 39.72 | 36.33 | 39.95 | 1.83 | 14.87x |
| `bazel` | 57.83 | 1296.31 | 53.42 | 1433.92 | 795.76 | 22.86x |

### 8. Cached Test Re-Run (`cached_test_rerun`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (cli)` | 5.74 | 5.74 | 4.98 | 5.75 | 0.44 | **1.00x** |
| `bazel` | 74.05 | 84.34 | 64.76 | 85.48 | 10.38 | 12.90x |
| `nix` | 79.02 | 92.38 | 69.78 | 93.87 | 12.15 | 13.77x |
| `cargo` | 3270.68 | 3273.77 | 3130.98 | 3274.12 | 81.67 | 569.80x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `mantle (cli)` | 54.76 | 132.11 | — |
| `iets (eval-jobs)` | 54.76 | 374.40 | — |
| `nix` | 79.26 | 55419.01 | — |
| `ninja` | 79.94 | 95241.63 | — |
| `make` | 80.07 | 89920.09 | — |
| `cargo` | 88.50 | 126648.62 | — |
| `buck2` | 153.20 | 7899.07 | 153.20 |
| `mantle (daemon rpc)` | 159.72 | 30410.00 | 159.72 |
| `bazel` | 1367.35 | 89819.27 | 1367.35 |

### Runnable Binary Verification (`arena_result=...`)

| Build System | Verified? | Details |
|---|---|---|
| `mantle (daemon rpc)` | PASS | 5/5 binaries verified & restored |
| `mantle (cli)` | PASS | 5/5 binaries verified & restored |
| `cargo` | PASS | 5/5 binaries verified & restored |
| `ninja` | PASS | 5/5 binaries verified & restored |
| `make` | PASS | 5/5 binaries verified & restored |
| `buck2` | PASS | 5/5 binaries verified & restored |
| `bazel` | PASS | 5/5 binaries verified & restored |
| `nix` | PASS | 5/5 binaries verified & restored |

### Notes
- **buck2_bazel_rules**: `Buck2 & Bazel run clean single-stage Starlark `rustc --emit=link` (direct argv, default parallel codegen, no shell wrapper or `ar rcs` handicap — fastest for `rustc 1.97.1` without Buck2 Prelude's custom linker pipeline); Bazel has `--disk_cache` enabled for local CAS branch-switch parity (wiped before each cold_build repeat).`
- **mantle_cold**: `crates=250 compiled_rmeta=245`
- **mantle_early_cutoff**: `compiled=1/250 skipped=244`
