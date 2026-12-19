#!/usr/bin/env python3
"""
Mantle Real-World Polyglot, Proc-Macro/build.rs, 1,061+ Crate Monorepo & SLSA-4 Provenance Gauntlet

Implements 4 real-world benchmarks and cryptographic/reproducibility audits:
  1. Polyglot C `.so` -> Rust FFI (`extern "C"`) -> Runnable Binary
     Compares 7 build systems: Mantle (ELF .dynsym ABI cutoff on libnative.so + Rust FFI crates),
     Cargo + build.rs, GNU Make, Ninja, Buck2, Bazel 7, and Nix 2.36.
  2. Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering
     Benchmarks `mantle ide cargo-graph` vs `cargo metadata --format-version 1` and verifies
     exact `proc_macro` and `build_script` target detection.
  3. Real `OnixResearch/mantle` Monorepo Graph Benchmark (1,061+ crates)
     Benchmarks `mantle ide cargo-graph --workspace <repo>` vs
     `cargo metadata --locked --format-version 1 --manifest-path <repo>/Cargo.toml`.
  4. Hermetic Reproducibility & SLSA-4 Provenance Audit
     Launches `mantled`, builds into TWO separate fresh output directories (`out_a`, `out_b`)
     with `full_link: true, stamp_provenance: true`, checks raw linked binary reproducibility,
     verifies embedded `.note.mantle.provenance` Ed25519 signatures via `mantle verify`,
     and proves 1-byte tamper rejection (non-zero exit code).
"""

import argparse
import hashlib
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
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


NUM_FFI_CRATES = 6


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
    peak_rss = max(rss_vals) if rss_vals else 0.0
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
    return out


def measure_repeats(
    fn: Callable[[], RunMeasurement],
    repeats: int,
    daemon_rss_fn: Optional[Callable[[], Optional[float]]] = None,
) -> Dict[str, Any]:
    samples = [fn() for _ in range(repeats)]
    d_rss = daemon_rss_fn() if daemon_rss_fn is not None else None
    return summarize_samples(samples, daemon_vmhwm_mib=d_rss)


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def mantled_rpc(sock_path: Path, req: Dict[str, Any]) -> Tuple[float, Dict[str, Any]]:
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
    if resp.get("status") == "error":
        raise RuntimeError(f"mantled RPC error: {resp}")
    return elapsed_ms, resp


# =============================================================================
# BENCHMARK 1: Polyglot C `.so` -> Rust FFI (`extern "C"`) -> Runnable Binary
# =============================================================================

def native_h_source() -> str:
    return (
        "#ifndef NATIVE_H\n"
        "#define NATIVE_H\n"
        "#include <stdint.h>\n"
        "uint64_t native_mix(uint64_t x);\n"
        "#endif\n"
    )


def native_c_source(private_val: int) -> str:
    return (
        '#include "native.h"\n\n'
        "static __attribute__((noinline)) uint64_t private_round(uint64_t v) {\n"
        f"    return (v * 6364136223846793005ULL + {private_val * 17 + 13}ULL) ^ (v >> 19);\n"
        "}\n\n"
        "uint64_t native_mix(uint64_t x) {\n"
        "    uint64_t acc = x ^ 0x9e3779b97f4a7c15ULL;\n"
        "    for (int i = 0; i < 24; ++i) {\n"
        "        acc = private_round(acc ^ (uint64_t)i);\n"
        "    }\n"
        "    return acc;\n"
        "}\n"
    )


def ffi_crate_source(idx: int) -> str:
    salt = (idx + 1) * 0x1000001B3
    return (
        'extern "C" {\n'
        "    fn native_mix(x: u64) -> u64;\n"
        "}\n\n"
        f"pub fn ffi_{idx}_compute(seed: u64) -> u64 {{\n"
        f"    let mut acc = seed ^ {salt}u64;\n"
        "    for i in 0..8u64 {\n"
        "        let mixed = unsafe { native_mix(acc.wrapping_add(i)) };\n"
        "        acc = acc.wrapping_mul(1315423911).wrapping_add(mixed);\n"
        "    }\n"
        "    acc\n"
        "}\n"
    )


def poly_app_source(ffi_names: List[str]) -> str:
    calls = "\n    ".join(f"acc = acc.wrapping_add({name}::{name}_compute(acc));" for name in ffi_names)
    return (
        "fn main() {\n"
        "    let mut acc = 42u64;\n"
        f"    {calls}\n"
        '    println!("poly_result={acc}");\n'
        "}\n"
    )


def verify_poly_app(
    bin_path: Path,
    env: Optional[Dict[str, str]] = None,
    extra_ld_dirs: Optional[List[Path]] = None,
) -> int:
    if not bin_path.is_file():
        raise RuntimeError(f"Expected runnable poly_app not found: {bin_path}")
    run_env = (env or os.environ).copy()
    if extra_ld_dirs:
        ld_parts = [str(d) for d in extra_ld_dirs]
        if run_env.get("LD_LIBRARY_PATH"):
            ld_parts.append(run_env["LD_LIBRARY_PATH"])
        run_env["LD_LIBRARY_PATH"] = ":".join(ld_parts)
    m = run_cmd_measured([str(bin_path)], bin_path.parent, env=run_env, check=True)
    match = re.search(r"poly_result=(\d+)", m.stdout)
    if not match:
        raise RuntimeError(
            f"Binary {bin_path} did not print 'poly_result=<u64>'. STDOUT={m.stdout!r}"
        )
    return int(match.group(1))


def generate_polyglot_workspace(
    root: Path,
    gcc_path: str,
    rustc_path: str,
    ffi_names: List[str],
) -> None:
    root.mkdir(parents=True, exist_ok=True)
    native_dir = root / "native"
    crates_dir = root / "crates"
    native_dir.mkdir(exist_ok=True)
    crates_dir.mkdir(exist_ok=True)

    # 1. C library source
    (native_dir / "native.h").write_text(native_h_source())
    (native_dir / "native.c").write_text(native_c_source(1))

    # 2. Cargo workspace: native_sys (build.rs compiles libnative.so) -> ffi_0..ffi_5 -> poly_app
    members = ['"crates/native_sys"'] + [f'"crates/{n}"' for n in ffi_names] + ['"crates/poly_app"']
    (root / "Cargo.toml").write_text(
        "[workspace]\nresolver = \"2\"\nmembers = [\n  " + ",\n  ".join(members) + "\n]\n"
    )

    ns_dir = crates_dir / "native_sys"
    (ns_dir / "src").mkdir(parents=True, exist_ok=True)
    (ns_dir / "Cargo.toml").write_text(
        '[package]\nname = "native_sys"\nversion = "0.1.0"\nedition = "2021"\nlinks = "native"\n'
    )
    (ns_dir / "src" / "lib.rs").write_text("pub fn linked() -> bool { true }\n")
    (ns_dir / "build.rs").write_text(
        f"""use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {{
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let native_dir = manifest_dir.parent().unwrap().parent().unwrap().join("native");
    let src = native_dir.join("native.c");
    let hdr = native_dir.join("native.h");
    println!("cargo:rerun-if-changed={{}}", src.display());
    println!("cargo:rerun-if-changed={{}}", hdr.display());
    let so_path = out_dir.join("libnative.so");
    let status = Command::new("{gcc_path}")
        .args(["-O2", "-shared", "-fPIC", "-I"])
        .arg(&native_dir)
        .arg(&src)
        .arg("-o")
        .arg(&so_path)
        .arg("-Wl,-soname,libnative.so")
        .status()
        .expect("failed to run gcc");
    assert!(status.success(), "gcc failed compiling libnative.so");
    println!("cargo:rustc-link-search=native={{}}", out_dir.display());
    println!("cargo:rustc-link-lib=dylib=native");
    println!("cargo:rpath={{}}", out_dir.display());
}}
"""
    )

    for idx, name in enumerate(ffi_names):
        cdir = crates_dir / name
        (cdir / "src").mkdir(parents=True, exist_ok=True)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[dependencies]\nnative_sys = { path = "../native_sys" }\n'
        )
        (cdir / "src" / "lib.rs").write_text(ffi_crate_source(idx))

    app_dir = crates_dir / "poly_app"
    (app_dir / "src").mkdir(parents=True, exist_ok=True)
    dep_lines = "\n".join(
        ['native_sys = { path = "../native_sys" }']
        + [f'{n} = {{ path = "../{n}" }}' for n in ffi_names]
    )
    (app_dir / "Cargo.toml").write_text(
        '[package]\nname = "poly_app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        f"[dependencies]\n{dep_lines}\n"
    )
    (app_dir / "build.rs").write_text(
        """use std::env;
fn main() {
    if let Ok(rpath) = env::var("DEP_NATIVE_RPATH") {
        println!("cargo:rustc-link-search=native={rpath}");
        println!("cargo:rustc-link-lib=dylib=native");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{rpath}");
    }
}
"""
    )
    (app_dir / "src" / "main.rs").write_text(poly_app_source(ffi_names))

    # 3. GNU Makefile
    mk_lines = [
        f"CC := {gcc_path}",
        f"RUSTC := {rustc_path}",
        "OUT := _make_out",
        ".PHONY: all clean",
        "all: $(OUT)/poly_app",
        "$(OUT):",
        "\t@mkdir -p $(OUT)",
        "clean:",
        "\t@rm -rf $(OUT)",
        "$(OUT)/libnative.so: native/native.c native/native.h | $(OUT)",
        "\t@$(CC) -O2 -shared -fPIC -Inative native/native.c -o $@ -Wl,-soname,libnative.so",
    ]
    for name in ffi_names:
        mk_lines.append(f"$(OUT)/lib{name}.rlib: crates/{name}/src/lib.rs $(OUT)/libnative.so | $(OUT)")
        mk_lines.append(
            f"\t@$(RUSTC) --edition 2021 --crate-type lib --crate-name {name} $< -o $@"
        )
    ffi_rlibs = " ".join(f"$(OUT)/lib{n}.rlib" for n in ffi_names)
    ffi_externs = " ".join(f"--extern {n}=$(OUT)/lib{n}.rlib" for n in ffi_names)
    mk_lines.append(f"$(OUT)/poly_app: crates/poly_app/src/main.rs {ffi_rlibs} $(OUT)/libnative.so | $(OUT)")
    mk_lines.append(
        f"\t@$(RUSTC) --edition 2021 --crate-type bin --crate-name poly_app $< -o $@ "
        f"-L dependency=$(OUT) -L native=$(OUT) -l dylib=native "
        f"-C link-arg=-Wl,-rpath,'$$ORIGIN' {ffi_externs}"
    )
    (root / "Makefile").write_text("\n".join(mk_lines) + "\n")

    # 4. Ninja build.ninja
    ninja_lines = [
        f"cc = {gcc_path}",
        f"rustc = {rustc_path}",
        "builddir = _ninja_out",
        "",
        "rule cc_so",
        "  command = $cc -O2 -shared -fPIC -Inative $in -o $out -Wl,-soname,libnative.so",
        "  description = CC SO libnative.so",
        "",
        "rule rustc_lib",
        "  command = $rustc --edition 2021 --crate-type lib --crate-name $cname $in -o $out",
        "  description = RUSTC LIB $cname",
        "",
        "rule rustc_bin",
        "  command = $rustc --edition 2021 --crate-type bin --crate-name poly_app $in -o $out -L dependency=_ninja_out -L native=_ninja_out -l dylib=native -C link-arg=-Wl,-rpath,'$$ORIGIN' $externs",
        "  description = RUSTC BIN poly_app",
        "",
        "build _ninja_out/libnative.so: cc_so native/native.c | native/native.h",
    ]
    for name in ffi_names:
        ninja_lines.append(
            f"build _ninja_out/lib{name}.rlib: rustc_lib crates/{name}/src/lib.rs | _ninja_out/libnative.so"
        )
        ninja_lines.append(f"  cname = {name}")
    ninja_rlibs = " ".join(f"_ninja_out/lib{n}.rlib" for n in ffi_names)
    ninja_externs = " ".join(f"--extern {n}=_ninja_out/lib{n}.rlib" for n in ffi_names)
    ninja_lines.append(
        f"build _ninja_out/poly_app: rustc_bin crates/poly_app/src/main.rs | {ninja_rlibs} _ninja_out/libnative.so"
    )
    ninja_lines.append(f"  externs = {ninja_externs}")
    ninja_lines.append("default _ninja_out/poly_app")
    (root / "build.ninja").write_text("\n".join(ninja_lines) + "\n")

    # 5. Bazel 7 workspace
    (root / "WORKSPACE").write_text('workspace(name = "polyglot_gauntlet")\n')
    (root / "BUILD.bazel").write_text("# Root\n")
    (root / "bazel_poly.bzl").write_text(
        f"""NativeSoInfo = provider(fields = ["so", "hdr"])
RustLibInfo = provider(fields = ["crate_name", "rlib", "native_so"])

def _c_so_impl(ctx):
    out = ctx.actions.declare_file("libnative.so")
    ctx.actions.run(
        executable = "{gcc_path}",
        arguments = ["-O2", "-shared", "-fPIC", "-I" + ctx.file.hdr.dirname, ctx.file.src.path, "-o", out.path, "-Wl,-soname,libnative.so"],
        inputs = [ctx.file.src, ctx.file.hdr],
        outputs = [out],
        mnemonic = "GccNativeSo",
        use_default_shell_env = True,
    )
    return [DefaultInfo(files = depset([out])), NativeSoInfo(so = out, hdr = ctx.file.hdr)]

poly_c_so = rule(
    implementation = _c_so_impl,
    attrs = {{
        "src": attr.label(allow_single_file = True, mandatory = True),
        "hdr": attr.label(allow_single_file = True, mandatory = True),
    }},
)

def _rust_ffi_lib_impl(ctx):
    out = ctx.actions.declare_file("lib" + ctx.attr.crate_name + ".rlib")
    nso = ctx.attr.native_dep[NativeSoInfo].so
    ctx.actions.run(
        executable = "{rustc_path}",
        arguments = ["--edition", "2021", "--crate-type", "lib", "--crate-name", ctx.attr.crate_name, ctx.file.src.path, "-o", out.path],
        inputs = [ctx.file.src, nso],
        outputs = [out],
        mnemonic = "RustcFfiLib",
    )
    return [DefaultInfo(files = depset([out])), RustLibInfo(crate_name = ctx.attr.crate_name, rlib = out, native_so = nso)]

poly_rust_lib = rule(
    implementation = _rust_ffi_lib_impl,
    attrs = {{
        "crate_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "native_dep": attr.label(providers = [NativeSoInfo], mandatory = True),
    }},
)

def _rust_poly_bin_impl(ctx):
    out = ctx.actions.declare_file("poly_app")
    nso = ctx.attr.native_dep[NativeSoInfo].so
    args = ctx.actions.args()
    args.add_all(["--edition", "2021", "--crate-type", "bin", "--crate-name", "poly_app", ctx.file.src.path, "-o", out.path])
    args.add("-L", "native=" + nso.dirname)
    args.add("-l", "dylib=native")
    args.add("-C", "link-arg=-Wl,-rpath,$ORIGIN/../../native")
    rlibs = []
    seen_dirs = {{}}
    for d in ctx.attr.deps:
        info = d[RustLibInfo]
        rlibs.append(info.rlib)
        args.add("--extern", info.crate_name + "=" + info.rlib.path)
        if info.rlib.dirname not in seen_dirs:
            seen_dirs[info.rlib.dirname] = True
            args.add("-L", "dependency=" + info.rlib.dirname)
    ctx.actions.run(
        executable = "{rustc_path}",
        arguments = [args],
        inputs = [ctx.file.src, nso] + rlibs,
        outputs = [out],
        mnemonic = "RustcPolyBin",
        use_default_shell_env = True,
    )
    return [DefaultInfo(files = depset([out]), executable = out)]

poly_rust_bin = rule(
    implementation = _rust_poly_bin_impl,
    executable = True,
    attrs = {{
        "src": attr.label(allow_single_file = True, mandatory = True),
        "native_dep": attr.label(providers = [NativeSoInfo], mandatory = True),
        "deps": attr.label_list(providers = [RustLibInfo]),
    }},
)
"""
    )
    (native_dir / "BUILD.bazel").write_text(
        'load("//:bazel_poly.bzl", "poly_c_so")\n'
        'poly_c_so(name = "native", src = "native.c", hdr = "native.h", visibility = ["//visibility:public"])\n'
    )
    for name in ffi_names:
        (crates_dir / name / "BUILD.bazel").write_text(
            'load("//:bazel_poly.bzl", "poly_rust_lib")\n'
            f'poly_rust_lib(name = "{name}", crate_name = "{name}", src = "src/lib.rs", native_dep = "//native:native", visibility = ["//visibility:public"])\n'
        )
    bz_deps = ", ".join(f'"//crates/{n}:{n}"' for n in ffi_names)
    (app_dir / "BUILD.bazel").write_text(
        'load("//:bazel_poly.bzl", "poly_rust_bin")\n'
        f'poly_rust_bin(name = "poly_app", src = "src/main.rs", native_dep = "//native:native", deps = [{bz_deps}], visibility = ["//visibility:public"])\n'
    )

    # 6. Buck2 workspace
    (root / ".buckroot").write_text("")
    (root / ".buckconfig").write_text(
        "[repositories]\nroot = .\n\n[build]\nexecution_platforms = //platforms:default_exec\n"
    )
    (root / "platforms").mkdir(exist_ok=True)
    (root / "platforms" / "defs.bzl").write_text(
        """def _platform_impl(ctx):
    cfg = ConfigurationInfo(constraints = {}, values = {})
    exec_plat = ExecutionPlatformInfo(
        label = ctx.label.raw_target(),
        configuration = cfg,
        executor_config = CommandExecutorConfig(local_enabled = True, remote_enabled = False),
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
    (root / "buck_poly.bzl").write_text(
        f"""NativeSoInfo = provider(fields = {{"so": provider_field(Artifact), "hdr": provider_field(Artifact)}})
RustLibInfo = provider(fields = {{"crate_name": provider_field(str), "rlib": provider_field(Artifact)}})

def _c_so_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("libnative.so")
    cmd = cmd_args([
        "{gcc_path}", "-O2", "-shared", "-fPIC",
        cmd_args(["-I", ctx.attrs.hdr], delimiter = "", parent = 1),
        ctx.attrs.src, "-o", out.as_output(), "-Wl,-soname,libnative.so",
    ])
    ctx.actions.run(cmd, category = "gcc_so", identifier = "native")
    return [DefaultInfo(default_output = out), NativeSoInfo(so = out, hdr = ctx.attrs.hdr)]

poly_c_so = rule(
    impl = _c_so_impl,
    attrs = {{"src": attrs.source(), "hdr": attrs.source()}},
)

def _rust_ffi_lib_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("lib" + ctx.attrs.crate_name + ".rlib")
    nso = ctx.attrs.native_dep[NativeSoInfo].so
    cmd = cmd_args([
        "{rustc_path}", "--edition", "2021", "--crate-type", "lib",
        "--crate-name", ctx.attrs.crate_name, ctx.attrs.src, "-o", out.as_output(),
    ], hidden = [nso])
    ctx.actions.run(cmd, category = "rustc_lib", identifier = ctx.attrs.crate_name)
    return [DefaultInfo(default_output = out), RustLibInfo(crate_name = ctx.attrs.crate_name, rlib = out)]

poly_rust_lib = rule(
    impl = _rust_ffi_lib_impl,
    attrs = {{
        "crate_name": attrs.string(),
        "src": attrs.source(),
        "native_dep": attrs.dep(providers = [NativeSoInfo]),
    }},
)

def _rust_poly_bin_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("poly_app")
    nso = ctx.attrs.native_dep[NativeSoInfo].so
    cmd = cmd_args([
        "{rustc_path}", "--edition", "2021", "--crate-type", "bin", "--crate-name", "poly_app",
        ctx.attrs.src, "-o", out.as_output(),
        "-L", cmd_args(["native=", nso], delimiter = "", parent = 1),
        "-l", "dylib=native",
    ], hidden = [nso])
    for d in ctx.attrs.deps:
        info = d[RustLibInfo]
        cmd.add(["--extern", cmd_args([info.crate_name, "=", info.rlib], delimiter = "")])
        cmd.add(["-L", cmd_args(["dependency=", info.rlib], delimiter = "", parent = 1)])
    ctx.actions.run(cmd, category = "rustc_bin", identifier = "poly_app")
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

poly_rust_bin = rule(
    impl = _rust_poly_bin_impl,
    attrs = {{
        "src": attrs.source(),
        "native_dep": attrs.dep(providers = [NativeSoInfo]),
        "deps": attrs.list(attrs.dep(providers = [RustLibInfo]), default = []),
    }},
)
"""
    )
    (native_dir / "BUCK").write_text(
        'load("//:buck_poly.bzl", "poly_c_so")\n'
        'poly_c_so(name = "native", src = "native.c", hdr = "native.h", visibility = ["PUBLIC"])\n'
    )
    for name in ffi_names:
        (crates_dir / name / "BUCK").write_text(
            'load("//:buck_poly.bzl", "poly_rust_lib")\n'
            f'poly_rust_lib(name = "{name}", crate_name = "{name}", src = "src/lib.rs", native_dep = "//native:native", visibility = ["PUBLIC"])\n'
        )
    (app_dir / "BUCK").write_text(
        'load("//:buck_poly.bzl", "poly_rust_bin")\n'
        f'poly_rust_bin(name = "poly_app", src = "src/main.rs", native_dep = "//native:native", deps = [{bz_deps}], visibility = ["PUBLIC"])\n'
    )

    # 7. Pure Nix default.nix
    sh_bin = which_or_none("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "/run/current-system/sw/bin")
    nix_ffi_defs = "\n".join(
        f'  {n} = mkFfiLib {{ name = "{n}"; src = ./crates/{n}/src/lib.rs; nativeLib = native; }};'
        for n in ffi_names
    )
    nix_ffi_list = " ".join(ffi_names)
    (root / "default.nix").write_text(
        f"""let
  system = "x86_64-linux";
  hostPath = "{host_path}";
  shBin = "{sh_bin}";

  native = derivation {{
    name = "native";
    inherit system;
    builder = shBin;
    PATH = hostPath;
    src = ./native/native.c;
    hdr = ./native/native.h;
    args = [
      "-c"
      ''
        set -e
        mkdir -p "$out/lib" "$out/include"
        cp "$hdr" "$out/include/native.h"
        "{gcc_path}" -O2 -shared -fPIC -I"$out/include" "$src" -o "$out/lib/libnative.so" -Wl,-soname,libnative.so
      ''
    ];
  }};

  mkFfiLib = {{ name, src, nativeLib }}:
    derivation {{
      inherit name system src nativeLib;
      builder = shBin;
      PATH = hostPath;
      args = [
        "-c"
        ''
          set -e
          mkdir -p "$out"
          # Track nativeLib dependency in derivation closure
          test -f "$nativeLib/lib/libnative.so"
          "{rustc_path}" --edition 2021 --crate-type lib --crate-name "$name" "$src" -o "$out/lib${{name}}.rlib"
        ''
      ];
    }};

{nix_ffi_defs}

  poly_app = derivation {{
    name = "poly_app";
    inherit system;
    builder = shBin;
    PATH = hostPath;
    src = ./crates/poly_app/src/main.rs;
    nativeLib = native;
    ffiLibs = [ {nix_ffi_list} ];
    args = [
      "-c"
      ''
        set -e
        mkdir -p "$out/bin"
        EXTERN_FLAGS=""
        L_FLAGS=""
        for d in $ffiLibs; do
          for f in "$d"/lib*.rlib; do
            [ -e "$f" ] || continue
            base=$(basename "$f")
            cname=''${{base#lib}}
            cname=''${{cname%.rlib}}
            EXTERN_FLAGS="$EXTERN_FLAGS --extern $cname=$f"
          done
          L_FLAGS="$L_FLAGS -L dependency=$d"
        done
        "{rustc_path}" --edition 2021 --crate-type bin --crate-name poly_app "$src" -o "$out/bin/poly_app" \
          $L_FLAGS -L "native=$nativeLib/lib" -l dylib=native \
          -C "link-arg=-Wl,-rpath,$nativeLib/lib" $EXTERN_FLAGS
      ''
    ];
  }};
in
{{
  inherit native poly_app;
}}
"""
    )


class MantlePolyglotBuilder:
    """Polyglot C .so + Rust FFI builder with ELF64 `.dynsym` ABI early cutoff via `mantle elf abi-diff`."""

    def __init__(
        self,
        ws: Path,
        out_dir: Path,
        gcc_bin: str,
        rustc_bin: str,
        mantle_bin: str,
        ffi_names: List[str],
        env: Dict[str, str],
        max_workers: int,
    ) -> None:
        self.ws = ws
        self.out_dir = out_dir
        self.gcc_bin = gcc_bin
        self.rustc_bin = rustc_bin
        self.mantle_bin = mantle_bin
        self.ffi_names = ffi_names
        self.env = env
        self.max_workers = max_workers
        self.hashes: Dict[str, str] = {}
        self.last_stats: Dict[str, Any] = {}

    def _hash_files(self, paths: List[Path]) -> str:
        h = hashlib.sha256()
        for p in paths:
            h.update(p.read_bytes())
        return h.hexdigest()

    def build(self) -> RunMeasurement:
        t0 = time.perf_counter()
        self.out_dir.mkdir(parents=True, exist_ok=True)
        total_cpu_ms = 0.0
        peak_rss_mib = 0.0
        rebuilt_c = 0
        rebuilt_rust = 0
        abi_cutoff = False

        # Wave 1: C shared library libnative.so
        native_so = self.out_dir / "libnative.so"
        native_c = self.ws / "native" / "native.c"
        native_h = self.ws / "native" / "native.h"
        native_hash = self._hash_files([native_c, native_h])
        native_abi_changed = False

        if not native_so.exists() or self.hashes.get("native") != native_hash:
            rebuilt_c = 1
            if native_so.exists():
                staged = self.out_dir / "libnative.so.new"
                cm = run_cmd_measured(
                    [
                        self.gcc_bin,
                        "-O2",
                        "-shared",
                        "-fPIC",
                        f"-I{self.ws / 'native'}",
                        str(native_c),
                        "-o",
                        str(staged),
                        "-Wl,-soname,libnative.so",
                    ],
                    self.ws,
                    self.env,
                )
                dm = run_cmd_measured(
                    [self.mantle_bin, "elf", "abi-diff", "--json", str(native_so), str(staged)],
                    self.ws,
                    self.env,
                )
                diff = json.loads(dm.stdout)
                os.replace(staged, native_so)
                total_cpu_ms += cm.cpu_time_ms + dm.cpu_time_ms
                peak_rss_mib = max(peak_rss_mib, cm.peak_rss_mib, dm.peak_rss_mib)
                if diff.get("can_skip_downstream_rebuild"):
                    abi_cutoff = True
                    native_abi_changed = False
                else:
                    native_abi_changed = True
            else:
                cm = run_cmd_measured(
                    [
                        self.gcc_bin,
                        "-O2",
                        "-shared",
                        "-fPIC",
                        f"-I{self.ws / 'native'}",
                        str(native_c),
                        "-o",
                        str(native_so),
                        "-Wl,-soname,libnative.so",
                    ],
                    self.ws,
                    self.env,
                )
                total_cpu_ms += cm.cpu_time_ms
                peak_rss_mib = max(peak_rss_mib, cm.peak_rss_mib)
                native_abi_changed = True
            self.hashes["native"] = native_hash

        # Wave 2: 6 Rust FFI crates (skipped completely when libnative.so ABI is unchanged!)
        ffi_to_build = []
        for name in self.ffi_names:
            src = self.ws / "crates" / name / "src" / "lib.rs"
            rlib = self.out_dir / f"lib{name}.rlib"
            h = self._hash_files([src])
            if not rlib.exists() or self.hashes.get(name) != h or native_abi_changed:
                ffi_to_build.append((name, src, rlib, h))

        ffi_changed = False
        if ffi_to_build:
            def _compile_ffi(item: Tuple[str, Path, Path, str]) -> Tuple[str, str, RunMeasurement]:
                name, src, rlib, h = item
                m = run_cmd_measured(
                    [
                        self.rustc_bin,
                        "--edition",
                        "2021",
                        "--crate-type",
                        "lib",
                        "--crate-name",
                        name,
                        str(src),
                        "-o",
                        str(rlib),
                    ],
                    self.ws,
                    self.env,
                )
                return (name, h, m)

            with ThreadPoolExecutor(max_workers=min(self.max_workers, len(ffi_to_build))) as pool:
                for name, h, m in pool.map(_compile_ffi, ffi_to_build):
                    self.hashes[name] = h
                    rebuilt_rust += 1
                    ffi_changed = True
                    total_cpu_ms += m.cpu_time_ms
                    peak_rss_mib = max(peak_rss_mib, m.peak_rss_mib)

        # Wave 3: poly_app binary (skipped completely when libnative.so ABI & ffi crates unchanged!)
        app_src = self.ws / "crates" / "poly_app" / "src" / "main.rs"
        app_bin = self.out_dir / "poly_app"
        app_h = self._hash_files([app_src])
        if not app_bin.exists() or self.hashes.get("poly_app") != app_h or ffi_changed or native_abi_changed:
            cmd = [
                self.rustc_bin,
                "--edition",
                "2021",
                "--crate-type",
                "bin",
                "--crate-name",
                "poly_app",
                str(app_src),
                "-o",
                str(app_bin),
                "-L",
                f"dependency={self.out_dir}",
                "-L",
                f"native={self.out_dir}",
                "-l",
                "dylib=native",
                "-C",
                "link-arg=-Wl,-rpath,$ORIGIN",
            ]
            for name in self.ffi_names:
                cmd.extend(["--extern", f"{name}={self.out_dir / f'lib{name}.rlib'}"])
            m = run_cmd_measured(cmd, self.ws, self.env)
            self.hashes["poly_app"] = app_h
            rebuilt_rust += 1
            total_cpu_ms += m.cpu_time_ms
            peak_rss_mib = max(peak_rss_mib, m.peak_rss_mib)

        wall_ms = (time.perf_counter() - t0) * 1000.0
        self.last_stats = {
            "rebuilt_c": rebuilt_c,
            "rebuilt_rust": rebuilt_rust,
            "abi_cutoff": abi_cutoff,
            "skipped_rust_targets": (len(self.ffi_names) + 1) - rebuilt_rust,
        }
        return RunMeasurement(
            wall_ms=wall_ms,
            cpu_time_ms=total_cpu_ms,
            peak_rss_mib=peak_rss_mib,
            returncode=0,
        )


def run_polyglot_benchmark(
    tmp: Path,
    mantle_bin: str,
    gcc_bin: str,
    rustc_bin: str,
    cargo_bin: Optional[str],
    make_bin: Optional[str],
    ninja_bin: Optional[str],
    buck2_bin: Optional[str],
    bazel_bin: Optional[str],
    nix_bin: Optional[str],
    repeats: int,
    nproc: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    ws = tmp / "polyglot_ws"
    ffi_names = [f"ffi_{i}" for i in range(NUM_FFI_CRATES)]
    generate_polyglot_workspace(ws, gcc_bin, rustc_bin, ffi_names)
    native_c = ws / "native" / "native.c"
    nproc_str = str(nproc)

    out: Dict[str, Any] = {
        "graph": f"libnative.so (C) -> {NUM_FFI_CRATES} Rust FFI crates -> poly_app",
        "scenarios": {
            "cold_build": {},
            "noop_incremental": {},
            "private_c_lib_edit": {},
        },
        "verified_outputs": {},
        "notes": {},
    }

    def run_tool_3(
        tool_key: str,
        build_fn: Callable[[], RunMeasurement],
        verify_fn: Callable[[], int],
        expected_cold: Optional[int] = None,
        on_after_edit: Optional[Callable[[], None]] = None,
        daemon_rss_fn: Optional[Callable[[], Optional[float]]] = None,
    ) -> int:
        native_c.write_text(native_c_source(1))
        cold_m = build_fn()
        cold_d_rss = daemon_rss_fn() if daemon_rss_fn is not None else None
        out["scenarios"]["cold_build"][tool_key] = summarize_samples([cold_m], daemon_vmhwm_mib=cold_d_rss)
        cold_val = verify_fn()
        if expected_cold is not None and cold_val != expected_cold:
            raise RuntimeError(f"[polyglot:{tool_key}] cold stdout mismatch: {cold_val} != {expected_cold}")

        out["scenarios"]["noop_incremental"][tool_key] = measure_repeats(
            build_fn, repeats, daemon_rss_fn=daemon_rss_fn
        )

        edit_seq = [100]

        def do_edit() -> RunMeasurement:
            edit_seq[0] += 1
            native_c.write_text(native_c_source(edit_seq[0]))
            m = build_fn()
            if on_after_edit:
                on_after_edit()
            return m

        out["scenarios"]["private_c_lib_edit"][tool_key] = measure_repeats(
            do_edit, repeats, daemon_rss_fn=daemon_rss_fn
        )
        edit_val = verify_fn()
        if edit_val == cold_val:
            raise RuntimeError(f"[polyglot:{tool_key}] poly_app did not update after native.c edit")
        out["verified_outputs"][tool_key] = {
            "cold_result": cold_val,
            "after_edit_result": edit_val,
            "changed": True,
        }
        native_c.write_text(native_c_source(1))
        return cold_val

    # 1. Mantle
    print("[realworld:polyglot] Benchmarking Mantle...", file=sys.stderr)
    mantle_out = ws / "_mantle_out"
    m_builder = MantlePolyglotBuilder(ws, mantle_out, gcc_bin, rustc_bin, mantle_bin, ffi_names, env, nproc)

    def check_mantle_edit() -> None:
        st = m_builder.last_stats
        assert st["rebuilt_c"] == 1 and st["rebuilt_rust"] == 0 and st["abi_cutoff"], (
            f"Expected Mantle polyglot ABI cutoff (rebuilt_c=1, rebuilt_rust=0), got {st}"
        )
        out["notes"]["mantle_polyglot_cutoff"] = json.dumps(st)

    mantle_cold = run_tool_3(
        "mantle",
        m_builder.build,
        lambda: verify_poly_app(mantle_out / "poly_app", env),
        on_after_edit=check_mantle_edit,
    )

    # 2. Cargo + build.rs
    if cargo_bin:
        print("[realworld:polyglot] Benchmarking Cargo + build.rs...", file=sys.stderr)
        cargo_target = tmp / "polyglot_cargo_target"
        cenv = env.copy()
        cenv["CARGO_TARGET_DIR"] = str(cargo_target)
        run_tool_3(
            "cargo_build_rs",
            lambda: run_cmd_measured([cargo_bin, "build", "--offline", "-q"], ws, cenv),
            lambda: verify_poly_app(cargo_target / "debug" / "poly_app", cenv),
            expected_cold=mantle_cold,
        )

    # 3. GNU Make
    if make_bin:
        print("[realworld:polyglot] Benchmarking GNU Make...", file=sys.stderr)
        run_tool_3(
            "make",
            lambda: run_cmd_measured([make_bin, f"-j{nproc_str}"], ws, env),
            lambda: verify_poly_app(ws / "_make_out" / "poly_app", env),
            expected_cold=mantle_cold,
        )

    # 4. Ninja
    if ninja_bin:
        print("[realworld:polyglot] Benchmarking Ninja...", file=sys.stderr)
        run_tool_3(
            "ninja",
            lambda: run_cmd_measured([ninja_bin, "-j", nproc_str], ws, env),
            lambda: verify_poly_app(ws / "_ninja_out" / "poly_app", env),
            expected_cold=mantle_cold,
        )

    # 5. Buck2
    if buck2_bin:
        print("[realworld:polyglot] Benchmarking Buck2...", file=sys.stderr)
        buck_iso = f"polyglot-gauntlet-{os.getpid()}"
        b2 = [buck2_bin, "--isolation-dir", buck_iso]

        def buck2_daemon_rss() -> Optional[float]:
            pid = find_buck2_daemon_pid(buck2_bin, buck_iso, ws, env)
            return read_proc_vmhwm_mib(pid) if pid is not None else None

        def buck2_verify() -> int:
            m = run_cmd_measured(
                b2 + ["build", "//native:native", "//crates/poly_app:poly_app", "--show-full-simple-output"],
                ws,
                env,
            )
            so_dirs = []
            app_path: Optional[Path] = None
            for line in m.stdout.strip().splitlines():
                p = Path(line.strip())
                if p.name == "poly_app":
                    app_path = p
                elif p.suffix == ".so":
                    so_dirs.append(p.parent)
            assert app_path is not None, f"buck2 poly_app not found in {m.stdout!r}"
            return verify_poly_app(app_path, env, extra_ld_dirs=so_dirs)

        try:
            run_tool_3(
                "buck2",
                lambda: run_cmd_measured(b2 + ["build", "//crates/poly_app:poly_app"], ws, env),
                buck2_verify,
                expected_cold=mantle_cold,
                daemon_rss_fn=buck2_daemon_rss,
            )
        finally:
            run_cmd_measured(b2 + ["kill"], ws, env, check=False)

    # 6. Bazel 7
    if bazel_bin:
        print("[realworld:polyglot] Benchmarking Bazel 7...", file=sys.stderr)
        bz_root = tmp / "poly_bazel_out"
        bz_disk_cache = tmp / "poly_bazel_disk_cache"
        bz_disk_cache.mkdir(parents=True, exist_ok=True)
        bz = [bazel_bin, f"--output_user_root={bz_root}", "--nohome_rc"]
        bz_flags = [
            "--noenable_bzlmod",
            "--noshow_progress",
            f"--action_env=PATH={env.get('PATH', '')}",
            f"--disk_cache={bz_disk_cache}",
            "--remote_download_outputs=all",
        ]

        def bazel_daemon_rss() -> Optional[float]:
            pid = find_bazel_daemon_pid(bz, ws, env)
            return read_proc_vmhwm_mib(pid) if pid is not None else None

        try:
            run_tool_3(
                "bazel",
                lambda: run_cmd_measured(
                    bz + ["build"] + bz_flags + ["//crates/poly_app:poly_app"], ws, env
                ),
                lambda: verify_poly_app(ws / "bazel-bin" / "crates" / "poly_app" / "poly_app", env),
                expected_cold=mantle_cold,
                daemon_rss_fn=bazel_daemon_rss,
            )
        finally:
            run_cmd_measured(bz + ["shutdown"], ws, env, check=False)

    # 7. Nix 2.36
    if nix_bin:
        print("[realworld:polyglot] Benchmarking Nix 2.36...", file=sys.stderr)
        nix_store = tmp / "poly_nix_store"
        nix_state = tmp / "poly_nix_state"
        nix_log = tmp / "poly_nix_log"
        nix_url = f"local?store={nix_store}&state={nix_state}&log={nix_log}"
        nix_base = [
            nix_bin,
            "--extra-experimental-features",
            "nix-command",
            "--store",
            nix_url,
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
        nix_last: List[str] = [""]

        def nix_build() -> RunMeasurement:
            m = run_cmd_measured(
                nix_base + ["build", "-f", "default.nix", "poly_app", "--no-link", "--print-out-paths"],
                ws,
                env,
            )
            nix_last[0] = m.stdout.strip().splitlines()[-1]
            return m

        def nix_verify() -> int:
            p = Path(nix_last[0]) / "bin" / "poly_app"
            if not p.is_file():
                p = Path(nix_last[0].replace("/nix/store", str(nix_store), 1)) / "bin" / "poly_app"
            return verify_poly_app(p, env)

        try:
            run_tool_3("nix", nix_build, nix_verify, expected_cold=mantle_cold)
        finally:
            if nix_store.exists():
                subprocess.run(["chmod", "-R", "u+w", str(nix_store)], check=False)

    return out


# =============================================================================
# BENCHMARK 2: Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering
# =============================================================================

def run_procmacro_buildrs_benchmark(
    tmp: Path,
    mantle_bin: str,
    cargo_bin: str,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print("[realworld:proc-macro+build.rs] Benchmarking graph lowering...", file=sys.stderr)
    ws = tmp / "procmacro_ws"
    crates = ws / "crates"
    crates.mkdir(parents=True, exist_ok=True)

    (ws / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = [\n'
        '  "crates/my_macros",\n'
        '  "crates/codegen_lib",\n'
        '  "crates/mid_a",\n'
        '  "crates/mid_b",\n'
        '  "crates/app",\n'
        "]\n"
    )

    # proc-macro crate
    pm_dir = crates / "my_macros"
    (pm_dir / "src").mkdir(parents=True)
    (pm_dir / "Cargo.toml").write_text(
        '[package]\nname = "my_macros"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[lib]\nproc-macro = true\n"
    )
    (pm_dir / "src" / "lib.rs").write_text(
        "extern crate proc_macro;\n"
        "use proc_macro::TokenStream;\n\n"
        "#[proc_macro]\n"
        "pub fn magic_const(_input: TokenStream) -> TokenStream {\n"
        '    "42u64".parse().unwrap()\n'
        "}\n"
    )

    # build.rs codegen crate
    cg_dir = crates / "codegen_lib"
    (cg_dir / "src").mkdir(parents=True)
    (cg_dir / "Cargo.toml").write_text(
        '[package]\nname = "codegen_lib"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (cg_dir / "build.rs").write_text(
        "use std::env;\nuse std::fs;\nuse std::path::Path;\n"
        "fn main() {\n"
        '    let out = env::var("OUT_DIR").unwrap();\n'
        '    fs::write(Path::new(&out).join("generated.rs"), "pub fn generated_val() -> u64 { 1337 }\\n").unwrap();\n'
        "}\n"
    )
    (cg_dir / "src" / "lib.rs").write_text(
        'include!(concat!(env!("OUT_DIR"), "/generated.rs"));\n'
    )

    # downstream libs + bin
    for mid in ["mid_a", "mid_b"]:
        mdir = crates / mid
        (mdir / "src").mkdir(parents=True)
        (mdir / "Cargo.toml").write_text(
            f'[package]\nname = "{mid}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[dependencies]\nmy_macros = { path = "../my_macros" }\ncodegen_lib = { path = "../codegen_lib" }\n'
        )
        (mdir / "src" / "lib.rs").write_text(
            f"pub fn {mid}_val() -> u64 {{\n"
            "    my_macros::magic_const!() + codegen_lib::generated_val()\n"
            "}\n"
        )

    app_dir = crates / "app"
    (app_dir / "src").mkdir(parents=True)
    (app_dir / "Cargo.toml").write_text(
        '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        '[dependencies]\nmid_a = { path = "../mid_a" }\nmid_b = { path = "../mid_b" }\n'
    )
    (app_dir / "src" / "main.rs").write_text(
        'fn main() {\n    println!("val={}", mid_a::mid_a_val() + mid_b::mid_b_val());\n}\n'
    )

    # Generate real Cargo.lock offline
    run_cmd_measured([cargo_bin, "generate-lockfile", "--offline"], ws, env)

    mantle_parsed: List[Dict[str, Any]] = [{}]

    def run_mantle_graph() -> RunMeasurement:
        m = run_cmd_measured(
            [mantle_bin, "ide", "cargo-graph", "--workspace", str(ws), "--json"],
            ws,
            env,
        )
        mantle_parsed[0] = json.loads(m.stdout)
        return m

    cargo_parsed: List[Dict[str, Any]] = [{}]

    def run_cargo_meta() -> RunMeasurement:
        m = run_cmd_measured(
            [cargo_bin, "metadata", "--format-version", "1", "--manifest-path", str(ws / "Cargo.toml")],
            ws,
            env,
        )
        cargo_parsed[0] = json.loads(m.stdout)
        return m

    mantle_stats = measure_repeats(run_mantle_graph, repeats)
    cargo_stats = measure_repeats(run_cargo_meta, repeats)

    g = mantle_parsed[0]
    nodes_by_name = {n["name"]: n for n in g.get("nodes", [])}
    pm_node = nodes_by_name.get("my_macros", {})
    cg_node = nodes_by_name.get("codegen_lib", {})

    assert g.get("proc_macros", 0) >= 1 and pm_node.get("is_proc_macro") is True, (
        f"Mantle did not detect my_macros as proc-macro: {pm_node}"
    )
    assert g.get("build_scripts", 0) >= 1 and bool(cg_node.get("build_script")), (
        f"Mantle did not detect codegen_lib build.rs: {cg_node}"
    )

    return {
        "mantle_cargo_graph": mantle_stats,
        "cargo_metadata": cargo_stats,
        "verification": {
            "workspace_crates": g.get("workspace_crates"),
            "proc_macros_detected": g.get("proc_macros"),
            "build_scripts_detected": g.get("build_scripts"),
            "my_macros_is_proc_macro": pm_node.get("is_proc_macro"),
            "codegen_lib_build_script": cg_node.get("build_script"),
            "cargo_metadata_packages": len(cargo_parsed[0].get("packages", [])),
            "verified": True,
        },
    }


# =============================================================================
# BENCHMARK 3: Real `OnixResearch/mantle` Monorepo Graph Benchmark
# =============================================================================

def run_monorepo_graph_benchmark(
    mantle_bin: str,
    cargo_bin: str,
    mantle_repo: Path,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print(f"[realworld:monorepo] Benchmarking cargo-graph vs cargo metadata on {mantle_repo}...", file=sys.stderr)
    if not (mantle_repo / "Cargo.toml").is_file():
        raise RuntimeError(f"Monorepo Cargo.toml not found at {mantle_repo}")

    mantle_parsed: List[Dict[str, Any]] = [{}]

    def run_mantle_graph() -> RunMeasurement:
        m = run_cmd_measured(
            [mantle_bin, "ide", "cargo-graph", "--workspace", str(mantle_repo), "--json"],
            mantle_repo,
            env,
        )
        mantle_parsed[0] = json.loads(m.stdout)
        return m

    cargo_parsed: List[Dict[str, Any]] = [{}]

    def run_cargo_meta() -> RunMeasurement:
        m = run_cmd_measured(
            [
                cargo_bin,
                "metadata",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
                str(mantle_repo / "Cargo.toml"),
            ],
            mantle_repo,
            env,
        )
        cargo_parsed[0] = json.loads(m.stdout)
        return m

    mantle_stats = measure_repeats(run_mantle_graph, repeats)
    cargo_stats = measure_repeats(run_cargo_meta, repeats)

    g = mantle_parsed[0]
    cm = cargo_parsed[0]
    cm_packages = len(cm.get("packages", []))
    cm_ws_members = len(cm.get("workspace_members", []))
    cm_resolve_nodes = cm.get("resolve", {}).get("nodes", [])
    cm_edges = sum(len(n.get("dependencies", [])) for n in cm_resolve_nodes)

    ws_crates = int(g.get("workspace_crates", 0))
    ext_crates = int(g.get("external_crates", 0))
    total_edges = int(g.get("total_edges", 0))
    assert ws_crates > 0 and ext_crates > 0 and total_edges > 0, (
        f"Unexpected empty monorepo graph: ws={ws_crates}, ext={ext_crates}, edges={total_edges}"
    )

    return {
        "repo": str(mantle_repo),
        "mantle_cargo_graph": mantle_stats,
        "cargo_metadata": cargo_stats,
        "graph_counts": {
            "mantle_workspace_crates": ws_crates,
            "mantle_external_crates": ext_crates,
            "mantle_total_crates": ws_crates + ext_crates,
            "mantle_proc_macros": g.get("proc_macros"),
            "mantle_build_scripts": g.get("build_scripts"),
            "mantle_total_edges": total_edges,
            "cargo_workspace_members": cm_ws_members,
            "cargo_total_packages": cm_packages,
            "cargo_resolve_edges": cm_edges,
        },
    }


# =============================================================================
# AUDIT 4: Hermetic Reproducibility & SLSA-4 Provenance Audit
# =============================================================================

def run_repro_provenance_audit(
    tmp: Path,
    mantle_bin: str,
    rustc_bin: str,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print("[realworld:slsa4] Running hermetic reproducibility & SLSA-4 provenance audit...", file=sys.stderr)
    ws = tmp / "repro_ws"
    crates = ws / "crates"
    crates.mkdir(parents=True, exist_ok=True)

    (ws / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = [\n'
        '  "crates/core_lib",\n'
        '  "crates/mid_lib",\n'
        '  "crates/app_bin",\n'
        "]\n"
    )
    for name, deps, is_bin, src in [
        (
            "core_lib",
            [],
            False,
            "pub fn compute(x: u64) -> u64 { x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407) }\n",
        ),
        (
            "mid_lib",
            ["core_lib"],
            False,
            "pub fn run(x: u64) -> u64 { core_lib::compute(x ^ 0x55AA) }\n",
        ),
        (
            "app_bin",
            ["mid_lib"],
            True,
            'fn main() { println!("repro_result={}", mid_lib::run(42)); }\n',
        ),
    ]:
        cdir = crates / name
        (cdir / "src").mkdir(parents=True)
        dep_lines = "\n".join(f'{d} = {{ path = "../{d}" }}' for d in deps)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{dep_lines}\n'
        )
        (cdir / "src" / ("main.rs" if is_bin else "lib.rs")).write_text(src)

    sock = tmp / "mantled_repro.sock"
    run_env = env.copy()
    run_env["RUSTC"] = rustc_bin
    daemon = subprocess.Popen(
        [mantle_bin, "serve", "daemon", "--socket", str(sock)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=run_env,
    )
    try:
        for _ in range(100):
            if sock.exists():
                break
            time.sleep(0.05)
        if not sock.exists():
            raise RuntimeError("mantled failed to create Unix socket for SLSA-4 audit")

        _, pong = mantled_rpc(sock, {"op": "ping"})
        pubkey_hex = pong.get("signing_pubkey_hex", "")
        sandbox_hash = pong.get("sandbox_hash", "")
        if not pubkey_hex:
            raise RuntimeError(f"mantled Ping did not return signing_pubkey_hex: {pong}")

        # 1. Raw linked binary reproducibility (stamp_provenance: false) into out_raw_a vs out_raw_b
        out_raw_a = tmp / "out_raw_a"
        out_raw_b = tmp / "out_raw_b"
        _, resp_raw_a = mantled_rpc(
            sock,
            {
                "op": "build_workspace",
                "workspace": str(ws),
                "out_dir": str(out_raw_a),
                "full_link": True,
                "stamp_provenance": False,
            },
        )
        _, resp_raw_b = mantled_rpc(
            sock,
            {
                "op": "build_workspace",
                "workspace": str(ws),
                "out_dir": str(out_raw_b),
                "full_link": True,
                "stamp_provenance": False,
            },
        )
        raw_bin_a = Path(resp_raw_a["binary_outputs"]["app_bin"])
        raw_bin_b = Path(resp_raw_b["binary_outputs"]["app_bin"])
        raw_sha_a = sha256_file(raw_bin_a)
        raw_sha_b = sha256_file(raw_bin_b)
        raw_bit_identical = raw_sha_a == raw_sha_b

        # 2. Provenance-stamped builds (full_link: true, stamp_provenance: true) into out_a vs out_b
        out_a = tmp / "out_a"
        out_b = tmp / "out_b"
        _, resp_a = mantled_rpc(
            sock,
            {
                "op": "build_workspace",
                "workspace": str(ws),
                "out_dir": str(out_a),
                "full_link": True,
                "stamp_provenance": True,
            },
        )
        _, resp_b = mantled_rpc(
            sock,
            {
                "op": "build_workspace",
                "workspace": str(ws),
                "out_dir": str(out_b),
                "full_link": True,
                "stamp_provenance": True,
            },
        )
        bin_a = Path(resp_a["binary_outputs"]["app_bin"])
        bin_b = Path(resp_b["binary_outputs"]["app_bin"])
        prov_sha_a = sha256_file(bin_a)
        prov_sha_b = sha256_file(bin_b)

        # Verify both stamped binaries run and produce identical output
        run_a = run_cmd_measured([str(bin_a)], bin_a.parent, run_env)
        run_b = run_cmd_measured([str(bin_b)], bin_b.parent, run_env)
        assert run_a.stdout.strip() == run_b.stdout.strip() and "repro_result=" in run_a.stdout

        # 3. Verify embedded .note.mantle.provenance Ed25519 signature via `mantle verify`
        ver_a = run_cmd_measured(
            [mantle_bin, "verify", "--trusted-pubkey", pubkey_hex, "--json", str(bin_a)],
            ws,
            run_env,
            check=True,
        )
        ver_b = run_cmd_measured(
            [mantle_bin, "verify", "--trusted-pubkey", pubkey_hex, "--json", str(bin_b)],
            ws,
            run_env,
            check=True,
        )
        ver_a_raw = json.loads(ver_a.stdout)
        ver_b_raw = json.loads(ver_b.stdout)
        ver_a_json = ver_a_raw.get("verification", ver_a_raw)
        ver_b_json = ver_b_raw.get("verification", ver_b_raw)
        assert ver_a_json.get("verified") is True, f"out_a verification failed: {ver_a_raw}"
        assert ver_b_json.get("verified") is True, f"out_b verification failed: {ver_b_raw}"

        # 4. Tamper-detection proof: flip 1 byte in a copy of bin_a and verify `mantle verify` REJECTS it
        tampered = tmp / "app_bin_tampered"
        raw_bytes = bytearray(bin_a.read_bytes())
        # Flip 1 byte inside the embedded .note.mantle.provenance JSON payload
        marker = raw_bytes.rfind(b"signature_hex")
        if marker != -1:
            flip_offset = marker + len(b"signature_hex") + 4
        else:
            flip_offset = max(0, len(raw_bytes) - 32)
        raw_bytes[flip_offset] ^= 0x01
        tampered.write_bytes(bytes(raw_bytes))
        tampered.chmod(0o755)

        tamper_ver = run_cmd_measured(
            [mantle_bin, "verify", "--trusted-pubkey", pubkey_hex, "--json", str(tampered)],
            ws,
            run_env,
            check=False,
        )
        if tamper_ver.returncode == 0:
            raise RuntimeError(
                f"SLSA-4 tamper test FAILED: mantle verify exited 0 on 1-byte tampered binary!\n"
                f"STDOUT: {tamper_ver.stdout}"
            )

        mantled_rpc(sock, {"op": "shutdown"})
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()

    return {
        "signing_pubkey_hex": pubkey_hex,
        "sandbox_hash": sandbox_hash,
        "raw_reproducibility": {
            "out_raw_a_sha256": raw_sha_a,
            "out_raw_b_sha256": raw_sha_b,
            "bit_for_bit_identical": raw_bit_identical,
        },
        "provenance_stamped": {
            "out_a_sha256": prov_sha_a,
            "out_b_sha256": prov_sha_b,
            "stamped_bit_identical": prov_sha_a == prov_sha_b,
            "out_a_verified": ver_a_json.get("verified"),
            "out_b_verified": ver_b_json.get("verified"),
            "valid_signers_a": ver_a_json.get("valid_trusted_signers", []),
            "runtime_stdout": run_a.stdout.strip(),
        },
        "tamper_detection": {
            "flipped_byte_offset": flip_offset,
            "verify_exit_code": tamper_ver.returncode,
            "rejected": tamper_ver.returncode != 0,
        },
    }


# =============================================================================
# BENCHMARK 5: Real End-to-End `mantle ide cargo-build` vs `cargo build`
# =============================================================================

def discover_local_registry_crate() -> Tuple[str, str, Path, Optional[str]]:
    """Find an offline crates.io crate (adler2, adler32, itoa, or hex) in ~/.cargo/registry/src/*."""
    candidates = ["adler2", "adler32", "itoa", "hex"]
    search_roots: List[Path] = []
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        search_roots.append(Path(cargo_home) / "registry" / "src")
    search_roots.append(Path.home() / ".cargo" / "registry" / "src")
    search_roots.append(Path("/home/brittonr/.cargo/registry/src"))

    seen_roots = set()
    reg_src_dirs: List[Path] = []
    for r in search_roots:
        rp = r.resolve() if r.exists() else r
        if rp.is_dir() and str(rp) not in seen_roots:
            seen_roots.add(str(rp))
            for idx_dir in sorted(rp.iterdir()):
                if idx_dir.is_dir():
                    reg_src_dirs.append(idx_dir)

    for crate_name in candidates:
        prefix = f"{crate_name}-"
        matches: List[Tuple[str, Path]] = []
        for idx_dir in reg_src_dirs:
            for entry in sorted(idx_dir.iterdir()):
                if entry.is_dir() and entry.name.startswith(prefix):
                    ver = entry.name[len(prefix) :]
                    if ver and ver[0].isdigit() and (entry / "Cargo.toml").is_file() and (entry / "src" / "lib.rs").is_file():
                        matches.append((ver, entry))
        if matches:
            # Pick highest lexicographical version
            ver, path = sorted(matches, key=lambda x: [int(p) if p.isdigit() else p for p in re.split(r"([0-9]+)", x[0])])[-1]
            checksum: Optional[str] = None
            ck_file = path / ".cargo-checksum.json"
            if ck_file.is_file():
                try:
                    ck_data = json.loads(ck_file.read_text())
                    if isinstance(ck_data.get("package"), str):
                        checksum = ck_data["package"]
                except (OSError, json.JSONDecodeError):
                    pass
            return crate_name, ver, path, checksum

    raise RuntimeError(
        "No supported crates.io dependency (adler2, adler32, itoa, hex) found in ~/.cargo/registry/src/*"
    )


def external_crate_call_expr(crate_name: str) -> str:
    if crate_name == "adler2":
        return 'adler2::adler32_slice(b"mantle-cargo-full-build") as u64'
    if crate_name == "adler32":
        return 'adler32::adler32(&b"mantle-cargo-full-build"[..]).unwrap() as u64'
    if crate_name == "itoa":
        return (
            "{ let mut b = itoa::Buffer::new(); "
            "b.format(123456789u64).bytes().fold(0u64, |a, x| a.wrapping_mul(31).wrapping_add(x as u64)) }"
        )
    if crate_name == "hex":
        return (
            'hex::encode(b"mantle-cargo-full-build").bytes()'
            ".fold(0u64, |a, x| a.wrapping_mul(31).wrapping_add(x as u64))"
        )
    raise RuntimeError(f"Unsupported external crate: {crate_name}")


def run_cargo_full_build_benchmark(
    tmp: Path,
    mantle_bin: str,
    cargo_bin: str,
    repeats: int,
    env: Dict[str, str],
) -> Dict[str, Any]:
    print("[realworld:cargo-full-build] Benchmarking `mantle ide cargo-build` vs `cargo build --offline`...", file=sys.stderr)
    ext_name, ext_ver, ext_path, ext_checksum = discover_local_registry_crate()
    ext_expr = external_crate_call_expr(ext_name)

    ws = tmp / "cargo_full_build_ws"
    crates = ws / "crates"
    crates.mkdir(parents=True, exist_ok=True)

    (ws / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = [\n'
        '  "crates/full_macros",\n'
        '  "crates/full_codegen",\n'
        '  "crates/full_app",\n'
        "]\n"
    )

    # 1. proc-macro crate
    pm_dir = crates / "full_macros"
    (pm_dir / "src").mkdir(parents=True)
    (pm_dir / "Cargo.toml").write_text(
        '[package]\nname = "full_macros"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[lib]\nproc-macro = true\n"
    )
    (pm_dir / "src" / "lib.rs").write_text(
        "extern crate proc_macro;\n"
        "use proc_macro::TokenStream;\n\n"
        "#[proc_macro]\n"
        "pub fn full_magic(_input: TokenStream) -> TokenStream {\n"
        '    "4919u64".parse().unwrap()\n'
        "}\n"
    )

    # 2. build.rs codegen crate (OUT_DIR + cargo:rustc-cfg + cargo:rustc-env)
    cg_dir = crates / "full_codegen"
    (cg_dir / "src").mkdir(parents=True)
    (cg_dir / "Cargo.toml").write_text(
        '[package]\nname = "full_codegen"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (cg_dir / "build.rs").write_text(
        "use std::env;\nuse std::fs;\nuse std::path::Path;\n"
        "fn main() {\n"
        '    let out = env::var("OUT_DIR").unwrap();\n'
        '    fs::write(Path::new(&out).join("generated.rs"), "pub fn generated_val() -> u64 { 1337 }\\n").unwrap();\n'
        '    println!("cargo:rustc-cfg=mantle_codegen_enabled");\n'
        '    println!("cargo:rustc-env=MANTLE_CODEGEN_TAG=slsa4_realworld");\n'
        "}\n"
    )
    (cg_dir / "src" / "lib.rs").write_text(
        'include!(concat!(env!("OUT_DIR"), "/generated.rs"));\n\n'
        "#[cfg(mantle_codegen_enabled)]\n"
        "pub fn cfg_bonus() -> u64 { 777 }\n\n"
        "#[cfg(not(mantle_codegen_enabled))]\n"
        "pub fn cfg_bonus() -> u64 { 0 }\n\n"
        'pub fn codegen_tag() -> &\'static str { env!("MANTLE_CODEGEN_TAG") }\n'
    )

    # 3. app binary depending on proc-macro, build.rs codegen crate, and real crates.io crate
    app_dir = crates / "full_app"
    (app_dir / "src").mkdir(parents=True)
    (app_dir / "Cargo.toml").write_text(
        '[package]\nname = "full_app"\nversion = "0.1.0"\nedition = "2021"\n\n'
        "[dependencies]\n"
        'full_macros = { path = "../full_macros" }\n'
        'full_codegen = { path = "../full_codegen" }\n'
        f'{ext_name} = "={ext_ver}"\n'
    )
    (app_dir / "src" / "main.rs").write_text(
        "fn main() {\n"
        "    let magic = full_macros::full_magic!();\n"
        "    let gen_v = full_codegen::generated_val();\n"
        "    let cfg_v = full_codegen::cfg_bonus();\n"
        f"    let ext_v: u64 = {ext_expr};\n"
        "    let total = magic.wrapping_add(gen_v).wrapping_add(cfg_v).wrapping_add(ext_v);\n"
        f'    println!("cargo_full_result={{total}} tag={{}} ext={ext_name}:{ext_ver}", full_codegen::codegen_tag());\n'
        "}\n"
    )

    # Generate real Cargo.lock offline (falling back to deterministic v3 lockfile if index metadata differs)
    gen_m = run_cmd_measured([cargo_bin, "generate-lockfile", "--offline"], ws, env, check=False)
    if gen_m.returncode != 0 or not (ws / "Cargo.lock").is_file():
        ck_line = f'checksum = "{ext_checksum}"\n' if ext_checksum else ""
        (ws / "Cargo.lock").write_text(
            "version = 3\n\n"
            "[[package]]\n"
            f'name = "{ext_name}"\n'
            f'version = "{ext_ver}"\n'
            'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
            f"{ck_line}\n"
            "[[package]]\n"
            'name = "full_app"\n'
            'version = "0.1.0"\n'
            "dependencies = [\n"
            f' "{ext_name}",\n'
            ' "full_codegen",\n'
            ' "full_macros",\n'
            "]\n\n"
            "[[package]]\n"
            'name = "full_codegen"\n'
            'version = "0.1.0"\n\n'
            "[[package]]\n"
            'name = "full_macros"\n'
            'version = "0.1.0"\n'
        )

    # A. Benchmark `mantle ide cargo-build` (cold + warm no-op)
    mantle_out = tmp / "cargo_full_mantle_out"
    mantle_cold_m = run_cmd_measured(
        [mantle_bin, "ide", "cargo-build", "--workspace", str(ws), "--out-dir", str(mantle_out), "--json"],
        ws,
        env,
        check=True,
    )
    mantle_cold_report = json.loads(mantle_cold_m.stdout)
    mantle_bin_path = Path(mantle_cold_report["binary_outputs"]["full_app"])
    mantle_run = run_cmd_measured([str(mantle_bin_path)], mantle_bin_path.parent, env, check=True)
    mantle_stdout = mantle_run.stdout.strip()

    mantle_warm_reports: List[Dict[str, Any]] = []

    def run_mantle_warm() -> RunMeasurement:
        m = run_cmd_measured(
            [mantle_bin, "ide", "cargo-build", "--workspace", str(ws), "--out-dir", str(mantle_out), "--json"],
            ws,
            env,
            check=True,
        )
        mantle_warm_reports.append(json.loads(m.stdout))
        return m

    mantle_warm_stats = measure_repeats(run_mantle_warm, repeats)

    # B. Benchmark `cargo build --offline` (cold + warm no-op)
    cargo_target = tmp / "cargo_full_cargo_target"
    cenv = env.copy()
    cenv["CARGO_TARGET_DIR"] = str(cargo_target)
    cargo_cold_m = run_cmd_measured(
        [cargo_bin, "build", "--offline", "--locked", "-q"],
        ws,
        cenv,
        check=True,
    )
    cargo_bin_path = cargo_target / "debug" / "full_app"
    cargo_run = run_cmd_measured([str(cargo_bin_path)], cargo_bin_path.parent, cenv, check=True)
    cargo_stdout = cargo_run.stdout.strip()

    cargo_warm_stats = measure_repeats(
        lambda: run_cmd_measured([cargo_bin, "build", "--offline", "--locked", "-q"], ws, cenv, check=True),
        repeats,
    )

    stdout_identical = (
        mantle_stdout == cargo_stdout
        and "cargo_full_result=" in mantle_stdout
        and "tag=slsa4_realworld" in mantle_stdout
    )
    if not stdout_identical:
        raise RuntimeError(
            f"mantle ide cargo-build vs cargo build stdout mismatch!\n"
            f"  mantle: {mantle_stdout!r}\n"
            f"  cargo:  {cargo_stdout!r}"
        )

    last_warm = mantle_warm_reports[-1] if mantle_warm_reports else {}
    return {
        "external_crate": {
            "name": ext_name,
            "version": ext_ver,
            "registry_dir": str(ext_path),
        },
        "cold_build": {
            "mantle_ide_cargo_build": summarize_samples([mantle_cold_m]),
            "cargo_build_offline": summarize_samples([cargo_cold_m]),
        },
        "warm_noop": {
            "mantle_ide_cargo_build": mantle_warm_stats,
            "cargo_build_offline": cargo_warm_stats,
        },
        "mantle_report": {
            "executed_build_scripts": mantle_cold_report.get("executed_build_scripts"),
            "compiled_proc_macros": mantle_cold_report.get("compiled_proc_macros"),
            "compiled_external_crates": mantle_cold_report.get("compiled_external_crates"),
            "compiled_workspace_libs": mantle_cold_report.get("compiled_workspace_libs"),
            "linked_bins": mantle_cold_report.get("linked_bins"),
            "warm_cas_hits": last_warm.get("cas_hits"),
        },
        "verification": {
            "mantle_stdout": mantle_stdout,
            "cargo_stdout": cargo_stdout,
            "stdout_identical": stdout_identical,
            "verified": stdout_identical,
        },
    }


def run_realworld_gauntlet(
    mantle_bin: str,
    mantle_repo: Path,
    repeats: int,
    json_out: Optional[Path],
) -> Dict[str, Any]:
    gcc_bin = which_or_none("gcc")
    rustc_bin = which_or_none("rustc")
    cargo_bin = which_or_none("cargo")
    if not gcc_bin or not rustc_bin or not cargo_bin:
        raise RuntimeError("gcc, rustc, and cargo are required on PATH")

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
    env = os.environ.copy()

    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": nproc,
            "repeats": repeats,
            "mantle_repo": str(mantle_repo),
            "tools": {},
        }
    }

    for name, bin_path, ver_args in [
        ("mantle", mantle_bin, ["--version"]),
        ("gcc", gcc_bin, ["--version"]),
        ("rustc", rustc_bin, ["--version"]),
        ("cargo", cargo_bin, ["--version"]),
        ("make", make_bin, ["--version"]),
        ("ninja", ninja_bin, ["--version"]),
        ("buck2", buck2_bin, ["--version"]),
        ("bazel", bazel_bin, ["--version"]),
        ("nix", nix_bin, ["--version"]),
    ]:
        if bin_path:
            m = run_cmd_measured([bin_path] + ver_args, Path.cwd(), check=False)
            lines = (m.stdout.strip() or m.stderr.strip()).splitlines()
            results["meta"]["tools"][name] = lines[0] if lines else "unknown"

    with tempfile.TemporaryDirectory(prefix="mantle-realworld-gauntlet-") as tmp_str:
        tmp = Path(tmp_str)
        results["polyglot_c_rust_ffi"] = run_polyglot_benchmark(
            tmp,
            mantle_bin,
            gcc_bin,
            rustc_bin,
            cargo_bin,
            make_bin,
            ninja_bin,
            buck2_bin,
            bazel_bin,
            nix_bin,
            repeats,
            nproc,
            env,
        )
        results["procmacro_buildrs_lowering"] = run_procmacro_buildrs_benchmark(
            tmp, mantle_bin, cargo_bin, repeats, env
        )
        results["monorepo_graph_benchmark"] = run_monorepo_graph_benchmark(
            mantle_bin, cargo_bin, mantle_repo, repeats, env
        )
        results["reproducibility_slsa4_audit"] = run_repro_provenance_audit(
            tmp, mantle_bin, rustc_bin, env
        )
        results["cargo_full_build_benchmark"] = run_cargo_full_build_benchmark(
            tmp, mantle_bin, cargo_bin, repeats, env
        )

    if json_out:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json.dumps(results, indent=2) + "\n")
    return results


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    lines = [
        "# Mantle Real-World Polyglot, Proc-Macro/build.rs, Monorepo & SLSA-4 Gauntlet",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Repeats**: `{meta['repeats']}` per benchmark",
        f"- **Monorepo**: `{meta['mantle_repo']}`",
        "",
        "## Tool Versions",
    ]
    for k, v in meta["tools"].items():
        lines.append(f"- **{k}**: `{v}`")
    lines.append("")

    # Section 1: Polyglot
    poly = results["polyglot_c_rust_ffi"]
    lines.append(f"## 1. Polyglot C `.so` -> Rust FFI (`{poly['graph']}`)")
    lines.append("")
    for scen_key, scen_title in [
        ("cold_build", "1a. Cold Build"),
        ("noop_incremental", "1b. No-Op Incremental"),
        ("private_c_lib_edit", "1c. Private `native.c` Edit (`native.h` ABI Unchanged)"),
    ]:
        data = poly["scenarios"].get(scen_key, {})
        if not data:
            continue
        lines.append(f"### {scen_title}")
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

    # Section 2: proc-macro + build.rs
    pm = results["procmacro_buildrs_lowering"]
    lines.append("## 2. Real `proc-macro` + `build.rs` Codegen Rust Graph Lowering")
    lines.append("")
    lines.append("| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |")
    lines.append("|---|---:|---:|---:|---:|")
    for label, key in [("mantle ide cargo-graph", "mantle_cargo_graph"), ("cargo metadata", "cargo_metadata")]:
        st = pm[key]
        lines.append(
            f"| `{label}` | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | {st['peak_rss_mib']:.1f} | {st['cpu_time_ms']:.1f} |"
        )
    v = pm["verification"]
    lines.append("")
    lines.append(
        f"- **Detected**: `proc_macros={v['proc_macros_detected']}` (`my_macros`={v['my_macros_is_proc_macro']}), "
        f"`build_scripts={v['build_scripts_detected']}` (`codegen_lib`=`{v['codegen_lib_build_script']}`)"
    )
    lines.append("")

    # Section 3: Monorepo
    mono = results["monorepo_graph_benchmark"]
    gc = mono["graph_counts"]
    lines.append(f"## 3. Real `OnixResearch/mantle` Monorepo Graph Benchmark ({gc['mantle_total_crates']} Crates, {gc['mantle_total_edges']} Edges)")
    lines.append("")
    lines.append("| Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) | Speedup |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    m_st = mono["mantle_cargo_graph"]
    c_st = mono["cargo_metadata"]
    speedup = c_st["p50_ms"] / m_st["p50_ms"] if m_st["p50_ms"] > 0 else 1.0
    lines.append(
        f"| `mantle ide cargo-graph` | {m_st['p50_ms']:.2f} | {m_st['p95_ms']:.2f} | {m_st['peak_rss_mib']:.1f} | {m_st['cpu_time_ms']:.1f} | **{speedup:.2f}x** |"
    )
    lines.append(
        f"| `cargo metadata --locked` | {c_st['p50_ms']:.2f} | {c_st['p95_ms']:.2f} | {c_st['peak_rss_mib']:.1f} | {c_st['cpu_time_ms']:.1f} | 1.00x |"
    )
    lines.append("")
    lines.append(
        f"- **Mantle counts**: `{gc['mantle_workspace_crates']}` workspace + `{gc['mantle_external_crates']}` external "
        f"(`{gc['mantle_total_crates']}` total), `{gc['mantle_proc_macros']}` proc-macros, "
        f"`{gc['mantle_build_scripts']}` build scripts, `{gc['mantle_total_edges']}` edges"
    )
    lines.append(
        f"- **Cargo metadata counts**: `{gc['cargo_workspace_members']}` workspace members, "
        f"`{gc['cargo_total_packages']}` packages, `{gc['cargo_resolve_edges']}` resolve edges"
    )
    lines.append("")

    # Section 4: Reproducibility & SLSA-4
    slsa = results["reproducibility_slsa4_audit"]
    lines.append("## 4. Hermetic Reproducibility & SLSA-4 Provenance Audit")
    lines.append("")
    lines.append(f"- **mantled Ed25519 Pubkey**: `{slsa['signing_pubkey_hex']}`")
    lines.append(f"- **Raw Linked Binary Reproducibility (`out_raw_a` == `out_raw_b`)**: `{'PASS (bit-for-bit identical)' if slsa['raw_reproducibility']['bit_for_bit_identical'] else 'DIFF'}` (`{slsa['raw_reproducibility']['out_raw_a_sha256'][:16]}...`)")
    lines.append(f"- **Provenance Verification (`mantle verify`)**: `out_a={slsa['provenance_stamped']['out_a_verified']}`, `out_b={slsa['provenance_stamped']['out_b_verified']}`, signers=`{slsa['provenance_stamped']['valid_signers_a']}`")
    lines.append(f"- **1-Byte Tamper Detection**: `{'PASS (rejected)' if slsa['tamper_detection']['rejected'] else 'FAIL'}` (offset `{slsa['tamper_detection']['flipped_byte_offset']}`, exit code `{slsa['tamper_detection']['verify_exit_code']}`)")
    lines.append("")

    # Section 5: Real End-to-End `mantle ide cargo-build` vs `cargo build`
    cfb = results.get("cargo_full_build_benchmark")
    if cfb:
        ext = cfb["external_crate"]
        lines.append(
            f"## 5. End-to-End `mantle ide cargo-build` vs `cargo build --offline` "
            f"(proc-macro + build.rs + `{ext['name']} {ext['version']}`)"
        )
        lines.append("")
        lines.append("| Scenario | Tool | p50 (ms) | p95 (ms) | Peak RSS (MiB) | CPU (ms) |")
        lines.append("|---|---|---:|---:|---:|---:|")
        for scen_label, scen_key in [("Cold Build", "cold_build"), ("Warm No-Op", "warm_noop")]:
            for tool_label, tool_key in [
                ("mantle ide cargo-build", "mantle_ide_cargo_build"),
                ("cargo build --offline", "cargo_build_offline"),
            ]:
                st = cfb[scen_key][tool_key]
                lines.append(
                    f"| {scen_label} | `{tool_label}` | {st['p50_ms']:.2f} | {st['p95_ms']:.2f} | "
                    f"{st['peak_rss_mib']:.1f} | {st['cpu_time_ms']:.1f} |"
                )
        v5 = cfb["verification"]
        rep5 = cfb["mantle_report"]
        lines.append("")
        lines.append(
            f"- **Verified Runtime Parity**: `{'PASS' if v5['verified'] else 'FAIL'}` "
            f"(`{v5['mantle_stdout']}`)"
        )
        lines.append(
            f"- **Mantle Execution Counts**: `build_scripts={rep5['executed_build_scripts']}`, "
            f"`proc_macros={rep5['compiled_proc_macros']}`, `external_crates={rep5['compiled_external_crates']}`, "
            f"`workspace_libs={rep5['compiled_workspace_libs']}`, `bins={rep5['linked_bins']}`, "
            f"`warm_cas_hits={rep5['warm_cas_hits']}`"
        )
        lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Mantle Real-World Polyglot, Proc-Macro/build.rs, Monorepo & SLSA-4 Provenance Gauntlet"
    )
    default_mantle = (
        "/home/brittonr/.local/bin/mantle"
        if Path("/home/brittonr/.local/bin/mantle").is_file()
        else (which_or_none("mantle") or "/home/brittonr/.local/bin/mantle")
    )
    parser.add_argument(
        "--mantle-bin",
        default=default_mantle,
    )
    parser.add_argument(
        "--mantle-repo",
        type=Path,
        default=Path("/home/brittonr/git/OnixResearch/mantle"),
    )
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    results = run_realworld_gauntlet(args.mantle_bin, args.mantle_repo, args.repeats, args.json_out)
    md = render_markdown(results)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md)
    print(md)


if __name__ == "__main__":
    main()
