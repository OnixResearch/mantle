# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `00005316f5ef0084927b4ec1e99b601bed482474` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/3a504258af6846a4ca65a02f0746a83d-mantle/bin/mantle` (blake3 `3a504258af6846a4`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T05:38:24Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `32` | **Corpus BLAKE3:** `32b2dd1eb67d3054`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 20 · **real devShell migrations (store paths > 0) 15** | 15 real | 10 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 7.129 ms (σ 4.779) vs `nix print-dev-env --json` p50 67.933 ms (σ 447.551), same pinned fixture, 1 warmup + 5 runs, tool parity PASS (jaccard 1) | 9.53x | 4x | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 9.908 ms vs `nix eval --json --expr` p50 29.235 ms, identical data, output parity PASS | 2.95x | 1.5x | PASS |
| Arm 1 Catalog eval (warm) | `mantle eval` (eval cache) p50 3.792 ms vs uncached `nix eval --json --expr` p50 29.235 ms | 7.71x | 3.5x | PASS |
| Arm 1 Search exactness | `mantle search` exact attr 91 + binary-only 3 of 100 (misses in gaps) | 94 | 90 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 2077.531 ms vs `nix eval drvPath` total 40237 ms (different work) | 19.37x | — | — |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs pinned nixpkgs **5/10** (ratchet floor 4; every drift listed in gaps) | 5/10 parity | 4 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 1014.296 ms, in-proc cold 1.854602 ms) · full pull 8.464 ms (3.97 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.176 ms (1.21 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 1012.726 ms, in-proc cold 1.526426 ms) · full pull 17.282 ms (381.32 MB/s, BLAKE3 PASS) vs `nix-store --dump` 28.103 ms (239.81 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 1013.763 ms, in-proc cold 1.842929 ms) · full pull 125.766 ms (636.95 MB/s, BLAKE3 PASS) vs `nix-store --dump` 41.917 ms (1911.09 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | min-tier range payload ratio (geomean 161.73x) · witnesses sealed 6/6 (5 with unit tests) | 2.13x | 1.5x | PASS |
