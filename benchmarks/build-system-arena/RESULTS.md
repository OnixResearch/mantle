# Mantle Build System Arena (20-Crate Rust Diamond DAG)

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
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
| `make` | 109.12 ms | **1.00x (fastest)** |
| `mantle` | 109.50 ms | 1.00x |
| `ninja` | 124.63 ms | 1.14x |
| `buck2` | 180.75 ms | 1.66x |
| `cargo` | 206.87 ms | 1.90x |
| `nix` | 271.43 ms | 2.49x |
| `bazel` | 1802.06 ms | 16.51x |

## 2. No-Op Incremental Build (0 Files Changed)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 1.06 ms | **1.00x (fastest)** |
| `ninja` | 1.54 ms | 1.45x |
| `make` | 2.27 ms | 2.14x |
| `buck2` | 11.46 ms | 10.81x |
| `cargo` | 16.51 ms | 15.58x |
| `nix` | 23.62 ms | 22.28x |
| `bazel` | 65.10 ms | 61.42x |

## 3. `touch` Only (mtime Changed, Content Identical)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 0.88 ms | **1.00x (fastest)** |
| `buck2` | 10.10 ms | 11.48x |
| `nix` | 21.98 ms | 24.98x |
| `bazel` | 64.51 ms | 73.31x |
| `make` | 113.35 ms | 128.81x |
| `ninja` | 126.33 ms | 143.56x |
| `cargo` | 156.23 ms | 177.53x |

## 4. Root Crate Private-Body Edit (Public API Unchanged — Early Cutoff)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 19.26 ms | **1.00x (fastest)** |
| `make` | 112.37 ms | 5.83x |
| `ninja` | 120.58 ms | 6.26x |
| `buck2` | 135.45 ms | 7.03x |
| `cargo` | 152.66 ms | 7.93x |
| `bazel` | 212.38 ms | 11.03x |
| `nix` | 258.96 ms | 13.45x |

## 5. Reverse-Dependency Graph Query (`rdeps`)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 0.23 ms | **1.00x (fastest)** |
| `mantle (cli)` | 4.45 ms | 19.35x |
| `buck2` | 10.55 ms | 45.87x |
| `iets (eval-jobs)` | 11.43 ms | 49.70x |
| `cargo (metadata)` | 11.58 ms | 50.35x |
| `nix (referrers)` | 14.45 ms | 62.83x |
| `bazel` | 49.87 ms | 216.83x |

## 6. Cached Test Re-Run

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle` | 5.76 ms | **1.00x (fastest)** |
| `nix` | 16.59 ms | 2.88x |
| `bazel` | 57.68 ms | 10.01x |
| `cargo` | 228.83 ms | 39.73x |

## 7. Incremental Graph/Derivation Evaluation — No-Op (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 1.06 ms | **1.00x (fastest)** |
| `iets 0.4.1` | 1.70 ms | 1.60x |
| `nix` | 16.53 ms | 15.59x |

## 8. Incremental Graph/Derivation Evaluation — After Root Source Edit (Mantle vs iets vs Nix)

| Build System | Median (ms) | Relative to Fastest |
|---|---:|---:|
| `mantle (daemon)` | 0.22 ms | **1.00x (fastest)** |
| `iets 0.4.1` | 13.66 ms | 62.09x |
| `nix` | 17.89 ms | 81.32x |

## Details
- **mantle_cold**: `crates=20 compiled_rmeta=20`
- **mantle_early_cutoff**: `compiled=1/20 skipped_via_early_cutoff=19`
