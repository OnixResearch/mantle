# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `7ce824c8d5b50308014427baaa667e45ce37b632` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/e6e00dc647c05d658c14dd2deb94d1ca-mantle/bin/mantle` (blake3 `e6e00dc647c05d65`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T22:05:26Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `17` | **Corpus BLAKE3:** `2c5e45fbeb0b7774`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 21 · **real devShell migrations (store paths > 0) 21** | 21 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 10.818 ms (σ 4.112) vs `nix print-dev-env --json` p50 89.049 ms (σ 29.136), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 8.23x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 0.948 (exact bin/pkg match) · mean store-pkg recall 0.123 · mean raw PATH bin Jaccard 0.42 | 0.948 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 13.495 ms vs `nix eval --json --expr` p50 32.149 ms, identical data, output parity PASS | 2.38x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 7.023 ms vs uncached `nix eval --json --expr` p50 32.149 ms (asymmetric cache) | 4.58x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1107.438 ms vs `nix eval drvPath` total 44459.757 ms (different work) | 40.15x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 400.279 ms (σ 31.338) vs sandboxed `nix build` p50 3418.268 ms (σ 77.45, **8.54x**, stdout parity PASS) · private-edit incremental p50 105.809 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 3383.566 ms (**31.98x**, stdout parity PASS) | 8.54x / 31.98x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 19.668 ms (max 164.24 ms) vs `nix path-info -Sh` p50 41.038 ms (max 56.316 ms) across 10 packages | 0.97x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 15.811 ms, in-proc cold 2.135749 ms) · full pull 10.904 ms (3.08 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.291 ms (1.2 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 16.526 ms, in-proc cold 2.2603530000000003 ms) · full pull 20.665 ms (318.89 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.706 ms (234.77 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 16.515 ms, in-proc cold 1.718866 ms) · full pull 123.711 ms (647.53 MB/s, BLAKE3 PASS) vs `nix-store --dump` 45.157 ms (1773.97 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
