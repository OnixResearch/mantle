# Mantle Live Corpus Eval Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Mode:** `LIVE END-TO-END` | **Verdict:** `PASS` | **Mantle Nix Invocations:** `0` | **Violations:** `0` | **Real Compatibility Gaps Captured:** `2`

| Arm / Tier | Live Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 [Tier 0+1] Top-20 Pilot Repos | Cloned / Onboard / Migrate / Eval | 20/20 · 20/20 · 18/20 · 18/20 | 100 manifest / 20 pilot | PASS |
| Arm 0 [Tier 1] DevShell Speedup | Live Mantle p50 [23.106 ms] vs Live Nix p50 [119.924 ms] | 647.89x | 5x | PASS |
| Arm 1 [Tier 2] Nixpkgs Top-50 Live Eval | 50x `nix eval` [22950.285 ms] vs `mantle search` [719.786 ms, 50/50] & `mantle eval` [4.204 ms] | 5459.15x eval / 31.88x search | 10x | PASS |
| Arm 2 [Tier 3] Nixpkgs 5-Pkg Build + Adopt | Build / Try Parity / Adopt / ABI / Composefs | 5/5 · 5/5 · 5/5 · 5/5 · 5/5 | 5/5 all stages | PASS |
| Arm 3 [Tier 4] Iroh QUIC Bao Transfer | Live 6.9MB `nixpkgs#ripgrep` 16KiB Bao Range [1011.6 ms] + Full BLAKE3 Pull [24.01 ms] | 421.75x / 6/6 | 100x / 6/6 | PASS |