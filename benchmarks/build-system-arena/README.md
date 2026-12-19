# Mantle Build System Arena

Reproducible **8-way head-to-head benchmark** comparing:

- **Mantle** (`mantled` Linux `inotify` + DICE daemon, parallel `.rmeta` early cutoff, `mantle query`, `mantle test-cached`)
- **iets 0.4.1** (`numtide/iets` incremental Nix evaluator with tracing + IR cache)
- **Nix 2.36.0** (pure 20-derivation `default.nix`, daemon-less local store)
- **Buck2** (`buck2` live daemon + pure Starlark `rustc` rules)
- **Bazel 7** (`bazel` live JVM server + pure Starlark `rustc` rules)
- **Cargo** (native Cargo workspace)
- **Ninja** (native `build.ninja` `rustc` DAG)
- **GNU Make** (`make -j$(nproc)` `rustc` DAG)

Every tool compiles the **exact same 20-crate Rust diamond workspace** (`crate_00` → 3 layers × 6 crates → `app_bin`) using the **exact same host `rustc` binary**, 100% offline, with zero per-invocation wrapper overhead.

## Re-Run Locally (Zero-Nix OnixOS or Any Linux Host)

```bash
mantle try nix bazel_7 buck2 ninja gnumake -- \
  python3 benchmarks/build-system-arena/run_arena.py \
    --mantle-bin "$(which mantle)" \
    --repeats 5 \
    --json-out benchmarks/build-system-arena/results-aspen3.json \
    --md-out benchmarks/build-system-arena/RESULTS.md
```

See [`RESULTS.md`](./RESULTS.md) for the latest recorded run on `aspen3`.
