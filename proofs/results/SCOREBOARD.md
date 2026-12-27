# Mantle vs. Nix Head-to-Head Proof Scoreboard

- **Verdict:** `PASS` (6/6 duels passed)
- **Commit:** `f506eb3ee1bf7f5b5fc7a0d6b862a64e9763d24d`
- **UTC:** `2026-12-27T23:44:51Z`
- **Quantitative Head-to-Head Geometric Mean (4 duels with Nix > 0 baseline; excludes qualitative vs-0 counts):** **11.23x**
- **Schema:** `mantle.vs-nix-proof-bundle.v1`
- **Content Fingerprint:** `sha256:5ab05c38cd13a4d09dc672a40de4b83a4a2e9064408924256a9d1b557b6315c1`

| # | Duel | Nix Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---:|---:|---:|:---:|---|
| 1 | **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`) | 41.70 ms | 21.77 ms | **1.92x** | PASS | `nu proofs/duel_1_devshell.nu` |
| 2 | **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`) | 511.27 ms | 21.81 ms | **23.44x** | PASS | `nu proofs/duel_2_abi_cutoff.nu --release` |
| 3 | **Binary Cache Bandwidth Duel: Nix NAR+zstd vs Mantle L5 Gear-Hash FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`) | 32.06 MiB (33620104 B) | 105.91 KiB (108449 B) | **310.0x** | PASS | `nu proofs/duel_3_fastcdc_bandwidth.nu --release` |
| 4 | **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`) | 31.08 ms | 27.17 ms | **1.14x** | PASS | `nu proofs/duel_4_composefs_cow.nu` |
| 5 | **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`) | 0 verified_crash_waves | 1256 verified_crash_waves | **1256 (qualitative, Nix=0)** | PASS | `nu proofs/duel_5_chaos_dst.nu` |
| 6 | **Live TCB & Security Scorecard** (`duel_6_tcb_security`) | 0 forbid_unsafe_crates | 59 forbid_unsafe_crates | **59 (qualitative, Nix=0)** | PASS | `nu proofs/duel_6_tcb_security.nu` |

## Duel Summaries

1. **DevShell Activation Duel: Offline Nix CLI vs Mantle Zero-Nix CLI (+ L2 HotEvalDaemon RPC)** (`duel_1_devshell`): Like-for-like CLI devShell activation: Mantle zero-Nix CLI `mantle_shell.nu` warm p50 21.77 ms (internal=10.14 ms, 0 nix invocations) vs offline `nix eval` CLI warm p50 41.704 ms (1.92x faster CLI-to-CLI; cold Nickel 8.407 ms vs cold Nix 64.646 ms). Persistent in-memory L2 HotEvalDaemon 1-RTT AF_UNIX RPC (asymmetric daemon vs CLI): 0.0349 ms (34.865 us, 100 receipts, 1196.2x vs CLI spawn).  
   - Nix: 41.70 ms (`Nix offline flake devShell eval CLI (warm p50)`) | Mantle: 21.77 ms (`Mantle zero-Nix CLI mantle_shell.nu (warm p50, 0 nix calls)`)  
   - Reproduce: `nu proofs/duel_1_devshell.nu`
2. **1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel (24-Crate DAG)** (`duel_2_abi_cutoff`): 1-line private-body edit in core_0 across 24-crate DAG: Nix input-hash rebuilt 24/24 crates in 511.268 ms vs Mantle L3 ABI early-cutoff 1/24 crate in 21.814 ms (23.438x faster, 95.833% downstream skipped; 4/4 soundness negative cases invalidated 23/23 downstream crates).  
   - Nix: 511.27 ms (`Nix input-hash rebuild (24/24 crates)`) | Mantle: 21.81 ms (`Mantle L3 ABI early-cutoff (1/24 crates)`)  
   - Reproduce: `nu proofs/duel_2_abi_cutoff.nu --release`
3. **Binary Cache Bandwidth Duel: Nix NAR+zstd vs Mantle L5 Gear-Hash FastCDC Delta Sync** (`duel_3_fastcdc_bandwidth`): 32 MiB ELF64 + 64 KiB mid-file shift patch: Nix NAR transfers 33620104 B (zstd -3: 33620889 B) vs Mantle L5 FastCDC 108449 B (310.008x vs NAR, 310.016x vs NAR+zstd, 880.635 MB/s, VerifiedFastCdcDelta BLAKE3 verified); real compiled ELF + 4 KiB shift patch: 41.332x vs NAR (15.291x vs NAR+zstd).  
   - Nix: 32.06 MiB (33620104 B) (`Nix NAR transfer bytes`) | Mantle: 105.91 KiB (108449 B) (`Mantle L5 FastCDC delta wire bytes`)  
   - Reproduce: `nu proofs/duel_3_fastcdc_bandwidth.nu --release`
4. **Closure Materialization: Nix Full Unpack vs Mantle L1 Zero-Copy CoW/Hardlink (+ L4 Composefs fs-verity)** (`duel_4_composefs_cow`): 1,000-file (64.56 MiB) closure: Nix-style full unpack took 31.0765 ms (67698494 B written); Mantle L1 zero-copy graduate_closure took 27.174 ms (1.14x vs unpack, saved 64.53 MiB / 99.95%, 0 reflink + 943 hardlink, source inodes untouched); Mantle L4 Composefs image build + in-memory mount plan took 64.949 ms (0.48x vs unpack; image=64.936 ms, in-memory plan=0.0124 ms with no kernel mount(2) syscall; 0 B extracted on mount, 1-bit tamper rejected across page/CAS/superblock).  
   - Nix: 31.08 ms (`Full closure copy/unpack materialization (1,000 files, 64 MiB)`) | Mantle: 27.17 ms (`Mantle L1 zero-copy CoW/hardlink graduate_closure on disk (1,000 files)`)  
   - Reproduce: `nu proofs/duel_4_composefs_cow.nu`
5. **Pull-the-Plug Crash-Safety Proof: 1,000-Seed DST + Concurrent SIGKILL/Truncation Chaos** (`duel_5_chaos_dst`): Mantle verified 1256 deterministic crash-injection DST seeds and concurrent SIGKILL/truncation chaos waves (1000 DST seeds + 240 multi-task chaos waves + 16 live OS SIGKILL child kills) with 0 torn reads, 0 corrupt visible entries, 0 leaked locks, 0 unrecovered reopens, 192 corrupt blobs rejected fail-closed, and 0.268ms mean cold reopen latency without any repair daemon.  
   - Nix: 0 verified_crash_waves (`Nix deterministic crash-injection DST seeds in CI`) | Mantle: 1256 verified_crash_waves (`Mantle verified crash-injection DST + chaos waves (0 torn states)`)  
   - Reproduce: `nu proofs/duel_5_chaos_dst.nu`
6. **Live TCB & Security Scorecard** (`duel_6_tcb_security`): Qualitative TCB scorecard (Nix=0 Rust #![forbid(unsafe_code)] crates): 59 #![forbid(unsafe_code)] crate roots (212 files; Gate 25 tracks remaining unsafe sites: [PASS] Gate 25: forbid_unsafe_code crate roots=59>=59, crates/*/src/ unsafe=140<=140), 194 compile_fail witness doctests across 45 files, 39/39 TCB ratchets PASS, 5/5 Nix-elimination ratchets PASS, 0 Nix benchmark invocations.  
   - Nix: 0 forbid_unsafe_crates (`Nix C++ daemon crates enforcing compile-time #![forbid(unsafe_code)]`) | Mantle: 59 forbid_unsafe_crates (`Mantle Rust crate roots enforcing #![forbid(unsafe_code)] (39/39 TCB ratchets, 0 Nix bench calls)`)  
   - Reproduce: `nu proofs/duel_6_tcb_security.nu`
