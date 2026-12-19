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
| `mantle (daemon rpc)` | 1591.94 | 1667.19 | 1576.30 | 1675.56 | 53.37 | **1.00x** |
| `make` | 2229.91 | 2556.31 | 2225.75 | 2592.57 | 210.60 | 1.40x |
| `cargo` | 2277.71 | 2284.77 | 2223.84 | 2285.56 | 33.60 | 1.43x |
| `ninja` | 2284.38 | 2341.56 | 2270.39 | 2347.91 | 41.32 | 1.43x |
| `nix` | 2517.92 | 2573.26 | 2464.16 | 2579.41 | 57.67 | 1.58x |
| `buck2` | 2680.69 | 2757.01 | 2540.00 | 2765.49 | 113.89 | 1.68x |
| `bazel` | 2720.98 | 4046.65 | 2593.17 | 4193.94 | 889.61 | 1.71x |
| `iets (unix)` | 2947.74 | 2947.74 | 2947.74 | 2947.74 | 0.00 | 1.85x |
| `iets (grpc)` | 4012.37 | 4012.37 | 4012.37 | 4012.37 | 0.00 | 2.52x |

### 2. No-Op Incremental Build (`noop_incremental`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 0.10 | 0.51 | 0.02 | 0.55 | 0.29 | **1.00x** |
| `mantle (cli)` | 0.52 | 0.79 | 0.51 | 0.82 | 0.18 | 5.20x |
| `ninja` | 0.88 | 1.47 | 0.82 | 1.54 | 0.40 | 8.80x |
| `iets (unix)` | 2.65 | 3.43 | 2.45 | 3.52 | 0.57 | 26.50x |
| `iets (grpc)` | 3.23 | 4.22 | 3.14 | 4.33 | 0.66 | 32.30x |
| `make` | 6.42 | 6.53 | 5.31 | 6.55 | 0.68 | 64.20x |
| `buck2` | 14.24 | 16.67 | 12.28 | 16.94 | 2.34 | 142.40x |
| `cargo` | 17.95 | 20.67 | 17.64 | 20.97 | 1.84 | 179.50x |
| `nix` | 47.65 | 63.14 | 44.66 | 64.86 | 10.90 | 476.50x |
| `bazel` | 65.63 | 67.90 | 59.78 | 68.15 | 4.29 | 656.30x |

### 3. Leaf Edit (`app_bin/src/main.rs`) (`leaf_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 48.15 | 48.85 | 46.27 | 48.93 | 1.37 | **1.00x** |
| `mantle (cli)` | 54.41 | 56.02 | 53.59 | 56.20 | 1.33 | 1.13x |
| `ninja` | 76.52 | 77.80 | 74.72 | 77.95 | 1.62 | 1.59x |
| `cargo` | 103.19 | 123.79 | 101.96 | 126.07 | 13.58 | 2.14x |
| `buck2` | 109.66 | 112.41 | 105.75 | 112.71 | 3.49 | 2.28x |
| `make` | 119.24 | 125.11 | 112.52 | 125.76 | 6.62 | 2.48x |
| `bazel` | 165.96 | 170.88 | 165.52 | 171.43 | 3.29 | 3.45x |
| `nix` | 171.76 | 172.97 | 164.59 | 173.11 | 4.58 | 3.57x |

### 4. Mid-Chain Private-Body Edit (`c12` — 11 Downstream Crates Cut Off) (`mid_chain_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 141.49 | 148.27 | 137.92 | 149.03 | 5.67 | **1.00x** |
| `mantle (cli)` | 145.05 | 145.05 | 136.76 | 145.05 | 4.78 | 1.03x |
| `cargo` | 560.79 | 562.15 | 560.56 | 562.30 | 0.94 | 3.96x |
| `ninja` | 1179.10 | 1212.92 | 1175.60 | 1216.68 | 22.77 | 8.33x |
| `make` | 1293.89 | 1317.72 | 1282.58 | 1320.37 | 19.40 | 9.14x |
| `buck2` | 1316.16 | 1354.32 | 1286.30 | 1358.56 | 36.31 | 9.30x |
| `nix` | 1394.42 | 1416.62 | 1382.73 | 1419.08 | 18.56 | 9.86x |
| `bazel` | 1418.28 | 1442.69 | 1409.13 | 1445.41 | 18.87 | 10.02x |

### 5. Root Private-Body Edit (Early Cutoff) (`root_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 156.81 | 161.52 | 154.91 | 162.04 | 3.69 | **1.00x** |
| `mantle (cli)` | 173.91 | 179.11 | 164.71 | 179.68 | 7.55 | 1.11x |
| `cargo` | 1060.38 | 1072.38 | 1056.01 | 1073.72 | 9.23 | 6.76x |
| `ninja` | 2199.75 | 2343.11 | 2167.02 | 2359.04 | 102.73 | 14.03x |
| `make` | 2311.38 | 2327.40 | 2261.17 | 2329.18 | 35.27 | 14.74x |
| `buck2` | 2513.93 | 2664.43 | 2513.82 | 2681.15 | 96.58 | 16.03x |
| `nix` | 2531.37 | 2638.09 | 2445.84 | 2649.95 | 102.50 | 16.14x |
| `bazel` | 2580.19 | 2621.61 | 2524.91 | 2626.21 | 50.72 | 16.45x |
| `iets (unix)` | 2898.34 | 2920.14 | 2863.82 | 2922.56 | 29.52 | 18.48x |
| `iets (grpc)` | 3981.84 | 4035.52 | 3966.13 | 4041.48 | 39.75 | 25.39x |

### 6. Adversarial Line-Adding Private Edit (`c0`: +15 Lines & Helper Above `pub fn`) (`line_adding_private_edit`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (cli)` | 183.28 | 183.88 | 176.46 | 183.95 | 4.15 | **1.00x** |
| `mantle (daemon rpc)` | 185.53 | 191.37 | 169.63 | 192.01 | 11.52 | 1.01x |
| `cargo` | 1119.00 | 1128.35 | 1115.73 | 1129.39 | 7.13 | 6.11x |
| `ninja` | 2225.19 | 2372.12 | 2210.89 | 2388.45 | 98.65 | 12.14x |
| `buck2` | 2579.22 | 2677.01 | 2509.94 | 2687.87 | 89.69 | 14.07x |
| `nix` | 2624.07 | 2630.63 | 2567.86 | 2631.36 | 34.75 | 14.32x |
| `bazel` | 2714.49 | 2754.97 | 2660.62 | 2759.47 | 49.49 | 14.81x |
| `iets (unix)` | 2932.07 | 3003.21 | 2833.55 | 3011.12 | 88.96 | 16.00x |
| `make` | 3728.03 | 4537.39 | 2344.85 | 4627.32 | 1149.75 | 20.34x |
| `iets (grpc)` | 3956.96 | 3977.41 | 3909.55 | 3979.68 | 35.78 | 21.59x |

### 7. Root Public-API Cascade (Full 25-Crate Pipelined Rebuild) (`root_public_api_cascade`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (cli)` | 1542.97 | 1600.12 | 1537.72 | 1606.47 | 38.27 | **1.00x** |
| `mantle (daemon rpc)` | 1616.77 | 1708.66 | 1577.26 | 1718.87 | 73.07 | 1.05x |
| `cargo` | 1949.54 | 2013.45 | 1899.92 | 2020.55 | 60.63 | 1.26x |
| `ninja` | 2331.68 | 2387.06 | 2300.42 | 2393.22 | 47.22 | 1.51x |
| `buck2` | 2373.41 | 2404.91 | 2354.86 | 2408.41 | 27.20 | 1.54x |
| `bazel` | 2541.29 | 2583.75 | 2406.47 | 2588.47 | 94.45 | 1.65x |
| `nix` | 2551.18 | 2579.22 | 2542.12 | 2582.34 | 21.10 | 1.65x |
| `iets (unix)` | 2819.99 | 3008.70 | 2752.84 | 3029.66 | 144.40 | 1.83x |
| `iets (grpc)` | 4030.42 | 4076.30 | 3888.45 | 4081.39 | 99.98 | 2.61x |
| `make` | 4181.40 | 4368.41 | 4095.94 | 4389.18 | 150.82 | 2.71x |

### 8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A) (`branch_switch_ping_pong`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 3.21 | 3.41 | 3.15 | 3.43 | 0.15 | **1.00x** |
| `mantle (cli)` | 4.01 | 4.01 | 3.89 | 4.01 | 0.07 | 1.25x |
| `iets (unix)` | 7.80 | 8.09 | 7.28 | 8.12 | 0.42 | 2.43x |
| `iets (grpc)` | 18.35 | 36.38 | 16.47 | 38.38 | 12.14 | 5.72x |
| `nix` | 43.73 | 51.94 | 43.39 | 52.85 | 5.37 | 13.62x |
| `bazel` | 94.24 | 96.36 | 93.00 | 96.59 | 1.82 | 29.36x |
| `cargo` | 2123.57 | 2131.42 | 1830.12 | 2132.29 | 172.00 | 661.55x |
| `ninja` | 2303.12 | 2370.10 | 2292.34 | 2377.54 | 46.39 | 717.48x |
| `buck2` | 2362.61 | 2384.05 | 2283.86 | 2386.43 | 53.68 | 736.02x |
| `make` | 2804.91 | 3330.25 | 2308.72 | 3388.62 | 540.55 | 873.80x |

### 9. Compile Error Fail-Fast (`E0308` Type Mismatch in `c12`) (`compile_error_fail_fast`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `ninja` | 49.17 | 52.11 | 47.94 | 52.43 | 2.32 | **1.00x** |
| `mantle (cli)` | 53.12 | 57.32 | 47.94 | 57.78 | 4.93 | 1.08x |
| `cargo` | 53.34 | 53.74 | 50.27 | 53.79 | 1.92 | 1.08x |
| `mantle (daemon rpc)` | 58.34 | 58.77 | 45.75 | 58.81 | 7.41 | 1.19x |
| `buck2` | 70.80 | 75.22 | 67.78 | 75.71 | 4.01 | 1.44x |
| `iets (unix)` | 80.93 | 98.35 | 80.53 | 100.29 | 11.29 | 1.65x |
| `make` | 101.02 | 103.88 | 96.79 | 104.19 | 3.71 | 2.05x |
| `bazel` | 138.60 | 177.34 | 132.15 | 181.65 | 26.91 | 2.82x |
| `nix` | 146.57 | 151.89 | 145.83 | 152.48 | 3.65 | 2.98x |
| `iets (grpc)` | 248.45 | 303.93 | 245.56 | 310.09 | 36.45 | 5.05x |

### 10. Daemon Cold Restart -> First Warm No-Op Build (`daemon_cold_restart_warm_build`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |
|---|---:|---:|---:|---:|---:|---:|
| `mantle (daemon rpc)` | 93.96 | 95.82 | 90.54 | 96.03 | 2.77 | **1.00x** |
| `bazel` | 1531.36 | 1571.15 | 1496.20 | 1575.57 | 39.77 | 16.30x |
| `buck2` | 2381.41 | 2457.84 | 2371.14 | 2466.33 | 52.24 | 25.34x |

### Resource Telemetry (Peak RSS & Total CPU Time)

| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |
|---|---:|---:|---:|
| `mantle (daemon rpc)` | 55.53 | 39411.74 | 45.48 |
| `mantle (cli)` | 55.53 | 16.48 | — |
| `buck2` | 70.04 | 4726.01 | 70.04 |
| `iets (unix)` | 77.68 | 43578.22 | 47.59 |
| `iets (grpc)` | 90.00 | 43735.52 | 52.51 |
| `nix` | 135.95 | 51406.02 | — |
| `ninja` | 137.77 | 83415.81 | — |
| `make` | 138.45 | 106556.29 | — |
| `cargo` | 141.38 | 60639.62 | — |
| `bazel` | 697.34 | 97047.45 | 697.34 |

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
