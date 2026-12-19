# Mantle Build System Arena (20-Crate Rust Diamond DAG)

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Scale**: `--scale 20` (`crate_00` -> layers `[6, 6, 6]` -> `app_bin` = `20` crates)
- **Repeats**: median of `5` runs per warm scenario (same host `rustc`, 100% offline)

## Tool Versions
- **mantle**: `mantle 0.1.0`
- **iets**: `iets 0.4.1`
- **nix**: `nix (Nix) 2.36.0`
- **buck2**: `buck2 2026-11-30-18eb3682be53f039c676bf68b76db91d7fda9afb`
- **bazel**: `bazel 7.6.0- (@non-git)`
- **cargo**: `cargo 1.97.1 (c980f4866 2026-06-30)`
- **ninja**: `1.13.2`
- **make**: `GNU Make 4.4.1`

## 1. Cold Build (20-Crate Rust Workspace)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `make` | 123.36 ms | **1.00x (fastest)** |
| `ninja` | 132.15 ms | 1.07x |
| `mantle` | 160.78 ms | 1.30x |
| `buck2` | 276.51 ms | 2.24x |
| `cargo` | 357.12 ms | 2.89x |
| `nix` | 423.95 ms | 3.44x |
| `iets (grpc)` | 533.93 ms | 4.33x |
| `iets (unix)` | 707.97 ms | 5.74x |
| `bazel` | 2118.10 ms | 17.17x |

## 2. No-Op Incremental Build (0 Files Changed)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `ninja` | 1.08 ms | **1.00x (fastest)** |
| `make` | 2.59 ms | 2.40x |
| `mantle` | 3.55 ms | 3.29x |
| `iets (unix)` | 5.90 ms | 5.46x |
| `buck2` | 10.12 ms | 9.37x |
| `cargo` | 15.69 ms | 14.53x |
| `iets (grpc)` | 21.35 ms | 19.77x |
| `nix` | 23.40 ms | 21.67x |
| `bazel` | 63.81 ms | 59.08x |

## 3. `touch` Only (mtime Changed, Content Identical)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 3.61 ms | **1.00x (fastest)** |
| `iets (grpc)` | 4.63 ms | 1.28x |
| `iets (unix)` | 5.13 ms | 1.42x |
| `buck2` | 10.20 ms | 2.83x |
| `nix` | 21.86 ms | 6.06x |
| `bazel` | 66.79 ms | 18.50x |
| `make` | 116.33 ms | 32.22x |
| `ninja` | 134.97 ms | 37.39x |
| `cargo` | 274.30 ms | 75.98x |

## 4. Root Crate Private-Body Edit (Public API Unchanged — Early Cutoff)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 97.96 ms | **1.00x (fastest)** |
| `make` | 115.18 ms | 1.18x |
| `ninja` | 128.96 ms | 1.32x |
| `buck2` | 137.26 ms | 1.40x |
| `bazel` | 215.00 ms | 2.19x |
| `cargo` | 303.86 ms | 3.10x |
| `nix` | 322.63 ms | 3.29x |
| `iets (grpc)` | 557.32 ms | 5.69x |
| `iets (unix)` | 649.90 ms | 6.63x |

## 5. Reverse-Dependency Graph Query (`rdeps`)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 0.25 ms | **1.00x (fastest)** |
| `mantle (cli)` | 4.14 ms | 16.56x |
| `buck2` | 10.06 ms | 40.24x |
| `cargo (metadata)` | 14.51 ms | 58.04x |
| `nix (referrers)` | 17.99 ms | 71.96x |
| `iets (eval-jobs)` | 29.81 ms | 119.24x |
| `bazel` | 45.94 ms | 183.76x |

## 6. Cached Test Re-Run

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 6.12 ms | **1.00x (fastest)** |
| `nix` | 23.44 ms | 3.83x |
| `bazel` | 57.68 ms | 9.42x |
| `cargo` | 252.72 ms | 41.29x |

## 7. Incremental Graph/Derivation Evaluation — No-Op (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 3.55 ms | **1.00x (fastest)** |
| `iets 0.4.1` | 3.88 ms | 1.09x |
| `nix` | 20.39 ms | 5.74x |

## 8. Incremental Graph/Derivation Evaluation — After Root Source Edit (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 0.18 ms | **1.00x (fastest)** |
| `iets 0.4.1` | 22.10 ms | 122.78x |
| `nix` | 22.82 ms | 126.78x |

## End-to-End Runnable Binary Verification (`app_bin`)

| Build System | Cold `arena_result` | After Private Edit | Output Updated? |
|---|---:|---:|---|
| `mantle` | `15601779755371179375` | `3824961798207237039` | YES |
| `cargo` | `9266926624617629359` | `3433865290956494831` | YES |
| `ninja` | `9266926624617629359` | `13460415435527071311` | YES |
| `make` | `9266926624617629359` | `13788071432620664815` | YES |
| `buck2` | `9266926624617629359` | `13244637122858790191` | YES |
| `bazel` | `9266926624617629359` | `6143974894449779439` | YES |
| `nix` | `9266926624617629359` | `11464173491582684559` | YES |

## Details
- **mantle_mode**: `full_link (verified runnable app_bin)`
- **mantle_cold**: `crates=20 compiled_rmeta=19 full_link=True`
- **mantle_early_cutoff**: `compiled=1/20 skipped_via_early_cutoff=18`
- **iets_grpc**: `live iets build over mantle store serve-grpc succeeded`
- **iets_unix**: `live iets build over mantle store serve-nix-daemon succeeded`
