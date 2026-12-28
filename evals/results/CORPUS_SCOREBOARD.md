# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `72fadde1475c413087c17805648fd60836f02a3e` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/0a0512945ebe494477b9e5ade010d4bc-mantle/bin/mantle` (blake3 `0a0512945ebe4944`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T07:09:54Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `10` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 28 · **real devShell migrations (store paths > 0) 28** | 28 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 13.215 ms (σ 4.287) vs `nix print-dev-env --json` p50 89.094 ms (σ 13.66), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 6.74x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 0.998 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 15.852 ms vs `nix eval --json --expr` p50 65.851 ms, identical data, output parity PASS | 4.15x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 9.716 ms vs uncached `nix eval --json --expr` p50 65.851 ms (asymmetric cache) | 6.78x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1829.024 ms vs `nix eval drvPath` total 52241.662 ms (different work) | 28.56x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 461.002 ms (σ 118.751) vs sandboxed `nix build` p50 5972.249 ms (σ 3583.775, **12.95x**, stdout parity PASS) · private-edit incremental p50 114.967 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 3451.417 ms (**30.02x**, stdout parity PASS) | 12.95x / 30.02x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 33.445 ms (max 219.549 ms) vs `nix path-info -Sh` p50 75.329 ms (max 119.726 ms) across 10 packages | 1.37x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 15.398 ms, in-proc cold 1.914084 ms) · full pull 12.155 ms (2.76 MB/s, BLAKE3 PASS) vs `nix-store --dump` 37.091 ms (0.92 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 12.905 ms, in-proc cold 1.513672 ms) · full pull 21.421 ms (307.64 MB/s, BLAKE3 PASS) vs `nix-store --dump` 40.753 ms (165.37 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 16.243 ms, in-proc cold 2.018681 ms) · full pull 141.899 ms (564.53 MB/s, BLAKE3 PASS) vs `nix-store --dump` 85.873 ms (932.86 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
