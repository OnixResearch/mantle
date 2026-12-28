# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `0bdf95e9dc047479f7e0252ff0dc254d981a4c55` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/7639193f7dcf69e5f4f5eb87fb1b576d-mantle/bin/mantle` (blake3 `7639193f7dcf69e5`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-28T17:04:42Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `10` | **Corpus BLAKE3:** `299bf51d7f355e0c`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 28 · **real devShell migrations (store paths > 0) 28** | 28 real | 15 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 12.204 ms (σ 2.455) vs `nix print-dev-env --json` p50 87.986 ms (σ 35.518), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1, exact store paths 3/3 via active-profile preference) | 7.21x | 4x | PASS |
| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across 8 migrated external repos (6 Nix-compared, min 4): mean declared-tool precision 1 (exact bin/pkg match) · mean store-pkg recall 1 · mean raw PATH bin Jaccard 1 | 1 prec | 0.8 | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 14.487 ms vs `nix eval --json --expr` p50 29.062 ms, identical data, output parity PASS | 2.01x | 1.75x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 6.864 ms vs uncached `nix eval --json --expr` p50 29.062 ms (asymmetric cache) | 4.23x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 96 + binary-only 2 of 100 (misses in gaps) | 98 | 95 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 1466.129 ms vs `nix eval drvPath` total 48126.755 ms (different work) | 32.83x | — | — |
| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | 3 salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 501.28 ms (σ 322.453) vs sandboxed `nix build` p50 3072.091 ms (σ 3587.435, **6.13x**, stdout parity PASS) · private-edit incremental p50 88.575 ms (3 downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 2686.2 ms (**30.33x**, stdout parity PASS) | 6.13x / 30.33x (info) | 3 runs + parity | PASS |
| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 19.036 ms (max 127.045 ms) vs `nix path-info -Sh` p50 36.276 ms (max 56.44 ms) across 10 packages | 1.15x | — | PASS |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **10/10** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | 10/10 parity | 7 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 18.448 ms, in-proc cold 1.663443 ms) · full pull 12.612 ms (2.66 MB/s, BLAKE3 PASS) vs `nix-store --dump` 29.174 ms (1.17 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 14.708 ms, in-proc cold 1.560931 ms) · full pull 21.273 ms (309.78 MB/s, BLAKE3 PASS) vs `nix-store --dump` 29.008 ms (232.33 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 17.59 ms, in-proc cold 1.734717 ms) · full pull 130.619 ms (613.29 MB/s, BLAKE3 PASS) vs `nix-store --dump` 43.153 ms (1856.36 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
