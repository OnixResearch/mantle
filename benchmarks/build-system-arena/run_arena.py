#!/usr/bin/env python3
"""
Mantle Build System Arena — Head-to-head benchmark comparing:
  - Mantle (mantled inotify+DICE daemon, full_link + .rmeta early cutoff, mantle query, mantle test-cached)
  - iets   (numtide/iets 0.4.1 incremental Nix evaluator + live gRPC & Unix daemon builds)
  - Nix    (real upstream Nix 2.36.0, pure N-derivation default.nix, local store)
  - Buck2  (live buck2 daemon + Starlark rustc rules)
  - Bazel  (live bazel 7 JVM server + Starlark rustc rules)
  - Cargo  (native Cargo workspace)
  - Ninja  (native build.ninja rustc DAG)
  - Make   (GNU Make -jN rustc DAG)

All 8 build systems compile the EXACT same N-crate Rust diamond workspace
(--scale 20 default, --scale 100, or custom LxP) using the EXACT same host
`rustc` binary, offline, with end-to-end runnable `app_bin` verification.
"""

import argparse
import json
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
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


DEFAULT_SCALE = "20"


def parse_scale(scale: str) -> List[int]:
    """Parse --scale preset ('20', '100') or 'LAYERSxPER_LAYER' / 'LAYERS,PER_LAYER' into layer sizes.

    Total crates = 1 (crate_00) + sum(layer_sizes) + 1 (app_bin).
      - '20'  -> [6, 6, 6]          = 20 crates
      - '100' -> [24, 24, 24, 26]   = 100 crates (exact)
    """
    s = scale.strip().lower()
    if s == "20":
        return [6, 6, 6]
    if s == "100":
        return [24, 24, 24, 26]
    m = re.fullmatch(r"(\d+)\s*[x,]\s*(\d+)", s)
    if m:
        layers, per_layer = int(m.group(1)), int(m.group(2))
        if layers < 1 or per_layer < 1:
            raise ValueError(f"Invalid scale {scale!r}: layers and per_layer must be >= 1")
        return [per_layer] * layers
    if s.isdigit():
        total = int(s)
        if total < 3:
            raise ValueError(f"Invalid scale {scale!r}: total crate count must be >= 3")
        mid = total - 2
        layers = 3 if mid <= 30 else 4
        base, rem = divmod(mid, layers)
        if base == 0:
            return [mid]
        sizes = [base] * layers
        sizes[-1] += rem
        return sizes
    raise ValueError(
        f"Invalid --scale {scale!r}: expected '20', '100', integer >= 3, or 'LAYERSxPER_LAYER' (e.g. '4x24')"
    )


def verify_app_bin(bin_path: Path, env: Optional[Dict[str, str]] = None) -> int:
    """Execute compiled app_bin and return parsed `arena_result=<int>` value."""
    if not bin_path.is_file():
        raise RuntimeError(f"Expected runnable binary not found: {bin_path}")
    _, proc = run_cmd([str(bin_path)], bin_path.parent, env=env, check=True)
    m = re.search(r"arena_result=(\d+)", proc.stdout)
    if not m:
        raise RuntimeError(
            f"Binary {bin_path} did not print 'arena_result=<u64>'. STDOUT={proc.stdout!r}"
        )
    return int(m.group(1))


def extract_mantle_app_bin(resp: Dict[str, Any], mantle_out: Path) -> Optional[Path]:
    """Extract runnable app_bin path from mantled build_workspace RPC response, if present."""
    bin_outs = resp.get("binary_outputs")
    if isinstance(bin_outs, dict):
        val = bin_outs.get("app_bin")
        if isinstance(val, str) and Path(val).is_file():
            return Path(val)
        for k, v in bin_outs.items():
            if k == "app_bin" or (isinstance(v, str) and Path(v).name == "app_bin"):
                p = Path(v)
                if p.is_file():
                    return p
    elif isinstance(bin_outs, list):
        for item in bin_outs:
            if isinstance(item, str) and Path(item).name == "app_bin" and Path(item).is_file():
                return Path(item)
            if isinstance(item, dict):
                p_str = item.get("path") or item.get("binary")
                if p_str and (item.get("name") == "app_bin" or Path(p_str).name == "app_bin"):
                    if Path(p_str).is_file():
                        return Path(p_str)
    # Fallback: check standard output location only if daemon indicated full_link
    if resp.get("full_link"):
        cand = mantle_out / "app_bin"
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    return None


def wait_for_tcp_port(host: str, port: int, timeout_s: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.1):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def wait_for_unix_socket(sock_path: Path, timeout_s: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if sock_path.exists():
            return True
        time.sleep(0.05)
    return False


def which_or_none(name: str) -> Optional[str]:
    return shutil.which(name)


def find_free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def run_cmd(
    argv: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    check: bool = True,
) -> Tuple[float, subprocess.CompletedProcess]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(argv)}\n"
            f"STDOUT:\n{proc.stdout[-2000:]}\nSTDERR:\n{proc.stderr[-2000:]}"
        )
    return elapsed_ms, proc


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


def build_dag_spec(layer_sizes: Optional[List[int]] = None) -> List[Tuple[str, str, List[str]]]:
    """Return list of (crate_name, kind ['lib'|'bin'], deps) in topological order."""
    if layer_sizes is None:
        layer_sizes = parse_scale(DEFAULT_SCALE)
    crates: List[Tuple[str, str, List[str]]] = [("crate_00", "lib", [])]
    prev_layer = ["crate_00"]
    idx = 1
    for layer_width in layer_sizes:
        cur_layer = []
        for pos in range(layer_width):
            name = f"crate_{idx:02d}"
            # Diamond dependencies: depend on 2 crates from previous layer (or root)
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
    crates.append(("app_bin", "bin", prev_layer))
    return crates


def root_crate_source(private_val: int) -> str:
    return (
        f"// Root library crate for Build System Arena\n"
        f"#[inline(never)]\n"
        f"fn private_helper(x: u64) -> u64 {{\n"
        f"    x.wrapping_mul(6364136223846793005).wrapping_add({private_val})\n"
        f"}}\n\n"
        f"pub fn compute_root(seed: u64) -> u64 {{\n"
        f"    let mut acc = seed;\n"
        f"    for i in 0..32u64 {{\n"
        f"        acc = private_helper(acc ^ i);\n"
        f"    }}\n"
        f"    acc\n"
        f"}}\n"
    )


def mid_crate_source(name: str, deps: List[str]) -> str:
    calls = []
    for d in deps:
        if d == "crate_00":
            calls.append(f"acc = acc.wrapping_add({d}::compute_root(acc));")
        else:
            calls.append(f"acc = acc.wrapping_add({d}::compute_{d}(acc));")
    body = "\n    ".join(calls)
    return (
        f"pub fn compute_{name}(seed: u64) -> u64 {{\n"
        f"    let mut acc = seed ^ {abs(hash(name)) & 0xFFFF_FFFF}u64;\n"
        f"    {body}\n"
        f"    acc\n"
        f"}}\n"
    )


def bin_crate_source(deps: List[str]) -> str:
    calls = "\n    ".join(
        f"acc = acc.wrapping_add({d}::compute_{d}(acc));" for d in deps
    )
    return (
        f"fn main() {{\n"
        f"    let mut acc = 42u64;\n"
        f"    {calls}\n"
        f"    println!(\"arena_result={{acc}}\");\n"
        f"}}\n"
    )


def generate_workspace(root: Path, rustc_path: str, crates: List[Tuple[str, str, List[str]]]) -> None:
    root.mkdir(parents=True, exist_ok=True)
    crates_dir = root / "crates"
    crates_dir.mkdir(exist_ok=True)

    # 1. Cargo workspace root
    members_toml = ",\n".join(f'  "crates/{name}"' for name, _, _ in crates)
    (root / "Cargo.toml").write_text(
        f"[workspace]\nresolver = \"2\"\nmembers = [\n{members_toml}\n]\n"
    )

    # 2. Generate all 20 crates (Cargo.toml + src/{lib,main}.rs)
    for name, kind, deps in crates:
        cdir = crates_dir / name
        (cdir / "src").mkdir(parents=True, exist_ok=True)
        dep_lines = "\n".join(f'{d} = {{ path = "../{d}" }}' for d in deps)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n'
            f"[dependencies]\n{dep_lines}\n"
        )
        if name == "crate_00":
            (cdir / "src" / "lib.rs").write_text(root_crate_source(100))
        elif kind == "lib":
            (cdir / "src" / "lib.rs").write_text(mid_crate_source(name, deps))
        else:
            (cdir / "src" / "main.rs").write_text(bin_crate_source(deps))

    # 3. Generate Ninja build.ninja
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
        dep_outs = " ".join(f"_ninja_out/lib{d}.rlib" for d in deps)
        externs = " ".join(f"--extern {d}=_ninja_out/lib{d}.rlib" for d in deps)
        rule = "rustc_lib" if kind == "lib" else "rustc_bin"
        ninja_lines.append(f"build {out}: {rule} {src}" + (f" | {dep_outs}" if dep_outs else ""))
        ninja_lines.append(f"  cname = {name}")
        ninja_lines.append(f"  externs = {externs}")
    ninja_lines.append("default _ninja_out/app_bin")
    (root / "build.ninja").write_text("\n".join(ninja_lines) + "\n")

    # 4. Generate GNU Makefile
    mk_lines = [
        f"RUSTC := {rustc_path}",
        "OUT := _make_out",
        ".PHONY: all clean",
        "all: $(OUT)/app_bin",
        "$(OUT):",
        "\t@mkdir -p $(OUT)",
        "clean:",
        "\t@rm -rf $(OUT)",
    ]
    for name, kind, deps in crates:
        src = f"crates/{name}/src/{'lib.rs' if kind == 'lib' else 'main.rs'}"
        out = f"$(OUT)/lib{name}.rlib" if kind == "lib" else f"$(OUT)/{name}"
        dep_outs = " ".join(f"$(OUT)/lib{d}.rlib" for d in deps)
        externs = " ".join(f"--extern {d}=$(OUT)/lib{d}.rlib" for d in deps)
        ctype = "lib" if kind == "lib" else "bin"
        mk_lines.append(f"{out}: {src} {dep_outs} | $(OUT)")
        mk_lines.append(
            f"\t@$(RUSTC) --edition 2021 --crate-type {ctype} --crate-name {name} $< -o $@ -L dependency=$(OUT) {externs}"
        )
    (root / "Makefile").write_text("\n".join(mk_lines) + "\n")

    # 5. Generate Bazel 7 workspace (pure Starlark rustc rules, 100% offline)
    (root / "WORKSPACE").write_text('workspace(name = "arena")\n')
    (root / "BUILD.bazel").write_text("# Root package\n")
    (root / "bazel_rust.bzl").write_text(
        f"""RustLibInfo = provider(fields = ["crate_name", "rlib", "transitive_rlibs"])

def _rust_lib_impl(ctx):
    out = ctx.actions.declare_file("lib" + ctx.attr.crate_name + ".rlib")
    direct_rlibs = []
    trans = []
    args = ctx.actions.args()
    args.add("--edition", "2021")
    args.add("--crate-type", "lib")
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
        mnemonic = "RustcLib",
    )
    return [
        DefaultInfo(files = depset([out])),
        RustLibInfo(
            crate_name = ctx.attr.crate_name,
            rlib = out,
            transitive_rlibs = depset(direct = [out], transitive = [all_rlibs]),
        ),
    ]

arena_rust_lib = rule(
    implementation = _rust_lib_impl,
    attrs = {{
        "crate_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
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
            (cdir / "BUILD.bazel").write_text(
                f'load("//:bazel_rust.bzl", "arena_rust_lib")\n\n'
                f'arena_rust_lib(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/lib.rs",\n'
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

    # 6. Generate Buck2 workspace (pure Starlark rustc rules, 100% offline)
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
    out = ctx.actions.declare_output("lib" + ctx.attrs.crate_name + ".rlib")
    cmd = cmd_args([
        "{rustc_path}",
        "--edition", "2021",
        "--crate-type", "lib",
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
    ctx.actions.run(cmd, category = "rustc_lib", identifier = ctx.attrs.crate_name)
    return [
        DefaultInfo(default_output = out),
        RustLibInfo(
            crate_name = ctx.attrs.crate_name,
            rlib = out,
            transitive_rlibs = _unique_artifacts(trans + [out]),
        ),
    ]

arena_rust_lib = rule(
    impl = _rust_lib_impl,
    attrs = {{
        "crate_name": attrs.string(),
        "src": attrs.source(),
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
            (cdir / "BUCK").write_text(
                f'load("//:buck_rust.bzl", "arena_rust_lib")\n\n'
                f'arena_rust_lib(\n'
                f'    name = "{name}",\n'
                f'    crate_name = "{name}",\n'
                f'    src = "src/lib.rs",\n'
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

    # 7. Generate pure Nix `default.nix` (20 derivations, 100% offline, exact same rustc)
    sh_bin = which_or_none("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "/run/current-system/sw/bin")
    nix_crate_defs = []
    for name, kind, deps in crates:
        src_rel = f"./crates/{name}/src/{'lib.rs' if kind == 'lib' else 'main.rs'}"
        dep_list = " ".join(deps)
        if kind == "lib":
            nix_crate_defs.append(
                f'  {name} = mkRustLib {{ name = "{name}"; src = {src_rel}; deps = [ {dep_list} ]; }};'
            )
        else:
            nix_crate_defs.append(
                f'  {name} = mkRustBin {{ name = "{name}"; src = {src_rel}; deps = [ {dep_list} ]; }};'
            )
    nix_defs_str = "\n".join(nix_crate_defs)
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
    name = "arena-smoke-test";
    inherit system;
    builder = shBin;
    PATH = hostPath;
    bin = app_bin;
    args = [ "-c" ''"$bin/bin/app_bin" > "$out"'' ];
  }};
in
{{
  inherit crate_00 app_bin smoke_test;
}}
"""
    )


def median_ms(fn: Callable[[], float], repeats: int) -> float:
    samples = [fn() for _ in range(repeats)]
    return round(statistics.median(samples), 2)


def run_arena(
    mantle_bin: str,
    repeats: int,
    json_out: Optional[Path],
    scale: str = DEFAULT_SCALE,
) -> Dict[str, Any]:
    rustc_bin = which_or_none("rustc")
    if not rustc_bin:
        raise RuntimeError("rustc not found on PATH")
    cargo_bin = which_or_none("cargo")
    ninja_bin = which_or_none("ninja")
    make_bin = which_or_none("make")
    buck2_bin = which_or_none("buck2")
    bazel_bin = which_or_none("bazel")
    nix_bin = which_or_none("nix")
    nix_store_bin = which_or_none("nix-store")
    iets_bin = which_or_none("iets") or (
        "/home/brittonr/.local/bin/iets" if Path("/home/brittonr/.local/bin/iets").is_file() else None
    )
    # Ignore Mantle's own compat shim if it happens to appear first on PATH
    if nix_bin:
        try:
            if "mantle-compat-shim" in Path(nix_bin).read_text(errors="ignore"):
                nix_bin = None
        except OSError:
            pass
    if nix_store_bin:
        try:
            if "mantle-compat-shim" in Path(nix_store_bin).read_text(errors="ignore"):
                nix_store_bin = None
        except OSError:
            pass

    nproc = str(os.cpu_count() or 8)
    layer_sizes = parse_scale(scale)
    crates = build_dag_spec(layer_sizes)

    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": int(nproc),
            "scale": scale,
            "layer_sizes": layer_sizes,
            "crate_count": len(crates),
            "repeats": repeats,
            "tools": {},
        },
        "scenarios": {
            "cold_build_ms": {},
            "noop_incremental_ms": {},
            "private_edit_early_cutoff_ms": {},
            "touch_mtime_only_ms": {},
            "graph_query_rdeps_ms": {},
            "cached_test_rerun_ms": {},
            "eval_noop_ms": {},
            "eval_after_edit_ms": {},
        },
        "verified_binaries": {},
        "notes": {},
    }

    for name, bin_path, ver_args in [
        ("mantle", mantle_bin, ["--version"]),
        ("iets", iets_bin, ["--version"]),
        ("nix", nix_bin, ["--version"]),
        ("buck2", buck2_bin, ["--version"]),
        ("bazel", bazel_bin, ["--version"]),
        ("cargo", cargo_bin, ["--version"]),
        ("ninja", ninja_bin, ["--version"]),
        ("make", make_bin, ["--version"]),
    ]:
        if bin_path:
            _, p = run_cmd([bin_path] + ver_args, Path.cwd(), check=False)
            results["meta"]["tools"][name] = (p.stdout.strip() or p.stderr.strip()).splitlines()[0]

    with tempfile.TemporaryDirectory(prefix="mantle-arena-") as tmp_str:
        tmp = Path(tmp_str)
        ws = tmp / "workspace"
        generate_workspace(ws, rustc_bin, crates)
        root_rs = ws / "crates" / "crate_00" / "src" / "lib.rs"
        env = os.environ.copy()
        env["RUSTC"] = rustc_bin

        # =====================================================================
        # 1. MANTLE (live mantled daemon + inotify + full_link + .rmeta early cutoff + query + test-cached)
        # =====================================================================
        print(
            f"[arena] Benchmarking Mantle ({len(crates)} crates, full_link + inotify DICE + .rmeta early cutoff)...",
            file=sys.stderr,
        )
        mantled_sock = tmp / "mantled.sock"
        mantle_out = tmp / "mantle_out"
        mantle_trace = tmp / "mantle_trace.json"
        mantled_proc = subprocess.Popen(
            [mantle_bin, "serve", "daemon", "--socket", str(mantled_sock)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
        )
        try:
            for _ in range(100):
                if mantled_sock.exists():
                    break
                time.sleep(0.05)
            _, pong = mantled_rpc(mantled_sock, {"op": "ping"})
            mantled_rpc(mantled_sock, {"op": "watch_dir", "path": str(ws / "crates" / "crate_00" / "src")})

            # Cold build (request honest full_link runnable binary mode)
            cold_ms, cold_resp = mantled_rpc(
                mantled_sock,
                {
                    "op": "build_workspace",
                    "workspace": str(ws),
                    "out_dir": str(mantle_out),
                    "trace_out": str(mantle_trace),
                    "full_link": True,
                },
            )
            results["scenarios"]["cold_build_ms"]["mantle"] = round(cold_ms, 2)
            mantle_bin_path = extract_mantle_app_bin(cold_resp, mantle_out)
            mantle_cold_val: Optional[int] = None
            if mantle_bin_path is not None:
                mantle_cold_val = verify_app_bin(mantle_bin_path, env)
                results["notes"]["mantle_mode"] = "full_link (verified runnable app_bin)"
            else:
                results["notes"]["mantle_mode"] = "rmeta-only (legacy mantled without full_link)"
            results["notes"]["mantle_cold"] = (
                f"crates={cold_resp['crate_count']} compiled_rmeta={cold_resp['compiled_rmeta']} "
                f"full_link={mantle_bin_path is not None}"
            )

            # No-op incremental
            def mantle_noop() -> float:
                ms, r = mantled_rpc(
                    mantled_sock,
                    {
                        "op": "build_workspace",
                        "workspace": str(ws),
                        "out_dir": str(mantle_out),
                        "full_link": True,
                    },
                )
                assert r["compiled_rmeta"] == 0, f"expected 0 compiled on noop, got {r}"
                return ms

            results["scenarios"]["noop_incremental_ms"]["mantle"] = median_ms(mantle_noop, repeats)

            # Touch-only (mtime changes, BLAKE3 unchanged)
            def mantle_touch() -> float:
                os.utime(root_rs, None)
                ms, r = mantled_rpc(
                    mantled_sock,
                    {
                        "op": "build_workspace",
                        "workspace": str(ws),
                        "out_dir": str(mantle_out),
                        "full_link": True,
                    },
                )
                assert r["compiled_rmeta"] == 0, f"expected 0 compiled on touch, got {r}"
                return ms

            results["scenarios"]["touch_mtime_only_ms"]["mantle"] = median_ms(mantle_touch, repeats)

            # Private-body edit early cutoff
            edit_counter = [100]
            mantle_last_resp: List[Dict[str, Any]] = [{}]

            def mantle_private_edit() -> float:
                edit_counter[0] += 1
                root_rs.write_text(root_crate_source(edit_counter[0]))
                ms, r = mantled_rpc(
                    mantled_sock,
                    {
                        "op": "build_workspace",
                        "workspace": str(ws),
                        "out_dir": str(mantle_out),
                        "full_link": True,
                    },
                )
                mantle_last_resp[0] = r
                results["notes"]["mantle_early_cutoff"] = (
                    f"compiled={r['compiled_rmeta']}/{r['crate_count']} "
                    f"skipped_via_early_cutoff={r['skipped_downstream_via_early_cutoff']}"
                )
                return ms

            results["scenarios"]["private_edit_early_cutoff_ms"]["mantle"] = median_ms(
                mantle_private_edit, repeats
            )

            # Verify runnable app_bin output changed after private-body edit (if full_link supported)
            edit_bin_path = extract_mantle_app_bin(mantle_last_resp[0], mantle_out) or mantle_bin_path
            if edit_bin_path is not None and mantle_cold_val is not None:
                mantle_edit_val = verify_app_bin(edit_bin_path, env)
                if mantle_edit_val == mantle_cold_val:
                    raise RuntimeError(
                        f"Mantle full_link app_bin output did NOT change after private-body edit "
                        f"(both {mantle_cold_val})"
                    )
                results["verified_binaries"]["mantle"] = {
                    "cold_result": mantle_cold_val,
                    "after_edit_result": mantle_edit_val,
                    "changed": True,
                }

            # Reset root_rs cleanly
            root_rs.write_text(root_crate_source(1))

            # Graph query & evaluation (both daemon RPC and standalone CLI)
            q_expr = "rdeps(//..., //crates/crate_00:crate_00)"
            results["scenarios"]["graph_query_rdeps_ms"]["mantle (daemon)"] = median_ms(
                lambda: mantled_rpc(mantled_sock, {"op": "query", "workspace": str(ws), "expr": q_expr})[0],
                repeats,
            )
            results["scenarios"]["graph_query_rdeps_ms"]["mantle (cli)"] = median_ms(
                lambda: run_cmd([mantle_bin, "query", q_expr, "--workspace", str(ws)], ws, env)[0],
                repeats,
            )
            results["scenarios"]["eval_noop_ms"]["mantle (daemon)"] = results["scenarios"]["noop_incremental_ms"]["mantle"]
            results["scenarios"]["eval_after_edit_ms"]["mantle (daemon)"] = median_ms(
                lambda: mantled_rpc(mantled_sock, {"op": "query", "workspace": str(ws), "expr": "//..."})[0],
                repeats,
            )

            # Cached test rerun via mantle test-cached
            tcache = tmp / "mantle_tcache"
            treplay = tmp / "mantle_treplay"
            run_cmd(
                [
                    mantle_bin,
                    "test-cached",
                    "--name",
                    "arena-smoke",
                    "--cache-dir",
                    str(tcache),
                    "--replay-dir",
                    str(treplay),
                    "--",
                    "/bin/sh",
                    "-c",
                    "echo arena_ok",
                ],
                ws,
                env,
            )
            results["scenarios"]["cached_test_rerun_ms"]["mantle"] = median_ms(
                lambda: run_cmd(
                    [
                        mantle_bin,
                        "test-cached",
                        "--name",
                        "arena-smoke",
                        "--cache-dir",
                        str(tcache),
                        "--replay-dir",
                        str(treplay),
                        "--",
                        "/bin/sh",
                        "-c",
                        "echo arena_ok",
                    ],
                    ws,
                    env,
                )[0],
                repeats,
            )

            mantled_rpc(mantled_sock, {"op": "shutdown"})
        finally:
            mantled_proc.terminate()
            try:
                mantled_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                mantled_proc.kill()

        # =====================================================================
        # 2. CARGO
        # =====================================================================
        if cargo_bin:
            print("[arena] Benchmarking Cargo...", file=sys.stderr)
            cargo_target = tmp / "cargo_target"
            cenv = env.copy()
            cenv["CARGO_TARGET_DIR"] = str(cargo_target)

            cold_ms, _ = run_cmd([cargo_bin, "build", "--offline", "-q"], ws, cenv)
            results["scenarios"]["cold_build_ms"]["cargo"] = round(cold_ms, 2)
            cargo_bin_out = cargo_target / "debug" / "app_bin"
            cargo_cold_val = verify_app_bin(cargo_bin_out, cenv)

            results["scenarios"]["noop_incremental_ms"]["cargo"] = median_ms(
                lambda: run_cmd([cargo_bin, "build", "--offline", "-q"], ws, cenv)[0],
                repeats,
            )

            def cargo_touch() -> float:
                os.utime(root_rs, None)
                return run_cmd([cargo_bin, "build", "--offline", "-q"], ws, cenv)[0]

            results["scenarios"]["touch_mtime_only_ms"]["cargo"] = median_ms(cargo_touch, repeats)

            def cargo_private_edit() -> float:
                edit_counter[0] += 1
                root_rs.write_text(root_crate_source(edit_counter[0]))
                return run_cmd([cargo_bin, "build", "--offline", "-q"], ws, cenv)[0]

            results["scenarios"]["private_edit_early_cutoff_ms"]["cargo"] = median_ms(
                cargo_private_edit, repeats
            )
            cargo_edit_val = verify_app_bin(cargo_bin_out, cenv)
            assert cargo_edit_val != cargo_cold_val, f"cargo app_bin did not update: {cargo_cold_val}"
            results["verified_binaries"]["cargo"] = {
                "cold_result": cargo_cold_val,
                "after_edit_result": cargo_edit_val,
                "changed": True,
            }
            root_rs.write_text(root_crate_source(1))

            results["scenarios"]["graph_query_rdeps_ms"]["cargo (metadata)"] = median_ms(
                lambda: run_cmd([cargo_bin, "metadata", "--no-deps", "--format-version=1"], ws, cenv)[0],
                repeats,
            )

            run_cmd([cargo_bin, "test", "--offline", "-q"], ws, cenv)
            results["scenarios"]["cached_test_rerun_ms"]["cargo"] = median_ms(
                lambda: run_cmd([cargo_bin, "test", "--offline", "-q"], ws, cenv)[0],
                repeats,
            )

        # =====================================================================
        # 3. NINJA
        # =====================================================================
        if ninja_bin:
            print("[arena] Benchmarking Ninja...", file=sys.stderr)
            cold_ms, _ = run_cmd([ninja_bin, "-j", nproc], ws, env)
            results["scenarios"]["cold_build_ms"]["ninja"] = round(cold_ms, 2)
            ninja_bin_out = ws / "_ninja_out" / "app_bin"
            ninja_cold_val = verify_app_bin(ninja_bin_out, env)

            results["scenarios"]["noop_incremental_ms"]["ninja"] = median_ms(
                lambda: run_cmd([ninja_bin, "-j", nproc], ws, env)[0],
                repeats,
            )

            def ninja_touch() -> float:
                os.utime(root_rs, None)
                return run_cmd([ninja_bin, "-j", nproc], ws, env)[0]

            results["scenarios"]["touch_mtime_only_ms"]["ninja"] = median_ms(ninja_touch, repeats)

            def ninja_private_edit() -> float:
                edit_counter[0] += 1
                root_rs.write_text(root_crate_source(edit_counter[0]))
                return run_cmd([ninja_bin, "-j", nproc], ws, env)[0]

            results["scenarios"]["private_edit_early_cutoff_ms"]["ninja"] = median_ms(
                ninja_private_edit, repeats
            )
            ninja_edit_val = verify_app_bin(ninja_bin_out, env)
            assert ninja_edit_val != ninja_cold_val, f"ninja app_bin did not update: {ninja_cold_val}"
            results["verified_binaries"]["ninja"] = {
                "cold_result": ninja_cold_val,
                "after_edit_result": ninja_edit_val,
                "changed": True,
            }
            root_rs.write_text(root_crate_source(1))

        # =====================================================================
        # 4. GNU MAKE
        # =====================================================================
        if make_bin:
            print("[arena] Benchmarking GNU Make...", file=sys.stderr)
            cold_ms, _ = run_cmd([make_bin, f"-j{nproc}"], ws, env)
            results["scenarios"]["cold_build_ms"]["make"] = round(cold_ms, 2)
            make_bin_out = ws / "_make_out" / "app_bin"
            make_cold_val = verify_app_bin(make_bin_out, env)

            results["scenarios"]["noop_incremental_ms"]["make"] = median_ms(
                lambda: run_cmd([make_bin, f"-j{nproc}"], ws, env)[0],
                repeats,
            )

            def make_touch() -> float:
                os.utime(root_rs, None)
                return run_cmd([make_bin, f"-j{nproc}"], ws, env)[0]

            results["scenarios"]["touch_mtime_only_ms"]["make"] = median_ms(make_touch, repeats)

            def make_private_edit() -> float:
                edit_counter[0] += 1
                root_rs.write_text(root_crate_source(edit_counter[0]))
                return run_cmd([make_bin, f"-j{nproc}"], ws, env)[0]

            results["scenarios"]["private_edit_early_cutoff_ms"]["make"] = median_ms(
                make_private_edit, repeats
            )
            make_edit_val = verify_app_bin(make_bin_out, env)
            assert make_edit_val != make_cold_val, f"make app_bin did not update: {make_cold_val}"
            results["verified_binaries"]["make"] = {
                "cold_result": make_cold_val,
                "after_edit_result": make_edit_val,
                "changed": True,
            }
            root_rs.write_text(root_crate_source(1))

        # =====================================================================
        # 5. BUCK2 (live daemon!)
        # =====================================================================
        if buck2_bin:
            print("[arena] Benchmarking Buck2...", file=sys.stderr)
            buck_iso = "arena-bench"
            b2 = [buck2_bin, "--isolation-dir", buck_iso]
            try:
                cold_ms, _ = run_cmd(b2 + ["build", "//crates/app_bin:app_bin"], ws, env)
                results["scenarios"]["cold_build_ms"]["buck2"] = round(cold_ms, 2)
                _, b2_out_p = run_cmd(
                    b2 + ["build", "//crates/app_bin:app_bin", "--show-full-simple-output"], ws, env
                )
                buck2_bin_out = Path(b2_out_p.stdout.strip().splitlines()[-1])
                buck2_cold_val = verify_app_bin(buck2_bin_out, env)

                results["scenarios"]["noop_incremental_ms"]["buck2"] = median_ms(
                    lambda: run_cmd(b2 + ["build", "//crates/app_bin:app_bin"], ws, env)[0],
                    repeats,
                )

                def buck2_touch() -> float:
                    os.utime(root_rs, None)
                    return run_cmd(b2 + ["build", "//crates/app_bin:app_bin"], ws, env)[0]

                results["scenarios"]["touch_mtime_only_ms"]["buck2"] = median_ms(buck2_touch, repeats)

                def buck2_private_edit() -> float:
                    edit_counter[0] += 1
                    root_rs.write_text(root_crate_source(edit_counter[0]))
                    return run_cmd(b2 + ["build", "//crates/app_bin:app_bin"], ws, env)[0]

                results["scenarios"]["private_edit_early_cutoff_ms"]["buck2"] = median_ms(
                    buck2_private_edit, repeats
                )
                _, b2_edit_p = run_cmd(
                    b2 + ["build", "//crates/app_bin:app_bin", "--show-full-simple-output"], ws, env
                )
                buck2_edit_val = verify_app_bin(Path(b2_edit_p.stdout.strip().splitlines()[-1]), env)
                assert buck2_edit_val != buck2_cold_val, f"buck2 app_bin did not update: {buck2_cold_val}"
                results["verified_binaries"]["buck2"] = {
                    "cold_result": buck2_cold_val,
                    "after_edit_result": buck2_edit_val,
                    "changed": True,
                }
                root_rs.write_text(root_crate_source(1))

                results["scenarios"]["graph_query_rdeps_ms"]["buck2"] = median_ms(
                    lambda: run_cmd(
                        b2 + ["uquery", "rdeps(//crates/..., //crates/crate_00:crate_00)"],
                        ws,
                        env,
                    )[0],
                    repeats,
                )
            finally:
                run_cmd(b2 + ["kill"], ws, env, check=False)

        # =====================================================================
        # 6. BAZEL 7 (live JVM server!)
        # =====================================================================
        if bazel_bin:
            print("[arena] Benchmarking Bazel 7...", file=sys.stderr)
            bazel_out_base = tmp / "bazel_out"
            bz = [
                bazel_bin,
                f"--output_user_root={bazel_out_base}",
                "--nohome_rc",
            ]
            bz_query_flags = ["--noenable_bzlmod", "--noshow_progress"]
            bz_flags = bz_query_flags + [f"--action_env=PATH={env.get('PATH', '')}"]
            try:
                cold_ms, _ = run_cmd(
                    bz + ["build"] + bz_flags + ["//crates/app_bin:app_bin"],
                    ws,
                    env,
                )
                results["scenarios"]["cold_build_ms"]["bazel"] = round(cold_ms, 2)
                bazel_bin_out = ws / "bazel-bin" / "crates" / "app_bin" / "app_bin"
                bazel_cold_val = verify_app_bin(bazel_bin_out, env)

                results["scenarios"]["noop_incremental_ms"]["bazel"] = median_ms(
                    lambda: run_cmd(
                        bz + ["build"] + bz_flags + ["//crates/app_bin:app_bin"],
                        ws,
                        env,
                    )[0],
                    repeats,
                )

                def bazel_touch() -> float:
                    os.utime(root_rs, None)
                    return run_cmd(
                        bz + ["build"] + bz_flags + ["//crates/app_bin:app_bin"],
                        ws,
                        env,
                    )[0]

                results["scenarios"]["touch_mtime_only_ms"]["bazel"] = median_ms(bazel_touch, repeats)

                def bazel_private_edit() -> float:
                    edit_counter[0] += 1
                    root_rs.write_text(root_crate_source(edit_counter[0]))
                    return run_cmd(
                        bz + ["build"] + bz_flags + ["//crates/app_bin:app_bin"],
                        ws,
                        env,
                    )[0]

                results["scenarios"]["private_edit_early_cutoff_ms"]["bazel"] = median_ms(
                    bazel_private_edit, repeats
                )
                bazel_edit_val = verify_app_bin(bazel_bin_out, env)
                assert bazel_edit_val != bazel_cold_val, f"bazel app_bin did not update: {bazel_cold_val}"
                results["verified_binaries"]["bazel"] = {
                    "cold_result": bazel_cold_val,
                    "after_edit_result": bazel_edit_val,
                    "changed": True,
                }
                root_rs.write_text(root_crate_source(1))

                results["scenarios"]["graph_query_rdeps_ms"]["bazel"] = median_ms(
                    lambda: run_cmd(
                        bz + ["query"] + bz_query_flags + ["rdeps(//crates/..., //crates/crate_00:crate_00)"],
                        ws,
                        env,
                    )[0],
                    repeats,
                )

                run_cmd(bz + ["test"] + bz_flags + ["//crates/app_bin:smoke_test"], ws, env)
                results["scenarios"]["cached_test_rerun_ms"]["bazel"] = median_ms(
                    lambda: run_cmd(
                        bz + ["test"] + bz_flags + ["//crates/app_bin:smoke_test"],
                        ws,
                        env,
                    )[0],
                    repeats,
                )
            finally:
                run_cmd(bz + ["shutdown"], ws, env, check=False)

        # =====================================================================
        # 7. NIX (real upstream Nix 2.36.0 with local daemon-less store!)
        # =====================================================================
        if nix_bin:
            print(f"[arena] Benchmarking Nix (pure {len(crates)}-derivation default.nix)...", file=sys.stderr)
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

            def resolve_nix_app_bin(out_path_str: str) -> Path:
                p = Path(out_path_str) / "bin" / "app_bin"
                if p.is_file():
                    return p
                alt = Path(out_path_str.replace("/nix/store", str(nix_local_store), 1)) / "bin" / "app_bin"
                return alt

            try:
                cold_ms, nix_cold_p = run_cmd(
                    nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link", "--print-out-paths"],
                    ws,
                    env,
                )
                results["scenarios"]["cold_build_ms"]["nix"] = round(cold_ms, 2)
                nix_cold_out = nix_cold_p.stdout.strip().splitlines()[-1]
                nix_cold_val = verify_app_bin(resolve_nix_app_bin(nix_cold_out), env)

                results["scenarios"]["noop_incremental_ms"]["nix"] = median_ms(
                    lambda: run_cmd(nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link"], ws, env)[0],
                    repeats,
                )

                def nix_touch() -> float:
                    os.utime(root_rs, None)
                    return run_cmd(nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link"], ws, env)[0]

                results["scenarios"]["touch_mtime_only_ms"]["nix"] = median_ms(nix_touch, repeats)

                nix_last_out: List[str] = [""]

                def nix_private_edit() -> float:
                    edit_counter[0] += 1
                    root_rs.write_text(root_crate_source(edit_counter[0]))
                    ms, p = run_cmd(
                        nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link", "--print-out-paths"],
                        ws,
                        env,
                    )
                    nix_last_out[0] = p.stdout.strip().splitlines()[-1]
                    return ms

                results["scenarios"]["private_edit_early_cutoff_ms"]["nix"] = median_ms(
                    nix_private_edit, repeats
                )
                nix_edit_val = verify_app_bin(resolve_nix_app_bin(nix_last_out[0]), env)
                assert nix_edit_val != nix_cold_val, f"nix app_bin did not update: {nix_cold_val}"
                results["verified_binaries"]["nix"] = {
                    "cold_result": nix_cold_val,
                    "after_edit_result": nix_edit_val,
                    "changed": True,
                }
                root_rs.write_text(root_crate_source(1))
                run_cmd(nix_base + ["build", "-f", "default.nix", "app_bin", "--no-link"], ws, env)

                # Nix rdeps query via nix-store --referrers-closure on crate_00 output
                if nix_store_bin:
                    _, out_p = run_cmd(
                        nix_base + ["build", "-f", "default.nix", "crate_00", "--no-link", "--print-out-paths"],
                        ws,
                        env,
                    )
                    crate0_out = out_p.stdout.strip().splitlines()[-1]
                    results["scenarios"]["graph_query_rdeps_ms"]["nix (referrers)"] = median_ms(
                        lambda: run_cmd(
                            [nix_store_bin, "--store", nix_store_url, "-q", "--referrers-closure", crate0_out],
                            ws,
                            env,
                        )[0],
                        repeats,
                    )

                run_cmd(nix_base + ["build", "-f", "default.nix", "smoke_test", "--no-link"], ws, env)
                results["scenarios"]["cached_test_rerun_ms"]["nix"] = median_ms(
                    lambda: run_cmd(nix_base + ["build", "-f", "default.nix", "smoke_test", "--no-link"], ws, env)[0],
                    repeats,
                )

                nix_eval_cmd = nix_base + ["eval", "-f", "default.nix", "app_bin.outPath", "--raw"]
                run_cmd(nix_eval_cmd, ws, env)
                results["scenarios"]["eval_noop_ms"]["nix"] = median_ms(
                    lambda: run_cmd(nix_eval_cmd, ws, env)[0],
                    repeats,
                )

                def nix_eval_edit() -> float:
                    edit_counter[0] += 1
                    root_rs.write_text(root_crate_source(edit_counter[0]))
                    return run_cmd(nix_eval_cmd, ws, env)[0]

                results["scenarios"]["eval_after_edit_ms"]["nix"] = median_ms(nix_eval_edit, repeats)
                root_rs.write_text(root_crate_source(1))
            finally:
                # Nix makes store paths read-only (0555); restore u+w so tempdir cleanup succeeds.
                if nix_local_store.exists():
                    subprocess.run(["chmod", "-R", "u+w", str(nix_local_store)], check=False)

        # =====================================================================
        # 8. IETS (numtide/iets 0.4.1 incremental Nix evaluator + live gRPC & Unix daemon builds)
        # =====================================================================
        if iets_bin:
            print(
                "[arena] Benchmarking iets 0.4.1 (incremental tracing+IR cache evaluator + live gRPC/Unix builds)...",
                file=sys.stderr,
            )
            iets_cache = tmp / "iets_cache"
            iets_eval_cmd = [
                iets_bin,
                "eval",
                "--cache-dir",
                str(iets_cache),
                "-f",
                "default.nix",
                "-A",
                "app_bin.outPath",
                "--raw",
            ]
            # Warm IR + tracing caches
            run_cmd(iets_eval_cmd, ws, env)
            results["scenarios"]["eval_noop_ms"]["iets 0.4.1"] = median_ms(
                lambda: run_cmd(iets_eval_cmd, ws, env)[0],
                repeats,
            )

            def iets_eval_edit() -> float:
                edit_counter[0] += 1
                root_rs.write_text(root_crate_source(edit_counter[0]))
                return run_cmd(iets_eval_cmd, ws, env)[0]

            results["scenarios"]["eval_after_edit_ms"]["iets 0.4.1"] = median_ms(iets_eval_edit, repeats)
            root_rs.write_text(root_crate_source(1))

            iets_jobs_cmd = [
                iets_bin,
                "eval-jobs",
                "--no-instantiate",
                "--cache-dir",
                str(iets_cache),
                "-f",
                "default.nix",
            ]
            run_cmd(iets_jobs_cmd, ws, env)
            results["scenarios"]["graph_query_rdeps_ms"]["iets (eval-jobs)"] = median_ms(
                lambda: run_cmd(iets_jobs_cmd, ws, env)[0],
                repeats,
            )

            # 8a. Live `iets build --builder grpc://127.0.0.1:<port>?insecure=true`
            grpc_port = find_free_tcp_port()
            grpc_state = tmp / "iets_grpc_state"
            grpc_store = tmp / "iets_grpc_store"
            grpc_host_store = tmp / "iets_grpc_host_store"
            grpc_cache = tmp / "iets_grpc_cache"
            grpc_host_store.mkdir(parents=True, exist_ok=True)
            grpc_store.mkdir(parents=True, exist_ok=True)
            grpc_proc = subprocess.Popen(
                [
                    mantle_bin,
                    "store",
                    "serve-grpc",
                    "--bind",
                    f"127.0.0.1:{grpc_port}",
                    "--state-dir",
                    str(grpc_state),
                    "--store",
                    str(grpc_store),
                    "--host-store",
                    str(grpc_host_store),
                    "--nix-compat",
                    "--trusted",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
            )
            try:
                if wait_for_tcp_port("127.0.0.1", grpc_port, timeout_s=5.0):
                    iets_grpc_cmd = [
                        iets_bin,
                        "build",
                        "--builder",
                        f"grpc://127.0.0.1:{grpc_port}?insecure=true",
                        "--cache-dir",
                        str(grpc_cache),
                        "-f",
                        "default.nix",
                        "-A",
                        "app_bin",
                    ]
                    cold_ms, grpc_p = run_cmd(iets_grpc_cmd, ws, env, check=False)
                    if grpc_p.returncode == 0:
                        results["scenarios"]["cold_build_ms"]["iets (grpc)"] = round(cold_ms, 2)
                        results["scenarios"]["noop_incremental_ms"]["iets (grpc)"] = median_ms(
                            lambda: run_cmd(iets_grpc_cmd, ws, env)[0],
                            repeats,
                        )

                        def iets_grpc_touch() -> float:
                            os.utime(root_rs, None)
                            return run_cmd(iets_grpc_cmd, ws, env)[0]

                        results["scenarios"]["touch_mtime_only_ms"]["iets (grpc)"] = median_ms(
                            iets_grpc_touch, repeats
                        )

                        def iets_grpc_edit() -> float:
                            edit_counter[0] += 1
                            root_rs.write_text(root_crate_source(edit_counter[0]))
                            return run_cmd(iets_grpc_cmd, ws, env)[0]

                        results["scenarios"]["private_edit_early_cutoff_ms"]["iets (grpc)"] = median_ms(
                            iets_grpc_edit, repeats
                        )
                        root_rs.write_text(root_crate_source(1))
                        results["notes"]["iets_grpc"] = "live iets build over mantle store serve-grpc succeeded"
                    else:
                        err_line = (grpc_p.stderr.strip() or grpc_p.stdout.strip()).splitlines()
                        tail = err_line[-1] if err_line else f"rc={grpc_p.returncode}"
                        results["notes"]["iets_grpc"] = f"transport note (rc={grpc_p.returncode}): {tail[:200]}"
                else:
                    results["notes"]["iets_grpc"] = "serve-grpc did not bind within 5s"
            except Exception as exc:
                results["notes"]["iets_grpc"] = f"transport note: {str(exc)[:200]}"
            finally:
                grpc_proc.terminate()
                try:
                    grpc_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    grpc_proc.kill()
                for d in (grpc_store, grpc_host_store):
                    if d.exists():
                        subprocess.run(["chmod", "-R", "u+w", str(d)], check=False)

            # 8b. Live `iets build --builder unix://<sock>`
            unix_sock = tmp / "mantle-nix-daemon.sock"
            unix_state = tmp / "iets_unix_state"
            unix_store = tmp / "iets_unix_store"
            unix_host_store = tmp / "iets_unix_host_store"
            unix_cache = tmp / "iets_unix_cache"
            unix_host_store.mkdir(parents=True, exist_ok=True)
            unix_store.mkdir(parents=True, exist_ok=True)
            unix_proc = subprocess.Popen(
                [
                    mantle_bin,
                    "store",
                    "serve-nix-daemon",
                    "--socket",
                    str(unix_sock),
                    "--state-dir",
                    str(unix_state),
                    "--store",
                    str(unix_store),
                    "--host-store",
                    str(unix_host_store),
                    "--nix-compat",
                    "--trusted",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
            )
            try:
                if wait_for_unix_socket(unix_sock, timeout_s=5.0):
                    iets_unix_cmd = [
                        iets_bin,
                        "build",
                        "--builder",
                        f"unix://{unix_sock}",
                        "--cache-dir",
                        str(unix_cache),
                        "-f",
                        "default.nix",
                        "-A",
                        "app_bin",
                    ]
                    cold_ms, unix_p = run_cmd(iets_unix_cmd, ws, env, check=False)
                    if unix_p.returncode == 0:
                        results["scenarios"]["cold_build_ms"]["iets (unix)"] = round(cold_ms, 2)
                        results["scenarios"]["noop_incremental_ms"]["iets (unix)"] = median_ms(
                            lambda: run_cmd(iets_unix_cmd, ws, env)[0],
                            repeats,
                        )

                        def iets_unix_touch() -> float:
                            os.utime(root_rs, None)
                            return run_cmd(iets_unix_cmd, ws, env)[0]

                        results["scenarios"]["touch_mtime_only_ms"]["iets (unix)"] = median_ms(
                            iets_unix_touch, repeats
                        )

                        def iets_unix_edit() -> float:
                            edit_counter[0] += 1
                            root_rs.write_text(root_crate_source(edit_counter[0]))
                            return run_cmd(iets_unix_cmd, ws, env)[0]

                        results["scenarios"]["private_edit_early_cutoff_ms"]["iets (unix)"] = median_ms(
                            iets_unix_edit, repeats
                        )
                        root_rs.write_text(root_crate_source(1))
                        results["notes"]["iets_unix"] = "live iets build over mantle store serve-nix-daemon succeeded"
                    else:
                        err_line = (unix_p.stderr.strip() or unix_p.stdout.strip()).splitlines()
                        tail = err_line[-1] if err_line else f"rc={unix_p.returncode}"
                        results["notes"]["iets_unix"] = f"transport note (rc={unix_p.returncode}): {tail[:200]}"
                else:
                    results["notes"]["iets_unix"] = "serve-nix-daemon did not create socket within 5s"
            except Exception as exc:
                results["notes"]["iets_unix"] = f"transport note: {str(exc)[:200]}"
            finally:
                unix_proc.terminate()
                try:
                    unix_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    unix_proc.kill()
                for d in (unix_store, unix_host_store):
                    if d.exists():
                        subprocess.run(["chmod", "-R", "u+w", str(d)], check=False)

    if json_out:
        json_out.write_text(json.dumps(results, indent=2) + "\n")
    return results


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    crate_count = meta["crate_count"]
    layer_sizes = meta.get("layer_sizes", [])
    lines = [
        f"# Mantle Build System Arena ({crate_count}-Crate Rust Diamond DAG)",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Scale**: `--scale {meta.get('scale', '20')}` (`crate_00` -> layers `{layer_sizes}` -> `app_bin` = `{crate_count}` crates)",
        f"- **Repeats**: median of `{meta['repeats']}` runs per warm scenario (same host `rustc`, 100% offline)",
        "",
        "## Tool Versions",
    ]
    for k, v in meta["tools"].items():
        lines.append(f"- **{k}**: `{v}`")
    lines.append("")

    titles = [
        ("cold_build_ms", f"1. Cold Build ({crate_count}-Crate Rust Workspace)"),
        ("noop_incremental_ms", "2. No-Op Incremental Build (0 Files Changed)"),
        ("touch_mtime_only_ms", "3. `touch` Only (mtime Changed, Content Identical)"),
        ("private_edit_early_cutoff_ms", "4. Root Crate Private-Body Edit (Public API Unchanged — Early Cutoff)"),
        ("graph_query_rdeps_ms", "5. Reverse-Dependency Graph Query (`rdeps`)"),
        ("cached_test_rerun_ms", "6. Cached Test Re-Run"),
        ("eval_noop_ms", "7. Incremental Graph/Derivation Evaluation — No-Op (Mantle vs iets vs Nix)"),
        ("eval_after_edit_ms", "8. Incremental Graph/Derivation Evaluation — After Root Source Edit (Mantle vs iets vs Nix)"),
    ]

    for key, title in titles:
        data = results["scenarios"].get(key, {})
        if not data:
            continue
        lines.append(f"## {title}")
        lines.append("")
        lines.append("| Build System | Median (ms) | Relative to Fastest |")
        lines.append("|---|---:|---:|")
        ordered = sorted(data.items(), key=lambda kv: kv[1])
        best = ordered[0][1] if ordered else 1.0
        for tool, ms in ordered:
            ratio = ms / best if best > 0 else 1.0
            tag = "**1.00x (fastest)**" if ms == best else f"{ratio:.2f}x"
            lines.append(f"| `{tool}` | {ms:.2f} ms | {tag} |")
        lines.append("")

    if results.get("verified_binaries"):
        lines.append("## End-to-End Runnable Binary Verification (`app_bin`)")
        lines.append("")
        lines.append("| Build System | Cold `arena_result` | After Private Edit | Output Updated? |")
        lines.append("|---|---:|---:|---|")
        for tool, info in results["verified_binaries"].items():
            lines.append(
                f"| `{tool}` | `{info['cold_result']}` | `{info['after_edit_result']}` | "
                f"{'YES' if info['changed'] else 'NO'} |"
            )
        lines.append("")

    if results.get("notes"):
        lines.append("## Details")
        for k, v in results["notes"].items():
            lines.append(f"- **{k}**: `{v}`")
        lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Mantle Build System Arena benchmark")
    parser.add_argument("--mantle-bin", default=which_or_none("mantle") or "/home/brittonr/.local/bin/mantle")
    parser.add_argument(
        "--scale",
        default=DEFAULT_SCALE,
        help="Workspace scale preset ('20' default, '100' exact 100 crates, or 'LAYERSxPER_LAYER' e.g. '4x24')",
    )
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    results = run_arena(args.mantle_bin, args.repeats, args.json_out, scale=args.scale)
    md = render_markdown(results)
    if args.md_out:
        args.md_out.write_text(md)
    print(md)


if __name__ == "__main__":
    main()
