# Mantle C/C++ Shared-Library ABI Early-Cutoff Arena (20-Target `.so` Diamond)

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Graph**: `libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app` (`20` targets, real host `gcc -shared -fPIC`)
- **Repeats**: median of `5` runs per warm scenario (100% offline)

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **gcc**: `gcc (GCC) 16.2.0`
- **make**: `GNU Make 4.4.1`
- **ninja**: `1.13.2`
- **nix**: `nix (Nix) 2.36.0`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`

## 1. Cold 20-Target C `.so` Build

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `make` | 192.18 ms | **1.00x (fastest)** |
| `ninja` | 211.58 ms | 1.10x |
| `mantle` | 252.23 ms | 1.31x |
| `buck2` | 289.76 ms | 1.51x |
| `nix` | 426.78 ms | 2.22x |
| `bazel` | 1944.39 ms | 10.12x |

## 2. No-Op Incremental Build (0 Files Changed)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 0.87 ms | **1.00x (fastest)** |
| `make` | 1.05 ms | 1.21x |
| `ninja` | 1.45 ms | 1.67x |
| `buck2` | 11.91 ms | 13.69x |
| `nix` | 20.91 ms | 24.03x |
| `bazel` | 68.25 ms | 78.45x |

## 3. Private C Implementation Edit in `libcore.c` (`int core_val(void)` ABI Unchanged)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 44.88 ms | **1.00x (fastest)** |
| `make` | 197.79 ms | 4.41x |
| `ninja` | 205.42 ms | 4.58x |
| `buck2` | 230.72 ms | 5.14x |
| `bazel` | 263.52 ms | 5.87x |
| `nix` | 404.58 ms | 9.01x |

## End-to-End Runtime Verification (`cpp_app`)

| Build System | Cold `abi_result` | After Private Edit | Output Updated? |
|---|---:|---:|---|
| `mantle` | `863410629` | `219003333` | YES |
| `make` | `863410629` | `918773445` | YES |
| `ninja` | `863410629` | `985598021` | YES |
| `nix` | `863410629` | `291436997` | YES |
| `buck2` | `863410629` | `242543045` | YES |
| `bazel` | `863410629` | `741694149` | YES |

## Details
- **mantle_cold**: `rebuilt=20/20`
- **mantle_abi_cutoff**: `rebuilt=1/20 skipped_downstream=19 (verified via mantle elf abi-diff)`
