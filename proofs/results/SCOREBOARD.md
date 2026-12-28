# Mantle vs. Nix Head-to-Head Proof Scoreboard

- **Verdict:** `PASS` (6/6 duels passed)
- **Commit:** `607e38b039dc4f7df4377b976aa2d72a0f940c95`
- **Code Tree Clean:** `true`
- **UTC:** `2026-12-28T23:57:14Z`
- **Quantitative Head-to-Head Geometric Mean (4 duels with Nix > 0 baseline; excludes qualitative vs-0 counts):** **5.39x**
- **Schema:** `mantle.vs-nix-proof-bundle.v1`
- **Content Fingerprint:** `sha256:c1fee44fb96615d6e407f71c3ae783c941b8d9642fd1b4e3d904d76e1da41f4c`

| # | Duel | Nix Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---:|---:|---:|:---:|---|
| 1 | **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`) | 34.38 ms | 21.06 ms | **1.63x** | PASS | `nu proofs/duel_1_devshell.nu --release` |
| 2 | **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`) | 477.64 ms | 19.24 ms | **24.83x** | PASS | `nu proofs/duel_2_abi_cutoff.nu --release` |
| 3 | **Binary Cache Bandwidth Duel (Real Compiled ELF): Nix NAR+zstd vs Mantle L5 FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`) | 738.19 KiB (755904 B) | 48.27 KiB (49431 B) | **15.29x** | PASS | `nu proofs/duel_3_fastcdc_bandwidth.nu --release` |
| 4 | **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`) | 30.65 ms | 22.59 ms | **1.36x** | PASS | `nu proofs/duel_4_composefs_cow.nu --release` |
| 5 | **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`) | 0 verified_crash_waves | 1256 verified_crash_waves | **1256 (qualitative, Nix=0)** | PASS | `nu proofs/duel_5_chaos_dst.nu --release` |
| 6 | **Live TCB & Security Scorecard** (`duel_6_tcb_security`) | 0 forbid_unsafe_crates | 60 forbid_unsafe_crates | **60 (qualitative, Nix=0)** | PASS | `nu proofs/duel_6_tcb_security.nu` |

## Duel Summaries

1. **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`): Like-for-like CLI devShell activation: Mantle zero-Nix CLI `mantle_shell.nu` warm p50 21.062 ms (internal=9.632 ms, 0 nix invocations) vs offline `nix eval` CLI warm p50 34.383 ms (1.63x faster CLI-to-CLI; cold Nickel 8.358 ms vs cold Nix 114.672 ms). Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX RPC (asymmetric daemon vs CLI): 0.0346 ms (34.645 us, 100 receipts, 992.4x vs CLI spawn).  
   - Nix: 34.38 ms (`Nix offline flake devShell eval CLI (warm p50)`) | Mantle: 21.06 ms (`Mantle zero-Nix CLI mantle_shell.nu (warm p50, 0 nix calls)`)  
   - Reproduce: `nu proofs/duel_1_devshell.nu --release`
2. **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`): 1-line private-body edit in core_0 across 24-crate DAG: Nix input-hash rebuilt 24/24 crates in 477.641 ms vs Mantle L3 ABI early-cutoff 1/24 crate in 19.24 ms (24.826x faster, 95.833% downstream skipped; 4/4 soundness negative cases invalidated 23/23 downstream crates).  
   - Nix: 477.64 ms (`Nix input-hash rebuild (24/24 crates)`) | Mantle: 19.24 ms (`Mantle L3 ABI early-cutoff (1/24 crates)`)  
   - Reproduce: `nu proofs/duel_2_abi_cutoff.nu --release`
3. **Binary Cache Bandwidth Duel (Real Compiled ELF): Nix NAR+zstd vs Mantle L5 FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`): Real compiled ELF + 4 KiB shift patch: Nix NAR+zstd -3 transfers 755904 B (uncompressed NAR: 2043232 B) vs Mantle L5 FastCDC 49431 B (15.292x vs NAR+zstd, 41.335x vs raw NAR, VerifiedFastCdcDelta BLAKE3 verified); synthetic incompressible 32 MiB ELF64 + 64 KiB mid-file shift patch: 310.016x vs NAR+zstd (33620889 B vs 108449 B, 922.645 MB/s).  
   - Nix: 738.19 KiB (755904 B) (`Nix NAR+zstd -3 transfer bytes (real compiled ELF)`) | Mantle: 48.27 KiB (49431 B) (`Mantle L5 FastCDC delta wire bytes (real compiled ELF)`)  
   - Reproduce: `nu proofs/duel_3_fastcdc_bandwidth.nu --release`
4. **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`): 1,000-file (64.56 MiB) closure: Nix-style full unpack took 30.6501 ms (67698494 B written); Mantle L1 zero-copy graduate_closure took 22.5942 ms (1.36x vs unpack, saved 64.53 MiB / 99.95%, 0 reflink + 943 hardlink, source inodes untouched); Mantle L4 Composefs image build + in-memory mount plan took 53.39 ms (0.57x vs unpack; image=53.383 ms, in-memory plan=0.007 ms with no kernel mount(2) syscall; 0 B extracted on mount, 1-bit tamper rejected across page/CAS/superblock).  
   - Nix: 30.65 ms (`Full closure copy/unpack materialization (1,000 files, 64 MiB)`) | Mantle: 22.59 ms (`Mantle L1 zero-copy CoW/hardlink graduate_closure on disk (1,000 files)`)  
   - Reproduce: `nu proofs/duel_4_composefs_cow.nu --release`
5. **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`): Mantle verified 1256 deterministic crash-injection DST seeds and concurrent SIGKILL/truncation chaos waves (1000 DST seeds + 240 multi-task chaos waves + 16 live OS SIGKILL child kills) with 0 torn reads, 0 corrupt visible entries, 0 leaked locks, 0 unrecovered reopens, 192 corrupt blobs rejected fail-closed, and 0.27ms mean cold reopen latency without any repair daemon.  
   - Nix: 0 verified_crash_waves (`Nix deterministic crash-injection DST seeds in CI`) | Mantle: 1256 verified_crash_waves (`Mantle verified crash-injection DST + chaos waves (0 torn states)`)  
   - Reproduce: `nu proofs/duel_5_chaos_dst.nu --release`
6. **Live TCB & Security Scorecard** (`duel_6_tcb_security`): Qualitative TCB scorecard (Nix=0 Rust #![forbid(unsafe_code)] crates): 60 #![forbid(unsafe_code)] crate roots (219 files; Gate 25 remaining unsafe sites: crates/*/src/ unsafe=140<=140), 194 compile_fail witness doctests across 45 files, 39/39 TCB ratchets PASS, 5/5 Nix-elimination ratchets PASS, 0 Nix benchmark invocations.  
   - Nix: 0 forbid_unsafe_crates (`Nix C++ daemon crates enforcing compile-time #![forbid(unsafe_code)]`) | Mantle: 60 forbid_unsafe_crates (`Mantle Rust crate roots enforcing #![forbid(unsafe_code)] (39/39 TCB ratchets, 0 Nix bench calls)`)  
   - Reproduce: `nu proofs/duel_6_tcb_security.nu`
