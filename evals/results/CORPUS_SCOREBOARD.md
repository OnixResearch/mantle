# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `dd253f9f9ee3f1687dd309236d76ffd9a21b76b4` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/d619d30163083c82e2c56b924affc46d-mantle/bin/mantle` (blake3 `d619d30163083c82`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T16:59:56Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `35` | **Corpus BLAKE3:** `bd12c41f3227c3cc`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 12 · **real devShell migrations (store paths > 0) 12** | 12 real | 5 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 25.723 ms (σ 5.653) vs `nix print-dev-env --json` p50 253.285 ms (σ 47.548), same pinned fixture, 3 warmup + 15 runs, tool parity PASS (jaccard 1) | 9.85x | 3x | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 13.532 ms vs `nix eval --json --expr` p50 31.341 ms, identical data, output parity PASS | 2.32x | 1.5x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 7.029 ms vs uncached `nix eval --json --expr` p50 31.341 ms (asymmetric cache) | 4.46x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 91 + binary-only 3 of 100 (misses in gaps) | 94 | 90 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 2662.525 ms vs `nix eval drvPath` total 57122.477 ms (different work) | 21.45x | — | — |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs pinned nixpkgs **5/10** (ratchet floor 4; every drift listed in gaps) | 5/10 parity | 4 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 15.473 ms, in-proc cold 1.7997180000000002 ms) · full pull 13.307 ms (2.52 MB/s, BLAKE3 PASS) vs `nix-store --dump` 33.744 ms (1.01 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 17.983 ms, in-proc cold 1.573634 ms) · full pull 26.035 ms (253.12 MB/s, BLAKE3 PASS) vs `nix-store --dump` 104.801 ms (64.31 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 16.719 ms, in-proc cold 1.537095 ms) · full pull 136.994 ms (584.75 MB/s, BLAKE3 PASS) vs `nix-store --dump` 47.48 ms (1687.18 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
