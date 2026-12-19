# Heavy C++20 STL-Template 20-Target `.so` ABI Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Graph**: `libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app` (`20` targets, `g++ -std=c++20 -O2 -fPIC -shared`)
- **Repeats**: `3` per warm scenario (100% offline)

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **g++**: `g++ (GCC) 16.2.0`
- **make**: `GNU Make 4.4.1`
- **ninja**: `1.13.2`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`
- **nix**: `nix (Nix) 2.36.0`

## 1. Cold Build (20 Heavy C++20 STL `.so` Targets + `cpp_app`)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 1635.47 | 1635.47 | 1635.47 | 1635.47 | 0.00 | 53.8 | 0.7 | **1.00x** |
| `make` | 2725.64 | 2725.64 | 2725.64 | 2725.64 | 0.00 | 116.0 | 11501.9 | 1.67x |
| `nix` | 2805.53 | 2805.53 | 2805.53 | 2805.53 | 0.00 | 115.8 | 11238.3 | 1.72x |
| `ninja` | 2845.59 | 2845.59 | 2845.59 | 2845.59 | 0.00 | 116.2 | 11743.0 | 1.74x |
| `buck2` | 4023.27 | 4023.27 | 4023.27 | 4023.27 | 0.00 | 53.8 | 50.6 | 2.46x |
| `bazel` | 4494.32 | 4494.32 | 4494.32 | 4494.32 | 0.00 | 388.0 | 297.1 | 2.75x |

## 2. No-Op Incremental Build

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 0.76 | 0.78 | 0.53 | 0.78 | 0.14 | 53.8 | 0.5 | **1.00x** |
| `ninja` | 1.40 | 1.62 | 0.84 | 1.62 | 0.40 | 53.8 | 1.3 | 1.84x |
| `make` | 2.20 | 2.43 | 2.11 | 2.43 | 0.17 | 53.8 | 2.1 | 2.89x |
| `buck2` | 10.11 | 12.03 | 9.89 | 12.03 | 1.18 | 53.8 | 9.8 | 13.30x |
| `nix` | 16.47 | 17.58 | 15.47 | 17.58 | 1.05 | 53.8 | 16.9 | 21.67x |
| `bazel` | 66.88 | 71.03 | 63.09 | 71.03 | 3.97 | 416.9 | 23.0 | 88.00x |

## 3. Private `.cpp` Edit + New `static` Helper (`STT_FUNC` Size Changes, `.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 297.64 | 299.91 | 297.15 | 299.91 | 1.47 | 53.8 | 0.8 | **1.00x** |
| `bazel` | 2817.31 | 2880.68 | 2811.13 | 2880.68 | 38.50 | 505.2 | 23.7 | 9.47x |
| `ninja` | 2820.62 | 2910.94 | 2804.06 | 2910.94 | 57.53 | 116.1 | 11487.1 | 9.48x |
| `make` | 2858.74 | 2916.07 | 2821.59 | 2916.07 | 47.60 | 116.2 | 11546.6 | 9.60x |
| `buck2` | 3015.90 | 3052.37 | 2841.80 | 3052.37 | 112.53 | 54.2 | 24.2 | 10.13x |
| `nix` | 3106.13 | 3530.54 | 3103.15 | 3530.54 | 245.90 | 116.0 | 11723.6 | 10.44x |

## 4. Header Comment-Only Edit in `core.hpp` (`.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 1.74 | 1.74 | 1.65 | 1.74 | 0.05 | 53.8 | 0.6 | **1.00x** |
| `buck2` | 1147.94 | 1159.19 | 1126.57 | 1159.19 | 16.57 | 57.1 | 16.5 | 659.74x |
| `bazel` | 1179.27 | 1228.52 | 1115.36 | 1228.52 | 56.74 | 569.5 | 24.3 | 677.74x |
| `ninja` | 2727.74 | 3427.43 | 2680.89 | 3427.43 | 418.15 | 116.1 | 11085.8 | 1567.67x |
| `make` | 2763.16 | 2780.59 | 2749.36 | 2780.59 | 15.65 | 116.2 | 11242.5 | 1588.02x |
| `nix` | 3198.79 | 3217.79 | 3066.76 | 3217.79 | 82.26 | 115.7 | 11987.5 | 1838.39x |

## 5. Breaking ABI Edit (Branch B Adds `core_extra_v2` + `l1_0` Calls It)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 411.38 | 737.10 | 379.65 | 737.10 | 197.85 | 53.8 | 0.6 | **1.00x** |
| `make` | 2790.50 | 2879.96 | 2789.26 | 2879.96 | 52.01 | 118.9 | 11276.6 | 6.78x |
| `buck2` | 2827.56 | 2920.84 | 2799.94 | 2920.84 | 63.36 | 60.6 | 22.5 | 6.87x |
| `bazel` | 2882.41 | 2907.15 | 2848.32 | 2907.15 | 29.54 | 654.2 | 25.7 | 7.01x |
| `nix` | 2963.75 | 3045.58 | 2914.50 | 3045.58 | 66.21 | 118.7 | 11506.6 | 7.20x |
| `ninja` | 5419.05 | 5475.54 | 4956.46 | 5475.54 | 284.79 | 119.4 | 21274.9 | 13.17x |

## 6. Branch Switch Ping-Pong (Branch B -> Branch A Restoration)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 2.06 | 2.13 | 1.95 | 2.13 | 0.09 | 53.8 | 0.7 | **1.00x** |
| `nix` | 23.11 | 24.54 | 22.13 | 24.54 | 1.21 | 53.8 | 23.2 | 11.22x |
| `bazel` | 69.05 | 78.90 | 63.47 | 78.90 | 7.81 | 771.0 | 24.9 | 33.52x |
| `buck2` | 2717.62 | 2728.77 | 2715.68 | 2728.77 | 7.06 | 64.0 | 23.8 | 1319.23x |
| `make` | 2732.95 | 2739.45 | 2730.77 | 2739.45 | 4.52 | 116.2 | 11276.7 | 1326.67x |
| `ninja` | 3567.71 | 4052.88 | 3394.26 | 4052.88 | 341.38 | 116.1 | 14223.7 | 1731.90x |

## End-to-End Runtime `cpp_app` Verification

| Build System | Branch A Cold | Private Edit | Header Comment | Branch B ABI | Branch A Restored | Verified? |
|---|---:|---:|---:|---:|---:|---|
| `mantle` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |
| `make` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |
| `ninja` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |
| `buck2` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |
| `bazel` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |
| `nix` | `195123920376439366` | `5309098158892341799` | `5309098158892341799` | `17075162262897000926` | `195123920376439366` | PASS |

## Notes
- **mantle_private_edit**: `{"status": "build_cpp_abi_result", "compiled_libs": 1, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 19, "skipped_unchanged": 0, "compiled_targets": ["core"], "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-ah9m0e6b/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 298}`
- **mantle_breaking_abi**: `{"status": "build_cpp_abi_result", "compiled_libs": 1, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 19, "skipped_unchanged": 0, "compiled_targets": ["core"], "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-ah9m0e6b/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 410}`
- **mantle_driver**: `mantle daemon cpp-build (mantled live daemon)`
- **mantle_daemon_vmhwm_mib**: `19.47`
