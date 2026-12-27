# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Commit:** `a64e3493dd7466bf29359246d81726bca8538988` | **Mantle:** `/home/brittonr/.local/share/mantle/user-store/73cced0d5e6e3f6498686623fb67a814-mantle/bin/mantle` (blake3 `73cced0d5e6e3f64`) | **Nix:** `nix (Nix) 2.36.0` | **Host:** `britton-desktop` | **UTC:** `2026-12-27T15:54:24Z`

**Measured Mantle Nix invocations:** `0` (counting shim + /proc watch) | **Violations:** `0` | **Gaps:** `35` | **Corpus BLAKE3:** `6ccce74cbaf06ae4`

Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.

| Arm | Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 Repos | 40 trialled (20 pilot + 20 seeded stratified non-pilot): cloned 40 · flake 36 · onboard 40 · migrate exit-0 12 · **real devShell migrations (store paths > 0) 12** | 12 real | 5 | PASS |
| Arm 0 DevShell activation | `mantle shell --print-env json` p50 12.061 ms (σ 3.773) vs `nix print-dev-env --json` p50 146.963 ms (σ 499.416), same pinned fixture, 1 warmup + 5 runs, tool parity PASS (jaccard 1) | 12.18x | 3x | PASS |
| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 13.751 ms vs `nix eval --json --expr` p50 32.281 ms, identical data, output parity PASS | 2.35x | 1.5x | PASS |
| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 8.553 ms vs uncached `nix eval --json --expr` p50 32.281 ms (asymmetric cache) | 3.77x | — | — |
| Arm 1 Search exactness | `mantle search` exact attr 91 + binary-only 3 of 100 (misses in gaps) | 94 | 90 | PASS |
| Arm 1 Indexed lookup *(informational)* | `mantle search` total 2872.636 ms vs `nix eval drvPath` total 71947.119 ms (different work) | 25.05x | — | — |
| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch 10 · adopt 10 · ABI digest equal 10 · composefs 10 · `mantle tree` 10 (of 10, all required) · strict `mantle try` version parity vs pinned nixpkgs **5/10** (ratchet floor 4; every drift listed in gaps) | 5/10 parity | 4 | PASS |
| Arm 3 Iroh `jq` | 35200 B binary · 16 KiB Bao range 16520 wire B (wall 1017.816 ms, in-proc cold 1.991358 ms) · full pull 11.269 ms (2.98 MB/s, BLAKE3 PASS) vs `nix-store --dump` 41.331 ms (0.82 MB/s) | 2.13x payload | — | PASS |
| Arm 3 Iroh `ripgrep` | 6910032 B binary · 16 KiB Bao range 16968 wire B (wall 1024.404 ms, in-proc cold 1.7879250000000002 ms) · full pull 19.643 ms (335.48 MB/s, BLAKE3 PASS) vs `nix-store --dump` 33.327 ms (202.22 MB/s) | 407.24x payload | — | PASS |
| Arm 3 Iroh `nushell` | 83998112 B binary · 16 KiB Bao range 17224 wire B (wall 1024.954 ms, in-proc cold 1.563424 ms) · full pull 120.231 ms (666.27 MB/s, BLAKE3 PASS) vs `nix-store --dump` 37.309 ms (2147.13 MB/s) | 4876.81x payload | — | PASS |
| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested 6/6 (payload ratio geomean 161.73x, informational) | 6/6 sealed | 6/6 | PASS |
