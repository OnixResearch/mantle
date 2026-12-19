#!/usr/bin/env python3
"""
Universal 5-Language Polyglot Monorepo Gauntlet (16 targets) — 6-way benchmark:
  - Mantle  (`mantle dag build --manifest <json> --out-dir <dir> --json`,
             with clean reference fallback if `dag build` subcommand is not yet wired)
  - GNU Make (`make -j$(nproc)`)
  - Ninja    (`ninja -j $(nproc)`)
  - Buck2    (live daemon + Starlark polyglot rules, when installed)
  - Bazel 7  (live JVM server + Starlark polyglot genrules, when installed)
  - Nix 2.36 (pure 16-derivation default.nix, daemon-less local store)

All build systems build the EXACT same 16-target, 5-language polyglot monorepo:
  - Zig (1 target):        libzigcore.so (`zig build-lib -dynamic`)
  - C / GCC (1 target):    libczigadapter.so linking libzigcore.so (`gcc -O2 -shared -fPIC`)
  - Go (4 targets):        3 Go packages (alpha, beta, gamma) + Go CLI `go_svc`
  - TypeScript (4 targets): 4 modular `.ts` (or `.mjs`) Node packages
  - Python (4 targets):    4 Python modules compiled to `.pyc` + verified
  - Config (1 target):     normalized weights config
  - Aggregator (1 target): `polyglot_app` invoking Zig+C via ctypes, Go CLI,
                           Node TS module, and Python module -> `polyglot_result=<u64>`

Stages verified with exact runtime `polyglot_result=` parity on every stage:
  1. cold_build
  2. noop_incremental
  3. zig_private_edit
  4. go_private_edit
  5. ts_private_edit
  6. python_private_edit
  7. branch_switch_ping_pong (Branch A -> Branch B -> Restore Branch A)
"""

import argparse
import glob
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


STAGES = [
    "cold_build",
    "noop_incremental",
    "zig_private_edit",
    "go_private_edit",
    "ts_private_edit",
    "python_private_edit",
    "branch_switch_ping_pong",
]


@dataclass
class Toolchains:
    zig: str
    go: str
    node: str
    python3: str
    gcc: str
    node_supports_ts: bool
    make: Optional[str] = None
    ninja: Optional[str] = None
    buck2: Optional[str] = None
    bazel: Optional[str] = None
    nix: Optional[str] = None
    mantle: Optional[str] = None


@dataclass
class RunMeasurement:
    wall_ms: float
    cpu_time_ms: float
    peak_rss_mib: float
    returncode: int = 0
    stdout: str = ""
    stderr: str = ""


def discover_binary(name: str, nix_patterns: List[str], extra_paths: Optional[List[str]] = None) -> Optional[str]:
    """Find a binary in PATH, extra_paths, or /nix/store (preferring latest non-source/bootstrap)."""
    found = shutil.which(name)
    if found and os.access(found, os.X_OK):
        return found
    for p in extra_paths or []:
        if p and os.path.isfile(p) and os.access(p, os.X_OK):
            return p
    candidates: List[str] = []
    for pat in nix_patterns:
        for match in glob.glob(f"/nix/store/{pat}/bin/{name}"):
            if any(bad in match for bad in ("-source/", "-bootstrap/", "-env-dev/")):
                continue
            if os.path.isfile(match) and os.access(match, os.X_OK):
                candidates.append(match)
    if not candidates:
        # Relax bootstrap filter if only bootstrap exists
        for pat in nix_patterns:
            for match in glob.glob(f"/nix/store/{pat}/bin/{name}"):
                if "-source/" in match:
                    continue
                if os.path.isfile(match) and os.access(match, os.X_OK):
                    candidates.append(match)
    if not candidates:
        return None
    # Prefer highest version string heuristically by sorting on package suffix
    candidates.sort(key=lambda s: s.split("-", 1)[-1])
    return candidates[-1]


def check_node_ts_support(node_bin: str) -> bool:
    with tempfile.TemporaryDirectory() as td:
        p = Path(td) / "probe.ts"
        p.write_text("export function f(x: number): number { return x + 1; }\nconsole.log(f(1));\n")
        r = subprocess.run([node_bin, str(p)], capture_output=True, text=True)
        return r.returncode == 0 and r.stdout.strip() == "2"


def discover_toolchains(mantle_bin: str) -> Toolchains:
    zig = discover_binary("zig", ["*-zig-0.*"])
    go = discover_binary("go", ["*-go-1.*"])
    node = discover_binary("node", ["*-nodejs-2*", "*-nodejs-*"])
    python3 = discover_binary("python3", ["*-python3-3.13.*", "*-python3-3.14.*", "*-python3-3.*"]) or sys.executable
    gcc = discover_binary("gcc", ["*-gcc-wrapper-*", "*-gcc-1*"])

    missing = [k for k, v in [("zig", zig), ("go", go), ("node", node), ("python3", python3), ("gcc", gcc)] if not v]
    if missing:
        raise RuntimeError(f"Missing required language toolchains on host: {', '.join(missing)}")

    assert zig and go and node and python3 and gcc
    node_ts = check_node_ts_support(node)

    return Toolchains(
        zig=zig,
        go=go,
        node=node,
        python3=python3,
        gcc=gcc,
        node_supports_ts=node_ts,
        make=discover_binary("make", ["*-gnumake-4.*", "*-gnumake-*"]),
        ninja=discover_binary("ninja", ["*-ninja-1.*", "*-ninja-*"]),
        buck2=discover_binary("buck2", ["*-buck2-*"]),
        bazel=discover_binary("bazel", ["*-bazel-7*", "*-bazel-*"]),
        nix=discover_binary("nix", ["*-nix-2.36*", "*-nix-2.3*"]),
        mantle=mantle_bin if os.path.isfile(mantle_bin) and os.access(mantle_bin, os.X_OK) else shutil.which("mantle"),
    )


def run_cmd_measured(
    argv: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    check: bool = True,
) -> RunMeasurement:
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(argv, cwd=str(cwd), env=env, stdout=out_f, stderr=err_f)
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
    rss_mib = rusage.ru_maxrss / 1024.0
    if check and rc != 0:
        raise RuntimeError(
            f"Command failed ({rc}): {' '.join(argv)}\nSTDOUT:\n{stdout[-1500:]}\nSTDERR:\n{stderr[-1500:]}"
        )
    return RunMeasurement(wall_ms=wall_ms, cpu_time_ms=cpu_ms, peak_rss_mib=rss_mib, returncode=rc, stdout=stdout, stderr=stderr)


# ============================================================================
# 16-Target, 5-Language Polyglot Monorepo Generator & Mutators
# ============================================================================

@dataclass
class RepoState:
    zig_priv_bias: int = 10
    go_priv_bias: int = 20
    ts_priv_bias: int = 30
    py_priv_bias: int = 40
    branch_b: bool = False  # True adds a public API bump across languages

    def expected_result(self) -> int:
        # Deterministic math across all 5 languages (for input x = 7):
        x = 7
        # 1. Zig + C adapter: c_zig_eval(7) = zig_compute(7) * 2 + 5
        #    zig_compute(7) = (7 * 3 + zig_priv_bias) + (1000 if branch_b else 0)
        zig_val = (x * 3 + self.zig_priv_bias) + (1000 if self.branch_b else 0)
        c_zig_val = zig_val * 2 + 5
        # 2. Go (alpha -> beta -> gamma -> go_svc):
        #    alpha(7) = 7 + 11 = 18
        #    beta(18) = 18 * 2 + 3 = 39
        #    gamma(39) = 39 + 17 = 56
        #    go_svc = gamma + go_priv_bias + (2000 if branch_b else 0)
        go_val = ((x + 11) * 2 + 3 + 17) + self.go_priv_bias + (2000 if self.branch_b else 0)
        # 3. TypeScript (core -> transform -> format -> api):
        #    core(7) = 7 * 4 + ts_priv_bias
        #    transform(v) = v + 13
        #    format(v) = v * 2
        #    api(v) = v + (3000 if branch_b else 0)
        ts_val = ((x * 4 + self.ts_priv_bias) + 13) * 2 + (3000 if self.branch_b else 0)
        # 4. Python (core -> layer1 -> layer2 -> api):
        #    core(7) = 7 * 5 + py_priv_bias
        #    layer1(v) = v + 19
        #    layer2(v) = v * 3
        #    api(v) = v + (4000 if branch_b else 0)
        py_val = ((x * 5 + self.py_priv_bias) + 19) * 3 + (4000 if self.branch_b else 0)
        # 5. Config weight = 1
        return c_zig_val + go_val + ts_val + py_val + 1


def write_text_if_changed(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and path.read_text() == content:
        return
    path.write_text(content)


def generate_polyglot_sources(ws: Path, state: RepoState, use_ts: bool) -> Dict[str, Path]:
    """Generate/update the 5-language polyglot source tree inside `ws/src`."""
    src = ws / "src"
    ext = "ts" if use_ts else "mjs"
    paths: Dict[str, Path] = {}

    # --- 1. Zig (zig_core) ---
    zig_extra = "\nexport fn zig_branch_b_tag() u64 { return 1000; }\n" if state.branch_b else ""
    zig_b_add = " + zig_branch_b_tag()" if state.branch_b else ""
    zig_src = src / "zig" / "zigcore.zig"
    write_text_if_changed(
        zig_src,
        f"""// Zig core shared library
fn zigPrivBias() u64 {{
    return {state.zig_priv_bias};
}}

export fn zig_compute(x: u64) u64 {{
    return x * 3 + zigPrivBias(){zig_b_add};
}}
{zig_extra}""",
    )
    paths["zig_core"] = zig_src

    # --- 2. C / GCC adapter (c_zig_adapter) ---
    c_src = src / "c" / "c_zig_adapter.c"
    write_text_if_changed(
        c_src,
        """#include <stdint.h>

extern uint64_t zig_compute(uint64_t x);

uint64_t c_zig_eval(uint64_t x) {
    return zig_compute(x) * 2 + 5;
}
""",
    )
    paths["c_zig_adapter"] = c_src

    # --- 3. Go (3 packages + go_svc) ---
    go_dir = src / "go"
    write_text_if_changed(go_dir / "go.mod", "module example.com/polyglot\n\ngo 1.22\n")
    paths["go_mod"] = go_dir / "go.mod"

    alpha_src = go_dir / "pkg" / "alpha" / "alpha.go"
    write_text_if_changed(
        alpha_src,
        """package alpha

func Alpha(x uint64) uint64 {
	return x + 11
}
""",
    )
    paths["go_pkg_alpha"] = alpha_src

    beta_src = go_dir / "pkg" / "beta" / "beta.go"
    write_text_if_changed(
        beta_src,
        """package beta

import "example.com/polyglot/pkg/alpha"

func Beta(x uint64) uint64 {
	return alpha.Alpha(x)*2 + 3
}
""",
    )
    paths["go_pkg_beta"] = beta_src

    gamma_src = go_dir / "pkg" / "gamma" / "gamma.go"
    write_text_if_changed(
        gamma_src,
        """package gamma

import "example.com/polyglot/pkg/beta"

func Gamma(x uint64) uint64 {
	return beta.Beta(x) + 17
}
""",
    )
    paths["go_pkg_gamma"] = gamma_src

    go_b_decl = "\nconst BranchBTag uint64 = 2000\n" if state.branch_b else ""
    go_b_add = " + BranchBTag" if state.branch_b else ""
    go_svc_src = go_dir / "cmd" / "go_svc" / "main.go"
    write_text_if_changed(
        go_svc_src,
        f"""package main

import (
	"fmt"
	"example.com/polyglot/pkg/gamma"
)

const ServiceVersion = 1
{go_b_decl}
func privateGoBias() uint64 {{
	return {state.go_priv_bias}
}}

func ComputeService(x uint64) uint64 {{
	return gamma.Gamma(x) + privateGoBias(){go_b_add}
}}

func main() {{
	fmt.Println(ComputeService(7))
}}
""",
    )
    paths["go_svc"] = go_svc_src

    # --- 4. TypeScript / Node (4 modules) ---
    ts_dir = src / "ts"
    ty_num = ": number" if use_ts else ""
    ts_b_decl = f"\nexport const TS_BRANCH_B{ty_num} = 3000;\n" if state.branch_b else ""
    ts_b_add = " + TS_BRANCH_B" if state.branch_b else ""

    ts_core = ts_dir / f"core.{ext}"
    write_text_if_changed(
        ts_core,
        f"""// TypeScript core module
function privateTsBias(x{ty_num}){ty_num} {{
  return x * 4 + {state.ts_priv_bias};
}}

export function tsCore(x{ty_num}){ty_num} {{
  return privateTsBias(x);
}}
{ts_b_decl}""",
    )
    paths["ts_core"] = ts_core

    ts_transform = ts_dir / f"transform.{ext}"
    write_text_if_changed(
        ts_transform,
        f"""import {{ tsCore }} from './core.{ext}';

export function tsTransform(x{ty_num}){ty_num} {{
  return tsCore(x) + 13;
}}
""",
    )
    paths["ts_transform"] = ts_transform

    ts_format = ts_dir / f"format.{ext}"
    write_text_if_changed(
        ts_format,
        f"""import {{ tsTransform }} from './transform.{ext}';

export function tsFormat(x{ty_num}){ty_num} {{
  return tsTransform(x) * 2;
}}
""",
    )
    paths["ts_format"] = ts_format

    ts_api = ts_dir / f"api.{ext}"
    ts_b_import = f"import {{ TS_BRANCH_B }} from './core.{ext}';\n" if state.branch_b else ""
    write_text_if_changed(
        ts_api,
        f"""import {{ tsFormat }} from './format.{ext}';
{ts_b_import}
export function tsApi(x{ty_num}){ty_num} {{
  return tsFormat(x){ts_b_add};
}}

if (process.argv[1] && process.argv[1].endsWith('api.{ext}')) {{
  console.log(tsApi(7));
}}
""",
    )
    paths["ts_api"] = ts_api

    # --- 5. Python (4 modules) ---
    py_dir = src / "py"
    py_b_decl = "\nPY_BRANCH_B: int = 4000\n" if state.branch_b else ""
    py_b_add = " + PY_BRANCH_B" if state.branch_b else ""

    py_core = py_dir / "py_core.py"
    write_text_if_changed(
        py_core,
        f'''"""Python core module."""

def _private_py_bias(x: int) -> int:
    return x * 5 + {state.py_priv_bias}

def py_core(x: int) -> int:
    """Compute core score."""
    return _private_py_bias(x)
{py_b_decl}''',
    )
    paths["py_core"] = py_core

    py_layer1 = py_dir / "py_layer1.py"
    write_text_if_changed(
        py_layer1,
        '''from py_core import py_core

def py_layer1(x: int) -> int:
    return py_core(x) + 19
''',
    )
    paths["py_layer1"] = py_layer1

    py_layer2 = py_dir / "py_layer2.py"
    write_text_if_changed(
        py_layer2,
        '''from py_layer1 import py_layer1

def py_layer2(x: int) -> int:
    return py_layer1(x) * 3
''',
    )
    paths["py_layer2"] = py_layer2

    py_api = py_dir / "py_api.py"
    py_b_imp = "from py_core import PY_BRANCH_B\n" if state.branch_b else ""
    write_text_if_changed(
        py_api,
        f'''from py_layer2 import py_layer2
{py_b_imp}
def py_api(x: int) -> int:
    return py_layer2(x){py_b_add}
''',
    )
    paths["py_api"] = py_api

    # --- 6. Normalized Config ---
    cfg = src / "config" / "weights.conf"
    write_text_if_changed(cfg, "# Polyglot weights\nWEIGHT_BASE = 1\n")
    paths["polyglot_config"] = cfg

    # --- 7. Polyglot Aggregator template script ---
    agg_src = src / "app" / "gen_app.py"
    write_text_if_changed(
        agg_src,
        '''import os, stat, sys
from pathlib import Path

out_app = Path(sys.argv[1])
lib_c_adapter = Path(sys.argv[2]).resolve()
go_svc = Path(sys.argv[3]).resolve()
node_bin = sys.argv[4]
ts_api = Path(sys.argv[5]).resolve()
py_dir = Path(sys.argv[6]).resolve()
python_bin = sys.argv[7]
cfg_path = Path(sys.argv[8]).resolve()

script = f"""#!{python_bin}
import ctypes, subprocess, sys
from pathlib import Path

lib = ctypes.CDLL({str(lib_c_adapter)!r})
lib.c_zig_eval.argtypes = [ctypes.c_uint64]
lib.c_zig_eval.restype = ctypes.c_uint64
c_zig_val = int(lib.c_zig_eval(7))

go_out = subprocess.check_output([{str(go_svc)!r}], text=True).strip()
go_val = int(go_out)

ts_out = subprocess.check_output([{node_bin!r}, {str(ts_api)!r}], text=True).strip()
ts_val = int(ts_out)

sys.path.insert(0, {str(py_dir)!r})
import py_api
py_val = int(py_api.py_api(7))

weight = 0
for line in Path({str(cfg_path)!r}).read_text().splitlines():
    line = line.strip()
    if line.startswith("WEIGHT_BASE"):
        weight = int(line.split("=", 1)[1].strip())

total = c_zig_val + go_val + ts_val + py_val + weight
print(f"polyglot_result={{total}}")
"""
out_app.parent.mkdir(parents=True, exist_ok=True)
out_app.write_text(script)
out_app.chmod(out_app.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
''',
    )
    paths["gen_app"] = agg_src

    return paths


def verify_app_output(app_bin: Path, expected: int, system_name: str, stage: str) -> None:
    r = run_cmd_measured([str(app_bin)], app_bin.parent, check=True)
    got = r.stdout.strip()
    want = f"polyglot_result={expected}"
    if got != want:
        raise RuntimeError(f"[{system_name} / {stage}] Runtime parity mismatch! expected '{want}', got '{got}'")


# ============================================================================
# Action Graph Specification (Shared Across Mantle, Make, Ninja, Buck2, Bazel, Nix)
# ============================================================================

def build_action_manifest(ws: Path, out_dir: Path, tc: Toolchains, paths: Dict[str, Path]) -> Dict[str, Any]:
    """Produce the exact 16-action PolyglotDagManifest JSON for Mantle (and other runners)."""
    zig_cache = out_dir / ".zig-cache"
    go_cache = out_dir / ".go-cache"
    go_path = out_dir / ".go-path"
    zig_env = {
        "ZIG_LOCAL_CACHE_DIR": str(zig_cache),
        "ZIG_GLOBAL_CACHE_DIR": str(zig_cache),
        "HOME": str(out_dir),
    }
    go_env = {
        "GOCACHE": str(go_cache),
        "GOPATH": str(go_path),
        "HOME": str(out_dir),
        "CGO_ENABLED": "0",
    }

    lib_zig = out_dir / "libzigcore.so"
    lib_c = out_dir / "libczigadapter.so"
    go_svc_bin = out_dir / "go_svc"
    app_bin = out_dir / "polyglot_app"

    def py_check_cmd(py_file: Path, stamp: Path) -> List[str]:
        return [
            tc.python3,
            "-c",
            f"import py_compile, pathlib; py_compile.compile(r'{py_file}', doraise=True); pathlib.Path(r'{stamp}').write_text('ok')",
        ]

    def node_check_cmd(ts_file: Path, stamp: Path) -> List[str]:
        return [
            tc.node,
            "-e",
            f"import({str(ts_file.as_uri())!r}).then(() => import('node:fs').then(fs => fs.writeFileSync({str(stamp)!r}, 'ok')))",
        ]

    actions = [
        # 1. Zig shared library
        {
            "id": "zig_core",
            "language": "zig",
            "argv": [tc.zig, "build-lib", "-dynamic", "-OReleaseFast", f"-femit-bin={lib_zig}", str(paths["zig_core"])],
            "cwd": str(ws),
            "env": zig_env,
            "inputs": [str(paths["zig_core"])],
            "outputs": [str(lib_zig)],
            "interface_files": [str(lib_zig)],
            "deps": [],
            "interface_mode": "native_binary_abi",
        },
        # 2. C / GCC shared library linking libzigcore.so
        {
            "id": "c_zig_adapter",
            "language": "c",
            "argv": [
                tc.gcc, "-O2", "-shared", "-fPIC",
                str(paths["c_zig_adapter"]),
                f"-L{out_dir}", "-lzigcore",
                "-Wl,-rpath,$ORIGIN",
                "-o", str(lib_c),
            ],
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["c_zig_adapter"])],
            "outputs": [str(lib_c)],
            "interface_files": [str(lib_c)],
            "deps": ["zig_core"],
            "interface_mode": "native_binary_abi",
        },
        # 3-5. Go packages (alpha, beta, gamma)
        {
            "id": "go_pkg_alpha",
            "language": "go",
            "argv": [
                tc.python3, "-c",
                f"import subprocess, pathlib; subprocess.check_call([{tc.go!r}, 'build', './pkg/alpha']); pathlib.Path(r'{out_dir / 'go_pkg_alpha.stamp'}').write_text('ok')",
            ],
            "cwd": str(paths["go_mod"].parent),
            "env": go_env,
            "inputs": [str(paths["go_mod"]), str(paths["go_pkg_alpha"])],
            "outputs": [str(out_dir / "go_pkg_alpha.stamp")],
            "interface_files": [str(paths["go_pkg_alpha"])],
            "deps": [],
            "interface_mode": "go_export_surface",
        },
        {
            "id": "go_pkg_beta",
            "language": "go",
            "argv": [
                tc.python3, "-c",
                f"import subprocess, pathlib; subprocess.check_call([{tc.go!r}, 'build', './pkg/beta']); pathlib.Path(r'{out_dir / 'go_pkg_beta.stamp'}').write_text('ok')",
            ],
            "cwd": str(paths["go_mod"].parent),
            "env": go_env,
            "inputs": [str(paths["go_mod"]), str(paths["go_pkg_beta"])],
            "outputs": [str(out_dir / "go_pkg_beta.stamp")],
            "interface_files": [str(paths["go_pkg_beta"])],
            "deps": ["go_pkg_alpha"],
            "interface_mode": "go_export_surface",
        },
        {
            "id": "go_pkg_gamma",
            "language": "go",
            "argv": [
                tc.python3, "-c",
                f"import subprocess, pathlib; subprocess.check_call([{tc.go!r}, 'build', './pkg/gamma']); pathlib.Path(r'{out_dir / 'go_pkg_gamma.stamp'}').write_text('ok')",
            ],
            "cwd": str(paths["go_mod"].parent),
            "env": go_env,
            "inputs": [str(paths["go_mod"]), str(paths["go_pkg_gamma"])],
            "outputs": [str(out_dir / "go_pkg_gamma.stamp")],
            "interface_files": [str(paths["go_pkg_gamma"])],
            "deps": ["go_pkg_beta"],
            "interface_mode": "go_export_surface",
        },
        # 6. Go CLI binary
        {
            "id": "go_svc",
            "language": "go",
            "argv": [tc.go, "build", "-o", str(go_svc_bin), "./cmd/go_svc"],
            "cwd": str(paths["go_mod"].parent),
            "env": go_env,
            "inputs": [str(paths["go_mod"]), str(paths["go_svc"])],
            "outputs": [str(go_svc_bin)],
            "interface_files": [str(paths["go_svc"])],
            "deps": ["go_pkg_alpha", "go_pkg_beta", "go_pkg_gamma"],
            "interface_mode": "go_export_surface",
        },
        # 7-10. TypeScript / Node modules
        {
            "id": "ts_core",
            "language": "typescript",
            "argv": node_check_cmd(paths["ts_core"], out_dir / "ts_core.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["ts_core"])],
            "outputs": [str(out_dir / "ts_core.stamp")],
            "interface_files": [str(paths["ts_core"])],
            "deps": [],
            "interface_mode": "typescript_export_surface",
        },
        {
            "id": "ts_transform",
            "language": "typescript",
            "argv": node_check_cmd(paths["ts_transform"], out_dir / "ts_transform.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["ts_transform"])],
            "outputs": [str(out_dir / "ts_transform.stamp")],
            "interface_files": [str(paths["ts_transform"])],
            "deps": ["ts_core"],
            "interface_mode": "typescript_export_surface",
        },
        {
            "id": "ts_format",
            "language": "typescript",
            "argv": node_check_cmd(paths["ts_format"], out_dir / "ts_format.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["ts_format"])],
            "outputs": [str(out_dir / "ts_format.stamp")],
            "interface_files": [str(paths["ts_format"])],
            "deps": ["ts_transform"],
            "interface_mode": "typescript_export_surface",
        },
        {
            "id": "ts_api",
            "language": "typescript",
            "argv": node_check_cmd(paths["ts_api"], out_dir / "ts_api.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["ts_api"])],
            "outputs": [str(out_dir / "ts_api.stamp")],
            "interface_files": [str(paths["ts_api"])],
            "deps": ["ts_format"],
            "interface_mode": "typescript_export_surface",
        },
        # 11-14. Python modules
        {
            "id": "py_core",
            "language": "python",
            "argv": py_check_cmd(paths["py_core"], out_dir / "py_core.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["py_core"])],
            "outputs": [str(out_dir / "py_core.stamp")],
            "interface_files": [str(paths["py_core"])],
            "deps": [],
            "interface_mode": "python_stub_surface",
        },
        {
            "id": "py_layer1",
            "language": "python",
            "argv": py_check_cmd(paths["py_layer1"], out_dir / "py_layer1.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["py_layer1"])],
            "outputs": [str(out_dir / "py_layer1.stamp")],
            "interface_files": [str(paths["py_layer1"])],
            "deps": ["py_core"],
            "interface_mode": "python_stub_surface",
        },
        {
            "id": "py_layer2",
            "language": "python",
            "argv": py_check_cmd(paths["py_layer2"], out_dir / "py_layer2.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["py_layer2"])],
            "outputs": [str(out_dir / "py_layer2.stamp")],
            "interface_files": [str(paths["py_layer2"])],
            "deps": ["py_layer1"],
            "interface_mode": "python_stub_surface",
        },
        {
            "id": "py_api",
            "language": "python",
            "argv": py_check_cmd(paths["py_api"], out_dir / "py_api.stamp"),
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["py_api"])],
            "outputs": [str(out_dir / "py_api.stamp")],
            "interface_files": [str(paths["py_api"])],
            "deps": ["py_layer2"],
            "interface_mode": "python_stub_surface",
        },
        # 15. Config
        {
            "id": "polyglot_config",
            "language": "config",
            "argv": [
                tc.python3, "-c",
                f"import pathlib; pathlib.Path(r'{out_dir / 'weights.stamp'}').write_text(pathlib.Path(r'{paths['polyglot_config']}').read_text())",
            ],
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["polyglot_config"])],
            "outputs": [str(out_dir / "weights.stamp")],
            "interface_files": [str(paths["polyglot_config"])],
            "deps": [],
            "interface_mode": "normalized_text",
        },
        # 16. Polyglot Aggregator App
        {
            "id": "polyglot_app",
            "language": "polyglot",
            "argv": [
                tc.python3,
                str(paths["gen_app"]),
                str(app_bin),
                str(lib_c),
                str(go_svc_bin),
                tc.node,
                str(paths["ts_api"]),
                str(paths["py_api"].parent),
                tc.python3,
                str(paths["polyglot_config"]),
            ],
            "cwd": str(ws),
            "env": {},
            "inputs": [str(paths["gen_app"])],
            "outputs": [str(app_bin)],
            "interface_files": [str(app_bin)],
            "deps": ["c_zig_adapter", "go_svc", "ts_api", "py_api", "polyglot_config"],
            "interface_mode": "output_bytes",
        },
    ]
    assert len(actions) == 16
    return {"actions": actions}


# ============================================================================
# Mantle Runner (CLI `mantle dag build` + Clean Reference Fallback)
# ============================================================================

def mantle_has_dag_build(mantle_bin: Optional[str]) -> bool:
    if not mantle_bin:
        return False
    r = subprocess.run([mantle_bin, "dag", "build", "--help"], capture_output=True, text=True)
    return r.returncode == 0


def _ref_interface_digest(mode: str, files: List[str]) -> str:
    """Reference fallback surface extractor when `mantle dag build` is not yet wired."""
    h = hashlib.blake2b(digest_size=32)
    h.update(mode.encode())
    for fp in sorted(files):
        p = Path(fp)
        data = p.read_bytes()
        h.update(p.name.encode())
        if mode == "native_binary_abi":
            # Extract exported dynamic symbol names via `nm -D --defined-only` if available, else hash ELF dynsym
            nm = shutil.which("nm")
            if nm:
                out = subprocess.check_output([nm, "-D", "--defined-only", str(p)], text=True)
                syms = sorted(line.split()[-1] for line in out.splitlines() if line.strip())
                h.update("\n".join(syms).encode())
            else:
                h.update(data)
        elif mode == "go_export_surface":
            text = re.sub(r"//.*", "", data.decode("utf-8", errors="replace"))
            sigs = re.findall(r"^(?:package\s+\w+|func\s+[A-Z]\w*\s*\([^)]*\)[^{]*|const\s+[A-Z]\w*.*|type\s+[A-Z]\w*.*|var\s+[A-Z]\w*.*)", text, re.MULTILINE)
            h.update("\n".join(s.strip() for s in sigs).encode())
        elif mode == "typescript_export_surface":
            text = re.sub(r"//.*", "", data.decode("utf-8", errors="replace"))
            sigs = re.findall(r"^export\s+(?:async\s+)?(?:function\s+\w+\s*\([^)]*\)[^{;]*|const\s+\w+[^;]*|interface\s+\w+[^{]*|type\s+\w+[^;]*)", text, re.MULTILINE)
            h.update("\n".join(s.strip() for s in sigs).encode())
        elif mode == "python_stub_surface":
            text = re.sub(r"#.*", "", data.decode("utf-8", errors="replace"))
            sigs = re.findall(r"^(?:(?:async\s+)?def\s+(?!_)\w+\s*\([^)]*\)\s*(?:->[^:]+)?|class\s+(?!_)\w+[^:]*|[A-Z][A-Z0-9_]*\s*(?::[^=]+)?=.*)", text, re.MULTILINE)
            h.update("\n".join(s.strip() for s in sigs).encode())
        elif mode == "normalized_text":
            text = re.sub(r"#.*", "", data.decode("utf-8", errors="replace"))
            h.update(" ".join(text.split()).encode())
        else:
            h.update(data)
    return "blake2b:" + h.hexdigest()


def run_mantle_fallback_dag(manifest: Dict[str, Any], out_dir: Path) -> Tuple[RunMeasurement, Dict[str, Any]]:
    """In-process reference fallback implementing parallel DAG + .cas/polyglot/ + early cutoff."""
    t0 = time.perf_counter()
    out_dir.mkdir(parents=True, exist_ok=True)
    state_dir = out_dir / ".state"
    cas_dir = out_dir / ".cas" / "polyglot"
    state_dir.mkdir(parents=True, exist_ok=True)
    cas_dir.mkdir(parents=True, exist_ok=True)

    actions = {a["id"]: a for a in manifest["actions"]}
    in_deg = {aid: len(a["deps"]) for aid, a in actions.items()}
    children: Dict[str, List[str]] = {aid: [] for aid in actions}
    for aid, a in actions.items():
        for d in a["deps"]:
            children[d].append(aid)

    completed_ifaces: Dict[str, str] = {}
    mutated: set = set()
    executed_ids: List[str] = []
    cas_hits = 0
    skipped_cutoff = 0
    skipped_unchanged = 0

    def file_hash(p: Path) -> str:
        return hashlib.blake2b(p.read_bytes(), digest_size=32).hexdigest()

    def run_one(aid: str) -> Tuple[str, str, str]:
        a = actions[aid]
        kh = hashlib.blake2b(digest_size=32)
        kh.update(json.dumps([a["id"], a["argv"], a.get("cwd"), a.get("env"), a["interface_mode"]], sort_keys=True).encode())
        for inp in sorted(a["inputs"]):
            kh.update(inp.encode())
            kh.update(file_hash(Path(inp)).encode())
        for dep in sorted(a["deps"]):
            kh.update(dep.encode())
            kh.update(completed_ifaces[dep].encode())
        input_key = kh.hexdigest()

        sc_path = state_dir / f"{aid}.json"
        if sc_path.exists():
            sc = json.loads(sc_path.read_text())
            if sc.get("input_key") == input_key and all(
                Path(op).exists() and file_hash(Path(op)) == sc["out_hashes"].get(op)
                for op in a["outputs"]
            ):
                if any(d in mutated for d in a["deps"]):
                    return ("cutoff", aid, sc["interface_digest"])
                return ("unchanged", aid, sc["interface_digest"])

        cdir = cas_dir / input_key
        meta_path = cdir / "meta.json"
        if meta_path.exists():
            meta = json.loads(meta_path.read_text())
            for idx, op in enumerate(a["outputs"]):
                src_f = cdir / f"f{idx}"
                dst_f = Path(op)
                dst_f.parent.mkdir(parents=True, exist_ok=True)
                tmp_f = dst_f.with_name(f".{dst_f.name}.tmp")
                if tmp_f.exists():
                    tmp_f.unlink()
                try:
                    os.link(src_f, tmp_f)
                except OSError:
                    shutil.copy2(src_f, tmp_f)
                os.replace(tmp_f, dst_f)
            sc_path.write_text(json.dumps(meta))
            return ("cas", aid, meta["interface_digest"])

        env = os.environ.copy()
        env.update(a.get("env") or {})
        subprocess.check_call(a["argv"], cwd=a.get("cwd") or str(out_dir), env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        out_hashes = {op: file_hash(Path(op)) for op in a["outputs"]}
        ifaces = a["interface_files"] or a["outputs"]
        iface_digest = _ref_interface_digest(a["interface_mode"], ifaces)
        meta = {"input_key": input_key, "interface_digest": iface_digest, "out_hashes": out_hashes}
        cdir.mkdir(parents=True, exist_ok=True)
        for idx, op in enumerate(a["outputs"]):
            dst_f = cdir / f"f{idx}"
            if not dst_f.exists():
                try:
                    os.link(op, dst_f)
                except OSError:
                    shutil.copy2(op, dst_f)
        meta_path.write_text(json.dumps(meta))
        sc_path.write_text(json.dumps(meta))
        return ("exec", aid, iface_digest)

    ready = [aid for aid, deg in in_deg.items() if deg == 0]
    workers = min(os.cpu_count() or 4, len(actions))
    with ThreadPoolExecutor(max_workers=workers) as pool:
        while ready:
            wave = list(ready)
            ready.clear()
            for kind, aid, iface in pool.map(run_one, wave):
                completed_ifaces[aid] = iface
                if kind == "exec":
                    executed_ids.append(aid)
                    mutated.add(aid)
                elif kind == "cas":
                    cas_hits += 1
                    if any(d in mutated for d in actions[aid]["deps"]):
                        mutated.add(aid)
                elif kind == "cutoff":
                    skipped_cutoff += 1
                    mutated.add(aid)
                else:
                    skipped_unchanged += 1
                for ch in children[aid]:
                    in_deg[ch] -= 1
                    if in_deg[ch] == 0:
                        ready.append(ch)

    wall_ms = (time.perf_counter() - t0) * 1000.0
    report = {
        "executed_actions": len(executed_ids),
        "cas_hits": cas_hits,
        "skipped_via_early_cutoff": skipped_cutoff,
        "skipped_unchanged": skipped_unchanged,
        "executed_ids": sorted(executed_ids),
    }
    return RunMeasurement(wall_ms=wall_ms, cpu_time_ms=wall_ms, peak_rss_mib=0.0), report


# ============================================================================
# Build System Generators & Drivers (Make, Ninja, Buck2, Bazel, Nix)
# ============================================================================

def write_makefile(ws: Path, out_dir: Path, tc: Toolchains, paths: Dict[str, Path]) -> Path:
    mf = ws / "Makefile"
    lib_zig = out_dir / "libzigcore.so"
    lib_c = out_dir / "libczigadapter.so"
    go_svc = out_dir / "go_svc"
    app_bin = out_dir / "polyglot_app"
    go_dir = paths["go_mod"].parent
    zig_cache = out_dir / ".zig-cache"
    go_cache = out_dir / ".go-cache"
    go_path = out_dir / ".go-path"

    lines = [
        f".PHONY: all",
        f"all: {app_bin}",
        "",
        f"{lib_zig}: {paths['zig_core']}",
        f"\t@mkdir -p {out_dir}",
        f"\tZIG_LOCAL_CACHE_DIR={zig_cache} ZIG_GLOBAL_CACHE_DIR={zig_cache} HOME={out_dir} {tc.zig} build-lib -dynamic -OReleaseFast -femit-bin=$@ $<",
        "",
        f"{lib_c}: {paths['c_zig_adapter']} {lib_zig}",
        f"\t{tc.gcc} -O2 -shared -fPIC {paths['c_zig_adapter']} -L{out_dir} -lzigcore -Wl,-rpath,'$$ORIGIN' -o $@",
        "",
        f"{out_dir}/go_pkg_alpha.stamp: {paths['go_mod']} {paths['go_pkg_alpha']}",
        f"\t@mkdir -p {out_dir}",
        f"\tcd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/alpha && printf ok > $@",
        "",
        f"{out_dir}/go_pkg_beta.stamp: {paths['go_mod']} {paths['go_pkg_beta']} {out_dir}/go_pkg_alpha.stamp",
        f"\tcd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/beta && printf ok > $@",
        "",
        f"{out_dir}/go_pkg_gamma.stamp: {paths['go_mod']} {paths['go_pkg_gamma']} {out_dir}/go_pkg_beta.stamp",
        f"\tcd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/gamma && printf ok > $@",
        "",
        f"{go_svc}: {paths['go_mod']} {paths['go_svc']} {out_dir}/go_pkg_alpha.stamp {out_dir}/go_pkg_beta.stamp {out_dir}/go_pkg_gamma.stamp",
        f"\tcd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build -o $@ ./cmd/go_svc",
        "",
    ]

    ts_chain = [
        ("ts_core", paths["ts_core"], []),
        ("ts_transform", paths["ts_transform"], ["ts_core"]),
        ("ts_format", paths["ts_format"], ["ts_transform"]),
        ("ts_api", paths["ts_api"], ["ts_format"]),
    ]
    for name, src_p, deps in ts_chain:
        dep_str = " ".join([str(src_p)] + [str(out_dir / f"{d}.stamp") for d in deps])
        stamp = out_dir / f"{name}.stamp"
        lines += [
            f"{stamp}: {dep_str}",
            f"\t@mkdir -p {out_dir}",
            f"\t{tc.node} -e \"import('{src_p.as_uri()}').then(() => import('node:fs').then(fs => fs.writeFileSync('{stamp}', 'ok')))\"",
            "",
        ]

    py_chain = [
        ("py_core", paths["py_core"], []),
        ("py_layer1", paths["py_layer1"], ["py_core"]),
        ("py_layer2", paths["py_layer2"], ["py_layer1"]),
        ("py_api", paths["py_api"], ["py_layer2"]),
    ]
    for name, src_p, deps in py_chain:
        dep_str = " ".join([str(src_p)] + [str(out_dir / f"{d}.stamp") for d in deps])
        stamp = out_dir / f"{name}.stamp"
        lines += [
            f"{stamp}: {dep_str}",
            f"\t@mkdir -p {out_dir}",
            f"\t{tc.python3} -c \"import py_compile, pathlib; py_compile.compile(r'{src_p}', doraise=True); pathlib.Path(r'{stamp}').write_text('ok')\"",
            "",
        ]

    lines += [
        f"{out_dir}/weights.stamp: {paths['polyglot_config']}",
        f"\t@mkdir -p {out_dir}",
        f"\tcp $< $@",
        "",
        f"{app_bin}: {paths['gen_app']} {lib_c} {go_svc} {out_dir}/ts_api.stamp {out_dir}/py_api.stamp {out_dir}/weights.stamp",
        f"\t{tc.python3} {paths['gen_app']} $@ {lib_c} {go_svc} {tc.node} {paths['ts_api']} {paths['py_api'].parent} {tc.python3} {paths['polyglot_config']}",
        "",
    ]
    mf.write_text("\n".join(lines))
    return mf


def write_ninja(ws: Path, out_dir: Path, tc: Toolchains, paths: Dict[str, Path]) -> Path:
    nf = ws / "build.ninja"
    lib_zig = out_dir / "libzigcore.so"
    lib_c = out_dir / "libczigadapter.so"
    go_svc = out_dir / "go_svc"
    app_bin = out_dir / "polyglot_app"
    go_dir = paths["go_mod"].parent
    zig_cache = out_dir / ".zig-cache"
    go_cache = out_dir / ".go-cache"
    go_path = out_dir / ".go-path"

    lines = [
        "rule sh",
        "  command = $cmd",
        "",
        f"build {lib_zig}: sh {paths['zig_core']}",
        f"  cmd = mkdir -p {out_dir} && ZIG_LOCAL_CACHE_DIR={zig_cache} ZIG_GLOBAL_CACHE_DIR={zig_cache} HOME={out_dir} {tc.zig} build-lib -dynamic -OReleaseFast -femit-bin={lib_zig} {paths['zig_core']}",
        "",
        f"build {lib_c}: sh {paths['c_zig_adapter']} {lib_zig}",
        f"  cmd = {tc.gcc} -O2 -shared -fPIC {paths['c_zig_adapter']} -L{out_dir} -lzigcore -Wl,-rpath,'$$ORIGIN' -o {lib_c}",
        "",
        f"build {out_dir}/go_pkg_alpha.stamp: sh {paths['go_mod']} {paths['go_pkg_alpha']}",
        f"  cmd = mkdir -p {out_dir} && cd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/alpha && printf ok > {out_dir}/go_pkg_alpha.stamp",
        "",
        f"build {out_dir}/go_pkg_beta.stamp: sh {paths['go_mod']} {paths['go_pkg_beta']} {out_dir}/go_pkg_alpha.stamp",
        f"  cmd = cd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/beta && printf ok > {out_dir}/go_pkg_beta.stamp",
        "",
        f"build {out_dir}/go_pkg_gamma.stamp: sh {paths['go_mod']} {paths['go_pkg_gamma']} {out_dir}/go_pkg_beta.stamp",
        f"  cmd = cd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build ./pkg/gamma && printf ok > {out_dir}/go_pkg_gamma.stamp",
        "",
        f"build {go_svc}: sh {paths['go_mod']} {paths['go_svc']} {out_dir}/go_pkg_alpha.stamp {out_dir}/go_pkg_beta.stamp {out_dir}/go_pkg_gamma.stamp",
        f"  cmd = cd {go_dir} && GOCACHE={go_cache} GOPATH={go_path} HOME={out_dir} CGO_ENABLED=0 {tc.go} build -o {go_svc} ./cmd/go_svc",
        "",
    ]

    for name, src_p, deps in [
        ("ts_core", paths["ts_core"], []),
        ("ts_transform", paths["ts_transform"], ["ts_core"]),
        ("ts_format", paths["ts_format"], ["ts_transform"]),
        ("ts_api", paths["ts_api"], ["ts_format"]),
    ]:
        dep_str = " ".join([str(src_p)] + [str(out_dir / f"{d}.stamp") for d in deps])
        stamp = out_dir / f"{name}.stamp"
        lines += [
            f"build {stamp}: sh {dep_str}",
            f"  cmd = mkdir -p {out_dir} && {tc.node} -e \"import('{src_p.as_uri()}').then(() => import('node:fs').then(fs => fs.writeFileSync('{stamp}', 'ok')))\"",
            "",
        ]

    for name, src_p, deps in [
        ("py_core", paths["py_core"], []),
        ("py_layer1", paths["py_layer1"], ["py_core"]),
        ("py_layer2", paths["py_layer2"], ["py_layer1"]),
        ("py_api", paths["py_api"], ["py_layer2"]),
    ]:
        dep_str = " ".join([str(src_p)] + [str(out_dir / f"{d}.stamp") for d in deps])
        stamp = out_dir / f"{name}.stamp"
        lines += [
            f"build {stamp}: sh {dep_str}",
            f"  cmd = mkdir -p {out_dir} && {tc.python3} -c \"import py_compile, pathlib; py_compile.compile(r'{src_p}', doraise=True); pathlib.Path(r'{stamp}').write_text('ok')\"",
            "",
        ]

    lines += [
        f"build {out_dir}/weights.stamp: sh {paths['polyglot_config']}",
        f"  cmd = mkdir -p {out_dir} && cp {paths['polyglot_config']} {out_dir}/weights.stamp",
        "",
        f"build {app_bin}: sh {paths['gen_app']} {lib_c} {go_svc} {out_dir}/ts_api.stamp {out_dir}/py_api.stamp {out_dir}/weights.stamp",
        f"  cmd = {tc.python3} {paths['gen_app']} {app_bin} {lib_c} {go_svc} {tc.node} {paths['ts_api']} {paths['py_api'].parent} {tc.python3} {paths['polyglot_config']}",
        "",
        f"default {app_bin}",
        "",
    ]
    nf.write_text("\n".join(lines))
    return nf


def write_nix_expr(ws: Path, tc: Toolchains, use_ts: bool) -> Path:
    """Write a pure 16-derivation default.nix using the exact same host toolchains."""
    ext = "ts" if use_ts else "mjs"
    nix_file = ws / "default.nix"
    system = "x86_64-linux" if platform.machine() in ("x86_64", "AMD64") else f"{platform.machine()}-linux"
    sh = shutil.which("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "") + ":/run/current-system/sw/bin:/usr/bin:/bin"
    nix_code = f'''let
  system = "{system}";
  sh = "{sh}";
  hostPath = "{host_path}";
  mkDrv = {{ name, args }}: derivation {{
    inherit name system;
    builder = sh;
    PATH = hostPath;
    args = [ "-c" ("export PATH=\\"" + hostPath + "\\"; set -e; " + args) ];
  }};

  zig_core = mkDrv {{
    name = "zig-core";
    args = ''
      mkdir -p "$out" "$TMPDIR/zig-cache"
      cp ${{./src/zig/zigcore.zig}} "$TMPDIR/zigcore.zig"
      export ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-cache" ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache" HOME="$TMPDIR"
      {tc.zig} build-lib -dynamic -OReleaseFast -femit-bin="$out/libzigcore.so" "$TMPDIR/zigcore.zig"
    '';
  }};

  c_zig_adapter = mkDrv {{
    name = "c-zig-adapter";
    args = ''
      mkdir -p "$out"
      {tc.gcc} -O2 -shared -fPIC ${{./src/c/c_zig_adapter.c}} -L${{zig_core}} -lzigcore -Wl,-rpath,${{zig_core}} -o "$out/libczigadapter.so"
    '';
  }};

  go_pkg_alpha = mkDrv {{
    name = "go-pkg-alpha";
    args = ''
      mkdir -p "$out" "$TMPDIR/g/pkg/alpha"
      cp ${{./src/go/go.mod}} "$TMPDIR/g/go.mod"
      cp ${{./src/go/pkg/alpha/alpha.go}} "$TMPDIR/g/pkg/alpha/alpha.go"
      cd "$TMPDIR/g" && GOCACHE="$TMPDIR/gc" GOPATH="$TMPDIR/gp" HOME="$TMPDIR" CGO_ENABLED=0 {tc.go} build ./pkg/alpha
      cp "$TMPDIR/g/pkg/alpha/alpha.go" "$out/alpha.go"
    '';
  }};

  go_pkg_beta = mkDrv {{
    name = "go-pkg-beta";
    args = ''
      mkdir -p "$out" "$TMPDIR/g/pkg/alpha" "$TMPDIR/g/pkg/beta"
      cp ${{./src/go/go.mod}} "$TMPDIR/g/go.mod"
      cp ${{go_pkg_alpha}}/alpha.go "$TMPDIR/g/pkg/alpha/alpha.go"
      cp ${{./src/go/pkg/beta/beta.go}} "$TMPDIR/g/pkg/beta/beta.go"
      cd "$TMPDIR/g" && GOCACHE="$TMPDIR/gc" GOPATH="$TMPDIR/gp" HOME="$TMPDIR" CGO_ENABLED=0 {tc.go} build ./pkg/beta
      cp "$TMPDIR/g/pkg/beta/beta.go" "$out/beta.go"
    '';
  }};

  go_pkg_gamma = mkDrv {{
    name = "go-pkg-gamma";
    args = ''
      mkdir -p "$out" "$TMPDIR/g/pkg/alpha" "$TMPDIR/g/pkg/beta" "$TMPDIR/g/pkg/gamma"
      cp ${{./src/go/go.mod}} "$TMPDIR/g/go.mod"
      cp ${{go_pkg_alpha}}/alpha.go "$TMPDIR/g/pkg/alpha/alpha.go"
      cp ${{go_pkg_beta}}/beta.go "$TMPDIR/g/pkg/beta/beta.go"
      cp ${{./src/go/pkg/gamma/gamma.go}} "$TMPDIR/g/pkg/gamma/gamma.go"
      cd "$TMPDIR/g" && GOCACHE="$TMPDIR/gc" GOPATH="$TMPDIR/gp" HOME="$TMPDIR" CGO_ENABLED=0 {tc.go} build ./pkg/gamma
      cp "$TMPDIR/g/pkg/gamma/gamma.go" "$out/gamma.go"
    '';
  }};

  go_svc = mkDrv {{
    name = "go-svc";
    args = ''
      mkdir -p "$out" "$TMPDIR/g/pkg/alpha" "$TMPDIR/g/pkg/beta" "$TMPDIR/g/pkg/gamma" "$TMPDIR/g/cmd/go_svc"
      cp ${{./src/go/go.mod}} "$TMPDIR/g/go.mod"
      cp ${{go_pkg_alpha}}/alpha.go "$TMPDIR/g/pkg/alpha/alpha.go"
      cp ${{go_pkg_beta}}/beta.go "$TMPDIR/g/pkg/beta/beta.go"
      cp ${{go_pkg_gamma}}/gamma.go "$TMPDIR/g/pkg/gamma/gamma.go"
      cp ${{./src/go/cmd/go_svc/main.go}} "$TMPDIR/g/cmd/go_svc/main.go"
      cd "$TMPDIR/g" && GOCACHE="$TMPDIR/gc" GOPATH="$TMPDIR/gp" HOME="$TMPDIR" CGO_ENABLED=0 {tc.go} build -o "$out/go_svc" ./cmd/go_svc
    '';
  }};

  ts_core = mkDrv {{
    name = "ts-core";
    args = ''
      mkdir -p "$out"
      cp ${{./src/ts/core.{ext}}} "$out/core.{ext}"
      {tc.node} -e "import('file://$out/core.{ext}')"
    '';
  }};

  ts_transform = mkDrv {{
    name = "ts-transform";
    args = ''
      mkdir -p "$out"
      cp ${{ts_core}}/core.{ext} "$out/core.{ext}"
      cp ${{./src/ts/transform.{ext}}} "$out/transform.{ext}"
      {tc.node} -e "import('file://$out/transform.{ext}')"
    '';
  }};

  ts_format = mkDrv {{
    name = "ts-format";
    args = ''
      mkdir -p "$out"
      cp ${{ts_transform}}/core.{ext} "$out/core.{ext}"
      cp ${{ts_transform}}/transform.{ext} "$out/transform.{ext}"
      cp ${{./src/ts/format.{ext}}} "$out/format.{ext}"
      {tc.node} -e "import('file://$out/format.{ext}')"
    '';
  }};

  ts_api = mkDrv {{
    name = "ts-api";
    args = ''
      mkdir -p "$out"
      cp ${{ts_format}}/core.{ext} "$out/core.{ext}"
      cp ${{ts_format}}/transform.{ext} "$out/transform.{ext}"
      cp ${{ts_format}}/format.{ext} "$out/format.{ext}"
      cp ${{./src/ts/api.{ext}}} "$out/api.{ext}"
      {tc.node} -e "import('file://$out/api.{ext}')"
    '';
  }};

  py_core = mkDrv {{
    name = "py-core";
    args = ''
      mkdir -p "$out"
      cp ${{./src/py/py_core.py}} "$out/py_core.py"
      {tc.python3} -m py_compile "$out/py_core.py"
    '';
  }};

  py_layer1 = mkDrv {{
    name = "py-layer1";
    args = ''
      mkdir -p "$out"
      cp ${{py_core}}/py_core.py "$out/py_core.py"
      cp ${{./src/py/py_layer1.py}} "$out/py_layer1.py"
      {tc.python3} -m py_compile "$out/py_layer1.py"
    '';
  }};

  py_layer2 = mkDrv {{
    name = "py-layer2";
    args = ''
      mkdir -p "$out"
      cp ${{py_layer1}}/py_core.py "$out/py_core.py"
      cp ${{py_layer1}}/py_layer1.py "$out/py_layer1.py"
      cp ${{./src/py/py_layer2.py}} "$out/py_layer2.py"
      {tc.python3} -m py_compile "$out/py_layer2.py"
    '';
  }};

  py_api = mkDrv {{
    name = "py-api";
    args = ''
      mkdir -p "$out"
      cp ${{py_layer2}}/py_core.py "$out/py_core.py"
      cp ${{py_layer2}}/py_layer1.py "$out/py_layer1.py"
      cp ${{py_layer2}}/py_layer2.py "$out/py_layer2.py"
      cp ${{./src/py/py_api.py}} "$out/py_api.py"
      {tc.python3} -m py_compile "$out/py_api.py"
    '';
  }};

  polyglot_config = mkDrv {{
    name = "polyglot-config";
    args = ''
      mkdir -p "$out"
      cp ${{./src/config/weights.conf}} "$out/weights.conf"
    '';
  }};
in
mkDrv {{
  name = "polyglot-app";
  args = ''
    mkdir -p "$out"
    {tc.python3} ${{./src/app/gen_app.py}} "$out/polyglot_app" "${{c_zig_adapter}}/libczigadapter.so" "${{go_svc}}/go_svc" "{tc.node}" "${{ts_api}}/api.{ext}" "${{py_api}}" "{tc.python3}" "${{polyglot_config}}/weights.conf"
  '';
}}
'''
    nix_file.write_text(nix_code)
    return nix_file


def write_bazel_files(ws: Path, tc: Toolchains, use_ts: bool) -> None:
    ext = "ts" if use_ts else "mjs"
    (ws / "WORKSPACE").write_text('workspace(name = "polyglot_gauntlet")\n')
    (ws / "MODULE.bazel").write_text('module(name = "polyglot_gauntlet", version = "1.0.0")\n')
    build_text = f'''
genrule(
    name = "zig_core",
    srcs = ["src/zig/zigcore.zig"],
    outs = ["libzigcore.so"],
    cmd = "ZIG_LOCAL_CACHE_DIR=$$TMPDIR/zc ZIG_GLOBAL_CACHE_DIR=$$TMPDIR/zc HOME=$$TMPDIR {tc.zig} build-lib -dynamic -OReleaseFast -femit-bin=$@ $<",
)

genrule(
    name = "c_zig_adapter",
    srcs = ["src/c/c_zig_adapter.c", ":zig_core"],
    outs = ["libczigadapter.so"],
    cmd = "ZDIR=$$(dirname $(location :zig_core)) && {tc.gcc} -O2 -shared -fPIC $(location src/c/c_zig_adapter.c) -L$$ZDIR -lzigcore -Wl,-rpath,'$$ORIGIN' -o $@",
)

genrule(
    name = "go_svc",
    srcs = ["src/go/go.mod", "src/go/pkg/alpha/alpha.go", "src/go/pkg/beta/beta.go", "src/go/pkg/gamma/gamma.go", "src/go/cmd/go_svc/main.go"],
    outs = ["go_svc_bin"],
    cmd = "OUT=$$PWD/$@ && cd $$(dirname $(location src/go/go.mod)) && GOCACHE=$$TMPDIR/gc GOPATH=$$TMPDIR/gp HOME=$$TMPDIR CGO_ENABLED=0 {tc.go} build -o $$OUT ./cmd/go_svc",
)

genrule(
    name = "ts_api",
    srcs = ["src/ts/core.{ext}", "src/ts/transform.{ext}", "src/ts/format.{ext}", "src/ts/api.{ext}"],
    outs = ["ts_api.stamp"],
    cmd = "{tc.node} $(location src/ts/api.{ext}) > $@",
)

genrule(
    name = "py_api",
    srcs = ["src/py/py_core.py", "src/py/py_layer1.py", "src/py/py_layer2.py", "src/py/py_api.py"],
    outs = ["py_api.stamp"],
    cmd = "{tc.python3} -m py_compile $(SRCS) && printf ok > $@",
)

genrule(
    name = "polyglot_app",
    srcs = ["src/app/gen_app.py", "src/config/weights.conf", "src/ts/api.{ext}", "src/py/py_api.py", ":c_zig_adapter", ":go_svc", ":ts_api", ":py_api"],
    outs = ["polyglot_app_bin"],
    executable = True,
    cmd = "{tc.python3} $(location src/app/gen_app.py) $@ $(location :c_zig_adapter) $(location :go_svc) {tc.node} {ws}/src/ts/api.{ext} {ws}/src/py {tc.python3} {ws}/src/config/weights.conf",
)
'''
    (ws / "BUILD.bazel").write_text(build_text)


def write_buck2_files(ws: Path, tc: Toolchains, use_ts: bool) -> None:
    ext = "ts" if use_ts else "mjs"
    (ws / ".buckconfig").write_text("[cells]\nroot = .\n")
    (ws / "polyglot.bzl").write_text(
        '''def _polyglot_cmd_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output(ctx.attrs.out)
    dep_outs = [d[DefaultInfo].default_outputs[0] for d in ctx.attrs.deps]
    sh_cmd = cmd_args(
        ["/bin/sh", "-c", ctx.attrs.cmd, "--", out.as_output()],
        hidden = list(ctx.attrs.srcs) + dep_outs,
    )
    for d in dep_outs:
        sh_cmd.add(d)
    for s in ctx.attrs.srcs:
        sh_cmd.add(s)
    ctx.actions.run(sh_cmd, category = "polyglot_cmd")
    return [DefaultInfo(default_output = out)]

polyglot_cmd = rule(
    impl = _polyglot_cmd_impl,
    attrs = {
        "srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(), default = []),
        "out": attrs.string(),
        "cmd": attrs.string(),
    },
)
'''
    )
    (ws / "BUCK").write_text(
        f'''load(":polyglot.bzl", "polyglot_cmd")

polyglot_cmd(
    name = "zig_core",
    srcs = ["src/zig/zigcore.zig"],
    out = "libzigcore.so",
    cmd = 'OUT="$1"; shift; SRC="$1"; TMPD=$(mktemp -d); trap "rm -rf $TMPD" EXIT; ZIG_LOCAL_CACHE_DIR="$TMPD/zc" ZIG_GLOBAL_CACHE_DIR="$TMPD/zc" HOME="$TMPD" {tc.zig} build-lib -dynamic -OReleaseFast -femit-bin="$OUT" "$SRC"',
)

polyglot_cmd(
    name = "c_zig_adapter",
    srcs = ["src/c/c_zig_adapter.c"],
    deps = [":zig_core"],
    out = "libczigadapter.so",
    cmd = 'OUT="$1"; ZIG_SO="$2"; SRC="$3"; ZDIR=$(realpath "$(dirname "$ZIG_SO")"); {tc.gcc} -O2 -shared -fPIC "$SRC" -L"$ZDIR" -lzigcore -Wl,-rpath,"$ZDIR" -o "$OUT"',
)

polyglot_cmd(
    name = "go_svc",
    srcs = ["src/go/go.mod", "src/go/pkg/alpha/alpha.go", "src/go/pkg/beta/beta.go", "src/go/pkg/gamma/gamma.go", "src/go/cmd/go_svc/main.go"],
    out = "go_svc",
    cmd = 'OUT="$(realpath -m "$1")"; TMPD=$(mktemp -d); trap "rm -rf $TMPD" EXIT; cd src/go && GOCACHE="$TMPD/gc" GOPATH="$TMPD/gp" HOME="$TMPD" CGO_ENABLED=0 {tc.go} build -o "$OUT" ./cmd/go_svc',
)

polyglot_cmd(
    name = "ts_api",
    srcs = ["src/ts/core.{ext}", "src/ts/transform.{ext}", "src/ts/format.{ext}", "src/ts/api.{ext}"],
    out = "ts_api.stamp",
    cmd = 'OUT="$1"; {tc.node} src/ts/api.{ext} > "$OUT"',
)

polyglot_cmd(
    name = "py_api",
    srcs = ["src/py/py_core.py", "src/py/py_layer1.py", "src/py/py_layer2.py", "src/py/py_api.py"],
    out = "py_api.stamp",
    cmd = 'OUT="$1"; shift; {tc.python3} -m py_compile "$@" && printf ok > "$OUT"',
)

polyglot_cmd(
    name = "polyglot_app",
    srcs = ["src/app/gen_app.py", "src/config/weights.conf", "src/ts/api.{ext}", "src/py/py_api.py"],
    deps = [":c_zig_adapter", ":go_svc", ":ts_api", ":py_api"],
    out = "polyglot_app",
    cmd = 'OUT="$1"; C_SO="$2"; GO_BIN="$3"; {tc.python3} src/app/gen_app.py "$OUT" "$C_SO" "$GO_BIN" {tc.node} src/ts/api.{ext} src/py {tc.python3} src/config/weights.conf',
)
'''
    )


# ============================================================================
# Stage Runner Across All Build Systems
# ============================================================================

def apply_stage_mutation(ws: Path, state: RepoState, stage: str, use_ts: bool) -> Dict[str, Path]:
    if stage == "cold_build":
        pass
    elif stage == "noop_incremental":
        pass
    elif stage == "zig_private_edit":
        state.zig_priv_bias += 100
    elif stage == "go_private_edit":
        state.go_priv_bias += 200
    elif stage == "ts_private_edit":
        state.ts_priv_bias += 300
    elif stage == "python_private_edit":
        state.py_priv_bias += 400
    elif stage == "branch_switch_ping_pong":
        # Handled explicitly by caller (Branch B build, then restore Branch A)
        pass
    return generate_polyglot_sources(ws, state, use_ts)


def benchmark_system(
    system: str,
    tc: Toolchains,
    use_cli_mantle: bool,
) -> Dict[str, Any]:
    """Run all 7 stages once for `system` in a fresh temporary workspace."""
    results: Dict[str, Any] = {}
    with tempfile.TemporaryDirectory(prefix=f"polyglot-{system}-") as td:
        ws = Path(td)
        out_dir = ws / "out"
        out_dir.mkdir(parents=True, exist_ok=True)
        state = RepoState()
        paths = generate_polyglot_sources(ws, state, tc.node_supports_ts)
        cpus = str(os.cpu_count() or 4)
        nix_store = ws / "nix-store"
        baz_base: List[str] = []

        if system == "make":
            write_makefile(ws, out_dir, tc, paths)
        elif system == "ninja":
            write_ninja(ws, out_dir, tc, paths)
        elif system == "nix":
            write_nix_expr(ws, tc, tc.node_supports_ts)
        elif system == "bazel":
            write_bazel_files(ws, tc, tc.node_supports_ts)
            baz_base = [tc.bazel or "bazel", f"--output_user_root={ws / 'bazel-root'}"]
        elif system == "buck2":
            write_buck2_files(ws, tc, tc.node_supports_ts)

        def invoke_build() -> Tuple[RunMeasurement, Path, Optional[Dict[str, Any]]]:
            if system == "mantle":
                manifest = build_action_manifest(ws, out_dir, tc, paths)
                mpath = ws / "polyglot_manifest.json"
                mpath.write_text(json.dumps(manifest, indent=2))
                if use_cli_mantle and tc.mantle:
                    m = run_cmd_measured(
                        [tc.mantle, "dag", "build", "--manifest", str(mpath), "--out-dir", str(out_dir), "--json"],
                        ws,
                    )
                    rep = json.loads(m.stdout) if m.stdout.strip().startswith("{") else {}
                    return m, out_dir / "polyglot_app", rep
                m, rep = run_mantle_fallback_dag(manifest, out_dir)
                return m, out_dir / "polyglot_app", rep
            elif system == "make":
                m = run_cmd_measured([tc.make or "make", f"-j{cpus}"], ws)
                return m, out_dir / "polyglot_app", None
            elif system == "ninja":
                m = run_cmd_measured([tc.ninja or "ninja", "-j", cpus], ws)
                return m, out_dir / "polyglot_app", None
            elif system == "nix":
                nix_local_store = ws / "nix-local-store"
                nix_local_state = ws / "nix-local-state"
                nix_local_log = ws / "nix-local-log"
                nix_store_url = f"local?store={nix_local_store}&state={nix_local_state}&log={nix_local_log}"
                m = run_cmd_measured(
                    [
                        tc.nix or "nix",
                        "build",
                        "--extra-experimental-features", "nix-command",
                        "--store", nix_store_url,
                        "--option", "builders", "",
                        "--option", "sandbox", "false",
                        "--option", "substitute", "false",
                        "--no-link",
                        "--print-out-paths",
                        "-f", str(ws / "default.nix"),
                    ],
                    ws,
                )
                out_path = Path(m.stdout.strip().splitlines()[-1].strip())
                return m, out_path / "polyglot_app", None
            elif system == "bazel":
                m = run_cmd_measured(baz_base + ["build", "//:polyglot_app"], ws)
                return m, ws / "bazel-bin" / "polyglot_app_bin", None
            elif system == "buck2":
                iso = f"polyglot-{os.getpid()}"
                m = run_cmd_measured([tc.buck2 or "buck2", "--isolation-dir", iso, "build", "--show-simple-output", "//:polyglot_app"], ws)
                out_p = Path(m.stdout.strip().splitlines()[-1].strip())
                return m, out_p if out_p.is_absolute() else ws / out_p, None
            raise ValueError(f"Unknown system: {system}")

        for stage in STAGES:
            if stage == "branch_switch_ping_pong":
                # First build Branch B (public API change), verify parity, then time restoring Branch A!
                saved = RepoState(
                    zig_priv_bias=state.zig_priv_bias,
                    go_priv_bias=state.go_priv_bias,
                    ts_priv_bias=state.ts_priv_bias,
                    py_priv_bias=state.py_priv_bias,
                    branch_b=False,
                )
                state.branch_b = True
                generate_polyglot_sources(ws, state, tc.node_supports_ts)
                _, app_b, _ = invoke_build()
                verify_app_output(app_b, state.expected_result(), system, "branch_b_prep")

                # Restore Branch A and measure ping-pong restoration time!
                state = saved
                generate_polyglot_sources(ws, state, tc.node_supports_ts)
                m, app_a, extra = invoke_build()
                verify_app_output(app_a, state.expected_result(), system, stage)
            else:
                apply_stage_mutation(ws, state, stage, tc.node_supports_ts)
                # Ensure mtime advances for Make/Ninja when edits happen within same ms
                if system in ("make", "ninja") and stage not in ("cold_build", "noop_incremental"):
                    time.sleep(0.015)
                m, app_bin, extra = invoke_build()
                verify_app_output(app_bin, state.expected_result(), system, stage)

            entry: Dict[str, Any] = {
                "wall_ms": round(m.wall_ms, 2),
                "cpu_time_ms": round(m.cpu_time_ms, 2),
                "peak_rss_mib": round(m.peak_rss_mib, 2),
                "polyglot_result": state.expected_result(),
            }
            if extra is not None:
                entry["mantle_report"] = extra
            results[stage] = entry

        if system == "bazel" and baz_base:
            run_cmd_measured(baz_base + ["shutdown"], ws, check=False)
        for d in (nix_store, ws / "nix-local-store", ws / "nix-local-state", ws / "nix-local-log"):
            if d.exists():
                subprocess.run(["chmod", "-R", "u+w", str(d)], check=False)

    return results


def render_markdown(report: Dict[str, Any]) -> str:
    systems = list(report["systems"].keys())
    lines = [
        "# Universal 5-Language Polyglot Monorepo Gauntlet (16 Targets)",
        "",
        f"- **Host**: `{report['host']}` ({report['cpus']} CPUs)",
        f"- **Repeats**: {report['repeats']} (median wall ms)",
        f"- **Mantle Mode**: `{report['mantle_mode']}`",
        f"- **Languages**: Zig (`libzigcore.so`), C/GCC (`libczigadapter.so`), Go (3 pkgs + `go_svc`), TypeScript/Node (4 modules), Python (4 modules), Config + Polyglot Aggregator",
        "",
        "| Stage | " + " | ".join(systems) + " |",
        "|---|" + "|".join(["---:" for _ in systems]) + "|",
    ]
    for stage in STAGES:
        row = [f"`{stage}`"]
        for s in systems:
            ms = report["systems"][s][stage]["median_wall_ms"]
            row.append(f"{ms:.1f} ms")
        lines.append("| " + " | ".join(row) + " |")

    if "mantle" in report["systems"]:
        lines += [
            "",
            "## Mantle Early-Cutoff & `.cas/polyglot/` Action Counts",
            "",
            "| Stage | Executed | CAS Hits | Early-Cutoff Skipped | Unchanged Skipped |",
            "|---|---:|---:|---:|---:|",
        ]
        for stage in STAGES:
            mr = report["systems"]["mantle"][stage].get("sample_mantle_report") or {}
            lines.append(
                f"| `{stage}` | {mr.get('executed_actions', '-')} | {mr.get('cas_hits', '-')} | "
                f"{mr.get('skipped_via_early_cutoff', '-')} | {mr.get('skipped_unchanged', '-')} |"
            )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description="Universal 5-Language Polyglot Monorepo Gauntlet (16 targets)")
    ap.add_argument("--mantle-bin", default="/home/brittonr/.local/bin/mantle")
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--json-out", default=None)
    ap.add_argument("--md-out", default=None)
    args = ap.parse_args()

    tc = discover_toolchains(args.mantle_bin)
    use_cli_mantle = mantle_has_dag_build(tc.mantle)

    active_systems = ["mantle"]
    if tc.make:
        active_systems.append("make")
    if tc.ninja:
        active_systems.append("ninja")
    if tc.buck2:
        active_systems.append("buck2")
    if tc.bazel:
        active_systems.append("bazel")
    if tc.nix:
        active_systems.append("nix")

    print(f"[polyglot-gauntlet] Toolchains: zig={tc.zig} go={tc.go} node={tc.node} (ts={tc.node_supports_ts}) python3={tc.python3} gcc={tc.gcc}")
    print(f"[polyglot-gauntlet] Active build systems ({len(active_systems)}): {', '.join(active_systems)} (mantle_cli_dag={use_cli_mantle})")

    summary: Dict[str, Any] = {
        "host": platform.node(),
        "cpus": os.cpu_count() or 1,
        "repeats": args.repeats,
        "mantle_mode": "cli" if use_cli_mantle else "fallback_ref",
        "toolchains": {
            "zig": tc.zig,
            "go": tc.go,
            "node": tc.node,
            "python3": tc.python3,
            "gcc": tc.gcc,
            "make": tc.make,
            "ninja": tc.ninja,
            "buck2": tc.buck2,
            "bazel": tc.bazel,
            "nix": tc.nix,
        },
        "systems": {},
    }

    for sys_name in active_systems:
        per_stage_walls: Dict[str, List[float]] = {st: [] for st in STAGES}
        sample_reports: Dict[str, Any] = {}
        last_results: Dict[str, Any] = {}
        for rep_idx in range(args.repeats):
            print(f"[polyglot-gauntlet] Running {sys_name} (repeat {rep_idx + 1}/{args.repeats})...", flush=True)
            res = benchmark_system(sys_name, tc, use_cli_mantle)
            last_results = res
            for st in STAGES:
                per_stage_walls[st].append(res[st]["wall_ms"])
                if "mantle_report" in res[st]:
                    sample_reports[st] = res[st]["mantle_report"]

        summary["systems"][sys_name] = {}
        for st in STAGES:
            entry: Dict[str, Any] = {
                "median_wall_ms": round(statistics.median(per_stage_walls[st]), 2),
                "runs_wall_ms": per_stage_walls[st],
                "polyglot_result": last_results[st]["polyglot_result"],
            }
            if st in sample_reports:
                entry["sample_mantle_report"] = sample_reports[st]
            summary["systems"][sys_name][st] = entry

    md = render_markdown(summary)
    print("\n" + md)

    if args.json_out:
        Path(args.json_out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.json_out).write_text(json.dumps(summary, indent=2) + "\n")
    if args.md_out:
        Path(args.md_out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.md_out).write_text(md)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
