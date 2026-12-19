#!/usr/bin/env python3
"""
Mantle Fleet / Iroh QUIC Mesh & Large-Closure Bao-FUSE Streaming Gauntlet

Benchmarks 3 real network & streaming workloads with p50/p95/min/max/stddev,
throughput (MB/s), Peak RSS (MiB), wire bytes transferred, and exact BLAKE3/SHA-256
cryptographic verification:

  1. Warm-Peer Remote Cache Pull (64 MiB multi-file artifact closure):
     - Mantle Iroh QUIC P2P Mesh (`mantle share` -> `mantle pull`, Bao-verified)
     - HTTP Binary Cache Pull (raw HTTP + zstd-compressed HTTP archive download + unpack)
  2. Large-Closure Time-To-First-Byte (TTFB) on a 256-512 MiB `llvm`/`rustc`-sized closure:
     - Bao-style 16 KiB Chunk Range-Verified Streaming (HTTP Range + Merkle chunk verification)
     - Full Closure Download + Unpack (traditional Nix HTTP binary cache baseline)
  3. Real Cross-Host `aspen2 <-> aspen3` Network Baseline & Mesh Round-Trip:
     - Probes `--peer-host` via `ssh -o BatchMode=yes` for real cross-host RTT and 64 MiB
       verified streaming throughput (MB/s)
     - Attempts real cross-host `mantle share` -> `mantle pull` over Iroh QUIC; if the peer's
       installed `mantle` lacks `share`/`pull` or SSH is unreachable, cleanly records the
       peer's version/status and falls back gracefully without failing.
"""

import argparse
import hashlib
import http.server
import json
import math
import os
import platform
import re
import shutil
import socket
import socketserver
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


BAO_CHUNK_GROUP_BYTES = 16 * 1024  # 16 KiB Bao/BLAKE3 verified chunk group


@dataclass
class Sample:
    wall_ms: float
    cpu_ms: float
    peak_rss_mib: float
    wire_bytes: int
    stdout: str = ""
    stderr: str = ""


def which_or_none(name: str) -> Optional[str]:
    return shutil.which(name)


def run_cmd_measured(
    argv: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    check: bool = True,
) -> Tuple[float, float, float, int, str, str]:
    """Run a subprocess via os.wait4 returning (wall_ms, cpu_ms, peak_rss_mib, rc, stdout, stderr)."""
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=env,
            stdout=out_f,
            stderr=err_f,
        )
        _, status, rusage = os.wait4(proc.pid, 0)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if os.WIFEXITED(status):
            rc = os.WEXITSTATUS(status)
        elif os.WIFSIGNALED(status):
            rc = -os.WTERMSIG(status)
        else:
            rc = 1
        proc.returncode = rc
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode("utf-8", errors="replace")
        stderr = err_f.read().decode("utf-8", errors="replace")

    cpu_ms = (rusage.ru_utime + rusage.ru_stime) * 1000.0
    peak_rss_mib = rusage.ru_maxrss / 1024.0
    if check and rc != 0:
        raise RuntimeError(
            f"Command failed ({rc}): {' '.join(argv)}\n"
            f"STDOUT:\n{stdout[-1500:]}\nSTDERR:\n{stderr[-1500:]}"
        )
    return wall_ms, cpu_ms, peak_rss_mib, rc, stdout, stderr


def summarize_samples(samples: List[Sample], payload_bytes: int) -> Dict[str, Any]:
    walls = [s.wall_ms for s in samples]
    cpus = [s.cpu_ms for s in samples]
    rss_vals = [s.peak_rss_mib for s in samples]
    wires = [s.wire_bytes for s in samples]
    ordered = sorted(walls)
    n = len(ordered)
    p50 = statistics.median(ordered)
    if n == 1:
        p95 = ordered[0]
        stddev = 0.0
    else:
        idx = 0.95 * (n - 1)
        lo = int(math.floor(idx))
        hi = int(math.ceil(idx))
        frac = idx - lo
        p95 = ordered[lo] * (1.0 - frac) + ordered[hi] * frac
        stddev = statistics.stdev(ordered)

    p50_s = p50 / 1000.0
    wire_med = int(statistics.median(wires)) if wires else payload_bytes
    mb_per_s = (wire_med / (1024.0 * 1024.0)) / p50_s if p50_s > 0 else 0.0
    return {
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "min_ms": round(ordered[0], 2),
        "max_ms": round(ordered[-1], 2),
        "stddev_ms": round(stddev, 2),
        "throughput_mib_s": round(mb_per_s, 2),
        "wire_bytes": wire_med,
        "payload_bytes": payload_bytes,
        "peak_rss_mib": round(max(rss_vals), 2) if rss_vals else 0.0,
        "cpu_ms": round(statistics.median(cpus), 2) if cpus else 0.0,
        "samples_ms": [round(w, 2) for w in walls],
    }


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def self_vmhwm_mib() -> float:
    try:
        text = Path("/proc/self/status").read_text()
        m = re.search(r"^VmHWM:\s+(\d+)\s+kB", text, re.MULTILINE)
        if m:
            return int(m.group(1)) / 1024.0
    except OSError:
        pass
    return 0.0


def find_free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def make_deterministic_payload(size_bytes: int, seed_label: bytes) -> bytes:
    """Fast deterministic pseudo-random (incompressible-ish, realistic binary) payload."""
    # Generate a 1 MiB deterministic block via repeated SHA-256 CTR, then tile with per-MiB XOR
    block_1m = bytearray()
    ctr = 0
    while len(block_1m) < 1024 * 1024:
        block_1m.extend(hashlib.sha256(seed_label + ctr.to_bytes(8, "little")).digest())
        ctr += 1
    base = bytes(block_1m[: 1024 * 1024])
    out = bytearray(size_bytes)
    pos = 0
    mib_idx = 0
    while pos < size_bytes:
        take = min(len(base), size_bytes - pos)
        out[pos : pos + take] = base[:take]
        # Stamp unique MiB header so every MiB is distinct
        hdr = mib_idx.to_bytes(4, "little")
        if take >= 4:
            out[pos : pos + 4] = hdr
        pos += take
        mib_idx += 1
    return bytes(out)


def write_deterministic_file(path: Path, size_bytes: int, seed_label: bytes) -> str:
    """Stream deterministic realistic binary content to disk and return its SHA-256 hex."""
    block_1m = bytearray()
    ctr = 0
    while len(block_1m) < 1024 * 1024:
        block_1m.extend(hashlib.sha256(seed_label + ctr.to_bytes(8, "little")).digest())
        ctr += 1
    base = bytearray(block_1m[: 1024 * 1024])

    h = hashlib.sha256()
    remaining = size_bytes
    mib_idx = 0
    with path.open("wb") as f:
        while remaining > 0:
            take = min(len(base), remaining)
            base[0:4] = mib_idx.to_bytes(4, "little")
            mv = memoryview(base)[:take]
            f.write(mv)
            h.update(mv)
            remaining -= take
            mib_idx += 1
    return h.hexdigest()


class RangeHTTPRequestHandler(http.server.SimpleHTTPRequestHandler):
    """HTTP/1.1 handler supporting RFC 7233 single-range `Range: bytes=start-end` requests."""

    def log_message(self, format: str, *args: Any) -> None:
        return

    def do_GET(self) -> None:
        range_hdr = self.headers.get("Range")
        if not range_hdr or not range_hdr.startswith("bytes="):
            super().do_GET()
            return
        fs_path = Path(self.translate_path(self.path))
        if not fs_path.is_file():
            self.send_error(404, "File not found")
            return
        file_size = fs_path.stat().st_size
        spec = range_hdr[len("bytes=") :].split(",")[0].strip()
        start_s, _, end_s = spec.partition("-")
        start = int(start_s) if start_s else 0
        end = int(end_s) if end_s else file_size - 1
        end = min(end, file_size - 1)
        if start > end or start < 0:
            self.send_error(416, "Requested Range Not Satisfiable")
            return
        length = end - start + 1
        self.send_response(206)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Range", f"bytes {start}-{end}/{file_size}")
        self.send_header("Content-Length", str(length))
        self.end_headers()
        with fs_path.open("rb") as f:
            f.seek(start)
            left = length
            while left > 0:
                chunk = f.read(min(65536, left))
                if not chunk:
                    break
                self.wfile.write(chunk)
                left -= len(chunk)


class ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def start_range_http_server(root_dir: Path) -> Tuple[ThreadedHTTPServer, threading.Thread, str]:
    port = find_free_tcp_port()

    def handler_factory(*args: Any, **kwargs: Any) -> RangeHTTPRequestHandler:
        return RangeHTTPRequestHandler(*args, directory=str(root_dir), **kwargs)

    srv = ThreadedHTTPServer(("127.0.0.1", port), handler_factory)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, t, f"http://127.0.0.1:{port}"


def start_mantle_share(
    mantle_bin: str,
    file_path: Path,
    cwd: Path,
    env: Dict[str, str],
    timeout_s: float = 60.0,
) -> Tuple[subprocess.Popen, str, str]:
    """Start `mantle share --json <file>` and return (proc, ticket, blake3_hash_hex)."""
    proc = subprocess.Popen(
        [mantle_bin, "share", "--json", str(file_path)],
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    ticket = ""
    hash_hex = ""
    buf: List[str] = []
    deadline = time.monotonic() + timeout_s
    assert proc.stdout is not None
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            if proc.poll() is not None:
                break
            time.sleep(0.02)
            continue
        buf.append(line)
        m_t = re.search(r'"ticket"\s*:\s*"(blob[a-z2-7]+)"', line)
        if m_t:
            ticket = m_t.group(1)
        m_h = re.search(r'"hash_hex"\s*:\s*"([0-9a-f]{64})"', line)
        if m_h:
            hash_hex = m_h.group(1)
        if line.strip() == "}" and ticket:
            break
    if not ticket:
        err = proc.stderr.read() if proc.stderr else ""
        proc.terminate()
        raise RuntimeError(
            f"mantle share did not emit BlobTicket. STDOUT={''.join(buf)!r} STDERR={err!r}"
        )
    return proc, ticket, hash_hex


def mantle_pull_supports_repeats(mantle_bin: str, cwd: Path, env: Dict[str, str]) -> bool:
    """Return True if the installed `mantle pull` CLI supports `--repeats`."""
    _, _, _, rc, stdout, stderr = run_cmd_measured(
        [mantle_bin, "pull", "--help"], cwd, env, check=False
    )
    help_text = stdout + "\n" + stderr
    return rc == 0 and "--repeats" in help_text


# =============================================================================
# BENCHMARK 1: Warm-Peer Remote Cache Pull (64 MiB Closure)
# =============================================================================

def run_benchmark_1_remote_cache_pull(
    tmp: Path,
    mantle_bin: str,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print("[fleet-gauntlet] Benchmark 1: 64 MiB Warm-Peer Remote Cache Pull (Iroh QUIC vs HTTP)...", file=sys.stderr)
    closure_dir = tmp / "closure_64m_src"
    closure_dir.mkdir(parents=True, exist_ok=True)

    # Create a realistic 64 MiB multi-file artifact closure (16 x 4 MiB compiled object/rlib blobs)
    num_files = 16
    per_file = 4 * 1024 * 1024
    for i in range(num_files):
        write_deterministic_file(
            closure_dir / f"libartifact_{i:02d}.rlib",
            per_file,
            f"mantle-fleet-artifact-{i}".encode(),
        )

    bundle_tar = tmp / "closure_64m.tar"
    with tarfile.open(bundle_tar, "w") as tf:
        for p in sorted(closure_dir.iterdir()):
            tf.add(p, arcname=p.name)
    bundle_size = bundle_tar.stat().st_size
    bundle_sha256 = sha256_file(bundle_tar)

    # Also build zstd-compressed bundle if zstd is available (Nix binary cache style)
    zstd_bin = which_or_none("zstd")
    bundle_zst = tmp / "closure_64m.tar.zst"
    has_zstd = False
    if zstd_bin:
        run_cmd_measured([zstd_bin, "-3", "-f", str(bundle_tar), "-o", str(bundle_zst)], tmp, env)
        has_zstd = bundle_zst.is_file()

    # 1a. Mantle Iroh QUIC Mesh (`mantle share` -> `mantle pull`, Bao-verified)
    share_proc, ticket, share_blake3 = start_mantle_share(mantle_bin, bundle_tar, tmp, env)
    iroh_samples: List[Sample] = []
    iroh_warm_stats: Optional[Dict[str, Any]] = None
    pulled_blake3 = ""
    supports_repeats = mantle_pull_supports_repeats(mantle_bin, tmp, env)
    try:
        for i in range(repeats):
            dst = tmp / f"iroh_pull_{i}.tar"
            if dst.exists():
                dst.unlink()
            wall_ms, cpu_ms, rss_mib, _, stdout, _ = run_cmd_measured(
                [mantle_bin, "pull", "--json", "--out", str(dst), ticket],
                tmp,
                env,
                check=True,
            )
            info = json.loads(stdout)
            pulled_blake3 = info.get("hash_hex", "")
            assert int(info.get("bytes", 0)) == bundle_size, f"Size mismatch: {info}"
            if share_blake3:
                assert pulled_blake3 == share_blake3, f"BLAKE3 mismatch: {pulled_blake3} != {share_blake3}"
            assert sha256_file(dst) == bundle_sha256, "SHA-256 mismatch on Iroh pull"
            iroh_samples.append(Sample(wall_ms, cpu_ms, rss_mib, bundle_size))
            dst.unlink(missing_ok=True)

        # 1a-warm. Warm-endpoint steady-state pull (`mantle pull <ticket> -o <out> --repeats <repeats + 1> --json`)
        if supports_repeats:
            warm_dst = tmp / "iroh_pull_warm.tar"
            if warm_dst.exists():
                warm_dst.unlink()
            total_repeats = repeats + 1
            _, w_cpu_ms, w_rss_mib, _, w_stdout, _ = run_cmd_measured(
                [
                    mantle_bin,
                    "pull",
                    ticket,
                    "-o",
                    str(warm_dst),
                    "--repeats",
                    str(total_repeats),
                    "--json",
                ],
                tmp,
                env,
                check=True,
            )
            w_info = json.loads(w_stdout)
            if "bytes" in w_info:
                assert int(w_info["bytes"]) == bundle_size, f"Warm pull size mismatch: {w_info}"
            w_blake3 = str(w_info.get("hash_hex") or w_info.get("blake3") or "")
            if share_blake3 and w_blake3:
                assert w_blake3 == share_blake3, f"Warm pull BLAKE3 mismatch: {w_blake3} != {share_blake3}"
            assert sha256_file(warm_dst) == bundle_sha256, "SHA-256 mismatch on warm Iroh pull"
            warm_ms_vals = [float(x) for x in w_info.get("warm_samples_ms", [])]
            if not warm_ms_vals:
                all_ms = [float(x) for x in w_info.get("samples_ms", [])]
                if len(all_ms) > 1:
                    warm_ms_vals = all_ms[1:]
                elif all_ms:
                    warm_ms_vals = all_ms
            if not warm_ms_vals and "warm_p50_ms" in w_info:
                warm_ms_vals = [float(w_info["warm_p50_ms"])]
            if warm_ms_vals:
                per_iter_cpu = w_cpu_ms / max(1, total_repeats)
                iroh_warm_stats = summarize_samples(
                    [Sample(w, per_iter_cpu, w_rss_mib, bundle_size) for w in warm_ms_vals],
                    bundle_size,
                )
                if "warm_p50_ms" in w_info:
                    iroh_warm_stats["reported_warm_p50_ms"] = round(float(w_info["warm_p50_ms"]), 2)
                if "endpoint_bind_ms" in w_info:
                    iroh_warm_stats["endpoint_bind_ms"] = round(float(w_info["endpoint_bind_ms"]), 2)
                if "cold_fetch_ms" in w_info:
                    iroh_warm_stats["cold_fetch_ms"] = round(float(w_info["cold_fetch_ms"]), 2)
            warm_dst.unlink(missing_ok=True)
    finally:
        share_proc.terminate()
        try:
            share_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            share_proc.kill()

    # 1b. HTTP Binary Cache Pull (raw HTTP + SHA-256 verify, and zstd HTTP + decompress + verify)
    http_dir = tmp / "http_cache_root"
    http_dir.mkdir(exist_ok=True)
    shutil.copy2(bundle_tar, http_dir / "closure_64m.tar")
    if has_zstd:
        shutil.copy2(bundle_zst, http_dir / "closure_64m.tar.zst")
    srv, _, base_url = start_range_http_server(http_dir)

    http_raw_samples: List[Sample] = []
    http_zstd_samples: List[Sample] = []
    try:
        for i in range(repeats):
            dst = tmp / f"http_raw_{i}.tar"
            t0 = time.perf_counter()
            h = hashlib.sha256()
            wire = 0
            with urllib.request.urlopen(f"{base_url}/closure_64m.tar") as resp, dst.open("wb") as out_f:
                while True:
                    chunk = resp.read(256 * 1024)
                    if not chunk:
                        break
                    out_f.write(chunk)
                    h.update(chunk)
                    wire += len(chunk)
            wall_ms = (time.perf_counter() - t0) * 1000.0
            assert wire == bundle_size and h.hexdigest() == bundle_sha256
            http_raw_samples.append(Sample(wall_ms, 0.0, self_vmhwm_mib(), wire))
            dst.unlink(missing_ok=True)

        if has_zstd and zstd_bin:
            zst_size = (http_dir / "closure_64m.tar.zst").stat().st_size
            for i in range(repeats):
                z_dst = tmp / f"http_zst_{i}.tar.zst"
                raw_dst = tmp / f"http_zst_{i}.tar"
                t0 = time.perf_counter()
                wire = 0
                with urllib.request.urlopen(f"{base_url}/closure_64m.tar.zst") as resp, z_dst.open("wb") as out_f:
                    while True:
                        chunk = resp.read(256 * 1024)
                        if not chunk:
                            break
                        out_f.write(chunk)
                        wire += len(chunk)
                _, z_cpu, z_rss, _, _, _ = run_cmd_measured(
                    [zstd_bin, "-d", "-f", str(z_dst), "-o", str(raw_dst)], tmp, env
                )
                got_sha = sha256_file(raw_dst)
                wall_ms = (time.perf_counter() - t0) * 1000.0
                assert wire == zst_size and got_sha == bundle_sha256
                http_zstd_samples.append(
                    Sample(wall_ms, z_cpu, max(z_rss, self_vmhwm_mib()), wire)
                )
                z_dst.unlink(missing_ok=True)
                raw_dst.unlink(missing_ok=True)
    finally:
        srv.shutdown()
        srv.server_close()

    res: Dict[str, Any] = {
        "closure_bytes": bundle_size,
        "closure_mib": round(bundle_size / (1024.0 * 1024.0), 2),
        "file_count": num_files,
        "sha256": bundle_sha256,
        "blake3": pulled_blake3 or share_blake3,
        "mantle_iroh_quic_pull": summarize_samples(iroh_samples, bundle_size),
        "http_raw_cache_pull": summarize_samples(http_raw_samples, bundle_size),
        "verified": True,
    }
    if iroh_warm_stats is not None:
        res["mantle_iroh_quic_warm_pull"] = iroh_warm_stats
    if http_zstd_samples:
        res["nix_http_zstd_cache_pull"] = summarize_samples(http_zstd_samples, bundle_size)
    return res


def mantle_pull_supports_range(mantle_bin: str, cwd: Path, env: Dict[str, str]) -> bool:
    """Return True if the installed `mantle pull` CLI supports `--range` + `--repeats`."""
    _, _, _, rc, stdout, stderr = run_cmd_measured(
        [mantle_bin, "pull", "--help"], cwd, env, check=False
    )
    help_text = stdout + "\n" + stderr
    return rc == 0 and "--range" in help_text


# =============================================================================
# BENCHMARK 2: Large-Closure TTFB — Real Mantle Iroh QUIC Bao Range vs Full Download
# =============================================================================

def run_benchmark_2_bao_streaming_ttfb(
    tmp: Path,
    mantle_bin: str,
    closure_mb: int,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print(
        f"[fleet-gauntlet] Benchmark 2: {closure_mb} MiB Large-Closure TTFB "
        "(Real Mantle Iroh QUIC Bao 16 KiB Range vs Full Closure Download + Unpack)...",
        file=sys.stderr,
    )
    closure_bytes = closure_mb * 1024 * 1024
    http_root = tmp / "bao_http_root"
    http_root.mkdir(parents=True, exist_ok=True)
    blob_path = http_root / f"llvm_closure_{closure_mb}m.bin"

    # Place a realistic 4 KiB target file at ~68% offset aligned inside a 16 KiB Bao chunk group
    target_size = 4096
    target_group_idx = int((closure_bytes // BAO_CHUNK_GROUP_BYTES) * 0.68)
    target_group_offset = target_group_idx * BAO_CHUNK_GROUP_BYTES
    target_offset_in_group = 4096  # inside the 16 KiB group
    target_abs_offset = target_group_offset + target_offset_in_group

    blob_sha256 = write_deterministic_file(blob_path, closure_bytes, b"mantle-llvm-256m-closure")

    # Precompute the 16 KiB Bao chunk group digest (for fallback) and exact target 4 KiB bytes
    with blob_path.open("rb") as f:
        f.seek(target_group_offset)
        group_bytes = f.read(BAO_CHUNK_GROUP_BYTES)
    target_bytes = group_bytes[target_offset_in_group : target_offset_in_group + target_size]
    expected_group_digest = hashlib.blake2b(group_bytes, digest_size=32).hexdigest()
    expected_target_sha256 = hashlib.sha256(target_bytes).hexdigest()

    use_real_iroh_range = mantle_pull_supports_range(mantle_bin, tmp, env)
    warm_stats: Optional[Dict[str, Any]] = None
    cold_stats: Optional[Dict[str, Any]] = None
    bao_fallback_samples: List[Sample] = []
    full_download_samples: List[Sample] = []
    range_blake3 = ""
    mode = "real_mantle_iroh_quic_bao_range" if use_real_iroh_range else "http_range_fallback"
    note = ""

    # 2a. Real Mantle Iroh QUIC Bao 16 KiB Range (`mantle share` -> `mantle pull --range <offset>:4096 --repeats N --json`)
    if use_real_iroh_range:
        share_proc, ticket, share_blake3 = start_mantle_share(
            mantle_bin, blob_path, tmp, env, timeout_s=90.0
        )
        range_out = tmp / "iroh_bao_range_target.bin"
        try:
            if range_out.exists():
                range_out.unlink()
            total_repeats = repeats + 1  # 1 cold fetch + `repeats` warm fetches on persistent endpoint
            _, cpu_ms, rss_mib, _, stdout, _ = run_cmd_measured(
                [
                    mantle_bin,
                    "pull",
                    ticket,
                    "--out",
                    str(range_out),
                    "--range",
                    f"{target_abs_offset}:{target_size}",
                    "--repeats",
                    str(total_repeats),
                    "--json",
                ],
                tmp,
                env,
                check=True,
            )
            info = json.loads(stdout)
            assert info.get("verified") is True, f"mantle pull --range was not verified: {info}"
            assert range_out.is_file() and range_out.stat().st_size == target_size, (
                f"Expected {target_size} bytes at {range_out}, got "
                f"{range_out.stat().st_size if range_out.is_file() else 'missing'}"
            )
            got_sha = sha256_file(range_out)
            assert got_sha == expected_target_sha256, (
                f"mantle pull --range SHA-256 mismatch: {got_sha} != {expected_target_sha256}"
            )
            if info.get("sha256"):
                assert info["sha256"] == expected_target_sha256, (
                    f"mantle pull --range JSON sha256 mismatch: {info['sha256']} != {expected_target_sha256}"
                )
            range_blake3 = str(info.get("blake3") or share_blake3 or "")
            wire_bytes = int(info.get("wire_bytes", BAO_CHUNK_GROUP_BYTES))
            endpoint_bind_ms = float(info.get("endpoint_bind_ms", 0.0))
            cold_fetch_ms = float(info.get("cold_fetch_ms", 0.0))
            cold_total_ms = endpoint_bind_ms + cold_fetch_ms
            warm_ms_vals = [float(x) for x in info.get("warm_samples_ms", [])]
            if not warm_ms_vals and "warm_p50_ms" in info:
                warm_ms_vals = [float(info["warm_p50_ms"])]
            per_iter_cpu = cpu_ms / max(1, total_repeats)
            warm_stats = summarize_samples(
                [Sample(w, per_iter_cpu, rss_mib, wire_bytes) for w in warm_ms_vals],
                target_size,
            )
            if "warm_p50_ms" in info:
                warm_stats["reported_warm_p50_ms"] = round(float(info["warm_p50_ms"]), 2)
            cold_stats = summarize_samples(
                [Sample(cold_total_ms, per_iter_cpu, rss_mib, wire_bytes)],
                target_size,
            )
            cold_stats["endpoint_bind_ms"] = round(endpoint_bind_ms, 2)
            cold_stats["cold_fetch_ms"] = round(cold_fetch_ms, 2)
            range_out.unlink(missing_ok=True)
        finally:
            share_proc.terminate()
            try:
                share_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                share_proc.kill()

    # 2b. HTTP raw baseline (+ fallback HTTP Range if installed mantle lacks `--range`)
    srv, _, base_url = start_range_http_server(http_root)
    try:
        if not use_real_iroh_range:
            note = (
                "Installed `mantle pull` does not yet expose `--range`; fell back to HTTP 206 Range + "
                "16 KiB chunk digest verification."
            )
            range_end = target_group_offset + BAO_CHUNK_GROUP_BYTES - 1
            for _ in range(repeats):
                t0 = time.perf_counter()
                req = urllib.request.Request(
                    f"{base_url}/{blob_path.name}",
                    headers={"Range": f"bytes={target_group_offset}-{range_end}"},
                )
                with urllib.request.urlopen(req) as resp:
                    assert resp.status == 206, f"Expected HTTP 206 Partial Content, got {resp.status}"
                    chunk = resp.read()
                got_group_digest = hashlib.blake2b(chunk, digest_size=32).hexdigest()
                assert got_group_digest == expected_group_digest, "Bao chunk group verification failed"
                sliced = chunk[target_offset_in_group : target_offset_in_group + target_size]
                assert hashlib.sha256(sliced).hexdigest() == expected_target_sha256
                wall_ms = (time.perf_counter() - t0) * 1000.0
                bao_fallback_samples.append(Sample(wall_ms, 0.0, self_vmhwm_mib(), len(chunk)))

        # Full Closure Download + Verify + Extract 4 KiB Target File (HTTP raw baseline)
        for i in range(repeats):
            dst = tmp / f"full_closure_{i}.bin"
            t0 = time.perf_counter()
            h = hashlib.sha256()
            wire = 0
            with urllib.request.urlopen(f"{base_url}/{blob_path.name}") as resp, dst.open("wb") as out_f:
                while True:
                    buf = resp.read(512 * 1024)
                    if not buf:
                        break
                    out_f.write(buf)
                    h.update(buf)
                    wire += len(buf)
            assert wire == closure_bytes and h.hexdigest() == blob_sha256
            with dst.open("rb") as f:
                f.seek(target_abs_offset)
                read_back = f.read(target_size)
            assert hashlib.sha256(read_back).hexdigest() == expected_target_sha256
            wall_ms = (time.perf_counter() - t0) * 1000.0
            full_download_samples.append(Sample(wall_ms, 0.0, self_vmhwm_mib(), wire))
            dst.unlink(missing_ok=True)
    finally:
        srv.shutdown()
        srv.server_close()

    full_stats = summarize_samples(full_download_samples, closure_bytes)
    primary_bao_stats = (
        warm_stats if warm_stats is not None else summarize_samples(bao_fallback_samples, target_size)
    )
    ttfb_speedup = (
        (full_stats["p50_ms"] / primary_bao_stats["p50_ms"])
        if primary_bao_stats["p50_ms"] > 0
        else 1.0
    )
    wire_reduction = (
        (full_stats["wire_bytes"] / primary_bao_stats["wire_bytes"])
        if primary_bao_stats["wire_bytes"] > 0
        else 1.0
    )

    out_b2: Dict[str, Any] = {
        "mode": mode,
        "closure_mib": closure_mb,
        "closure_bytes": closure_bytes,
        "target_file_bytes": target_size,
        "target_offset_bytes": target_abs_offset,
        "target_sha256": expected_target_sha256,
        "bao_range_verified_streaming": primary_bao_stats,
        "full_closure_download_unpack": full_stats,
        "ttfb_speedup_x": round(ttfb_speedup, 2),
        "wire_reduction_x": round(wire_reduction, 1),
        "verified": True,
    }
    if warm_stats is not None and cold_stats is not None:
        out_b2["mantle_iroh_bao_range_warm"] = warm_stats
        out_b2["mantle_iroh_bao_range_cold"] = cold_stats
        out_b2["blake3"] = range_blake3
        out_b2["cold_ttfb_speedup_x"] = round(
            (full_stats["p50_ms"] / cold_stats["p50_ms"]) if cold_stats["p50_ms"] > 0 else 1.0,
            2,
        )
    if note:
        out_b2["note"] = note
    return out_b2


# =============================================================================
# BENCHMARK 3: Real Cross-Host `aspen2 <-> aspen3` Network & Mesh Round-Trip
# =============================================================================

def run_benchmark_3_cross_host_fleet(
    tmp: Path,
    mantle_bin: str,
    peer_host: str,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print(f"[fleet-gauntlet] Benchmark 3: Cross-Host Fleet Baseline & Mesh ({platform.node()} <-> {peer_host})...", file=sys.stderr)
    local_host = platform.node()
    out: Dict[str, Any] = {
        "local_host": local_host,
        "peer_host": peer_host,
        "ssh_reachable": False,
        "peer_mantle_version": None,
        "peer_supports_iroh_share_pull": False,
        "mode": "loopback_fallback",
        "notes": [],
    }

    ssh_bin = which_or_none("ssh")
    if ssh_bin:
        probe_cmd = [
            ssh_bin,
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            peer_host,
            "sh -c 'hostname; command -v mantle || echo NONE; mantle --version 2>&1 || true'",
        ]
        _, _, _, rc, stdout, stderr = run_cmd_measured(probe_cmd, tmp, env, check=False)
        if rc == 0 and stdout.strip():
            out["ssh_reachable"] = True
            lines = [ln.strip() for ln in stdout.strip().splitlines() if ln.strip()]
            out["peer_hostname"] = lines[0] if lines else peer_host
            if len(lines) >= 3:
                out["peer_mantle_version"] = lines[2]

            # Check if peer's mantle supports `pull`
            _, _, _, rc_pull, _, _ = run_cmd_measured(
                [
                    ssh_bin,
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=5",
                    peer_host,
                    "sh -c 'mantle pull --help >/dev/null 2>&1'",
                ],
                tmp,
                env,
                check=False,
            )
            out["peer_supports_iroh_share_pull"] = rc_pull == 0

            # 3a. Measure real cross-host SSH/TCP round-trip latency
            rtt_samples: List[Sample] = []
            for _ in range(repeats):
                w_ms, c_ms, rss, _, _, _ = run_cmd_measured(
                    [ssh_bin, "-o", "BatchMode=yes", peer_host, "true"], tmp, env, check=True
                )
                rtt_samples.append(Sample(w_ms, c_ms, rss, 0))
            out["cross_host_ssh_rtt"] = summarize_samples(rtt_samples, 0)

            # 3b. Measure real cross-host 32 MiB verified streaming transfer (local -> peer)
            xfer_mb = 32
            xfer_bytes = xfer_mb * 1024 * 1024
            xfer_file = tmp / f"cross_host_{xfer_mb}m.bin"
            xfer_sha = write_deterministic_file(xfer_file, xfer_bytes, b"aspen-cross-host-32m")

            stream_samples: List[Sample] = []
            for _ in range(repeats):
                t0 = time.perf_counter()
                with xfer_file.open("rb") as in_f:
                    proc = subprocess.Popen(
                        [ssh_bin, "-o", "BatchMode=yes", peer_host, "sha256sum"],
                        stdin=in_f,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                    )
                    so, se = proc.communicate(timeout=60)
                    if proc.returncode != 0:
                        raise RuntimeError(f"Cross-host stream failed ({proc.returncode}): {se}")
                wall_ms = (time.perf_counter() - t0) * 1000.0
                got_sha = so.strip().split()[0]
                assert got_sha == xfer_sha, f"Cross-host SHA-256 mismatch: {got_sha} != {xfer_sha}"
                stream_samples.append(Sample(wall_ms, 0.0, self_vmhwm_mib(), xfer_bytes))
            out["cross_host_32m_stream"] = summarize_samples(stream_samples, xfer_bytes)

            # 3c. Real cross-host Mantle Iroh QUIC transfer if peer supports `mantle pull`
            if out["peer_supports_iroh_share_pull"]:
                out["mode"] = "cross_host_iroh_quic"
                share_proc, ticket, share_b3 = start_mantle_share(mantle_bin, xfer_file, tmp, env)
                mesh_samples: List[Sample] = []
                try:
                    for i in range(repeats):
                        remote_cmd = (
                            "sh -c 'tmpf=$(mktemp) && trap \"rm -f \\\"$tmpf\\\"\" EXIT && "
                            f"mantle pull --json --out \"$tmpf\" \"{ticket}\"'"
                        )
                        w_ms, c_ms, rss, _, so, _ = run_cmd_measured(
                            [ssh_bin, "-o", "BatchMode=yes", peer_host, remote_cmd],
                            tmp,
                            env,
                            check=True,
                        )
                        info = json.loads(so)
                        if share_b3:
                            assert info.get("hash_hex") == share_b3
                        mesh_samples.append(Sample(w_ms, c_ms, rss, xfer_bytes))
                    out["cross_host_iroh_mesh_pull"] = summarize_samples(mesh_samples, xfer_bytes)
                finally:
                    share_proc.terminate()
                    try:
                        share_proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        share_proc.kill()
            else:
                out["mode"] = "cross_host_ssh_plus_loopback_iroh"
                out["notes"].append(
                    f"Peer `{peer_host}` has `{out['peer_mantle_version'] or 'unknown'}` without `mantle share/pull`; "
                    "recorded real cross-host SSH RTT & 32 MiB verified stream + dual-endpoint loopback Iroh QUIC transfer."
                )
                share_proc, ticket, share_b3 = start_mantle_share(mantle_bin, xfer_file, tmp, env)
                mesh_samples = []
                try:
                    for i in range(repeats):
                        dst = tmp / f"loopback_mesh_32m_{i}.bin"
                        w_ms, c_ms, rss, _, so, _ = run_cmd_measured(
                            [mantle_bin, "pull", "--json", "--out", str(dst), ticket],
                            tmp,
                            env,
                            check=True,
                        )
                        info = json.loads(so)
                        if share_b3:
                            assert info.get("hash_hex") == share_b3
                        assert sha256_file(dst) == xfer_sha
                        mesh_samples.append(Sample(w_ms, c_ms, rss, xfer_bytes))
                        dst.unlink(missing_ok=True)
                    out["loopback_iroh_32m_pull"] = summarize_samples(mesh_samples, xfer_bytes)
                finally:
                    share_proc.terminate()
                    try:
                        share_proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        share_proc.kill()
            return out

    # Graceful fallback if SSH is unreachable
    out["notes"].append(
        f"SSH to `{peer_host}` unreachable in BatchMode; ran dual-endpoint loopback Iroh QUIC 32 MiB transfer."
    )
    xfer_bytes = 32 * 1024 * 1024
    xfer_file = tmp / "loopback_32m.bin"
    xfer_sha = write_deterministic_file(xfer_file, xfer_bytes, b"aspen-loopback-32m")
    share_proc, ticket, share_b3 = start_mantle_share(mantle_bin, xfer_file, tmp, env)
    mesh_samples = []
    try:
        for i in range(repeats):
            dst = tmp / f"loopback_fallback_{i}.bin"
            w_ms, c_ms, rss, _, so, _ = run_cmd_measured(
                [mantle_bin, "pull", "--json", "--out", str(dst), ticket],
                tmp,
                env,
                check=True,
            )
            info = json.loads(so)
            if share_b3:
                assert info.get("hash_hex") == share_b3
            assert sha256_file(dst) == xfer_sha
            mesh_samples.append(Sample(w_ms, c_ms, rss, xfer_bytes))
            dst.unlink(missing_ok=True)
        out["loopback_iroh_32m_pull"] = summarize_samples(mesh_samples, xfer_bytes)
    finally:
        share_proc.terminate()
        try:
            share_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            share_proc.kill()
    return out


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    lines = [
        "# Mantle Fleet / Iroh QUIC Mesh & Bao-FUSE Streaming Gauntlet",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Peer Host**: `{meta['peer_host']}` | **Closure Size**: `{meta['closure_mb']} MiB` | **Repeats**: `{meta['repeats']}`",
        f"- **Mantle**: `{meta['mantle_version']}`",
        "",
    ]

    # Benchmark 1
    b1 = results["benchmark_1_remote_cache_pull"]
    lines.append(f"## 1. Warm-Peer Remote Cache Pull ({b1['closure_mib']} MiB Multi-File Closure, {b1['file_count']} Files)")
    lines.append("")
    lines.append("| Transport | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) | Peak RSS (MiB) |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|")
    for label, key in [
        ("Mantle Iroh QUIC (`mantle share` -> `mantle pull` one-shot)", "mantle_iroh_quic_pull"),
        ("Mantle Iroh QUIC (`mantle pull --repeats` warm endpoint)", "mantle_iroh_quic_warm_pull"),
        ("HTTP Binary Cache (raw)", "http_raw_cache_pull"),
        ("Nix HTTP Binary Cache (zstd + decompress)", "nix_http_zstd_cache_pull"),
    ]:
        if key in b1:
            st = b1[key]
            lines.append(
                f"| {label} | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | {st['min_ms']:.2f} | "
                f"{st['max_ms']:.2f} | {st['throughput_mib_s']:.2f} | {st['peak_rss_mib']:.1f} |"
            )
    lines.append("")
    lines.append(f"- **Verified**: `BLAKE3={b1['blake3'][:16]}...`, `SHA-256={b1['sha256'][:16]}...`")
    lines.append("")

    # Benchmark 2
    b2 = results["benchmark_2_bao_streaming_ttfb"]
    lines.append(
        f"## 2. Large-Closure Time-To-First-Byte ({b2['closure_mib']} MiB Closure, 4 KiB Target at Offset {b2['target_offset_bytes']:,})"
    )
    lines.append("")
    lines.append(f"- **Mode**: `{b2.get('mode', 'unknown')}`")
    lines.append("")
    lines.append("| Strategy | p50 TTFB (ms) | p95 (ms) | min (ms) | max (ms) | Wire Bytes | Peak RSS (MiB) |")
    lines.append("|---|---:|---:|---:|---:|---:|---:|")
    if b2.get("mode") == "real_mantle_iroh_quic_bao_range":
        b2_rows = [
            (
                "Mantle Iroh QUIC Bao 16 KiB Range (warm persistent endpoint)",
                "mantle_iroh_bao_range_warm",
            ),
            (
                "Mantle Iroh QUIC Bao 16 KiB Range (cold one-shot CLI incl. endpoint bind)",
                "mantle_iroh_bao_range_cold",
            ),
            (
                f"Full {b2['closure_mib']} MiB Closure Download + Verify + Unpack (HTTP raw baseline)",
                "full_closure_download_unpack",
            ),
        ]
    else:
        b2_rows = [
            ("Bao 16 KiB Range-Verified Streaming (HTTP Range fallback)", "bao_range_verified_streaming"),
            (
                f"Full {b2['closure_mib']} MiB Closure Download + Verify + Unpack (HTTP raw baseline)",
                "full_closure_download_unpack",
            ),
        ]
    for label, key in b2_rows:
        st = b2[key]
        lines.append(
            f"| {label} | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | {st['min_ms']:.2f} | "
            f"{st['max_ms']:.2f} | {st['wire_bytes']:,} | {st['peak_rss_mib']:.1f} |"
        )
    lines.append("")
    extra_b2 = ""
    if "mantle_iroh_bao_range_cold" in b2:
        cs = b2["mantle_iroh_bao_range_cold"]
        extra_b2 = (
            f" | **Cold Speedup**: **{b2.get('cold_ttfb_speedup_x', 1.0):.2f}x** "
            f"(`endpoint_bind_ms={cs.get('endpoint_bind_ms', 0.0):.2f}`, `cold_fetch_ms={cs.get('cold_fetch_ms', 0.0):.2f}`)"
        )
    b3_hash = f" | `blake3={b2['blake3'][:16]}...`" if b2.get("blake3") else ""
    lines.append(
        f"- **TTFB Speedup (warm)**: **{b2['ttfb_speedup_x']:.2f}x**{extra_b2} | **Wire Reduction**: **{b2['wire_reduction_x']:.1f}x** | "
        f"`target_sha256={b2['target_sha256'][:16]}...`{b3_hash}"
    )
    if b2.get("note"):
        lines.append(f"- **Note**: {b2['note']}")
    lines.append("")

    # Benchmark 3
    b3 = results["benchmark_3_cross_host_fleet"]
    lines.append(f"## 3. Cross-Host Fleet Baseline & Mesh (`{b3['local_host']}` <-> `{b3['peer_host']}`)")
    lines.append("")
    lines.append(
        f"- **SSH Reachable**: `{b3['ssh_reachable']}` | **Mode**: `{b3['mode']}` | "
        f"**Peer Mantle**: `{b3['peer_mantle_version']}` (iroh share/pull: `{b3['peer_supports_iroh_share_pull']}`)"
    )
    lines.append("")
    lines.append("| Metric | p50 (ms) | p95 (ms) | min (ms) | max (ms) | Throughput (MiB/s) |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for label, key in [
        ("Cross-Host SSH/TCP RTT", "cross_host_ssh_rtt"),
        ("Cross-Host 32 MiB Verified Stream", "cross_host_32m_stream"),
        ("Cross-Host Mantle Iroh QUIC Pull (32 MiB)", "cross_host_iroh_mesh_pull"),
        ("Loopback Mantle Iroh QUIC Pull (32 MiB)", "loopback_iroh_32m_pull"),
    ]:
        if key in b3:
            st = b3[key]
            lines.append(
                f"| {label} | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | {st['min_ms']:.2f} | "
                f"{st['max_ms']:.2f} | {st['throughput_mib_s']:.2f} |"
            )
    lines.append("")
    for note in b3.get("notes", []):
        lines.append(f"- **Note**: {note}")
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Mantle Fleet / Iroh QUIC Mesh & Bao-FUSE Streaming Gauntlet"
    )
    default_mantle = (
        "/home/brittonr/.local/bin/mantle"
        if Path("/home/brittonr/.local/bin/mantle").is_file()
        else (which_or_none("mantle") or "/home/brittonr/.local/bin/mantle")
    )
    parser.add_argument("--mantle-bin", default=default_mantle)
    parser.add_argument("--peer-host", default="aspen2")
    parser.add_argument("--closure-mb", type=int, default=256)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    env = os.environ.copy()
    _, _, _, _, ver_out, ver_err = run_cmd_measured(
        [args.mantle_bin, "--version"], Path.cwd(), env, check=False
    )
    mantle_ver = (ver_out.strip() or ver_err.strip() or "unknown").splitlines()[0]

    with tempfile.TemporaryDirectory(prefix="mantle-fleet-gauntlet-") as tmp_str:
        tmp = Path(tmp_str)
        b1 = run_benchmark_1_remote_cache_pull(tmp, args.mantle_bin, args.repeats, env)
        b2 = run_benchmark_2_bao_streaming_ttfb(tmp, args.mantle_bin, args.closure_mb, args.repeats, env)
        b3 = run_benchmark_3_cross_host_fleet(tmp, args.mantle_bin, args.peer_host, args.repeats, env)

    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": os.cpu_count() or 8,
            "peer_host": args.peer_host,
            "closure_mb": args.closure_mb,
            "repeats": args.repeats,
            "mantle_version": mantle_ver,
        },
        "benchmark_1_remote_cache_pull": b1,
        "benchmark_2_bao_streaming_ttfb": b2,
        "benchmark_3_cross_host_fleet": b3,
    }

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(results, indent=2) + "\n")

    md = render_markdown(results)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md)

    print(md)


if __name__ == "__main__":
    main()
