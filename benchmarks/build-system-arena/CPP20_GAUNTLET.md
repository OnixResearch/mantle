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
| `ninja` | 2712.63 | 2712.63 | 2712.63 | 2712.63 | 0.00 | 115.6 | 11314.4 | **1.00x** |
| `make` | 2725.34 | 2725.34 | 2725.34 | 2725.34 | 0.00 | 115.1 | 11371.5 | 1.00x |
| `mantle` | 2795.15 | 2795.15 | 2795.15 | 2795.15 | 0.00 | 115.7 | 11616.6 | 1.03x |
| `buck2` | 2991.68 | 2991.68 | 2991.68 | 2991.68 | 0.00 | 52.6 | 34.0 | 1.10x |
| `nix` | 3033.40 | 3033.40 | 3033.40 | 3033.40 | 0.00 | 115.0 | 11902.2 | 1.12x |
| `bazel` | 4566.41 | 4566.41 | 4566.41 | 4566.41 | 0.00 | 404.4 | 282.3 | 1.68x |

## 2. No-Op Incremental Build

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `ninja` | 1.47 | 1.66 | 1.06 | 1.66 | 0.31 | 52.6 | 1.3 | **1.00x** |
| `make` | 1.82 | 2.14 | 1.55 | 2.14 | 0.29 | 52.6 | 1.7 | 1.24x |
| `mantle` | 5.46 | 6.83 | 4.93 | 6.83 | 0.98 | 52.6 | 7.3 | 3.71x |
| `buck2` | 10.69 | 11.06 | 10.55 | 11.06 | 0.27 | 52.6 | 10.4 | 7.27x |
| `nix` | 33.22 | 76.09 | 18.06 | 76.09 | 30.10 | 52.6 | 33.4 | 22.60x |
| `bazel` | 67.18 | 83.29 | 61.32 | 83.29 | 11.38 | 432.1 | 24.9 | 45.70x |

## 3. Private `.cpp` Edit + New `static` Helper (`STT_FUNC` Size Changes, `.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 477.52 | 488.65 | 476.88 | 488.65 | 6.62 | 114.9 | 477.6 | **1.00x** |
| `ninja` | 2688.78 | 2762.14 | 2656.41 | 2762.14 | 54.18 | 115.6 | 11072.8 | 5.63x |
| `make` | 2689.86 | 2724.66 | 2687.94 | 2724.66 | 20.67 | 115.7 | 11163.1 | 5.63x |
| `buck2` | 2734.48 | 2747.41 | 2704.68 | 2747.41 | 21.91 | 53.5 | 23.7 | 5.73x |
| `nix` | 2978.04 | 3125.33 | 2882.14 | 3125.33 | 122.50 | 115.2 | 11793.0 | 6.24x |
| `bazel` | 3273.83 | 3351.42 | 2964.34 | 3351.42 | 204.79 | 513.2 | 26.2 | 6.86x |

## 4. Header Comment-Only Edit in `core.hpp` (`.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 5.33 | 6.60 | 5.24 | 6.60 | 0.76 | 52.6 | 7.1 | **1.00x** |
| `buck2` | 1105.07 | 1169.95 | 1070.24 | 1169.95 | 50.60 | 56.1 | 16.4 | 207.33x |
| `bazel` | 1279.21 | 1327.05 | 1218.86 | 1327.05 | 54.22 | 564.7 | 25.8 | 240.00x |
| `make` | 2729.56 | 2732.48 | 2695.83 | 2732.48 | 20.37 | 115.7 | 11268.2 | 512.11x |
| `nix` | 2971.72 | 2985.01 | 2872.03 | 2985.01 | 61.75 | 115.4 | 11740.0 | 557.55x |
| `ninja` | 3012.16 | 3341.05 | 2958.89 | 3341.05 | 206.98 | 115.5 | 12277.2 | 565.13x |

## 5. Breaking ABI Edit (Branch B Adds `core_extra_v2` + `l1_0` Calls It)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 596.43 | 1181.97 | 576.97 | 1181.97 | 343.82 | 118.7 | 596.7 | **1.00x** |
| `make` | 2790.10 | 2800.96 | 2787.22 | 2800.96 | 7.25 | 118.4 | 11273.2 | 4.68x |
| `buck2` | 2850.46 | 3136.96 | 2796.73 | 3136.96 | 182.91 | 60.7 | 24.7 | 4.78x |
| `ninja` | 2941.17 | 3195.89 | 2849.48 | 3195.89 | 179.49 | 117.6 | 11671.6 | 4.93x |
| `nix` | 3070.71 | 3090.66 | 2964.67 | 3090.66 | 67.72 | 118.8 | 11869.2 | 5.15x |
| `bazel` | 3206.56 | 3421.08 | 3200.93 | 3421.08 | 125.51 | 656.8 | 25.8 | 5.38x |

## 6. Branch Switch Ping-Pong (Branch B -> Branch A Restoration)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 6.58 | 7.53 | 6.51 | 7.53 | 0.57 | 52.6 | 8.8 | **1.00x** |
| `nix` | 31.54 | 85.73 | 28.40 | 85.73 | 32.23 | 52.6 | 31.8 | 4.79x |
| `bazel` | 69.41 | 72.78 | 66.02 | 72.78 | 3.38 | 785.8 | 24.4 | 10.55x |
| `make` | 2691.25 | 2695.08 | 2667.21 | 2695.08 | 15.10 | 115.7 | 11131.4 | 409.00x |
| `buck2` | 2764.16 | 2961.48 | 2699.42 | 2961.48 | 136.50 | 62.3 | 22.7 | 420.09x |
| `ninja` | 2887.58 | 3080.08 | 2864.07 | 3080.08 | 118.51 | 115.6 | 11913.5 | 438.84x |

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
- **mantle_driver**: `mantle elf cpp-build (native)`
- **mantle_private_edit**: `{"compiled_libs": 1, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 19, "skipped_unchanged": 0, "compiled_targets": ["core"], "abi_digests": {"core": "blake3:b24c4f376c9ebb80d69d35655fdad1012d091f0c653e5551e09df87187f3144d", "l1_0": "blake3:60803758ec7009217bd140ac26a74f30b8b699af6db954081a720427721e4c75", "l1_1": "blake3:35859a4fe7a8860ef98faf28da4b05b700293f88e968d878ee331d8abc12dede", "l1_2": "blake3:2abc5696748eff8707d492b028716fd701e255c534131ed5a186b58d7889b735", "l1_3": "blake3:0e49d3ce84028b869e6cdf9c289af543fabe3de9c65cb3f3cf15a4c9bc9eba35", "l1_4": "blake3:576e4fb959a9b92ef163fbbb7f546f7696d901d5e4362bdbc0628109b8801e5a", "l1_5": "blake3:ea33e10f88370ca12658d3d6c7242fbcbd1668622e8f1543f35b9f1760c31e87", "l2_0": "blake3:35bc6f7e9861ff83c7f141e0a85d91459b2139e04d8054796e829baacb88b2a8", "l2_1": "blake3:685580c5bf345b134844eb16f664a757aae062007f7603ddb3bc4c6d11a1ffd7", "l2_2": "blake3:b458955984393a1af9e0a1991b60d18d54ba71f2045af300af6bf82518fd2821", "l2_3": "blake3:6294e8b97e9808355a2e824c63e367cdb5d52ab7b9537ca57489362bd955933c", "l2_4": "blake3:ffa9579816d4f236d3f0f237179b0aaff32291b3e1f812645d52267d22a10411", "l2_5": "blake3:b629cff888a742094c4d211ea385e8335a197d0b0ede1b1df1e85ee7a7bf08ab", "l3_0": "blake3:1a5c077a384445fbb7c3dc98bd564b40712dd54b2e31034fad8036b06f840dfb", "l3_1": "blake3:b43536c52684f62f34e4f8d23a605b98e11d6fcfcd3a44c1d7e17a08ed6c888a", "l3_2": "blake3:a4fc851112aaba620d862663e8659c3fd791c6c73a4a2b674741026e545b9ac4", "l3_3": "blake3:e8525e27b60a657520574e307d400ddbb20a492bc25d13a86f8afdf9d064c458", "l3_4": "blake3:6a866e60940652d423dd7912f366032c7c42b9ca948940ff3963b30be9e0a957", "l3_5": "blake3:483a84823a95c03a5bfb3b2e208742451bcc63bacfc98cec24be0d88de81c83a"}, "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-8s1sv3lh/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 483}`
- **mantle_breaking_abi**: `{"compiled_libs": 1, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 19, "skipped_unchanged": 0, "compiled_targets": ["core"], "abi_digests": {"core": "blake3:3e0c769e876aa4884ecf3ee96cd8c3ffb430d189df41ed001aa125f44f3e7852", "l1_0": "blake3:60803758ec7009217bd140ac26a74f30b8b699af6db954081a720427721e4c75", "l1_1": "blake3:35859a4fe7a8860ef98faf28da4b05b700293f88e968d878ee331d8abc12dede", "l1_2": "blake3:2abc5696748eff8707d492b028716fd701e255c534131ed5a186b58d7889b735", "l1_3": "blake3:0e49d3ce84028b869e6cdf9c289af543fabe3de9c65cb3f3cf15a4c9bc9eba35", "l1_4": "blake3:576e4fb959a9b92ef163fbbb7f546f7696d901d5e4362bdbc0628109b8801e5a", "l1_5": "blake3:ea33e10f88370ca12658d3d6c7242fbcbd1668622e8f1543f35b9f1760c31e87", "l2_0": "blake3:35bc6f7e9861ff83c7f141e0a85d91459b2139e04d8054796e829baacb88b2a8", "l2_1": "blake3:685580c5bf345b134844eb16f664a757aae062007f7603ddb3bc4c6d11a1ffd7", "l2_2": "blake3:b458955984393a1af9e0a1991b60d18d54ba71f2045af300af6bf82518fd2821", "l2_3": "blake3:6294e8b97e9808355a2e824c63e367cdb5d52ab7b9537ca57489362bd955933c", "l2_4": "blake3:ffa9579816d4f236d3f0f237179b0aaff32291b3e1f812645d52267d22a10411", "l2_5": "blake3:b629cff888a742094c4d211ea385e8335a197d0b0ede1b1df1e85ee7a7bf08ab", "l3_0": "blake3:1a5c077a384445fbb7c3dc98bd564b40712dd54b2e31034fad8036b06f840dfb", "l3_1": "blake3:b43536c52684f62f34e4f8d23a605b98e11d6fcfcd3a44c1d7e17a08ed6c888a", "l3_2": "blake3:a4fc851112aaba620d862663e8659c3fd791c6c73a4a2b674741026e545b9ac4", "l3_3": "blake3:e8525e27b60a657520574e307d400ddbb20a492bc25d13a86f8afdf9d064c458", "l3_4": "blake3:6a866e60940652d423dd7912f366032c7c42b9ca948940ff3963b30be9e0a957", "l3_5": "blake3:483a84823a95c03a5bfb3b2e208742451bcc63bacfc98cec24be0d88de81c83a"}, "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-8s1sv3lh/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 571}`
