# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `0aa7e14128b56d1d60fc0aec438748fed17fe0dc` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/9537ac1b4b5feb989d62637861ff3031-mantle/bin/mantle` (blake3 `9537ac1b4b5feb98`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T18:00:23Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `26` | **Corpus BLAKE3:** `5a0f4b3650dcfc48`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 18 · **real devShell migrations (store paths > 0) 18** | 18 real | 5 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 10.146 ms (σ 0.879) vs `nix print-dev-env --json` p50 70.08 ms (σ 2.076), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3) | 6.91x | 3x | PASS |
| Arm 0 Migrated DevShell diff *(informational)* | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 6 migrated external repos (5 Nix-compared): mean declared-tool precision 0.771 · mean raw PATH bin Jaccard 0.486 | 0.771 prec | — | — |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 12.834 ms vs `nix eval --json --expr` p50 27.539 ms, identical data, output parity PASS | 2.15x | 1.5x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 6.625 ms vs uncached `nix eval --json --expr` p50 27.539 ms (asymmetric cache) | 4.16x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 91 + binary-only 3 of 100 (misses in gaps) | 94 | 90 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 2352.49 ms vs `nix eval drvPath` total 45165.797 ms (different work) | 19.2x | — | — |
| Arm 2 Cold + Incremental C++20 Compile | uncached 4-target C++20 DAG (3 `.so` + 1 bin, salted): cold `mantle elf cpp-build` 319.494 ms vs `nix build` 2557.672 ms (**8.01x**, stdout parity PASS) · private-edit incremental 73.093 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` 2631.008 ms (**36x**, stdout parity PASS) | 8.01x / 36x | — | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 16.155 ms (max 110.567 ms) vs `nix path-info -Sh` p50 36.496 ms (max 62.793 ms) across 10 packages | 1.36x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs pinned nixpkgs **8/10** (ratchet floor 4; every drift listed in gaps) | 8/10 parity | 4 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 14.042 ms, in-proc cold 1.796533 ms) · full pull 11.011 ms (3.05 MB/s, BLAKE3 PASS) vs `nix-store --dump` 27.363 ms (1.24 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 14.032 ms, in-proc cold 1.924824 ms) · full pull 20.601 ms (319.88 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.15 ms (239.41 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 15.438 ms, in-proc cold 1.59814 ms) · full pull 127.902 ms (626.31 MB/s, BLAKE3 PASS) vs `nix-store --dump` 49.393 ms (1621.84 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
