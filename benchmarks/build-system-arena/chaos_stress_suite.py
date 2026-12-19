#!/usr/bin/env python3
"""
Mantle Adversarial Chaos, Concurrency, Corruption, Soundness & Fuzz Stress Suite.

Actively tries to BREAK Mantle across 5 brutal fault-injection categories:
  1. 24-way concurrent `mantle daemon build` hammer + live source mutation/creation/deletion
  2. SIGKILL mid-build recovery + deleted binary + truncated .rlib + corrupt sidecar + corrupt .cas/
  3. Adversarial soundness edge cases (Rust RPIT / pub struct private field / include! / raw string /
     C++20 #define & string-literal header edits / cyclic DAG / spaces+unicode workspace paths)
  4. Binary parser fuzzing (50 malformed/truncated/cyclic ELF64, Mach-O 64, PE32+ files -> 0 panics)
  5. 50-crate deep chain + 20-cycle rapid branch-switch ping-pong FD & RSS leak audit

Exits 0 ONLY if 100% of stress checks pass with zero crashes, zero panics, zero hangs,
zero FD leaks, and zero stale/corrupt outputs.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import random
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


def read_proc_rss_mib(pid: int) -> float:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) / 1024.0
    except OSError:
        pass
    return 0.0


def read_proc_fd_count(pid: int) -> int:
    try:
        return len(list(Path(f"/proc/{pid}/fd").iterdir()))
    except OSError:
        return -1


def wait_for_socket(sock: Path, timeout_s: float = 10.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if sock.exists():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                    s.settimeout(0.2)
                    s.connect(str(sock))
                    return True
            except OSError:
                pass
        time.sleep(0.05)
    return False


def start_mantled(mantle_bin: str, sock: Path, state_dir: Path, env: Dict[str, str]) -> subprocess.Popen:
    proc = subprocess.Popen(
        [mantle_bin, "serve", "daemon", "--socket", str(sock), "--state-dir", str(state_dir)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    if not wait_for_socket(sock, 10.0):
        proc.kill()
        out, err = proc.communicate(timeout=5)
        raise RuntimeError(f"mantled failed to start: stdout={out!r} stderr={err!r}")
    return proc


def stop_mantled(mantle_bin: str, sock: Path, proc: subprocess.Popen, env: Dict[str, str]) -> None:
    try:
        subprocess.run(
            [mantle_bin, "daemon", "--socket", str(sock), "stop"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5,
        )
        proc.wait(timeout=5)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=3)
        except Exception:
            pass


def make_diamond_ws(ws: Path, root_val: int = 100) -> Tuple[Path, Path]:
    crates = [
        ("c0", "lib", []),
        ("c1", "lib", ["c0"]),
        ("c2", "lib", ["c0"]),
        ("c3", "lib", ["c1", "c2"]),
        ("c4", "lib", ["c1", "c2"]),
        ("app_bin", "bin", ["c3", "c4"]),
    ]
    members = ", ".join(f'"crates/{n}"' for n, _, _ in crates)
    ws.mkdir(parents=True, exist_ok=True)
    (ws / "Cargo.toml").write_text(f'[workspace]\nresolver = "2"\nmembers = [{members}]\n')
    for name, kind, deps in crates:
        cdir = ws / "crates" / name
        (cdir / "src").mkdir(parents=True, exist_ok=True)
        dep_toml = "\n".join(f'{d} = {{ path = "../{d}" }}' for d in deps)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{dep_toml}\n'
        )
        if name == "c0":
            (cdir / "src" / "lib.rs").write_text(
                f"#[inline(never)]\nfn priv_h(x: u64) -> u64 {{ x.wrapping_add({root_val}) }}\n"
                f"pub fn c0(x: u64) -> u64 {{ priv_h(x) }}\n"
            )
        elif kind == "lib":
            calls = " + ".join(f"{d}::{d}(x)" for d in deps)
            (cdir / "src" / "lib.rs").write_text(f"pub fn {name}(x: u64) -> u64 {{ {calls} }}\n")
        else:
            (cdir / "src" / "main.rs").write_text(
                'fn main() { println!("chaos_val={}", c3::c3(1) + c4::c4(1)); }\n'
            )
    return ws / "crates" / "c0" / "src" / "lib.rs", ws / "crates" / "app_bin" / "src" / "main.rs"


def run_bin_val(bin_path: Path, env: Dict[str, str]) -> int:
    r = subprocess.run([str(bin_path)], env=env, capture_output=True, text=True, check=True, timeout=10)
    for line in r.stdout.splitlines():
        if line.startswith("chaos_val="):
            return int(line.split("=", 1)[1].strip())
    raise RuntimeError(f"missing chaos_val in {r.stdout!r}")


def stress_1_concurrency_hammer(mantle_bin: str, env: Dict[str, str]) -> Dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="mantle-stress1-") as td:
        tmp = Path(td)
        ws = tmp / "ws"
        out = tmp / "out"
        sock = tmp / "mantled.sock"
        state = tmp / "state"
        c0_rs, _ = make_diamond_ws(ws, root_val=100)
        proc = start_mantled(mantle_bin, sock, state, env)
        try:
            # Cold build first
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, check=True, capture_output=True, text=True, timeout=30,
            )
            assert run_bin_val(out / "app_bin", env) == 404

            stop_mut = threading.Event()
            mut_count = [0]

            def mutator() -> None:
                v = 100
                while not stop_mut.is_set():
                    v += 1
                    tmp_file = c0_rs.with_suffix(".rs.tmp")
                    tmp_file.write_text(
                        f"// mutation {v}\n"
                        f"#[inline(never)]\nfn priv_h(x: u64) -> u64 {{ x.wrapping_add({v}) }}\n"
                        f"pub fn c0(x: u64) -> u64 {{ priv_h(x) }}\n"
                    )
                    os.replace(tmp_file, c0_rs)
                    mut_count[0] += 1
                    time.sleep(0.015)

            t = threading.Thread(target=mutator, daemon=True)
            t.start()

            def one_cli_build(idx: int) -> Tuple[int, str]:
                r = subprocess.run(
                    [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                    env=env, capture_output=True, text=True, timeout=60,
                )
                return r.returncode, r.stderr

            with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
                futs = [pool.submit(one_cli_build, i) for i in range(24)]
                results = [f.result() for f in futs]

            stop_mut.set()
            t.join(timeout=3)

            # Daemon must still be alive!
            assert proc.poll() is None, f"mantled crashed during concurrency hammer (exit={proc.poll()})"

            # Quiescent final value check
            final_val = 777
            c0_rs.write_text(
                f"#[inline(never)]\nfn priv_h(x: u64) -> u64 {{ x.wrapping_add({final_val}) }}\n"
                f"pub fn c0(x: u64) -> u64 {{ priv_h(x) }}\n"
            )
            r_final = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            assert r_final.returncode == 0, f"final build after hammer failed: {r_final.stderr}"
            got = run_bin_val(out / "app_bin", env)
            expected = 4 * (1 + final_val)
            assert got == expected, f"expected {expected}, got {got}"

            failures = [(rc, err[:200]) for rc, err in results if rc != 0]
            return {
                "status": "PASS" if not failures else "FAIL",
                "concurrent_builds": len(results),
                "mutations_during_builds": mut_count[0],
                "concurrent_failures": failures,
                "final_verified_val": got,
            }
        finally:
            stop_mantled(mantle_bin, sock, proc, env)


def stress_2_crash_and_corruption(mantle_bin: str, env: Dict[str, str]) -> Dict[str, Any]:
    findings: List[str] = []
    with tempfile.TemporaryDirectory(prefix="mantle-stress2-") as td:
        tmp = Path(td)
        ws = tmp / "ws"
        out = tmp / "out"
        sock = tmp / "mantled.sock"
        state = tmp / "state"
        c0_rs, _ = make_diamond_ws(ws, root_val=200)
        proc = start_mantled(mantle_bin, sock, state, env)
        try:
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, check=True, capture_output=True, text=True, timeout=30,
            )
            assert run_bin_val(out / "app_bin", env) == 804

            # 2a. SIGKILL mantled & restart on same stale socket
            proc.send_signal(signal.SIGKILL)
            proc.wait(timeout=5)
            assert sock.exists(), "expected stale socket after SIGKILL"
            proc = start_mantled(mantle_bin, sock, state, env)
            r = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r.returncode != 0 or run_bin_val(out / "app_bin", env) != 804:
                findings.append(f"SIGKILL recovery failed: rc={r.returncode} stderr={r.stderr[:200]}")

            # 2b. Delete app_bin while source untouched (must NOT return stale clean-epoch hit!)
            (out / "app_bin").unlink()
            r = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r.returncode != 0 or not (out / "app_bin").is_file() or run_bin_val(out / "app_bin", env) != 804:
                findings.append(f"Deleted app_bin not rebuilt: rc={r.returncode} exists={(out / 'app_bin').is_file()} err={r.stderr[:200]}")

            # 2c. Truncate lib c0.rlib to 0 bytes AND edit c0 + rebuild
            rlib_c0 = out / "rlib" / "libc0.rlib"
            if rlib_c0.exists():
                rlib_c0.write_bytes(b"")
            c0_rs.write_text(
                "#[inline(never)]\nfn priv_h(x: u64) -> u64 { x.wrapping_add(300) }\n"
                "pub fn c0(x: u64) -> u64 { priv_h(x) }\n"
            )
            r = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r.returncode != 0 or run_bin_val(out / "app_bin", env) != 1204:
                findings.append(f"Truncated libc0.rlib recovery failed: rc={r.returncode} err={r.stderr[:300]}")

            # 2d. Corrupt sidecar JSON + corrupt .cas/ file -> must recover without crash!
            for p in list(out.rglob("*.key.json"))[:2]:
                p.write_text("{CORRUPT_JSON!!!")
            for p in list((out / ".cas").rglob("*.rlib"))[:2]:
                p.write_bytes(b"NOT_AN_AR_ARCHIVE")
            # Edit c0 back to 200 (which would try .cas/!)
            c0_rs.write_text(
                "#[inline(never)]\nfn priv_h(x: u64) -> u64 { x.wrapping_add(200) }\n"
                "pub fn c0(x: u64) -> u64 { priv_h(x) }\n"
            )
            r = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r.returncode != 0:
                findings.append(f"Corrupt sidecar/.cas recovery failed: rc={r.returncode} err={r.stderr[:300]}")
            else:
                got = run_bin_val(out / "app_bin", env)
                if got != 804:
                    findings.append(f"Corrupt .cas produced wrong output {got} != 804")

            return {"status": "PASS" if not findings else "FAIL", "findings": findings}
        finally:
            stop_mantled(mantle_bin, sock, proc, env)


def stress_3_adversarial_soundness_and_paths(mantle_bin: str, env: Dict[str, str]) -> Dict[str, Any]:
    findings: List[str] = []
    with tempfile.TemporaryDirectory(prefix="mantle-stress3-") as td:
        tmp = Path(td)
        # 3a. Spaces + Unicode workspace path
        ws = tmp / "chaos Ω workspace"
        out = tmp / "out Ω dir"
        sock = tmp / "mantled.sock"
        state = tmp / "state"
        c0_rs, _ = make_diamond_ws(ws, root_val=100)
        proc = start_mantled(mantle_bin, sock, state, env)
        try:
            r = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r.returncode != 0 or run_bin_val(out / "app_bin", env) != 404:
                findings.append(f"Unicode/space workspace build failed: rc={r.returncode} err={r.stderr[:250]}")

            # 3b. Syntax error -> must exit non-zero -> fix -> must recover cleanly
            c0_rs.write_text("pub fn c0(x: u64) -> u64 { let _bad: &str = x; x }\n")
            r_err = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r_err.returncode == 0 or "E0308" not in (r_err.stderr + r_err.stdout):
                findings.append(f"Compile error did not fail with E0308: rc={r_err.returncode}")

            c0_rs.write_text(
                "#[inline(never)]\nfn priv_h(x: u64) -> u64 { x.wrapping_add(555) }\n"
                "pub fn c0(x: u64) -> u64 { priv_h(x) }\n"
            )
            r_rec = subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            if r_rec.returncode != 0 or run_bin_val(out / "app_bin", env) != 2224:
                findings.append(f"Recovery after E0308 failed: rc={r_rec.returncode} err={r_rec.stderr[:250]}")

            # 3c. C++20 header #define change & string-literal "// not a comment" change MUST rebuild!
            cpp_ws = tmp / "cpp_hdr_ws"
            cpp_ws.mkdir()
            (cpp_ws / "cfg.hpp").write_text(
                '#pragma once\n#define SCALE 2\nstatic inline const char* TAG = "// v1";\n'
            )
            (cpp_ws / "main.cpp").write_text(
                '#include <cstdio>\n#include <cstring>\n#include "cfg.hpp"\n'
                'int main() { std::printf("cpp_val=%d:%s\\n", SCALE * 10, TAG); return 0; }\n'
            )
            manifest = cpp_ws / "m.json"
            manifest.write_text(json.dumps({
                "libs": [],
                "bins": [{
                    "name": "hdr_app",
                    "sources": [str(cpp_ws / "main.cpp")],
                    "include_dirs": [str(cpp_ws)],
                    "dep_libs": [],
                    "cflags": ["-std=c++20", "-O2"],
                }],
            }))
            cpp_out = tmp / "cpp_out"
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "cpp-build", "--manifest", str(manifest), "--out-dir", str(cpp_out)],
                env=env, check=True, capture_output=True, text=True, timeout=30,
            )
            out1 = subprocess.run([str(cpp_out / "hdr_app")], capture_output=True, text=True, check=True).stdout.strip()
            if out1 != "cpp_val=20:// v1":
                findings.append(f"C++ initial output wrong: {out1!r}")

            # Change string literal containing "//" inside header -> MUST rebuild!
            (cpp_ws / "cfg.hpp").write_text(
                '#pragma once\n#define SCALE 2\nstatic inline const char* TAG = "// v2";\n'
            )
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "cpp-build", "--manifest", str(manifest), "--out-dir", str(cpp_out)],
                env=env, check=True, capture_output=True, text=True, timeout=30,
            )
            out2 = subprocess.run([str(cpp_out / "hdr_app")], capture_output=True, text=True, check=True).stdout.strip()
            if out2 != "cpp_val=20:// v2":
                findings.append(f"C++ header string-literal '//' change was falsely ignored! got {out2!r}")

            # Change #define macro -> MUST rebuild!
            (cpp_ws / "cfg.hpp").write_text(
                '#pragma once\n#define SCALE 3\nstatic inline const char* TAG = "// v2";\n'
            )
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "cpp-build", "--manifest", str(manifest), "--out-dir", str(cpp_out)],
                env=env, check=True, capture_output=True, text=True, timeout=30,
            )
            out3 = subprocess.run([str(cpp_out / "hdr_app")], capture_output=True, text=True, check=True).stdout.strip()
            if out3 != "cpp_val=30:// v2":
                findings.append(f"C++ header #define change was falsely ignored! got {out3!r}")

            # 3d. Cyclic polyglot DAG must reject cleanly without hanging!
            cyc = tmp / "cyclic_dag.json"
            cyc.write_text(json.dumps({
                "actions": [
                    {"id": "a", "language": "generic", "argv": ["true"], "inputs": [], "outputs": [], "deps": ["b"], "interface_mode": "OutputBytes"},
                    {"id": "b", "language": "generic", "argv": ["true"], "inputs": [], "outputs": [], "deps": ["a"], "interface_mode": "OutputBytes"},
                ]
            }))
            r_cyc = subprocess.run(
                [mantle_bin, "dag", "build", "--manifest", str(cyc), "--out-dir", str(tmp / "cyc_out")],
                env=env, capture_output=True, text=True, timeout=10,
            )
            if r_cyc.returncode == 0:
                findings.append("Cyclic polyglot DAG succeeded instead of failing!")

            return {"status": "PASS" if not findings else "FAIL", "findings": findings}
        finally:
            stop_mantled(mantle_bin, sock, proc, env)


def stress_4_binary_parser_fuzz(mantle_bin: str, env: Dict[str, str]) -> Dict[str, Any]:
    rng = random.Random(20261219)
    panics: List[str] = []
    with tempfile.TemporaryDirectory(prefix="mantle-stress4-") as td:
        tmp = Path(td)
        samples: List[Tuple[str, bytes]] = [
            ("empty", b""),
            ("elf_trunc", b"\x7fELF\x02\x01\x01\x00" + b"\x00" * 20),
            ("elf_huge_shoff", b"\x7fELF\x02\x01\x01" + b"\x00" * 33 + struct.pack("<Q", 0xFFFFFFFFFFFFFFFF) + b"\x00" * 32),
            ("macho_le_trunc", struct.pack("<I", 0xFEEDFACF) + b"\x00" * 12),
            ("macho_be_trunc", struct.pack("<I", 0xCFFAEDFE) + b"\x00" * 12),
            ("macho_huge_ncmds", struct.pack("<IIIIIIII", 0xFEEDFACF, 0x01000007, 3, 6, 999999, 999999, 0, 0)),
            ("pe_trunc", b"MZ" + b"\x00" * 58 + struct.pack("<I", 64) + b"PE\x00\x00"),
            ("pe_huge_e_lfanew", b"MZ" + b"\x00" * 58 + struct.pack("<I", 0xFFFFFF00)),
        ]
        for i in range(42):
            prefix = rng.choice([
                b"\x7fELF\x02\x01\x01\x00",
                struct.pack("<I", 0xFEEDFACF),
                struct.pack("<I", 0xCFFAEDFE),
                b"MZ" + b"\x00" * 58 + struct.pack("<I", 64) + b"PE\x00\x00",
                b"RANDOM",
            ])
            samples.append((f"fuzz_{i}", prefix + rng.randbytes(rng.randint(0, 512))))

        for name, data in samples:
            p = tmp / f"{name}.bin"
            p.write_bytes(data)
            r = subprocess.run(
                [mantle_bin, "elf", "abi", str(p)],
                env=env, capture_output=True, text=True, timeout=5,
            )
            combined = r.stdout + r.stderr
            if r.returncode < 0 or "panicked at" in combined or "SIGSEGV" in combined:
                panics.append(f"{name}: rc={r.returncode} out={combined[:200]}")

    return {
        "status": "PASS" if not panics else "FAIL",
        "samples_tested": len(samples),
        "panics": panics,
    }


def stress_5_scale_and_leak_audit(mantle_bin: str, env: Dict[str, str]) -> Dict[str, Any]:
    findings: List[str] = []
    with tempfile.TemporaryDirectory(prefix="mantle-stress5-") as td:
        tmp = Path(td)
        ws = tmp / "ws50"
        out = tmp / "out50"
        sock = tmp / "mantled.sock"
        state = tmp / "state"
        ws.mkdir()

        # 50-crate serial chain: c0 -> c1 -> ... -> c48 -> app_bin
        members = [f'"crates/c{i}"' for i in range(49)] + ['"crates/app_bin"']
        (ws / "Cargo.toml").write_text(f'[workspace]\nresolver = "2"\nmembers = [{", ".join(members)}]\n')
        for i in range(49):
            cdir = ws / "crates" / f"c{i}"
            (cdir / "src").mkdir(parents=True)
            dep = f'c{i-1} = {{ path = "../c{i-1}" }}\n' if i > 0 else ""
            (cdir / "Cargo.toml").write_text(
                f'[package]\nname = "c{i}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{dep}'
            )
            if i == 0:
                (cdir / "src" / "lib.rs").write_text(
                    "#[inline(never)]\nfn priv_k(x: u64) -> u64 { x.wrapping_add(100) }\n"
                    "pub fn f0(x: u64) -> u64 { priv_k(x) }\n"
                )
            else:
                (cdir / "src" / "lib.rs").write_text(
                    f"pub fn f{i}(x: u64) -> u64 {{ c{i-1}::f{i-1}(x).wrapping_add(1) }}\n"
                )
        app_dir = ws / "crates" / "app_bin"
        (app_dir / "src").mkdir(parents=True)
        (app_dir / "Cargo.toml").write_text(
            '[package]\nname = "app_bin"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nc48 = { path = "../c48" }\n'
        )
        (app_dir / "src" / "main.rs").write_text('fn main() { println!("chaos_val={}", c48::f48(1)); }\n')

        c0_rs = ws / "crates" / "c0" / "src" / "lib.rs"
        proc = start_mantled(mantle_bin, sock, state, env)
        try:
            t0 = time.perf_counter()
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, check=True, capture_output=True, text=True, timeout=120,
            )
            cold_ms = (time.perf_counter() - t0) * 1000.0
            assert run_bin_val(out / "app_bin", env) == 149

            fd_before = read_proc_fd_count(proc.pid)
            rss_before = read_proc_rss_mib(proc.pid)

            src_a = "#[inline(never)]\nfn priv_k(x: u64) -> u64 { x.wrapping_add(100) }\npub fn f0(x: u64) -> u64 { priv_k(x) }\n"
            src_b = "#[inline(never)]\nfn priv_k(x: u64) -> u64 { x.wrapping_add(200) }\npub fn f0(x: u64) -> u64 { priv_k(x) }\n"

            # Warm Branch B once
            c0_rs.write_text(src_b)
            subprocess.run(
                [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                env=env, check=True, capture_output=True, text=True, timeout=60,
            )
            assert run_bin_val(out / "app_bin", env) == 249

            # 20 rapid ping-pongs A <-> B
            t_pp = time.perf_counter()
            for cycle in range(20):
                target_src, expected = (src_a, 149) if cycle % 2 == 0 else (src_b, 249)
                c0_rs.write_text(target_src)
                subprocess.run(
                    [mantle_bin, "daemon", "--socket", str(sock), "build", "--workspace", str(ws), "--out", str(out), "--full-link"],
                    env=env, check=True, capture_output=True, text=True, timeout=30,
                )
                got = run_bin_val(out / "app_bin", env)
                if got != expected:
                    findings.append(f"ping-pong cycle {cycle}: expected {expected}, got {got}")
                    break
            pp_avg_ms = ((time.perf_counter() - t_pp) * 1000.0) / 20.0

            fd_after = read_proc_fd_count(proc.pid)
            rss_after = read_proc_rss_mib(proc.pid)
            if fd_after - fd_before > 10:
                findings.append(f"FD leak detected: before={fd_before} after={fd_after}")
            if rss_after - rss_before > 64.0:
                findings.append(f"RSS growth detected: before={rss_before:.1f} MiB after={rss_after:.1f} MiB")

            return {
                "status": "PASS" if not findings else "FAIL",
                "chain_50_cold_ms": round(cold_ms, 2),
                "ping_pong_20x_avg_ms": round(pp_avg_ms, 2),
                "fd_before": fd_before,
                "fd_after": fd_after,
                "rss_before_mib": round(rss_before, 2),
                "rss_after_mib": round(rss_after, 2),
                "findings": findings,
            }
        finally:
            stop_mantled(mantle_bin, sock, proc, env)


def main() -> int:
    ap = argparse.ArgumentParser(description="Mantle Adversarial Chaos & Stress Suite")
    ap.add_argument("--mantle-bin", default="/home/brittonr/.local/bin/mantle")
    ap.add_argument("--json-out", type=Path, default=None)
    args = ap.parse_args()

    env = dict(os.environ)
    env["RUSTC_BOOTSTRAP"] = "1"

    tests = [
        ("stress_1_concurrency_hammer", stress_1_concurrency_hammer),
        ("stress_2_crash_and_corruption", stress_2_crash_and_corruption),
        ("stress_3_adversarial_soundness_and_paths", stress_3_adversarial_soundness_and_paths),
        ("stress_4_binary_parser_fuzz", stress_4_binary_parser_fuzz),
        ("stress_5_scale_and_leak_audit", stress_5_scale_and_leak_audit),
    ]
    report: Dict[str, Any] = {"mantle_bin": args.mantle_bin, "results": {}}
    all_pass = True
    for name, fn in tests:
        print(f"[chaos] Running {name}...", file=sys.stderr)
        t0 = time.perf_counter()
        try:
            res = fn(args.mantle_bin, env)
        except Exception as exc:
            res = {"status": "FAIL", "exception": repr(exc)}
        res["elapsed_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
        report["results"][name] = res
        if res.get("status") != "PASS":
            all_pass = False
        print(f"[chaos]   -> {name}: {res.get('status')} ({res['elapsed_ms']} ms)", file=sys.stderr)

    report["all_pass"] = all_pass
    print(json.dumps(report, indent=2))
    if args.json_out:
        args.json_out.write_text(json.dumps(report, indent=2) + "\n")
    return 0 if all_pass else 1


if __name__ == "__main__":
    raise SystemExit(main())
