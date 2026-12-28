# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `c57f7581c22970908deaa51dab0dbe42bc9dc1f7` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/f3280b1c81bb1fea20131cd2f58b5400-mantle/bin/mantle` (blake3 `f3280b1c81bb1fea`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T22:20:11Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `11` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 27 · **real devShell migrations (store paths > 0) 27** | 27 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 11.755 ms (σ 3.722) vs `nix print-dev-env --json` p50 122.667 ms (σ 22.74), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 10.44x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (5 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 17.782 ms vs `nix eval --json --expr` p50 57.419 ms, identical data, output parity PASS | 3.23x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 10.34 ms vs uncached `nix eval --json --expr` p50 57.419 ms (asymmetric cache) | 5.55x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1636.037 ms vs `nix eval drvPath` total 48292.888 ms (different work) | 29.52x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 577.961 ms (σ 48.032) vs sandboxed `nix build` p50 3881.338 ms (σ 4029.771, **6.72x**, stdout parity PASS) · private-edit incremental p50 204.736 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 3843.451 ms (**18.77x**, stdout parity PASS) | 6.72x / 18.77x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 29.644 ms (max 217.175 ms) vs `nix path-info -Sh` p50 52.271 ms (max 68.954 ms) across 10 packages | 1.02x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 20.535 ms, in-proc cold 2.144466 ms) · full pull 18.687 ms (1.8 MB/s, BLAKE3 PASS) vs `nix-store --dump` 37.367 ms (0.91 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 24.127 ms, in-proc cold 2.43889 ms) · full pull 30.118 ms (218.8 MB/s, BLAKE3 PASS) vs `nix-store --dump` 63.293 ms (106.48 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 21.039 ms, in-proc cold 2.0842539999999996 ms) · full pull 156.488 ms (511.9 MB/s, BLAKE3 PASS) vs `nix-store --dump` 47.612 ms (1682.5 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
