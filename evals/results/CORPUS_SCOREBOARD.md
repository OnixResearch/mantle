# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `f9cf2c410099fa0743df52f84cd47e0de1c168cc` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/7eeed39fe9141a456b3888b10243da68-mantle/bin/mantle` (blake3 `7eeed39fe9141a45`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T18:24:33Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `10` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 28 · **real devShell migrations (store paths > 0) 28** | 28 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 10.391 ms (σ 2.478) vs `nix print-dev-env --json` p50 84.698 ms (σ 15.069), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 8.15x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 14.736 ms vs `nix eval --json --expr` p50 31.555 ms, identical data, output parity PASS | 2.14x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 8.821 ms vs uncached `nix eval --json --expr` p50 31.555 ms (asymmetric cache) | 3.58x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1362.214 ms vs `nix eval drvPath` total 44008.014 ms (different work) | 32.31x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 360.819 ms (σ 31.107) vs sandboxed `nix build` p50 2735.623 ms (σ 182.145, **7.58x**, stdout parity PASS) · private-edit incremental p50 111.175 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2762.738 ms (**24.85x**, stdout parity PASS) | 7.58x / 24.85x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 33.168 ms (max 126.726 ms) vs `nix path-info -Sh` p50 43.072 ms (max 77.599 ms) across 10 packages | 1.24x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 19.177 ms, in-proc cold 3.3605810000000003 ms) · full pull 12.91 ms (2.6 MB/s, BLAKE3 PASS) vs `nix-store --dump` 33.104 ms (1.03 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 14.822 ms, in-proc cold 1.553217 ms) · full pull 23.08 ms (285.53 MB/s, BLAKE3 PASS) vs `nix-store --dump` 33.824 ms (199.25 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 18.398 ms, in-proc cold 2.090837 ms) · full pull 128.505 ms (623.38 MB/s, BLAKE3 PASS) vs `nix-store --dump` 44.662 ms (1793.63 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
