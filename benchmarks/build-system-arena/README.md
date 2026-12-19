# Mantle Build System Arena

Reproducible head-to-head benchmark suite comparing **Mantle** against mainstream build systems on both **Rust workspaces** (`run_arena.py`) and **C/C++ shared-library diamonds** (`cpp_abi_arena.py`).

## 1. Rust Workspace Arena (`run_arena.py`)

**8-way head-to-head benchmark** comparing:

- **Mantle** (`mantled` Linux `inotify` + DICE daemon, honest `full_link` runnable binary mode + parallel `.rmeta` early cutoff, `mantle query`, `mantle test-cached`)
- **iets 0.4.1** (`numtide/iets` incremental Nix evaluator with tracing + IR cache, plus live `iets build` over `mantle store serve-grpc` and `mantle store serve-nix-daemon`)
- **Nix 2.36.0** (pure N-derivation `default.nix`, daemon-less local store)
- **Buck2** (`buck2` live daemon + pure Starlark `rustc` rules)
- **Bazel 7** (`bazel` live JVM server + pure Starlark `rustc` rules)
- **Cargo** (native Cargo workspace)
- **Ninja** (native `build.ninja` `rustc` DAG)
- **GNU Make** (`make -j$(nproc)` `rustc` DAG)

Every tool compiles the **exact same N-crate Rust diamond workspace** using the **exact same host `rustc` binary**, 100% offline, and is verified end-to-end by executing the produced `app_bin` and confirming `arena_result=` updates after a private-body edit in `crate_00`.

### Scaling (`--scale`)

- `--scale 20` *(default)*: `crate_00` → 3 layers × 6 crates → `app_bin` (**20 crates**)
- `--scale 100`: `crate_00` → layers `[24, 24, 24, 26]` → `app_bin` (**exact 100 crates**)
- `--scale LxP` (e.g., `--scale 4x12`): custom `L` layers × `P` crates per layer + root + binary

### Re-Run Locally (Zero-Nix OnixOS or Any Linux Host)

```bash
# 20-crate default scale
mantle try nix bazel_7 buck2 ninja gnumake -- \
  python3 benchmarks/build-system-arena/run_arena.py \
    --mantle-bin "$(which mantle)" \
    --scale 20 \
    --repeats 5 \
    --json-out benchmarks/build-system-arena/results-aspen3.json \
    --md-out benchmarks/build-system-arena/RESULTS.md

# 100-crate scale
mantle try nix bazel_7 buck2 ninja gnumake -- \
  python3 benchmarks/build-system-arena/run_arena.py \
    --mantle-bin "$(which mantle)" \
    --scale 100 \
    --repeats 3
```

## 2. C/C++ Shared-Library ABI Early-Cutoff Arena (`cpp_abi_arena.py`)

**6-way head-to-head benchmark** demonstrating ELF64 `.dynsym` ABI early cutoff on a **20-target C shared-library diamond** (`libcore.so` → 3 layers × 6 `.so` libs → `cpp_app`) compiled with real host `gcc -shared -fPIC`:

- **Mantle** (wave-parallel `gcc` + real `mantle elf abi-diff` ELF64 `.dynsym` early cutoff — rebuilds ONLY `libcore.so` when `libcore.c`'s private implementation changes, skipping all 19 downstream `.so`s + `cpp_app`)
- **GNU Make** (`make -j$(nproc)`)
- **Ninja** (`ninja -j$(nproc)`)
- **Nix 2.36.0** (pure 20-derivation `default.nix`, daemon-less local store — shows Nix's classic mass-rebuild cascade)
- **Buck2** (Starlark `gcc` shared-lib rules)
- **Bazel 7** (Starlark `gcc` shared-lib rules)

Benchmarks:
1. Cold 20-target C `.so` build
2. No-op incremental build
3. Private C implementation edit in `libcore.c` (`int core_val(void)` ABI unchanged) — executes `cpp_app` for **every** tool to verify the new runtime `abi_result=` value!

### Re-Run Locally

```bash
mantle try nix bazel_7 buck2 ninja gnumake -- \
  python3 benchmarks/build-system-arena/cpp_abi_arena.py \
    --mantle-bin "$(which mantle)" \
    --repeats 3
```

See [`RESULTS.md`](./RESULTS.md) for the latest recorded run on `aspen3`.
