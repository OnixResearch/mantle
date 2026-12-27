# Mantle Live Corpus Eval Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Mode:** `LIVE END-TO-END` | **Verdict:** `PASS` | **Mantle Nix Invocations:** `0` | **Violations:** `0` | **Real Compatibility Gaps Captured:** `11`

| Arm / Tier | Live Trial | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 [Tier 0+1] Top-20 Pilot Repos | Cloned / Onboard / Migrate / Eval | 20/20 · 20/20 · 9/20 · 9/20 | 100 manifest / 20 pilot | PASS |
| Arm 0 [Tier 1] DevShell Speedup | Live Mantle p50 [62.026 ms] vs Live Nix p50 [116.247 ms] | 308.21x | 5x | PASS |
| Arm 1 [Tier 2] Nixpkgs Top-50 Live Eval | 50x `nix eval` [37251.699 ms] vs `mantle search` [910.998 ms, 50/50] & `mantle eval` [4.289 ms] | 8685.4x eval / 40.89x search | 10x | PASS |
| Arm 2 [Tier 3] Nixpkgs 5-Pkg Build + Adopt | Build / Try Parity / Adopt / ABI / Composefs | 5/5 · 5/5 · 5/5 · 5/5 · 5/5 | 5/5 all stages | PASS |
| Arm 3 [Tier 4] Iroh QUIC Bao Transfer | Live 6.9MB `nixpkgs#ripgrep` 16KiB Bao Range [1017.325 ms] + Full BLAKE3 Pull [19.604 ms] | 421.75x / 6/6 | 100x / 6/6 | PASS |