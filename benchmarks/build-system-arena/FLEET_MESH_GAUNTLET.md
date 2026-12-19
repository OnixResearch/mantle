# Mantle Fleet / Iroh QUIC Mesh & Bao-FUSE Streaming Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Peer Host**: `aspen2` | **Closure Size**: `256 MiB` | **Repeats**: `3`
- **Mantle**: `mantle 0.1.0`

## 1. Warm-Peer Remote Cache Pull (64.03 MiB Multi-File Closure, 16 Files)

| Transport | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Mantle Iroh QUIC (`mantle share` -> `mantle pull`) | 1140.91 | 1156.23 | 1136.39 | 1157.94 | 56.12 | 97.8 |
| HTTP Binary Cache (raw) | 59.48 | 69.11 | 52.68 | 70.18 | 1076.60 | 28.4 |

- **Verified**: `BLAKE3=091cb02312a57502...`, `SHA-256=f18ce6158adc3b92...`

## 2. Large-Closure Time-To-First-Byte (256 MiB Closure, 4 KiB Target at Offset 182,538,240)

- **Mode**: `real_mantle_iroh_quic_bao_range`

| Strategy | p50 TTFB (ms) | p95 (ms) | min (ms) | max (ms) | Wire Bytes | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Mantle Iroh QUIC Bao 16 KiB Range (warm persistent endpoint) | 0.80 | 1.72 | 0.74 | 1.82 | 5,128 | 29.9 |
| Mantle Iroh QUIC Bao 16 KiB Range (cold one-shot CLI incl. endpoint bind) | 4.83 | 4.83 | 4.83 | 4.83 | 5,128 | 29.9 |
| Full 256 MiB Closure Download + Verify + Unpack (HTTP raw baseline) | 186.61 | 188.22 | 173.30 | 188.40 | 268,435,456 | 29.1 |

- **TTFB Speedup (warm)**: **233.26x** | **Cold Speedup**: **38.64x** (`endpoint_bind_ms=2.33`, `cold_fetch_ms=2.50`) | **Wire Reduction**: **52347.0x** | `target_sha256=973cb4d4e2c28777...` | `blake3=bc8e2fb72b07c8f7...`

## 3. Cross-Host Fleet Baseline & Mesh (`aspen3` <-> `aspen2`)

- **SSH Reachable**: `True` | **Mode**: `cross_host_iroh_quic` | **Peer Mantle**: `mantle 0.1.0` (iroh share/pull: `True`)

| Metric | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) |
|---|---:|---:|---:|---:|---:|
| Cross-Host SSH/TCP RTT | 24.55 | 25.43 | 21.44 | 25.53 | 0.00 |
| Cross-Host 32 MiB Verified Stream | 545.71 | 756.47 | 504.40 | 779.89 | 58.64 |
| Cross-Host Mantle Iroh QUIC Pull (32 MiB) | 1954.12 | 1959.37 | 1691.15 | 1959.96 | 16.38 |

