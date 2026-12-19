#!/usr/bin/env python3
"""
Mantle Rust Build System Gauntlet — Exhaustive Multi-Topology Benchmark

Compares all 8 real build tools using the exact same host `rustc`, 100% offline,
with full statistical telemetry (p50, p95, min, max, stddev, samples), Peak RSS (MiB),
Total CPU time (user + sys ms), and end-to-end runnable binary verification:
  - Mantle (mantled inotify+DICE daemon, full_link + 2-stage .rmeta/.rlib pipelining, query, test-cached)
  - Buck2  (live buck2 daemon + Starlark rustc rules)
  - Bazel  (live bazel 7 JVM server + Starlark rustc rules)
  - Cargo  (native Cargo workspace)
  - Nix    (real upstream Nix 2.36.0, pure N-derivation default.nix, local store)
  - iets   (numtide/iets 0.4.1 incremental Nix evaluator + live gRPC & Unix daemon builds)
  - Ninja  (native build.ninja rustc DAG)
  - Make   (GNU Make -jN rustc DAG)

Two brutal suites:
  - Suite A (`--suite chain`): Heavy-codegen 24-crate deep serial chain
    (`c0 -> c1 -> ... -> c23 -> app_bin` = 25 crates, ~340 LOC/crate).
  - Suite B (`--suite scale250`): Massive-scale 250-crate multi-binary monorepo
    (`crate_00` -> 5 layers [48, 48, 48, 50, 50] -> 5 binaries `app_0`..`app_4`).
"""

import argparse
import json
import math
import os
import platform
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


# =============================================================================
# Core Measurement, Statistics & Resource Telemetry
# =============================================================================

CLK_TCK = os.sysconf("SC_CLK_TCK")


@dataclass
class RunMetrics:
    wall_ms: float
    cpu_ms: float
    peak_rss_mib: float
    returncode: int
    stdout: str
    stderr: str


@dataclass
class ToolResourceStats:
    peak_rss_mib: float = 0.0
    total_cpu_ms: float = 0.0
    daemon_pid: Optional[int] = None
    daemon_vmhwm_mib: Optional[float] = None
    daemon_cpu_by_pid: Dict[int, float] = field(default_factory=dict)

    def record_cmd(self, m: RunMetrics) -> None:
        if m.peak_rss_mib > self.peak_rss_mib:
            self.peak_rss_mib = m.peak_rss_mib
        self.total_cpu_ms += m.cpu_ms

    def record_daemon_pid(self, pid: Optional[int]) -> None:
        if pid is None:
            return
        self.daemon_pid = pid
        vmhwm = read_proc_vmhwm_mib(pid)
        if vmhwm is not None:
            if self.daemon_vmhwm_mib is None or vmhwm > self.daemon_vmhwm_mib:
                self.daemon_vmhwm_mib = vmhwm
            if vmhwm > self.peak_rss_mib:
                self.peak_rss_mib = vmhwm
        cpu = read_proc_cpu_ms(pid)
        if cpu is not None:
            prev = self.daemon_cpu_by_pid.get(pid, 0.0)
            if cpu > prev:
                self.daemon_cpu_by_pid[pid] = cpu

    def to_dict(self) -> Dict[str, Any]:
        daemon_cpu = sum(self.daemon_cpu_by_pid.values())
        total_cpu = self.total_cpu_ms + daemon_cpu
        d: Dict[str, Any] = {
            "peak_rss_mib": round(self.peak_rss_mib, 2),
            "total_cpu_ms": round(total_cpu, 2),
        }
        if self.daemon_vmhwm_mib is not None:
            d["daemon_vmhwm_mib"] = round(self.daemon_vmhwm_mib, 2)
        if self.daemon_cpu_by_pid:
            d["daemon_cpu_ms"] = round(daemon_cpu, 2)
        return d


def read_proc_vmhwm_mib(pid: int) -> Optional[float]:
    """Read VmHWM (peak RSS) from /proc/<pid>/status in MiB."""
    try:
        text = Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return None
    m = re.search(r"^VmHWM:\s+(\d+)\s+kB", text, re.MULTILINE)
    if not m:
        m = re.search(r"^VmRSS:\s+(\d+)\s+kB", text, re.MULTILINE)
    if not m:
        return None
    return int(m.group(1)) / 1024.0


def read_proc_cpu_ms(pid: int) -> Optional[float]:
    """Read utime + stime + cutime + cstime from /proc/<pid>/stat in ms."""
    try:
        text = Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return None
    rparen = text.rfind(")")
    if rparen < 0:
        return None
    fields = text[rparen + 2 :].split()
    if len(fields) < 15:
        return None
    # fields[0] is state (field 3 in proc(5)); utime=14->11, stime=15->12, cutime=16->13, cstime=17->14
    ticks = int(fields[11]) + int(fields[12]) + int(fields[13]) + int(fields[14])
    return (ticks / float(CLK_TCK)) * 1000.0


def compute_stats(samples: List[float]) -> Dict[str, Any]:
    """Return mandatory statistical summary: p50, p95, min, max, stddev, samples."""
    if not samples:
        return {
            "p50_ms": 0.0,
            "p95_ms": 0.0,
            "min_ms": 0.0,
            "max_ms": 0.0,
            "stddev_ms": 0.0,
            "samples_ms": [],
        }
    ordered = sorted(samples)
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
    return {
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "min_ms": round(ordered[0], 2),
        "max_ms": round(ordered[-1], 2),
        "stddev_ms": round(stddev, 2),
        "samples_ms": [round(x, 2) for x in samples],
    }


def measure_repeats(fn: Callable[[], float], repeats: int) -> Dict[str, Any]:
    samples = [fn() for _ in range(repeats)]
    return compute_stats(samples)


def run_cmd_measured(
    argv: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    check: bool = True,
    tracker: Optional[ToolResourceStats] = None,
) -> RunMetrics:
    """Execute a subprocess using os.wait4 to capture exact wall ms, CPU ms, and Peak RSS (MiB)."""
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
        # Prevent Popen.__del__ from attempting another waitpid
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
    # On Linux ru_maxrss is in KiB
    peak_rss_mib = rusage.ru_maxrss / 1024.0
    metrics = RunMetrics(
        wall_ms=wall_ms,
        cpu_ms=cpu_ms,
        peak_rss_mib=peak_rss_mib,
        returncode=rc,
        stdout=stdout,
        stderr=stderr,
    )
    if tracker is not None:
        tracker.record_cmd(metrics)
    if check and rc != 0:
        raise RuntimeError(
            f"Command failed ({rc}): {' '.join(argv)}\n"
            f"STDOUT:\n{stdout[-2000:]}\nSTDERR:\n{stderr[-2000:]}"
        )
    return metrics


def which_or_none(name: str) -> Optional[str]:
    return shutil.which(name)


def find_free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_tcp_port(host: str, port: int, timeout_s: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.1):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def wait_for_unix_socket(sock_path: Path, timeout_s: float = 10.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if sock_path.exists():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                    s.settimeout(0.2)
                    s.connect(str(sock_path))
                    return True
            except OSError:
                pass
        time.sleep(0.05)
    return False


def mantled_rpc(
    sock_path: Path,
    req: Dict[str, Any],
    allow_error: bool = False,
) -> Tuple[float, Dict[str, Any]]:
    payload = (json.dumps(req) + "\n").encode("utf-8")
    t0 = time.perf_counter()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.connect(str(sock_path))
        s.sendall(payload)
        chunks: List[bytes] = []
        while True:
            data = s.recv(65536)
            if not data:
                break
            chunks.append(data)
            if b"\n" in data:
                break
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    line = b"".join(chunks).decode("utf-8").splitlines()[0]
    resp = json.loads(line)
    if not allow_error and resp.get("status") == "error":
        raise RuntimeError(f"mantled RPC error: {resp}")
    return elapsed_ms, resp


def verify_app_bin(bin_path: Path, env: Optional[Dict[str, str]] = None) -> int:
    """Execute compiled binary and return parsed `arena_result=<int>` value."""
    if not bin_path.is_file():
        raise RuntimeError(f"Expected runnable binary not found: {bin_path}")
    m = run_cmd_measured([str(bin_path)], bin_path.parent, env=env, check=True)
    match = re.search(r"arena_result=(\d+)", m.stdout)
    if not match:
        raise RuntimeError(
            f"Binary {bin_path} did not print 'arena_result=<u64>'. STDOUT={m.stdout!r}"
        )
    return int(match.group(1))


def extract_mantle_bin(resp: Dict[str, Any], mantle_out: Path, bin_name: str) -> Optional[Path]:
    """Extract runnable binary path from mantled build_workspace RPC response."""
    bin_outs = resp.get("binary_outputs")
    if isinstance(bin_outs, dict):
        val = bin_outs.get(bin_name)
        if isinstance(val, str) and Path(val).is_file():
            return Path(val)
        for k, v in bin_outs.items():
            if k == bin_name or (isinstance(v, str) and Path(v).name == bin_name):
                p = Path(v)
                if p.is_file():
                    return p
    elif isinstance(bin_outs, list):
        for item in bin_outs:
            if isinstance(item, str) and Path(item).name == bin_name and Path(item).is_file():
                return Path(item)
            if isinstance(item, dict):
                p_str = item.get("path") or item.get("binary")
                if p_str and (item.get("name") == bin_name or Path(p_str).name == bin_name):
                    if Path(p_str).is_file():
                        return Path(p_str)
    if resp.get("full_link"):
        cand = mantle_out / bin_name
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    return None


def find_buck2_daemon_pid(buck2_bin: str, buck_iso: str, ws: Path, env: Dict[str, str]) -> Optional[int]:
    m = run_cmd_measured([buck2_bin, "--isolation-dir", buck_iso, "status"], ws, env, check=False)
    if m.returncode == 0 and m.stdout.strip():
        try:
            data = json.loads(m.stdout)
            pid = data.get("process_info", {}).get("pid")
            if isinstance(pid, int):
                return pid
        except json.JSONDecodeError:
            pass
    return None


def find_bazel_daemon_pid(bz_base: List[str], ws: Path, env: Dict[str, str]) -> Optional[int]:
    m = run_cmd_measured(bz_base + ["info", "server_pid"], ws, env, check=False)
    if m.returncode == 0:
        for line in m.stdout.strip().splitlines():
            line = line.strip()
            if line.isdigit():
                return int(line)
    return None


def resolve_nix_bin(out_path_str: str, local_stores: List[Path], bin_name: str) -> Optional[Path]:
    p = Path(out_path_str) / "bin" / bin_name
    if p.is_file():
        return p
    base = Path(out_path_str).name
    for store_dir in local_stores:
        cand = store_dir / base / "bin" / bin_name
        if cand.is_file():
            return cand
        alt = Path(out_path_str.replace("/nix/store", str(store_dir), 1)) / "bin" / bin_name
        if alt.is_file():
            return alt
    return None


def parse_iets_out_path(stdout: str, stderr: str) -> Optional[str]:
    for text in (stdout, stderr):
        for line in reversed(text.splitlines()):
            m = re.search(r"(/nix/store/[a-z0-9]{32}-[^\s\"']+)", line)
            if m:
                return m.group(1)
    return None


def safe_rmtree_prep(path: Path) -> None:
    if path.exists():
        subprocess.run(["chmod", "-R", "u+w", str(path)], check=False)


# =============================================================================
# Suite A: Heavy-Codegen 24-Crate Deep Serial Chain (`c0 -> ... -> c23 -> app_bin`)
# =============================================================================

def build_chain_spec(chain_len: int = 24) -> List[Tuple[str, str, List[str]]]:
    crates: List[Tuple[str, str, List[str]]] = [("c0", "lib", [])]
    for k in range(1, chain_len):
        crates.append((f"c{k}", "lib", [f"c{k - 1}"]))
    crates.append(("app_bin", "bin", [f"c{chain_len - 1}"]))
    return crates


def chain_kernels_source(crate_idx: int) -> str:
    """Generate ~220 LOC of realistic generic + trait + #[inline(never)] Rust kernels."""
    salt = (crate_idx * 0x9E37_79B9 + 0x517C_C1B7) & 0xFFFF_FFFF
    return f"""// Heavy computational kernels submodule for c{crate_idx}
use core::fmt;
use std::collections::{{BTreeMap, HashMap, VecDeque}};

pub trait KernelOp<T: Copy> {{
    fn step(&self, state: T, input: u64) -> T;
    fn checksum(&self, state: T) -> u64;
    fn fold_slice(&self, init: T, items: &[u64]) -> T {{
        let mut acc = init;
        for &item in items {{
            acc = self.step(acc, item);
        }}
        acc
    }}
}}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatrixBlock<T: Copy, const N: usize> {{
    pub lanes: [T; N],
    pub bias: u64,
}}

impl<T: Copy, const N: usize> MatrixBlock<T, N> {{
    #[inline(never)]
    pub fn new(fill: T, bias: u64) -> Self {{
        Self {{ lanes: [fill; N], bias }}
    }}

    #[inline(never)]
    pub fn map_lanes<F: Fn(T, usize) -> T>(&self, f: F) -> Self {{
        let mut next = self.lanes;
        let mut i = 0;
        while i < N {{
            next[i] = f(next[i], i);
            i += 1;
        }}
        Self {{ lanes: next, bias: self.bias.rotate_left(7) }}
    }}
}}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingAccumulator<T: Copy> {{
    pub head: T,
    pub tail: T,
    pub rounds: u32,
}}

impl<T: Copy> RingAccumulator<T> {{
    #[inline(never)]
    pub fn seed(head: T, tail: T, rounds: u32) -> Self {{
        Self {{ head, tail, rounds }}
    }}
}}

#[derive(Clone, Copy, Debug)]
pub struct PipelineStage<A: Copy, B: Copy> {{
    pub primary: A,
    pub secondary: B,
    pub tag: u64,
}}

impl<A: Copy + fmt::Debug, B: Copy + fmt::Debug> PipelineStage<A, B> {{
    #[inline(never)]
    pub fn combine<F: Fn(A, B, u64) -> u64>(&self, f: F) -> u64 {{
        f(self.primary, self.secondary, self.tag)
    }}
}}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {{
    Feistel,
    Poly,
    Mix,
    Cascade,
}}

pub struct StateMachine<S: Copy> {{
    pub state: S,
    pub mode: Mode,
    pub counter: u64,
}}

impl<S: Copy> StateMachine<S> {{
    #[inline(never)]
    pub fn new(state: S, mode: Mode) -> Self {{
        Self {{ state, mode, counter: {salt}u64 }}
    }}

    #[inline(never)]
    pub fn advance<F: Fn(S, Mode, u64) -> S>(&mut self, f: F) {{
        self.state = f(self.state, self.mode, self.counter);
        self.counter = self.counter.wrapping_add(1);
        self.mode = match self.mode {{
            Mode::Feistel => Mode::Poly,
            Mode::Poly => Mode::Mix,
            Mode::Mix => Mode::Cascade,
            Mode::Cascade => Mode::Feistel,
        }};
    }}
}}

pub struct XorShiftKernel {{
    pub mult: u64,
    pub addend: u64,
}}

impl KernelOp<u64> for XorShiftKernel {{
    #[inline(never)]
    fn step(&self, state: u64, input: u64) -> u64 {{
        let mut x = state ^ input.wrapping_mul(self.mult);
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_F491_4F6C_DD1Du64).wrapping_add(self.addend)
    }}

    #[inline(never)]
    fn checksum(&self, state: u64) -> u64 {{
        state.rotate_right(13) ^ self.mult ^ self.addend
    }}
}}

impl KernelOp<u128> for XorShiftKernel {{
    #[inline(never)]
    fn step(&self, state: u128, input: u64) -> u128 {{
        let lo = self.step(state as u64, input);
        let hi = self.step((state >> 64) as u64, input ^ lo);
        ((hi as u128) << 64) | (lo as u128)
    }}

    #[inline(never)]
    fn checksum(&self, state: u128) -> u64 {{
        ((state >> 64) as u64) ^ (state as u64).rotate_left(19)
    }}
}}

impl KernelOp<(u64, u64)> for XorShiftKernel {{
    #[inline(never)]
    fn step(&self, state: (u64, u64), input: u64) -> (u64, u64) {{
        let a = self.step(state.0, input);
        let b = self.step(state.1, a ^ self.addend);
        (a.wrapping_add(b), b.rotate_left(11) ^ a)
    }}

    #[inline(never)]
    fn checksum(&self, state: (u64, u64)) -> u64 {{
        state.0.wrapping_mul(31).wrapping_add(state.1)
    }}
}}

impl KernelOp<[u64; 4]> for XorShiftKernel {{
    #[inline(never)]
    fn step(&self, mut state: [u64; 4], input: u64) -> [u64; 4] {{
        for i in 0..4 {{
            let prev = state[(i + 3) & 3];
            state[i] = self.step(state[i] ^ prev, input.wrapping_add(i as u64));
        }}
        state
    }}

    #[inline(never)]
    fn checksum(&self, state: [u64; 4]) -> u64 {{
        state[0] ^ state[1].rotate_left(7) ^ state[2].rotate_left(17) ^ state[3].rotate_left(29)
    }}
}}

#[inline(never)]
pub fn kernel_feistel_round(mut l: u64, mut r: u64, key: u64) -> (u64, u64) {{
    for round in 0..8u64 {{
        let f = (r.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ key.wrapping_add(round)).rotate_left(13);
        let next_r = l ^ f;
        l = r;
        r = next_r;
    }}
    (l, r)
}}

#[inline(never)]
pub fn kernel_poly_eval(x: u64, coeffs: &[u64; 8]) -> u64 {{
    let mut acc = 0u64;
    for &c in coeffs.iter().rev() {{
        acc = acc.wrapping_mul(x | 1).wrapping_add(c);
    }}
    acc
}}

#[inline(never)]
pub fn kernel_dispatch_table(seed: u64, salt: u64) -> u64 {{
    let mut sm = StateMachine::new((seed, salt), Mode::Feistel);
    for _ in 0..12 {{
        sm.advance(|(a, b), mode, c| match mode {{
            Mode::Feistel => kernel_feistel_round(a, b, c),
            Mode::Poly => {{
                let coeffs = [a, b, c, a ^ b, b ^ c, c ^ a, a.wrapping_add(c), b.wrapping_add(1)];
                (kernel_poly_eval(a, &coeffs), b.rotate_left(5))
            }}
            Mode::Mix => (a.wrapping_mul(6364136223846793005).wrapping_add(b), b ^ c),
            Mode::Cascade => (a ^ b.rotate_right(9), b.wrapping_add(a ^ c)),
        }});
    }}
    sm.state.0 ^ sm.state.1
}}

#[inline(never)]
pub fn run_crate_kernels(seed: u64, salt: u64) -> u64 {{
    let k = XorShiftKernel {{
        mult: 0x9E37_79B9_7F4A_7C15u64 ^ {salt}u64,
        addend: 0xD1B5_4A32_D192_ED03u64.wrapping_add(salt),
    }};
    let data = [
        seed,
        salt,
        seed ^ salt,
        seed.wrapping_add(salt),
        seed.rotate_left(9),
        salt.rotate_right(11),
        (seed ^ 0xA5A5_5A5A).wrapping_mul(17),
        (salt ^ 0x5A5A_A5A5).wrapping_mul(31),
    ];

    let s64 = k.checksum(k.fold_slice(seed, &data));
    let s128 = k.checksum(k.fold_slice(((seed as u128) << 64) | (salt as u128), &data));
    let spair = k.checksum(k.fold_slice((seed, salt), &data));
    let sarr = k.checksum(k.fold_slice([seed, salt, s64, s128], &data));

    let m4 = MatrixBlock::<u64, 4>::new(s64, salt).map_lanes(|v, i| v.wrapping_add((i as u64) * 97) ^ spair);
    let m8 = MatrixBlock::<u64, 8>::new(sarr, seed).map_lanes(|v, i| v.rotate_left((i as u32) + 3) ^ s128);
    let m16 = MatrixBlock::<u128, 4>::new(s128 as u128, spair).map_lanes(|v, i| v.wrapping_mul((i as u128) + 3));

    let ring_a = RingAccumulator::seed(m4.lanes[0] ^ m4.lanes[3], m8.lanes[2] ^ m8.lanes[7], 4);
    let ring_b = RingAccumulator::seed(m16.lanes[0], m16.lanes[3], 6);

    let stage1 = PipelineStage {{ primary: ring_a.head, secondary: ring_a.tail, tag: m4.bias }};
    let stage2 = PipelineStage {{ primary: ring_b.head as u64, secondary: (ring_b.tail >> 64) as u64, tag: m8.bias }};

    let c1 = stage1.combine(|a, b, t| a.wrapping_add(b) ^ t);
    let c2 = stage2.combine(|a, b, t| a.wrapping_mul(3).wrapping_add(b) ^ t);
    let disp = kernel_dispatch_table(c1 ^ s64, c2 ^ sarr);

    let extra = run_heavy_collections(c1 ^ disp, c2 ^ spair);
    c1 ^ c2.rotate_left(13) ^ disp ^ spair ^ extra
}}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CompositeKey<A, B> {{
    pub left: A,
    pub right: B,
}}

#[inline(never)]
pub fn fold_btree_graph<K: Ord + Clone, V: Copy>(
    entries: &[(K, V)],
    combine: impl Fn(u64, &K, V) -> u64,
) -> u64 {{
    let mut tree: BTreeMap<K, Vec<V>> = BTreeMap::new();
    for (k, v) in entries {{
        tree.entry(k.clone()).or_default().push(*v);
    }}
    let mut acc = 0x517C_C1B7_2722_0A95u64;
    for (k, vals) in &tree {{
        for &v in vals {{
            acc = combine(acc, k, v);
        }}
    }}
    acc
}}

#[inline(never)]
pub fn fold_hash_index<K: Eq + core::hash::Hash + Clone, V: Copy>(
    entries: &[(K, V)],
    combine: impl Fn(u64, &K, V) -> u64,
) -> u64 {{
    let mut map: HashMap<K, VecDeque<V>> = HashMap::with_capacity(entries.len());
    for (k, v) in entries {{
        map.entry(k.clone()).or_default().push_back(*v);
    }}
    let mut acc = 0x9E37_79B9_7F4A_7C15u64;
    for (k, _) in entries {{
        if let Some(q) = map.get(k) {{
            for &v in q {{
                acc = combine(acc, k, v);
            }}
        }}
    }}
    acc
}}

#[inline(never)]
pub fn run_heavy_collections(a: u64, b: u64) -> u64 {{
    let mut pairs_u64: Vec<(CompositeKey<u32, u64>, u64)> = Vec::with_capacity(8);
    let mut pairs_str: Vec<(CompositeKey<u32, String>, [u64; 2])> = Vec::with_capacity(8);
    let mut pairs_u128: Vec<(u64, u128)> = Vec::with_capacity(8);
    for i in 0..8u32 {{
        let v = a.wrapping_mul((i as u64) + 3) ^ b.rotate_left(i + 1);
        pairs_u64.push((CompositeKey {{ left: i, right: v & 0xFFFF }}, v));
        pairs_str.push((
            CompositeKey {{ left: i, right: format!("k{{i}}-{{:x}}", v & 0xFF) }},
            [v, v.rotate_right(7)],
        ));
        pairs_u128.push((v & 0xFF, ((v as u128) << 64) | (b as u128)));
    }}
    let r1 = fold_btree_graph(&pairs_u64, |acc, k, v| acc.wrapping_add(v ^ k.right ^ (k.left as u64)));
    let r2 = fold_btree_graph(&pairs_str, |acc, k, v| acc ^ v[0].wrapping_add(v[1]) ^ (k.right.len() as u64));
    let r3 = fold_btree_graph(&pairs_u128, |acc, k, v| acc.wrapping_mul(31) ^ *k ^ (v as u64));
    let r4 = fold_hash_index(&pairs_u64, |acc, k, v| acc ^ v.rotate_left(5) ^ k.right);
    let r5 = fold_hash_index(&pairs_str, |acc, k, v| acc.wrapping_add(v[0] ^ v[1] ^ (k.left as u64)));
    let r6 = fold_hash_index(&pairs_u128, |acc, k, v| acc ^ ((v >> 64) as u64) ^ *k);

    let sorted: Vec<u64> = [r1, r2, r3, r4, r5, r6]
        .into_iter()
        .enumerate()
        .map(|(idx, val)| val.wrapping_add((idx as u64).wrapping_mul(0xBF58_476D)))
        .collect();
    sorted.into_iter().fold(0u64, |acc, x| acc.rotate_left(7) ^ x)
}}
"""


def chain_lib_source(
    crate_idx: int,
    private_val: int,
    api_version: Optional[int] = None,
) -> str:
    """Generate ~120 LOC lib.rs for chain crate c{crate_idx} with fixed-width 4-digit private constant."""
    pval_str = f"{private_val:04d}"
    prev_call = (
        "let upstream = seed;"
        if crate_idx == 0
        else f"let upstream = c{crate_idx - 1}::compute_c{crate_idx - 1}(seed);"
    )
    extra_api = ""
    if api_version is not None:
        extra_api = (
            f"\n#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n"
            f"pub struct ApiTag{api_version}(pub u64);\n\n"
            f"#[inline(never)]\n"
            f"pub fn extra_api_v{api_version}(x: u64) -> u64 {{\n"
            f"    ApiTag{api_version}(x.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add({api_version}u64)).0\n"
            f"}}\n"
        )

    return f"""// Chain library crate c{crate_idx}
pub mod kernels;

use kernels::{{MatrixBlock, PipelineStage, RingAccumulator, run_crate_kernels}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageConfig {{
    pub index: u32,
    pub mix_rounds: u32,
    pub mask: u64,
}}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageReport {{
    pub stage_id: u32,
    pub digest: u64,
    pub aux: u64,
}}

pub trait ChainNode {{
    fn config(&self) -> StageConfig;
    fn eval_node(&self, input: u64) -> StageReport;
}}

pub struct NodeImpl {{
    pub cfg: StageConfig,
}}

impl ChainNode for NodeImpl {{
    #[inline(never)]
    fn config(&self) -> StageConfig {{
        self.cfg
    }}

    #[inline(never)]
    fn eval_node(&self, input: u64) -> StageReport {{
        let mut acc = input ^ self.cfg.mask;
        for r in 0..self.cfg.mix_rounds {{
            acc = private_kernel(acc ^ (r as u64));
        }}
        let k_out = run_crate_kernels(acc, self.cfg.mask);
        let blk = MatrixBlock::<u64, 4>::new(k_out, acc)
            .map_lanes(|v, i| v.wrapping_add((i as u64).wrapping_mul(19)));
        let ring = RingAccumulator::seed(blk.lanes[0], blk.lanes[2], self.cfg.mix_rounds);
        let pipe = PipelineStage {{
            primary: ring.head,
            secondary: ring.tail,
            tag: self.cfg.index as u64,
        }};
        let digest = pipe.combine(|a, b, t| a ^ b.rotate_left(9) ^ t.wrapping_mul(0x517C_C1B7));
        StageReport {{
            stage_id: self.cfg.index,
            digest,
            aux: k_out ^ acc,
        }}
    }}
}}

#[inline(never)]
fn private_kernel(x: u64) -> u64 {{
    let k: u64 = {pval_str};
    x.wrapping_mul(6364136223846793005).wrapping_add(k)
}}

#[inline(never)]
pub fn compute_c{crate_idx}(seed: u64) -> u64 {{
    {prev_call}
    let node = NodeImpl {{
        cfg: StageConfig {{
            index: {crate_idx},
            mix_rounds: 6,
            mask: 0x{((crate_idx + 1) * 0x1357_9BDF) & 0xFFFF_FFFF:08X}u64,
        }},
    }};
    let rep = node.eval_node(upstream);
    rep.digest.wrapping_add(rep.aux.rotate_left(5))
}}
{extra_api}"""


def chain_lib_source_line_adding(
    crate_idx: int,
    private_val: int,
    edit_seq: int,
) -> str:
    """Adversarial private edit: inserts 15 new lines + comments + private_stage2 ABOVE pub fn."""
    base = chain_lib_source(crate_idx, private_val, api_version=None)
    inserted_block = (
        f"// Adversarial span-shifting private edit #{edit_seq}\n"
        f"// Shifts every downstream pub fn span & changes file byte length.\n"
        f"// Verifies span-independent Rust early cutoff without changing public API.\n"
        f"#[inline(never)]\n"
        f"fn private_stage2(x: u64) -> u64 {{\n"
        f"    // Extra multi-line private mixing stage (revision {edit_seq})\n"
        f"    let salt: u64 = 0x517C_C1B7_2722_0A95u64.wrapping_add({edit_seq}u64);\n"
        f"    let mut v = x ^ salt;\n"
        f"    v = v.wrapping_mul(0x9E37_79B9_7F4A_7C15u64);\n"
        f"    v ^= v >> 17;\n"
        f"    v = v.wrapping_add({private_val}u64.wrapping_mul(31));\n"
        f"    v.rotate_left(11) ^ salt\n"
        f"}}\n"
        f"// End of inserted 15-line private helper block above pub fn\n"
        f"\n"
    )
    marker = f"#[inline(never)]\npub fn compute_c{crate_idx}(seed: u64) -> u64 {{"
    assert marker in base, f"Expected marker not found in chain_lib_source({crate_idx})"
    updated = base.replace(
        "    x.wrapping_mul(6364136223846793005).wrapping_add(k)",
        "    private_stage2(x.wrapping_mul(6364136223846793005).wrapping_add(k))",
        1,
    )
    return updated.replace(marker, inserted_block + marker, 1)


def chain_lib_source_type_error(crate_idx: int, seq: int = 0) -> str:
    """Inject a real Rust E0308 type mismatch into compute_c{crate_idx} for fail-fast timing."""
    base = chain_lib_source(crate_idx, 2000, api_version=None)
    marker = "    let rep = node.eval_node(upstream);"
    assert marker in base, f"Expected marker not found in chain_lib_source({crate_idx})"
    return base.replace(
        marker,
        f"    let _bad: &str = {12345 + seq}u64;\n{marker}",
        1,
    )


def chain_bin_source(last_idx: int, seed_val: int = 4200) -> str:
    sval = f"{seed_val:04d}"
    return (
        f"fn main() {{\n"
        f"    let seed: u64 = {sval};\n"
        f"    let res = c{last_idx}::compute_c{last_idx}(seed);\n"
        f'    println!("arena_result={{res}}");\n'
        f"}}\n"
    )


# =============================================================================
# Suite B: Massive-Scale 250-Crate Multi-Binary Monorepo
# =============================================================================

def build_scale250_spec() -> Tuple[List[Tuple[str, str, List[str]]], List[str]]:
    """crate_00 -> 5 layers [48, 48, 48, 50, 50] -> 5 binaries app_0..app_4 = 250 crates."""
    layer_sizes = [48, 48, 48, 50, 50]
    crates: List[Tuple[str, str, List[str]]] = [("crate_00", "lib", [])]
    prev_layer = ["crate_00"]
    idx = 1
    for layer_width in layer_sizes:
        cur_layer = []
        for pos in range(layer_width):
            name = f"crate_{idx:03d}"
            if len(prev_layer) == 1:
                deps = ["crate_00"]
            else:
                deps = sorted(
                    {
                        prev_layer[pos % len(prev_layer)],
                        prev_layer[(pos + 1) % len(prev_layer)],
                    }
                )
            crates.append((name, "lib", deps))
            cur_layer.append(name)
            idx += 1
        prev_layer = cur_layer

    bin_names = [f"app_{i}" for i in range(5)]
    slice_len = len(prev_layer) // len(bin_names)  # 50 // 5 = 10
    for i, bname in enumerate(bin_names):
        bdeps = prev_layer[i * slice_len : (i + 1) * slice_len]
        crates.append((bname, "bin", bdeps))
    assert len(crates) == 250, f"Expected 250 crates, got {len(crates)}"
    return crates, bin_names


def scale_root_source(private_val: int, api_version: Optional[int] = None) -> str:
    pval_str = f"{private_val:04d}"
    extra_api = ""
    if api_version is not None:
        extra_api = (
            f"\n#[derive(Clone, Copy, Debug)]\n"
            f"pub struct ScaleApiTag{api_version}(pub u64);\n"
            f"#[inline(never)]\n"
            f"pub fn extra_scale_api_v{api_version}(x: u64) -> u64 {{\n"
            f"    ScaleApiTag{api_version}(x.wrapping_add({api_version}u64)).0\n"
            f"}}\n"
        )
    return (
        f"// Root library crate for 250-crate monorepo\n"
        f"#[inline(never)]\n"
        f"fn private_helper(x: u64) -> u64 {{\n"
        f"    x.wrapping_mul(6364136223846793005).wrapping_add({pval_str})\n"
        f"}}\n\n"
        f"pub fn compute_root(seed: u64) -> u64 {{\n"
        f"    let mut acc = seed;\n"
        f"    for i in 0..16u64 {{\n"
        f"        acc = private_helper(acc ^ i);\n"
        f"    }}\n"
        f"    acc\n"
        f"}}\n"
        f"{extra_api}"
    )


def scale_mid_source(name: str, deps: List[str], salt: int) -> str:
    calls = []
    for d in deps:
        if d == "crate_00":
            calls.append(f"acc = acc.wrapping_add({d}::compute_root(acc));")
        else:
            calls.append(f"acc = acc.wrapping_add({d}::compute_{d}(acc));")
    body = "\n    ".join(calls)
    return (
        f"pub fn compute_{name}(seed: u64) -> u64 {{\n"
        f"    let mut acc = seed ^ {salt}u64;\n"
        f"    {body}\n"
        f"    acc\n"
        f"}}\n"
    )


def scale_bin_source(bin_idx: int, deps: List[str], seed_val: int = 4200) -> str:
    sval = f"{seed_val:04d}"
    calls = "\n    ".join(f"acc = acc.wrapping_add({d}::compute_{d}(acc));" for d in deps)
    return (
        f"fn main() {{\n"
        f"    let mut acc: u64 = {sval} + {bin_idx};\n"
        f"    {calls}\n"
        f'    println!("arena_result={{acc}}");\n'
        f"}}\n"
    )


# =============================================================================
# Unified Multi-Tool Workspace Generator (supports both Suite A & Suite B)
# =============================================================================

def generate_workspace(
    root: Path,
    rustc_path: str,
    crates: List[Tuple[str, str, List[str]]],
    bin_names: List[str],
    has_kernels_submod: bool,
    source_writer: Callable[[Path], None],
) -> None:
    root.mkdir(parents=True, exist_ok=True)
    crates_dir = root / "crates"
    crates_dir.mkdir(exist_ok=True)

    # 1. Cargo workspace + per-crate Cargo.toml
    members_toml = ",\n".join(f'  "crates/{name}"' for name, _, _ in crates)
    (root / "Cargo.toml").write_text(
        f'[workspace]\nresolver = "2"\nmembers = [\n{members_toml}\n]\n'
    )
    for name, kind, deps in crates:
        cdir = crates_dir / name
        (cdir / "src").mkdir(parents=True, exist_ok=True)
        dep_lines = "\n".join(f'{d} = {{ path = "../{d}" }}' for d in deps)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            f"[dependencies]\n{dep_lines}\n"
        )

    # Write actual Rust source files via suite-specific callback
    source_writer(root)

    # 2. Ninja build.ninja
    ninja_lines = [
        f"rustc = {rustc_path}",
        "builddir = _ninja_out",
        "",
        "rule rustc_lib",
        "  command = $rustc --edition 2021 --crate-type lib --crate-name $cname $in -o $out -L dependency=_ninja_out $externs",
        "  description = RUSTC LIB $cname",
        "",
        "rule rustc_bin",
        "  command = $rustc --edition 2021 --crate-type bin --crate-name $cname $in -o $out -L dependency=_ninja_out $externs",
        "  description = RUSTC BIN $cname",
        "",
    ]
    for name, kind, deps in crates:
        src = f"crates/{name}/src/{'lib.rs' if kind == 'lib' else 'main.rs'}"
        out = f"_ninja_out/lib{name}.rlib" if kind == "lib" else f"_ninja_out/{name}"
        implicit: List[str] = []
        if kind == "lib" and has_kernels_submod:
            implicit.append(f"crates/{name}/src/kernels.rs")
        implicit.extend(f"_ninja_out/lib{d}.rlib" for d in deps)
        externs = " ".join(f"--extern {d}=_ninja_out/lib{d}.rlib" for d in deps)
        rule = "rustc_lib" if kind == "lib" else "rustc_bin"
        imp_str = (" | " + " ".join(implicit)) if implicit else ""
        ninja_lines.append(f"build {out}: {rule} {src}{imp_str}")
        ninja_lines.append(f"  cname = {name}")
        ninja_lines.append(f"  externs = {externs}")
    ninja_lines.append("default " + " ".join(f"_ninja_out/{b}" for b in bin_names))
    (root / "build.ninja").write_text("\n".join(ninja_lines) + "\n")

    # 3. GNU Makefile
    mk_bins = " ".join(f"$(OUT)/{b}" for b in bin_names)
    mk_lines = [
        f"RUSTC := {rustc_path}",
        "OUT := _make_out",
        ".PHONY: all clean",
        f"all: {mk_bins}",
        "$(OUT):",
        "\t@mkdir -p $(OUT)",
        "clean:",
        "\t@rm -rf $(OUT)",
    ]
    for name, kind, deps in crates:
        src = f"crates/{name}/src/{'lib.rs' if kind == 'lib' else 'main.rs'}"
        out = f"$(OUT)/lib{name}.rlib" if kind == "lib" else f"$(OUT)/{name}"
        extra = [f"crates/{name}/src/kernels.rs"] if (kind == "lib" and has_kernels_submod) else []
        dep_outs = extra + [f"$(OUT)/lib{d}.rlib" for d in deps]
        externs = " ".join(f"--extern {d}=$(OUT)/lib{d}.rlib" for d in deps)
        ctype = "lib" if kind == "lib" else "bin"
        mk_lines.append(f"{out}: {src} {' '.join(dep_outs)} | $(OUT)")
        mk_lines.append(
            f"\t@$(RUSTC) --edition 2021 --crate-type {ctype} --crate-name {name} $< -o $@ -L dependency=$(OUT) {externs}"
        )
    (root / "Makefile").write_text("\n".join(mk_lines) + "\n")

    # 4. Bazel 7 workspace (offline pure Starlark, clean direct `rustc --emit=link` with default parallel codegen)
    (root / "WORKSPACE").write_text('workspace(name = "gauntlet")\n')
    (root / "BUILD.bazel").write_text("# Root package\n")
    (root / "bazel_rust.bzl").write_text(
        f"""RustLibInfo = provider(fields = ["crate_name", "rlib", "transitive_rlibs"])

def _rust_lib_impl(ctx):
    out_rlib = ctx.actions.declare_file("lib" + ctx.attr.crate_name + ".rlib")
    direct_rlibs = []
    trans_rlibs = []
    args = ctx.actions.args()
    args.add("--edition", "2021")
    args.add("--crate-type", "lib")
    args.add("--crate-name", ctx.attr.crate_name)
    args.add(ctx.file.src.path)
    args.add("--emit=link")
    args.add("-o", out_rlib.path)
    for d in ctx.attr.deps:
        info = d[RustLibInfo]
        direct_rlibs.append(info.rlib)
        trans_rlibs.append(info.transitive_rlibs)
        args.add("--extern", info.crate_name + "=" + info.rlib.path)
    all_rlibs = depset(direct = direct_rlibs, transitive = trans_rlibs)
    seen_dirs = {{}}
    for f in all_rlibs.to_list():
        d = f.dirname
        if d not in seen_dirs:
            seen_dirs[d] = True
            args.add("-L", "dependency=" + d)
    src_inputs = [ctx.file.src] + ctx.files.extra_srcs
    ctx.actions.run(
        executable = "{rustc_path}",
        arguments = [args],
        inputs = depset(direct = src_inputs, transitive = [all_rlibs]),
        outputs = [out_rlib],
        mnemonic = "RustcLib",
    )
    return [
        DefaultInfo(files = depset([out_rlib])),
        RustLibInfo(
            crate_name = ctx.attr.crate_name,
            rlib = out_rlib,
            transitive_rlibs = depset(direct = [out_rlib], transitive = [all_rlibs]),
        ),
    ]

arena_rust_lib = rule(
    implementation = _rust_lib_impl,
    attrs = {{
        "crate_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "extra_srcs": attr.label_list(allow_files = True, default = []),
        "deps": attr.label_list(providers = [RustLibInfo]),
    }},
)

def _rust_bin_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.crate_name)
    direct_rlibs = []
    trans = []
    args = ctx.actions.args()
    args.add("--edition", "2021")
    args.add("--crate-type", "bin")
    args.add("--crate-name", ctx.attr.crate_name)
    args.add(ctx.file.src.path)
    args.add("-o", out.path)
    seen_dirs = {{}}
    for d in ctx.attr.deps:
        info = d[RustLibInfo]
        direct_rlibs.append(info.rlib)
        trans.append(info.transitive_rlibs)
        args.add("--extern", info.crate_name + "=" + info.rlib.path)
    all_rlibs = depset(direct = direct_rlibs, transitive = trans)
    for f in all_rlibs.to_list():
        d = f.dirname
        if d not in seen_dirs:
            seen_dirs[d] = True
            args.add("-L", "dependency=" + d)
    ctx.actions.run(
        executable = "{rustc_path}",
        arguments = [args],
        inputs = depset(direct = [ctx.file.src], transitive = [all_rlibs]),
        outputs = [out],
        mnemonic = "RustcBin",
        use_default_shell_env = True,
    )
    return [DefaultInfo(files = depset([out]), executable = out)]

arena_rust_bin = rule(
    implementation = _rust_bin_impl,
    executable = True,
    attrs = {{
        "crate_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [RustLibInfo]),
    }},
)

def _arena_test_impl(ctx):
    bin_file = ctx.executable.bin
    runner = ctx.actions.declare_file(ctx.label.name + "_run.sh")
    ctx.actions.write(
        output = runner,
        content = "#!/bin/sh\\nset -e\\nexec \\"" + bin_file.short_path + "\\"\\n",
        is_executable = True,
    )
    return [DefaultInfo(
        executable = runner,
        runfiles = ctx.runfiles(files = [bin_file]),
    )]

arena_smoke_test = rule(
    implementation = _arena_test_impl,
    test = True,
    attrs = {{
        "bin": attr.label(executable = True, cfg = "target", mandatory = True),
    }},
)
"""
    )

    for name, kind, deps in crates:
        cdir = crates_dir / name
        deps_str = ", ".join(f'"//crates/{d}:{d}"' for d in deps)
        if kind == "lib":
            extra_str = '["src/kernels.rs"]' if has_kernels_submod else "[]"
            (cdir / "BUILD.bazel").write_text(
                f'load("//:bazel_rust.bzl", "arena_rust_lib")\n\n'
                f'arena_rust_lib(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/lib.rs",\n'
                f'    extra_srcs = {extra_str},\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n'
            )
        else:
            (cdir / "BUILD.bazel").write_text(
                f'load("//:bazel_rust.bzl", "arena_rust_bin", "arena_smoke_test")\n\n'
                f'arena_rust_bin(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/main.rs",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n\n'
                f'arena_smoke_test(\n'
                f'    name = "smoke_test",\n'
                f'    bin = ":{name}",\n'
                f')\n'
            )

    # 5. Buck2 workspace (offline pure Starlark)
    (root / ".buckroot").write_text("")
    (root / ".buckconfig").write_text(
        "[repositories]\n"
        "root = .\n\n"
        "[build]\n"
        "execution_platforms = //platforms:default_exec\n"
    )
    (root / "platforms").mkdir(exist_ok=True)
    (root / "platforms" / "defs.bzl").write_text(
        """def _platform_impl(ctx):
    cfg = ConfigurationInfo(constraints = {}, values = {})
    exec_plat = ExecutionPlatformInfo(
        label = ctx.label.raw_target(),
        configuration = cfg,
        executor_config = CommandExecutorConfig(
            local_enabled = True,
            remote_enabled = False,
        ),
    )
    return [
        DefaultInfo(),
        PlatformInfo(label = str(ctx.label.raw_target()), configuration = cfg),
        exec_plat,
        ExecutionPlatformRegistrationInfo(platforms = [exec_plat]),
    ]

local_exec_platform = rule(impl = _platform_impl, attrs = {})
"""
    )
    (root / "platforms" / "BUCK").write_text(
        'load(":defs.bzl", "local_exec_platform")\n'
        'local_exec_platform(name = "default_exec", visibility = ["PUBLIC"])\n'
    )
    (root / "buck_rust.bzl").write_text(
        f"""RustLibInfo = provider(fields = {{
    "crate_name": provider_field(str),
    "rlib": provider_field(Artifact),
    "transitive_rlibs": provider_field(list[Artifact]),
}})

def _unique_artifacts(items):
    seen = {{}}
    out = []
    for a in items:
        k = a.short_path
        if k not in seen:
            seen[k] = True
            out.append(a)
    return out

def _rust_lib_impl(ctx: AnalysisContext) -> list[Provider]:
    out_rlib = ctx.actions.declare_output("lib" + ctx.attrs.crate_name + ".rlib")
    cmd = cmd_args([
        "{rustc_path}",
        "--edition", "2021",
        "--crate-type", "lib",
        "--crate-name", ctx.attrs.crate_name,
        ctx.attrs.src,
        "--emit=link",
        "-o", out_rlib.as_output(),
    ])
    if ctx.attrs.extra_srcs:
        cmd.add(cmd_args(hidden = ctx.attrs.extra_srcs))
    trans_rlibs = []
    for d in ctx.attrs.deps:
        info = d[RustLibInfo]
        cmd.add(["--extern", cmd_args([info.crate_name, "=", info.rlib], delimiter = "")])
        trans_rlibs.extend(info.transitive_rlibs)
    trans_rlibs = _unique_artifacts(trans_rlibs)
    for r in trans_rlibs:
        cmd.add(["-L", cmd_args(["dependency=", r], delimiter = "", parent = 1)])
    ctx.actions.run(cmd, category = "rustc_lib", identifier = ctx.attrs.crate_name)

    return [
        DefaultInfo(default_output = out_rlib),
        RustLibInfo(
            crate_name = ctx.attrs.crate_name,
            rlib = out_rlib,
            transitive_rlibs = _unique_artifacts(trans_rlibs + [out_rlib]),
        ),
    ]

arena_rust_lib = rule(
    impl = _rust_lib_impl,
    attrs = {{
        "crate_name": attrs.string(),
        "src": attrs.source(),
        "extra_srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(providers = [RustLibInfo]), default = []),
    }},
)

def _rust_bin_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output(ctx.attrs.crate_name)
    cmd = cmd_args([
        "{rustc_path}",
        "--edition", "2021",
        "--crate-type", "bin",
        "--crate-name", ctx.attrs.crate_name,
        ctx.attrs.src,
        "-o", out.as_output(),
    ])
    trans = []
    for d in ctx.attrs.deps:
        info = d[RustLibInfo]
        cmd.add(["--extern", cmd_args([info.crate_name, "=", info.rlib], delimiter = "")])
        trans.extend(info.transitive_rlibs)
    trans = _unique_artifacts(trans)
    for r in trans:
        cmd.add(["-L", cmd_args(["dependency=", r], delimiter = "", parent = 1)])
    ctx.actions.run(cmd, category = "rustc_bin", identifier = ctx.attrs.crate_name)
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

arena_rust_bin = rule(
    impl = _rust_bin_impl,
    attrs = {{
        "crate_name": attrs.string(),
        "src": attrs.source(),
        "deps": attrs.list(attrs.dep(providers = [RustLibInfo]), default = []),
    }},
)
"""
    )

    for name, kind, deps in crates:
        cdir = crates_dir / name
        deps_str = ", ".join(f'"//crates/{d}:{d}"' for d in deps)
        if kind == "lib":
            extra_str = '["src/kernels.rs"]' if has_kernels_submod else "[]"
            (cdir / "BUCK").write_text(
                f'load("//:buck_rust.bzl", "arena_rust_lib")\n\n'
                f'arena_rust_lib(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/lib.rs",\n'
                f'    extra_srcs = {extra_str},\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )
        else:
            (cdir / "BUCK").write_text(
                f'load("//:buck_rust.bzl", "arena_rust_bin")\n\n'
                f'arena_rust_bin(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/main.rs",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )

    # 6. Pure Nix `default.nix` (exact same host rustc, 100% offline)
    sh_bin = which_or_none("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "/run/current-system/sw/bin")
    nix_crate_defs = []
    root_crate_name = crates[0][0]
    for name, kind, deps in crates:
        dep_list = " ".join(deps)
        if kind == "lib":
            if has_kernels_submod:
                nix_crate_defs.append(
                    f'  {name} = mkRustLibDir {{ name = "{name}"; srcDir = ./crates/{name}/src; deps = [ {dep_list} ]; }};'
                )
            else:
                nix_crate_defs.append(
                    f'  {name} = mkRustLib {{ name = "{name}"; src = ./crates/{name}/src/lib.rs; deps = [ {dep_list} ]; }};'
                )
        else:
            nix_crate_defs.append(
                f'  {name} = mkRustBin {{ name = "{name}"; src = ./crates/{name}/src/main.rs; deps = [ {dep_list} ]; }};'
            )
    nix_defs_str = "\n".join(nix_crate_defs)
    first_bin = bin_names[0]
    inherit_bins = " ".join(bin_names)
    (root / "default.nix").write_text(
        f"""let
  system = "x86_64-linux";
  rustc = "{rustc_path}";
  hostPath = "{host_path}";
  shBin = "{sh_bin}";

  mkRustLib = {{ name, src, deps }}:
    derivation {{
      inherit name system;
      builder = shBin;
      PATH = hostPath;
      depDirs = deps;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out"
          EXTERN_FLAGS=""
          L_FLAGS=""
          for d in $depDirs; do
            for f in "$d"/lib*.rlib; do
              [ -e "$f" ] || continue
              base=$(basename "$f")
              cname=''${{base#lib}}
              cname=''${{cname%.rlib}}
              EXTERN_FLAGS="$EXTERN_FLAGS --extern $cname=$f"
            done
            L_FLAGS="$L_FLAGS -L dependency=$d"
            if [ -f "$d/trans.dirs" ]; then
              for td in $(cat "$d/trans.dirs"); do
                L_FLAGS="$L_FLAGS -L dependency=$td"
              done
            fi
          done
          printf '%s\\n' $depDirs > "$out/trans.dirs.raw"
          for d in $depDirs; do
            [ -f "$d/trans.dirs" ] && cat "$d/trans.dirs" >> "$out/trans.dirs.raw" || true
          done
          sort -u "$out/trans.dirs.raw" > "$out/trans.dirs"
          rm -f "$out/trans.dirs.raw"
          "{rustc_path}" --edition 2021 --crate-type lib --crate-name "${{name}}" "${{src}}" -o "$out/lib${{name}}.rlib" $L_FLAGS $EXTERN_FLAGS
        ''
      ];
    }};

  mkRustLibDir = {{ name, srcDir, deps }}:
    derivation {{
      inherit name system srcDir;
      builder = shBin;
      PATH = hostPath;
      depDirs = deps;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out"
          EXTERN_FLAGS=""
          L_FLAGS=""
          for d in $depDirs; do
            for f in "$d"/lib*.rlib; do
              [ -e "$f" ] || continue
              base=$(basename "$f")
              cname=''${{base#lib}}
              cname=''${{cname%.rlib}}
              EXTERN_FLAGS="$EXTERN_FLAGS --extern $cname=$f"
            done
            L_FLAGS="$L_FLAGS -L dependency=$d"
            if [ -f "$d/trans.dirs" ]; then
              for td in $(cat "$d/trans.dirs"); do
                L_FLAGS="$L_FLAGS -L dependency=$td"
              done
            fi
          done
          printf '%s\\n' $depDirs > "$out/trans.dirs.raw"
          for d in $depDirs; do
            [ -f "$d/trans.dirs" ] && cat "$d/trans.dirs" >> "$out/trans.dirs.raw" || true
          done
          sort -u "$out/trans.dirs.raw" > "$out/trans.dirs"
          rm -f "$out/trans.dirs.raw"
          "{rustc_path}" --edition 2021 --crate-type lib --crate-name "${{name}}" "$srcDir/lib.rs" -o "$out/lib${{name}}.rlib" $L_FLAGS $EXTERN_FLAGS
        ''
      ];
    }};

  mkRustBin = {{ name, src, deps }}:
    derivation {{
      inherit name system;
      builder = shBin;
      PATH = hostPath;
      depDirs = deps;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out/bin"
          EXTERN_FLAGS=""
          L_FLAGS=""
          for d in $depDirs; do
            for f in "$d"/lib*.rlib; do
              [ -e "$f" ] || continue
              base=$(basename "$f")
              cname=''${{base#lib}}
              cname=''${{cname%.rlib}}
              EXTERN_FLAGS="$EXTERN_FLAGS --extern $cname=$f"
            done
            L_FLAGS="$L_FLAGS -L dependency=$d"
            if [ -f "$d/trans.dirs" ]; then
              for td in $(cat "$d/trans.dirs"); do
                L_FLAGS="$L_FLAGS -L dependency=$td"
              done
            fi
          done
          "{rustc_path}" --edition 2021 --crate-type bin --crate-name "${{name}}" "${{src}}" -o "$out/bin/${{name}}" $L_FLAGS $EXTERN_FLAGS
        ''
      ];
    }};

{nix_defs_str}

  smoke_test = derivation {{
    name = "gauntlet-smoke-test";
    inherit system;
    builder = shBin;
    PATH = hostPath;
    bin = {first_bin};
    args = [ "-c" ''"$bin/bin/{first_bin}" > "$out"'' ];
  }};
in
{{
  inherit {root_crate_name} {inherit_bins} smoke_test;
}}
"""
    )


# =============================================================================
# Tool Discovery
# =============================================================================

def discover_tools(mantle_bin: str) -> Dict[str, Optional[str]]:
    rustc_bin = which_or_none("rustc")
    if not rustc_bin:
        raise RuntimeError("rustc not found on PATH")
    nix_bin = which_or_none("nix")
    nix_store_bin = which_or_none("nix-store")
    for name, candidate in (("nix", nix_bin), ("nix_store", nix_store_bin)):
        if candidate:
            try:
                if "mantle-compat-shim" in Path(candidate).read_text(errors="ignore"):
                    if name == "nix":
                        nix_bin = None
                    else:
                        nix_store_bin = None
            except OSError:
                pass
    iets_bin = which_or_none("iets") or (
        "/home/brittonr/.local/bin/iets"
        if Path("/home/brittonr/.local/bin/iets").is_file()
        else None
    )
    return {
        "mantle": mantle_bin if Path(mantle_bin).is_file() else which_or_none("mantle"),
        "rustc": rustc_bin,
        "cargo": which_or_none("cargo"),
        "ninja": which_or_none("ninja"),
        "make": which_or_none("make"),
        "buck2": which_or_none("buck2"),
        "bazel": which_or_none("bazel"),
        "nix": nix_bin,
        "nix_store": nix_store_bin,
        "iets": iets_bin,
    }


def collect_tool_versions(tools: Dict[str, Optional[str]]) -> Dict[str, str]:
    versions: Dict[str, str] = {}
    for name in ("mantle", "rustc", "cargo", "ninja", "make", "buck2", "bazel", "nix", "iets"):
        b = tools.get(name)
        if b:
            m = run_cmd_measured([b, "--version"], Path.cwd(), check=False)
            text = (m.stdout.strip() or m.stderr.strip()).splitlines()
            if text:
                versions[name] = text[0]
    return versions


# =============================================================================
# Suite A Runner: Heavy-Codegen 24-Crate Deep Serial Chain
# =============================================================================

def run_suite_chain(
    tools: Dict[str, Optional[str]],
    repeats: int,
    nproc: str,
    cold_repeats: int = 3,
) -> Dict[str, Any]:
    crates = build_chain_spec(24)
    bin_names = ["app_bin"]
    scenarios = [
        "cold_build",
        "noop_incremental",
        "leaf_edit",
        "mid_chain_private_edit",
        "root_private_edit",
        "line_adding_private_edit",
        "root_public_api_cascade",
        "branch_switch_ping_pong",
        "compile_error_fail_fast",
        "daemon_cold_restart_warm_build",
    ]
    res: Dict[str, Any] = {
        "name": "chain",
        "description": "Heavy-Codegen 24-Crate Deep Serial Chain (c0 -> c1 -> ... -> c23 -> app_bin = 25 crates)",
        "crate_count": len(crates),
        "repeats": repeats,
        "cold_repeats": cold_repeats,
        "scenarios": {s: {} for s in scenarios},
        "resources": {},
        "verified_binaries": {},
        "notes": {},
    }

    def write_chain_sources(root: Path) -> None:
        crates_dir = root / "crates"
        for k in range(24):
            cdir = crates_dir / f"c{k}" / "src"
            (cdir / "kernels.rs").write_text(chain_kernels_source(k))
            pval = 1000 if k == 0 else (2000 if k == 12 else 3000 + k)
            (cdir / "lib.rs").write_text(chain_lib_source(k, pval, api_version=None))
        (crates_dir / "app_bin" / "src" / "main.rs").write_text(chain_bin_source(23, 4200))

    with tempfile.TemporaryDirectory(prefix="mantle-gauntlet-chain-") as tmp_str:
        tmp = Path(tmp_str)
        ws = tmp / "workspace"
        generate_workspace(ws, tools["rustc"], crates, bin_names, True, write_chain_sources)

        c0_rs = ws / "crates" / "c0" / "src" / "lib.rs"
        c12_rs = ws / "crates" / "c12" / "src" / "lib.rs"
        app_rs = ws / "crates" / "app_bin" / "src" / "main.rs"
        env = os.environ.copy()
        env["RUSTC"] = tools["rustc"]

        def reset_baseline() -> None:
            c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
            c12_rs.write_text(chain_lib_source(12, 2000, api_version=None))
            app_rs.write_text(chain_bin_source(23, 4200))

        # Helper to run standard scenarios for non-daemon or daemon tools
        def record_verif(
            tool_name: str,
            cold_val: int,
            leaf_val: int,
            mid_val: int,
            root_priv_val: int,
            line_add_val: int,
            pub_val: int,
            restored_val: int,
            fail_fast_e0308: bool = True,
        ) -> None:
            assert leaf_val != cold_val, f"{tool_name}: leaf_edit did not change stdout"
            assert mid_val != cold_val, f"{tool_name}: mid_chain_private_edit did not change stdout"
            assert root_priv_val != cold_val, f"{tool_name}: root_private_edit did not change stdout"
            assert line_add_val != cold_val, f"{tool_name}: line_adding_private_edit did not change stdout"
            assert pub_val != cold_val, f"{tool_name}: root_public_api_cascade did not change stdout"
            assert restored_val == cold_val, (
                f"{tool_name}: branch_switch_ping_pong restore mismatch: got {restored_val}, expected {cold_val}"
            )
            assert fail_fast_e0308, f"{tool_name}: compile_error_fail_fast did not report E0308"
            res["verified_binaries"][tool_name] = {
                "cold": cold_val,
                "leaf_edit": leaf_val,
                "mid_private_edit": mid_val,
                "root_private_edit": root_priv_val,
                "line_adding_private_edit": line_add_val,
                "root_public_api": pub_val,
                "branch_a_restored": restored_val,
                "compile_error_e0308": fail_fast_e0308,
                "all_verified": True,
            }

        res["notes"]["buck2_bazel_rules"] = (
            "Buck2 & Bazel run clean single-stage Starlark `rustc --emit=link` (direct argv, default parallel codegen, "
            "no shell wrapper or `ar rcs` handicap — fastest for `rustc 1.97.1` without Buck2 Prelude's custom linker pipeline); "
            "Bazel has `--disk_cache` enabled for local CAS branch-switch parity (wiped before each cold_build repeat)."
        )

        # =====================================================================
        # 1. MANTLE (`mantle (daemon rpc)` + `mantle (cli)`)
        # =====================================================================
        mantle_bin = tools["mantle"]
        if mantle_bin:
            print("[gauntlet:chain] Benchmarking Mantle (daemon rpc + cli)...", file=sys.stderr)
            tracker = ToolResourceStats()
            cli_tracker = ToolResourceStats()
            mantled_sock = tmp / "mantled.sock"
            mantle_state = tmp / "mantle_state"
            mantle_out = tmp / "mantle_out"
            mantle_state.mkdir(exist_ok=True)
            m_cli_cmd = [
                mantle_bin,
                "daemon",
                "--socket",
                str(mantled_sock),
                "build",
                "--workspace",
                str(ws),
                "--out",
                str(mantle_out),
                "--full-link",
            ]

            def start_mantled() -> subprocess.Popen:
                p = subprocess.Popen(
                    [
                        mantle_bin,
                        "serve",
                        "daemon",
                        "--socket",
                        str(mantled_sock),
                        "--state-dir",
                        str(mantle_state),
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    env=env,
                )
                if not wait_for_unix_socket(mantled_sock, timeout_s=10.0):
                    raise RuntimeError("mantled failed to create socket within 10s")
                mantled_rpc(mantled_sock, {"op": "ping"})
                for wdir in (
                    ws / "crates" / "c0" / "src",
                    ws / "crates" / "c12" / "src",
                    ws / "crates" / "app_bin" / "src",
                ):
                    mantled_rpc(mantled_sock, {"op": "watch_dir", "path": str(wdir)})
                return p

            def stop_mantled(p: subprocess.Popen) -> None:
                run_cmd_measured(
                    [mantle_bin, "daemon", "--socket", str(mantled_sock), "stop"],
                    ws,
                    env,
                    check=False,
                )
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(timeout=5)
                if mantled_sock.exists():
                    mantled_sock.unlink(missing_ok=True)

            mantled_proc = start_mantled()
            try:
                def m_build(allow_error: bool = False) -> Tuple[float, Dict[str, Any]]:
                    ms, r = mantled_rpc(
                        mantled_sock,
                        {
                            "op": "build_workspace",
                            "workspace": str(ws),
                            "out_dir": str(mantle_out),
                            "full_link": True,
                        },
                        allow_error=allow_error,
                    )
                    tracker.record_daemon_pid(mantled_proc.pid)
                    return ms, r

                def m_cli_build_m(check: bool = True) -> RunMetrics:
                    return run_cmd_measured(m_cli_cmd, ws, env, check=check, tracker=cli_tracker)

                def m_cli_build() -> float:
                    return m_cli_build_m(check=True).wall_ms

                # 1. Cold build (multi-sample)
                cold_samples: List[float] = []
                cold_resp: Dict[str, Any] = {}
                for ci in range(cold_repeats):
                    if ci > 0:
                        stop_mantled(mantled_proc)
                        shutil.rmtree(mantle_out, ignore_errors=True)
                        shutil.rmtree(mantle_state, ignore_errors=True)
                        mantle_state.mkdir(parents=True, exist_ok=True)
                        mantled_proc = start_mantled()
                    c_ms, cold_resp = m_build()
                    cold_samples.append(c_ms)
                res["scenarios"]["cold_build"]["mantle (daemon rpc)"] = compute_stats(cold_samples)
                m_bin = extract_mantle_bin(cold_resp, mantle_out, "app_bin")
                if m_bin is None:
                    raise RuntimeError(f"Mantle did not produce runnable app_bin: {cold_resp}")
                cold_val = verify_app_bin(m_bin, env)
                res["notes"]["mantle_cold"] = (
                    f"crates={cold_resp.get('crate_count')} compiled_rmeta={cold_resp.get('compiled_rmeta')}"
                )

                # 2. Noop incremental
                def m_noop() -> float:
                    ms, r = m_build()
                    assert r.get("compiled_rmeta") == 0, f"expected 0 compiled on noop, got {r}"
                    return ms

                res["scenarios"]["noop_incremental"]["mantle (daemon rpc)"] = measure_repeats(m_noop, repeats)
                res["scenarios"]["noop_incremental"]["mantle (cli)"] = measure_repeats(m_cli_build, repeats)

                # 3. Leaf edit
                leaf_c = [4200]
                leaf_val = [cold_val]

                def m_leaf() -> float:
                    leaf_c[0] += 1
                    app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                    ms, r = m_build()
                    bp = extract_mantle_bin(r, mantle_out, "app_bin") or m_bin
                    leaf_val[0] = verify_app_bin(bp, env)
                    return ms

                res["scenarios"]["leaf_edit"]["mantle (daemon rpc)"] = measure_repeats(m_leaf, repeats)
                reset_baseline()
                m_build()

                cli_leaf_c = [4300]
                cli_leaf_val = [cold_val]

                def m_cli_leaf() -> float:
                    cli_leaf_c[0] += 1
                    app_rs.write_text(chain_bin_source(23, cli_leaf_c[0]))
                    ms = m_cli_build()
                    cli_leaf_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    return ms

                res["scenarios"]["leaf_edit"]["mantle (cli)"] = measure_repeats(m_cli_leaf, repeats)
                reset_baseline()
                m_build()

                # 4. Mid-chain private edit (c12)
                mid_c = [2000]
                mid_val = [cold_val]

                def m_mid() -> float:
                    mid_c[0] += 1
                    c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                    ms, r = m_build()
                    bp = extract_mantle_bin(r, mantle_out, "app_bin") or m_bin
                    mid_val[0] = verify_app_bin(bp, env)
                    res["notes"]["mantle_mid_cutoff"] = (
                        f"compiled={r.get('compiled_rmeta')}/{r.get('crate_count')} "
                        f"skipped={r.get('skipped_downstream_via_early_cutoff')}"
                    )
                    return ms

                res["scenarios"]["mid_chain_private_edit"]["mantle (daemon rpc)"] = measure_repeats(m_mid, repeats)
                reset_baseline()
                m_build()

                cli_mid_c = [2100]
                cli_mid_val = [cold_val]

                def m_cli_mid() -> float:
                    cli_mid_c[0] += 1
                    c12_rs.write_text(chain_lib_source(12, cli_mid_c[0]))
                    ms = m_cli_build()
                    cli_mid_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    return ms

                res["scenarios"]["mid_chain_private_edit"]["mantle (cli)"] = measure_repeats(m_cli_mid, repeats)
                reset_baseline()
                m_build()

                # 5. Root private edit (c0)
                root_c = [1000]
                root_val = [cold_val]

                def m_root_priv() -> float:
                    root_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, root_c[0]))
                    ms, r = m_build()
                    bp = extract_mantle_bin(r, mantle_out, "app_bin") or m_bin
                    root_val[0] = verify_app_bin(bp, env)
                    res["notes"]["mantle_root_cutoff"] = (
                        f"compiled={r.get('compiled_rmeta')}/{r.get('crate_count')} "
                        f"skipped={r.get('skipped_downstream_via_early_cutoff')}"
                    )
                    return ms

                res["scenarios"]["root_private_edit"]["mantle (daemon rpc)"] = measure_repeats(m_root_priv, repeats)
                reset_baseline()
                m_build()

                cli_root_c = [1100]
                cli_root_val = [cold_val]

                def m_cli_root_priv() -> float:
                    cli_root_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, cli_root_c[0]))
                    ms = m_cli_build()
                    cli_root_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    return ms

                res["scenarios"]["root_private_edit"]["mantle (cli)"] = measure_repeats(m_cli_root_priv, repeats)
                reset_baseline()
                m_build()

                # 5b. Adversarial line-adding private edit (c0: +15 lines + helper above pub fn)
                la_c = [1]
                la_val = [cold_val]

                def m_line_adding() -> float:
                    la_c[0] += 1
                    c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                    ms, r = m_build()
                    bp = extract_mantle_bin(r, mantle_out, "app_bin") or m_bin
                    la_val[0] = verify_app_bin(bp, env)
                    res["notes"]["mantle_line_adding_cutoff"] = (
                        f"compiled={r.get('compiled_rmeta')}/{r.get('crate_count')} "
                        f"skipped={r.get('skipped_downstream_via_early_cutoff')}"
                    )
                    return ms

                res["scenarios"]["line_adding_private_edit"]["mantle (daemon rpc)"] = measure_repeats(
                    m_line_adding, repeats
                )
                reset_baseline()
                m_build()

                cli_la_c = [100]
                cli_la_val = [cold_val]

                def m_cli_line_adding() -> float:
                    cli_la_c[0] += 1
                    c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + cli_la_c[0], cli_la_c[0]))
                    ms = m_cli_build()
                    cli_la_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    return ms

                res["scenarios"]["line_adding_private_edit"]["mantle (cli)"] = measure_repeats(
                    m_cli_line_adding, repeats
                )
                reset_baseline()
                m_build()

                # 6. Root public API cascade (c0)
                pub_c = [1]
                pub_val = [cold_val]

                def m_root_pub() -> float:
                    pub_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                    ms, r = m_build()
                    bp = extract_mantle_bin(r, mantle_out, "app_bin") or m_bin
                    pub_val[0] = verify_app_bin(bp, env)
                    res["notes"]["mantle_pub_cascade"] = (
                        f"compiled={r.get('compiled_rmeta')}/{r.get('crate_count')}"
                    )
                    return ms

                res["scenarios"]["root_public_api_cascade"]["mantle (daemon rpc)"] = measure_repeats(m_root_pub, repeats)
                reset_baseline()
                m_build()

                cli_pub_c = [100]
                cli_pub_val = [cold_val]

                def m_cli_root_pub() -> float:
                    cli_pub_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, 1500 + cli_pub_c[0], api_version=cli_pub_c[0]))
                    ms = m_cli_build()
                    cli_pub_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    return ms

                res["scenarios"]["root_public_api_cascade"]["mantle (cli)"] = measure_repeats(m_cli_root_pub, repeats)
                reset_baseline()
                m_build()

                # 7. Branch switch ping-pong (A -> B public API -> restore A)
                restored_val = [0]

                def m_ping_pong() -> float:
                    # Switch to Branch B
                    c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                    _, rb = m_build()
                    bp_b = extract_mantle_bin(rb, mantle_out, "app_bin") or m_bin
                    val_b = verify_app_bin(bp_b, env)
                    assert val_b != cold_val, "Branch B should differ from Branch A"
                    # Measure switching BACK to Branch A
                    c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                    ms, ra = m_build()
                    bp_a = extract_mantle_bin(ra, mantle_out, "app_bin") or m_bin
                    restored_val[0] = verify_app_bin(bp_a, env)
                    assert restored_val[0] == cold_val, (
                        f"Mantle Branch A restore mismatch: {restored_val[0]} != {cold_val}"
                    )
                    return ms

                res["scenarios"]["branch_switch_ping_pong"]["mantle (daemon rpc)"] = measure_repeats(m_ping_pong, repeats)

                cli_restored_val = [0]

                def m_cli_ping_pong() -> float:
                    c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                    m_cli_build()
                    assert verify_app_bin(mantle_out / "app_bin", env) != cold_val
                    c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                    ms = m_cli_build()
                    cli_restored_val[0] = verify_app_bin(mantle_out / "app_bin", env)
                    assert cli_restored_val[0] == cold_val, (
                        f"Mantle (cli) Branch A restore mismatch: {cli_restored_val[0]} != {cold_val}"
                    )
                    return ms

                res["scenarios"]["branch_switch_ping_pong"]["mantle (cli)"] = measure_repeats(m_cli_ping_pong, repeats)

                # 7b. Compile error fail-fast (E0308 in c12)
                err_c = [0]
                err_ok = [True]

                def m_fail_fast() -> float:
                    err_c[0] += 1
                    c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                    ms, r = m_build(allow_error=True)
                    msg = json.dumps(r)
                    if r.get("status") != "error" or "E0308" not in msg:
                        err_ok[0] = False
                        raise RuntimeError(f"mantle (daemon rpc) compile_error_fail_fast did not report E0308: {msg[:500]}")
                    return ms

                res["scenarios"]["compile_error_fail_fast"]["mantle (daemon rpc)"] = measure_repeats(m_fail_fast, repeats)
                reset_baseline()
                m_build()

                cli_err_c = [100]
                cli_err_ok = [True]

                def m_cli_fail_fast() -> float:
                    cli_err_c[0] += 1
                    c12_rs.write_text(chain_lib_source_type_error(12, cli_err_c[0]))
                    m = m_cli_build_m(check=False)
                    if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                        cli_err_ok[0] = False
                        raise RuntimeError(
                            f"mantle (cli) compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}"
                        )
                    return m.wall_ms

                res["scenarios"]["compile_error_fail_fast"]["mantle (cli)"] = measure_repeats(m_cli_fail_fast, repeats)
                reset_baseline()
                m_build()

                record_verif(
                    "mantle (daemon rpc)",
                    cold_val,
                    leaf_val[0],
                    mid_val[0],
                    root_val[0],
                    la_val[0],
                    pub_val[0],
                    restored_val[0],
                    err_ok[0],
                )
                record_verif(
                    "mantle (cli)",
                    cold_val,
                    cli_leaf_val[0],
                    cli_mid_val[0],
                    cli_root_val[0],
                    cli_la_val[0],
                    cli_pub_val[0],
                    cli_restored_val[0],
                    cli_err_ok[0],
                )

                # 8. Daemon cold restart warm build (stop daemon, measure cold restart + first warm no-op build)
                def m_daemon_restart() -> float:
                    nonlocal mantled_proc
                    tracker.record_daemon_pid(mantled_proc.pid)
                    run_cmd_measured(
                        [mantle_bin, "daemon", "--socket", str(mantled_sock), "stop"],
                        ws,
                        env,
                        check=False,
                        tracker=tracker,
                    )
                    try:
                        mantled_proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        mantled_proc.kill()
                        mantled_proc.wait(timeout=5)
                    if mantled_sock.exists():
                        mantled_sock.unlink(missing_ok=True)
                    t0 = time.perf_counter()
                    mantled_proc = start_mantled()
                    _, r = m_build()
                    elapsed_ms = (time.perf_counter() - t0) * 1000.0
                    assert r.get("compiled_rmeta") == 0, f"expected 0 compiled after warm restart, got {r}"
                    return elapsed_ms

                res["scenarios"]["daemon_cold_restart_warm_build"]["mantle (daemon rpc)"] = measure_repeats(
                    m_daemon_restart, repeats
                )
                tracker.record_daemon_pid(mantled_proc.pid)
                res["resources"]["mantle (daemon rpc)"] = tracker.to_dict()
                res["resources"]["mantle (cli)"] = cli_tracker.to_dict()
            finally:
                run_cmd_measured(
                    [mantle_bin, "daemon", "--socket", str(mantled_sock), "stop"],
                    ws,
                    env,
                    check=False,
                )
                mantled_proc.terminate()
                try:
                    mantled_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    mantled_proc.kill()
            reset_baseline()

        # =====================================================================
        # 2. CARGO
        # =====================================================================
        cargo_bin = tools["cargo"]
        if cargo_bin:
            print("[gauntlet:chain] Benchmarking Cargo...", file=sys.stderr)
            tracker = ToolResourceStats()
            cargo_target = tmp / "cargo_target"
            cenv = env.copy()
            cenv["CARGO_TARGET_DIR"] = str(cargo_target)
            cargo_out = cargo_target / "debug" / "app_bin"

            def c_build_m(check: bool = True) -> RunMetrics:
                return run_cmd_measured(
                    [cargo_bin, "build", "--offline", "-q"], ws, cenv, check=check, tracker=tracker
                )

            def c_build() -> float:
                return c_build_m(check=True).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(cargo_target, ignore_errors=True)
                cold_samples.append(c_build())
            res["scenarios"]["cold_build"]["cargo"] = compute_stats(cold_samples)
            cold_val = verify_app_bin(cargo_out, cenv)

            res["scenarios"]["noop_incremental"]["cargo"] = measure_repeats(c_build, repeats)

            leaf_c = [4200]
            leaf_val = [cold_val]
            def c_leaf() -> float:
                leaf_c[0] += 1
                app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                ms = c_build()
                leaf_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["leaf_edit"]["cargo"] = measure_repeats(c_leaf, repeats)
            reset_baseline(); c_build()

            mid_c = [2000]
            mid_val = [cold_val]
            def c_mid() -> float:
                mid_c[0] += 1
                c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                ms = c_build()
                mid_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["mid_chain_private_edit"]["cargo"] = measure_repeats(c_mid, repeats)
            reset_baseline(); c_build()

            root_c = [1000]
            root_val = [cold_val]
            def c_root_priv() -> float:
                root_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, root_c[0]))
                ms = c_build()
                root_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["root_private_edit"]["cargo"] = measure_repeats(c_root_priv, repeats)
            reset_baseline(); c_build()

            la_c = [10]; la_val = [cold_val]
            def c_line_adding() -> float:
                la_c[0] += 1
                c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                ms = c_build()
                la_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["line_adding_private_edit"]["cargo"] = measure_repeats(c_line_adding, repeats)
            reset_baseline(); c_build()

            pub_c = [10]
            pub_val = [cold_val]
            def c_root_pub() -> float:
                pub_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                ms = c_build()
                pub_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["root_public_api_cascade"]["cargo"] = measure_repeats(c_root_pub, repeats)
            reset_baseline(); c_build()

            restored_val = [0]
            def c_ping_pong() -> float:
                c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                c_build()
                assert verify_app_bin(cargo_out, cenv) != cold_val
                c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                ms = c_build()
                restored_val[0] = verify_app_bin(cargo_out, cenv)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["cargo"] = measure_repeats(c_ping_pong, repeats)

            err_c = [10]
            def c_fail_fast() -> float:
                err_c[0] += 1
                c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                m = c_build_m(check=False)
                if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                    raise RuntimeError(f"cargo compile_error_fail_fast missing E0308 (rc={m.returncode}): {m.stderr[-400:]}")
                return m.wall_ms
            res["scenarios"]["compile_error_fail_fast"]["cargo"] = measure_repeats(c_fail_fast, repeats)
            reset_baseline(); c_build()

            record_verif("cargo", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
            res["resources"]["cargo"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 3. NINJA
        # =====================================================================
        ninja_bin = tools["ninja"]
        if ninja_bin:
            print("[gauntlet:chain] Benchmarking Ninja...", file=sys.stderr)
            tracker = ToolResourceStats()
            ninja_dir = ws / "_ninja_out"
            ninja_out = ninja_dir / "app_bin"

            def n_build_m(check: bool = True) -> RunMetrics:
                return run_cmd_measured([ninja_bin, "-j", nproc], ws, env, check=check, tracker=tracker)

            def n_build() -> float:
                return n_build_m(check=True).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(ninja_dir, ignore_errors=True)
                cold_samples.append(n_build())
            res["scenarios"]["cold_build"]["ninja"] = compute_stats(cold_samples)
            cold_val = verify_app_bin(ninja_out, env)

            res["scenarios"]["noop_incremental"]["ninja"] = measure_repeats(n_build, repeats)

            leaf_c = [4200]; leaf_val = [cold_val]
            def n_leaf() -> float:
                leaf_c[0] += 1
                app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                ms = n_build()
                leaf_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["leaf_edit"]["ninja"] = measure_repeats(n_leaf, repeats)
            reset_baseline(); n_build()

            mid_c = [2000]; mid_val = [cold_val]
            def n_mid() -> float:
                mid_c[0] += 1
                c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                ms = n_build()
                mid_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["mid_chain_private_edit"]["ninja"] = measure_repeats(n_mid, repeats)
            reset_baseline(); n_build()

            root_c = [1000]; root_val = [cold_val]
            def n_root_priv() -> float:
                root_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, root_c[0]))
                ms = n_build()
                root_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["root_private_edit"]["ninja"] = measure_repeats(n_root_priv, repeats)
            reset_baseline(); n_build()

            la_c = [20]; la_val = [cold_val]
            def n_line_adding() -> float:
                la_c[0] += 1
                c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                ms = n_build()
                la_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["line_adding_private_edit"]["ninja"] = measure_repeats(n_line_adding, repeats)
            reset_baseline(); n_build()

            pub_c = [20]; pub_val = [cold_val]
            def n_root_pub() -> float:
                pub_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                ms = n_build()
                pub_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["root_public_api_cascade"]["ninja"] = measure_repeats(n_root_pub, repeats)
            reset_baseline(); n_build()

            restored_val = [0]
            def n_ping_pong() -> float:
                c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                n_build()
                assert verify_app_bin(ninja_out, env) != cold_val
                c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                ms = n_build()
                restored_val[0] = verify_app_bin(ninja_out, env)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["ninja"] = measure_repeats(n_ping_pong, repeats)

            err_c = [20]
            def n_fail_fast() -> float:
                err_c[0] += 1
                c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                m = n_build_m(check=False)
                if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                    raise RuntimeError(f"ninja compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}")
                return m.wall_ms
            res["scenarios"]["compile_error_fail_fast"]["ninja"] = measure_repeats(n_fail_fast, repeats)
            reset_baseline(); n_build()

            record_verif("ninja", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
            res["resources"]["ninja"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 4. GNU MAKE
        # =====================================================================
        make_bin = tools["make"]
        if make_bin:
            print("[gauntlet:chain] Benchmarking GNU Make...", file=sys.stderr)
            tracker = ToolResourceStats()
            make_dir = ws / "_make_out"
            make_out = make_dir / "app_bin"

            def mk_build_m(check: bool = True) -> RunMetrics:
                return run_cmd_measured([make_bin, f"-j{nproc}"], ws, env, check=check, tracker=tracker)

            def mk_build() -> float:
                return mk_build_m(check=True).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(make_dir, ignore_errors=True)
                cold_samples.append(mk_build())
            res["scenarios"]["cold_build"]["make"] = compute_stats(cold_samples)
            cold_val = verify_app_bin(make_out, env)

            res["scenarios"]["noop_incremental"]["make"] = measure_repeats(mk_build, repeats)

            leaf_c = [4200]; leaf_val = [cold_val]
            def mk_leaf() -> float:
                leaf_c[0] += 1
                app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                ms = mk_build()
                leaf_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["leaf_edit"]["make"] = measure_repeats(mk_leaf, repeats)
            reset_baseline(); mk_build()

            mid_c = [2000]; mid_val = [cold_val]
            def mk_mid() -> float:
                mid_c[0] += 1
                c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                ms = mk_build()
                mid_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["mid_chain_private_edit"]["make"] = measure_repeats(mk_mid, repeats)
            reset_baseline(); mk_build()

            root_c = [1000]; root_val = [cold_val]
            def mk_root_priv() -> float:
                root_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, root_c[0]))
                ms = mk_build()
                root_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["root_private_edit"]["make"] = measure_repeats(mk_root_priv, repeats)
            reset_baseline(); mk_build()

            la_c = [30]; la_val = [cold_val]
            def mk_line_adding() -> float:
                la_c[0] += 1
                c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                ms = mk_build()
                la_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["line_adding_private_edit"]["make"] = measure_repeats(mk_line_adding, repeats)
            reset_baseline(); mk_build()

            pub_c = [30]; pub_val = [cold_val]
            def mk_root_pub() -> float:
                pub_c[0] += 1
                c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                ms = mk_build()
                pub_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["root_public_api_cascade"]["make"] = measure_repeats(mk_root_pub, repeats)
            reset_baseline(); mk_build()

            restored_val = [0]
            def mk_ping_pong() -> float:
                c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                mk_build()
                assert verify_app_bin(make_out, env) != cold_val
                c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                ms = mk_build()
                restored_val[0] = verify_app_bin(make_out, env)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["make"] = measure_repeats(mk_ping_pong, repeats)

            err_c = [30]
            def mk_fail_fast() -> float:
                err_c[0] += 1
                c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                m = mk_build_m(check=False)
                if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                    raise RuntimeError(f"make compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}")
                return m.wall_ms
            res["scenarios"]["compile_error_fail_fast"]["make"] = measure_repeats(mk_fail_fast, repeats)
            reset_baseline(); mk_build()

            record_verif("make", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
            res["resources"]["make"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 5. BUCK2
        # =====================================================================
        buck2_bin = tools["buck2"]
        if buck2_bin:
            print("[gauntlet:chain] Benchmarking Buck2...", file=sys.stderr)
            tracker = ToolResourceStats()
            buck_iso = f"gauntlet-chain-{os.getpid()}"
            b2 = [buck2_bin, "--isolation-dir", buck_iso]
            try:
                def b2_build() -> Tuple[float, Path]:
                    m = run_cmd_measured(
                        b2 + ["build", "//crates/app_bin:app_bin", "--show-full-simple-output"],
                        ws,
                        env,
                        tracker=tracker,
                    )
                    out_p = Path(m.stdout.strip().splitlines()[-1])
                    return m.wall_ms, out_p

                cold_samples = []
                b2_out = ws / "app_bin"
                for ci in range(cold_repeats):
                    if ci > 0:
                        run_cmd_measured(b2 + ["clean"], ws, env, check=False)
                    c_ms, b2_out = b2_build()
                    cold_samples.append(c_ms)
                tracker.record_daemon_pid(find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env))
                res["scenarios"]["cold_build"]["buck2"] = compute_stats(cold_samples)
                cold_val = verify_app_bin(b2_out, env)

                res["scenarios"]["noop_incremental"]["buck2"] = measure_repeats(
                    lambda: run_cmd_measured(b2 + ["build", "//crates/app_bin:app_bin"], ws, env, tracker=tracker).wall_ms,
                    repeats,
                )

                leaf_c = [4200]; leaf_val = [cold_val]
                def b2_leaf() -> float:
                    leaf_c[0] += 1
                    app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                    ms, bp = b2_build()
                    leaf_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["leaf_edit"]["buck2"] = measure_repeats(b2_leaf, repeats)
                reset_baseline(); b2_build()

                mid_c = [2000]; mid_val = [cold_val]
                def b2_mid() -> float:
                    mid_c[0] += 1
                    c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                    ms, bp = b2_build()
                    mid_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["mid_chain_private_edit"]["buck2"] = measure_repeats(b2_mid, repeats)
                reset_baseline(); b2_build()

                root_c = [1000]; root_val = [cold_val]
                def b2_root_priv() -> float:
                    root_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, root_c[0]))
                    ms, bp = b2_build()
                    root_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["root_private_edit"]["buck2"] = measure_repeats(b2_root_priv, repeats)
                reset_baseline(); b2_build()

                la_c = [40]; la_val = [cold_val]
                def b2_line_adding() -> float:
                    la_c[0] += 1
                    c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                    ms, bp = b2_build()
                    la_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["line_adding_private_edit"]["buck2"] = measure_repeats(b2_line_adding, repeats)
                reset_baseline(); b2_build()

                pub_c = [40]; pub_val = [cold_val]
                def b2_root_pub() -> float:
                    pub_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                    ms, bp = b2_build()
                    pub_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["root_public_api_cascade"]["buck2"] = measure_repeats(b2_root_pub, repeats)
                reset_baseline(); b2_build()

                restored_val = [0]
                def b2_ping_pong() -> float:
                    c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                    _, bpb = b2_build()
                    assert verify_app_bin(bpb, env) != cold_val
                    c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                    ms, bpa = b2_build()
                    restored_val[0] = verify_app_bin(bpa, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["buck2"] = measure_repeats(b2_ping_pong, repeats)

                err_c = [40]
                def b2_fail_fast() -> float:
                    err_c[0] += 1
                    c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                    m = run_cmd_measured(
                        b2 + ["build", "//crates/app_bin:app_bin"],
                        ws,
                        env,
                        check=False,
                        tracker=tracker,
                    )
                    if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                        raise RuntimeError(f"buck2 compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}")
                    return m.wall_ms
                res["scenarios"]["compile_error_fail_fast"]["buck2"] = measure_repeats(b2_fail_fast, repeats)
                reset_baseline(); b2_build()

                record_verif("buck2", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
                tracker.record_daemon_pid(find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env))

                # 8. Daemon cold restart warm build
                def b2_restart() -> float:
                    run_cmd_measured(b2 + ["kill"], ws, env, check=False)
                    ms = run_cmd_measured(b2 + ["build", "//crates/app_bin:app_bin"], ws, env, tracker=tracker).wall_ms
                    tracker.record_daemon_pid(find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env))
                    return ms

                res["scenarios"]["daemon_cold_restart_warm_build"]["buck2"] = measure_repeats(b2_restart, repeats)
                res["resources"]["buck2"] = tracker.to_dict()
            finally:
                run_cmd_measured(b2 + ["kill"], ws, env, check=False)
            reset_baseline()

        # =====================================================================
        # 6. BAZEL 7
        # =====================================================================
        bazel_bin = tools["bazel"]
        if bazel_bin:
            print("[gauntlet:chain] Benchmarking Bazel 7...", file=sys.stderr)
            tracker = ToolResourceStats()
            bazel_out_base = tmp / "bazel_out"
            bazel_disk_cache = tmp / "bazel_disk_cache"
            bazel_disk_cache.mkdir(parents=True, exist_ok=True)
            bz = [bazel_bin, f"--output_user_root={bazel_out_base}", "--nohome_rc"]
            bz_query_flags = ["--noenable_bzlmod", "--noshow_progress"]
            bz_flags = bz_query_flags + [
                f"--action_env=PATH={env.get('PATH', '')}",
                f"--disk_cache={bazel_disk_cache}",
            ]
            bazel_bin_out = ws / "bazel-bin" / "crates" / "app_bin" / "app_bin"
            try:
                def bz_build_m(check: bool = True) -> RunMetrics:
                    return run_cmd_measured(
                        bz + ["build"] + bz_flags + ["//crates/app_bin:app_bin"],
                        ws,
                        env,
                        check=check,
                        tracker=tracker,
                    )

                def bz_build() -> float:
                    return bz_build_m(check=True).wall_ms

                cold_samples = []
                for ci in range(cold_repeats):
                    if ci > 0:
                        run_cmd_measured(bz + ["clean"], ws, env, check=False)
                        shutil.rmtree(bazel_disk_cache, ignore_errors=True)
                        bazel_disk_cache.mkdir(parents=True, exist_ok=True)
                    cold_samples.append(bz_build())
                tracker.record_daemon_pid(find_bazel_daemon_pid(bz, ws, env))
                res["scenarios"]["cold_build"]["bazel"] = compute_stats(cold_samples)
                cold_val = verify_app_bin(bazel_bin_out, env)

                res["scenarios"]["noop_incremental"]["bazel"] = measure_repeats(bz_build, repeats)

                leaf_c = [4200]; leaf_val = [cold_val]
                def bz_leaf() -> float:
                    leaf_c[0] += 1
                    app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                    ms = bz_build()
                    leaf_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["leaf_edit"]["bazel"] = measure_repeats(bz_leaf, repeats)
                reset_baseline(); bz_build()

                mid_c = [2000]; mid_val = [cold_val]
                def bz_mid() -> float:
                    mid_c[0] += 1
                    c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                    ms = bz_build()
                    mid_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["mid_chain_private_edit"]["bazel"] = measure_repeats(bz_mid, repeats)
                reset_baseline(); bz_build()

                root_c = [1000]; root_val = [cold_val]
                def bz_root_priv() -> float:
                    root_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, root_c[0]))
                    ms = bz_build()
                    root_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["root_private_edit"]["bazel"] = measure_repeats(bz_root_priv, repeats)
                reset_baseline(); bz_build()

                la_c = [50]; la_val = [cold_val]
                def bz_line_adding() -> float:
                    la_c[0] += 1
                    c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                    ms = bz_build()
                    la_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["line_adding_private_edit"]["bazel"] = measure_repeats(bz_line_adding, repeats)
                reset_baseline(); bz_build()

                pub_c = [50]; pub_val = [cold_val]
                def bz_root_pub() -> float:
                    pub_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                    ms = bz_build()
                    pub_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["root_public_api_cascade"]["bazel"] = measure_repeats(bz_root_pub, repeats)
                reset_baseline(); bz_build()

                restored_val = [0]
                def bz_ping_pong() -> float:
                    c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                    bz_build()
                    assert verify_app_bin(bazel_bin_out, env) != cold_val
                    c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                    ms = bz_build()
                    restored_val[0] = verify_app_bin(bazel_bin_out, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["bazel"] = measure_repeats(bz_ping_pong, repeats)

                err_c = [50]
                def bz_fail_fast() -> float:
                    err_c[0] += 1
                    c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                    m = bz_build_m(check=False)
                    if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                        raise RuntimeError(f"bazel compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}")
                    return m.wall_ms
                res["scenarios"]["compile_error_fail_fast"]["bazel"] = measure_repeats(bz_fail_fast, repeats)
                reset_baseline(); bz_build()

                record_verif("bazel", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
                tracker.record_daemon_pid(find_bazel_daemon_pid(bz, ws, env))

                # 8. Daemon cold restart warm build
                def bz_restart() -> float:
                    run_cmd_measured(bz + ["shutdown"], ws, env, check=False)
                    ms = bz_build()
                    tracker.record_daemon_pid(find_bazel_daemon_pid(bz, ws, env))
                    return ms

                res["scenarios"]["daemon_cold_restart_warm_build"]["bazel"] = measure_repeats(bz_restart, repeats)
                res["resources"]["bazel"] = tracker.to_dict()
            finally:
                run_cmd_measured(bz + ["shutdown"], ws, env, check=False)
            reset_baseline()

        # =====================================================================
        # 7. NIX 2.36
        # =====================================================================
        nix_bin = tools["nix"]
        if nix_bin:
            print("[gauntlet:chain] Benchmarking Nix 2.36...", file=sys.stderr)
            tracker = ToolResourceStats()
            nix_local_store = tmp / "nix_local_store"
            nix_local_state = tmp / "nix_local_state"
            nix_local_log = tmp / "nix_local_log"
            nix_store_url = f"local?store={nix_local_store}&state={nix_local_state}&log={nix_local_log}"
            nix_base = [
                nix_bin,
                "--extra-experimental-features",
                "nix-command",
                "--store",
                nix_store_url,
                "--option",
                "builders",
                "",
                "--option",
                "sandbox",
                "false",
                "--option",
                "substitute",
                "false",
                "--option",
                "max-jobs",
                nproc,
            ]
            try:
                def nx_build_m(check: bool = True) -> RunMetrics:
                    return run_cmd_measured(
                        nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link", "--print-out-paths"],
                        ws,
                        env,
                        check=check,
                        tracker=tracker,
                    )

                def nx_build() -> Tuple[float, Path]:
                    m = nx_build_m(check=True)
                    out_s = m.stdout.strip().splitlines()[-1]
                    bp = resolve_nix_bin(out_s, [nix_local_store], "app_bin")
                    if bp is None:
                        raise RuntimeError(f"Could not resolve nix app_bin from {out_s}")
                    return m.wall_ms, bp

                cold_samples = []
                nx_out = ws / "app_bin"
                for ci in range(cold_repeats):
                    if ci > 0:
                        safe_rmtree_prep(nix_local_store)
                        shutil.rmtree(nix_local_store, ignore_errors=True)
                        shutil.rmtree(nix_local_state, ignore_errors=True)
                        shutil.rmtree(nix_local_log, ignore_errors=True)
                    c_ms, nx_out = nx_build()
                    cold_samples.append(c_ms)
                res["scenarios"]["cold_build"]["nix"] = compute_stats(cold_samples)
                cold_val = verify_app_bin(nx_out, env)

                res["scenarios"]["noop_incremental"]["nix"] = measure_repeats(lambda: nx_build()[0], repeats)

                leaf_c = [4200]; leaf_val = [cold_val]
                def nx_leaf() -> float:
                    leaf_c[0] += 1
                    app_rs.write_text(chain_bin_source(23, leaf_c[0]))
                    ms, bp = nx_build()
                    leaf_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["leaf_edit"]["nix"] = measure_repeats(nx_leaf, repeats)
                reset_baseline(); nx_build()

                mid_c = [2000]; mid_val = [cold_val]
                def nx_mid() -> float:
                    mid_c[0] += 1
                    c12_rs.write_text(chain_lib_source(12, mid_c[0]))
                    ms, bp = nx_build()
                    mid_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["mid_chain_private_edit"]["nix"] = measure_repeats(nx_mid, repeats)
                reset_baseline(); nx_build()

                root_c = [1000]; root_val = [cold_val]
                def nx_root_priv() -> float:
                    root_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, root_c[0]))
                    ms, bp = nx_build()
                    root_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["root_private_edit"]["nix"] = measure_repeats(nx_root_priv, repeats)
                reset_baseline(); nx_build()

                la_c = [60]; la_val = [cold_val]
                def nx_line_adding() -> float:
                    la_c[0] += 1
                    c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                    ms, bp = nx_build()
                    la_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["line_adding_private_edit"]["nix"] = measure_repeats(nx_line_adding, repeats)
                reset_baseline(); nx_build()

                pub_c = [60]; pub_val = [cold_val]
                def nx_root_pub() -> float:
                    pub_c[0] += 1
                    c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                    ms, bp = nx_build()
                    pub_val[0] = verify_app_bin(bp, env)
                    return ms
                res["scenarios"]["root_public_api_cascade"]["nix"] = measure_repeats(nx_root_pub, repeats)
                reset_baseline(); nx_build()

                restored_val = [0]
                def nx_ping_pong() -> float:
                    c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                    _, bpb = nx_build()
                    assert verify_app_bin(bpb, env) != cold_val
                    c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                    ms, bpa = nx_build()
                    restored_val[0] = verify_app_bin(bpa, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["nix"] = measure_repeats(nx_ping_pong, repeats)

                err_c = [60]
                def nx_fail_fast() -> float:
                    err_c[0] += 1
                    c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                    m = nx_build_m(check=False)
                    if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                        raise RuntimeError(f"nix compile_error_fail_fast missing E0308 (rc={m.returncode}): {(m.stderr + m.stdout)[-400:]}")
                    return m.wall_ms
                res["scenarios"]["compile_error_fail_fast"]["nix"] = measure_repeats(nx_fail_fast, repeats)
                reset_baseline(); nx_build()

                record_verif("nix", cold_val, leaf_val[0], mid_val[0], root_val[0], la_val[0], pub_val[0], restored_val[0], True)
                res["resources"]["nix"] = tracker.to_dict()
            finally:
                safe_rmtree_prep(nix_local_store)
            reset_baseline()

        # =====================================================================
        # 8. IETS 0.4.1 (live gRPC & Unix daemon builds)
        # =====================================================================
        iets_bin = tools["iets"]
        if iets_bin and mantle_bin:
            def run_iets_transport(label: str, mode: str) -> None:
                print(f"[gauntlet:chain] Benchmarking {label}...", file=sys.stderr)
                tracker = ToolResourceStats()
                state_dir = tmp / f"iets_{mode}_state"
                store_dir = tmp / f"iets_{mode}_store"
                host_store_dir = tmp / f"iets_{mode}_host_store"
                cache_dir = tmp / f"iets_{mode}_cache"
                store_dir.mkdir(parents=True, exist_ok=True)
                host_store_dir.mkdir(parents=True, exist_ok=True)

                if mode == "grpc":
                    port = find_free_tcp_port()
                    srv_cmd = [
                        mantle_bin,
                        "store",
                        "serve-grpc",
                        "--bind",
                        f"127.0.0.1:{port}",
                        "--state-dir",
                        str(state_dir),
                        "--store",
                        str(store_dir),
                        "--host-store",
                        str(host_store_dir),
                        "--nix-compat",
                        "--trusted",
                    ]
                    builder_url = f"grpc://127.0.0.1:{port}?insecure=true"
                else:
                    sock = tmp / f"mantle-nix-daemon-{mode}.sock"
                    srv_cmd = [
                        mantle_bin,
                        "store",
                        "serve-nix-daemon",
                        "--socket",
                        str(sock),
                        "--state-dir",
                        str(state_dir),
                        "--store",
                        str(store_dir),
                        "--host-store",
                        str(host_store_dir),
                        "--nix-compat",
                        "--trusted",
                    ]
                    builder_url = f"unix://{sock}"

                srv_proc = subprocess.Popen(srv_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
                try:
                    ready = (
                        wait_for_tcp_port("127.0.0.1", port, timeout_s=5.0)
                        if mode == "grpc"
                        else wait_for_unix_socket(sock, timeout_s=5.0)
                    )
                    if not ready:
                        res["notes"][label] = f"server did not become ready within 5s"
                        return

                    iets_cmd = [
                        iets_bin,
                        "build",
                        "--builder",
                        builder_url,
                        "--cache-dir",
                        str(cache_dir),
                        "-f",
                        "default.nix",
                        "-A",
                        "app_bin",
                    ]

                    def ibuild(check: bool = True) -> Tuple[RunMetrics, Optional[Path]]:
                        m = run_cmd_measured(iets_cmd, ws, env, check=check, tracker=tracker)
                        out_s = parse_iets_out_path(m.stdout, m.stderr)
                        bp = resolve_nix_bin(out_s, [store_dir, host_store_dir], "app_bin") if out_s else None
                        return m, bp

                    cold_m, bp_cold = ibuild(check=False)
                    if cold_m.returncode != 0:
                        lines = (cold_m.stderr.strip() or cold_m.stdout.strip()).splitlines()
                        res["notes"][label] = f"rc={cold_m.returncode}: {(lines[-1] if lines else '')[:200]}"
                        return

                    res["scenarios"]["cold_build"][label] = compute_stats([cold_m.wall_ms])
                    cold_val = verify_app_bin(bp_cold, env) if bp_cold else None

                    res["scenarios"]["noop_incremental"][label] = measure_repeats(
                        lambda: ibuild()[0].wall_ms, repeats
                    )

                    root_c = [1000]
                    root_val: List[Optional[int]] = [None]
                    def i_root_priv() -> float:
                        root_c[0] += 1
                        c0_rs.write_text(chain_lib_source(0, root_c[0]))
                        m, bp = ibuild()
                        if bp:
                            root_val[0] = verify_app_bin(bp, env)
                        return m.wall_ms
                    res["scenarios"]["root_private_edit"][label] = measure_repeats(i_root_priv, repeats)
                    reset_baseline(); ibuild()

                    la_c = [70]
                    la_val: List[Optional[int]] = [None]
                    def i_line_adding() -> float:
                        la_c[0] += 1
                        c0_rs.write_text(chain_lib_source_line_adding(0, 1200 + la_c[0], la_c[0]))
                        m, bp = ibuild()
                        if bp:
                            la_val[0] = verify_app_bin(bp, env)
                        return m.wall_ms
                    res["scenarios"]["line_adding_private_edit"][label] = measure_repeats(i_line_adding, repeats)
                    reset_baseline(); ibuild()

                    pub_c = [70]
                    pub_val: List[Optional[int]] = [None]
                    def i_root_pub() -> float:
                        pub_c[0] += 1
                        c0_rs.write_text(chain_lib_source(0, 1500 + pub_c[0], api_version=pub_c[0]))
                        m, bp = ibuild()
                        if bp:
                            pub_val[0] = verify_app_bin(bp, env)
                        return m.wall_ms
                    res["scenarios"]["root_public_api_cascade"][label] = measure_repeats(i_root_pub, repeats)
                    reset_baseline(); ibuild()

                    restored_val: List[Optional[int]] = [None]
                    def i_ping_pong() -> float:
                        c0_rs.write_text(chain_lib_source(0, 9001, api_version=901))
                        _, bpb = ibuild()
                        if bpb and cold_val is not None:
                            assert verify_app_bin(bpb, env) != cold_val
                        c0_rs.write_text(chain_lib_source(0, 1000, api_version=None))
                        m, bpa = ibuild()
                        if bpa:
                            restored_val[0] = verify_app_bin(bpa, env)
                        return m.wall_ms
                    res["scenarios"]["branch_switch_ping_pong"][label] = measure_repeats(i_ping_pong, repeats)

                    err_c = [70]
                    def i_fail_fast() -> float:
                        err_c[0] += 1
                        c12_rs.write_text(chain_lib_source_type_error(12, err_c[0]))
                        m, _ = ibuild(check=False)
                        if m.returncode == 0 or "E0308" not in (m.stderr + m.stdout):
                            raise RuntimeError(f"{label} compile_error_fail_fast missing E0308 (rc={m.returncode})")
                        return m.wall_ms
                    res["scenarios"]["compile_error_fail_fast"][label] = measure_repeats(i_fail_fast, repeats)
                    reset_baseline(); ibuild()

                    if cold_val is not None and root_val[0] is not None and pub_val[0] is not None and restored_val[0] is not None:
                        assert root_val[0] != cold_val
                        assert la_val[0] != cold_val
                        assert pub_val[0] != cold_val
                        assert restored_val[0] == cold_val
                        res["verified_binaries"][label] = {
                            "cold": cold_val,
                            "root_private_edit": root_val[0],
                            "line_adding_private_edit": la_val[0],
                            "root_public_api": pub_val[0],
                            "branch_a_restored": restored_val[0],
                            "compile_error_e0308": True,
                            "all_verified": True,
                        }
                    tracker.record_daemon_pid(srv_proc.pid)
                    res["resources"][label] = tracker.to_dict()
                    res["notes"][label] = f"live iets build over {mode} succeeded"
                except Exception as exc:
                    res["notes"][label] = f"error: {str(exc)[:200]}"
                finally:
                    srv_proc.terminate()
                    try:
                        srv_proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        srv_proc.kill()
                    safe_rmtree_prep(store_dir)
                    safe_rmtree_prep(host_store_dir)
                reset_baseline()

            run_iets_transport("iets (grpc)", "grpc")
            run_iets_transport("iets (unix)", "unix")

    return res


# =============================================================================
# Suite B Runner: Massive-Scale 250-Crate Multi-Binary Monorepo
# =============================================================================

def run_suite_scale250(
    tools: Dict[str, Optional[str]],
    repeats: int,
    nproc: str,
    cold_repeats: int = 3,
) -> Dict[str, Any]:
    crates, bin_names = build_scale250_spec()
    scenarios = [
        "cold_build",
        "noop_incremental",
        "touch_mtime_only",
        "root_private_edit",
        "leaf_bin_edit",
        "branch_switch_ping_pong",
        "rdeps_query",
        "cached_test_rerun",
    ]
    res: Dict[str, Any] = {
        "name": "scale250",
        "description": "Massive-Scale 250-Crate Multi-Binary Monorepo (crate_00 -> [48,48,48,50,50] -> app_0..app_4)",
        "crate_count": len(crates),
        "binary_count": len(bin_names),
        "repeats": repeats,
        "cold_repeats": cold_repeats,
        "scenarios": {s: {} for s in scenarios},
        "resources": {},
        "verified_binaries": {},
        "notes": {},
    }

    bin_deps_map: Dict[str, List[str]] = {name: deps for name, kind, deps in crates if kind == "bin"}

    def write_scale_sources(root: Path) -> None:
        crates_dir = root / "crates"
        for idx, (name, kind, deps) in enumerate(crates):
            cdir = crates_dir / name / "src"
            if name == "crate_00":
                (cdir / "lib.rs").write_text(scale_root_source(1000))
            elif kind == "lib":
                salt = ((idx + 1) * 0x2654_4357) & 0xFFFF_FFFF
                (cdir / "lib.rs").write_text(scale_mid_source(name, deps, salt))
            else:
                bidx = int(name.split("_")[1])
                (cdir / "main.rs").write_text(scale_bin_source(bidx, deps, 4200))

    with tempfile.TemporaryDirectory(prefix="mantle-gauntlet-scale250-") as tmp_str:
        tmp = Path(tmp_str)
        ws = tmp / "workspace"
        generate_workspace(ws, tools["rustc"], crates, bin_names, False, write_scale_sources)

        root_rs = ws / "crates" / "crate_00" / "src" / "lib.rs"
        app0_rs = ws / "crates" / "app_0" / "src" / "main.rs"
        env = os.environ.copy()
        env["RUSTC"] = tools["rustc"]

        def reset_baseline() -> None:
            root_rs.write_text(scale_root_source(1000, api_version=None))
            app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], 4200))

        def verify_all_bins(bin_paths: Dict[str, Path], run_env: Dict[str, str]) -> Dict[str, int]:
            return {b: verify_app_bin(bin_paths[b], run_env) for b in bin_names}

        def record_scale_verif(
            tool_name: str,
            cold_vals: Dict[str, int],
            root_priv_vals: Dict[str, int],
            leaf_val: int,
            restored_vals: Dict[str, int],
        ) -> None:
            for b in bin_names:
                assert root_priv_vals[b] != cold_vals[b], f"{tool_name}: {b} did not update on root_private_edit"
                assert restored_vals[b] == cold_vals[b], (
                    f"{tool_name}: {b} branch restore mismatch ({restored_vals[b]} != {cold_vals[b]})"
                )
            assert leaf_val != cold_vals["app_0"], f"{tool_name}: app_0 did not update on leaf_bin_edit"
            res["verified_binaries"][tool_name] = {
                "cold": cold_vals,
                "root_private_edit_all_changed": True,
                "leaf_app0_changed": True,
                "branch_a_all_restored": True,
            }

        res["notes"]["buck2_bazel_rules"] = (
            "Buck2 & Bazel run clean single-stage Starlark `rustc --emit=link` (direct argv, default parallel codegen, "
            "no shell wrapper or `ar rcs` handicap — fastest for `rustc 1.97.1` without Buck2 Prelude's custom linker pipeline); "
            "Bazel has `--disk_cache` enabled for local CAS branch-switch parity (wiped before each cold_build repeat)."
        )

        # =====================================================================
        # 1. MANTLE (`mantle (daemon rpc)` + `mantle (cli)`)
        # =====================================================================
        mantle_bin = tools["mantle"]
        if mantle_bin:
            print("[gauntlet:scale250] Benchmarking Mantle (daemon rpc + cli, 250 crates, 5 binaries)...", file=sys.stderr)
            tracker = ToolResourceStats()
            cli_tracker = ToolResourceStats()
            mantled_sock = tmp / "mantled.sock"
            mantle_state = tmp / "mantle_state"
            mantle_out = tmp / "mantle_out"
            mantle_state.mkdir(exist_ok=True)
            m_cli_cmd = [
                mantle_bin,
                "daemon",
                "--socket",
                str(mantled_sock),
                "build",
                "--workspace",
                str(ws),
                "--out",
                str(mantle_out),
                "--full-link",
            ]
            m_cli_bins = {b: mantle_out / b for b in bin_names}

            def start_scale_mantled() -> subprocess.Popen:
                p = subprocess.Popen(
                    [
                        mantle_bin,
                        "serve",
                        "daemon",
                        "--socket",
                        str(mantled_sock),
                        "--state-dir",
                        str(mantle_state),
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    env=env,
                )
                if not wait_for_unix_socket(mantled_sock, timeout_s=10.0):
                    raise RuntimeError("mantled failed to create socket within 10s")
                mantled_rpc(mantled_sock, {"op": "ping"})
                for wdir in (ws / "crates" / "crate_00" / "src", ws / "crates" / "app_0" / "src"):
                    mantled_rpc(mantled_sock, {"op": "watch_dir", "path": str(wdir)})
                return p

            def stop_scale_mantled(p: subprocess.Popen) -> None:
                run_cmd_measured(
                    [mantle_bin, "daemon", "--socket", str(mantled_sock), "stop"],
                    ws,
                    env,
                    check=False,
                )
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait(timeout=5)
                if mantled_sock.exists():
                    mantled_sock.unlink(missing_ok=True)

            mantled_proc = start_scale_mantled()
            try:
                def m_build() -> Tuple[float, Dict[str, Any]]:
                    ms, r = mantled_rpc(
                        mantled_sock,
                        {
                            "op": "build_workspace",
                            "workspace": str(ws),
                            "out_dir": str(mantle_out),
                            "full_link": True,
                        },
                    )
                    tracker.record_daemon_pid(mantled_proc.pid)
                    return ms, r

                def m_cli_build() -> float:
                    return run_cmd_measured(m_cli_cmd, ws, env, check=True, tracker=cli_tracker).wall_ms

                def m_bin_paths(r: Dict[str, Any]) -> Dict[str, Path]:
                    out: Dict[str, Path] = {}
                    for b in bin_names:
                        p = extract_mantle_bin(r, mantle_out, b)
                        if p is None:
                            raise RuntimeError(f"Mantle did not produce binary {b}: {r}")
                        out[b] = p
                    return out

                # 1. Cold build (multi-sample)
                cold_samples: List[float] = []
                cold_resp: Dict[str, Any] = {}
                for ci in range(cold_repeats):
                    if ci > 0:
                        stop_scale_mantled(mantled_proc)
                        shutil.rmtree(mantle_out, ignore_errors=True)
                        shutil.rmtree(mantle_state, ignore_errors=True)
                        mantle_state.mkdir(parents=True, exist_ok=True)
                        mantled_proc = start_scale_mantled()
                    c_ms, cold_resp = m_build()
                    cold_samples.append(c_ms)
                res["scenarios"]["cold_build"]["mantle (daemon rpc)"] = compute_stats(cold_samples)
                cold_vals = verify_all_bins(m_bin_paths(cold_resp), env)
                res["notes"]["mantle_cold"] = (
                    f"crates={cold_resp.get('crate_count')} compiled_rmeta={cold_resp.get('compiled_rmeta')}"
                )

                # 2. Noop incremental
                def m_noop() -> float:
                    ms, r = m_build()
                    assert r.get("compiled_rmeta") == 0, f"expected 0 compiled on noop, got {r}"
                    return ms
                res["scenarios"]["noop_incremental"]["mantle (daemon rpc)"] = measure_repeats(m_noop, repeats)
                res["scenarios"]["noop_incremental"]["mantle (cli)"] = measure_repeats(m_cli_build, repeats)

                # 3. Touch mtime only
                def m_touch() -> float:
                    os.utime(root_rs, None)
                    ms, r = m_build()
                    assert r.get("compiled_rmeta") == 0, f"expected 0 compiled on touch, got {r}"
                    return ms
                res["scenarios"]["touch_mtime_only"]["mantle (daemon rpc)"] = measure_repeats(m_touch, repeats)

                def m_cli_touch() -> float:
                    os.utime(root_rs, None)
                    return m_cli_build()
                res["scenarios"]["touch_mtime_only"]["mantle (cli)"] = measure_repeats(m_cli_touch, repeats)

                # 4. Root private edit
                rc = [1000]
                priv_vals: List[Dict[str, int]] = [cold_vals]
                def m_root_priv() -> float:
                    rc[0] += 1
                    root_rs.write_text(scale_root_source(rc[0]))
                    ms, r = m_build()
                    priv_vals[0] = verify_all_bins(m_bin_paths(r), env)
                    res["notes"]["mantle_early_cutoff"] = (
                        f"compiled={r.get('compiled_rmeta')}/{r.get('crate_count')} "
                        f"skipped={r.get('skipped_downstream_via_early_cutoff')}"
                    )
                    return ms
                res["scenarios"]["root_private_edit"]["mantle (daemon rpc)"] = measure_repeats(m_root_priv, repeats)
                reset_baseline(); m_build()

                cli_rc = [1100]
                cli_priv_vals: List[Dict[str, int]] = [cold_vals]
                def m_cli_root_priv() -> float:
                    cli_rc[0] += 1
                    root_rs.write_text(scale_root_source(cli_rc[0]))
                    ms = m_cli_build()
                    cli_priv_vals[0] = verify_all_bins(m_cli_bins, env)
                    return ms
                res["scenarios"]["root_private_edit"]["mantle (cli)"] = measure_repeats(m_cli_root_priv, repeats)
                reset_baseline(); m_build()

                # 5. Leaf bin edit (app_0)
                lc = [4200]
                leaf_val = [cold_vals["app_0"]]
                def m_leaf() -> float:
                    lc[0] += 1
                    app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                    ms, r = m_build()
                    leaf_val[0] = verify_app_bin(m_bin_paths(r)["app_0"], env)
                    return ms
                res["scenarios"]["leaf_bin_edit"]["mantle (daemon rpc)"] = measure_repeats(m_leaf, repeats)
                reset_baseline(); m_build()

                cli_lc = [4300]
                cli_leaf_val = [cold_vals["app_0"]]
                def m_cli_leaf() -> float:
                    cli_lc[0] += 1
                    app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], cli_lc[0]))
                    ms = m_cli_build()
                    cli_leaf_val[0] = verify_app_bin(m_cli_bins["app_0"], env)
                    return ms
                res["scenarios"]["leaf_bin_edit"]["mantle (cli)"] = measure_repeats(m_cli_leaf, repeats)
                reset_baseline(); m_build()

                # 6. Branch switch ping-pong
                restored_vals: List[Dict[str, int]] = [{}]
                def m_ping_pong() -> float:
                    root_rs.write_text(scale_root_source(9001, api_version=901))
                    _, rb = m_build()
                    vb = verify_all_bins(m_bin_paths(rb), env)
                    assert vb["app_0"] != cold_vals["app_0"]
                    root_rs.write_text(scale_root_source(1000, api_version=None))
                    ms, ra = m_build()
                    restored_vals[0] = verify_all_bins(m_bin_paths(ra), env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["mantle (daemon rpc)"] = measure_repeats(m_ping_pong, repeats)

                cli_restored_vals: List[Dict[str, int]] = [{}]
                def m_cli_ping_pong() -> float:
                    root_rs.write_text(scale_root_source(9001, api_version=901))
                    m_cli_build()
                    assert verify_app_bin(m_cli_bins["app_0"], env) != cold_vals["app_0"]
                    root_rs.write_text(scale_root_source(1000, api_version=None))
                    ms = m_cli_build()
                    cli_restored_vals[0] = verify_all_bins(m_cli_bins, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["mantle (cli)"] = measure_repeats(m_cli_ping_pong, repeats)

                record_scale_verif("mantle (daemon rpc)", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])
                record_scale_verif("mantle (cli)", cold_vals, cli_priv_vals[0], cli_leaf_val[0], cli_restored_vals[0])

                # 7. rdeps_query (daemon rpc & cli)
                q_expr = "rdeps(//..., //crates/crate_00:crate_00)"
                res["scenarios"]["rdeps_query"]["mantle (daemon rpc)"] = measure_repeats(
                    lambda: mantled_rpc(mantled_sock, {"op": "query", "workspace": str(ws), "expr": q_expr})[0],
                    repeats,
                )
                res["scenarios"]["rdeps_query"]["mantle (cli)"] = measure_repeats(
                    lambda: run_cmd_measured(
                        [mantle_bin, "query", q_expr, "--workspace", str(ws)], ws, env, tracker=cli_tracker
                    ).wall_ms,
                    repeats,
                )

                # 8. cached_test_rerun
                tcache = tmp / "mantle_tcache"
                treplay = tmp / "mantle_treplay"
                tcmd = [
                    mantle_bin,
                    "test-cached",
                    "--name",
                    "gauntlet-smoke",
                    "--cache-dir",
                    str(tcache),
                    "--replay-dir",
                    str(treplay),
                    "--",
                    "/bin/sh",
                    "-c",
                    "echo gauntlet_ok",
                ]
                run_cmd_measured(tcmd, ws, env, tracker=cli_tracker)
                res["scenarios"]["cached_test_rerun"]["mantle (cli)"] = measure_repeats(
                    lambda: run_cmd_measured(tcmd, ws, env, tracker=cli_tracker).wall_ms,
                    repeats,
                )

                tracker.record_daemon_pid(mantled_proc.pid)
                res["resources"]["mantle (daemon rpc)"] = tracker.to_dict()
                res["resources"]["mantle (cli)"] = cli_tracker.to_dict()
            finally:
                run_cmd_measured(
                    [mantle_bin, "daemon", "--socket", str(mantled_sock), "stop"],
                    ws,
                    env,
                    check=False,
                )
                mantled_proc.terminate()
                try:
                    mantled_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    mantled_proc.kill()
            reset_baseline()

        # =====================================================================
        # 2. CARGO
        # =====================================================================
        cargo_bin = tools["cargo"]
        if cargo_bin:
            print("[gauntlet:scale250] Benchmarking Cargo...", file=sys.stderr)
            tracker = ToolResourceStats()
            cargo_target = tmp / "cargo_target"
            cenv = env.copy()
            cenv["CARGO_TARGET_DIR"] = str(cargo_target)
            c_bins = {b: cargo_target / "debug" / b for b in bin_names}

            def c_build() -> float:
                return run_cmd_measured([cargo_bin, "build", "--offline", "-q"], ws, cenv, tracker=tracker).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(cargo_target, ignore_errors=True)
                cold_samples.append(c_build())
            res["scenarios"]["cold_build"]["cargo"] = compute_stats(cold_samples)
            cold_vals = verify_all_bins(c_bins, cenv)

            res["scenarios"]["noop_incremental"]["cargo"] = measure_repeats(c_build, repeats)

            def c_touch() -> float:
                os.utime(root_rs, None)
                return c_build()
            res["scenarios"]["touch_mtime_only"]["cargo"] = measure_repeats(c_touch, repeats)

            rc = [1000]; priv_vals = [cold_vals]
            def c_root_priv() -> float:
                rc[0] += 1
                root_rs.write_text(scale_root_source(rc[0]))
                ms = c_build()
                priv_vals[0] = verify_all_bins(c_bins, cenv)
                return ms
            res["scenarios"]["root_private_edit"]["cargo"] = measure_repeats(c_root_priv, repeats)
            reset_baseline(); c_build()

            lc = [4200]; leaf_val = [cold_vals["app_0"]]
            def c_leaf() -> float:
                lc[0] += 1
                app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                ms = c_build()
                leaf_val[0] = verify_app_bin(c_bins["app_0"], cenv)
                return ms
            res["scenarios"]["leaf_bin_edit"]["cargo"] = measure_repeats(c_leaf, repeats)
            reset_baseline(); c_build()

            restored_vals = [{}]
            def c_ping_pong() -> float:
                root_rs.write_text(scale_root_source(9001, api_version=901))
                c_build()
                assert verify_app_bin(c_bins["app_0"], cenv) != cold_vals["app_0"]
                root_rs.write_text(scale_root_source(1000, api_version=None))
                ms = c_build()
                restored_vals[0] = verify_all_bins(c_bins, cenv)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["cargo"] = measure_repeats(c_ping_pong, repeats)
            record_scale_verif("cargo", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])

            res["scenarios"]["rdeps_query"]["cargo (metadata)"] = measure_repeats(
                lambda: run_cmd_measured(
                    [cargo_bin, "metadata", "--no-deps", "--format-version=1"], ws, cenv, tracker=tracker
                ).wall_ms,
                repeats,
            )

            run_cmd_measured([cargo_bin, "test", "--offline", "-q"], ws, cenv, tracker=tracker)
            res["scenarios"]["cached_test_rerun"]["cargo"] = measure_repeats(
                lambda: run_cmd_measured([cargo_bin, "test", "--offline", "-q"], ws, cenv, tracker=tracker).wall_ms,
                repeats,
            )
            res["resources"]["cargo"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 3. NINJA
        # =====================================================================
        ninja_bin = tools["ninja"]
        if ninja_bin:
            print("[gauntlet:scale250] Benchmarking Ninja...", file=sys.stderr)
            tracker = ToolResourceStats()
            n_bins = {b: ws / "_ninja_out" / b for b in bin_names}

            def n_build() -> float:
                return run_cmd_measured([ninja_bin, "-j", nproc], ws, env, tracker=tracker).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(ws / "_ninja_out", ignore_errors=True)
                cold_samples.append(n_build())
            res["scenarios"]["cold_build"]["ninja"] = compute_stats(cold_samples)
            cold_vals = verify_all_bins(n_bins, env)

            res["scenarios"]["noop_incremental"]["ninja"] = measure_repeats(n_build, repeats)

            def n_touch() -> float:
                os.utime(root_rs, None)
                return n_build()
            res["scenarios"]["touch_mtime_only"]["ninja"] = measure_repeats(n_touch, repeats)

            rc = [1000]; priv_vals = [cold_vals]
            def n_root_priv() -> float:
                rc[0] += 1
                root_rs.write_text(scale_root_source(rc[0]))
                ms = n_build()
                priv_vals[0] = verify_all_bins(n_bins, env)
                return ms
            res["scenarios"]["root_private_edit"]["ninja"] = measure_repeats(n_root_priv, repeats)
            reset_baseline(); n_build()

            lc = [4200]; leaf_val = [cold_vals["app_0"]]
            def n_leaf() -> float:
                lc[0] += 1
                app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                ms = n_build()
                leaf_val[0] = verify_app_bin(n_bins["app_0"], env)
                return ms
            res["scenarios"]["leaf_bin_edit"]["ninja"] = measure_repeats(n_leaf, repeats)
            reset_baseline(); n_build()

            restored_vals = [{}]
            def n_ping_pong() -> float:
                root_rs.write_text(scale_root_source(9001, api_version=901))
                n_build()
                assert verify_app_bin(n_bins["app_0"], env) != cold_vals["app_0"]
                root_rs.write_text(scale_root_source(1000, api_version=None))
                ms = n_build()
                restored_vals[0] = verify_all_bins(n_bins, env)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["ninja"] = measure_repeats(n_ping_pong, repeats)
            record_scale_verif("ninja", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])
            res["resources"]["ninja"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 4. GNU MAKE
        # =====================================================================
        make_bin = tools["make"]
        if make_bin:
            print("[gauntlet:scale250] Benchmarking GNU Make...", file=sys.stderr)
            tracker = ToolResourceStats()
            mk_bins = {b: ws / "_make_out" / b for b in bin_names}

            def mk_build() -> float:
                return run_cmd_measured([make_bin, f"-j{nproc}"], ws, env, tracker=tracker).wall_ms

            cold_samples = []
            for ci in range(cold_repeats):
                if ci > 0:
                    shutil.rmtree(ws / "_make_out", ignore_errors=True)
                cold_samples.append(mk_build())
            res["scenarios"]["cold_build"]["make"] = compute_stats(cold_samples)
            cold_vals = verify_all_bins(mk_bins, env)

            res["scenarios"]["noop_incremental"]["make"] = measure_repeats(mk_build, repeats)

            def mk_touch() -> float:
                os.utime(root_rs, None)
                return mk_build()
            res["scenarios"]["touch_mtime_only"]["make"] = measure_repeats(mk_touch, repeats)

            rc = [1000]; priv_vals = [cold_vals]
            def mk_root_priv() -> float:
                rc[0] += 1
                root_rs.write_text(scale_root_source(rc[0]))
                ms = mk_build()
                priv_vals[0] = verify_all_bins(mk_bins, env)
                return ms
            res["scenarios"]["root_private_edit"]["make"] = measure_repeats(mk_root_priv, repeats)
            reset_baseline(); mk_build()

            lc = [4200]; leaf_val = [cold_vals["app_0"]]
            def mk_leaf() -> float:
                lc[0] += 1
                app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                ms = mk_build()
                leaf_val[0] = verify_app_bin(mk_bins["app_0"], env)
                return ms
            res["scenarios"]["leaf_bin_edit"]["make"] = measure_repeats(mk_leaf, repeats)
            reset_baseline(); mk_build()

            restored_vals = [{}]
            def mk_ping_pong() -> float:
                root_rs.write_text(scale_root_source(9001, api_version=901))
                mk_build()
                assert verify_app_bin(mk_bins["app_0"], env) != cold_vals["app_0"]
                root_rs.write_text(scale_root_source(1000, api_version=None))
                ms = mk_build()
                restored_vals[0] = verify_all_bins(mk_bins, env)
                return ms
            res["scenarios"]["branch_switch_ping_pong"]["make"] = measure_repeats(mk_ping_pong, repeats)
            record_scale_verif("make", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])
            res["resources"]["make"] = tracker.to_dict()
            reset_baseline()

        # =====================================================================
        # 5. BUCK2
        # =====================================================================
        buck2_bin = tools["buck2"]
        if buck2_bin:
            print("[gauntlet:scale250] Benchmarking Buck2...", file=sys.stderr)
            tracker = ToolResourceStats()
            buck_iso = f"gauntlet-scale250-{os.getpid()}"
            b2 = [buck2_bin, "--isolation-dir", buck_iso]
            b2_targets = [f"//crates/{b}:{b}" for b in bin_names]
            try:
                def b2_build_with_paths() -> Tuple[float, Dict[str, Path]]:
                    m = run_cmd_measured(
                        b2 + ["build"] + b2_targets + ["--show-full-output"],
                        ws,
                        env,
                        tracker=tracker,
                    )
                    paths: Dict[str, Path] = {}
                    for line in m.stdout.strip().splitlines():
                        parts = line.strip().split()
                        if len(parts) >= 2:
                            tgt, path_s = parts[0], parts[-1]
                            for b in bin_names:
                                if tgt.endswith(f":{b}"):
                                    paths[b] = Path(path_s)
                    if len(paths) != len(bin_names):
                        raise RuntimeError(f"Buck2 missing bin outputs: {paths}")
                    return m.wall_ms, paths

                def b2_build() -> float:
                    return run_cmd_measured(b2 + ["build"] + b2_targets, ws, env, tracker=tracker).wall_ms

                cold_samples = []
                b2_bins: Dict[str, Path] = {}
                for ci in range(cold_repeats):
                    if ci > 0:
                        run_cmd_measured(b2 + ["clean"], ws, env, check=False)
                    c_ms, b2_bins = b2_build_with_paths()
                    cold_samples.append(c_ms)
                tracker.record_daemon_pid(find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env))
                res["scenarios"]["cold_build"]["buck2"] = compute_stats(cold_samples)
                cold_vals = verify_all_bins(b2_bins, env)

                res["scenarios"]["noop_incremental"]["buck2"] = measure_repeats(b2_build, repeats)

                def b2_touch() -> float:
                    os.utime(root_rs, None)
                    return b2_build()
                res["scenarios"]["touch_mtime_only"]["buck2"] = measure_repeats(b2_touch, repeats)

                rc = [1000]; priv_vals = [cold_vals]
                def b2_root_priv() -> float:
                    rc[0] += 1
                    root_rs.write_text(scale_root_source(rc[0]))
                    ms, bp = b2_build_with_paths()
                    priv_vals[0] = verify_all_bins(bp, env)
                    return ms
                res["scenarios"]["root_private_edit"]["buck2"] = measure_repeats(b2_root_priv, repeats)
                reset_baseline(); b2_build()

                lc = [4200]; leaf_val = [cold_vals["app_0"]]
                def b2_leaf() -> float:
                    lc[0] += 1
                    app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                    ms, bp = b2_build_with_paths()
                    leaf_val[0] = verify_app_bin(bp["app_0"], env)
                    return ms
                res["scenarios"]["leaf_bin_edit"]["buck2"] = measure_repeats(b2_leaf, repeats)
                reset_baseline(); b2_build()

                restored_vals = [{}]
                def b2_ping_pong() -> float:
                    root_rs.write_text(scale_root_source(9001, api_version=901))
                    _, bpb = b2_build_with_paths()
                    assert verify_app_bin(bpb["app_0"], env) != cold_vals["app_0"]
                    root_rs.write_text(scale_root_source(1000, api_version=None))
                    ms, bpa = b2_build_with_paths()
                    restored_vals[0] = verify_all_bins(bpa, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["buck2"] = measure_repeats(b2_ping_pong, repeats)
                record_scale_verif("buck2", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])

                res["scenarios"]["rdeps_query"]["buck2"] = measure_repeats(
                    lambda: run_cmd_measured(
                        b2 + ["uquery", "rdeps(//crates/..., //crates/crate_00:crate_00)"],
                        ws,
                        env,
                        tracker=tracker,
                    ).wall_ms,
                    repeats,
                )
                tracker.record_daemon_pid(find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env))
                res["resources"]["buck2"] = tracker.to_dict()
            finally:
                run_cmd_measured(b2 + ["kill"], ws, env, check=False)
            reset_baseline()

        # =====================================================================
        # 6. BAZEL 7
        # =====================================================================
        bazel_bin = tools["bazel"]
        if bazel_bin:
            print("[gauntlet:scale250] Benchmarking Bazel 7...", file=sys.stderr)
            tracker = ToolResourceStats()
            bazel_out_base = tmp / "bazel_out"
            bazel_disk_cache = tmp / "bazel_disk_cache"
            bazel_disk_cache.mkdir(parents=True, exist_ok=True)
            bz = [bazel_bin, f"--output_user_root={bazel_out_base}", "--nohome_rc"]
            bz_query_flags = ["--noenable_bzlmod", "--noshow_progress"]
            bz_flags = bz_query_flags + [
                f"--action_env=PATH={env.get('PATH', '')}",
                f"--disk_cache={bazel_disk_cache}",
            ]
            bz_targets = [f"//crates/{b}:{b}" for b in bin_names]
            bz_bins = {b: ws / "bazel-bin" / "crates" / b / b for b in bin_names}
            try:
                def bz_build() -> float:
                    return run_cmd_measured(
                        bz + ["build"] + bz_flags + bz_targets,
                        ws,
                        env,
                        tracker=tracker,
                    ).wall_ms

                cold_samples = []
                for ci in range(cold_repeats):
                    if ci > 0:
                        run_cmd_measured(bz + ["clean"], ws, env, check=False)
                        shutil.rmtree(bazel_disk_cache, ignore_errors=True)
                        bazel_disk_cache.mkdir(parents=True, exist_ok=True)
                    cold_samples.append(bz_build())
                tracker.record_daemon_pid(find_bazel_daemon_pid(bz, ws, env))
                res["scenarios"]["cold_build"]["bazel"] = compute_stats(cold_samples)
                cold_vals = verify_all_bins(bz_bins, env)

                res["scenarios"]["noop_incremental"]["bazel"] = measure_repeats(bz_build, repeats)

                def bz_touch() -> float:
                    os.utime(root_rs, None)
                    return bz_build()
                res["scenarios"]["touch_mtime_only"]["bazel"] = measure_repeats(bz_touch, repeats)

                rc = [1000]; priv_vals = [cold_vals]
                def bz_root_priv() -> float:
                    rc[0] += 1
                    root_rs.write_text(scale_root_source(rc[0]))
                    ms = bz_build()
                    priv_vals[0] = verify_all_bins(bz_bins, env)
                    return ms
                res["scenarios"]["root_private_edit"]["bazel"] = measure_repeats(bz_root_priv, repeats)
                reset_baseline(); bz_build()

                lc = [4200]; leaf_val = [cold_vals["app_0"]]
                def bz_leaf() -> float:
                    lc[0] += 1
                    app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                    ms = bz_build()
                    leaf_val[0] = verify_app_bin(bz_bins["app_0"], env)
                    return ms
                res["scenarios"]["leaf_bin_edit"]["bazel"] = measure_repeats(bz_leaf, repeats)
                reset_baseline(); bz_build()

                restored_vals = [{}]
                def bz_ping_pong() -> float:
                    root_rs.write_text(scale_root_source(9001, api_version=901))
                    bz_build()
                    assert verify_app_bin(bz_bins["app_0"], env) != cold_vals["app_0"]
                    root_rs.write_text(scale_root_source(1000, api_version=None))
                    ms = bz_build()
                    restored_vals[0] = verify_all_bins(bz_bins, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["bazel"] = measure_repeats(bz_ping_pong, repeats)
                record_scale_verif("bazel", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])

                # Never pass --action_env to bazel query
                res["scenarios"]["rdeps_query"]["bazel"] = measure_repeats(
                    lambda: run_cmd_measured(
                        bz + ["query"] + bz_query_flags + ["rdeps(//crates/..., //crates/crate_00:crate_00)"],
                        ws,
                        env,
                        tracker=tracker,
                    ).wall_ms,
                    repeats,
                )

                run_cmd_measured(bz + ["test"] + bz_flags + ["//crates/app_0:smoke_test"], ws, env, tracker=tracker)
                res["scenarios"]["cached_test_rerun"]["bazel"] = measure_repeats(
                    lambda: run_cmd_measured(
                        bz + ["test"] + bz_flags + ["//crates/app_0:smoke_test"], ws, env, tracker=tracker
                    ).wall_ms,
                    repeats,
                )
                tracker.record_daemon_pid(find_bazel_daemon_pid(bz, ws, env))
                res["resources"]["bazel"] = tracker.to_dict()
            finally:
                run_cmd_measured(bz + ["shutdown"], ws, env, check=False)
            reset_baseline()

        # =====================================================================
        # 7. NIX 2.36
        # =====================================================================
        nix_bin = tools["nix"]
        nix_store_bin = tools["nix_store"]
        if nix_bin:
            print("[gauntlet:scale250] Benchmarking Nix 2.36 (250 derivations)...", file=sys.stderr)
            tracker = ToolResourceStats()
            nix_local_store = tmp / "nix_local_store"
            nix_local_state = tmp / "nix_local_state"
            nix_local_log = tmp / "nix_local_log"
            nix_store_url = f"local?store={nix_local_store}&state={nix_local_state}&log={nix_local_log}"
            nix_base = [
                nix_bin,
                "--extra-experimental-features",
                "nix-command",
                "--store",
                nix_store_url,
                "--option",
                "builders",
                "",
                "--option",
                "sandbox",
                "false",
                "--option",
                "substitute",
                "false",
                "--option",
                "max-jobs",
                nproc,
            ]
            try:
                def nx_build() -> Tuple[float, Dict[str, Path]]:
                    m = run_cmd_measured(
                        nix_base + ["build", "-f", "default.nix"] + bin_names + ["--no-link", "--print-out-paths"],
                        ws,
                        env,
                        tracker=tracker,
                    )
                    lines = [ln.strip() for ln in m.stdout.strip().splitlines() if ln.strip()]
                    out_paths: Dict[str, Path] = {}
                    for b, out_s in zip(bin_names, lines[-len(bin_names):]):
                        p = resolve_nix_bin(out_s, [nix_local_store], b)
                        if p is None:
                            raise RuntimeError(f"Could not resolve nix binary {b} from {out_s}")
                        out_paths[b] = p
                    return m.wall_ms, out_paths

                cold_samples = []
                nx_bins: Dict[str, Path] = {}
                for ci in range(cold_repeats):
                    if ci > 0:
                        safe_rmtree_prep(nix_local_store)
                        shutil.rmtree(nix_local_store, ignore_errors=True)
                        shutil.rmtree(nix_local_state, ignore_errors=True)
                        shutil.rmtree(nix_local_log, ignore_errors=True)
                    c_ms, nx_bins = nx_build()
                    cold_samples.append(c_ms)
                res["scenarios"]["cold_build"]["nix"] = compute_stats(cold_samples)
                cold_vals = verify_all_bins(nx_bins, env)

                res["scenarios"]["noop_incremental"]["nix"] = measure_repeats(lambda: nx_build()[0], repeats)

                def nx_touch() -> float:
                    os.utime(root_rs, None)
                    return nx_build()[0]
                res["scenarios"]["touch_mtime_only"]["nix"] = measure_repeats(nx_touch, repeats)

                rc = [1000]; priv_vals = [cold_vals]
                def nx_root_priv() -> float:
                    rc[0] += 1
                    root_rs.write_text(scale_root_source(rc[0]))
                    ms, bp = nx_build()
                    priv_vals[0] = verify_all_bins(bp, env)
                    return ms
                res["scenarios"]["root_private_edit"]["nix"] = measure_repeats(nx_root_priv, repeats)
                reset_baseline(); nx_build()

                lc = [4200]; leaf_val = [cold_vals["app_0"]]
                def nx_leaf() -> float:
                    lc[0] += 1
                    app0_rs.write_text(scale_bin_source(0, bin_deps_map["app_0"], lc[0]))
                    ms, bp = nx_build()
                    leaf_val[0] = verify_app_bin(bp["app_0"], env)
                    return ms
                res["scenarios"]["leaf_bin_edit"]["nix"] = measure_repeats(nx_leaf, repeats)
                reset_baseline(); nx_build()

                restored_vals = [{}]
                def nx_ping_pong() -> float:
                    root_rs.write_text(scale_root_source(9001, api_version=901))
                    _, bpb = nx_build()
                    assert verify_app_bin(bpb["app_0"], env) != cold_vals["app_0"]
                    root_rs.write_text(scale_root_source(1000, api_version=None))
                    ms, bpa = nx_build()
                    restored_vals[0] = verify_all_bins(bpa, env)
                    return ms
                res["scenarios"]["branch_switch_ping_pong"]["nix"] = measure_repeats(nx_ping_pong, repeats)
                record_scale_verif("nix", cold_vals, priv_vals[0], leaf_val[0], restored_vals[0])

                if nix_store_bin:
                    m_c0 = run_cmd_measured(
                        nix_base + ["build", "-f", "default.nix", "crate_00", "--no-link", "--print-out-paths"],
                        ws,
                        env,
                        tracker=tracker,
                    )
                    c0_out = m_c0.stdout.strip().splitlines()[-1]
                    res["scenarios"]["rdeps_query"]["nix (referrers)"] = measure_repeats(
                        lambda: run_cmd_measured(
                            [nix_store_bin, "--store", nix_store_url, "-q", "--referrers-closure", c0_out],
                            ws,
                            env,
                            tracker=tracker,
                        ).wall_ms,
                        repeats,
                    )

                run_cmd_measured(
                    nix_base + ["build", "-f", "default.nix", "smoke_test", "--no-link"],
                    ws,
                    env,
                    tracker=tracker,
                )
                res["scenarios"]["cached_test_rerun"]["nix"] = measure_repeats(
                    lambda: run_cmd_measured(
                        nix_base + ["build", "-f", "default.nix", "smoke_test", "--no-link"],
                        ws,
                        env,
                        tracker=tracker,
                    ).wall_ms,
                    repeats,
                )
                res["resources"]["nix"] = tracker.to_dict()
            finally:
                safe_rmtree_prep(nix_local_store)
            reset_baseline()

        # =====================================================================
        # 8. IETS 0.4.1 (eval-jobs on 250-crate Nix graph)
        # =====================================================================
        iets_bin = tools["iets"]
        if iets_bin:
            print("[gauntlet:scale250] Benchmarking iets 0.4.1 (eval-jobs)...", file=sys.stderr)
            tracker = ToolResourceStats()
            iets_cache = tmp / "iets_scale_cache"
            iets_jobs_cmd = [
                iets_bin,
                "eval-jobs",
                "--no-instantiate",
                "--cache-dir",
                str(iets_cache),
                "-f",
                "default.nix",
            ]
            warm_m = run_cmd_measured(iets_jobs_cmd, ws, env, check=False, tracker=tracker)
            if warm_m.returncode == 0:
                res["scenarios"]["rdeps_query"]["iets (eval-jobs)"] = measure_repeats(
                    lambda: run_cmd_measured(iets_jobs_cmd, ws, env, tracker=tracker).wall_ms,
                    repeats,
                )
                res["resources"]["iets (eval-jobs)"] = tracker.to_dict()
            else:
                res["notes"]["iets_eval_jobs"] = f"rc={warm_m.returncode}"

    return res


# =============================================================================
# Markdown Report Rendering
# =============================================================================

def render_suite_md(suite: Dict[str, Any]) -> List[str]:
    cold_rep = suite.get("cold_repeats", 1)
    lines = [
        f"## Suite: `{suite['name']}` — {suite['description']}",
        "",
        f"- **Crates**: `{suite['crate_count']}` | **Repeats**: `{suite['repeats']}` | **Cold Repeats**: `{cold_rep}`",
        "",
    ]

    scenario_titles = {
        "cold_build": "1. Cold Build",
        "noop_incremental": "2. No-Op Incremental Build",
        "touch_mtime_only": "3. Touch Only (mtime Changed, Content Identical)",
        "leaf_edit": "3. Leaf Edit (`app_bin/src/main.rs`)",
        "leaf_bin_edit": "5. Leaf Binary Edit (`app_0/src/main.rs`)",
        "mid_chain_private_edit": "4. Mid-Chain Private-Body Edit (`c12` — 11 Downstream Crates Cut Off)",
        "root_private_edit": "5. Root Private-Body Edit (Early Cutoff)",
        "line_adding_private_edit": "6. Adversarial Line-Adding Private Edit (`c0`: +15 Lines & Helper Above `pub fn`)",
        "root_public_api_cascade": "7. Root Public-API Cascade (Full 25-Crate Pipelined Rebuild)",
        "branch_switch_ping_pong": "8. Branch Switch Ping-Pong (Branch A -> Branch B Public API -> Restore Branch A)",
        "compile_error_fail_fast": "9. Compile Error Fail-Fast (`E0308` Type Mismatch in `c12`)",
        "daemon_cold_restart_warm_build": "10. Daemon Cold Restart -> First Warm No-Op Build",
        "rdeps_query": "7. Reverse-Dependency Query (`rdeps`)",
        "cached_test_rerun": "8. Cached Test Re-Run",
    }

    for sc_key, sc_data in suite["scenarios"].items():
        if not sc_data:
            continue
        title = scenario_titles.get(sc_key, sc_key)
        lines.append(f"### {title} (`{sc_key}`)")
        lines.append("")
        lines.append("| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev (ms) | vs Fastest |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        ordered = sorted(sc_data.items(), key=lambda kv: kv[1]["p50_ms"])
        best = ordered[0][1]["p50_ms"] if ordered else 1.0
        for tool, st in ordered:
            p50 = st["p50_ms"]
            ratio = p50 / best if best > 0 else 1.0
            tag = "**1.00x**" if p50 == best else f"{ratio:.2f}x"
            lines.append(
                f"| `{tool}` | {p50:.2f} | {st['p95_ms']:.2f} | {st['min_ms']:.2f} | "
                f"{st['max_ms']:.2f} | {st['stddev_ms']:.2f} | {tag} |"
            )
        lines.append("")

    if suite.get("resources"):
        lines.append("### Resource Telemetry (Peak RSS & Total CPU Time)")
        lines.append("")
        lines.append("| Build System | Peak RSS (MiB) | Total CPU (ms) | Daemon VmHWM (MiB) |")
        lines.append("|---|---:|---:|---:|")
        for tool, r in sorted(suite["resources"].items(), key=lambda kv: kv[1]["peak_rss_mib"]):
            d_rss = f"{r['daemon_vmhwm_mib']:.2f}" if "daemon_vmhwm_mib" in r else "—"
            lines.append(
                f"| `{tool}` | {r['peak_rss_mib']:.2f} | {r['total_cpu_ms']:.2f} | {d_rss} |"
            )
        lines.append("")

    if suite.get("verified_binaries"):
        lines.append("### Runnable Binary Verification (`arena_result=...`)")
        lines.append("")
        lines.append("| Build System | Verified? | Details |")
        lines.append("|---|---|---|")
        for tool, info in suite["verified_binaries"].items():
            ok = info.get("all_verified") or info.get("branch_a_all_restored")
            summary = (
                f"cold=`{info['cold']}` restored=`{info['branch_a_restored']}`"
                if "branch_a_restored" in info
                else f"5/5 binaries verified & restored"
            )
            lines.append(f"| `{tool}` | {'PASS' if ok else 'FAIL'} | {summary} |")
        lines.append("")

    if suite.get("notes"):
        lines.append("### Notes")
        for k, v in suite["notes"].items():
            lines.append(f"- **{k}**: `{v}`")
        lines.append("")

    return lines


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    lines = [
        "# Mantle Exhaustive Multi-Topology Rust Build System Gauntlet",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Suite**: `{meta['suite']}`",
        "",
        "## Methodology & Fairness Notes",
        "- **`mantle (cli)` vs `mantle (daemon rpc)`**: Both are reported side-by-side on all warm scenarios. "
        "`mantle (cli)` measures real `subprocess` `fork/exec` of `mantle daemon --socket ... build --workspace ... --out ... --full-link` "
        "(exact same `os.wait4` CLI measurement as `buck2`, `bazel`, `cargo`, `ninja`, `make`, `nix`), while `mantle (daemon rpc)` measures "
        "direct Unix-domain socket RPC to `mantled` (IDE/LSP/agent integration path).",
        "- **Buck2 & Bazel Starlark Rules**: Both Buck2 (`buck_rust.bzl`) and Bazel (`bazel_rust.bzl`) run clean, zero-handicap "
        "single-stage Starlark `rustc --emit=link` (direct `rustc` argv, full default parallel codegen units, no shell wrapper or `ar rcs` — "
        "fastest for `rustc 1.97.1` without Buck2 Prelude's custom `ar`/linker pipeline). Bazel has `--disk_cache` enabled for local CAS "
        "branch-switch parity and wiped cleanly before every `cold_build` repeat.",
        "",
        "## Tool Versions",
    ]
    for k, v in meta["tools"].items():
        lines.append(f"- **{k}**: `{v}`")
    lines.append("")

    for suite in results["suites"].values():
        lines.extend(render_suite_md(suite))

    return "\n".join(lines)


# =============================================================================
# CLI Entrypoint
# =============================================================================

def main() -> None:
    parser = argparse.ArgumentParser(
        description="Exhaustive Multi-Topology Rust Build System Gauntlet"
    )
    parser.add_argument(
        "--mantle-bin",
        default="/home/brittonr/.local/bin/mantle",
        help="Path to mantle binary (default: /home/brittonr/.local/bin/mantle)",
    )
    parser.add_argument(
        "--suite",
        choices=("chain", "scale250", "all"),
        default="all",
        help="Benchmark suite to run (default: all)",
    )
    parser.add_argument(
        "--repeats",
        type=int,
        default=None,
        help="Override repeat count (default: 5 for chain, 3 for scale250)",
    )
    parser.add_argument(
        "--cold-repeats",
        type=int,
        default=3,
        help="Number of cold-build samples per tool (default: 3)",
    )
    parser.add_argument("--json-out", type=Path, default=None, help="Path to write JSON telemetry")
    parser.add_argument("--md-out", type=Path, default=None, help="Path to write Markdown report")
    args = parser.parse_args()

    tools = discover_tools(args.mantle_bin)
    nproc = str(os.cpu_count() or 8)
    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": int(nproc),
            "suite": args.suite,
            "cold_repeats": args.cold_repeats,
            "tools": collect_tool_versions(tools),
        },
        "suites": {},
    }

    if args.suite in ("chain", "all"):
        chain_repeats = args.repeats if args.repeats is not None else 5
        results["suites"]["chain"] = run_suite_chain(tools, chain_repeats, nproc, args.cold_repeats)

    if args.suite in ("scale250", "all"):
        scale_repeats = args.repeats if args.repeats is not None else 3
        results["suites"]["scale250"] = run_suite_scale250(tools, scale_repeats, nproc, args.cold_repeats)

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
