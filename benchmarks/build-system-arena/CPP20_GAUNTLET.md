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
| `make` | 2758.71 | 2758.71 | 2758.71 | 2758.71 | 0.00 | 115.5 | 11472.8 | **1.00x** |
| `ninja` | 2783.23 | 2783.23 | 2783.23 | 2783.23 | 0.00 | 115.4 | 11543.9 | 1.01x |
| `mantle` | 2795.40 | 2795.40 | 2795.40 | 2795.40 | 0.00 | 115.5 | 11276.9 | 1.01x |
| `buck2` | 3080.00 | 3080.00 | 3080.00 | 3080.00 | 0.00 | 52.9 | 34.7 | 1.12x |
| `nix` | 3287.44 | 3287.44 | 3287.44 | 3287.44 | 0.00 | 115.3 | 12718.8 | 1.19x |
| `bazel` | 4512.50 | 4512.50 | 4512.50 | 4512.50 | 0.00 | 136.8 | 286.0 | 1.64x |

## 2. No-Op Incremental Build

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `ninja` | 1.13 | 1.83 | 1.12 | 1.83 | 0.41 | 52.9 | 1.0 | **1.00x** |
| `make` | 2.20 | 2.37 | 2.10 | 2.37 | 0.14 | 52.9 | 2.1 | 1.95x |
| `mantle` | 5.44 | 6.64 | 5.08 | 6.64 | 0.81 | 52.9 | 7.4 | 4.81x |
| `buck2` | 10.99 | 11.06 | 10.48 | 11.06 | 0.32 | 52.9 | 10.7 | 9.73x |
| `nix` | 35.23 | 130.92 | 32.66 | 130.92 | 56.01 | 52.9 | 36.5 | 31.18x |
| `bazel` | 66.41 | 74.97 | 65.71 | 74.97 | 5.16 | 52.9 | 26.5 | 58.77x |

## 3. Private `.cpp` Edit + New `static` Helper (`STT_FUNC` Size Changes, `.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 481.28 | 483.68 | 478.99 | 483.68 | 2.35 | 115.3 | 480.4 | **1.00x** |
| `ninja` | 2695.19 | 2742.73 | 2687.84 | 2742.73 | 29.80 | 115.7 | 11216.0 | 5.60x |
| `buck2` | 2806.65 | 2887.89 | 2798.96 | 2887.89 | 49.28 | 52.9 | 24.4 | 5.83x |
| `make` | 2825.33 | 2828.37 | 2808.28 | 2828.37 | 10.83 | 115.7 | 11688.0 | 5.87x |
| `bazel` | 2902.97 | 2963.36 | 2883.72 | 2963.36 | 41.56 | 52.9 | 27.1 | 6.03x |
| `nix` | 3359.68 | 3399.33 | 3233.47 | 3399.33 | 86.61 | 115.4 | 12753.3 | 6.98x |

## 4. Header Comment-Only Edit in `core.hpp` (`.dynsym` Unchanged)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 1062.37 | 1073.88 | 1039.66 | 1073.88 | 17.42 | 115.6 | 3886.0 | **1.00x** |
| `buck2` | 1079.50 | 1124.60 | 1077.14 | 1124.60 | 26.74 | 52.9 | 17.0 | 1.02x |
| `bazel` | 1187.64 | 1193.99 | 1184.48 | 1193.99 | 4.84 | 52.9 | 27.6 | 1.12x |
| `make` | 2679.65 | 2723.80 | 2554.88 | 2723.80 | 87.61 | 115.6 | 10876.8 | 2.52x |
| `ninja` | 2712.46 | 2727.70 | 2705.71 | 2727.70 | 11.27 | 115.6 | 11172.0 | 2.55x |
| `nix` | 3061.73 | 3174.68 | 3018.51 | 3174.68 | 80.63 | 115.4 | 12018.8 | 2.88x |

## 5. Breaking ABI Edit (Branch B Adds `core_extra_v2` + `l1_0` Calls It)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 1156.40 | 1189.34 | 1148.85 | 1189.34 | 21.53 | 118.5 | 3960.5 | **1.00x** |
| `make` | 2822.04 | 2830.54 | 2790.84 | 2830.54 | 20.90 | 118.4 | 11316.9 | 2.44x |
| `bazel` | 2827.36 | 2911.48 | 2823.26 | 2911.48 | 49.79 | 52.9 | 26.8 | 2.44x |
| `ninja` | 2850.44 | 3122.90 | 2749.16 | 3122.90 | 193.29 | 118.5 | 11463.9 | 2.46x |
| `buck2` | 3031.73 | 3367.12 | 2946.97 | 3367.12 | 222.18 | 52.9 | 24.3 | 2.62x |
| `nix` | 3150.23 | 3383.49 | 3054.02 | 3383.49 | 169.42 | 118.9 | 12248.4 | 2.72x |

## 6. Branch Switch Ping-Pong (Branch B -> Branch A Restoration)

| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `mantle` | 5.67 | 6.18 | 5.23 | 6.18 | 0.48 | 52.9 | 7.3 | **1.00x** |
| `nix` | 50.07 | 72.81 | 36.23 | 72.81 | 18.47 | 52.9 | 50.3 | 8.83x |
| `ninja` | 2710.05 | 2885.23 | 2650.47 | 2885.23 | 122.03 | 115.6 | 11090.6 | 477.96x |
| `bazel` | 2854.11 | 3051.69 | 2765.84 | 3051.69 | 146.37 | 52.9 | 26.2 | 503.37x |
| `make` | 2908.20 | 2997.29 | 2826.54 | 2997.29 | 85.40 | 115.5 | 11749.3 | 512.91x |
| `buck2` | 2937.76 | 3085.52 | 2892.44 | 3085.52 | 100.96 | 52.9 | 25.4 | 518.12x |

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
- **mantle_private_edit**: `{"compiled_libs": 1, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 19, "skipped_unchanged": 0, "compiled_targets": ["core"], "abi_digests": {"core": "blake3:b24c4f376c9ebb80d69d35655fdad1012d091f0c653e5551e09df87187f3144d", "l1_0": "blake3:60803758ec7009217bd140ac26a74f30b8b699af6db954081a720427721e4c75", "l1_1": "blake3:35859a4fe7a8860ef98faf28da4b05b700293f88e968d878ee331d8abc12dede", "l1_2": "blake3:2abc5696748eff8707d492b028716fd701e255c534131ed5a186b58d7889b735", "l1_3": "blake3:0e49d3ce84028b869e6cdf9c289af543fabe3de9c65cb3f3cf15a4c9bc9eba35", "l1_4": "blake3:576e4fb959a9b92ef163fbbb7f546f7696d901d5e4362bdbc0628109b8801e5a", "l1_5": "blake3:ea33e10f88370ca12658d3d6c7242fbcbd1668622e8f1543f35b9f1760c31e87", "l2_0": "blake3:35bc6f7e9861ff83c7f141e0a85d91459b2139e04d8054796e829baacb88b2a8", "l2_1": "blake3:685580c5bf345b134844eb16f664a757aae062007f7603ddb3bc4c6d11a1ffd7", "l2_2": "blake3:b458955984393a1af9e0a1991b60d18d54ba71f2045af300af6bf82518fd2821", "l2_3": "blake3:6294e8b97e9808355a2e824c63e367cdb5d52ab7b9537ca57489362bd955933c", "l2_4": "blake3:ffa9579816d4f236d3f0f237179b0aaff32291b3e1f812645d52267d22a10411", "l2_5": "blake3:b629cff888a742094c4d211ea385e8335a197d0b0ede1b1df1e85ee7a7bf08ab", "l3_0": "blake3:1a5c077a384445fbb7c3dc98bd564b40712dd54b2e31034fad8036b06f840dfb", "l3_1": "blake3:b43536c52684f62f34e4f8d23a605b98e11d6fcfcd3a44c1d7e17a08ed6c888a", "l3_2": "blake3:a4fc851112aaba620d862663e8659c3fd791c6c73a4a2b674741026e545b9ac4", "l3_3": "blake3:e8525e27b60a657520574e307d400ddbb20a492bc25d13a86f8afdf9d064c458", "l3_4": "blake3:6a866e60940652d423dd7912f366032c7c42b9ca948940ff3963b30be9e0a957", "l3_5": "blake3:483a84823a95c03a5bfb3b2e208742451bcc63bacfc98cec24be0d88de81c83a"}, "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-s8mpag0c/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 474}`
- **mantle_breaking_abi**: `{"compiled_libs": 7, "linked_bins": 0, "skipped_downstream_via_abi_cutoff": 13, "skipped_unchanged": 0, "compiled_targets": ["core", "l1_0", "l1_1", "l1_2", "l1_3", "l1_4", "l1_5"], "abi_digests": {"core": "blake3:3e0c769e876aa4884ecf3ee96cd8c3ffb430d189df41ed001aa125f44f3e7852", "l1_0": "blake3:60803758ec7009217bd140ac26a74f30b8b699af6db954081a720427721e4c75", "l1_1": "blake3:35859a4fe7a8860ef98faf28da4b05b700293f88e968d878ee331d8abc12dede", "l1_2": "blake3:2abc5696748eff8707d492b028716fd701e255c534131ed5a186b58d7889b735", "l1_3": "blake3:0e49d3ce84028b869e6cdf9c289af543fabe3de9c65cb3f3cf15a4c9bc9eba35", "l1_4": "blake3:576e4fb959a9b92ef163fbbb7f546f7696d901d5e4362bdbc0628109b8801e5a", "l1_5": "blake3:ea33e10f88370ca12658d3d6c7242fbcbd1668622e8f1543f35b9f1760c31e87", "l2_0": "blake3:35bc6f7e9861ff83c7f141e0a85d91459b2139e04d8054796e829baacb88b2a8", "l2_1": "blake3:685580c5bf345b134844eb16f664a757aae062007f7603ddb3bc4c6d11a1ffd7", "l2_2": "blake3:b458955984393a1af9e0a1991b60d18d54ba71f2045af300af6bf82518fd2821", "l2_3": "blake3:6294e8b97e9808355a2e824c63e367cdb5d52ab7b9537ca57489362bd955933c", "l2_4": "blake3:ffa9579816d4f236d3f0f237179b0aaff32291b3e1f812645d52267d22a10411", "l2_5": "blake3:b629cff888a742094c4d211ea385e8335a197d0b0ede1b1df1e85ee7a7bf08ab", "l3_0": "blake3:1a5c077a384445fbb7c3dc98bd564b40712dd54b2e31034fad8036b06f840dfb", "l3_1": "blake3:b43536c52684f62f34e4f8d23a605b98e11d6fcfcd3a44c1d7e17a08ed6c888a", "l3_2": "blake3:a4fc851112aaba620d862663e8659c3fd791c6c73a4a2b674741026e545b9ac4", "l3_3": "blake3:e8525e27b60a657520574e307d400ddbb20a492bc25d13a86f8afdf9d064c458", "l3_4": "blake3:6a866e60940652d423dd7912f366032c7c42b9ca948940ff3963b30be9e0a957", "l3_5": "blake3:483a84823a95c03a5bfb3b2e208742451bcc63bacfc98cec24be0d88de81c83a"}, "binary_outputs": {"cpp_app": "/tmp/mantle-cpp20-gauntlet-s8mpag0c/workspace/_mantle_out/cpp_app"}, "elapsed_ms": 1184}`
