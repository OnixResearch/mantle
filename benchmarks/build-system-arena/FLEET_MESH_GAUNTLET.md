# Mantle Fleet / Iroh QUIC Mesh & Bao-FUSE Streaming Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs)
- **Peer Host**: `aspen2` | **Closure Size**: `256 MiB` | **Repeats**: `3`
- **Mantle**: `mantle 0.1.0`

## 1. Warm-Peer Remote Cache Pull (64.03 MiB Multi-File Closure, 16 Files)

| Transport | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Mantle Iroh QUIC (`mantle share` -> `mantle pull` one-shot) | 121.26 | 122.17 | 118.52 | 122.27 | 528.08 | 93.2 |
| Mantle Iroh QUIC (`mantle pull --repeats` warm endpoint) | 112.05 | 118.40 | 111.51 | 119.10 | 571.47 | 117.4 |
| HTTP Binary Cache (raw) | 51.13 | 61.62 | 47.79 | 62.78 | 1252.43 | 28.6 |

- **Verified**: `BLAKE3=99b7ab6b7111b708...`, `SHA-256=8521242e5c34c427...`

## 2. Large-Closure Time-To-First-Byte (256 MiB Closure, 4 KiB Target at Offset 182,538,240)

- **Mode**: `real_mantle_iroh_quic_bao_range`

| Strategy | p50 TTFB (ms) | p95 (ms) | min (ms) | max (ms) | Wire Bytes | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| Mantle Iroh QUIC Bao 16 KiB Range (warm persistent endpoint) | 1.02 | 1.02 | 0.96 | 1.02 | 5,128 | 31.4 |
| Mantle Iroh QUIC Bao 16 KiB Range (cold one-shot CLI incl. endpoint bind) | 4.49 | 4.49 | 4.49 | 4.49 | 5,128 | 31.4 |
| Full 256 MiB Closure Download + Verify + Unpack (HTTP raw baseline) | 215.07 | 226.05 | 168.04 | 227.27 | 268,435,456 | 29.3 |

- **TTFB Speedup (warm)**: **210.85x** | **Cold Speedup**: **47.90x** (`endpoint_bind_ms=2.11`, `cold_fetch_ms=2.38`) | **Wire Reduction**: **52347.0x** | `target_sha256=973cb4d4e2c28777...` | `blake3=bc8e2fb72b07c8f7...`

## 3. Cross-Host Fleet Baseline & Mesh (`aspen3` <-> `aspen2`)

- **SSH Reachable**: `True` | **Mode**: `cross_host_iroh_quic` | **Peer Mantle**: `mantle 0.1.0` (iroh share/pull: `True`)

| Metric | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) |
|---|---:|---:|---:|---:|---:|
| Cross-Host SSH/TCP RTT | 20.16 | 21.79 | 18.87 | 21.97 | 0.00 |
| Cross-Host 32 MiB Verified Stream | 503.85 | 596.76 | 448.18 | 607.09 | 63.51 |
| Cross-Host Mantle Iroh QUIC Pull (32 MiB) | 573.65 | 621.35 | 506.62 | 626.65 | 55.78 |

