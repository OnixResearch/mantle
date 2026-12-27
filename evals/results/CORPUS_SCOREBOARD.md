# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `7876413d085a295dbae1007ca96e6131bc3c548b` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/28d231fe8724b899ff33ebf7d38b96de-mantle/bin/mantle` (blake3 `28d231fe8724b899`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T19:08:34Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `17` | **Corpus BLAKE3:** `7ee23373f13ace02`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 21 · **real devShell migrations (store paths > 0) 21** | 21 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 10.447 ms (σ 3.41) vs `nix print-dev-env --json` p50 88.986 ms (σ 37.689), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 8.52x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 0.948 (exact bin/pkg match) · mean store-pkg recall 0.123 · mean raw PATH bin Jaccard 0.42 | 0.948 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 14.148 ms vs `nix eval --json --expr` p50 29.495 ms, identical data, output parity PASS | 2.08x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 8.519 ms vs uncached `nix eval --json --expr` p50 29.495 ms (asymmetric cache) | 3.46x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1081.51 ms vs `nix eval drvPath` total 41404.699 ms (different work) | 38.28x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 385.794 ms (σ 69.205) vs sandboxed `nix build` p50 2763.42 ms (σ 151.902, **7.16x**, stdout parity PASS) · private-edit incremental p50 93.986 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2675.965 ms (**28.47x**, stdout parity PASS) | 7.16x / 28.47x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 14.841 ms (max 127.499 ms) vs `nix path-info -Sh` p50 36.5 ms (max 58.48 ms) across 10 packages | 1.17x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 13.084 ms, in-proc cold 1.3316 ms) · full pull 10.989 ms (3.05 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.778 ms (1.18 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 13.87 ms, in-proc cold 2.246186 ms) · full pull 19.627 ms (335.76 MB/s, BLAKE3 PASS) vs `nix-store --dump` 27.159 ms (248.15 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 13.34 ms, in-proc cold 1.537737 ms) · full pull 115.816 ms (691.67 MB/s, BLAKE3 PASS) vs `nix-store --dump` 38.128 ms (2101.01 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
