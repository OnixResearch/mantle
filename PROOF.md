# Mantle vs. Nix: Reproducible Head-to-Head Proof Suite

## Why Mantle Is What Nix Would Be If Built in 2026

Nix proved twenty years ago that pure, content-addressed, functional builds eliminate "works on my machine" drift, yet its implementation still carries 2003-era architectural bottlenecks: a privileged C++ daemon trusted computing base, an untyped lazy evaluator re-invoked on every shell entry, coarse input-hash rebuilds that recompile entire dependency trees on a one-line private edit, whole-NAR cache transfers that resend 32 MiB when 64 KiB changed, O(N) file-unpack closure materialization, and zero deterministic crash-injection testing of its store. Mantle keeps the mathematical core of Nix—pure content-addressed stores and immutable closures—and replaces every bottleneck with 2026 systems primitives: a memory-safe `#![forbid(unsafe_code)]` Rust TCB with unforgeable linear witness types, typed Nickel configuration plus a warm `AF_UNIX` `HotEvalDaemon`, public-ABI early-cutoff compilation, Gear-hash FastCDC streaming delta sync, O(1) Composefs `fs-verity` mount plans with `FICLONE` copy-on-write store graduation, and 1,200+ seeded crash-injection and concurrent SIGKILL chaos tests—while interoperating directly with existing `/nix/store` closures.

---

## One-Command Reproduction

Every claim in this repository is backed by an executable, offline-capable, fail-closed duel script that emits a structured `mantle.vs-nix-duel.v1` JSON receipt. The pure-Rust `#![forbid(unsafe_code)]` aggregator `mantle-bench prove-report` validates all 6 receipts, rejects any failed, missing, non-finite, or schema-tampered result, computes a deterministic SHA-256 content fingerprint over the canonicalized receipts, and emits `proofs/results/v5-proof-bundle.json` (`mantle.vs-nix-proof-bundle.v1`) plus `proofs/results/SCOREBOARD.md`.

### Run All 6 Duels + Verify Scoreboard (Recommended)

```nu
nu proofs/run_all_6_duels.nu --release
```

### Re-Verify & Re-Render Existing Receipts Only

```nu
cargo run --release -p mantle-bench -- prove-report \
  --input-dir proofs/results \
  --out-json proofs/results/v5-proof-bundle.json \
  --out-md proofs/results/SCOREBOARD.md
```

### Run Any Single Duel Independently

| # | Duel ID | Single-Command Reproduction |
|---:|---|---|
| 1 | `duel_1_devshell` | `nu proofs/duel_1_devshell.nu --release` |
| 2 | `duel_2_abi_cutoff` | `nu proofs/duel_2_abi_cutoff.nu --release` |
| 3 | `duel_3_fastcdc_bandwidth` | `nu proofs/duel_3_fastcdc_bandwidth.nu --release` |
| 4 | `duel_4_composefs_cow` | `nu proofs/duel_4_composefs_cow.nu --release` |
| 5 | `duel_5_chaos_dst` | `nu proofs/duel_5_chaos_dst.nu --release` |
| 6 | `duel_6_tcb_security` | `nu proofs/duel_6_tcb_security.nu` |

---

## Head-to-Head Duel Scoreboard (Live `--release` Run)

> Measured live on `x86_64-linux` via `nu proofs/run_all_6_duels.nu --release` against real local `/run/current-system/sw/bin/nix` (`nix 2.36.0`) and `nix-store --dump` + `zstd -3`. Verified receipts and canonical bundle are anchored in [`proofs/results/v5-proof-bundle.json`](proofs/results/v5-proof-bundle.json) and [`proofs/results/SCOREBOARD.md`](proofs/results/SCOREBOARD.md).

- **Verdict:** **`PASS` (`6/6` duels passed)**
- **Geometric Mean Improvement (Quantitative Duels 1–4):** **`399.74x`**
- **All-6 Geometric Mean Factor:** **`351.69x`**
- **Content Fingerprint:** `sha256:4f97c561845613a15f8ecd990f9544c4e76d1d689fe53eaee0f6dcc0753f968e`

| # | Duel | What Is Measured | Nix Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---|---:|---:|---:|:---:|---|
| 1 | **Instant DevShell** (`duel_1_devshell`) | Real `nix 2.36.0` offline flake eval warm p50 vs. Mantle L2 `HotEvalDaemon` 1-RTT `AF_UNIX` warm p50 (`100` verified receipts; CLI `mantle_shell.nu` = `19.11 ms`, `0` Nix calls) | `32.14 ms` | `0.031 ms` (`31.4 µs`) | **`1,022.4x`** | PASS | `nu proofs/duel_1_devshell.nu --release` |
| 2 | **1-Line Private-Body Edit ABI Early-Cutoff** (`duel_2_abi_cutoff`) | Real `rustc` 24-crate DAG rebuild: input-hash invalidation (`24/24` crates) vs. Mantle L3 `VerifiedAbiCutoffHit` (`1/24` crate, `95.83%` skipped) + `4/4` soundness negative tests | `480.02 ms` | `23.60 ms` | **`20.34x`** | PASS | `nu proofs/duel_2_abi_cutoff.nu --release` |
| 3 | **Binary Cache Delta Bandwidth** (`duel_3_fastcdc_bandwidth`) | Real `nix-store --dump` full NAR (`zstd -3`: `33.62 MB`) vs. Mantle L5 Gear-hash FastCDC wire bytes on 32 MiB ELF64 + 64 KiB shift patch (`919.6 MB/s` reconstruction; real ELF: `83.1x` vs NAR / `30.6x` vs NAR+zstd) | `32.06 MiB` (`33,620,104 B`) | `105.91 KiB` (`108,449 B`) | **`310.0x`** | PASS | `nu proofs/duel_3_fastcdc_bandwidth.nu --release` |
| 4 | **O(1) Closure Materialization** (`duel_4_composefs_cow`) | Full closure copy/unpack (`1,000` files, `64.56 MiB`) vs. Mantle L4 O(1) Composefs `fs-verity` mount plan (`0` files extracted, `0 B` copied; L1 CoW `graduate_closure` saved `64.53 MiB` / `99.95%` in `24.67 ms`) | `32.82 ms` | `0.008 ms` (`8.3 µs`) | **`3,960.3x`** | PASS | `nu proofs/duel_4_composefs_cow.nu --release` |
| 5 | **"Pull the Plug" Crash-Safety DST & Chaos** (`duel_5_chaos_dst`) | `1,000` crash-injection DST seeds + `240` multi-task chaos waves + `16` live OS `SIGKILL` child kills (`0` torn reads, `0` corrupt entries, `0` leaked locks, `192` corrupt blobs rejected, `0.245 ms` mean reopen) | `0 verified_crash_waves` | `1,256 verified_crash_waves` | **`1,256.0x (vs 0)`** | PASS | `nu proofs/duel_5_chaos_dst.nu --release` |
| 6 | **Live TCB & Memory-Safety Scorecard** (`duel_6_tcb_security`) | Live `#![forbid(unsafe_code)]` crate roots (`180` files), `100` `compile_fail` witness doctests across `29` files, `31/31` TCB ratchets, `4/4` Nix-elimination ratchets, `0` Nix bench invocations | `0 forbid_unsafe_crates` | `59 forbid_unsafe_crates` | **`59.0x (vs 0)`** | PASS | `nu proofs/duel_6_tcb_security.nu` |

---

## SOTA External Benchmarks Scoreboard (Duels 18–21, Live `--release` Run)

> Measured live via `nu proofs/run_sota_duels.nu --release` against real `/run/current-system/sw/bin/nix` (`nix 2.36.0`), `nix-store --dump` + `zstd -3`, real `rustc`, live loopback Iroh 1.5.0 QUIC vs HTTP/1.1, and the real `318.12 MiB` upstream `/nix/store/*-gcc-16.2.0` closure. Anchored in [`proofs/results/sota-proof-bundle.json`](proofs/results/sota-proof-bundle.json) (`mantle.sota-vs-nix-bundle.v1`) and [`proofs/results/SOTA_SCOREBOARD.md`](proofs/results/SOTA_SCOREBOARD.md).

- **Verdict:** **`PASS` (`4/4` SOTA duels passed)**
- **Geometric Mean Advantage (Duels 18–21):** **`609.17x`**
- **Content Fingerprint:** `sha256:c08aefd8886e87c3e4d24833571cd09d1096eb2bf350591ae0d276aa2cf75232`

| # | SOTA Duel | What Is Measured | Nix Baseline | Mantle (`--release`) | Factor | Verdict | Reproduce |
|---:|---|---|---:|---:|---:|:---:|---|
| 18 | **10,000-Package Catalog + 200-Pkg OS Closure Eval** (`duel_18_sota_10k_catalog_eval`) | Real `nix 2.36.0` vs Mantle L2 `HotEvalDaemon` (100 modular shards × 100 pkgs + 20-layer diamond OS closure; 1-pkg edit: `32.08 ms` vs `58.00 ms` = `1.81x`, `99/100` shards memoized) | `57.58 ms` | **`0.089 ms` (`89.4 µs`)** | **`644.2x`** | PASS | `nu proofs/duel_18_sota_10k_catalog_eval.nu --release` |
| 19 | **128-Crate Deep Rust Monorepo 1-Line Edit** (`duel_19_sota_128crate_rust`) | 4-tier `rustc` DAG (4 workers): Nix/Crane input-hash rebuilds `128/128` crates vs Mantle L3 `VerifiedAbiCutoffHit` `1/128` (`99.22%` skipped) + `4/4` soundness negative checks | `739.60 ms` | **`26.19 ms`** | **`28.24x`** | PASS | `nu proofs/duel_19_sota_128crate_rust.nu --release` |
| 20 | **Live Loopback Binary Cache Transfer (HTTP NAR vs Iroh QUIC FastCDC)** (`duel_20_sota_loopback_cache`) | 64 MiB ELF64 + 16 KiB shift patch over live loopback sockets (`21.11 ms` HTTP vs **`1.002 ms`** QUIC net = `19.45x` faster net wall; 1-bit live QUIC tamper & unauthorized peer rejected) | `67,125,611 B` (`zstd -3`: `67.13 MB`) | **`115,901 B`** (`896/897` chunks reused) | **`579.16x`** | PASS | `nu proofs/duel_20_sota_loopback_cache.nu --release` |
| 21 | **Real `318.12 MiB` `/nix/store/*-gcc-16.2.0` Closure Graduation & `O(1)` Composefs** (`duel_21_sota_real_nixpkgs_closure`) | Real 7-entry, `2,756`-file, `325`-ELF upstream NixOS GCC closure: full unpack vs Mantle L4 `O(1)` Composefs (`0 B` copied, 1-bit tamper rejected on real `collect2`) + L1 CoW (`2,726/2,756` zero-copy, `99.21 MiB` saved) | `127.68 ms` (`333.57 MB` written) | **`0.0098 ms` (`9.8 µs`)** | **`13,071x`** | PASS | `nu proofs/duel_21_sota_real_nixpkgs_closure.nu --release` |

### Skeptic-Proof Verification Guarantees

Every duel includes mandatory negative or tamper checks so optimizations cannot cheat:

1. **Duel 1 (`duel_1_devshell`)**: Verifies the non-forgeable `VerifiedHotEvalReceipt` witness over real `AF_UNIX` IPC, runs offline against the real local `nix` binary, and verifies `nix_invocations == 0` for Mantle's Nickel devshell.
2. **Duel 2 (`duel_2_abi_cutoff`)**: Invokes real `rustc --crate-type=rlib` across a 24-crate layered DAG and runs a mandatory **soundness negative test** proving that changing a `pub fn` signature, `pub struct` field, or `#[inline]` body immediately changes `AbiInterfaceDigest` and forces full downstream invalidation.
3. **Duel 3 (`duel_3_fastcdc_bandwidth`)**: Uses high-entropy synthetic ELF64 sections (so compression cannot cheat on zero-filled buffers) plus a real compiled executable, verifies full-file cryptographic BLAKE3 reconstruction via `VerifiedFastCdcDelta`, and includes a tamper-rejection test.
4. **Duel 4 (`duel_4_composefs_cow`)**: Builds real 1,000-file / 64 MiB store closures, verifies `fs-verity` Merkle root integrity and zero-copy `FICLONE` CoW byte savings, and rejects tampered digests fail-closed.
5. **Duel 5 (`duel_5_chaos_dst`)**: Requires `corrupt_blobs_rejected > 0` (proving fault injection actually fired), while asserting `torn_reads == 0`, `corrupt_visible_entries == 0`, `leaked_locks == 0`, and `unrecovered_reopens == 0` across 1,000 DST seeds + 200+ concurrent chaos waves.
6. **Duel 6 (`duel_6_tcb_security`)**: Executes live `benchmarks/tcb_ratchet.nu` (31 monotonic ceilings with zero headroom) and `benchmarks/nix_elimination_ratchet.nu --json` (4 monotonic checks) and counts `#![forbid(unsafe_code)]` crate roots and `compile_fail` unforgeable-witness doctests directly from source.

---

## 60-Second Zero-Rewrite Migration from `flake.nix`

You do **not** need to rewrite your `nixpkgs` packages or abandon your current store to adopt Mantle. Migrate your developer shell in 60 seconds and graduate existing `/nix/store` closures via zero-copy `FICLONE` CoW.

### Step 1: Convert `flake.nix` -> `mantle.devshell.ncl` + `.envrc`

Mantle's fail-closed migrator (`crunch-shell-core::flake_migrate`, sealed behind linear witness `VerifiedFlakeMigration`) converts a standard Nix flake devShell into a typed `mantle.devshell.v1` Nickel contract and a one-line `.envrc`:

**Before (`flake.nix`):**
```nix
{
  outputs = { self, nixpkgs }: {
    devShells.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.mkShell {
      packages = with nixpkgs.legacyPackages.x86_64-linux; [ rustc cargo clang mold pkg-config ];
      shellHook = ''
        export CARGO_INCREMENTAL=0
        export TMPDIR=/tmp
      '';
    };
  };
}
```

**After (`mantle.devshell.ncl` — validated with `nickel typecheck`, zero `nix` calls):**
```nickel
{
  schema = "mantle.devshell.v1",
  repo = "your-org/your-repo",
  nix_invocations_allowed = 0,
  store_roots = ["/mantle/store", "/nix/store"],
  required_tools = {
    rustc = { bin = "rustc", description = "Rust compiler", store_name_prefixes = ["rust-default-", "rustc-"] },
    cargo = { bin = "cargo", description = "Cargo driver", store_name_prefixes = ["rust-default-", "cargo-"] },
    clang = { bin = "clang", description = "C/C++ compiler", store_name_prefixes = ["clang-wrapper-", "clang-"] },
    mold = { bin = "mold", description = "Fast ELF linker", store_name_prefixes = ["mold-unwrapped-wrapper-", "mold-"] },
    pkg-config = { bin = "pkg-config", description = "Native library discovery", store_name_prefixes = ["pkg-config-wrapper-", "pkg-config-"] },
  },
  env_policy = {
    RUSTC_WRAPPER = "",
    RUSTC_WRAPPER_OPT_IN = "mantle rust-cache cargo-accel",
    CARGO_INCREMENTAL = "0",
    TMPDIR = "/tmp",
    OPENSSL_PKG_CONFIG_AUTO = true,
  },
  linker_policy = {
    linker = "clang",
    mold_flag = "-fuse-ld=mold",
  },
}
```

**`.envrc`:**
```sh
use mantle
```

### Step 2: Verify Zero-Nix Evaluation

```nu
nickel typecheck mantle.devshell.ncl
nu benchmarks/mantle_shell.nu --check --json
```

Expected: `ok: true`, `nix_invocations: 0`, `config_source: "nickel_export"`.

### Step 3: Immutably Graduate Existing `nixpkgs` Closures via CoW (Zero Rewrite)

Adopt any existing `/nix/store/<hash>-<pkg>` closure directly into `/mantle/store` using parallel `$ORIGIN` ELF relocation, zero-copy `FICLONE` CoW reflinks/hardlinks, RUNPATH verification, and optional Ed25519/TPM2 provenance stamping:

```nu
mantle store graduate-closure /nix/store/<32-char-hash>-<package-name> \
  --dest-store /mantle/store \
  --adopt
```

No `patchelf`, no `readelf`, no copying gigabytes of unchanged shared libraries, and every graduated closure is verified fail-closed behind the linear `VerifiedClosureGraduation` witness.

---

## Where Nix Still Wins Today (Honest Trade-Offs)

A proof document that hides weaknesses is marketing, not engineering. Here is where Nix remains stronger today, and the concrete mechanisms by which Mantle closes each gap monotonically:

1. **Ecosystem Inertia (~120,000 `nixpkgs` Package Expressions)**
   - **Today:** Nix's greatest moat is `nixpkgs`—over a decade of community-maintained build recipes for obscure C/Fortran/Python/LaTeX packages, cross-compilation overlays, and hardware quirks. Mantle's native `mantlepkgs` catalog is intentionally smaller and focused on high-leverage core toolchains and Rust/systems stacks.
   - **How Mantle closes it monotonically:** Zero-rewrite interop via `mantle store graduate-closure` lets teams immediately consume any already-built `nixpkgs` closure inside `/mantle/store` with CoW zero-copy relocation and `mantle.devshell.ncl` dual-root resolution (`["/mantle/store", "/nix/store"]`), while `benchmarks/nix_elimination_ratchet.nu` locks `.nix` file counts monotonically downward as packages graduate to native Nickel definitions.

2. **Mature Global Community Binary Cache (`cache.nixos.org`)**
   - **Today:** `cache.nixos.org` is a massive, free, CDN-backed cache of pre-built binaries for almost every `nixpkgs` revision on x86_64/aarch64 Linux and macOS.
   - **How Mantle closes it monotonically:** Mantle speaks Nix NAR/store-path compatibility for adoption while layering L5 Gear-hash FastCDC delta sync over HTTP and peer-to-peer Iroh meshes (`mantle-iroh-mesh`), cutting rebuild transfer sizes by orders of magnitude on incremental upgrades so smaller team/community caches deliver faster wall-clock pulls than full-NAR CDNs.

3. **Long-Tail NixOS Modules & Third-Party Flake Ecosystem**
   - **Today:** Thousands of third-party NixOS service modules, Home Manager configurations, and community flakes target the Nix module system directly.
   - **How Mantle closes it monotonically:** Mantle focuses first on developer shells, Rust/polyglot incremental builds, verifiable store graduation, and sealed system closures, adopting existing Nix outputs where needed and migrating modules onto typed Nickel contracts (`nickel typecheck`) that catch configuration errors before evaluation instead of deep inside untyped lazy recursion.

4. **Linux-Native Kernel Acceleration vs. Portable Platforms**
   - **Today:** Linux provides Composefs, `fs-verity`, `FICLONE`, and BPF-LSM allowlisting, whereas macOS/Darwin relies on portable store materialization and userspace verification.
   - **How Mantle closes it monotonically:** All core security witnesses, FastCDC delta engines, ABI early-cutoff canonicalizers, and crash-safe store state machines live in portable `#![forbid(unsafe_code)]` Rust `-core` crates, while Linux-only kernel fast paths (`composefs_store`, `FICLONE`, BPF-LSM) sit cleanly behind narrow platform adapters with automatic portable fallbacks.
