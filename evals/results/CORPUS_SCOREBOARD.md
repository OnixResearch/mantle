# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `29c59485dbeae6dcbc6052a389bac54aae75da72` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/98cc999d2a8445667685de48822c5ad1-mantle/bin/mantle` (blake3 `98cc999d2a844566`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T04:43:05Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `12` | **Corpus BLAKE3:** `cdadaffacf14dbe6`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 27 · **real devShell migrations (store paths > 0) 26** | 26 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 10.215 ms (σ 2.431) vs `nix print-dev-env --json` p50 75.297 ms (σ 48.236), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 7.37x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (5 Nix-compared, min 4): mean declared-tool precision 0.986 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 0.986 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 14.183 ms vs `nix eval --json --expr` p50 35.836 ms, identical data, output parity PASS | 2.53x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 7.064 ms vs uncached `nix eval --json --expr` p50 35.836 ms (asymmetric cache) | 5.07x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1479.447 ms vs `nix eval drvPath` total 54949.334 ms (different work) | 37.14x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 409.262 ms (σ 94.801) vs sandboxed `nix build` p50 2991.403 ms (σ 144.227, **7.31x**, stdout parity PASS) · private-edit incremental p50 128.747 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2737.27 ms (**21.26x**, stdout parity PASS) | 7.31x / 21.26x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 20.681 ms (max 126.03 ms) vs `nix path-info -Sh` p50 52.153 ms (max 82.678 ms) across 10 packages | 1.5x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 22.423 ms, in-proc cold 2.35307 ms) · full pull 13.366 ms (2.51 MB/s, BLAKE3 PASS) vs `nix-store --dump` 32.963 ms (1.03 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 20.626 ms, in-proc cold 1.886343 ms) · full pull 30.324 ms (217.32 MB/s, BLAKE3 PASS) vs `nix-store --dump` 30.38 ms (221.84 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 18.389 ms, in-proc cold 1.796404 ms) · full pull 153.983 ms (520.23 MB/s, BLAKE3 PASS) vs `nix-store --dump` 43.832 ms (1827.6 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
