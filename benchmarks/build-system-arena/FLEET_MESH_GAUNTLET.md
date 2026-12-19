# Mantle Fleet / Iroh QUIC Mesh & Bao-FUSE Streaming Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Peer Host**: `aspen2` | **Closure Size**: `256 MiB` | **Repeats**: `3`
- **Mantle**: `mantle 0.1.0`

## 1. Warm-Peer Remote Cache Pull (64.03 MiB Multi-File Closure, 16 Files)

| Transport | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Mantle Iroh QUIC (`mantle share` -> `mantle pull`) | 1158.53 | 1170.52 | 1153.02 | 1171.85 | 55.27 | 99.3 |
| HTTP Binary Cache (raw) | 59.12 | 72.03 | 55.60 | 73.46 | 1083.01 | 28.2 |

- **Verified**: `BLAKE3=d1adfb54baabc126...`, `SHA-256=7812da85f1e30aff...`

## 2. Large-Closure Time-To-First-Byte (256 MiB Closure, 4 KiB Target at Offset 182,538,240)

| Strategy | p50 TTFB (ms) | p95 (ms) | min (ms) | max (ms) | Wire Bytes | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Bao 16 KiB Range-Verified Streaming | 1.23 | 1.52 | 0.73 | 1.55 | 16,384 | 29.6 |
| Full Closure Download + Verify + Unpack | 175.46 | 217.37 | 174.06 | 222.03 | 268,435,456 | 29.6 |

- **TTFB Speedup**: **142.65x** | **Wire Reduction**: **16384.0x** | `target_sha256=973cb4d4e2c28777...`

## 3. Cross-Host Fleet Baseline & Mesh (`aspen3` <-> `aspen2`)

- **SSH Reachable**: `True` | **Mode**: `cross_host_iroh_quic` | **Peer Mantle**: `mantle 0.1.0` (iroh share/pull: `True`)

| Metric | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) |
|---|---:|---:|---:|---:|---:|
| Cross-Host SSH/TCP RTT | 9.17 | 9.63 | 8.38 | 9.68 | 0.00 |
| Cross-Host 32 MiB Verified Stream | 308.21 | 308.65 | 308.19 | 308.70 | 103.83 |
| Cross-Host Mantle Iroh QUIC Pull (32 MiB) | 1362.71 | 1376.04 | 1359.54 | 1377.52 | 23.48 |

