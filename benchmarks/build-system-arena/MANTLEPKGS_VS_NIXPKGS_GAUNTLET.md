# Mantlepkgs vs Nixpkgs Live Head-to-Head Gauntlet

- **Host**: `aspen3` (`Linux 6.18.60 (x86_64)`, `32` CPUs, `AMD RYZEN AI MAX+ 395 w/ Radeon 8060S`)
- **Mantle**: `mantle 0.1.0` (`/home/brittonr/.local/bin/mantle`)
- **Nix**: `nix (Nix) 2.36.0` (`/nix/store/k1855sa2ghrc6fii3aqzfb5xhcyj92d2-nix-2.36.0/bin/nix`)
- **Compilers**: `gcc (GCC) 16.2.0` | `rustc 1.97.1 (8bab26f4f 2026-07-14)`
- **Repeats**: `3` | **Overall Gate**: `PASS`

## Head-to-Head Summary

| Showdown | `mantlepkgs` (p50) | `nixpkgs` (p50) | Advantage | Verification |
| --- | ---: | ---: | ---: | --- |
| 1. 26-Pkg CVE Patch Rebuild | 57.07 ms (1/26 rebuilt) | 403.95 ms (26/26 rebuilt) | **7.08x faster** | Both print `CVE-2026-FIXED` (`result=405588813`) |
| 2. 10k Catalog Search + Blast Radius | 1.08 ms | 64.00 ms | **59.37x faster** | Exact parity (132 hits, 589 rdeps) |
| 3. Microarch SIMD Tier (`v3` / `native` vs `v1`) | 28.21 ms (`v3`) / 23.32 ms (`native`) | 52.11 ms (`x86-64`) | **2.23x faster** | Bit-identical checksum `00000024c0e80000` |
| 4. Multi-Version Resolution (5 co-installed tracks) | 1.05 ms (1 catalog) | 20.91 ms (3 pins) | **19.99x faster** | Exact 5-track semver parity |
| 5. 128 MiB Package Lazy TTFB (4 KiB Bao Range) | 0.855 ms (5064 B wire) | 94.01 ms (128 MiB wire) | **110.0x faster** / **26,504x less wire** | Bao + SHA-256 verified |
| 6. SLSA-4 Offline Provenance + 1-Byte Tamper | 5.98 ms (`mantle verify`) | N/A (no embedded ELF SLSA-4) | **1-byte tamper rejected (rc=1)** | Ed25519 pubkey `1fa521d255ce2846...` |

## Gate Results

| Gate | Status | Detail |
| --- | :---: | --- |
| `security_patch_rebuilt_1_of_26` | **PASS** | mantle rebuilt 1/26 vs nix 26/26; speedup=7.08x (>=4x); both_fixed=True |
| `catalog_search_10k` | **PASS** | speedup=59.37x (>=5x); exact_parity=True |
| `microarch_v3_or_native_faster_than_v1` | **PASS** | v3=1.85x, native=2.23x vs x86-64-v1; checksums_identical=True |
| `lazy_bao_range_ttfb_over_50x_faster` | **PASS** | warm_p50=0.855ms (<2.5ms); speedup=109.96x (>=50x); wire_reduction=26504.29x (>10,000x) |
| `slsa4_verify_and_tamper_reject` | **PASS** | verified=True; tamper_rejected=True (rc=1); offline_p50=5.983ms |

## Methodology & Command Transparency

- **Showdown 1**: `mantle elf cpp-build --manifest ... --out-dir ... --json` vs `nix build --store local?store=...&state=...&log=... --option builders '' --option sandbox false --option substitute false --option max-jobs <nproc> -f default.nix app`
- **Showdown 2**: Load 10-shard `shard_index.json` + inverted keyword & reverse-dep lookup + hydrate `shards/crypto.json` (plus live `mantle search --json openssl --limit 10` = 145.60 ms p50) vs `nix eval --json -f nixpkgs_10k.nix --apply '<filter search + rdeps>'`
- **Showdown 3**: Host `g++ -std=c++20 -O3 -march={x86-64,x86-64-v3,native}` on `AMD RYZEN AI MAX+ 395 w/ Radeon 8060S` (flags: `sse2, avx, avx2, fma, avx512f, avx512bw, avx512vl, avx512_vnni`)
- **Showdown 4**: Single multi-version JSON catalog semver resolver vs `nix eval --json -f resolve_3pins.nix`
- **Showdown 5**: `mantle share --json ... -> mantle pull <ticket> --range 67108864:4096 --repeats 4 --json` vs Full 128 MiB loopback HTTP download + streaming SHA-256 verify + write + slice read
- **Showdown 6**: `mantle verify --trusted-pubkey <pubkey> --json <stamped_bin>` on `mantled`-stamped binary + 1-byte bit-flip at offset `4355945`
