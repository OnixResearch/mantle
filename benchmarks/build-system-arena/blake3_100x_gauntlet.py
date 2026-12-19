#!/usr/bin/env python3
"""
Mantle BLAKE3 100x Gauntlet & Hard Gate Checker.

Verifies the live end-to-end BLAKE3 100x upgrade stack across:
  1. Binary kernel audit via `nm -C <mantle-core-bin>` proving BOTH `avx512`
     BLAKE3 kernels AND `RayonJoin` are compiled into `mantle-core` (catching
     any accidental `blake3/pure` feature-unification regression).
  2. Live `<mantle-bin> blake3 bench --size-mb <N> --repeats <R> --json`
     covering all 7 BLAKE3 subsystems:
       - `file_hash`      (Upgrade #1: mmap + Rayon parallel BLAKE3 vs serial)
       - `bao_outboard`   (Upgrade #2: Bao outboard overhead, warm open, range verify & failover)
       - `merkle_sync`    (Upgrade #3: Interactive Merkle diff wire reduction)
       - `merkle_dir`     (Upgrade #4: Incremental Merkle directory hashing)
       - `sha256_bridge`  (Upgrade #5: SHA-256 eviction + O(1) translation index)
       - `primitives`     (Upgrade #6: [u8; 32] Digest32 footprint & keyed MAC)
       - `chunk_cas`      (Upgrade #7: 16 KiB BLAKE3 chunk CAS dedup & tamper rejection)
  3. Hard `--gate` verification: ALL 7 hard gates must PASS (exit 0), else exit 1.

Emits a crisp Markdown scorecard (`--md-out`) and structured JSON report (`--json-out`).
"""

import argparse
import datetime
import json
import platform
import re
import shutil
import socket
import subprocess
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


SCHEMA_VERSION = "mantle.blake3-100x-gauntlet.v1"
DEFAULT_MANTLE_BIN = "/home/brittonr/.local/bin/mantle"
DEFAULT_MANTLE_CORE_BIN = "/home/brittonr/.local/bin/mantle-core"


@dataclass
class GateResult:
    index: int
    gate: str
    metric: str
    measured: str
    threshold: str
    passed: bool


def as_bool(value: Any) -> Optional[bool]:
    if isinstance(value, bool):
        return value
    return None


def as_int(value: Any) -> Optional[int]:
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    return None


def as_float(value: Any) -> Optional[float]:
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return float(value)
    return None


def get_section(bench: Optional[Dict[str, Any]], key: str) -> Optional[Dict[str, Any]]:
    if not isinstance(bench, dict):
        return None
    section = bench.get(key)
    return section if isinstance(section, dict) else None


def fmt_num(value: Optional[float], digits: int = 2, suffix: str = "") -> str:
    if value is None:
        return "n/a"
    return f"{value:,.{digits}f}{suffix}"


def fmt_int(value: Optional[int], suffix: str = "") -> str:
    if value is None:
        return "n/a"
    return f"{value:,}{suffix}"


def fmt_bytes(value: Optional[int]) -> str:
    if value is None:
        return "n/a"
    if value >= 1024 * 1024:
        return f"{value / (1024 * 1024):.2f} MiB ({value:,} B)"
    if value >= 1024:
        return f"{value / 1024:.2f} KiB ({value:,} B)"
    return f"{value:,} B"


def probe_mantle_version(mantle_bin: str) -> str:
    try:
        proc = subprocess.run(
            [mantle_bin, "--version"],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        out = (proc.stdout or proc.stderr or "").strip()
        if out:
            return out.splitlines()[0]
    except (OSError, subprocess.SubprocessError):
        pass
    return "unknown"


def audit_mantle_core_symbols(mantle_core_bin: str) -> Dict[str, Any]:
    """Run `nm -C <mantle-core-bin>` to verify BLAKE3 AVX-512 kernel and RayonJoin symbols."""
    bin_path = Path(mantle_core_bin)
    result: Dict[str, Any] = {
        "ok": False,
        "binary": str(bin_path),
        "binary_exists": bin_path.is_file(),
        "nm_path": shutil.which("nm"),
        "avx512_found": False,
        "rayon_join_found": False,
        "avx2_found": False,
        "sse41_found": False,
        "avx512_symbol_count": 0,
        "rayon_join_symbol_count": 0,
        "avx2_symbol_count": 0,
        "sse41_symbol_count": 0,
        "avx512_samples": [],
        "rayon_join_samples": [],
        "error": None,
    }

    if not bin_path.is_file():
        result["error"] = f"mantle-core binary not found: {bin_path}"
        return result

    nm_bin = result["nm_path"]
    if not nm_bin:
        result["error"] = "`nm` binary not found in PATH"
        return result

    try:
        proc = subprocess.run(
            [nm_bin, "-C", str(bin_path)],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        result["error"] = f"failed to execute nm -C: {exc}"
        return result

    if proc.returncode != 0:
        err_line = (proc.stderr or proc.stdout or "").strip().splitlines()
        detail = err_line[0] if err_line else f"exit code {proc.returncode}"
        result["error"] = f"nm -C failed ({proc.returncode}): {detail}"
        return result

    avx512_re = re.compile(r"(blake3.*avx512|avx512.*blake3)", re.IGNORECASE)
    avx2_re = re.compile(r"(blake3.*avx2|avx2.*blake3)", re.IGNORECASE)
    sse41_re = re.compile(r"(blake3.*sse41|sse41.*blake3)", re.IGNORECASE)

    avx512_syms: List[str] = []
    rayon_syms: List[str] = []
    avx2_count = 0
    sse41_count = 0

    for line in proc.stdout.splitlines():
        if avx512_re.search(line):
            avx512_syms.append(line.strip())
        if "RayonJoin" in line:
            rayon_syms.append(line.strip())
        if avx2_re.search(line):
            avx2_count += 1
        if sse41_re.search(line):
            sse41_count += 1

    result["ok"] = True
    result["avx512_found"] = len(avx512_syms) > 0
    result["rayon_join_found"] = len(rayon_syms) > 0
    result["avx2_found"] = avx2_count > 0
    result["sse41_found"] = sse41_count > 0
    result["avx512_symbol_count"] = len(avx512_syms)
    result["rayon_join_symbol_count"] = len(rayon_syms)
    result["avx2_symbol_count"] = avx2_count
    result["sse41_symbol_count"] = sse41_count
    result["avx512_samples"] = avx512_syms[:10]
    result["rayon_join_samples"] = rayon_syms[:10]
    return result


def parse_json_payload(stdout: str) -> Tuple[Optional[Dict[str, Any]], Optional[str]]:
    text = stdout.strip()
    if not text:
        return None, "empty stdout from `mantle blake3 bench`"
    try:
        parsed = json.loads(text)
        if isinstance(parsed, dict):
            return parsed, None
        return None, f"expected JSON object, got {type(parsed).__name__}"
    except json.JSONDecodeError as first_err:
        start = text.find("{")
        end = text.rfind("}")
        if start != -1 and end > start:
            try:
                parsed = json.loads(text[start : end + 1])
                if isinstance(parsed, dict):
                    return parsed, None
            except json.JSONDecodeError:
                pass
        return None, f"invalid JSON from `mantle blake3 bench`: {first_err}"


def run_blake3_bench(
    mantle_bin: str,
    size_mb: int,
    repeats: int,
) -> Dict[str, Any]:
    """Run `<mantle-bin> blake3 bench --size-mb <size-mb> --repeats <repeats> --json`."""
    cmd = [
        mantle_bin,
        "blake3",
        "bench",
        "--size-mb",
        str(size_mb),
        "--repeats",
        str(repeats),
        "--json",
    ]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=600,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        return {
            "ok": False,
            "cmd": cmd,
            "returncode": None,
            "elapsed_ms": round(elapsed_ms, 2),
            "data": None,
            "stderr": "",
            "error": f"failed to launch command: {exc}",
        }

    elapsed_ms = (time.monotonic() - t0) * 1000.0
    parsed, parse_err = parse_json_payload(proc.stdout)
    stderr_trimmed = (proc.stderr or "").strip()

    if proc.returncode != 0:
        err_msg = stderr_trimmed.splitlines()[-1] if stderr_trimmed else f"exit code {proc.returncode}"
        return {
            "ok": False,
            "cmd": cmd,
            "returncode": proc.returncode,
            "elapsed_ms": round(elapsed_ms, 2),
            "data": parsed,
            "stderr": stderr_trimmed,
            "error": f"`mantle blake3 bench` exited {proc.returncode}: {err_msg}",
        }

    if parse_err is not None:
        return {
            "ok": False,
            "cmd": cmd,
            "returncode": proc.returncode,
            "elapsed_ms": round(elapsed_ms, 2),
            "data": None,
            "stderr": stderr_trimmed,
            "error": parse_err,
        }

    return {
        "ok": True,
        "cmd": cmd,
        "returncode": proc.returncode,
        "elapsed_ms": round(elapsed_ms, 2),
        "data": parsed,
        "stderr": stderr_trimmed,
        "error": None,
    }


def evaluate_gates(
    binary_audit: Dict[str, Any],
    bench: Optional[Dict[str, Any]],
) -> List[GateResult]:
    gates: List[GateResult] = []

    # -------------------------------------------------------------------------
    # Gate 1: b3_avx512_and_rayon_compiled
    # -------------------------------------------------------------------------
    if binary_audit.get("ok") is True:
        avx512_ok = binary_audit.get("avx512_found") is True
        rayon_ok = binary_audit.get("rayon_join_found") is True
        g1_pass = avx512_ok and rayon_ok
        g1_measured = (
            f"avx512={avx512_ok} ({binary_audit.get('avx512_symbol_count', 0)} syms), "
            f"RayonJoin={rayon_ok} ({binary_audit.get('rayon_join_symbol_count', 0)} syms)"
        )
    else:
        g1_pass = False
        g1_measured = f"error: {binary_audit.get('error', 'nm audit failed')}"
    gates.append(
        GateResult(
            index=1,
            gate="b3_avx512_and_rayon_compiled",
            metric="nm -C mantle-core contains BLAKE3 AVX-512 kernel & RayonJoin",
            measured=g1_measured,
            threshold="avx512 == True AND RayonJoin == True",
            passed=g1_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 2: b3_mmap_rayon_speedup
    # -------------------------------------------------------------------------
    fh = get_section(bench, "file_hash")
    if fh is not None:
        digests_match = as_bool(fh.get("digests_match"))
        speedup = as_float(fh.get("speedup_rayon_vs_serial"))
        rayon_mibs = as_float(fh.get("mmap_rayon_mibs"))
        g2_pass = (
            digests_match is True
            and speedup is not None
            and speedup >= 4.0
            and rayon_mibs is not None
            and rayon_mibs >= 4000.0
        )
        g2_measured = (
            f"digests_match={digests_match}, "
            f"speedup={fmt_num(speedup, 2, 'x')}, "
            f"mmap_rayon={fmt_num(rayon_mibs, 1, ' MiB/s')}"
        )
    else:
        g2_pass = False
        g2_measured = "missing `file_hash` section"
    gates.append(
        GateResult(
            index=2,
            gate="b3_mmap_rayon_speedup",
            metric="mmap + Rayon BLAKE3 correctness, speedup vs serial & throughput",
            measured=g2_measured,
            threshold="digests_match == True AND speedup >= 4.0x AND mmap_rayon >= 4000 MiB/s",
            passed=g2_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 3: b3_bao_outboard_and_failover
    # -------------------------------------------------------------------------
    bao = get_section(bench, "bao_outboard")
    if bao is not None:
        overhead_pct = as_float(bao.get("overhead_pct"))
        range_verify_us = as_float(bao.get("range_verify_us"))
        poisoned_rejected = as_int(bao.get("poisoned_chunks_rejected"))
        failover_recoveries = as_int(bao.get("failover_recoveries"))
        g3_pass = (
            overhead_pct is not None
            and overhead_pct < 1.0
            and range_verify_us is not None
            and range_verify_us < 2000.0
            and poisoned_rejected is not None
            and poisoned_rejected >= 1
            and failover_recoveries is not None
            and failover_recoveries >= 1
        )
        g3_measured = (
            f"overhead={fmt_num(overhead_pct, 3, '%')}, "
            f"range_verify={fmt_num(range_verify_us, 1, ' us')}, "
            f"poisoned_rejected={fmt_int(poisoned_rejected)}, "
            f"failover_recoveries={fmt_int(failover_recoveries)}"
        )
    else:
        g3_pass = False
        g3_measured = "missing `bao_outboard` section"
    gates.append(
        GateResult(
            index=3,
            gate="b3_bao_outboard_and_failover",
            metric="Bao outboard overhead, range verify latency, poison reject & failover",
            measured=g3_measured,
            threshold="overhead < 1.0% AND range_verify < 2000 us AND poisoned >= 1 AND failover >= 1",
            passed=g3_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 4: b3_merkle_sync_wire_reduction
    # -------------------------------------------------------------------------
    ms = get_section(bench, "merkle_sync")
    if ms is not None:
        verified = as_bool(ms.get("verified"))
        wire_ratio = as_float(ms.get("wire_reduction_ratio"))
        g4_pass = verified is True and wire_ratio is not None and wire_ratio >= 50.0
        g4_measured = f"verified={verified}, wire_reduction={fmt_num(wire_ratio, 2, 'x')}"
    else:
        g4_pass = False
        g4_measured = "missing `merkle_sync` section"
    gates.append(
        GateResult(
            index=4,
            gate="b3_merkle_sync_wire_reduction",
            metric="Interactive BLAKE3 Merkle sync verification & wire reduction ratio",
            measured=g4_measured,
            threshold="verified == True AND wire_reduction_ratio >= 50.0x",
            passed=g4_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 5: b3_merkle_dir_incremental_speedup
    # -------------------------------------------------------------------------
    md = get_section(bench, "merkle_dir")
    if md is not None:
        digests_match = as_bool(md.get("digests_match"))
        files_rehashed = as_int(md.get("files_rehashed"))
        speedup_inc = as_float(md.get("speedup_inc_vs_cold"))
        g5_pass = (
            digests_match is True
            and files_rehashed == 1
            and speedup_inc is not None
            and speedup_inc >= 20.0
        )
        g5_measured = (
            f"digests_match={digests_match}, "
            f"files_rehashed={fmt_int(files_rehashed)}, "
            f"speedup={fmt_num(speedup_inc, 2, 'x')}"
        )
    else:
        g5_pass = False
        g5_measured = "missing `merkle_dir` section"
    gates.append(
        GateResult(
            index=5,
            gate="b3_merkle_dir_incremental_speedup",
            metric="Incremental Merkle directory 1-file edit exactness & speedup",
            measured=g5_measured,
            threshold="digests_match == True AND files_rehashed == 1 AND speedup >= 20.0x",
            passed=g5_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 6: b3_sha256_eviction_speedup
    # -------------------------------------------------------------------------
    sb = get_section(bench, "sha256_bridge")
    if sb is not None:
        speedup_b3 = as_float(sb.get("blake3_vs_sha256_speedup"))
        cache_hits = as_int(sb.get("cache_hits"))
        g6_pass = (
            speedup_b3 is not None
            and speedup_b3 >= 3.0
            and cache_hits is not None
            and cache_hits >= 1
        )
        g6_measured = (
            f"blake3_vs_sha256={fmt_num(speedup_b3, 2, 'x')}, "
            f"cache_hits={fmt_int(cache_hits)}"
        )
    else:
        g6_pass = False
        g6_measured = "missing `sha256_bridge` section"
    gates.append(
        GateResult(
            index=6,
            gate="b3_sha256_eviction_speedup",
            metric="BLAKE3 vs SHA-256 throughput speedup & boundary index cache hits",
            measured=g6_measured,
            threshold="blake3_vs_sha256_speedup >= 3.0x AND cache_hits >= 1",
            passed=g6_pass,
        )
    )

    # -------------------------------------------------------------------------
    # Gate 7: b3_chunk_cas_dedup_and_integrity
    # -------------------------------------------------------------------------
    cc = get_section(bench, "chunk_cas")
    if cc is not None:
        dedup_ratio = as_float(cc.get("dedup_ratio"))
        tamper_rejected = as_bool(cc.get("tamper_rejected"))
        g7_pass = (
            dedup_ratio is not None
            and dedup_ratio >= 7.0
            and tamper_rejected is True
        )
        g7_measured = (
            f"dedup_ratio={fmt_num(dedup_ratio, 2, 'x')}, "
            f"tamper_rejected={tamper_rejected}"
        )
    else:
        g7_pass = False
        g7_measured = "missing `chunk_cas` section"
    gates.append(
        GateResult(
            index=7,
            gate="b3_chunk_cas_dedup_and_integrity",
            metric="16 KiB BLAKE3 chunk CAS dedup ratio & fail-closed tamper rejection",
            measured=g7_measured,
            threshold="dedup_ratio >= 7.0x AND tamper_rejected == True",
            passed=g7_pass,
        )
    )

    return gates


def render_markdown(report: Dict[str, Any]) -> str:
    summary = report["summary"]
    status_badge = "PASS" if summary["all_passed"] else "FAIL"
    lines: List[str] = [
        "# Mantle BLAKE3 100x Gauntlet Scorecard",
        "",
        f"- **Status**: **{status_badge}** ({summary['passed']}/{summary['total']} hard gates passed)",
        f"- **Timestamp (UTC)**: `{report['timestamp_utc']}`",
        f"- **Host**: `{report['host']}` (`{report['platform']}`)",
        f"- **Mantle CLI**: `{report['mantle_bin']}` (`{report['mantle_version']}`)",
        f"- **Mantle Core**: `{report['mantle_core_bin']}`",
        f"- **Benchmark Config**: `--size-mb {report['size_mb']} --repeats {report['repeats']}` "
        f"(elapsed `{report['bench_elapsed_ms']:.1f} ms`)",
    ]
    if report.get("bench_error"):
        lines.append(f"- **Benchmark Error**: `{report['bench_error']}`")

    lines.extend(
        [
            "",
            "## Hard Gate Results",
            "",
            "| # | Gate | Metric | Measured | Threshold | Status |",
            "|---:|---|---|---|---|---|",
        ]
    )
    for g in report["gates"]:
        status = "PASS" if g["passed"] else "FAIL"
        lines.append(
            f"| {g['index']} | `{g['gate']}` | {g['metric']} | {g['measured']} | {g['threshold']} | **{status}** |"
        )

    # Binary symbol audit details
    ba = report["binary_audit"]
    lines.extend(
        [
            "",
            "## 1. Binary Kernel Audit (`nm -C`)",
            "",
            "| Check | Result | Symbol Count |",
            "|---|---|---:|",
            f"| BLAKE3 AVX-512 kernel (`avx512`) | `{ba['avx512_found']}` | {ba['avx512_symbol_count']} |",
            f"| BLAKE3 Rayon parallelism (`RayonJoin`) | `{ba['rayon_join_found']}` | {ba['rayon_join_symbol_count']} |",
            f"| BLAKE3 AVX2 fallback (`avx2`) | `{ba['avx2_found']}` | {ba['avx2_symbol_count']} |",
            f"| BLAKE3 SSE4.1 fallback (`sse41`) | `{ba['sse41_found']}` | {ba['sse41_symbol_count']} |",
        ]
    )
    if ba.get("error"):
        lines.append(f"\n> Binary audit error: `{ba['error']}`")

    bench = report.get("bench") or {}

    # File hashing
    fh = get_section(bench, "file_hash")
    if fh:
        lines.extend(
            [
                "",
                "## 2. Parallel `mmap` + Rayon File Hashing (`file_hash`)",
                "",
                "| Mode | Latency (ms) | Throughput (MiB/s) |",
                "|---|---:|---:|",
                f"| Serial `read()` | {fmt_num(as_float(fh.get('serial_read_ms')))} | {fmt_num(as_float(fh.get('serial_mibs')), 1)} |",
                f"| `mmap` single-thread | {fmt_num(as_float(fh.get('mmap_single_ms')))} | {fmt_num(as_float(fh.get('mmap_single_mibs')), 1)} |",
                f"| `mmap` + Rayon | {fmt_num(as_float(fh.get('mmap_rayon_ms')))} | {fmt_num(as_float(fh.get('mmap_rayon_mibs')), 1)} |",
                "",
                f"- Payload: `{fmt_bytes(as_int(fh.get('size_bytes')))}` | "
                f"Speedup (Rayon vs serial): **{fmt_num(as_float(fh.get('speedup_rayon_vs_serial')), 2, 'x')}** | "
                f"Digests match: `{fh.get('digests_match')}`",
            ]
        )

    # Bao outboard
    bao = get_section(bench, "bao_outboard")
    if bao:
        lines.extend(
            [
                "",
                "## 3. Persistent Bao Outboard & Multi-Peer Failover (`bao_outboard`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Blob size | {fmt_bytes(as_int(bao.get('blob_bytes')))} |",
                f"| Outboard size | {fmt_bytes(as_int(bao.get('outboard_bytes')))} ({fmt_num(as_float(bao.get('overhead_pct')), 3, '%')}) |",
                f"| Cold ingest | {fmt_num(as_float(bao.get('cold_ingest_us')), 1, ' us')} |",
                f"| Warm open | {fmt_num(as_float(bao.get('warm_open_us')), 1, ' us')} ({fmt_num(as_float(bao.get('speedup_warm_vs_cold')), 1, 'x')} faster) |",
                f"| Range verify | {fmt_num(as_float(bao.get('range_verify_us')), 1, ' us')} |",
                f"| Poisoned chunks rejected | {fmt_int(as_int(bao.get('poisoned_chunks_rejected')))} |",
                f"| Failover recoveries | {fmt_int(as_int(bao.get('failover_recoveries')))} |",
            ]
        )

    # Merkle sync
    ms = get_section(bench, "merkle_sync")
    if ms:
        lines.extend(
            [
                "",
                "## 4. Interactive BLAKE3 Merkle Sync (`merkle_sync`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Total payload | {fmt_bytes(as_int(ms.get('total_bytes')))} |",
                f"| Wire bytes transferred | {fmt_bytes(as_int(ms.get('total_wire_bytes')))} |",
                f"| Wire reduction ratio | **{fmt_num(as_float(ms.get('wire_reduction_ratio')), 2, 'x')}** |",
                f"| Protocol rounds | {fmt_int(as_int(ms.get('rounds')))} |",
                f"| Diff latency | {fmt_num(as_float(ms.get('diff_us')), 1, ' us')} |",
                f"| Verified | `{ms.get('verified')}` |",
            ]
        )

    # Merkle dir
    md = get_section(bench, "merkle_dir")
    if md:
        lines.extend(
            [
                "",
                "## 5. Incremental Merkle Directory Hashing (`merkle_dir`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Total files | {fmt_int(as_int(md.get('total_files')))} |",
                f"| Cold build | {fmt_num(as_float(md.get('cold_build_us')), 1, ' us')} |",
                f"| 1-file incremental update | {fmt_num(as_float(md.get('incremental_1file_us')), 1, ' us')} |",
                f"| Files rehashed | {fmt_int(as_int(md.get('files_rehashed')))} |",
                f"| Incremental speedup | **{fmt_num(as_float(md.get('speedup_inc_vs_cold')), 2, 'x')}** |",
                f"| Digests match | `{md.get('digests_match')}` |",
            ]
        )

    # SHA-256 bridge
    sb = get_section(bench, "sha256_bridge")
    if sb:
        lines.extend(
            [
                "",
                "## 6. SHA-256 Eviction & Boundary Translation Index (`sha256_bridge`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Buffer size | {fmt_bytes(as_int(sb.get('size_bytes')))} |",
                f"| BLAKE3 throughput | {fmt_num(as_float(sb.get('blake3_mibs')), 1, ' MiB/s')} |",
                f"| SHA-256 throughput | {fmt_num(as_float(sb.get('sha256_mibs')), 1, ' MiB/s')} |",
                f"| BLAKE3 vs SHA-256 speedup | **{fmt_num(as_float(sb.get('blake3_vs_sha256_speedup')), 2, 'x')}** |",
                f"| Warm index hit latency | {fmt_num(as_float(sb.get('warm_hit_us')), 2, ' us')} |",
                f"| Index cache hits | {fmt_int(as_int(sb.get('cache_hits')))} |",
            ]
        )

    # Primitives
    pr = get_section(bench, "primitives")
    if pr:
        lines.extend(
            [
                "",
                "## 7. Zero-Allocation BLAKE3 Primitives (`primitives`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| `Digest32` size | {fmt_int(as_int(pr.get('digest32_bytes')), ' B')} |",
                f"| `String` hex key approx size | {fmt_int(as_int(pr.get('string_key_approx_bytes')), ' B')} |",
                f"| Memory reduction ratio | **{fmt_num(as_float(pr.get('memory_ratio')), 2, 'x')}** |",
                f"| Keyed MAC throughput | {fmt_num(as_float(pr.get('keyed_mac_mibs')), 1, ' MiB/s')} |",
            ]
        )

    # Chunk CAS
    cc = get_section(bench, "chunk_cas")
    if cc:
        lines.extend(
            [
                "",
                "## 8. 16 KiB BLAKE3 Chunk-Granularity `.cas/` Dedup (`chunk_cas`)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Revisions stored | {fmt_int(as_int(cc.get('revisions')))} ({fmt_bytes(as_int(cc.get('revision_bytes')))} each) |",
                f"| Logical bytes | {fmt_bytes(as_int(cc.get('logical_bytes')))} |",
                f"| Physical chunk bytes | {fmt_bytes(as_int(cc.get('physical_chunk_bytes')))} |",
                f"| Dedup ratio | **{fmt_num(as_float(cc.get('dedup_ratio')), 2, 'x')}** |",
                f"| Fail-closed tamper rejected | `{cc.get('tamper_rejected')}` |",
            ]
        )

    lines.append("")
    return "\n".join(lines)


def write_text_file(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Mantle BLAKE3 100x Gauntlet & Hard Gate Checker"
    )
    parser.add_argument(
        "--mantle-bin",
        default=DEFAULT_MANTLE_BIN,
        help=f"Path to mantle CLI binary (default: {DEFAULT_MANTLE_BIN})",
    )
    parser.add_argument(
        "--mantle-core-bin",
        default=DEFAULT_MANTLE_CORE_BIN,
        help=f"Path to mantle-core binary for nm -C symbol audit (default: {DEFAULT_MANTLE_CORE_BIN})",
    )
    parser.add_argument(
        "--size-mb",
        type=int,
        default=128,
        help="Payload size in MiB for `mantle blake3 bench` (default: 128)",
    )
    parser.add_argument(
        "--repeats",
        type=int,
        default=3,
        help="Repeat count for `mantle blake3 bench` (default: 3)",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional output path for structured JSON report",
    )
    parser.add_argument(
        "--md-out",
        type=Path,
        default=None,
        help="Optional output path for Markdown scorecard",
    )
    parser.add_argument(
        "--gate",
        action="store_true",
        help="Enforce all 7 hard gates (exit 0 iff 7/7 PASS, else exit 1)",
    )
    args = parser.parse_args(argv)

    mantle_version = probe_mantle_version(args.mantle_bin)
    binary_audit = audit_mantle_core_symbols(args.mantle_core_bin)
    bench_run = run_blake3_bench(args.mantle_bin, args.size_mb, args.repeats)

    gates = evaluate_gates(binary_audit, bench_run["data"])
    passed_count = sum(1 for g in gates if g.passed)
    total_count = len(gates)
    all_passed = passed_count == total_count and bench_run["ok"]

    report: Dict[str, Any] = {
        "schema": SCHEMA_VERSION,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        ),
        "host": socket.gethostname(),
        "platform": f"{platform.system()} {platform.machine()}",
        "mantle_bin": args.mantle_bin,
        "mantle_core_bin": args.mantle_core_bin,
        "mantle_version": mantle_version,
        "size_mb": args.size_mb,
        "repeats": args.repeats,
        "bench_ok": bench_run["ok"],
        "bench_returncode": bench_run["returncode"],
        "bench_elapsed_ms": bench_run["elapsed_ms"],
        "bench_error": bench_run["error"],
        "binary_audit": binary_audit,
        "bench": bench_run["data"],
        "gates": [asdict(g) for g in gates],
        "summary": {
            "passed": passed_count,
            "total": total_count,
            "all_passed": all_passed,
        },
    }

    md_text = render_markdown(report)
    if args.json_out is not None:
        write_text_file(args.json_out, json.dumps(report, indent=2) + "\n")
    if args.md_out is not None:
        write_text_file(args.md_out, md_text)

    print(md_text)

    if args.gate:
        return 0 if all_passed else 1
    return 0 if bench_run["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
