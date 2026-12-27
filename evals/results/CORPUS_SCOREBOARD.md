# Mantle Corpus Eval Scoreboard (`workflows/mantle-corpus-eval.ncl`)

**Verdict:** `PASS` | **Mantle Nix Invocations:** `0` | **Violations:** `0`

| Arm / Tier | Metric | Observed | Floor | Status |
|---|---|---:|---:|---|
| Arm 0 [Tier 0+1] Top-100 Repos | Pinned Manifest / Pilot | 100 / 20 | 100 / 20 | PASS |
| Arm 0 [Tier 1] DevShell Speedup | Mantle p50 vs Nix baseline | 22.86x | 5x | PASS |
| Arm 1 [Tier 2] Nixpkgs Eval | 10k-pkg / Top-50 Speedup | 644.2x | 10x | PASS |
| Arm 2 [Tier 3] Build & Graduation | 128-crate Cutoff / Composefs | 28.236x / 13071.33x | > 1x | PASS |
| Arm 3 [Tier 4] Iroh CA Store | QUIC FastCDC Wire Reduction / Witnesses | 579.163x / 6/6 | 100x / 6/6 | PASS |