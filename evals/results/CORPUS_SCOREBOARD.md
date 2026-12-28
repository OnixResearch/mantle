# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `5b9ae8cef4691081308966ff31e50f621a9cb4ec` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/c7f16a4769f1ecbc351d0b977ddfcbbe-mantle/bin/mantle` (blake3 `c7f16a4769f1ecbc`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T07:48:47Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `10` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 28 · **real devShell migrations (store paths > 0) 28** | 28 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 18.089 ms (σ 3.765) vs `nix print-dev-env --json` p50 102.662 ms (σ 17.041), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 5.68x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 13.801 ms vs `nix eval --json --expr` p50 28.176 ms, identical data, output parity PASS | 2.04x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 6.631 ms vs uncached `nix eval --json --expr` p50 28.176 ms (asymmetric cache) | 4.25x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1520.45 ms vs `nix eval drvPath` total 44494.959 ms (different work) | 29.26x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 419.304 ms (σ 47) vs sandboxed `nix build` p50 2584.159 ms (σ 183.635, **6.16x**, stdout parity PASS) · private-edit incremental p50 96.096 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2537.077 ms (**26.4x**, stdout parity PASS) | 6.16x / 26.4x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 16.601 ms (max 119.048 ms) vs `nix path-info -Sh` p50 43.891 ms (max 57.454 ms) across 10 packages | 1.35x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 13.846 ms, in-proc cold 1.6395190000000002 ms) · full pull 11.145 ms (3.01 MB/s, BLAKE3 PASS) vs `nix-store --dump` 29.19 ms (1.17 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 13.991 ms, in-proc cold 1.552595 ms) · full pull 22.335 ms (295.05 MB/s, BLAKE3 PASS) vs `nix-store --dump` 29.222 ms (230.63 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 14.496 ms, in-proc cold 1.568555 ms) · full pull 132.62 ms (604.03 MB/s, BLAKE3 PASS) vs `nix-store --dump` 44.881 ms (1784.88 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
