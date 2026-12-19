# Mantle BLAKE3 100x Gauntlet Scorecard

- **Status**: **PASS** (7/7 hard gates passed)
- **Timestamp (UTC)**: `2026-12-19T08:21:55Z`
- **Host**: `aspen3` (`Linux x86_64`)
- **Mantle CLI**: `/home/brittonr/.local/bin/mantle` (`mantle 0.1.0`)
- **Mantle Core**: `/home/brittonr/.local/bin/mantle-core`
- **Benchmark Config**: `--size-mb 128 --repeats 3` (elapsed `379.8 ms`)

## Hard Gate Results

| # | Gate | Metric | Measured | Threshold | Status |
|---:|---|---|---|---|---|
| 1 | `b3_avx512_and_rayon_compiled` | nm -C mantle-core contains BLAKE3 AVX-512 kernel & RayonJoin | avx512=True (14 syms), RayonJoin=True (11 syms) | avx512 == True AND RayonJoin == True | **PASS** |
| 2 | `b3_mmap_rayon_speedup` | mmap + Rayon BLAKE3 correctness, speedup vs serial & throughput | digests_match=True, speedup=12.56x, mmap_rayon=28,908.8 MiB/s | digests_match == True AND speedup >= 4.0x AND mmap_rayon >= 4000 MiB/s | **PASS** |
| 3 | `b3_bao_outboard_and_failover` | Bao outboard overhead, range verify latency, poison reject & failover | overhead=0.389%, range_verify=49.0 us, poisoned_rejected=1, failover_recoveries=1 | overhead < 1.0% AND range_verify < 2000 us AND poisoned >= 1 AND failover >= 1 | **PASS** |
| 4 | `b3_merkle_sync_wire_reduction` | Interactive BLAKE3 Merkle sync verification & wire reduction ratio | verified=True, wire_reduction=975.93x | verified == True AND wire_reduction_ratio >= 50.0x | **PASS** |
| 5 | `b3_merkle_dir_incremental_speedup` | Incremental Merkle directory 1-file edit exactness & speedup | digests_match=True, files_rehashed=1, speedup=327.09x | digests_match == True AND files_rehashed == 1 AND speedup >= 20.0x | **PASS** |
| 6 | `b3_sha256_eviction_speedup` | BLAKE3 vs SHA-256 throughput speedup & boundary index cache hits | blake3_vs_sha256=26.29x, cache_hits=1 | blake3_vs_sha256_speedup >= 3.0x AND cache_hits >= 1 | **PASS** |
| 7 | `b3_chunk_cas_dedup_and_integrity` | 16 KiB BLAKE3 chunk CAS dedup ratio & fail-closed tamper rejection | dedup_ratio=33.68x, tamper_rejected=True | dedup_ratio >= 7.0x AND tamper_rejected == True | **PASS** |

## 1. Binary Kernel Audit (`nm -C`)

| Check | Result | Symbol Count |
|---|---|---:|
| BLAKE3 AVX-512 kernel (`avx512`) | `True` | 14 |
| BLAKE3 Rayon parallelism (`RayonJoin`) | `True` | 11 |
| BLAKE3 AVX2 fallback (`avx2`) | `True` | 7 |
| BLAKE3 SSE4.1 fallback (`sse41`) | `True` | 10 |

## 2. Parallel `mmap` + Rayon File Hashing (`file_hash`)

| Mode | Latency (ms) | Throughput (MiB/s) |
|---|---:|---:|
| Serial `read()` | 55.61 | 2,301.8 |
| `mmap` single-thread | 23.24 | 5,507.0 |
| `mmap` + Rayon | 4.43 | 28,908.8 |

- Payload: `128.00 MiB (134,217,728 B)` | Speedup (Rayon vs serial): **12.56x** | Digests match: `True`

## 3. Persistent Bao Outboard & Multi-Peer Failover (`bao_outboard`)

| Metric | Value |
|---|---:|
| Blob size | 4.00 MiB (4,194,304 B) |
| Outboard size | 15.95 KiB (16,328 B) (0.389%) |
| Cold ingest | 1,296.0 us |
| Warm open | 6.0 us (216.0x faster) |
| Range verify | 49.0 us |
| Poisoned chunks rejected | 1 |
| Failover recoveries | 1 |

## 4. Interactive BLAKE3 Merkle Sync (`merkle_sync`)

| Metric | Value |
|---|---:|
| Total payload | 16.00 MiB (16,777,216 B) |
| Wire bytes transferred | 16.79 KiB (17,191 B) |
| Wire reduction ratio | **975.93x** |
| Protocol rounds | 11 |
| Diff latency | 55.0 us |
| Verified | `True` |

## 5. Incremental Merkle Directory Hashing (`merkle_dir`)

| Metric | Value |
|---|---:|
| Total files | 1,000 |
| Cold build | 3,598.0 us |
| 1-file incremental update | 11.0 us |
| Files rehashed | 1 |
| Incremental speedup | **327.09x** |
| Digests match | `True` |

## 6. SHA-256 Eviction & Boundary Translation Index (`sha256_bridge`)

| Metric | Value |
|---|---:|
| Buffer size | 16.00 MiB (16,777,216 B) |
| BLAKE3 throughput | 49,576.6 MiB/s |
| SHA-256 throughput | 1,885.6 MiB/s |
| BLAKE3 vs SHA-256 speedup | **26.29x** |
| Warm index hit latency | 0.43 us |
| Index cache hits | 1 |

## 7. Zero-Allocation BLAKE3 Primitives (`primitives`)

| Metric | Value |
|---|---:|
| `Digest32` size | 32 B |
| `String` hex key approx size | 95 B |
| Memory reduction ratio | **2.97x** |
| Keyed MAC throughput | 4,416.6 MiB/s |

## 8. 16 KiB BLAKE3 Chunk-Granularity `.cas/` Dedup (`chunk_cas`)

| Metric | Value |
|---|---:|
| Revisions stored | 10 (4.00 MiB (4,194,304 B) each) |
| Logical bytes | 40.00 MiB (41,943,040 B) |
| Physical chunk bytes | 1.19 MiB (1,245,184 B) |
| Dedup ratio | **33.68x** |
| Fail-closed tamper rejected | `True` |
