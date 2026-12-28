# Mantle vs. Nix Head-to-Head Proof Scoreboard

- **Verdict:** `PASS` (6/6 duels passed)
- **Commit:** `8ba0d6c6918fcf7c5541513cdfc0fdaae07a522b`
- **Code Tree Clean:** `true`
- **UTC:** `2026-12-28T12:40:01Z`
- **Quantitative Head-to-Head Geometric Mean (4 duels with Nix > 0 baseline; excludes qualitative vs-0 counts):** **4.63x**
- **Schema:** `mantle.vs-nix-proof-bundle.v1`
- **Content Fingerprint:** `sha256:bff6172e2a32fa346e548f63fa0324aa3b0e28056fffaa31e3d6ced2270bfc13`

| # | Duel | Nix Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---:|---:|---:|:---:|---|
| 1 | **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`) | 37.26 ms | 22.31 ms | **1.67x** | PASS | `nu proofs/duel_1_devshell.nu --release` |
| 2 | **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`) | 572.48 ms | 34.21 ms | **16.73x** | PASS | `nu proofs/duel_2_abi_cutoff.nu --release` |
| 3 | **Binary Cache Bandwidth Duel (Real Compiled ELF): Nix NAR+zstd vs Mantle L5 FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`) | 738.00 KiB (755713 B) | 48.27 KiB (49431 B) | **15.29x** | PASS | `nu proofs/duel_3_fastcdc_bandwidth.nu --release` |
| 4 | **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`) | 26.18 ms | 24.32 ms | **1.08x** | PASS | `nu proofs/duel_4_composefs_cow.nu --release` |
| 5 | **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`) | 0 verified_crash_waves | 1256 verified_crash_waves | **1256 (qualitative, Nix=0)** | PASS | `nu proofs/duel_5_chaos_dst.nu --release` |
| 6 | **Live TCB & Security Scorecard** (`duel_6_tcb_security`) | 0 forbid_unsafe_crates | 60 forbid_unsafe_crates | **60 (qualitative, Nix=0)** | PASS | `nu proofs/duel_6_tcb_security.nu` |

## Duel Summaries

1. **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`): Like-for-like CLI devShell activation: Mantle zero-Nix CLI `mantle_shell.nu` warm p50 22.314 ms (internal=10.525 ms, 0 nix invocations) vs offline `nix eval` CLI warm p50 37.263 ms (1.67x faster CLI-to-CLI; cold Nickel 8.487 ms vs cold Nix 48.415 ms). Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX RPC (asymmetric daemon vs CLI): 0.0351 ms (35.116 us, 100 receipts, 1061.1x vs CLI spawn).  
   - Nix: 37.26 ms (`Nix offline flake devShell eval CLI (warm p50)`) | Mantle: 22.31 ms (`Mantle zero-Nix CLI mantle_shell.nu (warm p50, 0 nix calls)`)  
   - Reproduce: `nu proofs/duel_1_devshell.nu --release`
2. **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`): 1-line private-body edit in core_0 across 24-crate DAG: Nix input-hash rebuilt 24/24 crates in 572.479 ms vs Mantle L3 ABI early-cutoff 1/24 crate in 34.212 ms (16.733x faster, 95.833% downstream skipped; 4/4 soundness negative cases invalidated 23/23 downstream crates).  
   - Nix: 572.48 ms (`Nix input-hash rebuild (24/24 crates)`) | Mantle: 34.21 ms (`Mantle L3 ABI early-cutoff (1/24 crates)`)  
   - Reproduce: `nu proofs/duel_2_abi_cutoff.nu --release`
3. **Binary Cache Bandwidth Duel (Real Compiled ELF): Nix NAR+zstd vs Mantle L5 FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`): Real compiled ELF + 4 KiB shift patch: Nix NAR+zstd -3 transfers 755713 B (uncompressed NAR: 2043240 B) vs Mantle L5 FastCDC 49431 B (15.288x vs NAR+zstd, 41.335x vs raw NAR, VerifiedFastCdcDelta BLAKE3 verified); synthetic incompressible 32 MiB ELF64 + 64 KiB mid-file shift patch: 310.016x vs NAR+zstd (33620889 B vs 108449 B, 792.166 MB/s).  
   - Nix: 738.00 KiB (755713 B) (`Nix NAR+zstd -3 transfer bytes (real compiled ELF)`) | Mantle: 48.27 KiB (49431 B) (`Mantle L5 FastCDC delta wire bytes (real compiled ELF)`)  
   - Reproduce: `nu proofs/duel_3_fastcdc_bandwidth.nu --release`
4. **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`): 1,000-file (64.56 MiB) closure: Nix-style full unpack took 26.18 ms (67698494 B written); Mantle L1 zero-copy graduate_closure took 24.3156 ms (1.08x vs unpack, saved 64.53 MiB / 99.95%, 0 reflink + 943 hardlink, source inodes untouched); Mantle L4 Composefs image build + in-memory mount plan took 55.934 ms (0.47x vs unpack; image=55.926 ms, in-memory plan=0.0078 ms with no kernel mount(2) syscall; 0 B extracted on mount, 1-bit tamper rejected across page/CAS/superblock).  
   - Nix: 26.18 ms (`Full closure copy/unpack materialization (1,000 files, 64 MiB)`) | Mantle: 24.32 ms (`Mantle L1 zero-copy CoW/hardlink graduate_closure on disk (1,000 files)`)  
   - Reproduce: `nu proofs/duel_4_composefs_cow.nu --release`
5. **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`): Mantle verified 1256 deterministic crash-injection DST seeds and concurrent SIGKILL/truncation chaos waves (1000 DST seeds + 240 multi-task chaos waves + 16 live OS SIGKILL child kills) with 0 torn reads, 0 corrupt visible entries, 0 leaked locks, 0 unrecovered reopens, 192 corrupt blobs rejected fail-closed, and 0.31ms mean cold reopen latency without any repair daemon.  
   - Nix: 0 verified_crash_waves (`Nix deterministic crash-injection DST seeds in CI`) | Mantle: 1256 verified_crash_waves (`Mantle verified crash-injection DST + chaos waves (0 torn states)`)  
   - Reproduce: `nu proofs/duel_5_chaos_dst.nu --release`
6. **Live TCB & Security Scorecard** (`duel_6_tcb_security`): Qualitative TCB scorecard (Nix=0 Rust #![forbid(unsafe_code)] crates): 60 #![forbid(unsafe_code)] crate roots (215 files; Gate 25 remaining unsafe sites: crates/*/src/ unsafe=140<=140), 194 compile_fail witness doctests across 45 files, 39/39 TCB ratchets PASS, 5/5 Nix-elimination ratchets PASS, 0 Nix benchmark invocations.  
   - Nix: 0 forbid_unsafe_crates (`Nix C++ daemon crates enforcing compile-time #![forbid(unsafe_code)]`) | Mantle: 60 forbid_unsafe_crates (`Mantle Rust crate roots enforcing #![forbid(unsafe_code)] (39/39 TCB ratchets, 0 Nix bench calls)`)  
   - Reproduce: `nu proofs/duel_6_tcb_security.nu`
