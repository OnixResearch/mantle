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

See [`RESULTS.md`](./RESULTS.md), [`RESULTS-100.md`](./RESULTS-100.md), and [`CPP_ABI_RESULTS.md`](./CPP_ABI_RESULTS.md) for the base arena runs.

## 3. Exhaustive Torture Gauntlet

Adversarial multi-topology stress suites reporting `p50 / p95 / min / max / stddev`, Peak RSS (`MiB`), CPU time (`ms`), and verified runtime stdout across every scenario:

1. **Heavy-Codegen 25-Crate Deep Serial Chain** (`rust_gauntlet.py --suite chain`, ~415 LOC/crate monomorphized Rust, 8 tools): cold `.rmeta` pipelining overlap, no-op, leaf edit, mid-chain private edit, root private edit, **public-API breaking cascade**, **git branch-switch ping-pong (`A -> B -> A`)**, and **daemon cold-restart recovery**. Results: [`RUST_CHAIN_GAUNTLET.md`](./RUST_CHAIN_GAUNTLET.md).
2. **Massive-Scale 250-Crate 5-Binary Monorepo** (`rust_gauntlet.py --suite scale250`): cold, no-op, `touch`, root private edit (244 crates cut off), leaf binary edit, branch-switch ping-pong, `rdeps` query, and cached test re-run. Results: [`RUST_250_GAUNTLET.md`](./RUST_250_GAUNTLET.md).
3. **Heavy C++20 STL-Template 20-Target `.so` ABI Gauntlet** (`cpp20_gauntlet.py`, `g++ -std=c++20 -O2` via native `mantle elf cpp-build`): cold, no-op, private `.cpp` edit + new `static` helper (`STT_FUNC` code size change), header comment-only edit, **breaking ABI edit**, and branch-switch ping-pong. Results: [`CPP20_GAUNTLET.md`](./CPP20_GAUNTLET.md).
4. **Real-World Polyglot, `proc-macro`/`build.rs`, 1,197-Crate `OnixResearch/mantle` Monorepo & SLSA-4 Audit** (`realworld_gauntlet.py`): polyglot C `.so` → 6 Rust FFI crates → binary, `proc-macro` + `build.rs` graph lowering, `mantle ide cargo-graph` vs `cargo metadata --locked` on `OnixResearch/mantle`, bit-for-bit hermetic reproducibility, and Ed25519 `.note.mantle.provenance` verification + 1-byte tamper rejection. Results: [`REALWORLD_GAUNTLET.md`](./REALWORLD_GAUNTLET.md).
5. **Live Cross-Host Aspen Fleet Iroh QUIC Mesh & 256 MiB Bao Range-Streaming TTFB Gauntlet** (`fleet_mesh_gauntlet.py`): 64 MiB warm-peer pull (`mantle share` → `mantle pull` vs raw HTTP), 256 MiB large-closure Bao 16 KiB range-verified TTFB vs full download+unpack, and live `aspen3 ↔ aspen2` cross-host Iroh QUIC transfer. Results: [`FLEET_MESH_GAUNTLET.md`](./FLEET_MESH_GAUNTLET.md).
6. **Universal 5-Language Polyglot Monorepo Gauntlet** (`polyglot_universal_gauntlet.py`): 16-target Zig + C + Go + TypeScript/Node + Python monorepo comparing `mantle dag build` (pluggable language-specific early cutoff + `.cas/polyglot/`) vs Make, Ninja, Buck2, Bazel 7, and Nix 2.36. Results: [`POLYGLOT_UNIVERSAL_GAUNTLET.md`](./POLYGLOT_UNIVERSAL_GAUNTLET.md).
7. **`mantlepkgs` vs `nixpkgs` Head-to-Head Gauntlet** (`mantlepkgs_vs_nixpkgs_gauntlet.py --gate`): 26-package CVE ABI-cutoff hot-swap (`1/26` vs `26/26`), 10k catalog search + blast radius, native Zen 5 SIMD optimization tiers, side-by-side multi-version semver resolution, 128 MiB lazy Bao TTFB, and SLSA-4 Ed25519 verification + tamper rejection. Results: [`MANTLEPKGS_VS_NIXPKGS_GAUNTLET.md`](./MANTLEPKGS_VS_NIXPKGS_GAUNTLET.md).
8. **BLAKE3 100× Gauntlet & Hard Gate Checker** (`blake3_100x_gauntlet.py --gate`): `nm -C` binary kernel audit (`avx512` + `RayonJoin`), 128 MiB `mmap` + Rayon file hashing, persistent `.bao` outboards + poisoned-peer failover, `O(log N)` Merkle-subtree sync, incremental Merkle-directory cache, SHA-256 eviction + translation bridge, zero-alloc `[u8; 32]` primitives, and 16 KiB chunked CAS dedup. Results: [`BLAKE3_100X_GAUNTLET.md`](./BLAKE3_100X_GAUNTLET.md).
9. **Adversarial Chaos Stress Suite** (`chaos_stress_suite.py`): 24-way concurrent build hammer + live source mutations, `SIGKILL` & corrupt `.rlib`/`.cas/` self-healing, Unicode/space paths + cyclic DAG rejection, 50-sample ELF64/Mach-O/PE32+ binary parser fuzzer, and 50-crate FD/RSS leak audit.
10. **21-Gate Hard Performance & Correctness Scorecard** (`gate_check.py`): machine-checked pass/fail scorecard across all arena suites. Results: [`GATE_SCORECARD.md`](./GATE_SCORECARD.md).

```bash
mantle try nix bazel_7 buck2 ninja gnumake -- python3 benchmarks/build-system-arena/rust_gauntlet.py --suite all --repeats 3 --cold-repeats 3
mantle try nix bazel_7 buck2 ninja gnumake -- python3 benchmarks/build-system-arena/cpp20_gauntlet.py --repeats 3
mantle try nix bazel_7 buck2 ninja gnumake -- python3 benchmarks/build-system-arena/realworld_gauntlet.py --repeats 5
python3 benchmarks/build-system-arena/fleet_mesh_gauntlet.py --peer-host aspen2 --closure-mb 256 --repeats 3
mantle try nix bazel_7 buck2 ninja gnumake -- python3 benchmarks/build-system-arena/polyglot_universal_gauntlet.py --repeats 3
mantle try nix bazel_7 buck2 ninja gnumake -- python3 benchmarks/build-system-arena/mantlepkgs_vs_nixpkgs_gauntlet.py --repeats 3 --gate
python3 benchmarks/build-system-arena/blake3_100x_gauntlet.py --size-mb 128 --repeats 3 --gate
python3 benchmarks/build-system-arena/chaos_stress_suite.py
python3 benchmarks/build-system-arena/gate_check.py --arena-dir benchmarks/build-system-arena --md-out benchmarks/build-system-arena/GATE_SCORECARD.md
```
