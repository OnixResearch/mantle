# Mantle Build System Arena (100-Crate Rust Diamond DAG)

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Scale**: `--scale 100` (`crate_00` -> layers `[24, 24, 24, 26]` -> `app_bin` = `100` crates)
- **Repeats**: median of `3` runs per warm scenario (same host `rustc`, 100% offline)

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **iets**: `iets 0.4.1`
- **nix**: `nix (Nix) 2.36.0`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`
- **cargo**: `cargo 1.97.1 (c980f4866 2026-06-30)`
- **ninja**: `1.13.2`
- **make**: `GNU Make 4.4.1`

## 1. Cold Build (100-Crate Rust Workspace)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `make` | 158.88 ms | **1.00x (fastest)** |
| `ninja` | 165.69 ms | 1.04x |
| `buck2` | 263.16 ms | 1.66x |
| `mantle` | 298.46 ms | 1.88x |
| `cargo` | 570.06 ms | 3.59x |
| `iets (grpc)` | 837.29 ms | 5.27x |
| `nix` | 1060.05 ms | 6.67x |
| `bazel` | 1974.37 ms | 12.43x |
| `iets (unix)` | 2865.63 ms | 18.04x |

## 2. No-Op Incremental Build (0 Files Changed)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `ninja` | 1.52 ms | **1.00x (fastest)** |
| `mantle` | 5.50 ms | 3.62x |
| `make` | 7.77 ms | 5.11x |
| `iets (unix)` | 8.46 ms | 5.57x |
| `buck2` | 10.73 ms | 7.06x |
| `iets (grpc)` | 20.65 ms | 13.59x |
| `cargo` | 29.17 ms | 19.19x |
| `bazel` | 73.47 ms | 48.34x |
| `nix` | 85.58 ms | 56.30x |

## 3. `touch` Only (mtime Changed, Content Identical)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `iets (unix)` | 5.23 ms | **1.00x (fastest)** |
| `iets (grpc)` | 5.51 ms | 1.05x |
| `mantle` | 5.62 ms | 1.07x |
| `buck2` | 12.10 ms | 2.31x |
| `nix` | 69.79 ms | 13.34x |
| `bazel` | 77.62 ms | 14.84x |
| `make` | 151.64 ms | 28.99x |
| `ninja` | 164.61 ms | 31.47x |
| `cargo` | 404.71 ms | 77.38x |

## 4. Root Crate Private-Body Edit (Public API Unchanged — Early Cutoff)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 110.23 ms | **1.00x (fastest)** |
| `ninja` | 162.90 ms | 1.48x |
| `make` | 164.77 ms | 1.49x |
| `buck2` | 206.90 ms | 1.88x |
| `bazel` | 304.52 ms | 2.76x |
| `cargo` | 472.11 ms | 4.28x |
| `nix` | 763.00 ms | 6.92x |
| `iets (grpc)` | 891.28 ms | 8.09x |
| `iets (unix)` | 2833.63 ms | 25.71x |

## 5. Reverse-Dependency Graph Query (`rdeps`)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 1.39 ms | **1.00x (fastest)** |
| `mantle (cli)` | 6.02 ms | 4.33x |
| `buck2` | 9.65 ms | 6.94x |
| `cargo (metadata)` | 19.93 ms | 14.34x |
| `nix (referrers)` | 21.17 ms | 15.23x |
| `iets (eval-jobs)` | 38.16 ms | 27.45x |
| `bazel` | 48.91 ms | 35.19x |

## 6. Cached Test Re-Run

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 5.11 ms | **1.00x (fastest)** |
| `bazel` | 65.49 ms | 12.82x |
| `nix` | 79.69 ms | 15.59x |
| `cargo` | 1197.15 ms | 234.28x |

## 7. Incremental Graph/Derivation Evaluation — No-Op (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `iets 0.4.1` | 4.35 ms | **1.00x (fastest)** |
| `mantle (daemon)` | 5.50 ms | 1.26x |
| `nix` | 71.05 ms | 16.33x |

## 8. Incremental Graph/Derivation Evaluation — After Root Source Edit (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 1.23 ms | **1.00x (fastest)** |
| `iets 0.4.1` | 37.95 ms | 30.85x |
| `nix` | 79.27 ms | 64.45x |

## End-to-End Runnable Binary Verification (`app_bin`)

| Build System | Cold `arena_result` | After Private Edit | Output Updated? |
|---|---:|---:|---|
| `mantle` | `17810617258654384638` | `12377030387369130878` | YES |
| `cargo` | `2030327795668448414` | `10334961098890482302` | YES |
| `ninja` | `2030327795668448414` | `2543648838547099038` | YES |
| `make` | `2030327795668448414` | `17696174541008708158` | YES |
| `buck2` | `2030327795668448414` | `18368485933783383614` | YES |
| `bazel` | `2030327795668448414` | `15429598639133339262` | YES |
| `nix` | `2030327795668448414` | `11381424627300029918` | YES |

## Details
- **mantle_mode**: `full_link (verified runnable app_bin)`
- **mantle_cold**: `crates=100 compiled_rmeta=99 full_link=True`
- **mantle_early_cutoff**: `compiled=1/100 skipped_via_early_cutoff=98`
- **iets_grpc**: `live iets build over mantle store serve-grpc succeeded`
- **iets_unix**: `live iets build over mantle store serve-nix-daemon succeeded`
