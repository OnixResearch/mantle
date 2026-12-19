#!/usr/bin/env python3
"""
Heavy C++20 STL-Template 20-Target `.so` ABI Gauntlet — 6-way head-to-head benchmark:
  - Mantle  (`mantle elf cpp-build --manifest <json> --out-dir <dir> --json`,
             with graceful fallback to wave-parallel g++ + `mantle elf abi-diff --json`)
  - GNU Make (`make -j$(nproc)`)
  - Ninja    (`ninja -j $(nproc)`)
  - Buck2    (live daemon + Starlark g++ -std=c++20 -O2 shared-lib rules)
  - Bazel 7  (live JVM server + Starlark g++ -std=c++20 -O2 shared-lib rules)
  - Nix 2.36 (pure 20-derivation default.nix, daemon-less local store)

All 6 build systems compile the EXACT same 20-target heavy C++20 STL-template
shared-library diamond (`libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app`)
using the exact same host `g++ -std=c++20 -O2 -fPIC -shared`, 100% offline,
and verify `cpp_app` runtime stdout on EVERY stage across all 6 scenarios:
  1. cold_build
  2. noop_incremental
  3. private_cpp_edit_with_new_helper (STT_FUNC code size changes, .dynsym ABI unchanged)
  4. header_comment_only_edit         (core.hpp comment-only edit, .dynsym ABI unchanged)
  5. breaking_abi_edit                (Branch B adds extern "C" core_extra_v2 + l1_0 calls it)
  6. branch_switch_ping_pong          (Branch B -> Branch A full restoration + stdout parity)
"""

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


NUM_LAYERS = 3
LIBS_PER_LAYER = 6  # core (1) + 3*6 (18) + cpp_app (1) = 20 targets


@dataclass
class RunMeasurement:
    wall_ms: float
    cpu_time_ms: float
    peak_rss_mib: float
    returncode: int = 0
    stdout: str = ""
    stderr: str = ""


def which_or_none(name: str) -> Optional[str]:
    return shutil.which(name)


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
    pg = run_cmd_measured(["pgrep", "-f", f"buck2.*{buck_iso}"], ws, env, check=False)
    if pg.returncode == 0:
        for line in pg.stdout.strip().splitlines():
            if line.strip().isdigit():
                return int(line.strip())
    return None


def find_bazel_daemon_pid(bz_base: List[str], ws: Path, env: Dict[str, str]) -> Optional[int]:
    m = run_cmd_measured(bz_base + ["info", "server_pid"], ws, env, check=False)
    if m.returncode == 0:
        for line in m.stdout.strip().splitlines():
            line = line.strip()
            if line.isdigit():
                return int(line)
    return None


def run_cmd_measured(
    argv: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    check: bool = True,
) -> RunMeasurement:
    """Run a subprocess and measure wall time, CPU time, and Peak RSS MiB via wait4."""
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

        # Ensure subprocess.Popen knows the process exited so __del__ won't warn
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

    cpu_time_ms = (rusage.ru_utime + rusage.ru_stime) * 1000.0
    # On Linux ru_maxrss is in KiB
    peak_rss_mib = rusage.ru_maxrss / 1024.0

    if check and rc != 0:
        raise RuntimeError(
            f"Command failed ({rc}): {' '.join(argv)}\n"
            f"STDOUT:\n{stdout[-2000:]}\nSTDERR:\n{stderr[-2000:]}"
        )
    return RunMeasurement(
        wall_ms=wall_ms,
        cpu_time_ms=cpu_time_ms,
        peak_rss_mib=peak_rss_mib,
        returncode=rc,
        stdout=stdout,
        stderr=stderr,
    )


def summarize_samples(
    samples: List[RunMeasurement],
    daemon_vmhwm_mib: Optional[float] = None,
) -> Dict[str, Any]:
    walls = [s.wall_ms for s in samples]
    cpus = [s.cpu_time_ms for s in samples]
    rss_vals = [s.peak_rss_mib for s in samples]
    sorted_w = sorted(walls)
    n = len(sorted_w)
    p50 = statistics.median(sorted_w)
    p95_idx = min(n - 1, max(0, int(math.ceil(0.95 * n)) - 1))
    p95 = sorted_w[p95_idx]
    stddev = statistics.stdev(walls) if n >= 2 else 0.0
    client_peak_rss = max(rss_vals) if rss_vals else 0.0
    peak_rss = client_peak_rss
    if daemon_vmhwm_mib is not None and daemon_vmhwm_mib > peak_rss:
        peak_rss = daemon_vmhwm_mib
    out: Dict[str, Any] = {
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "min_ms": round(sorted_w[0], 2),
        "max_ms": round(sorted_w[-1], 2),
        "stddev_ms": round(stddev, 2),
        "peak_rss_mib": round(peak_rss, 2),
        "cpu_time_ms": round(statistics.median(cpus), 2) if cpus else 0.0,
        "samples_ms": [round(w, 2) for w in walls],
    }
    if daemon_vmhwm_mib is not None:
        out["daemon_vmhwm_mib"] = round(daemon_vmhwm_mib, 2)
        out["client_peak_rss_mib"] = round(client_peak_rss, 2)
    return out


def measure_repeats(
    fn: Callable[[], RunMeasurement],
    repeats: int,
    daemon_rss_fn: Optional[Callable[[], Optional[float]]] = None,
) -> Dict[str, Any]:
    samples = [fn() for _ in range(repeats)]
    d_rss = daemon_rss_fn() if daemon_rss_fn is not None else None
    return summarize_samples(samples, daemon_vmhwm_mib=d_rss)


def verify_cpp_app(
    bin_path: Path,
    env: Optional[Dict[str, str]] = None,
    extra_ld_dirs: Optional[List[Path]] = None,
) -> int:
    """Execute compiled cpp_app and return parsed `gauntlet_result=<u64>`."""
    if not bin_path.is_file():
        raise RuntimeError(f"Expected runnable cpp_app not found: {bin_path}")
    run_env = (env or os.environ).copy()
    if extra_ld_dirs:
        ld_parts = [str(d) for d in extra_ld_dirs]
        if run_env.get("LD_LIBRARY_PATH"):
            ld_parts.append(run_env["LD_LIBRARY_PATH"])
        run_env["LD_LIBRARY_PATH"] = ":".join(ld_parts)
    m = run_cmd_measured([str(bin_path)], bin_path.parent, env=run_env, check=True)
    match = re.search(r"gauntlet_result=(\d+)", m.stdout)
    if not match:
        raise RuntimeError(
            f"Binary {bin_path} did not print 'gauntlet_result=<u64>'. STDOUT={m.stdout!r}"
        )
    return int(match.group(1))


def build_dag_spec() -> Tuple[List[Tuple[str, str, List[str]]], List[List[str]]]:
    """Return (targets, waves): core -> l1_0..l1_5 -> l2_0..l2_5 -> l3_0..l3_5 -> cpp_app."""
    targets: List[Tuple[str, str, List[str]]] = [("core", "so", [])]
    waves: List[List[str]] = [["core"]]
    prev_layer = ["core"]
    for layer in range(1, NUM_LAYERS + 1):
        cur_layer = []
        for pos in range(LIBS_PER_LAYER):
            name = f"l{layer}_{pos}"
            if len(prev_layer) == 1:
                deps = ["core"]
            else:
                deps = sorted(
                    {
                        prev_layer[pos % len(prev_layer)],
                        prev_layer[(pos + 1) % len(prev_layer)],
                    }
                )
            targets.append((name, "so", deps))
            cur_layer.append(name)
        waves.append(cur_layer)
        prev_layer = cur_layer
    targets.append(("cpp_app", "bin", prev_layer))
    waves.append(["cpp_app"])
    return targets, waves


# ---------------------------------------------------------------------------
# Heavy C++20 STL-template source generators (~400-550 ms per .so under g++ -O2)
# ---------------------------------------------------------------------------

HEAVY_STL_TEMPLATE = """
#include <algorithm>
#include <array>
#include <cstdint>
#include <functional>
#include <numeric>
#include <string>
#include <unordered_map>
#include <vector>

namespace {
template <uint64_t Salt, size_t N>
__attribute__((noinline)) uint64_t stl_heavy_kernel(uint64_t seed) {
    std::vector<uint64_t> data(N);
    std::iota(data.begin(), data.end(), seed ^ Salt);
    std::transform(data.begin(), data.end(), data.begin(), [](uint64_t v) {
        return (v * 6364136223846793005ULL + Salt) ^ (v >> 17);
    });
    std::sort(data.begin(), data.end());
    std::unordered_map<std::string, uint64_t> buckets;
    buckets.reserve(16);
    for (size_t i = 0; i < data.size(); ++i) {
        std::string key = "k" + std::to_string(i & 15) + "_" + std::to_string(Salt & 7);
        buckets[key] ^= data[i] + i * 31ULL;
    }
    std::array<uint64_t, 8> folded{};
    for (const auto& [k, v] : buckets) {
        folded[k.size() & 7] ^= v * 0x9e3779b97f4a7c15ULL;
    }
    return std::accumulate(folded.begin(), folded.end(), seed, [](uint64_t a, uint64_t b) {
        return (a * 1315423911ULL) ^ b;
    });
}
}  // namespace
"""


def core_hpp_source(comment_tag: str = "v1", include_v2: bool = False) -> str:
    extra = '\nextern "C" uint64_t core_extra_v2(uint64_t x);\n' if include_v2 else "\n"
    return (
        f"// core.hpp [{comment_tag}]\n"
        "#pragma once\n"
        "#include <cstdint>\n\n"
        'extern "C" uint64_t core_compute(uint64_t seed);'
        f"{extra}"
    )


def core_cpp_source(
    private_val: int,
    extra_helper_id: Optional[int] = None,
    include_v2: bool = False,
) -> str:
    helper_block = ""
    helper_call = ""
    if extra_helper_id is not None:
        # Adds a brand-new static internal helper function so STT_FUNC / .text size changes
        # while the exported .dynsym ABI remains completely identical.
        helper_block = (
            f"\nstatic __attribute__((noinline)) uint64_t internal_helper_rev_{extra_helper_id}(uint64_t x) {{\n"
            f"    uint64_t z = x ^ {extra_helper_id * 0x10001 + 7}ULL;\n"
            f"    for (int i = 0; i < 12; ++i) {{\n"
            f"        z = (z * 2862933555777941757ULL + {private_val + extra_helper_id}ULL) ^ (z >> 13);\n"
            f"    }}\n"
            f"    return z;\n"
            f"}}\n"
        )
        helper_call = f"    acc ^= internal_helper_rev_{extra_helper_id}(acc ^ {private_val}ULL);\n"

    v2_block = ""
    if include_v2:
        v2_block = (
            '\nextern "C" uint64_t core_extra_v2(uint64_t x) {\n'
            f"    return stl_heavy_kernel<{private_val + 9999}ULL, 48>(x ^ 0xCAFEBABE12345678ULL);\n"
            "}\n"
        )

    return (
        '#include "core.hpp"\n'
        + HEAVY_STL_TEMPLATE
        + helper_block
        + '\nextern "C" uint64_t core_compute(uint64_t seed) {\n'
        + f"    uint64_t acc = stl_heavy_kernel<{private_val + 101}ULL, 64>(seed);\n"
        + helper_call
        + "    return acc;\n"
        + "}\n"
        + v2_block
    )


def mid_hpp_source(name: str) -> str:
    return (
        f"// {name}.hpp\n"
        "#pragma once\n"
        "#include <cstdint>\n\n"
        f'extern "C" uint64_t {name}_compute(uint64_t seed);\n'
    )


def mid_cpp_source(name: str, deps: List[str], call_core_v2: bool = False) -> str:
    includes = [f'#include "{name}.hpp"'] + [f'#include "{d}.hpp"' for d in deps]
    salt = sum(ord(c) * (i + 17) for i, c in enumerate(name)) + 300
    calls = [f"    acc ^= {d}_compute(acc);" for d in deps]
    if call_core_v2:
        calls.append("    acc ^= core_extra_v2(acc);")
    return (
        "\n".join(includes)
        + "\n"
        + HEAVY_STL_TEMPLATE
        + f'\nextern "C" uint64_t {name}_compute(uint64_t seed) {{\n'
        + f"    uint64_t acc = stl_heavy_kernel<{salt}ULL, 64>(seed);\n"
        + "\n".join(calls)
        + "\n    return acc;\n"
        + "}\n"
    )


def app_cpp_source(deps: List[str]) -> str:
    includes = ["#include <cstdint>", "#include <cstdio>"] + [f'#include "{d}.hpp"' for d in deps]
    calls = [f"    acc = (acc * 1315423911ULL) ^ {d}_compute(acc);" for d in deps]
    return (
        "\n".join(includes)
        + "\n"
        + HEAVY_STL_TEMPLATE
        + "\nint main() {\n"
        + "    uint64_t acc = stl_heavy_kernel<4242ULL, 64>(42ULL);\n"
        + "\n".join(calls)
        + '\n    std::printf("gauntlet_result=%llu\\n", static_cast<unsigned long long>(acc));\n'
        + "    return 0;\n"
        + "}\n"
    )


def build_mantle_manifest(
    ws: Path,
    targets: List[Tuple[str, str, List[str]]],
) -> Dict[str, Any]:
    """Build exact `mantle elf cpp-build --manifest` JSON contract."""
    libs = []
    bins = []
    for name, kind, deps in targets:
        tdir = ws / "libs" / name
        inc_dirs = [str(tdir.resolve())] + [str((ws / "libs" / d).resolve()) for d in deps]
        if kind == "so":
            libs.append(
                {
                    "name": name,
                    "sources": [str((tdir / f"{name}.cpp").resolve())],
                    "include_dirs": inc_dirs,
                    "dep_libs": list(deps),
                    "cflags": ["-std=c++20", "-O2"],
                }
            )
        else:
            bins.append(
                {
                    "name": name,
                    "sources": [str((tdir / "main.cpp").resolve())],
                    "include_dirs": inc_dirs,
                    "dep_libs": list(deps),
                    "cflags": ["-std=c++20", "-O2"],
                }
            )
    return {"libs": libs, "bins": bins}


def generate_workspace(
    root: Path,
    gxx_path: str,
    targets: List[Tuple[str, str, List[str]]],
) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    libs_dir = root / "libs"
    libs_dir.mkdir(exist_ok=True)

    # 1. Generate all 20 C++20 sources & headers (Branch A baseline)
    for name, kind, deps in targets:
        tdir = libs_dir / name
        tdir.mkdir(parents=True, exist_ok=True)
        if name == "core":
            (tdir / "core.hpp").write_text(core_hpp_source("branchA", include_v2=False))
            (tdir / "core.cpp").write_text(core_cpp_source(1, extra_helper_id=None, include_v2=False))
        elif kind == "so":
            (tdir / f"{name}.hpp").write_text(mid_hpp_source(name))
            (tdir / f"{name}.cpp").write_text(mid_cpp_source(name, deps, call_core_v2=False))
        else:
            (tdir / "main.cpp").write_text(app_cpp_source(deps))

    # Write Mantle cpp-build manifest JSON
    manifest_path = root / "mantle_cpp_manifest.json"
    manifest_path.write_text(json.dumps(build_mantle_manifest(root, targets), indent=2) + "\n")

    # 2. Generate GNU Makefile (explicitly tracks header prerequisites for honest header-edit tests)
    mk_lines = [
        f"CXX := {gxx_path}",
        "OUT := _make_out",
        ".PHONY: all clean",
        "all: $(OUT)/cpp_app",
        "$(OUT):",
        "\t@mkdir -p $(OUT)",
        "clean:",
        "\t@rm -rf $(OUT)",
    ]
    for name, kind, deps in targets:
        src = f"libs/{name}/{name}.cpp" if kind == "so" else f"libs/{name}/main.cpp"
        out = f"$(OUT)/lib{name}.so" if kind == "so" else f"$(OUT)/{name}"
        hdrs = ([f"libs/{name}/{name}.hpp"] if kind == "so" else []) + [
            f"libs/{d}/{d}.hpp" for d in deps
        ]
        dep_outs = [f"$(OUT)/lib{d}.so" for d in deps]
        prereqs = " ".join([src] + hdrs + dep_outs)
        inc_flags = " ".join([f"-Ilibs/{name}"] + [f"-Ilibs/{d}" for d in deps])
        link_flags = " ".join(f"-l{d}" for d in deps)
        mk_lines.append(f"{out}: {prereqs} | $(OUT)")
        if kind == "so":
            mk_lines.append(
                f"\t@$(CXX) -std=c++20 -O2 -shared -fPIC {inc_flags} $< -o $@ "
                f"-Wl,-soname,lib{name}.so -L$(OUT) -Wl,-rpath-link,$(OUT) -Wl,-rpath,'$$ORIGIN' {link_flags}"
            )
        else:
            mk_lines.append(
                f"\t@$(CXX) -std=c++20 -O2 {inc_flags} $< -o $@ "
                f"-L$(OUT) -Wl,-rpath-link,$(OUT) -Wl,-rpath,'$$ORIGIN' {link_flags}"
            )
    (root / "Makefile").write_text("\n".join(mk_lines) + "\n")

    # 3. Generate Ninja build.ninja (explicitly tracks header implicit deps)
    ninja_lines = [
        f"cxx = {gxx_path}",
        "builddir = _ninja_out",
        "",
        "rule cxx_so",
        "  command = $cxx -std=c++20 -O2 -shared -fPIC $inc $in -o $out -Wl,-soname,$soname -L_ninja_out -Wl,-rpath-link,_ninja_out -Wl,-rpath,'$$ORIGIN' $libs",
        "  description = CXX SO $soname",
        "",
        "rule cxx_bin",
        "  command = $cxx -std=c++20 -O2 $inc $in -o $out -L_ninja_out -Wl,-rpath-link,_ninja_out -Wl,-rpath,'$$ORIGIN' $libs",
        "  description = CXX BIN $out",
        "",
    ]
    for name, kind, deps in targets:
        src = f"libs/{name}/{name}.cpp" if kind == "so" else f"libs/{name}/main.cpp"
        out = f"_ninja_out/lib{name}.so" if kind == "so" else f"_ninja_out/{name}"
        hdrs = ([f"libs/{name}/{name}.hpp"] if kind == "so" else []) + [
            f"libs/{d}/{d}.hpp" for d in deps
        ]
        dep_outs = [f"_ninja_out/lib{d}.so" for d in deps]
        implicit = " ".join(hdrs + dep_outs)
        inc_flags = " ".join([f"-Ilibs/{name}"] + [f"-Ilibs/{d}" for d in deps])
        link_flags = " ".join(f"-l{d}" for d in deps)
        rule = "cxx_so" if kind == "so" else "cxx_bin"
        ninja_lines.append(f"build {out}: {rule} {src}" + (f" | {implicit}" if implicit else ""))
        ninja_lines.append(f"  inc = {inc_flags}")
        ninja_lines.append(f"  libs = {link_flags}")
        if kind == "so":
            ninja_lines.append(f"  soname = lib{name}.so")
    ninja_lines.append("default _ninja_out/cpp_app")
    (root / "build.ninja").write_text("\n".join(ninja_lines) + "\n")

    # 4. Generate Bazel 7 workspace (Starlark g++ -std=c++20 -O2 shared-lib rules)
    (root / "WORKSPACE").write_text('workspace(name = "cpp20_gauntlet")\n')
    (root / "BUILD.bazel").write_text("# Root package\n")
    (root / "bazel_cpp.bzl").write_text(
        f"""CppSharedLibInfo = provider(fields = ["lib_name", "so", "hdr", "transitive_sos"])

def _cpp_so_impl(ctx):
    so_name = "lib" + ctx.attr.lib_name + ".so"
    out = ctx.actions.declare_file(so_name)
    args = ctx.actions.args()
    args.add_all(["-std=c++20", "-O2", "-shared", "-fPIC"])
    args.add("-I" + ctx.file.hdr.dirname)
    direct_hdrs = [ctx.file.hdr]
    direct_sos = []
    trans = []
    for d in ctx.attr.deps:
        info = d[CppSharedLibInfo]
        direct_hdrs.append(info.hdr)
        direct_sos.append(info.so)
        trans.append(info.transitive_sos)
        args.add("-I" + info.hdr.dirname)
    args.add(ctx.file.src.path)
    args.add("-o", out.path)
    args.add("-Wl,-soname," + so_name)
    all_sos = depset(direct = direct_sos, transitive = trans)
    seen_dirs = {{}}
    for f in all_sos.to_list():
        d = f.dirname
        if d not in seen_dirs:
            seen_dirs[d] = True
            args.add("-Wl,-rpath-link," + d)
    for d in ctx.attr.deps:
        info = d[CppSharedLibInfo]
        args.add(info.so.path)
        args.add("-Wl,-rpath,$ORIGIN/../" + info.lib_name)
    ctx.actions.run(
        executable = "{gxx_path}",
        arguments = [args],
        inputs = depset(direct = [ctx.file.src] + direct_hdrs, transitive = [all_sos]),
        outputs = [out],
        mnemonic = "GxxSharedLib",
        use_default_shell_env = True,
    )
    return [
        DefaultInfo(files = depset([out])),
        CppSharedLibInfo(
            lib_name = ctx.attr.lib_name,
            so = out,
            hdr = ctx.file.hdr,
            transitive_sos = depset(direct = [out], transitive = [all_sos]),
        ),
    ]

gauntlet_cpp_so = rule(
    implementation = _cpp_so_impl,
    attrs = {{
        "lib_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "hdr": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [CppSharedLibInfo]),
    }},
)

def _cpp_bin_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.bin_name)
    args = ctx.actions.args()
    args.add_all(["-std=c++20", "-O2"])
    direct_hdrs = []
    direct_sos = []
    trans = []
    for d in ctx.attr.deps:
        info = d[CppSharedLibInfo]
        direct_hdrs.append(info.hdr)
        direct_sos.append(info.so)
        trans.append(info.transitive_sos)
        args.add("-I" + info.hdr.dirname)
    args.add(ctx.file.src.path)
    args.add("-o", out.path)
    all_sos = depset(direct = direct_sos, transitive = trans)
    seen_dirs = {{}}
    for f in all_sos.to_list():
        d = f.dirname
        if d not in seen_dirs:
            seen_dirs[d] = True
            args.add("-Wl,-rpath-link," + d)
        lib_dir_name = d.split("/")[-1]
        args.add("-Wl,-rpath,$ORIGIN/../" + lib_dir_name)
    for d in ctx.attr.deps:
        info = d[CppSharedLibInfo]
        args.add(info.so.path)
    ctx.actions.run(
        executable = "{gxx_path}",
        arguments = [args],
        inputs = depset(direct = [ctx.file.src] + direct_hdrs, transitive = [all_sos]),
        outputs = [out],
        mnemonic = "GxxBin",
        use_default_shell_env = True,
    )
    return [
        DefaultInfo(
            files = depset([out]),
            executable = out,
            runfiles = ctx.runfiles(transitive_files = all_sos),
        ),
    ]

gauntlet_cpp_bin = rule(
    implementation = _cpp_bin_impl,
    executable = True,
    attrs = {{
        "bin_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [CppSharedLibInfo]),
    }},
)
"""
    )
    for name, kind, deps in targets:
        tdir = libs_dir / name
        deps_str = ", ".join(f'"//libs/{d}:{d}"' for d in deps)
        if kind == "so":
            (tdir / "BUILD.bazel").write_text(
                f'load("//:bazel_cpp.bzl", "gauntlet_cpp_so")\n\n'
                f'gauntlet_cpp_so(\n'
                f'    name = "{name}",\n'
                f'    lib_name = "{name}",\n'
                f'    src = "{name}.cpp",\n'
                f'    hdr = "{name}.hpp",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n'
            )
        else:
            (tdir / "BUILD.bazel").write_text(
                f'load("//:bazel_cpp.bzl", "gauntlet_cpp_bin")\n\n'
                f'gauntlet_cpp_bin(\n'
                f'    name = "{name}",\n'
                f'    bin_name = "{name}",\n'
                f'    src = "main.cpp",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n'
            )

    # 5. Generate Buck2 workspace (Starlark g++ -std=c++20 -O2 shared-lib rules)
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
    (root / "buck_cpp.bzl").write_text(
        f"""CppSharedLibInfo = provider(fields = {{
    "lib_name": provider_field(str),
    "so": provider_field(Artifact),
    "hdr": provider_field(Artifact),
    "transitive_sos": provider_field(list[Artifact]),
    "transitive_names": provider_field(list[str]),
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

def _unique_strs(items):
    seen = {{}}
    out = []
    for s in items:
        if s not in seen:
            seen[s] = True
            out.append(s)
    return out

def _cpp_so_impl(ctx: AnalysisContext) -> list[Provider]:
    so_name = "lib" + ctx.attrs.lib_name + ".so"
    out = ctx.actions.declare_output(so_name)
    cmd = cmd_args([
        "{gxx_path}",
        "-std=c++20", "-O2", "-shared", "-fPIC",
        cmd_args(["-I", ctx.attrs.hdr], delimiter = "", parent = 1),
    ])
    trans = []
    trans_names = []
    for d in ctx.attrs.deps:
        info = d[CppSharedLibInfo]
        cmd.add(cmd_args(["-I", info.hdr], delimiter = "", parent = 1))
        trans.extend(info.transitive_sos)
        trans_names.extend(info.transitive_names)
    trans = _unique_artifacts(trans)
    trans_names = _unique_strs(trans_names)
    cmd.add([ctx.attrs.src, "-o", out.as_output(), "-Wl,-soname," + so_name])
    for s in trans:
        cmd.add(cmd_args(["-Wl,-rpath-link,", s], delimiter = "", parent = 1))
    for n in trans_names:
        cmd.add("-Wl,-rpath,$ORIGIN/../../" + n + "/__" + n + "__")
    for d in ctx.attrs.deps:
        info = d[CppSharedLibInfo]
        cmd.add(info.so)
    ctx.actions.run(cmd, category = "gxx_so", identifier = ctx.attrs.lib_name)
    return [
        DefaultInfo(default_output = out),
        CppSharedLibInfo(
            lib_name = ctx.attrs.lib_name,
            so = out,
            hdr = ctx.attrs.hdr,
            transitive_sos = _unique_artifacts(trans + [out]),
            transitive_names = _unique_strs(trans_names + [ctx.attrs.lib_name]),
        ),
    ]

gauntlet_cpp_so = rule(
    impl = _cpp_so_impl,
    attrs = {{
        "lib_name": attrs.string(),
        "src": attrs.source(),
        "hdr": attrs.source(),
        "deps": attrs.list(attrs.dep(providers = [CppSharedLibInfo]), default = []),
    }},
)

def _cpp_bin_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output(ctx.attrs.bin_name)
    cmd = cmd_args(["{gxx_path}", "-std=c++20", "-O2"])
    trans = []
    trans_names = []
    for d in ctx.attrs.deps:
        info = d[CppSharedLibInfo]
        cmd.add(cmd_args(["-I", info.hdr], delimiter = "", parent = 1))
        trans.extend(info.transitive_sos)
        trans_names.extend(info.transitive_names)
    trans = _unique_artifacts(trans)
    trans_names = _unique_strs(trans_names)
    cmd.add([ctx.attrs.src, "-o", out.as_output()])
    for s in trans:
        cmd.add(cmd_args(["-Wl,-rpath-link,", s], delimiter = "", parent = 1))
    for n in trans_names:
        cmd.add("-Wl,-rpath,$ORIGIN/../../" + n + "/__" + n + "__")
    for d in ctx.attrs.deps:
        info = d[CppSharedLibInfo]
        cmd.add(info.so)
    ctx.actions.run(cmd, category = "gxx_bin", identifier = ctx.attrs.bin_name)
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

gauntlet_cpp_bin = rule(
    impl = _cpp_bin_impl,
    attrs = {{
        "bin_name": attrs.string(),
        "src": attrs.source(),
        "deps": attrs.list(attrs.dep(providers = [CppSharedLibInfo]), default = []),
    }},
)
"""
    )
    for name, kind, deps in targets:
        tdir = libs_dir / name
        deps_str = ", ".join(f'"//libs/{d}:{d}"' for d in deps)
        if kind == "so":
            (tdir / "BUCK").write_text(
                f'load("//:buck_cpp.bzl", "gauntlet_cpp_so")\n\n'
                f'gauntlet_cpp_so(\n'
                f'    name = "{name}",\n'
                f'    lib_name = "{name}",\n'
                f'    src = "{name}.cpp",\n'
                f'    hdr = "{name}.hpp",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )
        else:
            (tdir / "BUCK").write_text(
                f'load("//:buck_cpp.bzl", "gauntlet_cpp_bin")\n\n'
                f'gauntlet_cpp_bin(\n'
                f'    name = "{name}",\n'
                f'    bin_name = "{name}",\n'
                f'    src = "main.cpp",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )

    # 6. Generate pure Nix `default.nix` (20 derivations, 100% offline, exact same g++)
    sh_bin = which_or_none("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "/run/current-system/sw/bin")
    libstdcxx_probe = run_cmd_measured(
        [gxx_path, "-print-file-name=libstdc++.so.6"], root, check=False
    ).stdout.strip()
    libstdcxx_rpath = ""
    if libstdcxx_probe and Path(libstdcxx_probe).exists():
        libstdcxx_rpath = f"-Wl,-rpath,{Path(libstdcxx_probe).resolve().parent}"
    nix_defs = []
    for name, kind, deps in targets:
        dep_list = " ".join(deps)
        if kind == "so":
            nix_defs.append(
                f'  {name} = mkCppLib {{ name = "{name}"; src = ./libs/{name}/{name}.cpp; '
                f'hdr = ./libs/{name}/{name}.hpp; deps = [ {dep_list} ]; }};'
            )
        else:
            nix_defs.append(
                f'  {name} = mkCppBin {{ name = "{name}"; src = ./libs/{name}/main.cpp; deps = [ {dep_list} ]; }};'
            )
    nix_defs_str = "\n".join(nix_defs)
    (root / "default.nix").write_text(
        f"""let
  system = "x86_64-linux";
  gxx = "{gxx_path}";
  hostPath = "{host_path}";
  shBin = "{sh_bin}";

  mkCppLib = {{ name, src, hdr, deps }}:
    derivation {{
      inherit name system src hdr;
      builder = shBin;
      PATH = hostPath;
      depDirs = deps;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out/lib" "$out/include"
          cp "$hdr" "$out/include/${{name}}.hpp"
          INC_FLAGS="-I$out/include"
          LINK_FLAGS=""
          RPATH_FLAGS=""
          for d in $depDirs; do
            INC_FLAGS="$INC_FLAGS -I$d/include"
            for f in "$d"/lib/lib*.so; do
              [ -e "$f" ] || continue
              LINK_FLAGS="$LINK_FLAGS $f"
            done
            RPATH_FLAGS="$RPATH_FLAGS -Wl,-rpath,$d/lib -Wl,-rpath-link,$d/lib"
            if [ -f "$d/trans.dirs" ]; then
              for td in $(cat "$d/trans.dirs"); do
                RPATH_FLAGS="$RPATH_FLAGS -Wl,-rpath,$td/lib -Wl,-rpath-link,$td/lib"
              done
            fi
          done
          printf '%s\\n' $depDirs > "$out/trans.dirs.raw"
          for d in $depDirs; do
            [ -f "$d/trans.dirs" ] && cat "$d/trans.dirs" >> "$out/trans.dirs.raw" || true
          done
          sort -u "$out/trans.dirs.raw" | sed '/^$/d' > "$out/trans.dirs"
          rm -f "$out/trans.dirs.raw"
          "{gxx_path}" -std=c++20 -O2 -shared -fPIC $INC_FLAGS "$src" -o "$out/lib/lib${{name}}.so" -Wl,-soname,"lib${{name}}.so" {libstdcxx_rpath} $RPATH_FLAGS $LINK_FLAGS
        ''
      ];
    }};

  mkCppBin = {{ name, src, deps }}:
    derivation {{
      inherit name system src;
      builder = shBin;
      PATH = hostPath;
      depDirs = deps;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out/bin"
          INC_FLAGS=""
          LINK_FLAGS=""
          RPATH_FLAGS=""
          for d in $depDirs; do
            INC_FLAGS="$INC_FLAGS -I$d/include"
            for f in "$d"/lib/lib*.so; do
              [ -e "$f" ] || continue
              LINK_FLAGS="$LINK_FLAGS $f"
            done
            RPATH_FLAGS="$RPATH_FLAGS -Wl,-rpath,$d/lib -Wl,-rpath-link,$d/lib"
            if [ -f "$d/trans.dirs" ]; then
              for td in $(cat "$d/trans.dirs"); do
                RPATH_FLAGS="$RPATH_FLAGS -Wl,-rpath,$td/lib -Wl,-rpath-link,$td/lib"
              done
            fi
          done
          "{gxx_path}" -std=c++20 -O2 $INC_FLAGS "$src" -o "$out/bin/${{name}}" {libstdcxx_rpath} $RPATH_FLAGS $LINK_FLAGS
        ''
      ];
    }};

{nix_defs_str}
in
{{
  inherit core cpp_app;
}}
"""
    )
    return manifest_path


def mantle_supports_cpp_build(mantle_bin: str, cwd: Path, env: Dict[str, str]) -> bool:
    m = run_cmd_measured([mantle_bin, "elf", "cpp-build", "--help"], cwd, env, check=False)
    return m.returncode == 0


def mantle_supports_daemon_cpp_build(
    mantle_bin: str,
    daemon_sock: Optional[Path],
    cwd: Path,
    env: Dict[str, str],
) -> bool:
    if daemon_sock is None or not daemon_sock.exists():
        return False
    m = run_cmd_measured(
        [mantle_bin, "daemon", "--socket", str(daemon_sock), "cpp-build", "--help"],
        cwd,
        env,
        check=False,
    )
    return m.returncode == 0


class MantleCpp20Builder:
    """Native `mantle daemon cpp-build` / `mantle elf cpp-build` driver with fallback to `abi-diff`."""

    def __init__(
        self,
        ws: Path,
        out_dir: Path,
        manifest_path: Path,
        gxx_bin: str,
        mantle_bin: str,
        targets: List[Tuple[str, str, List[str]]],
        waves: List[List[str]],
        env: Dict[str, str],
        max_workers: int,
        daemon_sock: Optional[Path] = None,
    ) -> None:
        self.ws = ws
        self.out_dir = out_dir
        self.manifest_path = manifest_path
        self.gxx_bin = gxx_bin
        self.mantle_bin = mantle_bin
        self.targets = {name: (kind, deps) for name, kind, deps in targets}
        self.waves = waves
        self.env = env
        self.max_workers = max_workers
        self.daemon_sock = daemon_sock
        self.use_daemon_cpp_build = mantle_supports_daemon_cpp_build(mantle_bin, daemon_sock, ws, env)
        self.use_native_cpp_build = mantle_supports_cpp_build(mantle_bin, ws, env)
        self.src_hashes: Dict[str, str] = {}
        self.last_stats: Dict[str, Any] = {}
        self._daemon_probed = False

    def driver_label(self) -> str:
        if self.use_daemon_cpp_build:
            return "mantle daemon cpp-build (mantled live daemon)"
        if self.use_native_cpp_build:
            return "mantle elf cpp-build (native)"
        return "mantle elf abi-diff fallback (cpp-build subcommand not yet installed)"

    def _source_files(self, name: str, kind: str) -> List[Path]:
        tdir = self.ws / "libs" / name
        if kind == "so":
            return [tdir / f"{name}.cpp", tdir / f"{name}.hpp"]
        return [tdir / "main.cpp"]

    def _inputs_hash(self, name: str, kind: str, deps: List[str]) -> str:
        h = hashlib.sha256()
        for p in self._source_files(name, kind):
            h.update(p.read_bytes())
        for d in deps:
            h.update((self.ws / "libs" / d / f"{d}.hpp").read_bytes())
        return h.hexdigest()

    def _compile_target(self, name: str, kind: str, deps: List[str], out_path: Path) -> RunMeasurement:
        src = (
            self.ws / "libs" / name / f"{name}.cpp"
            if kind == "so"
            else self.ws / "libs" / name / "main.cpp"
        )
        inc_flags = [f"-I{self.ws / 'libs' / name}"] + [f"-I{self.ws / 'libs' / d}" for d in deps]
        link_flags = [f"-l{d}" for d in deps]
        if kind == "so":
            cmd = [
                self.gxx_bin,
                "-std=c++20",
                "-O2",
                "-shared",
                "-fPIC",
                *inc_flags,
                str(src),
                "-o",
                str(out_path),
                f"-Wl,-soname,lib{name}.so",
                f"-L{self.out_dir}",
                f"-Wl,-rpath-link,{self.out_dir}",
                "-Wl,-rpath,$ORIGIN",
                *link_flags,
            ]
        else:
            cmd = [
                self.gxx_bin,
                "-std=c++20",
                "-O2",
                *inc_flags,
                str(src),
                "-o",
                str(out_path),
                f"-L{self.out_dir}",
                f"-Wl,-rpath-link,{self.out_dir}",
                "-Wl,-rpath,$ORIGIN",
                *link_flags,
            ]
        return run_cmd_measured(cmd, self.ws, self.env, check=True)

    def build(self) -> RunMeasurement:
        if self.use_daemon_cpp_build and self.daemon_sock is not None:
            m = run_cmd_measured(
                [
                    self.mantle_bin,
                    "daemon",
                    "--socket",
                    str(self.daemon_sock),
                    "cpp-build",
                    "--manifest",
                    str(self.manifest_path),
                    "--out-dir",
                    str(self.out_dir),
                    "--json",
                ],
                self.ws,
                self.env,
                check=self._daemon_probed,
            )
            if m.returncode == 0:
                self._daemon_probed = True
                try:
                    self.last_stats = json.loads(m.stdout)
                except json.JSONDecodeError:
                    self.last_stats = {"raw_stdout": m.stdout[:500]}
                return m
            # Daemon `cpp-build` not supported on this binary/daemon; gracefully fall back
            self.use_daemon_cpp_build = False

        if self.use_native_cpp_build:
            m = run_cmd_measured(
                [
                    self.mantle_bin,
                    "elf",
                    "cpp-build",
                    "--manifest",
                    str(self.manifest_path),
                    "--out-dir",
                    str(self.out_dir),
                    "--json",
                ],
                self.ws,
                self.env,
                check=True,
            )
            try:
                self.last_stats = json.loads(m.stdout)
            except json.JSONDecodeError:
                self.last_stats = {"raw_stdout": m.stdout[:500]}
            return m

        # Graceful fallback: wave-parallel g++ + real `mantle elf abi-diff --json`
        t0 = time.perf_counter()
        self.out_dir.mkdir(parents=True, exist_ok=True)
        rebuilt = 0
        abi_cutoffs = 0
        abi_breaks = 0
        abi_changed_set = set()
        total_cpu_ms = 0.0
        peak_rss_mib = 0.0

        for wave in self.waves:
            to_build: List[str] = []
            for name in wave:
                kind, deps = self.targets[name]
                out_path = self.out_dir / (f"lib{name}.so" if kind == "so" else name)
                cur_hash = self._inputs_hash(name, kind, deps)
                dep_abi_changed = any(d in abi_changed_set for d in deps)
                if not out_path.exists() or self.src_hashes.get(name) != cur_hash or dep_abi_changed:
                    to_build.append(name)

            if not to_build:
                continue

            def _build_one(name: str) -> Tuple[str, bool, bool, float, float]:
                kind, deps = self.targets[name]
                out_path = self.out_dir / (f"lib{name}.so" if kind == "so" else name)
                cur_hash = self._inputs_hash(name, kind, deps)
                had_prev = out_path.exists() and kind == "so"
                if had_prev:
                    staged = self.out_dir / f"lib{name}.so.new"
                    cm = self._compile_target(name, kind, deps, staged)
                    dm = run_cmd_measured(
                        [self.mantle_bin, "elf", "abi-diff", "--json", str(out_path), str(staged)],
                        self.ws,
                        self.env,
                        check=True,
                    )
                    diff = json.loads(dm.stdout)
                    os.replace(staged, out_path)
                    self.src_hashes[name] = cur_hash
                    cpu_ms = cm.cpu_time_ms + dm.cpu_time_ms
                    rss = max(cm.peak_rss_mib, dm.peak_rss_mib)
                    if diff.get("can_skip_downstream_rebuild"):
                        return (name, False, True, cpu_ms, rss)
                    return (name, True, False, cpu_ms, rss)
                else:
                    cm = self._compile_target(name, kind, deps, out_path)
                    self.src_hashes[name] = cur_hash
                    return (name, True, False, cm.cpu_time_ms, cm.peak_rss_mib)

            if len(to_build) == 1:
                results = [_build_one(to_build[0])]
            else:
                with ThreadPoolExecutor(max_workers=min(self.max_workers, len(to_build))) as pool:
                    results = list(pool.map(_build_one, to_build))

            for name, abi_changed, cutoff, cpu_ms, rss in results:
                rebuilt += 1
                total_cpu_ms += cpu_ms
                if rss > peak_rss_mib:
                    peak_rss_mib = rss
                if abi_changed:
                    abi_changed_set.add(name)
                    if self.targets[name][0] == "so":
                        abi_breaks += 1
                if cutoff:
                    abi_cutoffs += 1

        wall_ms = (time.perf_counter() - t0) * 1000.0
        self.last_stats = {
            "mode": "abi-diff-fallback",
            "rebuilt": rebuilt,
            "total": len(self.targets),
            "abi_cutoffs": abi_cutoffs,
            "abi_breaks": abi_breaks,
        }
        return RunMeasurement(
            wall_ms=wall_ms,
            cpu_time_ms=total_cpu_ms,
            peak_rss_mib=peak_rss_mib,
            returncode=0,
        )


def run_cpp20_gauntlet(
    mantle_bin: str,
    repeats: int,
    json_out: Optional[Path],
) -> Dict[str, Any]:
    gxx_bin = which_or_none("g++")
    if not gxx_bin:
        raise RuntimeError("g++ not found on PATH")
    make_bin = which_or_none("make")
    ninja_bin = which_or_none("ninja")
    buck2_bin = which_or_none("buck2")
    bazel_bin = which_or_none("bazel")
    nix_bin = which_or_none("nix")

    if nix_bin:
        try:
            if "mantle-compat-shim" in Path(nix_bin).read_text(errors="ignore"):
                nix_bin = None
        except OSError:
            pass

    nproc = os.cpu_count() or 8
    nproc_str = str(nproc)
    targets, waves = build_dag_spec()

    scenario_names = [
        "cold_build",
        "noop_incremental",
        "private_cpp_edit_with_new_helper",
        "header_comment_only_edit",
        "breaking_abi_edit",
        "branch_switch_ping_pong",
    ]

    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": nproc,
            "target_count": len(targets),
            "repeats": repeats,
            "tools": {},
        },
        "scenarios": {s: {} for s in scenario_names},
        "verified_outputs": {},
        "notes": {},
    }

    for name, bin_path, ver_args in [
        ("mantle", mantle_bin, ["--version"]),
        ("g++", gxx_bin, ["--version"]),
        ("make", make_bin, ["--version"]),
        ("ninja", ninja_bin, ["--version"]),
        ("buck2", buck2_bin, ["--version"]),
        ("bazel", bazel_bin, ["--version"]),
        ("nix", nix_bin, ["--version"]),
    ]:
        if bin_path:
            m = run_cmd_measured([bin_path] + ver_args, Path.cwd(), check=False)
            line = (m.stdout.strip() or m.stderr.strip()).splitlines()
            results["meta"]["tools"][name] = line[0] if line else "unknown"

    with tempfile.TemporaryDirectory(prefix="mantle-cpp20-gauntlet-") as tmp_str:
        tmp = Path(tmp_str)
        ws = tmp / "workspace"
        manifest_path = generate_workspace(ws, gxx_bin, targets)
        core_hpp = ws / "libs" / "core" / "core.hpp"
        core_cpp = ws / "libs" / "core" / "core.cpp"
        l1_0_cpp = ws / "libs" / "l1_0" / "l1_0.cpp"
        env = os.environ.copy()

        def set_branch_a(private_val: int = 1, helper_id: Optional[int] = None, hdr_comment: str = "branchA") -> None:
            core_hpp.write_text(core_hpp_source(hdr_comment, include_v2=False))
            core_cpp.write_text(core_cpp_source(private_val, extra_helper_id=helper_id, include_v2=False))
            l1_0_cpp.write_text(mid_cpp_source("l1_0", ["core"], call_core_v2=False))

        def set_branch_b(tag: int = 1) -> None:
            core_hpp.write_text(core_hpp_source(f"branchB_{tag}", include_v2=True))
            core_cpp.write_text(core_cpp_source(500 + tag, extra_helper_id=None, include_v2=True))
            l1_0_cpp.write_text(mid_cpp_source("l1_0", ["core"], call_core_v2=True))

        def run_all_6_scenarios(
            tool_key: str,
            build_fn: Callable[[], RunMeasurement],
            verify_fn: Callable[[], int],
            expected_cold: Optional[int] = None,
            on_after_private_edit: Optional[Callable[[], None]] = None,
            on_after_breaking_abi: Optional[Callable[[], None]] = None,
            daemon_rss_fn: Optional[Callable[[], Optional[float]]] = None,
        ) -> int:
            set_branch_a(1, None, "branchA")

            # 1. cold_build
            cold_m = build_fn()
            cold_d_rss = daemon_rss_fn() if daemon_rss_fn is not None else None
            results["scenarios"]["cold_build"][tool_key] = summarize_samples([cold_m], daemon_vmhwm_mib=cold_d_rss)
            cold_val = verify_fn()
            if expected_cold is not None and cold_val != expected_cold:
                raise RuntimeError(
                    f"[{tool_key}] cold_build stdout mismatch: got {cold_val}, expected {expected_cold}"
                )

            # 2. noop_incremental
            results["scenarios"]["noop_incremental"][tool_key] = measure_repeats(
                build_fn, repeats, daemon_rss_fn=daemon_rss_fn
            )
            noop_val = verify_fn()
            if noop_val != cold_val:
                raise RuntimeError(f"[{tool_key}] noop_incremental changed output: {noop_val} != {cold_val}")

            # 3. private_cpp_edit_with_new_helper
            edit_seq = [100]

            def do_private_edit() -> RunMeasurement:
                edit_seq[0] += 1
                core_cpp.write_text(
                    core_cpp_source(edit_seq[0], extra_helper_id=edit_seq[0], include_v2=False)
                )
                m = build_fn()
                if on_after_private_edit:
                    on_after_private_edit()
                return m

            results["scenarios"]["private_cpp_edit_with_new_helper"][tool_key] = measure_repeats(
                do_private_edit, repeats, daemon_rss_fn=daemon_rss_fn
            )
            priv_val = verify_fn()
            if priv_val == cold_val:
                raise RuntimeError(
                    f"[{tool_key}] private_cpp_edit_with_new_helper did NOT update cpp_app output ({priv_val})"
                )

            # 4. header_comment_only_edit
            hdr_seq = [1]

            def do_header_comment_edit() -> RunMeasurement:
                hdr_seq[0] += 1
                core_hpp.write_text(core_hpp_source(f"comment_only_{hdr_seq[0]}", include_v2=False))
                return build_fn()

            results["scenarios"]["header_comment_only_edit"][tool_key] = measure_repeats(
                do_header_comment_edit, repeats, daemon_rss_fn=daemon_rss_fn
            )
            hdr_val = verify_fn()
            if hdr_val != priv_val:
                raise RuntimeError(
                    f"[{tool_key}] header_comment_only_edit altered output: {hdr_val} != {priv_val}"
                )

            # 5. breaking_abi_edit (Branch B: adds core_extra_v2 + l1_0 calls it)
            b_seq = [1]

            def do_breaking_abi() -> RunMeasurement:
                # Reset to Branch A before each timed switch to Branch B if repeating
                if b_seq[0] > 1:
                    set_branch_a(1, None, "branchA")
                    build_fn()
                set_branch_b(b_seq[0])
                b_seq[0] += 1
                m = build_fn()
                if on_after_breaking_abi:
                    on_after_breaking_abi()
                return m

            results["scenarios"]["breaking_abi_edit"][tool_key] = measure_repeats(
                do_breaking_abi, repeats, daemon_rss_fn=daemon_rss_fn
            )
            branch_b_val = verify_fn()
            if branch_b_val in (cold_val, priv_val):
                raise RuntimeError(
                    f"[{tool_key}] breaking_abi_edit did NOT produce distinct Branch B output ({branch_b_val})"
                )

            # 6. branch_switch_ping_pong (Branch B -> Branch A full restoration + exact stdout parity)
            ping_seq = [0]

            def do_branch_switch_to_a() -> RunMeasurement:
                if ping_seq[0] > 0:
                    set_branch_b(10 + ping_seq[0])
                    build_fn()
                ping_seq[0] += 1
                set_branch_a(1, None, "branchA")
                return build_fn()

            results["scenarios"]["branch_switch_ping_pong"][tool_key] = measure_repeats(
                do_branch_switch_to_a, repeats, daemon_rss_fn=daemon_rss_fn
            )
            restored_a_val = verify_fn()
            if restored_a_val != cold_val:
                raise RuntimeError(
                    f"[{tool_key}] branch_switch_ping_pong did NOT restore exact Branch A output: "
                    f"got {restored_a_val}, expected {cold_val}"
                )

            results["verified_outputs"][tool_key] = {
                "branch_a_cold": cold_val,
                "private_edit": priv_val,
                "header_comment": hdr_val,
                "branch_b_breaking_abi": branch_b_val,
                "branch_a_restored": restored_a_val,
                "all_verified": True,
            }
            return cold_val

        # =====================================================================
        # 1. MANTLE (live `mantled` daemon + `mantle daemon cpp-build`, with fallback)
        # =====================================================================
        print("[cpp20-gauntlet] Benchmarking Mantle...", file=sys.stderr)
        mantle_out = ws / "_mantle_out"
        mantle_sock = tmp / "mantled_cpp20.sock"
        mantle_state = tmp / "mantled_cpp20_state"
        mantle_state.mkdir(parents=True, exist_ok=True)
        mantle_daemon: Optional[subprocess.Popen] = None
        daemon_ready = False

        try:
            mantle_daemon = subprocess.Popen(
                [
                    mantle_bin,
                    "serve",
                    "daemon",
                    "--socket",
                    str(mantle_sock),
                    "--state-dir",
                    str(mantle_state),
                ],
                cwd=str(ws),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            for _ in range(100):
                if mantle_sock.exists():
                    daemon_ready = True
                    break
                if mantle_daemon.poll() is not None:
                    break
                time.sleep(0.05)

            builder = MantleCpp20Builder(
                ws,
                mantle_out,
                manifest_path,
                gxx_bin,
                mantle_bin,
                targets,
                waves,
                env,
                nproc,
                daemon_sock=mantle_sock if daemon_ready else None,
            )

            def mantle_daemon_rss() -> Optional[float]:
                if mantle_daemon is not None and mantle_daemon.poll() is None:
                    return read_proc_vmhwm_mib(mantle_daemon.pid)
                return None

            def check_mantle_private_edit() -> None:
                st = builder.last_stats
                if not builder.use_daemon_cpp_build and not builder.use_native_cpp_build:
                    assert st.get("rebuilt") == 1 and st.get("abi_cutoffs") == 1, (
                        f"Expected Mantle ABI cutoff (rebuilt=1, abi_cutoffs=1), got {st}"
                    )
                results["notes"]["mantle_private_edit"] = json.dumps(st)

            def check_mantle_breaking_abi() -> None:
                st = builder.last_stats
                if not builder.use_daemon_cpp_build and not builder.use_native_cpp_build:
                    assert st.get("abi_breaks", 0) >= 1 and st.get("rebuilt", 0) >= 2, (
                        f"Expected Mantle to detect breaking ABI change on libcore.so, got {st}"
                    )
                results["notes"]["mantle_breaking_abi"] = json.dumps(st)

            mantle_cold_val = run_all_6_scenarios(
                "mantle",
                builder.build,
                lambda: verify_cpp_app(mantle_out / "cpp_app", env),
                on_after_private_edit=check_mantle_private_edit,
                on_after_breaking_abi=check_mantle_breaking_abi,
                daemon_rss_fn=mantle_daemon_rss if daemon_ready else None,
            )
            results["notes"]["mantle_driver"] = builder.driver_label()
            final_daemon_rss = mantle_daemon_rss()
            if final_daemon_rss is not None:
                results["notes"]["mantle_daemon_vmhwm_mib"] = f"{final_daemon_rss:.2f}"
        finally:
            if daemon_ready and mantle_sock.exists():
                run_cmd_measured(
                    [mantle_bin, "daemon", "--socket", str(mantle_sock), "stop"],
                    ws,
                    env,
                    check=False,
                )
            if mantle_daemon is not None:
                try:
                    mantle_daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    mantle_daemon.terminate()
                    try:
                        mantle_daemon.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        mantle_daemon.kill()

        # =====================================================================
        # 2. GNU MAKE
        # =====================================================================
        if make_bin:
            print("[cpp20-gauntlet] Benchmarking GNU Make...", file=sys.stderr)
            run_all_6_scenarios(
                "make",
                lambda: run_cmd_measured([make_bin, f"-j{nproc_str}"], ws, env),
                lambda: verify_cpp_app(ws / "_make_out" / "cpp_app", env),
                expected_cold=mantle_cold_val,
            )

        # =====================================================================
        # 3. NINJA
        # =====================================================================
        if ninja_bin:
            print("[cpp20-gauntlet] Benchmarking Ninja...", file=sys.stderr)
            run_all_6_scenarios(
                "ninja",
                lambda: run_cmd_measured([ninja_bin, "-j", nproc_str], ws, env),
                lambda: verify_cpp_app(ws / "_ninja_out" / "cpp_app", env),
                expected_cold=mantle_cold_val,
            )

        # =====================================================================
        # 4. BUCK2
        # =====================================================================
        if buck2_bin:
            print("[cpp20-gauntlet] Benchmarking Buck2...", file=sys.stderr)
            buck_iso = f"cpp20-gauntlet-{os.getpid()}"
            b2 = [buck2_bin, "--isolation-dir", buck_iso]

            def buck2_daemon_rss() -> Optional[float]:
                pid = find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env)
                return read_proc_vmhwm_mib(pid) if pid is not None else None

            def buck2_verify() -> int:
                m = run_cmd_measured(
                    b2 + ["build", "//libs/...", "--show-full-simple-output"], ws, env
                )
                so_dirs = []
                app_path: Optional[Path] = None
                for line in m.stdout.strip().splitlines():
                    p = Path(line.strip())
                    if p.name == "cpp_app":
                        app_path = p
                    elif p.suffix == ".so":
                        so_dirs.append(p.parent)
                assert app_path is not None, f"buck2 cpp_app not found in {m.stdout!r}"
                return verify_cpp_app(app_path, env, extra_ld_dirs=so_dirs)

            try:
                run_all_6_scenarios(
                    "buck2",
                    lambda: run_cmd_measured(b2 + ["build", "//libs/cpp_app:cpp_app"], ws, env),
                    buck2_verify,
                    expected_cold=mantle_cold_val,
                    daemon_rss_fn=buck2_daemon_rss,
                )
            finally:
                run_cmd_measured(b2 + ["kill"], ws, env, check=False)

        # =====================================================================
        # 5. BAZEL 7
        # =====================================================================
        if bazel_bin:
            print("[cpp20-gauntlet] Benchmarking Bazel 7...", file=sys.stderr)
            bazel_out_base = tmp / "bazel_out"
            bazel_disk_cache = tmp / "bazel_disk_cache"
            bazel_disk_cache.mkdir(parents=True, exist_ok=True)
            bz = [bazel_bin, f"--output_user_root={bazel_out_base}", "--nohome_rc"]
            bz_flags = [
                "--noenable_bzlmod",
                "--noshow_progress",
                f"--action_env=PATH={env.get('PATH', '')}",
                f"--disk_cache={bazel_disk_cache}",
                "--remote_download_outputs=all",
            ]

            def bazel_daemon_rss() -> Optional[float]:
                pid = find_bazel_daemon_pid(bz, ws, env)
                return read_proc_vmhwm_mib(pid) if pid is not None else None

            try:
                run_all_6_scenarios(
                    "bazel",
                    lambda: run_cmd_measured(
                        bz + ["build"] + bz_flags + ["//libs/cpp_app:cpp_app"], ws, env
                    ),
                    lambda: verify_cpp_app(ws / "bazel-bin" / "libs" / "cpp_app" / "cpp_app", env),
                    expected_cold=mantle_cold_val,
                    daemon_rss_fn=bazel_daemon_rss,
                )
            finally:
                run_cmd_measured(bz + ["shutdown"], ws, env, check=False)

        # =====================================================================
        # 6. NIX 2.36
        # =====================================================================
        if nix_bin:
            print("[cpp20-gauntlet] Benchmarking Nix 2.36...", file=sys.stderr)
            nix_local_store = tmp / "nix_local_store"
            nix_local_state = tmp / "nix_local_state"
            nix_local_log = tmp / "nix_local_log"
            nix_store_url = (
                f"local?store={nix_local_store}&state={nix_local_state}&log={nix_local_log}"
            )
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
                nproc_str,
            ]
            nix_last_out: List[str] = [""]

            def nix_build() -> RunMeasurement:
                m = run_cmd_measured(
                    nix_base + ["build", "-f", "default.nix", "cpp_app", "--no-link", "--print-out-paths"],
                    ws,
                    env,
                )
                nix_last_out[0] = m.stdout.strip().splitlines()[-1]
                return m

            def nix_verify() -> int:
                out_str = nix_last_out[0]
                p = Path(out_str) / "bin" / "cpp_app"
                if not p.is_file():
                    p = Path(out_str.replace("/nix/store", str(nix_local_store), 1)) / "bin" / "cpp_app"
                return verify_cpp_app(p, env)

            try:
                run_all_6_scenarios(
                    "nix",
                    nix_build,
                    nix_verify,
                    expected_cold=mantle_cold_val,
                )
            finally:
                if nix_local_store.exists():
                    subprocess.run(["chmod", "-R", "u+w", str(nix_local_store)], check=False)

    if json_out:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json.dumps(results, indent=2) + "\n")
    return results


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    lines = [
        f"# Heavy C++20 STL-Template 20-Target `.so` ABI Gauntlet",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Graph**: `libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app` (`{meta['target_count']}` targets, `g++ -std=c++20 -O2 -fPIC -shared`)",
        f"- **Repeats**: `{meta['repeats']}` per warm scenario (100% offline)",
        "",
        "## Tool Versions",
    ]
    for k, v in meta["tools"].items():
        lines.append(f"- **{k}**: `{v}`")
    lines.append("")

    titles = [
        ("cold_build", "1. Cold Build (20 Heavy C++20 STL `.so` Targets + `cpp_app`)"),
        ("noop_incremental", "2. No-Op Incremental Build"),
        ("private_cpp_edit_with_new_helper", "3. Private `.cpp` Edit + New `static` Helper (`STT_FUNC` Size Changes, `.dynsym` Unchanged)"),
        ("header_comment_only_edit", "4. Header Comment-Only Edit in `core.hpp` (`.dynsym` Unchanged)"),
        ("breaking_abi_edit", "5. Breaking ABI Edit (Branch B Adds `core_extra_v2` + `l1_0` Calls It)"),
        ("branch_switch_ping_pong", "6. Branch Switch Ping-Pong (Branch B -> Branch A Restoration)"),
    ]

    for key, title in titles:
        data = results["scenarios"].get(key, {})
        if not data:
            continue
        lines.append(f"## {title}")
        lines.append("")
        lines.append("| Build System | p50 (ms) | p95 (ms) | min (ms) | max (ms) | stddev | Peak RSS (MiB) | CPU (ms) | Rel. |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
        ordered = sorted(data.items(), key=lambda kv: kv[1]["p50_ms"])
        best = ordered[0][1]["p50_ms"] if ordered else 1.0
        for tool, st in ordered:
            ratio = st["p50_ms"] / best if best > 0 else 1.0
            rel = "**1.00x**" if st["p50_ms"] == best else f"{ratio:.2f}x"
            lines.append(
                f"| `{tool}` | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | {st['min_ms']:.2f} | "
                f"{st['max_ms']:.2f} | {st['stddev_ms']:.2f} | {st['peak_rss_mib']:.1f} | "
                f"{st['cpu_time_ms']:.1f} | {rel} |"
            )
        lines.append("")

    if results.get("verified_outputs"):
        lines.append("## End-to-End Runtime `cpp_app` Verification")
        lines.append("")
        lines.append("| Build System | Branch A Cold | Private Edit | Header Comment | Branch B ABI | Branch A Restored | Verified? |")
        lines.append("|---|---:|---:|---:|---:|---:|---|")
        for tool, v in results["verified_outputs"].items():
            lines.append(
                f"| `{tool}` | `{v['branch_a_cold']}` | `{v['private_edit']}` | `{v['header_comment']}` | "
                f"`{v['branch_b_breaking_abi']}` | `{v['branch_a_restored']}` | "
                f"{'PASS' if v['all_verified'] else 'FAIL'} |"
            )
        lines.append("")

    if results.get("notes"):
        lines.append("## Notes")
        for k, v in results["notes"].items():
            lines.append(f"- **{k}**: `{v}`")
        lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Heavy C++20 STL-Template 20-Target .so ABI Gauntlet")
    default_mantle = (
        "/home/brittonr/.local/bin/mantle"
        if Path("/home/brittonr/.local/bin/mantle").is_file()
        else (which_or_none("mantle") or "/home/brittonr/.local/bin/mantle")
    )
    parser.add_argument(
        "--mantle-bin",
        default=default_mantle,
    )
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    results = run_cpp20_gauntlet(args.mantle_bin, args.repeats, args.json_out)
    md = render_markdown(results)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md)
    print(md)


if __name__ == "__main__":
    main()
