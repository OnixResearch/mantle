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
| `make` | 278.73 | 281.26 | 275.93 | 281.54 | 3.97 | **1.00x** |
| `ninja` | 287.20 | 295.71 | 277.74 | 296.65 | 13.37 | 1.03x |
| `mantle (daemon rpc)` | 296.35 | 303.69 | 288.20 | 304.50 | 11.53 | 1.06x |
| `buck2` | 480.06 | 496.73 | 461.54 | 498.59 | 26.19 | 1.72x |
| `cargo` | 729.48 | 824.78 | 623.58 | 835.37 | 149.76 | 2.62x |
| `nix` | 1534.48 | 1749.64 | 1295.41 | 1773.54 | 338.09 | 5.51x |
| `bazel` | 1725.67 | 2476.42 | 891.50 | 2559.84 | 1179.69 | 6.19x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.05 | 0.15 | 0.04 | 0.16 | 0.06 | **1.00x** |
| `mantle (cli)` | 0.64 | 0.86 | 0.62 | 0.89 | 0.15 | 12.80x |
| `ninja` | 2.23 | 2.46 | 1.91 | 2.48 | 0.29 | 44.60x |
| `buck2` | 15.76 | 16.23 | 14.75 | 16.28 | 0.78 | 315.20x |
| `make` | 24.97 | 25.57 | 23.87 | 25.64 | 0.89 | 499.40x |
| `cargo` | 68.37 | 68.67 | 67.93 | 68.71 | 0.39 | 1367.40x |
| `bazel` | 82.07 | 95.46 | 81.15 | 96.95 | 8.87 | 1641.40x |
| `nix` | 119.69 | 138.28 | 108.50 | 140.34 | 16.15 | 2393.80x |

### 3. Touch Only (mtime Changed, Content Identical) (`touch_mtime_only`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.05 | 0.09 | 0.04 | 0.09 | 0.03 | **1.00x** |
| `mantle (cli)` | 0.72 | 0.80 | 0.59 | 0.81 | 0.11 | 14.40x |
| `buck2` | 14.98 | 15.88 | 13.65 | 15.98 | 1.17 | 299.60x |
| `bazel` | 81.49 | 94.51 | 78.05 | 95.96 | 9.50 | 1629.80x |
| `nix` | 120.05 | 135.88 | 99.02 | 137.64 | 19.34 | 2401.00x |
| `make` | 273.62 | 274.70 | 261.66 | 274.82 | 7.27 | 5472.40x |
| `ninja` | 282.95 | 295.18 | 279.76 | 296.53 | 8.91 | 5659.00x |
| `cargo` | 627.39 | 640.40 | 604.50 | 641.85 | 18.83 | 12547.80x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 62.45 | 63.31 | 62.19 | 63.41 | 0.64 | **1.00x** |
| `mantle (cli)` | 64.92 | 65.17 | 64.64 | 65.20 | 0.28 | 1.04x |
| `ninja` | 289.60 | 299.45 | 279.02 | 300.55 | 10.76 | 4.64x |
| `make` | 293.81 | 295.27 | 284.25 | 295.44 | 6.04 | 4.70x |
| `buck2` | 366.55 | 388.96 | 363.27 | 391.45 | 15.41 | 5.87x |
| `bazel` | 511.43 | 559.54 | 502.57 | 564.89 | 33.72 | 8.19x |
| `cargo` | 634.15 | 647.13 | 602.96 | 648.57 | 23.31 | 10.15x |
| `nix` | 2475.86 | 2855.03 | 1457.29 | 2897.16 | 740.29 | 39.65x |

### 5. Leaf Binary Edit (`app_0/src/main.rs`) (`leaf_bin_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 42.06 | 42.91 | 41.69 | 43.00 | 0.67 | **1.00x** |
| `mantle (cli)` | 43.90 | 44.46 | 42.10 | 44.52 | 1.26 | 1.04x |
| `ninja` | 58.97 | 59.70 | 56.00 | 59.78 | 1.99 | 1.40x |
| `make` | 64.28 | 67.49 | 59.79 | 67.84 | 4.03 | 1.53x |
| `buck2` | 85.92 | 102.51 | 84.85 | 104.36 | 10.96 | 2.04x |
| `bazel` | 152.62 | 152.84 | 143.96 | 152.87 | 5.07 | 3.63x |
| `cargo` | 167.87 | 168.20 | 164.57 | 168.24 | 2.02 | 3.99x |
| `nix` | 280.96 | 284.17 | 274.24 | 284.53 | 5.23 | 6.68x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 9.56 | 10.17 | 9.01 | 10.24 | 0.61 | **1.00x** |
| `mantle (cli)` | 9.59 | 9.86 | 9.53 | 9.89 | 0.19 | 1.00x |
| `bazel` | 94.39 | 106.51 | 93.87 | 107.85 | 7.93 | 9.87x |
| `nix` | 154.33 | 157.25 | 141.78 | 157.58 | 8.34 | 16.14x |
| `ninja` | 289.21 | 296.31 | 288.61 | 297.10 | 4.74 | 30.25x |
| `buck2` | 342.73 | 395.70 | 329.31 | 401.59 | 38.44 | 35.85x |
| `make` | 360.58 | 379.56 | 327.79 | 381.67 | 27.15 | 37.72x |
| `cargo` | 655.76 | 733.41 | 650.01 | 742.03 | 51.55 | 68.59x |

### 7. Reverse-Dependency Query (`rdeps`) (`rdeps_query`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 2.82 | 5.31 | 2.73 | 5.59 | 1.63 | **1.00x** |
| `mantle (cli)` | 7.96 | 9.16 | 6.80 | 9.29 | 1.25 | 2.82x |
| `buck2` | 12.75 | 13.65 | 11.28 | 13.75 | 1.24 | 4.52x |
| `iets (eval-jobs)` | 31.61 | 36.22 | 29.41 | 36.73 | 3.76 | 11.21x |
| `nix (referrers)` | 33.03 | 58.95 | 24.68 | 61.83 | 19.49 | 11.71x |
| `cargo (metadata)` | 40.21 | 40.76 | 39.59 | 40.82 | 0.62 | 14.26x |
| `bazel` | 57.82 | 1290.58 | 54.83 | 1427.56 | 791.68 | 20.50x |

### 8. Cached Test Re-Run (`cached_test_rerun`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (cli)` | 5.56 | 6.80 | 5.47 | 6.94 | 0.82 | **1.00x** |
| `nix` | 69.82 | 72.04 | 65.11 | 72.29 | 3.65 | 12.56x |
| `bazel` | 101.35 | 123.09 | 91.05 | 125.51 | 17.68 | 18.23x |
| `cargo` | 3179.18 | 3192.49 | 3059.73 | 3193.97 | 73.61 | 571.79x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `mantle (daemon rpc)` | 41.28 | 17490.00 | 41.28 |
| `mantle (cli)` | 54.91 | 60.02 | — |
| `iets (eval-jobs)` | 54.91 | 370.75 | — |
| `nix` | 79.44 | 50708.24 | — |
| `ninja` | 80.32 | 82334.28 | — |
| `make` | 80.47 | 79226.58 | — |
| `cargo` | 89.19 | 121428.99 | — |
| `buck2` | 153.62 | 7688.24 | 153.62 |
| `bazel` | 984.17 | 84486.93 | 984.17 |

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
