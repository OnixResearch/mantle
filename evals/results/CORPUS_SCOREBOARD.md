# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `15cf67fcceb01133af1b97cb3cbf8a2e537838b6` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/4479d69d6a95f153303f88b439f40bd9-mantle/bin/mantle` (blake3 `4479d69d6a95f153`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T12:21:33Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `11` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 27 · **real devShell migrations (store paths > 0) 27** | 27 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 23.159 ms (σ 6.207) vs `nix print-dev-env --json` p50 172.19 ms (σ 16.384), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 7.44x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 48.87 ms vs `nix eval --json --expr` p50 140.022 ms, identical data, output parity PASS | 2.87x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 20.138 ms vs uncached `nix eval --json --expr` p50 140.022 ms (asymmetric cache) | 6.95x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 3243.579 ms vs `nix eval drvPath` total 69730.785 ms (different work) | 21.5x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 1162.263 ms (σ 1180.689) vs sandboxed `nix build` p50 4129.416 ms (σ 12134.905, **3.55x**, stdout parity PASS) · private-edit incremental p50 259.604 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 3122.341 ms (**12.03x**, stdout parity PASS) | 3.55x / 12.03x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 138.736 ms (max 664.33 ms) vs `nix path-info -Sh` p50 169.664 ms (max 415.47 ms) across 10 packages | 1.01x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 17.304 ms, in-proc cold 1.868258 ms) · full pull 14.362 ms (2.34 MB/s, BLAKE3 PASS) vs `nix-store --dump` 44.097 ms (0.77 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 18.681 ms, in-proc cold 1.79999 ms) · full pull 28.899 ms (228.03 MB/s, BLAKE3 PASS) vs `nix-store --dump` 40.067 ms (168.2 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 17.609 ms, in-proc cold 1.932158 ms) · full pull 134.787 ms (594.32 MB/s, BLAKE3 PASS) vs `nix-store --dump` 53.323 ms (1502.3 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
