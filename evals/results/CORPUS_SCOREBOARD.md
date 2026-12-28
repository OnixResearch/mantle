# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `472d4f1bf87d0c850b66bf3de104cbbf48e33dcb` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/40f88b370240b22fb9a8855928ac3bf9-mantle/bin/mantle` (blake3 `40f88b370240b22f`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T23:42:36Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `9` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 29 · **real devShell migrations (store paths > 0) 29** | 29 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 12.303 ms (σ 2.058) vs `nix print-dev-env --json` p50 76.385 ms (σ 2.598), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 6.21x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 0.806 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 0.966 | 0.806 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 18.337 ms vs `nix eval --json --expr` p50 42.412 ms, identical data, output parity PASS | 2.31x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 11.487 ms vs uncached `nix eval --json --expr` p50 42.412 ms (asymmetric cache) | 3.69x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1599.225 ms vs `nix eval drvPath` total 56124.156 ms (different work) | 35.09x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 440.032 ms (σ 691.915) vs sandboxed `nix build` p50 4221.21 ms (σ 3120.506, **9.59x**, stdout parity PASS) · private-edit incremental p50 177.379 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2978.11 ms (**16.79x**, stdout parity PASS) | 9.59x / 16.79x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 42.263 ms (max 133.409 ms) vs `nix path-info -Sh` p50 58.47 ms (max 196.077 ms) across 10 packages | 1.45x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 15.527 ms, in-proc cold 1.771977 ms) · full pull 15.099 ms (2.22 MB/s, BLAKE3 PASS) vs `nix-store --dump` 38.718 ms (0.88 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 18.08 ms, in-proc cold 1.989977 ms) · full pull 19.795 ms (332.91 MB/s, BLAKE3 PASS) vs `nix-store --dump` 149.179 ms (45.18 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 18.698 ms, in-proc cold 1.74127 ms) · full pull 152.593 ms (524.97 MB/s, BLAKE3 PASS) vs `nix-store --dump` 70.162 ms (1141.75 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
