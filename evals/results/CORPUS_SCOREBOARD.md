# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `3cdbc04e2e2a219854260f5ce73a554db3767044` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/c867b2ef092b86048eb088ef954fa1af-mantle/bin/mantle` (blake3 `c867b2ef092b8604`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T18:35:51Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `18` | **Corpus BLAKE3:** `b5af66112c7cafc6`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 20 · **real devShell migrations (store paths > 0) 20** | 20 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 9.962 ms (σ 0.899) vs `nix print-dev-env --json` p50 67.935 ms (σ 2.422), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3) | 6.82x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared): mean declared-tool precision 0.948 · mean raw PATH bin Jaccard 0.42 | 0.948 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 13.757 ms vs `nix eval --json --expr` p50 28.843 ms, identical data, output parity PASS | 2.1x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 6.992 ms vs uncached `nix eval --json --expr` p50 28.843 ms (asymmetric cache) | 4.13x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 941.946 ms vs `nix eval drvPath` total 40051.992 ms (different work) | 42.52x | — | — |
| Arm 2 Cold + Incremental C++20 Compile | uncached 4-target C++20 DAG (3 `.so` + 1 bin, salted): cold `mantle elf cpp-build` 307.432 ms vs `nix build` 2670.06 ms (**8.69x**, stdout parity PASS) · private-edit incremental 79.874 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` 2566.174 ms (**32.13x**, stdout parity PASS) | 8.69x / 32.13x | 2.5x / 10x | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 14.827 ms (max 46.197 ms) vs `nix path-info -Sh` p50 43.613 ms (max 56.387 ms) across 10 packages | 2.32x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs pinned nixpkgs **10/10** (ratchet floor 7; every drift listed in gaps) | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 13.874 ms, in-proc cold 1.436407 ms) · full pull 10.712 ms (3.13 MB/s, BLAKE3 PASS) vs `nix-store --dump` 27.879 ms (1.22 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 13.451 ms, in-proc cold 1.719227 ms) · full pull 19.123 ms (344.61 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.446 ms (236.92 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 14.125 ms, in-proc cold 1.329837 ms) · full pull 119.393 ms (670.95 MB/s, BLAKE3 PASS) vs `nix-store --dump` 39.887 ms (2008.36 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
