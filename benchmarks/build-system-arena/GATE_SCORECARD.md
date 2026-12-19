# Mantle 100x Hard Performance & Correctness Gate Scorecard

- **Arena Dir**: `/home/brittonr/.local/state/worktrees/OnixResearch/mantle/integrate-x100-all/benchmarks/build-system-arena`
- **Overall**: **PASS** (`21/21` PASS, `0` FAIL)

| # | Gate | Metric | Measured | Threshold | Status |
|---:|---|---|---|---|---|
| 1 | `chain_all_verified` | All rust-chain tools verified (incl. daemon rpc & cli) | 10/10 tools (daemon+cli=True) | 100% PASS + both mantle modes | **PASS** |
| 2 | `scale250_all_verified` | All rust-250 tools passed 5/5 binary verification | 8/8 tools (5/5 bins, daemon+cli=True) | 100% PASS (5/5 bins) | **PASS** |
| 3 | `cpp20_all_verified` | All 6 cpp20 tools passed all 5 runtime stdout states | 6/6 tools (all 5 runtime states) | 6/6 tools PASS | **PASS** |
| 4 | `realworld_slsa4_and_tamper` | Bit-for-bit repro + `mantle verify` + 1-byte tamper rejected | repro=True, verify=True, tamper_rc=1 | repro=True, verify=True, tamper_rc!=0 | **PASS** |
| 5 | `realworld_cargo_full_build` | `mantle ide cargo-build` stdout == `cargo build` (proc-macro+build.rs+crates.io) | verified=True (cargo_full_result=1787962449 tag=slsa4_realworld) | verified=True & identical stdout | **PASS** |
| 6 | `chain_cold_build` | rust-chain cold_build Mantle p50 & rank | 1591.94 ms (#1=mantle (daemon rpc): 1591.94 ms) | #1 fastest AND < 1700 ms | **PASS** |
| 7 | `chain_noop_cli` | rust-chain noop_incremental cli & daemon rpc p50 | cli=0.52 ms, rpc=0.10 ms | cli < 1.5 ms AND rpc < 0.25 ms | **PASS** |
| 8 | `chain_leaf_edit_cli` | rust-chain leaf_edit mantle (cli) p50 & rank | 54.41 ms (beats #2 ninja: 76.52 ms) | #1 fastest AND < 60.0 ms | **PASS** |
| 9 | `chain_line_adding_cutoff_cli` | rust-chain line_adding_private_edit cli p50 & speedup | 183.28 ms (min 12.14x vs ninja) | < 230 ms AND > 7.0x vs Make/Ninja/Buck2/Bazel/Nix | **PASS** |
| 10 | `chain_branch_ping_pong_cli` | rust-chain branch_switch_ping_pong cli p50 & vs Bazel | 4.01 ms (23.50x vs bazel 94.24 ms) | < 18.0 ms AND > 4.0x vs Bazel | **PASS** |
| 11 | `scale250_cold_build` | rust-250 cold_build Mantle p50 | 296.35 ms | <= 350.0 ms | **PASS** |
| 12 | `scale250_noop_cli` | rust-250 noop_incremental mantle (cli) p50 | 0.64 ms | < 2.0 ms | **PASS** |
| 13 | `scale250_touch_cli` | rust-250 touch_mtime_only mantle (cli) p50 | 0.72 ms (20.81x vs buck2) | < 2.0 ms | **PASS** |
| 14 | `scale250_root_private_cli` | rust-250 root_private_edit mantle (cli) p50 | 64.92 ms | < 95.0 ms | **PASS** |
| 15 | `scale250_daemon_rss` | rust-250 mantled Daemon VmHWM RSS | 41.28 MiB | < 110.0 MiB | **PASS** |
| 16 | `cpp20_cold_build` | cpp20 cold_build Mantle p50 & speedup | 1635.47 ms (min 1.67x vs make) | < 1800.0 ms AND > 1.5x vs Make/Ninja/Buck2/Bazel/Nix | **PASS** |
| 17 | `cpp20_noop_cli` | cpp20 noop_incremental Mantle p50 | 0.76 ms | < 2.0 ms | **PASS** |
| 18 | `cpp20_private_edit` | cpp20 private_cpp_edit_with_new_helper Mantle p50 & speedup | 297.64 ms (min 9.47x vs bazel) | < 320 ms AND > 9.0x vs Make/Ninja/Buck2/Bazel/Nix | **PASS** |
| 19 | `cpp20_header_comment` | cpp20 header_comment_only_edit Mantle p50 & speedup | 1.74 ms (min 659.74x vs buck2) | < 5.0 ms AND > 200.0x vs Make/Ninja/Buck2/Bazel/Nix | **PASS** |
| 20 | `fleet_64mib_iroh_pull` | 64 MiB Iroh QUIC pull p50 & throughput | 112.05 ms, 571.47 MiB/s (warm) | < 400.0 ms AND > 160.0 MiB/s | **PASS** |
| 21 | `fleet_256mib_bao_range_warm` | 256 MiB native `mantle pull --range` warm TTFB & speedup | 1.02 ms (210.85x vs HTTP, mode=real_mantle_iroh_quic_bao_range) | < 2.0 ms AND > 100.0x vs full HTTP | **PASS** |
